//! Small valid files of the further formats the carver knows (GIF, BMP,
//! JPEG 2000, icons, more camera RAW, MPEG streams, Windows Media, Flash
//! video, Ogg, AIFF, AAC, Monkey's Audio, WavPack, MIDI, AMR, RealMedia,
//! CAF, Sun audio, DSD, DV).
//!
//! Each is written from the format's specification, independently of the
//! carver, with pseudo-random content and exact structure.

use crate::pattern;
use crate::samples::{self, Exif, RawFlavor};

fn be16(v: &mut Vec<u8>, x: u16) {
    v.extend(x.to_be_bytes());
}
fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend(x.to_be_bytes());
}
fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend(x.to_le_bytes());
}
fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend(x.to_le_bytes());
}
fn le64(v: &mut Vec<u8>, x: u64) {
    v.extend(x.to_le_bytes());
}

/// Noise without the byte `avoid`, for data a format's markers mustn't
/// appear in.
fn noise_without(seed: u64, len: usize, avoid: u8) -> Vec<u8> {
    pattern::bytes(seed, len).into_iter().map(|b| if b == avoid { avoid ^ 1 } else { b }).collect()
}

// ---------------------------------------------------------------- GIF

/// A GIF89a with `frames` frames of `w`×`h` noise, LZW-coded with literal
/// codes only (valid, if not small).
pub fn gif(seed: u64, w: u16, h: u16, frames: usize) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    le16(&mut v, w);
    le16(&mut v, h);
    v.extend([0xF7, 0, 0]); // global colour table of 256
    v.extend(pattern::bytes(seed, 768));
    // NETSCAPE looping extension.
    v.extend(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\0\0\0");
    for f in 0..frames {
        v.extend([0x21, 0xF9, 4, 0, 10, 0, 0, 0]); // graphic control
        v.push(0x2C);
        v.extend([0, 0, 0, 0]);
        le16(&mut v, w);
        le16(&mut v, h);
        v.push(0);
        v.push(8); // LZW minimum code size
        let pixels = pattern::bytes(seed + 1 + f as u64, usize::from(w) * usize::from(h));
        let codes = lzw_literals(&pixels, 8);
        for c in codes.chunks(255) {
            v.push(c.len() as u8);
            v.extend(c);
        }
        v.push(0);
    }
    v.push(0x3B);
    v
}

/// LZW-code `pixels` as literals, mirroring a decoder's table growth.
fn lzw_literals(pixels: &[u8], min: u8) -> Vec<u8> {
    let clear = 1u32 << min;
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u64, 0u32);
    let mut width = u32::from(min) + 1;
    let mut next = clear + 2;
    let mut first = true;
    let mut put = |code: u32, width: u32, out: &mut Vec<u8>| {
        acc |= u64::from(code) << bits;
        bits += width;
        while bits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            bits -= 8;
        }
    };
    put(clear, width, &mut out);
    for &p in pixels {
        put(u32::from(p), width, &mut out);
        if first {
            first = false;
        } else if next < 4096 {
            next += 1;
            if next == 1 << width && width < 12 {
                width += 1;
            }
        }
        if next >= 4000 {
            put(clear, width, &mut out);
            width = u32::from(min) + 1;
            next = clear + 2;
            first = true;
        }
    }
    put(clear + 1, width, &mut out);
    if bits > 0 {
        out.push(acc as u8);
    }
    out
}

// ---------------------------------------------------------------- BMP

/// An uncompressed 24-bit bitmap.
pub fn bmp(seed: u64, w: u32, h: u32) -> Vec<u8> {
    let stride = (w * 3).next_multiple_of(4);
    let size = 54 + stride * h;
    let mut v = b"BM".to_vec();
    le32(&mut v, size);
    le32(&mut v, 0);
    le32(&mut v, 54);
    le32(&mut v, 40);
    le32(&mut v, w);
    le32(&mut v, h);
    le16(&mut v, 1);
    le16(&mut v, 24);
    le32(&mut v, 0);
    le32(&mut v, stride * h);
    le32(&mut v, 2835);
    le32(&mut v, 2835);
    le32(&mut v, 0);
    le32(&mut v, 0);
    v.extend(pattern::bytes(seed, (stride * h) as usize));
    v
}

/// An 8-bit RLE8 bitmap: runs and literal stretches, rows closed by
/// end-of-line, then end-of-bitmap.
pub fn bmp_rle8(seed: u64, w: u32, h: u32) -> Vec<u8> {
    let mut rle = Vec::new();
    let noise = pattern::bytes(seed, (w * h) as usize);
    for row in noise.chunks(w as usize) {
        for part in row.chunks(100) {
            if part[0] & 1 == 0 {
                rle.extend([part.len() as u8, part[0]]);
            } else if part.len() >= 3 {
                rle.extend([0, part.len() as u8]);
                rle.extend(part);
                if part.len() % 2 == 1 {
                    rle.push(0);
                }
            } else {
                rle.extend([part.len() as u8, part[0]]);
            }
        }
        rle.extend([0, 0]);
    }
    rle.extend([0, 1]);
    let data = 54 + 1024;
    let mut v = b"BM".to_vec();
    le32(&mut v, data + rle.len() as u32);
    le32(&mut v, 0);
    le32(&mut v, data);
    le32(&mut v, 40);
    le32(&mut v, w);
    le32(&mut v, h);
    le16(&mut v, 1);
    le16(&mut v, 8);
    le32(&mut v, 1);
    le32(&mut v, rle.len() as u32);
    le32(&mut v, 2835);
    le32(&mut v, 2835);
    le32(&mut v, 256);
    le32(&mut v, 0);
    v.extend(pattern::bytes(seed + 1, 1024));
    v.extend(rle);
    v
}

