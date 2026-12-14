//! VMware VMDK: descriptor files, hosted sparse extents (monolithic or split
//! into 2 GB pieces), stream-optimized (compressed) disks, flat and zero
//! extents, ESX snapshot (`COWD`) extents, and snapshot chains.
//!
//! Adapted from binal (`src/formats/virtual_disk/vmdk_reader.rs` and
//! `vmdk_content.rs`), Copyright (c) 2026 the binal authors, used under the
//! MIT licence (see `docs/THIRD-PARTY.md`). Unlike binal, extent and parent
//! files are looked up next to the descriptor by the names it stores.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{human, inflate, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

const SECTOR: u64 = 512;
const MAX_DESCRIPTOR_BYTES: u64 = 1 << 20;
/// The largest disk, in sectors (2^63 bytes): sizes past it are damage.
const MAX_SECTORS: u64 = (1 << 63) / SECTOR;
const MAX_EXTENTS: usize = 4096;
const MAX_GRAIN_TABLES: u64 = 4_194_304;
const MAX_GRAIN_BYTES: u64 = 64 << 20;
const GD_AT_END: u64 = u64::MAX;

const FLAG_ZEROED_GTE: u32 = 1 << 2;
const FLAG_COMPRESSED: u32 = 1 << 16;

/// Whether the start of a file is a VMDK text descriptor.
pub(crate) fn is_descriptor(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(1024)]).to_ascii_lowercase();
    text.trim_start_matches('\u{feff}').trim_start().starts_with('#') && text.contains("disk descriptorfile")
}

#[derive(Debug, Default)]
struct Descriptor {
    create_type: String,
    cid: Option<u32>,
    parent_cid: Option<u32>,
    parent_hint: Option<String>,
    extents: Vec<ExtentLine>,
}

#[derive(Debug, Clone)]
struct ExtentLine {
    sectors: u64,
    kind: String,
    file: Option<String>,
    offset: u64,
}

