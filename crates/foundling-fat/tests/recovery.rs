//! End-to-end recovery scenarios on images built by `foundling-testkit`,
//! for each of FAT12, FAT16 and FAT32.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource, sim::FaultySource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_fat::{BootCopy, FatType, FatVolume, ScanOptions, ScanProgress};
use foundling_testkit::fat::{Clock, DEFAULT_CLOCK, FatImage, FatKind, Layout};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

/// One image of each type: `(kind, size, cluster size)`. FAT32 is sized to
/// have the specification's minimum of 65 525 clusters.
const KINDS: [(FatKind, u64, u64); 3] =
    [(FatKind::Fat12, 4 * MB, 1024), (FatKind::Fat16, 16 * MB, 2048), (FatKind::Fat32, 34 * MB, 512)];

fn each(mut f: impl FnMut(FatImage, &str)) {
    for (kind, size, cs) in KINDS {
        f(FatImage::format(kind, size, cs, "CARD"), &format!("{kind:?}"));
    }
}

fn open(bytes: Vec<u8>) -> FatVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    FatVolume::open(src).expect("volume should open")
}

fn scan(vol: &FatVolume) -> Listing {
    vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found in {:#?}", names(l)))
}

fn names(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn restored(vol: &FatVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "unexpected unreadable ranges: {:?}", rep.unreadable);
    out
}

#[test]
fn lists_live_tree() {
    each(|mut img, what| {
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "100CANON");
        let data = pattern::fake_jpeg(1, 30_000);
        img.add_file(cam, "IMG_0001.JPG", &data, Layout::Contiguous);
        img.add_file(img.root(), "readme.txt", b"hello", Layout::Contiguous);
        img.add_file(img.root(), "My holiday notes.txt", b"sunny", Layout::Contiguous);
        let kind = img.kind();
        let vol = open(img.into_bytes());

        let info = vol.info();
        assert_eq!(info.label.as_deref(), Some("CARD"), "{what}");
        assert_eq!(
            info.fat_type,
            match kind {
                FatKind::Fat12 => FatType::Fat12,
                FatKind::Fat16 => FatType::Fat16,
                FatKind::Fat32 => FatType::Fat32,
            }
        );
        assert!(info.fat_readable && info.boot_copy == BootCopy::Main, "{what}");
        assert_eq!(info.fsinfo_free_clusters.is_some(), kind == FatKind::Fat32, "{what}");

        let l = scan(&vol);
        let f = find(&l, "IMG_0001.JPG");
        assert_eq!(f.origin, Origin::Live);
        assert_eq!(l.path(f.id), ["DCIM", "100CANON", "IMG_0001.JPG"], "{what}");
        assert!(f.evidence.contains(&Evidence::ChainFollowed));
        let m = f.modified.unwrap();
        assert_eq!((m.year, m.month, m.day, m.hour, m.minute, m.second), (2024, 6, 1, 12, 30, 10));
        assert_eq!(restored(&vol, f), data, "{what}");
        assert_eq!(restored(&vol, find(&l, "readme.txt")), b"hello");
        let long = find(&l, "My holiday notes.txt");
        assert!(long.evidence.contains(&Evidence::MetadataChecksumValid));
        assert_eq!(restored(&vol, long), b"sunny");
        assert!(l.entries.iter().all(|e| e.origin == Origin::Live), "{what}: {:#?}", names(&l));
    });
}

#[test]
fn follows_fragmented_live_chain() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let base = img.cluster_count() - 30;
        let data = pattern::bytes(9, 3 * cs - 100);
        img.add_file(img.root(), "video.mp4", &data, Layout::Chain(vec![base + 10, base, base + 4]));
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "video.mp4");
        assert!(e.evidence.contains(&Evidence::ChainFollowed), "{what}");
        assert_eq!(e.extents.len(), 3);
        assert_eq!(restored(&vol, e), data, "{what}");
    });
}

