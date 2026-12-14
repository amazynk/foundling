//! LUKS volumes made by the real `cryptsetup`, root-free: a testkit FAT
//! image is encrypted in place by `cryptsetup reencrypt --encrypt`
//! (offline, so cryptsetup's own code writes the ciphertext), and LUKS1 by
//! converting such a LUKS2 volume with `cryptsetup convert`. Foundling must
//! decrypt it back byte for byte. Skips itself without cryptsetup.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, SharedSource};
use foundling_crypt::{Scheme, UnlockError, probe};
use foundling_testkit::fat::{FatImage, FatKind, Layout};

const PASS: &str = "correct horse battery staple";

fn have_cryptsetup() -> bool {
    Command::new("cryptsetup").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn plain_image() -> Vec<u8> {
    let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "SECRET");
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 31 % 251) as u8).collect();
    let f = img.add_file(img.root(), "tax return.pdf", &data, Layout::Contiguous);
    img.delete(f);
    img.into_bytes()
}

/// Encrypt `plain` with cryptsetup into `dir/name`; `convert` turns the
/// result into LUKS1.
fn encrypt(dir: &Path, name: &str, plain: &[u8], args: &[&str], luks1: bool) -> std::path::PathBuf {
    let img = dir.join(name);
    let mut padded = plain.to_vec();
    padded.resize(plain.len() + (16 << 20), 0);
    std::fs::write(&img, &padded).unwrap();
    let key = dir.join("key");
    std::fs::write(&key, PASS).unwrap();
    let run = |a: &[&str]| {
        let o = Command::new("cryptsetup").args(a).output().unwrap();
        assert!(o.status.success(), "cryptsetup {a:?}: {}", String::from_utf8_lossy(&o.stderr));
    };
    let (img_s, key_s) = (img.to_str().unwrap(), key.to_str().unwrap());
    let mut a = vec!["reencrypt", "--disable-locks", "--encrypt", "--batch-mode", "--reduce-device-size", "16M"];
    a.extend_from_slice(&["--key-file", key_s]);
    a.extend_from_slice(args);
    a.push(img_s);
    run(&a);
    if luks1 {
        run(&["convert", "--disable-locks", "--batch-mode", "--type", "luks1", img_s]);
    }
    img
}

#[test]
fn luks_volumes_made_by_cryptsetup_decrypt_exactly() {
    if !have_cryptsetup() {
        eprintln!("cryptsetup not installed; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plain = plain_image();
    let argon = ["--pbkdf-memory", "1024", "--pbkdf-force-iterations", "4", "--pbkdf-parallel", "1"];
    let cases: Vec<(&str, Vec<&str>, bool, Scheme)> = vec![
        ("argon2id-xts", [&["--type", "luks2", "--pbkdf", "argon2id"][..], &argon].concat(), false, Scheme::Luks2),
        (
            "argon2i-cbc-plain64",
            [
                &["--type", "luks2", "--pbkdf", "argon2i", "--cipher", "aes-cbc-plain64", "--key-size", "256"][..],
                &argon,
            ]
            .concat(),
            false,
            Scheme::Luks2,
        ),
        (
            "pbkdf2-sha512-xts512-4k",
            vec![
                "--type",
                "luks2",
                "--pbkdf",
                "pbkdf2",
                "--hash",
                "sha512",
                "--iter-time",
                "10",
                "--key-size",
                "512",
                "--sector-size",
                "4096",
            ],
            false,
            Scheme::Luks2,
        ),
        (
            "pbkdf2-essiv",
            vec![
                "--type",
                "luks2",
                "--pbkdf",
                "pbkdf2",
                "--iter-time",
                "10",
                "--cipher",
                "aes-cbc-essiv:sha256",
                "--key-size",
                "256",
            ],
            false,
            Scheme::Luks2,
        ),
        (
            "luks1-sha1-essiv",
            vec![
                "--type",
                "luks2",
                "--pbkdf",
                "pbkdf2",
                "--hash",
                "sha1",
                "--iter-time",
                "10",
                "--cipher",
                "aes-cbc-essiv:sha256",
                "--key-size",
                "256",
            ],
            true,
            Scheme::Luks1,
        ),
        ("luks1-xts", vec!["--type", "luks2", "--pbkdf", "pbkdf2", "--iter-time", "10"], true, Scheme::Luks1),
    ];
    // cryptsetup won't put 4096-byte sectors under a 512-byte FAT, so that
    // case gets plain bytes.
    let noise: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    for (name, args, luks1, scheme) in cases {
        let plain = if args.contains(&"4096") { &noise } else { &plain };
        let path = encrypt(dir.path(), name, plain, &args, luks1);
        let src: SharedSource = Arc::new(FileSource::open(&path).unwrap());
        let l = probe(&*src, 0).unwrap_or_else(|| panic!("{name}: not recognised"));
        assert_eq!(l.scheme, scheme, "{name}");
        assert_eq!(l.unsupported, None, "{name}");
        assert_eq!(l.unlock(src.clone(), Some("wrong horse")).unwrap_err(), UnlockError::WrongKey, "{name}");
        assert_eq!(l.unlock(src.clone(), None).unwrap_err(), UnlockError::NeedsKey, "{name}");
        // A trailing newline (piped in) is forgiven, as cryptsetup does.
        let d = l.unlock(src.clone(), Some(&format!("{PASS}\n"))).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let mut got = vec![0u8; plain.len()];
        d.read_at(0, &mut got).unwrap();
        assert!(got == *plain, "{name}: decrypted data differs");
        assert_eq!(l.data_offset(), 8 << 20, "{name}");
        // The ciphertext really is ciphertext.
        let mut raw = vec![0u8; 4096];
        src.read_at(l.data_offset(), &mut raw).unwrap();
        assert_ne!(&raw[..], &plain[..4096], "{name}");
    }
}

/// The second LUKS2 header takes over when the first is destroyed.
#[test]
fn luks2_falls_back_to_its_second_header() {
    if !have_cryptsetup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plain = plain_image();
    let path =
        encrypt(dir.path(), "two", &plain, &["--type", "luks2", "--pbkdf", "pbkdf2", "--iter-time", "10"], false);
    let mut bytes = std::fs::read(&path).unwrap();
    // Break the first header's JSON (its checksum no longer matches).
    bytes[4096 + 10] ^= 0x55;
    std::fs::write(&path, &bytes).unwrap();
    let src: SharedSource = Arc::new(FileSource::open(&path).unwrap());
    let l = probe(&*src, 0).unwrap();
    assert!(l.notes.iter().any(|n| n.contains("second copy")), "{:?}", l.notes);
    let d = l.unlock(src.clone(), Some(PASS)).unwrap();
    let mut got = vec![0u8; 4096];
    d.read_at(0, &mut got).unwrap();
    assert_eq!(&got[..], &plain[..4096]);
}