fn parse_descriptor(text: &str) -> Descriptor {
    let mut d = Descriptor::default();
    let unquote = |v: &str| v.trim().trim_matches('"').to_string();
    for line in text.lines() {
        let line = line.trim().trim_end_matches('\0');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if matches!(words.first(), Some(&("RW" | "RDONLY" | "NOACCESS"))) && words.len() >= 3 {
            // RW 2048 SPARSE "disk-s001.vmdk" [offset]
            let file_part = line.find('"').and_then(|a| line[a + 1..].find('"').map(|b| (a, a + 1 + b)));
            let (file, rest) = match file_part {
                Some((a, b)) => (Some(line[a + 1..b].to_string()), &line[b + 1..]),
                None => (None, ""),
            };
            d.extents.push(ExtentLine {
                sectors: words[1].parse().unwrap_or(0),
                kind: words[2].to_ascii_uppercase(),
                file,
                offset: rest.split_whitespace().next().and_then(|o| o.parse().ok()).unwrap_or(0),
            });
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let hex = |v: &str| u32::from_str_radix(unquote(v).trim(), 16).ok();
        match k.trim().to_ascii_lowercase().as_str() {
            "createtype" => d.create_type = unquote(v),
            "cid" => d.cid = hex(v),
            "parentcid" => d.parent_cid = hex(v),
            "parentfilenamehint" => d.parent_hint = Some(unquote(v)),
            _ => {}
        }
    }
    d
}

/// The descriptor of a VMDK file: its own text, or the one embedded in a
/// sparse extent.
fn read_descriptor(f: &FileSource) -> Result<Option<String>, ReadError> {
    let mut head = vec![0u8; f.len().min(512) as usize];
    f.read_at(0, &mut head)?;
    if head.starts_with(b"KDMV") {
        // Sector numbers from the file: one past any file is no descriptor.
        let Some(off) = le64(&head, 28).checked_mul(SECTOR) else { return Ok(None) };
        let size = le64(&head, 36).saturating_mul(SECTOR).min(MAX_DESCRIPTOR_BYTES);
        if off == 0 || size == 0 {
            return Ok(None);
        }
        let mut d = vec![0u8; size.min(f.len().saturating_sub(off)) as usize];
        f.read_at(off, &mut d)?;
        return Ok(Some(String::from_utf8_lossy(&d).into_owned()));
    }
    if head.starts_with(b"COWD") {
        return Ok(None);
    }
    let size = f.len().min(MAX_DESCRIPTOR_BYTES);
    let mut d = vec![0u8; size as usize];
    f.read_at(0, &mut d)?;
    Ok(Some(String::from_utf8_lossy(&d).into_owned()))
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a VMDK disk, but {m}."));
    if file.len() > MAX_DESCRIPTOR_BYTES && !is_binary(&file) {
        return Err(bad("its descriptor is far too long"));
    }
    let text = read_descriptor(&file).map_err(|e| bad(&format!("its descriptor can't be read ({e})")))?;
    let embedded = is_binary(&file);
    let mut desc = text.as_deref().map(parse_descriptor).unwrap_or_default();
    if desc.extents.is_empty() {
        if !embedded {
            return Err(bad("its descriptor lists no data files"));
        }
        // A sparse extent on its own, without (or with an unreadable) descriptor.
        desc.extents.push(ExtentLine { sectors: 0, kind: "SPARSE".into(), file: None, offset: 0 });
        if desc.create_type.is_empty() {
            desc.create_type = "monolithicSparse".into();
        }
    }
    let ct = desc.create_type.to_ascii_lowercase();
    if ct.contains("device") || ct.contains("rdm") || ct.contains("raw") {
        return Err(Error::Unsupported(format!(
            "{name} doesn't hold the disk itself: it points at a physical disk of the computer that made it. Open that \
             disk instead."
        )));
    }
    if desc.extents.len() > MAX_EXTENTS {
        return Err(Error::Unsupported(format!("{name} has more than {MAX_EXTENTS} data files.")));
    }

    // Open each extent.
    drop(file);
    let mut list: Vec<(PathBuf, FileSource)> = Vec::new();
    let mut extents = Vec::new();
    let mut start = 0u64;
    for (i, e) in desc.extents.iter().enumerate() {
        let kind = match e.kind.as_str() {
            "ZERO" => Kind::Zero,
            "FLAT" | "VMFS" | "SPARSE" | "VMFSSPARSE" => {
                let (fpath, f) = if embedded && (desc.extents.len() == 1 || e.file.is_none()) {
                    (
                        path.to_path_buf(),
                        FileSource::open(path).map_err(|source| Error::Io { path: path.into(), source })?,
                    )
                } else {
                    let stored = e.file.clone().unwrap_or_default();
                    let p = ctx.find(path, std::slice::from_ref(&stored), "data file")?;
                    if p == path {
                        (p, FileSource::open(path).map_err(|source| Error::Io { path: path.into(), source })?)
                    } else {
                        let f = ctx.open_file(&p)?;
                        (p, f)
                    }
                };
                let idx = list.len();
                let k = if matches!(e.kind.as_str(), "FLAT" | "VMFS") {
                    let offset = e.offset.checked_mul(SECTOR).ok_or_else(|| bad("an extent starts past any disk"))?;
                    Kind::Flat { file: idx, offset }
                } else {
                    Kind::Sparse(Box::new(Sparse::open(&f, &fpath, idx)?))
                };
                list.push((fpath, f));
                k
            }
            "SESPARSE" => {
                return Err(Error::Unsupported(format!(
                    "{name} is an ESXi SEsparse snapshot, which Foundling can't read yet."
                )));
            }
            other => {
                return Err(Error::Unsupported(format!(
                    "{name} uses a kind of VMDK data file Foundling doesn't know ({other})."
                )));
            }
        };
        let sectors = match (&kind, e.sectors) {
            (Kind::Sparse(s), 0) => s.capacity / SECTOR,
            (_, n) => n,
        };
        if sectors == 0 {
            log::warn!("{name}: extent {i} is empty");
            continue;
        }
        // Sizes from the descriptor: the disk must fit in a byte offset.
        let end = start
            .checked_add(sectors)
            .filter(|&e| e <= MAX_SECTORS)
            .ok_or_else(|| bad("its extents add up to more than any disk"))?;
        extents.push(Extent { start: start * SECTOR, len: sectors * SECTOR, kind });
        start = end;
    }
    let size = start * SECTOR;
    if size == 0 {
        return Err(bad("it says the disk is empty"));
    }

    let has_parent = desc.parent_cid.is_some_and(|c| c != 0xFFFF_FFFF);
    let parent = if has_parent {
        let hint = desc.parent_hint.clone().unwrap_or_default();
        log::info!("{name}: VMDK snapshot; parent hint {hint:?}, parentCID {:08x?}", desc.parent_cid);
        let p = ctx.find(path, &[hint], "parent disk")?;
        ctx.allowed(&p)?;
        if let Ok(pf) = FileSource::open(&p)
            && let Ok(Some(t)) = read_descriptor(&pf)
            && let Some(cid) = parse_descriptor(&t).cid
            && Some(cid) != desc.parent_cid
        {
            return Err(Error::Damaged(format!(
                "{} is next to {name}, but it has changed since this snapshot was taken (its content ID is {cid:08x}, \
                 the snapshot expects {:08x}).",
                display_name(&p),
                desc.parent_cid.unwrap_or(0)
            )));
        }
        Some(ctx.open_parent(&p, Some(Format::Vmdk))?)
    } else {
        None
    };
    let compressed = extents.iter().any(|e| matches!(&e.kind, Kind::Sparse(s) if s.compressed));
    log::info!(
        "{name}: VMDK {} ({} extents, {}{}), {}",
        desc.create_type,
        extents.len(),
        human(size),
        if compressed { ", compressed grains" } else { "" },
        if has_parent { "snapshot" } else { "base disk" }
    );
    let variant = if desc.create_type.is_empty() { "VMDK".to_string() } else { desc.create_type.clone() };
    ctx.chain.push(format!("{name}: VMDK {variant}{}, {}", if has_parent { " snapshot" } else { "" }, human(size)));
    let files = Arc::new(Files::new(list));
    let map = VmdkMap { files: files.clone(), extents, has_parent, cache: Cache::new(32 << 20) };
    let disk = Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent };
    Ok(Layer { source: Arc::new(disk) as SharedSource, format: Format::Vmdk, variant })
}

