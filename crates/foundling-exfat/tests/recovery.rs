//! End-to-end recovery scenarios on images built by `foundling-testkit`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource, sim::FaultySource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_exfat::{BootCopy, ExfatVolume, ScanOptions};
use foundling_testkit::exfat::{DeletePolicy, ExfatImage, Layout};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

fn open(bytes: Vec<u8>) -> ExfatVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    ExfatVolume::open(src).expect("volume should open")
}

fn scan(vol: &ExfatVolume) -> Listing {
    vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found in {:#?}", names(l)))
}

fn names(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn restored(vol: &ExfatVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "unexpected unreadable ranges: {:?}", rep.unreadable);
    out
}

#[test]
fn lists_live_tree() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let data = pattern::fake_jpeg(1, 30_000);
    img.add_file(cam, "IMG_0001.JPG", &data, Layout::Contiguous);
    let vol = open(img.into_bytes());

    let info = vol.info();
    assert_eq!(info.label.as_deref(), Some("CARD"));
    assert!(info.boot_checksum_ok && info.bitmap_readable && info.upcase_from_volume);

    let l = scan(&vol);
    let f = find(&l, "IMG_0001.JPG");
    assert_eq!(f.origin, Origin::Live);
    assert_eq!(l.path(f.id), ["DCIM", "100CANON", "IMG_0001.JPG"]);
    assert!(f.evidence.contains(&Evidence::MetadataChecksumValid));
    assert!(f.evidence.contains(&Evidence::NameHashValid));
    assert_eq!(restored(&vol, f), data);
}

#[test]
fn recovers_deleted_contiguous_file_exactly() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let data = pattern::fake_jpeg(7, 123_457);
    let f = img.add_file(dcim, "IMG_0042.JPG", &data, Layout::Contiguous);
    img.delete(f);
    let vol = open(img.into_bytes());
    let l = scan(&vol);

    let e = find(&l, "IMG_0042.JPG");
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(e.recoverability, Recoverability::Full);
    assert!(e.evidence.contains(&Evidence::MetadataChecksumValid));
    assert!(e.evidence.contains(&Evidence::ContiguousByFlag));
    assert_eq!(l.path(e.id), ["DCIM", "IMG_0042.JPG"]);
    assert_eq!(e.modified.map(|t| t.year), Some(2024));
    assert_eq!(restored(&vol, e), data);
}

#[test]
fn recovers_fragmented_deleted_file_when_fat_survives() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    img.delete_policy = DeletePolicy::KeepFat;
    let base = img.cluster_count() - 30;
    let data = pattern::bytes(9, 3 * 4096 - 100);
    let f = img.add_file(img.root(), "video.mp4", &data, Layout::Chain(vec![base + 10, base, base + 4]));
    img.delete(f);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let e = find(&l, "video.mp4");
    assert!(e.evidence.contains(&Evidence::ChainFollowed));
    assert_eq!(restored(&vol, e), data);
}

#[test]
fn zeroed_chain_falls_back_to_contiguity_and_says_so() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    img.delete_policy = DeletePolicy::ZeroFat;
    let base = img.cluster_count() - 30;
    let data = pattern::bytes(10, 2 * 4096);
    let f = img.add_file(img.root(), "frag.bin", &data, Layout::Chain(vec![base, base + 1]));
    img.delete(f);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let e = find(&l, "frag.bin");
    assert!(e.evidence.contains(&Evidence::ContiguityAssumed));
    // This chain happened to be contiguous, so the guess is right.
    assert_eq!(restored(&vol, e), data);
}

#[test]
fn reports_partially_overwritten_file() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let old = pattern::bytes(11, 10 * 4096);
    let f = img.add_file(img.root(), "old.mov", &old, Layout::Contiguous);
    let first = img.clusters(f)[0];
    img.delete(f);
    // New data lands on 3 of the 10 freed clusters.
    img.add_file(img.root(), "new.jpg", &pattern::bytes(12, 3 * 4096), Layout::ContiguousAt(first + 2));
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let e = find(&l, "old.mov");
    assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 70 });
    assert!(e.evidence.contains(&Evidence::ClustersInUse { in_use: 3, total: 10 }));
}

