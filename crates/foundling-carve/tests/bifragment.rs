//! Photos stored in two pieces: bifragment gap carving.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, GapLimits, GapStats, SearchSpace, append_to_listing, carve_counted, formats,
};
use foundling_core::{Evidence, Listing, restore_to};
use foundling_testkit::pattern;
use foundling_testkit::samples::{self, Exif};

const CLUSTER: usize = 4096;

fn run_with(disk: &[u8], opts: CarveOptions) -> (Vec<CarvedFile>, GapStats) {
    let src = MemSource::new(disk.to_vec());
    let space = SearchSpace::whole(disk.len() as u64);
    carve_counted(&src, &space, opts, formats::all(), &mut |_| {}, &mut |_| ControlFlow::Continue(()))
}

fn run(disk: &[u8]) -> (Vec<CarvedFile>, GapStats) {
    run_with(disk, CarveOptions::default())
}

fn at(found: &[CarvedFile], offset: usize) -> &CarvedFile {
    found.iter().find(|f| f.offset == offset as u64).unwrap_or_else(|| {
        panic!(
            "nothing carved at {offset:#x}; found {:#?}",
            found.iter().map(|f| (f.offset, f.carved.len, f.carved.check)).collect::<Vec<_>>()
        )
    })
}

fn restored(disk: &[u8], f: &CarvedFile) -> Vec<u8> {
    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, std::slice::from_ref(f));
    let e = listing.get(ids[0]).unwrap();
    let mut out = Vec::new();
    restore_to(&MemSource::new(disk.to_vec()), e, &mut out).unwrap();
    out
}

/// Restart markers in a JPEG's scan: their offsets.
fn rsts(d: &[u8]) -> Vec<usize> {
    let sos = d.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    (sos + 2..d.len() - 1).filter(|&i| d[i] == 0xFF && (0xD0..=0xD7).contains(&d[i + 1])).collect()
}

fn assert_whole(disk: &[u8], f: &CarvedFile, photo: &[u8]) {
    assert_eq!(f.fragments, 2, "should be put back together from two pieces");
    assert_eq!(f.carved.check, Check::Verified);
    assert_eq!(f.carved.len, photo.len() as u64);
    assert_eq!(f.extents.len(), 2);
    assert_eq!(restored(disk, f), photo, "restored bytes must equal the photo");
}

#[test]
fn photo_split_by_another_file_is_put_back_together() {
    let exif = Exif::canon("2024:06:01 12:30:10");
    let photo = samples::jpeg(11, 800, 600, Some(&exif));
    let other = samples::jpeg(12, 320, 240, None);
    let mut disk = pattern::bytes(1, 4 << 20);
    let a = 8 * CLUSTER;
    let split = (photo.len() / 3).next_multiple_of(CLUSTER);
    disk[a..a + split].copy_from_slice(&photo[..split]);
    // Another photo was written right after the first piece.
    let b = a + split;
    disk[b..b + other.len()].copy_from_slice(&other);
    let c = (b + other.len()).next_multiple_of(CLUSTER);
    disk[c..c + photo.len() - split].copy_from_slice(&photo[split..]);

    let (found, stats) = run(&disk);
    let f = at(&found, a);
    assert_whole(&disk, f, &photo);
    assert_eq!(f.extents[0].len, split as u64);
    assert_eq!(f.extents[1].offset, c as u64);
    assert_eq!(f.carved.camera.as_deref(), Some("Canon EOS R6"));
    // The file in between is found on its own.
    assert_eq!(at(&found, b).carved.check, Check::Verified);
    assert_eq!(stats.reassembled, 1);

    // The user is told, in the evidence, that it came in two pieces.
    let mut listing = Listing::default();
    append_to_listing(&mut listing, &found);
    let e = listing.entries.iter().find(|e| e.record_offset == Some(a as u64)).unwrap();
    assert!(e.evidence.contains(&Evidence::Reassembled { fragments: 2 }));
}

#[test]
fn gaps_of_several_sizes() {
    let photo = samples::jpeg(21, 800, 600, None);
    for (i, gap_clusters) in [1usize, 3, 17, 200].into_iter().enumerate() {
        let mut disk = pattern::bytes(100 + i as u64, 4 << 20);
        let a = 4 * CLUSTER;
        let split = (photo.len() * (i + 1) / 6).next_multiple_of(CLUSTER);
        disk[a..a + split].copy_from_slice(&photo[..split]);
        let c = a + split + gap_clusters * CLUSTER;
        disk[c..c + photo.len() - split].copy_from_slice(&photo[split..]);
        let (found, stats) = run(&disk);
        let f = at(&found, a);
        assert_whole(&disk, f, &photo);
        assert_eq!(f.extents[1].offset, c as u64, "gap of {gap_clusters} clusters");
        assert_eq!(stats.searches, 1);
    }
}

#[test]
fn second_piece_before_the_first() {
    let photo = samples::jpeg(31, 800, 600, None);
    let mut disk = pattern::bytes(3, 4 << 20);
    let split = (photo.len() / 2).next_multiple_of(CLUSTER);
    let c = 10 * CLUSTER;
    disk[c..c + photo.len() - split].copy_from_slice(&photo[split..]);
    let a = (c + photo.len() - split).next_multiple_of(CLUSTER) + 5 * CLUSTER;
    disk[a..a + split].copy_from_slice(&photo[..split]);

    let (found, stats) = run(&disk);
    assert_eq!(stats.reassembled, 1);
    let f = at(&found, a);
    assert_whole(&disk, f, &photo);
    assert_eq!(f.extents[1].offset, c as u64);
    // The second piece isn't reported again as a file of its own.
    assert_eq!(found.len(), 1, "{found:#?}");
}

