//! Expert Witness images: EnCase `.E01` (all versions), SMART `.s01`, and
//! EnCase 7 `.Ex01` (EWF2), with all their segments (`.E02`, …, `.EAA`, …).
//!
//! Adapted from binal (`src/formats/disk_image/ewf_content.rs`),
//! Copyright (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). Binal reads a segment into memory; here only the
//! section descriptors are read when opening, and chunk tables are loaded
//! (and cached) as reads need them, so a large image costs little memory.
//! The later segments are found by the standard naming, next to the first.
//!
//! Logical evidence files (`.L01`, `.Lx01`) hold copied files rather than a
//! disk, and are refused.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{adler32, bunzip2, human, inflate, le16, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

pub(crate) const SIGNATURE: &[u8; 8] = b"EVF\t\r\n\xff\0";
pub(crate) const SIGNATURE2: &[u8; 8] = b"EVF2\r\n\x81\0";
const DESC: u64 = 76;
const DESC2: u64 = 64;
/// binal's limits.
const MAX_SECTIONS: usize = 16_384;
const MAX_TABLE_ENTRIES: u64 = 1_048_576;
const MAX_CHUNK_BYTES: u64 = 64 << 20;
const MAX_METADATA_BYTES: usize = 16 << 20;
/// Most segments followed.
const MAX_SEGMENTS: u32 = 4096;

/// One chunk table: `count` chunks from `first`, entries at `entries` in
/// segment `seg`.
#[derive(Debug, Clone)]
struct Table {
    seg: usize,
    first: u64,
    count: u64,
    entries: u64,
    /// EWF1: offsets are relative to this. EWF2: unused.
    base: u64,
    /// EWF2: bytes per entry is 16 instead of 4.
    v2: bool,
}

