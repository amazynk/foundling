//! A recovery-oriented Btrfs reader (read-only).
//!
//! Btrfs is what Fedora, openSUSE and many NAS boxes (Synology among them)
//! format their drives with. It is *copy-on-write*: a change never
//! overwrites a tree block, it writes a new copy and a new root. The old
//! copies stay in the metadata area until the space is reused, which is
//! what brings deleted files back:
//!
//! - **Backup roots.** Every superblock copy keeps the four most recent
//!   roots of the main trees.
//! - **Leftover tree blocks.** With the orphan scan, every block of the
//!   metadata area is read; one whose checksum, fsid, chunk-tree UUID and
//!   own address check out is an older version of some tree (the idea
//!   behind `btrfs-find-root` and `btrfs restore`).
//!
//! An inode in an older tree that the current tree no longer has is a
//! deleted file, with its real name and folder from the older trees. It is
//! called whole only when none of its data lies in space the current extent
//! tree shows reused, and the data checksums kept from when it was written
//! (crc32c, xxhash64, sha256 or blake2b) still match: a match is strong
//! evidence that every byte is the original.
//!
//! Chunks are mapped for single, DUP, RAID0, RAID1, RAID1C3/4, RAID10,
//! RAID5 and RAID6. A file system spanning several drives is put together
//! by [`multi`] from the devices found (grouped by file system UUID and
//! device id), a missing device's RAID5/6 data rebuilt from parity; what
//! lies only on devices that aren't there is reported as missing, never
//! guessed. Compressed files (zlib, zstd, LZO) carry
//! [`foundling_core::Evidence::Pieces`] and are decompressed on restore;
//! encrypted ones are listed but marked
//! [`foundling_core::Evidence::Unsupported`].
//!
//! Every read is tolerant and every on-disk number is a claim to check.
#![forbid(unsafe_code)]

pub mod chunk;
pub mod csum;
pub mod items;
pub mod multi;
pub mod sb;
mod scan;
pub mod time;
pub mod tree;
mod volume;

pub use scan::ENCODED_REASON;
pub use volume::{BtrfsVolume, OpenError, Probe, ScanOptions, ScanProgress, VolumeInfo, probe, probe_detailed};

/// A tree key: (objectid, type, offset), compared in that order as
/// unsigned numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub objectid: u64,
    pub ty: u8,
    pub offset: u64,
}

impl Key {
    pub const SIZE: usize = 17;

    pub fn parse(b: &[u8], o: usize) -> Option<Self> {
        Some(Self { objectid: le64(b, o)?, ty: *b.get(o.checked_add(8)?)?, offset: le64(b, o.checked_add(9)?)? })
    }
}

/// Bounds-checked little-endian reads. On-disk numbers are claims, and a
/// field that runs off the end of its buffer reads as `None`.
pub(crate) fn le16(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

pub(crate) fn le32(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn le64(b: &[u8], o: usize) -> Option<u64> {
    let s = b.get(o..o.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}
