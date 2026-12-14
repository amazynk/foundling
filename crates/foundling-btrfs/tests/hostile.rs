//! Damaged and hostile Btrfs volumes must never panic or loop: random bytes
//! over the tree blocks and the superblock, and truncation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_btrfs::{BtrfsVolume, ScanOptions};
use foundling_testkit::btrfs::{BtrfsImage, Compression, Csum, FS_TREE, FileSpec, Options, ROOT_DIR};

fn sample(csum: Csum) -> BtrfsImage {
    // CRC-32C is easy to forge, so damage that keeps a block "valid" is
    // also possible; xxhash64 makes the other half of the rounds.
    let mut img = BtrfsImage::format(Options { size: 80 << 20, csum, ..Options::default() });
    let d = img.mkdir(FS_TREE, ROOT_DIR, "Folder");
    let mut ids = Vec::new();
    for i in 0..60u8 {
        ids.push(img.add_file_with(
            FS_TREE,
            d,
            &format!("file {i:02}.bin"),
            FileSpec { fragments: 1 + usize::from(i % 3), ..FileSpec::new(&vec![i; 3000 + 700 * usize::from(i)]) },
        ));
    }
    let text: Vec<u8> = b"text ".iter().cycle().take(100_000).copied().collect();
    img.add_file_with(FS_TREE, ROOT_DIR, "packed", FileSpec { compression: Compression::Zstd, ..FileSpec::new(&text) });
    let sv = img.create_subvolume(FS_TREE, ROOT_DIR, "sub");
    img.add_file(sv, ROOT_DIR, "in sub", b"x");
    img.commit();
    for id in ids.iter().step_by(4) {
        img.delete(FS_TREE, *id);
    }
    img.commit();
    img
}

fn exercise(bytes: Vec<u8>) {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    let _ = foundling_btrfs::probe_detailed(&*src, 0);
    if let Ok(v) = BtrfsVolume::open(src.clone()) {
        let _ = v.info();
        let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        for e in l.entries.iter().take(300) {
            let mut buf = vec![0u8; 8192];
            foundling_core::read_at(&**v.source(), e, 0, &mut buf);
            let _ = l.path(e.id);
        }
        let len = src.len();
        assert!(v.free_byte_ranges().iter().all(|r| r.start < r.end && r.end <= len));
    }
}

/// A small deterministic generator (xorshift), so failures reproduce.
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
fn random_damage_to_metadata() {
    let crc = sample(Csum::Crc32c);
    let mut crc_regions: Vec<(u64, u64)> = crc.tree_block_ranges();
    crc_regions.push((65536, 4096));
    let crc_base = crc.into_bytes();

    let xx = sample(Csum::Xxhash64);
    let mut xx_regions: Vec<(u64, u64)> = xx.tree_block_ranges();
    xx_regions.push((65536, 4096));
    let xx_base = xx.into_bytes();

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..200 {
        let (base, regions) = if round % 2 == 0 { (&crc_base, &crc_regions) } else { (&xx_base, &xx_regions) };
        let mut b = base.clone();
        let (at, len) = regions[(rng.next() as usize) % regions.len()];
        for _ in 0..1 + rng.next() % 32 {
            let o = (at + rng.next() % len) as usize;
            b[o] = match rng.next() % 4 {
                0 => 0,
                1 => 0xFF,
                _ => rng.next() as u8,
            };
        }
        exercise(b);
    }
}

#[test]
fn forged_checksums_on_damaged_blocks() {
    // Damage that keeps every checksum right: the parser itself must hold.
    let crc = sample(Csum::Crc32c);
    let crc_regions = crc.tree_block_ranges();
    let crc_base = crc.into_bytes();

    let xx = sample(Csum::Xxhash64);
    let xx_regions = xx.tree_block_ranges();
    let xx_base = xx.into_bytes();

    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for round in 0..150 {
        let (csum, base, regions) = if round % 2 == 0 {
            (Csum::Crc32c, &crc_base, &crc_regions)
        } else {
            (Csum::Xxhash64, &xx_base, &xx_regions)
        };
        let mut b = base.clone();
        let (at, len) = regions[(rng.next() as usize) % regions.len()];
        for _ in 0..1 + rng.next() % 16 {
            // Past the header's checksum and identity, into the items.
            let o = (at + 101 + rng.next() % (len - 101)) as usize;
            b[o] = rng.next() as u8;
        }
        let blk = &mut b[at as usize..(at + len) as usize];
        let c = csum.compute(&blk[32..]);
        blk[..c.len()].copy_from_slice(&c);
        exercise(b);
    }
}

#[test]
fn truncated_and_empty_sources() {
    let base = sample(Csum::Crc32c).into_bytes();
    for len in [0usize, 512, 65536, 69632, 1 << 20, 8 << 20, base.len() / 2, base.len() - 4096] {
        exercise(base[..len].to_vec());
    }
    exercise(vec![0xFF; 1 << 20]);
}