/// The name of segment `n` (1-based) next to `first`: `.E01`…`.E99`,
/// `.EAA`…`.EZZ`, `.FAA`…; `.Ex01`…; `.s01`….
fn segment_path(first: &Path, n: u32) -> Option<PathBuf> {
    let ext = first.extension()?.to_str()?;
    let (prefix, upper) = match ext.len() {
        3 => (&ext[..1], ext.as_bytes()[0].is_ascii_uppercase()),
        4 => (&ext[..2], ext.as_bytes()[0].is_ascii_uppercase()),
        _ => return None,
    };
    let suffix = if n < 100 {
        format!("{n:02}")
    } else {
        let m = n - 100;
        let a = b'A' + (m / 26 % 26) as u8;
        let b = b'A' + (m % 26) as u8;
        let bump = (m / 676) as u8;
        if prefix.len() == 1 {
            let p = prefix.as_bytes()[0].to_ascii_uppercase() + bump;
            if p > b'Z' {
                return None;
            }
            let s = format!("{}{}{}", p as char, a as char, b as char);
            return Some(first.with_extension(if upper { s } else { s.to_ascii_lowercase() }));
        }
        if bump > 0 {
            return None;
        }
        let s = format!("{}{}", a as char, b as char);
        if upper { s } else { s.to_ascii_lowercase() }
    };
    Some(first.with_extension(format!("{prefix}{suffix}")))
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let mut sig = [0u8; 16];
    let n = file.len().min(16) as usize;
    file.read_at(0, &mut sig[..n])
        .map_err(|_| Error::Damaged(format!("{name} is an E01 image, but it's cut short.")))?;
    if sig.starts_with(b"LVF") || sig.starts_with(b"LEF2") {
        return Err(Error::Unsupported(format!(
            "{name} is a logical evidence file (L01): it holds copied files, not a whole disk, so there's nothing for \
             Foundling to search. Open it with the tool that made it."
        )));
    }
    let v2 = sig.starts_with(SIGNATURE2);
    let seg_no = if v2 { le32(&sig, 12) } else { u32::from(le16(&sig, 9)) };
    if seg_no != 1 {
        return Err(Error::Unsupported(format!(
            "{name} is segment {seg_no} of an E01 image. Open the first segment (ending in .E01 or .Ex01) instead."
        )));
    }
    let mut list: Vec<(PathBuf, FileSource)> = vec![(path.to_path_buf(), file)];
    let mut geo = Geometry::default();
    let mut tables: Vec<Table> = Vec::new();
    let mut bounds: Vec<Vec<u64>> = Vec::new();
    let mut next_chunk = 0u64;
    let mut n = 1u32;
    loop {
        let (p, f) = list.last().map(|(p, f)| (p.clone(), f)).ok_or_else(|| Error::Damaged(name.clone()))?;
        let seg = list.len() - 1;
        let last = if v2 {
            walk_v2(&p, f, seg, &mut geo, &mut tables, &mut next_chunk)?
        } else {
            walk_v1(&p, f, seg, &mut geo, &mut tables, &mut next_chunk, &mut bounds)?
        };
        if last {
            break;
        }
        n += 1;
        if n > MAX_SEGMENTS {
            return Err(Error::Unsupported(format!("{name} has more than {MAX_SEGMENTS} segments.")));
        }
        let next = segment_path(path, n)
            .ok_or_else(|| Error::Unsupported(format!("{name} continues in more segments than its naming allows.")))?;
        if !next.exists() {
            return Err(Error::Missing {
                what: name.clone(),
                missing: format!("its segment {}", display_name(&next)),
                dir: path.parent().map(|d| d.display().to_string()).unwrap_or_default(),
            });
        }
        let f = ctx.open_file(&next)?;
        list.push((next, f));
    }
    let bad = |m: &str| Error::Damaged(format!("{name} is an E01 image, but {m}."));
    if geo.bps == 0 || geo.spc == 0 || geo.sectors == 0 {
        return Err(bad("its media size is missing"));
    }
    let chunk = u64::from(geo.bps) * u64::from(geo.spc);
    if chunk > MAX_CHUNK_BYTES {
        return Err(Error::Unsupported(format!("{name} uses chunks larger than Foundling reads.")));
    }
    let size = geo.sectors * u64::from(geo.bps);
    let chunks = size.div_ceil(chunk);
    if next_chunk < chunks {
        ctx.note(format!(
            "{name}: its chunk tables cover {} of the {} disk; the rest can't be read.",
            human(next_chunk * chunk),
            human(size)
        ));
    }
    let variant = format!(
        "{}{}",
        if v2 {
            "Ex01"
        } else if geo.smart {
            "SMART"
        } else {
            "E01"
        },
        if list.len() > 1 { format!(", {} segments", list.len()) } else { String::new() }
    );
    log::info!(
        "{name}: EWF {variant}, {} ({} sectors of {}, {} chunks of {}, {} tables)",
        human(size),
        geo.sectors,
        geo.bps,
        chunks,
        human(chunk),
        tables.len()
    );
    ctx.chain.push(format!("{name}: {variant}, {}", human(size)));
    let files = Arc::new(Files::new(list));
    let map =
        EwfMap { files: files.clone(), size, chunk, tables, bounds, cache: Cache::new(32 << 20), bzip2: geo.bzip2 };
    let disk =
        Disk { name: path.display().to_string(), len: size, sector: geo.bps, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::Ewf, variant })
}

#[derive(Debug, Default)]
struct Geometry {
    bps: u32,
    spc: u32,
    sectors: u64,
    smart: bool,
    bzip2: bool,
}

