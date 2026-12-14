//! Recut public originals at different boundaries. Set FOUNDLING_CFREDS_DIR
//! to the unpacked image directory used by tools/compare/public.py.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::PathBuf;

use foundling_block::{BlockSource, MemSource, sim::FaultySource};
use foundling_carve::{CarveOptions, CarvedFile, Check, GapLimits, SearchSpace, carve};
use sha2::{Digest, Sha256};

const SECTOR: usize = 512;
const START: usize = 37 * SECTOR;

fn original(file: &str) -> Option<Vec<u8>> {
    let Some(dir) = std::env::var_os("FOUNDLING_CFREDS_DIR") else {
        eprintln!("skipping public three-run test without FOUNDLING_CFREDS_DIR");
        return None;
    };
    // L0 has one contiguous range per file. Verify the bytes before
    // using them. No test reads a device or downloads its own fixtures.
    let line = include_str!("../../../tools/compare/public/originals.csv")
        .lines()
        .find(|s| s.starts_with("L0_") && s.split(',').nth(1) == Some(file))
        .unwrap();
    let fields: Vec<_> = line.split(',').collect();
    let path = PathBuf::from(dir).join(fields[0]);
    assert!(path.symlink_metadata().unwrap().is_file());
    let (sector, len) = fields[4].split_once('+').unwrap();
    let mut image = std::fs::File::open(path).unwrap();
    image.seek(SeekFrom::Start(sector.parse::<u64>().unwrap() * SECTOR as u64)).unwrap();
    let mut bytes = vec![0; len.parse().unwrap()];
    image.read_exact(&mut bytes).unwrap();
    for (i, v) in Sha256::digest(&bytes).iter().enumerate() {
        assert_eq!(*v, u8::from_str_radix(&fields[3][i * 2..i * 2 + 2], 16).unwrap());
    }
    Some(bytes)
}

fn lay_out(pieces: &[&[u8]]) -> Vec<u8> {
    let mut disk = vec![0x35; START];
    for piece in pieces {
        disk.extend_from_slice(piece);
        disk.resize(disk.len().next_multiple_of(SECTOR), 0);
    }
    disk.resize(disk.len() + 33 * SECTOR, 0x77);
    disk
}

fn scan(src: &dyn BlockSource, gap: GapLimits) -> Vec<CarvedFile> {
    carve(src, &SearchSpace::whole(src.len()), CarveOptions { gap, ..CarveOptions::default() }, &mut |_| {
        ControlFlow::Continue(())
    })
}

fn joined(disk: &[u8]) -> Vec<CarvedFile> {
    scan(&MemSource::new(disk.to_vec()), GapLimits::default()).into_iter().filter(|f| f.fragments == 3).collect()
}

fn check(disk: &[u8], result: &CarvedFile, offset: usize, expected: &[u8], verdict: Check) {
    assert_eq!(result.offset, offset as u64);
    assert_eq!(result.carved.check, verdict);
    let actual: Vec<_> =
        result.extents.iter().flat_map(|e| &disk[e.offset as usize..e.end() as usize]).copied().collect();
    assert_eq!(Sha256::digest(&actual), Sha256::digest(expected));
}

#[test]
fn every_three_run_permutation_with_unequal_cuts() {
    let Some(bytes) = original("D3.xlsx") else { return };
    let (a, rest) = bytes.split_at(10 * SECTOR);
    let (b, c) = rest.split_at(11 * SECTOR);
    for (parts, head) in [([a, c, b], 0), ([b, a, c], 11), ([c, b, a], c.len().div_ceil(SECTOR) + 11)] {
        let disk = lay_out(&parts);
        let files = joined(&disk);
        assert_eq!(files.len(), 1, "header at sector {head}");
        check(&disk, &files[0], START + head * SECTOR, &bytes, Check::Verified);
    }
}

#[test]
fn two_office_files_with_distinct_allocation_widths() {
    let Some(a) = original("D3.xlsx") else { return };
    let b = original("D5.docx").unwrap();
    let (x, y) = (15 * SECTOR, 3 * SECTOR);
    let mut disk = lay_out(&[&a[..x], &b[..y], &a[x..2 * x], &b[y..2 * y], &a[2 * x..], &b[2 * y..]]);
    let files = joined(&disk);
    assert_eq!(files.len(), 2);
    check(&disk, &files[0], START, &a, Check::Verified);
    check(&disk, &files[1], START + x, &b, Check::Verified);
    // Never bless a layout just because the first participant checks out.
    disk[START + 2 * x + y + 50] ^= 1;
    assert!(joined(&disk).is_empty());
}

#[test]
fn a_resource_digest_must_cover_the_reordered_wim_payload() {
    let Some(bytes) = original("arc5.wim") else { return };
    let (a, rest) = bytes.split_at(183 * SECTOR);
    let (b, c) = rest.split_at(457 * SECTOR);
    let mut disk = lay_out(&[c, b, a]);
    let files = joined(&disk);
    assert_eq!(files.len(), 1);
    check(&disk, &files[0], START + c.len().next_multiple_of(SECTOR) + b.len(), &bytes, Check::StructureOk);
    disk[START + 300] ^= 1;
    assert!(joined(&disk).is_empty());
}

