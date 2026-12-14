//! PPMd made by the real `7z` tool, when it's installed: 7z archives
//! coded with PPMd variant H (several orders and memory sizes, data
//! larger than the model's memory so that it restarts), and ZIP members
//! with PPMd variant I rev. 1 (method 98). The decoders must give back
//! exactly the original bytes; damage must be noticed, never panic.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_carve::decomp::{self, Limits, Stop};
use foundling_testkit::{compress, find_tool, pattern};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("carve-ppmd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, f: &str) -> PathBuf {
        self.0.join(f)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn seven_zip() -> Option<PathBuf> {
    let t = find_tool("7z").or_else(|| find_tool("7za")).or_else(|| find_tool("7zz"));
    if t.is_none() {
        eprintln!("skipped: 7z isn't installed");
    }
    t
}

fn run(cmd: &mut Command) -> bool {
    match cmd.output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!("skipped: {cmd:?} failed: {}", String::from_utf8_lossy(&o.stderr));
            false
        }
        Err(e) => {
            eprintln!("skipped: {e}");
            false
        }
    }
}

/// Text-like data with runs and repeats, then noise, then more text.
fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut d = compress::sample(seed, len);
    d.extend(pattern::bytes(seed + 1, len / 8));
    d.extend(compress::sample(seed + 2, len / 2));
    d
}

/// The packed stream and the PPMd properties of a one-file 7z archive
/// made with an uncompressed header.
fn seven_z_stream(a: &[u8]) -> ([u8; 5], &[u8]) {
    assert_eq!(&a[..6], b"7z\xBC\xAF\x27\x1C");
    let next = u64::from_le_bytes(a[12..20].try_into().unwrap()) as usize;
    let header = &a[32 + next..];
    let at = header.windows(4).position(|w| w == [0x03, 0x04, 0x01, 0x05]).expect("a PPMd coder");
    let props: [u8; 5] = header[at + 4..at + 9].try_into().unwrap();
    (props, &a[32..32 + next])
}

fn make_7z(z: &Path, s: &Scratch, data: &[u8], method: &str) -> Option<Vec<u8>> {
    let input = s.path("data.bin");
    std::fs::write(&input, data).unwrap();
    let out = s.path("out.7z");
    let _ = std::fs::remove_file(&out);
    let ok = run(Command::new(z)
        .args(["a", "-t7z", "-mhc=off", "-bd", "-y"])
        .arg(format!("-m0={method}"))
        .arg(&out)
        .arg(&input));
    ok.then(|| std::fs::read(&out).unwrap())
}

#[test]
fn ppmd_h_from_7z() {
    let Some(z) = seven_zip() else { return };
    let s = Scratch::new("h");
    let text = content(10, 60_000);
    let random = pattern::bytes(20, 30_000);
    let runs: Vec<u8> = (0..60_000u32).map(|i| if i % 1000 < 900 { b'a' } else { (i % 251) as u8 }).collect();
    let cases: &[(&str, &[u8])] = &[
        ("PPMd:o=6:mem=16m", &text),
        ("PPMd:o=2:mem=1m", &text),
        ("PPMd:o=32:mem=16m", &text),
        ("PPMd:o=24:mem=4m", &text),
        ("PPMd:o=6:mem=16m", &random),
        ("PPMd:o=8:mem=16m", &runs),
        // Smaller memory than the data needs: the model restarts.
        ("PPMd:o=16:mem=1m", &text),
        ("PPMd:o=4:mem=64k", &text),
        ("PPMd:o=32:mem=64k", &random),
        ("PPMd:o=6:mem=16m", b""),
        ("PPMd:o=6:mem=16m", b"a"),
    ];
    for (method, data) in cases {
        let Some(a) = make_7z(&z, &s, data, method) else { continue };
        if data.is_empty() {
            continue;
        }
        let (props, stream) = seven_z_stream(&a);
        let d = decomp::ppmd7_raw(stream, props, data.len() as u64, &Limits::default());
        assert_eq!(d.stop, None, "{method}, {} bytes: {d:?}", data.len());
        assert_eq!(d.produced, data.len() as u64, "{method}");
        assert_eq!(d.crc32, crc32fast::hash(data), "{method}");
        assert_eq!(d.consumed, stream.len() as u64, "{method}");
        // Cut short: never whole.
        let cut = decomp::ppmd7_raw(&stream[..stream.len() - 1], props, data.len() as u64, &Limits::default());
        assert_eq!(cut.stop, Some(Stop::Truncated), "{method} cut");
        // A changed byte: an error or a different CRC, never a panic.
        for at in [5, stream.len() / 3, stream.len() - 2] {
            let mut bad = stream.to_vec();
            bad[at] ^= 0x21;
            let b = decomp::ppmd7_raw(&bad, props, data.len() as u64, &Limits::default());
            assert!(b.stop.is_some() || b.crc32 != d.crc32, "{method}: byte {at} changed but still whole");
        }
        // More memory than allowed: can't be checked, not damage.
        let small = Limits { max_out: 1 << 30, max_window: 1 << 12 };
        let b = decomp::ppmd7_raw(stream, props, data.len() as u64, &small);
        assert_eq!(b.stop, Some(Stop::Budget), "{method}");
    }
}

