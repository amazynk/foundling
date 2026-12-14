//! Small valid files of the formats the carver learned in its third batch
//! (activity files, fonts, metafiles, colour profiles, medical images,
//! programs, keys and certificates, markup, project files, more archives
//! and compressed files, and a few more).
//!
//! Each is written from the format's specification, independently of the
//! carver, with pseudo-random content and exact structure.

use md5::{Digest, Md5};

use crate::pattern;

fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend(x.to_le_bytes());
}
fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend(x.to_le_bytes());
}
fn le64(v: &mut Vec<u8>, x: u64) {
    v.extend(x.to_le_bytes());
}
fn be16(v: &mut Vec<u8>, x: u16) {
    v.extend(x.to_be_bytes());
}
fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend(x.to_be_bytes());
}

/// 2024-06-01 12:30:10 UTC in Unix time.
const WHEN: u64 = 1_717_245_010;

/// Base64 with line breaks every `width` characters.
pub fn base64_lines(data: &[u8], width: usize) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                s.push('=');
            }
        }
    }
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && i % width == 0 {
            out.push('\n');
        }
        out.push(ch);
    }
    out.push('\n');
    out
}

// ---------------------------------------------------------------- FIT

/// CRC-16 the way the FIT SDK computes it, a nibble at a time.
fn fit_crc(data: &[u8]) -> u16 {
    const T: [u16; 16] = [
        0x0000, 0xCC01, 0xD801, 0x1400, 0xF001, 0x3C00, 0x2800, 0xE401, 0xA001, 0x6C00, 0x7800, 0xB401, 0x5000, 0x9C01,
        0x8801, 0x4400,
    ];
    let mut crc = 0u16;
    for &b in data {
        let tmp = T[usize::from(crc & 0xF)];
        crc = ((crc >> 4) & 0x0FFF) ^ tmp ^ T[usize::from(b & 0xF)];
        let tmp = T[usize::from(crc & 0xF)];
        crc = ((crc >> 4) & 0x0FFF) ^ tmp ^ T[usize::from((b >> 4) & 0xF)];
    }
    crc
}

/// A Garmin activity file with `records` track points.
pub fn fit(seed: u64, records: usize) -> Vec<u8> {
    let created = (WHEN - 631_065_600) as u32;
    let mut d = vec![0x40, 0, 0, 0, 0, 2, 0, 1, 0x00, 4, 4, 0x86];
    d.push(0x00);
    d.push(4); // activity
    le32(&mut d, created);
    d.extend([0x41, 0, 0, 20, 0, 4, 253, 4, 0x86, 3, 1, 2, 0, 4, 0x85, 1, 4, 0x85]);
    let noise = pattern::bytes(seed, records * 9);
    for i in 0..records {
        d.push(0x01);
        le32(&mut d, created + i as u32);
        d.extend(&noise[i * 9..i * 9 + 9]);
    }
    let mut v = vec![14, 0x20];
    le16(&mut v, 2132);
    le32(&mut v, d.len() as u32);
    v.extend(b".FIT");
    let hc = fit_crc(&v);
    le16(&mut v, hc);
    v.extend(&d);
    let c = fit_crc(&v);
    le16(&mut v, c);
    v
}

// ---------------------------------------------------------------- fonts

fn sfnt_sum(b: &[u8]) -> u32 {
    let mut padded = b.to_vec();
    padded.resize(b.len().next_multiple_of(4), 0);
    padded.chunks(4).fold(0u32, |s, w| s.wrapping_add(u32::from_be_bytes([w[0], w[1], w[2], w[3]])))
}

/// The tables of a small font named `name`.
fn font_tables(seed: u64, name: &str, glyphs: usize, otf: bool) -> Vec<([u8; 4], Vec<u8>)> {
    let mut head = Vec::new();
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0);
    be32(&mut head, 0x5F0F_3CF5);
    be16(&mut head, 0);
    be16(&mut head, 1000);
    let mac = WHEN + 2_082_844_800;
    head.extend(mac.to_be_bytes());
    head.extend(mac.to_be_bytes());
    head.resize(54, 0);
    let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut nm = Vec::new();
    be16(&mut nm, 0);
    be16(&mut nm, 2);
    be16(&mut nm, 6 + 24);
    for id in [1u16, 4] {
        for x in [3u16, 1, 0x409, id, utf16.len() as u16, 0] {
            be16(&mut nm, x);
        }
    }
    nm.extend(&utf16);
    let cmap = vec![0, 0, 0, 0];
    let outlines = pattern::bytes(seed, glyphs);
    let mut t = vec![(*b"cmap", cmap), (*b"head", head), (*b"name", nm)];
    t.insert(0, if otf { (*b"CFF ", outlines) } else { (*b"glyf", outlines) });
    t.sort_by_key(|x| x.0);
    t
}

/// A table directory entry: tag, checksum, offset, length.
type DirEntry = ([u8; 4], u32, u32, u32);

/// Lay the tables out as an sfnt file; returns it and its directory.
fn sfnt(version: [u8; 4], tables: &[([u8; 4], Vec<u8>)]) -> (Vec<u8>, Vec<DirEntry>) {
    let n = tables.len() as u16;
    let pow = 1u16 << (15 - n.leading_zeros());
    let mut v = version.to_vec();
    be16(&mut v, n);
    be16(&mut v, pow * 16);
    be16(&mut v, pow.trailing_zeros() as u16);
    be16(&mut v, n * 16 - pow * 16);
    let mut off = 12 + 16 * tables.len();
    let mut dir = Vec::new();
    for (tag, data) in tables {
        dir.push((*tag, sfnt_sum(data), off as u32, data.len() as u32));
        off = (off + data.len()).next_multiple_of(4);
    }
    for (tag, sum, o, l) in &dir {
        v.extend(tag);
        be32(&mut v, *sum);
        be32(&mut v, *o);
        be32(&mut v, *l);
    }
    for (_, data) in tables {
        v.extend(data);
        v.resize(v.len().next_multiple_of(4), 0);
    }
    // The whole font's checksum, in `head`.
    let adj = 0xB1B0_AFBAu32.wrapping_sub(sfnt_sum(&v));
    let head = dir.iter().find(|d| &d.0 == b"head").map(|d| d.2 as usize).expect("head");
    v[head + 8..head + 12].copy_from_slice(&adj.to_be_bytes());
    (v, dir)
}

/// A TrueType (or, with `otf`, OpenType CFF) font.
pub fn ttf(seed: u64, name: &str, glyphs: usize, otf: bool) -> Vec<u8> {
    let version = if otf { *b"OTTO" } else { [0, 1, 0, 0] };
    sfnt(version, &font_tables(seed, name, glyphs, otf)).0
}

/// A WOFF font: the same tables, zlib-compressed where that helps.
pub fn woff(seed: u64, name: &str, glyphs: usize) -> Vec<u8> {
    let tables = font_tables(seed, name, glyphs, false);
    let (sfnt_bytes, dir) = sfnt([0, 1, 0, 0], &tables);
    let n = tables.len();
    let mut body = Vec::new();
    let mut entries = Vec::new();
    let mut off = 44 + 20 * n;
    for (tag, sum, o, l) in &dir {
        let data = &sfnt_bytes[*o as usize..(*o + *l) as usize];
        let z = miniz_oxide::deflate::compress_to_vec_zlib(data, 6);
        let stored = if z.len() < data.len() { z } else { data.to_vec() };
        entries.push((*tag, off as u32, stored.len() as u32, *l, *sum));
        body.extend(&stored);
        off += stored.len();
        let pad = off.next_multiple_of(4) - off;
        body.extend(vec![0u8; pad]);
        off += pad;
    }
    let mut v = b"wOFF".to_vec();
    v.extend([0, 1, 0, 0]);
    be32(&mut v, off as u32);
    be16(&mut v, n as u16);
    be16(&mut v, 0);
    be32(&mut v, sfnt_bytes.len() as u32);
    be16(&mut v, 1);
    be16(&mut v, 0);
    v.extend([0u8; 20]);
    for (tag, o, c, l, s) in entries {
        v.extend(tag);
        be32(&mut v, o);
        be32(&mut v, c);
        be32(&mut v, l);
        be32(&mut v, s);
    }
    v.extend(body);
    v
}

/// WOFF2's known table tags (W3C WOFF2, "Known Table Tags"): the first
/// thirteen, which the builders here use.
fn woff2_known(tag: &[u8; 4]) -> Option<u8> {
    const TAGS: [&[u8; 4]; 13] = [
        b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm", b"glyf", b"loca",
        b"prep",
    ];
    TAGS.iter().position(|t| *t == tag).map(|i| i as u8)
}

