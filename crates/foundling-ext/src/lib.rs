//! A recovery-oriented ext2/ext3/ext4 reader (read-only).
//!
//! ext4 is what Linux computers and plain Linux-formatted SD cards and USB
//! drives use; ext2 and ext3 are its ancestors and share its layout. What
//! deleting a file leaves behind differs a lot between them:
//!
//! - **ext2** (and e2fsprogs' own tools) mark the inode deleted but keep
//!   its block pointers, so the file comes back from the inode itself.
//! - **ext3 and ext4** empty the inode's block map and set its size to 0.
//!   The copies of the inode-table block from when the file was written are
//!   often still in the **journal**, with the old map and size: Foundling
//!   reads every transaction the journal still holds, as `extundelete` and
//!   `ext4magic` do. Large ext4 files keep their map in separate extent
//!   blocks, which deletion only frees; with `metadata_csum` each one's
//!   checksum names its inode, so a lingering one can be matched to its file.
//! - **Names.** Since Linux 5.19 a deleted directory entry is wiped. Older
//!   copies of the folder's block in the journal still have it, and older
//!   kernels and e2fsprogs leave it in the gap the deletion made. A name
//!   whose data can't be placed any more is still listed, with the reason.
//!
//! The superblock falls back to a backup copy when the primary is damaged,
//! every checksum is verified but never a reason to refuse (a mismatch is
//! reported as evidence), and every read is tolerant: unreadable sectors
//! reduce what's found but never abort a scan.
//!
//! Files encrypted with Linux/Android file-based encryption (`fscrypt`) are
//! listed but can't be restored: see [`Found`] and the `Unsupported`
//! evidence they carry.

pub mod crc;
pub mod dir;
pub mod extent;
pub mod group;
pub mod inode;
pub mod journal;
pub mod sb;
mod scan;
mod volume;

pub use sb::{ExtKind, SbCopy, Superblock};
pub use scan::{Found, ScanResult};
pub use volume::{ExtVolume, OpenError, Probe, ScanOptions, ScanProgress, VolumeInfo, probe, probe_detailed};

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

/// The journal is big-endian.
pub(crate) fn be32(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}