// ---------------------------------------------------------------- JPEG 2000

/// A JPEG 2000 codestream: SIZ, COD, QCD, then `tiles` tile-parts of
/// `tile_len` bytes of packet data each, then EOC.
pub fn j2k(seed: u64, tiles: u16, tile_len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0x4F, 0xFF, 0x51];
    be16(&mut v, 41); // Lsiz: one component
    be16(&mut v, 0); // Rsiz
    for x in [1024u32, 768, 0, 0, 256, 256, 0, 0] {
        be32(&mut v, x);
    }
    be16(&mut v, 1); // Csiz
    v.extend([7, 1, 1]); // 8-bit, no subsampling
    v.extend([0xFF, 0x52, 0, 12, 0, 0, 0, 1, 0, 5, 4, 4, 0, 0]); // COD
    v.extend([0xFF, 0x5C, 0, 4, 0x40, 0x48]); // QCD
    for t in 0..tiles {
        let data = noise_without(seed + u64::from(t), tile_len, 0xFF);
        v.extend([0xFF, 0x90, 0, 10]);
        be16(&mut v, t);
        be32(&mut v, (12 + 2 + data.len()) as u32);
        v.extend([0, 1]);
        v.extend([0xFF, 0x93]);
        v.extend(data);
    }
    v.extend([0xFF, 0xD9]);
    v
}

fn jbox(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    be32(&mut v, (8 + body.len()) as u32);
    v.extend(ty);
    v.extend(body);
    v
}

/// A JP2 file around [`j2k`]: signature, file type, header and codestream
/// boxes. With `open_last`, the codestream box has size 0 ("to the end").
pub fn jp2(seed: u64, tiles: u16, tile_len: usize, open_last: bool) -> Vec<u8> {
    let mut v = jbox(b"jP  ", &[0x0D, 0x0A, 0x87, 0x0A]);
    v.extend(jbox(b"ftyp", b"jp2 \0\0\0\0jp2 "));
    let mut ihdr = Vec::new();
    be32(&mut ihdr, 768);
    be32(&mut ihdr, 1024);
    ihdr.extend([0, 1, 7, 7, 0, 0]);
    let mut h = jbox(b"ihdr", &ihdr);
    h.extend(jbox(b"colr", &[1, 0, 0, 0, 0, 0, 17]));
    v.extend(jbox(b"jp2h", &h));
    let cs = j2k(seed, tiles, tile_len);
    if open_last {
        v.extend([0, 0, 0, 0]);
        v.extend(b"jp2c");
        v.extend(cs);
    } else {
        v.extend(jbox(b"jp2c", &cs));
    }
    v
}

/// A JPEG XL container: signature, file type, and a codestream box.
pub fn jxl(seed: u64, len: usize) -> Vec<u8> {
    let mut v = jbox(b"JXL ", &[0x0D, 0x0A, 0x87, 0x0A]);
    v.extend(jbox(b"ftyp", b"jxl \0\0\0\0jxl "));
    let mut cs = vec![0xFF, 0x0A];
    cs.extend(pattern::bytes(seed, len));
    v.extend(jbox(b"jxlc", &cs));
    v
}

// ---------------------------------------------------------------- MNG, icons

fn png_chunk(v: &mut Vec<u8>, ty: &[u8; 4], body: &[u8]) {
    be32(v, body.len() as u32);
    let mut c = ty.to_vec();
    c.extend(body);
    v.extend(&c);
    be32(v, crc32fast::hash(&c));
}

/// An MNG: MHDR, an embedded PNG's chunks, MEND.
pub fn mng(seed: u64) -> Vec<u8> {
    let mut v = b"\x8aMNG\r\n\x1a\n".to_vec();
    let mut mhdr = Vec::new();
    for x in [64u32, 48, 1000, 0, 1, 1, 0] {
        be32(&mut mhdr, x);
    }
    png_chunk(&mut v, b"MHDR", &mhdr);
    let png = samples::png(seed, 64, 48);
    v.extend(&png[8..]);
    png_chunk(&mut v, b"MEND", &[]);
    v
}

/// A Windows icon holding `sizes.len()` PNG images.
pub fn ico(seed: u64, sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().enumerate().map(|(i, &s)| samples::png(seed + i as u64, s, s)).collect();
    let mut v = vec![0, 0, 1, 0];
    le16(&mut v, sizes.len() as u16);
    let mut off = 6 + 16 * sizes.len();
    for (s, img) in sizes.iter().zip(&images) {
        v.extend([*s as u8, *s as u8, 0, 0]);
        le16(&mut v, 1);
        le16(&mut v, 32);
        le32(&mut v, img.len() as u32);
        le32(&mut v, off as u32);
        off += img.len();
    }
    for img in images {
        v.extend(img);
    }
    v
}

