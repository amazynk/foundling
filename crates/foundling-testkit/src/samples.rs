//! Valid sample files of the kinds people lose, for carving tests.
//!
//! The data is pseudo-random and incompressible, like real photos and video.
//! The *structure* is exact, so a validator that accepts one of these has
//! really parsed it.

use crate::pattern;

/// Camera metadata to embed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exif {
    pub make: String,
    pub model: String,
    /// `"YYYY:MM:DD HH:MM:SS"`, as EXIF stores it.
    pub date: String,
}

impl Exif {
    pub fn canon(date: &str) -> Self {
        Self { make: "Canon".into(), model: "Canon EOS R6".into(), date: date.into() }
    }
}

/// A real baseline JPEG: noisy content, restart markers every 4 MCUs (like
/// many cameras), and an optional EXIF block.
pub fn jpeg(seed: u64, width: u16, height: u16, exif: Option<&Exif>) -> Vec<u8> {
    jpeg_with_interval(seed, width, height, exif, 4)
}

/// Baseline JPEG without restart markers, as produced by many encoders.
pub fn jpeg_without_restarts(seed: u64, width: u16, height: u16) -> Vec<u8> {
    jpeg_with_interval(seed, width, height, None, 0)
}

fn jpeg_with_interval(seed: u64, width: u16, height: u16, exif: Option<&Exif>, interval: u16) -> Vec<u8> {
    let noise = pattern::bytes(seed, width as usize * height as usize * 3);
    // Smooth gradient plus noise, so it compresses like a photo.
    let pixels: Vec<u8> = noise
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let p = i / 3;
            let (x, y) = (p % width as usize, p / width as usize);
            ((x + y + (i % 3) * 40) as u8 / 2).wrapping_add(n / 4)
        })
        .collect();
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, 90);
    if interval > 0 {
        enc.set_restart_interval(interval);
    }
    if let Some(e) = exif {
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(tiff_le(e, &[], None));
        enc.add_app_segment(1, app1).expect("APP1 fits");
    }
    enc.encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb).expect("valid image");
    out
}

