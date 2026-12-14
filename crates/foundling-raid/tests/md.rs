//! md arrays written by the testkit (every superblock version and level;
//! RAID 5 and 6 in layouts 0–3, RAID 10 near, far and offset) read back
//! byte for byte, whole and with disks missing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource, read_tolerant};
use foundling_raid::{Disk, Level, Problem, Set, assemble};
use foundling_testkit::raid::{MdSpec, Sb, mbr_disk, members, pattern};

const K: usize = 1024;

fn disks(images: Vec<Vec<u8>>) -> Vec<Disk> {
    images
        .into_iter()
        .enumerate()
        .map(|(i, d)| Disk { name: format!("disk{i}"), source: Arc::new(MemSource::new(d)) as SharedSource })
        .collect()
}

fn read_all(src: &SharedSource) -> Vec<u8> {
    let mut buf = vec![0u8; src.len() as usize];
    // Odd-sized reads, so pieces cross chunk boundaries.
    let mut pos = 0;
    let step = 300 * K + 512;
    while pos < buf.len() {
        let n = step.min(buf.len() - pos);
        src.read_at(pos as u64, &mut buf[pos..pos + n]).unwrap();
        pos += n;
    }
    buf
}

fn one(sets: &[Set]) -> &Set {
    assert_eq!(sets.len(), 1, "{sets:#?}");
    &sets[0]
}

/// How many chunks the data must be a multiple of.
fn units(spec: &MdSpec) -> usize {
    let n = spec.disks;
    match spec.level {
        1 => 1,
        4 | 5 => n - 1,
        6 => n - 2,
        _ => n,
    }
}

fn configs() -> Vec<(i32, u32, usize)> {
    let mut v = vec![(-1, 0, 3), (0, 0, 3), (1, 0, 2), (1, 0, 3), (4, 0, 4)];
    for layout in 0..4 {
        v.push((5, layout, 4));
        v.push((6, layout, 5));
    }
    v.push((5, 2, 3));
    v.push((6, 2, 4));
    v.extend([(10, 0x102, 4), (10, 0x102, 3), (10, 0x201, 4), (10, 0x1_0201, 3), (10, 0x103, 3)]);
    v
}

fn spec(level: i32, layout: u32, n: usize, chunk: usize, sb: Sb) -> MdSpec {
    let mut s = MdSpec::new(level, n, chunk, sb);
    s.layout = layout;
    s
}

/// Members that may be missing together, by level.
fn droppable(level: i32, layout: u32, n: usize) -> Vec<Vec<usize>> {
    match level {
        1 => (0..n).map(|i| (0..n).filter(|&j| j != i).collect()).collect(),
        4 | 5 => (0..n).map(|i| vec![i]).collect(),
        6 => {
            let mut v = Vec::new();
            for a in 0..n {
                v.push(vec![a]);
                for b in a + 1..n {
                    v.push(vec![a, b]);
                }
            }
            v
        }
        10 if layout & 0xff == 2 || layout >> 8 & 0xff == 2 => vec![vec![0], vec![n - 1]],
        10 => vec![vec![0], vec![1, 2]],
        _ => Vec::new(),
    }
}

#[test]
fn every_version_level_and_layout_reads_back() {
    for sb in [Sb::V090, Sb::V10, Sb::V11, Sb::V12] {
        for chunk in [64 * K, 512 * K] {
            for (level, layout, n) in configs() {
                let s = spec(level, layout, n, chunk, sb);
                let data = pattern(chunk * units(&s) * 2, level as u32 ^ layout);
                let mem = members(&s, &data);
                let sets = assemble(&disks(mem.clone()));
                let set = one(&sets);
                let what = format!("{} level {level} layout {layout:#x} on {n} disks, chunk {chunk}", sb_name(sb));
                let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
                assert_eq!(src.len(), data.len() as u64, "{what}");
                assert!(read_all(src) == data, "{what}: bytes differ");
                let r = &set.raid[0];
                assert_eq!((r.found, r.of, r.stale), (n, n, 0), "{what}");
                assert_eq!(r.level, Level::from_md(level).unwrap());
                // Degraded: the same bytes from what's left.
                if chunk == 64 * K {
                    for gone in droppable(level, layout, n) {
                        let left: Vec<Vec<u8>> = mem
                            .iter()
                            .enumerate()
                            .map(|(i, m)| if gone.contains(&i) { vec![0u8; 4096] } else { m.clone() })
                            .collect();
                        let sets = assemble(&disks(left));
                        let set = one(&sets);
                        let src =
                            set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone:?}: {:?}", set.problem));
                        assert!(read_all(src) == data, "{what} without {gone:?}: bytes differ");
                        assert_eq!(set.raid[0].found, n - gone.len());
                    }
                }
            }
        }
    }
}

fn sb_name(sb: Sb) -> &'static str {
    match sb {
        Sb::V090 => "0.90",
        Sb::V10 => "1.0",
        Sb::V11 => "1.1",
        Sb::V12 => "1.2",
    }
}