/// An Apple icon: a TOC-less `icns` with PNG elements.
pub fn icns(seed: u64) -> Vec<u8> {
    let mut body = Vec::new();
    for (i, (ty, s)) in [(b"ic07", 128u32), (b"ic08", 256)].iter().enumerate() {
        let png = samples::png(seed + i as u64, *s, *s);
        body.extend(*ty);
        be32(&mut body, (8 + png.len()) as u32);
        body.extend(png);
    }
    let mut v = b"icns".to_vec();
    be32(&mut v, (8 + body.len()) as u32);
    v.extend(body);
    v
}

// ---------------------------------------------------------------- camera RAW

/// A TIFF-structured RAW with another magic number: `RO` for Olympus ORF,
/// `[0x55, 0]` for Panasonic RW2. Without `counted`, the sensor strip has
/// an offset but no byte count, as some RW2 files store it.
pub fn tiff_magic_raw(seed: u64, exif: &Exif, strip_len: usize, magic: [u8; 2], counted: bool) -> Vec<u8> {
    let mut v = samples::tiff_raw(seed, exif, strip_len, RawFlavor::PlainTiff);
    v[2..4].copy_from_slice(&magic);
    if !counted {
        // Retag StripByteCounts (279) as Panasonic's RawDataOffset (280).
        let at = v.windows(4).position(|w| w == [0x17, 0x01, 0x04, 0x00]).expect("StripByteCounts entry");
        v[at] = 0x18;
    }
    v
}

/// A Sigma X3F: header, a property section and an image section, then the
/// directory and the pointer back to it.
pub fn x3f(seed: u64, image_len: usize) -> Vec<u8> {
    let mut v = b"FOVb".to_vec();
    v.extend([0, 0, 2, 0]); // version 2.0
    v.extend(pattern::bytes(seed, 16)); // unique id
    v.resize(0x40, 0);
    let mut sections = Vec::new();
    let prop_off = v.len();
    v.extend(b"SECp");
    v.extend(pattern::bytes(seed + 1, 252));
    sections.push((prop_off, v.len() - prop_off, *b"PROP"));
    let img_off = v.len();
    v.extend(b"SECi");
    v.extend(pattern::bytes(seed + 2, image_len));
    sections.push((img_off, v.len() - img_off, *b"IMA2"));
    let dir = v.len();
    v.extend(b"SECd");
    le32(&mut v, 0x0002_0000);
    le32(&mut v, sections.len() as u32);
    for (off, len, ty) in sections {
        le32(&mut v, off as u32);
        le32(&mut v, len as u32);
        v.extend(ty);
    }
    le32(&mut v, dir as u32);
    v
}

/// A Minolta MRW: PRD, TTW (a TIFF with make, model and date) and WBG
/// blocks, then `rows`×`cols` 12-bit packed sensor data.
pub fn mrw(seed: u64, rows: u16, cols: u16) -> Vec<u8> {
    let mut blocks = Vec::new();
    blocks.extend(b"\0PRD");
    be32(&mut blocks, 24);
    blocks.extend(b"21810002");
    be16(&mut blocks, rows);
    be16(&mut blocks, cols);
    be16(&mut blocks, rows);
    be16(&mut blocks, cols);
    blocks.extend([12, 12, 0x59, 0, 0, 0, 0, 0]);
    let ttw = samples::tiff_raw(
        seed,
        &Exif { make: "KONICA MINOLTA".into(), model: "DYNAX 7D".into(), date: "2024:06:01 12:30:10".into() },
        16,
        RawFlavor::PlainTiff,
    );
    blocks.extend(b"\0TTW");
    be32(&mut blocks, ttw.len() as u32);
    blocks.extend(ttw);
    blocks.extend(b"\0WBG");
    be32(&mut blocks, 12);
    blocks.extend([0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0]);
    let mut v = b"\0MRM".to_vec();
    be32(&mut v, blocks.len() as u32);
    v.extend(blocks);
    v.extend(pattern::bytes(seed + 1, usize::from(rows) * usize::from(cols) * 3 / 2));
    v
}

// ---------------------------------------------------------------- MPEG streams

/// An MPEG transport stream of `packets` packets, a PAT first. With
/// `m2ts`, each packet gets a 4-byte time stamp (192 bytes), as AVCHD
/// camcorders write `.MTS`; `packets` should then be a multiple of 32.
pub fn mpeg_ts(seed: u64, packets: usize, m2ts: bool) -> Vec<u8> {
    let mut v = Vec::new();
    let noise = pattern::bytes(seed, packets * 192);
    for i in 0..packets {
        if m2ts {
            v.extend((((i as u32) * 1000) & 0x3FFF_FFFF).to_be_bytes());
        }
        let mut p = vec![0u8; 188];
        if i == 0 {
            p[..4].copy_from_slice(&[0x47, 0x40, 0x00, 0x10]);
            p[4..17].copy_from_slice(&[0, 0, 0xB0, 0x0D, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0]);
            p[17..21].copy_from_slice(&[0x2A, 0xB1, 0x04, 0xB2]);
            p[21..].fill(0xFF);
        } else {
            p.copy_from_slice(&noise[i * 192..i * 192 + 188]);
            p[0] = 0x47;
            p[1] = 0x01; // PID 0x100, no error
            p[2] = 0x00;
            p[3] = 0x10 | (i as u8 & 0xF);
        }
        v.extend(p);
    }
    v
}

