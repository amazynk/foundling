//! Firmware RAID (Intel IMSM and SNIA DDF) written by the testkit, read
//! back byte for byte: every level, with disks missing, with stale and
//! damaged metadata.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource, read_tolerant};
use foundling_raid::{Disk, Firmware, Level, Problem, Set, Version, assemble, assemble_with_serials};
use foundling_testkit::fwraid::{
    DdfSpec, DdfVd, ImsmSpec, ImsmVolume, ddf_disks, ddf_layout, ddf_seal, ddf_spanned_split, imsm_disks, imsm_mpb,
    place_mpb,
};
use foundling_testkit::raid::pattern;

const K: usize = 1024;
const MIB: usize = 1 << 20;

fn disks(images: Vec<Vec<u8>>) -> Vec<Disk> {
    images
        .into_iter()
        .enumerate()
        .map(|(i, d)| Disk { name: format!("disk{i}"), source: Arc::new(MemSource::new(d)) as SharedSource })
        .collect()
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

fn serials(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("WD-WCC4E{i:07}")).collect()
}

fn imsm(level: u8, n: usize, strip: usize, data: Vec<u8>) -> ImsmSpec {
    let disk_bytes = data.len() + 3 * MIB;
    ImsmSpec {
        family: 0x1234_abcd,
        generation: 42,
        serials: serials(n),
        disk_bytes,
        volumes: vec![ImsmVolume::new("Volume0", level, (0..n).collect(), strip, data)],
        failed: Vec::new(),
    }
}

fn data_disks(level: u8, n: usize) -> usize {
    match level {
        0 => n,
        1 => 1,
        10 => n / 2,
        _ => n - 1,
    }
}

/// Assemble the disks named by `keep` (with their serials).
fn imsm_sets(spec: &ImsmSpec, images: &[Vec<u8>], keep: &[usize]) -> Vec<Set> {
    let ds = disks(keep.iter().map(|&i| images[i].clone()).collect());
    let ser: Vec<Option<String>> = keep.iter().map(|&i| Some(format!("  {}  ", spec.serials[i]))).collect();
    assemble_with_serials(&ds, &ser)
}

fn one(sets: &[Set]) -> &Set {
    assert_eq!(sets.len(), 1, "{sets:#?}");
    &sets[0]
}

#[test]
fn imsm_every_level_reads_back_and_survives_a_missing_disk() {
    for (level, n) in [(0u8, 2usize), (0, 3), (1, 2), (5, 3), (5, 4), (10, 4)] {
        for strip in [64 * K, 128 * K] {
            let data = pattern(strip * data_disks(level, n) * 6, u32::from(level) * 7 + n as u32);
            let spec = imsm(level, n, strip, data.clone());
            let images = imsm_disks(&spec);
            let all: Vec<usize> = (0..n).collect();
            let what = format!("IMSM RAID {level} on {n} disks, strip {strip}");
            let sets = imsm_sets(&spec, &images, &all);
            let set = one(&sets);
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
            assert_eq!(set.firmware, Some(Firmware::Imsm));
            assert_eq!(set.key, "imsm-1234abcd-0");
            assert_eq!(src.len(), data.len() as u64, "{what}");
            assert!(read_all(src) == data, "{what}: bytes differ");
            let r = &set.raid[0];
            assert_eq!((r.found, r.of, r.stale, r.version), (n, n, 0, Version::Imsm), "{what}");
            assert_eq!(r.name, "Volume0");
            let expect = match level {
                0 => Level::Raid0,
                1 => Level::Raid1,
                5 => Level::Raid5,
                _ => Level::Raid10,
            };
            assert_eq!(r.level, expect);
            // Each disk missing in turn.
            for gone in 0..n {
                let keep: Vec<usize> = all.iter().copied().filter(|&i| i != gone).collect();
                let sets = imsm_sets(&spec, &images, &keep);
                let set = one(&sets);
                if level == 0 {
                    assert!(matches!(set.problem, Some(Problem::TooFew { .. })), "{what}: {:?}", set.problem);
                    assert!(set.source.is_none());
                    continue;
                }
                let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
                assert!(read_all(src) == data, "{what} without {gone}: bytes differ");
                assert_eq!(set.raid[0].found, n - 1);
            }
        }
    }
}

