//! Realtime groups (Linux 6.13 and later): files whose data lives on the
//! volume's separate realtime device (XFS Algorithms & Data Structures,
//! "Real-time Devices", "Realtime Groups", "Metadata Directory Tree",
//! "Superblocks" for `sb_rgcount`, `sb_rgextents`, `sb_rgblklog`,
//! `sb_metadirino`, `sb_rtstart`, and "Data Types" for `xfs_rtblock_t`).
//!
//! - The realtime device is split into `sb_rgcount` groups of
//!   `sb_rgextents` realtime extents (`sb_rextsize` blocks each). A file's
//!   extent records hold *segmented* block numbers: the group number above
//!   `sb_rgblklog` bits, the block within the group below. The device block
//!   is `group × group size + block in group`.
//! - The first block of group 0 holds the realtime superblock ("Frog",
//!   CRC-32C over the block, the label, UUID and metadata UUID of the
//!   superblock on the data device). That's how the device is recognised:
//!   a device is used only when all of them match. A classic realtime
//!   device has no superblock, so it is never guessed at.
//! - Each group's free-space bitmap is `/rtgroups/<n>.bitmap` in the
//!   metadata directory tree: blocks on the data device with a `BMPZ`
//!   header (magic, CRC, owner, disk address, UUID), then one bit per
//!   realtime extent, set when free (the book's example: a freshly filled
//!   group's bitmap starts with zero words).
//! - `XFS_SB_FEAT_INCOMPAT_ZONE_GAPS` maps segmented numbers straight to
//!   the device instead; the book doesn't give the feature bits' values, so
//!   a group size that isn't a power of two (where the two mappings differ)
//!   is read only when group 0's bitmap is there, which a zoned device
//!   doesn't have. An internal realtime section (`sb_rtstart`, zoned only)
//!   isn't read.
//!
//! In a source that holds both devices (see [`crate::multi`]), the data
//! device comes first and the realtime device starts at the data device's
//! size rounded up to [`RT_ALIGN`].

use std::ops::Range;

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, read_tolerant};

use crate::sb::Superblock;
use crate::{be32, be64, crc};

/// `XFS_RTSB_MAGIC`.
pub const RTSB_MAGIC: &[u8; 4] = b"Frog";
/// `XFS_RTBITMAP_MAGIC`.
const BITMAP_MAGIC: &[u8; 4] = b"BMPZ";
/// `struct xfs_rtbuf_blkinfo`: magic, crc, owner, blkno, lsn, uuid.
const BITMAP_HDR: usize = 48;
/// Where the realtime device starts in a source holding both devices.
pub const RT_ALIGN: u64 = 1 << 20;
/// Groups whose bitmap is looked up (more names than this are damage).
pub(crate) const MAX_BITMAPS: usize = 1 << 20;

/// Why realtime files can't be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// A classic realtime device: nothing on it says it's this volume's.
    Classic,
    /// Realtime groups, but no device with a matching realtime superblock
    /// is here.
    NotHere,
    /// Realtime groups laid out in a way that isn't read (the detail is
    /// for the log).
    Layout(&'static str),
}

impl Missing {
    /// The reason given with each realtime file.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Classic => {
                "stored on this XFS volume's separate realtime device, an older kind that has nothing on it to \
                 recognise it by, so Foundling can't read it"
            }
            Self::NotHere => {
                "stored on this XFS volume's separate realtime device, which isn't among the drives being read"
            }
            Self::Layout(_) => {
                "stored on this XFS volume's separate realtime device, laid out in a way Foundling \
                 can't read yet"
            }
        }
    }
}

/// The realtime groups' geometry, checked against itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Blocks per realtime extent.
    pub extsize: u32,
    /// Realtime extents per group (the last group may have fewer).
    pub rg_extents: u32,
    /// Blocks per group.
    pub rg_blocks: u64,
    pub rg_blklog: u8,
    pub rg_count: u32,
    /// The realtime device's size in blocks and in realtime extents.
    pub rt_blocks: u64,
    pub rt_extents: u64,
}

/// `ceil(log2(n))` for `n >= 1`.
fn ceil_log2(n: u64) -> u32 {
    if n <= 1 { 0 } else { 64 - (n - 1).leading_zeros() }
}

