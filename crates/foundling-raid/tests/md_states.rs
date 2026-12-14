//! md arrays caught in the middle of something: a member being rebuilt
//! (read up to its `recovery_offset`) and a reshape adding disks (each
//! part read from the layout it's in). Written by the testkit from the
//! superblock descriptions and the way the kernel moves stripes,
//! independently of the reader.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource, read_tolerant};
use foundling_raid::{Disk, Problem, Set, assemble};
use foundling_testkit::raid::{
    Extra, Grow, MdSpec, ReshapeSb, ReshapeTo, Sb, layout, member_with, members, pattern, reshape_members,
    reshaping_members,
};

const K: usize = 1024;

fn disks(images: Vec<Vec<u8>>) -> Vec<Disk> {
    images
        .into_iter()
        .enumerate()
        .map(|(i, d)| Disk { name: format!("disk{i}"), source: Arc::new(MemSource::new(d)) as SharedSource })
        .collect()
}

fn one(sets: &[Set]) -> &Set {
    assert_eq!(sets.len(), 1, "{sets:#?}");
    &sets[0]
}

fn read_all(src: &SharedSource) -> Vec<u8> {
    let mut buf = vec![0u8; src.len() as usize];
    let mut pos = 0;
    let step = 300 * K + 512;
    while pos < buf.len() {
        let n = step.min(buf.len() - pos);
        src.read_at(pos as u64, &mut buf[pos..pos + n]).unwrap();
        pos += n;
    }
    buf
}

/// Members of `spec` holding `data`, member `role` being rebuilt with its
/// first `done` bytes current and junk after them.
fn with_recovering(spec: &MdSpec, data: &[u8], role: usize, done: usize) -> Vec<Vec<u8>> {
    let areas = layout(spec, data);
    areas
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let mut a = a.clone();
            let mut extra = Extra::default();
            if i == role {
                let from = done.min(a.len());
                a[from..].fill(0x6b);
                extra.recovery = Some(done);
            }
            member_with(spec, i as u32, &a, a.len(), &extra)
        })
        .collect()
}

#[test]
fn a_member_being_rebuilt_is_used_up_to_where_it_got() {
    for sb in [Sb::V10, Sb::V11, Sb::V12] {
        for (level, n) in [(5, 4), (6, 5), (1, 2), (10, 4)] {
            let mut spec = MdSpec::new(level, n, 64 * K, sb);
            if level == 10 {
                spec.layout = 0x102;
            }
            let unit = match level {
                1 => 64 * K,
                5 => 64 * K * (n - 1),
                6 => 64 * K * (n - 2),
                _ => 64 * K * n / 2,
            };
            let data = pattern(unit * 8, level as u32);
            // Not on a chunk boundary.
            let done = 200 * K + 512;
            let mem = with_recovering(&spec, &data, 1, done);
            let sets = assemble(&disks(mem.clone()));
            let set = one(&sets);
            let what = format!("level {level} on {n}, {sb:?}");
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
            assert!(read_all(src) == data, "{what}: bytes differ");
            assert_eq!(set.raid[0].found, n);
            assert!(set.notes.iter().any(|x| x.contains("being rebuilt")), "{:?}", set.notes);
            // Another member missing too: below the rebuilt point all is
            // there; past it the array can't spare both (except RAID 6).
            let gone = if level == 10 || level == 1 { 0 } else { n - 1 };
            let mut left = mem.clone();
            left.remove(gone);
            let sets = assemble(&disks(left));
            let set = one(&sets);
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
            let mut buf = vec![0u8; data.len()];
            let t = read_tolerant(&**src, 0, &mut buf);
            if level == 6 {
                assert!(t.is_complete() && buf == data, "{what}");
                continue;
            }
            assert!(!t.is_complete(), "{what}: past the rebuilt point can't be read");
            assert!(set.notes.iter().any(|x| x.contains("can't be read")), "{what}: {:?}", set.notes);
            // What was read is right, and the start is all there.
            let mut at = 0u64;
            for r in &t.missing {
                assert!(buf[at as usize..r.start as usize] == data[at as usize..r.start as usize], "{what}");
                at = r.end;
            }
            assert!(t.missing.first().is_some_and(|r| r.start >= done as u64), "{what}: {:?}", t.missing);
            // Never zeros passed off as data.
            let last = t.missing.last().unwrap().start;
            assert!(src.read_at(last, &mut [0u8; 512]).is_err(), "{what}");
        }
    }
}

