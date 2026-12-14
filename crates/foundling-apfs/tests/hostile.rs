//! Damaged and hostile containers never panic, never hang, and never claim
//! more than the source holds.

use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_apfs::{ApfsContainer, ScanOptions, probe};
use foundling_block::{MemSource, SharedSource};
use foundling_core::restore_to;
use foundling_testkit::apfs::{ApfsImage, Compression, Layout, VolumeOptions};
use foundling_testkit::pattern::bytes as pattern;

fn sample() -> Vec<u8> {
    let mut img = ApfsImage::format(4 << 20);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let d = img.mkdir(v, img.root(), "dir");
    let f = img.add_file(v, d, "a.bin", &pattern(1, 30_000), Layout::Fragmented(3));
    img.hard_link(v, f, img.root(), "link.bin");
    img.add_file(v, img.root(), "z.txt", &pattern(2, 70_000), Layout::Compressed(Compression::LzvnResourceFork));
    img.add_file(v, img.root(), "s.img", &pattern(3, 5 * 4096), Layout::Sparse(vec![4096..8192]));
    let g = img.add_file(v, d, "gone.bin", &pattern(4, 9000), Layout::Contiguous);
    img.snapshot(v, "snap");
    img.delete(v, g);
    img.commit();
    img.into_bytes()
}

/// Probe, open, scan and restore everything, as the engine would.
fn exercise(bytes: Vec<u8>) {
    let len = bytes.len() as u64;
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    let _ = probe(&*src, 0);
    let Ok(c) = ApfsContainer::open(src.clone()) else { return };
    let _ = c.info();
    let free = c.free_byte_ranges();
    assert!(free.iter().all(|r| r.end <= len));
    let l = c.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    for e in &l.entries {
        assert!(e.extents.iter().all(|x| x.end() <= len), "{e:?}");
        if !e.is_dir() && e.size <= 1 << 24 {
            let _ = restore_to(&**c.source(), e, &mut io::sink());
        }
    }
}

/// xorshift, so failures can be reproduced from the seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn random_damage_to_metadata_blocks() {
    let base = sample();
    let blocks = base.len() / 4096;
    // Metadata blocks: anything with an object header that checks.
    let meta: Vec<usize> = (0..blocks)
        .filter(|&b| {
            let blk = &base[b * 4096..(b + 1) * 4096];
            foundling_apfs::fletcher64(blk).to_le_bytes() == blk[..8]
        })
        .collect();
    assert!(meta.len() > 10);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..150 {
        let mut b = base.clone();
        for _ in 0..1 + rng.next() % 4 {
            let blk = meta[(rng.next() % meta.len() as u64) as usize];
            let n = 1 + rng.next() % 16;
            for _ in 0..n {
                let o = blk * 4096 + (rng.next() % 4096) as usize;
                b[o] = rng.next() as u8;
            }
            // Keep the checksum right half the time, so the damage gets
            // past it and into the parsers.
            if rng.next() % 2 == 0 {
                let c = foundling_apfs::fletcher64(&b[blk * 4096..(blk + 1) * 4096]);
                b[blk * 4096..blk * 4096 + 8].copy_from_slice(&c.to_le_bytes());
            }
        }
        exercise(b);
    }
}

#[test]
fn truncated_and_empty_sources() {
    let base = sample();
    for len in [0, 31, 36, 4095, 4096, 8192, 40 * 4096, base.len() / 2] {
        exercise(base[..len].to_vec());
    }
    exercise(vec![0u8; 1 << 20]);
}
