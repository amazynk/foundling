//! Containers made by the real tools (`qemu-img`, `ewfacquire`, `split`) from
//! a testkit card image must read back as exactly that card. Tests whose
//! tool is missing skip themselves with a message.
//!
//! Apple and lab images Foundling can't make here are checked against the
//! public ewfprobe samples (MIT) when `FOUNDLING_CONTAINER_SAMPLES` names a
//! folder holding them (see `docs/architecture.md`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_block::{BlockSource, SharedSource};
use foundling_container::{Error, Format, OpenOptions, open};
use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, jpeg};

fn have(tool: &str) -> bool {
    let ok = Command::new(tool).arg("--help").output().is_ok();
    if !ok {
        eprintln!("skipping: {tool} isn't installed");
    }
    ok
}

/// A 24 MiB card in an MBR with deleted photos, and lots of never-written space.
fn card() -> Vec<u8> {
    let mut img = ExfatImage::format(20 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let mut photos = Vec::new();
    for i in 1..=4u64 {
        let exif = Exif::canon(&format!("2024:06:01 12:3{i}:10"));
        photos.push(img.add_file(cam, &format!("IMG_{i:04}.JPG"), &jpeg(i, 800, 600, Some(&exif)), Layout::Contiguous));
    }
    img.delete(photos[1]);
    img.delete(photos[3]);
    img.into_mbr_disk(4 << 20)
}

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn read_all(src: &SharedSource) -> Vec<u8> {
    let mut v = vec![0u8; src.len() as usize];
    for (i, c) in v.chunks_mut(1 << 20).enumerate() {
        src.read_at(i as u64 * (1 << 20), c).unwrap();
    }
    v
}

/// The guest equals `want`, plus only zeros where a format rounds the size up.
fn assert_guest(src: &SharedSource, want: &[u8], what: &str) {
    let got = read_all(src);
    assert!(got.len() >= want.len(), "{what}: guest is {} bytes, want {}", got.len(), want.len());
    assert!(got[..want.len()] == *want, "{what}: guest bytes differ");
    assert!(got[want.len()..].iter().all(|&b| b == 0), "{what}: padding isn't zeros");
}

fn qemu(args: &[&str]) {
    let out = Command::new("qemu-img").args(args).output().unwrap();
    assert!(out.status.success(), "qemu-img {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn opened(p: &Path) -> foundling_container::Opened {
    open(p, &OpenOptions::default()).unwrap_or_else(|e| panic!("{}: {e}", p.display())).expect("a container")
}

#[test]
fn qemu_formats_read_back_exactly() {
    if !have("qemu-img") {
        return;
    }
    let dir = tmp();
    let raw = dir.path().join("card.img");
    let data = card();
    std::fs::write(&raw, &data).unwrap();
    let raw_s = raw.to_str().unwrap();
    let cases: &[(&str, &[&str], Format)] = &[
        ("vpc", &["-o", "subformat=dynamic"], Format::Vhd),
        ("vpc", &["-o", "subformat=fixed"], Format::Vhd),
        ("vpc", &["-o", "subformat=dynamic,force_size=on"], Format::Vhd),
        ("vhdx", &["-o", "subformat=dynamic"], Format::Vhdx),
        ("vhdx", &["-o", "subformat=fixed"], Format::Vhdx),
        ("vhdx", &["-o", "subformat=dynamic,block_size=1M,log_size=1M"], Format::Vhdx),
        ("vmdk", &["-o", "subformat=monolithicSparse"], Format::Vmdk),
        ("vmdk", &["-o", "subformat=monolithicFlat"], Format::Vmdk),
        ("vmdk", &["-o", "subformat=twoGbMaxExtentSparse"], Format::Vmdk),
        ("vmdk", &["-o", "subformat=twoGbMaxExtentFlat"], Format::Vmdk),
        ("vmdk", &["-o", "subformat=streamOptimized"], Format::Vmdk),
        ("qcow2", &["-o", "compat=0.10"], Format::Qcow2),
        ("qcow2", &["-o", "compat=1.1,cluster_size=4096"], Format::Qcow2),
        ("qcow2", &["-c"], Format::Qcow2),
        ("qcow2", &["-c", "-o", "compression_type=zstd"], Format::Qcow2),
        ("qcow2", &["-o", "extended_l2=on"], Format::Qcow2),
        ("qcow2", &["-c", "-o", "extended_l2=on,cluster_size=128k"], Format::Qcow2),
        ("vdi", &["-o", "static=off"], Format::Vdi),
        ("vdi", &["-o", "static=on"], Format::Vdi),
        ("qed", &[], Format::Qed),
        ("qed", &["-o", "cluster_size=4096"], Format::Qed),
        ("qcow", &[], Format::Qcow),
        ("parallels", &[], Format::Parallels),
        ("parallels", &["-o", "cluster_size=64k"], Format::Parallels),
    ];
    for (i, (fmt, opts, want)) in cases.iter().enumerate() {
        let out = dir.path().join(format!("c{i}.{fmt}"));
        let mut args = vec!["convert", "-f", "raw", "-O", fmt];
        args.extend_from_slice(opts);
        args.extend_from_slice(&[raw_s, out.to_str().unwrap()]);
        qemu(&args);
        let what = format!("{fmt} {opts:?}");
        let o = opened(&out);
        assert_eq!(o.info.format, *want, "{what}");
        assert_guest(&o.source, &data, &what);
        // The never-written end of the card is a hole in the sparse ones.
        let end = o.source.len() - (1 << 20);
        let z = o.source.known_zeros(end, 1 << 20);
        eprintln!("{what}: {} ({} files); last MiB known zeros: {z}", o.info.summary(), o.info.files.len());
    }
}

#[test]
fn backing_chains_are_followed_next_to_the_child() {
    if !have("qemu-img") {
        return;
    }
    let dir = tmp();
    let base_raw = dir.path().join("base.img");
    let data = card();
    std::fs::write(&base_raw, &data).unwrap();
    let mut changed = data.clone();
    changed[5 << 20..(5 << 20) + 70_000].fill(0x5A);
    let child_raw = dir.path().join("child.img");
    std::fs::write(&child_raw, &changed).unwrap();
    for fmt in ["qcow2", "vmdk", "qed", "qcow"] {
        let base = dir.path().join(format!("base.{fmt}"));
        let child = dir.path().join(format!("child.{fmt}"));
        qemu(&["convert", "-f", "raw", "-O", fmt, base_raw.to_str().unwrap(), base.to_str().unwrap()]);
        // Only what differs goes into the child; the rest comes from base.
        qemu(&[
            "convert",
            "-f",
            "raw",
            "-O",
            fmt,
            "-B",
            &format!("base.{fmt}"),
            "-F",
            fmt,
            child_raw.to_str().unwrap(),
            child.to_str().unwrap(),
        ]);
        let child_len = std::fs::metadata(&child).unwrap().len();
        let o = opened(&child);
        assert_guest(&o.source, &changed, fmt);
        assert!(o.info.chain.len() == 2, "{fmt}: {:?}", o.info.chain);
        eprintln!("{fmt} chain ({child_len} bytes child): {:?}", o.info.chain);
        // Without the parent: a plain message naming it.
        let moved = dir.path().join(format!("moved.{fmt}"));
        std::fs::rename(&base, &moved).unwrap();
        let e = open(&child, &OpenOptions::default()).unwrap_err();
        assert!(matches!(e, Error::Missing { .. }), "{fmt}: {e}");
        assert!(e.to_string().contains(&format!("base.{fmt}")), "{e}");
        std::fs::rename(&moved, &base).unwrap();
    }
    // A raw backing file.
    let child = dir.path().join("over-raw.qcow2");
    qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "qcow2",
        "-B",
        "base.img",
        "-F",
        "raw",
        child_raw.to_str().unwrap(),
        child.to_str().unwrap(),
    ]);
    assert_guest(&opened(&child).source, &changed, "qcow2 over raw");
}

