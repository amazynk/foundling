#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Cursor;

use foundling_block::MemSource;
use foundling_block::sim::FaultySource;
use foundling_core::{Entry, EntryKind, Extent, Listing, NewEntry, Origin, Recoverability};
use foundling_testkit::samples;
use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

use super::*;

fn entry(size: u64, extents: Vec<Extent>) -> Entry {
    let mut l = Listing::default();
    let id = l.push(NewEntry {
        parent: None,
        name: "f".into(),
        kind: EntryKind::File,
        origin: Origin::Deleted,
        size,
        extents,
        created: None,
        modified: None,
        accessed: None,
        recoverability: Recoverability::Full,
        evidence: Vec::new(),
        record_offset: None,
    });
    l.get(id).unwrap().clone()
}

/// A volume holding `data` at offset 4096, and its entry.
fn on_volume(data: &[u8]) -> (MemSource, Entry) {
    let mut v = vec![0xA5u8; 4096];
    v.extend_from_slice(data);
    v.resize(v.len() + 4096, 0x5A);
    let e = entry(data.len() as u64, vec![Extent { offset: 4096, len: data.len() as u64 }]);
    (MemSource::new(v), e)
}

fn thumb_of(data: &[u8], max_side: u32) -> Option<Thumb> {
    let (v, e) = on_volume(data);
    thumbnail(&v, &e, max_side)
}

fn encode(img: &RgbImage, fmt: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, fmt).unwrap();
    out.into_inner()
}

fn px(t: &Thumb, x: u32, y: u32) -> [u8; 4] {
    let i = (y * t.width + x) as usize * 4;
    t.rgba[i..i + 4].try_into().unwrap()
}

fn near(a: [u8; 4], b: [u8; 3], tol: u8) -> bool {
    (0..3).all(|i| a[i].abs_diff(b[i]) <= tol)
}

/// Left half red, right half blue.
fn halves(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, _| if x < w / 2 { Rgb([220, 20, 20]) } else { Rgb([20, 20, 220]) })
}

fn solid(w: u32, h: u32, c: [u8; 3]) -> RgbImage {
    RgbImage::from_pixel(w, h, Rgb(c))
}

/// A little-endian TIFF block: IFD0 with `ifd0` (tag, type, value) SHORT/LONG
/// entries, optionally IFD1 pointing at an embedded JPEG thumbnail.
fn exif_tiff(ifd0: &[(u16, u16, u32)], thumb: Option<&[u8]>) -> Vec<u8> {
    let mut t = b"II*\0".to_vec();
    t.extend(8u32.to_le_bytes());
    let ifd0_len = 2 + 12 * ifd0.len() + 4;
    let ifd1_off = 8 + ifd0_len;
    t.extend((ifd0.len() as u16).to_le_bytes());
    for &(tag, ty, val) in ifd0 {
        t.extend(tag.to_le_bytes());
        t.extend(ty.to_le_bytes());
        t.extend(1u32.to_le_bytes());
        if ty == 3 {
            t.extend((val as u16).to_le_bytes());
            t.extend([0, 0]);
        } else {
            t.extend(val.to_le_bytes());
        }
    }
    t.extend((if thumb.is_some() { ifd1_off as u32 } else { 0 }).to_le_bytes());
    if let Some(th) = thumb {
        let data_off = ifd1_off + 2 + 24 + 4;
        t.extend(2u16.to_le_bytes());
        for (tag, val) in [(0x201u16, data_off as u32), (0x202, th.len() as u32)] {
            t.extend(tag.to_le_bytes());
            t.extend(4u16.to_le_bytes());
            t.extend(1u32.to_le_bytes());
            t.extend(val.to_le_bytes());
        }
        t.extend(0u32.to_le_bytes());
        t.extend_from_slice(th);
    }
    t
}