/// A WOFF2 `UIntBase128`.
fn base128(v: &mut Vec<u8>, x: u32) {
    let mut x = x;
    let mut bytes = vec![(x & 0x7F) as u8];
    x >>= 7;
    while x > 0 {
        bytes.push(0x80 | (x & 0x7F) as u8);
        x >>= 7;
    }
    bytes.reverse();
    v.extend(bytes);
}

/// A WOFF2 `255UInt16`, in its shortest form.
fn uint255(v: &mut Vec<u8>, x: u16) {
    match x {
        0..253 => v.push(x as u8),
        253..506 => v.extend([255, (x - 253) as u8]),
        506..762 => v.extend([254, (x - 506) as u8]),
        _ => v.extend([253, (x >> 8) as u8, x as u8]),
    }
}

/// What a WOFF2 font holds besides its tables.
#[derive(Debug, Clone, Default)]
pub struct Woff2Extra {
    /// Extended metadata (XML), stored Brotli-compressed after the tables.
    pub metadata: Option<String>,
    /// A private data block, last.
    pub private: Option<Vec<u8>>,
    /// Store `glyf` and `loca` as transformed (version 0): `loca` takes no
    /// room, and `glyf`'s bytes stand for its transformed form (which the
    /// carver measures but doesn't reconstruct).
    pub transformed_glyf: bool,
}

/// One table of a WOFF2 font being built: its tag, its bytes in the
/// decompressed data, and its original length if transformed.
type Woff2Table = ([u8; 4], Vec<u8>, Option<u32>);

/// Lay out a WOFF2 file: header, table directory (in `tables`' order),
/// collection directory, the tables as one Brotli stream, and the extra
/// blocks, each on a 4-byte boundary.
fn woff2_pack(flavor: [u8; 4], tables: &[Woff2Table], collection: Option<Vec<u8>>, extra: &Woff2Extra) -> Vec<u8> {
    let mut dir = Vec::new();
    let mut data = Vec::new();
    let mut sfnt_size = 12 + 16 * tables.len();
    for (tag, bytes, orig) in tables {
        let null = orig.is_none();
        let version: u8 = match (tag, null) {
            (b"glyf" | b"loca", true) => 3,
            (b"hmtx", false) => 1,
            _ => 0,
        };
        match woff2_known(tag) {
            Some(i) => dir.push(i | version << 6),
            None => {
                dir.push(0x3F | version << 6);
                dir.extend(tag);
            }
        }
        let orig_len = orig.unwrap_or(bytes.len() as u32);
        base128(&mut dir, orig_len);
        if !null {
            base128(&mut dir, bytes.len() as u32);
        }
        data.extend(bytes);
        sfnt_size += (orig_len as usize).next_multiple_of(4);
    }
    let stream = crate::compress::brotli(&data, 9);
    let mut v = b"wOF2".to_vec();
    v.extend(flavor);
    v.extend([0u8; 40]);
    v.extend(&dir);
    if let Some(c) = &collection {
        v.extend(c);
    }
    v.extend(&stream);
    let mut meta = (0, 0, 0);
    if let Some(m) = &extra.metadata {
        v.resize(v.len().next_multiple_of(4), 0);
        let z = crate::compress::brotli(m.as_bytes(), 9);
        meta = (v.len() as u32, z.len() as u32, m.len() as u32);
        v.extend(z);
    }
    let mut private = (0, 0);
    if let Some(p) = &extra.private {
        v.resize(v.len().next_multiple_of(4), 0);
        private = (v.len() as u32, p.len() as u32);
        v.extend(p);
    }
    if extra.private.is_none() && extra.metadata.is_none() {
        v.resize(v.len().next_multiple_of(4), 0);
    }
    let mut h = Vec::new();
    be32(&mut h, v.len() as u32);
    be16(&mut h, tables.len() as u16);
    be16(&mut h, 0);
    be32(&mut h, sfnt_size as u32);
    be32(&mut h, stream.len() as u32);
    be16(&mut h, 1);
    be16(&mut h, 0);
    for x in [meta.0, meta.1, meta.2, private.0, private.1] {
        be32(&mut h, x);
    }
    v[8..48].copy_from_slice(&h);
    v
}

/// The tables of a WOFF2 font: those of [`ttf`], and a `DSIG` (a tag
/// WOFF2 doesn't know, written out in the directory).
fn woff2_tables(seed: u64, name: &str, glyphs: usize, extra: &Woff2Extra) -> Vec<Woff2Table> {
    let mut t: Vec<Woff2Table> =
        font_tables(seed, name, glyphs, false).into_iter().map(|(tag, data)| (tag, data, None)).collect();
    t.push((*b"DSIG", vec![0, 0, 0, 1, 0, 0, 0, 0], None));
    if extra.transformed_glyf {
        let at = t.iter().position(|x| &x.0 == b"glyf").expect("glyf");
        let orig = t[at].1.len() as u32 + 100;
        t[at].2 = Some(orig);
        t.insert(at + 1, (*b"loca", Vec::new(), Some(2 * 51)));
    }
    t
}

/// A WOFF2 font: the tables of [`ttf`] (and a `DSIG`), as one Brotli
/// stream (`glyf` untransformed).
pub fn woff2(seed: u64, name: &str, glyphs: usize) -> Vec<u8> {
    woff2_with(seed, name, glyphs, &Woff2Extra::default())
}

/// A WOFF2 font with metadata, private data or transformed glyphs.
pub fn woff2_with(seed: u64, name: &str, glyphs: usize, extra: &Woff2Extra) -> Vec<u8> {
    woff2_pack([0, 1, 0, 0], &woff2_tables(seed, name, glyphs, extra), None, extra)
}

/// A WOFF2 font collection: one font per name, sharing `glyf` and `cmap`,
/// each with its own `head` and `name`.
pub fn woff2_collection(seed: u64, names: &[&str], glyphs: usize) -> Vec<u8> {
    let mut tables: Vec<Woff2Table> = Vec::new();
    let mut fonts = Vec::new();
    for name in names {
        let mut idx = Vec::new();
        for (tag, data) in font_tables(seed, name, glyphs, false) {
            let shared = &tag == b"glyf" || &tag == b"cmap";
            let at = match tables.iter().position(|t| shared && t.0 == tag) {
                Some(at) => at,
                None => {
                    tables.push((tag, data, None));
                    tables.len() - 1
                }
            };
            idx.push(at as u16);
        }
        fonts.push(idx);
    }
    let mut c = Vec::new();
    be32(&mut c, 0x0001_0000);
    uint255(&mut c, fonts.len() as u16);
    for idx in &fonts {
        uint255(&mut c, idx.len() as u16);
        c.extend([0, 1, 0, 0]);
        for &x in idx {
            uint255(&mut c, x);
        }
    }
    woff2_pack(*b"ttcf", &tables, Some(c), &Woff2Extra::default())
}

// ---------------------------------------------------------------- metafiles

/// An EMF picture of `records` drawing records, described as made by
/// `program`, named `picture`.
pub fn emf(seed: u64, records: usize, program: &str, picture: &str) -> Vec<u8> {
    let desc: Vec<u8> = format!("{program}\0{picture}\0\0").encode_utf16().flat_map(u16::to_le_bytes).collect();
    let header_size = (108 + desc.len()).next_multiple_of(4);
    let sizes: Vec<usize> = pattern::bytes(seed, records).iter().map(|&b| 64 + 4 * usize::from(b)).collect();
    let total = header_size + sizes.iter().sum::<usize>() + 20;
    let mut v = Vec::new();
    le32(&mut v, 1);
    le32(&mut v, header_size as u32);
    for x in [0i32, 0, 999, 799, 0, 0, 26_458, 21_166] {
        v.extend(x.to_le_bytes());
    }
    le32(&mut v, 0x464D_4520);
    le32(&mut v, 0x0001_0000);
    le32(&mut v, total as u32);
    le32(&mut v, records as u32 + 2);
    le16(&mut v, 1);
    le16(&mut v, 0);
    le32(&mut v, (desc.len() / 2) as u32);
    le32(&mut v, 108);
    le32(&mut v, 0);
    for x in [1920u32, 1080, 508, 285, 0, 0, 0, 508_000, 285_750] {
        le32(&mut v, x);
    }
    v.extend(&desc);
    v.resize(header_size, 0);
    for (i, s) in sizes.iter().enumerate() {
        le32(&mut v, 86); // EMR_POLYGON16
        le32(&mut v, *s as u32);
        v.extend(pattern::bytes(seed + 1 + i as u64, s - 8));
    }
    le32(&mut v, 14);
    le32(&mut v, 20);
    le32(&mut v, 0);
    le32(&mut v, 16);
    le32(&mut v, 20);
    v
}

