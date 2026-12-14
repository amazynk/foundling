//! Damaged and hostile XFS volumes must never panic or loop: random bytes
//! over the metadata (with and without CRCs to stop them), and truncation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_testkit::xfs::{Layout, Options, XfsImage};
use foundling_xfs::{Realtime, ScanOptions, XfsVolume};

fn sample(opts: Options) -> XfsImage {
    let mut img = XfsImage::format(opts);
    let root = img.root();
    let d = img.mkdir(root, "Folder");
    let mut ids = Vec::new();
    for i in 0..60u8 {
        let layout = if i % 7 == 0 { Layout::Fragmented(30) } else { Layout::Fragmented(1 + usize::from(i % 3)) };
        ids.push(img.add_file(d, &format!("file {i:02}.bin"), &vec![i; 3000 + 900 * usize::from(i)], layout));
    }
    let s = img.mkdir(root, "short");
    img.add_file(s, "a", b"a", Layout::Contiguous);
    for (k, id) in ids.iter().enumerate().step_by(4) {
        if k % 8 == 0 {
            img.delete(*id);
        } else {
            img.delete_keeping_extents(*id);
        }
    }
    img
}

fn exercise(bytes: Vec<u8>) {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    let _ = foundling_xfs::probe_detailed(&*src, 0);
    if let Ok(v) = XfsVolume::open(src.clone()) {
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

fn damage(opts: Options, rounds: usize, seed: u64) {
    let img = sample(opts);
    let regions = img.metadata_ranges();
    let base = img.into_bytes();
    let mut rng = Rng(seed);
    for _ in 0..rounds {
        let mut b = base.clone();
        let (at, len) = regions[(rng.next() as usize) % regions.len()];
        for _ in 0..1 + rng.next() % 32 {
            let o = (at + rng.next() % len.max(1)) as usize;
            if o < b.len() {
                b[o] = match rng.next() % 4 {
                    0 => 0,
                    1 => 0xFF,
                    _ => rng.next() as u8,
                };
            }
        }
        exercise(b);
    }
}

#[test]
fn random_damage_to_v5_metadata() {
    damage(Options::v5(), 150, 0x9E37_79B9_7F4A_7C15);
}

#[test]
fn random_damage_to_v4_metadata() {
    // No CRCs: every damaged structure reaches the parsers.
    damage(Options::v4(), 200, 0x0123_4567_89AB_CDEF);
}

#[test]
fn truncated_and_empty_sources() {
    let base = sample(Options::v5()).into_bytes();
    for len in [0usize, 512, 1024, 4096, 64 << 10, 1 << 20, base.len() / 2, base.len() - 4096] {
        exercise(base[..len].to_vec());
    }
    exercise(vec![0xFF; 1 << 20]);
}

// ------------------------------------------------------------ realtime groups

fn rt_sample() -> XfsImage {
    let mut img = XfsImage::format(Options::v5_rt());
    let root = img.root();
    let d = img.mkdir(root, "Videos");
    let mut ids = Vec::new();
    for i in 0..12u8 {
        let layout = if i % 5 == 0 { Layout::Fragmented(30) } else { Layout::Fragmented(1 + usize::from(i % 3)) };
        ids.push(img.add_rt_file(d, &format!("clip {i:02}.mov"), &vec![i; 20_000 + 9000 * usize::from(i)], layout));
    }
    for (k, id) in ids.iter().enumerate().step_by(3) {
        if k % 2 == 0 {
            img.delete(*id);
        } else {
            img.delete_keeping_extents(*id);
        }
    }
    img
}

fn exercise_rt(data: Vec<u8>, rt: Vec<u8>) -> Option<XfsVolume> {
    let d: SharedSource = Arc::new(MemSource::new(data));
    let r: SharedSource = Arc::new(MemSource::new(rt));
    let src = foundling_xfs::multi::join(d.clone(), r.clone());
    let _ = foundling_xfs::probe_detailed(&*src, 0);
    let _ = foundling_xfs::multi::identify(&*d);
    let _ = foundling_xfs::multi::identify(&*r);
    let v = XfsVolume::open_with_rt(d, r).ok()?;
    let len = v.source().len();
    let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    for e in l.entries.iter().take(300) {
        assert!(e.extents.iter().all(|x| x.offset + x.len <= len), "{:?}", e.extents);
        let mut buf = vec![0u8; 8192];
        foundling_core::read_at(&**v.source(), e, 0, &mut buf);
    }
    assert!(v.free_byte_ranges().iter().all(|r| r.start < r.end && r.end <= len));
    Some(v)
}

/// Set the realtime superblock's CRC right again after a change.
fn fix_rtsb_crc(rt: &mut [u8], bs: usize) {
    rt[4..8].fill(0);
    let c = foundling_testkit::xfs::crc32c(&rt[..bs]);
    rt[4..8].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn realtime_superblock_of_another_volume_is_not_used() {
    let img = rt_sample();
    let (data, rt) = img.into_devices();
    // As written, the device is used.
    let v = exercise_rt(data.clone(), rt.clone()).unwrap();
    assert!(matches!(v.realtime(), Realtime::Here { .. }));
    // (what, offset, byte, CRC set right again)
    for (what, at, byte, fix) in [
        ("magic", 0usize, b'f', true),
        ("CRC", 300, 1, false),
        ("padding", 9, 1, true),
        ("label", 12, b'X', true),
        ("UUID", 30, 0xAA, true),
        ("metadata UUID", 50, 0xAA, true),
    ] {
        let mut rt = rt.clone();
        rt[at] ^= byte;
        if fix {
            fix_rtsb_crc(&mut rt, 4096);
        }
        let v = exercise_rt(data.clone(), rt).unwrap();
        assert!(matches!(v.realtime(), Realtime::Unreadable { .. }), "{what}: {:?}", v.realtime());
        let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let e = l.entries.iter().find(|e| e.name == "clip 01.mov").unwrap();
        assert!(e.extents.is_empty() && e.unsupported().is_some(), "{what}");
    }
    // Some other device altogether.
    let v = exercise_rt(data, vec![0xA5; 4 << 20]).unwrap();
    assert!(matches!(v.realtime(), Realtime::Unreadable { .. }));
}

#[test]
fn random_damage_with_realtime_groups() {
    let img = rt_sample();
    let mut regions = img.metadata_ranges();
    for g in 0..4 {
        for o in img.rt_bitmap_offsets(g) {
            regions.push((o, 4096));
        }
    }
    // The superblock's realtime fields.
    regions.push((16, 16));
    regions.push((80, 4));
    regions.push((264, 40));
    let (base, rt) = img.into_devices();
    let mut rng = Rng(0x5DEE_CE66_D1CE_4E5B);
    for round in 0..120 {
        let mut b = base.clone();
        let mut r = rt.clone();
        if round % 4 == 0 {
            // The realtime superblock.
            for _ in 0..1 + rng.next() % 8 {
                let o = (rng.next() % 64) as usize;
                r[o] = rng.next() as u8;
            }
            if round % 8 == 0 {
                fix_rtsb_crc(&mut r, 4096);
            }
        } else {
            let (at, len) = regions[(rng.next() as usize) % regions.len()];
            for _ in 0..1 + rng.next() % 32 {
                let o = (at + rng.next() % len.max(1)) as usize;
                if o < b.len() {
                    b[o] = match rng.next() % 4 {
                        0 => 0,
                        1 => 0xFF,
                        _ => rng.next() as u8,
                    };
                }
            }
        }
        exercise_rt(b, r);
    }
}

#[test]
fn truncated_realtime_device() {
    let img = rt_sample();
    let (data, rt) = img.into_devices();
    for len in [0usize, 512, 4096, 64 << 10, rt.len() / 3, rt.len() - 4096] {
        let Some(v) = exercise_rt(data.clone(), rt[..len].to_vec()) else { continue };
        let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        // Nothing past the device's end is passed off as data.
        for e in l.entries.iter().filter(|e| e.origin == foundling_core::Origin::Live && e.size > 0) {
            if e.extents.iter().map(|x| x.len).sum::<u64>() < e.size {
                assert!(e.recoverability != foundling_core::Recoverability::Full, "{}: {:?}", e.name, e.evidence);
            }
        }
    }
}

/// Found by fuzzing: log fields of 16 or more (block, inode, inodes per
/// block) overflowed the shifts that check them.
#[test]
fn absurd_size_logs_in_the_superblock() {
    let base = XfsImage::format(Options::v5()).into_bytes();
    for (at, v) in [(120usize, 40u8), (120, 255), (122, 16), (122, 200), (123, 16), (123, 76)] {
        let mut b = base.clone();
        b[at] = v;
        assert!(foundling_xfs::sb::Superblock::parse(&b[..512]).is_err(), "{at}={v}");
        exercise(b);
    }
}
