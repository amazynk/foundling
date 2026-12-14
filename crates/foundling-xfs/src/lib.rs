//! A recovery-oriented XFS reader (read-only).
//!
//! XFS is what Red Hat, Rocky and Alma Linux format their drives with, and
//! what many NAS boxes and video servers use. Version 4 and version 5
//! (with metadata checksums) are read: allocation groups, the inode B+tree,
//! inodes in every data-fork format (local, extents, B+tree), and folders
//! in every format (short form, block, leaf and node). Files on a separate
//! realtime device are read when it is one of realtime groups (Linux 6.13
//! and later), whose realtime superblock names the volume, and that device
//! is here ([`rt`], [`multi`]); a classic realtime device can't be told
//! apart from any other disk, so its files are listed as unreadable.
//!
//! What deleting a file leaves behind:
//!
//! - **The inode.** Linux frees it in its chunk and empties its extent
//!   list, but the file type, size and dates often survive. When the
//!   extent records themselves are still in the inode, the data comes back
//!   from them; when they're gone, the name, size and dates are listed so
//!   the content search can find the data.
//! - **The name.** A folder entry is marked unused (the tag `0xffff`
//!   written over the start of its inode number, and a length), but the
//!   name, and in all but the largest volumes the whole inode number, stay
//!   in the folder block until another name takes their place. Short-form
//!   folders (kept inside the inode) leave a copy of their last entry
//!   behind when they shrink.
//!
//! On version 5 every inode and folder block carries a CRC-32C; a mismatch
//! is reported as evidence, never a reason to refuse. Every read is
//! tolerant and every on-disk number is a claim to check.
#![forbid(unsafe_code)]

pub mod btree;
pub mod crc;
pub mod dir;
pub mod inode;
pub mod multi;
pub mod rt;
pub mod sb;
mod scan;
pub mod time;
mod volume;

pub use scan::NAME_ONLY_REASON;
pub use volume::{OpenError, Probe, Realtime, ScanOptions, ScanProgress, VolumeInfo, XfsVolume, probe, probe_detailed};

/// Bounds-checked big-endian reads. On-disk numbers are claims, and a field
/// that runs off the end of its buffer reads as `None`.
pub(crate) fn be16(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

pub(crate) fn be32(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn be64(b: &[u8], o: usize) -> Option<u64> {
    let s = b.get(o..o.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_be_bytes(a))
}
