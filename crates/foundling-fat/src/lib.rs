//! A recovery-oriented FAT12/16/32 reader.
//!
//! Most memory cards up to 32 GB and most USB sticks are FAT32, and older
//! or smaller media FAT16 or FAT12. Unlike a normal driver, this reader
//! trusts nothing and keeps everything:
//!
//! - **Deleted files.** Deleting a file overwrites the first byte of its
//!   short (8.3) name with `0xE5`, marks its long-name entries the same way,
//!   and zeroes its FAT chain. Everything else in the entry survives: the
//!   rest of the name, size, first cluster and timestamps. The long name
//!   survives whole, and its checksum pins down the lost first character of
//!   the short name exactly. With no long name, the first character is
//!   unknown and a substitute (`_`) stands in, recorded as evidence. With the
//!   chain gone, the data is assumed contiguous from the first cluster,
//!   skipping clusters other files still hold. That assumption is recorded
//!   as evidence.
//! - **Deleted folders.** A deleted folder's own cluster still starts with
//!   its `.` and `..` entries, followed by its (deleted) contents.
//! - **Lost folders.** After a quick format, or when a folder's own entry
//!   was overwritten, its clusters still sit in free space. The lost-folder
//!   scan finds them by their `.`/`..` entries and valid entry patterns and
//!   rebuilds as much of the old tree as possible.
//! - **Damaged boot sector.** FAT32 keeps a backup boot sector at sector 6,
//!   used when the main one fails.
//!
//! Every read is tolerant. Unreadable sectors reduce what's found, but they
//! never abort the scan.

pub mod boot;
pub mod dir;
pub mod signature;
pub mod table;
pub mod time;
mod volume;

pub use boot::{BootCopy, BootRegion, BootSector, FatType, FsInfo};
pub use volume::{FatVolume, OpenError, ScanOptions, ScanProgress, VolumeInfo, probe};

pub(crate) fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

pub(crate) fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
