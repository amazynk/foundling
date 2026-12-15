//! The recovery engine: one API shared by the CLI and the GUI.
//!
//! ```text
//! discover(source) ──► VolumeCandidate… ──► open() ──► scan() ──► Listing
//!                                                                    │
//!                                       recover_to_dir(selection) ◄──┘
//! ```
//!
//! Volumes are found in three independent ways: the partition tables, a
//! filesystem starting at offset 0, and a search for boot sectors (main or
//! backup). So a wiped or stale partition table doesn't hide a volume.
//!
//! FAT12, FAT16, FAT32, exFAT, NTFS, ext2/3/4, Btrfs, XFS, HFS+ and APFS are read. Each reader plugs in through the
//! [`FileSystem`] trait (see the [`fs`] module).

use std::collections::BTreeMap;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use foundling_block::diag::{Rejection, Tally};
use foundling_block::{BlockSource, SharedSource, Slice, read_tolerant};
use foundling_core::Listing;
use foundling_exfat::ExfatVolume;
use foundling_fat::FatVolume;
use foundling_ntfs::NtfsVolume;
use foundling_part::read_tables;
use serde::{Deserialize, Serialize};

pub mod carving;
pub mod dedup;
pub mod fs;
pub mod locked;
pub mod mend;
mod restore;
pub mod storage;
pub mod triage;
pub mod video;
pub mod vss;
pub use foundling_part::{Partition, Scheme, Table};
pub use fs::{FileSystem, FsKind, ScanOptions, ScanProgress, VolumeInfo};
pub use locked::{LockedVolume, UnlockedVolume, open_unlocked, unlock, unlock_veracrypt_volume};
pub use restore::{
    RecoverError, RecoverProgress, RecoverReport, plain_subdirectory, recover_to_dir, sanitize_component,
};

/// How a volume was found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum FoundBy {
    PartitionTable {
        scheme: Scheme,
        index: u32,
    },
    /// A filesystem starts at byte 0 (no partition table).
    WholeDevice,
    /// Found by searching for boot sectors, not through any partition table.
    BootSectorSearch,
}

/// A filesystem Foundling can open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeCandidate {
    pub offset: u64,
    pub len: u64,
    pub fs: FsKind,
    pub found_by: FoundBy,
    pub label: Option<String>,
    /// Damage noticed while probing, e.g. "main boot region damaged; using backup".
    pub notes: Vec<String>,
}

/// The result of looking for volumes on a source.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Discovery {
    pub table: Table,
    pub volumes: Vec<VolumeCandidate>,
    /// Encrypted volumes (BitLocker, LUKS): found, but they need a key
    /// (see [`unlock`]). Their contents are noise until then.
    pub locked: Vec<LockedVolume>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoverOptions {
    /// Search the whole source for boot sectors. Otherwise only the first
    /// [`QUICK_SEARCH_BYTES`] are searched.
    pub deep: bool,
}

/// How far the quick boot-sector search reaches: it covers the usual
/// partition alignments (1 MiB on PCs, 4 MiB on SD cards).
pub const QUICK_SEARCH_BYTES: u64 = 64 << 20;

/// Find every volume Foundling can open on `src`.
pub fn discover(src: &SharedSource, opts: DiscoverOptions) -> Discovery {
    discover_with(src, opts, &mut |_, _| ControlFlow::Continue(()))
}

