//! Apple disk images (`.dmg`, UDIF): read-only, compressed (zlib `UDZO`,
//! bzip2 `UDBZ`, ADC `UDCO`, LZFSE `ULFO`, LZMA `ULMO`) and uncompressed
//! (`UDRO`, `UFBI`) images. Encrypted images are refused.
//!
//! Adapted from binal (`src/formats/disk_image/udif_content.rs` and
//! `udif_path.rs`), Copyright (c) 2026 the binal authors, used under the MIT
//! licence (see `docs/THIRD-PARTY.md`). Binal decodes the whole image;
//! here each chunk is decoded (and cached) when a read needs it.
//!
//! Layout (big-endian): a 512-byte `koly` trailer at the end points at the
//! data fork and an XML property list whose `blkx` entries each hold a
//! base64 `mish` block map: runs of sectors, each stored raw, compressed,
//! or as zeros.

use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use foundling_block::{BlockSource, FileSource, ReadError};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{be32, be64, bunzip2, human, inflate, unadc, unlzfse, unxz};
use crate::{Ctx, Error, Format, Layer, display_name};

const SECTOR: u64 = 512;
/// binal's limits.
const MAX_XML_BYTES: u64 = 16 << 20;
const MAX_RUN_INPUT: u64 = 64 << 20;
const MAX_RUN_OUTPUT: u64 = 64 << 20;
const MAX_RUNS: usize = 4 << 20;
const MISH_HEADER: usize = 204;
const RUN_SIZE: usize = 40;

const ZERO: u32 = 0;
const RAW: u32 = 1;
const IGNORE: u32 = 2;
const ADC: u32 = 0x8000_0004;
const ZLIB: u32 = 0x8000_0005;
const BZIP2: u32 = 0x8000_0006;
const LZFSE: u32 = 0x8000_0007;
const LZMA: u32 = 0x8000_0008;
const COMMENT: u32 = 0x7FFF_FFFE;
const END: u32 = 0xFFFF_FFFF;

#[derive(Debug, Clone, Copy)]
struct Run {
    /// Guest start and length in bytes.
    start: u64,
    len: u64,
    kind: u32,
    /// Stored bytes in the file.
    pos: u64,
    stored: u64,
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a DMG disk image, but {m}."));
    let len = file.len();
    let mut head = [0u8; 8];
    let _ = file.read_at(0, &mut head);
    let mut k = vec![0u8; 512];
    file.read_at(len.saturating_sub(512), &mut k).map_err(|_| bad("it's cut short"))?;
    if &head == b"encrcdsa" || &k[504..512] == b"cdsaencr" {
        return Err(Error::Unsupported(format!(
            "{name} is an encrypted disk image. Open it on a Mac with its password, then copy the files out (or make \
             an unencrypted copy with Disk Utility)."
        )));
    }
    if &k[..4] != b"koly" {
        return Err(bad("its trailer is missing"));
    }
    let data_fork = be64(&k, 24);
    let segments = be32(&k, 60);
    let xml_off = be64(&k, 216);
    let xml_len = be64(&k, 224);
    let sectors = be64(&k, 492);
    if segments > 1 {
        return Err(Error::Unsupported(format!(
            "{name} is the first of {segments} pieces of a segmented disk image (.dmgpart), which Foundling can't read \
             yet. Join it into one image with hdiutil first."
        )));
    }
    if xml_len == 0 {
        return Err(Error::Unsupported(format!("{name} is an old-style disk image without a block list.")));
    }
    if xml_len > MAX_XML_BYTES {
        return Err(Error::Unsupported(format!("{name}'s block list is larger than Foundling reads.")));
    }
    let mut xml = vec![0u8; xml_len as usize];
    file.read_at(xml_off, &mut xml).map_err(|_| bad("its block list is cut short"))?;
    let xml = String::from_utf8_lossy(&xml);
    let maps = blkx_data(&xml).ok_or_else(|| bad("its block list is damaged"))?;
    let mut runs = Vec::new();
    let mut kinds = std::collections::BTreeMap::<u32, u64>::new();
    for m in &maps {
        parse_mish(m, data_fork, len, &mut runs, &mut kinds).map_err(|e| bad(&e))?;
    }
    runs.sort_by_key(|r| r.start);
    // Overlaps would make the disk ambiguous.
    for w in runs.windows(2) {
        if w[0].start + w[0].len > w[1].start {
            return Err(bad("its block list has overlapping parts"));
        }
    }
    let size = if sectors > 0 { sectors * SECTOR } else { runs.last().map_or(0, |r| r.start + r.len) };
    if size == 0 {
        return Err(bad("it says the disk is empty"));
    }
    let main = [
        (ZLIB, "UDZO (zlib)"),
        (BZIP2, "UDBZ (bzip2)"),
        (LZFSE, "ULFO (LZFSE)"),
        (LZMA, "ULMO (LZMA)"),
        (ADC, "UDCO (ADC)"),
    ]
    .iter()
    .find(|(k, _)| kinds.contains_key(k))
    .map_or("UDRO (uncompressed)", |(_, n)| n);
    log::info!("{name}: DMG {main}, {} in {} runs ({kinds:x?})", human(size), runs.len());
    ctx.chain.push(format!("{name}: DMG {main}, {}", human(size)));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let map = UdifMap { size, runs, cache: Cache::new(64 << 20), files: files.clone() };
    let disk =
        Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::Dmg, variant: main.to_string() })
}

