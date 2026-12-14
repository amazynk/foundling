#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, CarvedFile, Category, Check, SearchSpace, append_to_listing, carve, file_name};
use foundling_core::{Listing, Origin, Recoverability, restore_to};
use foundling_testkit::pattern;
use foundling_testkit::samples::{self, Exif, RawFlavor};

const CLUSTER: usize = 4096;

/// A "used" disk: random bytes with files dropped in at cluster boundaries.
struct Disk {
    bytes: Vec<u8>,
    next: usize,
}

impl Disk {
    fn new(mb: usize) -> Self {
        Self { bytes: pattern::bytes(999, mb << 20), next: CLUSTER * 4 }
    }
    fn put(&mut self, data: &[u8]) -> usize {
        let at = self.next;
        self.bytes[at..at + data.len()].copy_from_slice(data);
        // Leave a few clusters of noise between files.
        self.next = (at + data.len()).next_multiple_of(CLUSTER) + 3 * CLUSTER;
        at
    }
}

fn run(disk: &[u8], space: &SearchSpace) -> Vec<CarvedFile> {
    let src = MemSource::new(disk.to_vec());
    carve(&src, space, CarveOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn at(found: &[CarvedFile], offset: usize) -> &CarvedFile {
    found.iter().find(|f| f.offset == offset as u64).unwrap_or_else(|| {
        panic!(
            "nothing carved at {offset:#x}; found {:#?}",
            found.iter().map(|f| (f.offset, f.format, f.carved.ext)).collect::<Vec<_>>()
        )
    })
}

#[test]
fn carves_every_format_with_exact_lengths() {
    let exif = Exif::canon("2024:06:01 12:30:10");
    let files: Vec<(&str, Vec<u8>, Check)> = vec![
        ("jpg", samples::jpeg(1, 640, 480, Some(&exif)), Check::Verified),
        ("png", samples::png(2, 300, 200), Check::Verified),
        ("mp4", samples::bmff_movie(3, b"isom", 900_000), Check::StructureOk),
        ("mov", samples::bmff_movie(4, b"qt  ", 300_000), Check::StructureOk),
        ("cr3", samples::bmff_movie(5, b"crx ", 500_000), Check::StructureOk),
        ("heic", samples::heic(6, 200_000), Check::StructureOk),
        ("cr2", samples::tiff_raw(7, &exif, 400_000, RawFlavor::Cr2), Check::StructureOk),
        (
            "nef",
            samples::tiff_raw(
                8,
                &Exif {
                    make: "NIKON CORPORATION".into(),
                    model: "NIKON Z 6".into(),
                    date: "2023:12:24 18:00:00".into(),
                },
                300_000,
                RawFlavor::Nef,
            ),
            Check::StructureOk,
        ),
        (
            "arw",
            samples::tiff_raw(
                9,
                &Exif { make: "SONY".into(), model: "ILCE-7M4".into(), date: "2024:01:02 03:04:05".into() },
                300_000,
                RawFlavor::Arw,
            ),
            Check::StructureOk,
        ),
        ("dng", samples::tiff_raw(10, &exif, 300_000, RawFlavor::Dng), Check::StructureOk),
        ("raf", samples::raf(14, "X-T5", 500_000), Check::StructureOk),
        ("wav", samples::wav(11, 200_001), Check::StructureOk),
        ("pdf", samples::pdf(12, 50_000), Check::StructureOk),
        ("docx", samples::docx(13, 80_000), Check::Verified),
    ];
    let mut disk = Disk::new(16);
    let placed: Vec<usize> = files.iter().map(|(_, d, _)| disk.put(d)).collect();
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));

    for ((ext, data, check), off) in files.iter().zip(&placed) {
        let f = at(&found, *off);
        assert_eq!(f.carved.ext, *ext, "format at {off:#x}");
        assert_eq!(f.carved.len, data.len() as u64, "{ext} length");
        assert_eq!(f.carved.check, *check, "{ext} check");
    }
    // Nothing else: no junk from the noise or from files' insides.
    assert_eq!(found.len(), files.len(), "{:#?}", found.iter().map(|f| (f.offset, f.carved.ext)).collect::<Vec<_>>());
}

#[test]
fn names_come_from_metadata() {
    let mut disk = Disk::new(4);
    let j = disk.put(&samples::jpeg(1, 320, 240, Some(&Exif::canon("2024:06:01 12:30:10"))));
    let m = disk.put(&samples::bmff_movie(2, b"isom", 100_000));
    let p = disk.put(&samples::pdf(3, 1000));
    let d = disk.put(&samples::docx(4, 1000));
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    assert!(file_name(at(&found, j)).starts_with("2024-06-01 12-30-10 Canon EOS R6 ("), "{}", file_name(at(&found, j)));
    assert!(file_name(at(&found, m)).starts_with("2024-06-01 12-30-10"), "{}", file_name(at(&found, m)));
    assert!(file_name(at(&found, p)).starts_with("2024-06-01 12-30-10 Holiday"), "{}", file_name(at(&found, p)));
    assert!(file_name(at(&found, d)).ends_with(".docx"));
    let r = disk.put(&samples::raf(5, "X-T5", 10_000));
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    assert!(file_name(at(&found, r)).starts_with("2024-06-01 12-30-10 Fujifilm X-T5"), "{}", file_name(at(&found, r)));
    assert!(file_name(at(&found, d)).starts_with("2024-06-01"));
}