/// A placeable WMF picture of `records` records.
pub fn wmf(seed: u64, records: usize) -> Vec<u8> {
    let sizes: Vec<u32> = pattern::bytes(seed, records).iter().map(|&b| 3 + u32::from(b % 120)).collect();
    let words = 9 + sizes.iter().sum::<u32>() + 3;
    let mut v = Vec::new();
    le32(&mut v, 0x9AC6_CDD7);
    for x in [0u16, 0, 0, 1000, 800, 1440, 0, 0] {
        le16(&mut v, x);
    }
    let xor = v.chunks(2).fold(0u16, |a, w| a ^ u16::from_le_bytes([w[0], w[1]]));
    le16(&mut v, xor);
    le16(&mut v, 1);
    le16(&mut v, 9);
    le16(&mut v, 0x0300);
    le32(&mut v, words);
    le16(&mut v, 0);
    le32(&mut v, *sizes.iter().max().unwrap_or(&3));
    le16(&mut v, 0);
    for (i, s) in sizes.iter().enumerate() {
        le32(&mut v, *s);
        le16(&mut v, 0x0325); // META_POLYLINE
        v.extend(pattern::bytes(seed + 1 + i as u64, (*s as usize) * 2 - 6));
    }
    v.extend([3, 0, 0, 0, 0, 0]);
    v
}

// ---------------------------------------------------------------- ICC

/// A colour profile described as `desc`; version 4 ones carry their MD5.
pub fn icc(seed: u64, desc: &str, v4: bool, curve: usize) -> Vec<u8> {
    let desc_tag = if v4 {
        let utf16: Vec<u8> = desc.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let mut t = b"mluc\0\0\0\0".to_vec();
        be32(&mut t, 1);
        be32(&mut t, 12);
        t.extend(b"enUS");
        be32(&mut t, utf16.len() as u32);
        be32(&mut t, 28);
        t.extend(utf16);
        t
    } else {
        let mut t = b"desc\0\0\0\0".to_vec();
        be32(&mut t, desc.len() as u32 + 1);
        t.extend(desc.as_bytes());
        t.push(0);
        t.extend([0u8; 79]);
        t
    };
    let mut wtpt = b"XYZ \0\0\0\0".to_vec();
    wtpt.extend(pattern::bytes(seed, 12));
    let mut trc = b"curv\0\0\0\0".to_vec();
    be32(&mut trc, curve as u32);
    trc.extend(pattern::bytes(seed + 1, curve * 2));
    let tags: [(&[u8; 4], Vec<u8>); 3] = [(b"desc", desc_tag), (b"wtpt", wtpt), (b"rTRC", trc)];
    let mut body = Vec::new();
    let mut table = Vec::new();
    be32(&mut table, 3);
    let mut off = 128 + 4 + 12 * 3;
    for (sig, data) in &tags {
        table.extend(*sig);
        be32(&mut table, off as u32);
        be32(&mut table, data.len() as u32);
        body.extend(data);
        let pad = data.len().next_multiple_of(4) - data.len();
        body.extend(vec![0u8; pad]);
        off += data.len() + pad;
    }
    let mut v = Vec::new();
    be32(&mut v, off as u32);
    v.extend(b"lcms");
    v.extend(if v4 { [4, 0x30, 0, 0] } else { [2, 0x10, 0, 0] });
    v.extend(b"mntrRGB XYZ ");
    for x in [2024u16, 6, 1, 12, 30, 10] {
        be16(&mut v, x);
    }
    v.extend(b"acspAPPL");
    v.resize(128, 0);
    v.extend(table);
    v.extend(body);
    if v4 {
        let id = Md5::digest(&v);
        v[84..100].copy_from_slice(&id);
    }
    v
}

// ---------------------------------------------------------------- DICOM

fn dicom_el(v: &mut Vec<u8>, group: u16, elem: u16, vr: &[u8; 2], value: &[u8]) {
    let mut value = value.to_vec();
    if value.len() % 2 == 1 {
        value.push(if vr == b"UI" || vr == b"OB" { 0 } else { b' ' });
    }
    le16(v, group);
    le16(v, elem);
    v.extend(vr);
    if matches!(vr, b"OB" | b"OW" | b"SQ" | b"UN" | b"UT") {
        le16(v, 0);
        le32(v, value.len() as u32);
    } else {
        le16(v, value.len() as u16);
    }
    v.extend(value);
}