/// Walk one EWF1 segment's sections. Returns whether it's the last.
fn walk_v1(
    path: &Path,
    f: &FileSource,
    seg: usize,
    geo: &mut Geometry,
    tables: &mut Vec<Table>,
    next_chunk: &mut u64,
    bounds: &mut Vec<Vec<u64>>,
) -> Result<bool, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is part of an E01 image, but {m}."));
    let mut at = 13u64;
    let mut starts = Vec::new();
    let mut last = None;
    for _ in 0..MAX_SECTIONS {
        let mut d = [0u8; DESC as usize];
        f.read_at(at, &mut d).map_err(|_| bad("it's cut short"))?;
        if adler32(&d[..72]) != le32(&d, 72) {
            return Err(bad(&format!("the section at {at} is damaged")));
        }
        let kind: String = d[..16].iter().take_while(|&&b| b != 0).map(|&b| b as char).collect();
        let next = le64(&d, 16);
        let size = le64(&d, 24);
        starts.push(at);
        match kind.as_str() {
            "volume" | "disk" | "data" if geo.bps == 0 => {
                let mut v = vec![0u8; (size.saturating_sub(DESC)).min(1052) as usize];
                f.read_at(at + DESC, &mut v).map_err(|_| bad("its volume section is cut short"))?;
                geo.spc = le32(&v, 8);
                geo.bps = le32(&v, 12);
                if v.len() >= 1052 {
                    geo.sectors = le64(&v, 16);
                    // Compression level byte 52; EnCase 7 can declare bzip2 elsewhere (not used for data).
                } else {
                    geo.smart = true;
                    geo.sectors = u64::from(le32(&v, 16));
                }
            }
            "table" => {
                let mut h = [0u8; 24];
                f.read_at(at + DESC, &mut h).map_err(|_| bad("a chunk table is cut short"))?;
                let count = u64::from(le32(&h, 0));
                if count > MAX_TABLE_ENTRIES {
                    return Err(bad("a chunk table is impossibly long"));
                }
                if adler32(&h[..20]) != le32(&h, 20) {
                    log::warn!("{name}: the chunk table at {at} has a bad checksum");
                }
                tables.push(Table {
                    seg,
                    first: *next_chunk,
                    count,
                    entries: at + DESC + 24,
                    base: le64(&h, 8),
                    v2: false,
                });
                *next_chunk += count;
            }
            "next" | "done" => {
                last = Some(kind == "done");
                starts.push(at + DESC);
                break;
            }
            _ => {}
        }
        if next <= at {
            // Some writers end with a section that points at itself.
            last = Some(true);
            break;
        }
        at = next;
    }
    starts.push(f.len());
    starts.sort_unstable();
    while bounds.len() <= seg {
        bounds.push(Vec::new());
    }
    bounds[seg] = starts;
    last.ok_or_else(|| bad("it has too many sections"))
}

