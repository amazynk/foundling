//! Archives made by real tools (`xz`, `bzip2`, `7z`, `zstd`), when they're
//! installed: the decoders and filters must agree with what real programs
//! write, not only with the testkit's own encoders. Each test is skipped
//! without its tool, as in `real_tools.rs`.
//!
//! Every file is put on a disk with noise right after it (no blank slack),
//! so its end must come from its content.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_block::MemSource;
use foundling_carve::decomp::{self, Limits};
use foundling_carve::{CarveOptions, CarvedFile, Check, SearchSpace, carve, file_name};
use foundling_testkit::{compress, find_tool, pattern};

const CLUSTER: usize = 4096;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("carve-archives-{name}-{}", std::process::id()));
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

fn tool(name: &str) -> Option<PathBuf> {
    let t = find_tool(name);
    if t.is_none() {
        eprintln!("skipped: {name} isn't installed");
    }
    t
}

/// Run `cmd`; its standard output, if it worked.
fn output(cmd: &mut Command) -> Option<Vec<u8>> {
    match cmd.output() {
        Ok(o) if o.status.success() => Some(o.stdout),
        Ok(o) => {
            eprintln!("skipped: {:?} failed: {}", cmd, String::from_utf8_lossy(&o.stderr));
            None
        }
        Err(e) => {
            eprintln!("skipped: {e}");
            None
        }
    }
}

/// What gets compressed: text-like data with runs and repeats, some noise,
/// and (for the branch filters) a real program.
fn content(s: &Scratch, len: usize) -> PathBuf {
    let mut data = compress::sample(70, len);
    data.extend(pattern::bytes(71, len / 8));
    let p = s.path("data.bin");
    std::fs::write(&p, &data).unwrap();
    p
}

fn program() -> Option<Vec<u8>> {
    // Any x86-64 program will do: the xz tool itself.
    let p = find_tool("xz")?;
    std::fs::read(p).ok().filter(|d| d.starts_with(b"\x7fELF"))
}

/// Data the branch filters find much to convert in: random words (with
/// every instruction pattern in them by chance) and a run of text.
fn code_like() -> Vec<u8> {
    let mut d = pattern::bytes(90, 300_000);
    d.extend(compress::sample(91, 100_000));
    d.extend(pattern::bytes(92, 100_003));
    d
}

/// Carve `file` from a disk where noise follows it directly.
fn carve_tight(file: &[u8]) -> CarvedFile {
    found_tight(file).expect("found where it was put")
}

fn found_tight(file: &[u8]) -> Option<CarvedFile> {
    let mut disk = pattern::bytes(57, file.len() + (1 << 20));
    let at = 16 * CLUSTER;
    disk[at..at + file.len()].copy_from_slice(file);
    let src = MemSource::new(disk.clone());
    let found =
        carve(
            &src,
            &SearchSpace::whole(disk.len() as u64),
            CarveOptions::default(),
            &mut |_| ControlFlow::Continue(()),
        );
    found.into_iter().find(|f| f.offset == at as u64)
}

fn assert_verified(what: &str, file: &[u8], ext: &str) -> CarvedFile {
    let f = carve_tight(file);
    assert_eq!(f.carved.ext, ext, "{what}");
    assert_eq!(f.carved.len, file.len() as u64, "{what}: length");
    assert_eq!(f.carved.check, Check::Verified, "{what}");
    // Cut short: not whole (or, a lone bzip2 block, not found at all).
    if let Some(cut) = found_tight(&file[..file.len() * 3 / 4]) {
        assert!(!matches!(cut.carved.check, Check::Verified | Check::StructureOk), "{what} cut: {:?}", cut.carved);
    }
    f
}

fn xz_with(xz: &Path, input: &Path, args: &[&str]) -> Option<Vec<u8>> {
    output(Command::new(xz).args(["-c", "-q", "-T1"]).args(args).arg(input))
}

