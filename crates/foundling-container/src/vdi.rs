//! VirtualBox VDI (version 1.1): fixed, dynamic and differencing disks.
//!
//! Adapted from binal (`src/formats/virtual_disk/vdi_reader.rs`),
//! Copyright (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). A VDI stores no parent file name, only the
//! parent's UUID, so the parent is the `.vdi` in the same folder with that
//! UUID (VirtualBox keeps snapshots in a `Snapshots` folder; the base disk
//! is looked for one level up too).
//!
//! Layout (little-endian): a 64-byte text banner, signature `0xBEDA107F`,
//! a header, a block map of `u32` (`0xFFFFFFFF` not allocated,
//! `0xFFFFFFFE` zeros), then the blocks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{human, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

/// Largest block map read: 64 Mi entries.
const MAX_BLOCKS: u64 = 64 << 20;
/// Most `.vdi` files looked into when searching for a parent.
const MAX_CANDIDATES: usize = 256;

const FREE: u32 = 0xFFFF_FFFF;
const ZERO: u32 = 0xFFFF_FFFE;

struct Header {
    kind: u32,
    blocks_off: u64,
    data_off: u64,
    size: u64,
    block: u64,
    extra: u64,
    count: u64,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
}

fn header(f: &FileSource) -> Option<Header> {
    let mut h = vec![0u8; 512];
    f.read_at(0, &mut h).ok()?;
    if le32(&h, 0x40) != 0xBEDA_107F || le32(&h, 0x44) != 0x0001_0001 {
        return None;
    }
    Some(Header {
        kind: le32(&h, 0x4C),
        blocks_off: u64::from(le32(&h, 0x154)),
        data_off: u64::from(le32(&h, 0x158)),
        size: le64(&h, 0x170),
        block: u64::from(le32(&h, 0x178)),
        extra: u64::from(le32(&h, 0x17C)),
        count: u64::from(le32(&h, 0x180)),
        uuid: h[0x188..0x198].try_into().ok()?,
        parent_uuid: h[0x1A8..0x1B8].try_into().ok()?,
    })
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a VirtualBox disk, but {m}."));
    let mut v = [0u8; 8];
    file.read_at(0x40, &mut v).map_err(|_| bad("its header is cut short"))?;
    if le32(&v, 4) != 0x0001_0001 {
        return Err(Error::Unsupported(format!(
            "{name} is a VirtualBox disk of an old version ({}.{}) that Foundling doesn't read. Clone it in VirtualBox \
             to update it.",
            le32(&v, 4) >> 16,
            le32(&v, 4) & 0xFFFF
        )));
    }
    let h = header(&file).ok_or_else(|| bad("its header is cut short"))?;
    if !(1..=4).contains(&h.kind) {
        return Err(Error::Unsupported(format!("{name} is a VirtualBox disk of a kind Foundling doesn't know.")));
    }
    if h.block == 0 || h.block % 512 != 0 || h.block > 256 << 20 || h.size == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    if h.count > MAX_BLOCKS {
        return Err(Error::Unsupported(format!("{name} has more blocks than Foundling reads.")));
    }
    if h.count < h.size.div_ceil(h.block) {
        ctx.note(format!("{name}: its block map is shorter than the disk; the end can't be read."));
    }
    let mut raw = vec![0u8; (h.count * 4) as usize];
    file.read_at(h.blocks_off, &mut raw).map_err(|_| bad("its block map is cut short"))?;
    let map: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    let diff = matches!(h.kind, 3 | 4);
    let variant = match h.kind {
        1 => "dynamic",
        2 => "fixed",
        3 => "undo",
        _ => "differencing",
    };
    let stored = map.iter().filter(|&&e| e < ZERO).count();
    log::info!("{name}: VDI {variant}, {} ({} blocks of {}, {stored} stored)", human(h.size), h.count, human(h.block));
    let parent = if diff { Some(open_parent(path, &h.parent_uuid, ctx)?) } else { None };
    ctx.chain.push(format!("{name}: {variant} VDI, {}", human(h.size)));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let m = VdiMap { size: h.size, block: h.block, extra: h.extra, data: h.data_off, map, diff };
    let disk = Disk { name: path.display().to_string(), len: h.size, sector: 512, files, map: Box::new(m), parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Vdi, variant: variant.into() })
}

fn uuid_text(u: &[u8; 16]) -> String {
    u.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `.vdi` beside `child` (or one folder up) whose UUID is `want`.
fn open_parent(child: &Path, want: &[u8; 16], ctx: &mut Ctx<'_>) -> Result<SharedSource, Error> {
    let dir = child.parent().unwrap_or(Path::new("."));
    let mut dirs = vec![dir.to_path_buf()];
    if let Some(up) = dir.parent() {
        dirs.push(up.to_path_buf());
    }
    let mut looked = 0usize;
    let mut found: Option<PathBuf> = None;
    'outer: for d in &dirs {
        let Ok(rd) = std::fs::read_dir(d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p == child || !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("vdi")) {
                continue;
            }
            looked += 1;
            if looked > MAX_CANDIDATES {
                break 'outer;
            }
            if e.file_type().is_ok_and(|t| t.is_file())
                && ctx.allowed(&p).is_ok()
                && let Ok(f) = FileSource::open(&p)
                && header(&f).is_some_and(|h| &h.uuid == want)
            {
                found = Some(p);
                break 'outer;
            }
        }
    }
    let Some(p) = found else {
        return Err(Error::Missing {
            what: display_name(child),
            missing: format!("its parent disk (the VirtualBox disk with UUID {})", uuid_text(want)),
            dir: dir.display().to_string(),
        });
    };
    ctx.open_parent(&p, Some(Format::Vdi))
}

#[derive(Debug)]
struct VdiMap {
    size: u64,
    block: u64,
    extra: u64,
    data: u64,
    map: Vec<u32>,
    diff: bool,
}

impl Map for VdiMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = offset / self.block;
        let within = offset % self.block;
        let left = want.min(self.block - within).min(self.size - offset);
        let Some(&e) = self.map.get(i as usize) else {
            return Err(damaged(offset, "past the end of the VirtualBox disk's block map"));
        };
        Ok(match e {
            FREE if self.diff => Piece::Parent(left),
            FREE | ZERO => Piece::Zero(left),
            n => Piece::Stored {
                file: 0,
                pos: self.data + u64::from(n) * (self.block + self.extra) + self.extra + within,
                len: left,
            },
        })
    }
}
