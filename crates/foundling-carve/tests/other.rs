//! Recovery of activity files, fonts, medical images, archives, programs and project files.
//! Check lengths, verdicts and false matches on truncated or overwritten files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Category, Check, Dispatch, FileCheck, Reader, SearchSpace, carve, check_file, file_name,
    format_for_name, formats,
};
use foundling_testkit::other as o;
use foundling_testkit::samples::{self, Exif};
use foundling_testkit::{carving as c, documents as d, media, pattern};

const CLUSTER: usize = 4096;

struct Disk {
    bytes: Vec<u8>,
    next: usize,
}

impl Disk {
    fn new(mb: usize) -> Self {
        Self { bytes: pattern::bytes(4243, mb << 20), next: CLUSTER * 4 }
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

fn riff_ani() -> Vec<u8> {
    o::riff(51, b"ACON", (b"anih", pattern::bytes(1, 36)), 20)
}
fn riff_qcp() -> Vec<u8> {
    o::riff(52, b"QLCM", (b"fmt ", pattern::bytes(2, 150)), 20)
}
fn riff_cdr() -> Vec<u8> {
    o::riff(53, b"CDR9", (b"vrsn", vec![0x84, 3]), 20)
}

/// (extension, file, the verdict a whole one gets).
fn fixtures() -> Vec<(&'static str, Vec<u8>, Check)> {
    vec![
        ("fit", o::fit(1, 2000), Check::Verified),
        ("ttf", o::ttf(2, "Holiday Sans", 20_000, false), Check::Verified),
        ("otf", o::ttf(3, "Holiday Serif", 20_000, true), Check::Verified),
        ("woff", o::woff(4, "Web Sans", 20_000), Check::Verified),
        ("woff2", o::woff2(5, "Web Serif", 15_000), Check::StructureOk),
        ("emf", o::emf(6, 80, "Paint", "Holiday card"), Check::StructureOk),
        ("wmf", o::wmf(7, 80), Check::StructureOk),
        ("icc", o::icc(8, "Display P3", true, 4000), Check::Verified),
        ("icc", o::icc(9, "sRGB IEC61966-2.1", false, 4000), Check::StructureOk),
        ("dcm", o::dicom(10, "Knee X-ray", 20_000), Check::StructureOk),
        ("exe", o::pe(11, 3, true), Check::Verified),
        ("exe", o::pe(12, 2, false), Check::StructureOk),
        ("elf", o::elf(13, 15_000), Check::StructureOk),
        ("macho", o::macho(14, false), Check::StructureOk),
        ("macho", o::macho(15, true), Check::StructureOk),
        ("crt", o::pem_chain(16, "www.example.org", 2), Check::StructureOk),
        ("asc", o::pgp_armor(17, 3000), Check::Verified),
        ("cer", o::certificate(18, "Ann Example"), Check::StructureOk),
        ("pfx", o::pfx(19, 3000), Check::StructureOk),
        ("ppk", o::ppk(20, "rsa-key-20240601"), Check::StructureOk),
        ("svg", o::svg(21, "Garden plan", 300), Check::StructureOk),
        ("gpx", o::gpx(22, "Morning run", 200), Check::StructureOk),
        ("json", o::json(23, 150), Check::StructureOk),
        ("eps", o::postscript(24, "Logo", 300, true), Check::StructureOk),
        ("ps", o::postscript(25, "Flyer", 300, false), Check::StructureOk),
        ("eps", o::dos_eps(26, "Badge"), Check::StructureOk),
        ("chm", o::chm(27, 20_000), Check::StructureOk),
        ("emlx", o::emlx(28, "Dinner on Friday", 6000), Check::StructureOk),
        ("blend", o::blend(29, 60), Check::StructureOk),
        ("flp", o::flp(30, 400), Check::StructureOk),
        ("3ds", o::three_ds(31, 15_000), Check::StructureOk),
        ("deb", o::deb(32, 15_000), Check::StructureOk),
        ("rpm", o::rpm(33, "bash-5.1-2.fc34", 15_000), Check::Verified),
        ("wim", o::wim(34, "Windows 11 Home", 3, 6000), Check::StructureOk),
        ("arj", o::arj(35, 3, 6000), Check::Verified),
        ("lzh", o::lzh(36, 3, 6000), Check::Verified),
        ("sit", o::stuffit(37, "Letters", 3, 6000), Check::StructureOk),
        ("zst", o::zstd(38, 3, 6000), Check::StructureOk),
        ("lz4", o::lz4(39, 3, 6000), Check::StructureOk),
        ("jsonlz4", o::mozlz4(40, 8000), Check::StructureOk),
        ("lzo", o::lzop(41, "notes.txt", 4, 4000), Check::Verified),
        ("torrent", o::torrent(42, "Holiday video.mp4", 400), Check::StructureOk),
        ("pcap", o::pcap(43, 40), Check::StructureOk),
        ("pcapng", o::pcapng(44, 40), Check::StructureOk),
        ("fits", o::fits(45, "M31", 100, 80), Check::StructureOk),
        ("mat", o::mat(46, 6000), Check::StructureOk),
        ("par2", o::par2(47, 5), Check::Verified),
        ("nes", o::nes(48, 1, 1), Check::StructureOk),
        ("dxf", o::dxf(49, 200), Check::StructureOk),
        ("stl", o::stl(50, "Bracket", 100), Check::StructureOk),
        ("xcf", o::xcf(54, 150, 100, false), Check::Verified),
        ("xcf", o::xcf(55, 150, 100, true), Check::Verified),
        ("ani", riff_ani(), Check::StructureOk),
        ("qcp", riff_qcp(), Check::StructureOk),
        ("cdr", riff_cdr(), Check::StructureOk),
    ]
}

/// Whether an intruder in the middle can be told from content: not in
/// code (programs without a checksum), sample data in RIFF chunks, or a
/// version 2 colour profile's tags; and not in files of two clusters or
/// less, whose middle is their end.
fn content_checked(ext: &str, data: &[u8], check: Check) -> bool {
    data.len() > 2 * CLUSTER
        && !matches!(ext, "elf" | "macho" | "ani" | "qcp" | "cdr")
        && !(matches!(ext, "exe" | "icc") && check == Check::StructureOk)
}

/// Pixels and samples can be any bytes: a header followed by
/// noise of the right length passes for these (as for WAV).
const RAW: &[&str] = &["nes", "ani", "qcp", "cdr"];

/// Files of the formats that were there before, for cross-checks.
fn older() -> Vec<Vec<u8>> {
    vec![
        samples::jpeg(60, 320, 240, Some(&Exif::canon("2024:06:01 12:30:10"))),
        samples::png(61, 100, 80),
        samples::pdf(62, 5000),
        samples::docx(63, 5000),
        media::office(64, media::Office::Doc, "Letter", 20_000),
        media::mp3(65, 100, Some(("Band", "Song")), true),
        media::eml(66, "Hello there", 0),
        c::gif(67, 60, 40, 1),
        d::tar(68, "photos", 3, 5000),
        d::gzip(&pattern::bytes(69, 20_000), Some("notes.bin")),
        d::html(70, "Recipes", 12_000),
        d::vcf(71, 12),
    ]
}

#[test]
fn every_other_format_is_found_whole_with_its_exact_length() {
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
fn names_and_dates_come_from_content() {
    let named: Vec<(Vec<u8>, &str, bool)> = vec![
        (o::fit(1, 50), "Activity", true),
        (o::ttf(2, "Holiday Sans", 3000, false), "Holiday Sans", true),
        (o::woff(3, "Web Sans", 3000), "Web Sans", true),
        (o::woff2(23, "Web Serif", 3000), "Web Serif", true),
        (o::emf(4, 5, "Paint", "Holiday card"), "Holiday card", false),
        (o::icc(5, "Display P3", true, 100), "Display P3", false),
        (o::icc(6, "sRGB IEC61966-2.1", false, 100), "sRGB IEC61966-2.1", false),
        (o::dicom(7, "Knee X-ray", 2000), "Knee X-ray", true),
        (o::pem_chain(8, "www.example.org", 1), "www.example.org", false),
        (o::certificate(9, "Ann Example"), "Ann Example", false),
        (o::ppk(10, "rsa-key-20240601"), "rsa-key-20240601", false),
        (o::svg(11, "Garden plan", 20), "Garden plan", false),
        (o::gpx(12, "Morning run", 20), "Morning run", true),
        (o::postscript(13, "Logo", 20, true), "Logo", false),
        (o::emlx(14, "Dinner on Friday", 300), "Dinner on Friday", true),
        (o::rpm(15, "bash-5.1-2.fc34", 3000), "bash-5.1-2.fc34", false),
        (o::wim(16, "Windows 11 Home", 1, 2000), "Windows 11 Home", false),
        (o::arj(17, 1, 2000), "BACKUP", false),
        (o::stuffit(18, "Letters", 1, 2000), "Letters", false),
        (o::lzop(19, "notes.txt", 2, 2000), "notes.txt", false),
        (o::torrent(20, "Holiday video.mp4", 10), "Holiday video.mp4", false),
        (o::fits(21, "M31", 20, 20), "M31", true),
        (o::stl(22, "Bracket", 5), "Bracket", false),
    ];
    let mut disk = Disk::new(4);
    let placed: Vec<usize> = named.iter().map(|(d, _, _)| disk.put(d)).collect();
    let found = disk.carve();
    for ((_, want, dated), off) in named.iter().zip(placed) {
        let f = at(&found, off).unwrap_or_else(|| panic!("{want} at {off:#x}: {}", list(&found)));
        let name = file_name(f);
        let expect = if *dated { format!("2024-06-01 12-30-10 {want} (") } else { format!("{want} (") };
        assert!(name.starts_with(&expect), "{name}");
    }
}

#[test]
fn files_programs_save_inside_other_containers_are_named() {
    let noise = |seed| pattern::bytes(seed, 6000);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("blend", d::gzip(&o::blend(1, 20), None)),
        (
            "als",
            d::gzip(
                &[b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Ableton MajorVersion=\"5\">".to_vec(), noise(2)]
                    .concat(),
                None,
            ),
        ),
        (
            "gnucash",
            d::gzip(&[b"<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<gnc-v2\n".to_vec(), noise(3)].concat(), None),
        ),
        ("xlr", media::cfb(&[("WksSSWorkBook", noise(4))])),
        ("sdw", media::cfb(&[("StarWriterDocument", noise(5))])),
        ("qpw", media::cfb(&[("NativeContent_MAIN", noise(6))])),
        ("xrns", samples::zip(&[("Song.xml", noise(7)), ("SampleData/x.flac", noise(8))])),
        ("sh3d", samples::zip(&[("Home", noise(9)), ("Home.xml", noise(10))])),
    ];
    let mut disk = Disk::new(4);
    let placed: Vec<usize> = files.iter().map(|(_, f)| disk.put(f)).collect();
    let found = disk.carve();
    for ((ext, data), off) in files.iter().zip(placed) {
        let f = at(&found, off).unwrap_or_else(|| panic!("no {ext}: {}", list(&found)));
        assert_eq!((f.carved.ext, f.carved.len), (*ext, data.len() as u64), "{}", list(&found));
        assert!(whole(f.carved.check), "{ext}: {:?}", f.carved.check);
    }
}

#[test]
fn cut_off_files_are_not_reported_whole() {
    for (ext, data, _) in fixtures() {
        // The disk ends part-way through the file.
        let mut disk = Disk::new(1);
        let off = disk.next;
        let keep = data.len() * 2 / 3;
        disk.bytes.truncate(off + keep);
        disk.bytes[off..].copy_from_slice(&data[..keep]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            assert!(!whole(f.carved.check), "{ext} cut at {keep} of {}: {}", data.len(), list(&found));
        }
    }
}

#[test]
fn overwritten_files_are_not_reported_whole() {
    let intruder = samples::png(99, 64, 64);
    for (ext, data, check) in fixtures().into_iter().filter(|f| content_checked(f.0, &f.1, f.2)) {
        let mut disk = Disk::new(2);
        let off = disk.put(&data);
        // Another file was written over the middle cluster.
        let mid = (data.len() / 2 / CLUSTER).max(1) * CLUSTER;
        let n = intruder.len().min(data.len() - mid);
        disk.bytes[off + mid..off + mid + n].copy_from_slice(&intruder[..n]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            assert!(!whole(f.carved.check), "{ext} ({check:?}) overwritten at {mid}: {}", list(&found));
        }
    }
}

#[test]
fn headers_followed_by_noise_are_not_files() {
    let mut disk = Disk::new(8);
    let mut decoys = Vec::new();
    for (i, (ext, data, _)) in fixtures().into_iter().enumerate().filter(|(_, f)| !RAW.contains(&f.0)) {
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
fn signatures_late_in_a_block_are_found() {
    // A DICOM file's preamble is often all zeros: the block's first bytes
    // say nothing, and the signature sits 128 bytes in.
    let dcm = o::dicom(1, "Chest", 9000);
    assert!(dcm[..128].iter().all(|&b| b == 0));
    let mut disk = Disk::new(2);
    let a = disk.put(&dcm);
    let b = disk.put(&o::emf(2, 10, "Draw", "Map"));
    let found = disk.carve();
    assert_eq!(
        at(&found, a).map(|f| (f.carved.ext, f.carved.len)),
        Some(("dcm", dcm.len() as u64)),
        "{}",
        list(&found)
    );
    assert_eq!(at(&found, b).map(|f| f.carved.ext), Some("emf"), "{}", list(&found));
    // And a late signature inside another file is where it was cut.
    let mut tar = d::tar(3, "scans", 2, 20_000);
    let into = 512 + 512 + 8192;
    tar[into..into + 4096].copy_from_slice(&dcm[..4096]);
    let mut disk = Disk::new(2);
    let t = disk.put(&tar);
    let found = disk.carve();
    assert!(at(&found, t).is_some_and(|f| f.carved.ext == "tar"), "{}", list(&found));
}

#[test]
fn installers_with_appended_data_are_not_whole_without_it() {
    let mut exe = o::pe(1, 2, false);
    let image = exe.len();
    let mut payload = vec![0, 0, 0, 0];
    payload.extend(b"\xEF\xBE\xAD\xDENullsoftInst");
    payload.extend(pattern::bytes(2, 20_000));
    exe.extend(payload);
    let mut disk = Disk::new(2);
    let off = disk.put(&exe);
    let found = disk.carve();
    let f = at(&found, off).expect("found");
    assert_eq!(f.carved.check, Check::DamagedFrom { intact: image as u64 });
    assert!(f.carved.len >= exe.len() as u64, "{}", list(&found));

    // A checksummed stub with an installer-specific payload (NSIS) is still
    // caught as having appended data, while a checksummed standalone EXE
    // followed by an unrelated ZIP stays Verified.
    let mut nsis = o::pe(3, 2, true);
    let nsis_image = nsis.len();
    nsis.extend([0, 0, 0, 0]);
    nsis.extend(b"\xEF\xBE\xAD\xDENullsoftInst");
    nsis.extend(pattern::bytes(4, 16_000));
    let mut disk = Disk::new(2);
    let nsis_off = disk.put(&nsis);
    let found = disk.carve();
    let f = at(&found, nsis_off).expect("nsis found");
    assert_eq!(f.carved.check, Check::DamagedFrom { intact: nsis_image as u64 });

    let mut plain = o::pe(5, 2, true);
    let plain_image = plain.len();
    plain.extend(b"PK\x03\x04");
    plain.extend(pattern::bytes(6, 8192));
    let mut disk = Disk::new(2);
    let plain_off = disk.put(&plain);
    let found = disk.carve();
    let f = at(&found, plain_off).expect("plain found");
    assert_eq!((f.carved.check, f.carved.len), (Check::Verified, plain_image as u64));
}

#[test]
fn programs_with_appended_data_are_not_whole_without_it() {
    // A self-extracting archive: a program with its payload after the
    // image, which nothing in the program records.
    for (ext, prog) in [("elf", o::elf(1, 15_000)), ("macho", o::macho(2, false)), ("macho", o::macho(3, true))] {
        let image = prog.len();
        let mut sfx = prog;
        sfx.extend(b"PK\x03\x04");
        sfx.extend(pattern::bytes(4, 20_000));
        let mut disk = Disk::new(2);
        let off = disk.put(&sfx);
        let found = disk.carve();
        let f = at(&found, off).unwrap_or_else(|| panic!("no {ext}: {}", list(&found)));
        assert_eq!(f.carved.check, Check::DamagedFrom { intact: image as u64 }, "{ext}: {}", list(&found));
        assert!(f.carved.len > image as u64, "{ext}: {}", list(&found));
    }
    // A payload right at the end of an ELF image (mid-block) is appended
    // data too.
    let prog = o::elf(5, 15_000);
    assert_ne!(prog.len() % 512, 0);
    let mut sfx = prog.clone();
    sfx.extend(b"hsqs");
    sfx.extend(pattern::bytes(6, 20_000));
    let src = MemSource::new(sfx.clone());
    let space = SearchSpace::whole(sfx.len() as u64);
    let FileCheck::Parsed(c) = check_file(&formats::Elf, &Reader::new(&src, &space)) else { panic!("elf") };
    assert_eq!(c.check, Check::DamagedFrom { intact: prog.len() as u64 });
    // Old bytes in the rest of its last cluster (slack) are not: the
    // section headers say where it ends.
    for (ext, prog) in [("elf", o::elf(7, 15_000)), ("macho", o::macho(8, false))] {
        let mut disk = Disk::new(2);
        let off = disk.put(&prog);
        let end = off + prog.len();
        let slack = end.next_multiple_of(CLUSTER) - end;
        disk.bytes[end..end + slack].copy_from_slice(&pattern::bytes(9, slack));
        let found = disk.carve();
        assert_eq!(
            at(&found, off).map(|f| (f.carved.len, f.carved.check)),
            Some((prog.len() as u64, Check::StructureOk)),
            "{ext}: {}",
            list(&found)
        );
    }
    // A program that ends with a NUL past every section (as some packaged
    // builds do), checked on its own, is whole with that byte; on a disk,
    // where zeros fill the rest of the block anyway, it's whole without.
    let mut padded = prog.clone();
    padded.push(0);
    let src = MemSource::new(padded.clone());
    let space = SearchSpace::whole(padded.len() as u64);
    let FileCheck::Parsed(c) = check_file(&formats::Elf, &Reader::new(&src, &space)) else { panic!("elf") };
    assert_eq!((c.len, c.check), (padded.len() as u64, Check::StructureOk));
    let mut disk = Disk::new(2);
    let off = disk.put(&padded);
    let found = disk.carve();
    assert_eq!(
        at(&found, off).map(|f| (f.carved.len, f.carved.check)),
        Some((prog.len() as u64, Check::StructureOk)),
        "{}",
        list(&found)
    );
}

#[test]
fn text_formats_leave_plain_text_alone() {
    // A letter that quotes a key, some XML and some JSON is one text file.
    let mut letter = d::words(1, 3000).into_bytes();
    letter.extend(b"\n-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\n-----END CERTIFICATE-----\n");
    letter.extend(b"<?xml version=\"1.0\"?><note>hi</note>\n{\"a\": 1}\n");
    letter.extend(d::words(2, 3000).into_bytes());
    let mut disk = Disk::new(2);
    let a = disk.put(&letter);
    let found = disk.carve();
    assert_eq!(found.len(), 1, "{}", list(&found));
    assert_eq!(at(&found, a).map(|f| (f.carved.ext, f.carved.len)), Some(("txt", letter.len() as u64)));
}

#[test]
fn noise_and_near_misses_find_nothing() {
    let mut disk = Disk::new(4);
    // Blocks that start like weak signatures, then noise.
    let starts: [&[u8]; 10] = [
        b"MZ\x90\0\x03\0\0\0\x04\0\0\0\xFF\xFF\0\0\xB8\0\0\0\0\0\0\0\x40\0",
        b"!<arch>\n",
        b"-----BEGIN CERTIFICATE-----\n",
        b"{\"name\": \"x\", ",
        b"<?xml version=\"1.0\"?>\n",
        b"d8:announce",
        b"\x60\xEA\x26\0\x1E",
        b"solid x\n facet",
        b"  0\nSECTION\n",
        b"%!PS-Adobe-3.0\n",
    ];
    for (i, s) in starts.iter().enumerate() {
        let mut b = s.to_vec();
        b.extend(pattern::bytes(i as u64, 2 * CLUSTER));
        disk.put(&b);
    }
    let found = disk.carve();
    for f in &found {
        assert!(!whole(f.carved.check), "{}", list(&found));
    }
}

#[test]
fn first_bytes_cover_matches() {
    // Every format that matches a real file's head lists that first byte,
    // so the dispatch table never hides a format from a block it matches.
    let mut heads: Vec<Vec<u8>> = fixtures().into_iter().map(|f| f.1).collect();
    heads.extend(older());
    for data in heads {
        for f in formats::all() {
            let s = f.sig_at() as usize;
            let mut h = [0u8; 32];
            h.copy_from_slice(&data[s..s + 32]);
            if f.matches(&h) {
                assert!(f.first_bytes().is_none_or(|b| b.contains(&h[0])), "{} matches {:02x?}", f.name(), &h[..4]);
            }
        }
        let mut h = [0u8; 32];
        h.copy_from_slice(&data[..32]);
        let d = Dispatch::new(formats::all());
        let direct = formats::all().iter().filter(|f| f.sig_at() == 0).find(|f| f.matches(&h)).map(|f| f.name());
        assert_eq!(d.find(&h).map(|f| f.name()), direct);
    }
}

#[test]
fn programs_and_keys_are_capped() {
    for name in ["pe", "elf", "macho", "pem", "der", "ppk", "xml", "json"] {
        let f = formats::all().iter().find(|f| f.name() == name).expect(name);
        assert!(f.max_per_run().is_some_and(|m| m <= 2000), "{name}");
    }
    let f = formats::all().iter().find(|f| f.name() == "fit").expect("fit");
    assert_eq!(f.max_per_run(), None);
    assert_eq!(formats::all().iter().find(|f| f.name() == "fit").map(|f| f.first_bytes().is_some()), Some(true));
    let _ = Category::Other;
}

#[test]
fn deleted_files_are_judged_by_their_content() {
    // How a deleted file found by its name is checked (`format_for_name`).
    let judge = |name: &str, data: &[u8]| {
        let src = MemSource::new(data.to_vec());
        let space = SearchSpace::whole(data.len() as u64);
        check_file(format_for_name(name).unwrap_or_else(|| panic!("{name} judged")), &Reader::new(&src, &space))
    };
    let judged: Vec<(&str, Vec<u8>)> = vec![
        ("ride.fit", o::fit(1, 500)),
        ("font.ttf", o::ttf(2, "X", 9000, false)),
        ("font.otf", o::ttf(3, "X", 9000, true)),
        ("font.woff", o::woff(4, "X", 9000)),
        ("font.woff2", o::woff2(22, "X", 9000)),
        ("clip.emf", o::emf(5, 20, "a", "b")),
        ("clip.wmf", o::wmf(6, 20)),
        ("screen.icc", o::icc(7, "X", true, 2000)),
        ("help.chm", o::chm(8, 9000)),
        ("scene.blend", o::blend(9, 20)),
        ("model.3ds", o::three_ds(10, 9000)),
        ("tool.deb", o::deb(11, 9000)),
        ("tool.rpm", o::rpm(12, "x", 9000)),
        ("install.wim", o::wim(13, "X", 2, 4000)),
        ("old.arj", o::arj(14, 2, 4000)),
        ("old.lzh", o::lzh(15, 2, 4000)),
        ("old.sit", o::stuffit(16, "X", 2, 4000)),
        ("data.zst", o::zstd(17, 2, 4000)),
        ("data.lz4", o::lz4(18, 2, 4000)),
        ("data.lzo", o::lzop(19, "x", 2, 4000)),
        ("film.torrent", o::torrent(20, "x", 100)),
        ("photo.xcf", o::xcf(21, 100, 70, false)),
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