/// The member data, PPMd header included, of the first entry of a ZIP.
fn zip_member(z: &[u8]) -> (u16, &[u8]) {
    assert_eq!(&z[..4], b"PK\x03\x04");
    let method = u16::from_le_bytes([z[8], z[9]]);
    let csize = u32::from_le_bytes(z[18..22].try_into().unwrap()) as usize;
    let n = u16::from_le_bytes([z[26], z[27]]) as usize;
    let x = u16::from_le_bytes([z[28], z[29]]) as usize;
    let at = 30 + n + x;
    (method, &z[at..at + csize])
}

fn make_zip(z: &Path, s: &Scratch, data: &[u8], args: &[&str]) -> Option<Vec<u8>> {
    let input = s.path("data.bin");
    std::fs::write(&input, data).unwrap();
    let out = s.path("out.zip");
    let _ = std::fs::remove_file(&out);
    let ok = run(Command::new(z).args(["a", "-tzip", "-bd", "-y", "-mm=PPMd"]).args(args).arg(&out).arg(&input));
    ok.then(|| std::fs::read(&out).unwrap())
}

#[test]
fn ppmd_i_from_7z_zip() {
    let Some(z) = seven_zip() else { return };
    let s = Scratch::new("i");
    let text = content(30, 120_000);
    // Random, but from a small alphabet, so that 7z doesn't store it.
    let random: Vec<u8> = pattern::bytes(40, 50_000).iter().map(|b| b'a' + b % 23).collect();
    let long = content(50, 700_000);
    let cases: &[(&[&str], &[u8])] = &[
        (&[], &text),
        (&["-mx=1"], &text),
        (&["-mx=3"], &text),
        (&["-mx=7"], &text),
        (&["-mo=2", "-mmem=1m"], &text),
        (&["-mo=16", "-mmem=8m"], &text),
        (&["-mo=6", "-mmem=8m"], &random),
        // Smaller memory than the data needs: restarted (order up to 6)
        // or cut down (higher orders).
        (&["-mo=4", "-mmem=1m"], &text),
        (&["-mo=8", "-mmem=1m"], &text),
        (&["-mo=16", "-mmem=1m"], &text),
        (&["-mo=12", "-mmem=1m"], &random),
        (&["-mo=6", "-mmem=1m"], &long),
        (&[], b"a"),
    ];
    for (args, data) in cases {
        let Some(zf) = make_zip(&z, &s, data, args) else { continue };
        let (method, member) = zip_member(&zf);
        if method == 0 && data.len() < 64 {
            // Too small to be worth compressing: stored.
            continue;
        }
        assert_eq!(method, 98, "{args:?}");
        let d = decomp::ppmd8_zip(member, data.len() as u64, &Limits::default());
        assert_eq!(d.stop, None, "{args:?}, {} bytes, header {:02x?}: {d:?}", data.len(), &member[..2]);
        assert_eq!(d.produced, data.len() as u64, "{args:?}");
        assert_eq!(d.crc32, crc32fast::hash(data), "{args:?}");
        // 7-Zip writes the end marker: the data's end is found exactly.
        assert_eq!(d.consumed, member.len() as u64, "{args:?}");
        let cut = decomp::ppmd8_zip(&member[..member.len() / 8], data.len() as u64, &Limits::default());
        assert_eq!(cut.stop, Some(Stop::Truncated), "{args:?} cut");
        // A changed byte (only near the start of long ones: decoding past
        // it costs time in debug builds).
        let spots = if data.len() > 500_000 { vec![3, 1000] } else { vec![3, member.len() / 3, member.len() / 2] };
        for at in spots {
            let mut bad = member.to_vec();
            bad[at] ^= 0x21;
            let b = decomp::ppmd8_zip(&bad, data.len() as u64, &Limits::default());
            assert!(b.stop.is_some() || b.crc32 != d.crc32, "{args:?}: byte {at} changed but still whole");
        }
    }
}