/// A DICOM image (explicit VR little-endian) with `pixels` bytes of pixel
/// data and a sequence of undefined length.
pub fn dicom(seed: u64, description: &str, pixels: usize) -> Vec<u8> {
    let mut meta = Vec::new();
    dicom_el(&mut meta, 2, 1, b"OB", &[0, 1]);
    dicom_el(&mut meta, 2, 2, b"UI", b"1.2.840.10008.5.1.4.1.1.7");
    dicom_el(&mut meta, 2, 3, b"UI", b"1.2.3.4.5.6.7.8.9");
    dicom_el(&mut meta, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1");
    dicom_el(&mut meta, 2, 0x12, b"UI", b"1.2.3.4");
    let mut v = vec![0u8; 128];
    v.extend(b"DICM");
    dicom_el(&mut v, 2, 0, b"UL", &(meta.len() as u32).to_le_bytes());
    v.extend(meta);
    dicom_el(&mut v, 8, 0x20, b"DA", b"20240601");
    dicom_el(&mut v, 8, 0x30, b"TM", b"123010");
    dicom_el(&mut v, 8, 0x60, b"CS", b"OT");
    dicom_el(&mut v, 8, 0x1030, b"LO", description.as_bytes());
    dicom_el(&mut v, 0x10, 0x10, b"PN", b"Doe^Ann");
    dicom_el(&mut v, 0x28, 0x10, b"US", &256u16.to_le_bytes());
    // A sequence of undefined length with one item of undefined length.
    le16(&mut v, 0x40);
    le16(&mut v, 0x275);
    v.extend(b"SQ\0\0");
    le32(&mut v, u32::MAX);
    v.extend([0xFE, 0xFF, 0x00, 0xE0, 0xFF, 0xFF, 0xFF, 0xFF]);
    dicom_el(&mut v, 0x40, 0x7, b"LO", b"Step one");
    v.extend([0xFE, 0xFF, 0x0D, 0xE0, 0, 0, 0, 0]);
    v.extend([0xFE, 0xFF, 0xDD, 0xE0, 0, 0, 0, 0]);
    dicom_el(&mut v, 0x7FE0, 0x10, b"OW", &pattern::bytes(seed, pixels.next_multiple_of(2)));
    v
}

// ---------------------------------------------------------------- programs

/// The PE checksum: 16-bit words summed with end-around carry, skipping
/// the checksum field, plus the file's length.
fn pe_sum(data: &[u8], field: usize) -> u32 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i < data.len() {
        let w =
            if i + 1 < data.len() { u32::from(data[i]) | (u32::from(data[i + 1]) << 8) } else { u32::from(data[i]) };
        if i != field && i != field + 2 {
            sum += w;
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        i += 2;
    }
    let sum = (sum & 0xFFFF) + (sum >> 16);
    (sum & 0xFFFF) + data.len() as u32
}

/// A 64-bit Windows program with `sections` sections; with `checksum`, the
/// header's checksum is set.
pub fn pe(seed: u64, sections: usize, checksum: bool) -> Vec<u8> {
    let mut v = vec![0u8; 0x80];
    v[..2].copy_from_slice(b"MZ");
    v[2..4].copy_from_slice(&0x90u16.to_le_bytes());
    v[4..6].copy_from_slice(&3u16.to_le_bytes());
    v[8..10].copy_from_slice(&4u16.to_le_bytes());
    v[0x18..0x1A].copy_from_slice(&0x40u16.to_le_bytes());
    v[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    v[0x40..0x4D].copy_from_slice(b"This program ");
    v.extend(b"PE\0\0");
    le16(&mut v, 0x8664);
    le16(&mut v, sections as u16);
    le32(&mut v, WHEN as u32);
    le32(&mut v, 0);
    le32(&mut v, 0);
    le16(&mut v, 240);
    le16(&mut v, 0x0022);
    let opt = v.len();
    let mut o = vec![0u8; 240];
    o[..2].copy_from_slice(&0x20Bu16.to_le_bytes());
    o[32..36].copy_from_slice(&0x1000u32.to_le_bytes());
    o[36..40].copy_from_slice(&0x200u32.to_le_bytes());
    o[60..64].copy_from_slice(&0x400u32.to_le_bytes());
    o[68..70].copy_from_slice(&2u16.to_le_bytes());
    o[108..112].copy_from_slice(&16u32.to_le_bytes());
    v.extend(o);
    let lens: Vec<usize> = (0..sections).map(|i| 0x200 * (3 + i * 5)).collect();
    let mut raw = 0x400usize;
    for (i, len) in lens.iter().enumerate() {
        let mut s = [0u8; 40];
        s[..5].copy_from_slice(format!(".sec{i}").as_bytes());
        s[8..12].copy_from_slice(&(*len as u32).to_le_bytes());
        s[12..16].copy_from_slice(&(0x1000 * (i as u32 + 1)).to_le_bytes());
        s[16..20].copy_from_slice(&(*len as u32).to_le_bytes());
        s[20..24].copy_from_slice(&(raw as u32).to_le_bytes());
        v.extend(s);
        raw += len;
    }
    v.resize(0x400, 0);
    for (i, len) in lens.iter().enumerate() {
        v.extend(pattern::bytes(seed + i as u64, *len));
    }
    if checksum {
        let s = pe_sum(&v, opt + 64);
        v[opt + 64..opt + 68].copy_from_slice(&s.to_le_bytes());
    }
    v
}

/// A 64-bit Linux program (position-independent, with an interpreter).
pub fn elf(seed: u64, text: usize) -> Vec<u8> {
    let interp = b"/lib64/ld-linux-x86-64.so.2\0";
    let shstr = b"\0.interp\0.text\0.shstrtab\0";
    let interp_at = 64 + 2 * 56;
    let text_at = (interp_at + interp.len()).next_multiple_of(16);
    let shstr_at = text_at + text;
    let shoff = (shstr_at + shstr.len()).next_multiple_of(8);
    let mut v = b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
    le16(&mut v, 3);
    le16(&mut v, 0x3E);
    le32(&mut v, 1);
    le64(&mut v, text_at as u64);
    le64(&mut v, 64);
    le64(&mut v, shoff as u64);
    le32(&mut v, 0);
    for x in [64u16, 56, 2, 64, 4, 3] {
        le16(&mut v, x);
    }
    // PT_INTERP, PT_LOAD.
    for (ty, off, size) in [(3u32, interp_at, interp.len()), (1, 0, shstr_at)] {
        le32(&mut v, ty);
        le32(&mut v, 4);
        for x in [off as u64, off as u64, off as u64, size as u64, size as u64, 0x1000] {
            le64(&mut v, x);
        }
    }
    v.extend(interp);
    v.resize(text_at, 0);
    v.extend(pattern::bytes(seed, text));
    v.extend(shstr);
    v.resize(shoff, 0);
    v.extend([0u8; 64]);
    for (name, ty, off, size) in
        [(1u32, 1u32, interp_at, interp.len()), (9, 1, text_at, text), (15, 3, shstr_at, shstr.len())]
    {
        le32(&mut v, name);
        le32(&mut v, ty);
        le64(&mut v, 2);
        le64(&mut v, off as u64);
        le64(&mut v, off as u64);
        le64(&mut v, size as u64);
        le32(&mut v, 0);
        le32(&mut v, 0);
        le64(&mut v, 1);
        le64(&mut v, 0);
    }
    v
}

/// A 64-bit macOS program: `__PAGEZERO`, `__TEXT` and `__LINKEDIT`
/// segments and a code signature at the end of the last.
fn macho_one(seed: u64, cpu: u32, text: usize, linkedit: usize) -> Vec<u8> {
    let seg = |name: &str, fileoff: u64, filesize: u64| {
        let mut c = Vec::new();
        le32(&mut c, 0x19);
        le32(&mut c, 72);
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        c.extend(n);
        for x in [0u64, filesize.max(0x1000), fileoff, filesize] {
            le64(&mut c, x);
        }
        le32(&mut c, 7);
        le32(&mut c, 5);
        le32(&mut c, 0);
        le32(&mut c, 0);
        c
    };
    let mut cmds = seg("__PAGEZERO", 0, 0);
    cmds.extend(seg("__TEXT", 0, text as u64));
    cmds.extend(seg("__LINKEDIT", text as u64, linkedit as u64));
    le32(&mut cmds, 0x1D);
    le32(&mut cmds, 16);
    le32(&mut cmds, (text + linkedit - 256) as u32);
    le32(&mut cmds, 256);
    let mut v = Vec::new();
    le32(&mut v, 0xFEED_FACF);
    le32(&mut v, cpu);
    le32(&mut v, 3);
    le32(&mut v, 2);
    le32(&mut v, 4);
    le32(&mut v, cmds.len() as u32);
    le32(&mut v, 0x0020_0085);
    le32(&mut v, 0);
    v.extend(cmds);
    let head = v.len();
    v.extend(pattern::bytes(seed, text + linkedit - head));
    v
}

/// A macOS program; with `universal`, for two architectures.
pub fn macho(seed: u64, universal: bool) -> Vec<u8> {
    if !universal {
        return macho_one(seed, 0x0100_0007, 0x4000, 0x2400);
    }
    let a = macho_one(seed, 0x0100_0007, 0x4000, 0x1200);
    let b = macho_one(seed + 1, 0x0100_000C, 0x4000, 0x1800);
    let mut v = Vec::new();
    be32(&mut v, 0xCAFE_BABE);
    be32(&mut v, 2);
    let a_at = 0x4000;
    let b_at = (a_at + a.len()).next_multiple_of(0x4000);
    for (cpu, sub, at, len) in [(0x0100_0007u32, 3u32, a_at, a.len()), (0x0100_000C, 0, b_at, b.len())] {
        be32(&mut v, cpu);
        be32(&mut v, sub);
        be32(&mut v, at as u32);
        be32(&mut v, len as u32);
        be32(&mut v, 14);
    }
    v.resize(a_at, 0);
    v.extend(a);
    v.resize(b_at, 0);
    v.extend(b);
    v
}

// ---------------------------------------------------------------- keys

/// A DER element.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = content.len();
    if n < 0x80 {
        v.push(n as u8);
    } else if n < 0x100 {
        v.extend([0x81, n as u8]);
    } else if n < 0x10000 {
        v.extend([0x82, (n >> 8) as u8, n as u8]);
    } else {
        v.extend([0x83, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    v.extend(content);
    v
}

fn name_der(cn: &str) -> Vec<u8> {
    let atv = tlv(0x30, &[tlv(6, &[0x55, 4, 3]), tlv(0x0C, cn.as_bytes())].concat());
    let c = tlv(0x30, &[tlv(6, &[0x55, 4, 6]), tlv(0x13, b"NL")].concat());
    tlv(0x30, &[tlv(0x31, &c), tlv(0x31, &atv)].concat())
}

/// A DER X.509 certificate for `cn`.
pub fn certificate(seed: u64, cn: &str) -> Vec<u8> {
    let alg = tlv(0x30, &[tlv(6, &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 1, 11]), vec![5, 0]].concat());
    let key = tlv(
        0x30,
        &[
            tlv(0x30, &[tlv(6, &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 1, 1]), vec![5, 0]].concat()),
            tlv(3, &[vec![0], pattern::bytes(seed, 270)].concat()),
        ]
        .concat(),
    );
    let validity = tlv(0x30, &[tlv(0x17, b"240601123010Z"), tlv(0x17, b"340601123010Z")].concat());
    let tbs = tlv(
        0x30,
        &[
            tlv(0xA0, &tlv(2, &[2])),
            tlv(2, &pattern::bytes(seed + 1, 8).iter().map(|b| b & 0x7F).collect::<Vec<_>>()),
            alg.clone(),
            name_der("Example CA"),
            validity,
            name_der(cn),
            key,
        ]
        .concat(),
    );
    tlv(0x30, &[tbs, alg, tlv(3, &[vec![0], pattern::bytes(seed + 2, 256)].concat())].concat())
}

/// PEM text for `der` under `label`.
pub fn pem(label: &str, der: &[u8]) -> String {
    format!("-----BEGIN {label}-----\n{}-----END {label}-----\n", base64_lines(der, 64))
}

/// A chain of `n` certificates in PEM, the first for `cn`.
pub fn pem_chain(seed: u64, cn: &str, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| pem("CERTIFICATE", &certificate(seed + i as u64 * 7, if i == 0 { cn } else { "Example CA" })))
        .collect::<String>()
        .into_bytes()
}

fn crc24(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xB7_04CE;
    for &b in data {
        crc ^= u32::from(b) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100_0000 != 0 {
                crc ^= 0x186_4CFB;
            }
        }
    }
    crc & 0xFF_FFFF
}

/// An ASCII-armoured OpenPGP public key block (its packets are noise).
pub fn pgp_armor(seed: u64, len: usize) -> Vec<u8> {
    let data = pattern::bytes(seed, len);
    let c = crc24(&data);
    let crc = base64_lines(&[(c >> 16) as u8, (c >> 8) as u8, c as u8], 64);
    format!(
        "-----BEGIN PGP PUBLIC KEY BLOCK-----\nComment: Ann's key\n\n{}={}-----END PGP PUBLIC KEY BLOCK-----\n",
        base64_lines(&data, 64),
        crc
    )
    .into_bytes()
}

