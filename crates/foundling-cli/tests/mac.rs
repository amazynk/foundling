//! The real binary on Mac drives: HFS+ (formatted by `mkfs.hfsplus`, kept
//! in the testkit's fixtures) and APFS (the testkit's writer), each on a
//! GUID partition table. Deleted files must come back byte for byte, in
//! their folders, with their modification dates.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;
use std::time::{Duration, SystemTime};

use foundling_testkit::apfs::{ApfsImage, Layout as ApfsLayout, VolumeOptions};
use foundling_testkit::hfs::{Blank, GPT_APFS, GPT_HFS, HfsImage, Layout, gpt_disk};
use foundling_testkit::pattern;

fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(p).unwrap().flatten() {
        if e.path().is_dir() {
            v.extend(walk(&e.path()));
        } else {
            v.push(e.path());
        }
    }
    v
}

fn scan_and_recover(disk: &[u8], name: &str, expect_fs: &str) -> (String, std::path::PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let drive = dir.path().join(name);
    std::fs::write(&drive, disk).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");
    let out = Command::new(bin).arg("scan").arg(&drive).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(expect_fs), "{text}");
    let outdir = dir.path().join("recovered");
    let out = Command::new(bin).arg("recover").arg(&drive).arg("--to").arg(&outdir).output().unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (text, outdir, dir)
}

#[test]
fn hfs_drive_deleted_files_come_back() {
    let modified = 1_717_000_000i64; // 2024-05-29 16:26:40 UTC
    let mut img = HfsImage::blank(Blank::Journaled);
    img.set_clock(modified);
    let root = img.root();
    let photos = img.mkdir(root, "Photos");
    let trip = img.mkdir(photos, "Trip");
    let beach = pattern::fake_jpeg(1, 80_000);
    let f = img.add_file(trip, "Beach.jpg", &beach, Layout::Fragmented(10));
    let notes = pattern::bytes(2, 5_000);
    let n = img.add_file(root, "Caf\u{65}\u{301} notes.txt", &notes, Layout::Contiguous);
    img.add_file(root, "kept.txt", b"still here", Layout::Contiguous);
    img.set_clock(modified + 86_400);
    img.delete(f);
    img.delete(n);

    let (text, outdir, _dir) = scan_and_recover(&gpt_disk(img.bytes(), GPT_HFS), "mac.img", "HFS+ \"Mac\"");
    assert!(text.contains("Photos/Trip/Beach.jpg"), "{text}");
    let files = walk(&outdir);
    let b = files.iter().find(|p| p.ends_with("Photos/Trip/Beach.jpg")).expect("Beach.jpg restored");
    assert_eq!(std::fs::read(b).unwrap(), beach);
    let mtime = std::fs::metadata(b).unwrap().modified().unwrap();
    assert_eq!(mtime, SystemTime::UNIX_EPOCH + Duration::from_secs(modified as u64));
    let n = files.iter().find(|p| p.ends_with("Caf\u{e9} notes.txt")).expect("notes restored, name composed");
    assert_eq!(std::fs::read(n).unwrap(), notes);
}

#[test]
fn apfs_drive_deleted_files_come_back() {
    let mut img = ApfsImage::format(8 << 20);
    let v = img.add_volume("Macintosh HD", VolumeOptions::default());
    let docs = img.mkdir(v, img.root(), "Documents");
    let report = pattern::bytes(3, 60_000);
    let r = img.add_file(v, docs, "Report.pages", &report, ApfsLayout::Fragmented(3));
    img.add_file(v, docs, "kept.txt", b"still here", ApfsLayout::Contiguous);
    img.commit();
    img.delete(v, r);
    img.commit();

    let (text, outdir, _dir) = scan_and_recover(&gpt_disk(img.bytes(), GPT_APFS), "apfs.img", "APFS");
    assert!(text.contains("Documents/Report.pages"), "{text}");
    let files = walk(&outdir);
    let p = files.iter().find(|p| p.ends_with("Macintosh HD/Documents/Report.pages")).expect("report restored");
    assert_eq!(std::fs::read(p).unwrap(), report);
    assert!(std::fs::metadata(p).unwrap().modified().unwrap() < SystemTime::now() - Duration::from_secs(86_400));
}