#[test]
fn companion_files_pass_the_check() {
    if !have("qemu-img") {
        return;
    }
    let dir = tmp();
    let raw = dir.path().join("card.img");
    std::fs::write(&raw, card()).unwrap();
    let vmdk = dir.path().join("split.vmdk");
    qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=twoGbMaxExtentSparse",
        raw.to_str().unwrap(),
        vmdk.to_str().unwrap(),
    ]);
    let refuse = |p: &Path| -> Result<(), String> { Err(format!("not {}", p.display())) };
    let e = open(&vmdk, &OpenOptions { check: Some(&refuse) }).unwrap_err();
    assert!(matches!(e, Error::NotAllowed(_)), "{e}");
}

#[test]
fn split_raw_finds_its_pieces() {
    if !have("split") {
        return;
    }
    let dir = tmp();
    let raw = dir.path().join("card.img");
    let data = card();
    std::fs::write(&raw, &data).unwrap();
    let prefix = dir.path().join("card.img.");
    let out = Command::new("split").args(["-b", "7340032", "-d", "-a", "3"]).arg(&raw).arg(&prefix).output().unwrap();
    assert!(out.status.success());
    let o = opened(&dir.path().join("card.img.000"));
    assert_eq!(o.info.format, Format::SplitRaw);
    assert_eq!(o.info.files.len(), 4);
    assert_guest(&o.source, &data, "split");
    // Reads across a piece boundary.
    let mut b = vec![0u8; 4096];
    o.source.read_at((7 << 20) - 2048, &mut b).unwrap();
    assert_eq!(b, data[(7 << 20) - 2048..(7 << 20) + 2048]);
}