/// Small streams 7-Zip 26.02 wrote, kept in `tests/ppmd-vectors/` so the
/// decoders are checked without the tool: the fuzz target's layout (see
/// `fuzz/src/lib.rs`, `ppmd`): `0`, order, memory in 4 KiB steps less
/// one, size, then a 7z PPMd stream; or `1`, size, then a ZIP method 98
/// member. Each decodes to 2554 bytes of words (CRC `29500019`) or 1500
/// high bytes then 500 of words (CRC `4abff126`).
#[test]
fn ppmd_vectors_from_7_zip() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ppmd-vectors");
    for (name, crc) in [
        ("h-text", 0x2950_0019),
        ("h-high2", 0x4abf_f126),
        ("i-text", 0x2950_0019),
        ("i-text10", 0x2950_0019),
        ("i-high", 0x4abf_f126),
    ] {
        let v = std::fs::read(dir.join(format!("{name}.bin"))).unwrap();
        let lim = Limits::default();
        let (d, stream) = if v[0] == 0 {
            let size = u64::from(u16::from_le_bytes([v[3], v[4]]));
            let m = ((u32::from(v[2]) + 1) << 12).to_le_bytes();
            let s = &v[5..];
            (decomp::ppmd7_raw(s, [v[1], m[0], m[1], m[2], m[3]], size, &lim), s)
        } else {
            let size = u64::from(u16::from_le_bytes([v[1], v[2]]));
            let s = &v[3..];
            (decomp::ppmd8_zip(s, size, &lim), s)
        };
        assert_eq!((d.stop, d.crc32, d.consumed), (None, crc, stream.len() as u64), "{name}");
        // A ZIP member's last bytes may hold only the end marker, which is
        // optional (its CRC verifies the data): the data is whole without
        // them.
        let needed = if v[0] == 1 {
            let mut n = stream.len();
            while n > 0 && decomp::ppmd8_zip(&stream[..n - 1], d.produced, &lim).stop.is_none() {
                n -= 1;
            }
            n
        } else {
            stream.len()
        };
        assert!(needed + 8 >= stream.len(), "{name}: {needed} of {} bytes needed", stream.len());
        // Changes in a ZIP member's last bytes (the coder's flush, the end
        // marker) may leave the data as it was; the 7z coder's end check
        // notices them.
        let slack = if v[0] == 1 { stream.len() - 8 } else { stream.len() };
        // Every 17th byte changed in turn: an error or another CRC, never a
        // panic; cut anywhere: never whole.
        for at in (0..stream.len()).step_by(17) {
            let mut bad = v.clone();
            bad[v.len() - stream.len() + at] ^= 0x5A;
            let s = &bad[v.len() - stream.len()..];
            let b = if v[0] == 0 {
                let m = ((u32::from(v[2]) + 1) << 12).to_le_bytes();
                decomp::ppmd7_raw(s, [v[1], m[0], m[1], m[2], m[3]], d.produced, &lim)
            } else {
                decomp::ppmd8_zip(s, d.produced, &lim)
            };
            let marker = at >= slack;
            assert!(b.stop.is_some() || b.crc32 != crc || marker, "{name}: byte {at} changed but still whole");
        }
        for cut in [1, stream.len() / 2, needed - 1] {
            let b = if v[0] == 0 {
                let m = ((u32::from(v[2]) + 1) << 12).to_le_bytes();
                decomp::ppmd7_raw(&stream[..cut], [v[1], m[0], m[1], m[2], m[3]], d.produced, &lim)
            } else {
                decomp::ppmd8_zip(&stream[..cut], d.produced, &lim)
            };
            assert_eq!(b.stop, Some(Stop::Truncated), "{name} cut at {cut}");
        }
    }
}