/// A TIFF-based camera RAW: IFD0 with Make/Model, an EXIF IFD with
/// DateTimeOriginal, and one strip of "sensor data". `flavor` picks the
/// format-specific markers.
pub fn tiff_raw(seed: u64, exif: &Exif, strip_len: usize, flavor: RawFlavor) -> Vec<u8> {
    let strip = pattern::bytes(seed, strip_len);
    let mut v = tiff_le(exif, &flavor.extra_tags(), Some(&strip));
    if flavor == RawFlavor::Cr2 {
        // CR2: "CR", version 2.0, and the RAW IFD offset at bytes 8..16.
        v[8..12].copy_from_slice(&[b'C', b'R', 2, 0]);
    }
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawFlavor {
    Cr2,
    Nef,
    Arw,
    Dng,
    PlainTiff,
}

impl RawFlavor {
    fn extra_tags(self) -> Vec<(u16, u16, Vec<u8>)> {
        match self {
            // DNGVersion 1.4.0.0
            RawFlavor::Dng => vec![(50706, 1, vec![1, 4, 0, 0])],
            _ => Vec::new(),
        }
    }
}

/// Build a little-endian TIFF. Layout:
/// `header | IFD0 | IFD0 data | EXIF IFD | EXIF data | strip`.
/// The header is 16 bytes (not 8), so CR2 can put its marker at 8..16.
fn tiff_le(exif: &Exif, extra: &[(u16, u16, Vec<u8>)], strip: Option<&[u8]>) -> Vec<u8> {
    fn ascii(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }
    // (tag, type, payload). Type 2 = ASCII, 4 = LONG, 1 = BYTE.
    let mut ifd0: Vec<(u16, u16, Vec<u8>)> =
        vec![(271, 2, ascii(&exif.make)), (272, 2, ascii(&exif.model)), (306, 2, ascii(&exif.date))];
    ifd0.extend(extra.iter().cloned());
    // Pointer tags; values patched once offsets are known.
    let has_strip = strip.is_some();
    if has_strip {
        ifd0.push((273, 4, vec![0; 4])); // StripOffsets
        ifd0.push((279, 4, (strip.map_or(0, <[u8]>::len) as u32).to_le_bytes().to_vec())); // StripByteCounts
    }
    ifd0.push((34665, 4, vec![0; 4])); // ExifIFD
    ifd0.sort_by_key(|e| e.0);
    let exif_ifd: Vec<(u16, u16, Vec<u8>)> = vec![(36867, 2, ascii(&exif.date))];

    let ifd_size = |n: usize| 2 + 12 * n + 4;
    let data_size = |ents: &[(u16, u16, Vec<u8>)]| {
        ents.iter().filter(|e| e.2.len() > 4).map(|e| e.2.len().next_multiple_of(2)).sum::<usize>()
    };
    let ifd0_off = 16;
    let exif_off = ifd0_off + ifd_size(ifd0.len()) + data_size(&ifd0);
    let strip_off = exif_off + ifd_size(exif_ifd.len()) + data_size(&exif_ifd);
    for e in &mut ifd0 {
        match e.0 {
            273 => e.2 = (strip_off as u32).to_le_bytes().to_vec(),
            34665 => e.2 = (exif_off as u32).to_le_bytes().to_vec(),
            _ => {}
        }
    }

    let mut out = vec![b'I', b'I', 42, 0];
    out.extend((ifd0_off as u32).to_le_bytes());
    out.resize(16, 0);
    for (ents, base) in [(&ifd0, ifd0_off), (&exif_ifd, exif_off)] {
        assert_eq!(out.len(), base);
        let mut data_pos = base + ifd_size(ents.len());
        let mut data = Vec::new();
        out.extend((ents.len() as u16).to_le_bytes());
        for (tag, ty, payload) in ents.iter() {
            out.extend(tag.to_le_bytes());
            out.extend(ty.to_le_bytes());
            let count = if *ty == 4 { payload.len() / 4 } else { payload.len() };
            out.extend((count as u32).to_le_bytes());
            if payload.len() <= 4 {
                let mut v = payload.clone();
                v.resize(4, 0);
                out.extend(v);
            } else {
                out.extend((data_pos as u32).to_le_bytes());
                data.extend(payload);
                if payload.len() % 2 == 1 {
                    data.push(0);
                }
                data_pos += payload.len().next_multiple_of(2);
            }
        }
        out.extend(0u32.to_le_bytes()); // no next IFD
        out.extend(data);
    }
    if let Some(s) = strip {
        assert_eq!(out.len(), strip_off);
        out.extend_from_slice(s);
    }
    out
}

/// A PNG with valid chunk CRCs and a zlib-compressed IDAT.
pub fn png(seed: u64, width: u32, height: u32) -> Vec<u8> {
    let mut raw = Vec::new();
    let noise = pattern::bytes(seed, (width * height * 3) as usize);
    for row in noise.chunks(width as usize * 3) {
        raw.push(0); // filter: none
        raw.extend_from_slice(row);
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(width.to_be_bytes());
    ihdr.extend(height.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"tIME", &[0x07, 0xE8, 6, 1, 12, 30, 10]); // 2024-06-01 12:30:10
    png_chunk(&mut out, b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6));
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// A PNG like [`png`] whose image data is split into `IDAT` chunks of
/// `chunk` bytes, as libpng writes them (8 KiB).
pub fn png_chunked(seed: u64, width: u32, height: u32, chunk: usize) -> Vec<u8> {
    let whole = png(seed, width, height);
    // Signature, IHDR (25), tIME (19), then the one IDAT.
    let at = 8 + 25 + 19;
    let len = u32::from_be_bytes([whole[at], whole[at + 1], whole[at + 2], whole[at + 3]]) as usize;
    let data = &whole[at + 8..at + 8 + len];
    let mut out = whole[..at].to_vec();
    for c in data.chunks(chunk.max(1)) {
        png_chunk(&mut out, b"IDAT", c);
    }
    png_chunk(&mut out, b"IEND", &[]);
    out
}

fn png_chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(ty);
    out.extend(data);
    let mut h = crc32fast::Hasher::new();
    h.update(ty);
    h.update(data);
    out.extend(h.finalize().to_be_bytes());
}

fn bmff_box(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend(ty);
    b.extend(payload);
    b
}

/// An ISO-BMFF movie (`brand` "isom" → MP4, "qt  " → MOV, "crx " → CR3).
/// Laid out `ftyp, mdat, moov` like a camera writes it, with a sample table
/// whose chunk offsets point into the mdat. Created 2024-06-01 12:30:10 UTC.
pub fn bmff_movie(seed: u64, brand: &[u8; 4], mdat_len: usize) -> Vec<u8> {
    let mut ftyp = brand.to_vec();
    ftyp.extend(0u32.to_be_bytes());
    ftyp.extend(brand);
    ftyp.extend(b"mp41");
    let ftyp = bmff_box(b"ftyp", &ftyp);
    let mdat = bmff_box(b"mdat", &pattern::bytes(seed, mdat_len));
    let mdat_data = (ftyp.len() + 8) as u32;

    // mvhd v0: version/flags, creation, modification, timescale, duration, …
    let created: u32 = 3_800_089_810; // 2024-06-01 12:30:10 in seconds since 1904
    let mut mvhd = vec![0u8; 4];
    mvhd.extend(created.to_be_bytes());
    mvhd.extend(created.to_be_bytes());
    mvhd.extend(1000u32.to_be_bytes());
    mvhd.extend(5000u32.to_be_bytes());
    mvhd.resize(100, 0);
    // stco: version/flags, entry count, offsets (four chunks spread over mdat).
    let mut stco = vec![0u8; 4];
    stco.extend(4u32.to_be_bytes());
    for k in 0..4u32 {
        stco.extend((mdat_data + k * (mdat_len as u32 / 4)).to_be_bytes());
    }
    let stbl = bmff_box(b"stbl", &bmff_box(b"stco", &stco));
    let minf = bmff_box(b"minf", &stbl);
    let mdia = bmff_box(b"mdia", &minf);
    let trak = bmff_box(b"trak", &mdia);
    let mut moov = bmff_box(b"mvhd", &mvhd);
    moov.extend(trak);
    let moov = bmff_box(b"moov", &moov);
    [ftyp, mdat, moov].concat()
}

/// A HEIC-like image: `ftyp heic, meta, mdat`.
pub fn heic(seed: u64, mdat_len: usize) -> Vec<u8> {
    let mut ftyp = b"heic".to_vec();
    ftyp.extend(0u32.to_be_bytes());
    ftyp.extend(b"mif1heic");
    let mut meta = vec![0u8; 4];
    meta.extend(bmff_box(b"hdlr", &[0u8; 24]));
    [bmff_box(b"ftyp", &ftyp), bmff_box(b"meta", &meta), bmff_box(b"mdat", &pattern::bytes(seed, mdat_len))].concat()
}

/// A PCM WAV file.
pub fn wav(seed: u64, data_len: usize) -> Vec<u8> {
    let mut fmt = Vec::new();
    fmt.extend(1u16.to_le_bytes()); // PCM
    fmt.extend(2u16.to_le_bytes()); // stereo
    fmt.extend(48_000u32.to_le_bytes());
    fmt.extend((48_000u32 * 4).to_le_bytes());
    fmt.extend(4u16.to_le_bytes());
    fmt.extend(16u16.to_le_bytes());
    let mut body = b"WAVE".to_vec();
    body.extend(b"fmt ");
    body.extend((fmt.len() as u32).to_le_bytes());
    body.extend(fmt);
    body.extend(b"data");
    body.extend((data_len as u32).to_le_bytes());
    body.extend(pattern::bytes(seed, data_len));
    if data_len % 2 == 1 {
        body.push(0);
    }
    let mut out = b"RIFF".to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

/// A small but valid PDF with a classic xref table and a creation date.
pub fn pdf(seed: u64, padding: usize) -> Vec<u8> {
    let filler: String = pattern::bytes(seed, padding).iter().map(|b| (b'a' + b % 26) as char).collect();
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_string(),
        format!("<< /Length {} >>\nstream\n{filler}\nendstream", filler.len() + 1),
        "<< /CreationDate (D:20240601123010+00'00') /Title (Holiday) >>".to_string(),
    ];
    let mut out = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {} /Root 1 0 R /Info 5 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1)
            .as_bytes(),
    );
    out
}

