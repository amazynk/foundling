#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use foundling_block::MemSource;
use foundling_block::sim::FaultySource;
use foundling_core::{Entry, EntryKind, Extent, Listing, NewEntry, Origin, Recoverability};
use foundling_testkit::{media, samples};

use super::*;

fn entry(size: u64, extents: Vec<Extent>) -> Entry {
    let mut l = Listing::default();
    let id = l.push(NewEntry {
        parent: None,
        name: "f12345678.bin".into(),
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

fn pv(data: &[u8]) -> Option<Preview> {
    let (v, e) = on_volume(data);
    preview(&v, &e, 160)
}

fn fact_of<'p>(p: &'p Preview, label: &str) -> Option<&'p str> {
    p.facts.iter().find(|(l, _)| l == label).map(|(_, v)| v.as_str())
}

fn check_invariants(p: &Preview) {
    assert_eq!(p.thumb.is_some(), p.source.is_some(), "{p:?}");
    if let Some(t) = &p.text {
        assert!(t.chars().count() <= PREVIEW_TEXT_CHARS, "{} chars", t.chars().count());
        assert!(t.lines().count() <= PREVIEW_TEXT_LINES, "{} lines", t.lines().count());
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'), "{t:?}");
        assert!(!t.is_empty() && !t.starts_with('\n') && !t.ends_with(char::is_whitespace));
    }
    if let Some(t) = &p.thumb {
        assert!(t.width > 0 && t.height > 0 && t.width <= 160 && t.height <= 160);
        assert_eq!(t.rgba.len(), (t.width * t.height * 4) as usize);
    }
    for (l, v) in &p.facts {
        assert!(!l.is_empty() && !v.is_empty());
    }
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
// Builders

fn bx(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend(ty);
    b.extend(payload);
    b
}

fn mvhd(scale: u32, duration: u32) -> Vec<u8> {
    let mut m = vec![0u8; 12];
    m.extend(scale.to_be_bytes());
    m.extend(duration.to_be_bytes());
    m.resize(100, 0);
    bx(b"mvhd", &m)
}

fn tkhd(w: u32, h: u32) -> Vec<u8> {
    let mut t = vec![0u8; 76];
    t.extend((w << 16).to_be_bytes());
    t.extend((h << 16).to_be_bytes());
    bx(b"tkhd", &t)
}

fn hdlr(kind: &[u8; 4]) -> Vec<u8> {
    let mut h = vec![0u8; 8];
    h.extend(kind);
    h.extend([0u8; 13]);
    bx(b"hdlr", &h)
}

fn visual_entry(cc: &[u8; 4], w: u16, h: u16) -> Vec<u8> {
    let mut e = vec![0u8; 6];
    e.extend(1u16.to_be_bytes());
    e.extend([0u8; 16]);
    e.extend(w.to_be_bytes());
    e.extend(h.to_be_bytes());
    e.extend([0u8; 50]);
    bx(cc, &e)
}

/// A video `trak`; `first` is (chunk offset, sample size) of the first sample.
fn video_trak(cc: &[u8; 4], w: u16, h: u16, first: Option<(u32, u32)>, with_tkhd: bool) -> Vec<u8> {
    let mut stsd = vec![0u8; 4];
    stsd.extend(1u32.to_be_bytes());
    stsd.extend(visual_entry(cc, w, h));
    let mut stbl = bx(b"stsd", &stsd);
    if let Some((off, size)) = first {
        let mut stsz = vec![0u8; 4];
        stsz.extend(0u32.to_be_bytes());
        stsz.extend(1u32.to_be_bytes());
        stsz.extend(size.to_be_bytes());
        stbl.extend(bx(b"stsz", &stsz));
        let mut stco = vec![0u8; 4];
        stco.extend(1u32.to_be_bytes());
        stco.extend(off.to_be_bytes());
        stbl.extend(bx(b"stco", &stco));
    }
    let minf = bx(b"minf", &bx(b"stbl", &stbl));
    let mdia = bx(b"mdia", &[hdlr(b"vide"), minf].concat());
    let mut trak = if with_tkhd { tkhd(u32::from(w), u32::from(h)) } else { Vec::new() };
    trak.extend(mdia);
    bx(b"trak", &trak)
}

fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
    let mut f = brand.to_vec();
    f.extend(0u32.to_be_bytes());
    f.extend(brand);
    f.extend(b"isom");
    bx(b"ftyp", &f)
}

/// `udta/meta/ilst/covr/data` with a picture.
fn cover_udta(picture: &[u8]) -> Vec<u8> {
    let mut data = 13u32.to_be_bytes().to_vec();
    data.extend(0u32.to_be_bytes());
    data.extend(picture);
    let ilst = bx(b"ilst", &bx(b"covr", &bx(b"data", &data)));
    let mut meta = vec![0u8; 4];
    meta.extend(hdlr(b"mdir"));
    meta.extend(ilst);
    bx(b"udta", &bx(b"meta", &meta))
}

/// An H.264 MP4 (1:23, 1920 × 1080) with cover art.
fn mp4_with_cover(cover: &[u8]) -> Vec<u8> {
    let moov =
        bx(b"moov", &[mvhd(1000, 83_000), video_trak(b"avc1", 1920, 1080, None, true), cover_udta(cover)].concat());
    [ftyp(b"isom"), bx(b"mdat", &foundling_testkit::pattern::bytes(3, 5000)), moov].concat()
}

/// A QuickTime movie whose `mjpa` track's first sample is `frame`.
fn mjpeg_mov(frame: &[u8], cc: &[u8; 4]) -> Vec<u8> {
    let f = ftyp(b"qt  ");
    let frame_at = (f.len() + 8) as u32;
    let mdat = bx(b"mdat", frame);
    let trak = video_trak(cc, 320, 240, Some((frame_at, frame.len() as u32)), false);
    let moov = bx(b"moov", &[mvhd(600, 1200), trak].concat());
    [f, mdat, moov].concat()
}

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut c = id.to_vec();
    c.extend((data.len() as u32).to_le_bytes());
    c.extend(data);
    if data.len() % 2 == 1 {
        c.push(0);
    }
    c
}

fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    chunk(b"LIST", &[kind.as_slice(), body].concat())
}

