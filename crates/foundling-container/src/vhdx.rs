//! Microsoft VHDX (Hyper-V): fixed, dynamic and differencing disks,
//! including replay of a log left by a virtual machine that wasn't shut down
//! cleanly.
//!
//! Adapted from binal (`src/formats/virtual_disk/vhdx_content.rs` and
//! `vhdx_metadata.rs`), Copyright (c) 2026 the binal authors, used under the
//! MIT licence (see `docs/THIRD-PARTY.md`). Binal replays the log into a copy
//! of the whole file; here the replayed sectors are kept as an overlay, so
//! a large disk isn't copied into memory.
//!
//! Layout (little-endian): file identifier, two headers (64 and 128 KiB, the
//! valid one with the higher sequence number wins), two region tables
//! (192 and 256 KiB) pointing at the BAT and the metadata region. The BAT
//! interleaves one sector-bitmap entry after every `chunk ratio` payload
//! entries. Every structure has a CRC-32C.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use foundling_block::{FileSource, ReadError, SharedSource};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{crc32c_zeroed, human, le16, le32, le64, utf16le};
use crate::{Ctx, Error, Format, Layer, display_name};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const MAX_REGION_ENTRIES: usize = 2047;
const MAX_METADATA_ENTRIES: usize = 2047;
const MAX_METADATA_ITEM: u32 = MIB as u32;
const MAX_BAT_ENTRIES: u64 = 16_777_216;
const MAX_LOCATOR_ENTRIES: usize = 1024;
const LOG_SECTOR: usize = 4096;
/// Most log read and replayed (binal's limit).
const MAX_LOG_BYTES: u64 = 64 * MIB;

const BAT_REGION: [u8; 16] =
    [0x66, 0x77, 0xc2, 0x2d, 0x23, 0xf6, 0x00, 0x42, 0x9d, 0x64, 0x11, 0x5e, 0x9b, 0xfd, 0x4a, 0x08];
const METADATA_REGION: [u8; 16] =
    [0x06, 0xa2, 0x7c, 0x8b, 0x90, 0x47, 0x9a, 0x4b, 0xb8, 0xfe, 0x57, 0x5f, 0x05, 0x0f, 0x88, 0x6e];
const FILE_PARAMETERS: [u8; 16] =
    [0x37, 0x67, 0xa1, 0xca, 0x36, 0xfa, 0x43, 0x4d, 0xb3, 0xb6, 0x33, 0xf0, 0xaa, 0x44, 0xe7, 0x6b];
const VIRTUAL_DISK_SIZE: [u8; 16] =
    [0x24, 0x42, 0xa5, 0x2f, 0x1b, 0xcd, 0x76, 0x48, 0xb2, 0x11, 0x5d, 0xbe, 0xd8, 0x3b, 0xf4, 0xb8];
const PAGE83_DATA: [u8; 16] =
    [0xab, 0x12, 0xca, 0xbe, 0xe6, 0xb2, 0x23, 0x45, 0x93, 0xef, 0xc3, 0x09, 0xe0, 0x00, 0xc7, 0x46];
const LOGICAL_SECTOR_SIZE: [u8; 16] =
    [0x1d, 0xbf, 0x41, 0x81, 0x6f, 0xa9, 0x09, 0x47, 0xba, 0x47, 0xf2, 0x33, 0xa8, 0xfa, 0xab, 0x5f];
const PHYSICAL_SECTOR_SIZE: [u8; 16] =
    [0xc7, 0x48, 0xa3, 0xcd, 0x5d, 0x44, 0x71, 0x44, 0x9c, 0xc9, 0xe9, 0x88, 0x52, 0x51, 0xc5, 0x56];
const PARENT_LOCATOR: [u8; 16] =
    [0x2d, 0x5f, 0xd3, 0xa8, 0x0b, 0xb3, 0x4d, 0x45, 0xab, 0xf7, 0xd3, 0xd8, 0x48, 0x34, 0xab, 0x0c];
const VHDX_PARENT_LOCATOR_TYPE: [u8; 16] =
    [0xb7, 0xef, 0x4a, 0xb0, 0x9e, 0xd1, 0x81, 0x4a, 0xb7, 0x89, 0x25, 0xb8, 0xe9, 0x44, 0x59, 0x13];

/// Replayed log sectors: 4 KiB-aligned file offset → the sector (`None`: zeros).
#[derive(Debug, Default)]
struct Overlay {
    sectors: BTreeMap<u64, Option<Box<[u8]>>>,
}

