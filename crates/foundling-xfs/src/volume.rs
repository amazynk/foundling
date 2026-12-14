//! Opening an XFS volume: superblock and the allocation groups' free space.

use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicU64, Ordering};

use foundling_block::diag::Rejection;
use foundling_block::{BlockSource, SharedSource, read_tolerant};
use foundling_core::Listing;

use crate::btree::{Short, walk_short};
use crate::rt::{self, Geometry, Missing, Rt};
use crate::sb::{self, Superblock};
use crate::{be32, crc, scan};

/// Why a volume couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no usable XFS superblock ({0})")]
    NoSuperblock(Rejection),
}

impl OpenError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NoSuperblock(r) => r.clone(),
        }
    }
}

/// A summary of the volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub label: Option<String>,
    /// 4 or 5.
    pub version: u8,
    pub size_bytes: u64,
    pub block_size: u64,
    pub block_count: u64,
    pub ag_count: u32,
    /// The primary superblock was damaged; a copy in a later group is used.
    pub from_secondary: bool,
    /// Bytes of metadata that couldn't be read.
    pub unreadable_metadata_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Also search free space for inodes of chunks that were freed whole.
    /// It reads the whole free space, so it's the slow part.
    pub orphan_scan: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { orphan_scan: true }
    }
}

/// Progress reports during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    ReadingInodes { done: u64, total: u64 },
    ReadingFolders { folders: u64 },
    OrphanScan { done_blocks: u64, total_blocks: u64 },
}

/// What [`probe_detailed`] found.
#[derive(Debug, Clone)]
pub struct Probe {
    pub sb: Superblock,
    pub from_secondary: bool,
    /// Allocation group 0's free-space and inode headers have their magic.
    pub ag_headers_ok: bool,
    /// Bytes from the start the volume takes in the source: its data
    /// device, and its realtime device when that follows (see
    /// [`crate::multi`]).
    pub span: u64,
    pub notes: Vec<String>,
}

/// What can be told of a volume's realtime device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Realtime {
    /// The volume has none.
    None,
    /// Its realtime groups are read from the device found at `offset` in
    /// the source.
    Here { offset: u64, groups: u32 },
    /// Files on it can't be read; the reason is given with each.
    Unreadable { reason: &'static str },
}

/// Whether an XFS volume starts at `offset`.
pub fn probe_detailed(src: &dyn BlockSource, offset: u64) -> Result<Probe, Rejection> {
    let (sb, from_secondary) = sb::read_any(src, offset)?;
    let mut notes = Vec::new();
    if from_secondary {
        notes.push("the main superblock is damaged; a copy from a later allocation group is used".into());
    }
    let mut span = sb.volume_bytes();
    match Geometry::of(&sb) {
        Ok(None) => {}
        Ok(Some(g)) => match rt_device_at(src, offset, &sb) {
            Some(base) => {
                let end = g.rt_blocks.checked_mul(u64::from(sb.block_size)).and_then(|b| b.checked_add(base));
                span = end.unwrap_or(span);
                notes.push("its realtime device follows it".into());
            }
            None => notes
                .push("files on this volume's separate realtime device can't be read: the device isn't here".into()),
        },
        Err(m) => {
            if let Missing::Layout(why) = m {
                log::debug!("xfs: realtime section not read: {why}");
            }
            notes.push("files on this volume's separate realtime device can't be read".into());
        }
    }
    let ss = u64::from(sb.sector_size);
    let magic_at = |n: u64| {
        let mut m = [0u8; 4];
        read_tolerant(src, offset.saturating_add(n * ss), &mut m).is_complete().then_some(m)
    };
    let ag_headers_ok = magic_at(1) == Some(*b"XAGF") && magic_at(2) == Some(*b"XAGI");
    if !ag_headers_ok {
        notes.push("the first allocation group's headers are damaged".into());
    }
    Ok(Probe { sb, from_secondary, ag_headers_ok, span, notes })
}