/// An AVI (10 s, 320 × 240) whose video stream is `cc`, with `frame` as its first frame.
fn avi(cc: &[u8; 4], frame: &[u8]) -> Vec<u8> {
    let mut avih = Vec::new();
    for v in [40_000u32, 0, 0, 0x10, 250, 0, 1, 0, 320, 240] {
        avih.extend(v.to_le_bytes());
    }
    avih.resize(56, 0);
    let mut strh = b"vids".to_vec();
    strh.extend(cc);
    strh.resize(56, 0);
    let mut strf = 40u32.to_le_bytes().to_vec();
    strf.extend(320u32.to_le_bytes());
    strf.extend(240u32.to_le_bytes());
    strf.extend(1u16.to_le_bytes());
    strf.extend(24u16.to_le_bytes());
    strf.extend(cc);
    strf.resize(40, 0);
    let strl = list(b"strl", &[chunk(b"strh", &strh), chunk(b"strf", &strf)].concat());
    let hdrl = list(b"hdrl", &[chunk(b"avih", &avih), strl].concat());
    let movi = list(b"movi", &[chunk(b"01wb", &[1, 2, 3, 4]), chunk(b"00dc", frame), chunk(b"00dc", frame)].concat());
    let body = [b"AVI ".as_slice(), &hdrl, &chunk(b"JUNK", &[0; 100]), &movi].concat();
    let mut out = b"RIFF".to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

fn ebml_uint(id: u32, v: u64) -> Vec<u8> {
    media::ebml(id, &v.to_be_bytes())
}

/// A Matroska movie (1:05, 1280 × 720, `codec`) with an optional cover
/// attachment and a cluster whose first video block is `frame`.
fn mkv(codec: &str, cover: Option<&[u8]>, frame: Option<&[u8]>) -> Vec<u8> {
    let mut out = media::ebml(0x1A45_DFA3, &media::ebml(0x4282, b"matroska"));
    let mut info = ebml_uint(0x2A_D7B1, 1_000_000);
    info.extend(media::ebml(0x4489, &65_000f64.to_be_bytes()));
    let mut video = ebml_uint(0xB0, 1280);
    video.extend(ebml_uint(0xBA, 720));
    let mut audio = ebml_uint(0xD7, 2);
    audio.extend(ebml_uint(0x83, 2));
    audio.extend(media::ebml(0x86, b"A_OPUS"));
    let mut te = ebml_uint(0xD7, 1);
    te.extend(ebml_uint(0x83, 1));
    te.extend(media::ebml(0x86, codec.as_bytes()));
    te.extend(media::ebml(0xE0, &video));
    let tracks = media::ebml(0x1654_AE6B, &[media::ebml(0xAE, &audio), media::ebml(0xAE, &te)].concat());
    let mut seg = [media::ebml(0x1549_A966, &info), tracks].concat();
    if let Some(c) = cover {
        let mut f = media::ebml(0x466E, b"cover.jpg");
        f.extend(media::ebml(0x4660, b"image/jpeg"));
        f.extend(media::ebml(0x465C, c));
        seg.extend(media::ebml(0x1941_A469, &media::ebml(0x61A7, &f)));
    }
    let mut cl = ebml_uint(0xE7, 0);
    cl.extend(media::ebml(0xA3, &[0x82, 0, 0, 0x80, 9, 9, 9]));
    if let Some(fr) = frame {
        let mut block = vec![0x81, 0, 0, 0x80];
        block.extend(fr);
        cl.extend(media::ebml(0xA3, &block));
    }
    seg.extend(media::ebml(0x1F43_B675, &cl));
    out.extend(media::ebml(0x1853_8067, &seg));
    out
}

/// A PDF from object bodies (object `i + 1` is `objs[i]`).
fn pdf_file(objs: &[Vec<u8>], trailer: &str) -> Vec<u8> {
    let numbered: Vec<(u32, Vec<u8>)> = objs.iter().enumerate().map(|(i, o)| (i as u32 + 1, o.clone())).collect();
    pdf_numbered(&numbered, trailer)
}

fn pdf_numbered(objs: &[(u32, Vec<u8>)], trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    for (n, o) in objs {
        out.extend(format!("{n} 0 obj\n").as_bytes());
        out.extend(o);
        out.extend(b"\nendobj\n");
    }
    out.extend(
        format!(
            "xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size {} {trailer} >>\nstartxref\n0\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream_obj(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    o.extend(data);
    o.extend(b"\nendstream");
    o
}

fn zlib(d: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec_zlib(d, 6)
}

/// A one-page PDF with a FlateDecode content stream, a title and an author.
fn text_pdf(content: &[u8]) -> Vec<u8> {
    pdf_file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj("/Filter /FlateDecode", &zlib(content)),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            b"<< /Title (Trip \\(notes\\)) /Author <FEFF0041006E006E> /Producer (x) >>".to_vec(),
        ],
        "/Root 1 0 R /Info 6 0 R",
    )
}

fn docx_members(extra: Vec<(&'static str, Vec<u8>)>) -> Vec<(&'static str, Vec<u8>)> {
    let mut m: Vec<(&str, Vec<u8>)> = vec![
        ("[Content_Types].xml", b"<?xml version=\"1.0\"?><Types/>".to_vec()),
        (
            "word/document.xml",
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<w:document xmlns:w=\"x\"><w:body>\
<w:p><w:r><w:t>Dear Ann,</w:t></w:r></w:p>\
<w:p><w:r><w:t xml:space=\"preserve\">Thanks for the </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>photos</w:t></w:r><w:r><w:tab/><w:t>&amp; the &lt;cake&gt;&#33;</w:t></w:r></w:p>\
<w:p><w:r><w:instrText>PAGE</w:instrText><w:t>Bob</w:t></w:r></w:p></w:body></w:document>"
                .to_vec(),
        ),
        (
            "docProps/core.xml",
            b"<cp:coreProperties><dc:title>Letter to Ann</dc:title><dc:creator>Bob</dc:creator></cp:coreProperties>"
                .to_vec(),
        ),
        ("docProps/app.xml", b"<Properties><Pages>3</Pages><Words>9</Words></Properties>".to_vec()),
    ];
    m.extend(extra);
    m
}

const DOCX_TEXT: &str = "Dear Ann,\nThanks for the photos & the <cake>!\nBob";

/// A raw deflate stream that inflates to `n` zeros (fixed Huffman codes:
/// a literal 0, then length-258 copies at distance 1).
fn zero_bomb(n: usize) -> Vec<u8> {
    struct W {
        out: Vec<u8>,
        acc: u64,
        bits: u32,
    }
    impl W {
        fn put(&mut self, v: u32, n: u32) {
            self.acc |= u64::from(v) << self.bits;
            self.bits += n;
            while self.bits >= 8 {
                self.out.push(self.acc as u8);
                self.acc >>= 8;
                self.bits -= 8;
            }
        }
        fn huff(&mut self, code: u32, n: u32) {
            let r = code.reverse_bits() >> (32 - n);
            self.put(r, n);
        }
    }
    let mut w = W { out: Vec::new(), acc: 0, bits: 0 };
    w.put(1, 1); // final
    w.put(1, 2); // fixed Huffman
    w.huff(0x30, 8); // literal 0
    for _ in 0..(n - 1) / 258 {
        w.huff(0xC5, 8); // length 258
        w.huff(0, 5); // distance 1
    }
    w.huff(0, 7); // end of block
    w.put(0, 7);
    w.out
}

/// A ZIP of raw members: (name, method, compressed bytes, declared uncompressed size).
fn zip_raw(members: &[(&str, u16, Vec<u8>, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, method, data, size) in members {
        let local = out.len() as u32;
        let header = |sig: u32, cd: bool| {
            let mut h = sig.to_le_bytes().to_vec();
            if cd {
                h.extend(20u16.to_le_bytes());
            }
            h.extend(20u16.to_le_bytes());
            h.extend(0u16.to_le_bytes());
            h.extend(method.to_le_bytes());
            h.extend([0u8; 4]);
            h.extend(0u32.to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend(size.to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes());
            if cd {
                h.extend([0u8; 10]);
                h.extend(local.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend(data);
        central.extend(header(0x0201_4b50, true));
    }
    let cd_off = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(cd_off.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// An old Word file whose main stream holds `text` among random bytes.
fn doc_with(text: &[u8], title: &str) -> Vec<u8> {
    let mut main = foundling_testkit::pattern::bytes(4, 3000);
    main.extend([0; 16]);
    main.extend(text);
    main.extend([0; 16]);
    main.extend(foundling_testkit::pattern::bytes(5, 3000));
    media::cfb(&[
        ("WordDocument", main),
        ("1Table", foundling_testkit::pattern::bytes(6, 600)),
        ("\u{5}SummaryInformation", media::summary_information(title)),
    ])
}

/// An ID3v2.3 tag with an APIC picture, then a few MP3 frames.
fn mp3_with_cover(picture: &[u8]) -> Vec<u8> {
    let mut apic = vec![0u8];
    apic.extend(b"image/jpeg\0");
    apic.push(3);
    apic.extend(b"Cover\0");
    apic.extend(picture);
    let mut tit2 = vec![0u8];
    tit2.extend(b"Song");
    let mut body = Vec::new();
    for (id, d) in [(b"TIT2", tit2), (b"APIC", apic)] {
        body.extend(id);
        body.extend((d.len() as u32).to_be_bytes());
        body.extend([0, 0]);
        body.extend(d);
    }
    let n = body.len() as u32;
    let mut out = b"ID3\x03\x00\x00".to_vec();
    out.extend([(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
    out.extend(body);
    out.extend(media::mp3(2, 5, None, false));
    out
}

// ---------------------------------------------------------------------------
// Videos

#[test]
fn mp4_cover_art() {
    let cover = samples::jpeg(1, 300, 300, None);
    let p = pv(&mp4_with_cover(&cover)).unwrap();
    check_invariants(&p);
    assert_eq!(p.source, Some(PictureSource::Embedded));
    let t = p.thumb.as_ref().unwrap();
    assert_eq!((t.width, t.height, t.damaged_from_row), (160, 160, None));
    assert_eq!(fact_of(&p, "Length"), Some("1:23"));
    assert_eq!(fact_of(&p, "Picture"), Some("1920 × 1080"));
    assert_eq!(fact_of(&p, "Video"), Some("H.264"));
    assert_eq!(p.facts[0].0, "Length");
    assert_eq!(p.note, None);
    assert!(!p.damaged);
}

#[test]
fn mov_motion_jpeg_first_frame() {
    let frame = samples::jpeg(2, 320, 240, None);
    for cc in [b"mjpa", b"jpeg"] {
        let p = pv(&mjpeg_mov(&frame, cc)).unwrap();
        check_invariants(&p);
        assert_eq!(p.source, Some(PictureSource::VideoFrame), "{cc:?}");
        assert_eq!((p.thumb.as_ref().unwrap().width, p.thumb.as_ref().unwrap().height), (160, 120));
        assert_eq!(fact_of(&p, "Video"), Some("Motion JPEG"));
        assert_eq!(fact_of(&p, "Length"), Some("0:02"));
        assert_eq!(fact_of(&p, "Picture"), Some("320 × 240"));
        assert_eq!(p.note, None);
    }
}

#[test]
fn h264_movies_give_facts_and_a_note() {
    for at in [media::MoovAt::End, media::MoovAt::Start] {
        let (m, _) = media::h264_movie(1, 20, at, true);
        let p = pv(&m).unwrap();
        check_invariants(&p);
        assert_eq!(p.thumb, None);
        assert_eq!(p.note.as_deref(), Some(VIDEO_NOTE));
        assert_eq!(fact_of(&p, "Length"), Some("0:05"));
        assert_eq!(fact_of(&p, "Picture"), Some("640 × 480"));
        assert_eq!(fact_of(&p, "Video"), Some("H.264"));
        assert_eq!(p.text, None);
    }
    for brand in [b"isom", b"qt  "] {
        let p = pv(&samples::bmff_movie(1, brand, 10_000)).unwrap();
        assert_eq!(fact_of(&p, "Length"), Some("0:05"));
        assert_eq!(p.note.as_deref(), Some(VIDEO_NOTE));
    }
    // An old QuickTime movie without `ftyp`.
    let m = samples::bmff_movie(1, b"qt  ", 1000);
    let ftyp_len = u32::from_be_bytes(m[..4].try_into().unwrap()) as usize;
    let p = pv(&m[ftyp_len..]).unwrap();
    assert_eq!(p.note.as_deref(), Some(VIDEO_NOTE));
}

#[test]
fn m4a_song() {
    let p = pv(&media::m4a(1, "Ann", "Song", 5000)).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "Title"), Some("Song"));
    assert_eq!(fact_of(&p, "Artist"), Some("Ann"));
    assert_eq!(p.note, None);
}

#[test]
fn avi_motion_jpeg_and_others() {
    let frame = samples::jpeg(3, 320, 240, None);
    let p = pv(&avi(b"MJPG", &frame)).unwrap();
    check_invariants(&p);
    assert_eq!(p.source, Some(PictureSource::VideoFrame));
    assert_eq!(fact_of(&p, "Length"), Some("0:10"));
    assert_eq!(fact_of(&p, "Picture"), Some("320 × 240"));
    assert_eq!(fact_of(&p, "Video"), Some("Motion JPEG"));
    assert_eq!(p.note, None);

    let p = pv(&avi(b"XVID", &[1, 2, 3])).unwrap();
    assert_eq!(p.thumb, None);
    assert_eq!(fact_of(&p, "Video"), Some("DivX/Xvid (MPEG-4)"));
    assert_eq!(fact_of(&p, "Length"), Some("0:10"));
    assert_eq!(p.note.as_deref(), Some(VIDEO_NOTE));
}

#[test]
fn matroska_cover_and_facts() {
    let cover = samples::jpeg(4, 200, 100, None);
    let p = pv(&mkv("V_VP9", Some(&cover), None)).unwrap();
    check_invariants(&p);
    assert_eq!(p.source, Some(PictureSource::Embedded));
    assert_eq!(fact_of(&p, "Length"), Some("1:05"));
    assert_eq!(fact_of(&p, "Picture"), Some("1280 × 720"));
    assert_eq!(fact_of(&p, "Video"), Some("VP9"));

    let frame = samples::jpeg(5, 64, 48, None);
    let p = pv(&mkv("V_MJPEG", None, Some(&frame))).unwrap();
    assert_eq!(p.source, Some(PictureSource::VideoFrame));
    assert_eq!(fact_of(&p, "Video"), Some("Motion JPEG"));

    for (webm, live, codec) in [(false, false, "H.264"), (true, false, "VP8"), (true, true, "VP8")] {
        let p = pv(&media::matroska(1, webm, 3, "Holiday", live)).unwrap();
        check_invariants(&p);
        assert_eq!(fact_of(&p, "Video"), Some(codec));
        assert_eq!(fact_of(&p, "Title"), Some("Holiday"));
        assert_eq!(p.thumb, None);
        assert_eq!(p.note.as_deref(), Some(VIDEO_NOTE));
    }
}

// ---------------------------------------------------------------------------
// Documents

#[test]
fn pdf_facts_and_text() {
    let p = pv(&samples::pdf(1, 300)).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "Pages"), Some("1"));
    assert_eq!(fact_of(&p, "Title"), Some("Holiday"));
    // The sample's content stream is letters without operators: no text, no picture.
    assert_eq!(p.text, None);

    let p =
        pv(&text_pdf(b"BT /F1 12 Tf 72 700 Td (Hello world) Tj 0 -14 Td [(Sec) 20 (ond) -300 (line)] TJ ET")).unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("Hello world\nSecond line"));
    assert_eq!(fact_of(&p, "Pages"), Some("1"));
    assert_eq!(fact_of(&p, "Title"), Some("Trip (notes)"));
    assert_eq!(fact_of(&p, "Author"), Some("Ann"));
    assert_eq!(p.facts[0].0, "Pages");
    assert_eq!(p.thumb, None);
}

#[test]
fn pdf_tounicode_and_object_streams() {
    // A Type0 font whose codes map to letters through a ToUnicode CMap.
    let cmap = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <0000> <FFFF> endcodespacerange\n1 beginbfchar <0003> <0020> endbfchar\n1 beginbfrange <0010> <0029> <0061> endbfrange\nendcmap end end";
    let code = |s: &str| -> String {
        s.bytes().map(|b| if b == b' ' { "0003".to_string() } else { format!("{:04X}", 0x10 + (b - b'a')) }).collect()
    };
    let content = format!("BT /F2 10 Tf <{}> Tj ET", code("hello there"));
    let objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F2 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
        stream_obj("", content.as_bytes()),
        b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>".to_vec(),
        stream_obj("/Filter /FlateDecode", &zlib(cmap)),
    ];
    let p = pv(&pdf_file(&objs, "/Root 1 0 R")).unwrap();
    assert_eq!(p.text.as_deref(), Some("hello there"));

    // Without the map, two-byte codes are not shown as gibberish.
    let mut objs2 = objs.clone();
    objs2[4] = b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H >>".to_vec();
    let p = pv(&pdf_file(&objs2, "/Root 1 0 R")).unwrap();
    assert_eq!(p.text, None);
    assert_eq!(fact_of(&p, "Pages"), Some("1"));

    // Catalog, pages and info packed in a compressed object stream.
    let bodies: [(u32, &[u8]); 3] = [
        (1, b"<< /Type /Catalog /Pages 2 0 R >>"),
        (2, b"<< /Type /Pages /Kids [3 0 R] /Count 7 >>"),
        (6, b"<< /Title (Packed) /Producer (p) >>"),
    ];
    let mut index = String::new();
    let mut packed = Vec::new();
    for (n, b) in bodies {
        index += &format!("{n} {} ", packed.len());
        packed.extend(b);
        packed.push(b' ');
    }
    let first = index.len();
    let all = [index.into_bytes(), packed].concat();
    let file = pdf_numbered(
        &[
            (10, stream_obj(&format!("/Type /ObjStm /N 3 /First {first} /Filter /FlateDecode"), &zlib(&all))),
            (3, b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec()),
            (4, stream_obj("", b"BT (Packed objects work fine) Tj ET")),
        ],
        "/Root 1 0 R /Info 6 0 R",
    );
    let p = pv(&file).unwrap();
    assert_eq!(fact_of(&p, "Pages"), Some("7"));
    assert_eq!(fact_of(&p, "Title"), Some("Packed"));
    assert_eq!(p.text.as_deref(), Some("Packed objects work fine"));
}

fn samples_find(h: &[u8], n: &[u8]) -> usize {
    h.windows(n.len()).position(|w| w == n).unwrap()
}

#[test]
fn scanned_pdf_shows_the_page() {
    let scan = samples::jpeg(6, 200, 280, None);
    let objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 2 /Resources << /XObject << /Im0 5 0 R >> >> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
        stream_obj("/Filter /FlateDecode", &zlib(b"q 595 0 0 842 0 0 cm /Im0 Do Q")),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 200 /Height 280 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode",
            &scan,
        ),
    ];
    let p = pv(&pdf_file(&objs, "/Root 1 0 R")).unwrap();
    check_invariants(&p);
    assert_eq!(p.source, Some(PictureSource::Page));
    let t = p.thumb.as_ref().unwrap();
    assert_eq!((t.width, t.height), (114, 160));
    assert_eq!(fact_of(&p, "Pages"), Some("2"));
    assert_eq!(p.text, None);

    // A page with text isn't a scan.
    let mut objs = objs;
    objs[3] = stream_obj("", b"/Im0 Do BT (A real text page) Tj ET");
    let p = pv(&pdf_file(&objs, "/Root 1 0 R")).unwrap();
    assert_eq!(p.thumb, None);
    assert_eq!(p.text.as_deref(), Some("A real text page"));
}

#[test]
fn word_document() {
    let thumb = samples::jpeg(7, 120, 160, None);
    let d = samples::zip(&docx_members(vec![("docProps/thumbnail.jpeg", thumb)]));
    let p = pv(&d).unwrap();
    check_invariants(&p);
    assert_eq!(p.source, Some(PictureSource::Embedded));
    assert_eq!(p.text.as_deref(), Some(DOCX_TEXT));
    assert_eq!(fact_of(&p, "Title"), Some("Letter to Ann"));
    assert_eq!(fact_of(&p, "Author"), Some("Bob"));
    assert_eq!(fact_of(&p, "Pages"), Some("3"));
    assert!(!p.damaged);

    let p = pv(&samples::zip(&docx_members(Vec::new()))).unwrap();
    assert_eq!(p.thumb, None);
    assert_eq!(p.text.as_deref(), Some(DOCX_TEXT));

    let p = pv(&samples::docx(1, 200)).unwrap();
    assert_eq!(p.text.as_ref().map(|t| t.len()), Some(200));

    // Cut short: no central directory, the local headers still lead to the text.
    let d = samples::zip(&docx_members(Vec::new()));
    let p = pv(&d[..d.len() - 300]).unwrap();
    assert_eq!(p.text.as_deref(), Some(DOCX_TEXT));

    // A plain ZIP isn't a document.
    assert_eq!(pv(&samples::zip(&[("a.txt", b"hello".to_vec())])), None);
}

#[test]
fn spreadsheet_presentation_opendocument() {
    let x = samples::zip(&[
        ("xl/workbook.xml", b"<workbook><sheets><sheet name=\"A\" sheetId=\"1\"/><sheet name=\"B\" sheetId=\"2\"/></sheets></workbook>".to_vec()),
        (
            "xl/sharedStrings.xml",
            "<sst><si><t>Name</t></si><si><r><t>Fam</t></r><r><t>ily</t></r></si><si><t>Ünïcode &amp; more</t><rPh><t>ハ</t></rPh></si></sst>"
                .as_bytes()
                .to_vec(),
        ),
    ]);
    let p = pv(&x).unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("Name\nFamily\nÜnïcode & more"));
    assert_eq!(fact_of(&p, "Sheets"), Some("2"));

    let s = samples::zip(&[
        ("ppt/presentation.xml", b"<p:presentation/>".to_vec()),
        ("ppt/slides/slide2.xml", b"<p:sld><a:p><a:r><a:t>Second</a:t></a:r></a:p></p:sld>".to_vec()),
        (
            "ppt/slides/slide1.xml",
            b"<p:sld><p:sp><a:p><a:r><a:t>Our trip</a:t></a:r></a:p><a:p><a:r><a:t>June</a:t></a:r><a:br/><a:r><a:t>2024</a:t></a:r></a:p></p:sp></p:sld>".to_vec(),
        ),
        ("docProps/app.xml", b"<Properties><Slides>2</Slides></Properties>".to_vec()),
    ]);
    let p = pv(&s).unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("Our trip\nJune\n2024\n\nSecond"));
    assert_eq!(fact_of(&p, "Slides"), Some("2"));

    let o = samples::zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text".to_vec()),
        (
            "content.xml",
            b"<office:document-content><office:body><office:text><text:h text:outline-level=\"1\">Minutes</text:h><text:p>We met<text:s/>at <text:span text:style-name=\"T1\">noon</text:span>.</text:p><text:p/><text:p>Done<text:line-break/>Bye</text:p></office:text></office:body></office:document-content>".to_vec(),
        ),
        (
            "meta.xml",
            b"<office:meta><dc:title>Club minutes</dc:title><meta:initial-creator>Ann</meta:initial-creator><meta:document-statistic meta:page-count=\"2\"/></office:meta>".to_vec(),
        ),
        ("Thumbnails/thumbnail.png", samples::png(3, 64, 48)),
    ]);
    let p = pv(&o).unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("Minutes\nWe met at noon.\n\nDone\nBye"));
    assert_eq!(fact_of(&p, "Title"), Some("Club minutes"));
    assert_eq!(fact_of(&p, "Author"), Some("Ann"));
    assert_eq!(fact_of(&p, "Pages"), Some("2"));
    assert_eq!(p.source, Some(PictureSource::Embedded));
}