/// An MPEG-2 program stream of `packs` 2048-byte packs (a system header in
/// the first, then one video PES per pack), ending with the program end
/// code when `end_code` is set.
pub fn mpeg_ps(seed: u64, packs: usize, end_code: bool) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..packs {
        let start = v.len();
        v.extend([0, 0, 1, 0xBA, 0x44, 0, 0x04, 0, 0x04, 0x01, 0x01, 0x89, 0xC3, 0xF8]);
        if i == 0 {
            v.extend([0, 0, 1, 0xBB, 0, 12, 0x80, 0xC4, 0xE1, 0x04, 0xE1, 0xFF, 0xE0, 0xE0, 0xE8, 0xC0, 0xC0, 0x20]);
        }
        let len = 2048 - (v.len() - start) - 6;
        v.extend([0, 0, 1, 0xE0]);
        be16(&mut v, len as u16);
        v.extend([0x81, 0x80, 0x05, 0x21, 0, 1, 0, 1]);
        v.extend(pattern::bytes(seed + i as u64, len - 8));
    }
    if end_code {
        v.extend([0, 0, 1, 0xB9]);
    }
    v
}

// ---------------------------------------------------------------- ASF

fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let mut g = [0u8; 16];
    g[..4].copy_from_slice(&a.to_le_bytes());
    g[4..6].copy_from_slice(&b.to_le_bytes());
    g[6..8].copy_from_slice(&c.to_le_bytes());
    g[8..].copy_from_slice(&d);
    g
}

fn asf_object(id: [u8; 16], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    le64(&mut v, (24 + body.len()) as u64);
    v.extend(body);
    v
}

/// A Windows Media file: header (file properties, one stream, content
/// description), `packets` fixed-size data packets, and a simple index.
pub fn asf(seed: u64, packets: usize, video: bool, author: &str, title: &str) -> Vec<u8> {
    const PACKET: usize = 3200;
    let a = [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C];
    let e = [0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65];
    let s = [0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44, 0x2B];
    let utf16 = |t: &str| -> Vec<u8> { t.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect() };

    let mut stream = Vec::new();
    stream.extend(if video { guid(0xBC19_EFC0, 0x5B4D, 0x11CF, s) } else { guid(0xF869_9E40, 0x5B4D, 0x11CF, s) });
    stream.extend([0u8; 16]); // no error correction
    le64(&mut stream, 0);
    le32(&mut stream, 0);
    le32(&mut stream, 0);
    le16(&mut stream, 1);
    le32(&mut stream, 0);
    let (t, au) = (utf16(title), utf16(author));
    let mut content = Vec::new();
    for n in [t.len(), au.len(), 0, 0, 0] {
        le16(&mut content, n as u16);
    }
    content.extend(&t);
    content.extend(&au);

    let data_size = 50 + packets * PACKET;
    let mut index = vec![0u8; 16];
    le64(&mut index, 10_000_000);
    le32(&mut index, 1);
    le32(&mut index, 1);
    le32(&mut index, 0);
    le16(&mut index, 1);
    let index = asf_object(guid(0x3300_0890, 0xE5B1, 0x11CF, [0x89, 0xF4, 0x00, 0xA0, 0xC9, 0x03, 0x49, 0xCB]), &index);

    let props_len = 24 + 80;
    let objects_len = props_len + 24 + stream.len() + 24 + content.len();
    let header_len = 30 + objects_len;
    let file_size = header_len + data_size + index.len();
    let mut props = pattern::bytes(seed, 16); // file id
    le64(&mut props, file_size as u64);
    // 2024-06-01 12:30:10 UTC as FILETIME.
    le64(&mut props, (crate::media::UNIX_DATE + 11_644_473_600) * 10_000_000);
    le64(&mut props, packets as u64);
    le64(&mut props, 0);
    le64(&mut props, 0);
    le64(&mut props, 0);
    le32(&mut props, 2); // seekable
    le32(&mut props, PACKET as u32);
    le32(&mut props, PACKET as u32);
    le32(&mut props, 1_000_000);

    let mut v = guid(0x75B2_2630, 0x668E, 0x11CF, a).to_vec();
    le64(&mut v, header_len as u64);
    le32(&mut v, 3);
    v.extend([1, 2]);
    v.extend(asf_object(guid(0x8CAB_DCA1, 0xA947, 0x11CF, e), &props));
    v.extend(asf_object(guid(0xB7DC_0791, 0xA9B7, 0x11CF, [0x8E, 0xE6, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]), &stream));
    v.extend(asf_object(guid(0x75B2_2633, 0x668E, 0x11CF, a), &content));
    assert_eq!(v.len(), header_len);
    v.extend(guid(0x75B2_2636, 0x668E, 0x11CF, a));
    le64(&mut v, data_size as u64);
    v.extend(pattern::bytes(seed + 1, 16));
    le64(&mut v, packets as u64);
    v.extend([1, 1]);
    for i in 0..packets {
        let mut p = pattern::bytes(seed + 2 + i as u64, PACKET);
        p[..3].copy_from_slice(&[0x82, 0, 0]);
        v.extend(p);
    }
    v.extend(index);
    assert_eq!(v.len(), file_size);
    v
}