impl Overlay {
    fn touches(&self, pos: u64, len: u64) -> bool {
        let first = pos / LOG_SECTOR as u64 * LOG_SECTOR as u64;
        self.sectors.range(first..pos + len).next().is_some()
    }

    fn apply(&self, pos: u64, buf: &mut [u8]) {
        let first = pos / LOG_SECTOR as u64 * LOG_SECTOR as u64;
        for (&at, data) in self.sectors.range(first..pos + buf.len() as u64) {
            for i in 0..LOG_SECTOR as u64 {
                let abs = at + i;
                if abs < pos || abs >= pos + buf.len() as u64 {
                    continue;
                }
                buf[(abs - pos) as usize] = data.as_ref().map_or(0, |d| d[i as usize]);
            }
        }
    }
}

/// The file with the log replayed over it.
#[derive(Debug)]
struct Patched {
    files: Arc<Files>,
    overlay: Overlay,
}

impl Patched {
    fn read(&self, pos: u64, len: usize, guest: u64) -> Result<Vec<u8>, ReadError> {
        let mut v = vec![0u8; len];
        if self.overlay.sectors.is_empty() {
            self.files.read(0, pos, &mut v, guest)?;
            return Ok(v);
        }
        // The log may grow the file: what's past its end reads as zeros
        // before the replayed sectors go over it.
        let have = self.files.len_of(0).saturating_sub(pos).min(len as u64) as usize;
        if have > 0 {
            self.files.read(0, pos, &mut v[..have], guest)?;
        }
        self.overlay.apply(pos, &mut v);
        Ok(v)
    }
}

fn guid_text(g: &[u8]) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
        le32(g, 0),
        le16(g, 4),
        le16(g, 6),
        g[8],
        g[9],
        g[10..16].iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

#[derive(Debug, Clone)]
struct Header {
    seq: u64,
    data_write_guid: [u8; 16],
    log_guid: [u8; 16],
    log_len: u64,
    log_off: u64,
}

fn parse_header(b: &[u8]) -> Option<Header> {
    if b.get(..4) != Some(b"head") || crc32c_zeroed(b, 4) != le32(b, 4) || le16(b, 66) != 1 {
        return None;
    }
    Some(Header {
        seq: le64(b, 8),
        data_write_guid: b[32..48].try_into().ok()?,
        log_guid: b[48..64].try_into().ok()?,
        log_len: u64::from(le32(b, 68)),
        log_off: le64(b, 72),
    })
}

/// The newest valid header, from either copy.
fn current_header(patched: &Patched) -> Option<Header> {
    let mut best: Option<Header> = None;
    for at in [64 * KIB, 128 * KIB] {
        if let Ok(b) = patched.read(at, 4096, 0)
            && let Some(h) = parse_header(&b)
            && best.as_ref().is_none_or(|x| h.seq > x.seq)
        {
            best = Some(h);
        }
    }
    best
}

/// A VHDX file's data write GUID (what a child's `parent_linkage` names).
fn data_write_guid(f: FileSource, path: &Path) -> Option<[u8; 16]> {
    let p = Patched { files: Arc::new(Files::one(path.to_path_buf(), f)), overlay: Overlay::default() };
    current_header(&p).map(|h| h.data_write_guid)
}

#[derive(Debug, Clone, Copy)]
struct Region {
    guid: [u8; 16],
    off: u64,
    len: u32,
    required: bool,
}

