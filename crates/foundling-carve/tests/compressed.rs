//! xz, `.lzma`, bzip2, 7z and LZMA/bzip2 ZIP members, decoded while
//! carving: exact ends even when other data follows at once, streams
//! joined end to end, and honest damage (where decoding stopped, a CRC
//! that doesn't match, a cluster overwritten), from the testkit's own
//! encoders (see `real_archives.rs` for files from real tools).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, CarvedFile, Check, SearchSpace, carve, file_name};
use foundling_testkit::compress as enc;
use foundling_testkit::documents as d;
use foundling_testkit::pattern;

const AT: usize = 8 * 4096;

/// Carve `file`, put at a cluster with noise right after it.
fn carve_tight(file: &[u8]) -> Option<CarvedFile> {
    let mut disk = pattern::bytes(77, file.len() + (256 << 10));
    disk[AT..AT + file.len()].copy_from_slice(file);
    let src = MemSource::new(disk.clone());
    let found =
        carve(
            &src,
            &SearchSpace::whole(disk.len() as u64),
            CarveOptions::default(),
            &mut |_| ControlFlow::Continue(()),
        );
    found.into_iter().find(|f| f.offset == AT as u64)
}

fn data(seed: u64, len: usize) -> Vec<u8> {
    [enc::sample(seed, len / 2), pattern::bytes(seed + 1, len - len / 2)].concat()
}

/// An xz stream's index length, from its footer.
fn index_len(x: &[u8]) -> usize {
    (u32::from_le_bytes(x[x.len() - 8..x.len() - 4].try_into().unwrap()) as usize + 1) * 4
}

fn damaged_from(f: &CarvedFile) -> Option<u64> {
    match f.carved.check {
        Check::DamagedFrom { intact } => Some(intact),
        _ => None,
    }
}

#[test]
fn ends_are_exact_with_other_data_right_after() {
    let a = data(1, 40_000);
    let b = data(2, 25_000);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("xz", enc::xz(&[&a, &b], enc::XzCheck::Crc64, false)),
        ("xz", enc::xz(&[&a], enc::XzCheck::None, true)),
        ("xz", [enc::xz(&[&a], enc::XzCheck::Crc32, false), enc::xz(&[&b], enc::XzCheck::Sha256, true)].concat()),
        ("bz2", enc::bzip2_blocks(&[&a, &b], 1)),
        ("bz2", [enc::bzip2(&a), enc::bzip2(&b)].concat()),
        ("lzma", enc::lzma_alone(&a, 1 << 16, true)),
        ("lzma", enc::lzma_alone(&a, 1 << 16, false)),
        // A dictionary of 2 GiB claimed, little used: costs nothing.
        ("lzma", enc::lzma_alone(&a, 1 << 31, true)),
        ("7z", d::sevenzip_coded(3, "Trip", 3, 20_000, d::SevenZipCoder::Lzma, true)),
        ("7z", d::sevenzip_coded(4, "Trip", 3, 20_000, d::SevenZipCoder::Lzma2, false)),
        ("zip", enc::zip(&[("a", a.clone()), ("b", b.clone())], 14, false)),
        ("zip", enc::zip(&[("a", a.clone())], 12, false)),
    ];
    for (i, (ext, f)) in files.iter().enumerate() {
        let c = carve_tight(f).unwrap_or_else(|| panic!("{i} {ext}: not found"));
        assert_eq!((c.carved.ext, c.carved.len, c.carved.check), (*ext, f.len() as u64, Check::Verified), "{i}");
        // One byte short: never whole.
        if ext != &"zip" {
            let short = carve_tight(&f[..f.len() - 1]);
            assert!(short.as_ref().is_none_or(|s| damaged_from(s).is_some()), "{i} {ext} one byte short: {short:?}");
        }
    }
}

