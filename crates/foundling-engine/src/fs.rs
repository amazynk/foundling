//! What the engine needs from a file system reader, and the readers that
//! provide it.
//!
//! Each reader keeps its own types. This module adapts them to one
//! [`FileSystem`] trait, so discovery, scanning and carving don't care which
//! file system they're working on. Adding a file system means a probe (see
//! `probe_*` below and [`crate::discover_with`]), an [`FsKind`] variant, an
//! arm in [`crate::open`], and an `impl FileSystem`.

use std::fmt;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use foundling_apfs::ApfsContainer;
use foundling_block::diag::{Reason, Rejection};
use foundling_block::{SharedSource, Slice};
use foundling_btrfs::BtrfsVolume;
use foundling_core::Listing;
use foundling_exfat::ExfatVolume;
use foundling_ext::ExtVolume;
use foundling_fat::{FatType, FatVolume};
use foundling_hfs::HfsVolume;
use foundling_ntfs::NtfsVolume;
use foundling_xfs::XfsVolume;
use serde::{Deserialize, Serialize};

use crate::{FoundBy, VolumeCandidate};

/// The file systems Foundling can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsKind {
    Fat12,
    Fat16,
    Fat32,
    Exfat,
    Ntfs,
    Ext2,
    Ext3,
    Ext4,
    /// HFS+ or HFSX ("Mac OS Extended").
    HfsPlus,
    Apfs,
    Btrfs,
    Xfs,
}

impl fmt::Display for FsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::Exfat => "exFAT",
            Self::Ntfs => "NTFS",
            Self::Ext2 => "ext2",
            Self::Ext3 => "ext3",
            Self::Ext4 => "ext4",
            Self::HfsPlus => "HFS+",
            Self::Apfs => "APFS",
            Self::Btrfs => "Btrfs",
            Self::Xfs => "XFS",
        })
    }
}

impl From<FatType> for FsKind {
    fn from(t: FatType) -> Self {
        match t {
            FatType::Fat12 => Self::Fat12,
            FatType::Fat16 => Self::Fat16,
            FatType::Fat32 => Self::Fat32,
        }
    }
}

/// How thoroughly to scan a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Also search free space for records nothing links to any more (lost
    /// folders after a quick format, orphaned entries). It reads the whole
    /// free space, so it's the slow part.
    pub orphan_scan: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { orphan_scan: true }
    }
}

/// Progress reports during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// Walking the folder tree: folders read so far.
    WalkingTree { directories: u64 },
    /// Reading a table of file records (NTFS's `$MFT`): records read so far.
    ReadingRecords { done: u64, total: u64 },
    /// The orphan scan. `done` and `total` are in units the file system
    /// chooses (clusters for FAT and exFAT); only their ratio means anything.
    OrphanScan { done: u64, total: u64 },
}

/// A summary of an opened volume for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeInfo {
    pub fs: FsKind,
    pub label: Option<String>,
    pub size_bytes: u64,
    pub cluster_size: u64,
    pub cluster_count: u64,
    /// Bytes of file system metadata that couldn't be read.
    pub unreadable_metadata_bytes: u64,
}

/// An opened file system, as the engine uses it. Offsets are relative to
/// the volume's start, like [`FileSystem::source`].
pub trait FileSystem: fmt::Debug + Send + Sync {
    /// The volume-relative source that listing extents refer to.
    fn source(&self) -> &SharedSource;

    fn info(&self) -> VolumeInfo;

    /// Find live, deleted and (optionally) orphaned files. Return
    /// `ControlFlow::Break` from `progress` to stop; what was found so far is
    /// returned.
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing;

    /// Byte ranges no live file holds: where deleted data may survive, and
    /// what carving searches. With allocation unknown, everything that can
    /// hold file data.
    fn free_space(&self) -> Vec<Range<u64>>;

    /// Whether this filesystem contains encrypted volumes that are currently
    /// locked (e.g. FileVault APFS volumes inside an open APFS container).
    fn has_locked_volumes(&self) -> bool {
        false
    }

    /// Try unlocking any locked FileVault volumes inside this filesystem with
    /// `secret`. Returns how many volumes were unlocked.
    fn unlock_embedded(&mut self, _secret: &str) -> usize {
        0
    }
}