fn parse_regions(b: &[u8]) -> Option<Vec<Region>> {
    if b.get(..4) != Some(b"regi") || crc32c_zeroed(b, 4) != le32(b, 4) {
        return None;
    }
    let n = le32(b, 8) as usize;
    if n > MAX_REGION_ENTRIES {
        return None;
    }
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let e = b.get(16 + i * 32..16 + (i + 1) * 32)?;
        v.push(Region {
            guid: e[..16].try_into().ok()?,
            off: le64(e, 16),
            len: le32(e, 24),
            required: le32(e, 28) & 1 != 0,
        });
    }
    Some(v)
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a VHDX disk, but {m}."));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let mut patched = Patched { files: files.clone(), overlay: Overlay::default() };
    let header = current_header(&patched).ok_or_else(|| bad("both of its headers are damaged"))?;

    // Replay the log first: it may change the headers, regions, metadata and BAT.
    if header.log_guid != [0; 16] {
        match replay_log(&patched, &header) {
            Ok((overlay, n)) => {
                ctx.note(format!(
                    "{name} wasn't closed cleanly; Foundling applied the {n} changes still in its log (in memory only; the \
                     file isn't changed)."
                ));
                patched.overlay = overlay;
            }
            Err(m) => ctx.note(format!(
                "{name} wasn't closed cleanly and its log can't be used ({m}); reading the disk as it was last saved."
            )),
        }
    }
    let header = current_header(&patched).unwrap_or(header);

    let mut regions = None;
    for at in [192 * KIB, 256 * KIB] {
        if let Ok(b) = patched.read(at, 64 * KIB as usize, 0)
            && let Some(r) = parse_regions(&b)
        {
            regions = Some(r);
            break;
        }
    }
    let regions = regions.ok_or_else(|| bad("both of its region tables are damaged"))?;
    let find = |g: [u8; 16]| regions.iter().find(|r| r.guid == g).copied();
    if let Some(r) = regions.iter().find(|r| r.required && r.guid != BAT_REGION && r.guid != METADATA_REGION) {
        return Err(Error::Unsupported(format!(
            "{name} uses a VHDX feature Foundling doesn't know (region {}).",
            guid_text(&r.guid)
        )));
    }
    let bat_region = find(BAT_REGION).ok_or_else(|| bad("it has no block table"))?;
    let meta_region = find(METADATA_REGION).ok_or_else(|| bad("it has no metadata"))?;

    // Metadata.
    let mlen = (meta_region.len as usize).clamp(64 * KIB as usize, MIB as usize);
    let meta = patched.read(meta_region.off, mlen, 0).map_err(|_| bad("its metadata is cut short"))?;
    if meta.get(..8) != Some(b"metadata") {
        return Err(bad("its metadata is damaged"));
    }
    let count = le16(&meta, 10) as usize;
    if count > MAX_METADATA_ENTRIES {
        return Err(bad("its metadata table is too long"));
    }
    let item = |want: [u8; 16]| -> Result<Option<Vec<u8>>, Error> {
        for i in 0..count {
            let Some(e) = meta.get(32 + i * 32..64 + i * 32) else { break };
            let (id, off, len, flags) = (&e[..16], le32(e, 16), le32(e, 20), le32(e, 24));
            if flags & 1 != 0 || id != want {
                continue;
            }
            if len > MAX_METADATA_ITEM {
                return Err(bad("a metadata item is too large"));
            }
            return patched
                .read(meta_region.off + u64::from(off), len as usize, 0)
                .map(Some)
                .map_err(|_| bad("a metadata item is cut short"));
        }
        Ok(None)
    };
    let params = item(FILE_PARAMETERS)?.ok_or_else(|| bad("its file parameters are missing"))?;
    let size = item(VIRTUAL_DISK_SIZE)?.map(|v| le64(&v, 0)).ok_or_else(|| bad("its disk size is missing"))?;
    let lss = item(LOGICAL_SECTOR_SIZE)?.map_or(512, |v| le32(&v, 0));
    let locator = item(PARENT_LOCATOR)?;
    let block = u64::from(le32(&params, 0));
    let has_parent = le32(&params, 4) & 2 != 0;
    let leave_allocated = le32(&params, 4) & 1 != 0;
    // Unknown required system metadata means we'd misread the disk.
    for i in 0..count {
        let Some(e) = meta.get(32 + i * 32..64 + i * 32) else { break };
        let id: [u8; 16] = e[..16].try_into().unwrap_or([0; 16]);
        let flags = le32(e, 24);
        let known = [
            FILE_PARAMETERS,
            VIRTUAL_DISK_SIZE,
            PAGE83_DATA,
            LOGICAL_SECTOR_SIZE,
            PHYSICAL_SECTOR_SIZE,
            PARENT_LOCATOR,
        ];
        if flags & 1 == 0 && flags & 4 != 0 && !known.contains(&id) {
            return Err(Error::Unsupported(format!(
                "{name} uses a VHDX feature Foundling doesn't know (metadata {}).",
                guid_text(&id)
            )));
        }
    }
    if !(MIB..=256 * MIB).contains(&block) || !block.is_power_of_two() {
        return Err(bad(&format!("its block size ({block}) makes no sense")));
    }
    if lss != 512 && lss != 4096 {
        return Err(bad(&format!("its sector size ({lss}) makes no sense")));
    }
    if size == 0 || size % u64::from(lss) != 0 {
        return Err(bad("its disk size makes no sense"));
    }

    // The BAT.
    let ratio = (1u64 << 23) * u64::from(lss) / block;
    let blocks = size.div_ceil(block);
    let entries = if has_parent { blocks.div_ceil(ratio) * (ratio + 1) } else { blocks + (blocks - 1) / ratio };
    if entries > MAX_BAT_ENTRIES {
        return Err(Error::Unsupported(format!(
            "{name} has a block table of {entries} entries, more than Foundling reads ({MAX_BAT_ENTRIES})."
        )));
    }
    let have = entries.min(u64::from(bat_region.len) / 8);
    let raw = patched.read(bat_region.off, (have * 8) as usize, 0).map_err(|_| bad("its block table is cut short"))?;
    let bat: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
    if have < entries {
        ctx.note(format!("{name}: its block table is shorter than the disk; the end can't be read."));
    }
    let present = (0..blocks).filter(|i| bat.get((i + i / ratio) as usize).is_some_and(|e| e & 7 >= 6)).count();
    log::info!(
        "{name}: VHDX {}, {} ({blocks} blocks of {}, {present} stored), {lss}-byte sectors, log {}",
        if has_parent { "differencing" } else { "dynamic or fixed" },
        human(size),
        human(block),
        if header.log_guid == [0; 16] { "empty" } else { "replayed" }
    );

    let parent = if has_parent {
        let loc = locator.ok_or_else(|| bad("it's a differencing disk without a parent locator"))?;
        Some(open_parent(path, &loc, ctx)?)
    } else {
        None
    };
    let variant = if has_parent {
        "differencing"
    } else if leave_allocated {
        "fixed"
    } else {
        "dynamic"
    };
    ctx.chain.push(format!("{name}: {variant} VHDX, {}", human(size)));
    let map = VhdxMap {
        patched: Arc::new(patched),
        size,
        block,
        ratio,
        lss: u64::from(lss),
        bat,
        has_parent,
        bitmaps: Cache::new(4 << 20),
    };
    let disk = Disk { name: path.display().to_string(), len: size, sector: lss, files, map: Box::new(map), parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Vhdx, variant: variant.into() })
}

