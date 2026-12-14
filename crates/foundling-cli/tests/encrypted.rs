//! Deleted files inside encrypted volumes come back byte for byte through
//! the real binary, and the key never shows up in its output.
//!
//! - LUKS2 and LUKS1 made by the real `cryptsetup` (root-free: an offline
//!   `reencrypt --encrypt` of a testkit image, `convert` for LUKS1). Skips
//!   itself without cryptsetup.
//! - BitLocker: a real Windows-made volume from cryptsetup's test suite
//!   (`foundling-crypt/tests/data/bitlk`), with a testkit NTFS written into
//!   it with its own keys.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use foundling_testkit::pattern;

const PASS: &str = "Tr0ub4dor & 3";

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Run `foundling recover` with `stdin` piped in and `env` set.
fn recover(img: &Path, to: &Path, args: &[&str], stdin: &str, env: Option<&str>) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_foundling"));
    cmd.arg("recover").arg(img).arg("--to").arg(to).args(args);
    cmd.args(["--what", "deleted", "--used-since", "no", "--media", "usb-stick"]);
    cmd.env_remove("FOUNDLING_KEY");
    if let Some(k) = env {
        cmd.env("FOUNDLING_KEY", k);
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn have_cryptsetup() -> bool {
    Command::new("cryptsetup").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn cryptsetup(dir: &Path, plain: Vec<u8>, args: &[&str], luks1: bool) -> PathBuf {
    let img = dir.join("encrypted.img");
    let mut padded = plain;
    padded.resize(padded.len() + (16 << 20), 0);
    std::fs::write(&img, &padded).unwrap();
    let key = dir.join("keyfile");
    std::fs::write(&key, PASS).unwrap();
    let run = |a: &[&str]| {
        let o = Command::new("cryptsetup").args(a).output().unwrap();
        assert!(o.status.success(), "cryptsetup {a:?}: {}", String::from_utf8_lossy(&o.stderr));
    };
    let (i, k) = (img.to_str().unwrap(), key.to_str().unwrap());
    let mut a = vec![
        "reencrypt",
        "--disable-locks",
        "--encrypt",
        "--batch-mode",
        "--reduce-device-size",
        "16M",
        "--key-file",
        k,
    ];
    a.extend_from_slice(args);
    a.push(i);
    run(&a);
    if luks1 {
        run(&["convert", "--disable-locks", "--batch-mode", "--type", "luks1", i]);
    }
    std::fs::remove_file(&key).unwrap();
    img
}

#[test]
fn deleted_files_come_back_from_luks2_ntfs_and_luks1_fat() {
    if !have_cryptsetup() {
        eprintln!("cryptsetup not installed; skipping");
        return;
    }
    use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};
    use foundling_testkit::ntfs::{Layout as NtfsLayout, NtfsImage};

    // LUKS2 (Argon2id) holding NTFS; the key piped into --key.
    let dir = tempfile::tempdir().unwrap();
    let mut ntfs = NtfsImage::format(16 << 20, 4096, "Laptop");
    let docs = ntfs.mkdir(ntfs.root(), "Documents");
    let thesis = pattern::bytes(11, 150_000);
    let f = ntfs.add_file(docs, "Thesis final.docx", &thesis, NtfsLayout::Contiguous);
    ntfs.delete(f);
    let argon = ["--type", "luks2", "--pbkdf", "argon2id", "--pbkdf-memory", "1024", "--pbkdf-force-iterations", "4"];
    let img = cryptsetup(dir.path(), ntfs.into_bytes(), &argon, false);

    let out = dir.path().join("wrong");
    let (ok, text) = recover(&img, &out, &["--key"], "not it\n", None);
    assert!(!ok, "{text}");
    assert!(text.contains("doesn't unlock") && text.contains("noise"), "{text}");
    assert!(!text.contains("not it"), "the key was echoed: {text}");

    let out = dir.path().join("right");
    let (ok, text) = recover(&img, &out, &["--key"], &format!("{PASS}\n"), None);
    assert!(ok, "{text}");
    assert!(!text.contains(PASS), "the key was echoed: {text}");
    let got = walk(&out).into_iter().find(|p| p.ends_with("Documents/Thesis final.docx")).expect(&text);
    assert_eq!(std::fs::read(got).unwrap(), thesis);

    // LUKS1 holding FAT32; the key from FOUNDLING_KEY.
    let dir = tempfile::tempdir().unwrap();
    let mut fat = FatImage::format(FatKind::Fat32, 34 << 20, 512, "BACKUP");
    let photo = pattern::fake_jpeg(12, 80_000);
    let p = fat.add_file(fat.root(), "Holiday.jpg", &photo, FatLayout::Contiguous);
    fat.delete(p);
    let img =
        cryptsetup(dir.path(), fat.into_bytes(), &["--type", "luks2", "--pbkdf", "pbkdf2", "--iter-time", "10"], true);
    let out = dir.path().join("out");
    let (ok, text) = recover(&img, &out, &[], "", Some(PASS));
    assert!(ok, "{text}");
    assert!(!text.contains(PASS), "{text}");
    let got = walk(&out).into_iter().find(|p| p.ends_with("Holiday.jpg")).expect(&text);
    assert_eq!(std::fs::read(got).unwrap(), photo);
}

#[test]
fn deleted_files_come_back_from_a_real_bitlocker_volume() {
    use foundling_testkit::ntfs::{Layout as NtfsLayout, NtfsImage};
    // cryptsetup's bitlk-aes-xts-128 image: made by Windows 10.
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../foundling-crypt/tests/data/bitlk");
    let rk = "235818-357951-253979-013365-241120-245575-342914-591910";
    let mut gz = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(format!("{dir}/bitlk-aes-xts-128.sparse.gz")).unwrap())
        .read_to_end(&mut gz)
        .unwrap();
    let len = u64::from_le_bytes(gz[8..16].try_into().unwrap()) as usize;
    let mut image = vec![0u8; len];
    let mut p = 16;
    while p < gz.len() {
        let off = u64::from_le_bytes(gz[p..p + 8].try_into().unwrap()) as usize;
        let n = u32::from_le_bytes(gz[p + 8..p + 12].try_into().unwrap()) as usize;
        image[off..off + n].copy_from_slice(&gz[p + 12..p + 12 + n]);
        p += 12 + n;
    }
    drop(gz);
    let src = foundling_block::MemSource::new(image.clone());
    let locked = foundling_crypt::probe(&src, 0).unwrap();
    drop(src);

    // An NTFS the size of the volume, with a deleted file and a lost one.
    let mut ntfs = NtfsImage::format(len as u64, 4096, "Windows");
    let users = ntfs.mkdir(ntfs.root(), "Users");
    let report = pattern::bytes(21, 300_000);
    let f = ntfs.add_file(users, "Budget 2026.xlsx", &report, NtfsLayout::Contiguous);
    ntfs.delete(f);
    let plain = ntfs.into_bytes();
    assert!(foundling_crypt::testing::bitlocker_fill(&locked, &mut image, &plain, Some(rk)));
    drop(plain);

    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("bitlocker.img");
    std::fs::write(&img, &image).unwrap();
    drop(image);

    // A recovery key with a typo is caught as one.
    let typo = rk.replacen("357951", "357915", 1);
    let (ok, text) = recover(&img, &tmp.path().join("typo"), &["--key"], &format!("{typo}\n"), None);
    assert!(!ok && text.contains("group 2"), "{text}");
    assert!(!text.contains("357915"), "{text}");

    // Without dashes, piped in.
    let out = tmp.path().join("out");
    let (ok, text) = recover(&img, &out, &["--key"], &format!("{}\n", rk.replace('-', "")), None);
    assert!(ok, "{text}");
    assert!(!text.contains("235818"), "the key was echoed: {text}");
    assert!(text.contains("BitLocker"), "{text}");
    let got = walk(&out).into_iter().find(|p| p.ends_with("Users/Budget 2026.xlsx")).expect(&text);
    assert_eq!(std::fs::read(got).unwrap(), report);

    // No key at all: said plainly, nothing searched.
    let (ok, text) = recover(&img, &tmp.path().join("nokey"), &[], "", None);
    assert!(!ok, "{text}");
    assert!(text.contains("--key") && text.contains("noise"), "{text}");
}