#[test]
fn ewfacquire_images_read_back_exactly() {
    if !have("ewfacquire") {
        return;
    }
    let dir = tmp();
    let raw = dir.path().join("card.img");
    let data = card();
    std::fs::write(&raw, &data).unwrap();
    for (i, args) in [
        &["-f", "encase6", "-c", "deflate:fast"][..],
        &["-f", "encase6", "-c", "none", "-S", "4M"][..],
        &["-f", "encase5", "-c", "deflate:best", "-S", "8M"][..],
        &["-f", "smart", "-c", "deflate:fast"][..],
        &["-f", "ftk", "-c", "empty-block"][..],
        &["-f", "encase7-v2", "-c", "deflate:fast"][..],
        &["-f", "encase7-v2", "-c", "none", "-S", "6M"][..],
        &["-f", "linen6", "-b", "128", "-c", "deflate:fast"][..],
    ]
    .iter()
    .enumerate()
    {
        let target = dir.path().join(format!("e{i}"));
        let out = Command::new("ewfacquire").arg("-u").arg("-t").arg(&target).args(*args).arg(&raw).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let first = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_stem() == target.file_name()
                    && p.extension().is_some_and(|x| matches!(x.to_str(), Some("E01" | "Ex01" | "s01")))
            })
            .unwrap_or_else(|| panic!("{args:?}: no first segment"));
        let o = opened(&first);
        assert_eq!(o.info.format, Format::Ewf);
        assert_guest(&o.source, &data, &format!("{args:?}"));
        eprintln!("{args:?}: {} in {} files", o.info.summary(), o.info.files.len());
    }
}