/// A Word document: a ZIP with `[Content_Types].xml`, deflated members,
/// real CRCs and a central directory.
pub fn docx(seed: u64, body_len: usize) -> Vec<u8> {
    let text: String = pattern::bytes(seed, body_len).iter().map(|b| (b'a' + b % 26) as char).collect();
    let members: Vec<(&str, Vec<u8>)> = vec![
        ("[Content_Types].xml", b"<?xml version=\"1.0\"?><Types/>".to_vec()),
        ("word/document.xml", format!("<w:document><w:t>{text}</w:t></w:document>").into_bytes()),
        (
            "docProps/core.xml",
            b"<cp:coreProperties><dcterms:created xsi:type=\"dcterms:W3CDTF\">2024-06-01T12:30:10Z</dcterms:created></cp:coreProperties>"
                .to_vec(),
        ),
    ];
    zip(&members)
}

/// A ZIP archive with deflate-compressed members.
pub fn zip(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in members {
        let comp = miniz_oxide::deflate::compress_to_vec(data, 6);
        let crc = crc32fast::hash(data);
        let local = out.len() as u32;
        let header = |sig: u32, central_dir: bool| {
            let mut h = sig.to_le_bytes().to_vec();
            if central_dir {
                h.extend(20u16.to_le_bytes()); // made by
            }
            h.extend(20u16.to_le_bytes()); // needed
            h.extend(0u16.to_le_bytes()); // flags
            h.extend(8u16.to_le_bytes()); // deflate
            h.extend(0x6000u16.to_le_bytes()); // time
            h.extend(0x58C1u16.to_le_bytes()); // date 2024-06-01
            h.extend(crc.to_le_bytes());
            h.extend((comp.len() as u32).to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes()); // extra
            if central_dir {
                h.extend([0u8; 6]); // comment len, disk number, internal attributes
                h.extend(0u32.to_le_bytes()); // ext attr
                h.extend(local.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend(&comp);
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

/// A Fujifilm RAF: fixed header, an embedded JPEG preview (with EXIF), and
/// a CFA block of sensor data.
pub fn raf(seed: u64, model: &str, cfa_len: usize) -> Vec<u8> {
    let preview = jpeg(
        seed,
        160,
        120,
        Some(&Exif { make: "FUJIFILM".into(), model: model.into(), date: "2024:06:01 12:30:10".into() }),
    );
    let jpeg_off = 0x100u32;
    let cfa_off = (jpeg_off as usize + preview.len()).next_multiple_of(16) as u32;
    let mut v = b"FUJIFILMCCD-RAW 0201FF383501".to_vec();
    v.resize(0x1C, 0);
    v.extend(model.as_bytes());
    v.resize(0x54, 0);
    for x in [jpeg_off, preview.len() as u32, 0, 0, cfa_off, cfa_len as u32] {
        v.extend(x.to_be_bytes());
    }
    v.resize(jpeg_off as usize, 0);
    v.extend(&preview);
    v.resize(cfa_off as usize, 0);
    v.extend(pattern::bytes(seed + 1, cfa_len));
    v
}