/// A tail of another photo, encoded the same way, that fits the first piece
/// as far as restart markers can tell: same next marker, same number of
/// markers to the end. Only checking the Huffman codes tells it apart.
fn decoy_for(photo: &[u8], split: usize) -> Vec<u8> {
    let other = samples::jpeg(99, 800, 600, None);
    let before = rsts(photo).iter().filter(|&&p| p + 2 <= split).count();
    let theirs = rsts(&other);
    // Start a little into the interval that ends in the right marker.
    let from = theirs[before - 1] + 2 + 37;
    other[from..].to_vec()
}

#[test]
fn decoy_fragment_is_not_chosen() {
    let photo = samples::jpeg(41, 800, 600, None);
    let split = (photo.len() / 2).next_multiple_of(CLUSTER);
    let decoy = decoy_for(&photo, split);

    // The decoy sits nearer than the real second piece; once with a gap
    // before it, once right after the first piece.
    for gap in [2 * CLUSTER, 0] {
        let mut disk = pattern::bytes(4, 4 << 20);
        let a = 4 * CLUSTER;
        disk[a..a + split].copy_from_slice(&photo[..split]);
        let d = a + split + gap;
        disk[d..d + decoy.len()].copy_from_slice(&decoy);
        let c = (d + decoy.len()).next_multiple_of(CLUSTER) + 3 * CLUSTER;
        disk[c..c + photo.len() - split].copy_from_slice(&photo[split..]);

        let (found, stats) = run(&disk);
        let f = at(&found, a);
        assert_whole(&disk, f, &photo);
        assert_eq!(f.extents[1].offset, c as u64, "the decoy at {d:#x} was chosen");
        assert!(stats.validations >= 2, "the decoy should have been checked in full: {stats:?}");
    }
}

#[test]
fn photo_spliced_with_a_lookalike_is_mostly_not_verified() {
    // Without the gap search, a first piece followed by a lookalike tail
    // has consistent restart markers all the way to an EOI, and a decoder
    // happily decodes it. Checking every Huffman code catches most such
    // splices. Huffman codes fall back into step, though, so a few splices
    // of photos from the same camera, with markers lining up exactly, stay
    // undetectable without looking at the pixels.
    let opts = CarveOptions { gap: GapLimits { enabled: false, ..GapLimits::default() }, ..CarveOptions::default() };
    let mut caught = 0;
    for seed in 51..60 {
        let photo = samples::jpeg(seed, 800, 600, None);
        let split = (photo.len() / 2).next_multiple_of(CLUSTER);
        let decoy = decoy_for(&photo, split);
        let mut disk = pattern::bytes(5, 2 << 20);
        let a = 4 * CLUSTER;
        disk[a..a + split].copy_from_slice(&photo[..split]);
        disk[a + split..a + split + decoy.len()].copy_from_slice(&decoy);
        let (found, stats) = run_with(&disk, opts);
        if at(&found, a).carved.check == Check::DecodeFailed {
            caught += 1;
        }
        assert_eq!(stats, GapStats::default());
    }
    assert!(caught >= 7, "only {caught} of 9 splices caught");
}

#[test]
fn noise_card_with_broken_photos_stays_bounded() {
    // A card of noise with the first pieces of many photos and no second
    // pieces anywhere: every search must give up, within its limits.
    let mut disk = pattern::bytes(6, 32 << 20);
    let heads = 16;
    for i in 0..heads {
        let p = samples::jpeg(200 + i as u64, 320, 240, None);
        let at = (i * (2 << 20)) + 16 * CLUSTER;
        let cut = (p.len() / 2).next_multiple_of(CLUSTER);
        disk[at..at + cut].copy_from_slice(&p[..cut]);
    }
    let limits = GapLimits::default();
    let (found, stats) = run(&disk);
    assert_eq!(found.len(), heads);
    assert!(found.iter().all(|f| f.fragments == 1 && matches!(f.carved.check, Check::DamagedFrom { .. })));
    assert_eq!(stats.searches, heads as u64);
    assert_eq!(stats.reassembled, 0);
    let per_search = (limits.max_gap + limits.max_gap_back) / 512;
    assert!(stats.candidates <= heads as u64 * per_search, "{stats:?}");
    assert!(stats.candidates > heads as u64 * 1000, "the searches should really have looked: {stats:?}");
    assert!(stats.validations <= heads as u64, "noise passed the cheap checks too often: {stats:?}");

    // A run-wide budget stops searching once spent.
    let budget = 20_000;
    let opts = CarveOptions { gap: GapLimits { max_candidates: budget, ..limits }, ..CarveOptions::default() };
    let (found, stats) = run_with(&disk, opts);
    assert_eq!(found.len(), heads);
    assert!(stats.candidates <= budget, "{stats:?}");
    assert!(stats.searches < heads as u64, "{stats:?}");
}