fn open_parent(path: &Path, loc: &[u8], ctx: &mut Ctx<'_>) -> Result<SharedSource, Error> {
    let name = display_name(path);
    if loc.get(..16) != Some(&VHDX_PARENT_LOCATOR_TYPE[..]) {
        return Err(Error::Unsupported(format!("{name} names its parent in a way Foundling doesn't know.")));
    }
    let n = (le16(loc, 18) as usize).min(MAX_LOCATOR_ENTRIES);
    let mut kv = Vec::new();
    for i in 0..n {
        let at = 20 + i * 12;
        let (ko, vo, kl, vl) = (
            le32(loc, at) as usize,
            le32(loc, at + 4) as usize,
            le16(loc, at + 8) as usize,
            le16(loc, at + 10) as usize,
        );
        let (Some(k), Some(v)) = (loc.get(ko..ko + kl), loc.get(vo..vo + vl)) else { continue };
        kv.push((utf16le(k), utf16le(v)));
    }
    let get = |k: &str| kv.iter().find(|(a, _)| a.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
    let names: Vec<String> =
        ["relative_path", "absolute_win32_path", "volume_path"].iter().filter_map(|k| get(k)).collect();
    log::info!("{name}: differencing VHDX; parent locator {kv:?}");
    let p = ctx.find(path, &names, "parent disk")?;
    let links: Vec<String> = ["parent_linkage", "parent_linkage2"]
        .iter()
        .filter_map(|k| get(k))
        .map(|s| s.trim().trim_matches(['{', '}']).to_ascii_lowercase())
        .collect();
    ctx.allowed(&p)?;
    if let Ok(pf) = FileSource::open(&p)
        && let Some(g) = data_write_guid(pf, &p)
        && !links.is_empty()
        && !links.contains(&guid_text(&g))
    {
        return Err(Error::Damaged(format!(
            "{} is next to {name}, but it isn't the parent disk {name} was made from (it has changed since, or it's \
             another disk).",
            display_name(&p)
        )));
    }
    ctx.open_parent(&p, Some(Format::Vhdx))
}

#[derive(Debug)]
struct VhdxMap {
    patched: Arc<Patched>,
    size: u64,
    block: u64,
    ratio: u64,
    lss: u64,
    bat: Vec<u64>,
    has_parent: bool,
    bitmaps: Cache,
}

impl VhdxMap {
    fn stored(&self, pos: u64, len: u64, guest: u64) -> Result<Piece, ReadError> {
        if self.patched.overlay.touches(pos, len) || pos + len > self.patched.files.len_of(0) {
            let data = self.patched.read(pos, len as usize, guest)?;
            return Ok(Piece::Bytes { data: data.into(), start: 0, len });
        }
        Ok(Piece::Stored { file: 0, pos, len })
    }
}

impl Map for VhdxMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = offset / self.block;
        let within = offset % self.block;
        let left = want.min(self.block - within).min(self.size - offset).min(64 * MIB);
        let absent = if self.has_parent { Piece::Parent(left) } else { Piece::Zero(left) };
        let Some(&e) = self.bat.get((i + i / self.ratio) as usize) else {
            return Err(damaged(offset, "this part of the disk is past the end of the VHDX block table"));
        };
        let at = (e >> 20) << 20;
        match e & 7 {
            0 => Ok(absent),
            1..=3 => Ok(Piece::Zero(left)),
            6 => self.stored(at + within, left, offset),
            7 if self.has_parent => {
                let chunk = i / self.ratio;
                let Some(&b) = self.bat.get((chunk * (self.ratio + 1) + self.ratio) as usize) else {
                    return Err(damaged(offset, "a VHDX sector bitmap is missing"));
                };
                if b & 7 != 6 {
                    return Err(damaged(offset, "a VHDX sector bitmap is missing"));
                }
                let spb = self.block / self.lss;
                let bits_at = ((b >> 20) << 20) + (i % self.ratio) * spb / 8;
                let bitmap = self
                    .bitmaps
                    .get_or(i, || self.patched.read(bits_at, spb.div_ceil(8) as usize, offset))
                    .map_err(|e| damaged(offset, format!("a VHDX sector bitmap can't be read: {e}")))?;
                let bit = |s: u64| bitmap.get((s / 8) as usize).is_some_and(|x| x & (1 << (s % 8)) != 0);
                let first = within / self.lss;
                let here = bit(first);
                let mut end = (first + 1) * self.lss;
                while end < within + left && bit(end / self.lss) == here {
                    end += self.lss;
                }
                let n = (end - within).min(left);
                if here { self.stored(at + within, n, offset) } else { Ok(Piece::Parent(n)) }
            }
            s => Err(damaged(offset, format!("a VHDX block table entry has an unknown state ({s})"))),
        }
    }
}

