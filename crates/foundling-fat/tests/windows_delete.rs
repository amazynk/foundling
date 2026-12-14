//! Windows (and some cameras) clear the high 16 bits of a deleted file's
//! first cluster on FAT32. These volumes have more than 131 072 clusters
//! (512-byte clusters keep them small), so every low 16 bits fit up to three
//! places, and the reader must work out which one the file started at.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_fat::{FatVolume, ScanOptions};
use foundling_testkit::fat::{Clock, DEFAULT_CLOCK, DeleteStyle, FatImage, FatKind, Layout};
use foundling_testkit::{pattern, samples};

const MB: u64 = 1 << 20;

/// 72 MiB in 512-byte clusters: about 147 000 clusters, so the high 16 bits
/// can be 0, 1 or 2.
fn big_card() -> FatImage {
    let img = FatImage::format(FatKind::Fat32, 72 * MB, 512, "BIGCARD");
    assert!(img.cluster_count() > 131_072);
    img
}

fn open(bytes: Vec<u8>) -> FatVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    FatVolume::open(src).expect("volume should open")
}

fn scan(vol: &FatVolume) -> Listing {
    vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| {
        let all: Vec<String> = l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect();
        panic!("{name} not found in {all:#?}")
    })
}

fn restored(vol: &FatVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    out
}

fn high_word(img: &FatImage, entry: u64) -> u16 {
    let o = entry as usize + 20;
    u16::from_le_bytes([img.bytes()[o], img.bytes()[o + 1]])
}

fn restored_start(e: &Entry) -> Option<u32> {
    e.evidence.iter().find_map(|v| match v {
        Evidence::StartLocationRestored { candidates } => Some(*candidates),
        _ => None,
    })
}

fn uncertain(e: &Entry) -> bool {
    e.evidence.iter().any(|v| matches!(v, Evidence::StartLocationUncertain { .. }))
}

#[test]
fn builder_clears_the_high_word_like_windows() {
    let mut img = big_card();
    let f = img.add_file(img.root(), "a.bin", &[1; 600], Layout::ContiguousAt(70_000));
    let g = img.add_file(img.root(), "b.bin", &[2; 600], Layout::ContiguousAt(80_000));
    assert_eq!(high_word(&img, img.entry_offset(f)), 1);
    img.delete(f);
    assert_eq!(high_word(&img, img.entry_offset(f)), 1, "Linux-style delete keeps it");
    img.delete_style = DeleteStyle::Windows;
    img.delete(g);
    assert_eq!(img.bytes()[img.entry_offset(g) as usize], 0xE5);
    assert_eq!(high_word(&img, img.entry_offset(g)), 0, "Windows-style delete clears it");
}

/// Photos, a movie, a PDF and an Office file above cluster 65 535, deleted
/// the Windows way, over a card whose low clusters hold an older live file.
/// Each type's own signature shows which place is right.
#[test]
fn content_shows_where_windows_deleted_files_started() {
    let mut img = big_card();
    let cs = img.cluster_size() as usize;
    // An older video fills the low part of the card and stays.
    img.clock = Clock { year: 2023, ..DEFAULT_CLOCK };
    let old = pattern::bytes(1, 30_000 * cs);
    img.add_file(img.root(), "old video.bin", &old, Layout::ContiguousAt(3));
    img.clock = DEFAULT_CLOCK;
    let dcim = img.mkdir(img.root(), "DCIM");
    let files: Vec<(&str, Vec<u8>, u32)> = vec![
        ("Beach.jpg", samples::jpeg(2, 64, 48, Some(&samples::Exif::canon("2024:06:01 12:30:10"))), 70_000),
        ("Sunset.png", samples::png(3, 40, 30), 72_000),
        ("Clip.mp4", samples::bmff_movie(4, b"isom", 9_000), 135_600),
        ("Letter.pdf", samples::pdf(5, 3_000), 100_000),
        ("Budget.docx", samples::docx(6, 2_000), 90_123),
    ];
    let mut nodes = Vec::new();
    for (name, data, at) in &files {
        nodes.push(img.add_file(dcim, name, data, Layout::ContiguousAt(*at)));
    }
    // And one deleted the Linux way at a low cluster: nothing to work out.
    let kept = samples::jpeg(9, 32, 32, None);
    let k = img.add_file(dcim, "Kept.jpg", &kept, Layout::ContiguousAt(40_000));
    img.delete(k);
    img.delete_style = DeleteStyle::Windows;
    for &n in &nodes {
        img.delete(n);
        assert_eq!(high_word(&img, img.entry_offset(n)), 0);
    }
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    for (name, data, _) in &files {
        let e = find(&l, name);
        assert_eq!(e.origin, Origin::Deleted, "{name}");
        assert_eq!(l.path(e.id), ["DCIM", *name]);
        assert!(restored_start(e).is_some(), "{name}: {:?}", e.evidence);
        assert!(e.evidence.contains(&Evidence::ContiguityAssumed), "{name}");
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(restored(&vol, e) == *data, "{name}: wrong data");
    }
    let e = find(&l, "Kept.jpg");
    assert_eq!(restored_start(e), None, "{:?}", e.evidence);
    assert!(!uncertain(e));
    assert_eq!(restored(&vol, e), kept);
    assert_eq!(find(&l, "old video.bin").origin, Origin::Live);
}

