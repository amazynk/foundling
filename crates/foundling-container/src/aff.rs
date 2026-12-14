//! The original Advanced Forensic Format (AFF 1.x, `AFF10`): single `.aff`
//! files, `.afd` folders of `.aff` pieces, and `.afm` metadata next to raw
//! split pieces. Pages are stored raw, zlib, bzip2, LZMA, or as a zero run.
//!
//! Adapted from binal (`src/formats/forensics/aff.rs`, `aff_afd.rs` and
//! `aff_afm.rs`), Copyright (c) 2026 the binal authors, used under the MIT
//! licence (see `docs/THIRD-PARTY.md`). Binal reads the members into memory;
//! here only segment headers are read when opening and each page is decoded
//! when needed. Per-page digests (`pageN_md5` …) and signatures aren't
//! checked here; encrypted images are refused.
//!
//! Segment: `AFF\0`, name length, data length, argument (all big-endian),
//! name, data, then `ATT\0` and the segment's total length.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{be32, bunzip2, human, inflate};
use crate::{Ctx, Error, Format, Layer, display_name};

pub(crate) const MAGIC: &[u8; 8] = b"AFF10\r\n\0";
/// binal's limits.
const MAX_SEGMENTS: usize = 1_000_000;
const MAX_NAME: u32 = 4096;
const MAX_PAGE: u64 = 64 << 20;
const MAX_META: u32 = 1 << 20;
const MAX_MEMBERS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Page {
    file: usize,
    pos: u64,
    len: u32,
    arg: u32,
}

#[derive(Debug, Default)]
struct Parsed {
    pages: BTreeMap<u64, Page>,
    image_size: Option<u64>,
    page_size: Option<u64>,
    afm_ext: Option<String>,
    encrypted: bool,
}

/// Whether `dir` is an `.afd` folder.
pub(crate) fn is_afd(dir: &Path) -> bool {
    dir.extension().is_some_and(|e| e.eq_ignore_ascii_case("afd")) && dir.join("file_000.aff").is_file()
}

fn scan(f: &FileSource, file: usize, name: &str, out: &mut Parsed) -> Result<(), Error> {
    let bad = |m: &str| Error::Damaged(format!("{name} is an AFF image, but {m}."));
    let mut magic = [0u8; 8];
    f.read_at(0, &mut magic).map_err(|_| bad("it's cut short"))?;
    if &magic != MAGIC {
        return Err(bad("its signature is missing"));
    }
    let len = f.len();
    let mut at = 8u64;
    let mut n = 0usize;
    while at + 16 <= len {
        n += 1;
        if n > MAX_SEGMENTS {
            return Err(Error::Unsupported(format!("{name} has more segments than Foundling reads.")));
        }
        let mut h = [0u8; 16];
        f.read_at(at, &mut h).map_err(|_| bad("a segment is cut short"))?;
        if &h[..4] != b"AFF\0" {
            return Err(bad(&format!("the segment at {at} is damaged")));
        }
        let (nl, dl, arg) = (be32(&h, 4), be32(&h, 8), be32(&h, 12));
        if nl > MAX_NAME {
            return Err(bad("a segment name is too long"));
        }
        let mut nm = vec![0u8; nl as usize];
        f.read_at(at + 16, &mut nm).map_err(|_| bad("a segment is cut short"))?;
        let seg = String::from_utf8_lossy(&nm).into_owned();
        let data = at + 16 + u64::from(nl);
        let end = data + u64::from(dl) + 8;
        if end > len {
            return Err(bad("its last segment is cut short"));
        }
        let small = |f: &FileSource| -> Result<Vec<u8>, Error> {
            if dl > MAX_META {
                return Err(bad("a metadata segment is too large"));
            }
            let mut v = vec![0u8; dl as usize];
            f.read_at(data, &mut v).map_err(|_| bad("a segment is cut short"))?;
            Ok(v)
        };
        let page_no = seg.strip_prefix("page").or_else(|| seg.strip_prefix("seg"));
        match seg.as_str() {
            "imagesize" => {
                let v = small(f)?;
                out.image_size = Some(match (arg, v.len()) {
                    // Two network-order words, low word first (AFFLIB).
                    (2, 8) => (u64::from(be32(&v, 4)) << 32) | u64::from(be32(&v, 0)),
                    (0, 4) => u64::from(be32(&v, 0)),
                    _ => return Err(bad("its image size is in a form Foundling doesn't know")),
                });
            }
            "pagesize" | "segsize" => out.page_size = Some(u64::from(arg)),
            "raw_image_file_extension" => {
                out.afm_ext = Some(String::from_utf8_lossy(&small(f)?).trim_end_matches('\0').into())
            }
            s if s.starts_with("affkey") || s.ends_with("/aes256") => out.encrypted = true,
            _ => {
                if let Some(num) = page_no.filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                    && let Ok(i) = num.parse::<u64>()
                {
                    if u64::from(dl) > MAX_PAGE {
                        return Err(bad("a page is larger than Foundling reads"));
                    }
                    out.pages.insert(i, Page { file, pos: data, len: dl, arg });
                }
            }
        }
        at = end;
    }
    Ok(())
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let mut p = Parsed::default();
    scan(&file, 0, &name, &mut p)?;
    if let Some(ext) = p.afm_ext.clone() {
        return open_afm(path, &ext, &p, ctx);
    }
    finish(path, vec![(path.to_path_buf(), file)], p, "aff", ctx)
}