#[test]
fn xz_files_from_xz_utils() {
    let Some(xz) = tool("xz") else { return };
    let s = Scratch::new("xz");
    let input = content(&s, 600_000);
    let cases: &[(&str, &[&str])] = &[
        ("default (CRC-64)", &[]),
        ("CRC-32", &["--check=crc32"]),
        ("SHA-256", &["--check=sha256"]),
        ("no check", &["--check=none"]),
        ("fast", &["-0"]),
        ("best", &["-9e"]),
        ("blocks with sizes", &["--block-size=100000", "-T2"]),
        ("delta", &["--delta=dist=4", "--lzma2=preset=6"]),
    ];
    for (what, args) in cases {
        let Some(f) = xz_with(&xz, &input, args) else { continue };
        assert_verified(what, &f, "xz");
    }
    // Branch filters over a real program.
    if let Some(prog) = program() {
        let p = s.path("prog");
        std::fs::write(&p, prog).unwrap();
        for (what, args) in [("x86", ["--x86", "--lzma2"]), ("ARM", ["--arm", "--lzma2"])] {
            let Some(f) = xz_with(&xz, &p, &args) else { continue };
            assert_verified(what, &f, "xz");
        }
    }
    // Every other branch filter, over code-like data that holds plenty of
    // what each converts (random words do), and two filters chained.
    let p = s.path("code");
    std::fs::write(&p, code_like()).unwrap();
    for f in ["--armthumb", "--arm64", "--powerpc", "--sparc", "--ia64", "--riscv", "--x86", "--arm"] {
        for start in ["", "=start=4096"] {
            let filter = format!("{f}{start}");
            let Some(x) = xz_with(&xz, &p, &[&filter, "--lzma2"]) else { continue };
            assert_verified(&filter, &x, "xz");
        }
    }
    if let Some(x) = xz_with(&xz, &p, &["--delta=dist=2", "--arm64", "--lzma2"]) {
        assert_verified("delta + ARM64", &x, "xz");
    }
    // Two streams one after the other.
    let (Some(a), Some(b)) = (xz_with(&xz, &input, &[]), xz_with(&xz, &input, &["-1", "--check=crc32"])) else {
        return;
    };
    assert_verified("two streams", &[a.clone(), b].concat(), "xz");
    // A corrupted byte in the middle: damaged, from about there (decoding
    // notices a little later, as inflating does).
    let mut bad = a.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x40;
    let c = carve_tight(&bad);
    assert!(matches!(c.carved.check, Check::DamagedFrom { intact } if intact as usize <= mid + 4096), "{:?}", c.carved);
    assert_eq!(c.carved.len, bad.len() as u64);
    // A cluster overwritten by zeros: damaged from exactly there.
    let mut bad = a;
    let at = (16 * CLUSTER + bad.len() / 2).next_multiple_of(512) - 16 * CLUSTER;
    bad[at..at + 512].fill(0);
    let c = carve_tight(&bad);
    assert!(matches!(c.carved.check, Check::DamagedFrom { intact } if intact as usize == at), "{:?}", c.carved);
}

#[test]
fn lzma_files_from_xz_utils() {
    let Some(xz) = tool("xz") else { return };
    let s = Scratch::new("lzma");
    let input = content(&s, 300_000);
    for args in [&["--format=lzma"][..], &["--format=lzma", "-9"][..]] {
        let Some(f) = xz_with(&xz, &input, args) else { continue };
        assert_verified(&format!("{args:?}"), &f, "lzma");
        let d = decomp::lzma_alone(&f, &Limits::default());
        assert_eq!((d.stop, d.consumed), (None, f.len() as u64));
    }
}

#[test]
fn bzip2_files_from_bzip2() {
    let Some(bz) = tool("bzip2") else { return };
    let s = Scratch::new("bzip2");
    let input = content(&s, 350_000);
    let mut files = Vec::new();
    for level in ["-1", "-9"] {
        let Some(f) = output(Command::new(&bz).args(["-c", level]).arg(&input)) else { return };
        assert_verified(level, &f, "bz2");
        files.push(f);
    }
    // Several streams one after another, as pbzip2 writes.
    assert_verified("streams", &files.concat(), "bz2");
    // A run of one byte (the first run-length stage at its longest) and
    // every byte value.
    let mut odd = vec![b'a'; 100_000];
    odd.extend((0..=255u8).cycle().take(5000));
    std::fs::write(&input, &odd).unwrap();
    let Some(f) = output(Command::new(&bz).args(["-c"]).arg(&input)) else { return };
    let d = decomp::bzip2(&f, &Limits::default());
    assert_eq!((d.stop, d.produced, d.crc32), (None, odd.len() as u64, crc32fast::hash(&odd)));
    assert_verified("runs", &f, "bz2");
}

/// A 7z archive of `files` (in folder `dir`), with `args`.
fn sevenzip(z: &Path, s: &Scratch, name: &str, args: &[&str], files: &[(&str, Vec<u8>)]) -> Option<Vec<u8>> {
    let dir = s.path(&format!("in-{name}"));
    std::fs::create_dir_all(dir.join("Holiday")).unwrap();
    for (n, d) in files {
        std::fs::write(dir.join("Holiday").join(n), d).unwrap();
    }
    let out = s.path(&format!("{name}.7z"));
    let _ = std::fs::remove_file(&out);
    output(Command::new(z).current_dir(&dir).args(["a", "-bd", "-y", "-mmt=1"]).args(args).arg(&out).arg("Holiday"))?;
    std::fs::read(&out).ok()
}

