//! Damaged and hostile HFS+ volumes must never panic or loop: random bytes
//! over the catalog, the journal and the volume header, and truncation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_hfs::{HfsVolume, ScanOptions};
use foundling_testkit::hfs::{Blank, Compression, FileSpec, HfsImage, Layout};

fn sample() -> HfsImage {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let d = img.mkdir(root, "Folder");
    let mut ids = Vec::new();
    for i in 0..40u8 {
        ids.push(img.add_file(d, &format!("file {i:02}.bin"), &vec![i; 3000 + usize::from(i)], Layout::Fragmented(3)));
    }
    let text: Vec<u8> = b"text ".iter().cycle().take(100_000).copied().collect();
    img.add_file_with(
        root,
        "packed",
        FileSpec { compression: Some(Compression::LzvnResource), ..FileSpec::new(&text) },
    );
    let f = img.add_file(root, "linked", b"x", Layout::Contiguous);
    img.hard_link(f, d, "link");
    for id in ids.iter().step_by(4) {
        img.delete(*id);
    }
    img
}

fn exercise(bytes: Vec<u8>) {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    if let Ok(v) = HfsVolume::open(src.clone()) {
        let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        for e in l.entries.iter().take(200) {
            let mut buf = vec![0u8; 4096];
            foundling_core::read_at(&**v.source(), e, 0, &mut buf);
            let _ = l.path(e.id);
        }
        let _ = v.free_byte_ranges();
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
    let img = sample();
    let mut regions: Vec<(u64, u64)> = img.catalog_ranges();
    regions.push(img.journal_buffer().unwrap());
    regions.push((0, 4096));
    let base = img.into_bytes();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..300 {
        let mut b = base.clone();
        let (at, len) = regions[round % regions.len()];
        for _ in 0..1 + rng.next() % 64 {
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
fn truncated_and_empty_sources() {
    let base = sample().into_bytes();
    for len in [0usize, 512, 1024, 1536, 4096, 64 << 10, 1 << 20, base.len() - 4096] {
        exercise(base[..len].to_vec());
    }
    exercise(vec![0xFF; 1 << 20]);
}

// Found by fuzzing (docs/fuzzing.md): a volume cut short listed free
// blocks past the end of its source, which carving then searched.
#[test]
fn free_space_stays_inside_a_truncated_source() {
    let base = sample().into_bytes();
    for len in [base.len() / 2, base.len() / 2 + 1000, base.len() - 1] {
        let src: SharedSource = Arc::new(MemSource::new(base[..len].to_vec()));
        let Ok(v) = HfsVolume::open(src) else { continue };
        let free = v.free_byte_ranges();
        assert!(!free.is_empty());
        assert!(free.iter().all(|r| r.start < r.end && r.end <= len as u64), "{len}: {free:?}");
    }
}