/// Free clusters as merged byte ranges.
fn free_clusters(
    clusters: Range<u32>,
    offset_of: impl Fn(u32) -> Option<u64>,
    cluster_size: u64,
    allocated: impl Fn(u32) -> Option<bool>,
) -> Vec<Range<u64>> {
    let mut free: Vec<Range<u64>> = Vec::new();
    for c in clusters {
        if allocated(c) == Some(true) {
            continue;
        }
        let Some(off) = offset_of(c) else { continue };
        match free.last_mut() {
            Some(r) if r.end == off => r.end = off + cluster_size,
            _ => free.push(off..off + cluster_size),
        }
    }
    free
}

impl FileSystem for ExfatVolume {
    fn source(&self) -> &SharedSource {
        ExfatVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = ExfatVolume::info(self);
        VolumeInfo {
            fs: FsKind::Exfat,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.cluster_size,
            cluster_count: u64::from(i.cluster_count),
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_exfat::ScanProgress as P;
        let opts = foundling_exfat::ScanOptions { orphan_scan: opts.orphan_scan };
        ExfatVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::WalkingTree { directories } => ScanProgress::WalkingTree { directories },
                P::OrphanScan { done_clusters, total_clusters } => {
                    ScanProgress::OrphanScan { done: done_clusters, total: total_clusters }
                }
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        let b = self.boot();
        free_clusters(2..b.last_cluster() + 1, |c| b.cluster_offset(c), b.cluster_size(), |c| self.is_allocated(c))
    }
}

impl FileSystem for FatVolume {
    fn source(&self) -> &SharedSource {
        FatVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = FatVolume::info(self);
        VolumeInfo {
            fs: i.fat_type.into(),
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.cluster_size,
            cluster_count: u64::from(i.cluster_count),
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_fat::ScanProgress as P;
        let opts = foundling_fat::ScanOptions { orphan_scan: opts.orphan_scan };
        FatVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::WalkingTree { directories } => ScanProgress::WalkingTree { directories },
                P::OrphanScan { done_clusters, total_clusters } => {
                    ScanProgress::OrphanScan { done: done_clusters, total: total_clusters }
                }
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        let b = self.boot();
        free_clusters(2..b.last_cluster() + 1, |c| b.cluster_offset(c), b.cluster_size(), |c| self.is_allocated(c))
    }
}

impl FileSystem for NtfsVolume {
    fn source(&self) -> &SharedSource {
        NtfsVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = NtfsVolume::info(self);
        VolumeInfo {
            fs: FsKind::Ntfs,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.cluster_size,
            cluster_count: i.cluster_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Compressed files carry [`foundling_core::Evidence::Lznt1`] and are
    /// decompressed on restore. Files deleted or changed since an earlier
    /// copy Windows kept (a Volume Shadow Copy) are added from it, under
    /// "Earlier versions" (see [`crate::vss`]). Encrypted ones carry
    /// [`foundling_core::Evidence::Unsupported`], so a restore refuses them
    /// instead of writing ciphertext.
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_ntfs::ScanProgress as P;
        let opts = foundling_ntfs::ScanOptions { orphan_scan: opts.orphan_scan };
        let mut progress = |p| {
            progress(match p {
                P::ReadingMft { done_records, total_records } => {
                    ScanProgress::ReadingRecords { done: done_records, total: total_records }
                }
                P::OrphanScan { done_clusters, total_clusters } => {
                    ScanProgress::OrphanScan { done: done_clusters, total: total_clusters }
                }
            })
        };
        let mut stopped = false;
        let live = NtfsVolume::scan_detailed(self, opts, &mut |p| {
            let f = progress(p);
            stopped |= f.is_break();
            f
        });
        if stopped {
            return live.listing;
        }
        // Earlier versions from the copies Windows kept (see `crate::vss`).
        crate::vss::with_earlier_versions(self, live, &mut progress)
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }
}

impl From<foundling_ext::ExtKind> for FsKind {
    fn from(k: foundling_ext::ExtKind) -> Self {
        match k {
            foundling_ext::ExtKind::Ext2 => Self::Ext2,
            foundling_ext::ExtKind::Ext3 => Self::Ext3,
            foundling_ext::ExtKind::Ext4 => Self::Ext4,
        }
    }
}

impl FileSystem for ExtVolume {
    fn source(&self) -> &SharedSource {
        ExtVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = ExtVolume::info(self);
        VolumeInfo {
            fs: i.kind.into(),
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.block_size,
            cluster_count: i.block_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Deleted files come back from their freed inodes, from older copies
    /// in the journal, or from extent blocks left in free space. Files
    /// encrypted with fscrypt carry [`foundling_core::Evidence::Unsupported`].
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_ext::ScanProgress as P;
        let opts = foundling_ext::ScanOptions { orphan_scan: opts.orphan_scan };
        ExtVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::ReadingInodes { done, total } => ScanProgress::ReadingRecords { done, total },
                P::ReadingFolders { folders } => ScanProgress::WalkingTree { directories: folders },
                P::ReadingJournal => ScanProgress::WalkingTree { directories: 0 },
                P::OrphanScan { done_blocks, total_blocks } => {
                    ScanProgress::OrphanScan { done: done_blocks, total: total_blocks }
                }
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }
}

/// An ext2/3/4 volume at `offset` (its superblock is 1024 bytes in, with
/// backups in later block groups). `strict` (for search hits) requires the
/// group descriptors to make sense too.
pub(crate) fn probe_ext(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    strict: bool,
) -> Result<VolumeCandidate, Rejection> {
    let p = foundling_ext::probe_detailed(&**src, offset)?;
    if strict && !p.groups_ok {
        return Err(Rejection::new(Reason::Inconsistent, "the group descriptors don't make sense"));
    }
    let len = p.sb.volume_bytes().min(src.len().saturating_sub(offset));
    let mut notes = Vec::new();
    if !p.groups_ok {
        notes.push("the group descriptors don't make sense; they may be damaged".into());
    }
    if let foundling_ext::SbCopy::Backup { group } = p.copy {
        notes.push(format!("main superblock is damaged; using the backup in block group {group}"));
    }
    if p.sb.checksum_ok == Some(false) {
        notes.push("superblock checksum mismatch".into());
    }
    if p.sb.has_incompat(foundling_ext::sb::feature::INCOMPAT_ENCRYPT) {
        notes.push(
            "some folders are encrypted (Linux/Android file-based encryption); their files can't be opened here".into(),
        );
    }
    size_note(p.sb.volume_bytes(), len, &mut notes);
    Ok(VolumeCandidate { offset, len, fs: p.sb.kind().into(), found_by, label: p.sb.label.clone(), notes })
}

/// Where an ext volume starts if the sector at `hit` holds one of its
/// superblocks (the primary, 1024 bytes in, or a backup).
pub(crate) fn ext_start(src: &SharedSource, hit: u64) -> Option<u64> {
    foundling_ext::sb::volume_start_of(&**src, hit)
}

impl FileSystem for HfsVolume {
    fn source(&self) -> &SharedSource {
        HfsVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = HfsVolume::info(self);
        VolumeInfo {
            fs: FsKind::HfsPlus,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.block_size,
            cluster_count: i.block_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Deleted files come back from catalog records left in node slack and
    /// in the journal's older copies of catalog nodes. Files macOS
    /// compressed carry [`foundling_core::Evidence::Decmpfs`] (decoded on
    /// restore) or, for LZFSE, [`foundling_core::Evidence::Unsupported`].
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_hfs::ScanProgress as P;
        let opts = foundling_hfs::ScanOptions { orphan_scan: opts.orphan_scan };
        HfsVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::ReadingCatalog { done, total } => ScanProgress::ReadingRecords { done, total },
                P::OrphanScan { done_blocks, total_blocks } => {
                    ScanProgress::OrphanScan { done: done_blocks, total: total_blocks }
                }
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }
}

impl FileSystem for ApfsContainer {
    fn source(&self) -> &SharedSource {
        ApfsContainer::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = ApfsContainer::info(self);
        VolumeInfo {
            fs: FsKind::Apfs,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.block_size,
            cluster_count: i.block_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Each volume of the container is a top-level folder. Deleted files
    /// come back from older checkpoints, older object-map versions,
    /// snapshots and (with the orphan scan) tree nodes left in free space;
    /// snapshots are also offered as earlier versions.
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_apfs::ScanProgress as P;
        let opts = foundling_apfs::ScanOptions { orphan_scan: opts.orphan_scan };
        ApfsContainer::scan(self, opts, &mut |p| {
            progress(match p {
                P::ReadingRecords { done, total } => ScanProgress::ReadingRecords { done, total },
                P::OrphanScan { done, total } => ScanProgress::OrphanScan { done, total },
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }

    fn has_locked_volumes(&self) -> bool {
        ApfsContainer::has_locked_volumes(self)
    }

    fn unlock_embedded(&mut self, secret: &str) -> usize {
        ApfsContainer::unlock_matching(self, secret)
    }
}

impl FileSystem for BtrfsVolume {
    fn source(&self) -> &SharedSource {
        BtrfsVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = BtrfsVolume::info(self);
        VolumeInfo {
            fs: FsKind::Btrfs,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.sector_size,
            cluster_count: i.sector_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Subvolumes and snapshots are folders. Deleted files come back from
    /// older tree roots (backup slots, and with the orphan scan, tree
    /// blocks left in the metadata area), checked against the data
    /// checksums kept from when they were written. Compressed files carry
    /// [`foundling_core::Evidence::Pieces`] (zlib, zstd and LZO, decoded
    /// on restore); encrypted ones are
    /// [`foundling_core::Evidence::Unsupported`].
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_btrfs::ScanProgress as P;
        let opts = foundling_btrfs::ScanOptions { orphan_scan: opts.orphan_scan };
        BtrfsVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::ReadingTrees { blocks } => ScanProgress::WalkingTree { directories: blocks },
                P::OrphanScan { done, total } => ScanProgress::OrphanScan { done, total },
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }
}

impl FileSystem for XfsVolume {
    fn source(&self) -> &SharedSource {
        XfsVolume::source(self)
    }

    fn info(&self) -> VolumeInfo {
        let i = XfsVolume::info(self);
        VolumeInfo {
            fs: FsKind::Xfs,
            label: i.label,
            size_bytes: i.size_bytes,
            cluster_size: i.block_size,
            cluster_count: i.block_count,
            unreadable_metadata_bytes: i.unreadable_metadata_bytes,
        }
    }

    /// Deleted files come back from their freed inodes and from the names
    /// left in folder blocks. A deleted file whose extent list Linux
    /// emptied is listed with its name, size and dates
    /// ([`foundling_core::Recoverability::NameOnly`]); its data is for the
    /// content search to find.
    fn scan(&self, opts: ScanOptions, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
        use foundling_xfs::ScanProgress as P;
        let opts = foundling_xfs::ScanOptions { orphan_scan: opts.orphan_scan };
        XfsVolume::scan(self, opts, &mut |p| {
            progress(match p {
                P::ReadingInodes { done, total } => ScanProgress::ReadingRecords { done, total },
                P::ReadingFolders { folders } => ScanProgress::WalkingTree { directories: folders },
                P::OrphanScan { done_blocks, total_blocks } => {
                    ScanProgress::OrphanScan { done: done_blocks, total: total_blocks }
                }
            })
        })
    }

    fn free_space(&self) -> Vec<Range<u64>> {
        self.free_byte_ranges()
    }
}

/// A Btrfs volume at `offset` (its superblock is 64 KiB in, with copies
/// at 64 MiB and 256 GiB). The chunk tree must be readable.
pub(crate) fn probe_btrfs(src: &SharedSource, offset: u64, found_by: FoundBy) -> Result<VolumeCandidate, Rejection> {
    let p = foundling_btrfs::probe_detailed(&**src, offset)?;
    // Several devices put one after another are one volume.
    let size = p.sb.dev_total_bytes.max(p.span);
    let len = size.min(src.len().saturating_sub(offset));
    let mut notes = p.notes.clone();
    if p.from_mirror {
        notes.push("main superblock is damaged; using a copy".into());
    }
    size_note(size, len, &mut notes);
    let label = (!p.sb.label.is_empty()).then(|| p.sb.label.clone());
    Ok(VolumeCandidate { offset, len, fs: FsKind::Btrfs, found_by, label, notes })
}

/// Where a Btrfs volume starts if the sector at `hit` holds its main
/// superblock (64 KiB in).
pub(crate) fn btrfs_start(s: &[u8; 512], hit: u64) -> Option<u64> {
    foundling_btrfs::sb::looks_like_superblock(s).then(|| hit.checked_sub(64 << 10)).flatten()
}

/// An XFS volume at `offset` (its superblock is its first sector).
/// `strict` (for search hits) requires the first allocation group's
/// headers too: a version 4 superblock has no checksum.
pub(crate) fn probe_xfs(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    strict: bool,
) -> Result<VolumeCandidate, Rejection> {
    let p = foundling_xfs::probe_detailed(&**src, offset)?;
    if strict && !p.ag_headers_ok {
        return Err(Rejection::new(Reason::Inconsistent, "the first allocation group's headers are missing"));
    }
    // Its realtime device, when that follows (storage put together from a
    // data device and its realtime device), is part of the volume.
    let size = p.sb.volume_bytes().max(p.span);
    let len = size.min(src.len().saturating_sub(offset));
    let mut notes = p.notes.clone();
    if p.sb.crc_ok == Some(false) {
        notes.push("superblock checksum mismatch".into());
    }
    size_note(size, len, &mut notes);
    let label = (!p.sb.label.is_empty()).then(|| p.sb.label.clone());
    Ok(VolumeCandidate { offset, len, fs: FsKind::Xfs, found_by, label, notes })
}

/// An APFS container at `offset` (`NXSB` 32 bytes in, checksum right).
/// Encrypted (FileVault) volumes in it are found but stay locked; the
/// notes say so.
pub(crate) fn probe_apfs(src: &SharedSource, offset: u64, found_by: FoundBy) -> Result<VolumeCandidate, Rejection> {
    let p = foundling_apfs::probe_detailed(&**src, offset)?;
    let len = p.size_bytes.min(src.len().saturating_sub(offset));
    let mut notes = p.notes.clone();
    size_note(p.size_bytes, len, &mut notes);
    let label = (!p.volume_names.is_empty()).then(|| p.volume_names.join(", "));
    Ok(VolumeCandidate { offset, len, fs: FsKind::Apfs, found_by, label, notes })
}

/// An HFS+/HFSX volume at `offset` (its header is 1024 bytes in, and a copy
/// 1024 bytes before its end). `ends` are where it may end (a partition's
/// end, or past a search hit on the alternate header), for when the main
/// header is damaged. The catalog must open too.
pub(crate) fn probe_hfs(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    ends: &[u64],
) -> Result<VolumeCandidate, Rejection> {
    let region = foundling_hfs::header::read_header(&**src, offset, ends).map_err(|e| e.rejection())?;
    let h = &region.header;
    let len = h.volume_bytes().min(src.len().saturating_sub(offset));
    let slice: SharedSource = Arc::new(Slice::new(src.clone(), offset, len));
    let rel: Vec<u64> = ends.iter().filter_map(|e| e.checked_sub(offset)).collect();
    let vol = HfsVolume::open_with(slice, &rel).map_err(|e| e.rejection())?;
    let mut notes = Vec::new();
    if region.copy == foundling_hfs::HeaderCopy::Alternate {
        notes.push("main volume header is damaged; using the backup copy at the end of the volume".into());
    }
    if h.hfsx {
        notes.push("case-sensitive (HFSX)".into());
    }
    size_note(h.volume_bytes(), len, &mut notes);
    Ok(VolumeCandidate { offset, len, fs: FsKind::HfsPlus, found_by, label: vol.info().label, notes })
}

/// Where a Mac volume would start if the sector at `hit` holds an HFS+
/// header (main: 1024 bytes in; alternate: 1024 bytes before its end),
/// with the volume end to pass on for the alternate.
pub(crate) fn hfs_starts(src: &SharedSource, hit: u64) -> Vec<(u64, Vec<u64>)> {
    let mut out = Vec::new();
    if let Some(start) = hit.checked_sub(1024) {
        out.push((start, Vec::new()));
    }
    if let Some((start, _)) = foundling_hfs::probe_alternate(&**src, hit) {
        out.push((start, vec![hit + 1024]));
    }
    out
}

/// Whether a sector holds an HFS+ volume header (`H+`/`HX` and version) or
/// the start of an APFS container (`NXSB` 32 bytes in).
pub(crate) fn looks_like_mac_volume(s: &[u8; 512]) -> bool {
    s[0..4] == *b"H+\0\x04" || s[0..4] == *b"HX\0\x05" || s[32..36] == *b"NXSB"
}

/// A note for partitions of the Mac's older Core Storage (FileVault 2 before
/// APFS, and Fusion drives), which Foundling can't read.
pub(crate) fn core_storage_note(p: &foundling_part::Partition) -> Option<String> {
    const CORE_STORAGE: &str = "53746F72-6167-11AA-AA11-00306543ECAC";
    p.gpt_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(CORE_STORAGE)).then(|| {
        "a Mac Core Storage volume (an older Mac's FileVault encryption or a Fusion Drive). Foundling can't read \
         its folders; searching by content still works where it isn't encrypted."
            .to_string()
    })
}

/// A note for partitions an Android phone set up as its own internal
/// storage ("adoptable storage"): they're encrypted with a key that never
/// leaves the phone, so no file system can be found in them.
pub(crate) fn android_note(p: &foundling_part::Partition) -> Option<String> {
    const EXPAND: &str = "193D1EA4-B3CA-11E4-B026-10604B889DCF";
    let typed = p.gpt_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(EXPAND));
    let named = p.name.as_deref() == Some("android_expand");
    (typed || named).then(|| {
        "this card was set up by an Android phone as internal storage. Android encrypts such a card with a key \
         that stays inside that phone, so its files can't be read on a computer. Put it back in the phone it \
         came from (and check the phone's cloud backup); a phone that was reset can't open it either."
            .to_string()
    })
}

/// Notes shared by every probe.
fn size_note(volume_bytes: u64, len: u64, notes: &mut Vec<String>) {
    if volume_bytes > len {
        notes.push("volume extends past the end of the device (truncated image?)".into());
    }
}

/// An exFAT volume at `offset`. `strict` (for search hits) requires the FAT
/// to start with its media signature, which rules out backup boot regions.
pub(crate) fn probe_exfat(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    strict: bool,
) -> Result<VolumeCandidate, Rejection> {
    use foundling_exfat::BootCopy;
    let region = foundling_exfat::boot::read_boot_region(&**src, offset).map_err(|e| e.rejection())?;
    let fat_ok = foundling_exfat::boot::has_fat_signature(&**src, offset, &region.boot);
    if strict && !fat_ok {
        return Err(Rejection::new(Reason::BadMagic, "the FAT doesn't start with its media signature"));
    }
    let len = region.boot.volume_bytes().min(src.len().saturating_sub(offset));
    let mut notes = Vec::new();
    if !fat_ok {
        notes.push("the FAT doesn't start with its usual signature; it may be damaged".into());
    }
    if region.copy == BootCopy::Backup {
        notes.push("main boot region is damaged; using the backup copy".into());
    }
    if !region.checksum_ok {
        notes.push("boot region checksum mismatch".into());
    }
    size_note(region.boot.volume_bytes(), len, &mut notes);
    let label = ExfatVolume::open(Arc::new(Slice::new(src.clone(), offset, len))).ok().and_then(|v| v.info().label);
    Ok(VolumeCandidate { offset, len, fs: FsKind::Exfat, found_by, label, notes })
}

/// A FAT12/16/32 volume at `offset`, with the same `strict` rule.
pub(crate) fn probe_fat(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    strict: bool,
) -> Result<VolumeCandidate, Rejection> {
    use foundling_fat::BootCopy;
    let region = foundling_fat::boot::read_boot_region(&**src, offset).map_err(|e| e.rejection())?;
    let fat_ok = foundling_fat::boot::has_fat_signature(&**src, offset, &region.boot);
    if strict && !fat_ok {
        return Err(Rejection::new(Reason::BadMagic, "the FAT doesn't start with its media signature"));
    }
    let len = region.boot.volume_bytes().min(src.len().saturating_sub(offset));
    let mut notes = Vec::new();
    if !fat_ok {
        notes.push("the FAT doesn't start with its usual signature; it may be damaged".into());
    }
    if region.copy == BootCopy::Backup {
        notes.push("main boot sector is damaged; using the backup copy".into());
    }
    size_note(region.boot.volume_bytes(), len, &mut notes);
    let label = FatVolume::open(Arc::new(Slice::new(src.clone(), offset, len))).ok().and_then(|v| v.info().label);
    Ok(VolumeCandidate { offset, len, fs: region.boot.fat_type.into(), found_by, label, notes })
}

/// An NTFS volume at `offset`. `strict` (for search hits) requires its
/// `$MFT` to be where the boot sector says, which rules out the backup boot
/// sector at the end of every volume being taken for a volume start.
/// `backup_hints` are places its backup boot sector may be (the end of a
/// partition, or a search hit), for when the main one is destroyed.
pub(crate) fn probe_ntfs(
    src: &SharedSource,
    offset: u64,
    found_by: FoundBy,
    strict: bool,
    backup_hints: &[u64],
) -> Result<VolumeCandidate, Rejection> {
    use foundling_ntfs::BootCopy;
    let region =
        foundling_ntfs::boot::read_boot_region_with(&**src, offset, backup_hints).map_err(|e| e.rejection())?;
    if strict && !region.mft_found {
        return Err(Rejection::new(Reason::Inconsistent, "no MFT where the boot sector says"));
    }
    // The backup boot sector sits just past the last sector the volume
    // counts, so the slice includes it.
    let len = region.boot.partition_bytes().min(src.len().saturating_sub(offset));
    let mut notes = Vec::new();
    if !region.mft_found {
        notes.push("the MFT isn't where the boot sector says; it may be damaged".into());
    }
    if region.copy == BootCopy::Backup {
        notes.push("main boot sector is damaged; using the backup copy".into());
    }
    size_note(region.boot.volume_bytes(), len, &mut notes);
    let label = NtfsVolume::open(Arc::new(Slice::new(src.clone(), offset, len))).ok().and_then(|v| v.info().label);
    Ok(VolumeCandidate { offset, len, fs: FsKind::Ntfs, found_by, label, notes })
}

/// Where an NTFS volume starts if the sector at `hit` is its backup boot
/// sector (the copy in its last sector).
pub(crate) fn ntfs_backup_start(src: &SharedSource, hit: u64) -> Option<u64> {
    foundling_ntfs::boot::probe_backup(&**src, hit).map(|(start, _)| start)
}

/// Whether a 512-byte sector could be a boot sector worth probing: exFAT's
/// or NTFS's name, or a FAT-style jump and BPB with the 55 AA signature.
pub(crate) fn looks_like_boot_sector(s: &[u8; 512]) -> bool {
    // ext2/3/4 has no boot sector: its superblock (magic 0xEF53) is 1024
    // bytes into the volume (see `ext_start`).
    if foundling_ext::sb::looks_like_superblock(s) {
        return true;
    }
    // Btrfs keeps its superblock 64 KiB in (see `btrfs_start`); XFS in its
    // first sector, and a copy at the start of every allocation group.
    if foundling_btrfs::sb::looks_like_superblock(s) || foundling_xfs::sb::looks_like_superblock(s) {
        return true;
    }
    if s[510] != 0x55 || s[511] != 0xAA {
        return false;
    }
    if &s[3..11] == b"EXFAT   " || &s[3..11] == b"NTFS    " {
        return true;
    }
    let jump = (s[0] == 0xEB && s[2] == 0x90) || s[0] == 0xE9;
    let bps = u16::from_le_bytes([s[11], s[12]]);
    jump && matches!(bps, 512 | 1024 | 2048 | 4096) && s[13].is_power_of_two() && s[16] != 0
}

/// Where a volume would start if a boot-sector search hit at `hit` were its
/// backup: exFAT keeps a backup boot region 12 sectors in, FAT32 a backup
/// boot sector 6 sectors in.
pub(crate) fn backup_starts(hit: u64) -> impl Iterator<Item = u64> {
    [12u64, 6].into_iter().flat_map(|n| [512u64, 4096].map(|bps| n * bps)).filter_map(move |d| hit.checked_sub(d))
}