#[test]
fn imsm_raid10_written_as_level_10_reads_too() {
    let data = pattern(64 * K * 2 * 4, 3);
    let mut spec = imsm(10, 4, 64 * K, data.clone());
    spec.volumes[0].level_10_field = true;
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2, 3]);
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // Both copies of one chunk gone: refused, not guessed.
    let sets = imsm_sets(&spec, &images, &[2, 3]);
    assert!(matches!(one(&sets).problem, Some(Problem::TooFew { .. })), "{:?}", one(&sets).problem);
}

#[test]
fn imsm_two_volumes_on_the_same_disks() {
    // A mirror at the start and a stripe after it ("Matrix RAID"); four
    // disks and two maps make the MPB longer than one sector.
    let a = pattern(MIB, 1);
    let b = pattern(4 * 64 * K * 4, 2);
    let mut v0 = ImsmVolume::new("System", 10, vec![0, 1, 2, 3], 64 * K, pattern(2 * MIB, 1));
    v0.start = 0;
    let mut v1 = ImsmVolume::new("Data", 0, vec![0, 1, 2, 3], 64 * K, b.clone());
    v1.start = 2 * MIB;
    let spec = ImsmSpec {
        family: 7,
        generation: 3,
        serials: serials(4),
        disk_bytes: 6 * MIB,
        volumes: vec![v0, v1],
        failed: Vec::new(),
    };
    assert!(imsm_mpb(&spec).len() > 512);
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2, 3]);
    assert_eq!(sets.len(), 2, "{sets:#?}");
    let first = sets.iter().find(|s| s.key == "imsm-00000007-0").unwrap();
    let second = sets.iter().find(|s| s.key == "imsm-00000007-1").unwrap();
    assert!(read_all(first.source.as_ref().unwrap()) == pattern(2 * MIB, 1));
    assert!(read_all(second.source.as_ref().unwrap()) == b);
    assert_eq!(first.raid[0].name, "System");
    assert!(first.answers_to("imsm-00000007"));
    let _ = a;
}

#[test]
fn imsm_disks_are_told_apart_by_serial_or_not_at_all() {
    let data = pattern(64 * K * 3 * 4, 4);
    let spec = imsm(5, 4, 64 * K, data.clone());
    let images = imsm_disks(&spec);
    // In a shuffled order, with serials: placed right.
    let order = [2usize, 0, 3, 1];
    let sets = imsm_sets(&spec, &images, &order);
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // No serials at all: same-size disks can't be told apart.
    let ds = disks(order.iter().map(|&i| images[i].clone()).collect());
    let sets = assemble(&ds);
    let set = one(&sets);
    assert!(matches!(&set.problem, Some(Problem::Unsupported(s)) if s.contains("serial")), "{:?}", set.problem);
    assert_eq!(set.firmware, Some(Firmware::Imsm));
    // All serials but one: the last disk is the one left over.
    let ser: Vec<Option<String>> = order.iter().map(|&i| (i != 3).then(|| spec.serials[i].clone())).collect();
    let sets = assemble_with_serials(&ds, &ser);
    let set = one(&sets);
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    assert!(set.notes.iter().any(|n| n.contains("left over") || n.contains("by its size")), "{:?}", set.notes);
    // A mirror needs no serials.
    let m = pattern(MIB, 5);
    let spec = imsm(1, 2, 64 * K, m.clone());
    let sets = assemble(&disks(imsm_disks(&spec)));
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == m);
    // Serials longer than 16 characters: the table keeps the last 16.
    let mut spec = imsm(0, 2, 64 * K, pattern(64 * K * 2 * 4, 6));
    spec.serials = vec!["Z1Z2Z3-ABCDEFGHIJKLMNOP".into(), "Z1Z2Z3-QRSTUVWXYZ012345".into()];
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[1, 0]);
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == spec.volumes[0].data);
}

#[test]
fn imsm_a_disk_with_older_metadata_is_left_out() {
    let data = pattern(64 * K * 2 * 4, 7);
    let spec = imsm(5, 3, 64 * K, data.clone());
    let mut images = imsm_disks(&spec);
    let mut old = spec.clone();
    old.generation -= 1;
    old.volumes[0].data = pattern(data.len(), 99);
    images[1] = imsm_disks(&old).swap_remove(1);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2]);
    let set = one(&sets);
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    let r = &set.raid[0];
    assert_eq!((r.found, r.of, r.stale), (2, 3, 1));
    assert_eq!(set.disks, [0, 1, 2]);
}

