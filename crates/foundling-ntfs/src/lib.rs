//! A recovery-oriented NTFS reader.
//!
//! NTFS is what most external hard drives, and many USB drives used with
//! Windows, are formatted with. Deleted files there are very recoverable:
//!
//! - **Deleted files.** Every file has a record in the Master File Table
//!   (`$MFT`). Deleting a file clears the record's in-use flag, bumps its
//!   sequence number and frees its clusters in `$Bitmap`. The name, parent
//!   folder, times, size and the list of clusters (the *runlist*) all stay
//!   in the record until it's reused. Small files keep their data inside the
//!   record itself, so they survive even when every free cluster is reused.
//! - **The tree comes from the records, not the folders.** Each record names
//!   its parent folder by record number *and* sequence number, so a parent
//!   that was deleted can be told apart from a record that has since been
//!   reused for something else. Files whose folder is gone appear under
//!   "Lost folders", grouped by the folder they used to be in.
//! - **Torn writes.** Each 512-byte block of a record ends with an update
//!   sequence number. A block whose number doesn't match was never written
//!   with the rest of the record, so the attributes inside it are dropped
//!   rather than trusted.
//! - **Quick format.** A new, small `$MFT` is written over the start of the
//!   old one. The old records past it lie in what is now free space, and the
//!   orphan scan finds them by their `FILE` signature and update sequence.
//! - **Damaged boot sector.** Falls back to the backup copy in the last
//!   sector of the volume, and to `$MFTMirr` for the first MFT records.
//! - **Compressed files** (Windows' "Compress contents to save disk space")
//!   are listed with their layout and [`foundling_core::Evidence::Lznt1`],
//!   and core decompresses them when they're previewed or restored.
//!
//! Files encrypted with EFS are listed and claim their clusters, but can't
//! be restored without the owner's Windows keys: see [`Limitation`].
//!
//! Every read is tolerant. Unreadable sectors reduce what's found, but they
//! never abort the scan.

pub mod attr;
pub mod boot;
pub mod record;
pub mod runlist;
mod scan;
pub mod time;
mod volume;

pub use boot::{BootCopy, BootRegion, BootSector};
pub use record::FileRef;
pub use scan::{Limitation, RecordId, ScanResult};
pub use volume::{MftSource, NtfsVolume, OpenError, ScanOptions, ScanProgress, VolumeInfo, probe};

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

/// UTF-16LE code units starting at `o`, if all `n` of them are in bounds.
pub(crate) fn utf16_units(b: &[u8], o: usize, n: usize) -> Option<Vec<u16>> {
    let s = b.get(o..o.checked_add(n.checked_mul(2)?)?)?;
    Some(s.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect())
}