#[test]
fn old_office_files() {
    let d = doc_with(&utf16le("This is the text of a letter to Ann."), "Holiday plans");
    let p = pv(&d).unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("This is the text of a letter to Ann."));
    assert_eq!(fact_of(&p, "Title"), Some("Holiday plans"));

    let d = doc_with(b"Dear Bob, thanks for the lovely photos from the trip.\r", "Letter");
    let p = pv(&d).unwrap();
    assert_eq!(p.text.as_deref(), Some("Dear Bob, thanks for the lovely photos from the trip."));

    // Random main streams: a title, and no gibberish.
    for seed in 1..8 {
        for kind in [media::Office::Doc, media::Office::Xls, media::Office::Ppt] {
            let p = pv(&media::office(seed, kind, "Budget", 30_000)).unwrap();
            assert_eq!(fact_of(&p, "Title"), Some("Budget"));
            assert_eq!(p.text, None, "{kind:?} {seed}");
        }
    }

    let p = pv(&media::outlook_msg(1, "Lunch on Friday")).unwrap();
    assert_eq!(fact_of(&p, "Subject"), Some("Lunch on Friday"));
}

// ---------------------------------------------------------------------------
// Text

#[test]
fn plain_text_files() {
    let p = pv(b"Hello\r\n  world  \n\n\n\nthird\tline \x07end\n").unwrap();
    check_invariants(&p);
    assert_eq!(p.text.as_deref(), Some("Hello\nworld\n\nthird line end"));
    assert_eq!((p.thumb.as_ref(), p.facts.len(), p.note.as_ref(), p.damaged), (None, 0, None, false));

    let mut u = vec![0xFF, 0xFE];
    u.extend(utf16le("Grüße aus Köln\nZeile zwei"));
    assert_eq!(pv(&u).unwrap().text.as_deref(), Some("Grüße aus Köln\nZeile zwei"));
    let mut be = vec![0xFE, 0xFF];
    be.extend("Hi there".encode_utf16().flat_map(u16::to_be_bytes));
    assert_eq!(pv(&be).unwrap().text.as_deref(), Some("Hi there"));

    assert_eq!(pv(b"name,age\nAnn,41\nBob,39\n").unwrap().text.as_deref(), Some("name,age\nAnn,41\nBob,39"));
    assert_eq!(pv(b"caf\xE9 cr\xE8me \x80 5").unwrap().text.as_deref(), Some("café crème € 5"));
    // A UTF-8 character cut by the read limit is fine.
    let mut long = "é".repeat(40_000).into_bytes();
    long.push(b'x');
    assert!(pv(&long).unwrap().text.unwrap().starts_with("éé"));

    // Limits.
    let many: String = (0..100).map(|i| format!("line {i}\n")).collect();
    let t = pv(many.as_bytes()).unwrap().text.unwrap();
    assert_eq!(t.lines().count(), PREVIEW_TEXT_LINES);
    assert!(t.ends_with("line 29"));
    let wide = "word ".repeat(1000);
    let t = pv(wide.as_bytes()).unwrap().text.unwrap();
    assert!(t.chars().count() <= PREVIEW_TEXT_CHARS && t.chars().count() > 1100);

    // Binary data isn't text.
    let mut rng = Rng(7);
    let junk: Vec<u8> = (0..5000).map(|_| rng.next() as u8).collect();
    assert_eq!(pv(&junk), None);
    assert_eq!(pv(&[0u8; 100]), None);
    assert_eq!(pv(b"   \n\t\n  "), None);
}