#[test]
fn imsm_migrations_rebuilds_and_failed_disks() {
    let data = pattern(64 * K * 3 * 4, 8);
    // A real migration (the old map differs): refused.
    let mut spec = imsm(5, 4, 64 * K, data.clone());
    spec.volumes[0].migration = (1, 3);
    spec.volumes[0].second_map_differs = true;
    let sets = imsm_sets(&spec, &imsm_disks(&spec), &[0, 1, 2, 3]);
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("migration")));
    // A rebuild onto disk 2: its contents aren't trusted.
    let mut spec = imsm(5, 4, 64 * K, data.clone());
    spec.volumes[0].migration = (1, 1);
    spec.volumes[0].rebuilding = vec![2];
    let mut images = imsm_disks(&spec);
    images[2][..MIB].fill(0x5a);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2, 3]);
    let set = one(&sets);
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    assert_eq!(set.raid[0].found, 3);
    // A disk marked failed in the table: the same.
    let mut spec = imsm(5, 4, 64 * K, data.clone());
    spec.failed = vec![0];
    let mut images = imsm_disks(&spec);
    images[0][..MIB].fill(0xa5);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2, 3]);
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // Still initialising with a disk missing: parity can't be trusted.
    let mut spec = imsm(5, 4, 64 * K, data.clone());
    spec.volumes[0].migration = (1, 0);
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[0, 1, 2, 3]);
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    let sets = imsm_sets(&spec, &images, &[0, 1, 3]);
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("initialised")));
}

#[test]
fn imsm_too_few_disks_is_said() {
    let spec = imsm(5, 4, 64 * K, pattern(64 * K * 3 * 4, 9));
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[0, 3]);
    let set = one(&sets);
    assert_eq!(set.problem, Some(Problem::TooFew { found: 2, needed: 3 }));
    assert_eq!(set.disk_counts(), (2, 4, 0));
}

#[test]
fn deleted_file_on_fat32_on_imsm_raid5_with_a_disk_missing_is_found() {
    use foundling_testkit::fat::{FatImage, FatKind, Layout};
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 4096, "RAIDVOL");
    let body = pattern(300_000, 11);
    let f = img.add_file(img.root(), "Wedding.jpg", &body, Layout::Contiguous);
    img.delete(f);
    let mut fat = img.into_mbr_disk(1 << 20);
    fat.resize(fat.len().next_multiple_of(3 * 128 * K), 0);
    let spec = imsm(5, 4, 128 * K, fat);
    let images = imsm_disks(&spec);
    let sets = imsm_sets(&spec, &images, &[0, 2, 3]);
    let set = one(&sets);
    let src = set.source.clone().unwrap();
    let d = foundling_engine::discover(&src, foundling_engine::DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!(d.volumes[0].label.as_deref(), Some("RAIDVOL"));
    let v = foundling_engine::open(&src, &d.volumes[0]).unwrap();
    let l = foundling_engine::scan(&v, foundling_engine::ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| e.name == "Wedding.jpg").expect("the deleted file");
    assert_eq!(e.origin, foundling_core::Origin::Deleted);
    let mut got = Vec::new();
    for x in &e.extents {
        let mut b = vec![0u8; x.len as usize];
        v.source().read_at(x.offset, &mut b).unwrap();
        got.extend(b);
    }
    got.truncate(body.len());
    assert!(got == body);
}

#[test]
fn a_firmware_member_is_not_also_a_disk_of_its_own() {
    // A mirror holding a partitioned disk: the member disks show the same
    // partition table, but only the volume is offered.
    let inner = foundling_testkit::raid::mbr_disk(&pattern(2 * MIB, 12), 0x83);
    let mut v = inner.clone();
    v.resize(v.len().next_multiple_of(64 * K), 0);
    let spec = imsm(1, 2, 64 * K, v.clone());
    let sets = assemble(&disks(imsm_disks(&spec)));
    let set = one(&sets);
    assert_eq!(set.firmware, Some(Firmware::Imsm));
    assert!(read_all(set.source.as_ref().unwrap()) == v);
}

