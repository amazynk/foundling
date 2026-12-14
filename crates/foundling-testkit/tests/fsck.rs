//! Check the image builder against the real `fsck.exfat` (exfatprogs).
//! Skipped when it isn't installed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::{find_tool, pattern};

fn fsck(img: &[u8]) -> Option<(bool, String)> {
    let tool = find_tool("fsck.exfat")?;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.img");
    std::fs::write(&path, img).unwrap();
    let out = Command::new(tool).arg("-n").arg(&path).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Some((out.status.success(), text))
}

fn assert_clean(img: &ExfatImage, what: &str) {
    match fsck(img.bytes()) {
        None => eprintln!("fsck.exfat not installed; skipping {what}"),
        Some((ok, text)) => assert!(ok, "fsck.exfat rejected {what}:\n{text}"),
    }
}

#[test]
fn fresh_volume_is_clean() {
    let img = ExfatImage::format(16 << 20, 4096, "FOUNDLING");
    assert_clean(&img, "fresh volume");
}

#[test]
fn populated_volume_is_clean() {
    let mut img = ExfatImage::format(16 << 20, 4096, "CARD");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 2);
    img.add_file(cam, "IMG_0001.JPG", &pattern::fake_jpeg(1, 50_000), Layout::Contiguous);
    img.add_file(cam, "A file with a rather long name, über.txt", &pattern::bytes(2, 10), Layout::Contiguous);
    img.add_file(img.root(), "empty.txt", &[], Layout::Contiguous);
    let base = img.cluster_count() - 20;
    img.add_file(
        img.root(),
        "fragmented.bin",
        &pattern::bytes(3, 3 * 4096),
        Layout::Chain(vec![base, base + 5, base + 2]),
    );
    assert_clean(&img, "populated volume");
}

#[test]
fn volume_after_delete_is_clean() {
    let mut img = ExfatImage::format(16 << 20, 4096, "CARD");
    let d = img.mkdir(img.root(), "DCIM", 1);
    let f = img.add_file(d, "IMG_0002.JPG", &pattern::fake_jpeg(4, 9000), Layout::Contiguous);
    img.delete(f);
    assert_clean(&img, "volume after delete");
    img.quick_format();
    assert_clean(&img, "volume after quick format");
}