#[test]
fn damaged_containers_fail_cleanly() {
    if !have("qemu-img") {
        return;
    }
    let dir = tmp();
    let raw = dir.path().join("card.img");
    let data = card();
    std::fs::write(&raw, &data).unwrap();
    for (fmt, opts) in [("qcow2", "-c"), ("vpc", ""), ("vmdk", ""), ("vhdx", ""), ("vdi", "")] {
        let out = dir.path().join(format!("d.{fmt}"));
        let mut args = vec!["convert", "-f", "raw", "-O", fmt];
        if !opts.is_empty() {
            args.push(opts);
        }
        args.extend_from_slice(&[raw.to_str().unwrap(), out.to_str().unwrap()]);
        qemu(&args);
        let full = std::fs::read(&out).unwrap();
        // Cut short: either it won't open (a clear message), or the missing
        // part reads as an error, never as made-up data or a panic.
        for keep in [full.len() / 2, full.len() - 4096, 700] {
            let cut = dir.path().join(format!("cut-{keep}.{fmt}"));
            std::fs::write(&cut, &full[..keep]).unwrap();
            match open(&cut, &OpenOptions::default()) {
                Err(e) => eprintln!("{fmt} cut at {keep}: {e}"),
                Ok(None) => eprintln!("{fmt} cut at {keep}: no longer recognised"),
                Ok(Some(o)) => {
                    let mut failed = 0u64;
                    let mut buf = vec![0u8; 65536];
                    for i in 0..o.source.len() / 65536 {
                        let off = i * 65536;
                        match o.source.read_at(off, &mut buf) {
                            Ok(()) => {
                                if (off as usize) < data.len() {
                                    assert_eq!(
                                        buf[..],
                                        data[off as usize..off as usize + 65536],
                                        "{fmt} cut {keep} @ {off}"
                                    );
                                }
                            }
                            Err(_) => failed += 1,
                        }
                    }
                    eprintln!("{fmt} cut at {keep}: {failed} of {} chunks unreadable", o.source.len() / 65536);
                }
            }
        }
        // Scribbled over: tables full of garbage.
        let mut bad = full.clone();
        let n = bad.len();
        for (i, b) in bad.iter_mut().enumerate().skip(512).take(n.min(256 * 1024) - 512) {
            *b = (i * 7919 % 251) as u8;
        }
        let p = dir.path().join(format!("garbage.{fmt}"));
        std::fs::write(&p, &bad).unwrap();
        match open(&p, &OpenOptions::default()) {
            Err(e) => eprintln!("{fmt} scribbled: {e}"),
            Ok(None) => eprintln!("{fmt} scribbled: not recognised"),
            Ok(Some(o)) => {
                let mut buf = vec![0u8; 1 << 20];
                let errs = (0..o.source.len() >> 20).filter(|i| o.source.read_at(i << 20, &mut buf).is_err()).count();
                eprintln!("{fmt} scribbled: opened, {errs} MiB unreadable");
            }
        }
    }
}

/// The ewfprobe samples: every one holds the same 3 MiB disk.
#[test]
fn public_samples_match_their_manifest() {
    use sha2::{Digest, Sha256};
    let Some(dir) = std::env::var_os("FOUNDLING_CONTAINER_SAMPLES").map(PathBuf::from) else {
        eprintln!("skipping: set FOUNDLING_CONTAINER_SAMPLES to a folder with the ewfprobe samples");
        return;
    };
    let want = "770be732aafc4962c6940a2076c35471419621d9d6ca57cda60cbd6e82a8b36f";
    let mut seen = 0;
    for name in [
        "dmg-udro.dmg",
        "dmg-ufbi.dmg",
        "dmg-udzo.dmg",
        "dmg-udbz.dmg",
        "dmg-udco.dmg",
        "dmg-ulfo.dmg",
        "dmg-ulmo.dmg",
        "dmg-sparse.sparseimage",
        "dmg-sparsebundle.sparsebundle",
        "ex01-fast.Ex01",
        "ex01-none.Ex01",
        "ftk-e01.E01",
        "ftk-smart.s01",
        "smart-fast.s01",
        "smart-split.s01",
        "ftk-smart-split.s01",
        "aff-none.aff",
        "aff-zlib.aff",
        "aff-lzma.aff",
        "ftk-aff.aff",
        "aff-afd.afd",
        "ftk-aff-split.afd",
        "aff-afm.afm",
        "aff-afm-split.afm",
    ] {
        let p = dir.join(name);
        if !p.exists() {
            eprintln!("sample {name} missing");
            continue;
        }
        let o = opened(&p);
        let got: String = Sha256::digest(read_all(&o.source)).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want, "{name}: {}", o.info.summary());
        eprintln!("{name}: {} matches", o.info.summary());
        seen += 1;
    }
    eprintln!("{seen} samples checked");
}