#[test]
fn emails() {
    let p = pv(&media::eml(1, "Trip photos", 3000)).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "From"), Some("Ann <ann@example.org>"));
    assert_eq!(fact_of(&p, "To"), Some("Bob <bob@example.net>"));
    assert_eq!(fact_of(&p, "Subject"), Some("Trip photos"));
    assert_eq!(fact_of(&p, "Date"), Some("Sat, 1 Jun 2024 12:30:10 +0000"));
    assert_eq!(p.text.as_deref(), Some("Hi Bob,\nhere are the photos from the trip. See you soon!\nAnn"));
    assert_eq!(p.facts[0].0, "From");

    let m = "From: =?utf-8?B?SsO8cmdlbg==?= <j@example.org>\r\nSubject: =?iso-8859-1?Q?Gr=FC=DFe?= =?utf-8?q?_aus_K=C3=B6ln?=\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nSch=C3=B6ne Gr=\r\n=C3=BC=C3=9Fe\r\n";
    let p = pv(m.as_bytes()).unwrap();
    assert_eq!(fact_of(&p, "From"), Some("Jürgen <j@example.org>"));
    assert_eq!(fact_of(&p, "Subject"), Some("Grüße aus Köln"));
    assert_eq!(p.text.as_deref(), Some("Schöne Grüße"));

    let html = "From: a@b.c\nSubject: News\nContent-Type: multipart/alternative; boundary=XYZ\n\n--XYZ\nContent-Type: text/html\nContent-Transfer-Encoding: base64\n\nPGh0bWw+PHN0eWxlPnB7fTwvc3R5bGU+PHA+SGVsbG8gJmFtcDsgd2VsY29tZTwvcD48L2h0bWw+\n--XYZ--\n";
    assert_eq!(pv(html.as_bytes()).unwrap().text.as_deref(), Some("Hello & welcome"));

    let p = pv(&media::mbox(3)).unwrap();
    assert_eq!(fact_of(&p, "Subject"), Some("Note 0"));
    assert_eq!(p.text.as_deref(), Some("This is message number 0, with a few words of text in it.\nBest wishes, Ann"));
}

