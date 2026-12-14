//! Photos and movies stored in three or more pieces: a camera writing a
//! burst and a video at once to a FAT32/exFAT card (pieces interleave), and
//! a drive with fragmented free space (pieces anywhere, in any order).
//! Lookalike photos from the same camera sit nearby as decoys. Every file
//! comes back exact, or is honestly reported damaged; never whole with
//! someone else's bytes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, GapLimits, GapStats, SearchSpace, append_to_listing, carve_counted, formats,
};
use foundling_core::{Evidence, Listing, restore_to};
use foundling_testkit::fragments::{Laid, even_cuts, interleave, scatter};
use foundling_testkit::media::{self, MoovAt};
use foundling_testkit::samples::{self, Exif};
use foundling_testkit::{documents, pattern};

const CLUSTER: usize = 4096;

fn run_space(disk: &[u8], space: &SearchSpace, opts: CarveOptions) -> (Vec<CarvedFile>, GapStats) {
    let src = MemSource::new(disk.to_vec());
    carve_counted(&src, space, opts, formats::all(), &mut |_| {}, &mut |_| ControlFlow::Continue(()))
}

fn run_with(disk: &[u8], opts: CarveOptions) -> (Vec<CarvedFile>, GapStats) {
    run_space(disk, &SearchSpace::whole(disk.len() as u64), opts)
}

fn run(disk: &[u8]) -> (Vec<CarvedFile>, GapStats) {
    run_with(disk, CarveOptions::default())
}

fn at(found: &[CarvedFile], offset: usize) -> &CarvedFile {
    found.iter().find(|f| f.offset == offset as u64).unwrap_or_else(|| {
        panic!(
            "nothing carved at {offset:#x}; found {:#?}",
            found
                .iter()
                .map(|f| (f.offset, f.carved.ext, f.carved.len, f.carved.check, f.fragments))
                .collect::<Vec<_>>()
        )
    })
}

fn restored(disk: &[u8], f: &CarvedFile) -> Vec<u8> {
    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, std::slice::from_ref(f));
    let e = listing.get(ids[0]).unwrap();
    if f.fragments > 1 {
        assert!(e.evidence.contains(&Evidence::Reassembled { fragments: f.fragments }), "{:?}", e.evidence);
    }
    let mut out = Vec::new();
    restore_to(&MemSource::new(disk.to_vec()), e, &mut out).unwrap();
    out
}

/// The photo came back exactly, from `pieces` pieces, and checked out in full.
fn assert_photo(disk: &[u8], f: &CarvedFile, photo: &[u8], pieces: u32) {
    assert_eq!((f.fragments, f.carved.check), (pieces, Check::Verified), "extents {:?}", f.extents);
    assert_eq!(f.carved.len, photo.len() as u64);
    assert_eq!(restored(disk, f), photo, "restored bytes must equal the photo");
}

/// The movie came back from `pieces` pieces. Where a seam lies between two
/// NAL length fields it can't be pinned to the byte: then it's damaged from
/// the lowest point a seam could be, and only bytes just after a seam may
/// differ.
fn assert_movie(disk: &[u8], f: &CarvedFile, movie: &[u8], seams: &[usize], pieces: u32) {
    assert_eq!(f.fragments, pieces, "{:?} extents {:?}", f.carved.check, f.extents);
    assert_eq!(f.carved.len, movie.len() as u64);
    let out = restored(disk, f);
    match f.carved.check {
        Check::StructureOk => assert!(out == movie, "restored bytes differ; extents {:?}", f.extents),
        Check::DamagedFrom { intact } => {
            let intact = intact as usize;
            assert!(intact <= *seams.iter().max().unwrap(), "damaged from {intact}, after every seam");
            assert_eq!(out[..intact], movie[..intact]);
            for (i, (x, y)) in out.iter().zip(movie).enumerate() {
                if x != y {
                    // A seam put too high takes the bytes up to it from
                    // the piece before, where no length field tells.
                    assert!(
                        seams.iter().any(|&k| i >= k && i < k + 64 * 1024),
                        "byte {i} differs, not just after a seam ({seams:?})"
                    );
                }
            }
        }
        c => panic!("{c:?}"),
    }
}