/// An `.afd` folder: every `file_NNN.aff` in it.
pub(crate) fn open_afd(dir: &Path, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let mut list = Vec::new();
    let mut p = Parsed::default();
    for i in 0..MAX_MEMBERS {
        let m = dir.join(format!("file_{i:03}.aff"));
        if !m.is_file() {
            break;
        }
        let f = ctx.open_file(&m)?;
        scan(&f, list.len(), &display_name(&m), &mut p)?;
        list.push((m, f));
    }
    let variant = format!("afd, {} pieces", list.len());
    finish(dir, list, p, &variant, ctx)
}

fn finish(
    path: &Path,
    list: Vec<(PathBuf, FileSource)>,
    p: Parsed,
    variant: &str,
    ctx: &mut Ctx<'_>,
) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is an AFF image, but {m}."));
    if p.encrypted {
        return Err(Error::Unsupported(format!("{name} is an encrypted AFF image, which Foundling can't open.")));
    }
    let page = p.page_size.filter(|&s| s > 0 && s <= MAX_PAGE).ok_or_else(|| bad("its page size is missing"))?;
    let size = p.image_size.ok_or_else(|| bad("its image size is missing"))?;
    let have = p.pages.len() as u64;
    if have < size.div_ceil(page) {
        ctx.note(format!(
            "{name}: {} of its {} pages are missing; those parts can't be read.",
            size.div_ceil(page) - have,
            size.div_ceil(page)
        ));
    }
    log::info!("{name}: AFF ({variant}), {} in {have} pages of {}", human(size), human(page));
    ctx.chain.push(format!("{name}: AFF ({variant}), {}", human(size)));
    let files = Arc::new(Files::new(list));
    let map = AffMap { files: files.clone(), size, page, pages: p.pages, cache: Cache::new(32 << 20) };
    let disk =
        Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::Aff, variant: variant.into() })
}