#[test]
fn imsm_hostile_metadata_never_panics() {
    let spec = imsm(5, 3, 64 * K, pattern(64 * K * 2 * 2, 13));
    let good = imsm_mpb(&spec);
    let images = imsm_disks(&spec);
    let mut x = 0x1234_5678u32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for round in 0..300 {
        let mut mpb = good.clone();
        for _ in 0..1 + round % 6 {
            let at = 0x28 + rnd() as usize % (mpb.len() - 0x28);
            mpb[at] = rnd() as u8;
        }
        if round % 3 == 0 {
            // Absurd counts and sizes.
            mpb[0x38] = rnd() as u8;
            mpb[0x39] = rnd() as u8;
        }
        // Forge the checksum so the damage gets parsed.
        let mut sum = 0u32;
        for (i, w) in mpb.as_chunks::<4>().0.iter().enumerate() {
            if i != 8 {
                sum = sum.wrapping_add(u32::from_le_bytes(*w));
            }
        }
        mpb[0x20..0x24].copy_from_slice(&sum.to_le_bytes());
        let mut imgs = images.clone();
        for d in &mut imgs {
            place_mpb(d, &mpb);
        }
        let ser: Vec<Option<String>> = spec.serials.iter().cloned().map(Some).collect();
        for s in assemble_with_serials(&disks(imgs), &ser) {
            if let Some(src) = &s.source {
                let mut b = vec![0u8; src.len().min(256 * K as u64) as usize];
                let _ = read_tolerant(&**src, 0, &mut b);
                assert!(src.read_at(src.len(), &mut [0u8; 1]).is_err());
            }
        }
    }
    // A wrong checksum: not taken.
    let mut imgs = images.clone();
    for d in &mut imgs {
        let at = d.len() - 1024 + 0x20;
        d[at] ^= 1;
    }
    assert!(assemble(&disks(imgs)).is_empty());
    // Truncated disks; an MPB that claims to be huge.
    let short: Vec<Vec<u8>> = images.iter().map(|d| d[..d.len() / 2].to_vec()).collect();
    let _ = assemble(&disks(short));
    let mut imgs = images;
    for d in &mut imgs {
        let at = d.len() - 1024 + 0x24;
        d[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    }
    assert!(assemble(&disks(imgs)).is_empty());
}

// ---------------------------------------------------------------------------
// DDF

fn guid(n: u8) -> [u8; 24] {
    let mut g = [b' '; 24];
    g[..8].copy_from_slice(b"FOUNDLNG");
    g[8] = b'0' + n;
    g
}

fn ddf_one(prl: u8, rlq: u8, n: usize, shift: u8, data: Vec<u8>) -> DdfSpec {
    let mut vd = DdfVd::new(guid(1), prl, rlq, (0..n).collect(), shift, data.clone());
    vd.start = 2048;
    DdfSpec::new(n, data.len() + 3 * MIB, vec![vd])
}

fn ddf_droppable(prl: u8, n: usize) -> Vec<usize> {
    match prl {
        0x01 | 0x04 | 0x05 | 0x11 => (0..n).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn ddf_every_level_and_qualifier_reads_back() {
    let configs: [(u8, u8, usize); 13] = [
        (0x00, 0, 3),
        (0x01, 0, 2),
        (0x01, 1, 3),
        (0x04, 0, 3),
        (0x04, 1, 4),
        (0x05, 0, 4),
        (0x05, 2, 4),
        (0x05, 3, 4),
        (0x05, 3, 3),
        (0x11, 0, 3),
        (0x11, 0, 4),
        (0x11, 1, 3),
        (0x1F, 0, 2),
    ];
    for (prl, rlq, n) in configs {
        for shift in [7u8, 8] {
            let strip = 512usize << shift;
            let unit = match prl {
                0x04 | 0x05 => strip * (n - 1),
                0x01 => strip,
                _ => strip * n,
            };
            let data = pattern(unit * 4, u32::from(prl) * 31 + u32::from(rlq) + n as u32);
            let what = format!("DDF level {prl:#x} qualifier {rlq} on {n} disks, strip {strip}");
            let spec = ddf_one(prl, rlq, n, shift, data.clone());
            let images = ddf_disks(&spec);
            let sets = assemble(&disks(images.clone()));
            let set = one(&sets);
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
            assert_eq!(set.firmware, Some(Firmware::Ddf));
            assert!(set.key.starts_with("ddf-464f554e444c4e4731"), "{}", set.key);
            assert_eq!(src.len(), data.len() as u64, "{what}");
            assert!(read_all(src) == data, "{what}: bytes differ");
            assert_eq!((set.raid[0].found, set.raid[0].of, set.raid[0].version), (n, n, Version::Ddf));
            for gone in ddf_droppable(prl, n) {
                let left: Vec<Vec<u8>> =
                    images.iter().enumerate().filter(|(i, _)| *i != gone).map(|(_, d)| d.clone()).collect();
                let sets = assemble(&disks(left));
                let set = one(&sets);
                let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
                assert!(read_all(src) == data, "{what} without {gone}: bytes differ");
            }
        }
    }
}

/// Change the first configuration record on every disk (primary and
/// secondary copies) and seal it again.
fn patch_config(images: &mut [Vec<u8>], f: impl Fn(&mut [u8])) {
    for d in images {
        let blocks = d.len() / 512;
        for base in [blocks - 64, blocks - 32] {
            let at = (base + 6) * 512;
            let r = &mut d[at..at + 1024];
            f(r);
            ddf_seal(r);
        }
    }
}

#[test]
fn ddf_raid6_and_odd_levels_are_refused_plainly() {
    // The data itself isn't a real RAID 6 here; only the refusal matters.
    let spec = ddf_one(0x05, 2, 4, 7, pattern(64 * K * 3 * 2, 1));
    let mut images = ddf_disks(&spec);
    patch_config(&mut images, |r| {
        r[0x43] = 0x06;
        r[0x44] = 3;
    });
    let sets = assemble(&disks(images));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("RAID 6")), "{sets:?}");
    let mut spec = ddf_one(0x05, 2, 4, 7, pattern(64 * K * 3 * 2, 1));
    spec.vds[0].rlq = 7;
    let sets = assemble(&disks(ddf_disks(&spec)));
    assert!(matches!(one(&sets).problem, Some(Problem::Unsupported(_))));
    // Morphing (a migration under way).
    let mut spec = ddf_one(0x05, 3, 3, 7, pattern(64 * K * 2 * 2, 1));
    spec.vds[0].state = 8;
    let sets = assemble(&disks(ddf_disks(&spec)));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("changed")));
    // Never initialised with a disk missing.
    let mut spec = ddf_one(0x05, 3, 3, 7, pattern(64 * K * 2 * 2, 1));
    spec.vds[0].init = 0;
    let mut images = ddf_disks(&spec);
    images.pop();
    let sets = assemble(&disks(images));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("initialised")));
}