#[test]
fn checks_that_do_not_match_are_damage() {
    let a = data(5, 30_000);
    let b = data(6, 30_000);
    // xz: the first block's CRC-32 (the 4 bytes before the second block).
    let x = enc::xz(&[&a, &b], enc::XzCheck::Crc32, false);
    let first = enc::xz(&[&a], enc::XzCheck::Crc32, false);
    let index = first.len() - 12 - index_len(&first);
    let mut bad = x.clone();
    bad[index - 1] ^= 1;
    let c = carve_tight(&bad).expect("found");
    assert_eq!((c.carved.len, damaged_from(&c)), (x.len() as u64, Some(0)), "xz check");
    // The second block's: the first one is known good.
    let mut bad = x.clone();
    let second_check = x.len() - 12 - index_len(&x) - 4;
    bad[second_check] ^= 1;
    let c = carve_tight(&bad).expect("found");
    assert_eq!(damaged_from(&c), Some((index - 4) as u64 / 512 * 512), "xz second check");
    // bzip2: the second block's CRC (the combined CRC can't match then).
    let z = enc::bzip2_blocks(&[&a, &b], 1);
    let one = enc::bzip2_blocks(&[&a], 1);
    let mut bad = z.clone();
    // The second block's marker starts where the one-block stream's end
    // marker does: 10 bytes before its end, give or take a bit.
    let at = one.len() - 10 + 6;
    bad[at] ^= 0x01;
    let c = carve_tight(&bad).expect("found");
    let intact = damaged_from(&c).expect("damaged");
    assert!(intact > 0 && intact as usize <= at, "bz2: {:?}", c.carved);
    // The stored CRC changed, so the combined one no longer matches it: the
    // length is a guess that keeps the whole stream.
    assert!(c.carved.len >= z.len() as u64, "bz2 length");
}

#[test]
fn an_overwritten_cluster_is_where_damage_starts() {
    let a = data(7, 80_000);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("xz", enc::xz(&[&a], enc::XzCheck::Crc64, false)),
        ("7z", d::sevenzip_coded(8, "Trip", 2, 40_000, d::SevenZipCoder::Lzma, true)),
        ("7z", d::sevenzip_coded(9, "Trip", 2, 40_000, d::SevenZipCoder::Lzma2, false)),
    ];
    for (ext, f) in files {
        let mut bad = f.clone();
        let mid = f.len() / 2 / 512 * 512;
        bad[mid..mid + 512].fill(0);
        let c = carve_tight(&bad).expect("found");
        assert_eq!((c.carved.len, damaged_from(&c)), (f.len() as u64, Some(mid as u64)), "{ext}");
        // Another file written over it instead.
        let mut bad = f.clone();
        let png = foundling_testkit::samples::png(1, 16, 16);
        bad[mid..mid + png.len()].copy_from_slice(&png);
        let c = carve_tight(&bad).expect("found");
        assert_eq!(damaged_from(&c), Some(mid as u64), "{ext} under a png");
    }
}

#[test]
fn claims_the_data_does_not_bear_out_are_damage() {
    let a = data(10, 30_000);
    // A `.lzma` header claiming more than is there: decoding runs into
    // whatever follows.
    let mut f = enc::lzma_alone(&a, 1 << 16, true);
    f[5..13].copy_from_slice(&(a.len() as u64 + 5000).to_le_bytes());
    let c = carve_tight(&f).expect("found");
    assert!(damaged_from(&c).is_some(), "{:?}", c.carved);
    // An xz index listing a size that isn't what was decoded.
    let x = enc::xz(&[&a], enc::XzCheck::Crc32, false);
    let mut bad = x.clone();
    // The index's uncompressed size is its third number; break it and
    // fix the index CRC so only the size is wrong.
    let index_len = index_len(&x);
    let index = x.len() - 12 - index_len;
    let body = index_len - 4;
    let mut p = index + 2;
    while bad[p] & 0x80 != 0 {
        p += 1;
    }
    bad[p + 1] ^= 1;
    let crc = crc32fast::hash(&bad[index..index + body]);
    bad[index + body..index + body + 4].copy_from_slice(&crc.to_le_bytes());
    let c = carve_tight(&bad).expect("found");
    assert_eq!(damaged_from(&c), Some(index as u64 / 512 * 512), "{:?}", c.carved);
}

#[test]
fn a_tar_inside_names_the_file() {
    let t = d::tar(1, "Holiday photos", 2, 3000);
    let files = [
        (enc::xz(&[&t], enc::XzCheck::Crc64, false), "tar.xz"),
        (enc::bzip2(&t), "tar.bz2"),
        (enc::lzma_alone(&t, 1 << 16, false), "tar.lzma"),
    ];
    for (f, ext) in files {
        let c = carve_tight(&f).expect("found");
        assert_eq!((c.carved.ext, c.carved.check), (ext, Check::Verified));
        let name = file_name(&c);
        assert!(name.starts_with("2024-06-01 12-30-10 Holiday photos (") && name.ends_with(ext), "{name}");
    }
}
