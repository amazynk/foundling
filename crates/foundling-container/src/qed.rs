//! QEMU Enhanced Disk (`.qed`), with backing files.
//!
//! Adapted from binal (`src/formats/virtual_disk/qed_content.rs`),
//! Copyright (c) 2026 the binal authors, used under the MIT licence (see
//! `docs/THIRD-PARTY.md`). Unlike binal, the backing file is looked up next
//! to the image by the name it stores.
//!
//! Layout (little-endian): a header, an L1 table and L2 tables of `u64`
//! cluster offsets (`0` not allocated, `1` reads as zeros).

use std::path::Path;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource};

use crate::cache::Cache;
use crate::disk::{Disk, Files, Map, Piece, damaged};
use crate::util::{human, le32, le64};
use crate::{Ctx, Error, Format, Layer, display_name};

const FEATURE_BACKING: u64 = 1;
const FEATURE_NEED_CHECK: u64 = 2;
const FEATURE_RAW_BACKING: u64 = 4;
/// Largest table read (binal's limits are per table).
const MAX_TABLE_BYTES: u64 = 64 << 20;

pub(crate) fn open(path: &Path, file: FileSource, ctx: &mut Ctx<'_>) -> Result<Layer, Error> {
    let name = display_name(path);
    let bad = |m: &str| Error::Damaged(format!("{name} is a QED disk, but {m}."));
    let mut h = [0u8; 64];
    file.read_at(0, &mut h).map_err(|_| bad("its header is cut short"))?;
    let cluster = u64::from(le32(&h, 4));
    let table_clusters = u64::from(le32(&h, 8));
    let features = le64(&h, 16);
    let l1_off = le64(&h, 40);
    let size = le64(&h, 48);
    let (bf_off, bf_len) = (u64::from(le32(&h, 56)), u64::from(le32(&h, 60)));
    if !cluster.is_power_of_two() || !(4096..=64 << 20).contains(&cluster) {
        return Err(bad("its cluster size makes no sense"));
    }
    if !table_clusters.is_power_of_two() || !(1..=16).contains(&table_clusters) || size == 0 {
        return Err(bad("its geometry makes no sense"));
    }
    if features & !(FEATURE_BACKING | FEATURE_NEED_CHECK | FEATURE_RAW_BACKING) != 0 {
        return Err(Error::Unsupported(format!("{name} uses a QED feature Foundling doesn't know.")));
    }
    if features & FEATURE_NEED_CHECK != 0 {
        ctx.note(format!("{name} wasn't closed cleanly (QED \"needs check\"); its data is read as it is."));
    }
    let table_bytes = table_clusters * cluster;
    if table_bytes > MAX_TABLE_BYTES {
        return Err(Error::Unsupported(format!("{name}'s tables are larger than Foundling reads.")));
    }
    let entries = table_bytes / 8;
    if size.div_ceil(cluster).div_ceil(entries) > entries {
        return Err(bad("it says the disk is larger than its tables can hold"));
    }
    let mut raw = vec![0u8; table_bytes as usize];
    file.read_at(l1_off, &mut raw).map_err(|_| bad("its L1 table is cut short"))?;
    let l1: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
    let backing = if features & FEATURE_BACKING != 0 && bf_len > 0 && bf_len < 1024 {
        let mut b = vec![0u8; bf_len as usize];
        file.read_at(bf_off, &mut b).map_err(|_| bad("its backing file name is cut short"))?;
        Some(String::from_utf8_lossy(&b).into_owned())
    } else {
        None
    };
    log::info!("{name}: QED, {} ({} clusters), backing {backing:?}", human(size), human(cluster));
    let parent: Option<SharedSource> = match &backing {
        Some(b) => {
            let p = ctx.find(path, std::slice::from_ref(b), "backing file")?;
            Some(ctx.open_parent(&p, None)?)
        }
        None => None,
    };
    let variant = if backing.is_some() { "with a backing file" } else { "standalone" }.to_string();
    ctx.chain.push(format!("{name}: QED ({variant}), {}", human(size)));
    let files = Arc::new(Files::one(path.to_path_buf(), file));
    let map = QedMap {
        files: files.clone(),
        size,
        cluster,
        entries,
        l1,
        has_parent: parent.is_some(),
        cache: Cache::new(16 << 20),
    };
    let disk = Disk { name: path.display().to_string(), len: size, sector: 512, files, map: Box::new(map), parent };
    Ok(Layer { source: Arc::new(disk), format: Format::Qed, variant })
}

#[derive(Debug)]
struct QedMap {
    files: Arc<Files>,
    size: u64,
    cluster: u64,
    entries: u64,
    l1: Vec<u64>,
    has_parent: bool,
    cache: Cache,
}

impl Map for QedMap {
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError> {
        let c = offset / self.cluster;
        let within = offset % self.cluster;
        let left = want.min(self.cluster - within).min(self.size - offset);
        let absent = if self.has_parent { Piece::Parent(left) } else { Piece::Zero(left) };
        let l2_off = self.l1.get((c / self.entries) as usize).copied().unwrap_or(0);
        if l2_off == 0 {
            return Ok(absent);
        }
        let l2 = self
            .cache
            .get_or(l2_off, || self.files.read_vec(0, l2_off, (self.entries * 8) as usize, offset))
            .map_err(|e| damaged(offset, format!("a QED L2 table can't be read: {e}")))?;
        Ok(match le64(&l2, ((c % self.entries) * 8) as usize) {
            0 => absent,
            1 => Piece::Zero(left),
            at => Piece::Stored { file: 0, pos: at + within, len: left },
        })
    }
}