/// The base64 `Data` of each `blkx` entry.
fn blkx_data(xml: &str) -> Option<Vec<Vec<u8>>> {
    let k = xml.find("<key>blkx</key>")?;
    let rest = &xml[k..];
    let arr_end = rest.find("</array>")?;
    let rest = &rest[..arr_end];
    let mut out = Vec::new();
    let mut s = rest;
    while let Some(d) = s.find("<key>Data</key>") {
        s = &s[d..];
        let a = s.find("<data>")? + 6;
        let b = s[a..].find("</data>")? + a;
        let text: String = s[a..b].chars().filter(|c| !c.is_whitespace()).collect();
        out.push(base64::engine::general_purpose::STANDARD.decode(text).ok()?);
        s = &s[b..];
    }
    Some(out)
}

fn parse_mish(
    m: &[u8],
    data_fork: u64,
    file_len: u64,
    runs: &mut Vec<Run>,
    kinds: &mut std::collections::BTreeMap<u32, u64>,
) -> Result<(), String> {
    if m.len() < MISH_HEADER || &m[..4] != b"mish" {
        return Err("a block map is damaged".into());
    }
    let first = be64(m, 8);
    let count = be64(m, 16);
    let data_off = be64(m, 24);
    let n = be32(m, 200) as usize;
    if m.len() < MISH_HEADER + n * RUN_SIZE {
        return Err("a block map is cut short".into());
    }
    for i in 0..n {
        let r = &m[MISH_HEADER + i * RUN_SIZE..MISH_HEADER + (i + 1) * RUN_SIZE];
        let kind = be32(r, 0);
        let (s, c, off, stored) = (be64(r, 8), be64(r, 16), be64(r, 24), be64(r, 32));
        if kind == END {
            break;
        }
        if kind == COMMENT || c == 0 {
            continue;
        }
        if s.checked_add(c).is_none_or(|e| e > count) {
            return Err("a block map entry is out of range".into());
        }
        let (start, len) = ((first + s) * SECTOR, c * SECTOR);
        let pos = data_fork + data_off + off;
        match kind {
            ZERO | IGNORE => {}
            RAW | ADC | ZLIB | BZIP2 | LZFSE | LZMA => {
                if stored > MAX_RUN_INPUT || (kind != RAW && len > MAX_RUN_OUTPUT) {
                    return Err("a compressed part is larger than Foundling reads".into());
                }
                if pos.checked_add(stored).is_none_or(|e| e > file_len) {
                    return Err("a part lies past the end of the file, so it's cut short".into());
                }
                if kind == RAW && stored != len {
                    return Err("an uncompressed part has the wrong size".into());
                }
            }
            0x8000_0000..=0x8000_00FF => {
                return Err(format!("it uses a compression method Foundling doesn't know ({kind:#x})"));
            }
            _ => return Err(format!("its block map has an unknown entry type ({kind:#x})")),
        }
        *kinds.entry(kind).or_default() += 1;
        if runs.len() >= MAX_RUNS {
            return Err("its block map is longer than Foundling reads".into());
        }
        runs.push(Run { start, len, kind, pos, stored });
    }
    Ok(())
}

#[derive(Debug)]
struct UdifMap {
    files: Arc<Files>,
    size: u64,
    runs: Vec<Run>,
    cache: Cache,
}

impl Map for UdifMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = self.runs.partition_point(|r| r.start + r.len <= offset);
        let Some(r) = self.runs.get(i).filter(|r| r.start <= offset) else {
            // Not in any run: a gap the image leaves blank.
            let next = self.runs.get(i).map_or(self.size, |r| r.start);
            return Ok(Piece::Zero(want.min(next - offset).min(self.size - offset)));
        };
        let within = offset - r.start;
        let left = want.min(r.len - within);
        match r.kind {
            ZERO | IGNORE => Ok(Piece::Zero(left)),
            RAW => Ok(Piece::Stored { file: 0, pos: r.pos + within, len: left }),
            kind => {
                let data = self.cache.get_or(i as u64, || {
                    let input = self.files.read_vec(0, r.pos, r.stored as usize, offset)?;
                    let n = r.len as usize;
                    let out = match kind {
                        ZLIB => inflate(&input, true, n).and_then(|v| {
                            if v.len() == n { Ok(v) } else { Err(format!("decodes to {} bytes, not {n}", v.len())) }
                        }),
                        BZIP2 => bunzip2(&input, n),
                        ADC => unadc(&input, n),
                        LZFSE => unlzfse(&input, n),
                        _ => unxz(&input, n),
                    };
                    out.map_err(|m| damaged(offset, format!("a compressed part of the DMG is damaged: {m}")))
                })?;
                Ok(Piece::Bytes { data, start: within as usize, len: left })
            }
        }
    }
}