fn is_binary(f: &FileSource) -> bool {
    let mut m = [0u8; 4];
    f.read_at(0, &mut m).is_ok() && (&m == b"KDMV" || &m == b"COWD")
}

#[derive(Debug)]
struct Extent {
    start: u64,
    len: u64,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Zero,
    Flat { file: usize, offset: u64 },
    Sparse(Box<Sparse>),
}

/// A hosted sparse (`KDMV`) or ESX snapshot (`COWD`) extent.
#[derive(Debug)]
struct Sparse {
    file: usize,
    capacity: u64,
    grain: u64,
    gtes_per_gt: u64,
    gd: Vec<u32>,
    compressed: bool,
    zeroed_gte: bool,
    cowd: bool,
}

impl Sparse {
    fn open(f: &FileSource, path: &Path, file: usize) -> Result<Self, Error> {
        let name = display_name(path);
        let bad = |m: &str| Error::Damaged(format!("{name} is part of a VMDK disk, but {m}."));
        let mut h = [0u8; 512];
        f.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
        if &h[..4] == b"COWD" {
            // ESX snapshot: 32-bit fields, 4096 entries per grain table.
            let capacity = u64::from(le32(&h, 12)) * SECTOR;
            let grain = u64::from(le32(&h, 16)) * SECTOR;
            let gd_off = u64::from(le32(&h, 20)) * SECTOR;
            let n = u64::from(le32(&h, 24));
            if grain == 0 || !grain.is_power_of_two() || grain > MAX_GRAIN_BYTES || n > MAX_GRAIN_TABLES {
                return Err(bad("its header makes no sense"));
            }
            let gd = read_u32s(f, gd_off, n).map_err(|_| bad("its grain directory is cut short"))?;
            return Ok(Self {
                file,
                capacity,
                grain,
                gtes_per_gt: 4096,
                gd,
                compressed: false,
                zeroed_gte: false,
                cowd: true,
            });
        }
        if &h[..4] != b"KDMV" {
            return Err(bad("it isn't a sparse VMDK file"));
        }
        let version = le32(&h, 4);
        if !(1..=3).contains(&version) {
            return Err(Error::Unsupported(format!(
                "{name} is a VMDK of a version Foundling doesn't know ({version})."
            )));
        }
        let mut flags = le32(&h, 8);
        let mut capacity = le64(&h, 12).saturating_mul(SECTOR);
        let mut grain = le64(&h, 20).saturating_mul(SECTOR);
        let mut gtes = u64::from(le32(&h, 44));
        let mut gd_off = le64(&h, 56);
        let rgd_off = le64(&h, 48);
        if gd_off == GD_AT_END {
            // Stream-optimized: the real header (the footer) sits just before
            // the end-of-stream marker.
            let mut foot = [0u8; 512];
            let len = f.len();
            if len < 1536 || f.read_at(len - 1024, &mut foot).is_err() || &foot[..4] != b"KDMV" {
                return Err(bad("its footer is missing, so the file is probably cut short"));
            }
            flags = le32(&foot, 8);
            capacity = le64(&foot, 12).saturating_mul(SECTOR);
            grain = le64(&foot, 20).saturating_mul(SECTOR);
            gtes = u64::from(le32(&foot, 44));
            gd_off = le64(&foot, 56);
        }
        if gd_off == 0 {
            gd_off = rgd_off;
        }
        if grain < 8 * SECTOR || !grain.is_power_of_two() || grain > MAX_GRAIN_BYTES || gtes == 0 || gtes > 1 << 20 {
            return Err(bad("its header makes no sense"));
        }
        let n = capacity.div_ceil(grain * gtes);
        if n > MAX_GRAIN_TABLES {
            return Err(Error::Unsupported(format!("{name} has more grain tables than Foundling reads.")));
        }
        let gd_at = gd_off.checked_mul(SECTOR).ok_or_else(|| bad("its grain directory is past the end"))?;
        let gd = read_u32s(f, gd_at, n).map_err(|_| bad("its grain directory is cut short"))?;
        Ok(Self {
            file,
            capacity,
            grain,
            gtes_per_gt: gtes,
            gd,
            compressed: flags & FLAG_COMPRESSED != 0 || crate::util::le16(&h, 77) == 1,
            zeroed_gte: flags & FLAG_ZEROED_GTE != 0,
            cowd: false,
        })
    }
}