#[test]
fn too_many_missing_is_said_not_guessed() {
    let s = spec(5, 2, 4, 64 * K, Sb::V12);
    let data = pattern(64 * K * 3 * 2, 1);
    let mut mem = members(&s, &data);
    mem.truncate(2);
    let sets = assemble(&disks(mem));
    let set = one(&sets);
    assert!(set.source.is_none());
    assert_eq!(set.problem, Some(Problem::TooFew { found: 2, needed: 3 }));
    assert_eq!(set.disk_counts(), (2, 4, 0));
    let s = spec(0, 0, 3, 64 * K, Sb::V12);
    let mut mem = members(&s, &pattern(64 * K * 3, 2));
    mem.pop();
    assert!(matches!(one(&assemble(&disks(mem))).problem, Some(Problem::TooFew { .. })));
}

#[test]
fn an_out_of_date_member_is_left_out() {
    let s = spec(5, 2, 4, 64 * K, Sb::V12);
    let data = pattern(64 * K * 3 * 4, 3);
    let mut mem = members(&s, &data);
    // Disk 2 dropped out earlier: older events, and its data is stale too.
    let mut old = s.clone();
    old.events -= 5;
    let stale_data = pattern(data.len(), 99);
    mem[2] = members(&old, &stale_data).swap_remove(2);
    let sets = assemble(&disks(mem));
    let set = one(&sets);
    let r = &set.raid[0];
    assert_eq!((r.found, r.of, r.stale), (3, 4, 1));
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    assert_eq!(set.disks, [0, 1, 2, 3]);
    assert!(set.notes.iter().any(|n| n.contains("out of date")));
}

#[test]
fn conflicting_members_are_refused() {
    // Two disks claim the same place.
    let s = spec(5, 2, 3, 64 * K, Sb::V12);
    let data = pattern(64 * K * 2 * 2, 4);
    let mut mem = members(&s, &data);
    mem[1] = mem[0].clone();
    let set = one(&assemble(&disks(mem))).clone();
    assert!(matches!(set.problem, Some(Problem::Conflict(_))), "{:?}", set.problem);
    assert!(set.source.is_none());
    // Same UUID, different chunk sizes.
    let mut mem = members(&s, &data);
    let other = spec(5, 2, 3, 128 * K, Sb::V12);
    mem[2] = members(&other, &pattern(128 * K * 2 * 2, 4)).swap_remove(2);
    assert!(matches!(one(&assemble(&disks(mem))).problem, Some(Problem::Conflict(_))));
    // Members of two different arrays: two sets, neither readable.
    let mut a = members(&s, &data);
    let mut t = s.clone();
    t.uuid[0] ^= 1;
    let b = members(&t, &data);
    a.truncate(1);
    a.extend(b.into_iter().take(1));
    let sets = assemble(&disks(a));
    assert_eq!(sets.len(), 2);
    assert!(sets.iter().all(|s| matches!(s.problem, Some(Problem::TooFew { .. }))));
}

#[test]
fn members_in_partitions_and_0_90_at_the_partition_end() {
    for sb in [Sb::V090, Sb::V10, Sb::V12] {
        let s = spec(1, 0, 2, 0, sb);
        let data = pattern(3 << 20, 5);
        let mem: Vec<Vec<u8>> = members(&s, &data).iter().map(|m| mbr_disk(m, 0xfd)).collect();
        let sets = assemble(&disks(mem));
        let set = one(&sets);
        assert!(read_all(set.source.as_ref().unwrap()) == data, "{}", sb_name(sb));
        assert_eq!(set.key, "md-3a914e41532d746573742d6172726179");
    }
}

#[test]
fn bad_sectors_on_a_member_are_rebuilt_from_parity() {
    use foundling_block::sim::FaultySource;
    let s = spec(6, 2, 5, 64 * K, Sb::V12);
    let data = pattern(64 * K * 3 * 4, 6);
    let mem = members(&s, &data);
    let ds: Vec<Disk> = mem
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let src: SharedSource = if i == 1 {
                Arc::new(FaultySource::new(MemSource::new(m), vec![(200 * K) as u64..(300 * K) as u64]))
            } else {
                Arc::new(MemSource::new(m))
            };
            Disk { name: format!("d{i}"), source: src }
        })
        .collect();
    let sets = assemble(&ds);
    let src = one(&sets).source.clone().unwrap();
    let mut buf = vec![0u8; data.len()];
    let t = read_tolerant(&*src, 0, &mut buf);
    assert!(t.is_complete());
    assert!(buf == data);
}

#[test]
fn damaged_superblocks_never_panic() {
    let s = spec(5, 2, 3, 64 * K, Sb::V12);
    let data = pattern(64 * K * 2 * 2, 7);
    let mem = members(&s, &data);
    for (o, v) in
        [(4096 + 92, 0xffu8), (4096 + 88, 0), (4096 + 80, 0xff), (4096 + 128, 0xff), (4096 + 220, 0xff), (4096 + 72, 9)]
    {
        let mut m = mem.clone();
        for d in &mut m {
            for k in 0..4 {
                d[o + k] = v;
            }
        }
        let sets = assemble(&disks(m));
        for set in &sets {
            if let Some(src) = &set.source {
                let mut b = vec![0u8; 4096.min(src.len() as usize)];
                let _ = src.read_at(0, &mut b);
                let _ = src.read_at(src.len().saturating_sub(100), &mut [0u8; 100]);
            }
        }
    }
    // Truncated members.
    let m: Vec<Vec<u8>> = mem.iter().map(|d| d[..d.len() / 2].to_vec()).collect();
    for set in assemble(&disks(m)) {
        if let Some(src) = &set.source {
            let mut b = vec![0u8; src.len() as usize];
            let _ = read_tolerant(&**src, 0, &mut b);
        }
    }
}