#[test]
fn deleted_folder_and_its_contents() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let trip = img.mkdir(dcim, "Holiday", 1);
    let a = pattern::fake_jpeg(20, 5000);
    let b = pattern::fake_jpeg(21, 70_000);
    img.add_file(trip, "beach.jpg", &a, Layout::Contiguous);
    img.add_file(trip, "sunset.jpg", &b, Layout::Contiguous);
    img.delete(trip);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let sunset = find(&l, "sunset.jpg");
    assert_eq!(l.path(sunset.id), ["DCIM", "Holiday", "sunset.jpg"]);
    assert_eq!(sunset.origin, Origin::Deleted);
    assert_eq!(find(&l, "Holiday").origin, Origin::Deleted);
    assert_eq!(restored(&vol, sunset), b);
    assert_eq!(restored(&vol, find(&l, "beach.jpg")), a);
}

#[test]
fn quick_format_recovers_subfolders_via_orphan_scan() {
    let mut img = ExfatImage::format(32 * MB, 4096, "CANON");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let photos: Vec<Vec<u8>> = (0..5).map(|i| pattern::fake_jpeg(100 + i, 40_000 + i as usize * 1000)).collect();
    for (i, p) in photos.iter().enumerate() {
        img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, Layout::Contiguous);
    }
    img.add_file(img.root(), "rootfile.txt", b"top level", Layout::Contiguous);
    img.quick_format();
    let vol = open(img.into_bytes());

    // Without the orphan scan, a quick-formatted card looks empty.
    let quick = vol.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
    assert!(quick.entries.iter().all(|e| e.name != "IMG_0001.JPG"));

    let l = scan(&vol);
    for (i, p) in photos.iter().enumerate() {
        let e = find(&l, &format!("IMG_{:04}.JPG", i + 1));
        assert_eq!(e.origin, Origin::Orphaned);
        assert_eq!(e.recoverability, Recoverability::Full);
        let path = l.path(e.id);
        // DCIM's own entry lived in the old root, which the format replaced, so
        // its name is gone. 100CANON's entry lived in DCIM's cluster, so it survives.
        assert_eq!(path[0], "Lost folders");
        assert_eq!(&path[2..], ["100CANON", &format!("IMG_{:04}.JPG", i + 1)]);
        assert_eq!(&restored(&vol, e), p);
    }
    // Root-level names are gone: that cluster was overwritten by the new root.
    assert!(l.entries.iter().all(|e| e.name != "rootfile.txt"));
}

#[test]
fn overwrite_before_quick_format_is_still_detected() {
    let mut img = ExfatImage::format(32 * MB, 4096, "CARD");
    let cam = img.mkdir(img.root(), "100CANON", 1);
    let old = img.add_file(cam, "IMG_0004.JPG", &pattern::fake_jpeg(4, 10 * 4096), Layout::Contiguous);
    let first = img.clusters(old)[0];
    img.delete(old);
    let newer = pattern::fake_jpeg(7, 4 * 4096);
    img.add_file(cam, "IMG_0007.JPG", &newer, Layout::ContiguousAt(first + 6));
    img.quick_format();
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    // The new bitmap is empty, but the surviving entries show the overlap.
    let e = find(&l, "IMG_0004.JPG");
    assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 60 });
    assert!(e.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 4 }));
    let n = find(&l, "IMG_0007.JPG");
    assert_eq!(n.recoverability, Recoverability::Full);
    assert_eq!(restored(&vol, n), newer);
}