#[test]
fn recovers_deleted_file_with_long_name_exactly() {
    each(|mut img, what| {
        let dcim = img.mkdir(img.root(), "DCIM");
        let data = pattern::fake_jpeg(7, 123_457);
        let f = img.add_file(dcim, "Holiday photo.jpg", &data, Layout::Contiguous);
        img.delete(f);
        let vol = open(img.into_bytes());
        let l = scan(&vol);

        let e = find(&l, "Holiday photo.jpg");
        assert_eq!(e.origin, Origin::Deleted, "{what}");
        assert_eq!(e.recoverability, Recoverability::Full);
        assert!(e.evidence.contains(&Evidence::MarkedDeleted));
        assert!(e.evidence.contains(&Evidence::ContiguityAssumed));
        assert!(!e.evidence.iter().any(|v| matches!(v, Evidence::FirstCharacterUnknown { .. })));
        assert_eq!(l.path(e.id), ["DCIM", "Holiday photo.jpg"]);
        assert_eq!(e.modified.map(|t| t.year), Some(2024));
        assert_eq!(restored(&vol, e), data, "{what}");
    });
}

#[test]
fn deleted_short_name_gets_substitute_first_character() {
    each(|mut img, what| {
        let data = pattern::bytes(8, 5000);
        let f = img.add_file(img.root(), "PHOTO.JPG", &data, Layout::Contiguous);
        let g = img.add_file(img.root(), "notes.txt", b"lowercase", Layout::Contiguous);
        img.delete(f);
        img.delete(g);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "_HOTO.JPG");
        assert!(e.evidence.contains(&Evidence::FirstCharacterUnknown { substitute: '_' }), "{what}");
        assert_eq!(restored(&vol, e), data);
        // The case flags survive deletion.
        assert_eq!(restored(&vol, find(&l, "_otes.txt")), b"lowercase");
    });
}

#[test]
fn deleted_file_written_around_a_live_one() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let first = img.cluster_count() - 40;
        // An older live file sits in the middle; the deleted file was written around it.
        let live = pattern::bytes(1, 2 * cs);
        img.add_file(img.root(), "old.txt", &live, Layout::ContiguousAt(first + 2));
        img.clock = Clock { year: 2025, ..DEFAULT_CLOCK };
        let data = pattern::bytes(2, 5 * cs);
        let chain = vec![first, first + 1, first + 4, first + 5, first + 6];
        let f = img.add_file(img.root(), "around.bin", &data, Layout::Chain(chain));
        img.delete(f);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "_round.bin");
        assert!(e.evidence.contains(&Evidence::SkippedClustersInUse { clusters: 2 }), "{what}: {:?}", e.evidence);
        assert_eq!(e.recoverability, Recoverability::Full);
        assert_eq!(restored(&vol, e), data, "{what}");
    });
}

/// Two deleted files whose pieces interleave: following the next free
/// clusters from the newer one runs into the start of the older one. That
/// start is the older file's (its record names it, and it begins the way a
/// movie does), so the newer file's run stops counting there, and the older
/// file isn't written off as overwritten.
#[test]
fn assumed_run_stops_at_another_deleted_files_start() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let first = img.cluster_count() - 60;
        let movie = foundling_testkit::samples::bmff_movie(3, b"isom", 10 * cs);
        let nm = movie.len().div_ceil(cs) as u32;
        img.add_file(img.root(), "keep.txt", &pattern::bytes(1, 2 * cs), Layout::ContiguousAt(first + 4));
        let m = img.add_file(img.root(), "MOVIE.MP4", &movie, Layout::ContiguousAt(first + 6));
        img.clock = Clock { year: 2025, ..DEFAULT_CLOCK };
        let photo = pattern::bytes(2, 10 * cs);
        let after = first + 6 + nm;
        let chain: Vec<u32> = (first..first + 4).chain(after..after + 6).collect();
        let p = img.add_file(img.root(), "PHOTO.BIN", &photo, Layout::Chain(chain));
        img.delete(m);
        img.delete(p);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let photo_e = find(&l, "_HOTO.BIN");
        // Its first 4 clusters, then (past the live file) the movie's start.
        assert_eq!(photo_e.recoverability, Recoverability::Partial { intact_percent: 40 }, "{what}");
        assert!(photo_e.evidence.contains(&Evidence::ClustersInUse { in_use: 6, total: 10 }), "{what}");
        let movie_e = find(&l, "_OVIE.MP4");
        assert_eq!(movie_e.recoverability, Recoverability::Full, "{what}: {:?}", movie_e.evidence);
        assert!(!movie_e.evidence.iter().any(|v| matches!(v, Evidence::OverlapsNewerFile { .. })), "{what}");
        assert_eq!(restored(&vol, movie_e), movie, "{what}");
    });
}