/// A PKCS #12 bundle (its contents are noise in the right wrapping).
pub fn pfx(seed: u64, len: usize) -> Vec<u8> {
    let data = tlv(
        0x30,
        &[tlv(6, &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 7, 1]), tlv(0xA0, &tlv(4, &pattern::bytes(seed, len)))]
            .concat(),
    );
    let mac = tlv(
        0x30,
        &[
            tlv(
                0x30,
                &[
                    tlv(0x30, &[tlv(6, &[0x2B, 14, 3, 2, 26]), vec![5, 0]].concat()),
                    tlv(4, &pattern::bytes(seed + 1, 20)),
                ]
                .concat(),
            ),
            tlv(4, &pattern::bytes(seed + 2, 8)),
            tlv(2, &[8, 0]),
        ]
        .concat(),
    );
    tlv(0x30, &[tlv(2, &[3]), data, mac].concat())
}

/// A PuTTY private key file (version 2).
pub fn ppk(seed: u64, comment: &str) -> Vec<u8> {
    let lines = |seed: u64, n: usize| base64_lines(&pattern::bytes(seed, n * 48), 64);
    let public = lines(seed, 6);
    let private = lines(seed + 1, 14);
    let mac: String = pattern::bytes(seed + 2, 20).iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "PuTTY-User-Key-File-2: ssh-rsa\nEncryption: none\nComment: {comment}\nPublic-Lines: {}\n{public}Private-Lines: {}\n{private}Private-MAC: {mac}\n",
        public.lines().count(),
        private.lines().count()
    )
    .into_bytes()
}

// ---------------------------------------------------------------- markup

/// An SVG picture titled `title`.
pub fn svg(seed: u64, title: &str, paths: usize) -> Vec<u8> {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- drawn by hand -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"400\" height=\"300\">\n  <title>{title}</title>\n  <g fill=\"none\" stroke=\"black\">\n"
    );
    for (i, b) in pattern::bytes(seed, paths).iter().enumerate() {
        s.push_str(&format!("    <path d=\"M {i} {b} L {} {}\" stroke-width=\"2\"/>\n", b / 2, i % 300));
    }
    s.push_str("  </g>\n</svg>\n");
    s.into_bytes()
}

/// A GPS track named `name`.
pub fn gpx(seed: u64, name: &str, points: usize) -> Vec<u8> {
    let mut s = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gpx version=\"1.1\" creator=\"Watch\" xmlns=\"http://www.topografix.com/GPX/1/1\">\n<metadata><name>{name}</name><time>2024-06-01T12:30:10Z</time></metadata>\n<trk><name>{name}</name><trkseg>\n"
    );
    for (i, b) in pattern::bytes(seed, points).iter().enumerate() {
        s.push_str(&format!(
            "<trkpt lat=\"52.{:04}\" lon=\"4.{:04}\"><ele>{b}</ele><time>2024-06-01T12:{:02}:{:02}Z</time></trkpt>\n",
            1000 + i,
            2000 + u32::from(*b),
            30 + i / 60 % 30,
            i % 60
        ));
    }
    s.push_str("</trkseg></trk>\n</gpx>\n");
    s.into_bytes()
}

/// A JSON document of `n` photo records.
pub fn json(seed: u64, n: usize) -> Vec<u8> {
    let words = crate::documents::words(seed, n * 12);
    let mut s = String::from("{\n  \"owner\": \"Ann\",\n  \"photos\": [\n");
    for i in 0..n {
        let w = &words[i * 12..i * 12 + 12];
        s.push_str(&format!(
            "    {{\"id\": {i}, \"title\": \"{}\", \"tags\": [\"holiday\", \"beach\"], \"size\": {}.5, \"shared\": {}, \"album\": null}}{}\n",
            w.trim(),
            i * 37,
            i % 2 == 0,
            if i + 1 < n { "," } else { "" }
        ));
    }
    s.push_str("  ]\n}\n");
    s.into_bytes()
}

// ---------------------------------------------------------------- PostScript

/// A PostScript file (with `eps`, an EPS) titled `title`.
pub fn postscript(seed: u64, title: &str, lines: usize, eps: bool) -> Vec<u8> {
    let mut s = format!(
        "%!PS-Adobe-3.0{}\n%%Title: ({title})\n%%Creator: Drawing program\n%%BoundingBox: 0 0 400 300\n%%EndComments\n",
        if eps { " EPSF-3.0" } else { "" }
    );
    for (i, b) in pattern::bytes(seed, lines).iter().enumerate() {
        s.push_str(&format!("newpath {i} {b} moveto {} {} lineto stroke\n", b / 3, i % 300));
    }
    s.push_str("showpage\n%%EOF\n");
    s.into_bytes()
}

/// A DOS EPS: binary header, the PostScript, and a TIFF preview.
pub fn dos_eps(seed: u64, title: &str) -> Vec<u8> {
    let ps = postscript(seed, title, 200, true);
    let mut tiff = b"II*\0".to_vec();
    tiff.extend(pattern::bytes(seed + 1, 3000));
    let mut v = vec![0xC5, 0xD0, 0xD3, 0xC6];
    le32(&mut v, 30);
    le32(&mut v, ps.len() as u32);
    le32(&mut v, 0);
    le32(&mut v, 0);
    le32(&mut v, 30 + ps.len() as u32);
    le32(&mut v, tiff.len() as u32);
    le16(&mut v, 0xFFFF);
    v.extend(ps);
    v.extend(tiff);
    v
}

// ---------------------------------------------------------------- CHM

/// A Windows help file of `len` bytes.
pub fn chm(seed: u64, len: usize) -> Vec<u8> {
    let guid = |last: u8| {
        let mut g = vec![last, 0xFD, 0x01, 0x7C, 0xAA, 0x7B, 0xD0, 0x11];
        g.extend([0x9E, 0x0C, 0x00, 0xA0, 0xC9, 0x22, 0xE6, 0xEC]);
        g
    };
    let dir_len = 0x54 + 4096;
    let mut v = b"ITSF".to_vec();
    le32(&mut v, 3);
    le32(&mut v, 0x60);
    le32(&mut v, 1);
    be32(&mut v, WHEN as u32);
    le32(&mut v, 0x409);
    v.extend(guid(0x10));
    v.extend(guid(0x11));
    le64(&mut v, 0x60);
    le64(&mut v, 0x18);
    le64(&mut v, 0x78);
    le64(&mut v, dir_len);
    le64(&mut v, 0x78 + dir_len);
    le32(&mut v, 0x1FE);
    le32(&mut v, 0);
    le64(&mut v, len as u64);
    le32(&mut v, 0);
    le32(&mut v, 0);
    v.extend(b"ITSP");
    le32(&mut v, 1);
    le32(&mut v, 0x54);
    v.resize(0x78 + 0x54, 0);
    v.extend(b"PMGL");
    v.extend(pattern::bytes(seed, 4092));
    v.extend(pattern::bytes(seed + 1, len - v.len()));
    v
}

// ---------------------------------------------------------------- Apple Mail

/// An Apple Mail message about `subject`.
pub fn emlx(seed: u64, subject: &str, words: usize) -> Vec<u8> {
    let msg = format!(
        "From: Ann <ann@example.com>\nTo: Bob <bob@example.com>\nSubject: {subject}\nDate: Sat, 1 Jun 2024 12:30:10 +0000\nMessage-ID: <1@example.com>\n\n{}\n",
        crate::documents::words(seed, words)
    );
    let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>flags</key>\n\t<integer>8590195713</integer>\n</dict>\n</plist>\n";
    format!("{:<10}\n{msg}{plist}", msg.len()).into_bytes()
}

// ---------------------------------------------------------------- projects

/// A Blender scene (64-bit pointers, little-endian) of `blocks` data
/// blocks.
pub fn blend(seed: u64, blocks: usize) -> Vec<u8> {
    let mut v = b"BLENDER-v300".to_vec();
    let block = |v: &mut Vec<u8>, code: &[u8; 4], data: &[u8], i: u64| {
        v.extend(code);
        le32(v, data.len() as u32);
        le64(v, 0x7F00_0000_0000 + i * 64);
        le32(v, 0);
        le32(v, 1);
        v.extend(data);
    };
    block(&mut v, b"REND", &pattern::bytes(seed, 72), 0);
    block(&mut v, b"GLOB", &pattern::bytes(seed + 1, 1104), 1);
    let sizes = pattern::bytes(seed + 2, blocks);
    for (i, s) in sizes.iter().enumerate() {
        let code = if i % 3 == 0 { *b"OB\0\0" } else { *b"DATA" };
        block(&mut v, &code, &pattern::bytes(seed + 3 + i as u64, 16 + 4 * usize::from(*s)), 2 + i as u64);
    }
    let mut dna = b"SDNANAME".to_vec();
    dna.extend(pattern::bytes(seed + 9, 2000));
    block(&mut v, b"DNA1", &dna, 9999);
    block(&mut v, b"ENDB", &[], 0);
    v
}