#[test]
fn rtf_text() {
    let r = b"{\\rtf1\\ansi{\\fonttbl{\\f0 Arial;}}{\\*\\generator Foo;}\\f0 Hello \\b world\\b0\\par Caf\\'e9 \\u8364? end\\par}";
    assert_eq!(pv(r).unwrap().text.as_deref(), Some("Hello world\nCafé € end"));
}

// ---------------------------------------------------------------------------
// Music and pictures

#[test]
fn songs() {
    let p = pv(&media::mp3(1, 10, Some(("Ann", "Song")), false)).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "Title"), Some("Song"));
    assert_eq!(fact_of(&p, "Artist"), Some("Ann"));
    assert_eq!(p.thumb, None);

    let p = pv(&mp3_with_cover(&samples::jpeg(8, 100, 100, None))).unwrap();
    assert_eq!(p.source, Some(PictureSource::Embedded));
    assert_eq!(fact_of(&p, "Title"), Some("Song"));

    let p = pv(&media::flac(1, 3, "Ann", "Song")).unwrap();
    assert_eq!(fact_of(&p, "Title"), Some("Song"));
    assert_eq!(fact_of(&p, "Artist"), Some("Ann"));
    assert_eq!(fact_of(&p, "Length"), Some("0:01"));
}

#[test]
fn photos_are_images() {
    let p = pv(&samples::jpeg(1, 640, 480, None)).unwrap();
    assert_eq!(p.source, Some(PictureSource::Image));
    assert_eq!(fact_of(&p, "Picture"), Some("640 × 480"));
    let (v, e) = on_volume(&samples::jpeg(1, 640, 480, None));
    assert_eq!(p.thumb, thumbnail(&v, &e, 160));
    // A text file that starts like a BMP is still text.
    assert_eq!(pv(b"BMW service notes: oil changed").unwrap().text.as_deref(), Some("BMW service notes: oil changed"));
}

// ---------------------------------------------------------------------------
// Damage