/// `.afm`: the data is raw, in `name.000`, `name.001`, … (the extension it names first).
fn open_afm(path: &Path, ext: &str, p: &Parsed, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let size = p
        .image_size
        .ok_or_else(|| Error::Damaged(format!("{name} is AFF metadata, but its image size is missing.")))?;
    let width = ext.len();
    let mut n: u64 = ext
        .parse()
        .map_err(|_| Error::Unsupported(format!("{name} names its raw pieces in a way Foundling doesn't know.")))?;
    let mut list = Vec::new();
    let mut total = 0u64;
    while total < size && list.len() < MAX_MEMBERS {
        let piece = path.with_extension(format!("{n:0width$}"));
        if !piece.is_file() {
            return Err(Error::Missing {
                what: name.clone(),
                missing: format!("its raw piece {}", display_name(&piece)),
                dir: path.parent().map(|d| d.display().to_string()).unwrap_or_default(),
            });
        }
        let f = ctx.open_file(&piece)?;
        total += f.len();
        list.push((piece, f));
        n += 1;
    }
    let starts: Vec<u64> = list
        .iter()
        .scan(0u64, |s, (_, f)| {
            let a = *s;
            *s += f.len();
            Some(a)
        })
        .collect();
    let variant = format!("afm, {} raw pieces", list.len());
    log::info!("{name}: AFF metadata over raw pieces, {}", human(size));
    ctx.chain.push(format!("{name}: AFF ({variant}), {}", human(size)));
    let files = Arc::new(Files::new(list));
    let map = RawMap { starts, size: size.min(total) };
    let disk = Disk {
        name: path.display().to_string(),
        len: size.min(total),
        sector: 512,
        files,
        map: Box::new(map),
        parent: None,
    };
    Ok(Layer { source: Arc::new(disk), format: Format::Aff, variant })
}

#[derive(Debug)]
struct RawMap {
    starts: Vec<u64>,
    size: u64,
}

impl Map for RawMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = self.starts.partition_point(|&s| s <= offset).saturating_sub(1);
        let end = self.starts.get(i + 1).copied().unwrap_or(self.size);
        Ok(Piece::Stored { file: i, pos: offset - self.starts[i], len: want.min(end - offset) })
    }
}

#[derive(Debug)]
struct AffMap {
    files: Arc<Files>,
    size: u64,
    page: u64,
    pages: BTreeMap<u64, Page>,
    cache: Cache,
}

impl Map for AffMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = offset / self.page;
        let within = offset % self.page;
        let left = want.min(self.page - within).min(self.size - offset);
        let expected = self.page.min(self.size - i * self.page) as usize;
        let Some(pg) = self.pages.get(&i).copied() else {
            return Err(damaged(offset, format!("page {i} of the AFF image is missing")));
        };
        let data = self.cache.get_or(i, || {
            let raw = self.files.read_vec(pg.file, pg.pos, pg.len as usize, offset)?;
            let compressed = pg.arg & 1 != 0;
            let out = match (pg.arg & 0xF0, compressed) {
                (0, false) => Ok(raw),
                (0, true) => inflate(&raw, true, expected),
                (0x10, true) => bunzip2(&raw, expected),
                (0x20, true) => unlzma_alone(&raw, expected),
                (0x30, true) if raw.len() == 4 && be32(&raw, 0) as usize == expected => Ok(vec![0; expected]),
                _ => Err(format!("it uses a page encoding Foundling doesn't know ({:#x})", pg.arg)),
            };
            match out {
                Ok(v) if v.len() == expected => Ok(v),
                Ok(v) => Err(damaged(offset, format!("AFF page {i} holds {} bytes, not {expected}", v.len()))),
                Err(m) => Err(damaged(offset, format!("AFF page {i} is damaged: {m}"))),
            }
        })?;
        Ok(Piece::Bytes { data, start: within as usize, len: left })
    }
}

/// LZMA "alone" streams (5 property bytes, 8-byte size), as AFFLIB writes them.
fn unlzma_alone(input: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    let r =
        lzma_rust2::LzmaReader::new_mem_limit(input, 256 << 20, None).map_err(|e| format!("bad LZMA header ({e})"))?;
    let mut out = Vec::with_capacity(expected);
    r.take(expected as u64 + 1).read_to_end(&mut out).map_err(|e| format!("the LZMA data is damaged ({e})"))?;
    Ok(out)
}