#[test]
fn reports_partially_overwritten_file() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let old = pattern::bytes(11, 10 * cs);
        let f = img.add_file(img.root(), "old.mov", &old, Layout::Contiguous);
        let first = img.clusters(f)[0];
        img.delete(f);
        // A later file lands on 3 of the 10 freed clusters.
        img.clock = Clock { year: 2025, ..DEFAULT_CLOCK };
        img.add_file(img.root(), "new.jpg", &pattern::bytes(12, 3 * cs), Layout::ContiguousAt(first + 2));
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "_ld.mov");
        assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 70 }, "{what}");
        assert!(e.evidence.contains(&Evidence::ClustersInUse { in_use: 3, total: 10 }));
        assert!(!e.evidence.iter().any(|v| matches!(v, Evidence::SkippedClustersInUse { .. })));
    });
}

#[test]
fn overwritten_from_the_first_cluster() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let f = img.add_file(img.root(), "gone.bin", &pattern::bytes(13, 4 * cs), Layout::Contiguous);
        let first = img.clusters(f)[0];
        img.delete(f);
        img.add_file(img.root(), "taker.bin", &pattern::bytes(14, 4 * cs), Layout::ContiguousAt(first));
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "_one.bin");
        assert_eq!(e.recoverability, Recoverability::NameOnly, "{what}");
    });
}

/// A folder created (then deleted) after a file was deleted can take the
/// file's first cluster. The FAT shows both free, but the folder's entries
/// are there now, so the file's data isn't whole.
#[test]
fn deleted_folder_over_deleted_file_is_noticed() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let f = img.add_file(img.root(), "Report final.pdf", &pattern::bytes(60, 6 * cs), Layout::Contiguous);
        let first = img.clusters(f)[0];
        img.delete(f);
        img.clock = Clock { year: 2025, ..DEFAULT_CLOCK };
        let d = img.mkdir(img.root(), "Later");
        assert_eq!(img.clusters(d)[0], first, "{what}: first fit should reuse the cluster");
        img.add_file(d, "inside.txt", b"x", Layout::Contiguous);
        img.delete(d);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let e = find(&l, "Report final.pdf");
        // One cluster holds the folder now, the next the (newer) file inside it.
        assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 66 }, "{what}: {:?}", e.evidence);
        assert_eq!(find(&l, "Later").origin, Origin::Deleted);
    });
}

#[test]
fn deleted_folder_and_its_contents() {
    each(|mut img, what| {
        let dcim = img.mkdir(img.root(), "DCIM");
        let trip = img.mkdir(dcim, "Holiday 2024");
        let inner = img.mkdir(trip, "Day one");
        let a = pattern::fake_jpeg(20, 5000);
        let b = pattern::fake_jpeg(21, 70_000);
        let c = pattern::fake_jpeg(22, 3000);
        img.add_file(trip, "beach.jpg", &a, Layout::Contiguous);
        img.add_file(trip, "Sunset over the sea.jpg", &b, Layout::Contiguous);
        img.add_file(inner, "IMG_0001.JPG", &c, Layout::Contiguous);
        img.delete(trip);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let sunset = find(&l, "Sunset over the sea.jpg");
        assert_eq!(l.path(sunset.id), ["DCIM", "Holiday 2024", "Sunset over the sea.jpg"], "{what}");
        assert_eq!(sunset.origin, Origin::Deleted);
        assert_eq!(find(&l, "Holiday 2024").origin, Origin::Deleted);
        assert_eq!(restored(&vol, sunset), b);
        assert_eq!(restored(&vol, find(&l, "_each.jpg")), a);
        let deep = find(&l, "_MG_0001.JPG");
        assert_eq!(l.path(deep.id), ["DCIM", "Holiday 2024", "Day one", "_MG_0001.JPG"], "{what}");
        assert_eq!(restored(&vol, deep), c);
    });
}

