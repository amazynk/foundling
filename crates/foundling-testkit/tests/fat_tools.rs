//! Check the FAT image builder against the real tools: `fsck.fat -n`
//! (dosfstools) must find nothing wrong, and `mtools` must read back the
//! same names and bytes. Each check is skipped when its tool is missing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;

use foundling_testkit::fat::{FatImage, FatKind, Layout};
use foundling_testkit::{find_tool, pattern};

fn run(tool: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(tool).args(args).env("MTOOLS_SKIP_CHECK", "1").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn assert_clean(img: &FatImage, what: &str) {
    let Some(tool) = find_tool("fsck.fat") else {
        eprintln!("fsck.fat not installed; skipping {what}");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.img");
    std::fs::write(&path, img.bytes()).unwrap();
    let out = Command::new(tool).arg("-n").arg(&path).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "fsck.fat rejected {what}:\n{text}");
    // dosfstools reports fixable problems on stdout even with -n.
    for bad in ["differ", "wrong", "Free cluster summary", "Bad short", "invalid", "starts with free cluster"] {
        assert!(!text.contains(bad), "fsck.fat complained about {what}:\n{text}");
    }
}

fn kinds() -> [(FatKind, u64, u64); 3] {
    [(FatKind::Fat12, 2 << 20, 1024), (FatKind::Fat16, 16 << 20, 2048), (FatKind::Fat32, 34 << 20, 512)]
}

fn populated(kind: FatKind, size: u64, cs: u64) -> FatImage {
    let mut img = FatImage::format(kind, size, cs, "CARD");
    let dcim = img.mkdir(img.root(), "DCIM");
    let cam = img.mkdir(dcim, "100CANON");
    img.add_file(cam, "IMG_0001.JPG", &pattern::fake_jpeg(1, 50_000), Layout::Contiguous);
    img.add_file(cam, "A file with a rather long name, über.txt", &pattern::bytes(2, 10), Layout::Contiguous);
    img.add_file(img.root(), "readme.txt", b"lowercase short name", Layout::Contiguous);
    img.add_file(img.root(), "empty.txt", &[], Layout::Contiguous);
    let base = img.cluster_count() - 20;
    let n = (3 * cs) as usize;
    img.add_file(img.root(), "fragmented.bin", &pattern::bytes(3, n), Layout::Chain(vec![base, base + 5, base + 2]));
    // Enough files to grow a folder past its first cluster.
    let many = img.mkdir(img.root(), "Many");
    for i in 0..(cs / 32) {
        img.add_file(many, &format!("file number {i}.dat"), &pattern::bytes(100 + i, 10), Layout::Contiguous);
    }
    img
}

#[test]
fn fresh_volumes_are_clean() {
    for (kind, size, cs) in kinds() {
        assert_clean(&FatImage::format(kind, size, cs, "FOUNDLING"), &format!("fresh {kind:?}"));
    }
}

#[test]
fn populated_volumes_are_clean() {
    for (kind, size, cs) in kinds() {
        assert_clean(&populated(kind, size, cs), &format!("populated {kind:?}"));
    }
}

#[test]
fn volumes_after_delete_and_quick_format_are_clean() {
    for (kind, size, cs) in kinds() {
        let mut img = populated(kind, size, cs);
        let d = img.mkdir(img.root(), "Trip");
        let f = img.add_file(d, "beach photo.jpg", &pattern::fake_jpeg(4, 9000), Layout::Contiguous);
        img.delete(f);
        assert_clean(&img, &format!("{kind:?} after deleting a file"));
        img.delete(d);
        assert_clean(&img, &format!("{kind:?} after deleting a folder"));
        img.quick_format();
        assert_clean(&img, &format!("{kind:?} after quick format"));
    }
}

/// mtools reads what the builder wrote: names (long and short), folder
/// structure and file bytes.
#[test]
fn mtools_reads_builder_images() {
    let (Some(mdir), Some(mtype)) = (find_tool("mdir"), find_tool("mtype")) else {
        eprintln!("mtools not installed; skipping");
        return;
    };
    for (kind, size, cs) in kinds() {
        let mut img = FatImage::format(kind, size, cs, "CARD");
        let dcim = img.mkdir(img.root(), "DCIM");
        let data = pattern::bytes(7, 3 * cs as usize + 17);
        img.add_file(dcim, "Holiday photo.jpg", &data, Layout::Contiguous);
        let base = img.cluster_count() - 10;
        let frag = pattern::bytes(8, 3 * cs as usize);
        img.add_file(img.root(), "frag.bin", &frag, Layout::Chain(vec![base + 4, base, base + 2]));
        img.add_file(img.root(), "readme.txt", b"hi", Layout::Contiguous);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.img");
        std::fs::write(&path, img.bytes()).unwrap();
        let p = path.to_str().unwrap();

        let (ok, listing) = run(&mdir, &["-i", p, "::/DCIM"]);
        assert!(ok && listing.contains("Holiday photo.jpg"), "{kind:?}:\n{listing}");
        assert!(listing.contains("HOLIDA~1 JPG"), "{kind:?}:\n{listing}");
        let (ok, root) = run(&mdir, &["-i", p, "::/"]);
        assert!(ok && root.contains("readme   txt") && root.contains("CARD"), "{kind:?}:\n{root}");

        for (name, want) in [("::/DCIM/Holiday photo.jpg", &data), ("::/frag.bin", &frag)] {
            let out = Command::new(&mtype).args(["-i", p, name]).env("MTOOLS_SKIP_CHECK", "1").output().unwrap();
            assert!(out.status.success(), "{kind:?} {name}: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(&out.stdout, want, "{kind:?} {name}");
        }
    }
}