#[test]
fn damaged_text_stops_at_the_gap() {
    let text: String = (0..400).map(|i| format!("Line {i} of the diary.\n")).collect::<String>().replace('\n', " ");
    let (v, e) = on_volume(text.as_bytes());
    let bad = 4096 + 512;
    let src = FaultySource::new(v, vec![bad..bad + 512]);
    let p = preview(&src, &e, 160).unwrap();
    check_invariants(&p);
    assert!(p.damaged);
    let t = p.text.unwrap();
    assert!(text.starts_with(&t), "{t:?}");
    assert!(t.len() <= 512);

    // An unreadable first sector: nothing to tell the kind by.
    let (v, e) = on_volume(text.as_bytes());
    let src = FaultySource::new(v, vec![4096..4096 + 512]);
    assert_eq!(preview(&src, &e, 160), None);
}

#[test]
fn damaged_docx() {
    let filler: String = (0..3000).map(|i| format!("<w:p><w:r><w:t>Paragraph {i} text</w:t></w:r></w:p>")).collect();
    let xml = format!("<w:document><w:body>{filler}</w:body></w:document>");
    let d = samples::zip(&[("word/document.xml", xml.into_bytes()), ("docProps/core.xml", b"<x/>".to_vec())]);
    let intact = pv(&d).unwrap();
    assert!(!intact.damaged);
    let (v, e) = on_volume(&d);
    let bad = 4096 + 1024;
    let src = FaultySource::new(v, vec![bad..bad + 512]);
    let p = preview(&src, &e, 160).unwrap();
    check_invariants(&p);
    assert!(p.damaged);
    let t = p.text.unwrap_or_default();
    assert!(intact.text.unwrap().starts_with(&t), "{t:?}");
}

#[test]
fn damaged_cover_art_is_greyed() {
    let cover = samples::jpeg(9, 400, 400, None);
    let m = mp4_with_cover(&cover);
    // Cut inside the cover picture (the last thing in the file).
    let cut = &m[..m.len() - cover.len() / 2];
    let p = pv(cut).unwrap();
    check_invariants(&p);
    let t = p.thumb.unwrap();
    assert!(t.damaged_from_row.is_some_and(|r| r > 40 && r < 120), "{:?}", t.damaged_from_row);
    assert!(p.damaged);

    // Unreadable sectors inside the cover.
    let (v, e) = on_volume(&m);
    let at = 4096 + (m.len() - cover.len() / 3) as u64 / 512 * 512;
    let src = FaultySource::new(v, vec![at..at + 512]);
    let p = preview(&src, &e, 160).unwrap();
    assert!(p.damaged);
    assert!(p.thumb.unwrap().damaged_from_row.is_some());
}

// ---------------------------------------------------------------------------
// Hostile input

fn all_samples() -> Vec<Vec<u8>> {
    let small = samples::jpeg(1, 48, 32, None);
    vec![
        mp4_with_cover(&small),
        mjpeg_mov(&small, b"mjpa"),
        media::h264_movie(2, 10, media::MoovAt::Start, true).0,
        media::m4a(1, "Ann", "Song", 2000),
        avi(b"MJPG", &small),
        mkv("V_MJPEG", Some(&small), Some(&small)),
        media::matroska(2, true, 2, "Live", true),
        samples::pdf(2, 200),
        text_pdf(b"BT /F1 12 Tf 72 700 Td (Hello world) Tj ET"),
        samples::zip(&docx_members(vec![("docProps/thumbnail.jpeg", small.clone())])),
        doc_with(&utf16le("Some words of text in a document."), "T"),
        media::eml(2, "Hi", 500),
        b"{\\rtf1 {\\fonttbl x} Hello \\'e9\\u8364?\\par world}".to_vec(),
        media::flac(2, 1, "A", "B"),
        mp3_with_cover(&small),
        b"Plain text, with a line\nand another one.\n".to_vec(),
    ]
}

fn timed(data: &[u8]) -> (Option<Preview>, Duration) {
    let (v, e) = on_volume(data);
    let t = Instant::now();
    let p = preview(&v, &e, 64);
    (p, t.elapsed())
}

#[test]
fn every_sample_previews() {
    for (i, s) in all_samples().iter().enumerate() {
        let p = pv(s).unwrap_or_else(|| panic!("sample {i}"));
        check_invariants(&p);
        assert!(p.thumb.is_some() || p.text.is_some() || !p.facts.is_empty(), "sample {i}: {p:?}");
    }
}

#[test]
fn truncations_and_mutations_never_panic() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut slowest = Duration::ZERO;
    for base in all_samples() {
        // Truncated at many lengths.
        let step = (base.len() / 60).max(1);
        for len in (1..base.len()).step_by(step) {
            let (p, t) = timed(&base[..len]);
            slowest = slowest.max(t);
            if let Some(p) = p {
                check_invariants(&p);
            }
        }
        // Bytes flipped and overwritten.
        for _ in 0..150 {
            let mut d = base.clone();
            for _ in 0..1 + rng.below(6) {
                let i = rng.below(d.len());
                d[i] = match rng.below(4) {
                    0 => d[i] ^ (1 << rng.below(8)),
                    1 => [0x00, 0xFF, 0x7F, 0x80][rng.below(4)],
                    _ => rng.next() as u8,
                };
            }
            let (p, t) = timed(&d);
            slowest = slowest.max(t);
            if let Some(p) = p {
                check_invariants(&p);
            }
        }
    }
    assert!(slowest < Duration::from_secs(2), "slowest preview took {slowest:?}");
}

#[test]
fn huge_declared_sizes() {
    let small = samples::jpeg(1, 48, 32, None);
    let check = |d: &[u8]| {
        let (p, t) = timed(d);
        assert!(t < Duration::from_secs(2), "{t:?}");
        if let Some(p) = p {
            check_invariants(&p);
        }
    };
    // BMFF: moov claims 4 GiB, and a 64-bit size of 2^64 - 1.
    let m = mp4_with_cover(&small);
    let moov = samples_find(&m, b"moov") - 4;
    let mut a = m.clone();
    a[moov..moov + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    check(&a);
    let mut b = m.clone();
    b[moov..moov + 4].copy_from_slice(&1u32.to_be_bytes());
    b.splice(moov + 8..moov + 8, u64::MAX.to_be_bytes());
    check(&b);
    // Every box size field at 0xFFFFFFFF in turn.
    for ty in [&b"mvhd"[..], b"trak", b"mdia", b"stsd", b"udta", b"meta", b"ilst", b"covr", b"data"] {
        let mut c = m.clone();
        let at = samples_find(&c, ty) - 4;
        c[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        check(&c);
    }
    // EBML: the Segment and an attachment claim 2^56 - 2 bytes.
    let k = mkv("V_MJPEG", Some(&small), Some(&small));
    for id in [&[0x18u8, 0x53, 0x80, 0x67][..], &[0x46, 0x5C], &[0x1F, 0x43, 0xB6, 0x75]] {
        let mut c = k.clone();
        let at = samples_find(&c, id) + id.len();
        c[at..at + 8].copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]);
        check(&c);
    }
    // ZIP: a member claiming 4 GiB uncompressed (and compressed).
    let z = samples::zip(&docx_members(Vec::new()));
    let mut c = z.clone();
    let mut from = 0;
    while let Some(p) = c[from..].windows(4).position(|w| w == b"PK\x01\x02") {
        let at = from + p;
        c[at + 20..at + 28].copy_from_slice(&[0xFF; 8]);
        from = at + 4;
    }
    check(&c);
    // PDF: an absurd /Length.
    let pdf = text_pdf(b"BT (Long length) Tj ET");
    let i = samples_find(&pdf, b"/Length ") + 8;
    let j = i + pdf[i..].iter().position(|&b| b == b' ').unwrap();
    let mut c = pdf[..i].to_vec();
    c.extend(b"99999999999");
    c.extend(&pdf[j..]);
    let p = pv(&c).unwrap();
    assert_eq!(p.text.as_deref(), Some("Long length"));
    // AVI: chunk sizes of 4 GiB.
    let mut c = avi(b"MJPG", &small);
    let at = samples_find(&c, b"00dc") + 4;
    c[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    check(&c);
}

#[test]
fn deflate_bombs_are_capped() {
    let bomb = zero_bomb(100 << 20);
    assert!(bomb.len() < 1 << 20);
    let z = zip_raw(&[
        ("word/document.xml", 8, bomb.clone(), u32::MAX),
        ("docProps/core.xml", 0, b"<dc:title>Bomb</dc:title>".to_vec(), 26),
    ]);
    let (p, t) = timed(&z);
    assert!(t < Duration::from_secs(3), "{t:?}");
    let p = p.unwrap();
    assert_eq!(fact_of(&p, "Title"), Some("Bomb"));
    assert_eq!(p.text, None);
    let (out, done) = ctx::inflate(&bomb, false, ctx::INFLATE_MAX);
    assert_eq!((out.len(), done), (ctx::INFLATE_MAX, false));

    // The same bomb as a PDF content stream.
    let mut zl = vec![0x78, 0x9C];
    zl.extend(&bomb);
    let objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
        stream_obj("/Filter /FlateDecode", &zl),
    ];
    let (p, t) = timed(&pdf_file(&objs, "/Root 1 0 R"));
    assert!(t < Duration::from_secs(3), "{t:?}");
    assert_eq!(fact_of(&p.unwrap(), "Pages"), Some("1"));
}

