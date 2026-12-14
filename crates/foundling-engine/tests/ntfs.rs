//! NTFS through the engine: discovery (partition table, whole device,
//! boot-sector search including the backup in the volume's last sector),
//! scanning, carving's free space and restoring to a folder.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Listing, Origin};
use foundling_engine::{
    DiscoverOptions, FoundBy, FsKind, OpenedVolume, ScanOptions, ScanProgress, discover, open, recover_to_dir, scan,
};
use foundling_testkit::ntfs::{FileOptions, Layout, NtfsImage, Piece};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

fn scan_all(v: &OpenedVolume) -> Listing {
    scan(v, ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn disk(bytes: Vec<u8>) -> SharedSource {
    Arc::new(MemSource::new(bytes))
}

#[test]
fn ntfs_in_an_mbr_partition_deleted_file_end_to_end() {
    let mut img = NtfsImage::format(16 * MB, 4096, "BACKUP");
    let docs = img.mkdir(img.root(), "Documents");
    let data = pattern::fake_jpeg(1, 150_000);
    let f = img.add_file(docs, "Holiday.jpg", &data, Layout::Contiguous);
    img.delete(f);
    let disk = disk(img.into_mbr_disk(MB));

    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.offset, v.fs), (MB, FsKind::Ntfs));
    assert_eq!(v.fs.to_string(), "NTFS");
    assert_eq!(v.label.as_deref(), Some("BACKUP"));
    assert_eq!(v.len, 16 * MB, "the slice includes the backup boot sector");
    assert!(matches!(v.found_by, FoundBy::PartitionTable { index: 1, .. }));
    assert!(v.notes.is_empty(), "{:?}", v.notes);

    let vol = open(&disk, v).unwrap();
    let info = vol.info();
    assert_eq!((info.fs, info.cluster_size), (FsKind::Ntfs, 4096));
    let mut saw_records = false;
    let l = scan(&vol, ScanOptions::default(), &mut |p| {
        saw_records |= matches!(p, ScanProgress::ReadingRecords { .. });
        ControlFlow::Continue(())
    });
    assert!(saw_records);
    let e = l.entries.iter().find(|e| e.name == "Holiday.jpg").unwrap();
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(l.path(e.id), ["Documents", "Holiday.jpg"]);

    // The deleted file's clusters are free space, which carving searches.
    let free = vol.fs.free_space();
    assert!(e.extents.iter().all(|x| free.iter().any(|r| r.start <= x.offset && x.end() <= r.end)));

    let out = tempfile::tempdir().unwrap();
    let rep = recover_to_dir(&**vol.source(), &l, &[e.id], out.path(), &mut |_| {}).unwrap();
    assert_eq!(rep.files_written, 1);
    assert!(rep.failed.is_empty() && rep.incomplete.is_empty());
    assert_eq!(std::fs::read(out.path().join("Documents/Holiday.jpg")).unwrap(), data);
}

#[test]
fn ntfs_found_by_its_backup_boot_sector_when_mbr_and_boot_sector_are_gone() {
    let mut img = NtfsImage::format(16 * MB, 4096, "LOST");
    img.add_file(img.root(), "keep.txt", b"still here", Layout::Resident);
    img.poke(0, &[0u8; 512]); // main boot sector gone
    let mut bytes = img.into_mbr_disk(MB);
    bytes[..512].fill(0); // MBR gone
    // Unpartitioned space after the volume, so the backup isn't simply the
    // last sector of the disk.
    bytes.extend(vec![0u8; MB as usize]);
    let disk = disk(bytes);

    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.offset, v.fs, v.found_by.clone()), (MB, FsKind::Ntfs, FoundBy::BootSectorSearch));
    assert_eq!(v.len, 16 * MB);
    assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
    let vol = open(&disk, v).unwrap();
    assert_eq!(vol.info().label.as_deref(), Some("LOST"));
    assert!(scan_all(&vol).entries.iter().any(|e| e.name == "keep.txt"));
}

#[test]
fn ntfs_partition_with_wiped_main_boot_sector_uses_the_partition_end() {
    let mut img = NtfsImage::format(16 * MB, 4096, "PART");
    img.add_file(img.root(), "keep.txt", b"kept", Layout::Resident);
    img.poke(0, &[0u8; 512]);
    let mut bytes = img.into_mbr_disk(MB);
    bytes.extend(vec![0u8; MB as usize]);
    let disk = disk(bytes);
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert!(matches!(v.found_by, FoundBy::PartitionTable { index: 1, .. }), "{:?}", v.found_by);
    assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
    assert!(scan_all(&open(&disk, v).unwrap()).entries.iter().any(|e| e.name == "keep.txt"));
}

#[test]
fn whole_device_ntfs_and_no_phantom_volume_from_the_backup() {
    let img = NtfsImage::format(16 * MB, 4096, "WHOLE");
    let disk = disk(img.into_bytes());
    let d = discover(&disk, DiscoverOptions { deep: true });
    // The backup boot sector in the last sector is not a second volume.
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].offset, d.volumes[0].found_by.clone()), (0, FoundBy::WholeDevice));
}

