//! `foundling recover` through virtual machine disks and disk image
//! containers made by the real tools must give exactly what it gives from
//! the raw card. Tools that are missing skip their part with a message.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, jpeg};

fn have(tool: &str) -> bool {
    let ok = Command::new(tool).arg("--help").output().is_ok();
    if !ok {
        eprintln!("skipping {tool}: not installed");
    }
    ok
}

fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, base, out);
        } else {
            out.insert(p.strip_prefix(base).unwrap().to_path_buf(), std::fs::read(&p).unwrap());
        }
    }
}

fn recover(bin: &str, src: &Path, to: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let out = Command::new(bin).arg("recover").arg(src).arg("--to").arg(to).output().unwrap();
    assert!(
        out.status.success(),
        "{}: {}\n{}",
        src.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut files = BTreeMap::new();
    walk(to, to, &mut files);
    files
}

#[test]
fn recovery_through_containers_matches_the_raw_card() {
    let mut img = ExfatImage::format(24 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let mut photos = Vec::new();
    for i in 1..=5u64 {
        let exif = Exif::canon(&format!("2024:06:01 12:3{i}:10"));
        photos.push(img.add_file(cam, &format!("IMG_{i:04}.JPG"), &jpeg(i, 900, 600, Some(&exif)), Layout::Contiguous));
    }
    img.delete(photos[1]);
    img.delete(photos[3]);
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::tempdir_in(base).unwrap();
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");

    let want = recover(bin, &card, &dir.path().join("from-raw"));
    assert!(want.len() >= 2, "{:?}", want.keys().collect::<Vec<_>>());

    let mut made: Vec<PathBuf> = Vec::new();
    if have("qemu-img") {
        for (fmt, ext, opts) in [
            ("vmdk", "vmdk", "subformat=streamOptimized"),
            ("vhdx", "vhdx", "subformat=dynamic"),
            ("vpc", "vhd", "subformat=dynamic"),
            ("qcow2", "qcow2", "compression_type=zlib"),
            ("vdi", "vdi", "static=off"),
            ("qed", "qed", "cluster_size=65536"),
            ("parallels", "hds", "cluster_size=1M"),
        ] {
            let out = dir.path().join(format!("card.{ext}"));
            let mut c = Command::new("qemu-img");
            c.args(["convert", "-f", "raw", "-O", fmt, "-o", opts]);
            if fmt == "qcow2" {
                c.arg("-c");
            }
            let r = c.arg(&card).arg(&out).output().unwrap();
            assert!(r.status.success(), "{fmt}: {}", String::from_utf8_lossy(&r.stderr));
            made.push(out);
        }
    }
    if have("ewfacquire") {
        let target = dir.path().join("lab");
        let r = Command::new("ewfacquire")
            .args(["-u", "-c", "deflate:fast", "-S", "8M", "-t"])
            .arg(&target)
            .arg(&card)
            .output()
            .unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        made.push(dir.path().join("lab.E01"));
    }
    if have("split") {
        let r = Command::new("split")
            .args(["-b", "10485760", "-d", "-a", "3"])
            .arg(&card)
            .arg(dir.path().join("pieces.img."))
            .output()
            .unwrap();
        assert!(r.status.success());
        made.push(dir.path().join("pieces.img.000"));
    }
    for (i, c) in made.iter().enumerate() {
        let got = recover(bin, c, &dir.path().join(format!("from-{i}")));
        assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>(), "{}", c.display());
        assert!(got == want, "{}: recovered bytes differ", c.display());
        eprintln!("{}: {} files, identical", c.display(), got.len());
    }
}