/// [`discover`], reporting `(bytes searched, bytes to search)` as the boot
/// sector search goes. Returning `Break` stops the search; whatever was
/// found so far is returned.
pub fn discover_with(
    src: &SharedSource,
    opts: DiscoverOptions,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Discovery {
    let mut table = read_tables(&**src);
    let android: Vec<String> = table.partitions.iter().filter_map(fs::android_note).collect();
    table.notes.extend(android.into_iter().take(1));
    let core_storage: Vec<String> = table.partitions.iter().filter_map(fs::core_storage_note).collect();
    table.notes.extend(core_storage.into_iter().take(1));
    let mut found: BTreeMap<u64, VolumeCandidate> = BTreeMap::new();
    let locked: std::cell::RefCell<BTreeMap<u64, LockedVolume>> = std::cell::RefCell::default();
    let rejected = std::cell::RefCell::new(Tally::new(module_path!(), "discovery: search hits that aren't volumes"));

    // Volumes the tables point to are trusted to start where they say.
    // Search hits are only accepted where a FAT really begins, which rules
    // out the backup boot sectors a few sectors into every volume.
    // `hints` are where an NTFS backup boot sector may be: NTFS keeps it in
    // the volume's last sector, which only the partition's end (or a search
    // hit on the backup itself) reveals.
    let try_at = |offset: u64, found_by: FoundBy, hints: &[u64], found: &mut BTreeMap<u64, VolumeCandidate>| {
        if found.contains_key(&offset) || locked.borrow().contains_key(&offset) {
            return;
        }
        // Encrypted first: a BitLocker To Go header also looks like FAT32.
        if let Some(l) = locked::probe(src, offset, found_by.clone()) {
            locked.borrow_mut().insert(offset, l);
            return;
        }
        let strict = found_by == FoundBy::BootSectorSearch;
        // HFS+ keeps a copy of its header 1024 bytes before the volume's
        // end; a hint sits 512 bytes before an end.
        let hfs_ends: Vec<u64> = hints.iter().map(|h| h + 512).collect();
        type Probe<'a> = Box<dyn Fn() -> Result<VolumeCandidate, Rejection> + 'a>;
        let probes: [(&'static str, Probe<'_>); 8] = [
            ("exFAT", Box::new(|| fs::probe_exfat(src, offset, found_by.clone(), strict))),
            ("NTFS", Box::new(|| fs::probe_ntfs(src, offset, found_by.clone(), strict, hints))),
            ("FAT", Box::new(|| fs::probe_fat(src, offset, found_by.clone(), strict))),
            ("ext", Box::new(|| fs::probe_ext(src, offset, found_by.clone(), strict))),
            ("XFS", Box::new(|| fs::probe_xfs(src, offset, found_by.clone(), strict))),
            ("Btrfs", Box::new(|| fs::probe_btrfs(src, offset, found_by.clone()))),
            ("HFS+", Box::new(|| fs::probe_hfs(src, offset, found_by.clone(), &hfs_ends))),
            ("APFS", Box::new(|| fs::probe_apfs(src, offset, found_by.clone()))),
        ];
        let mut why: Vec<(&'static str, Rejection)> = Vec::new();
        for (name, probe) in &probes {
            match probe() {
                Ok(c) => {
                    found.insert(offset, c);
                    return;
                }
                Err(r) => why.push((name, r)),
            }
        }
        match &found_by {
            FoundBy::BootSectorSearch => {
                let mut t = rejected.borrow_mut();
                for (name, r) in &why {
                    t.note(name, r.reason.as_str(), || format!("at {offset}: {r}"));
                }
            }
            FoundBy::PartitionTable { scheme, index } => log::info!(
                "discovery: partition {index} ({scheme:?}) at {offset}: no file system Foundling reads; {}",
                rejections_text(&why)
            ),
            FoundBy::WholeDevice => {
                log::debug!("discovery: no file system starts at byte 0; {}", rejections_text(&why))
            }
        }
    };

    for p in &table.partitions {
        let end = p.offset.saturating_add(p.len);
        let hints = [512u64, 4096].map(|bps| end.saturating_sub(bps));
        try_at(p.offset, FoundBy::PartitionTable { scheme: p.scheme, index: p.index }, &hints, &mut found);
    }
    try_at(0, FoundBy::WholeDevice, &[], &mut found);

    // The quick search covers the start of the drive. A deep one covers the
    // rest too, except volumes already found: their space is read later
    // anyway (orphan scan, content search), and reading a whole card twice
    // costs people many minutes.
    let quick = src.len().min(QUICK_SEARCH_BYTES);
    let ranges = if opts.deep { uncovered(quick, src.len(), &found) } else { vec![0..quick] };
    let ranges = locked::without(ranges, &locked.borrow().values().cloned().collect::<Vec<_>>());
    let try_hit = |hit: u64, found: &mut BTreeMap<u64, VolumeCandidate>| {
        // The hit may be the *backup* boot sector of a volume whose main
        // boot sector is gone, so try where that volume would start first.
        for start in fs::backup_starts(hit) {
            try_at(start, FoundBy::BootSectorSearch, &[], found);
        }
        // NTFS keeps its backup at the *end* of the volume.
        if let Some(start) = fs::ntfs_backup_start(src, hit) {
            try_at(start, FoundBy::BootSectorSearch, &[hit], found);
        }
        // ext keeps its superblock 1024 bytes in, and backups further on.
        if let Some(start) = fs::ext_start(src, hit) {
            try_at(start, FoundBy::BootSectorSearch, &[], found);
        }
        // Btrfs keeps its superblock 64 KiB in.
        let mut s = [0u8; 512];
        if read_tolerant(&**src, hit, &mut s).is_complete()
            && let Some(start) = fs::btrfs_start(&s, hit)
        {
            try_at(start, FoundBy::BootSectorSearch, &[], found);
        }
        // HFS+ keeps its header 1024 bytes in, and a copy 1024 bytes
        // before the end.
        for (start, ends) in fs::hfs_starts(src, hit) {
            let hints: Vec<u64> = ends.iter().map(|e| e - 512).collect();
            try_at(start, FoundBy::BootSectorSearch, &hints, found);
        }
        try_at(hit, FoundBy::BootSectorSearch, &[], found);
    };
    let hits = search_boot_signatures(&**src, &ranges, progress);
    log::debug!("discovery: {} places look like the start of a volume; checking them", hits.len());
    for &hit in &hits {
        try_hit(hit, &mut found);
    }
    if !opts.deep {
        // NTFS keeps its backup boot sector in a volume's last sector, which
        // can be far past the quick search. A lost volume most likely ends
        // where the drive does, or just before the next volume, so the
        // little stretch before each of those is checked too.
        let mut ends: Vec<u64> = found.keys().copied().chain(table.partitions.iter().map(|p| p.offset)).collect();
        ends.push(src.len());
        let tails = gap_tails(quick, &ends, &found);
        for hit in search_boot_signatures(&**src, &tails, &mut |_, _| ControlFlow::Continue(())) {
            try_hit(hit, &mut found);
        }
    }

    // A search hit just inside another volume is that volume's backup boot
    // sector misread as a volume start, never a volume of its own.
    rejected.borrow().log(log::Level::Debug);
    let mut locked: Vec<LockedVolume> = locked.into_inner().into_values().collect();
    let starts: Vec<u64> = found.keys().copied().chain(locked.iter().map(|l| l.offset)).collect();
    found.retain(|&o, c| {
        let keep = c.found_by != FoundBy::BootSectorSearch || !starts.iter().any(|&s| s < o && o - s <= 12 * 4096);
        if !keep {
            log::debug!("discovery: dropped the {} found at {o}: it's another volume's backup boot sector", c.fs);
        }
        keep
    });
    // A Mac volume found by search inside another Mac volume is one of its
    // own structures (APFS keeps copies of its superblock in the
    // checkpoint area; HFS+ a copy of its header at the end).
    let mac: Vec<(u64, u64)> =
        found.values().filter(|c| matches!(c.fs, FsKind::HfsPlus | FsKind::Apfs)).map(|c| (c.offset, c.len)).collect();
    found.retain(|&o, c| {
        let keep = c.found_by != FoundBy::BootSectorSearch
            || !matches!(c.fs, FsKind::HfsPlus | FsKind::Apfs)
            || !mac.iter().any(|&(s, l)| s < o && o < s + l);
        if !keep {
            log::debug!("discovery: dropped the {} found at {o}: it's a structure inside another Mac volume", c.fs);
        }
        keep
    });
    // An XFS or Btrfs volume found by search inside another one is one of
    // its own structures (XFS keeps a superblock copy in every allocation
    // group; Btrfs copies its superblock at 64 MiB).
    let linux: Vec<(u64, u64)> =
        found.values().filter(|c| matches!(c.fs, FsKind::Xfs | FsKind::Btrfs)).map(|c| (c.offset, c.len)).collect();
    found.retain(|&o, c| {
        let keep = c.found_by != FoundBy::BootSectorSearch
            || !matches!(c.fs, FsKind::Xfs | FsKind::Btrfs)
            || !linux.iter().any(|&(s, l)| s < o && o < s + l);
        if !keep {
            log::debug!("discovery: dropped the {} found at {o}: it's a structure inside another volume", c.fs);
        }
        keep
    });
    // Nothing found inside an encrypted volume is real: it's noise.
    let parts: Vec<(u64, u64)> = table.partitions.iter().map(|p| (p.offset, p.len)).collect();
    locked::fix_lengths(&mut locked, &starts, &parts, src.len());
    found.retain(|&o, c| {
        let keep =
            c.found_by != FoundBy::BootSectorSearch || !locked.iter().any(|l| l.offset < o && o < l.offset + l.len);
        if !keep {
            log::debug!("discovery: dropped the {} found at {o}: it's inside an encrypted volume (noise)", c.fs);
        }
        keep
    });

    Discovery { table, volumes: found.into_values().collect(), locked }
}

/// `"exFAT: bad magic (…); NTFS: …"`.
fn rejections_text(why: &[(&str, Rejection)]) -> String {
    why.iter().map(|(name, r)| format!("{name}: {r}")).collect::<Vec<_>>().join("; ")
}

/// How much is checked before the end of the drive and before each known
/// volume by the quick search: enough for 512- and 4096-byte sectors and
/// the alignment gaps partitioning tools leave.
pub const GAP_TAIL_BYTES: u64 = 1 << 20;

/// The last [`GAP_TAIL_BYTES`] before each of `ends` (volume starts and
/// the drive's end), past `quick`, leaving out found volumes, 512-aligned.
fn gap_tails(quick: u64, ends: &[u64], found: &BTreeMap<u64, VolumeCandidate>) -> Vec<Range<u64>> {
    let mut out: Vec<Range<u64>> = Vec::new();
    let mut ends = ends.to_vec();
    ends.sort_unstable();
    ends.dedup();
    for end in ends {
        let end = end & !511;
        let mut start = end.saturating_sub(GAP_TAIL_BYTES).max(quick);
        // Never search inside a volume already found: only the gap.
        for v in found.values() {
            let v_end = v.offset.saturating_add(v.len).next_multiple_of(512);
            if v.offset < end && v_end > start {
                start = start.max(v_end.min(end));
            }
        }
        if start < end {
            out.push(start..end);
        }
    }
    out
}

/// `0..quick`, plus the parts of `quick..len` no found volume covers,
/// 512-aligned and in order.
fn uncovered(quick: u64, len: u64, found: &BTreeMap<u64, VolumeCandidate>) -> Vec<Range<u64>> {
    let mut out = vec![0..quick];
    let mut pos = quick;
    for v in found.values() {
        let (start, end) = (v.offset & !511, v.offset.saturating_add(v.len).min(len));
        if start > pos {
            out.push(pos..start);
        }
        pos = pos.max(end.next_multiple_of(512).min(len));
    }
    if pos < len {
        out.push(pos..len);
    }
    out.retain(|r| !r.is_empty());
    out
}

/// 512-aligned offsets in `ranges` that look like a boot sector.
/// Progress counts bytes searched out of the ranges' total.
fn search_boot_signatures(
    src: &dyn BlockSource,
    ranges: &[Range<u64>],
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Vec<u64> {
    const CHUNK: usize = 4 << 20;
    let total: u64 = ranges.iter().map(|r| r.end - r.start).sum();
    let mut hits = Vec::new();
    let mut buf = vec![0u8; CHUNK];
    let mut done = 0u64;
    for r in ranges {
        let mut pos = r.start;
        while pos < r.end {
            let n = (r.end - pos).min(CHUNK as u64) as usize;
            let chunk = &mut buf[..n];
            read_tolerant(src, pos, chunk);
            for (i, s) in chunk.as_chunks::<512>().0.iter().enumerate() {
                if fs::looks_like_boot_sector(s) || foundling_crypt::looks_encrypted(s) || fs::looks_like_mac_volume(s)
                {
                    hits.push(pos + (i * 512) as u64);
                }
            }
            pos += n as u64;
            done += n as u64;
            if progress(done, total).is_break() {
                return hits;
            }
        }
    }
    hits
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Exfat(#[from] foundling_exfat::OpenError),
    #[error(transparent)]
    Fat(#[from] foundling_fat::OpenError),
    #[error(transparent)]
    Ntfs(#[from] foundling_ntfs::OpenError),
    #[error(transparent)]
    Ext(#[from] foundling_ext::OpenError),
    #[error(transparent)]
    Hfs(#[from] foundling_hfs::OpenError),
    #[error(transparent)]
    Apfs(#[from] foundling_apfs::OpenError),
    #[error(transparent)]
    Btrfs(#[from] foundling_btrfs::OpenError),
    #[error(transparent)]
    Xfs(#[from] foundling_xfs::OpenError),
}

/// An opened file system, ready to scan.
#[derive(Debug)]
pub struct OpenedVolume {
    pub candidate: VolumeCandidate,
    pub fs: Box<dyn FileSystem>,
}

impl OpenedVolume {
    /// The volume-relative source that listing extents refer to.
    pub fn source(&self) -> &SharedSource {
        self.fs.source()
    }

    pub fn info(&self) -> VolumeInfo {
        self.fs.info()
    }

    pub fn has_locked_volumes(&self) -> bool {
        self.fs.has_locked_volumes()
    }

    pub fn unlock_embedded(&mut self, secret: &str) -> usize {
        self.fs.unlock_embedded(secret)
    }
}

pub fn open(src: &SharedSource, candidate: &VolumeCandidate) -> Result<OpenedVolume, OpenError> {
    let slice: SharedSource = Arc::new(Slice::new(src.clone(), candidate.offset, candidate.len));
    let fs: Box<dyn FileSystem> = match candidate.fs {
        FsKind::Exfat => Box::new(ExfatVolume::open(slice)?),
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => Box::new(FatVolume::open(slice)?),
        FsKind::Ntfs => Box::new(NtfsVolume::open(slice)?),
        FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4 => Box::new(foundling_ext::ExtVolume::open(slice)?),
        FsKind::HfsPlus => Box::new(foundling_hfs::HfsVolume::open(slice)?),
        FsKind::Apfs => Box::new(foundling_apfs::ApfsContainer::open(slice)?),
        FsKind::Btrfs => Box::new(foundling_btrfs::BtrfsVolume::open(slice)?),
        FsKind::Xfs => Box::new(foundling_xfs::XfsVolume::open(slice)?),
    };
    Ok(OpenedVolume { candidate: candidate.clone(), fs })
}

/// Scan a volume. Return `ControlFlow::Break` from `progress` to cancel.
///
/// Deleted files whose data had to be placed by assumption, or that share
/// clusters with another deleted file, are checked by their content: those
/// stored in pieces are put back together, and the rest are never called
/// whole unless their content checks out (see [`mend`]).
pub fn scan(
    vol: &OpenedVolume,
    opts: ScanOptions,
    progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
) -> Listing {
    let mut listing = vol.fs.scan(opts, progress);
    mend::check_deleted_files(vol, &mut listing, &foundling_carve::GapLimits::default());
    listing
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;
    use foundling_testkit::exfat::{ExfatImage, Layout};

    #[test]
    fn finds_partitioned_exfat() {
        let mut img = ExfatImage::format(16 << 20, 4096, "SDCARD");
        img.add_file(img.root(), "a.txt", b"hello", Layout::Contiguous);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(4 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1);
        let v = &d.volumes[0];
        assert_eq!(v.offset, 4 << 20);
        assert_eq!(v.label.as_deref(), Some("SDCARD"));
        assert!(matches!(v.found_by, FoundBy::PartitionTable { index: 1, .. }));
    }

    #[test]
    fn finds_volume_when_partition_table_is_wiped_and_main_boot_sector_destroyed() {
        let mut img = ExfatImage::format(16 << 20, 4096, "LOST");
        img.poke(0, &[0u8; 512]); // main boot sector gone
        let mut disk = img.into_mbr_disk(1 << 20);
        disk[..512].fill(0); // MBR gone
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
        let v = &d.volumes[0];
        assert_eq!(v.offset, 1 << 20);
        assert_eq!(v.found_by, FoundBy::BootSectorSearch);
        assert!(v.notes.iter().any(|n| n.contains("backup")));
        assert!(open(&disk, v).is_ok());
    }

    use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};

    fn scan_all(v: &OpenedVolume) -> Listing {
        scan(v, ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
    }

    #[test]
    fn finds_partitioned_fat32_and_recovers_deleted_file() {
        let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 512, "USBSTICK");
        let f = img.add_file(img.root(), "Report final.docx", b"hello", FatLayout::Contiguous);
        img.delete(f);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
        let v = &d.volumes[0];
        assert_eq!((v.offset, v.fs), (1 << 20, FsKind::Fat32));
        assert_eq!(v.fs.to_string(), "FAT32");
        assert_eq!(v.label.as_deref(), Some("USBSTICK"));
        assert!(matches!(v.found_by, FoundBy::PartitionTable { index: 1, .. }));
        let vol = open(&disk, v).unwrap();
        assert_eq!(vol.info().fs, FsKind::Fat32);
        let l = scan_all(&vol);
        let e = l.entries.iter().find(|e| e.name == "Report final.docx").unwrap();
        assert_eq!(e.origin, foundling_core::Origin::Deleted);
    }

    #[test]
    fn fat16_and_fat12_superfloppies() {
        for (kind, size, cs, want) in
            [(FatKind::Fat16, 16 << 20, 2048, FsKind::Fat16), (FatKind::Fat12, 2 << 20, 1024, FsKind::Fat12)]
        {
            let img = FatImage::format(kind, size, cs, "FLOPPY");
            let disk: SharedSource = Arc::new(MemSource::new(img.into_bytes()));
            let d = discover(&disk, DiscoverOptions { deep: false });
            assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
            assert_eq!(d.volumes[0].found_by, FoundBy::WholeDevice);
            assert_eq!(d.volumes[0].fs, want);
            assert_eq!(d.volumes[0].fs.to_string(), format!("{want:?}").to_uppercase());
        }
    }

    #[test]
    fn finds_fat32_by_its_backup_boot_sector_when_mbr_and_boot_sector_are_gone() {
        let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 512, "LOST");
        img.add_file(img.root(), "keep.txt", b"still here", FatLayout::Contiguous);
        img.poke(0, &[0u8; 512]); // main boot sector gone
        let mut disk = img.into_mbr_disk(1 << 20);
        disk[..512].fill(0); // MBR gone
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
        let v = &d.volumes[0];
        assert_eq!((v.offset, v.fs, v.found_by.clone()), (1 << 20, FsKind::Fat32, FoundBy::BootSectorSearch));
        assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
        let vol = open(&disk, v).unwrap();
        assert!(scan_all(&vol).entries.iter().any(|e| e.name == "keep.txt"));
    }

    #[test]
    fn deep_search_skips_found_volumes_but_finds_lost_ones_after_them() {
        // A healthy exFAT partition, then a FAT32 volume no table points to.
        let card = ExfatImage::format(96 << 20, 32 * 1024, "CARD");
        let mut disk = card.into_mbr_disk(1 << 20);
        let lost_at = disk.len() as u64;
        let mut lost = FatImage::format(FatKind::Fat32, 34 << 20, 512, "LOST");
        lost.add_file(lost.root(), "old.txt", b"from before", FatLayout::Contiguous);
        disk.extend_from_slice(&lost.into_bytes());
        let len = disk.len() as u64;
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let mut searched = 0;
        let d = discover_with(&disk, DiscoverOptions { deep: true }, &mut |_, total| {
            searched = total;
            ControlFlow::Continue(())
        });
        let found: Vec<(u64, FsKind)> = d.volumes.iter().map(|v| (v.offset, v.fs)).collect();
        assert_eq!(found, [(1 << 20, FsKind::Exfat), (lost_at, FsKind::Fat32)]);
        // The start of the drive and what lies past the partition, not the
        // partition itself.
        assert_eq!(searched, QUICK_SEARCH_BYTES + (len - lost_at));
    }

    #[test]
    fn search_finds_each_volume_once() {
        // No partition table, healthy boot sectors: the FAT32 backup boot
        // sector 6 sectors in must not show up as a second volume.
        let fat = FatImage::format(FatKind::Fat32, 34 << 20, 512, "ONE");
        let mut disk = fat.into_mbr_disk(1 << 20);
        disk[..512].fill(0);
        let ex = ExfatImage::format(8 << 20, 4096, "TWO");
        disk.extend_from_slice(ex.bytes());
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let d = discover(&disk, DiscoverOptions { deep: true });
        let got: Vec<(u64, FsKind)> = d.volumes.iter().map(|v| (v.offset, v.fs)).collect();
        assert_eq!(got, vec![(1 << 20, FsKind::Fat32), ((1 << 20) + (34 << 20), FsKind::Exfat)]);
    }

    #[test]
    fn superfloppy() {
        let img = ExfatImage::format(8 << 20, 4096, "STICK");
        let disk: SharedSource = Arc::new(MemSource::new(img.into_bytes()));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1);
        assert_eq!(d.volumes[0].found_by, FoundBy::WholeDevice);
    }
}