impl Geometry {
    /// `Ok(None)` when the volume has no realtime section.
    pub fn of(sb: &Superblock) -> Result<Option<Self>, Missing> {
        if sb.rt_blocks == 0 {
            return Ok(None);
        }
        // Realtime groups need the metadata directory, a version 5 feature;
        // without it the realtime group fields are zero.
        if !sb.has_crc() || sb.metadir_ino == 0 || sb.rg_count == 0 {
            return Err(Missing::Classic);
        }
        if sb.rt_start != 0 {
            return Err(Missing::Layout("realtime section inside the data device (zoned storage)"));
        }
        let bad = Missing::Layout("realtime group geometry doesn't add up");
        if sb.rt_extsize == 0 || sb.rg_extents == 0 {
            return Err(bad);
        }
        let rg_blocks = u64::from(sb.rg_extents).checked_mul(u64::from(sb.rt_extsize)).ok_or(bad)?;
        // "Each realtime allocation group can contain up to (2^31 - 1)
        // filesystem blocks."
        if rg_blocks >= 1 << 31 || u32::from(sb.rg_blklog) != ceil_log2(rg_blocks) {
            return Err(bad);
        }
        let ext_blocks = sb.rt_extents.checked_mul(u64::from(sb.rt_extsize)).ok_or(bad)?;
        if sb.rt_extents == 0 || ext_blocks > sb.rt_blocks {
            return Err(bad);
        }
        if sb.rt_extents.div_ceil(u64::from(sb.rg_extents)) != u64::from(sb.rg_count) {
            return Err(bad);
        }
        Ok(Some(Self {
            extsize: sb.rt_extsize,
            rg_extents: sb.rg_extents,
            rg_blocks,
            rg_blklog: sb.rg_blklog,
            rg_count: sb.rg_count,
            rt_blocks: sb.rt_blocks,
            rt_extents: sb.rt_extents,
        }))
    }

    /// Blocks in group `rgno`.
    pub fn group_blocks(&self, rgno: u32) -> u64 {
        let start = u64::from(rgno).saturating_mul(self.rg_blocks);
        self.rg_blocks.min(self.rt_blocks.saturating_sub(start))
    }

    /// Realtime extents in group `rgno`.
    pub fn group_extents(&self, rgno: u32) -> u64 {
        let start = u64::from(rgno).saturating_mul(u64::from(self.rg_extents));
        u64::from(self.rg_extents).min(self.rt_extents.saturating_sub(start))
    }

    /// The group and block within it of a segmented block number.
    pub fn split(&self, rtbno: u64) -> Option<(u32, u64)> {
        let rgno = u32::try_from(rtbno.checked_shr(u32::from(self.rg_blklog))?).ok()?;
        let rgbno = rtbno & ((1u64 << self.rg_blklog) - 1);
        (rgno < self.rg_count && rgbno < self.group_blocks(rgno)).then_some((rgno, rgbno))
    }

    /// The device block of segmented block `rtbno`, when `count` blocks
    /// from there stay inside its group.
    pub fn device_block(&self, rtbno: u64, count: u64) -> Option<u64> {
        let (rgno, rgbno) = self.split(rtbno)?;
        if rgbno.checked_add(count)? > self.group_blocks(rgno) {
            return None;
        }
        u64::from(rgno).checked_mul(self.rg_blocks)?.checked_add(rgbno)
    }
}

/// Where the realtime device starts in a source that holds both devices.
pub fn rt_base(sb: &Superblock) -> Option<u64> {
    sb.blocks.checked_mul(u64::from(sb.block_size))?.checked_next_multiple_of(RT_ALIGN)
}

/// Whether `b` (one file-system block from the start of a realtime device)
/// is the realtime superblock of the volume whose superblock is `sb`.
pub fn check_rtsb(b: &[u8], sb: &Superblock) -> Result<(), Rejection> {
    if b.get(0..4) != Some(&RTSB_MAGIC[..]) {
        return Err(Rejection::new(Reason::BadMagic, "no realtime superblock"));
    }
    if b.len() != sb.block_size as usize || crc::verify(b, 4) != Some(true) {
        return Err(Rejection::new(Reason::BadChecksum, "realtime superblock CRC"));
    }
    if be32(b, 8) != Some(0) {
        return Err(Rejection::new(Reason::BadField, "realtime superblock padding"));
    }
    if b.get(12..24) != Some(&sb.fname[..])
        || b.get(24..40) != Some(&sb.uuid[..])
        || b.get(40..56) != Some(&sb.meta_uuid[..])
    {
        return Err(Rejection::new(Reason::Inconsistent, "realtime superblock of another file system"));
    }
    Ok(())
}

