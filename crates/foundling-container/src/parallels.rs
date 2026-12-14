//! Parallels Desktop disks: an expandable image file (`.hds`, "PHDI"
//! version 2) on its own, or a `.hdd` folder whose `DiskDescriptor.xml`
//! lists the image and its snapshots.
//!
//! Adapted from binal (`src/formats/virtual_disk/parallels_reader.rs` and
//! `parallels_descriptor.rs`), Copyright (c) 2026 the binal authors, used
//! under the MIT licence (see `docs/THIRD-PARTY.md`). As in binal, only one
//! storage (no split storages) is read, and snapshot layers come from the
//! descriptor's `TopGUID` back to the root, each file found in the folder.
//!
//! Layout (little-endian): a 64-byte header, then a block table of `u32`
//! (`0` not allocated; in sectors for the old magic, in clusters for the
//! new one).

use std::path::Path;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{human, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

pub(crate) const MAGIC_OLD: &[u8; 16] = b"WithoutFreeSpace";
pub(crate) const MAGIC_NEW: &[u8; 16] = b"WithouFreSpacExt";
/// binal's limits.
const MAX_BAT: u64 = 1 << 20;
const MAX_CLUSTER: u64 = 64 << 20;
const MAX_LAYERS: usize = 16;
const MAX_DESCRIPTOR: u64 = 1 << 20;

/// Whether `dir` is a Parallels `.hdd` bundle.
pub(crate) fn is_bundle(dir: &Path) -> bool {
    dir.join("DiskDescriptor.xml").is_file()
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let source = image(path, file, None, ctx)?;
    Ok(Layer { source, format: Format::Parallels, variant: "expandable".into() })
}

/// One PHDI image, over `parent` if it's a snapshot layer.
fn image(
    path: &Path,
    file: FileSource,
    parent: Option<SharedSource>,
    ctx: &mut Ctx<'_>,
) -> Result<SharedSource, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a Parallels disk, but {m}."));
    let mut h = [0u8; 64];
    file.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
    let new = &h[..16] == MAGIC_NEW;
    if le32(&h, 16) != 2 {
        return Err(Error::Unsupported(format!("{name} is a Parallels disk of a version Foundling doesn't know.")));
    }
    let tracks = u64::from(le32(&h, 28));
    let bat_n = u64::from(le32(&h, 32));
    let sectors = le64(&h, 36);
    let in_use = le32(&h, 44);
    let ext = le64(&h, 56);
    let cluster = tracks * 512;
    if cluster == 0 || cluster > MAX_CLUSTER || sectors == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    if bat_n > MAX_BAT {
        return Err(Error::Unsupported(format!("{name}'s block table is larger than Foundling reads.")));
    }
    if in_use != 0 {
        ctx.note(format!("{name} was still open in Parallels when it was copied; its data is read as it is."));
    }
    if ext != 0 {
        log::info!("{name}: Parallels format extension at cluster {ext} (dirty bitmaps; ignored)");
    }
    let size = sectors * 512;
    if bat_n * cluster < size {
        return Err(bad("its block table is too small for the disk"));
    }
    let mut raw = vec![0u8; (bat_n * 4) as usize];
    file.read_at(64, &mut raw).map_err(|_| bad("its block table is cut short"))?;
    let bat: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    let unit = if new { cluster } else { 512 };
    let stored = bat.iter().filter(|&&e| e != 0).count();
    log::info!("{name}: Parallels image, {} ({bat_n} clusters of {}, {stored} stored)", human(size), human(cluster));
    ctx.chain.push(format!(
        "{name}: Parallels {}, {}",
        if parent.is_some() { "snapshot" } else { "disk" },
        human(size)
    ));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let map = PhdiMap { size, cluster, unit, bat, has_parent: parent.is_some() };
    Ok(Arc::new(Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent }))
}

fn tag<'a>(xml: &'a str, t: &str) -> Option<&'a str> {
    let a = xml.find(&format!("<{t}>"))? + t.len() + 2;
    let b = xml[a..].find(&format!("</{t}>"))? + a;
    Some(xml[a..b].trim())
}

