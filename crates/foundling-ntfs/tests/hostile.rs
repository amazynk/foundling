//! Hostile input: random damage to boot sectors, MFT records, runlists and
//! attribute lists must never panic, hang, or produce a restore that
//! writes without bound.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::restore_to;
use foundling_ntfs::{NtfsVolume, ScanOptions};
use foundling_testkit::ntfs::{FileOptions, Layout, NtfsImage, Piece};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

/// xorshift64*: deterministic, so a failure can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    /// A value that's often at an edge.
    fn nasty(&mut self) -> u8 {
        match self.below(6) {
            0 => 0,
            1 => 0xFF,
            2 => 0x80,
            3 => 0x7F,
            4 => 1,
            _ => self.next() as u8,
        }
    }
}

/// A small volume with one of everything the reader handles.
fn rich_image() -> NtfsImage {
    let mut img = NtfsImage::format(4 * MB, 4096, "HOSTILE");
    let base = img.cluster_count() - 120;
    let d = img.mkdir(img.root(), "Folder");
    let sub = img.mkdir(d, "Sub");
    img.add_file(d, "resident.txt", &pattern::bytes(1, 700), Layout::Resident);
    img.add_file(sub, "contiguous.bin", &pattern::bytes(2, 20_000), Layout::Contiguous);
    let frag = vec![Piece::At { lcn: base + 30, clusters: 2 }, Piece::At { lcn: base, clusters: 2 }];
    img.add_file(d, "fragmented.bin", &pattern::bytes(3, 4 * 4096), Layout::Pieces(frag));
    let listed = FileOptions { attribute_list: true, ..FileOptions::default() };
    let lp = vec![Piece::At { lcn: base + 50, clusters: 2 }, Piece::At { lcn: base + 60, clusters: 1 }];
    img.add_file_with(img.root(), "listed.bin", &pattern::bytes(4, 3 * 4096), Layout::Pieces(lp), listed);
    let sparse = vec![Piece::At { lcn: base + 80, clusters: 1 }, Piece::Sparse { clusters: 3 }];
    img.add_file(img.root(), "sparse.bin", &pattern::bytes(5, 4 * 4096), Layout::Pieces(sparse));
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    img.add_file_with(img.root(), "packed.bin", &pattern::bytes(6, 4096), Layout::Contiguous, comp);
    let gone = img.add_file(sub, "deleted.jpg", &pattern::fake_jpeg(7, 9000), Layout::Contiguous);
    img.delete(gone);
    let gone_dir = img.mkdir(img.root(), "Deleted folder");
    img.add_file(gone_dir, "inner.txt", b"inner", Layout::Resident);
    img.delete(gone_dir);
    img
}

/// Open, scan (with the orphan scan) and restore everything. Panics are
/// the failure; errors and empty results are fine.
fn exercise(bytes: Vec<u8>) {
    exercise_with(bytes, ScanOptions::default());
}

fn exercise_with(bytes: Vec<u8>, opts: ScanOptions) {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    let Ok(vol) = NtfsVolume::open(src) else { return };
    let _ = vol.info();
    let res = vol.scan_detailed(opts, &mut |_| ControlFlow::Continue(()));
    let l = &res.listing;
    let _ = l.stats();
    let volume_bytes = vol.boot().partition_bytes();
    for e in &l.entries {
        let _ = l.path(e.id);
        for x in &e.extents {
            assert!(x.end() <= volume_bytes, "extent past the volume: {x:?}");
        }
        if !e.is_dir() {
            // Sizes are bounded by what the volume could hold (sparse files
            // aside, which are flagged), so restoring always ends.
            assert!(e.size <= volume_bytes.saturating_mul(64), "absurd size {} for {}", e.size, e.name);
            if e.size <= 64 * MB {
                match restore_to(&**vol.source(), e, &mut std::io::sink()) {
                    Ok(_) => {}
                    Err(foundling_core::RestoreError::Unsupported(_)) => assert!(e.unsupported().is_some()),
                    Err(err) => panic!("restore failed: {err}"),
                }
            }
        }
    }
    for (id, lim) in &res.limitations {
        assert!(l.get(*id).is_some());
        let _ = lim.message();
    }
    for c in [0, vol.boot().last_cluster(), u64::MAX] {
        let _ = vol.is_allocated(c);
    }
    let _ = vol.free_clusters();
}

fn record_region(img: &NtfsImage) -> (usize, usize) {
    let start = img.cluster_off(img.mft_lcn()) as usize;
    (start, 96 * img.record_size())
}

/// Positions that keep the update sequence valid when changed, so the
/// damage reaches the attribute parser instead of failing the fixup check.
fn inside_fixups(r: &mut Rng, rs: usize) -> usize {
    loop {
        let p = 0x38 + r.below((rs - 0x38) as u64) as usize;
        if p % 512 < 510 {
            return p;
        }
    }
}

#[test]
fn mutated_records_never_panic() {
    let img = rich_image();
    let clean = img.bytes().to_vec();
    let rs = img.record_size();
    let (start, len) = record_region(&img);
    let mut r = Rng(0x00C0_FFEE);
    for _ in 0..300 {
        let mut b = clean.clone();
        for _ in 0..1 + r.below(12) {
            let rec = start + r.below((len / rs) as u64) as usize * rs;
            let at = if r.below(4) == 0 { r.below(rs as u64) as usize } else { inside_fixups(&mut r, rs) };
            b[rec + at] = r.nasty();
        }
        exercise(b);
    }
}

