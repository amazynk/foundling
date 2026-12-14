//! The formats added for music, Matroska, old Office, Outlook, Photoshop,
//! SQLite, e-mail and text: for each, an intact file, a damaged one, and a
//! decoy that must not be taken for it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, CarvedFile, Category, Check, SearchSpace, carve, file_name};
use foundling_testkit::media::{self, Office};
use foundling_testkit::{pattern, samples};

const CLUSTER: usize = 4096;

/// A used disk: noise, with files dropped in at cluster boundaries. The
/// rest of a file's last cluster is zeros, like fresh slack.
struct Disk {
    bytes: Vec<u8>,
    next: usize,
}

impl Disk {
    fn new(mb: usize) -> Self {
        Self { bytes: pattern::bytes(4242, mb << 20), next: CLUSTER * 4 }
    }
    fn put(&mut self, data: &[u8]) -> usize {
        let at = self.next;
        self.bytes[at..at + data.len()].copy_from_slice(data);
        let end = (at + data.len()).next_multiple_of(CLUSTER);
        self.bytes[at + data.len()..end].fill(0);
        self.next = end + 3 * CLUSTER;
        at
    }
    /// Overwrite with noise from `from` (relative to a file at `at`) for `len` bytes.
    fn spoil(&mut self, at: usize, from: usize, len: usize) {
        let n = pattern::bytes(at as u64 + 7, len);
        self.bytes[at + from..at + from + len].copy_from_slice(&n);
    }
    fn carve(&self) -> Vec<CarvedFile> {
        run(&self.bytes)
    }
}

