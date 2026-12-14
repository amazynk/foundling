//! Photo, video and audio recovery.
//! Check lengths, verdicts and false matches on truncated or overwritten files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{
    CarveOptions, CarvedFile, Check, Dispatch, FileCheck, Reader, SearchSpace, carve, check_file, file_name,
    format_for_name, formats,
};
use foundling_testkit::carving as c;
use foundling_testkit::samples::{self, Exif};
use foundling_testkit::{media, pattern};

const CLUSTER: usize = 4096;

struct Disk {
    bytes: Vec<u8>,
    next: usize,
}

impl Disk {
    fn new(mb: usize) -> Self {
        Self { bytes: pattern::bytes(31337, mb << 20), next: CLUSTER * 4 }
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

fn olympus() -> Exif {
    Exif { make: "OLYMPUS IMAGING CORP.".into(), model: "E-M5".into(), date: "2024:06:01 12:30:10".into() }
}

fn panasonic() -> Exif {
    Exif { make: "Panasonic".into(), model: "DC-GH5".into(), date: "2024:06:01 12:30:10".into() }
}

/// (extension, file, the verdict a whole one gets). Every file is several
/// clusters long, so the damage tests can overwrite its middle.
fn fixtures() -> Vec<(&'static str, Vec<u8>, Check)> {
    vec![
        ("gif", c::gif(1, 120, 90, 3), Check::Verified),
        ("bmp", c::bmp(2, 200, 100), Check::StructureOk),
        ("bmp", c::bmp_rle8(3, 300, 80), Check::StructureOk),
        ("jp2", c::jp2(4, 3, 9000, false), Check::StructureOk),
        ("jp2", c::jp2(5, 2, 9000, true), Check::StructureOk),
        ("j2k", c::j2k(6, 4, 5000), Check::StructureOk),
        ("jxl", c::jxl(7, 20_000), Check::StructureOk),
        ("mng", c::mng(8), Check::Verified),
        ("ico", c::ico(9, &[48, 32, 16]), Check::StructureOk),
        ("icns", c::icns(10), Check::StructureOk),
        ("orf", c::tiff_magic_raw(11, &olympus(), 40_000, *b"RO", true), Check::StructureOk),
        ("rw2", c::tiff_magic_raw(12, &panasonic(), 40_000, [0x55, 0], true), Check::StructureOk),
        ("x3f", c::x3f(13, 30_000), Check::StructureOk),
        ("mrw", c::mrw(14, 100, 160), Check::StructureOk),
        ("m2t", c::mpeg_ts(15, 200, false), Check::StructureOk),
        ("mts", c::mpeg_ts(16, 192, true), Check::StructureOk),
        ("mpg", c::mpeg_ps(17, 20, true), Check::StructureOk),
        ("wmv", c::asf(18, 12, true, "Me", "Holiday"), Check::StructureOk),
        ("wma", c::asf(19, 8, false, "Band", "Song"), Check::StructureOk),
        ("flv", c::flv(20, 40), Check::StructureOk),
        ("ogg", c::ogg_vorbis(21, 8, "Band", "Song"), Check::Verified),
        ("aiff", c::aiff(22, 6000, "Band", "Song"), Check::StructureOk),
        ("aac", c::adts(23, 60), Check::StructureOk),
        ("ape", c::ape(24, 5, 4000, "Band", "Song"), Check::StructureOk),
        ("wv", c::wavpack(25, 8, "Band", "Song"), Check::StructureOk),
        ("mid", c::midi(26, 3, 800), Check::StructureOk),
        ("amr", c::amr(27, 600), Check::StructureOk),
        ("rm", c::realmedia(28, 40, true, "Me", "Clip"), Check::StructureOk),
        ("ra", c::realmedia(29, 30, false, "Band", "Song"), Check::StructureOk),
        ("caf", c::caf(30, 20_000), Check::StructureOk),
        ("au", c::au(31, 20_000), Check::StructureOk),
        ("dsf", c::dsf(32, 20_000), Check::StructureOk),
        ("dff", c::dff(33, 20_000), Check::StructureOk),
        ("dv", c::dv(34, 10), Check::StructureOk),
        ("swf", c::swf(35, 30, false), Check::StructureOk),
        ("swf", c::swf(36, 30, true), Check::Verified),
        ("swf", c::swf_lzma(37, 30, false), Check::Verified),
        ("swf", c::swf_lzma(38, 30, true), Check::Verified),
        ("dpx", c::dpx(37, 20_000), Check::StructureOk),
        ("ppm", c::ppm(38, 80, 60), Check::StructureOk),
    ]
}

/// Files of the formats that were there before, for cross-checks.
fn older() -> Vec<Vec<u8>> {
    vec![
        samples::jpeg(40, 320, 240, Some(&Exif::canon("2024:06:01 12:30:10"))),
        samples::png(41, 100, 80),
        samples::bmff_movie(42, b"isom", 100_000),
        samples::wav(43, 50_000),
        samples::pdf(44, 5000),
        samples::docx(45, 5000),
        samples::tiff_raw(46, &Exif::canon("2024:06:01 12:30:10"), 50_000, samples::RawFlavor::Cr2),
        media::mp3(47, 100, Some(("Band", "Song")), true),
        media::flac(48, 8, "Band", "Song"),
        media::matroska(49, false, 3, "Film", false),
    ]
}

#[test]
fn every_media_format_is_found_whole_with_its_exact_length() {
    let files = fixtures();
    let mut disk = Disk::new(24);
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
fn names_come_from_tags() {
    let mut disk = Disk::new(4);
    let w = disk.put(&c::asf(1, 4, true, "Me", "Holiday"));
    let o = disk.put(&c::ogg_vorbis(2, 4, "Band", "Song"));
    let a = disk.put(&c::ape(3, 2, 3000, "Band", "Other"));
    let r = disk.put(&c::tiff_magic_raw(4, &olympus(), 10_000, *b"RO", true));
    let m = disk.put(&c::mrw(5, 60, 80));
    let found = disk.carve();
    let name = |off| file_name(at(&found, off).unwrap());
    assert!(name(w).starts_with("2024-06-01 12-30-10 Me - Holiday ("), "{}", name(w));
    assert!(name(o).starts_with("2024-06-01 12-30-10 Band - Song ("), "{}", name(o));
    assert!(name(a).starts_with("Band - Other ("), "{}", name(a));
    assert!(name(r).starts_with("2024-06-01 12-30-10 OLYMPUS IMAGING CORP. E-M5 ("), "{}", name(r));
    assert!(name(m).starts_with("2024-06-01 12-30-10 KONICA MINOLTA DYNAX 7D ("), "{}", name(m));
}

#[test]
fn cut_off_media_is_not_reported_whole() {
    for (ext, data, _) in fixtures() {
        // The disk ends part-way through the file.
        let mut disk = Disk::new(1);
        let off = disk.next;
        let keep = (data.len() * 2 / 3).max(CLUSTER);
        disk.bytes.truncate(off + keep);
        disk.bytes[off..].copy_from_slice(&data[..keep]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            assert!(!whole(f.carved.check), "{ext} cut at {keep} of {}: {}", data.len(), list(&found));
        }
    }
}

#[test]
fn overwritten_media_is_not_reported_whole() {
    // RAW sensor data can't be told from other bytes (as for CR2 and NEF).
    let intruder = samples::png(99, 64, 64);
    for (ext, data, _) in fixtures().into_iter().filter(|f| !matches!(f.0, "orf" | "rw2")) {
        let mut disk = Disk::new(2);
        let off = disk.put(&data);
        // Another file was written over the middle cluster.
        let mid = (data.len() / 2 / CLUSTER).max(1) * CLUSTER;
        let n = intruder.len().min(data.len() - mid);
        disk.bytes[off + mid..off + mid + n].copy_from_slice(&intruder[..n]);
        let found = run(&disk.bytes);
        if let Some(f) = at(&found, off) {
            assert!(!whole(f.carved.check), "{ext} overwritten at {mid}: {}", list(&found));
        }
    }
}

#[test]
fn headers_followed_by_noise_are_not_files() {
    let mut disk = Disk::new(8);
    let mut decoys = Vec::new();
    // Pixels and PCM samples can be any bytes, so a header followed by
    // noise of the right length is a whole file as far as anything can
    // tell (as for WAV): those formats aren't decoys.
    let raw = ["bmp", "aiff", "au", "caf", "dsf", "dff", "orf", "rw2", "mrw", "dpx", "ppm"];
    for (i, (ext, data, _)) in fixtures().into_iter().enumerate().filter(|(_, f)| !raw.contains(&f.0)) {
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
fn raw_without_a_recorded_end_is_reported_damaged() {
    let raw = c::tiff_magic_raw(1, &panasonic(), 40_000, [0x55, 0], false);
    let mut disk = Disk::new(2);
    let off = disk.put(&raw);
    let found = disk.carve();
    let f = at(&found, off).expect("rw2 found");
    assert_eq!(f.carved.ext, "rw2");
    assert!(matches!(f.carved.check, Check::DamagedFrom { .. }), "{}", list(&found));
    // Its length runs to the blank slack after it.
    assert_eq!(f.carved.len, raw.len().next_multiple_of(512) as u64);
}

#[test]
fn mpeg_program_stream_without_end_code_and_dvd_navigation() {
    let mut disk = Disk::new(2);
    let a = disk.put(&c::mpeg_ps(1, 30, false));
    // A DVD title: the first pack carries navigation (private stream 2).
    let mut vob = c::mpeg_ps(2, 30, false);
    let pes = 14 + 18;
    assert_eq!(vob[pes..pes + 4], [0, 0, 1, 0xE0]);
    vob[pes + 3] = 0xBF;
    let b = disk.put(&vob);
    let found = disk.carve();
    let f = at(&found, a).unwrap();
    assert_eq!((f.carved.ext, f.carved.len, f.carved.check), ("mpg", 30 * 2048, Check::StructureOk));
    let f = at(&found, b).unwrap();
    assert_eq!((f.carved.ext, f.carved.len, f.carved.check), ("vob", 30 * 2048, Check::StructureOk));
}

#[test]
fn first_bytes_cover_matches() {
    // Every format that matches a real file's head lists that first byte,
    // so the dispatch table never hides a format from a block it matches.
    let mut heads: Vec<Vec<u8>> = fixtures().into_iter().map(|f| f.1).collect();
    heads.extend(older());
    heads.push(media::eml(1, "Hello", 0));
    heads.push(media::sqlite(2, 10));
    heads.push(media::psd(3, 16, 16, "x"));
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
    for (name, data) in [
        ("song.ogg", c::ogg_vorbis(1, 6, "Band", "Song")),
        ("clip.wmv", c::asf(2, 6, true, "Me", "Clip")),
        ("anim.gif", c::gif(3, 40, 30, 2)),
        ("track.wv", c::wavpack(4, 4, "Band", "Song")),
    ] {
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
    // Streams with no recorded end aren't judged this way.
    assert!(format_for_name("a.mts").is_none() && format_for_name("a.flv").is_none());
}

#[test]
fn gif_with_excess_lzw_pixels_is_not_verified() {
    let mut gif = c::gif(99, 10, 10, 1);
    // Image descriptor sits right after header (13) + GCT (768) + NETSCAPE (19) + GCE (8).
    assert_eq!(gif[808], 0x2C);
    // Shrink declared image width/height to 9x9 while keeping the 100-pixel LZW stream.
    gif[813..815].copy_from_slice(&9u16.to_le_bytes());
    gif[815..817].copy_from_slice(&9u16.to_le_bytes());
    let src = MemSource::new(gif.clone());
    let space = SearchSpace::whole(gif.len() as u64);
    let FileCheck::Parsed(carved) = check_file(&formats::Gif, &Reader::new(&src, &space)) else {
        panic!("expected GIF to parse");
    };
    assert_eq!(carved.check, Check::DecodeFailed);
}

#[test]
fn aiff_without_ssnd_is_rejected() {
    for kind in [b"AIFF", b"AIFC"] {
        let mut comm = Vec::new();
        comm.extend_from_slice(&2u16.to_be_bytes());
        comm.extend_from_slice(&1000u32.to_be_bytes());
        comm.extend_from_slice(&16u16.to_be_bytes());
        comm.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        let mut form = b"FORM".to_vec();
        form.extend_from_slice(&((4 + 8 + comm.len()) as u32).to_be_bytes());
        form.extend_from_slice(kind);
        form.extend_from_slice(b"COMM");
        form.extend_from_slice(&(comm.len() as u32).to_be_bytes());
        form.extend_from_slice(&comm);
        let src = MemSource::new(form.clone());
        let space = SearchSpace::whole(form.len() as u64);
        assert!(
            matches!(check_file(&formats::Aiff, &Reader::new(&src, &space)), FileCheck::Rejected(_)),
            "{kind:?} without SSND must be rejected"
        );
    }
}