#[test]
fn ddf_raid10_as_mirrors_striped_together() {
    // Two RAID 1 basic VDs, striped (secondary level 0) with 64 KiB strips.
    let strip = 64 * K;
    let data = pattern(strip * 2 * 8, 21);
    let mut halves = [Vec::new(), Vec::new()];
    for (c, s) in data.chunks(strip).enumerate() {
        halves[c % 2].extend_from_slice(s);
    }
    let mut a = DdfVd::new(guid(2), 0x01, 0, vec![0, 1], 7, halves[0].clone());
    let mut b = DdfVd::new(guid(2), 0x01, 0, vec![2, 3], 7, halves[1].clone());
    for (i, v) in [&mut a, &mut b].into_iter().enumerate() {
        v.secondary = (2, i as u8, 0);
        v.vd_blocks = Some(data.len() as u64 / 512);
        v.start = 2048;
    }
    let spec = DdfSpec::new(4, data.len() + 3 * MIB, vec![a, b]);
    let images = ddf_disks(&spec);
    let sets = assemble(&disks(images.clone()));
    let set = one(&sets);
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    assert_eq!((set.raid[0].level, set.raid[0].found, set.raid[0].of), (Level::Raid10, 4, 4));
    // One disk of each mirror gone.
    let sets = assemble(&disks(vec![images[1].clone(), images[2].clone()]));
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // Both disks of one mirror gone.
    let sets = assemble(&disks(vec![images[0].clone(), images[1].clone()]));
    assert!(one(&sets).source.is_none());
}