fn run(disk: &[u8]) -> Vec<CarvedFile> {
    let src = MemSource::new(disk.to_vec());
    carve(&src, &SearchSpace::whole(disk.len() as u64), CarveOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn at(found: &[CarvedFile], offset: usize) -> &CarvedFile {
    found
        .iter()
        .find(|f| f.offset == offset as u64)
        .unwrap_or_else(|| panic!("nothing at {offset:#x}; found {}", list(found)))
}

fn list(found: &[CarvedFile]) -> String {
    format!("{:#?}", found.iter().map(|f| (f.offset, f.carved.ext, f.carved.len, f.carved.check)).collect::<Vec<_>>())
}

fn assert_intact(f: &CarvedFile, ext: &str, len: usize, check: Check) {
    assert_eq!(f.carved.ext, ext);
    assert_eq!(f.carved.len, len as u64, "{ext} length");
    assert_eq!(f.carved.check, check, "{ext} check");
}

fn damaged(f: &CarvedFile) -> u64 {
    match f.carved.check {
        Check::DamagedFrom { intact } => intact,
        c => panic!("{} at {:#x} should be damaged, is {c:?}", f.carved.ext, f.offset),
    }
}

// ------------------------------------------------------------------ MP3

#[test]
fn mp3_intact_damaged_and_decoy() {
    let song = media::mp3(1, 300, Some(("Band", "Song")), true);
    let bare = media::mp3(2, 100, None, false);
    let broken = media::mp3(3, 300, Some(("Band", "Other")), true);
    let mut disk = Disk::new(4);
    let a = disk.put(&song);
    let b = disk.put(&bare);
    let c = disk.put(&broken);
    let cut = 16 * CLUSTER;
    disk.spoil(c, cut, 2 * CLUSTER);
    // Decoys: one valid frame header then noise; an ID3 tag then noise.
    let d1 = disk.put(&[0xFF, 0xFB, 0x90, 0x00]);
    disk.bytes[d1 + 4..d1 + CLUSTER].copy_from_slice(&pattern::bytes(9, CLUSTER - 4));
    let mut tag = media::mp3(4, 0, Some(("X", "Y")), false);
    tag.extend(pattern::bytes(10, 3000));
    let d2 = disk.put(&tag);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "mp3", song.len(), Check::StructureOk);
    assert_eq!(f.carved.category, Category::Audio);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Band - Song ("), "{}", file_name(f));
    assert_intact(at(&found, b), "mp3", bare.len(), Check::StructureOk);
    let intact = damaged(at(&found, c));
    assert!((cut as u64..cut as u64 + 418).contains(&intact), "{intact} vs {cut}");
    // The broken song's surviving frames aren't found again as more songs.
    assert!(!found.iter().any(|f| f.offset > c as u64 && f.offset < (c + cut) as u64), "{}", list(&found));
    assert!(!found.iter().any(|f| f.offset == d1 as u64 || f.offset == d2 as u64), "{}", list(&found));
}

// ------------------------------------------------------------------ FLAC

#[test]
fn flac_intact_damaged_and_decoy() {
    let song = media::flac(5, 12, "Band", "Song");
    let mut disk = Disk::new(4);
    let a = disk.put(&song);
    let b = disk.put(&song);
    let cut = (song.len() / 2).next_multiple_of(CLUSTER);
    disk.spoil(b, cut, CLUSTER);
    // Decoy: a real header and metadata, then noise instead of frames.
    let mut decoy = song[..song.windows(2).position(|w| w == [0xFF, 0xF8]).unwrap()].to_vec();
    decoy.extend(pattern::bytes(11, 20_000));
    let d = disk.put(&decoy);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "flac", song.len(), Check::Verified);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Band - Song ("), "{}", file_name(f));
    let intact = damaged(at(&found, b));
    assert!(intact <= cut as u64 && intact + 20_000 > cut as u64, "{intact} vs {cut}");
    assert!(!found.iter().any(|f| f.offset == d as u64), "{}", list(&found));
}

// ------------------------------------------------------------------ Matroska

#[test]
fn matroska_intact_damaged_and_decoy() {
    let mkv = media::matroska(6, false, 6, "Birthday", false);
    let webm = media::matroska(7, true, 4, "Call", true);
    let mut disk = Disk::new(4);
    let a = disk.put(&mkv);
    let b = disk.put(&webm);
    let c = disk.put(&mkv);
    let cut = (mkv.len() / 2).next_multiple_of(CLUSTER);
    disk.spoil(c, cut, CLUSTER);
    // Decoy: a valid EBML header, then a Segment of noise.
    let mut decoy = mkv[..mkv.windows(4).position(|w| w == [0x18, 0x53, 0x80, 0x67]).unwrap() + 12].to_vec();
    decoy.extend(pattern::bytes(12, 10_000));
    let d = disk.put(&decoy);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "mkv", mkv.len(), Check::StructureOk);
    assert_eq!(f.carved.category, Category::Video);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Birthday ("), "{}", file_name(f));
    // A live WebM (unknown sizes) ends where its elements do.
    assert_intact(at(&found, b), "webm", webm.len(), Check::StructureOk);
    // Blocks aren't checksummed: the damage shows at the next element.
    let intact = damaged(at(&found, c));
    assert!(intact + 65_536 > cut as u64 && intact <= (cut + CLUSTER) as u64, "{intact} vs {cut}");
    assert!(!found.iter().any(|f| f.offset == d as u64), "{}", list(&found));
}

#[test]
fn matroska_cut_off_by_the_end_of_the_disk() {
    let mkv = media::matroska(8, false, 6, "Birthday", false);
    let mut disk = Disk::new(1);
    let len = disk.bytes.len();
    let a = len - mkv.len() / 2 / CLUSTER * CLUSTER;
    disk.bytes[a..].copy_from_slice(&mkv[..len - a]);
    let found = disk.carve();
    assert_eq!(damaged(at(&found, a)), (len - a) as u64);
}

// ------------------------------------------------------------------ Office & Outlook

#[test]
fn old_office_files_are_told_apart() {
    let doc = media::office(20, Office::Doc, "Annual report", 20_000);
    let xls = media::office(21, Office::Xls, "Budget", 9000);
    let ppt = media::office(22, Office::Ppt, "Slides", 5000);
    let msg = media::outlook_msg(23, "Lunch on Friday?");
    let mut disk = Disk::new(4);
    let offs: Vec<usize> = [&doc, &xls, &ppt, &msg].iter().map(|d| disk.put(d)).collect();
    let found = disk.carve();
    for ((off, data), (ext, title)) in offs.iter().zip([&doc, &xls, &ppt, &msg]).zip([
        ("doc", "Annual report"),
        ("xls", "Budget"),
        ("ppt", "Slides"),
        ("msg", "Lunch on Friday"),
    ]) {
        let f = at(&found, *off);
        assert_intact(f, ext, data.len(), Check::StructureOk);
        let name = file_name(f);
        assert!(name.starts_with(&format!("2024-06-01 12-30-10 {title} (")), "{name}");
    }
    assert_eq!(at(&found, offs[3]).carved.category, Category::Email);
    assert_eq!(found.len(), 4, "{}", list(&found));
}

#[test]
fn old_office_damage_and_decoys() {
    let doc = media::office(24, Office::Doc, "Report", 20_000);
    let mut broken = doc.clone();
    // Break the WordDocument chain: its third FAT entry now says "free".
    let fat = 512;
    let dir_sector = u32::from_le_bytes(broken[48..52].try_into().unwrap()) as usize;
    let dir = (dir_sector + 1) * 512;
    let start = u32::from_le_bytes(broken[dir + 128 + 116..dir + 128 + 120].try_into().unwrap()) as usize;
    broken[fat + (start + 2) * 4..fat + (start + 3) * 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    // Decoys: a thumbnail cache (a compound file of no interest) and a
    // compound-file header followed by noise.
    let thumbs = media::cfb(&[("Catalog", pattern::bytes(25, 2000)), ("256_1", pattern::bytes(26, 5000))]);
    let mut noise_cfb = doc[..64].to_vec();
    noise_cfb.extend(pattern::bytes(27, 8000));

    let mut disk = Disk::new(2);
    let a = disk.put(&broken);
    let t = disk.put(&thumbs);
    let n = disk.put(&noise_cfb);
    let len = disk.bytes.len();
    // And one cut off by the end of the disk.
    let e = len - 4 * CLUSTER;
    disk.bytes[e..].copy_from_slice(&doc[..4 * CLUSTER]);
    let found = disk.carve();

    let f = at(&found, a);
    assert_eq!(f.carved.ext, "doc");
    assert_eq!(f.carved.check, Check::DecodeFailed);
    assert!(!found.iter().any(|f| f.offset == t as u64 || f.offset == n as u64), "{}", list(&found));
    let f = at(&found, e);
    assert_eq!(f.carved.ext, "doc");
    assert_eq!(damaged(f), 4 * CLUSTER as u64);
}

// ------------------------------------------------------------------ PSD

#[test]
fn psd_intact_damaged_and_decoy() {
    let psd = media::psd(30, 300, 200, "Poster");
    let mut disk = Disk::new(4);
    let a = disk.put(&psd);
    let b = disk.put(&psd);
    let cut = (psd.len() / 2).next_multiple_of(CLUSTER);
    disk.spoil(b, cut, CLUSTER);
    let mut decoy = psd[..26].to_vec();
    decoy.extend(pattern::bytes(31, 5000));
    let d = disk.put(&decoy);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "psd", psd.len(), Check::Verified);
    assert_eq!(f.carved.category, Category::Photo);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Poster ("), "{}", file_name(f));
    let intact = damaged(at(&found, b));
    assert!(intact <= cut as u64 && intact + 2000 > cut as u64, "{intact} vs {cut}");
    assert!(!found.iter().any(|f| f.offset == d as u64), "{}", list(&found));
}

// ------------------------------------------------------------------ SQLite

#[test]
fn sqlite_intact_damaged_and_decoy() {
    let db = media::sqlite(40, 400);
    assert!(db.len() >= 5 * 4096, "needs an interior page");
    let mut disk = Disk::new(2);
    let a = disk.put(&db);
    let b = disk.put(&db);
    disk.spoil(b, 2 * 4096, 4096); // page 3, the first leaf
    let mut decoy = db[..100].to_vec();
    decoy.extend(pattern::bytes(41, 8000));
    let d = disk.put(&decoy);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "sqlite", db.len(), Check::StructureOk);
    assert_eq!(f.carved.category, Category::Database);
    assert!(file_name(f).starts_with("notes ("), "{}", file_name(f));
    assert_eq!(damaged(at(&found, b)), 2 * 4096);
    assert!(!found.iter().any(|f| f.offset == d as u64), "{}", list(&found));
}

// ------------------------------------------------------------------ E-mail

#[test]
fn email_intact_damaged_and_decoy() {
    let eml = media::eml(50, "=?UTF-8?B?R3LDvMOfZQ==?= from the trip", 9000);
    let mbox = media::mbox(30);
    let mut disk = Disk::new(2);
    let a = disk.put(&eml);
    let m = disk.put(&mbox);
    let b = disk.put(&eml);
    disk.spoil(b, 2 * CLUSTER, CLUSTER);
    // A text with an e-mail-like first line but not enough headers.
    let decoy = b"From: someone\r\nTo: you\r\n\r\nNot really an e-mail, just a note that starts like one and goes on for a while longer.\r\n".repeat(3);
    let d = disk.put(&decoy);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "eml", eml.len(), Check::StructureOk);
    assert_eq!(f.carved.category, Category::Email);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Grüße from the trip ("), "{}", file_name(f));
    assert_intact(at(&found, m), "mbox", mbox.len(), Check::StructureOk);
    assert_eq!(damaged(at(&found, b)), 2 * CLUSTER as u64);
    assert!(!found.iter().any(|f| f.offset == d as u64 && f.carved.ext == "eml"), "{}", list(&found));
}

// ------------------------------------------------------------------ Text

fn prose(seed: u64, len: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "the", "photos", "from", "our", "trip", "were", "lovely", "and", "we", "walked", "along", "beach", "every",
        "day",
    ];
    let mut s = String::from("Holiday notes\n\n");
    for (i, b) in pattern::bytes(seed, len).iter().enumerate() {
        if s.len() >= len {
            break;
        }
        s += WORDS[*b as usize % WORDS.len()];
        s += if i % 12 == 11 { ".\n" } else { " " };
    }
    s.into_bytes()
}

#[test]
fn text_intact_damaged_and_decoys() {
    let txt = prose(60, 6000);
    let csv: Vec<u8> = (0..80)
        .flat_map(|i| format!("{i},2024-06-{:02},\"Shop, {i}\",{}.50\n", i % 28 + 1, i * 3).into_bytes())
        .collect();
    let csv = [b"id,date,where,amount\n".to_vec(), csv].concat();
    let mut disk = Disk::new(2);
    let a = disk.put(&txt);
    let c = disk.put(&csv);
    let b = disk.put(&prose(61, 12_000));
    disk.spoil(b, CLUSTER, CLUSTER);
    // A text file right before a PDF: both are found.
    let t2 = disk.next;
    let short = &prose(62, 2 * CLUSTER)[..2 * CLUSTER];
    disk.bytes[t2..t2 + short.len()].copy_from_slice(short);
    disk.next = t2 + short.len();
    let p = disk.put(&samples::pdf(63, 3000));
    // Decoys: base64 and a very short note. (A web page and JSON aren't
    // plain text either, but are found as HTML and JSON; see
    // `tests/documents.rs` and `tests/other.rs`.)
    let b64: Vec<u8> = pattern::bytes(64, 3000)
        .iter()
        .map(|b| b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"[*b as usize % 52])
        .collect();
    let json =
        br#"{"user": {"name": "Ann", "photos": [1, 2, 3], "settings": {"theme": "dark", "lang": "en"}}}"#.repeat(40);
    let html = b"<html><body><p>Hello there, this is a web page with some words in it.</p></body></html>\n".repeat(40);
    let decoys: Vec<usize> = [b64, b"Buy milk and some eggs, please.\n".to_vec()].iter().map(|d| disk.put(d)).collect();
    let js = disk.put(&json);
    let page = disk.put(&html);
    let found = disk.carve();

    let f = at(&found, a);
    assert_intact(f, "txt", txt.len(), Check::StructureOk);
    assert!(file_name(f).starts_with("Holiday notes ("), "{}", file_name(f));
    assert_intact(at(&found, c), "csv", csv.len(), Check::StructureOk);
    assert_eq!(damaged(at(&found, b)), CLUSTER as u64);
    assert_eq!(at(&found, t2).carved.ext, "txt");
    assert_eq!(at(&found, p).carved.ext, "pdf");
    for d in decoys {
        assert!(!found.iter().any(|f| f.offset == d as u64), "decoy at {d:#x}: {}", list(&found));
    }
    assert_eq!(at(&found, page).carved.ext, "html");
    assert_eq!((at(&found, js).carved.ext, at(&found, js).carved.len), ("json", json.len() as u64));
}

#[test]
fn noise_yields_no_new_kinds() {
    let disk = pattern::bytes(78, 32 << 20);
    let found = run(&disk);
    assert!(found.is_empty(), "false positives: {}", list(&found));
}

// ------------------------------------------------------------------ M4A

#[test]
fn m4a_is_named_from_its_tags() {
    let song = media::m4a(70, "Band", "Song", 50_000);
    let mut disk = Disk::new(1);
    let a = disk.put(&song);
    let found = disk.carve();
    let f = at(&found, a);
    assert_intact(f, "m4a", song.len(), Check::StructureOk);
    assert!(file_name(f).starts_with("2024-06-01 12-30-10 Band - Song ("), "{}", file_name(f));
}
