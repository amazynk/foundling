//! Movies in two pieces: a split `mdat`, a `moov` stored apart from its
//! `mdat`, decoys, and a recording that lost its index.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, GapLimits, GapStats, SearchSpace, append_to_listing, carve_counted, formats,
};
use foundling_core::{Evidence, Listing, restore_to};
use foundling_testkit::media::{self, MoovAt};
use foundling_testkit::pattern;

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
            "nothing at {offset:#x}; found {:#?}",
            found.iter().map(|f| (f.offset, f.carved.ext, f.carved.len, f.carved.check)).collect::<Vec<_>>()
        )
    })
}

fn restored(disk: &[u8], f: &CarvedFile) -> Vec<u8> {
    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, std::slice::from_ref(f));
    let e = listing.get(ids[0]).unwrap();
    assert!(e.evidence.contains(&Evidence::Reassembled { fragments: 2 }));
    let mut out = Vec::new();
    restore_to(&MemSource::new(disk.to_vec()), e, &mut out).unwrap();
    out
}

/// The movie came back from two pieces split at `k`. Where no NAL length
/// field pins the split down, the movie is reported damaged from the
/// lowest possible split, and only the bytes from there to the split used
/// may differ.
fn assert_whole(disk: &[u8], f: &CarvedFile, movie: &[u8], k: usize) {
    assert_eq!(f.fragments, 2, "should be put back together from two pieces");
    assert_eq!(f.carved.len, movie.len() as u64);
    let out = restored(disk, f);
    let used = f.extents[0].len as usize;
    let first_diff = out.iter().zip(movie).position(|(x, y)| x != y);
    match f.carved.check {
        Check::StructureOk => {
            assert!(out == movie, "restored bytes differ from {first_diff:?}; extents {:?}", f.extents);
        }
        Check::DamagedFrom { intact } => {
            let intact = intact as usize;
            assert!(intact <= k && k <= used, "split {k} not in {intact}..={used}");
            assert_eq!(out[..intact], movie[..intact]);
            assert_eq!(out[used..], movie[used..]);
        }
        c => panic!("{c:?}"),
    }
}

/// A noisy disk with `movie` split at `k`: the first piece at `a`, the
/// second at `b`.
fn split_disk(movie: &[u8], k: usize, a: usize, b: usize, mb: usize) -> Vec<u8> {
    let mut disk = pattern::bytes(321, mb << 20);
    disk[a..a + k].copy_from_slice(&movie[..k]);
    disk[b..b + movie.len() - k].copy_from_slice(&movie[k..]);
    disk
}

#[test]
fn intact_movie_checks_every_sample() {
    let (movie, _) = media::h264_movie(1, 60, MoovAt::End, true);
    let mut disk = pattern::bytes(5, 4 << 20);
    disk[CLUSTER * 4..CLUSTER * 4 + movie.len()].copy_from_slice(&movie);
    let (found, _) = run(&disk);
    let f = at(&found, CLUSTER * 4);
    assert_eq!(f.carved.check, Check::StructureOk);
    assert_eq!(f.carved.len, movie.len() as u64);
    assert_eq!(f.fragments, 1);
    assert!(foundling_carve::file_name(f).starts_with("2024-06-01 12-30-10 ("));
}

#[test]
fn split_mdat_with_moov_at_the_end() {
    let (movie, mdat) = media::h264_movie(2, 80, MoovAt::End, true);
    let k = (mdat.start + mdat.len() / 3).next_multiple_of(CLUSTER);
    let a = 8 * CLUSTER;
    let b = a + k + 37 * CLUSTER;
    let disk = split_disk(&movie, k, a, b, 4);
    let (found, stats) = run(&disk);
    assert_whole(&disk, at(&found, a), &movie, k);
    assert_eq!(stats.reassembled, 1);
    // The second piece isn't reported again.
    assert!(!found.iter().any(|f| f.offset >= b as u64 && f.offset < (b + movie.len() - k) as u64));
}

/// Offsets of every NAL length field in an H.264 movie's mdat.
fn length_fields(movie: &[u8], mdat: &std::ops::Range<usize>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut p = mdat.start;
    // Samples are back to back, video and audio interleaved; without audio
    // the whole mdat is one NAL chain.
    while p + 4 <= mdat.end {
        out.push(p);
        p += 4 + u32::from_be_bytes(movie[p..p + 4].try_into().unwrap()) as usize;
    }
    out
}