#[test]
fn ddf_stale_failed_and_damaged_headers() {
    let data = pattern(64 * K * 3 * 4, 22);
    let spec = ddf_one(0x05, 3, 4, 7, data.clone());
    // Disk 1 dropped out earlier: an older sequence number and old data.
    let mut images = ddf_disks(&spec);
    let mut old = spec.clone();
    old.seq = vec![6; 4];
    old.vds[0].data = pattern(data.len(), 77);
    images[1] = ddf_disks(&old).swap_remove(1);
    let sets = assemble(&disks(images));
    let set = one(&sets);
    assert!(read_all(set.source.as_ref().unwrap()) == data);
    assert_eq!((set.raid[0].found, set.raid[0].stale), (3, 1));
    // A disk the controller marked failed (its data is out of date).
    let mut s = spec.clone();
    s.pd_state[2] = 0x03;
    let mut images = ddf_disks(&s);
    let at = 2048 * 512;
    images[2][at..at + MIB].fill(0x33);
    let sets = assemble(&disks(images));
    assert!(read_all(one(&sets).source.as_ref().unwrap()) == data);
    // The primary header damaged: the secondary one is read.
    let mut images = ddf_disks(&spec);
    for d in &mut images {
        let blocks = d.len() / 512;
        d[(blocks - 64) * 512 + 100] ^= 0xff;
    }
    assert!(read_all(one(&assemble(&disks(images))).source.as_ref().unwrap()) == data);
    // No secondary header and the primary damaged: not a DDF disk.
    let mut s = spec.clone();
    s.no_secondary = true;
    let mut images = ddf_disks(&s);
    for d in &mut images {
        let blocks = d.len() / 512;
        d[(blocks - 64) * 512 + 100] ^= 0xff;
    }
    assert!(assemble(&disks(images)).is_empty());
}

#[test]
fn ddf_hostile_metadata_never_panics() {
    let spec = ddf_one(0x05, 3, 3, 7, pattern(64 * K * 2 * 2, 23));
    let images = ddf_disks(&spec);
    let blocks = images[0].len() / 512;
    let primary = (blocks - 64) * 512;
    let mut x = 0x9e37_79b9u32;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    // Random bytes in each structure, its CRC made right again.
    let structs: [(usize, usize); 6] =
        [(0, 512), (2 * 512, 1024), (4 * 512, 1024), (6 * 512, 1024), (8 * 512, 1024), (14 * 512, 512)];
    for round in 0..400 {
        let (off, len) = structs[round % structs.len()];
        let mut imgs = images.clone();
        for d in &mut imgs {
            let s = &mut d[primary + off..primary + off + len];
            for _ in 0..1 + round % 5 {
                let at = 8 + rnd() as usize % (len - 8);
                s[at] = rnd() as u8;
            }
            if round % 4 == 0 {
                // Absurd counts, lengths and offsets.
                let at = [0x80usize, 0x86, 0x88, 0xC8, 0xD8, 0xDC, 0x40, 0x48, 0x50, 0x200][rnd() as usize % 10];
                if at + 4 <= len {
                    s[at..at + 4].copy_from_slice(&rnd().to_be_bytes());
                }
            }
            ddf_seal(s);
        }
        for s in assemble(&disks(imgs)) {
            if let Some(src) = &s.source {
                let mut b = vec![0u8; src.len().min(256 * K as u64) as usize];
                let _ = read_tolerant(&**src, 0, &mut b);
                assert!(src.read_at(src.len(), &mut [0u8; 1]).is_err());
            }
        }
    }
    let short: Vec<Vec<u8>> = images.iter().map(|d| d[..d.len() - 700].to_vec()).collect();
    let _ = assemble(&disks(short));
}

#[test]
fn ddf_equations_match_the_md_layouts_the_reader_uses() {
    // Sanity of the testkit itself against hand-drawn stripes (DDF's
    // figures): adjacent stripe mirroring on 3 extents.
    let e = ddf_layout(0x11, 0, 3, 1, &[1, 2, 3]);
    assert_eq!((e[0][0], e[1][0], e[2][0]), (1, 1, 2));
    assert_eq!((e[0][1], e[1][1], e[2][1]), (2, 3, 3));
}

// ---------------------------------------------------------------------------
// DDF RAID 6, 5E, 5EE and spanned virtual disks

/// Data units of `prl` on `n` extents with strips of `strip` bytes.
fn ddf_unit(prl: u8, n: usize, strip: usize) -> usize {
    match prl {
        0x06 | 0x25 => strip * (n - 2),
        0x05 | 0x15 => strip * (n - 1),
        0x01 => strip,
        _ => strip * n,
    }
}

