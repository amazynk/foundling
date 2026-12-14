//! The log explains what was missed and why: volumes that wouldn't open
//! and files that came back partly, renamed or not at all.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::sim::FaultySource;
use foundling_block::{MemSource, SharedSource};
use foundling_engine::{DiscoverOptions, ScanOptions, discover, open, recover_to_dir, scan};
use foundling_testkit::fat::{FatImage, FatKind, Layout};
use foundling_testkit::logcap;

#[test]
fn a_corrupted_fat_boot_sector_is_explained() {
    logcap::install();
    let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "BROKEN");
    img.poke(11, &768u16.to_le_bytes()); // 768-byte sectors: no such thing
    let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert!(d.volumes.is_empty(), "{:?}", d.volumes);
    let why = logcap::matching(&["INFO", "partition 1", "no file system Foundling reads"]);
    assert_eq!(why.len(), 1, "{:#?}", logcap::lines());
    assert!(why[0].contains("FAT: implausible field (BytesPerSector)"), "{}", why[0]);
    assert!(why[0].contains("exFAT: bad magic"), "{}", why[0]);
    assert!(why[0].contains("NTFS: bad magic"), "{}", why[0]);
}

#[test]
fn a_fat32_opened_from_its_backup_says_why_the_main_one_was_not_used() {
    logcap::install();
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 512, "BACKUP");
    img.poke(13, &[3]); // 3 sectors per cluster: not a power of two
    let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let why = logcap::matching(&["DEBUG", "main boot sector rejected (implausible field (SectorsPerCluster))"]);
    assert!(!why.is_empty(), "{:#?}", logcap::lines());
}

#[test]
fn restore_logs_partial_files_clashes_and_changed_names() {
    logcap::install();
    let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "RESTORE");
    img.add_file(img.root(), "con.txt", &[7u8; 10_000], Layout::Contiguous);
    let disk: SharedSource = Arc::new(MemSource::new(img.into_bytes()));
    let d = discover(&disk, DiscoverOptions { deep: false });
    let vol = open(&disk, &d.volumes[0]).unwrap();
    let listing = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = listing.entries.iter().find(|e| e.name == "con.txt").unwrap();
    let bad = e.extents[0].offset + 2048;
    let faulty = FaultySource::new(vol.source().clone(), vec![bad..bad + 512]);
    let out = tempfile::tempdir().unwrap();
    recover_to_dir(&faulty, &listing, &[e.id], out.path(), &mut |_| {}).unwrap();
    let rep = recover_to_dir(&faulty, &listing, &[e.id], out.path(), &mut |_| {}).unwrap();
    assert_eq!(rep.incomplete.len(), 1);
    assert!(out.path().join("_con (2).txt").exists());

    let summary = logcap::matching(&["INFO", "restore: 1 files saved", "1 partial (512 bytes unreadable"]);
    assert!(summary.iter().any(|l| l.contains("1 renamed because the name was taken")), "{summary:#?}");
    assert!(summary.iter().all(|l| l.contains("1 names changed") && !l.contains("con")), "{summary:#?}");
    assert!(!logcap::matching(&["DEBUG", "restore: the name \"con.txt\" can't be used", "\"_con.txt\""]).is_empty());
    assert!(!logcap::matching(&["DEBUG", "restore: extent at", "512 bytes", "unreadable, left as zeros"]).is_empty());
    // Names never reach a line above debug.
    for l in logcap::lines() {
        if !l.starts_with("DEBUG") && !l.starts_with("TRACE") {
            assert!(!l.contains("con.txt") && !l.contains("_con"), "a name above debug: {l}");
        }
    }
}