fn tags<'a>(xml: &'a str, t: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut s = xml;
    while let Some(a) = s.find(&format!("<{t}>")) {
        let rest = &s[a + t.len() + 2..];
        let Some(b) = rest.find(&format!("</{t}>")) else { break };
        out.push(&rest[..b]);
        s = &rest[b..];
    }
    out
}

/// A `.hdd` folder: follow `TopGUID` down to the root image.
pub(crate) fn open_bundle(dir: &Path, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(dir);
    let bad = |m: &str| Error::Damaged(format!("{name} is a Parallels disk, but {m}."));
    let desc = dir.join("DiskDescriptor.xml");
    let _ = ctx.open_file(&desc)?;
    if std::fs::metadata(&desc).map(|m| m.len()).unwrap_or(0) > MAX_DESCRIPTOR {
        return Err(bad("its DiskDescriptor.xml is far too long"));
    }
    let xml = std::fs::read_to_string(&desc).map_err(|_| bad("its DiskDescriptor.xml can't be read"))?;
    let storages = tags(&xml, "Storage");
    if storages.len() != 1 {
        return Err(Error::Unsupported(format!(
            "{name} is split into {} storages, which Foundling can't read yet.",
            storages.len()
        )));
    }
    // GUID → (file, plain?) from the storage's images; GUID → parent from the snapshots.
    let images: Vec<(String, String, bool)> = tags(storages[0], "Image")
        .iter()
        .filter_map(|i| {
            Some((tag(i, "GUID")?.to_string(), tag(i, "File")?.to_string(), tag(i, "Type") == Some("Plain")))
        })
        .collect();
    let shots: Vec<(String, String)> = tags(&xml, "Shot")
        .iter()
        .filter_map(|s| Some((tag(s, "GUID")?.to_string(), tag(s, "ParentGUID").unwrap_or("").to_string())))
        .collect();
    let top = tag(&xml, "TopGUID").map(str::to_string).or_else(|| images.first().map(|i| i.0.clone()));
    let mut chain = Vec::new();
    let mut g = top.ok_or_else(|| bad("it lists no image"))?;
    for _ in 0..MAX_LAYERS {
        let img = images.iter().find(|i| i.0 == g).ok_or_else(|| bad("a snapshot's image isn't listed"))?;
        chain.push(img.clone());
        match shots.iter().find(|s| s.0 == g).map(|s| s.1.clone()) {
            Some(p) if !p.is_empty() && p != "{00000000-0000-0000-0000-000000000000}" => g = p,
            _ => break,
        }
    }
    chain.reverse();
    let mut parent: Option<SharedSource> = None;
    let anchor = dir.join("DiskDescriptor.xml");
    for (_, file, plain) in &chain {
        let p = ctx.find(&anchor, std::slice::from_ref(file), "image file")?;
        let f = ctx.open_file(&p)?;
        parent = Some(if *plain {
            ctx.chain.push(format!("{}: Parallels plain disk", display_name(&p)));
            Arc::new(f)
        } else {
            image(&p, f, parent, ctx)?
        });
    }
    let source = parent.ok_or_else(|| bad("it lists no image"))?;
    let variant = if chain.len() > 1 { format!("{} snapshot layers", chain.len()) } else { "expandable".into() };
    Ok(Layer { source, format: Format::Parallels, variant })
}

#[derive(Debug)]
struct PhdiMap {
    size: u64,
    cluster: u64,
    /// Bytes per block-table unit.
    unit: u64,
    bat: Vec<u32>,
    has_parent: bool,
}

impl Map for PhdiMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let c = offset / self.cluster;
        let within = offset % self.cluster;
        let left = want.min(self.cluster - within).min(self.size - offset);
        let Some(&e) = self.bat.get(c as usize) else { return Err(damaged(offset, "past the Parallels block table")) };
        Ok(match e {
            0 if self.has_parent => Piece::Parent(left),
            0 => Piece::Zero(left),
            n => Piece::Stored { file: 0, pos: u64::from(n) * self.unit + within, len: left },
        })
    }
}
