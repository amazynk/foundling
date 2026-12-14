//! Btrfs spread over several devices (its own RAID), put together from the
//! devices found, with devices missing, out of date or alone. The devices
//! are written by the testkit's independent writer.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_btrfs::{BtrfsVolume, ScanOptions};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_raid::{Disk, Level};
use foundling_testkit::btrfs::{BtrfsImage, FS_TREE, Options, Profile, ROOT_DIR};

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed) ^ (i >> 11) as u8).collect()
}

struct Fs {
    devices: Vec<Vec<u8>>,
    kept: Vec<u8>,
    gone: Vec<u8>,
}

/// A file system over `n` devices: a kept file, a deleted one.
fn make(data_p: Profile, meta: Profile, n: u64) -> Fs {
    let mut img = BtrfsImage::format(Options {
        data: data_p,
        metadata: meta,
        num_devices: n,
        spread_metadata: true,
        size: 96 << 20,
        ..Options::default()
    });
    let dir = img.mkdir(FS_TREE, ROOT_DIR, "Photos");
    let kept = data(700_000, 3);
    let gone = data(450_000, 9);
    img.add_file(FS_TREE, dir, "kept.jpg", &kept);
    let g = img.add_file(FS_TREE, dir, "gone.jpg", &gone);
    img.commit();
    img.delete(FS_TREE, g);
    img.commit();
    Fs { devices: img.into_devices(), kept, gone }
}

fn disks(devs: &[&Vec<u8>]) -> Vec<Disk> {
    devs.iter()
        .enumerate()
        .map(|(i, d)| Disk { name: format!("dev{i}"), source: Arc::new(MemSource::new((*d).clone())) })
        .collect()
}

fn listing(v: &BtrfsVolume) -> Listing {
    v.scan(ScanOptions { orphan_scan: true }, &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, name: &str, origin: Origin) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name && e.origin == origin).unwrap_or_else(|| {
        panic!("{name} ({origin:?}) not in {:?}", l.entries.iter().map(|e| &e.name).collect::<Vec<_>>())
    })
}

fn restored(v: &BtrfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**v.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "{}: {:?}", e.name, rep.unreadable);
    out
}

/// Put `present` together and check both files come back whole.
fn check(fs: &Fs, present: &[usize], level: Level) {
    let devs: Vec<&Vec<u8>> = present.iter().map(|&i| &fs.devices[i]).collect();
    let sets = foundling_btrfs::multi::assemble(&disks(&devs));
    assert_eq!(sets.len(), 1, "{present:?}");
    let set = &sets[0];
    let info = set.btrfs.as_ref().unwrap();
    assert_eq!((info.found, info.of, info.level), (present.len(), fs.devices.len(), Some(level)), "{present:?}");
    assert!(set.key.starts_with("btrfs-"));
    let v = BtrfsVolume::open(set.source.clone().unwrap()).unwrap();
    let l = listing(&v);
    let kept = find(&l, "kept.jpg", Origin::Live);
    assert_eq!(restored(&v, kept), fs.kept, "{present:?}");
    let gone = find(&l, "gone.jpg", Origin::Deleted);
    assert_eq!(gone.recoverability, Recoverability::Full, "{present:?}: {:?}", gone.evidence);
    assert_eq!(restored(&v, gone), fs.gone, "{present:?}");
}

#[test]
fn raid5_reads_with_every_device_and_with_each_one_missing() {
    let fs = make(Profile::Raid5, Profile::Raid1c3, 3);
    check(&fs, &[0, 1, 2], Level::Raid5);
    for missing in 0..3 {
        let present: Vec<usize> = (0..3).filter(|&i| i != missing).collect();
        check(&fs, &present, Level::Raid5);
    }
}

#[test]
fn raid6_reads_with_any_two_devices_missing() {
    let fs = make(Profile::Raid6, Profile::Raid1c4, 4);
    check(&fs, &[0, 1, 2, 3], Level::Raid6);
    for a in 0..4 {
        for b in a + 1..4 {
            let present: Vec<usize> = (0..4).filter(|&i| i != a && i != b).collect();
            check(&fs, &present, Level::Raid6);
        }
    }
}

