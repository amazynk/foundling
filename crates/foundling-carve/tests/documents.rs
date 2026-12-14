//! Document, archive, mail and database recovery.
//! Check lengths, verdicts and false matches on truncated or overwritten files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, Dispatch, FileCheck, Reader, SearchSpace, carve, check_file, file_name,
    format_for_name, formats,
};
use foundling_testkit::compress as enc;
use foundling_testkit::documents as d;
use foundling_testkit::rar::{self as rk, Options as RarOptions, Version as RarVersion};
use foundling_testkit::samples::{self, Exif};
use foundling_testkit::{carving as c, media, pattern};

const CLUSTER: usize = 4096;

struct Disk {
    bytes: Vec<u8>,
    next: usize,
}

impl Disk {
    fn new(mb: usize) -> Self {
        Self { bytes: pattern::bytes(4242, mb << 20), next: CLUSTER * 4 }
    }
    /// Drop `data` in at the next cluster, zero the rest of its last
    /// cluster (fresh slack), and leave noise before the next file.
    fn put(&mut self, data: &[u8]) -> usize {
        let at = self.next;
        self.bytes[at..at + data.len()].copy_from_slice(data);
        let end = (at + data.len()).next_multiple_of(CLUSTER);
        self.bytes[at + data.len()..end].fill(0);
        self.next = end + 3 * CLUSTER;
        at
    }
    fn carve(&self) -> Vec<CarvedFile> {
        run(&self.bytes)
    }
}

