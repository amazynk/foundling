//! ext2/3/4 through discovery: a Linux partition (MBR type 0x83), a drive
//! with no partition table, a lost volume found by its superblock, and an
//! Android "internal storage" card. Volumes are made by the real mke2fs and
//! debugfs; skipped when they're missing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::process::Command;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Origin, Recoverability, restore_to};
use foundling_engine::{DiscoverOptions, FoundBy, FsKind, ScanOptions, discover, open, scan};
use foundling_testkit::ext::{ExtImage, tools};
use foundling_testkit::find_tool;
use foundling_testkit::pattern;

/// An ext4 volume with one deleted photo, as bytes.
fn volume(dir: &std::path::Path, size_kib: u64, args: &[&str]) -> Vec<u8> {
    let path = dir.join("vol.img");
    let img = ExtImage::format(&path, "ext4", size_kib, args);
    img.debugfs(&["mkdir DCIM".into()]);
    let host = dir.join("photo");
    std::fs::write(&host, pattern::fake_jpeg(1, 50_000)).unwrap();
    img.write(&host, "/DCIM/IMG_0001.JPG", "20240506070809");
    img.delete_like_linux("/DCIM/IMG_0001.JPG", dir);
    std::fs::read(&path).unwrap()
}

/// `vol` behind an MBR with one partition of `kind` at 1 MiB.
fn mbr_disk(vol: &[u8], kind: u8) -> Vec<u8> {
    let start = 2048u32;
    let mut disk = vec![0u8; (1 << 20) + vol.len()];
    disk[1 << 20..].copy_from_slice(vol);
    let e = &mut disk[446..462];
    e[4] = kind;
    e[8..12].copy_from_slice(&start.to_le_bytes());
    e[12..16].copy_from_slice(&((vol.len() / 512) as u32).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
    disk
}

fn check_photo(disk: &SharedSource, v: &foundling_engine::VolumeCandidate) {
    let vol = open(disk, v).unwrap();
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| l.path(e.id).join("/") == "DCIM/IMG_0001.JPG").expect("photo listed");
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(e.recoverability, Recoverability::Full);
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(out == pattern::fake_jpeg(1, 50_000));
}

#[test]
fn linux_partition_and_partitionless_drive() {
    if tools().is_none() {
        eprintln!("e2fsprogs not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let vol = volume(dir.path(), 16384, &["-b", "4096", "-L", "SDCARD"]);

    let disk: SharedSource = Arc::new(MemSource::new(mbr_disk(&vol, 0x83)));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.offset, v.fs, v.label.as_deref()), (1 << 20, FsKind::Ext4, Some("SDCARD")));
    assert_eq!(v.fs.to_string(), "ext4");
    assert!(matches!(v.found_by, FoundBy::PartitionTable { index: 1, .. }));
    check_photo(&disk, v);

    let bare: SharedSource = Arc::new(MemSource::new(vol));
    let d = discover(&bare, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!((d.volumes[0].found_by.clone(), d.volumes[0].fs), (FoundBy::WholeDevice, FsKind::Ext4));
}

#[test]
fn lost_volume_found_by_its_backup_superblock() {
    if tools().is_none() {
        eprintln!("e2fsprogs not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // 1 KiB blocks: the first backup is 8 MiB in, inside the quick search.
    let mut vol = volume(dir.path(), 16384, &["-b", "1024"]);
    vol[1024..2048].fill(0); // primary superblock gone
    let mut disk = mbr_disk(&vol, 0x83);
    disk[..512].fill(0); // partition table gone
    let disk: SharedSource = Arc::new(MemSource::new(disk));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    let v = &d.volumes[0];
    assert_eq!((v.offset, v.fs, v.found_by.clone()), (1 << 20, FsKind::Ext4, FoundBy::BootSectorSearch));
    assert!(v.notes.iter().any(|n| n.contains("backup")), "{:?}", v.notes);
    check_photo(&disk, v);
}

#[test]
fn android_internal_storage_card_is_explained() {
    let Some(sgdisk) = find_tool("sgdisk") else {
        eprintln!("sgdisk not installed; skipping");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("card.img");
    std::fs::write(&path, vec![0u8; 40 << 20]).unwrap();
    // What Android writes when a card is formatted as internal storage.
    let out = Command::new(sgdisk)
        .args(["-n", "1:2048:+16M", "-t", "1:19A710A2-B3CA-11E4-B026-10604B889DCF", "-c", "1:android_meta"])
        .args(["-n", "2:0:0", "-t", "2:193D1EA4-B3CA-11E4-B026-10604B889DCF", "-c", "2:android_expand"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let disk: SharedSource = Arc::new(MemSource::new(std::fs::read(&path).unwrap()));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert!(d.volumes.is_empty());
    assert!(
        d.table.notes.iter().any(|n| n.contains("Android") && n.contains("internal storage")),
        "{:?}",
        d.table.notes
    );
}