/// Two deleted records, the same time on both, claim the same clusters: an
/// older photo stored contiguously (no FAT chain), and a later one whose
/// first piece reused its clusters and whose chain Windows left in place.
/// The chain shows which one wrote there last.
#[test]
fn same_time_overlap_goes_to_the_record_whose_chain_runs_there() {
    let mut img = ExfatImage::format(32 * MB, 4096, "CARD");
    let cam = img.mkdir(img.root(), "100CANON", 1);
    let old = img.add_file(cam, "IMG_0101.JPG", &pattern::fake_jpeg(1, 6 * 4096), Layout::Contiguous);
    let live = img.add_file(cam, "IMG_0102.JPG", &pattern::fake_jpeg(2, 3 * 4096), Layout::Contiguous);
    let gap = img.clusters(old).to_vec();
    img.delete(old);
    let end = img.clusters(live).last().copied().unwrap() + 1;
    let mut chain = gap.clone();
    chain.extend(end..end + 4);
    let newer = pattern::fake_jpeg(3, 10 * 4096);
    let n = img.add_file(cam, "IMG_0301.JPG", &newer, Layout::Chain(chain));
    img.delete(n);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let e = find(&l, "IMG_0301.JPG");
    assert!(e.evidence.contains(&Evidence::ChainFollowed));
    assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert_eq!(restored(&vol, e), newer);
    let o = find(&l, "IMG_0101.JPG");
    assert!(o.evidence.contains(&Evidence::ContiguousByFlag));
    assert_eq!(o.recoverability, Recoverability::NameOnly, "{:?}", o.evidence);
    assert!(o.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 6 }));
}

#[test]
fn falls_back_to_backup_boot_region() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let data = pattern::bytes(30, 9000);
    img.add_file(img.root(), "keep.bin", &data, Layout::Contiguous);
    img.poke(100, &[0xFF; 8]); // corrupt the main boot sector (serial and revision)
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().boot_copy, BootCopy::Backup);
    assert!(vol.info().boot_checksum_ok);
    let l = scan(&vol);
    assert_eq!(restored(&vol, find(&l, "keep.bin")), data);
}

#[test]
fn bad_sectors_degrade_instead_of_aborting() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    let a = pattern::bytes(40, 20_000);
    let fa = img.add_file(img.root(), "a.bin", &a, Layout::Contiguous);
    let b = pattern::bytes(41, 20_000);
    img.add_file(img.root(), "b.bin", &b, Layout::Contiguous);
    let bad_at = img.cluster_off(img.clusters(fa)[1]) + 512;
    let src: SharedSource = Arc::new(FaultySource::new(MemSource::new(img.into_bytes()), vec![bad_at..bad_at + 512]));
    let vol = ExfatVolume::open(src).unwrap();
    let l = scan(&vol);

    let ea = find(&l, "a.bin");
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), ea, &mut out).unwrap();
    assert_eq!(rep.unreadable, vec![4096 + 512..4096 + 1024]);
    assert_eq!(&out[..4096 + 512], &a[..4096 + 512]);
    assert_eq!(&out[4096 + 1024..], &a[4096 + 1024..]);
    assert_eq!(restored(&vol, find(&l, "b.bin")), b);
}

#[test]
fn reused_slots_dont_produce_garbage() {
    let mut img = ExfatImage::format(16 * MB, 4096, "CARD");
    img.reuse_deleted_slots = true;
    let f =
        img.add_file(img.root(), "a much longer original file name.jpg", &pattern::bytes(50, 100), Layout::Contiguous);
    img.delete(f);
    // A shorter set takes over the start of the deleted set's slots.
    img.add_file(img.root(), "x.txt", &pattern::bytes(51, 100), Layout::Contiguous);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    assert_eq!(find(&l, "x.txt").origin, Origin::Live);
    // Only survivors with a valid checksum or name hash appear; no half-entries.
    for e in &l.entries {
        if e.origin == Origin::Deleted {
            assert!(
                e.evidence.contains(&Evidence::MetadataChecksumValid) || e.evidence.contains(&Evidence::NameHashValid)
            );
        }
    }
}

#[test]
fn reads_real_mkfs_exfat_volume() {
    let Some(mkfs) = foundling_testkit::find_tool("mkfs.exfat") else {
        eprintln!("mkfs.exfat not installed; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("real.img");
    std::fs::write(&path, vec![0u8; (64 * MB) as usize]).unwrap();
    let out = std::process::Command::new(mkfs).args(["-c", "32K", "-L", "REALFS"]).arg(&path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let vol = open(std::fs::read(&path).unwrap());
    let info = vol.info();
    assert_eq!(info.label.as_deref(), Some("REALFS"));
    assert_eq!(info.cluster_size, 32 * 1024);
    assert!(info.boot_checksum_ok && info.bitmap_readable && info.upcase_from_volume);
    assert!(scan(&vol).entries.iter().all(|e| e.origin == Origin::Synthetic || e.origin == Origin::Live));
}