// ---------------------------------------------------------------- FLV

/// A Flash video: an `onMetaData` tag recording the file size, then
/// alternating video and audio tags.
pub fn flv(seed: u64, tags: usize) -> Vec<u8> {
    let mut body: Vec<(u8, Vec<u8>)> = Vec::new();
    for i in 0..tags {
        let ty = if i % 2 == 0 { 9 } else { 8 };
        body.push((ty, pattern::bytes(seed + i as u64, 300 + (i * 37) % 900)));
    }
    let tag = |v: &mut Vec<u8>, ty: u8, d: &[u8], ts: u32| {
        v.push(ty);
        v.extend(&(d.len() as u32).to_be_bytes()[1..]);
        v.extend(&ts.to_be_bytes()[1..]);
        v.push(0);
        v.extend([0, 0, 0]);
        v.extend(d);
        v.extend((11 + d.len() as u32).to_be_bytes());
    };
    let meta_len = 13 + 7 + 8 + 9 + 3;
    let total = 13 + (11 + meta_len + 4) + body.iter().map(|(_, d)| 11 + d.len() + 4).sum::<usize>();
    let mut meta = vec![2, 0, 10];
    meta.extend(b"onMetaData");
    meta.extend([8, 0, 0, 0, 1, 0, 8]);
    meta.extend(b"filesize");
    meta.push(0);
    meta.extend((total as f64).to_be_bytes());
    meta.extend([0, 0, 9]);
    assert_eq!(meta.len(), meta_len);
    let mut v = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
    tag(&mut v, 18, &meta, 0);
    for (i, (ty, d)) in body.iter().enumerate() {
        tag(&mut v, *ty, d, i as u32 * 40);
    }
    assert_eq!(v.len(), total);
    v
}

// ---------------------------------------------------------------- Ogg