#[test]
fn deleted_files_come_back_from_veracrypt_exfat() {
    use foundling_testkit::exfat::{ExfatImage, Layout};

    let mut ex = ExfatImage::format(16 << 20, 32 * 1024, "VC");
    let dir_id = ex.mkdir(ex.root(), "Docs", 1);
    let secret_bytes = pattern::bytes(77, 128_000);
    let f = ex.add_file(dir_id, "Journal.txt", &secret_bytes, Layout::Contiguous);
    ex.delete(f);
    let plain = ex.into_bytes();

    let vc_bytes = foundling_crypt::testing::veracrypt_create(&plain, PASS, Some(1), false, false);
    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("veracrypt.hc");
    std::fs::write(&img, &vc_bytes).unwrap();
    drop(vc_bytes);

    let out = tmp.path().join("out");
    let (ok, text) = recover(&img, &out, &["--veracrypt", "--pim", "1"], "", Some(PASS));
    assert!(ok, "{text}");
    assert!(!text.contains(PASS), "password leaked: {text}");
    assert!(text.contains("VeraCrypt"), "{text}");
    let got = walk(&out).into_iter().find(|p| p.ends_with("Docs/Journal.txt")).expect(&text);
    assert_eq!(std::fs::read(got).unwrap(), secret_bytes);

    let mf = tmp.path().join("vc.scan.json");
    let scan_out = Command::new(env!("CARGO_BIN_EXE_foundling"))
        .args(["scan", "--save-scan"])
        .arg(&mf)
        .arg("--veracrypt")
        .args(["--pim", "1", "--what", "deleted", "--used-since", "no", "--media", "usb-stick", "--json"])
        .arg(&img)
        .env("FOUNDLING_KEY", PASS)
        .output()
        .unwrap();
    assert!(scan_out.status.success(), "{}", String::from_utf8_lossy(&scan_out.stderr));
    let out_mf = tmp.path().join("out_mf");
    let (ok2, text2) = recover(&img, &out_mf, &["--from-scan", mf.to_str().unwrap(), "--pim", "1"], "", Some(PASS));
    assert!(ok2, "{text2}");
    let got2 = walk(&out_mf).into_iter().find(|p| p.ends_with("Docs/Journal.txt")).expect(&text2);
    assert_eq!(std::fs::read(got2).unwrap(), secret_bytes);
}

