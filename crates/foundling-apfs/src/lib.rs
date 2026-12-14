//! A recovery-oriented APFS reader.
//!
//! APFS is what every Mac since 2017 uses, and what macOS formats external
//! SSDs with. It is *copy-on-write*: nothing is changed in place. A change
//! writes new copies of the tree nodes it touches and a new *checkpoint*
//! (a numbered copy of the container superblock). The old copies stay in
//! free space until it's reused, which is what makes deleted files
//! recoverable:
//!
//! - **Checkpoints.** The checkpoint area keeps several older container
//!   superblocks. The newest valid one is used; if it's damaged, an older
//!   one. The older ones lead to older object maps and older file-system
//!   trees, which still list files deleted since.
//! - **Object maps.** Tree nodes are found through an object map (virtual
//!   id + transaction → block). Every version the maps still name is read.
//! - **Snapshots** (Time Machine's local snapshots) keep a whole earlier
//!   tree, and its data, allocated. Files deleted since come back from them
//!   whole, and files changed since are offered as earlier versions.
//! - **Leftover tree nodes.** With the orphan scan, free space is searched
//!   for file-system tree nodes (by type and checksum). Their records give
//!   back names, folders, dates and extents of deleted files.
//! - **Recoverability** comes from the space manager's bitmap: blocks a
//!   deleted file used that are allocated again (and not held by a snapshot
//!   or a clone) count as reused.
//!
//! A container holds several volumes; each is listed as its own top-level
//! folder. Encrypted (FileVault) volumes are found but stay locked: their
//! tree nodes are ciphertext.
//!
//! Compressed files (decmpfs) carry [`foundling_core::Evidence::Decmpfs`];
//! core decompresses them on restore.
//!
//! Every read is tolerant and every on-disk number is a claim to check.

mod btree;
mod container;
mod crypto;
pub(crate) mod keybag;
mod obj;
mod records;
mod scan;
pub mod time;

pub use container::{ApfsContainer, OpenError, ProbeInfo, VolumeInfo, VolumeSummary, probe, probe_detailed};
pub use keybag::ApfsUnlockError;
pub use obj::fletcher64;
pub use scan::{ScanOptions, ScanProgress};

#[doc(hidden)]
pub mod testing;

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

/// A NUL-terminated (or not) UTF-8 name, lossily decoded.
pub(crate) fn utf8_name(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}