/// The photo isn't called whole unless it is.
fn assert_honest(disk: &[u8], f: &CarvedFile, photo: &[u8]) {
    if matches!(f.carved.check, Check::Verified | Check::StructureOk) {
        assert_eq!(restored(disk, f), photo, "called whole, but it isn't: {:?}", f.extents);
    } else if let Check::DamagedFrom { intact } = f.carved.check {
        // Noise after a piece may decode for a little while before the
        // damage shows, as with any photo cut off: up to the cluster.
        let sure = intact as usize / CLUSTER * CLUSTER;
        let out = restored(disk, f);
        assert_eq!(out[..sure], photo[..sure], "wrong before the damage");
    }
}

/// A camera's burst: same model, same size, same tables.
fn burst(seeds: &[u64]) -> Vec<Vec<u8>> {
    let exif = Exif::canon("2024:06:01 12:30:10");
    seeds.iter().map(|&s| samples::jpeg(s, 800, 600, Some(&exif))).collect()
}

#[test]
fn burst_of_photos_interleaved_on_a_card_comes_back_whole() {
    // Three photos taken at once, written in turns of two to four clusters:
    // each ends up in four or more pieces.
    let photos = burst(&[401, 402, 403]);
    let files: Vec<&[u8]> = photos.iter().map(Vec::as_slice).collect();
    let turns = [(0, 3), (1, 2), (2, 4), (0, 4), (1, 3), (2, 2), (0, 2), (1, 4), (2, 3)];
    let laid = interleave(1, 8 << 20, CLUSTER, 16 * CLUSTER, &files, &turns);
    let (found, stats) = run(&laid.disk);
    for (i, photo) in photos.iter().enumerate() {
        let n = laid.pieces[i].len() as u32;
        assert!(n >= 4, "photo {i} in {n} pieces");
        assert_photo(&laid.disk, at(&found, laid.start(i)), photo, n);
    }
    assert_eq!(stats.multi, 3, "{stats:?}");
    // No piece is reported again as a file of its own.
    assert_eq!(found.len(), 3, "{:#?}", found.iter().map(|f| (f.offset, f.carved.len)).collect::<Vec<_>>());
}

#[test]
fn photos_and_a_video_interleaved_on_a_card() {
    // Burst photos and a video (index at the end, as cameras write it),
    // each in three or more pieces.
    let photos = burst(&[411, 412]);
    let (movie, _) = media::h264_movie(413, 120, MoovAt::End, true);
    let files: Vec<&[u8]> = vec![&photos[0], &photos[1], &movie];
    let m = movie.len().div_ceil(CLUSTER);
    let turns = [(0, 4), (1, 4), (2, m / 3), (0, 3), (1, 3), (2, m / 3)];
    let laid = interleave(2, 12 << 20, CLUSTER, 8 * CLUSTER, &files, &turns);
    let (found, stats) = run(&laid.disk);
    for i in 0..2 {
        assert_photo(&laid.disk, at(&found, laid.start(i)), &photos[i], laid.pieces[i].len() as u32);
    }
    assert_eq!(laid.pieces[2].len(), 3);
    assert_movie(&laid.disk, at(&found, laid.start(2)), &movie, &laid.seams(2), 3);
    assert!(stats.multi >= 3, "{stats:?}");
}

#[test]
fn fast_start_movie_in_four_pieces_around_another_movie() {
    // Two movies from the same camera recorded back to back, then the
    // second's pieces fill the holes the first left.
    let (a, _) = media::h264_movie(421, 100, MoovAt::Start, false);
    let (b, _) = media::h264_movie(422, 100, MoovAt::Start, false);
    let files: Vec<&[u8]> = vec![&a, &b];
    let n = a.len().div_ceil(CLUSTER);
    let turns = [(0, n / 4), (1, 7), (0, n / 4), (1, 9), (0, n / 4), (1, 5)];
    let laid = interleave(3, 12 << 20, CLUSTER, 8 * CLUSTER, &files, &turns);
    assert_eq!(laid.pieces[0].len(), 4);
    let (found, _) = run(&laid.disk);
    assert_movie(&laid.disk, at(&found, laid.start(0)), &a, &laid.seams(0), 4);
}

#[test]
fn photo_scattered_over_fragmented_free_space() {
    // An NTFS drive with fragmented free space: the photo's pieces went
    // into holes between live files, the last piece before the first.
    // The live files aren't in the search space.
    let photo = &burst(&[431])[0];
    let mut disk = pattern::bytes(4, 8 << 20);
    let cuts = even_cuts(photo.len(), 4, CLUSTER);
    let places = [300 * CLUSTER, 340 * CLUSTER, 600 * CLUSTER, 100 * CLUSTER];
    let pieces = scatter(&mut disk, photo, &cuts, &places);
    // Live files right after each piece.
    let live: Vec<std::ops::Range<u64>> = pieces
        .iter()
        .map(|&(p, len)| {
            let s = (p + len).next_multiple_of(CLUSTER) as u64;
            s..s + 6 * CLUSTER as u64
        })
        .collect();
    let space = SearchSpace::whole(disk.len() as u64).subtract(&live);
    let (found, stats) = run_space(&disk, &space, CarveOptions::default());
    assert_photo(&disk, at(&found, places[0]), photo, 4);
    assert_eq!(stats.multi, 1);
}