#[test]
fn deleted_folder_spanning_several_clusters() {
    each(|mut img, what| {
        let cs = img.cluster_size();
        let dir = img.mkdir(img.root(), "Many");
        let n = cs / 32 * 2; // grows the folder to 3+ clusters (long names take 2 slots)
        let mut files = Vec::new();
        for i in 0..n {
            let data = pattern::bytes(300 + i, 100);
            img.add_file(dir, &format!("file number {i}.dat"), &data, Layout::Contiguous);
            files.push(data);
        }
        assert!(img.clusters(dir).len() >= 3, "{what}");
        img.delete(dir);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        // The folder grew in steps, between files, so its later clusters
        // aren't next to its first one. They're joined back (see
        // `tests/folder_growth.rs`), names split across a step included.
        for e in l.entries.iter().filter(|e| !e.is_dir() && e.size == 100) {
            let data = restored(&vol, e);
            let i =
                files.iter().position(|f| *f == data).unwrap_or_else(|| panic!("{what}: wrong data for {}", e.name));
            assert_eq!(e.name, format!("file number {i}.dat"), "{what}");
            assert_eq!(l.path(e.id), ["Many", e.name.as_str()], "{what}");
        }
        assert_eq!(l.entries.iter().filter(|e| !e.is_dir() && e.size == 100).count(), files.len(), "{what}");
        assert!(l.entries.iter().all(|e| e.name != "Lost folders"), "{what}: {:#?}", names(&l));
    });
}

#[test]
fn quick_format_recovers_subfolders_via_lost_folder_scan() {
    each(|mut img, what| {
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "100CANON");
        let photos: Vec<Vec<u8>> = (0..5).map(|i| pattern::fake_jpeg(100 + i, 40_000 + i as usize * 1000)).collect();
        for (i, p) in photos.iter().enumerate() {
            img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, Layout::Contiguous);
        }
        img.add_file(cam, "A long camera file name.MOV", &pattern::bytes(5, 9000), Layout::Contiguous);
        img.add_file(img.root(), "rootfile.txt", b"top level", Layout::Contiguous);
        img.quick_format();
        let vol = open(img.into_bytes());

        let quick = vol.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
        assert!(quick.entries.iter().all(|e| e.name != "IMG_0001.JPG"), "{what}");

        let l = scan(&vol);
        for (i, p) in photos.iter().enumerate() {
            let e = find(&l, &format!("IMG_{:04}.JPG", i + 1));
            assert_eq!(e.origin, Origin::Orphaned, "{what}");
            assert_eq!(e.recoverability, Recoverability::Full);
            let path = l.path(e.id);
            // DCIM's own entry lived in the old root, which the format
            // replaced, so its name is gone. 100CANON's entry lived in
            // DCIM's cluster, so it survives.
            assert_eq!(path[0], "Lost folders", "{what}");
            assert_eq!(&path[2..], ["100CANON", &format!("IMG_{:04}.JPG", i + 1)], "{what}");
            assert_eq!(&restored(&vol, e), p);
        }
        assert_eq!(restored(&vol, find(&l, "A long camera file name.MOV")), pattern::bytes(5, 9000));
        assert!(l.entries.iter().all(|e| e.name != "rootfile.txt"), "{what}");
    });
}