/// Insert an EXIF APP1 segment right after SOI.
fn with_exif(jpeg: &[u8], tiff: &[u8]) -> Vec<u8> {
    let mut seg = vec![0xFF, 0xE1];
    seg.extend(((tiff.len() + 8) as u16).to_be_bytes());
    seg.extend(b"Exif\0\0");
    seg.extend_from_slice(tiff);
    let mut out = jpeg[..2].to_vec();
    out.extend(seg);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// Tiny deterministic RNG for the mutation tests.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

// ---------------------------------------------------------------------------

#[test]
fn plain_jpeg() {
    let j = samples::jpeg(1, 640, 480, None);
    let t = thumb_of(&j, 160).unwrap();
    assert_eq!((t.width, t.height), (160, 120));
    assert_eq!(t.rgba.len(), 160 * 120 * 4);
    assert_eq!(t.damaged_from_row, None);
    assert!(t.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
}

#[test]
fn jpeg_colors_survive_scaling() {
    let j = encode(&halves(400, 200), ImageFormat::Jpeg);
    let t = thumb_of(&j, 100).unwrap();
    assert_eq!((t.width, t.height), (100, 50));
    assert!(near(px(&t, 10, 25), [220, 20, 20], 30));
    assert!(near(px(&t, 90, 25), [20, 20, 220], 30));
}

#[test]
fn small_images_are_not_upscaled() {
    let j = samples::jpeg(2, 48, 32, None);
    let t = thumb_of(&j, 256).unwrap();
    assert_eq!((t.width, t.height), (48, 32));
}

#[test]
fn png_and_friends() {
    let img = halves(300, 200);
    for fmt in [ImageFormat::Png, ImageFormat::Gif, ImageFormat::Bmp, ImageFormat::WebP, ImageFormat::Tiff] {
        let data = encode(&img, fmt);
        let t = thumb_of(&data, 120).unwrap_or_else(|| panic!("{fmt:?}"));
        assert_eq!((t.width, t.height), (120, 80), "{fmt:?}");
        assert!(near(px(&t, 5, 40), [220, 20, 20], 12), "{fmt:?} {:?}", px(&t, 5, 40));
        assert!(near(px(&t, 115, 40), [20, 20, 220], 12), "{fmt:?}");
        assert_eq!(t.damaged_from_row, None);
    }
}

#[test]
fn png_with_alpha_keeps_alpha() {
    let img = RgbaImage::from_fn(64, 64, |x, _| Rgba([10, 200, 10, if x < 32 { 0 } else { 255 }]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    let t = thumb_of(out.get_ref(), 32).unwrap();
    assert_eq!(px(&t, 2, 2)[3], 0);
    assert_eq!(px(&t, 30, 2)[3], 255);
}

#[test]
fn testkit_png() {
    let t = thumb_of(&samples::png(3, 200, 100), 50).unwrap();
    assert_eq!((t.width, t.height), (50, 25));
}

#[test]
fn exif_orientation_rotates() {
    let j = encode(&halves(64, 32), ImageFormat::Jpeg);
    // Orientation 6: rotate 90° clockwise to display. The left (red) half ends up on top.
    let j = with_exif(&j, &exif_tiff(&[(0x112, 3, 6)], None));
    let t = thumb_of(&j, 256).unwrap();
    assert_eq!((t.width, t.height), (32, 64));
    assert!(near(px(&t, 16, 5), [220, 20, 20], 30), "{:?}", px(&t, 16, 5));
    assert!(near(px(&t, 16, 58), [20, 20, 220], 30));

    let (v, e) = on_volume(&j);
    assert_eq!(dimensions(&v, &e), Some((32, 64)));

    // Orientation 3: upside down; red ends up on the right.
    let j = with_exif(&encode(&halves(64, 32), ImageFormat::Jpeg), &exif_tiff(&[(0x112, 3, 3)], None));
    let t = thumb_of(&j, 256).unwrap();
    assert_eq!((t.width, t.height), (64, 32));
    assert!(near(px(&t, 60, 16), [220, 20, 20], 30));
}

#[test]
fn exif_thumbnail_fast_path() {
    let main = encode(&solid(1200, 800, [220, 20, 20]), ImageFormat::Jpeg);
    let small = encode(&solid(300, 200, [20, 20, 220]), ImageFormat::Jpeg);
    let j = with_exif(&main, &exif_tiff(&[(0x112, 3, 1)], Some(&small)));

    // Big enough for 200: the (blue) EXIF thumbnail is used.
    let t = thumb_of(&j, 200).unwrap();
    assert_eq!((t.width, t.height), (200, 133));
    assert!(near(px(&t, 100, 66), [20, 20, 220], 20));

    // Too small for 400: the (red) main image is decoded.
    let t = thumb_of(&j, 400).unwrap();
    assert_eq!((t.width, t.height), (400, 267));
    assert!(near(px(&t, 100, 66), [220, 20, 20], 20));

    // A letterboxed (4:3) thumbnail of a 3:2 photo isn't used.
    let boxed = encode(&solid(320, 240, [20, 20, 220]), ImageFormat::Jpeg);
    let j = with_exif(&main, &exif_tiff(&[(0x112, 3, 1)], Some(&boxed)));
    let t = thumb_of(&j, 200).unwrap();
    assert!(near(px(&t, 100, 66), [220, 20, 20], 20));

    // A damaged main image isn't hidden behind an intact thumbnail.
    let j = with_exif(&samples::jpeg(9, 1200, 800, None), &exif_tiff(&[(0x112, 3, 1)], Some(&small)));
    let cut = &j[..j.len() * 2 / 3];
    let t = thumb_of(cut, 200).unwrap();
    assert!(t.damaged_from_row.is_some());
}

fn is_grey_row(t: &Thumb, y: u32) -> bool {
    (0..t.width).all(|x| near(px(t, x, y), DAMAGE_GREY, 0))
}

/// Check a damaged thumbnail against the intact one: rows above the damage
/// match, rows below are grey.
fn check_damage(t: &Thumb, intact: &Thumb, lo: u32, hi: u32) {
    assert_eq!((t.width, t.height), (intact.width, intact.height));
    let d = t.damaged_from_row.expect("damage reported");
    assert!((lo..=hi).contains(&d), "damaged_from_row {d} not in {lo}..={hi}");
    let row = (t.width * 4) as usize;
    let top = d.saturating_sub(1) as usize * row;
    assert_eq!(t.rgba[..top], intact.rgba[..top], "intact part differs");
    for y in d + 1..t.height {
        assert!(is_grey_row(t, y), "row {y} isn't grey");
    }
    assert!(!is_grey_row(t, d.saturating_sub(2)));
}

#[test]
fn truncated_jpeg_shows_top_part() {
    let j = samples::jpeg(4, 512, 512, None);
    let intact = thumb_of(&j, 256).unwrap();
    assert_eq!(intact.damaged_from_row, None);
    for frac in [0.3, 0.5, 0.8] {
        let cut = &j[..(j.len() as f64 * frac) as usize];
        let t = thumb_of(cut, 256).unwrap();
        // Rows of noise compress about equally, so the damage starts near
        // the same fraction of the height (minus up to two MCU rows).
        let expect = (256.0 * frac) as u32;
        check_damage(&t, &intact, expect.saturating_sub(24), expect + 4);
    }
}

#[test]
fn truncated_progressive_jpeg() {
    let img = samples::jpeg(11, 256, 256, None);
    let pixels = image::load_from_memory(&img).unwrap().to_rgb8().into_raw();
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, 90);
    enc.set_progressive(true);
    enc.encode(&pixels, 256, 256, jpeg_encoder::ColorType::Rgb).unwrap();
    let intact = thumb_of(&out, 128).unwrap();
    assert_eq!(intact.damaged_from_row, None);
    // Cut inside the first (DC) scan: the lower part has no data at all.
    let h = jpeg::parse_header(&out).unwrap();
    let sos = h.sos.unwrap();
    let dc_end = (sos + 2..out.len() - 1)
        .find(|&i| out[i] == 0xFF && out[i + 1] != 0 && !(0xD0..=0xD7).contains(&out[i + 1]))
        .unwrap();
    let cut = &out[..sos + (dc_end - sos) / 2];
    let t = thumb_of(cut, 128).unwrap();
    let d = t.damaged_from_row.unwrap();
    assert!((40..=88).contains(&d), "{d}");
    assert!(is_grey_row(&t, 127));
    assert!(!is_grey_row(&t, 0));
}

#[test]
fn extents_shorter_than_size_mark_damage() {
    let j = samples::jpeg(5, 512, 512, None);
    let intact = thumb_of(&j, 256).unwrap();
    let mut v = vec![0u8; 4096];
    v.extend_from_slice(&j);
    let half = (j.len() as u64 / 2).next_multiple_of(4096);
    let e = entry(j.len() as u64, vec![Extent { offset: 4096, len: half }]);
    let t = thumbnail(&MemSource::new(v), &e, 256).unwrap();
    let expect = (256 * half / j.len() as u64) as u32;
    check_damage(&t, &intact, expect.saturating_sub(24), expect + 4);
}

#[test]
fn wiped_tail_marks_damage() {
    // The last 40% of the clusters read as zeros (TRIM, or never written).
    let j = samples::jpeg(6, 512, 512, None);
    let intact = thumb_of(&j, 256).unwrap();
    let mut w = j.clone();
    let from = (j.len() * 6 / 10).next_multiple_of(4096);
    w[from..].fill(0);
    let t = thumb_of(&w, 256).unwrap();
    let expect = (256 * from / j.len()) as u32;
    check_damage(&t, &intact, expect.saturating_sub(24), expect + 4);
}

#[test]
fn unreadable_sectors_mark_damage() {
    let j = samples::jpeg(7, 512, 512, None);
    let intact = thumb_of(&j, 256).unwrap();
    let (v, e) = on_volume(&j);
    let bad = 4096 + (j.len() as u64 / 2).next_multiple_of(512);
    let src = FaultySource::new(v, vec![bad..bad + 512]);
    let t = thumbnail(&src, &e, 256).unwrap();
    let expect = (256 * (bad - 4096) / j.len() as u64) as u32;
    check_damage(&t, &intact, expect.saturating_sub(24), expect + 4);
}

#[test]
fn fragmented_extents() {
    let j = samples::jpeg(8, 300, 200, None);
    let intact = thumb_of(&j, 100).unwrap();
    // Three fragments, stored out of order with junk between them.
    let (a, b) = (j.len() / 3, j.len() * 2 / 3);
    let mut v = vec![0x11u8; 512];
    let off_c = v.len() as u64;
    v.extend_from_slice(&j[b..]);
    v.extend([0x22; 700]);
    let off_a = v.len() as u64;
    v.extend_from_slice(&j[..a]);
    v.extend([0x33; 300]);
    let off_b = v.len() as u64;
    v.extend_from_slice(&j[a..b]);
    let e = entry(
        j.len() as u64,
        vec![
            Extent { offset: off_a, len: a as u64 },
            Extent { offset: off_b, len: (b - a) as u64 },
            Extent { offset: off_c, len: (j.len() - b) as u64 },
        ],
    );
    let t = thumbnail(&MemSource::new(v), &e, 100).unwrap();
    assert_eq!(t, intact);
}

#[test]
fn raw_previews() {
    let exif = samples::Exif::canon("2024:06:01 12:30:10");
    // The testkit RAWs have no preview: nothing to show, no panic.
    for flavor in [
        samples::RawFlavor::Cr2,
        samples::RawFlavor::Nef,
        samples::RawFlavor::Arw,
        samples::RawFlavor::Dng,
        samples::RawFlavor::PlainTiff,
    ] {
        let r = samples::tiff_raw(1, &exif, 10_000, flavor);
        assert_eq!(thumb_of(&r, 128), None, "{flavor:?}");
    }

    // RAF: the embedded preview.
    let t = thumb_of(&samples::raf(2, "X-T4", 50_000), 128).unwrap();
    assert_eq!((t.width, t.height), (128, 96));

    // A CR2-like file: IFD0 is a full-size JPEG in one strip (compression 6),
    // IFD1 a small thumbnail, IFD0 orientation 8.
    let big = encode(&halves(800, 400), ImageFormat::Jpeg);
    let small = encode(&solid(160, 80, [0, 255, 0]), ImageFormat::Jpeg);
    let r = cr2_like(&big, &small, 8);
    let t = thumb_of(&r, 200).unwrap();
    // Rotated 270° clockwise: the left (red) half ends up at the bottom.
    assert_eq!((t.width, t.height), (100, 200));
    assert!(near(px(&t, 50, 190), [220, 20, 20], 30));
    assert!(near(px(&t, 50, 10), [20, 20, 220], 30));
    // For a small request the small preview is enough.
    let t = thumb_of(&r, 64).unwrap();
    assert!(near(px(&t, 16, 32), [0, 255, 0], 30));

    let (v, e) = on_volume(&r);
    assert_eq!(dimensions(&v, &e), Some((400, 800)));
}

fn cr2_like(big: &[u8], small: &[u8], orientation: u16) -> Vec<u8> {
    let ifd0_off = 16u32;
    let ifd0_n = 6u16;
    let ifd1_off = ifd0_off + 2 + 12 * u32::from(ifd0_n) + 4;
    let ifd1_n = 2u16;
    let big_off = ifd1_off + 2 + 12 * u32::from(ifd1_n) + 4;
    let small_off = big_off + big.len() as u32;
    let mut v = b"II*\0".to_vec();
    v.extend(ifd0_off.to_le_bytes());
    v.extend([b'C', b'R', 2, 0, 0, 0, 0, 0]);
    let ent = |v: &mut Vec<u8>, tag: u16, ty: u16, val: u32| {
        v.extend(tag.to_le_bytes());
        v.extend(ty.to_le_bytes());
        v.extend(1u32.to_le_bytes());
        v.extend(val.to_le_bytes());
    };
    v.extend(ifd0_n.to_le_bytes());
    ent(&mut v, 0x100, 4, 800);
    ent(&mut v, 0x101, 4, 400);
    ent(&mut v, 0x103, 3, 6);
    ent(&mut v, 0x111, 4, big_off);
    ent(&mut v, 0x112, 3, u32::from(orientation));
    ent(&mut v, 0x117, 4, big.len() as u32);
    v.extend(ifd1_off.to_le_bytes());
    v.extend(ifd1_n.to_le_bytes());
    ent(&mut v, 0x201, 4, small_off);
    ent(&mut v, 0x202, 4, small.len() as u32);
    v.extend(0u32.to_le_bytes());
    assert_eq!(v.len() as u32, big_off);
    v.extend_from_slice(big);
    v.extend_from_slice(small);
    v
}

#[test]
fn dimensions_from_headers() {
    let cases: Vec<(Vec<u8>, (u32, u32))> = vec![
        (samples::jpeg(1, 640, 480, Some(&samples::Exif::canon("2024:01:01 00:00:00"))), (640, 480)),
        (samples::png(1, 300, 20), (300, 20)),
        (encode(&solid(50, 70, [1, 2, 3]), ImageFormat::Gif), (50, 70)),
        (encode(&solid(50, 70, [1, 2, 3]), ImageFormat::Bmp), (50, 70)),
        (encode(&solid(50, 70, [1, 2, 3]), ImageFormat::WebP), (50, 70)),
        (encode(&solid(50, 70, [1, 2, 3]), ImageFormat::Tiff), (50, 70)),
    ];
    for (data, dims) in cases {
        let (v, e) = on_volume(&data);
        assert_eq!(dimensions(&v, &e), Some(dims));
    }
    assert!(is_tiny((256, 160)));
    assert!(!is_tiny((257, 10)));
    let (v, e) = on_volume(b"not a picture at all");
    assert_eq!(dimensions(&v, &e), None);
}

#[test]
fn dimensions_reads_only_the_header() {
    // A JPEG whose data lies on unreadable sectors still has dimensions.
    let j = samples::jpeg(3, 640, 480, None);
    let (v, e) = on_volume(&j);
    let src = FaultySource::new(v, vec![4096 + 2048..4096 + j.len() as u64]);
    assert_eq!(dimensions(&src, &e), Some((640, 480)));
}

#[test]
fn nothing_to_show() {
    assert_eq!(thumb_of(&[], 128), None);
    assert_eq!(thumb_of(b"hello", 128), None);
    let j = samples::jpeg(1, 64, 64, None);
    assert_eq!(thumb_of(&j, 0), None);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for len in [1usize, 2, 3, 16, 100, 5000, 100_000] {
        let junk: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        assert_eq!(thumb_of(&junk, 128), None);
        // Junk behind a JPEG / PNG / TIFF signature.
        for magic in [&b"\xFF\xD8\xFF"[..], b"\x89PNG\r\n\x1a\n", b"II*\0", b"MM\0*", b"GIF89a", b"BM"] {
            let mut d = magic.to_vec();
            d.extend_from_slice(&junk);
            let _ = thumb_of(&d, 128);
        }
    }
    // Directories and entries with nonsense extents.
    let (v, mut e) = on_volume(&j);
    e.kind = EntryKind::Directory;
    assert_eq!(thumbnail(&v, &e, 64), None);
    let e = entry(j.len() as u64, vec![Extent { offset: u64::MAX - 10, len: u64::MAX }]);
    assert_eq!(thumbnail(&v, &e, 64), None);
    let e = entry(u64::MAX, vec![Extent { offset: 0, len: u64::MAX }]);
    assert_eq!(thumbnail(&v, &e, 64), None);
}

#[test]
fn huge_declared_dimensions_are_refused() {
    // JPEG: SOF claims 60000 × 60000.
    let mut j = samples::jpeg(1, 64, 64, None);
    let h = jpeg::parse_header(&j).unwrap();
    let sof = (0..h.sos.unwrap()).find(|&i| j[i] == 0xFF && j[i + 1] == 0xC0).unwrap();
    j[sof + 5..sof + 9].copy_from_slice(&[0xEA, 0x60, 0xEA, 0x60]);
    assert_eq!(thumb_of(&j, 128), None);
    // 16k × 16k is within the side limit, but over the pixel cap: refused.
    j[sof + 5..sof + 9].copy_from_slice(&[0x40, 0x00, 0x40, 0x00]); // 16384²
    assert_eq!(thumb_of(&j, 128), None);

    // PNG: IHDR claims 100000 × 100000 (with a correct CRC).
    let mut p = samples::png(1, 8, 8);
    p[16..20].copy_from_slice(&100_000u32.to_be_bytes());
    p[20..24].copy_from_slice(&100_000u32.to_be_bytes());
    let crc = crc(&p[12..29]);
    p[29..33].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(thumb_of(&p, 128), None);

    // BMP: 30000 × 30000 header.
    let mut b = encode(&solid(4, 4, [0, 0, 0]), ImageFormat::Bmp);
    b[18..22].copy_from_slice(&30_000i32.to_le_bytes());
    b[22..26].copy_from_slice(&30_000i32.to_le_bytes());
    assert_eq!(thumb_of(&b, 128), None);
}

fn crc(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut d = base.to_vec();
    for _ in 0..1 + rng.below(8) {
        match rng.below(6) {
            0..=2 => {
                let i = rng.below(d.len());
                d[i] = rng.next() as u8;
            }
            3 => {
                // Interesting values in the header area.
                let i = rng.below(d.len().min(700));
                let v = [0x00, 0xFF, 0x7F, 0x80, 0x01][rng.below(5)];
                d[i] = v;
            }
            4 => d.truncate(rng.below(d.len()) + 1),
            _ => {
                let i = rng.below(d.len());
                let n = rng.below(64);
                let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                d.splice(i..i, junk);
            }
        }
        if d.is_empty() {
            break;
        }
    }
    d
}

#[test]
fn random_mutations_never_panic() {
    let exif = samples::Exif::canon("2024:06:01 12:30:10");
    let small = encode(&solid(48, 32, [9, 9, 9]), ImageFormat::Jpeg);
    let bases: Vec<Vec<u8>> = vec![
        with_exif(&samples::jpeg(1, 96, 64, Some(&exif)), &exif_tiff(&[(0x112, 3, 6)], Some(&small))),
        samples::png(2, 64, 48),
        encode(&halves(40, 30), ImageFormat::Gif),
        encode(&halves(40, 30), ImageFormat::WebP),
        cr2_like(&encode(&halves(80, 40), ImageFormat::Jpeg), &small, 6),
    ];
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut shown = 0;
    for (k, base) in bases.iter().enumerate() {
        let n = if k < 2 { 3000 } else { 600 };
        for _ in 0..n {
            let d = mutate(&mut rng, base);
            let (v, e) = on_volume(&d);
            if let Some(t) = thumbnail(&v, &e, 64) {
                assert!(t.width <= 64 && t.height <= 64 && t.width > 0 && t.height > 0);
                assert_eq!(t.rgba.len(), (t.width * t.height * 4) as usize);
                assert!(t.damaged_from_row.is_none_or(|r| r < t.height));
                shown += 1;
            }
            let _ = dimensions(&v, &e);
        }
    }
    // Most single-byte mutations still leave a picture.
    assert!(shown > 1000, "only {shown} thumbnails");
}

/// `data` stored NTFS-compressed (64 KiB units of 4 KiB clusters) from
/// cluster 1 of a volume, and its entry. Units that shrink are stored in
/// fewer clusters followed by a hole; the others as is.
fn compressed_on_volume(data: &[u8]) -> (MemSource, Entry) {
    use foundling_core::Evidence;
    const CS: usize = 4096;
    const UNIT: usize = 16 * CS;
    let mut vol = vec![0xA5u8; CS];
    let mut extents = Vec::new();
    let mut evidence = Vec::new();
    for (u, chunk) in data.chunks(UNIT).enumerate() {
        let packed = foundling_testkit::lznt1::compress(chunk);
        let at = vol.len() as u64;
        let stored = if packed.len() < UNIT - CS { packed } else { chunk.to_vec() };
        let len = stored.len().next_multiple_of(CS);
        vol.extend(&stored);
        vol.resize(at as usize + len, 0);
        foundling_core::push_extent(&mut extents, Extent { offset: at, len: len as u64 });
        if len < UNIT {
            evidence.push(Evidence::SparseHole { offset: (u * UNIT + len) as u64, len: (UNIT - len) as u64 });
        }
    }
    evidence.push(Evidence::Lznt1 { unit: UNIT as u64 });
    let mut e = entry(data.len() as u64, extents);
    e.evidence = evidence;
    (MemSource::new(vol), e)
}

#[test]
fn ntfs_compressed_photo() {
    // Flat colours on top compress well; noise below doesn't. So some
    // units are compressed and some stored as is.
    let mut img = halves(1600, 1200);
    let noise = foundling_testkit::pattern::bytes(5, 1600 * 600 * 3);
    for (i, p) in img.pixels_mut().skip(1600 * 600).enumerate() {
        *p = Rgb([noise[3 * i], noise[3 * i + 1], noise[3 * i + 2]]);
    }
    let jpeg = encode(&img, ImageFormat::Jpeg);
    assert!(jpeg.len() > 2 * 65_536, "spans several units: {}", jpeg.len());
    let (vol, e) = compressed_on_volume(&jpeg);
    let holes = e.evidence.iter().filter(|x| matches!(x, foundling_core::Evidence::SparseHole { .. })).count();
    assert!(holes > 0 && holes < jpeg.len().div_ceil(65_536), "some units compressed, some not: {:?}", e.evidence);
    let t = thumbnail(&vol, &e, 160).expect("thumbnail of a compressed photo");
    assert_eq!((t.width, t.height), (160, 120));
    assert_eq!(t.damaged_from_row, None);
    assert!(near(px(&t, 10, 30), [220, 20, 20], 40));
    assert!(near(px(&t, 150, 30), [20, 20, 220], 40));
    assert_eq!(dimensions(&vol, &e), Some((1600, 1200)));
    // The same thumbnail as from the plain file.
    assert_eq!(Some(t), thumb_of(&jpeg, 160));
}