fn run(disk: &[u8]) -> Vec<CarvedFile> {
    let src = MemSource::new(disk.to_vec());
    carve(&src, &SearchSpace::whole(disk.len() as u64), CarveOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn list(found: &[CarvedFile]) -> String {
    format!("{:#?}", found.iter().map(|f| (f.offset, f.carved.ext, f.carved.len, f.carved.check)).collect::<Vec<_>>())
}

fn at(found: &[CarvedFile], offset: usize) -> Option<&CarvedFile> {
    found.iter().find(|f| f.offset == offset as u64)
}

fn whole(c: Check) -> bool {
    matches!(c, Check::Verified | Check::StructureOk)
}

/// (extension, file, the verdict a whole one gets). Every file is several
/// clusters long, so the damage tests can overwrite its middle.
fn fixtures() -> Vec<(&'static str, Vec<u8>, Check)> {
    vec![
        ("tar", d::tar(1, "photos", 4, 5000), Check::StructureOk),
        ("gz", d::gzip(&pattern::bytes(2, 30_000), Some("notes.bin")), Check::Verified),
        ("tar.gz", d::gzip(&d::tar(3, "backup", 3, 6000), None), Check::Verified),
        ("rtf", d::rtf(4, "Minutes", 20_000), Check::StructureOk),
        ("xz", d::xz(24, 3, 6000), Check::Verified),
        (
            "xz",
            enc::xz(&[&enc::sample(28, 9000), &pattern::bytes(29, 9000)], enc::XzCheck::Sha256, true),
            Check::Verified,
        ),
        (
            "xz",
            enc::xz_with(&[&pattern::bytes(30, 15_000)], enc::XzCheck::Crc64, false, Some(0x0F)),
            Check::StructureOk,
        ),
        (
            "lzma",
            enc::lzma_alone(&[enc::sample(31, 9000), pattern::bytes(32, 9000)].concat(), 1 << 20, false),
            Check::Verified,
        ),
        (
            "lzma",
            enc::lzma_alone(&[enc::sample(33, 9000), pattern::bytes(34, 9000)].concat(), 3 << 19, true),
            Check::Verified,
        ),
        ("bz2", d::bzip2(25, 3, 6000), Check::Verified),
        ("7z", d::sevenzip(5, "Trip", 3, 6000, false), Check::Verified),
        ("7z", d::sevenzip(6, "Work", 3, 6000, true), Check::Verified),
        ("7z", d::sevenzip_coded(26, "Docs", 3, 6000, d::SevenZipCoder::Lzma2, true), Check::Verified),
        ("7z", d::sevenzip_coded(27, "Work", 3, 6000, d::SevenZipCoder::UnknownNoise, false), Check::StructureOk),
        (
            "zip",
            enc::zip(&[("a.txt", enc::sample(35, 9000)), ("b.bin", pattern::bytes(36, 6000))], 14, true),
            Check::Verified,
        ),
        (
            "zip",
            enc::zip(&[("a.txt", enc::sample(37, 9000)), ("b.bin", pattern::bytes(38, 6000))], 14, false),
            Check::Verified,
        ),
        (
            "zip",
            enc::zip(&[("a.txt", enc::sample(39, 9000)), ("b.bin", pattern::bytes(40, 6000))], 12, false),
            Check::Verified,
        ),
        ("rar", d::rar5(7, "Clips", 3, 6000, false), Check::Verified),
        ("rar", rk::archive(8, "Clips", 3, 6000, RarVersion::V50, RarOptions::default()), Check::Verified),
        (
            "rar",
            rk::archive(
                28,
                "Clips",
                3,
                6000,
                RarVersion::V50,
                RarOptions { password: Some("pw"), ..RarOptions::default() },
            ),
            Check::StructureOk,
        ),
        ("rar", d::rar4(9, "Clips", 3, 6000, false), Check::Verified),
        ("rar", rk::archive(10, "Clips", 3, 6000, RarVersion::V29, RarOptions::default()), Check::Verified),
        ("rar", rk::archive(29, "Clips", 3, 6000, RarVersion::V20, RarOptions::default()), Check::Verified),
        ("rar", rk::archive(30, "Clips", 3, 6000, RarVersion::V15, RarOptions::default()), Check::Verified),
        ("rar", rk::archive(31, "CLIPS", 3, 6000, RarVersion::V13, RarOptions::default()), Check::Verified),
        ("pst", d::pst(11, 8), Check::Verified),
        ("cab", d::cab(12, "Driver", 3, 15_000, true), Check::Verified),
        ("cab", d::cab(13, "Driver", 3, 15_000, false), Check::StructureOk),
        ("cab", packed_cab(24, &d::CabMethod::Mszip, true), Check::Verified),
        ("cab", packed_cab(25, &lzx_cab(), true), Check::Verified),
        ("cab", packed_cab(26, &lzx_cab(), false), Check::StructureOk),
        ("iso", d::iso(14, "HOLIDAY_2024", 3, 9000), Check::StructureOk),
        ("djvu", d::djvu(15, 1, 12_000), Check::StructureOk),
        ("djvu", d::djvu(16, 3, 6000), Check::StructureOk),
        ("kdbx", d::kdbx(17, true, 15_000), Check::StructureOk),
        ("one", d::onenote(18, 15_000), Check::StructureOk),
        ("wpd", d::wordperfect(19, true, 15_000), Check::StructureOk),
        ("mobi", d::mobi(20, "The Long Road", 4, 4000), Check::StructureOk),
        ("vcf", d::vcf(21, 12), Check::StructureOk),
        ("ics", d::ics(22, "Family", 15), Check::StructureOk),
        ("html", d::html(23, "Recipes", 12_000), Check::StructureOk),
    ]
}

/// Whether an intruder in the middle can be told from content: not in a
/// tar or a CD image, nor in a cabinet without checksums (files in an
/// archive can be any bytes, and a cabinet's codes carry no check), nor in
/// formats that embed pictures as they are (OneNote, WordPerfect, Mobipocket).
fn content_checked(ext: &str, check: Check) -> bool {
    !(matches!(ext, "tar" | "iso" | "one" | "wpd" | "mobi") || ext == "cab" && check == Check::StructureOk)
}

/// A cabinet of two files in one compressed folder.
fn packed_cab(seed: u64, method: &d::CabMethod, sums: bool) -> Vec<u8> {
    let (a, b) = (d::cab_sample(seed, 50_000), d::cab_sample(seed + 1, 21_000));
    d::cab_packed(&[("Driver\\a.sys", &a), ("Driver\\b.inf", &b)], method, sums)
}

/// LZX with all three kinds of block and the E8 translation.
fn lzx_cab() -> d::CabMethod {
    use foundling_testkit::cabpack::{Lzx, LzxBlock};
    let kinds = vec![LzxBlock::Aligned, LzxBlock::Verbatim, LzxBlock::Uncompressed];
    d::CabMethod::Lzx(Lzx { window_bits: 21, e8: Some(1 << 20), kinds, block_len: 24_000 })
}

/// Files of the formats that were there before, for cross-checks.
fn older() -> Vec<Vec<u8>> {
    vec![
        samples::jpeg(40, 320, 240, Some(&Exif::canon("2024:06:01 12:30:10"))),
        samples::png(41, 100, 80),
        samples::pdf(44, 5000),
        samples::docx(45, 5000),
        media::office(46, media::Office::Doc, "Letter", 20_000),
        media::mp3(47, 100, Some(("Band", "Song")), true),
        media::eml(48, "Hello there", 0),
        media::sqlite(49, 10),
        c::gif(50, 60, 40, 1),
        c::ogg_vorbis(51, 4, "Band", "Song"),
    ]
}

#[test]
fn every_document_format_is_found_whole_with_its_exact_length() {
    let files = fixtures();
    let mut disk = Disk::new(16);
    let placed: Vec<usize> = files.iter().map(|(_, d, _)| disk.put(d)).collect();
    let old: Vec<usize> = older().iter().map(|d| disk.put(d)).collect();
    let found = disk.carve();
    for ((ext, data, check), off) in files.iter().zip(&placed) {
        let f = at(&found, *off).unwrap_or_else(|| panic!("no {ext} at {off:#x}: {}", list(&found)));
        assert_eq!(f.carved.ext, *ext, "format at {off:#x}");
        assert_eq!(f.carved.len, data.len() as u64, "{ext} at {off:#x} length");
        assert_eq!(f.carved.check, *check, "{ext} at {off:#x} check");
    }
    for off in &old {
        assert!(at(&found, *off).is_some_and(|f| whole(f.carved.check)), "older file at {off:#x}: {}", list(&found));
    }
    // Nothing else: no file found inside another, of any format.
    assert_eq!(found.len(), files.len() + old.len(), "{}", list(&found));
}

#[test]
fn names_come_from_content() {
    let mut disk = Disk::new(4);
    let t = disk.put(&d::tar(1, "Holiday photos", 2, 3000));
    let g = disk.put(&d::gzip(&pattern::bytes(2, 9000), Some("report.pdf")));
    let tg = disk.put(&d::gzip(&d::tar(3, "Project", 2, 3000), Some("project.tar")));
    let sz = disk.put(&d::sevenzip(5, "Trip", 2, 3000, false));
    let r5 = disk.put(&rk::archive(6, "Summer", 2, 3000, RarVersion::V50, RarOptions::default()));
    let r4 = disk.put(&d::rar4(7, "Winter", 2, 3000, false));
    let iso = disk.put(&d::iso(8, "HOLIDAY_2024", 1, 3000));
    let mo = disk.put(&d::mobi(9, "The Long Road", 2, 3000));
    let vc = disk.put(&d::vcf(10, 1));
    let ic = disk.put(&d::ics(11, "Family", 2));
    let ht = disk.put(&d::html(12, "Grandma&#39;s recipes", 3000));
    let rt = disk.put(&d::rtf(4, "Caf\\'e9 plans", 5000));
    let found = disk.carve();
    let name = |off| file_name(at(&found, off).unwrap_or_else(|| panic!("{off:#x}: {}", list(&found))));
    assert!(name(t).starts_with("2024-06-01 12-30-10 Holiday photos ("), "{}", name(t));
    assert!(name(t).ends_with(".tar"), "{}", name(t));
    assert!(name(g).starts_with("2024-06-01 12-30-10 report.pdf ("), "{}", name(g));
    assert!(name(g).ends_with(".gz"), "{}", name(g));
    assert!(name(tg).starts_with("2024-06-01 12-30-10 project ("), "{}", name(tg));
    assert!(name(tg).ends_with(".tar.gz"), "{}", name(tg));
    assert!(name(sz).starts_with("2024-06-01 12-30-10 Trip ("), "{}", name(sz));
    assert!(name(r5).starts_with("2024-06-01 12-30-10 Summer ("), "{}", name(r5));
    assert!(name(r4).starts_with("2024-06-01 12-30-10 Winter ("), "{}", name(r4));
    assert!(name(iso).starts_with("2024-06-01 12-30-10 HOLIDAY 2024 ("), "{}", name(iso));
    assert!(name(mo).starts_with("2024-06-01 12-30-10 The Long Road ("), "{}", name(mo));
    assert!(name(vc).starts_with("Ann Example 0 ("), "{}", name(vc));
    assert!(name(ic).starts_with("Family ("), "{}", name(ic));
    assert!(name(ht).starts_with("Grandma's recipes ("), "{}", name(ht));
    assert!(name(rt).starts_with("2024-06-01 12-30-10 Café plans ("), "{}", name(rt));
}

#[test]
fn containers_are_named_by_what_they_hold() {
    let noise = |seed| pattern::bytes(seed, 6000);
    let zips: Vec<(&str, Vec<u8>)> = vec![
        ("vsdx", samples::zip(&[("[Content_Types].xml", noise(1)), ("visio/document.xml", noise(2))])),
        ("pages", samples::zip(&[("Index/Document.iwa", noise(3)), ("Metadata/Properties.plist", noise(4))])),
        ("numbers", samples::zip(&[("Index/Document.iwa", noise(5)), ("Index/CalculationEngine.iwa", noise(6))])),
        ("key", samples::zip(&[("Index/Document.iwa", noise(7)), ("Index/Slide-1.iwa", noise(8))])),
        ("kra", samples::zip(&[("mimetype", b"application/x-krita".to_vec()), ("maindoc.xml", noise(9))])),
        ("ora", samples::zip(&[("mimetype", b"image/openraster".to_vec()), ("stack.xml", noise(10))])),
        (
            "odg",
            samples::zip(&[
                ("mimetype", b"application/vnd.oasis.opendocument.graphics".to_vec()),
                ("content.xml", noise(11)),
            ]),
        ),
        (
            "sketch",
            samples::zip(&[("document.json", noise(12)), ("meta.json", noise(13)), ("pages/1.json", noise(14))]),
        ),
        ("vsd", media::cfb(&[("VisioDocument", noise(15))])),
        ("pub", media::cfb(&[("Contents", noise(16)), ("Quill/", Vec::new())])),
        ("wps", media::cfb(&[("MatOST", noise(17)), ("CONTENTS", noise(18))])),
    ];
    let mut disk = Disk::new(4);
    let placed: Vec<usize> = zips.iter().map(|(_, z)| disk.put(z)).collect();
    let found = disk.carve();
    for ((ext, data), off) in zips.iter().zip(placed) {
        let f = at(&found, off).unwrap_or_else(|| panic!("no {ext}: {}", list(&found)));
        assert_eq!((f.carved.ext, f.carved.len), (*ext, data.len() as u64), "{}", list(&found));
        assert!(whole(f.carved.check), "{ext}: {:?}", f.carved.check);
    }
}

#[test]
fn formats_without_a_recorded_end_are_reported_damaged() {
    // KDBX 3.1, KeePass 1, WordPerfect 5, Access and Outlook Express don't
    // record where they end: found, with a guessed length, never whole.
    let mut kdb = vec![0x03, 0xD9, 0xA2, 0x9A, 0x65, 0xFB, 0x4B, 0xB5, 2, 0, 0, 0, 4, 0, 3, 0];
    kdb.extend(pattern::bytes(1, 18_000 - 16));
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("kdbx", d::kdbx(1, false, 15_000)),
        ("kdb", kdb),
        ("wpd", d::wordperfect(2, false, 15_000)),
        ("mdb", d::mdb(3, 6)),
        ("dbx", d::dbx(4, 14_000)),
    ];
    let mut disk = Disk::new(4);
    let placed: Vec<usize> = files.iter().map(|(_, f)| disk.put(f)).collect();
    let found = disk.carve();
    for ((ext, data), off) in files.iter().zip(placed) {
        let f = at(&found, off).unwrap_or_else(|| panic!("no {ext}: {}", list(&found)));
        assert_eq!(f.carved.ext, *ext);
        assert!(matches!(f.carved.check, Check::DamagedFrom { .. }), "{ext}: {:?}", f.carved.check);
        // The guess keeps everything: it runs to the blank slack.
        assert_eq!(f.carved.len, data.len().next_multiple_of(512) as u64, "{ext}");
    }
    assert_eq!(found.len(), files.len(), "{}", list(&found));
}

#[test]
fn text_formats_leave_plain_text_alone() {
    // A letter that mentions a card, a page and a calendar in its middle
    // is still one text file; and cards in the middle of a contacts file
    // aren't separate files.
    let mut letter = d::words(1, 3000).into_bytes();
    letter.extend(b"\nBEGIN:VCARD\r\nFN:Not a card\r\nEND:VCARD\r\n<html><title>x</title></html>\n");
    letter.extend(d::words(2, 3000).into_bytes());
    let mut disk = Disk::new(2);
    let a = disk.put(&letter);
    let b = disk.put(&d::vcf(3, 40));
    let found = disk.carve();
    assert_eq!(found.len(), 2, "{}", list(&found));
    assert_eq!(at(&found, a).map(|f| f.carved.ext), Some("txt"), "{}", list(&found));
    assert_eq!(at(&found, b).map(|f| (f.carved.ext, f.carved.check)), Some(("vcf", Check::StructureOk)));
}

#[test]
fn cut_off_documents_are_not_reported_whole() {
    for (ext, data, _) in fixtures() {
        // The disk ends part-way through the file.
        let mut disk = Disk::new(1);
        let off = disk.next;
        let keep = (data.len() * 2 / 3).max(CLUSTER);
        disk.bytes.truncate(off + keep);
        disk.bytes[off..].copy_from_slice(&data[..keep]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            assert!(
                !whole(f.carved.check) || f.carved.end_uncertain,
                "{ext} cut at {keep} of {}: {}",
                data.len(),
                list(&found)
            );
        }
    }
}

#[test]
fn overwritten_documents_are_not_reported_whole() {
    let intruder = samples::png(99, 64, 64);
    for (ext, data, _) in fixtures().into_iter().filter(|f| content_checked(f.0, f.2)) {
        let mut disk = Disk::new(2);
        let off = disk.put(&data);
        // Another file was written over the middle cluster.
        let mid = (data.len() / 2 / CLUSTER).max(1) * CLUSTER;
        let n = intruder.len().min(data.len() - mid);
        disk.bytes[off + mid..off + mid + n].copy_from_slice(&intruder[..n]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            // (A RAR with no end header that stops where it was overwritten
            // is checked as far as it goes, its end uncertain.)
            assert!(!whole(f.carved.check) || f.carved.end_uncertain, "{ext} overwritten at {mid}: {}", list(&found));
        }
    }
}

#[test]
fn overwritten_headers_inside_an_archive_are_noticed() {
    // In a tar, only the member headers can show an intruder: one that
    // lands on a header breaks the chain.
    let data = d::tar(5, "docs", 4, 5000);
    let second = 512 + 512 + 5000usize.next_multiple_of(512);
    let mut disk = Disk::new(2);
    let off = disk.put(&data);
    disk.bytes[off + second..off + second + 512].copy_from_slice(&pattern::bytes(9, 512));
    let found = run(&disk.bytes);
    let f = at(&found, off).expect("tar found");
    assert!(matches!(f.carved.check, Check::DamagedFrom { intact } if intact == second as u64), "{}", list(&found));
}

#[test]
fn headers_followed_by_noise_are_not_files() {
    let mut disk = Disk::new(8);
    let mut decoys = Vec::new();
    for (i, (ext, data, _)) in fixtures().into_iter().enumerate() {
        let mut d = data[..64.min(data.len())].to_vec();
        d.extend(pattern::bytes(500 + i as u64, 3 * CLUSTER));
        decoys.push((ext, disk.put(&d)));
    }
    let found = disk.carve();
    for (ext, off) in decoys {
        if let Some(f) = at(&found, off) {
            assert!(!whole(f.carved.check), "{ext} decoy taken for a whole file: {}", list(&found));
        }
    }
}

#[test]
fn noise_and_near_misses_find_nothing() {
    let mut disk = Disk::new(4);
    // Blocks that start like a name (as tar and Mobipocket headers do),
    // then zeros or noise.
    for i in 0..64u64 {
        let mut b = format!("name{i}.txt").into_bytes();
        b.resize(512, 0);
        if i % 2 == 1 {
            b[100..].copy_from_slice(&pattern::bytes(i, 412));
        }
        disk.put(&b);
    }
    let found = disk.carve();
    assert!(found.is_empty(), "{}", list(&found));
}

#[test]
fn first_bytes_cover_matches() {
    // Every format that matches a real file's head lists that first byte,
    // so the dispatch table never hides a format from a block it matches.
    let mut heads: Vec<Vec<u8>> = fixtures().into_iter().map(|f| f.1).collect();
    heads.extend(older());
    for data in heads {
        let mut h = [0u8; 32];
        h.copy_from_slice(&data[..32]);
        for f in formats::all() {
            if f.matches(&h) {
                assert!(f.first_bytes().is_none_or(|b| b.contains(&h[0])), "{} matches {:02x?}", f.name(), &h[..4]);
            }
        }
        let d = Dispatch::new(formats::all());
        let direct = formats::all().iter().find(|f| f.matches(&h)).map(|f| f.name());
        assert_eq!(d.find(&h).map(|f| f.name()), direct);
    }
}

#[test]
fn deleted_files_are_judged_by_their_content() {
    // How a deleted file found by its name is checked (`format_for_name`).
    let judge = |name: &str, data: &[u8]| {
        let src = MemSource::new(data.to_vec());
        let space = SearchSpace::whole(data.len() as u64);
        check_file(format_for_name(name).expect("judged by content"), &Reader::new(&src, &space))
    };
    let judged: Vec<(&str, Vec<u8>)> = vec![
        ("a.gz", d::gzip(&pattern::bytes(1, 20_000), None)),
        ("a.7z", d::sevenzip(2, "x", 2, 9000, false)),
        ("a.xz", d::xz(10, 2, 9000)),
        ("a.tar", d::tar(12, "x", 3, 5000)),
        ("a.rtf", d::rtf(13, "x", 9000)),
        ("a.iso", d::iso(14, "X", 2, 9000)),
        ("a.bz2", d::bzip2(11, 2, 9000)),
        ("a.rar", d::rar5(3, "x", 2, 9000, false)),
        ("b.rar", rk::archive(4, "x", 2, 9000, RarVersion::V29, RarOptions::default())),
        ("c.rar", rk::archive(5, "X", 2, 9000, RarVersion::V13, RarOptions::default())),
        ("mail.pst", d::pst(5, 6)),
        ("setup.cab", d::cab(6, "x", 2, 9000, true)),
        ("driver.cab", packed_cab(15, &lzx_cab(), true)),
        ("update.cab", packed_cab(16, &d::CabMethod::Mszip, false)),
        ("disc.iso", d::iso(7, "DISC", 2, 9000)),
        ("book.djvu", d::djvu(8, 2, 9000)),
        ("notes.one", d::onenote(9, 9000)),
    ];
    for (name, data) in judged {
        match judge(name, &data) {
            FileCheck::Parsed(c) => assert!(whole(c.check) && c.len == data.len() as u64, "{name}: {c:?}"),
            other => panic!("{name}: {other:?}"),
        }
        let cut = &data[..data.len() * 2 / 3];
        match judge(name, cut) {
            FileCheck::Parsed(c) => assert!(!whole(c.check), "{name} cut: {c:?}"),
            FileCheck::Rejected(_) => {}
            FileCheck::Unknown => panic!("{name} cut: unknown"),
        }
    }
}

/// Real cabinets, if a folder of them is named in `FOUNDLING_CAB_SAMPLES`
/// (they aren't part of the repository): each must be found whole, with
/// its exact length, its folders decoding cleanly (verified when its blocks
/// have checksums).
#[test]
fn sample_cabinets_are_whole() {
    let Some(dir) = std::env::var_os("FOUNDLING_CAB_SAMPLES") else { return };
    for e in std::fs::read_dir(dir).expect("samples folder") {
        let path = e.expect("entry").path();
        let data = std::fs::read(&path).expect("sample");
        let src = MemSource::new(data.clone());
        let space = SearchSpace::whole(data.len() as u64);
        match check_file(format_for_name("a.cab").expect("cab"), &Reader::new(&src, &space)) {
            FileCheck::Parsed(c) => {
                assert_eq!(c.len, data.len() as u64, "{}", path.display());
                assert!(whole(c.check), "{}: {:?}", path.display(), c.check);
            }
            other => panic!("{}: {other:?}", path.display()),
        }
    }
}