// ------------------------------------------------------------ the log

/// A logged write: file offset, the sector (or zeros), length.
type Write = (u64, Option<Box<[u8]>>, u64);

#[derive(Debug)]
struct Entry {
    start: u64,
    len: u64,
    tail: u64,
    seq: u64,
    flushed: u64,
    /// (file offset, data or zeros, length).
    writes: Vec<Write>,
}

fn ring(log: &[u8], at: u64, len: usize) -> Vec<u8> {
    let n = log.len() as u64;
    (0..len as u64).map(|i| log[((at + i) % n) as usize]).collect()
}

fn parse_entry(log: &[u8], start: u64, h: &Header) -> Option<Entry> {
    let n = log.len() as u64;
    let first = ring(log, start, LOG_SECTOR);
    if first.get(..4) != Some(b"loge") {
        return None;
    }
    let len = u64::from(le32(&first, 8));
    let tail = u64::from(le32(&first, 12));
    let seq = le64(&first, 16);
    let count = le32(&first, 24) as usize;
    if len < LOG_SECTOR as u64
        || !len.is_multiple_of(LOG_SECTOR as u64)
        || len > n
        || tail >= n
        || !tail.is_multiple_of(LOG_SECTOR as u64)
    {
        return None;
    }
    if seq == 0 || first[32..48] != h.log_guid || count > (MAX_LOG_BYTES / 32) as usize {
        return None;
    }
    let flushed = le64(&first, 48);
    let desc_sectors = (count + 2).div_ceil(128).max(1);
    let entry = ring(log, start, len as usize);
    if crc32c_zeroed(&entry, 4) != le32(&entry, 4) {
        return None;
    }
    let mut writes = Vec::with_capacity(count);
    let mut data_i = 0usize;
    for d in 0..count {
        let at = if d < 126 { 64 + d * 32 } else { LOG_SECTOR + (d - 126) * 32 };
        let raw = entry.get(at..at + 32)?;
        let off = le64(raw, 16);
        if le64(raw, 24) != seq || !off.is_multiple_of(LOG_SECTOR as u64) {
            return None;
        }
        match &raw[..4] {
            b"desc" => {
                let s_at = desc_sectors * LOG_SECTOR + data_i * LOG_SECTOR;
                let s = entry.get(s_at..s_at + LOG_SECTOR)?;
                let sseq = (u64::from(le32(s, 4)) << 32) | u64::from(le32(s, 4092));
                if s.get(..4) != Some(b"data") || sseq != seq {
                    return None;
                }
                let mut v = Vec::with_capacity(LOG_SECTOR);
                v.extend_from_slice(&raw[8..16]);
                v.extend_from_slice(&s[8..4092]);
                v.extend_from_slice(&raw[4..8]);
                writes.push((off, Some(v.into_boxed_slice()), LOG_SECTOR as u64));
                data_i += 1;
            }
            b"zero" => {
                let zl = le64(raw, 8);
                if zl == 0 || !zl.is_multiple_of(LOG_SECTOR as u64) || zl > MAX_LOG_BYTES {
                    return None;
                }
                writes.push((off, None, zl));
            }
            _ => return None,
        }
    }
    if (desc_sectors + data_i) * LOG_SECTOR != len as usize {
        return None;
    }
    Some(Entry { start, len, tail, seq, flushed, writes })
}