/// An FL Studio project with `events` events.
pub fn flp(seed: u64, events: usize) -> Vec<u8> {
    let mut d = vec![199, 9];
    d.extend(b"20.8.4.1\0");
    for (i, b) in pattern::bytes(seed, events).iter().enumerate() {
        match b % 4 {
            0 => d.extend([*b % 64, *b]),
            1 => d.extend([64 + *b % 64, 1, 2]),
            2 => d.extend([128 + *b % 64, 1, 2, 3, 4]),
            _ => {
                let n = 3 + usize::from(*b);
                d.push(192 + b % 63);
                d.push((n & 0x7F) as u8 | 0x80);
                d.push((n >> 7) as u8);
                d.extend(pattern::bytes(seed + i as u64, n));
            }
        }
    }
    let mut v = b"FLhd".to_vec();
    le32(&mut v, 6);
    le16(&mut v, 0);
    le16(&mut v, 16);
    le16(&mut v, 96);
    v.extend(b"FLdt");
    le32(&mut v, d.len() as u32);
    v.extend(d);
    v
}

fn chunk3ds(id: u16, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    le16(&mut v, id);
    le32(&mut v, 6 + body.len() as u32);
    v.extend(body);
    v
}

/// A 3D Studio model with one mesh of `len` bytes.
pub fn three_ds(seed: u64, len: usize) -> Vec<u8> {
    let mut object = b"Teapot\0".to_vec();
    object.extend(chunk3ds(0x4100, &pattern::bytes(seed, len)));
    let editor = [chunk3ds(0x3D3E, &3u32.to_le_bytes()), chunk3ds(0x4000, &object)].concat();
    let keyframer = chunk3ds(0xB00A, &pattern::bytes(seed + 1, 40));
    chunk3ds(
        0x4D4D,
        &[chunk3ds(0x0002, &3u32.to_le_bytes()), chunk3ds(0x3D3D, &editor), chunk3ds(0xB000, &keyframer)].concat(),
    )
}

// ---------------------------------------------------------------- archives