/// A whole folder deleted the Windows way, above cluster 65 535. The
/// folder's own `.` entry still names its cluster in full, which finds the
/// folder; its files are then near it.
#[test]
fn windows_deleted_folder_above_65535() {
    let mut img = big_card();
    let cs = img.cluster_size() as usize;
    // Older live data pushes everything new past cluster 65 535.
    img.add_file(img.root(), "filler.bin", &vec![7u8; 66_000 * cs], Layout::Contiguous);
    let trip = img.mkdir(img.root(), "Trip");
    let photos: Vec<Vec<u8>> = (0..4).map(|i| samples::jpeg(20 + i, 48, 32, None)).collect();
    for (i, p) in photos.iter().enumerate() {
        img.add_file(trip, &format!("Photo {i}.jpg"), p, Layout::Contiguous);
    }
    let notes = pattern::bytes(30, 2 * cs + 5);
    img.add_file(trip, "notes.txt", &notes, Layout::Contiguous);
    assert!(img.clusters(trip)[0] > 0xFFFF);
    img.delete_style = DeleteStyle::Windows;
    img.delete(trip);
    let vol = open(img.into_bytes());
    let l = scan(&vol);

    let t = find(&l, "Trip");
    assert_eq!(t.origin, Origin::Deleted);
    assert!(restored_start(t).is_some(), "{:?}", t.evidence);
    for (i, p) in photos.iter().enumerate() {
        let e = find(&l, &format!("Photo {i}.jpg"));
        assert_eq!(l.path(e.id), ["Trip", &format!("Photo {i}.jpg")]);
        assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
        assert!(restored(&vol, e) == *p);
    }
    // Plain text has no signature, but its place is free, holds data, and
    // lies right by its folder; the others are taken by the live filler.
    let e = find(&l, "_otes.txt");
    assert_eq!(l.path(e.id), ["Trip", "_otes.txt"]);
    assert!(!uncertain(e), "{:?}", e.evidence);
    assert_eq!(restored(&vol, e), notes);
}

/// When more than one place fits, the file stays listed, at the most likely
/// place, but says its location is uncertain and isn't promised whole.
#[test]
fn ambiguous_starts_are_kept_but_flagged() {
    let mut img = big_card();
    let cs = img.cluster_size() as usize;
    let photo = samples::jpeg(40, 64, 48, None);
    let p = img.add_file(img.root(), "Party.jpg", &photo, Layout::ContiguousAt(70_000));
    let data = pattern::bytes(41, 4 * cs);
    let d = img.add_file(img.root(), "Backup.dat", &data, Layout::ContiguousAt(80_000));
    // Another photo, whose entry is long gone, starts exactly where
    // Party.jpg would if its high bits had been 0. A data file's other
    // place holds other old data too.
    let other = samples::jpeg(42, 64, 48, None);
    img.poke(img.cluster_off(70_000 - 65_536), &other);
    img.poke(img.cluster_off(80_000 - 65_536), &pattern::bytes(43, 4 * cs));
    img.delete_style = DeleteStyle::Windows;
    img.delete(p);
    img.delete(d);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    for name in ["Party.jpg", "Backup.dat"] {
        let e = find(&l, name);
        assert!(uncertain(e), "{name}: {:?}", e.evidence);
        assert_eq!(restored_start(e), None);
        assert_eq!(e.recoverability, Recoverability::Damaged, "{name}");
        assert!(!e.extents.is_empty(), "{name}: still restorable as a best guess");
    }
}

/// A folder above cluster 65 535 that grew while photos were added, then
/// deleted the Windows way: its parts are joined back (the files between
/// them are its own, once their starts are worked out), and every photo
/// comes back.
#[test]
fn windows_deleted_folder_that_grew() {
    let mut img = big_card();
    let cs = img.cluster_size() as usize;
    img.add_file(img.root(), "filler.bin", &vec![7u8; 66_000 * cs], Layout::Contiguous);
    let album = img.mkdir(img.root(), "Album");
    let photos: Vec<Vec<u8>> = (0..12).map(|i| samples::jpeg(60 + i, 32, 24, None)).collect();
    for (i, p) in photos.iter().enumerate() {
        img.add_file(album, &format!("Summer photo {i}.jpg"), p, Layout::Contiguous);
    }
    assert!(img.clusters(album).len() >= 3);
    img.delete_style = DeleteStyle::Windows;
    img.delete(album);
    let vol = open(img.into_bytes());
    let l = scan(&vol);
    let a = find(&l, "Album");
    assert!(
        a.evidence.iter().any(|v| matches!(v, Evidence::FolderPartsJoined { parts } if *parts >= 2)),
        "{:?}",
        a.evidence
    );
    for (i, p) in photos.iter().enumerate() {
        let name = format!("Summer photo {i}.jpg");
        let e = find(&l, &name);
        assert_eq!(l.path(e.id), ["Album", name.as_str()]);
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(restored(&vol, e) == *p, "{name}");
    }
    assert!(l.entries.iter().all(|e| e.name != "Lost folders"));
}