fn read_u32s(f: &FileSource, at: u64, n: u64) -> Result<Vec<u32>, ReadError> {
    let mut raw = vec![0u8; (n * 4) as usize];
    f.read_at(at, &mut raw)?;
    Ok(raw.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect())
}

#[derive(Debug)]
struct VmdkMap {
    files: Arc<Files>,
    extents: Vec<Extent>,
    has_parent: bool,
    /// Grain tables and decompressed grains.
    cache: Cache,
}

impl Map for VmdkMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = self.extents.partition_point(|e| e.start + e.len <= offset);
        let Some(e) = self.extents.get(i) else { return Err(damaged(offset, "past the last VMDK extent")) };
        let within = offset - e.start;
        let left = want.min(e.len - within);
        match &e.kind {
            Kind::Zero => Ok(Piece::Zero(left)),
            Kind::Flat { file, offset: base } => Ok(Piece::Stored { file: *file, pos: base + within, len: left }),
            Kind::Sparse(s) => self.sparse(i, s, within, offset, left),
        }
    }
}

impl VmdkMap {
    fn sparse(&self, ext: usize, s: &Sparse, within: u64, guest: u64, left: u64) -> Result<Piece, ReadError> {
        let g = within / s.grain;
        let in_grain = within % s.grain;
        let left = left.min(s.grain - in_grain);
        let absent = if self.has_parent { Piece::Parent(left) } else { Piece::Zero(left) };
        if within >= s.capacity {
            return Ok(Piece::Zero(left));
        }
        let gt_i = g / s.gtes_per_gt;
        let Some(&gt_sector) = s.gd.get(gt_i as usize) else { return Ok(absent) };
        if gt_sector == 0 {
            return Ok(absent);
        }
        if s.zeroed_gte && gt_sector == 1 {
            return Ok(Piece::Zero(left));
        }
        let key = ((ext as u64) << 48) | (1 << 47) | gt_i;
        let gt = self
            .cache
            .get_or(key, || {
                self.files.read_vec(s.file, u64::from(gt_sector) * SECTOR, (s.gtes_per_gt * 4) as usize, guest)
            })
            .map_err(|e| damaged(guest, format!("a VMDK grain table can't be read: {e}")))?;
        let gte = le32(&gt, ((g % s.gtes_per_gt) * 4) as usize);
        match gte {
            0 => Ok(absent),
            1 if s.zeroed_gte && !s.cowd => Ok(Piece::Zero(left)),
            sector if !s.compressed => {
                Ok(Piece::Stored { file: s.file, pos: u64::from(sector) * SECTOR + in_grain, len: left })
            }
            sector => {
                let key = ((ext as u64) << 48) | g;
                let data = self.cache.get_or(key, || self.grain(s, u64::from(sector) * SECTOR, guest))?;
                Ok(Piece::Bytes { data, start: in_grain as usize, len: left })
            }
        }
    }

    /// One compressed grain: a 12-byte marker (LBA, size), then a zlib stream.
    fn grain(&self, s: &Sparse, at: u64, guest: u64) -> Result<Vec<u8>, ReadError> {
        let head = self.files.read_vec(s.file, at, 12, guest)?;
        let size = u64::from(le32(&head, 8));
        if size == 0 || size > MAX_GRAIN_BYTES + 1024 {
            return Err(damaged(guest, "a compressed VMDK grain has an impossible size"));
        }
        let data = self.files.read_vec(s.file, at + 12, size as usize, guest)?;
        let mut out = inflate(&data, true, s.grain as usize)
            .map_err(|m| damaged(guest, format!("a compressed VMDK grain is damaged: {m}")))?;
        out.resize(s.grain as usize, 0);
        Ok(out)
    }
}