#[test]
fn file_fragmented_around_a_live_file_is_rejoined() {
    // A photo written around a cluster still owned by a live file. The live
    // file's cluster is excluded from the search space, so the photo reads
    // back contiguously.
    let photo = samples::jpeg(21, 800, 600, None);
    assert!(photo.len() > 3 * CLUSTER);
    let mut disk = pattern::bytes(5, 1 << 20);
    let a = 16 * CLUSTER;
    let split = 2 * CLUSTER;
    disk[a..a + split].copy_from_slice(&photo[..split]);
    let live = a + split..a + split + CLUSTER;
    let rest = live.end;
    disk[rest..rest + photo.len() - split].copy_from_slice(&photo[split..]);

    let space = SearchSpace::whole(disk.len() as u64).subtract(&[live.start as u64..live.end as u64]);
    let found = run(&disk, &space);
    let f = at(&found, a);
    assert_eq!(f.carved.check, Check::Verified);
    assert_eq!(f.extents.len(), 2);

    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, &found);
    let e = listing.get(ids[0]).unwrap();
    let mut out = Vec::new();
    restore_to(&MemSource::new(disk), e, &mut out).unwrap();
    assert_eq!(out, photo);
}

#[test]
fn spliced_photo_is_reported_damaged_at_the_cut() {
    // The second half of the photo was overwritten by another photo.
    let a = samples::jpeg(31, 800, 600, None);
    let b = samples::jpeg(32, 640, 480, None);
    let mut disk = Disk::new(4);
    let off = disk.put(&a);
    let cut = (a.len() / 2).next_multiple_of(CLUSTER);
    disk.bytes[off + cut..off + cut + b.len()].copy_from_slice(&b);
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    let f = at(&found, off);
    assert_eq!(f.carved.check, Check::DamagedFrom { intact: cut as u64 });
    // The overwriting photo is found intact on its own.
    assert_eq!(at(&found, off + cut).carved.check, Check::Verified);
}

#[test]
fn trimmed_tail_is_damaged_not_garbage() {
    let a = samples::jpeg(41, 800, 600, None);
    let mut disk = Disk::new(2);
    let off = disk.put(&a);
    let cut = (a.len() / 3).next_multiple_of(CLUSTER);
    disk.bytes[off + cut..off + a.len()].fill(0); // TRIM reads back as zeros
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    assert_eq!(at(&found, off).carved.check, Check::DamagedFrom { intact: cut as u64 });
}

#[test]
fn movie_without_index_is_unplayable() {
    let mut movie = samples::bmff_movie(51, b"isom", 400_000);
    // Drop the trailing moov, as when a camera loses power mid-recording.
    let moov = movie.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    movie.truncate(moov);
    let mut disk = Disk::new(2);
    let off = disk.put(&movie);
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    let f = at(&found, off);
    assert_eq!(f.carved.check, Check::DecodeFailed);
    assert_eq!(f.carved.len, movie.len() as u64);
}

#[test]
fn corrupted_zip_member_is_detected() {
    let mut doc = samples::docx(61, 50_000);
    // Flip bytes inside word/document.xml's compressed data.
    let i = doc.windows(17).position(|w| w == b"word/document.xml").unwrap() + 17 + 100;
    doc[i] ^= 0xFF;
    doc[i + 1] ^= 0xFF;
    let mut disk = Disk::new(2);
    let off = disk.put(&doc);
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    assert!(matches!(at(&found, off).carved.check, Check::DamagedFrom { .. }));
}

#[test]
fn pure_noise_yields_nothing() {
    let disk = pattern::bytes(77, 32 << 20);
    let found = run(&disk, &SearchSpace::whole(disk.len() as u64));
    assert!(found.is_empty(), "false positives: {found:#?}");
}

#[test]
fn listing_groups_by_category_with_honest_tiers() {
    let mut disk = Disk::new(4);
    disk.put(&samples::jpeg(1, 320, 240, None));
    disk.put(&samples::wav(2, 10_000));
    let a = samples::jpeg(3, 800, 600, None);
    let off = disk.put(&a);
    let cut = (a.len() / 2).next_multiple_of(CLUSTER);
    disk.bytes[off + cut..off + a.len()].fill(0);
    let found = run(&disk.bytes, &SearchSpace::whole(disk.bytes.len() as u64));
    let mut l = Listing::default();
    append_to_listing(&mut l, &found);
    let paths: Vec<String> = l.entries.iter().filter(|e| !e.is_dir()).map(|e| l.path(e.id).join("/")).collect();
    assert!(paths.iter().any(|p| p.starts_with("Found by content/Photos/")));
    assert!(paths.iter().any(|p| p.starts_with("Found by content/Audio/")));
    let st = l.stats();
    assert_eq!(st.carved.files, 3);
    assert_eq!(st.carved.full, 1);
    assert_eq!(st.carved.unverified, 1);
    assert_eq!(st.carved.damaged, 1);
    assert!(
        l.entries.iter().filter(|e| e.origin == Origin::Carved).any(|e| e.recoverability == Recoverability::Damaged)
    );
    let _ = Category::Photo;
}