/// Where the realtime device of the volume at `offset` starts (relative to
/// `offset`), when a realtime superblock of this volume is there.
fn rt_device_at(src: &dyn BlockSource, offset: u64, sb: &Superblock) -> Option<u64> {
    let base = rt::rt_base(sb)?;
    let mut b = vec![0u8; sb.block_size as usize];
    if !read_tolerant(src, offset.checked_add(base)?, &mut b).is_complete() {
        return None;
    }
    match rt::check_rtsb(&b, sb) {
        Ok(()) => Some(base),
        Err(r) => {
            log::debug!("xfs: no realtime device after the data device: {r}");
            None
        }
    }
}

pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<Probe> {
    probe_detailed(src, offset).ok()
}

/// An opened XFS volume.
#[derive(Debug)]
pub struct XfsVolume {
    src: SharedSource,
    pub(crate) sb: Superblock,
    from_secondary: bool,
    /// Free extents of each group (start, count), sorted; `None` where the
    /// group's free-space tree couldn't be read.
    pub(crate) free: Vec<Option<Vec<(u32, u32)>>>,
    pub(crate) rt: Rt,
    unreadable: AtomicU64,
}

impl XfsVolume {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let (sb, from_secondary) = sb::read_any(&*src, 0).map_err(OpenError::NoSuperblock)?;
        let mut v = Self { src, sb, from_secondary, free: Vec::new(), rt: Rt::None, unreadable: AtomicU64::new(0) };
        v.free = (0..v.sb.ag_count.min(1 << 16)).map(|ag| v.read_free(ag)).collect();
        v.rt = v.find_rt();
        Ok(v)
    }

    /// An XFS volume whose data device is `data` and realtime device `rt`
    /// (see [`crate::multi::join`]). A realtime device that isn't this
    /// volume's is left out: its files are then unreadable.
    pub fn open_with_rt(data: SharedSource, rt: SharedSource) -> Result<Self, OpenError> {
        Self::open(crate::multi::join(data, rt))
    }

    /// The realtime section: none, its device (when a realtime superblock
    /// of this volume follows the data device), or why it can't be read.
    fn find_rt(&self) -> Rt {
        let g = match Geometry::of(&self.sb) {
            Ok(None) => return Rt::None,
            Ok(Some(g)) => g,
            Err(m) => {
                if let Missing::Layout(why) = m {
                    log::info!("xfs: realtime section not read: {why}");
                }
                return Rt::Missing(m);
            }
        };
        let Some(base) = rt_device_at(&*self.src, 0, &self.sb) else {
            log::info!("xfs: the realtime device of this volume isn't here");
            return Rt::Missing(Missing::NotHere);
        };
        let bitmaps = scan::rt_bitmaps(self, &g);
        let found = bitmaps.iter().flatten().count();
        let dev = rt::RtDevice { geo: g, base, bitmaps };
        // Where the two mappings of segmented block numbers differ, only a
        // device that isn't zoned (it has a free-space bitmap, whose first
        // block checks out) is read.
        if !g.rg_blocks.is_power_of_two() && dev.bitmap_block(&*self.src, &self.sb, 0, 0).is_none() {
            log::info!("xfs: realtime group size isn't a power of two and group 0 has no readable bitmap");
            return Rt::Missing(Missing::Layout("group size not a power of two, and no bitmap to show it isn't zoned"));
        }
        log::info!("xfs: realtime device found: {} group(s), {found} with a bitmap", g.rg_count);
        Rt::Here(Box::new(dev))
    }

    /// What can be told of the realtime device.
    pub fn realtime(&self) -> Realtime {
        match &self.rt {
            Rt::None => Realtime::None,
            Rt::Missing(m) => Realtime::Unreadable { reason: m.reason() },
            Rt::Here(d) => Realtime::Here { offset: d.base, groups: d.geo.rg_count },
        }
    }

    pub(crate) fn add_unreadable(&self, bytes: u64) {
        self.unreadable.fetch_add(bytes, Ordering::Relaxed);
    }

    /// An AG header sector (`n`: 1 AGF, 2 AGI), if its magic (and CRC) is
    /// right.
    pub(crate) fn ag_header(&self, agno: u32, n: u64, magic: &[u8; 4], crc_at: usize) -> Option<Vec<u8>> {
        let ss = u64::from(self.sb.sector_size);
        let at = self.sb.ag_byte(agno, 0)?.checked_add(n * ss)?;
        let mut b = vec![0u8; ss as usize];
        if !read_tolerant(&*self.src, at, &mut b).is_complete() {
            self.add_unreadable(ss);
            return None;
        }
        let ok = &b[0..4] == magic
            && be32(&b, 8) == Some(agno)
            && (!self.sb.has_crc() || crc::verify(&b, crc_at) == Some(true));
        if !ok {
            self.add_unreadable(ss);
        }
        ok.then_some(b)
    }

    fn read_free(&self, agno: u32) -> Option<Vec<(u32, u32)>> {
        let agf = self.ag_header(agno, 1, b"XAGF", 216)?;
        let root = be32(&agf, 16)?;
        let level = be32(&agf, 28)?;
        let mut out = Vec::new();
        let w = walk_short(&*self.src, &self.sb, Short::FreeByBlock, agno, root, level, &mut |r| {
            if let (Some(s), Some(c)) = (be32(r, 0), be32(r, 4))
                && out.len() < 1 << 24
            {
                out.push((s, c));
            }
        });
        self.add_unreadable(w.bad * u64::from(self.sb.block_size));
        if w.blocks == 0 || w.bad > 0 {
            return None;
        }
        out.sort_unstable();
        Some(out)
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn info(&self) -> VolumeInfo {
        let bs = u64::from(self.sb.block_size);
        let blocks = self.sb.blocks.min(self.src.len() / bs);
        VolumeInfo {
            label: (!self.sb.label.is_empty()).then(|| self.sb.label.clone()),
            version: self.sb.version,
            size_bytes: self.sb.volume_bytes(),
            block_size: bs,
            block_count: blocks,
            ag_count: self.sb.ag_count,
            from_secondary: self.from_secondary,
            unreadable_metadata_bytes: self.unreadable.load(Ordering::Relaxed),
        }
    }

    /// Whether block `agbno` of group `agno` is in use (`None`: unknown).
    pub fn block_in_use(&self, agno: u32, agbno: u32) -> Option<bool> {
        let f = self.free.get(agno as usize)?.as_ref()?;
        let i = f.partition_point(|&(s, _)| s <= agbno);
        let free = i > 0 && {
            let (s, c) = f[i - 1];
            u64::from(agbno) < u64::from(s) + u64::from(c)
        };
        Some(!free)
    }

    /// Find live, deleted and (optionally) orphaned files.
    pub fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        scan::scan(self, opts, progress)
    }

    /// Byte ranges no live file holds, inside the source: what carving
    /// searches. A group whose free-space tree can't be read counts as
    /// free, except its headers.
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let len = self.src.len();
        let bs = u64::from(self.sb.block_size);
        let mut out: Vec<Range<u64>> = Vec::new();
        let mut push = |r: Range<u64>| {
            let r = r.start.min(len)..r.end.min(len);
            if r.start >= r.end {
                return;
            }
            match out.last_mut() {
                Some(l) if l.end == r.start => l.end = r.end,
                _ => out.push(r),
            }
        };
        for agno in 0..self.sb.ag_count.min(1 << 16) {
            let Some(base) = self.sb.ag_byte(agno, 0) else { continue };
            let ag_len = u64::from(self.sb.ag_blocks)
                .min(self.sb.blocks.saturating_sub(u64::from(agno) * u64::from(self.sb.ag_blocks)))
                * bs;
            match self.free.get(agno as usize).and_then(Option::as_ref) {
                Some(f) => {
                    for &(s, c) in f {
                        let start = base.saturating_add(u64::from(s) * bs);
                        let end = start.saturating_add(u64::from(c) * bs).min(base + ag_len);
                        push(start..end);
                    }
                }
                None => {
                    // The headers take the first sectors; skip a block.
                    push(base.saturating_add(bs)..base.saturating_add(ag_len));
                }
            }
        }
        if let Rt::Here(d) = &self.rt {
            out.extend(d.free_ranges(&*self.src, &self.sb, len));
        }
        out
    }
}
