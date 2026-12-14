//! Files made by real tools (ffmpeg, flac, lame, sqlite3), when they're
//! installed: the parsers must agree with what real programs write, not
//! only with the hand-built samples. Each test is skipped without its tool.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, CarvedFile, Check, SearchSpace, append_to_listing, carve, file_name};
use foundling_core::{Listing, restore_to};
use foundling_testkit::{find_tool, pattern};

const CLUSTER: usize = 4096;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("carve-real-{name}-{}", std::process::id()));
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

fn ok(cmd: &mut Command) -> bool {
    match cmd.output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!("skipped: {:?} failed: {}", cmd, String::from_utf8_lossy(&o.stderr));
            false
        }
        Err(e) => {
            eprintln!("skipped: {e}");
            false
        }
    }
}

/// A 16-bit stereo WAV of a few tones.
fn wav(path: &Path, seconds: u32) {
    let rate = 44_100u32;
    let n = rate * seconds;
    let mut data = Vec::new();
    for i in 0..n {
        let t = f64::from(i) / f64::from(rate);
        let v = ((t * 440.0 * std::f64::consts::TAU).sin() * 8000.0
            + (t * 660.0 * std::f64::consts::TAU).sin() * 4000.0) as i16;
        data.extend(v.to_le_bytes());
        data.extend((v / 2).to_le_bytes());
    }
    let mut w = b"RIFF".to_vec();
    w.extend((36 + data.len() as u32).to_le_bytes());
    w.extend(b"WAVEfmt ");
    w.extend(16u32.to_le_bytes());
    w.extend(1u16.to_le_bytes());
    w.extend(2u16.to_le_bytes());
    w.extend(rate.to_le_bytes());
    w.extend((rate * 4).to_le_bytes());
    w.extend(4u16.to_le_bytes());
    w.extend(16u16.to_le_bytes());
    w.extend(b"data");
    w.extend((data.len() as u32).to_le_bytes());
    w.extend(data);
    std::fs::write(path, w).unwrap();
}

fn on_disk(file: &[u8]) -> (Vec<u8>, usize) {
    let mut disk = pattern::bytes(55, file.len() + (1 << 20));
    let at = 16 * CLUSTER;
    disk[at..at + file.len()].copy_from_slice(file);
    let end = (at + file.len()).next_multiple_of(CLUSTER);
    disk[at + file.len()..end].fill(0);
    (disk, at)
}