/// Read a serialized EWF2 metadata section (UTF-16LE, maybe zlib).
fn v2_metadata(f: &FileSource, at: u64, len: u64, compressed: bool) -> Option<Vec<(String, String)>> {
    if len as usize > MAX_METADATA_BYTES {
        return None;
    }
    let mut raw = vec![0u8; len as usize];
    f.read_at(at, &mut raw).ok()?;
    let raw = if compressed { inflate(&raw, true, MAX_METADATA_BYTES).ok()? } else { raw };
    let text = crate::util::utf16le(raw.get(2..)?);
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    lines.next()?;
    lines.next()?;
    let keys: Vec<&str> = lines.next()?.split('\t').collect();
    let vals: Vec<&str> = lines.next()?.split('\t').collect();
    Some(keys.iter().zip(vals).map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

/// Walk one EWF2 segment's sections, from the end backwards.
fn walk_v2(
    path: &Path,
    f: &FileSource,
    seg: usize,
    geo: &mut Geometry,
    tables: &mut Vec<Table>,
    next_chunk: &mut u64,
) -> Result<bool, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is part of an Ex01 image, but {m}."));
    let mut h = [0u8; 32];
    f.read_at(0, &mut h).map_err(|_| bad("it's cut short"))?;
    let method = le16(&h, 10);
    if method > 2 {
        return Err(Error::Unsupported(format!("{name} uses a compression method Foundling doesn't know.")));
    }
    geo.bzip2 = method == 2;
    let mut at = f.len().checked_sub(DESC2).ok_or_else(|| bad("it's cut short"))?;
    let mut sections = Vec::new();
    let mut last = None;
    for _ in 0..MAX_SECTIONS {
        let mut d = [0u8; DESC2 as usize];
        f.read_at(at, &mut d).map_err(|_| bad("it's cut short"))?;
        if adler32(&d[..60]) != le32(&d, 60) {
            return Err(bad(&format!("the section at {at} is damaged")));
        }
        let kind = le32(&d, 0);
        let flags = le32(&d, 4);
        let prev = le64(&d, 8);
        let size = le64(&d, 16);
        let pad = u64::from(le32(&d, 28));
        if flags & 2 != 0 {
            return Err(Error::Unsupported(format!("{name} is encrypted, which Foundling can't open.")));
        }
        if last.is_none() {
            last = Some(match kind {
                15 => true,
                13 => false,
                _ => return Err(bad("its last section is missing; it may be cut short")),
            });
        }
        let start = at.checked_sub(size).ok_or_else(|| bad("a section is out of place"))?;
        sections.push((kind, start, size.saturating_sub(pad), size));
        if prev == 0 {
            break;
        }
        if prev >= at {
            return Err(bad("its sections loop"));
        }
        at = prev;
    }
    sections.reverse();
    for (kind, start, len, full) in sections {
        match kind {
            1 if geo.bps == 0 => {
                let m =
                    v2_metadata(f, start, len, method == 1).ok_or_else(|| bad("its device information is damaged"))?;
                let get = |k: &str| m.iter().find(|(a, _)| a == k).and_then(|(_, v)| v.trim().parse::<u64>().ok());
                geo.bps = get("bp").unwrap_or(512) as u32;
                geo.sectors = get("ts").unwrap_or(0);
            }
            2 if geo.spc == 0 => {
                let m = v2_metadata(f, start, len, method == 1).ok_or_else(|| bad("its case data is damaged"))?;
                let get = |k: &str| m.iter().find(|(a, _)| a == k).and_then(|(_, v)| v.trim().parse::<u64>().ok());
                geo.spc = get("sb").unwrap_or(64) as u32;
            }
            4 => {
                let mut t = [0u8; 20];
                f.read_at(start, &mut t).map_err(|_| bad("a chunk table is cut short"))?;
                let first = le64(&t, 0);
                let count = u64::from(le32(&t, 8));
                if count > MAX_TABLE_ENTRIES || adler32(&t[..16]) != le32(&t, 16) {
                    return Err(bad("a chunk table is damaged"));
                }
                if first != *next_chunk {
                    return Err(bad("its chunk tables are out of order"));
                }
                // libewf writes a 32-byte table header, older writers 20 bytes.
                let entries =
                    if full != 32 + count * 16 + 16 && len == 20 + count * 16 + 4 { start + 20 } else { start + 32 };
                tables.push(Table { seg, first, count, entries, base: 0, v2: true });
                *next_chunk += count;
            }
            _ => {}
        }
    }
    last.ok_or_else(|| bad("it has too many sections"))
}

#[derive(Debug)]
struct EwfMap {
    files: Arc<Files>,
    size: u64,
    chunk: u64,
    tables: Vec<Table>,
    /// EWF1: each segment's section starts (where a chunk's data must end).
    bounds: Vec<Vec<u64>>,
    cache: Cache,
    bzip2: bool,
}

const TABLE_KEY: u64 = 1 << 63;

impl EwfMap {
    fn entries(&self, ti: usize, t: &Table, guest: u64) -> Result<Arc<[u8]>, ReadError> {
        let width = if t.v2 { 16 } else { 4 };
        self.cache
            .get_or(TABLE_KEY | ti as u64, || self.files.read_vec(t.seg, t.entries, (t.count * width) as usize, guest))
    }

    fn decode(&self, c: u64, guest: u64) -> Result<Vec<u8>, ReadError> {
        let ti = self.tables.partition_point(|t| t.first + t.count <= c);
        let Some(t) = self.tables.get(ti) else {
            return Err(damaged(guest, "this chunk isn't in any E01 chunk table"));
        };
        let want = self.chunk.min(self.size - c * self.chunk) as usize;
        let e =
            self.entries(ti, t, guest).map_err(|e| damaged(guest, format!("an E01 chunk table can't be read: {e}")))?;
        let i = (c - t.first) as usize;
        let (pos, stored, compressed, checksummed) = if t.v2 {
            let at = i * 16;
            let (off, size, flags) = (le64(&e, at), u64::from(le32(&e, at + 8)), le32(&e, at + 12));
            if flags & 4 != 0 {
                // Pattern fill: the 8-byte pattern is the offset field.
                let p = off.to_le_bytes();
                return Ok((0..want).map(|k| p[k % 8]).collect());
            }
            (off, size, flags & 1 != 0, flags & 2 != 0)
        } else {
            let raw = le32(&e, i * 4);
            let off = t.base + u64::from(raw & 0x7FFF_FFFF);
            let end = if i + 1 < t.count as usize {
                t.base + u64::from(le32(&e, (i + 1) * 4) & 0x7FFF_FFFF)
            } else {
                let b = self.bounds.get(t.seg).map(Vec::as_slice).unwrap_or(&[]);
                b.iter().copied().find(|&s| s > off).unwrap_or(off + want as u64 + 4)
            };
            let compressed = raw & 0x8000_0000 != 0;
            let size = end.saturating_sub(off);
            (off, size, compressed, !compressed)
        };
        if stored == 0 || stored > MAX_CHUNK_BYTES + 4096 {
            return Err(damaged(guest, "an E01 chunk has an impossible size"));
        }
        if compressed {
            let data = self.files.read_vec(t.seg, pos, stored as usize, guest)?;
            let out = if self.bzip2 { bunzip2(&data, want) } else { inflate(&data, true, want) };
            return match out {
                Ok(v) if v.len() == want => Ok(v),
                Ok(v) => Err(damaged(guest, format!("an E01 chunk decodes to {} bytes, not {want}", v.len()))),
                Err(m) => Err(damaged(guest, format!("an E01 chunk is damaged: {m}"))),
            };
        }
        let mut data = self.files.read_vec(t.seg, pos, (want + 4).min(stored as usize).max(want), guest)?;
        if checksummed && data.len() == want + 4 && adler32(&data[..want]) != le32(&data, want) {
            return Err(damaged(guest, "an E01 chunk's checksum doesn't match: its data is damaged"));
        }
        data.truncate(want);
        Ok(data)
    }
}

impl Map for EwfMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let c = offset / self.chunk;
        let within = offset % self.chunk;
        let left = want.min(self.chunk - within).min(self.size - offset);
        let data = self.cache.get_or(c, || self.decode(c, offset))?;
        if (data.len() as u64) < within + left {
            return Err(damaged(offset, "an E01 chunk is shorter than it should be"));
        }
        Ok(Piece::Bytes { data, start: within as usize, len: left })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_names() {
        let p = Path::new("/x/card.E01");
        assert_eq!(segment_path(p, 2), Some(PathBuf::from("/x/card.E02")));
        assert_eq!(segment_path(p, 99), Some(PathBuf::from("/x/card.E99")));
        assert_eq!(segment_path(p, 100), Some(PathBuf::from("/x/card.EAA")));
        assert_eq!(segment_path(p, 101), Some(PathBuf::from("/x/card.EAB")));
        assert_eq!(segment_path(p, 776), Some(PathBuf::from("/x/card.FAA")));
        assert_eq!(segment_path(Path::new("a.Ex01"), 2), Some(PathBuf::from("a.Ex02")));
        assert_eq!(segment_path(Path::new("a.e01"), 100), Some(PathBuf::from("a.eaa")));
        assert_eq!(segment_path(Path::new("a.s01"), 3), Some(PathBuf::from("a.s03")));
    }
}