#[test]
fn a_member_rebuilt_from_nothing_is_missing() {
    let spec = MdSpec::new(5, 3, 64 * K, Sb::V12);
    let data = pattern(64 * K * 2 * 4, 3);
    let mut mem = with_recovering(&spec, &data, 0, 0);
    let sets = assemble(&disks(mem.clone()));
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    assert_eq!(one(&sets).raid[0].found, 2);
    mem.remove(1);
    let sets = assemble(&disks(mem));
    assert!(matches!(one(&sets).problem, Some(Problem::TooFew { .. })));
}

fn grow_data(old: &MdSpec, g: &Grow, rows: usize) -> Vec<u8> {
    let q = usize::from(old.level == 6);
    let so = old.chunk * (old.disks - 1 - q);
    let sn = g.new_chunk * (old.disks + g.delta - 1 - q);
    let lcm = (1..).map(|k| so * k).find(|x| x % sn == 0).unwrap();
    pattern(lcm * rows, old.disks as u32 * 13 + g.delta as u32)
}

#[test]
fn a_reshape_adding_disks_is_read_from_both_layouts() {
    let cases: Vec<(i32, usize, Sb, Grow)> = vec![
        // Growing with the data offset moved down (mdadm's usual way).
        (
            5,
            3,
            Sb::V12,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: -64 * 1024, backwards: false },
        ),
        (
            5,
            3,
            Sb::V12,
            Grow { delta: 2, new_chunk: 128 * K, new_layout: 2, position: 0, new_offset: -64 * 1024, backwards: false },
        ),
        (
            5,
            4,
            Sb::V12,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 0, position: 0, new_offset: -96 * 1024, backwards: false },
        ),
        (
            6,
            4,
            Sb::V12,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: -64 * 1024, backwards: false },
        ),
        // Backwards, with the data offset moved up.
        (
            5,
            3,
            Sb::V12,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: 1 << 20, backwards: true },
        ),
        // In place (an older mdadm with a backup file), 0.90 and 1.0.
        (
            5,
            3,
            Sb::V090,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: 0, backwards: false },
        ),
        (
            5,
            3,
            Sb::V10,
            Grow { delta: 1, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: 0, backwards: false },
        ),
    ];
    for (level, n, sb, g) in cases {
        let mut old = MdSpec::new(level, n, 64 * K, sb);
        old.layout = 2;
        let data = grow_data(&old, &g, 6);
        let unit = data.len() / 6;
        for k in [0usize, 1, 3, 5, 6] {
            let g = Grow { position: unit * k, ..g };
            let what = format!("level {level}, {n}+{} disks, {sb:?}, {g:?}", g.delta);
            let mem = reshaping_members(&old, &g, &data);
            let sets = assemble(&disks(mem.clone()));
            let set = one(&sets);
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
            assert_eq!(src.len(), data.len() as u64, "{what}");
            assert!(read_all(src) == data, "{what}: bytes differ");
            assert_eq!((set.raid[0].found, set.raid[0].of), (n + g.delta, n + g.delta));
            assert!(set.notes.iter().any(|x| x.contains("reshape")), "{:?}", set.notes);
            // Any one member missing (a new one too).
            if k == 3 {
                for gone in 0..n + g.delta {
                    let mut left = mem.clone();
                    left.remove(gone);
                    let sets = assemble(&disks(left));
                    let set = one(&sets);
                    let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
                    assert!(read_all(src) == data, "{what} without {gone}: bytes differ");
                }
            }
        }
    }
}

/// A plain array whose superblocks claim a reshape `r`.
fn claiming(spec: &MdSpec, r: ReshapeSb) -> Vec<Vec<u8>> {
    let data = pattern(spec.chunk * (spec.disks - 1) * spec.disks * 4, 5);
    let extra = Extra { recovery: None, reshape: Some(r) };
    layout(spec, &data).iter().enumerate().map(|(i, a)| member_with(spec, i as u32, a, a.len(), &extra)).collect()
}