#[test]
fn raid5_metadata_is_rebuilt_too() {
    let fs = make(Profile::Raid5, Profile::Raid5, 3);
    for missing in 0..3 {
        let present: Vec<usize> = (0..3).filter(|&i| i != missing).collect();
        check(&fs, &present, Level::Raid5);
    }
}

#[test]
fn raid0_and_raid1_across_devices() {
    let fs = make(Profile::Raid0, Profile::Raid1, 2);
    check(&fs, &[0, 1], Level::Raid0);
    // Device 2 given first: the order found doesn't matter.
    check(&fs, &[1, 0], Level::Raid0);
    let fs = make(Profile::Raid1, Profile::Raid1, 3);
    check(&fs, &[1, 2], Level::Raid1);
}

#[test]
fn raid0_with_a_device_missing_is_reported_not_guessed() {
    // RAID0 data has two stripes: on devices 1 and 2.
    let fs = make(Profile::Raid0, Profile::Raid1c3, 3);
    let sets = foundling_btrfs::multi::assemble(&disks(&[&fs.devices[1], &fs.devices[2]]));
    let v = BtrfsVolume::open(sets[0].source.clone().unwrap()).unwrap();
    assert!(v.notes().iter().any(|n| n.contains("spans 3 drives and 2 of them are here")), "{:?}", v.notes());
    let l = listing(&v);
    let kept = find(&l, "kept.jpg", Origin::Live);
    assert!(kept.evidence.contains(&Evidence::DataOutOfRange), "{:?}", kept.evidence);
    assert_ne!(kept.recoverability, Recoverability::Full);
}

#[test]
fn one_raid5_device_alone_reads_only_its_own_stripes() {
    let fs = make(Profile::Raid5, Profile::Raid1c3, 3);
    // A lone device is no set: it is read as it is.
    assert!(foundling_btrfs::multi::assemble(&disks(&[&fs.devices[1]])).is_empty());
    let src: SharedSource = Arc::new(MemSource::new(fs.devices[1].clone()));
    let v = BtrfsVolume::open(src).unwrap();
    let l = listing(&v);
    let kept = find(&l, "kept.jpg", Origin::Live);
    assert!(kept.evidence.contains(&Evidence::DataOutOfRange), "{:?}", kept.evidence);
}

#[test]
fn an_out_of_date_device_is_left_out_and_rebuilt_from_parity() {
    let mut img = BtrfsImage::format(Options {
        data: Profile::Raid5,
        metadata: Profile::Raid1c3,
        num_devices: 3,
        spread_metadata: true,
        size: 96 << 20,
        ..Options::default()
    });
    let early = img.clone().into_devices();
    let dir = img.mkdir(FS_TREE, ROOT_DIR, "Later");
    let later = data(300_000, 5);
    img.add_file(FS_TREE, dir, "later.bin", &later);
    let now = img.into_devices();
    // Device 2 dropped out before the file was written.
    let sets = foundling_btrfs::multi::assemble(&disks(&[&now[0], &early[1], &now[2]]));
    assert_eq!(sets.len(), 1);
    let info = sets[0].btrfs.as_ref().unwrap();
    assert_eq!((info.found, info.stale), (2, 1));
    let v = BtrfsVolume::open(sets[0].source.clone().unwrap()).unwrap();
    let l = listing(&v);
    assert_eq!(restored(&v, find(&l, "later.bin", Origin::Live)), later);
}

#[test]
fn damaged_parity_areas_never_read_as_data() {
    let mut fs = make(Profile::Raid5, Profile::Raid1c3, 3);
    // Wipe device 3 and lose device 1: stripes needing both can't be read.
    let n = fs.devices[2].len();
    fs.devices[2] = vec![0u8; n];
    let devs: Vec<&Vec<u8>> = vec![&fs.devices[1], &fs.devices[2]];
    let sets = foundling_btrfs::multi::assemble(&disks(&devs));
    // Device 3 has no superblock any more: one device alone isn't a set.
    assert!(sets.is_empty());
}
