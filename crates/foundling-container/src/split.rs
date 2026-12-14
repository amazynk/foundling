//! Raw images split into numbered pieces: `disk.001`, `disk.002`, … (also
//! `.000` first, and `disk.img.001`). Opening the first piece finds the
//! rest next to it; the pieces are read as one disk.
//!
//! Adapted from binal (`src/core/segmented_raw_reader.rs`), Copyright (c)
//! 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). Binal takes an explicit list; here the pieces are
//! found by name, in order, until one is missing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError};

use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::human;
use crate::{Ctx, Error, Format, Layer, display_name};

/// binal's limit.
const MAX_SEGMENTS: usize = 1024;

/// The number in a piece's extension, and its width (`001` → 1, 3).
fn number(p: &Path) -> Option<(u32, usize)> {
    let ext = p.extension()?.to_str()?;
    if !(2..=4).contains(&ext.len()) || !ext.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((ext.parse().ok()?, ext.len()))
}

fn piece_path(first: &Path, n: u32, width: usize) -> PathBuf {
    first.with_extension(format!("{n:0width$}"))
}

/// The first piece of a split image: `.000` or `.001` with a next piece.
pub(crate) fn is_split(p: &Path) -> bool {
    match number(p) {
        Some((n @ (0 | 1), w)) => piece_path(p, n + 1, w).is_file(),
        _ => false,
    }
}

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let (first, width) = number(path).ok_or_else(|| Error::Damaged(name.clone()))?;
    let mut list = vec![(path.to_path_buf(), file)];
    let mut n = first + 1;
    loop {
        let p = piece_path(path, n, width);
        if !p.is_file() {
            break;
        }
        if list.len() >= MAX_SEGMENTS {
            return Err(Error::Unsupported(format!("{name} is split into more than {MAX_SEGMENTS} pieces.")));
        }
        let f = ctx.open_file(&p)?;
        list.push((p, f));
        n += 1;
    }
    let mut starts = Vec::with_capacity(list.len());
    let mut total = 0u64;
    for (p, f) in &list {
        if f.len() == 0 {
            return Err(Error::Damaged(format!(
                "{} is empty, so the split image {name} is incomplete.",
                display_name(p)
            )));
        }
        starts.push(total);
        total += f.len();
    }
    // Pieces are normally the same size; a short one in the middle means
    // something is missing.
    if let Some(first_len) = list.first().map(|(_, f)| f.len())
        && list.iter().rev().skip(1).any(|(_, f)| f.len() != first_len)
    {
        ctx.note(format!("{name}: the pieces of this split image aren't all the same size; one may be incomplete."));
    }
    let variant = format!("{} pieces", list.len());
    log::info!("{name}: split raw image, {} in {variant}", human(total));
    ctx.chain.push(format!("{name}: split raw image ({variant}), {}", human(total)));
    let files = Arc::new(Files::new(list));
    let map = SplitMap { starts, total };
    let disk =
        Disk { name: path.display().to_string(), len: total, sector: 512, files, map: Box::new(map), parent: None };
    Ok(Layer { source: Arc::new(disk), format: Format::SplitRaw, variant })
}

#[derive(Debug)]
struct SplitMap {
    starts: Vec<u64>,
    total: u64,
}

impl Map for SplitMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let i = self.starts.partition_point(|&s| s <= offset).saturating_sub(1);
        let start = *self.starts.get(i).ok_or_else(|| damaged(offset, "no piece holds this part"))?;
        let end = self.starts.get(i + 1).copied().unwrap_or(self.total);
        Ok(Piece::Stored { file: i, pos: offset - start, len: want.min(end - offset) })
    }
}