#[test]
fn lost_folder_scan_reports_progress_and_can_stop() {
    let (kind, size, cs) = KINDS[1];
    let mut img = FatImage::format(kind, size, cs, "CARD");
    let d = img.mkdir(img.root(), "DCIM");
    img.add_file(d, "a.jpg", b"x", Layout::Contiguous);
    let vol = open(img.into_bytes());
    let mut last = None;
    scan_with(&vol, &mut |p| {
        last = Some(p);
        ControlFlow::Continue(())
    });
    let total = u64::from(vol.info().cluster_count);
    assert_eq!(last, Some(ScanProgress::OrphanScan { done_clusters: total, total_clusters: total }));
    let mut calls = 0;
    let l = scan_with(&vol, &mut |_| {
        calls += 1;
        ControlFlow::Break(())
    });
    assert_eq!(calls, 1);
    assert!(l.entries.is_empty());
}

fn scan_with(vol: &FatVolume, p: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) -> Listing {
    vol.scan(ScanOptions::default(), p)
}

#[test]
fn overwrite_before_quick_format_is_still_detected() {
    each(|mut img, what| {
        let cs = img.cluster_size() as usize;
        let cam = img.mkdir(img.root(), "100CANON");
        let old = img.add_file(cam, "IMG_0004.JPG", &pattern::fake_jpeg(4, 10 * cs), Layout::Contiguous);
        let first = img.clusters(old)[0];
        img.delete(old);
        img.clock = Clock { year: 2025, ..DEFAULT_CLOCK };
        let newer = pattern::fake_jpeg(7, 4 * cs);
        img.add_file(cam, "IMG_0007.JPG", &newer, Layout::ContiguousAt(first + 6));
        img.quick_format();
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        // The new FAT is empty, but the surviving entries show the overlap.
        let e = find(&l, "_MG_0004.JPG");
        assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 60 }, "{what}");
        assert!(e.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 4 }));
        let n = find(&l, "IMG_0007.JPG");
        assert_eq!(n.recoverability, Recoverability::Full);
        assert_eq!(restored(&vol, n), newer);
    });
}

#[test]
fn fat32_falls_back_to_backup_boot_sector() {
    let mut img = FatImage::format(FatKind::Fat32, 34 * MB, 512, "CARD");
    let data = pattern::bytes(30, 9000);
    img.add_file(img.root(), "keep.bin", &data, Layout::Contiguous);
    img.poke(0, &[0u8; 512]); // main boot sector gone
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().boot_copy, BootCopy::Backup);
    let l = scan(&vol);
    assert_eq!(restored(&vol, find(&l, "keep.bin")), data);
}

#[test]
fn damaged_first_fat_is_filled_from_the_second() {
    each(|mut img, what| {
        let data = pattern::bytes(31, 9000);
        img.add_file(img.root(), "keep.bin", &data, Layout::Contiguous);
        let bytes = img.into_bytes();
        let reserved = u64::from(u16::from_le_bytes([bytes[14], bytes[15]]));
        let fat0 = reserved * 512;
        let src: SharedSource = Arc::new(FaultySource::new(MemSource::new(bytes), vec![fat0..fat0 + 512]));
        let vol = FatVolume::open(src).unwrap();
        assert!(vol.info().fat_readable, "{what}");
        assert_eq!(vol.info().unreadable_metadata_bytes, 0);
        let l = scan(&vol);
        let e = find(&l, "keep.bin");
        assert!(e.evidence.contains(&Evidence::ChainFollowed), "{what}");
        assert_eq!(restored(&vol, e), data);
    });
}