fn ogg_crc(d: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in d {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

fn ogg_page(out: &mut Vec<u8>, flags: u8, granule: u64, serial: u32, seq: u32, packet: &[u8]) {
    let mut lacing: Vec<u8> = vec![255; packet.len() / 255];
    lacing.push((packet.len() % 255) as u8);
    let mut p = b"OggS\0".to_vec();
    p.push(flags);
    le64(&mut p, granule);
    le32(&mut p, serial);
    le32(&mut p, seq);
    le32(&mut p, 0);
    p.push(lacing.len() as u8);
    p.extend(&lacing);
    p.extend(packet);
    let crc = ogg_crc(&p);
    p[22..26].copy_from_slice(&crc.to_le_bytes());
    out.extend(p);
}

/// An Ogg Vorbis file: identification and comment headers (artist and
/// title), then `pages` pages of audio, the last marked end of stream.
pub fn ogg_vorbis(seed: u64, pages: usize, artist: &str, title: &str) -> Vec<u8> {
    let serial = 0x1234_5678;
    let mut v = Vec::new();
    let mut id = b"\x01vorbis".to_vec();
    le32(&mut id, 0);
    id.push(2);
    le32(&mut id, 44_100);
    le32(&mut id, 0);
    le32(&mut id, 128_000);
    le32(&mut id, 0);
    id.extend([0xB8, 1]);
    ogg_page(&mut v, 2, 0, serial, 0, &id);
    let mut c = b"\x03vorbis".to_vec();
    let vendor = b"Xiph.Org libVorbis";
    le32(&mut c, vendor.len() as u32);
    c.extend(vendor);
    let comments = [format!("ARTIST={artist}"), format!("TITLE={title}"), "DATE=2024-06-01T12:30:10".to_string()];
    le32(&mut c, comments.len() as u32);
    for s in &comments {
        le32(&mut c, s.len() as u32);
        c.extend(s.as_bytes());
    }
    c.push(1);
    ogg_page(&mut v, 0, 0, serial, 1, &c);
    for i in 0..pages {
        let flags = if i + 1 == pages { 4 } else { 0 };
        let data = pattern::bytes(seed + i as u64, 3000 + (i * 101) % 1000);
        ogg_page(&mut v, flags, (i as u64 + 1) * 4096, serial, i as u32 + 2, &data);
    }
    v
}

// ---------------------------------------------------------------- AIFF

/// An AIFF: COMM (stereo, 16-bit, 44.1 kHz), NAME and AUTH, and SSND.
pub fn aiff(seed: u64, frames: u32, artist: &str, title: &str) -> Vec<u8> {
    let mut chunks = Vec::new();
    let mut chunk = |id: &[u8; 4], d: &[u8]| {
        chunks.extend(id);
        be32(&mut chunks, d.len() as u32);
        chunks.extend(d);
        if d.len() % 2 == 1 {
            chunks.push(0);
        }
    };
    let mut comm = Vec::new();
    be16(&mut comm, 2);
    be32(&mut comm, frames);
    be16(&mut comm, 16);
    comm.extend([0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
    chunk(b"COMM", &comm);
    chunk(b"NAME", title.as_bytes());
    chunk(b"AUTH", artist.as_bytes());
    let mut ssnd = vec![0u8; 8];
    ssnd.extend(pattern::bytes(seed, frames as usize * 4));
    chunk(b"SSND", &ssnd);
    let mut v = b"FORM".to_vec();
    be32(&mut v, 4 + chunks.len() as u32);
    v.extend(b"AIFF");
    v.extend(chunks);
    v
}

// ---------------------------------------------------------------- AAC, AMR

/// Raw AAC in `frames` ADTS frames (LC, 44.1 kHz, stereo).
pub fn adts(seed: u64, frames: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..frames {
        let len = 7 + 200 + (i * 53) % 300;
        let mut f = vec![
            0xFF,
            0xF1,
            0x50,
            0x80 | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len as u8 & 7) << 5) | 0x1F,
            0xFC,
        ];
        f.extend(pattern::bytes(seed + i as u64, len - 7));
        v.extend(f);
    }
    v
}

/// AMR narrowband speech: `frames` 12.2 kbit/s frames (32 bytes).
pub fn amr(seed: u64, frames: usize) -> Vec<u8> {
    let mut v = b"#!AMR\n".to_vec();
    for i in 0..frames {
        v.push(0x3C); // frame type 7, quality good
        v.extend(pattern::bytes(seed + i as u64, 31));
    }
    v
}

// ---------------------------------------------------------------- Monkey's Audio, WavPack

fn apev2_tag(artist: &str, title: &str) -> Vec<u8> {
    let mut items = Vec::new();
    for (k, val) in [("Artist", artist), ("Title", title)] {
        le32(&mut items, val.len() as u32);
        le32(&mut items, 0);
        items.extend(k.as_bytes());
        items.push(0);
        items.extend(val.as_bytes());
    }
    let size = items.len() as u32 + 32;
    let mut v = Vec::new();
    for header in [true, false] {
        let mut h = b"APETAGEX".to_vec();
        le32(&mut h, 2000);
        le32(&mut h, size);
        le32(&mut h, 2);
        le32(&mut h, if header { 0xA000_0000 } else { 0x8000_0000 });
        h.extend([0; 8]);
        if header {
            v.extend(h);
            v.extend(&items);
        } else {
            v.extend(h);
        }
    }
    v
}

/// A Monkey's Audio file (version 3.99) with `frames` frames of data, then
/// an APEv2 tag.
pub fn ape(seed: u64, frames: u32, frame_len: usize, artist: &str, title: &str) -> Vec<u8> {
    let data = frames as usize * frame_len;
    let wav = 44;
    let mut v = b"MAC ".to_vec();
    le16(&mut v, 3990);
    le16(&mut v, 0);
    for x in [52u32, 24, frames * 4, wav, data as u32, 0, 0] {
        le32(&mut v, x);
    }
    v.extend(pattern::bytes(seed, 16)); // MD5
    le16(&mut v, 2000);
    le16(&mut v, 0);
    le32(&mut v, 73_728);
    le32(&mut v, 1000);
    le32(&mut v, frames);
    le16(&mut v, 16);
    le16(&mut v, 2);
    le32(&mut v, 44_100);
    for i in 0..frames {
        le32(&mut v, 52 + 24 + frames * 4 + wav + i * frame_len as u32);
    }
    v.extend(b"RIFF");
    v.extend(pattern::bytes(seed + 1, wav as usize - 4));
    v.extend(pattern::bytes(seed + 2, data));
    v.extend(apev2_tag(artist, title));
    v
}

/// A WavPack file of `blocks` blocks of 22,050 samples, then an APEv2 tag.
pub fn wavpack(seed: u64, blocks: u32, artist: &str, title: &str) -> Vec<u8> {
    let per = 22_050u32;
    let mut v = Vec::new();
    for i in 0..blocks {
        let body = pattern::bytes(seed + u64::from(i), 2000 + (i as usize * 37) % 500 * 2);
        v.extend(b"wvpk");
        le32(&mut v, (24 + body.len()) as u32);
        le16(&mut v, 0x410);
        v.extend([0, 0]);
        le32(&mut v, blocks * per);
        le32(&mut v, i * per);
        le32(&mut v, per);
        le32(&mut v, 0x1800 | 0x5); // initial + final block, stereo 16-bit
        le32(&mut v, 0x1234_5678);
        v.extend(body);
    }
    v.extend(apev2_tag(artist, title));
    v
}

// ---------------------------------------------------------------- MIDI

/// A format 1 MIDI file with `tracks` tracks of notes.
pub fn midi(seed: u64, tracks: u16, notes: usize) -> Vec<u8> {
    let mut v = b"MThd\0\0\0\x06".to_vec();
    be16(&mut v, 1);
    be16(&mut v, tracks);
    be16(&mut v, 480);
    for t in 0..tracks {
        let mut ev = Vec::new();
        let n = pattern::bytes(seed + u64::from(t), notes);
        for k in n {
            ev.extend([0x00, 0x90, k & 0x7F, 0x40, 0x60, 0x80, k & 0x7F, 0x40]);
        }
        ev.extend([0x00, 0xFF, 0x2F, 0x00]);
        v.extend(b"MTrk");
        be32(&mut v, ev.len() as u32);
        v.extend(ev);
    }
    v
}

// ---------------------------------------------------------------- RealMedia

/// A RealMedia file: `.RMF`, PROP, MDPR, CONT, DATA with `packets`
/// packets, and INDX, with PROP pointing at DATA and INDX.
pub fn realmedia(seed: u64, packets: usize, video: bool, author: &str, title: &str) -> Vec<u8> {
    let chunk = |id: &[u8; 4], body: &[u8]| {
        let mut c = id.to_vec();
        be32(&mut c, (10 + body.len()) as u32);
        c.extend([0, 0]);
        c.extend(body);
        c
    };
    let mut rmf = Vec::new();
    be32(&mut rmf, 0);
    be32(&mut rmf, 5);
    let rmf = {
        let mut c = b".RMF".to_vec();
        be32(&mut c, 18);
        c.extend([0, 0]);
        c.extend(rmf);
        c
    };
    let mime = if video { "video/x-pn-realvideo" } else { "audio/x-pn-realaudio" };
    let mut mdpr = vec![0, 0];
    mdpr.extend([0u8; 28]);
    mdpr.push(5);
    mdpr.extend(b"Track");
    mdpr.push(mime.len() as u8);
    mdpr.extend(mime.as_bytes());
    be32(&mut mdpr, 0);
    let mdpr = chunk(b"MDPR", &mdpr);
    let mut cont = Vec::new();
    for s in [title, author, "", ""] {
        be16(&mut cont, s.len() as u16);
        cont.extend(s.as_bytes());
    }
    let cont = chunk(b"CONT", &cont);
    let mut data = Vec::new();
    be32(&mut data, packets as u32);
    be32(&mut data, 0);
    for i in 0..packets {
        let p = pattern::bytes(seed + i as u64, 500);
        be16(&mut data, 0);
        be16(&mut data, (12 + p.len()) as u16);
        be16(&mut data, 0);
        be32(&mut data, i as u32 * 100);
        data.extend([0, 2]);
        data.extend(p);
    }
    let data = chunk(b"DATA", &data);
    let mut indx = Vec::new();
    be32(&mut indx, 1);
    be16(&mut indx, 0);
    be32(&mut indx, 0);
    indx.extend([0, 0]);
    be32(&mut indx, 0);
    be32(&mut indx, 0);
    be32(&mut indx, 0);
    let indx = chunk(b"INDX", &indx);
    let prop_len = 50;
    let data_off = rmf.len() + prop_len + mdpr.len() + cont.len();
    let index_off = data_off + data.len();
    let mut prop = Vec::new();
    for x in [500_000u32, 400_000, 512, 512, packets as u32, 60_000, 0, index_off as u32, data_off as u32] {
        be32(&mut prop, x);
    }
    be16(&mut prop, 1);
    be16(&mut prop, 0);
    let prop = chunk(b"PROP", &prop);
    assert_eq!(prop.len(), prop_len);
    [rmf, prop, mdpr, cont, data, indx].concat()
}

// ---------------------------------------------------------------- CAF, AU, DSD

/// A Core Audio file: desc, a free chunk, and `len` bytes of 16-bit PCM.
pub fn caf(seed: u64, len: usize) -> Vec<u8> {
    let mut v = b"caff\0\x01\0\0desc".to_vec();
    v.extend(32u64.to_be_bytes());
    v.extend(44_100f64.to_be_bytes());
    v.extend(b"lpcm");
    for x in [0xCu32, 4, 1, 2, 16] {
        be32(&mut v, x);
    }
    v.extend(b"free");
    v.extend(16u64.to_be_bytes());
    v.extend([0; 16]);
    v.extend(b"data");
    v.extend((4 + len as u64).to_be_bytes());
    be32(&mut v, 0);
    v.extend(pattern::bytes(seed, len));
    v
}

/// A Sun audio file: 16-bit linear PCM, 44.1 kHz, stereo.
pub fn au(seed: u64, len: usize) -> Vec<u8> {
    let mut v = b".snd".to_vec();
    for x in [32u32, len as u32, 3, 44_100, 2, 0, 0] {
        be32(&mut v, x);
    }
    v.extend(pattern::bytes(seed, len));
    v
}

/// A Sony DSF: DSD, fmt and data chunks, no metadata.
pub fn dsf(seed: u64, len: usize) -> Vec<u8> {
    let data_len = (12 + len) as u64;
    let total = 28 + 52 + data_len;
    let mut v = b"DSD ".to_vec();
    le64(&mut v, 28);
    le64(&mut v, total);
    le64(&mut v, 0);
    v.extend(b"fmt ");
    le64(&mut v, 52);
    for x in [1u32, 0, 2, 2, 2_822_400, 1] {
        le32(&mut v, x);
    }
    le64(&mut v, len as u64 * 4);
    le32(&mut v, 4096);
    le32(&mut v, 0);
    v.extend(b"data");
    le64(&mut v, data_len);
    v.extend(pattern::bytes(seed, len));
    v
}

/// A Philips DSDIFF: FVER, PROP and DSD chunks in an `FRM8`.
pub fn dff(seed: u64, len: usize) -> Vec<u8> {
    let chunk = |id: &[u8; 4], d: &[u8]| {
        let mut c = id.to_vec();
        c.extend((d.len() as u64).to_be_bytes());
        c.extend(d);
        if d.len() % 2 == 1 {
            c.push(0);
        }
        c
    };
    let mut prop = b"SND ".to_vec();
    prop.extend(chunk(b"FS  ", &2_822_400u32.to_be_bytes()));
    prop.extend(chunk(b"CHNL", &[0, 2, b'S', b'L', b'F', b'T', b'S', b'R', b'G', b'T']));
    let body =
        [chunk(b"FVER", &[1, 5, 0, 0]), chunk(b"PROP", &prop), chunk(b"DSD ", &pattern::bytes(seed, len))].concat();
    let mut v = b"FRM8".to_vec();
    v.extend((4 + body.len() as u64).to_be_bytes());
    v.extend(b"DSD ");
    v.extend(body);
    v
}

// ---------------------------------------------------------------- DV

/// Raw DV: `frames` 625/50 frames of 144,000 bytes, each a header DIF
/// block, subcode blocks, and noise for the rest.
pub fn dv(seed: u64, frames: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for f in 0..frames {
        let mut fr = pattern::bytes(seed + f as u64, 144_000);
        // Every DIF block's ID: section type, sequence, block number.
        for (k, blk) in fr.as_chunks_mut::<80>().0.iter_mut().enumerate() {
            let (seq, i) = (k / 150, k % 150);
            let sct: u8 = match i {
                0 => 0,
                1 | 2 => 1,
                3..=5 => 2,
                i if (i - 6) % 16 == 0 => 3,
                _ => 4,
            };
            blk[0] = sct << 5 | 0x1F;
            blk[1] = (seq as u8) << 4 | 0x07;
            blk[2] = (i % 256) as u8;
        }
        fr[..4].copy_from_slice(&[0x1F, 0x07, 0x00, 0xBF]);
        fr[80..83].copy_from_slice(&[0x3F, 0x07, 0x00]);
        v.extend(fr);
    }
    v
}

// ---------------------------------------------------------------- SWF, DPX, Netpbm

/// A Flash movie: frame rectangle, rate and count, `tags` tags with data,
/// End. Compressed (`CWS`) when `compress` is set.
pub fn swf(seed: u64, tags: usize, compress: bool) -> Vec<u8> {
    let mut body = vec![0x78, 0x00, 0x05, 0x5F, 0x00, 0x00, 0x0F, 0xA0, 0x00]; // RECT, 15 bits
    body.extend([0, 24]); // 24 fps
    le16(&mut body, tags as u16);
    for i in 0..tags {
        let d = pattern::bytes(seed + i as u64, 100 + (i * 71) % 900);
        le16(&mut body, (2 << 6) | 0x3F); // DefineShape, long form
        le32(&mut body, d.len() as u32);
        body.extend(d);
        le16(&mut body, 1 << 6); // ShowFrame
    }
    le16(&mut body, 0); // End
    let total = 8 + body.len() as u32;
    let mut v = if compress { b"CWS".to_vec() } else { b"FWS".to_vec() };
    v.push(10);
    le32(&mut v, total);
    if compress {
        v.extend(miniz_oxide::deflate::compress_to_vec_zlib(&body, 6));
    } else {
        v.extend(body);
    }
    v
}

/// A Flash movie like [`swf`], LZMA-compressed (`ZWS`), the compressed
/// length counting the 5 property bytes when `with_props`.
pub fn swf_lzma(seed: u64, tags: usize, with_props: bool) -> Vec<u8> {
    let plain = swf(seed, tags, false);
    let body = &plain[8..];
    let data = crate::compress::lzma_raw(body, 3, 0, 2, 1 << 16, false);
    let mut v = b"ZWS".to_vec();
    v.push(13);
    v.extend_from_slice(&plain[4..8]);
    le32(&mut v, data.len() as u32 + if with_props { 5 } else { 0 });
    v.push(crate::compress::lzma_props(3, 0, 2));
    le32(&mut v, 1 << 16);
    v.extend(data);
    v
}

/// A big-endian DPX of `len` bytes of image data after a 2048-byte header.
pub fn dpx(seed: u64, len: usize) -> Vec<u8> {
    let mut v = b"SDPX".to_vec();
    be32(&mut v, 2048);
    v.extend(b"V2.0\0\0\0\0");
    be32(&mut v, (2048 + len) as u32);
    v.resize(2048, 0);
    v.extend(pattern::bytes(seed, len));
    v
}

/// A binary PPM with a comment in its header.
pub fn ppm(seed: u64, w: usize, h: usize) -> Vec<u8> {
    let mut v = format!("P6\n# made by a scanner\n{w} {h}\n255\n").into_bytes();
    v.extend(pattern::bytes(seed, w * h * 3));
    v
}