fn without(images: &[Vec<u8>], gone: &[usize]) -> Vec<Vec<u8>> {
    images.iter().enumerate().filter(|(i, _)| !gone.contains(i)).map(|(_, d)| d.clone()).collect()
}

#[test]
fn ddf_raid6_reads_back_with_every_pair_of_disks_missing() {
    for (rlq, n) in [(1u8, 4usize), (1, 5), (2, 5), (2, 6)] {
        let data = pattern(ddf_unit(0x06, n, 64 * K) * (n + 2), u32::from(rlq) * 7 + n as u32);
        let what = format!("DDF RAID 6 qualifier {rlq} on {n} disks");
        let images = ddf_disks(&ddf_one(0x06, rlq, n, 7, data.clone()));
        let sets = assemble(&disks(images.clone()));
        let set = one(&sets);
        let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
        assert_eq!(src.len(), data.len() as u64, "{what}");
        assert!(read_all(src) == data, "{what}: bytes differ");
        assert_eq!((set.raid[0].level, set.raid[0].found, set.raid[0].of), (Level::Raid6, n, n));
        for a in 0..n {
            for b in a..n {
                let sets = assemble(&disks(without(&images, &[a, b])));
                let set = one(&sets);
                let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {a}, {b}: {:?}", set.problem));
                assert!(read_all(src) == data, "{what} without {a}, {b}: bytes differ");
            }
        }
        // Three gone: too few.
        let sets = assemble(&disks(without(&images, &[0, 1, 2])));
        assert!(matches!(one(&sets).problem, Some(Problem::TooFew { .. })), "{what}");
    }
}

#[test]
fn ddf_raid6_qualifiers_left_to_vendors_are_refused() {
    let data = pattern(ddf_unit(0x06, 4, 64 * K) * 4, 3);
    for rlq in [0u8, 3] {
        // Written as qualifier 1; only the record says otherwise.
        let mut images = ddf_disks(&ddf_one(0x06, 1, 4, 7, data.clone()));
        patch_config(&mut images, |r| r[0x44] = rlq);
        let sets = assemble(&disks(images));
        let set = one(&sets);
        assert!(
            matches!(&set.problem, Some(Problem::Unsupported(s)) if s.contains("RAID 6") && s.contains("maker")),
            "{set:?}"
        );
        assert_eq!(set.raid[0].level, Level::Raid6);
    }
}

#[test]
fn ddf_raid5e_and_5ee_read_back_and_survive_a_missing_disk() {
    for (prl, rlq, n) in [(0x15u8, 0u8, 3usize), (0x15, 2, 4), (0x15, 3, 4), (0x25, 0, 4), (0x25, 2, 4), (0x25, 3, 5)] {
        let data = pattern(ddf_unit(prl, n, 64 * K) * (n + 1), u32::from(prl) + u32::from(rlq) * 3 + n as u32);
        let what = format!("DDF level {prl:#x} qualifier {rlq} on {n} disks");
        let images = ddf_disks(&ddf_one(prl, rlq, n, 7, data.clone()));
        let sets = assemble(&disks(images.clone()));
        let set = one(&sets);
        let src = set.source.as_ref().unwrap_or_else(|| panic!("{what}: {:?}", set.problem));
        // The hot space isn't part of the volume.
        assert_eq!(src.len(), data.len() as u64, "{what}");
        assert!(read_all(src) == data, "{what}: bytes differ");
        assert_eq!(set.raid[0].level, Level::Raid5);
        for gone in 0..n {
            let sets = assemble(&disks(without(&images, &[gone])));
            let set = one(&sets);
            let src = set.source.as_ref().unwrap_or_else(|| panic!("{what} without {gone}: {:?}", set.problem));
            assert!(read_all(src) == data, "{what} without {gone}: bytes differ");
        }
        let sets = assemble(&disks(without(&images, &[0, 1])));
        assert!(matches!(one(&sets).problem, Some(Problem::TooFew { .. })), "{what}");
        // A disk the controller saw fail: it may have re-striped into the
        // hot space, and how far isn't recorded.
        let mut spec = ddf_one(prl, rlq, n, 7, data.clone());
        spec.pd_state[1] = 0x03;
        let sets = assemble(&disks(without(&ddf_disks(&spec), &[1])));
        assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("hot space")), "{what}");
    }
}

