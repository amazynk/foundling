//! Real BitLocker volumes made by Windows, from cryptsetup's test suite
//! (`tests/bitlk-images.tar.xz`, GPL-2.0-or-later; see `data/bitlk/README.md`).
//! Each image is 100-128 MiB but only a few KiB are not zero, so only those
//! runs are kept (`*.sparse.gz`). `images.conf` is cryptsetup's own list of
//! keys, file-system UUIDs and SHA-256 sums of the whole decrypted device
//! as cryptsetup's dm-crypt mapping shows it: the decrypted view here must
//! match it byte for byte.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};
use foundling_crypt::{RecoveryKeyError, Scheme, UnlockError, probe};
use sha2::{Digest, Sha256};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/bitlk");

/// Non-zero runs over a zero background.
#[derive(Debug)]
struct Sparse {
    len: u64,
    runs: Vec<(u64, Vec<u8>)>,
}

impl Sparse {
    fn load(name: &str) -> Self {
        let f = std::fs::File::open(format!("{DIR}/{name}.sparse.gz")).unwrap();
        let mut b = Vec::new();
        flate2::read::GzDecoder::new(f).read_to_end(&mut b).unwrap();
        assert_eq!(&b[..8], b"FSPARSE1");
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
        let mut runs = Vec::new();
        let mut p = 16;
        while p < b.len() {
            let off = u64::from_le_bytes(b[p..p + 8].try_into().unwrap());
            let n = u32::from_le_bytes(b[p + 8..p + 12].try_into().unwrap()) as usize;
            runs.push((off, b[p + 12..p + 12 + n].to_vec()));
            p += 12 + n;
        }
        Self { len, runs }
    }

    fn poke(&mut self, at: u64, data: &[u8]) {
        for (o, r) in &mut self.runs {
            for (i, &d) in data.iter().enumerate() {
                let a = at + i as u64;
                if a >= *o && a < *o + r.len() as u64 {
                    r[(a - *o) as usize] = d;
                }
            }
        }
    }
}

impl BlockSource for Sparse {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        buf.fill(0);
        let end = offset + buf.len() as u64;
        for (o, r) in &self.runs {
            let (a, b) = (offset.max(*o), end.min(*o + r.len() as u64));
            if a < b {
                buf[(a - offset) as usize..(b - offset) as usize]
                    .copy_from_slice(&r[(a - o) as usize..(b - o) as usize]);
            }
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "sparse fixture".into()
    }
}

struct Conf {
    name: String,
    kv: Vec<(String, String)>,
}

impl Conf {
    fn get(&self, k: &str) -> &str {
        self.kv.iter().find(|(a, _)| a == k).map_or("", |(_, v)| v.as_str())
    }
}

fn confs() -> Vec<Conf> {
    let text = std::fs::read_to_string(format!("{DIR}/images.conf")).unwrap();
    let mut out: Vec<Conf> = Vec::new();
    for line in text.lines() {
        if let Some(n) = line.strip_prefix('[') {
            out.push(Conf { name: n.trim_end_matches(']').to_string(), kv: vec![] });
        } else if let (Some(c), Some((k, v))) = (out.last_mut(), line.split_once('=')) {
            c.kv.push((k.to_string(), v.to_string()));
        }
    }
    out.retain(|c| std::path::Path::new(&format!("{DIR}/{}.sparse.gz", c.name)).exists());
    out
}

