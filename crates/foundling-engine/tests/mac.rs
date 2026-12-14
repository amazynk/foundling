//! Mac drives through discovery: HFS+ on a GUID partition table, without a
//! partition table, and lost (found by its header), plus APFS. HFS+
//! volumes are formatted by the real `mkfs.hfsplus` (kept in the testkit's
//! fixtures) and checked by `fsck.hfsplus` when it's installed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Origin, Recoverability, restore_to};
use foundling_engine::{DiscoverOptions, FoundBy, FsKind, ScanOptions, VolumeCandidate, discover, open, scan};
use foundling_testkit::hfs::{Blank, GPT_HFS, HfsImage, Layout, fsck, gpt_disk};
use foundling_testkit::pattern;

fn hfs_volume() -> Vec<u8> {
    let mut img = HfsImage::blank(Blank::Journaled);
    img.set_clock(1_717_000_000);
    let root = img.root();
    let dcim = img.mkdir(root, "DCIM");
    let f = img.add_file(dcim, "IMG_0001.JPG", &pattern::fake_jpeg(1, 50_000), Layout::Fragmented(3));
    img.add_file(dcim, "IMG_0002.JPG", &pattern::fake_jpeg(2, 20_000), Layout::Contiguous);
    img.delete(f);
    let dir = tempfile::tempdir().unwrap();
    if let Some(r) = fsck(dir.path(), img.bytes()) {
        r.unwrap();
    }
    img.into_bytes()
}

fn check_photo(disk: &SharedSource, v: &VolumeCandidate) {
    let vol = open(disk, v).unwrap();
    assert_eq!(vol.info().fs, FsKind::HfsPlus);
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| l.path(e.id).join("/") == "DCIM/IMG_0001.JPG").expect("photo listed");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full));
    assert_eq!(e.modified.unwrap().year, 2024);
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(out == pattern::fake_jpeg(1, 50_000));
}

#[test]
fn hfs_on_gpt_and_without_a_table() {
    let vol = hfs_volume();
    let disk: SharedSource = Arc::new(MemSource::new(gpt_disk(&vol, GPT_HFS)));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.offset, v.fs, v.label.as_deref()), (1 << 20, FsKind::HfsPlus, Some("Mac")));
    assert_eq!(v.fs.to_string(), "HFS+");
    assert!(matches!(v.found_by, FoundBy::PartitionTable { .. }));
    check_photo(&disk, v);

    let bare: SharedSource = Arc::new(MemSource::new(vol));
    let d = discover(&bare, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].found_by.clone(), d.volumes[0].fs), (FoundBy::WholeDevice, FsKind::HfsPlus));
    check_photo(&bare, &d.volumes[0]);
}

#[test]
fn lost_hfs_volume_found_by_its_header() {
    let vol = hfs_volume();
    // The partition table is wiped.
    let mut raw = gpt_disk(&vol, GPT_HFS);
    raw[..34 * 512].fill(0);
    let disk: SharedSource = Arc::new(MemSource::new(raw.clone()));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].offset, d.volumes[0].found_by.clone()), (1 << 20, FoundBy::BootSectorSearch));
    check_photo(&disk, &d.volumes[0]);
    // And with the main header gone too: the alternate at the end is found
    // by the search of the drive's last MiB.
    raw[(1 << 20) + 1024..(1 << 20) + 1536].fill(0);
    let disk: SharedSource = Arc::new(MemSource::new(raw));
    let d = discover(&disk, DiscoverOptions { deep: true });
    let v = d.volumes.iter().find(|v| v.fs == FsKind::HfsPlus).unwrap_or_else(|| panic!("{:?}", d.volumes));
    assert_eq!(v.offset, 1 << 20);
    assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
    check_photo(&disk, v);
}

#[test]
fn apfs_on_gpt_bare_and_lost_with_a_locked_volume() {
    use foundling_testkit::apfs::{ApfsImage, Layout as ApfsLayout, VolumeOptions};
    use foundling_testkit::hfs::GPT_APFS;
    let mut img = ApfsImage::format(8 << 20);
    let v = img.add_volume("Macintosh HD", VolumeOptions::default());
    img.add_volume("Secret", VolumeOptions { encrypted: true, ..VolumeOptions::default() });
    let x = pattern::bytes(9, 30_000);
    let f = img.add_file(v, img.root(), "photo.heic", &x, ApfsLayout::Contiguous);
    img.commit();
    img.delete(v, f);
    img.commit();
    let vol = img.into_bytes();
    let mut raw = gpt_disk(&vol, GPT_APFS);
    for (disk, by) in [
        (raw.clone(), "table"),
        (vol, "bare"),
        (
            {
                raw[..34 * 512].fill(0);
                raw
            },
            "search",
        ),
    ] {
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let d = discover(&disk, DiscoverOptions { deep: false });
        assert_eq!(d.volumes.len(), 1, "{by}: {:?}", d.volumes);
        let c = &d.volumes[0];
        assert_eq!(c.fs, FsKind::Apfs, "{by}");
        assert_eq!(c.fs.to_string(), "APFS");
        assert!(c.label.as_deref().is_some_and(|l| l.contains("Macintosh HD")), "{by}: {:?}", c.label);
        assert!(c.notes.iter().any(|n| n.contains("Secret") && n.contains("locked")), "{by}: {:?}", c.notes);
        let opened = open(&disk, c).unwrap();
        let l = scan(&opened, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let e = l.entries.iter().find(|e| l.path(e.id).join("/") == "Macintosh HD/photo.heic").expect("listed");
        assert_eq!(e.origin, Origin::Deleted, "{by}");
        let mut out = Vec::new();
        restore_to(&**opened.source(), e, &mut out).unwrap();
        assert!(out == x, "{by}");
    }
}