#[test]
fn sevenzip_archives_from_7_zip() {
    let Some(z) = tool("7z") else { return };
    let s = Scratch::new("7z");
    let files = vec![
        ("notes.txt", compress::sample(80, 200_000)),
        ("noise.bin", pattern::bytes(81, 30_000)),
        ("more.txt", compress::sample(82, 50_000)),
    ];
    let cases: &[(&str, &[&str])] = &[
        ("default", &[]),
        ("plain header", &["-mhc=off"]),
        ("LZMA", &["-m0=LZMA"]),
        ("LZMA, one file per folder", &["-m0=LZMA", "-ms=off"]),
        ("bzip2", &["-m0=BZip2"]),
        ("stored", &["-m0=Copy"]),
        ("delta", &["-m0=Delta:4", "-m1=LZMA2"]),
        ("PPMd", &["-m0=PPMd"]),
        ("PPMd, order 2", &["-m0=PPMd:o=2:mem=1m"]),
        ("Deflate", &["-m0=Deflate"]),
        ("Deflate64", &["-m0=Deflate64"]),
        ("Deflate64, best", &["-m0=Deflate64", "-mx=9"]),
    ];
    for (name, args) in cases {
        let Some(a) = sevenzip(&z, &s, &name.replace([' ', ','], "-"), args, &files) else { continue };
        let f = assert_verified(name, &a, "7z");
        assert!(file_name(&f).contains(" Holiday ("), "{name}: {}", file_name(&f));
    }
    if let Some(prog) = program() {
        let p = vec![("prog", prog)];
        for (name, args) in [
            ("x86", &["-mf=BCJ"][..]),
            ("ARM", &["-mf=ARM"][..]),
            ("BCJ2", &["-mf=BCJ2"][..]),
            ("BCJ2, LZMA everywhere", &["-mf=BCJ2", "-m0=LZMA"][..]),
            ("BCJ2, not compressed", &["-mf=BCJ2", "-mx=0"][..]),
        ] {
            let Some(a) = sevenzip(&z, &s, &name.replace([' ', ','], "-"), args, &p) else { continue };
            assert_verified(name, &a, "7z");
        }
    }
    // Every branch filter 7-Zip has, over code-like data.
    let code = vec![("code", code_like())];
    for f in ["ARMT", "ARM64", "PPC", "SPARC", "IA64", "RISCV", "BCJ2"] {
        let Some(a) = sevenzip(&z, &s, f, &[&format!("-mf={f}")], &code) else { continue };
        assert_verified(f, &a, "7z");
    }
    // Encrypted: not decoded here, structurally sound, exact length.
    for (name, args) in [("encrypted", &["-psecret", "-mhe=on"][..])] {
        let Some(a) = sevenzip(&z, &s, name, args, &files) else { continue };
        let f = carve_tight(&a);
        assert_eq!((f.carved.len, f.carved.check), (a.len() as u64, Check::StructureOk), "{name}");
    }
    // Overwritten in the middle: damaged, from no later than there.
    let Some(mut a) = sevenzip(&z, &s, "damaged", &[], &files) else { return };
    let mid = a.len() / 2 / 512 * 512;
    a[mid..mid + 512].fill(0);
    let f = carve_tight(&a);
    assert!(matches!(f.carved.check, Check::DamagedFrom { intact } if intact as usize <= mid), "{:?}", f.carved);
}

#[test]
fn zip_members_compressed_with_other_methods() {
    let Some(z) = tool("7z") else { return };
    let s = Scratch::new("zip");
    let input = content(&s, 200_000);
    for method in ["LZMA", "BZip2", "LZMA:eos", "Deflate64", "XZ", "PPMd"] {
        let out = s.path(&format!("{}.zip", method.replace(':', "-")));
        let Some(_) =
            output(Command::new(&z).args(["a", "-bd", "-y", "-tzip", &format!("-mm={method}")]).arg(&out).arg(&input))
        else {
            continue;
        };
        let a = std::fs::read(&out).unwrap();
        let f = carve_tight(&a);
        assert_eq!((f.carved.len, f.carved.check), (a.len() as u64, Check::Verified), "{method}");
    }
}

#[test]
fn zip_members_compressed_with_zstandard() {
    let Some(zstd) = tool("zstd") else { return };
    let s = Scratch::new("zstd");
    let input = content(&s, 200_000);
    let data = std::fs::read(&input).unwrap();
    for level in ["-1", "-19"] {
        let Some(comp) = output(Command::new(&zstd).args(["-c", "-q", level]).arg(&input)) else { return };
        let zip = compress::zip_packed(&[("notes.txt", data.clone(), comp.clone())], 93, 0);
        let f = carve_tight(&zip);
        assert_eq!((f.carved.len, f.carved.check), (zip.len() as u64, Check::Verified), "{level}");
        // A damaged member: damaged, not whole.
        let mut bad = comp.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 0x21;
        let zip = compress::zip_packed(&[("notes.txt", data.clone(), bad)], 93, 0);
        let f = carve_tight(&zip);
        assert!(matches!(f.carved.check, Check::DamagedFrom { .. }), "{level}: {:?}", f.carved);
    }
}