fn sha_all(d: &dyn BlockSource) -> String {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut pos = 0;
    while pos < d.len() {
        let n = (d.len() - pos).min(buf.len() as u64) as usize;
        d.read_at(pos, &mut buf[..n]).unwrap();
        h.update(&buf[..n]);
        pos += n as u64;
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The file system's own UUID, as `blkid` prints it.
fn fs_uuid(d: &dyn BlockSource) -> String {
    let mut b = [0u8; 512];
    d.read_at(0, &mut b).unwrap();
    if &b[3..11] == b"NTFS    " {
        format!("{:016X}", u64::from_le_bytes(b[0x48..0x50].try_into().unwrap()))
    } else {
        // FAT32 keeps the volume ID at 0x43, FAT12/16 at 0x27.
        let at = if &b[0x52..0x57] == b"FAT32" { 0x43 } else { 0x27 };
        let id = u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        format!("{:04X}-{:04X}", id >> 16, id & 0xFFFF)
    }
}

fn source(name: &str) -> SharedSource {
    Arc::new(Sparse::load(name))
}

#[test]
fn every_real_image_unlocks_and_matches_cryptsetup() {
    let all = confs();
    assert!(all.len() >= 17, "{} fixtures", all.len());
    let mut checked_sha = 0;
    for c in &all {
        let name = &c.name;
        let src = source(name);
        let l = probe(&*src, 0).unwrap_or_else(|| panic!("{name}: not recognised"));
        let togo = name.contains("togo");
        assert_eq!(l.scheme, if togo { Scheme::BitLockerToGo } else { Scheme::BitLocker }, "{name}");
        if name.contains("eow") || name.contains("partially") {
            let why = l.unsupported.clone().unwrap_or_default();
            assert!(!why.is_empty(), "{name}");
            assert!(matches!(l.unlock(src.clone(), Some(c.get("RP"))), Err(UnlockError::Unsupported(_))), "{name}");
            continue;
        }
        assert_eq!(l.unsupported, None, "{name}");
        let (rp, pw) = (c.get("RP"), c.get("PW"));
        let d = if name.contains("clearkey") {
            assert!(l.opens_without_key(), "{name}");
            l.unlock(src.clone(), None).unwrap_or_else(|e| panic!("{name}: {e:?}"))
        } else {
            assert!(l.protectors.recovery_key, "{name}");
            assert_eq!(l.unlock(src.clone(), None).unwrap_err(), UnlockError::NeedsKey, "{name}");
            l.unlock(src.clone(), Some(rp)).unwrap_or_else(|e| panic!("{name} recovery key: {e:?}"))
        };
        let uuid = c.get("UUID");
        if !uuid.is_empty() {
            assert_eq!(fs_uuid(&*d), uuid, "{name}");
        }
        let want = c.get("SHA256SUM");
        if !want.is_empty() {
            assert_eq!(sha_all(&*d), want, "{name}: decrypted device differs from cryptsetup's");
            checked_sha += 1;
        }
        let mut first = vec![0u8; 8192];
        d.read_at(0, &mut first).unwrap();
        // The password (Unicode too) and a second recovery key open it the same way.
        for other in [pw, c.get("RP2")].into_iter().filter(|s| !s.is_empty()) {
            let d2 = l.unlock(src.clone(), Some(other)).unwrap_or_else(|e| panic!("{name} {other:?}: {e:?}"));
            let mut b = vec![0u8; 8192];
            d2.read_at(0, &mut b).unwrap();
            assert_eq!(b, first, "{name}");
        }
    }
    assert!(checked_sha >= 13, "{checked_sha} images checked against cryptsetup's SHA-256");
}

#[test]
fn wrong_keys_and_typos_say_so() {
    let c = confs().into_iter().find(|c| c.name == "bitlk-aes-xts-128").unwrap();
    let src = source(&c.name);
    let l = probe(&*src, 0).unwrap();
    assert_eq!(l.label.as_deref(), Some("DESKTOP-NPM7RCA H: 7/4/2019"));
    // Another volume's (valid) recovery key.
    let other = "404558-436711-420860-678557-638220-018909-039941-695321";
    assert_eq!(l.unlock(src.clone(), Some(other)).unwrap_err(), UnlockError::WrongKey);
    assert_eq!(l.unlock(src.clone(), Some("not the password")).unwrap_err(), UnlockError::WrongKey);
    let typo = c.get("RP").replacen('3', "4", 1);
    assert!(matches!(
        l.unlock(src.clone(), Some(&typo)).unwrap_err(),
        UnlockError::RecoveryKey(RecoveryKeyError::Group { .. })
    ));
    // Without dashes, with spaces, with a newline: all fine.
    let rp = c.get("RP");
    for v in [rp.replace('-', ""), rp.replace('-', " "), format!("{rp}\n")] {
        assert!(l.unlock(src.clone(), Some(&v)).is_ok(), "{v:?}");
    }
}

#[test]
fn a_damaged_metadata_copy_falls_back_to_the_next() {
    let c = confs().into_iter().find(|c| c.name == "bitlk-aes-xts-128").unwrap();
    let mut s = Sparse::load(&c.name);
    let mut hdr = [0u8; 512];
    s.read_at(0, &mut hdr).unwrap();
    let first = u64::from_le_bytes(hdr[0xb0..0xb8].try_into().unwrap());
    s.poke(first + 200, &[0xFF; 16]);
    let src: SharedSource = Arc::new(s);
    let l = probe(&*src, 0).unwrap();
    assert!(l.notes.iter().any(|n| n.contains("1 of the 3")), "{:?}", l.notes);
    let d = l.unlock(src.clone(), Some(c.get("PW"))).unwrap();
    assert_eq!(fs_uuid(&*d), c.get("UUID"));
}

/// On dfVFS's Windows-made `bdetogo.raw` (Windows 7) no copy's CRC-32
/// matches: the copies are used anyway (the keys' AES-CCM tags still
/// guard them).
#[test]
fn metadata_without_a_validation_block_is_accepted() {
    let c = confs().into_iter().find(|c| c.name == "bitlk-togo-aes-xts-128").unwrap();
    let mut s = Sparse::load(&c.name);
    let mut hdr = [0u8; 512];
    s.read_at(0, &mut hdr).unwrap();
    for k in 0..3 {
        let at = 0x1b8 + 8 * k;
        let copy = u64::from_le_bytes(hdr[at..at + 8].try_into().unwrap());
        let mut b = [0u8; 16];
        s.read_at(copy, &mut b).unwrap();
        let size = u64::from(u16::from_le_bytes([b[8], b[9]])) << 4;
        // What that stick has where the validation block would be.
        s.poke(copy + size, &[0x20, 0xFD, 0x02, 0x00, 0x8A, 0x38, 0xBC, 0x62]);
    }
    let src: SharedSource = Arc::new(s);
    let l = probe(&*src, 0).unwrap();
    assert_eq!(l.unsupported, None);
    let d = l.unlock(src.clone(), Some(c.get("PW"))).unwrap();
    assert_eq!(fs_uuid(&*d), c.get("UUID"));
}

/// Unlocking says in the log which protectors there are and what kind of
/// key was given, but never the key (or anything made from it).
#[test]
fn unlocking_never_logs_the_key() {
    foundling_testkit::logcap::install();
    let c = confs().into_iter().find(|c| c.name == "bitlk-aes-cbc-128").unwrap();
    let src = source(&c.name);
    let l = probe(&*src, 0).unwrap();
    let (rp, pw) = (c.get("RP"), c.get("PW"));
    let typo = rp.replacen('2', "3", 1);
    assert!(l.unlock(src.clone(), Some("Hippo-Bassoon-42")).is_err());
    assert!(l.unlock(src.clone(), Some(&typo)).is_err());
    l.unlock(src.clone(), Some(rp)).unwrap();
    l.unlock(src.clone(), Some(pw)).unwrap();
    let lines = foundling_testkit::logcap::lines();
    assert!(lines.iter().any(|l| l.contains("shaped like a recovery key")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.contains("trying it as a password")), "{lines:#?}");
    let groups: Vec<&str> = rp.split('-').chain(typo.split('-')).collect();
    for l in &lines {
        assert!(!l.contains(pw) && !l.contains("Hippo"), "a password reached the log: {l}");
        for g in &groups {
            assert!(!l.contains(g), "part of a recovery key reached the log: {l}");
        }
        // No key material either: no long runs of hex digits.
        let longest = l.split(|c: char| !c.is_ascii_hexdigit()).map(str::len).max().unwrap_or(0);
        assert!(longest < 24, "something like a key reached the log: {l}");
    }
}