/// A piece of another photo from the same camera, at most `len` bytes,
/// cut so its restart markers line up with what `photo` expects after `cut`.
fn decoy_piece(seed: u64, photo: &[u8], cut: usize, len: usize) -> Vec<u8> {
    let other = &burst(&[seed])[0];
    let rsts = |d: &[u8]| -> Vec<usize> {
        let sos = d.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        (sos + 2..d.len() - 1).filter(|&i| d[i] == 0xFF && (0xD0..=0xD7).contains(&d[i + 1])).collect()
    };
    let before = rsts(photo).iter().filter(|&&p| p + 2 <= cut).count();
    let theirs = rsts(other);
    let from = theirs[before.max(1) - 1] + 2 + 37;
    other[from..(from + len).min(other.len() - 2)].to_vec()
}

#[test]
fn lookalike_pieces_nearer_than_the_real_ones_are_not_chosen() {
    // After each piece of the photo, a piece of another photo from the same
    // camera whose restart markers carry on just where the photo's would:
    // it decodes for a while. The real next piece is further away.
    for seed in [441u64, 442, 443] {
        let photo = &burst(&[seed])[0];
        let mut disk = pattern::bytes(seed, 8 << 20);
        let cuts = even_cuts(photo.len(), 3, CLUSTER);
        let places = [16 * CLUSTER, 200 * CLUSTER, 400 * CLUSTER];
        scatter(&mut disk, photo, &cuts, &places);
        for (j, &cut) in cuts.iter().enumerate() {
            let end = places[j] + if j == 0 { cut } else { cut - cuts[j - 1] };
            let d = end.next_multiple_of(CLUSTER) + CLUSTER;
            let decoy = decoy_piece(seed + 100, photo, cut, 40 * CLUSTER);
            disk[d..d + decoy.len()].copy_from_slice(&decoy);
        }
        let (found, stats) = run(&disk);
        assert_photo(&disk, at(&found, places[0]), photo, 3);
        assert!(stats.seams >= 2, "{stats:?}");
    }
}

#[test]
fn whole_lookalike_photos_between_the_pieces_are_left_alone() {
    // Other photos of the burst, intact, sit between the pieces. They're
    // found on their own, and none of their bytes end up in the photo.
    let photos = burst(&[451, 452, 453]);
    let photo = &photos[0];
    let mut disk = pattern::bytes(5, 8 << 20);
    let cuts = even_cuts(photo.len(), 3, CLUSTER);
    let places = [16 * CLUSTER, 300 * CLUSTER, 600 * CLUSTER];
    scatter(&mut disk, photo, &cuts, &places);
    let w1 = places[0] + cuts[0];
    let w2 = (places[1] + cuts[1] - cuts[0]).next_multiple_of(CLUSTER);
    assert!(w1 + photos[1].len() < places[1] && w2 + photos[2].len() < places[2]);
    disk[w1..w1 + photos[1].len()].copy_from_slice(&photos[1]);
    disk[w2..w2 + photos[2].len()].copy_from_slice(&photos[2]);
    let (found, _) = run(&disk);
    assert_photo(&disk, at(&found, places[0]), photo, 3);
    assert_eq!(at(&found, w1).carved.check, Check::Verified);
    assert_eq!(at(&found, w2).carved.check, Check::Verified);
}

#[test]
fn pieces_are_not_taken_from_files_already_found() {
    // A copy of the photo's last piece sits inside a tar archive found
    // earlier on the disk. Looking back from the second piece, the copy
    // comes first; the real last piece is nearer.
    let photo = &burst(&[461])[0];
    let cuts = even_cuts(photo.len(), 3, CLUSTER);
    let tail = &photo[cuts[1]..];
    let mut tar = documents::tar(6, "copies", 1, tail.len());
    tar[1024..1024 + tail.len()].copy_from_slice(tail);
    let mut disk = pattern::bytes(6, 8 << 20);
    let z = 16 * CLUSTER;
    disk[z..z + tar.len()].copy_from_slice(&tar);
    let places = [120 * CLUSTER, 300 * CLUSTER, 200 * CLUSTER];
    assert!(z + tar.len() < places[0]);
    scatter(&mut disk, photo, &cuts, &places);
    let (found, _) = run(&disk);
    assert_eq!(at(&found, z).carved.ext, "tar");
    let f = at(&found, places[0]);
    assert_photo(&disk, f, photo, 3);
    assert_eq!(f.extents[2].offset, places[2] as u64, "{:?}", f.extents);
}