fn ar_member(v: &mut Vec<u8>, name: &str, data: &[u8]) {
    v.extend(format!("{name:<16}{WHEN:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, 100_644, data.len()).as_bytes());
    v.extend(data);
    if data.len() % 2 == 1 {
        v.push(b'\n');
    }
}

/// A Debian package with `len` bytes of (noise) data.
pub fn deb(seed: u64, len: usize) -> Vec<u8> {
    let mut v = b"!<arch>\n".to_vec();
    ar_member(&mut v, "debian-binary", b"2.0\n");
    let mut control = vec![0x1F, 0x8B, 8, 0];
    control.extend(pattern::bytes(seed, 777));
    ar_member(&mut v, "control.tar.gz", &control);
    let mut data = vec![0xFD, b'7', b'z', b'X', b'Z', 0];
    data.extend(pattern::bytes(seed + 1, len));
    ar_member(&mut v, "data.tar.xz", &data);
    v
}

/// An RPM package `name` with `len` bytes of payload, its MD5 recorded.
pub fn rpm(seed: u64, name: &str, len: usize) -> Vec<u8> {
    let header = |entries: &[(u32, u32, u32, u32)], store: &[u8]| {
        let mut h = vec![0x8E, 0xAD, 0xE8, 0x01, 0, 0, 0, 0];
        be32(&mut h, entries.len() as u32);
        be32(&mut h, store.len() as u32);
        for e in entries {
            for x in [e.0, e.1, e.2, e.3] {
                be32(&mut h, x);
            }
        }
        h.extend(store);
        h
    };
    let mut store = name.as_bytes().to_vec();
    store.push(0);
    store.resize(store.len().next_multiple_of(8), 0);
    let main = header(&[(1000, 6, 0, 1)], &store);
    let mut payload = vec![0x1F, 0x8B, 8, 0];
    payload.extend(pattern::bytes(seed, len));
    let body = [main, payload].concat();
    let mut sig_store = (body.len() as u32).to_be_bytes().to_vec();
    sig_store.extend(Md5::digest(&body));
    let sig = header(&[(1000, 4, 0, 1), (1004, 7, 4, 16)], &sig_store);
    let mut v = vec![0xED, 0xAB, 0xEE, 0xDB, 3, 0, 0, 0, 0, 1];
    let mut n = [0u8; 66];
    n[..name.len()].copy_from_slice(name.as_bytes());
    v.extend(n);
    v.extend([0, 1, 0, 5]);
    v.extend([0u8; 16]);
    v.extend(&sig);
    v.resize(96 + sig.len().next_multiple_of(8), 0);
    v.extend(body);
    v
}

fn reshdr(v: &mut Vec<u8>, flags: u8, off: u64, size: u64) {
    v.extend(&size.to_le_bytes()[..7]);
    v.push(flags);
    le64(v, off);
    le64(v, size);
}

/// A Windows image named `name` holding `files` (noise) resources.
pub fn wim(seed: u64, name: &str, files: usize, len: usize) -> Vec<u8> {
    let mut data = Vec::new();
    let mut res = Vec::new();
    for i in 0..files {
        let d = pattern::bytes(seed + i as u64, len + i * 101);
        res.push((208 + data.len() as u64, d.len() as u64));
        data.extend(d);
    }
    let lookup_at = 208 + data.len() as u64;
    let mut lookup = Vec::new();
    for (i, (off, size)) in res.iter().enumerate() {
        reshdr(&mut lookup, if i == 0 { 2 } else { 0 }, *off, *size);
        le16(&mut lookup, 1);
        le32(&mut lookup, 1);
        lookup.extend(pattern::bytes(seed + 100 + i as u64, 20));
    }
    let xml_at = lookup_at + lookup.len() as u64;
    let xml: Vec<u8> = format!("\u{FEFF}<WIM><IMAGE INDEX=\"1\"><NAME>{name}</NAME></IMAGE></WIM>")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut v = b"MSWIM\0\0\0".to_vec();
    le32(&mut v, 208);
    le32(&mut v, 0x10D00);
    le32(&mut v, 0);
    le32(&mut v, 32_768);
    v.extend(pattern::bytes(seed + 200, 16));
    le16(&mut v, 1);
    le16(&mut v, 1);
    le32(&mut v, 1);
    reshdr(&mut v, 0, lookup_at, lookup.len() as u64);
    reshdr(&mut v, 0, xml_at, xml.len() as u64);
    reshdr(&mut v, 0, 0, 0);
    le32(&mut v, 0);
    reshdr(&mut v, 0, 0, 0);
    v.resize(208, 0);
    v.extend(data);
    v.extend(lookup);
    v.extend(xml);
    v
}

/// An ARJ archive of `files` stored files.
pub fn arj(seed: u64, files: usize, len: usize) -> Vec<u8> {
    let header = |v: &mut Vec<u8>, ty: u8, comp: u32, crc: u32, name: &str| {
        let mut b = vec![30, 11, 1, 0, 0, 0, ty, 0];
        le32(&mut b, 0x58C1_6400);
        le32(&mut b, comp);
        le32(&mut b, comp);
        le32(&mut b, crc);
        le16(&mut b, 0);
        le16(&mut b, 0o644);
        le16(&mut b, 0);
        b.extend(name.as_bytes());
        b.extend([0, 0]);
        v.extend([0x60, 0xEA]);
        le16(v, b.len() as u16);
        let c = crc32fast::hash(&b);
        v.extend(b);
        le32(v, c);
        le16(v, 0);
    };
    let mut v = Vec::new();
    header(&mut v, 2, 0, 0, "BACKUP.ARJ");
    for i in 0..files {
        let d = pattern::bytes(seed + i as u64, len + i * 13);
        header(&mut v, 0, d.len() as u32, crc32fast::hash(&d), &format!("FILE{i}.TXT"));
        v.extend(d);
    }
    v.extend([0x60, 0xEA, 0, 0]);
    v
}

/// CRC-16/ARC, bit by bit.
fn crc16_arc(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// An LHA archive (level 0 headers) of `files` stored files.
pub fn lzh(seed: u64, files: usize, len: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..files {
        let d = pattern::bytes(seed + i as u64, len + i * 11);
        let name = format!("photo{i}.jpg");
        let mut h = b"-lh0-".to_vec();
        le32(&mut h, d.len() as u32);
        le32(&mut h, d.len() as u32);
        le32(&mut h, 0x58C1_6400);
        h.push(0x20);
        h.push(0);
        h.push(name.len() as u8);
        h.extend(name.as_bytes());
        le16(&mut h, crc16_arc(&d));
        let sum = h.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        v.push(h.len() as u8);
        v.push(sum);
        v.extend(h);
        v.extend(d);
    }
    v.push(0);
    v
}

/// A classic StuffIt archive: a folder `folder` holding `files` stored files.
pub fn stuffit(seed: u64, folder: &str, files: usize, len: usize) -> Vec<u8> {
    let entry = |method: u8, name: &str, data: &[u8]| {
        let mut h = vec![method, method, name.len() as u8];
        let mut n = [0u8; 63];
        n[..name.len()].copy_from_slice(name.as_bytes());
        h.extend(n);
        h.extend(b"TEXTttxt");
        h.resize(84, 0);
        be32(&mut h, 0);
        be32(&mut h, data.len() as u32);
        be32(&mut h, 0);
        be32(&mut h, data.len() as u32);
        be16(&mut h, 0);
        be16(&mut h, crc16_arc(data));
        h.resize(110, 0);
        let c = crc16_arc(&h);
        be16(&mut h, c);
        h.extend(data);
        h
    };
    let mut body = entry(32, folder, &[]);
    for i in 0..files {
        body.extend(entry(0, &format!("file{i}"), &pattern::bytes(seed + i as u64, len + i * 7)));
    }
    body.extend(entry(33, folder, &[]));
    let mut v = b"SIT!".to_vec();
    be16(&mut v, 1);
    be32(&mut v, 22 + body.len() as u32);
    v.extend(b"rLau");
    v.push(1);
    v.resize(22, 0);
    v.extend(body);
    v
}

/// A Zstandard frame of `blocks` raw blocks.
pub fn zstd(seed: u64, blocks: usize, len: usize) -> Vec<u8> {
    let mut v = vec![0x28, 0xB5, 0x2F, 0xFD, 0x04, 0x58];
    for i in 0..blocks {
        let d = pattern::bytes(seed + i as u64, len + i * 3);
        let last = u32::from(i + 1 == blocks);
        let h = last | ((d.len() as u32) << 3);
        v.extend(&h.to_le_bytes()[..3]);
        v.extend(d);
    }
    v.extend(pattern::bytes(seed + 99, 4));
    v
}

/// An LZ4 frame of `blocks` stored blocks with a content checksum.
pub fn lz4(seed: u64, blocks: usize, len: usize) -> Vec<u8> {
    let mut v = vec![0x04, 0x22, 0x4D, 0x18, 0x64, 0x40, 0xA7];
    for i in 0..blocks {
        let d = pattern::bytes(seed + i as u64, len + i * 5);
        le32(&mut v, d.len() as u32 | 0x8000_0000);
        v.extend(d);
    }
    le32(&mut v, 0);
    v.extend(pattern::bytes(seed + 99, 4));
    v
}

/// A Firefox `mozLz40` file: literals, copies of them, and literals.
pub fn mozlz4(seed: u64, len: usize) -> Vec<u8> {
    let lit = crate::documents::words(seed, len).into_bytes();
    let tail = crate::documents::words(seed + 1, 40).into_bytes();
    let copy = 300usize;
    let mut block = Vec::new();
    let ext = |b: &mut Vec<u8>, mut n: usize| {
        while n >= 255 {
            b.push(255);
            n -= 255;
        }
        b.push(n as u8);
    };
    block.push(0xFF);
    ext(&mut block, lit.len() - 15);
    block.extend(&lit);
    le16(&mut block, lit.len() as u16);
    ext(&mut block, copy - 4 - 15);
    block.push(0xF0);
    ext(&mut block, tail.len() - 15);
    block.extend(&tail);
    let mut v = b"mozLz40\0".to_vec();
    le32(&mut v, (lit.len() + copy + tail.len()) as u32);
    v.extend(block);
    v
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// An lzop file `name` of `blocks` blocks (alternately stored and
/// "compressed"; compressed ones are noise), with Adler-32 sums.
pub fn lzop(seed: u64, name: &str, blocks: usize, len: usize) -> Vec<u8> {
    let mut h = Vec::new();
    be16(&mut h, 0x1030);
    be16(&mut h, 0x2080);
    be16(&mut h, 0x0940);
    h.push(1);
    h.push(5);
    be32(&mut h, 3);
    be32(&mut h, 0o100_644);
    be32(&mut h, WHEN as u32);
    be32(&mut h, 0);
    h.push(name.len() as u8);
    h.extend(name.as_bytes());
    let mut v = vec![0x89, b'L', b'Z', b'O', 0, 0x0D, 0x0A, 0x1A, 0x0A];
    let sum = adler32(&h);
    v.extend(h);
    be32(&mut v, sum);
    for i in 0..blocks {
        let d = pattern::bytes(seed + i as u64, len);
        if i % 2 == 0 {
            be32(&mut v, d.len() as u32);
            be32(&mut v, d.len() as u32);
            be32(&mut v, adler32(&d));
        } else {
            be32(&mut v, d.len() as u32 * 2);
            be32(&mut v, d.len() as u32);
            be32(&mut v, 0x1234_5678);
            be32(&mut v, adler32(&d));
        }
        v.extend(d);
    }
    be32(&mut v, 0);
    v
}

// ---------------------------------------------------------------- the rest

/// A torrent for `name`.
pub fn torrent(seed: u64, name: &str, pieces: usize) -> Vec<u8> {
    let p = pattern::bytes(seed, 20 * pieces);
    let mut v =
        b"d8:announce35:http://tracker.example.com/announce13:creation datei1717245010e4:infod6:lengthi".to_vec();
    v.extend(
        format!("{}e4:name{}:{name}12:piece lengthi16384e6:pieces{}:", pieces * 16_384, name.len(), p.len()).as_bytes(),
    );
    v.extend(p);
    v.extend(b"ee");
    v
}

/// A pcap capture of `packets` packets.
pub fn pcap(seed: u64, packets: usize) -> Vec<u8> {
    let mut v = vec![0xD4, 0xC3, 0xB2, 0xA1, 2, 0, 4, 0];
    v.extend([0u8; 8]);
    le32(&mut v, 65_535);
    le32(&mut v, 1);
    for (i, b) in pattern::bytes(seed, packets).iter().enumerate() {
        let n = 60 + 5 * usize::from(*b);
        le32(&mut v, WHEN as u32 + i as u32 / 10);
        le32(&mut v, (i as u32 * 7919) % 1_000_000);
        le32(&mut v, n as u32);
        le32(&mut v, n as u32);
        v.extend(pattern::bytes(seed + 1 + i as u64, n));
    }
    v
}

/// A pcapng capture of `packets` packets.
pub fn pcapng(seed: u64, packets: usize) -> Vec<u8> {
    let block = |v: &mut Vec<u8>, ty: u32, body: &[u8]| {
        let len = 12 + body.len().next_multiple_of(4) as u32;
        le32(v, ty);
        le32(v, len);
        v.extend(body);
        v.resize(v.len().next_multiple_of(4), 0);
        le32(v, len);
    };
    let mut v = Vec::new();
    block(&mut v, 0x0A0D_0D0A, &[0x4D, 0x3C, 0x2B, 0x1A, 1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    block(&mut v, 1, &[1, 0, 0, 0, 0xFF, 0xFF, 0, 0]);
    for (i, b) in pattern::bytes(seed, packets).iter().enumerate() {
        let n = 60 + 3 * usize::from(*b);
        let mut body = Vec::new();
        le32(&mut body, 0);
        le64(&mut body, WHEN * 1_000_000 + i as u64);
        le32(&mut body, n as u32);
        le32(&mut body, n as u32);
        body.extend(pattern::bytes(seed + 1 + i as u64, n));
        block(&mut v, 6, &body);
    }
    v
}

fn fits_card(s: &mut String, key: &str, value: &str) {
    let card = if value.is_empty() { format!("{key:<8}") } else { format!("{key:<8}= {value:>20}") };
    s.push_str(&format!("{card:<80}"));
}

fn fits_block(s: String) -> Vec<u8> {
    let mut b = s.into_bytes();
    b.resize(b.len().next_multiple_of(2880), b' ');
    b
}

/// A FITS image of `w`×`h` 16-bit pixels of `object`, with one image
/// extension.
pub fn fits(seed: u64, object: &str, w: usize, h: usize) -> Vec<u8> {
    let mut s = String::new();
    fits_card(&mut s, "SIMPLE", "T");
    fits_card(&mut s, "BITPIX", "16");
    fits_card(&mut s, "NAXIS", "2");
    fits_card(&mut s, "NAXIS1", &w.to_string());
    fits_card(&mut s, "NAXIS2", &h.to_string());
    fits_card(&mut s, "EXTEND", "T");
    fits_card(&mut s, "OBJECT", &format!("'{object:<8}'"));
    fits_card(&mut s, "DATE-OBS", "'2024-06-01T12:30:10'");
    fits_card(&mut s, "END", "");
    let mut v = fits_block(s);
    let mut data = pattern::bytes(seed, w * h * 2);
    data.resize(data.len().next_multiple_of(2880), 0);
    v.extend(data);
    let mut x = String::new();
    fits_card(&mut x, "XTENSION", "'IMAGE   '");
    fits_card(&mut x, "BITPIX", "8");
    fits_card(&mut x, "NAXIS", "1");
    fits_card(&mut x, "NAXIS1", "1000");
    fits_card(&mut x, "PCOUNT", "0");
    fits_card(&mut x, "GCOUNT", "1");
    fits_card(&mut x, "END", "");
    v.extend(fits_block(x));
    let mut ext = pattern::bytes(seed + 1, 1000);
    ext.resize(2880, 0);
    v.extend(ext);
    v
}

/// A MATLAB file with a compressed and an uncompressed matrix.
pub fn mat(seed: u64, len: usize) -> Vec<u8> {
    let mut v =
        format!("{:<116}", "MATLAB 5.0 MAT-file, Platform: GLNXA64, Created on: Sat Jun  1 12:30:10 2024").into_bytes();
    v.extend([0u8; 8]);
    v.extend([0, 1, b'I', b'M']);
    let inner =
        [14u32.to_le_bytes().to_vec(), (len as u32).to_le_bytes().to_vec(), crate::documents::compressible(seed, len)]
            .concat();
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&inner, 6);
    le32(&mut v, 15);
    le32(&mut v, z.len() as u32);
    v.extend(z);
    let raw = pattern::bytes(seed + 1, len + 3);
    le32(&mut v, 14);
    le32(&mut v, raw.len() as u32);
    v.extend(&raw);
    v.resize(v.len().next_multiple_of(8), 0);
    v
}

/// A PAR2 file of `packets` packets.
pub fn par2(seed: u64, packets: usize) -> Vec<u8> {
    let set = pattern::bytes(seed, 16);
    let mut v = Vec::new();
    for i in 0..packets {
        let ty: &[u8; 16] = if i == 0 { b"PAR 2.0\0Main\0\0\0\0" } else { b"PAR 2.0\0IFSC\0\0\0\0" };
        let body = pattern::bytes(seed + 1 + i as u64, 4 * (100 + i * 37));
        let mut rest = set.clone();
        rest.extend(ty);
        rest.extend(&body);
        v.extend(b"PAR2\0PKT");
        le64(&mut v, 32 + rest.len() as u64);
        v.extend(Md5::digest(&rest));
        v.extend(rest);
    }
    v
}

/// An iNES game image.
pub fn nes(seed: u64, prg: u8, chr: u8) -> Vec<u8> {
    let mut v = b"NES\x1A".to_vec();
    v.extend([prg, chr, 0x01, 0]);
    v.extend([0u8; 8]);
    v.extend(pattern::bytes(seed, usize::from(prg) * 16_384 + usize::from(chr) * 8192));
    v
}

/// A DXF drawing of `lines` lines.
pub fn dxf(seed: u64, lines: usize) -> Vec<u8> {
    let mut s = String::from(
        "  0\nSECTION\n  2\nHEADER\n  9\n$ACADVER\n  1\nAC1015\n  0\nENDSEC\n  0\nSECTION\n  2\nENTITIES\n",
    );
    for (i, b) in pattern::bytes(seed, lines).iter().enumerate() {
        s.push_str(&format!("  0\nLINE\n  8\n0\n 10\n{i}.0\n 20\n{b}.5\n 11\n{}.0\n 21\n{}.25\n", b / 2, i % 97));
    }
    s.push_str("  0\nENDSEC\n  0\nEOF\n");
    s.into_bytes()
}

/// An ASCII STL model `name` of `facets` triangles.
pub fn stl(seed: u64, name: &str, facets: usize) -> Vec<u8> {
    let mut s = format!("solid {name}\n");
    for b in pattern::bytes(seed, facets) {
        s.push_str(&format!(
            "  facet normal 0 0 1\n    outer loop\n      vertex {b} 0 0\n      vertex 0 {} 0\n      vertex 0 0 {}\n    endloop\n  endfacet\n",
            b / 2,
            b / 3
        ));
    }
    s.push_str(&format!("endsolid {name}\n"));
    s.into_bytes()
}

/// A RIFF file of form `form` with `chunks` noise chunks after `first`.
pub fn riff(seed: u64, form: &[u8; 4], first: (&[u8; 4], Vec<u8>), chunks: usize) -> Vec<u8> {
    let mut body = form.to_vec();
    let mut add = |id: &[u8; 4], d: &[u8]| {
        body.extend(id);
        body.extend((d.len() as u32).to_le_bytes());
        body.extend(d);
        if d.len() % 2 == 1 {
            body.push(0);
        }
    };
    add(first.0, &first.1);
    for (i, b) in pattern::bytes(seed, chunks).iter().enumerate() {
        add(b"data", &pattern::bytes(seed + 1 + i as u64, 100 + 7 * usize::from(*b)));
    }
    let mut v = b"RIFF".to_vec();
    v.extend((body.len() as u32).to_le_bytes());
    v.extend(body);
    v
}

// ---------------------------------------------------------------- GIMP

/// XCF's RLE for one byte stream: runs of equal bytes, and literals.
fn xcf_rle(data: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < data.len() {
        let run = data[i..].iter().take_while(|&&b| b == data[i]).count();
        if run >= 3 {
            let n = run.min(128);
            out.push((n - 1) as u8);
            out.push(data[i]);
            i += n;
            continue;
        }
        let mut j = i;
        while j < data.len() && j - i < 127 && data[j..].iter().take_while(|&&b| b == data[j]).count() < 3 {
            j += 1;
        }
        out.push((256 - (j - i)) as u8);
        out.extend(&data[i..j]);
        i = j;
    }
}

/// A GIMP image of one `w`×`h` RGBA layer; `zlib` or RLE tiles.
pub fn xcf(seed: u64, w: u32, h: u32, zlib: bool) -> Vec<u8> {
    let mut v = b"gimp xcf v003\0".to_vec();
    be32(&mut v, w);
    be32(&mut v, h);
    be32(&mut v, 0);
    be32(&mut v, 17);
    be32(&mut v, 1);
    v.push(if zlib { 2 } else { 1 });
    be32(&mut v, 19);
    be32(&mut v, 8);
    v.extend(72f32.to_be_bytes());
    v.extend(72f32.to_be_bytes());
    v.extend([0u8; 8]);
    let layer_ptr = v.len();
    be32(&mut v, 0);
    be32(&mut v, 0);
    be32(&mut v, 0);
    let layer = v.len();
    v[layer_ptr..layer_ptr + 4].copy_from_slice(&(layer as u32).to_be_bytes());
    be32(&mut v, w);
    be32(&mut v, h);
    be32(&mut v, 1);
    be32(&mut v, 11);
    v.extend(b"Background\0");
    be32(&mut v, 6);
    be32(&mut v, 4);
    be32(&mut v, 255);
    v.extend([0u8; 8]);
    let hier_ptr = v.len();
    be32(&mut v, 0);
    be32(&mut v, 0);
    let hier = v.len();
    v[hier_ptr..hier_ptr + 4].copy_from_slice(&(hier as u32).to_be_bytes());
    be32(&mut v, w);
    be32(&mut v, h);
    be32(&mut v, 4);
    let levels = v.len();
    v.extend([0u8; 16]);
    let level = v.len();
    v[levels..levels + 4].copy_from_slice(&(level as u32).to_be_bytes());
    be32(&mut v, w);
    be32(&mut v, h);
    let (cols, rows) = (w.div_ceil(64), h.div_ceil(64));
    let tiles_at = v.len();
    v.extend(vec![0u8; 4 * (cols * rows) as usize + 4]);
    for t in 0..cols * rows {
        let tw = (w - (t % cols) * 64).min(64) as usize;
        let th = (h - (t / cols) * 64).min(64) as usize;
        let mut px = pattern::bytes(seed + u64::from(t), tw * th * 4);
        // Some flat areas, as real pictures have.
        for (i, chunk) in px.chunks_mut(4).enumerate() {
            if i % 50 < 20 {
                chunk.copy_from_slice(&[200, 180, 160, 255]);
            }
        }
        let at = v.len();
        v[tiles_at + 4 * t as usize..tiles_at + 4 * t as usize + 4].copy_from_slice(&(at as u32).to_be_bytes());
        if zlib {
            v.extend(miniz_oxide::deflate::compress_to_vec_zlib(&px, 6));
        } else {
            for c in 0..4 {
                let stream: Vec<u8> = px.iter().skip(c).step_by(4).copied().collect();
                xcf_rle(&stream, &mut v);
            }
        }
    }
    // Two empty levels after the real one.
    for k in 1..3 {
        let at = v.len();
        v[levels + 4 * k..levels + 4 * k + 4].copy_from_slice(&(at as u32).to_be_bytes());
        be32(&mut v, (w >> k).max(1));
        be32(&mut v, (h >> k).max(1));
        be32(&mut v, 0);
    }
    v
}
