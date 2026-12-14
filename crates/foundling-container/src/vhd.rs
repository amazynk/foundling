//! Microsoft VHD (Virtual PC, Hyper-V generation 1): fixed, dynamic and
//! differencing disks.
//!
//! Adapted from binal (`src/formats/virtual_disk/vhd_reader.rs`),
//! Copyright (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). Unlike binal, the parent is looked up next to
//! the child by the names its locators store.
//!
//! Layout: a 512-byte big-endian footer (`conectix`) at the end (and, for
//! dynamic disks, a copy at the start); dynamic disks add a `cxsparse`
//! header, a block allocation table (BAT) of sector numbers, and blocks that
//! each start with a sector bitmap (most significant bit first; a set bit
//! means "stored here", a clear one means "the parent's", or zeros).

use std::path::Path;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{be32, be64, human, utf16be, utf16le};
use crate::{Ctx, Error, Format, Layer, display_name};

/// Largest BAT read into memory: 16 Mi entries (32 TiB of 2 MiB blocks).
const MAX_BAT_ENTRIES: u64 = 16 << 20;
/// Parent locator text read at most.
const MAX_LOCATOR_BYTES: u32 = 64 * 1024;

const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const DIFFERENCING: u32 = 4;

/// One's-complement sum of the bytes, with the checksum field at `at` skipped.
fn checksum(b: &[u8], at: usize) -> u32 {
    let sum = b.iter().enumerate().filter(|(i, _)| !(at..at + 4).contains(i)).map(|(_, &x)| u32::from(x)).sum::<u32>();
    !sum
}

/// The footer's disk UUID, for checking a parent.
fn footer_uuid(f: &FileSource) -> Option<[u8; 16]> {
    let len = f.len();
    let mut b = [0u8; 512];
    for at in [len.checked_sub(512)?, 0] {
        if f.read_at(at, &mut b).is_ok() && &b[..8] == b"conectix" {
            return b[68..84].try_into().ok();
        }
    }
    None
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let len = file.len();
    let damaged_err = |m: &str| Error::Damaged(format!("{name} is a VHD disk, but {m}."));
    // The footer at the end; a dynamic disk's copy at the start stands in for it.
    let mut footer = None;
    for at in [len.saturating_sub(512), 0] {
        let mut b = vec![0u8; 512];
        if len >= 512 && file.read_at(at, &mut b).is_ok() && &b[..8] == b"conectix" {
            if checksum(&b, 64) == be32(&b, 64) {
                footer = Some((at, b));
                break;
            }
            log::warn!("{name}: VHD footer at {at} has a bad checksum");
            footer.get_or_insert((at, b));
        }
    }
    let Some((footer_at, f)) = footer else { return Err(damaged_err("its footer is missing")) };
    if checksum(&f, 64) != be32(&f, 64) {
        ctx.note(format!("{name}: the VHD footer's checksum doesn't match; reading it anyway."));
    }
    let disk_type = be32(&f, 60);
    let size = be64(&f, 48);
    if size == 0 {
        return Err(damaged_err("it says the disk is empty"));
    }
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let (variant, map, parent): (&str, Box<dyn Map>, Option<SharedSource>) = match disk_type {
        FIXED => {
            // The data is the file itself, minus the footer.
            let data_end = if footer_at == 0 { len } else { footer_at };
            if data_end < size {
                ctx.note(format!(
                    "{name} is {} shorter than the disk it holds; the missing end can't be read.",
                    human(size - data_end)
                ));
            }
            ("fixed", Box::new(FixedMap { size }), None)
        }
        DYNAMIC | DIFFERENCING => {
            let dyn_off = be64(&f, 16);
            let h = files.read_vec(0, dyn_off, 1024, 0).map_err(|_| damaged_err("its dynamic header is missing"))?;
            if &h[..8] != b"cxsparse" {
                return Err(damaged_err("its dynamic header is damaged"));
            }
            if checksum(&h, 36) != be32(&h, 36) {
                ctx.note(format!("{name}: the VHD dynamic header's checksum doesn't match; reading it anyway."));
            }
            let table = be64(&h, 16);
            let entries = u64::from(be32(&h, 28));
            let block = u64::from(be32(&h, 32));
            if !block.is_power_of_two() || !(512..=(256 << 20)).contains(&block) {
                return Err(damaged_err(&format!("its block size ({block}) makes no sense")));
            }
            let needed = size.div_ceil(block);
            if entries > MAX_BAT_ENTRIES {
                return Err(Error::Unsupported(format!(
                    "{name} has a block table of {entries} entries, more than Foundling reads ({MAX_BAT_ENTRIES})."
                )));
            }
            if entries < needed {
                ctx.note(format!(
                    "{name}: the block table covers {} of the {} disk; the rest can't be read.",
                    human(entries * block),
                    human(size)
                ));
            }
            let raw = files
                .read_vec(0, table, (entries * 4) as usize, 0)
                .map_err(|_| damaged_err("its block table is cut short"))?;
            let bat: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| u32::from_be_bytes(*c)).collect();
            let allocated = bat.iter().filter(|&&e| e != u32::MAX).count();
            let sectors = block / 512;
            let bitmap = sectors.div_ceil(8).div_ceil(512) * 512;
            let diff = disk_type == DIFFERENCING;
            log::info!(
                "{name}: VHD {} disk, {} ({} blocks of {}, {allocated} stored), BAT at {table}",
                if diff { "differencing" } else { "dynamic" },
                human(size),
                needed,
                human(block)
            );
            let parent = if diff { Some(open_parent(path, &h, &files, ctx)?) } else { None };
            let map = DynamicMap { files: files.clone(), size, block, bitmap, bat, diff, bitmaps: Cache::new(4 << 20) };
            (if diff { "differencing" } else { "dynamic" }, Box::new(map), parent)
        }
        t => return Err(Error::Unsupported(format!("{name} is a VHD disk of a kind Foundling doesn't know ({t})."))),
    };
    ctx.chain.push(format!("{name}: {variant} VHD, {}", human(size)));
    let disk = Disk { name: path.display().to_string(), len: size, sector: 512, files, map, parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Vhd, variant: variant.into() })
}