fn run(disk: &[u8]) -> Vec<CarvedFile> {
    let src = MemSource::new(disk.to_vec());
    carve(&src, &SearchSpace::whole(disk.len() as u64), CarveOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn carve_one(file: &[u8]) -> CarvedFile {
    let (disk, at) = on_disk(file);
    let found = run(&disk);
    found.into_iter().find(|f| f.offset == at as u64).expect("found where it was put")
}

fn assert_good(f: &CarvedFile, ext: &str, len: usize) {
    assert_eq!(f.carved.ext, ext);
    assert_eq!(f.carved.len, len as u64, "{ext} length");
    assert!(matches!(f.carved.check, Check::Verified | Check::StructureOk), "{ext}: {:?}", f.carved.check);
}

#[test]
fn flac_from_the_reference_encoder() {
    let Some(flac) = tool("flac") else { return };
    let s = Scratch::new("flac");
    wav(&s.path("in.wav"), 3);
    if !ok(Command::new(flac)
        .args(["-s", "-f", "--tag=TITLE=Song", "--tag=ARTIST=Band", "-o"])
        .arg(s.path("out.flac"))
        .arg(s.path("in.wav")))
    {
        return;
    }
    let data = std::fs::read(s.path("out.flac")).unwrap();
    let f = carve_one(&data);
    assert_good(&f, "flac", data.len());
    assert_eq!(f.carved.check, Check::Verified);
    assert!(file_name(&f).starts_with("Band - Song ("), "{}", file_name(&f));
}

#[test]
fn mp3_from_lame() {
    let Some(lame) = tool("lame") else { return };
    let s = Scratch::new("lame");
    wav(&s.path("in.wav"), 3);
    if !ok(Command::new(lame)
        .args(["--quiet", "--tt", "Song", "--ta", "Band"])
        .arg(s.path("in.wav"))
        .arg(s.path("out.mp3")))
    {
        return;
    }
    let data = std::fs::read(s.path("out.mp3")).unwrap();
    let f = carve_one(&data);
    assert_good(&f, "mp3", data.len());
    assert!(file_name(&f).starts_with("Band - Song ("), "{}", file_name(&f));
}

#[test]
fn sqlite_from_sqlite3() {
    let Some(sqlite) = tool("sqlite3") else { return };
    let s = Scratch::new("sqlite");
    let sql = "CREATE TABLE messages(id INTEGER PRIMARY KEY, sender TEXT, body TEXT);
        CREATE TABLE contacts(id INTEGER PRIMARY KEY, name TEXT);
        CREATE INDEX by_sender ON messages(sender);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
        INSERT INTO messages(sender, body) SELECT 'friend ' || (i % 17), printf('%.*c', 50 + i % 900, 'x') FROM n;
        INSERT INTO contacts(name) VALUES ('Ann'), ('Bob');
        DELETE FROM messages WHERE id % 7 = 0;";
    if !ok(Command::new(sqlite).arg(s.path("out.db")).arg(sql)) {
        return;
    }
    let data = std::fs::read(s.path("out.db")).unwrap();
    let f = carve_one(&data);
    assert_good(&f, "sqlite", data.len());
    assert!(file_name(&f).starts_with("messages, contacts ("), "{}", file_name(&f));
}

fn ffmpeg(s: &Scratch, args: &[&str], out: &str) -> Option<Vec<u8>> {
    let ff = tool("ffmpeg")?;
    let mut cmd = Command::new(ff);
    cmd.args(["-v", "error", "-y"]).args(args).arg(s.path(out));
    ok(&mut cmd).then(|| std::fs::read(s.path(out)).unwrap())
}

const VIDEO: &[&str] = &[
    "-f",
    "lavfi",
    "-i",
    "testsrc=size=320x240:rate=25",
    "-f",
    "lavfi",
    "-i",
    "sine=frequency=440",
    "-t",
    "4",
    "-c:v",
    "libx264",
    "-pix_fmt",
    "yuv420p",
    "-c:a",
    "aac",
    "-metadata",
    "creation_time=2024-06-01T12:30:10Z",
];

fn restored(disk: &[u8], f: &CarvedFile) -> Vec<u8> {
    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, std::slice::from_ref(f));
    let mut out = Vec::new();
    restore_to(&MemSource::new(disk.to_vec()), listing.get(ids[0]).unwrap(), &mut out).unwrap();
    out
}

/// A real movie split in two with noise between: put back together.
fn assert_repaired(movie: &[u8], k: usize) {
    let mut disk = pattern::bytes(56, movie.len() + (2 << 20));
    let a = 4 * CLUSTER;
    let b = a + k + 30 * CLUSTER;
    disk[a..a + k].copy_from_slice(&movie[..k]);
    disk[b..b + movie.len() - k].copy_from_slice(&movie[k..]);
    let found = run(&disk);
    let f = found.iter().find(|f| f.offset == a as u64).expect("found");
    assert_eq!(f.fragments, 2, "{:?}", f.carved.check);
    let out = restored(&disk, f);
    let used = f.extents[0].len as usize;
    match f.carved.check {
        Check::StructureOk => assert!(out == movie),
        Check::DamagedFrom { intact } => {
            assert!(intact as usize <= k && k <= used);
            assert_eq!(out[..intact as usize], movie[..intact as usize]);
            assert_eq!(out[used..], movie[used..]);
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn movies_from_ffmpeg() {
    let s = Scratch::new("ffmpeg");
    let Some(mp4) = ffmpeg(&s, VIDEO, "end.mp4") else { return };
    let f = carve_one(&mp4);
    assert_good(&f, "mp4", mp4.len());
    assert!(file_name(&f).starts_with("2024-06-01 12-30-10 ("), "{}", file_name(&f));
    let Some(fast) = ffmpeg(&s, &[VIDEO, &["-movflags", "+faststart"]].concat(), "fast.mp4") else { return };
    assert_good(&carve_one(&fast), "mp4", fast.len());

    // Split in the middle of the media data, and with the index apart.
    assert_repaired(&mp4, (mp4.len() / 2).next_multiple_of(CLUSTER));
    let moov = mp4.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
    assert_repaired(&mp4, moov / CLUSTER * CLUSTER);
    assert_repaired(&fast, (fast.len() / 2).next_multiple_of(CLUSTER));
}

#[test]
fn matroska_and_music_from_ffmpeg() {
    let s = Scratch::new("ffmpeg-mkv");
    let Some(mkv) = ffmpeg(&s, &[VIDEO, &["-metadata", "title=Birthday"]].concat(), "out.mkv") else { return };
    let f = carve_one(&mkv);
    assert_good(&f, "mkv", mkv.len());
    assert!(file_name(&f).contains("Birthday"), "{}", file_name(&f));
    let audio =
        ["-f", "lavfi", "-i", "sine=frequency=440", "-t", "3", "-metadata", "title=Song", "-metadata", "artist=Band"];
    if let Some(m4a) = ffmpeg(&s, &[&audio[..], &["-c:a", "aac"]].concat(), "out.m4a") {
        let f = carve_one(&m4a);
        assert_good(&f, "m4a", m4a.len());
        assert!(file_name(&f).contains("Band - Song"), "{}", file_name(&f));
    }
    if let Some(webm) = ffmpeg(
        &s,
        &["-f", "lavfi", "-i", "testsrc=size=160x120:rate=10", "-t", "2", "-c:v", "libvpx", "-b:v", "200k"],
        "out.webm",
    ) {
        assert_good(&carve_one(&webm), "webm", webm.len());
    }
}
