//! The real binary on a Linux (ext4) drive image whose files were deleted
//! the way Linux deletes them. Skipped when e2fsprogs isn't installed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_testkit::ext::{ExtImage, tools};
use foundling_testkit::pattern;

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { stack.push(p) } else { out.push(p) }
        }
    }
    out
}

#[test]
fn scan_and_recover_deleted_files_on_a_linux_drive() {
    if tools().is_none() {
        eprintln!("e2fsprogs not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("linux.img");
    let img = ExtImage::format(&path, "ext4", 16384, &["-b", "4096", "-L", "BACKUP"]);
    img.debugfs(&["mkdir Pictures".into(), "mkdir Pictures/2024".into()]);
    let photo = pattern::fake_jpeg(1, 120_000);
    let notes = pattern::bytes(2, 3000);
    let (p1, p2) = (dir.path().join("p1"), dir.path().join("p2"));
    std::fs::write(&p1, &photo).unwrap();
    std::fs::write(&p2, &notes).unwrap();
    img.write(&p1, "/Pictures/2024/beach.jpg", "20240506070809");
    img.write(&p2, "/notes.txt", "20240506070809");
    img.delete_like_linux("/Pictures/2024/beach.jpg", dir.path());
    let bin = env!("CARGO_BIN_EXE_foundling");

    let out = Command::new(bin).arg("scan").arg(&path).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("ext4 \"BACKUP\""), "{text}");
    assert!(text.contains("Pictures/2024/beach.jpg"), "{text}");
    assert!(text.contains("2024-05-06 07:08:09"), "{text}");

    let json = Command::new(bin).args(["scan", "--json"]).arg(&path).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v[0]["volume"]["fs"], "ext4");
    assert_eq!(v[0]["files"].as_array().unwrap().len(), 1);

    let outdir = dir.path().join("recovered");
    let out = Command::new(bin).arg("recover").arg(&path).arg("--to").arg(&outdir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let got = walk(&outdir);
    let beach = got.iter().find(|p| p.ends_with("Pictures/2024/beach.jpg")).expect("photo restored");
    assert_eq!(std::fs::read(beach).unwrap(), photo);
}