/// The names a differencing disk stores for its parent, best first.
fn parent_names(h: &[u8], files: &Files) -> Vec<String> {
    let mut by_kind: Vec<(u8, String)> = Vec::new();
    for i in 0..8 {
        let e = &h[576 + i * 24..576 + (i + 1) * 24];
        let code = &e[..4];
        let len = be32(e, 8).min(MAX_LOCATOR_BYTES);
        let off = be64(e, 16);
        if len == 0 || code == [0; 4] {
            continue;
        }
        let Ok(data) = files.read_vec(0, off, len as usize, 0) else { continue };
        let (rank, text) = match code {
            b"W2ru" => (0, utf16le(&data)),
            b"W2ku" => (1, utf16le(&data)),
            b"MacX" => (2, String::from_utf8_lossy(&data).trim_end_matches('\0').replace("%20", " ")),
            b"Wi2r" => (3, String::from_utf8_lossy(&data).trim_end_matches('\0').to_string()),
            b"Wi2k" => (4, String::from_utf8_lossy(&data).trim_end_matches('\0').to_string()),
            _ => continue,
        };
        by_kind.push((rank, text));
    }
    by_kind.sort();
    let mut names: Vec<String> = by_kind.into_iter().map(|(_, t)| t).collect();
    names.push(utf16be(&h[64..576]));
    names.retain(|n| !n.trim().is_empty());
    names
}

fn open_parent(path: &Path, h: &[u8], files: &Files, ctx: &mut Ctx<'_>) -> Result<SharedSource, Error> {
    let names = parent_names(h, files);
    log::info!("{}: differencing VHD; parent names stored: {names:?}", display_name(path));
    let p = ctx.find(path, &names, "parent disk")?;
    let want: [u8; 16] = h[40..56].try_into().unwrap_or([0; 16]);
    ctx.allowed(&p)?;
    if let Ok(pf) = FileSource::open(&p)
        && let Some(got) = footer_uuid(&pf)
        && got != want
        && want != [0; 16]
    {
        return Err(Error::Damaged(format!(
            "{} is next to {}, but it isn't the parent disk {} was made from (their IDs differ).",
            display_name(&p),
            display_name(path),
            display_name(path)
        )));
    }
    ctx.open_parent(&p, Some(Format::Vhd))
}

#[derive(Debug)]
struct FixedMap {
    size: u64,
}

impl Map for FixedMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        Ok(Piece::Stored { file: 0, pos: offset, len: want.min(self.size - offset) })
    }
}

#[derive(Debug)]
struct DynamicMap {
    files: Arc<Files>,
    size: u64,
    block: u64,
    /// Bytes of sector bitmap at the start of each block.
    bitmap: u64,
    bat: Vec<u32>,
    diff: bool,
    bitmaps: Cache,
}

impl Map for DynamicMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let index = offset / self.block;
        let within = offset % self.block;
        let left = want.min(self.block - within).min(self.size - offset);
        let absent = if self.diff { Piece::Parent(left) } else { Piece::Zero(left) };
        let Some(&entry) = self.bat.get(index as usize) else {
            return Err(damaged(offset, "this part of the disk is past the end of the VHD's block table"));
        };
        if entry == u32::MAX {
            return Ok(absent);
        }
        let start = u64::from(entry) * 512;
        let bitmap = self
            .bitmaps
            .get_or(index, || self.files.read_vec(0, start, self.bitmap as usize, offset))
            .map_err(|e| damaged(offset, format!("the VHD block's sector bitmap can't be read: {e}")))?;
        // Run of sectors with the same bit, from `within`.
        let bit = |s: u64| bitmap.get((s / 8) as usize).is_some_and(|b| b & (0x80 >> (s % 8)) != 0);
        let first = within / 512;
        let present = bit(first);
        let mut end = (first + 1) * 512;
        while end < within + left && bit(end / 512) == present {
            end += 512;
        }
        let n = (end - within).min(left);
        if present {
            Ok(Piece::Stored { file: 0, pos: start + self.bitmap + within, len: n })
        } else if self.diff {
            Ok(Piece::Parent(n))
        } else {
            Ok(Piece::Zero(n))
        }
    }
}