#[test]
fn sparse_files_restore() {
    let mut img = NtfsImage::format(16 * MB, 4096, "MIXED");
    let base = img.cluster_count() - 50;
    let mut sparse = pattern::bytes(3, 4 * 4096);
    sparse[4096..3 * 4096].fill(0);
    let pieces = vec![
        Piece::At { lcn: base, clusters: 1 },
        Piece::Sparse { clusters: 2 },
        Piece::At { lcn: base + 9, clusters: 1 },
    ];
    img.add_file(img.root(), "disk.vhd", &sparse, Layout::Pieces(pieces));
    let disk = disk(img.into_bytes());
    let d = discover(&disk, DiscoverOptions { deep: false });
    let vol = open(&disk, &d.volumes[0]).unwrap();
    let l = scan_all(&vol);
    let ids: Vec<_> = l.entries.iter().map(|e| e.id).collect();
    let out = tempfile::tempdir().unwrap();
    let rep = recover_to_dir(&**vol.source(), &l, &ids, out.path(), &mut |_| {}).unwrap();
    assert_eq!(rep.files_written, 1);
    assert!(rep.failed.is_empty());
    assert_eq!(std::fs::read(out.path().join("disk.vhd")).unwrap(), sparse);
}

/// Write MBR entry `slot` (0-based) for a partition at `offset`, `len` bytes.
fn mbr_entry(disk: &mut [u8], slot: usize, ty: u8, offset: u64, len: u64) {
    let e = &mut disk[446 + slot * 16..462 + slot * 16];
    e[4] = ty;
    e[8..12].copy_from_slice(&((offset / 512) as u32).to_le_bytes());
    e[12..16].copy_from_slice(&((len / 512) as u32).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
}

#[test]
fn quick_search_finds_ntfs_by_backup_at_the_drive_end_and_before_the_next_volume() {
    // Big enough that each volume's backup boot sector, in its last sector,
    // is well past the first 64 MiB the quick search reads.
    let lost = |label: &str| {
        let mut img = NtfsImage::format(80 * MB, 4096, label);
        img.add_file(img.root(), "keep.txt", label.as_bytes(), Layout::Resident);
        img.poke(0, &[0u8; 512]); // main boot sector gone
        img.into_bytes()
    };

    // 1. The only volume: no partition table, no main boot sector. Its
    //    backup is in the drive's last sector.
    let mut bytes = vec![0u8; MB as usize];
    bytes.extend(lost("AT END"));
    let disk1 = disk(bytes);
    // 2. A lost volume in the gap before a partition the table still knows,
    //    with free space after that partition (so the drive's end is no help).
    let mut bytes = vec![0u8; MB as usize];
    bytes.extend(lost("IN GAP"));
    let ex_at = bytes.len() as u64;
    let ex = foundling_testkit::exfat::ExfatImage::format(8 * MB, 4096, "KNOWN");
    bytes.extend_from_slice(ex.bytes());
    mbr_entry(&mut bytes, 0, 0x07, ex_at, 8 * MB);
    bytes.extend(vec![0u8; 4 * MB as usize]);
    let disk2 = disk(bytes);

    for (disk, label, others) in [(&disk1, "AT END", 0), (&disk2, "IN GAP", 1)] {
        let d = discover(disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1 + others, "{label}: {:?}", d.volumes);
        let v = d.volumes.iter().find(|v| v.fs == FsKind::Ntfs).unwrap_or_else(|| panic!("{label}: {:?}", d.volumes));
        assert_eq!((v.offset, v.len, v.found_by.clone()), (MB, 80 * MB, FoundBy::BootSectorSearch), "{label}");
        assert_eq!(v.label.as_deref(), Some(label));
        assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
        let vol = open(disk, v).unwrap();
        assert!(scan_all(&vol).entries.iter().any(|e| e.name == "keep.txt"), "{label}");
    }
}

#[test]
fn compressed_files_restore_through_the_engine_and_encrypted_ones_are_refused() {
    let mut img = NtfsImage::format(16 * MB, 4096, "MIXED");
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let text = "a line of a compressed log file\n".repeat(5000).into_bytes();
    let f = img.add_file_with(img.root(), "packed.log", &text, Layout::Contiguous, comp);
    let enc = FileOptions { encrypted: true, ..FileOptions::default() };
    img.add_file_with(img.root(), "secret.docx", &pattern::bytes(4, 3 * 4096), Layout::Contiguous, enc);
    img.delete(f);
    let disk = disk(img.into_bytes());
    let d = discover(&disk, DiscoverOptions { deep: false });
    let vol = open(&disk, &d.volumes[0]).unwrap();
    let l = scan_all(&vol);
    let ids: Vec<_> = l.entries.iter().map(|e| e.id).collect();
    let out = tempfile::tempdir().unwrap();
    let rep = recover_to_dir(&**vol.source(), &l, &ids, out.path(), &mut |_| {}).unwrap();
    assert_eq!(rep.files_written, 1);
    assert!(rep.incomplete.is_empty());
    assert_eq!(std::fs::read(out.path().join("packed.log")).unwrap(), text);
    assert_eq!(rep.failed.len(), 1);
    let (path, why) = &rep.failed[0];
    assert!(path.ends_with("secret.docx"));
    assert_eq!(
        why,
        "unsupported: encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted it"
    );
    assert!(!out.path().join("secret.docx").exists(), "no file of ciphertext may be left behind");
}