#[test]
fn split_next_to_length_fields_is_exact() {
    let (movie, mdat) = media::h264_movie(12, 120, MoovAt::End, false);
    let fields = length_fields(&movie, &mdat);
    // A 512-byte boundary with a length field just before and just after.
    let k = ((mdat.start + 2048).next_multiple_of(512)..mdat.end - 2048)
        .step_by(512)
        .find(|&k| fields.iter().any(|&f| f + 6 <= k && f + 512 > k) && fields.iter().any(|&f| f >= k && f < k + 500))
        .expect("a boundary between close length fields");
    let a = 8 * CLUSTER;
    let b = a + k + 21 * CLUSTER;
    let disk = split_disk(&movie, k, a, b, 4);
    let (found, _) = run_with(&disk, CarveOptions { block: 512, ..CarveOptions::default() });
    let f = at(&found, a);
    assert_eq!(f.carved.check, Check::StructureOk);
    assert_whole(&disk, f, &movie, k);
}

#[test]
fn moov_stored_apart_from_mdat() {
    // The camera's last cluster of media data and its index ended up far
    // away, before the first piece.
    let (movie, mdat) = media::h264_movie(3, 60, MoovAt::End, false);
    let k = mdat.end / CLUSTER * CLUSTER;
    assert!(k > mdat.start && k < mdat.end);
    let b = 4 * CLUSTER;
    let a = 300 * CLUSTER;
    let disk = split_disk(&movie, k, a, b, 4);
    let (found, _) = run(&disk);
    assert_whole(&disk, at(&found, a), &movie, k);
}

#[test]
fn fast_start_movie_with_split_mdat() {
    let (movie, mdat) = media::h264_movie(4, 80, MoovAt::Start, true);
    let k = (mdat.start + mdat.len() / 2).next_multiple_of(CLUSTER);
    let a = 8 * CLUSTER;
    let b = a + k + 120 * CLUSTER;
    let disk = split_disk(&movie, k, a, b, 4);
    let (found, _) = run(&disk);
    assert_whole(&disk, at(&found, a), &movie, k);
}

#[test]
fn decoy_movie_is_not_joined() {
    // Movie A lost its second piece; movie B, intact, sits where A's would
    // be. A must not be glued to B's tail or index.
    let (a_movie, a_mdat) = media::h264_movie(5, 60, MoovAt::End, true);
    let (b_movie, _) = media::h264_movie(6, 60, MoovAt::End, true);
    let k = (a_mdat.start + a_mdat.len() / 2).next_multiple_of(CLUSTER);
    let mut disk = pattern::bytes(9, 4 << 20);
    let a = 8 * CLUSTER;
    disk[a..a + k].copy_from_slice(&a_movie[..k]);
    let b = a + k + 5 * CLUSTER;
    disk[b..b + b_movie.len()].copy_from_slice(&b_movie);
    // And a copy of B's index placed where A's would be if A were whole.
    let moov = b_movie.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    let rem = (a + a_mdat.end) % CLUSTER;
    let p = (b + b_movie.len()).next_multiple_of(CLUSTER) + 2 * CLUSTER + rem;
    disk[p..p + b_movie.len() - moov].copy_from_slice(&b_movie[moov..]);
    let (found, stats) = run(&disk);
    let f = at(&found, a);
    assert_eq!(f.fragments, 1);
    assert!(matches!(f.carved.check, Check::DamagedFrom { .. } | Check::DecodeFailed), "{:?}", f.carved.check);
    assert_eq!(stats.reassembled, 0);
    assert_eq!(at(&found, b).carved.check, Check::StructureOk);
}

#[test]
fn recording_without_index_stays_unplayable() {
    let (mut movie, _) = media::h264_movie(7, 40, MoovAt::End, true);
    let moov = movie.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    movie.truncate(moov);
    let mut disk = pattern::bytes(10, 2 << 20);
    disk[CLUSTER * 4..CLUSTER * 4 + movie.len()].copy_from_slice(&movie);
    let (found, stats) = run(&disk);
    let f = at(&found, CLUSTER * 4);
    assert_eq!(f.carved.check, Check::DecodeFailed);
    assert_eq!(f.carved.len, movie.len() as u64);
    assert_eq!(stats.reassembled, 0);
}

#[test]
fn search_stays_bounded() {
    // Many movies that lost their second piece, on a noisy card.
    let mut disk = pattern::bytes(11, 16 << 20);
    let mut a = 4 * CLUSTER;
    for seed in 0..8 {
        let (movie, mdat) = media::h264_movie(20 + seed, 30, MoovAt::Start, false);
        let k = (mdat.start + mdat.len() / 2).next_multiple_of(CLUSTER);
        disk[a..a + k].copy_from_slice(&movie[..k]);
        a += k + 50 * CLUSTER;
    }
    let limits = GapLimits { max_candidates: 20_000, ..GapLimits::default() };
    let (found, stats) = run_with(&disk, CarveOptions { gap: limits, ..CarveOptions::default() });
    assert!(stats.candidates <= 20_000 + 2048, "{stats:?}");
    assert_eq!(stats.reassembled, 0);
    assert!(found.iter().filter(|f| f.carved.ext == "mp4").all(|f| f.fragments == 1));
}