/// The ewfprobe corpus's virtual disks (`virtual/manifest.json`, unpacked
/// with `gunzip -k`): disks made by Windows (diskpart), qemu-img and by
/// hand from the specifications, each with the SHA-256 of its guest disk.
#[test]
fn public_virtual_disks_match_their_manifest() {
    use sha2::{Digest, Sha256};
    let Some(dir) = std::env::var_os("FOUNDLING_CONTAINER_SAMPLES").map(PathBuf::from) else {
        eprintln!("skipping: set FOUNDLING_CONTAINER_SAMPLES to a folder with the ewfprobe samples");
        return;
    };
    let Ok(text) = std::fs::read_to_string(dir.join("virtual/manifest.json")) else {
        eprintln!("skipping: no virtual/manifest.json");
        return;
    };
    let m: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut checked = 0;
    for c in m["cases"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let p = dir.join("virtual").join(c["folder"].as_str().unwrap()).join(c["open"].as_str().unwrap());
        if !p.exists() {
            eprintln!("{name}: not unpacked");
            continue;
        }
        let r = open(&p, &OpenOptions::default());
        if let Some(why) = c["refused"].as_str() {
            let e = r.err().unwrap_or_else(|| panic!("{name}: should be refused ({why})"));
            eprintln!("{name}: refused: {e}");
            checked += 1;
            continue;
        }
        let o = r.unwrap_or_else(|e| panic!("{name}: {e}")).expect("a container");
        assert_eq!(o.source.len(), c["size"].as_u64().unwrap(), "{name}");
        let got: String = Sha256::digest(read_all(&o.source)).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, c["sha256"].as_str().unwrap(), "{name}: {}", o.info.summary());
        eprintln!("{name}: {} matches ({:?}; notes {:?})", o.info.summary(), o.info.chain, o.info.notes);
        checked += 1;
    }
    eprintln!("{checked} virtual disks checked");
}

/// The ewfprobe AFF4 samples, each with the MD5 of the bytes written into it.
#[test]
fn public_aff4_samples_read_back() {
    use md5::{Digest, Md5};
    let Some(dir) = std::env::var_os("FOUNDLING_CONTAINER_SAMPLES").map(PathBuf::from) else {
        eprintln!("skipping: set FOUNDLING_CONTAINER_SAMPLES to a folder with the ewfprobe samples");
        return;
    };
    let known = "8dd04764855150cb5ac7f36dd584571d";
    for (name, want) in [
        ("pyaff4-stored.aff4", known),
        ("pyaff4-snappy.aff4", known),
        ("pyaff4-zlib.aff4", known),
        ("pyaff4-lz4.aff4", known),
        ("aff4-lz4-raw.aff4", known),
        ("aff4-deflate-zlibstream.aff4", known),
        ("aff4-deflate-raw.aff4", known),
        ("aff4-snappy-always.aff4", "86d00d95efee2c565dd9f793b55a2d93"),
        ("aff4-gap-unknown.aff4", "7bf5585b15b110e0eca6947dd5292494"),
    ] {
        let p = dir.join(name);
        if !p.exists() {
            eprintln!("sample {name} missing");
            continue;
        }
        let o = opened(&p);
        let got: String = Md5::digest(read_all(&o.source)).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want, "{name}: {}", o.info.summary());
        eprintln!("{name}: {} matches", o.info.summary());
    }
    for name in ["aff4-overlapping-map.aff4", "aff4-striped_1.aff4"] {
        let p = dir.join(name);
        if p.exists() {
            let e = open(&p, &OpenOptions::default()).err().unwrap_or_else(|| panic!("{name} should be refused"));
            eprintln!("{name}: refused: {e}");
        }
    }
}
