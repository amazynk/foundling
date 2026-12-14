//! A recovery-oriented exFAT reader.
//!
//! exFAT is what SDXC cards, camera media and most large USB sticks use,
//! which makes it the most valuable filesystem for everyday recovery.
//! Unlike a normal driver, this reader trusts nothing and keeps everything:
//!
//! - **Deleted files.** Deleting a file only clears the InUse bit (`0x80`) of
//!   each directory entry in its set and frees its bitmap bits. The name,
//!   size, first cluster, `NoFatChain` flag and checksums all survive.
//!   Restoring the InUse bit lets the set's own checksum validate the
//!   recovered entry exactly.
//! - **Quick format.** A format writes a fresh bitmap, upcase table and root
//!   directory, but leaves old subdirectory clusters (`DCIM/100CANON`) in the
//!   heap. The orphan scan finds them by their checksummed entry sets and
//!   rebuilds as much of the old tree as possible.
//! - **Damaged boot region.** Falls back to the backup boot region (sector 12)
//!   when the main one fails its checksum.
//!
//! Every read is tolerant. Unreadable sectors reduce what's found, but they
//! never abort the scan.

#![feature(gen_blocks)]

pub mod boot;
pub mod dir;
pub mod time;
pub mod upcase;
mod volume;

pub use boot::{BootCopy, BootRegion, BootSector};
pub use volume::{ExfatVolume, OpenError, ScanOptions, ScanProgress, VolumeInfo, probe};

pub(crate) fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

pub(crate) fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

pub(crate) fn u64le(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}