#[test]
fn reshapes_not_read_are_refused_plainly() {
    let base = ReshapeSb {
        position: 0,
        new_level: 5,
        delta_disks: 0,
        new_layout: 2,
        new_chunk: 64 * K,
        new_offset: -64 * 1024,
        backwards: false,
    };
    let spec = MdSpec::new(5, 4, 64 * K, Sb::V12);
    // To another level.
    let sets = assemble(&disks(claiming(&spec, ReshapeSb { new_level: 6, ..base })));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("level")), "{sets:?}");
    // RAID 10 and RAID 0.
    let mut r10 = MdSpec::new(10, 4, 64 * K, Sb::V12);
    r10.layout = 0x102;
    let sets = assemble(&disks(claiming(&r10, ReshapeSb { new_level: 10, ..base })));
    assert!(matches!(one(&sets).problem, Some(Problem::Unsupported(_))));
    let r0 = MdSpec::new(0, 3, 64 * K, Sb::V12);
    let sets = assemble(&disks(claiming(&r0, ReshapeSb { new_level: 0, ..base })));
    assert!(matches!(one(&sets).problem, Some(Problem::Unsupported(_))));
    // A position past the end, more disks added than there are.
    let sets = assemble(&disks(claiming(&spec, ReshapeSb { position: 1 << 40, delta_disks: 1, ..base })));
    assert!(matches!(one(&sets).problem, Some(Problem::Damaged(_))), "{sets:?}");
    let sets = assemble(&disks(claiming(&spec, ReshapeSb { delta_disks: 9, ..base })));
    assert!(one(&sets).source.is_none());
    let sets = assemble(&disks(claiming(
        &spec,
        ReshapeSb { delta_disks: i32::MAX, new_offset: i64::from(i32::MIN) * 512, ..base },
    )));
    assert!(one(&sets).source.is_none());
}

/// `rows` × a length both layouts of `r` cut into whole stripes, the array
/// being as big as the smaller one.
fn reshape_data(old: &MdSpec, r: &ReshapeTo, rows: usize) -> Vec<u8> {
    let q = usize::from(old.level == 6);
    let (dd_old, dd_new) = (old.disks - 1 - q, r.new_disks - 1 - q);
    let (so, sn) = (old.chunk * dd_old, r.new_chunk * dd_new);
    // Per member: whole chunks of both sizes; the array: whole stripes of both.
    let per = old.chunk.max(r.new_chunk);
    let unit = (1..).map(|k| per * k * dd_old.min(dd_new)).find(|x| x % so == 0 && x % sn == 0).unwrap();
    pattern(unit * rows, old.disks as u32 * 17 + r.new_disks as u32)
}

/// Reads back at several points of the reshape, and with each member gone.
fn check_reshape(old: &MdSpec, r: ReshapeTo, rows: usize) {
    let data = reshape_data(old, &r, rows);
    let q = usize::from(old.level == 6);
    let (so, sn) = (old.chunk * (old.disks - 1 - q), r.new_chunk * (r.new_disks - 1 - q));
    let step = (1..).map(|k| so * k).find(|x| x % sn == 0).unwrap();
    let places = old.disks.max(r.new_disks);
    let mut points: Vec<usize> = (0..=data.len() / step).map(|k| k * step).collect();
    points.dedup();
    for (pi, &position) in points.iter().enumerate() {
        let r = ReshapeTo { position, ..r };
        let what = format!("level {} {}→{} disks, {:?}, {r:?}", old.level, old.disks, r.new_disks, old.sb);
        let mem = reshape_members(old, &r, &data);
        let sets = assemble(&disks(mem.clone()));
        let set = one(&sets);
        let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
        assert_eq!(src.len(), data.len() as u64, "{what}");
        assert!(read_all(src) == data, "{what}: bytes differ");
        assert_eq!((set.raid[0].found, set.raid[0].of), (places, places), "{what}");
        assert!(set.notes.iter().any(|x| x.contains("reshape")), "{:?}", set.notes);
        if pi == points.len() / 2 {
            for gone in 0..places {
                let mut left = mem.clone();
                left.remove(gone);
                let sets = assemble(&disks(left));
                let set = one(&sets);
                let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
                assert!(read_all(src) == data, "{what} without {gone}: bytes differ");
            }
        }
    }
}