/// The UUID in a realtime superblock at the start of `src`, when its
/// magic is right and its CRC matches over some block size (for telling
/// a realtime device apart before its data device is known).
pub fn rtsb_uuid(src: &dyn BlockSource) -> Option<[u8; 16]> {
    let mut b = vec![0u8; 65536];
    let n = usize::try_from(src.len()).unwrap_or(usize::MAX).min(b.len());
    let got = read_tolerant(src, 0, &mut b[..n]);
    if b.get(0..4) != Some(&RTSB_MAGIC[..]) {
        return None;
    }
    let mut bs = 512;
    while bs <= n {
        let whole = !got.missing.iter().any(|m| m.start < bs as u64);
        if whole && crc::verify(&b[..bs], 4) == Some(true) {
            let mut u = [0u8; 16];
            u.copy_from_slice(&b[24..40]);
            return Some(u);
        }
        bs *= 2;
    }
    None
}

/// A group's free-space bitmap file: its inode and its written extents
/// (file block, file-system block, count), sorted by file block.
#[derive(Debug, Clone)]
pub(crate) struct Bitmap {
    pub ino: u64,
    pub ext: Vec<(u64, u64, u64)>,
}

impl Bitmap {
    /// Byte offset on the data device of the bitmap's block `idx`.
    fn block(&self, sb: &Superblock, idx: u64) -> Option<u64> {
        let i = self.ext.partition_point(|&(off, _, _)| off <= idx).checked_sub(1)?;
        let (off, fsb, count) = self.ext[i];
        let k = idx - off;
        (k < count).then(|| sb.fsb_byte(fsb.checked_add(k)?)).flatten()
    }
}

/// The realtime device as found.
#[derive(Debug, Clone)]
pub(crate) struct RtDevice {
    pub geo: Geometry,
    /// Byte offset of the realtime device in the volume's source.
    pub base: u64,
    /// By group.
    pub bitmaps: Vec<Option<Bitmap>>,
}

/// What a volume knows about its realtime section.
#[derive(Debug, Clone)]
pub(crate) enum Rt {
    None,
    Missing(Missing),
    Here(Box<RtDevice>),
}

impl RtDevice {
    fn bits_per_block(bs: u32) -> u64 {
        (u64::from(bs) - BITMAP_HDR as u64) * 8
    }

    /// Bitmap block `idx` of group `rgno`, when it checks out.
    pub fn bitmap_block(&self, src: &dyn BlockSource, sb: &Superblock, rgno: u32, idx: u64) -> Option<Vec<u8>> {
        let bm = self.bitmaps.get(rgno as usize)?.as_ref()?;
        let at = bm.block(sb, idx)?;
        let mut b = vec![0u8; sb.block_size as usize];
        if !read_tolerant(src, at, &mut b).is_complete() {
            return None;
        }
        let ok = &b[0..4] == BITMAP_MAGIC
            && be64(&b, 8) == Some(bm.ino)
            && be64(&b, 16) == Some(at >> 9)
            && b[32..48] == sb.meta_uuid
            && crc::verify(&b, 4) == Some(true);
        ok.then_some(b)
    }

    /// Of the `count` blocks from `rgbno` in group `rgno`: how many are in
    /// use by the bitmap, and whether some couldn't be told.
    pub fn in_use(&self, src: &dyn BlockSource, sb: &Superblock, rgno: u32, rgbno: u64, count: u64) -> (u64, bool) {
        let per = Self::bits_per_block(sb.block_size);
        let ext = u64::from(self.geo.extsize);
        let mut cache: Option<(u64, Option<Vec<u8>>)> = None;
        let (mut used, mut unknown) = (0u64, false);
        for k in 0..count.min(1 << 24) {
            let Some(e) = rgbno.checked_add(k).map(|b| b / ext) else {
                unknown = true;
                break;
            };
            if e >= self.geo.group_extents(rgno) {
                unknown = true;
                continue;
            }
            let idx = e / per;
            if cache.as_ref().is_none_or(|(i, _)| *i != idx) {
                cache = Some((idx, self.bitmap_block(src, sb, rgno, idx)));
            }
            match cache.as_ref().and_then(|(_, b)| b.as_ref()) {
                Some(b) => {
                    let bit = e % per;
                    let word = be32(b, BITMAP_HDR + (bit / 32) as usize * 4).unwrap_or(0);
                    if word >> (bit % 32) & 1 == 0 {
                        used += 1;
                    }
                }
                None => unknown = true,
            }
        }
        (used, unknown)
    }