#[test]
fn a_join_must_respect_read_errors_and_search_limits() {
    let Some(bytes) = original("D3.xlsx") else { return };
    let a = 15 * SECTOR;
    let disk = lay_out(&[&bytes[..a], &bytes[2 * a..], &bytes[a..2 * a]]);
    assert_eq!(joined(&disk).len(), 1);
    let src = MemSource::new(disk);
    let base = GapLimits::default();
    for gap in [
        GapLimits { enabled: false, ..base },
        GapLimits { max_validations: 0, ..base },
        GapLimits { max_pieces: 2, ..base },
        GapLimits { max_candidates: 1, ..base },
        GapLimits { max_seam_bytes: 512, ..base },
        GapLimits { max_gap_back: 0, ..base },
    ] {
        assert!(scan(&src, gap).iter().all(|f| f.fragments == 1), "{gap:?}");
    }
    let bad = (START + a) as u64;
    let faulty = FaultySource::new(src, vec![bad..bad + 512]);
    assert!(scan(&faulty, base).iter().all(|f| f.fragments == 1 && f.carved.check != Check::Verified));
}

#[test]
fn valid_jpeg_decodes_only_establish_a_common_prefix() {
    let Some(photo) = original("09260002.jpg") else { return };
    // Moving the first cut a sector in either direction still decodes
    // every MCU. Only the prefix shared by all three maps is reliable.
    let width = 39 * SECTOR;
    for delta in [width - SECTOR, width + SECTOR] {
        let mut alt = photo[..width].to_vec();
        alt.extend_from_slice(&photo[2 * width..]);
        let mut candidate = alt[..delta].to_vec();
        candidate.extend_from_slice(&photo[width..2 * width]);
        candidate.extend_from_slice(&alt[delta..]);
        assert_ne!(Sha256::digest(&candidate), Sha256::digest(&photo));
        let files = scan(&MemSource::new(candidate), GapLimits::default());
        assert_eq!(files[0].carved.check, Check::Verified);
    }
    let disk = lay_out(&[&photo[..width], &photo[2 * width..], &photo[width..2 * width]]);
    let files = joined(&disk);
    assert_eq!(files.len(), 1);
    check(&disk, &files[0], START, &photo, Check::DamagedFrom { intact: (width - SECTOR) as u64 });
}

#[test]
fn packet_counts_constrain_the_stride_even_with_a_short_last_round() {
    let Some(a) = original("audio4.wma") else { return };
    let b = original("D3.xlsx").unwrap();
    let (x, y) = (950 * SECTOR, 17 * SECTOR);
    let mut disk = lay_out(&[&a[..x], &b[..y], &a[x..2 * x], &b[y..2 * y], &a[2 * x..], &b[2 * y..]]);
    let files = joined(&disk);
    assert_eq!(files.len(), 2);
    check(&disk, &files[0], START, &a, Check::StructureOk);
    check(&disk, &files[1], START + x, &b, Check::Verified);
    // A disagreement between the two packet counts defeats the exception
    // for a stale overall size.
    let header = u64::from_le_bytes(a[16..24].try_into().unwrap()) as usize;
    disk[START + header + 40] ^= 1;
    assert!(joined(&disk).is_empty());
}

#[test]
fn a_size_field_cannot_establish_a_join_across_silence() {
    let Some(wave) = original("audio2.wav") else { return };
    let width = wave.len() / 3 / SECTOR * SECTOR;
    let mut disk = lay_out(&[&wave[..width], &wave[2 * width..], &wave[width..2 * width]]);
    let files = joined(&disk);
    assert_eq!(files.len(), 1);
    check(&disk, &files[0], START, &wave, Check::StructureOk);
    disk[START + width - 2 * SECTOR..START + width + 2 * SECTOR].fill(0);
    let middle = START + width + (wave.len() - width * 2).next_multiple_of(SECTOR);
    disk[middle..middle + 2 * SECTOR].fill(0);
    assert!(joined(&disk).is_empty());
}

#[test]
fn tiff_rows_must_agree_on_both_sides_of_each_cut() {
    let Some(tiff) = original("100_0018.tif") else { return };
    let width = tiff.len() / 3 / SECTOR * SECTOR;
    let mut disk = lay_out(&[&tiff[..width], &tiff[2 * width..], &tiff[width..2 * width]]);
    let files = joined(&disk);
    assert_eq!(files.len(), 1);
    check(&disk, &files[0], START, &tiff, Check::StructureOk);
    // Leave the directory, strip lengths and the bytes AFTER the join intact.
    disk[START + width - SECTOR..START + width].fill(0xff);
    assert!(joined(&disk).is_empty());
}
