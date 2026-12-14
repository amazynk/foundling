//! Btrfs and XFS through discovery: in a partition, without a partition
//! table, and with the table wiped (found by searching for their
//! superblocks), never mistaking their own superblock copies for volumes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Origin, Recoverability, restore_to};
use foundling_engine::{DiscoverOptions, FoundBy, FsKind, ScanOptions, VolumeCandidate, discover, open, scan};
use foundling_testkit::btrfs::{BtrfsImage, FS_TREE, Options, ROOT_DIR};
use foundling_testkit::hfs::gpt_disk;
use foundling_testkit::raid::{mbr_disk, pattern};
use foundling_testkit::xfs::{Layout, Options as XfsOptions, XfsImage};

const LINUX_DATA: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

fn btrfs_volume() -> Vec<u8> {
    let mut img = BtrfsImage::format(Options { size: 96 << 20, label: "fedora".into(), ..Options::default() });
    let d = img.mkdir(FS_TREE, ROOT_DIR, "Pictures");
    let f = img.add_file(FS_TREE, d, "cat.jpg", &pattern(120_000, 1));
    img.add_file(FS_TREE, d, "dog.jpg", &pattern(10_000, 2));
    img.commit();
    img.delete(FS_TREE, f);
    img.commit();
    img.into_bytes()
}

fn xfs_volume() -> Vec<u8> {
    let mut img = XfsImage::format(XfsOptions::v5());
    let root = img.root();
    let d = img.mkdir(root, "Pictures");
    img.add_file(d, "dog.jpg", &pattern(10_000, 2), Layout::Contiguous);
    let f = img.add_file(d, "cat.jpg", &pattern(120_000, 1), Layout::Contiguous);
    img.delete_keeping_extents(f);
    img.into_bytes()
}

fn check(disk: &SharedSource, v: &VolumeCandidate, fs: FsKind) {
    let vol = open(disk, v).unwrap();
    assert_eq!(vol.info().fs, fs);
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| l.path(e.id).join("/") == "Pictures/cat.jpg").expect("deleted file listed");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(out == pattern(120_000, 1));
}

fn three_ways(vol: Vec<u8>, fs: FsKind, label: &str, name: &str) {
    // In a partition.
    let disk = if fs == FsKind::Btrfs { mbr_disk(&vol, 0x83) } else { gpt_disk(&vol, LINUX_DATA) };
    let disk: SharedSource = Arc::new(MemSource::new(disk));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.fs, v.label.as_deref()), (fs, Some(label)));
    assert_eq!(v.fs.to_string(), name);
    assert!(matches!(v.found_by, FoundBy::PartitionTable { .. }));
    check(&disk, v, fs);
    // Without a partition table.
    let bare: SharedSource = Arc::new(MemSource::new(vol.clone()));
    let d = discover(&bare, DiscoverOptions { deep: true });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].found_by.clone(), d.volumes[0].fs), (FoundBy::WholeDevice, fs));
    check(&bare, &d.volumes[0], fs);
    // The partition table wiped: found by its superblock, once.
    let mut wiped = if fs == FsKind::Btrfs { mbr_disk(&vol, 0x83) } else { gpt_disk(&vol, LINUX_DATA) };
    wiped[..64 << 10].fill(0);
    let wiped: SharedSource = Arc::new(MemSource::new(wiped));
    let d = discover(&wiped, DiscoverOptions { deep: true });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].found_by.clone(), d.volumes[0].fs), (FoundBy::BootSectorSearch, fs));
    check(&wiped, &d.volumes[0], fs);
}

#[test]
fn btrfs_is_found_and_read() {
    three_ways(btrfs_volume(), FsKind::Btrfs, "fedora", "Btrfs");
}

#[test]
fn xfs_is_found_and_read() {
    three_ways(xfs_volume(), FsKind::Xfs, "DATA", "XFS");
}

#[test]
fn xfs_realtime_device_on_another_disk_is_put_together() {
    use foundling_engine::storage::{self, Disk};
    let mut img = XfsImage::format(XfsOptions::v5_rt());
    let root = img.root();
    let d = img.mkdir(root, "Pictures");
    img.add_file(d, "dog.jpg", &pattern(10_000, 2), Layout::Contiguous);
    let clip = pattern(700_000, 3);
    img.add_rt_file(d, "clip.mov", &clip, Layout::Fragmented(4));
    let f = img.add_rt_file(d, "cat.jpg", &pattern(120_000, 1), Layout::Contiguous);
    img.delete_keeping_extents(f);
    let (data, rt) = img.into_devices();
    // The data device in a partition, the realtime device a whole disk.
    let a: SharedSource = Arc::new(MemSource::new(gpt_disk(&data, LINUX_DATA)));
    let b: SharedSource = Arc::new(MemSource::new(rt));
    let disks = [Disk { name: "a".into(), source: a.clone() }, Disk { name: "b".into(), source: b.clone() }];
    assert!(disks.iter().all(storage::is_member));
    let sets = storage::assemble(&disks);
    assert_eq!(sets.len(), 1, "{sets:?}");
    let set = &sets[0];
    assert!(set.key.starts_with("xfs-") && set.disks == [0, 1], "{set:?}");
    let src = set.source.clone().unwrap();
    let found = discover(&src, DiscoverOptions { deep: false });
    assert_eq!(found.volumes.len(), 1, "{:?}", found.volumes);
    check(&src, &found.volumes[0], FsKind::Xfs);
    let vol = open(&src, &found.volumes[0]).unwrap();
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| l.path(e.id).join("/") == "Pictures/clip.mov").unwrap();
    assert_eq!((e.origin, e.recoverability), (Origin::Live, Recoverability::Full), "{:?}", e.evidence);
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(out == clip);
    // The data device alone: its realtime files are said to be unreadable.
    assert!(storage::assemble(&disks[..1]).is_empty());
    let found = discover(&a, DiscoverOptions { deep: false });
    let vol = open(&a, &found.volumes[0]).unwrap();
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| e.name == "clip.mov").unwrap();
    assert!(e.unsupported().is_some() && e.extents.is_empty(), "{:?}", e.evidence);
}