    /// Byte ranges of free realtime extents inside `len`; a group whose
    /// bitmap can't be read counts as free (except the realtime superblock).
    pub fn free_ranges(&self, src: &dyn BlockSource, sb: &Superblock, len: u64) -> Vec<Range<u64>> {
        let bs = u64::from(sb.block_size);
        let ext_bytes = u64::from(self.geo.extsize) * bs;
        let per = Self::bits_per_block(sb.block_size);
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
        for rgno in 0..self.geo.rg_count {
            let Some(start) = u64::from(rgno)
                .checked_mul(self.geo.rg_blocks)
                .and_then(|b| b.checked_mul(bs))
                .and_then(|b| b.checked_add(self.base))
            else {
                break;
            };
            if start >= len {
                break;
            }
            let n = self.geo.group_extents(rgno).min((len - start).div_ceil(ext_bytes));
            // Group 0's first extent holds the realtime superblock.
            let first = u64::from(rgno == 0);
            if self.bitmaps.get(rgno as usize).is_none_or(Option::is_none) {
                push(start + first * ext_bytes..start + n * ext_bytes);
                continue;
            }
            let mut cache: Option<(u64, Option<Vec<u8>>)> = None;
            let mut e = first;
            while e < n {
                let idx = e / per;
                if cache.as_ref().is_none_or(|(i, _)| *i != idx) {
                    cache = Some((idx, self.bitmap_block(src, sb, rgno, idx)));
                }
                let Some(b) = cache.as_ref().and_then(|(_, b)| b.as_ref()) else {
                    // An unreadable bitmap block: its extents count as free.
                    let end = (idx + 1).saturating_mul(per).min(n);
                    push(start + e * ext_bytes..start + end * ext_bytes);
                    e = end;
                    continue;
                };
                let bit = e % per;
                let word = be32(b, BITMAP_HDR + (bit / 32) as usize * 4).unwrap_or(0) >> (bit % 32);
                if word == 0 {
                    // The rest of this word is in use.
                    e += 32 - bit % 32;
                    continue;
                }
                if word & 1 != 0 {
                    push(start + e * ext_bytes..start + (e + 1) * ext_bytes);
                }
                e += 1;
            }
        }
        out
    }
}

/// Group numbers of the `<n>.bitmap` names in `/rtgroups`.
pub(crate) fn bitmap_group(name: &[u8]) -> Option<u32> {
    let n = name.strip_suffix(b".bitmap")?;
    if n.is_empty() || n.len() > 10 || !n.iter().all(u8::is_ascii_digit) || (n.len() > 1 && n[0] == b'0') {
        return None;
    }
    std::str::from_utf8(n).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_and_names() {
        assert_eq!(ceil_log2(1), 0);
        assert_eq!(ceil_log2(2), 1);
        assert_eq!(ceil_log2(3), 2);
        assert_eq!(ceil_log2(1 << 20), 20);
        assert_eq!(ceil_log2((1 << 20) + 1), 21);
        assert_eq!(bitmap_group(b"0.bitmap"), Some(0));
        assert_eq!(bitmap_group(b"17.bitmap"), Some(17));
        assert_eq!(bitmap_group(b"07.bitmap"), None);
        assert_eq!(bitmap_group(b"0.summary"), None);
        assert_eq!(bitmap_group(b".bitmap"), None);
    }

    #[test]
    fn segmented_numbers() {
        // 3-block extents, 100 per group: 300-block groups, 9 bits.
        let g = Geometry {
            extsize: 3,
            rg_extents: 100,
            rg_blocks: 300,
            rg_blklog: 9,
            rg_count: 3,
            rt_blocks: 750,
            rt_extents: 250,
        };
        assert_eq!(g.device_block(5, 1), Some(5));
        assert_eq!(g.device_block((1 << 9) | 7, 10), Some(307));
        assert_eq!(g.device_block((2 << 9) | 140, 10), Some(740));
        // Past the short last group, across a group's end, past the count.
        assert_eq!(g.device_block((2 << 9) | 150, 1), None);
        assert_eq!(g.device_block(295, 10), None);
        assert_eq!(g.device_block(3 << 9, 1), None);
        assert_eq!(g.device_block(400, 1), None);
        assert_eq!(g.group_extents(2), 50);
        assert_eq!(g.group_blocks(2), 150);
    }
}