/// A VD over basic VDs (`parts`: level, disks, strip shift, strips per
/// extent), combined by `srl`, its data split as DDF's Eq. 92–97 say.
fn ddf_secondary_spec(srl: u8, parts: &[(u8, usize, u8, usize)], seed: u32) -> (DdfSpec, Vec<u8>) {
    let shares: Vec<(usize, usize)> = parts
        .iter()
        .map(|&(prl, n, shift, strips)| {
            let strip = 512usize << shift;
            // The BVD's user data, in strips of its own size.
            (strip, strips * ddf_unit(prl, n, strip) / strip)
        })
        .collect();
    let total: usize = shares.iter().map(|(l, j)| l * j).sum();
    let data = pattern(total, seed);
    let split = ddf_spanned_split(&shares, &data);
    let mut vds = Vec::new();
    let mut first = 0;
    for (i, (&(prl, n, shift, _), part)) in parts.iter().zip(split).enumerate() {
        let mut v = DdfVd::new(guid(4), prl, 0, (first..first + n).collect(), shift, part);
        v.secondary = (parts.len() as u8, i as u8, srl);
        v.vd_blocks = Some(total as u64 / 512);
        v.start = 2048;
        first += n;
        vds.push(v);
    }
    (DdfSpec::new(first, total + 3 * MIB, vds), data)
}

#[test]
fn ddf_spanned_virtual_disks_read_back() {
    // Three basic VDs of different sizes, levels and strip sizes.
    let parts = [(0x00u8, 2usize, 7u8, 6usize), (0x05, 3, 8, 2), (0x01, 2, 6, 9)];
    let (spec, data) = ddf_secondary_spec(3, &parts, 41);
    let images = ddf_disks(&spec);
    let sets = assemble(&disks(images.clone()));
    let set = one(&sets);
    let src = set.source.as_ref().unwrap_or_else(|| panic!("{:?}", set.problem));
    assert_eq!(src.len(), data.len() as u64);
    assert!(read_all(src) == data, "bytes differ");
    assert_eq!((set.raid[0].found, set.raid[0].of), (7, 7));
    // A disk of the RAID 5 or the mirror may go; one of the RAID 0 can't.
    for gone in [2usize, 3, 4, 5, 6] {
        let sets = assemble(&disks(without(&images, &[gone])));
        let src = one(&sets).source.clone().unwrap_or_else(|| panic!("without {gone}"));
        assert!(read_all(&src) == data, "without {gone}: bytes differ");
    }
    let sets = assemble(&disks(without(&images, &[0])));
    assert!(one(&sets).source.is_none());
    // A whole part gone: how many strips it had isn't known.
    let sets = assemble(&disks(without(&images, &[5, 6])));
    assert!(one(&sets).source.is_none());
}

#[test]
fn ddf_striping_over_parts_with_different_strip_sizes() {
    // Striped parts have as many strips each (section 4.3.1).
    let parts = [(0x05u8, 3usize, 7u8, 4usize), (0x05, 3, 8, 4)];
    let (spec, data) = ddf_secondary_spec(0, &parts, 43);
    let sets = assemble(&disks(ddf_disks(&spec)));
    let set = one(&sets);
    let src = set.source.as_ref().unwrap_or_else(|| panic!("{:?}", set.problem));
    assert!(read_all(src) == data, "bytes differ");
}

#[test]
fn ddf_raid5e_as_part_of_a_bigger_vd_is_refused() {
    let shares = [(64 * K, 4usize), (64 * K, 4)];
    let data = pattern(64 * K * 8, 5);
    let vds = ddf_spanned_split(&shares, &data)
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let mut v = DdfVd::new(guid(5), 0x15, 0, (i * 3..i * 3 + 3).collect(), 7, part);
            v.secondary = (2, i as u8, 0);
            v.vd_blocks = Some(data.len() as u64 / 512);
            v.start = 2048;
            v
        })
        .collect();
    let sets = assemble(&disks(ddf_disks(&DdfSpec::new(6, data.len() + 3 * MIB, vds))));
    assert!(matches!(&one(&sets).problem, Some(Problem::Unsupported(s)) if s.contains("5E")), "{sets:?}");
}
