//! Disks taken out of a NAS, as image files in one folder: scanning one of
//! them, or the folder, puts the storage together (RAID 5 with a disk
//! missing, LVM on it) and finds the deleted file on it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;

use foundling_testkit::fat::{FatImage, FatKind, Layout};
use foundling_testkit::lvm::{Lv, Seg, VgSpec, pvs};
use foundling_testkit::raid::{MdSpec, Sb, mbr_disk, members, pattern};

fn video() -> Vec<u8> {
    pattern(200_000, 1)
}

/// Three NAS disks: FAT32 (with a deleted file) on an LVM volume on a
/// RAID 5 over the disks' partitions.
fn nas_disks() -> Vec<Vec<u8>> {
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 4096, "VOLUME1");
    let f = img.add_file(img.root(), "Wedding video.mp4", &video(), Layout::Contiguous);
    img.delete(f);
    let fat = img.into_bytes();
    let ext = 1u64 << 20;
    let extents = (fat.len() as u64).div_ceil(ext);
    let mut lv = fat;
    lv.resize((extents * ext) as usize, 0);
    let spec = VgSpec {
        name: "vg1000".into(),
        id: "VGid00-abcd-efgh-ijkl-mnop-qrst-uvwxyz".into(),
        extent: ext,
        seqno: 3,
        pv_sizes: vec![(extents + 2) * ext],
        lvs: vec![Lv::new("lv", vec![Seg::Linear { pv: 0, pe: 0, extents }], lv)],
        wrap: false,
    };
    let mut pv = pvs(&spec).swap_remove(0);
    pv.resize(pv.len().next_multiple_of(2 * (64 << 10)), 0);
    members(&MdSpec::new(5, 3, 64 << 10, Sb::V12), &pv).iter().map(|m| mbr_disk(m, 0xfd)).collect()
}

fn write_disks(dir: &Path, which: &[usize]) {
    let disks = nas_disks();
    for &i in which {
        std::fs::write(dir.join(format!("disk{}.img", i + 1)), &disks[i]).unwrap();
    }
}

fn tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn run(args: &[&std::ffi::OsStr]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_foundling")).args(args).arg("--no-questions").output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_nas_disk_image_is_put_together_with_the_others_in_its_folder() {
    let dir = tempdir();
    let images = dir.path().join("NAS disks");
    std::fs::create_dir(&images).unwrap();
    write_disks(&images, &[0, 2]); // disk 2 is missing
    let disk1 = images.join("disk1.img");
    let (ok, out, err) = run(&["scan".as_ref(), disk1.as_os_str()]);
    assert!(ok, "{out}\n{err}");
    assert!(err.contains("is one disk of NAS storage: RAID 5, 2 of 3 disks, 1 missing (still readable)"), "{err}");
    assert!(out.contains("FAT32 \"VOLUME1\""), "{out}");
    assert!(out.contains("Wedding video.mp4"), "{out}");

    // The folder itself, then recovering from it.
    let (ok, out, err) = run(&["scan".as_ref(), images.as_os_str()]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("Wedding video.mp4"), "{out}");
    let to = dir.path().join("recovered");
    let (ok, out, err) = run(&["recover".as_ref(), images.as_os_str(), "--to".as_ref(), to.as_os_str()]);
    assert!(ok, "{out}\n{err}");
    assert_eq!(std::fs::read(to.join("Wedding video.mp4")).unwrap(), video());
}

#[test]
fn one_nas_disk_alone_says_why_and_is_searched_on_its_own() {
    let dir = tempdir();
    write_disks(dir.path(), &[1]);
    let disk2 = dir.path().join("disk2.img");
    let (ok, out, err) = run(&["scan".as_ref(), disk2.as_os_str(), "--no-carve".as_ref()]);
    assert!(err.contains("only 1 of the 2 disks it needs are here"), "{err}");
    assert!(err.contains("searching this disk on its own"), "{err}");
    // Nothing readable on one RAID 5 disk without carving: a plain failure.
    assert!(!ok || out.contains("No lost files"), "{out}\n{err}");

    let (ok, _, err) = run(&["scan".as_ref(), dir.path().as_os_str()]);
    assert!(!ok);
    assert!(err.contains("no NAS or LVM storage could be put together"), "{err}");
}