#[test]
fn photo_with_a_missing_middle_piece_is_not_called_whole() {
    let photos = burst(&[471, 472]);
    let files: Vec<&[u8]> = photos.iter().map(Vec::as_slice).collect();
    let turns = [(0, 3), (1, 3), (0, 3), (1, 3), (0, 3), (1, 3)];
    let mut laid: Laid = interleave(7, 8 << 20, CLUSTER, 16 * CLUSTER, &files, &turns);
    // The photo's second piece was overwritten.
    let (p, len) = laid.pieces[0][1];
    laid.disk[p..p + len].copy_from_slice(&pattern::bytes(70, len));
    let (found, _) = run(&laid.disk);
    let f = at(&found, laid.start(0));
    assert!(!matches!(f.carved.check, Check::Verified | Check::StructureOk), "{:?}", f.extents);
    assert_honest(&laid.disk, f, &photos[0]);
    // The other photo is still put back together.
    assert_photo(&laid.disk, at(&found, laid.start(1)), &photos[1], laid.pieces[1].len() as u32);
}

#[test]
fn more_pieces_than_the_limit_are_not_joined() {
    let photo = &burst(&[481])[0];
    let mut disk = pattern::bytes(8, 8 << 20);
    let cuts = even_cuts(photo.len(), 5, CLUSTER);
    let places: Vec<usize> = (0..5).map(|i| (16 + 60 * i) * CLUSTER).collect();
    scatter(&mut disk, photo, &cuts, &places);
    let limit =
        |n| CarveOptions { gap: GapLimits { max_pieces: n, ..GapLimits::default() }, ..CarveOptions::default() };
    let (found, _) = run_with(&disk, limit(4));
    let f = at(&found, places[0]);
    assert!(matches!(f.carved.check, Check::DamagedFrom { .. }), "{:?}", f.carved.check);
    assert_honest(&disk, f, photo);
    let (found, _) = run_with(&disk, limit(5));
    assert_photo(&disk, at(&found, places[0]), photo, 5);
    // With the search for more than two pieces off, it stays one piece.
    let (found, stats) = run_with(&disk, limit(2));
    assert_eq!(at(&found, places[0]).fragments, 1);
    assert_eq!(stats.seams, 0);
}

#[test]
fn two_pieces_still_join_as_before() {
    // The plain bifragment case: same answer, and no seam search at all.
    let photo = &burst(&[491])[0];
    let mut disk = pattern::bytes(9, 4 << 20);
    let cuts = even_cuts(photo.len(), 2, CLUSTER);
    let places = [8 * CLUSTER, 100 * CLUSTER];
    scatter(&mut disk, photo, &cuts, &places);
    let (found, stats) = run(&disk);
    assert_photo(&disk, at(&found, places[0]), photo, 2);
    assert_eq!((stats.reassembled, stats.multi, stats.seams), (1, 0, 0), "{stats:?}");
}

#[test]
fn card_of_interleaved_broken_bursts_stays_bounded() {
    // Many bursts whose later pieces are all gone, between lookalike
    // pieces: every search gives up within its limits.
    let mut disk = pattern::bytes(10, 32 << 20);
    let heads = 12;
    for i in 0..heads {
        let ps = burst(&[500 + 2 * i as u64, 501 + 2 * i as u64]);
        let at = i * (2 << 20) + 16 * CLUSTER;
        let cut = 4 * CLUSTER;
        disk[at..at + cut].copy_from_slice(&ps[0][..cut]);
        // A lookalike's middle right after.
        let mid = &ps[1][cut..cut + 12 * CLUSTER];
        disk[at + cut..at + cut + mid.len()].copy_from_slice(mid);
    }
    let limits = GapLimits::default();
    let (found, stats) = run(&disk);
    assert!(found.iter().all(|f| f.fragments == 1), "{stats:?}");
    assert!(stats.seams <= heads as u64 * u64::from(limits.max_seams), "{stats:?}");
    assert!(stats.candidates <= limits.max_candidates, "{stats:?}");
    assert_eq!(stats.reassembled, 0);
}

