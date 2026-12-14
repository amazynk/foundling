//! Cross-checks against Mac volumes made by macOS itself: the HFS+ and HFSX
//! images of go-hfsplus's test data (MIT, `testdata/images` at
//! <https://github.com/netztronaut/go-hfsplus>, revision ea6cd1ea), each with
//! a golden listing made on the Mac (path, type, mode, owner, links, id,
//! size, modification time, SHA-256). They're 16 MiB each unpacked, so they
//! aren't kept here: point `FOUNDLING_HFS_SAMPLES` at a folder holding the
//! unpacked `*.img` files and their `*.golden` listings. Without it these
//! tests do nothing.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use foundling_block::{FileSource, SharedSource};
use foundling_core::{Origin, restore_to};
use foundling_engine::{DiscoverOptions, FsKind, ScanOptions, discover, open, scan};

fn sample(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("FOUNDLING_HFS_SAMPLES")?).join(name);
    p.is_file().then_some(p)
}

/// SHA-256 (FIPS 180-4), enough for checking restored files.
fn sha256(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend(((data.len() as u64) * 8).to_be_bytes());
    for c in m.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([c[4 * i], c[4 * i + 1], c[4 * i + 2], c[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Check every file of the golden listing: listed live, same size, same
/// modification time, same bytes. Returns what didn't match.
fn compare(image: &str) -> Option<Vec<String>> {
    let img = sample(&format!("{image}.img"))?;
    let golden = std::fs::read_to_string(sample(&format!("{image}.golden"))?).unwrap();
    let src: SharedSource = Arc::new(FileSource::open(&img).unwrap());
    let d = discover(&src, DiscoverOptions { deep: false });
    let c = d.volumes.iter().find(|v| v.fs == FsKind::HfsPlus).unwrap_or_else(|| panic!("{image}: {:?}", d.volumes));
    let vol = open(&src, c).unwrap();
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let mut bad = Vec::new();
    let mut checked = 0;
    for line in golden.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 10 || f[1] != "f" {
            continue;
        }
        let (path, size, mtime, sha) = (f[0], f[7].parse::<u64>().unwrap(), f[8].parse::<i64>().unwrap(), f[9]);
        // macOS lists names decomposed, as stored; Foundling composes them.
        let path = foundling_hfs::compose(path);
        let path = path.as_str();
        let Some(e) = l.entries.iter().find(|e| l.path(e.id).join("/") == path) else {
            bad.push(format!("{path}: not listed"));
            continue;
        };
        checked += 1;
        if e.origin != Origin::Live {
            bad.push(format!("{path}: {:?}", e.origin));
        }
        if e.size != size {
            bad.push(format!("{path}: size {} != {size}", e.size));
        }
        let m = e.modified.unwrap();
        let days = days_from_civil(i64::from(m.year), u32::from(m.month), u32::from(m.day));
        let secs = days * 86_400 + i64::from(m.hour) * 3600 + i64::from(m.minute) * 60 + i64::from(m.second);
        if secs != mtime {
            bad.push(format!("{path}: mtime {secs} != {mtime}"));
        }
        let mut out = Vec::new();
        match restore_to(&**vol.source(), e, &mut out) {
            Ok(_) if sha256(&out) == sha => {}
            Ok(_) => bad.push(format!("{path}: content differs ({:?})", e.evidence)),
            Err(err) => bad.push(format!("{path}: {err}")),
        }
    }
    eprintln!("{image}: {checked} files checked, {} problems", bad.len());
    Some(bad)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Files Foundling knowingly can't restore: LZFSE compression.
fn expected(bad: Vec<String>) -> Vec<String> {
    bad.into_iter().filter(|b| !b.contains("LZFSE")).collect()
}

#[test]
fn sha256_works() {
    assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

#[test]
fn macos_made_hfs_plus() {
    if let Some(bad) = compare("jhfsplus-gpt") {
        assert!(expected(bad.clone()).is_empty(), "{bad:#?}");
    }
}

#[test]
fn macos_made_hfsx() {
    if let Some(bad) = compare("jhfsx-gpt") {
        assert!(expected(bad.clone()).is_empty(), "{bad:#?}");
    }
}

#[test]
fn macos_made_dirty_journal() {
    if let Some(bad) = compare("dirty-jhfsplus-apm") {
        assert!(expected(bad.clone()).is_empty(), "{bad:#?}");
    }
}