#[test]
fn deleted_files_come_back_from_apfs_filevault() {
    let secret = b"FileVault APFS secret file content ".repeat(150);
    let rk = "ABCD-EFGH-IJKL-MNOP-QRST-UVWX";
    let raw = foundling_apfs::testing::build_filevault_container("Private.bin", &secret, PASS, rk);

    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("filevault_apfs.img");
    std::fs::write(&img, &raw).unwrap();
    drop(raw);

    let out = tmp.path().join("out");
    let (ok, text) = recover(&img, &out, &["--no-carve", "--all"], "", Some(PASS));
    assert!(ok, "{text}");
    assert!(!text.contains(PASS), "password leaked: {text}");
    assert!(text.contains("Unlocked 1 FileVault volume"), "{text}");
    let got = walk(&out).into_iter().find(|p| p.ends_with("MacData/Private.bin")).expect(&text);
    assert_eq!(std::fs::read(got).unwrap(), secret);

    let mf = tmp.path().join("fv.scan.json");
    let scan_out = Command::new(env!("CARGO_BIN_EXE_foundling"))
        .args(["scan", "--save-scan"])
        .arg(&mf)
        .args(["--no-carve", "--what", "deleted", "--used-since", "no", "--media", "usb-stick", "--json"])
        .arg(&img)
        .env("FOUNDLING_KEY", PASS)
        .output()
        .unwrap();
    assert!(scan_out.status.success(), "{}", String::from_utf8_lossy(&scan_out.stderr));
    let out_mf = tmp.path().join("out_mf");
    let (ok2, text2) = recover(&img, &out_mf, &["--from-scan", mf.to_str().unwrap(), "--all"], "", Some(PASS));
    assert!(ok2, "{text2}");
    let got2 = walk(&out_mf).into_iter().find(|p| p.ends_with("MacData/Private.bin")).expect(&text2);
    assert_eq!(std::fs::read(got2).unwrap(), secret);
}
