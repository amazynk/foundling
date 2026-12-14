//! Test fixtures: filesystem images with realistic damage.
//!
//! The exFAT writer here is deliberately independent of `foundling-exfat`'s
//! reader. Checksums, the up-case table and the layout are all written from
//! the specification again, so a misreading in one is caught by the other.
//! The real `fsck.exfat` is the final judge (see `tests/fsck.rs`). The FAT
//! writer is independent of `foundling-fat` in the same way, and is checked
//! by `fsck.fat` and read back with `mtools` (see `tests/fat_tools.rs`).
//! The NTFS writer is independent of `foundling-ntfs`, and its images are
//! read back with `ntfsinfo` and `ntfscat` (see `tests/ntfs_tools.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

pub mod apfs;
pub mod avi;
pub mod btrfs;
pub mod cabpack;
pub mod camera;
pub mod camera_codecs;
pub mod carving;
pub mod compress;
pub mod cow;
pub mod dmcache;
pub mod dmraid;
pub mod documents;
pub mod exfat;
pub mod ext;
pub mod fat;
pub mod fragments;
pub mod fwraid;
pub mod hfs;
mod hfs_fold;
pub mod logcap;
pub mod lvm;
pub mod lznt1;
pub mod media;
pub mod ntfs;
pub mod other;
pub mod pattern;
pub mod raid;
pub mod rar;
pub mod samples;
pub mod thin;
pub mod vss;
pub mod xfs;

/// Find a system tool such as `fsck.exfat`, checking the sbin directories
/// that aren't always on `PATH`.
///
/// Always `None` on Windows: the tools the tests use (`mkfs.*`, `fsck.*`,
/// `ntfs-3g`) are Linux programs. Under Wine a Unix path such as
/// `/usr/sbin/mkfs.exfat` would still be found (through drive `Z:`) but
/// can't be started.
pub fn find_tool(name: &str) -> Option<std::path::PathBuf> {
    if cfg!(windows) {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin", "/sbin", "/usr/local/sbin"].map(Into::into))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}