#[test]
fn big_inputs_stay_fast() {
    let n = 24 << 20;
    let mut cases: Vec<Vec<u8>> = Vec::new();
    // A PDF of nothing but object headers.
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut i = 0;
    while pdf.len() < n {
        pdf.extend(format!("{i} 0 obj << /Type /Page /Contents {i} 0 R >> endobj\n").as_bytes());
        i += 1;
    }
    cases.push(pdf);
    // Text of one long line, and of many lines.
    cases.push(vec![b'a'; n]);
    cases.push(b"x\n".repeat(n / 2));
    // ZIP local headers back to back.
    let one = zip_raw(&[("a", 0, vec![], 0)]);
    let local = &one[..one.len() - 22 - 47];
    cases.push(local.repeat(n / local.len()));
    // EBML with tiny elements; BMFF with tiny boxes.
    let mut e = media::ebml(0x1A45_DFA3, &[]);
    e.extend([0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    e.extend([0xEC, 0x80].repeat(n / 2));
    cases.push(e);
    let mut b = ftyp(b"isom");
    b.extend(bx(b"free", &[]).repeat(n / 8));
    cases.push(b);
    let mut moov = ftyp(b"isom");
    moov.extend(((n - 20) as u32).to_be_bytes());
    moov.extend(b"moov");
    moov.extend(bx(b"trak", &[]).repeat(n / 8));
    cases.push(moov);
    // A compound file whose sectors chain in circles.
    let mut c = media::office(1, media::Office::Doc, "x", 5000);
    c.resize(n, b'A');
    cases.push(c);
    // PDF objects that never close, and HTML full of script tags.
    let mut open = b"%PDF-1.4\n".to_vec();
    while open.len() < n {
        open.extend(b"1 0 obj [ (x 2 0 obj << /A [ ");
    }
    cases.push(open);
    let mut html = b"From: a@b.c\nSubject: x\nContent-Type: text/html\n\n".to_vec();
    html.extend(b"<script>".repeat(n / 8));
    cases.push(html);
    let mut rtf = b"{\\rtf1 ".to_vec();
    rtf.extend(b"{\\fonttbl ".repeat(n / 10));
    cases.push(rtf);
    // A page of nothing but drawing, and a page of glyph numbers.
    let draw = b"10 20 300 400 re f 1 0 0 rg 0.5 w 10 10 m 20 20 l S\n".repeat(200_000);
    let glyphs = b"BT /F1 9 Tf <0001020304050607> Tj ET\n".repeat(200_000);
    for content in [draw, glyphs] {
        cases.push(pdf_file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R 3 0 R 3 0 R] /Count 3 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Contents [4 0 R 4 0 R] >>".to_vec(),
                stream_obj("/Filter /FlateDecode", &zlib(&content)),
            ],
            "/Root 1 0 R",
        ));
    }
    // Random data behind each signature.
    let mut rng = Rng(99);
    let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
    for magic in [
        &cfb::MAGIC[..],
        b"%PDF-1.7",
        b"PK\x03\x04",
        b"\x1a\x45\xdf\xa3",
        b"RIFF\0\0\0\x10AVI ",
        b"\0\0\0\x18ftypisom",
        b"\0\0\0\x18ftypheic",
        b"8BPS\x00\x01\0\0\0\0\0\0",
        b"P6\n16 16\n255\n",
        b"<svg width=\"100\" height=\"100\">",
        b"ID3\x04",
        b"fLaC",
    ] {
        let mut d = magic.to_vec();
        d.extend(&junk);
        cases.push(d);
    }
    for (k, d) in cases.iter().enumerate() {
        let (p, t) = timed(d);
        assert!(t < Duration::from_secs(2), "case {k}: {t:?}");
        if let Some(p) = p {
            check_invariants(&p);
        }
    }
}

fn psd_header(w: u32, h: u32, channels: u16, color_mode: u16) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(b"8BPS");
    b.extend(1u16.to_be_bytes());
    b.extend([0u8; 6]);
    b.extend(channels.to_be_bytes());
    b.extend(h.to_be_bytes());
    b.extend(w.to_be_bytes());
    b.extend(8u16.to_be_bytes());
    b.extend(color_mode.to_be_bytes());
    b.extend(0u32.to_be_bytes()); // Color mode data len
    b
}

fn full_box(ty: &[u8; 4], ver: u8, flags: [u8; 3], payload: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(4 + payload.len());
    d.push(ver);
    d.extend(flags);
    d.extend(payload);
    bx(ty, &d)
}

#[test]
fn psd_embedded_thumb_and_composite_fallback() {
    // 1. PSD with resource 1036 embedded JPEG thumbnail.
    let thumb = samples::jpeg(4, 160, 120, None);
    let mut res_data = vec![0u8; 28];
    res_data[..4].copy_from_slice(&1u32.to_be_bytes());
    res_data.extend(&thumb);

    let mut res_block = Vec::new();
    res_block.extend(b"8BIM");
    res_block.extend(1036u16.to_be_bytes());
    res_block.extend([0u8, 0u8]); // empty Pascal name, padded to even
    res_block.extend((res_data.len() as u32).to_be_bytes());
    res_block.extend(&res_data);
    if res_block.len() % 2 == 1 {
        res_block.push(0);
    }

    let mut psd = psd_header(1200, 900, 3, 3);
    psd.extend((res_block.len() as u32).to_be_bytes());
    psd.extend(&res_block);
    psd.extend(0u32.to_be_bytes()); // Layer & mask len

    let p = pv(&psd).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "Format"), Some("Photoshop PSD"));
    assert_eq!(fact_of(&p, "Picture"), Some("1200 × 900"));
    assert_eq!(p.source, Some(PictureSource::Embedded));
    assert!(p.thumb.is_some());

    // 2. PSD with no embedded thumb -> PackBits RLE 8-bit RGB composite fallback.
    let (w, h) = (16u32, 12u32);
    let mut rle_psd = psd_header(w, h, 3, 3);
    rle_psd.extend(0u32.to_be_bytes()); // Image resources len = 0
    rle_psd.extend(0u32.to_be_bytes()); // Layer & mask len = 0
    rle_psd.extend(1u16.to_be_bytes()); // Compression = RLE (PackBits)
    // 3 * 12 rows, each encoded as one PackBits run [-15 (repeat 16x), value] = 2 bytes.
    for _ in 0..(3 * h) {
        rle_psd.extend(2u16.to_be_bytes());
    }
    for c in 0u8..3 {
        for _ in 0..h {
            let run: u8 = (-15i8) as u8; // repeat next byte 16 times
            rle_psd.push(run);
            rle_psd.push(if c == 0 { 220 } else { 40 });
        }
    }
    let p2 = pv(&rle_psd).unwrap();
    check_invariants(&p2);
    assert_eq!(fact_of(&p2, "Picture"), Some("16 × 12"));
    assert_eq!(p2.source, Some(PictureSource::Image));
    let t2 = p2.thumb.as_ref().unwrap();
    assert_eq!((t2.width, t2.height), (16, 12));
    assert_eq!(&t2.rgba[0..4], &[220, 40, 40, 255]);
}

