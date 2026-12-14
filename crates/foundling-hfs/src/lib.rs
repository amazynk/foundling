//! A recovery-oriented HFS+ / HFSX reader ("Mac OS Extended").
//!
//! HFS+ was the Mac's file system until APFS (2017), and it is still what
//! many external drives, Time Machine disks and older Macs use. Every file
//! and folder is a record in one B-tree, the *catalog*, keyed by parent
//! folder and name. Deleting a file removes its records from the catalog
//! and frees its blocks in the allocation bitmap. Nothing else is erased, so
//! the records linger in three places:
//!
//! - **Node slack.** Removing a record moves the ones after it down, so the
//!   last bytes of a node keep what was there before.
//! - **Free nodes.** A node left empty is only marked free.
//! - **The journal.** A journaled volume (the default) logs every changed
//!   catalog node to a circular buffer before writing it. The buffer keeps
//!   older copies of nodes, holding records of files deleted since, until
//!   it wraps around. This is usually the richest source.
//!
//! Every leftover record is checked field by field before it's trusted.
//! A deleted file's record keeps its name, parent folder, dates, size and
//! first eight extents (the rest are in the extents overflow tree, whose
//! leftovers are searched the same way), so deleted files usually come back
//! whole, in their folders. Whether their blocks have been reused since is
//! read from the allocation bitmap and from newer files' extents.
//!
//! Also handled: the alternate volume header (when the main one is
//! damaged), data and resource forks, hard links (through the hidden
//! `HFS+ Private Data` folder), names stored decomposed (shown composed),
//! and macOS compression (decmpfs: zlib and LZVN are decoded by
//! `foundling-core`; LZFSE files are listed but marked unsupported).
//!
//! Every read is tolerant: unreadable sectors reduce what's found, but they
//! never abort the scan.

pub mod btree;
pub mod header;
mod journal;
mod nfc;
pub mod records;
mod scan;
pub mod time;
mod volume;

pub use header::{HeaderCopy, VolumeHeader, probe, probe_alternate};
pub use nfc::compose;
pub use volume::{HfsVolume, OpenError, ScanOptions, ScanProgress, VolumeInfo};

/// Bounds-checked big-endian reads: a field that runs off its buffer reads
/// as `None`.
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