#[test]
fn every_byte_of_key_records() {
    // Records 0 ($MFT), 5 (root), 6 ($Bitmap) and the first user records
    // (both folders, three files, and the file with an attribute list plus
    // its extension records).
    let img = rich_image();
    let clean = img.bytes().to_vec();
    let rs = img.record_size();
    let (start, _) = record_region(&img);
    for rec in [0usize, 5, 6, 64, 65, 66, 67, 68, 69, 70, 71] {
        for at in 0..rs {
            if at % 512 >= 510 {
                continue;
            }
            // Alternate the damage between "all ones" and "sign bit".
            let v = if at % 2 == 0 { 0xFF } else { 0x80 };
            let mut b = clean.clone();
            let p = start + rec * rs + at;
            if b[p] == v {
                continue;
            }
            b[p] = v;
            // The free-space scan isn't what's being tested here.
            exercise_with(b, ScanOptions { orphan_scan: false });
        }
    }
}

#[test]
fn mutated_boot_sectors_never_panic() {
    let img = rich_image();
    let clean = img.bytes().to_vec();
    let backup = clean.len() - 512;
    let mut r = Rng(0xB007);
    for i in 0..300 {
        let mut b = clean.clone();
        for _ in 0..1 + r.below(6) {
            let at = r.below(0x60) as usize;
            b[at] = r.nasty();
            if i % 3 == 0 {
                b[backup + r.below(0x60) as usize] = r.nasty();
            }
        }
        exercise(b);
    }
}

#[test]
fn garbage_file_records_in_free_space() {
    // Records that look real enough to be picked up by the orphan scan.
    let img = rich_image();
    let clean = img.bytes().to_vec();
    let rs = img.record_size();
    let (start, _) = record_region(&img);
    let template = clean[start + 64 * rs..start + 65 * rs].to_vec();
    let free_at = img.cluster_off(img.cluster_count() / 2 + 200) as usize;
    let mut r = Rng(0x0BAD_F11E);
    for _ in 0..150 {
        let mut b = clean.clone();
        for k in 0..8usize {
            let at = free_at + k * rs;
            b[at..at + rs].copy_from_slice(&template);
            // A random record number, parent and contents.
            for _ in 0..r.below(40) {
                let p = inside_fixups(&mut r, rs);
                b[at + p] = r.nasty();
            }
            b[at + 0x2C..at + 0x30].copy_from_slice(&(r.below(200) as u32).to_le_bytes());
        }
        exercise(b);
    }
}

#[test]
fn truncated_and_tiny_sources() {
    let img = rich_image();
    let clean = img.bytes().to_vec();
    for len in [0usize, 1, 511, 512, 4096, 70_000, 300_000, clean.len() / 2, clean.len() - 1] {
        exercise(clean[..len].to_vec());
    }
    exercise(vec![0xFF; 1 << 20]);
}

#[test]
fn damaged_compressed_data_never_panics_and_restores_bounded() {
    // Compressed files whose stored clusters are then damaged: the chunk
    // headers and back-references the decoder trusts are garbage.
    let mut img = NtfsImage::format(4 * MB, 4096, "PACKED");
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let text = "compressible words, over and over. ".repeat(4000).into_bytes();
    let mut mixed = text[..65_536].to_vec();
    mixed.extend(vec![0u8; 65_536]);
    mixed.extend(pattern::bytes(9, 70_000));
    let a = img.add_file_with(img.root(), "text.txt", &text, Layout::Contiguous, comp.clone());
    let b = img.add_file_with(img.root(), "mixed.bin", &mixed, Layout::Contiguous, comp);
    img.delete(b);
    let clusters: Vec<u64> = img.clusters(a).into_iter().chain(img.clusters(b)).collect();
    let cs = img.cluster_size();
    let clean = img.bytes().to_vec();
    let mut r = Rng(0x0C0F_FEE5);
    for round in 0..200 {
        let mut b = clean.clone();
        for _ in 0..1 + r.below(16) {
            let c = clusters[r.below(clusters.len() as u64) as usize];
            // Often right at a chunk header (the start of a cluster, or
            // just after one), otherwise anywhere.
            let at = match r.below(3) {
                0 => r.below(2),
                1 => r.below(64),
                _ => r.below(cs),
            };
            b[(c * cs + at) as usize] = r.nasty();
        }
        if round % 10 == 0 {
            // Whole clusters of noise.
            let c = clusters[r.below(clusters.len() as u64) as usize] as usize * cs as usize;
            b[c..c + cs as usize].copy_from_slice(&pattern::bytes(round, cs as usize));
        }
        let src: SharedSource = Arc::new(MemSource::new(b));
        let vol = NtfsVolume::open(src).unwrap();
        let l = vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        for e in l.entries.iter().filter(|e| !e.is_dir()) {
            let mut out = Vec::new();
            let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
            // Damage shows as unreadable ranges, never as a longer file.
            assert_eq!(out.len() as u64, e.size, "{}", e.name);
            assert!(rep.unreadable.iter().all(|m| m.end <= e.size));
            let mut window = vec![0u8; 5000];
            for m in foundling_core::read_at(&**vol.source(), e, r.below(e.size.max(1)), &mut window) {
                assert!(m.start < m.end);
            }
        }
    }
    // The undamaged volume still restores exactly.
    exercise(clean);
}