#[test]
fn a_leftover_copy_of_a_piece_changes_nothing() {
    // An older copy of the photo's middle piece sits elsewhere (an earlier
    // save of the same file). Both joins give the same bytes: no doubt.
    let photo = &burst(&[511])[0];
    let mut disk = pattern::bytes(11, 8 << 20);
    let cuts = even_cuts(photo.len(), 3, CLUSTER);
    let places = [16 * CLUSTER, 300 * CLUSTER, 600 * CLUSTER];
    scatter(&mut disk, photo, &cuts, &places);
    let copy = 200 * CLUSTER;
    disk[copy..copy + cuts[1] - cuts[0]].copy_from_slice(&photo[cuts[0]..cuts[1]]);
    let (found, _) = run(&disk);
    assert_photo(&disk, at(&found, places[0]), photo, 3);
}

#[test]
fn two_middle_pieces_that_both_fit_mean_damaged_not_whole() {
    // A second version of the middle piece, one bit different, that still
    // decodes exactly (a coefficient's magnitude bit). Both joins check out
    // and differ: the photo can't be vouched for past that bit.
    let photo = &burst(&[521])[0];
    let cuts = even_cuts(photo.len(), 3, CLUSTER);
    let whole = |d: &[u8]| {
        let src = MemSource::new(d.to_vec());
        let space = SearchSpace::whole(d.len() as u64);
        let r = foundling_carve::Reader::new(&src, &space);
        matches!(
            foundling_carve::check_file(&formats::Jpeg, &r),
            foundling_carve::FileCheck::Parsed(c) if c.check == Check::Verified && c.len == d.len() as u64
        )
    };
    let (flip, other) = (cuts[0] + 3000..cuts[1] - 3000)
        .step_by(97)
        .find_map(|i| {
            let mut p = photo.clone();
            if p[i] == 0xFF || p[i] == 0xFE || p[i - 1] == 0xFF {
                return None;
            }
            p[i] ^= 1;
            whole(&p).then_some((i, p))
        })
        .expect("a bit that can flip");
    let mut disk = pattern::bytes(12, 8 << 20);
    let places = [16 * CLUSTER, 300 * CLUSTER, 600 * CLUSTER];
    scatter(&mut disk, photo, &cuts, &places);
    let alt = 200 * CLUSTER;
    disk[alt..alt + cuts[1] - cuts[0]].copy_from_slice(&other[cuts[0]..cuts[1]]);
    let (found, stats) = run(&disk);
    let f = at(&found, places[0]);
    assert_eq!(stats.multi, 1, "{stats:?}");
    match f.carved.check {
        Check::DamagedFrom { intact } => assert!(intact as usize <= flip, "intact {intact}, flip at {flip}"),
        c => panic!("called {c:?} with two different joins"),
    }
    assert_honest(&disk, f, if restored(&disk, f) == *photo { photo } else { &other });
}

#[test]
fn movie_seam_and_validation_budgets_hold_across_multiple_moov_candidates() {
    let (movie, mdat) = media::h264_movie(531, 80, MoovAt::End, true);
    let k = (mdat.start + mdat.len() / 2).next_multiple_of(CLUSTER);
    let moov_off = movie.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    let moov_bytes = &movie[moov_off..];
    let mut disk = pattern::bytes(13, 4 << 20);
    let a = 8 * CLUSTER;
    disk[a..a + k].copy_from_slice(&movie[..k]);
    // Place middle-piece lookalikes (first sample after split intact, rest noise)
    // and several tiling moov copies after mdat: budgets must cap the whole
    // movie search rather than resetting per moov.
    let mut mid = movie[k..k + 6 * CLUSTER].to_vec();
    mid[5 * CLUSTER..].fill(0xAA);
    for i in 0..4 {
        let m_at = a + k + (2 + 8 * i) * CLUSTER;
        disk[m_at..m_at + mid.len()].copy_from_slice(&mid);
        let p = a + mdat.end + (40 + 10 * i) * CLUSTER;
        disk[p..p + moov_bytes.len()].copy_from_slice(moov_bytes);
    }
    let gap = GapLimits { max_seams: 2, max_validations: 2, ..GapLimits::default() };
    let (found, stats) = run_with(&disk, CarveOptions { gap, ..CarveOptions::default() });
    assert_eq!(at(&found, a).fragments, 1);
    assert!(stats.seams <= 2, "{stats:?}");
    assert!(stats.validations <= 4, "{stats:?}");
}