#[test]
fn a_reshape_to_fewer_disks_is_read_from_both_layouts() {
    // Shrinking runs backwards: md_p.h's backwards bit is for reshapes
    // that keep the count "but go backwards anyway"; 0.90 has no bit.
    let cases: Vec<(i32, usize, Sb, ReshapeTo)> = vec![
        // The data offset moved up (room for the new layout below the old one).
        (
            5,
            5,
            Sb::V12,
            ReshapeTo {
                new_disks: 4,
                new_chunk: 64 * K,
                new_layout: 2,
                position: 0,
                new_offset: 256 * K as i64,
                backwards: true,
            },
        ),
        (
            6,
            6,
            Sb::V12,
            ReshapeTo {
                new_disks: 5,
                new_chunk: 64 * K,
                new_layout: 2,
                position: 0,
                new_offset: 256 * K as i64,
                backwards: true,
            },
        ),
        // In place, without the backwards bit.
        (
            5,
            4,
            Sb::V090,
            ReshapeTo { new_disks: 3, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: 0, backwards: false },
        ),
        (
            5,
            4,
            Sb::V10,
            ReshapeTo { new_disks: 3, new_chunk: 64 * K, new_layout: 2, position: 0, new_offset: 0, backwards: false },
        ),
    ];
    for (level, n, sb, r) in cases {
        let mut old = MdSpec::new(level, n, 64 * K, sb);
        old.layout = 2;
        check_reshape(&old, r, 3);
    }
}

#[test]
fn a_reshape_keeping_the_disks_changes_chunk_size_or_layout() {
    let cases: Vec<(i32, usize, u32, ReshapeTo)> = vec![
        // A bigger chunk, data offset moved down.
        (
            5,
            4,
            2,
            ReshapeTo {
                new_disks: 4,
                new_chunk: 128 * K,
                new_layout: 2,
                position: 0,
                new_offset: -64 * 1024,
                backwards: false,
            },
        ),
        // Another layout, backwards with the data offset moved up.
        (
            5,
            3,
            2,
            ReshapeTo {
                new_disks: 3,
                new_chunk: 64 * K,
                new_layout: 0,
                position: 0,
                new_offset: 1 << 20,
                backwards: true,
            },
        ),
        // RAID 6 to a smaller chunk.
        (
            6,
            5,
            2,
            ReshapeTo {
                new_disks: 5,
                new_chunk: 32 * K,
                new_layout: 3,
                position: 0,
                new_offset: -64 * 1024,
                backwards: false,
            },
        ),
        // The second half of RAID 5 → RAID 6: from the layout md took the
        // RAID 5 over in (left-symmetric with Q on the last disk) to RAID
        // 6's own.
        (
            6,
            5,
            18,
            ReshapeTo {
                new_disks: 5,
                new_chunk: 64 * K,
                new_layout: 2,
                position: 0,
                new_offset: -64 * 1024,
                backwards: false,
            },
        ),
        // RAID 6 → RAID 5's first half: to that layout, adding a disk too.
        (
            6,
            4,
            2,
            ReshapeTo {
                new_disks: 5,
                new_chunk: 64 * K,
                new_layout: 18,
                position: 0,
                new_offset: -64 * 1024,
                backwards: false,
            },
        ),
    ];
    for (level, n, layout, r) in cases {
        let mut old = MdSpec::new(level, n, 64 * K, Sb::V12);
        old.layout = layout;
        check_reshape(&old, r, 3);
    }
}

