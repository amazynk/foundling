//! bzip2 files and PNGs stored in two or more pieces, joined by their
//! blocks' or chunks' CRCs. Every file comes back exact, or is honestly
//! reported damaged.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, GapStats, SearchSpace, append_to_listing, carve_counted, formats,
};
use foundling_core::{Evidence, Listing, restore_to};
use foundling_testkit::fragments::{even_cuts, scatter};
use foundling_testkit::{compress, find_tool, pattern, samples};

const CLUSTER: usize = 4096;

fn run(disk: &[u8]) -> (Vec<CarvedFile>, GapStats) {
    let src = MemSource::new(disk.to_vec());
    let space = SearchSpace::whole(disk.len() as u64);
    carve_counted(
        &src,
        &space,
        CarveOptions::default(),
        formats::all(),
        &mut |_| {},
        &mut |_| ControlFlow::Continue(()),
    )
}

fn at(found: &[CarvedFile], offset: usize) -> &CarvedFile {
    found.iter().find(|f| f.offset == offset as u64).unwrap_or_else(|| {
        panic!("nothing at {offset:#x}: {:?}", found.iter().map(|f| (f.offset, f.carved.ext)).collect::<Vec<_>>())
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

fn assert_whole(disk: &[u8], f: &CarvedFile, file: &[u8], pieces: u32) {
    assert_eq!((f.fragments, f.carved.check, f.carved.len), (pieces, Check::Verified, file.len() as u64));
    assert_eq!(restored(disk, f), file, "restored bytes must equal the file");
}

/// A bzip2 file of several blocks (the testkit's own encoder: 90 KB
/// blocks at level 1).
fn bz(seed: u64, len: usize) -> Vec<u8> {
    compress::bzip2(&compress::sample(seed, len))
}

#[test]
fn two_pieces_with_noise_between() {
    let file = bz(1, 500_000);
    let mut disk = pattern::bytes(2, 4 << 20);
    let cuts = [file.len() / 2 / CLUSTER * CLUSTER];
    let places = [64 * CLUSTER, 200 * CLUSTER];
    scatter(&mut disk, &file, &cuts, &places);
    let (found, stats) = run(&disk);
    assert_whole(&disk, at(&found, places[0]), &file, 2);
    assert_eq!(stats.reassembled, 1);
}

#[test]
fn three_pieces_out_of_order() {
    let file = bz(3, 700_000);
    let mut disk = pattern::bytes(4, 6 << 20);
    let cuts = even_cuts(file.len(), 3, CLUSTER);
    // The last piece before the first; another file's start in a gap.
    let places = [300 * CLUSTER, 500 * CLUSTER, 100 * CLUSTER];
    scatter(&mut disk, &file, &cuts, &places);
    let other = bz(5, 50_000);
    let at_other = 400 * CLUSTER;
    disk[at_other..at_other + other.len()].copy_from_slice(&other);
    let (found, stats) = run(&disk);
    assert_whole(&disk, at(&found, places[0]), &file, 3);
    assert_eq!(stats.multi, 1);
    // The other file is still found, whole and alone.
    let o = at(&found, at_other);
    assert_eq!((o.fragments, o.carved.check, o.carved.len), (1, Check::Verified, other.len() as u64));
}

#[test]
fn a_missing_middle_piece_is_not_whole() {
    let file = bz(6, 700_000);
    let mut disk = pattern::bytes(7, 6 << 20);
    let cuts = even_cuts(file.len(), 3, CLUSTER);
    let places = [100 * CLUSTER, 300 * CLUSTER, 500 * CLUSTER];
    scatter(&mut disk, &file, &cuts, &places);
    // The middle piece is overwritten with noise.
    let mid = cuts[1] - cuts[0];
    disk[places[1]..places[1] + mid].copy_from_slice(&pattern::bytes(8, mid));
    let (found, _) = run(&disk);
    let f = at(&found, places[0]);
    assert!(!matches!(f.carved.check, Check::Verified | Check::StructureOk), "{:?}", f.carved);
}

#[test]
fn a_lookalike_file_next_door_is_not_joined() {
    // Another bzip2 file of the same kind: its blocks check out on their
    // own, but never as this file's continuation.
    let file = bz(9, 500_000);
    let other = bz(14, 500_000);
    let mut disk = pattern::bytes(10, 4 << 20);
    let cut = file.len() / 2 / CLUSTER * CLUSTER;
    // The first piece, then the lookalike's rest right after it, then
    // this file's rest further on.
    disk[64 * CLUSTER..64 * CLUSTER + cut].copy_from_slice(&file[..cut]);
    let decoy = 64 * CLUSTER + cut;
    disk[decoy..decoy + other.len() - cut].copy_from_slice(&other[cut..]);
    let rest = 400 * CLUSTER;
    disk[rest..rest + file.len() - cut].copy_from_slice(&file[cut..]);
    let (found, _) = run(&disk);
    assert_whole(&disk, at(&found, 64 * CLUSTER), &file, 2);
}

#[test]
fn files_from_bzip2_in_pieces() {
    let Some(bz) = find_tool("bzip2") else {
        eprintln!("skipped: bzip2 isn't installed");
        return;
    };
    let dir = std::env::var_os("CARGO_TARGET_TMPDIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let input = dir.join(format!("bz-pieces-{}", std::process::id()));
    let mut data = compress::sample(11, 1_500_000);
    data.extend(pattern::bytes(12, 300_000));
    std::fs::write(&input, &data).unwrap();
    for level in ["-1", "-9"] {
        let out = std::process::Command::new(&bz).args(["-c", level]).arg(&input).output().unwrap();
        assert!(out.status.success());
        let file = out.stdout;
        let mut disk = pattern::bytes(13, 8 << 20);
        let cuts = even_cuts(file.len(), 3, CLUSTER);
        let places = [100 * CLUSTER, 900 * CLUSTER, 600 * CLUSTER];
        scatter(&mut disk, &file, &cuts, &places);
        let (found, _) = run(&disk);
        // At -9 the first block is bigger than the first piece: with no
        // block that checks out, it isn't even known to be bzip2 (and a
        // piece holding no block boundary isn't looked for).
        if level == "-1" {
            assert_whole(&disk, at(&found, places[0]), &file, 3);
        } else if let Some(f) = found.iter().find(|f| f.offset == places[0] as u64) {
            assert!(
                f.fragments > 1 || !matches!(f.carved.check, Check::Verified | Check::StructureOk),
                "{:?}",
                f.carved
            );
            if f.fragments > 1 {
                assert_whole(&disk, f, &file, f.fragments);
            }
        }
    }
    let _ = std::fs::remove_file(&input);
}

#[test]
fn png_in_three_pieces_with_8k_chunks() {
    let png = samples::png_chunked(20, 300, 300, 8192);
    let mut disk = pattern::bytes(21, 6 << 20);
    let cuts = even_cuts(png.len(), 3, CLUSTER);
    let places = [300 * CLUSTER, 450 * CLUSTER, 100 * CLUSTER];
    scatter(&mut disk, &png, &cuts, &places);
    let (found, stats) = run(&disk);
    assert_whole(&disk, at(&found, places[0]), &png, 3);
    assert_eq!(stats.multi, 1);
}

#[test]
fn png_split_on_a_chunk_boundary() {
    // 4096-byte chunks (12 bytes of framing each) put a chunk boundary on
    // a cluster boundary now and then; cut at one.
    let png = samples::png_chunked(22, 200, 200, 4096 - 12);
    let first = 8 + 25 + 19;
    let cut = (first..png.len()).step_by(4096).find(|&c| c >= 32 * 1024 && c % CLUSTER == 0);
    let Some(cut) = cut else { return };
    let mut disk = pattern::bytes(23, 4 << 20);
    let places = [64 * CLUSTER, 300 * CLUSTER];
    scatter(&mut disk, &png, &[cut], &places);
    let (found, _) = run(&disk);
    assert_whole(&disk, at(&found, places[0]), &png, 2);
}

#[test]
fn png_with_a_lost_piece_is_not_whole() {
    let png = samples::png_chunked(24, 300, 300, 8192);
    let mut disk = pattern::bytes(25, 6 << 20);
    let cuts = even_cuts(png.len(), 3, CLUSTER);
    let places = [100 * CLUSTER, 300 * CLUSTER, 500 * CLUSTER];
    scatter(&mut disk, &png, &cuts, &places);
    let mid = cuts[1] - cuts[0];
    disk[places[1]..places[1] + mid].copy_from_slice(&pattern::bytes(26, mid));
    let (found, _) = run(&disk);
    let f = at(&found, places[0]);
    assert!(!matches!(f.carved.check, Check::Verified | Check::StructureOk), "{:?}", f.carved);
}