/// Find the log's active sequence and return its writes as an overlay.
fn replay_log(p: &Patched, h: &Header) -> Result<(Overlay, usize), String> {
    if h.log_len == 0 || !h.log_len.is_multiple_of(MIB) || !h.log_off.is_multiple_of(MIB) {
        return Err("its log is malformed".into());
    }
    if h.log_len > MAX_LOG_BYTES {
        return Err(format!("its log is bigger than the {} Foundling replays", human(MAX_LOG_BYTES)));
    }
    let log = p.read(h.log_off, h.log_len as usize, 0).map_err(|e| format!("its log can't be read: {e}"))?;
    let slots = h.log_len / LOG_SECTOR as u64;
    let entries: Vec<Option<Entry>> = (0..slots).map(|s| parse_entry(&log, s * LOG_SECTOR as u64, h)).collect();
    let mut best: Option<Vec<usize>> = None;
    let best_seq = |b: &Option<Vec<usize>>| {
        b.as_ref().and_then(|c| c.last()).and_then(|&i| entries[i].as_ref()).map_or(0, |e| e.seq)
    };
    for s in 0..slots as usize {
        let Some(first) = &entries[s] else { continue };
        let mut chain = vec![s];
        let mut pos = (first.start + first.len) % h.log_len;
        let mut seq = first.seq;
        while chain.len() < slots as usize {
            let i = (pos / LOG_SECTOR as u64) as usize;
            match &entries[i] {
                Some(e) if e.seq == seq + 1 && e.start == pos => {
                    chain.push(i);
                    seq = e.seq;
                    pos = (e.start + e.len) % h.log_len;
                }
                _ => break,
            }
            if pos == first.start {
                break;
            }
        }
        let Some(&head_i) = chain.last() else { continue };
        let Some(head) = &entries[head_i] else { continue };
        let Some(t) = chain.iter().position(|&i| entries[i].as_ref().is_some_and(|e| e.start == head.tail)) else {
            continue;
        };
        let active = chain[t..].to_vec();
        if head.seq > best_seq(&best) {
            best = Some(active);
        }
    }
    let active = best.ok_or("no complete set of changes was found in it")?;
    let mut overlay = Overlay::default();
    let mut n = 0usize;
    let file_len = p.files.len_of(0);
    for &i in &active {
        let Some(e) = &entries[i] else { continue };
        if e.flushed > file_len {
            return Err("the file is shorter than its log says it should be".into());
        }
        for (off, data, len) in &e.writes {
            n += 1;
            match data {
                Some(d) => {
                    overlay.sectors.insert(*off, Some(d.clone()));
                }
                None => {
                    for k in 0..len / LOG_SECTOR as u64 {
                        overlay.sectors.insert(off + k * LOG_SECTOR as u64, None);
                    }
                }
            }
        }
    }
    Ok((overlay, n))
}