/// md's RAID 6 layouts 16–20: a RAID 5 taken over as RAID 6, Q on one
/// more disk (the kernel's `ALGORITHM_*_6`).
#[test]
fn raid6_with_q_on_the_last_disk_reads_with_any_two_missing() {
    for layout in 16..=20u32 {
        for n in [4usize, 5] {
            let mut spec = MdSpec::new(6, n, 64 * K, Sb::V12);
            spec.layout = layout;
            let data = pattern(64 * K * (n - 2) * (n + 1) * 2, layout + n as u32);
            let what = format!("RAID 6 layout {layout} on {n}");
            let mem = members(&spec, &data);
            let set_of = |m: Vec<Vec<u8>>| assemble(&disks(m));
            let sets = set_of(mem.clone());
            let src = one(&sets).source.clone().unwrap_or_else(|| panic!("{what}: {:?}", one(&sets).problem));
            assert!(read_all(&src) == data, "{what}: bytes differ");
            for a in 0..n {
                for b in a + 1..n {
                    let left: Vec<Vec<u8>> =
                        mem.iter().enumerate().filter(|(i, _)| *i != a && *i != b).map(|(_, d)| d.clone()).collect();
                    let sets = set_of(left);
                    let src = one(&sets).source.clone().unwrap_or_else(|| panic!("{what} without {a}, {b}"));
                    assert!(read_all(&src) == data, "{what} without {a}, {b}: bytes differ");
                }
            }
        }
    }
}

/// The first half of RAID 5 → RAID 6: md takes the RAID 5 over as RAID 6
/// with Q on a new last disk, which it then fills (recovery). Up to where
/// it got, Q is used; past it the array has the RAID 5's redundancy.
#[test]
fn a_raid5_turned_raid6_with_its_q_disk_being_filled() {
    let mut spec = MdSpec::new(6, 4, 64 * K, Sb::V12);
    spec.layout = 18;
    let data = pattern(64 * K * 2 * 8, 61);
    let done = 192 * K;
    let mem = with_recovering(&spec, &data, 3, done);
    let sets = assemble(&disks(mem.clone()));
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // Two data disks gone: rebuilt with Q below where Q is filled, not past it.
    let left = vec![mem[2].clone(), mem[3].clone()];
    let sets = assemble(&disks(left));
    let src = one(&sets).source.clone().unwrap();
    let mut buf = vec![0u8; data.len()];
    let t = read_tolerant(&*src, 0, &mut buf);
    assert!(!t.is_complete());
    let first = t.missing.first().unwrap().start;
    assert!(first >= (done * 2) as u64, "{:?}", t.missing);
    assert!(buf[..first as usize] == data[..first as usize]);
}

#[test]
fn a_reshape_that_also_changes_the_level_is_refused() {
    let spec = MdSpec::new(5, 4, 64 * K, Sb::V12);
    let r = ReshapeSb {
        position: 0,
        new_level: 6,
        delta_disks: 0,
        new_layout: 2,
        new_chunk: 64 * K,
        new_offset: -64 * 1024,
        backwards: false,
    };
    let sets = assemble(&disks(claiming(&spec, r)));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("level")), "{sets:?}");
}

#[test]
fn a_hot_replacement_without_failfast_assembles_without_conflict() {
    let spec = MdSpec::new(5, 4, 64 * K, Sb::V12);
    let data = pattern(64 * K * 3 * 4, 77);
    let mut mem = members(&spec, &data);
    // Clone disk 0 as a 5th device acting as its hot replacement:
    // MD_FEATURE_REPLACEMENT (16), dev_number = 4, dev_roles[4] = 0, devflags = 0.
    let mut repl = mem[0].clone();
    let sb = &mut repl[4096..4096 + 512];
    let feature = u32::from_le_bytes(sb[8..12].try_into().unwrap()) | 16;
    sb[8..12].copy_from_slice(&feature.to_le_bytes());
    sb[0xA0..0xA4].copy_from_slice(&4u32.to_le_bytes());
    sb[0xB8] = 0;
    sb[0xDC..0xE0].copy_from_slice(&5u32.to_le_bytes());
    sb[256 + 4 * 2..258 + 4 * 2].copy_from_slice(&0u16.to_le_bytes());
    let csum = foundling_raid::md::v1_checksum(&sb[..256 + 5 * 2]);
    sb[0xD8..0xDC].copy_from_slice(&csum.to_le_bytes());
    mem.push(repl);

    let sets = assemble(&disks(mem));
    let set = one(&sets);
    assert!(set.problem.is_none(), "{:?}", set.problem);
    let src = set.source.as_ref().expect("assembled");
    assert!(read_all(src) == data);
}