#[test]
fn heif_and_avif_previews() {
    let thumb = samples::jpeg(9, 160, 120, None);
    // Build HEIC with primary item 1, thumbnail item 2 (`thmb`), `ispe` 4000x3000.
    let pitm = full_box(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
    let mut infe1 = Vec::new();
    infe1.extend(1u16.to_be_bytes());
    infe1.extend(0u16.to_be_bytes());
    infe1.extend(b"hvc1");
    infe1.extend(b"Main\0");
    let mut infe2 = Vec::new();
    infe2.extend(2u16.to_be_bytes());
    infe2.extend(0u16.to_be_bytes());
    infe2.extend(b"jpeg");
    infe2.extend(b"Thmb\0");
    let mut iinf_body = Vec::new();
    iinf_body.extend(2u16.to_be_bytes());
    iinf_body.extend(full_box(b"infe", 2, [0; 3], &infe1));
    iinf_body.extend(full_box(b"infe", 2, [0; 3], &infe2));
    let iinf = full_box(b"iinf", 0, [0; 3], &iinf_body);

    let mut thmb_ref = Vec::new();
    thmb_ref.extend(2u16.to_be_bytes());
    thmb_ref.extend(1u16.to_be_bytes());
    thmb_ref.extend(1u16.to_be_bytes());
    let iref = full_box(b"iref", 0, [0; 3], &bx(b"thmb", &thmb_ref));

    let mut ispe_p = Vec::new();
    ispe_p.extend(4000u32.to_be_bytes());
    ispe_p.extend(3000u32.to_be_bytes());
    let ipco = bx(b"ipco", &full_box(b"ispe", 0, [0; 3], &ispe_p));
    let mut ipma_body = Vec::new();
    ipma_body.extend(1u32.to_be_bytes()); // entry count
    ipma_body.extend(1u16.to_be_bytes()); // item 1
    ipma_body.push(1); // 1 association
    ipma_body.push(1); // property index 1
    let ipma = full_box(b"ipma", 0, [0; 3], &ipma_body);
    let iprp = bx(b"iprp", &[ipco, ipma].concat());

    // Build `iloc` pointing via construction_method=1 inside `idat`!
    let mut iloc_body = Vec::new();
    iloc_body.push(0x44); // offset_size=4, len_size=4
    iloc_body.push(0x00); // base_offset_size=0, index_size=0
    iloc_body.extend(1u16.to_be_bytes()); // 1 item
    iloc_body.extend(2u16.to_be_bytes()); // item 2
    iloc_body.extend(1u16.to_be_bytes()); // method 1 = idat
    iloc_body.extend(0u16.to_be_bytes()); // data ref
    iloc_body.extend(1u16.to_be_bytes()); // 1 extent
    iloc_body.extend(0u32.to_be_bytes()); // offset 0 in idat
    iloc_body.extend((thumb.len() as u32).to_be_bytes());
    let iloc = full_box(b"iloc", 1, [0; 3], &iloc_body);
    let idat = bx(b"idat", &thumb);

    let meta = full_box(b"meta", 0, [0; 3], &[pitm, iinf, iref, iprp, iloc, idat].concat());
    let mut heic = ftyp(b"heic");
    heic.extend(meta);

    let p = pv(&heic).unwrap();
    check_invariants(&p);
    assert_eq!(fact_of(&p, "Format"), Some("HEIC image"));
    assert_eq!(fact_of(&p, "Picture"), Some("4000 × 3000"));
    assert_eq!(p.source, Some(PictureSource::Embedded));
    assert!(p.thumb.is_some());

    // Minimal AVIF header with ftyp + dimensions.
    let avif_ispe =
        bx(b"ipco", &full_box(b"ispe", 0, [0; 3], &[1920u32.to_be_bytes(), 1080u32.to_be_bytes()].concat()));
    let avif_meta = full_box(b"meta", 0, [0; 3], &bx(b"iprp", &avif_ispe));
    let mut avif = ftyp(b"avif");
    avif.extend(avif_meta);
    let p_avif = pv(&avif).unwrap();
    check_invariants(&p_avif);
    assert_eq!(fact_of(&p_avif, "Format"), Some("AVIF image"));
    assert_eq!(fact_of(&p_avif, "Picture"), Some("1920 × 1080"));
}

#[test]
fn ico_pnm_and_svg_previews() {
    // 1. Multi-entry ICO with PNG payload.
    let png = samples::png(5, 64, 64);
    let hdr_len = 6 + 16;
    let mut ico = Vec::new();
    ico.extend([0, 0, 1, 0]);
    ico.extend(1u16.to_be_bytes());
    ico.pop();
    ico.pop();
    ico.extend(1u16.to_le_bytes());
    ico.extend([64, 64, 0, 0]);
    ico.extend(1u16.to_le_bytes());
    ico.extend(32u16.to_le_bytes());
    ico.extend((png.len() as u32).to_le_bytes());
    ico.extend((hdr_len as u32).to_le_bytes());
    ico.extend(&png);
    let p_ico = pv(&ico).unwrap();
    check_invariants(&p_ico);
    assert_eq!(fact_of(&p_ico, "Format"), Some("Windows icon"));
    assert_eq!(fact_of(&p_ico, "Picture"), Some("64 × 64"));
    assert_eq!(p_ico.source, Some(PictureSource::Image));

    // 2. PPM P6 truncated midway.
    let mut ppm = b"P6\n4 4\n255\n".to_vec();
    ppm.extend([10, 200, 30].repeat(8)); // only 2 of 4 rows
    let p_ppm = pv(&ppm).unwrap();
    check_invariants(&p_ppm);
    assert_eq!(fact_of(&p_ppm, "Format"), Some("PPM image"));
    assert_eq!(fact_of(&p_ppm, "Picture"), Some("4 × 4"));
    assert!(p_ppm.damaged);
    assert_eq!(p_ppm.thumb.as_ref().unwrap().damaged_from_row, Some(2));

    // 3. SVG metadata preview.
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 800 600\"><title>Park &amp; Lake</title><rect/></svg>";
    let p_svg = pv(svg).unwrap();
    check_invariants(&p_svg);
    assert_eq!(fact_of(&p_svg, "Format"), Some("SVG vector image"));
    assert_eq!(fact_of(&p_svg, "Title"), Some("Park & Lake"));
    assert_eq!(fact_of(&p_svg, "Picture"), Some("800 × 600"));
}