#[test]
fn bad_sectors_degrade_instead_of_aborting() {
    each(|mut img, what| {
        let cs = img.cluster_size();
        let a = pattern::bytes(40, 20_000);
        let fa = img.add_file(img.root(), "a.bin", &a, Layout::Contiguous);
        let b = pattern::bytes(41, 20_000);
        img.add_file(img.root(), "b.bin", &b, Layout::Contiguous);
        let bad_at = img.cluster_off(img.clusters(fa)[1]) + 512.min(cs - 512);
        let src: SharedSource =
            Arc::new(FaultySource::new(MemSource::new(img.into_bytes()), vec![bad_at..bad_at + 512]));
        let vol = FatVolume::open(src).unwrap();
        let l = scan(&vol);
        let ea = find(&l, "a.bin");
        let mut out = Vec::new();
        let rep = restore_to(&**vol.source(), ea, &mut out).unwrap();
        let rel = cs + 512.min(cs - 512);
        assert_eq!(rep.unreadable, vec![rel..rel + 512], "{what}");
        assert_eq!(&out[..rel as usize], &a[..rel as usize]);
        assert_eq!(&out[rel as usize + 512..], &a[rel as usize + 512..]);
        assert_eq!(restored(&vol, find(&l, "b.bin")), b);
    });
}

#[test]
fn reused_slots_dont_produce_garbage() {
    each(|mut img, what| {
        img.reuse_deleted_slots = true;
        let f = img.add_file(
            img.root(),
            "a much longer original file name.jpg",
            &pattern::bytes(50, 100),
            Layout::Contiguous,
        );
        img.delete(f);
        // A shorter name takes over the start of the deleted one's slots.
        img.add_file(img.root(), "x.txt", &pattern::bytes(51, 100), Layout::Contiguous);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        assert_eq!(find(&l, "x.txt").origin, Origin::Live, "{what}");
        // The deleted short entry survives with a stand-in first character;
        // the leftover long-name parts are not stitched onto anything.
        let deleted: Vec<&Entry> = l.entries.iter().filter(|e| e.origin == Origin::Deleted).collect();
        assert_eq!(deleted.len(), 1, "{what}: {:#?}", names(&l));
        assert!(deleted[0].name.starts_with('_') && deleted[0].name.ends_with(".JPG"), "{}", deleted[0].name);
    });
}

/// Folders that point at each other, or at the root, must not loop.
#[test]
fn directory_cycles_terminate() {
    each(|mut img, what| {
        let a = img.mkdir(img.root(), "A");
        let b = img.mkdir(a, "B");
        img.add_file(b, "f.txt", b"data", Layout::Contiguous);
        // Point B's entry for "f.txt" ... and an extra entry in B at A's cluster.
        let a_cluster = img.clusters(a)[0];
        let b_cluster = img.clusters(b)[0];
        let slot = img.cluster_off(b_cluster) + 3 * 32;
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(b"LOOP       ");
        e[11] = 0x10;
        e[20..22].copy_from_slice(&((a_cluster >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&(a_cluster as u16).to_le_bytes());
        img.poke(slot, &e);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        assert!(l.entries.len() < 20, "{what}: {:#?}", names(&l));
        assert_eq!(restored(&vol, find(&l, "f.txt")), b"data");
    });
}

/// Flip bytes all over the metadata of a populated image: opening and
/// scanning must never panic or hang.
#[test]
fn hostile_metadata_never_panics() {
    each(|mut img, what| {
        let d = img.mkdir(img.root(), "DCIM");
        for i in 0..20 {
            let f = img.add_file(d, &format!("Photo number {i}.jpg"), &pattern::bytes(i, 3000), Layout::Contiguous);
            if i % 3 == 0 {
                img.delete(f);
            }
        }
        let clean = img.into_bytes();
        let meta_end = (clean.len() / 8).min(512 * 1024);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for round in 0..60 {
            let mut bytes = clean.clone();
            for _ in 0..200 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize) % meta_end;
                // Spare the boot sector half the time so the scan gets far.
                if round % 2 == 0 && at < 512 {
                    continue;
                }
                bytes[at] = (x >> 32) as u8;
            }
            let src: SharedSource = Arc::new(MemSource::new(bytes));
            if let Ok(vol) = FatVolume::open(src) {
                let l = scan(&vol);
                assert!(l.entries.len() < 100_000, "{what}");
            }
        }
    });
}
