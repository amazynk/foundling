//! Small valid files of the document, archive, mail and database formats
//! the carver learned in its second batch (tar, gzip, RTF, 7-Zip, RAR,
//! Outlook PST, bzip2, xz, CAB, ISO 9660, and more).
//!
//! Each is written from the format's specification, independently of the
//! carver, with pseudo-random content and exact structure.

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

/// Text-like noise: words of lowercase letters (for formats whose content
/// must be text).
pub fn words(seed: u64, len: usize) -> String {
    let b = pattern::bytes(seed, len);
    let mut s = String::with_capacity(len);
    for (i, &x) in b.iter().enumerate() {
        s.push(if i % 7 == 6 { ' ' } else { char::from(b'a' + x % 26) });
    }
    s
}

// ---------------------------------------------------------------- tar

/// One ustar header block.
fn tar_header(name: &str, size: usize, ty: u8, mtime: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let oct = |h: &mut [u8; 512], at: usize, width: usize, v: u64| {
        let s = format!("{v:0w$o}\0", w = width - 1);
        h[at..at + width].copy_from_slice(s.as_bytes());
    };
    oct(&mut h, 100, 8, if ty == b'5' { 0o755 } else { 0o644 });
    oct(&mut h, 108, 8, 1000);
    oct(&mut h, 116, 8, 1000);
    oct(&mut h, 124, 12, size as u64);
    oct(&mut h, 136, 12, mtime);
    h[156] = ty;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[265..269].copy_from_slice(b"user");
    h[297..302].copy_from_slice(b"users");
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    h
}

/// A tar archive (as GNU tar writes it, padded to 10 KiB records) of a
/// folder `folder` holding `files` noise files of `len` bytes each.
pub fn tar(seed: u64, folder: &str, files: usize, len: usize) -> Vec<u8> {
    let mtime = 1_717_245_010; // 2024-06-01 12:30:10
    let mut v = tar_header(&format!("{folder}/"), 0, b'5', mtime).to_vec();
    for i in 0..files {
        let data = pattern::bytes(seed + i as u64, len + i * 37);
        v.extend(tar_header(&format!("{folder}/file{i}.bin"), data.len(), b'0', mtime));
        v.extend(&data);
        v.resize(v.len().next_multiple_of(512), 0);
    }
    v.extend([0u8; 1024]);
    v.resize(v.len().next_multiple_of(10_240), 0);
    v
}

// ---------------------------------------------------------------- gzip

/// A gzip file of `data`, recording `name` and a time.
pub fn gzip(data: &[u8], name: Option<&str>) -> Vec<u8> {
    let mut v = vec![0x1F, 0x8B, 8, if name.is_some() { 8 } else { 0 }];
    le32(&mut v, 1_717_245_010);
    v.extend([0, 3]);
    if let Some(n) = name {
        v.extend(n.as_bytes());
        v.push(0);
    }
    v.extend(miniz_oxide::deflate::compress_to_vec(data, 6));
    le32(&mut v, crc32fast::hash(data));
    le32(&mut v, data.len() as u32);
    v
}

/// Compressible noise: runs of a few repeated pseudo-random bytes and
/// words, so compressed data is a few clusters long.
pub fn compressible(seed: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let noise = pattern::bytes(seed, len / 2 + 16);
    let mut i = 0;
    while v.len() < len {
        let b = noise[i % noise.len()];
        if b < 128 {
            v.push(b);
        } else {
            let w = words(seed + i as u64, 24);
            v.extend(w.as_bytes());
        }
        i += 1;
    }
    v.truncate(len);
    v
}

// ---------------------------------------------------------------- RTF

/// An RTF document titled `title`, about `len` bytes of paragraphs, with
/// an escaped brace and a `\bin` picture of raw bytes (braces, control
/// bytes and all) in the middle.
pub fn rtf(seed: u64, title: &str, len: usize) -> Vec<u8> {
    let mut v = format!(
        "{{\\rtf1\\ansi\\deff0{{\\fonttbl{{\\f0 Times New Roman;}}}}\r\n\
         {{\\info{{\\title {title}}}{{\\author Ann}}{{\\creatim\\yr2024\\mo6\\dy1\\hr12\\min30\\sec10}}}}\r\n"
    )
    .into_bytes();
    let mut i = 0u64;
    while v.len() < len / 2 {
        v.extend(format!("{{\\pard\\f0\\fs24 {} \\{{not a group\\}}\\par}}\r\n", words(seed + i, 300)).into_bytes());
        i += 1;
    }
    let pict = pattern::bytes(seed, 3000);
    v.extend(format!("{{\\pict\\wmetafile8\\bin{} ", pict.len()).into_bytes());
    v.extend(&pict);
    v.extend(b"}\r\n");
    while v.len() < len {
        v.extend(format!("{{\\pard {}\\par}}\r\n", words(seed + 100 + i, 300)).into_bytes());
        i += 1;
    }
    v.extend(b"}\r\n");
    v
}

// ---------------------------------------------------------------- 7-Zip

/// 7z's variable-length number.
fn sz_num(v: &mut Vec<u8>, x: u64) {
    if x < 0x80 {
        v.push(x as u8);
        return;
    }
    // Enough bytes after the first; the first byte's leading ones count them.
    let n = (1..=8).find(|&k| k == 8 || x < 1u64 << (8 * k + (7 - k))).unwrap_or(8);
    let mask = (0xFF00u16 >> n) as u8;
    let high = if n == 8 { 0 } else { (x >> (8 * n)) as u8 };
    v.push(mask | high);
    for i in 0..n {
        v.push((x >> (8 * i)) as u8);
    }
}

/// A FILETIME for 2024-06-01 12:30:10 UTC.
const FILETIME_2024: u64 = (1_717_245_010 + 11_644_473_600) * 10_000_000;

/// How a 7z test archive's files are coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SevenZipCoder {
    /// Stored (Copy).
    Copy,
    /// LZMA.
    Lzma,
    /// LZMA2.
    Lzma2,
    /// Claims Zstandard (the method ID 7-Zip forks give it), with
    /// pseudo-random packed data: nothing here decodes it.
    UnknownNoise,
}

/// Data for 7z and xz test files: half text-like (it compresses), half
/// noise.
fn packable(seed: u64, len: usize) -> Vec<u8> {
    let mut v = crate::compress::sample(seed, len / 2);
    v.extend(pattern::bytes(seed + 7, len - len / 2));
    v
}

/// A 7z archive of `files` noise files in folder `folder`, in one solid
/// folder: stored (Copy, CRC-checkable) or, with `compressed`, LZMA.
pub fn sevenzip(seed: u64, folder: &str, files: usize, len: usize, compressed: bool) -> Vec<u8> {
    let coder = if compressed { SevenZipCoder::Lzma } else { SevenZipCoder::Copy };
    sevenzip_coded(seed, folder, files, len, coder, false)
}

/// The coder record for `coder`.
fn sz_coder(h: &mut Vec<u8>, coder: SevenZipCoder) {
    match coder {
        SevenZipCoder::Copy => h.extend([0x01, 0x00]),
        SevenZipCoder::Lzma => h.extend([0x23, 0x03, 0x01, 0x01, 5, 0x5D, 0, 0, 0x10, 0]),
        SevenZipCoder::Lzma2 => h.extend([0x21, 0x21, 1, crate::compress::lzma2_dict_prop(1 << 20)]),
        SevenZipCoder::UnknownNoise => h.extend([0x04, 0x04, 0xF7, 0x11, 0x01]),
    }
}

/// `data` coded as `coder` would.
fn sz_pack(data: &[u8], coder: SevenZipCoder, seed: u64) -> Vec<u8> {
    match coder {
        SevenZipCoder::Copy => data.to_vec(),
        SevenZipCoder::Lzma => crate::compress::lzma_raw(data, 3, 0, 2, 1 << 20, false),
        SevenZipCoder::Lzma2 => crate::compress::lzma2(data, 1 << 20, 16 * 1024),
        SevenZipCoder::UnknownNoise => pattern::bytes(seed, data.len() * 3 / 4),
    }
}

/// A 7z archive of `files` files in folder `folder`, in one solid folder
/// coded with `coder`; with `encoded_header`, its header is LZMA-coded
/// too (as 7-Zip does by default).
pub fn sevenzip_coded(
    seed: u64,
    folder: &str,
    files: usize,
    len: usize,
    coder: SevenZipCoder,
    encoded_header: bool,
) -> Vec<u8> {
    let data: Vec<Vec<u8>> = (0..files).map(|i| packable(seed + i as u64, len + i * 101)).collect();
    let all: Vec<u8> = data.iter().flatten().copied().collect();
    let packed = sz_pack(&all, coder, seed + 99);
    let mut h = vec![0x01, 0x04, 0x06];
    sz_num(&mut h, 0);
    sz_num(&mut h, 1);
    h.push(0x09);
    sz_num(&mut h, packed.len() as u64);
    h.push(0x00);
    h.extend([0x07, 0x0B]);
    sz_num(&mut h, 1);
    h.push(0); // not external
    sz_num(&mut h, 1); // one coder
    sz_coder(&mut h, coder);
    h.push(0x0C);
    sz_num(&mut h, all.len() as u64);
    h.push(0x00);
    h.push(0x08);
    h.push(0x0D);
    sz_num(&mut h, files as u64);
    h.push(0x09);
    for d in &data[..files - 1] {
        sz_num(&mut h, d.len() as u64);
    }
    h.extend([0x0A, 1]);
    for d in &data {
        le32(&mut h, crc32fast::hash(d));
    }
    h.push(0x00); // end of substreams
    h.push(0x00); // end of streams info
    h.push(0x05);
    sz_num(&mut h, files as u64);
    let mut names = vec![0u8];
    for i in 0..files {
        for u in format!("{folder}/photo{i}.jpg").encode_utf16().chain([0]) {
            le16(&mut names, u);
        }
    }
    h.push(0x11);
    sz_num(&mut h, names.len() as u64);
    h.extend(&names);
    h.push(0x14);
    sz_num(&mut h, 2 + 8 * files as u64);
    h.extend([1, 0]);
    for _ in 0..files {
        le64(&mut h, FILETIME_2024);
    }
    h.push(0x00); // end of files info
    h.push(0x00); // end of header
    let mut body = packed;
    if encoded_header {
        let ph = sz_pack(&h, SevenZipCoder::Lzma, 0);
        let mut e = vec![0x17, 0x06];
        sz_num(&mut e, body.len() as u64);
        sz_num(&mut e, 1);
        e.push(0x09);
        sz_num(&mut e, ph.len() as u64);
        e.push(0x00);
        e.extend([0x07, 0x0B]);
        sz_num(&mut e, 1);
        e.push(0);
        sz_num(&mut e, 1);
        sz_coder(&mut e, SevenZipCoder::Lzma);
        e.push(0x0C);
        sz_num(&mut e, h.len() as u64);
        e.extend([0x0A, 1]);
        le32(&mut e, crc32fast::hash(&h));
        e.push(0x00); // end of unpack info
        e.push(0x00); // end of streams info
        body.extend(ph);
        h = e;
    }
    let mut v = vec![b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C, 0, 4];
    let mut start = Vec::new();
    le64(&mut start, body.len() as u64);
    le64(&mut start, h.len() as u64);
    le32(&mut start, crc32fast::hash(&h));
    le32(&mut v, crc32fast::hash(&start));
    v.extend(start);
    v.extend(body);
    v.extend(h);
    v
}

// ---------------------------------------------------------------- RAR

fn vint5(v: &mut Vec<u8>, mut x: u64) {
    loop {
        let b = (x & 0x7F) as u8;
        x >>= 7;
        if x == 0 {
            v.push(b);
            return;
        }
        v.push(b | 0x80);
    }
}

/// A RAR 5 header: CRC, size, then `body` (type, flags, fields).
fn rar5_header(body: &[u8]) -> Vec<u8> {
    let mut sized = Vec::new();
    vint5(&mut sized, body.len() as u64);
    sized.extend(body);
    let mut v = crc32fast::hash(&sized).to_le_bytes().to_vec();
    v.extend(sized);
    v
}

/// A RAR 5 archive of `files` noise files in `folder`: stored (CRCs
/// checkable) or, with `compressed`, marked compressed with pseudo-random
/// data (which doesn't decode: for really compressed archives, see
/// [`crate::rar`]).
pub fn rar5(seed: u64, folder: &str, files: usize, len: usize, compressed: bool) -> Vec<u8> {
    let mut v = b"Rar!\x1a\x07\x01\x00".to_vec();
    v.extend(rar5_header(&[1, 0, 0]));
    for i in 0..files {
        let data = pattern::bytes(seed + i as u64, len + i * 77);
        let packed = if compressed { pattern::bytes(seed + 50 + i as u64, data.len() * 2 / 3) } else { data.clone() };
        let mut b = vec![2, 0x02];
        vint5(&mut b, packed.len() as u64);
        vint5(&mut b, 0x06); // mtime and CRC present
        vint5(&mut b, data.len() as u64);
        vint5(&mut b, 0x20);
        le32(&mut b, 1_717_245_010);
        le32(&mut b, crc32fast::hash(&data));
        vint5(&mut b, if compressed { 3 << 7 } else { 0 });
        vint5(&mut b, 1); // Unix
        let name = format!("{folder}/clip{i}.mov");
        vint5(&mut b, name.len() as u64);
        b.extend(name.as_bytes());
        v.extend(rar5_header(&b));
        v.extend(packed);
    }
    v.extend(rar5_header(&[5, 0, 0]));
    v
}

/// A RAR 4 header with its CRC-16 (the low half of a CRC-32).
fn rar4_header(ty: u8, flags: u16, rest: &[u8]) -> Vec<u8> {
    let mut b = vec![ty];
    le16(&mut b, flags);
    le16(&mut b, (7 + rest.len()) as u16);
    b.extend(rest);
    let mut v = ((crc32fast::hash(&b) & 0xFFFF) as u16).to_le_bytes().to_vec();
    v.extend(b);
    v
}

/// A RAR 4 archive, as [`rar5`].
pub fn rar4(seed: u64, folder: &str, files: usize, len: usize, compressed: bool) -> Vec<u8> {
    let mut v = b"Rar!\x1a\x07\x00".to_vec();
    v.extend(rar4_header(0x73, 0, &[0; 6]));
    // 2024-06-01 12:30:10 as an MS-DOS date and time.
    let dos = (((44u32 << 9) | (6 << 5) | 1) << 16) | (12 << 11) | (30 << 5) | 5;
    for i in 0..files {
        let data = pattern::bytes(seed + i as u64, len + i * 77);
        let packed = if compressed { pattern::bytes(seed + 50 + i as u64, data.len() * 2 / 3) } else { data.clone() };
        let name = format!("{folder}\\clip{i}.mov");
        let mut b = Vec::new();
        le32(&mut b, packed.len() as u32);
        le32(&mut b, data.len() as u32);
        b.push(2); // Windows
        le32(&mut b, crc32fast::hash(&data));
        le32(&mut b, dos);
        b.push(29);
        b.push(if compressed { 0x33 } else { 0x30 });
        le16(&mut b, name.len() as u16);
        le32(&mut b, 0x20);
        b.extend(name.as_bytes());
        v.extend(rar4_header(0x74, 0x8000, &b));
        v.extend(packed);
    }
    v.extend(rar4_header(0x7B, 0x4000, &[]));
    v
}

// ---------------------------------------------------------------- Outlook PST

/// Outlook's CRC: CRC-32's polynomial, starting from 0, not inverted.
fn pst_crc(d: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in d {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    crc
}

fn pst_sig(ib: u64, bid: u64) -> u16 {
    let v = (ib ^ bid) as u32;
    ((v >> 16) ^ v) as u16
}

/// A Unicode PST (Outlook 2003 on) with `blocks` data blocks of noise,
/// listed in a one-page block B-tree, and a one-page node B-tree.
pub fn pst(seed: u64, blocks: usize) -> Vec<u8> {
    let mut v = vec![0u8; 0x4600];
    let mut bbt_entries = Vec::new();
    for i in 0..blocks {
        let cb = 3000 + i * 500;
        let data = pattern::bytes(seed + i as u64, cb);
        let ib = v.len() as u64;
        let bid = 4 * (i as u64 + 1) + 4;
        v.extend(&data);
        let phys = (cb + 16).next_multiple_of(64);
        v.resize(ib as usize + phys - 16, 0);
        le16(&mut v, cb as u16);
        le16(&mut v, pst_sig(ib, bid));
        le32(&mut v, pst_crc(&data));
        le64(&mut v, bid);
        let mut e = Vec::new();
        le64(&mut e, bid);
        le64(&mut e, ib);
        le16(&mut e, cb as u16);
        le16(&mut e, 2);
        le32(&mut e, 0);
        bbt_entries.push(e);
    }
    let page = |v: &mut Vec<u8>, ptype: u8, bid: u64, entries: &[Vec<u8>], size: u8| -> u64 {
        v.resize(v.len().next_multiple_of(512), 0);
        let ib = v.len() as u64;
        let mut p = vec![0u8; 512];
        for (k, e) in entries.iter().enumerate() {
            p[k * e.len()..(k + 1) * e.len()].copy_from_slice(e);
        }
        p[488] = entries.len() as u8;
        p[489] = (488 / usize::from(size)) as u8;
        p[490] = size;
        p[491] = 0;
        p[496] = ptype;
        p[497] = ptype;
        p[498..500].copy_from_slice(&pst_sig(ib, bid).to_le_bytes());
        let crc = pst_crc(&p[..496]);
        p[500..504].copy_from_slice(&crc.to_le_bytes());
        p[504..512].copy_from_slice(&bid.to_le_bytes());
        v.extend(p);
        ib
    };
    let nbt_entries: Vec<Vec<u8>> = (0..3u64)
        .map(|k| {
            let mut e = Vec::new();
            le64(&mut e, 0x21 + 32 * k);
            le64(&mut e, 8 + 4 * k);
            le64(&mut e, 0);
            le32(&mut e, 0x122);
            le32(&mut e, 0);
            e
        })
        .collect();
    let (nbt_bid, bbt_bid) = (0x1001, 0x1005);
    let nbt = page(&mut v, 0x81, nbt_bid, &nbt_entries, 32);
    let bbt = page(&mut v, 0x80, bbt_bid, &bbt_entries, 24);
    let len = v.len() as u64;
    let h = &mut v[..564];
    h[..4].copy_from_slice(b"!BDN");
    h[8..10].copy_from_slice(b"SM");
    h[10..12].copy_from_slice(&23u16.to_le_bytes());
    h[12..14].copy_from_slice(&19u16.to_le_bytes());
    h[14] = 1;
    h[15] = 1;
    h[184..192].copy_from_slice(&len.to_le_bytes());
    h[216..224].copy_from_slice(&nbt_bid.to_le_bytes());
    h[224..232].copy_from_slice(&nbt.to_le_bytes());
    h[232..240].copy_from_slice(&bbt_bid.to_le_bytes());
    h[240..248].copy_from_slice(&bbt.to_le_bytes());
    h[248] = 2;
    h[512] = 0x80;
    h[513] = 1;
    let partial = pst_crc(&h[8..479]);
    h[4..8].copy_from_slice(&partial.to_le_bytes());
    let full = pst_crc(&h[8..524]);
    h[524..528].copy_from_slice(&full.to_le_bytes());
    v
}

// ---------------------------------------------------------------- CAB

fn cab_checksum(b: &[u8], mut seed: u32) -> u32 {
    let mut i = 0;
    while i + 4 <= b.len() {
        seed ^= u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        i += 4;
    }
    let mut tail = 0u32;
    for &x in &b[i..] {
        tail = (tail << 8) | u32::from(x);
    }
    seed ^ tail
}

/// A cabinet of `files` noise files in `folder`, stored, in 32 KiB data
/// blocks, each with its checksum when `sums`.
pub fn cab(seed: u64, folder: &str, files: usize, len: usize, sums: bool) -> Vec<u8> {
    let data: Vec<Vec<u8>> = (0..files).map(|i| pattern::bytes(seed + i as u64, len + i * 333)).collect();
    let all: Vec<u8> = data.iter().flatten().copied().collect();
    let names: Vec<(String, usize)> =
        data.iter().enumerate().map(|(i, d)| (format!("{folder}\\part{i}.dll"), d.len())).collect();
    let blocks: Vec<(Vec<u8>, u16)> = all.chunks(32_768).map(|c| (c.to_vec(), c.len() as u16)).collect();
    cab_blocks(&names, 0, &blocks, sums)
}

/// How a test cabinet's one folder is compressed.
#[derive(Debug, Clone)]
pub enum CabMethod {
    Stored,
    Mszip,
    Lzx(crate::cabpack::Lzx),
}

/// The files and data blocks of a test cabinet's one folder, compressed
/// with `method`: the `typeCompress` and each block's bytes and size.
pub fn cab_folder(data: &[u8], method: &CabMethod) -> (u16, Vec<(Vec<u8>, u16)>) {
    use crate::cabpack;
    let sizes = data.chunks(cabpack::FRAME).map(|c| c.len() as u16);
    match method {
        CabMethod::Stored => (0, data.chunks(cabpack::FRAME).map(|c| (c.to_vec(), c.len() as u16)).collect()),
        CabMethod::Mszip => (1, cabpack::mszip(data).into_iter().zip(sizes).collect()),
        CabMethod::Lzx(o) => (cabpack::lzx_type(o.window_bits), cabpack::lzx(data, o).into_iter().zip(sizes).collect()),
    }
}

/// A cabinet of the files `files` (name, data) in one folder compressed
/// with `method`, each data block with its checksum when `sums`.
pub fn cab_packed(files: &[(&str, &[u8])], method: &CabMethod, sums: bool) -> Vec<u8> {
    let all: Vec<u8> = files.iter().flat_map(|f| f.1.iter().copied()).collect();
    let (kind, blocks) = cab_folder(&all, method);
    let names: Vec<(String, usize)> = files.iter().map(|f| (f.0.to_string(), f.1.len())).collect();
    cab_blocks(&names, kind, &blocks, sums)
}

/// A cabinet of one folder of `kind` (`typeCompress`) holding the files
/// `files` (name, size) one after another, in the data blocks `blocks`
/// (compressed bytes, recorded size), each with its checksum when `sums`.
pub fn cab_blocks(files: &[(String, usize)], kind: u16, blocks: &[(Vec<u8>, u16)], sums: bool) -> Vec<u8> {
    let files_at = 36 + 8;
    let table_len: usize = files.iter().map(|n| 16 + n.0.len() + 1).sum();
    let data_at = files_at + table_len;
    let total = data_at + blocks.iter().map(|c| 8 + c.0.len()).sum::<usize>();
    let mut v = b"MSCF".to_vec();
    le32(&mut v, 0);
    le32(&mut v, total as u32);
    le32(&mut v, 0);
    le32(&mut v, files_at as u32);
    le32(&mut v, 0);
    v.extend([3, 1]);
    le16(&mut v, 1);
    le16(&mut v, files.len() as u16);
    le16(&mut v, 0);
    le16(&mut v, 0x1234);
    le16(&mut v, 0);
    le32(&mut v, data_at as u32);
    le16(&mut v, blocks.len() as u16);
    le16(&mut v, kind);
    let mut off = 0u32;
    for (n, size) in files {
        le32(&mut v, *size as u32);
        le32(&mut v, off);
        le16(&mut v, 0);
        le16(&mut v, (44 << 9) | (6 << 5) | 1);
        le16(&mut v, (12 << 11) | (30 << 5) | 5);
        le16(&mut v, 0x20);
        v.extend(n.as_bytes());
        v.push(0);
        off += *size as u32;
    }
    for (c, size) in blocks {
        let mut sizes = Vec::new();
        le16(&mut sizes, c.len() as u16);
        le16(&mut sizes, *size);
        le32(&mut v, if sums { cab_checksum(&sizes, cab_checksum(c, 0)) } else { 0 });
        v.extend(sizes);
        v.extend(c);
    }
    assert_eq!(v.len(), total);
    v
}

/// Data that compresses in every way LZX can: text, copies from near and
/// far (up to the whole length back), runs, x86 calls (`E8` and a
/// displacement) and stretches of noise.
pub fn cab_sample(seed: u64, len: usize) -> Vec<u8> {
    let noise = pattern::bytes(seed, len);
    let mut v: Vec<u8> = Vec::with_capacity(len + 300);
    let mut k = 0usize;
    while v.len() < len {
        let r = noise[k % noise.len()] as usize;
        k += 1;
        match r % 6 {
            0 => v.extend(words(seed + k as u64, 40 + r).bytes()),
            1 if v.len() > 300 => {
                // A copy from far back.
                let back = 1 + (r * 7919 + k * 104_729) % (v.len() - 260);
                let at = v.len() - back - 1;
                let n = (3 + r).min(back);
                v.extend_from_within(at..at + n);
            }
            2 => v.extend(std::iter::repeat_n(b'x' + (r % 3) as u8, 2 + r % 40)),
            3 => {
                v.push(0xE8);
                v.extend(((r as i32 - 128) * 997).to_le_bytes());
            }
            4 => v.extend_from_slice(&noise[k % noise.len()..(k % noise.len() + r % 64).min(noise.len())]),
            _ => v.extend(b"call function_".iter().chain(&[b'0' + (r % 10) as u8])),
        }
    }
    v.truncate(len);
    v
}

// ---------------------------------------------------------------- ISO 9660

fn both32(v: &mut [u8], at: usize, x: u32) {
    v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    v[at + 4..at + 8].copy_from_slice(&x.to_be_bytes());
}

fn both16(v: &mut [u8], at: usize, x: u16) {
    v[at..at + 2].copy_from_slice(&x.to_le_bytes());
    v[at + 2..at + 4].copy_from_slice(&x.to_be_bytes());
}

/// An ISO 9660 directory record.
fn iso_record(extent: u32, size: u32, dir: bool, name: &[u8]) -> Vec<u8> {
    let len = (33 + name.len()).next_multiple_of(2);
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    both32(&mut r, 2, extent);
    both32(&mut r, 10, size);
    r[18..25].copy_from_slice(&[124, 6, 1, 12, 30, 10, 0]);
    r[25] = if dir { 2 } else { 0 };
    both16(&mut r, 28, 1);
    r[32] = name.len() as u8;
    r[33..33 + name.len()].copy_from_slice(name);
    r
}

/// A CD image labelled `label` holding `files` noise files of `len`
/// bytes: blank system area, primary volume descriptor, terminator, path
/// tables, the root directory, then the files.
pub fn iso(seed: u64, label: &str, files: usize, len: usize) -> Vec<u8> {
    const B: usize = 2048;
    let first_file = 21u32;
    let data: Vec<Vec<u8>> = (0..files).map(|i| pattern::bytes(seed + i as u64, len + i * 999)).collect();
    let mut extents = Vec::new();
    let mut next = first_file;
    for d in &data {
        extents.push(next);
        next += d.len().div_ceil(B) as u32;
    }
    let blocks = next;
    let mut v = vec![0u8; blocks as usize * B];
    // Primary volume descriptor.
    let p = &mut v[16 * B..17 * B];
    p[..7].copy_from_slice(&[1, b'C', b'D', b'0', b'0', b'1', 1]);
    p[8..40].fill(b' ');
    p[8..13].copy_from_slice(b"LINUX");
    p[40..72].fill(b' ');
    p[40..40 + label.len()].copy_from_slice(label.as_bytes());
    both32(p, 80, blocks);
    both16(p, 120, 1);
    both16(p, 124, 1);
    both16(p, 128, B as u16);
    both32(p, 132, 10);
    p[140..144].copy_from_slice(&18u32.to_le_bytes());
    p[148..152].copy_from_slice(&19u32.to_be_bytes());
    let root = iso_record(20, B as u32, true, &[0]);
    p[156..190].copy_from_slice(&root);
    p[190..813].fill(b' ');
    p[813..830].copy_from_slice(b"2024060112301000\0");
    p[830..881].copy_from_slice(&[b'0'; 51]);
    p[881] = 1;
    // Terminator.
    v[17 * B..17 * B + 7].copy_from_slice(&[255, b'C', b'D', b'0', b'0', b'1', 1]);
    // Path tables: just the root.
    v[18 * B..18 * B + 10].copy_from_slice(&[1, 0, 20, 0, 0, 0, 1, 0, 0, 0]);
    v[19 * B..19 * B + 10].copy_from_slice(&[1, 0, 0, 0, 0, 20, 0, 1, 0, 0]);
    // Root directory.
    let mut dir = iso_record(20, B as u32, true, &[0]);
    dir.extend(iso_record(20, B as u32, true, &[1]));
    for (i, (d, &e)) in data.iter().zip(&extents).enumerate() {
        dir.extend(iso_record(e, d.len() as u32, false, format!("FILE{i}.BIN;1").as_bytes()));
    }
    v[20 * B..20 * B + dir.len()].copy_from_slice(&dir);
    for (d, &e) in data.iter().zip(&extents) {
        v[e as usize * B..e as usize * B + d.len()].copy_from_slice(d);
    }
    v
}

// ---------------------------------------------------------------- DjVu

fn iff_chunk(v: &mut Vec<u8>, id: &[u8; 4], data: &[u8]) {
    v.extend(id);
    v.extend((data.len() as u32).to_be_bytes());
    v.extend(data);
    if data.len() % 2 == 1 {
        v.push(0);
    }
}

/// One DjVu page form (without the `AT&T` prefix).
fn djvu_page(seed: u64, len: usize) -> Vec<u8> {
    let mut body = b"DJVU".to_vec();
    iff_chunk(&mut body, b"INFO", &[0x09, 0xC4, 0x0C, 0x80, 24, 0, 0x2C, 0x01, 0x16, 0]);
    iff_chunk(&mut body, b"Sjbz", &pattern::bytes(seed, len));
    iff_chunk(&mut body, b"BG44", &pattern::bytes(seed + 1, len / 2 + 1));
    let mut v = b"FORM".to_vec();
    v.extend((body.len() as u32).to_be_bytes());
    v.extend(body);
    v
}

/// A DjVu document: one page, or with `pages` > 1 a bundled multi-page
/// document whose directory points at each page.
pub fn djvu(seed: u64, pages: usize, len: usize) -> Vec<u8> {
    let mut v = b"AT&T".to_vec();
    if pages == 1 {
        v.extend(djvu_page(seed, len));
        return v;
    }
    let forms: Vec<Vec<u8>> = (0..pages).map(|i| djvu_page(seed + 2 * i as u64, len + i)).collect();
    let dirm_len = 3 + 4 * pages + 20;
    let mut off = 4 + 12 + 8 + dirm_len + dirm_len % 2;
    let mut dirm = vec![0x81];
    dirm.extend((pages as u16).to_be_bytes());
    for f in &forms {
        dirm.extend((off as u32).to_be_bytes());
        off += f.len() + f.len() % 2;
    }
    dirm.extend(pattern::bytes(seed + 77, 20));
    let mut body = b"DJVM".to_vec();
    iff_chunk(&mut body, b"DIRM", &dirm);
    for f in &forms {
        body.extend(f);
        if f.len() % 2 == 1 {
            body.push(0);
        }
    }
    v.extend(b"FORM");
    v.extend((body.len() as u32).to_be_bytes());
    v.extend(body);
    v
}

// ---------------------------------------------------------------- KeePass

/// A KeePass 2 database: KDBX 4 (blocks ending with an empty one) or
/// KDBX 3.1 (no recorded end). The payload is noise, as encryption makes it.
pub fn kdbx(seed: u64, v4: bool, len: usize) -> Vec<u8> {
    let mut v = vec![0x03, 0xD9, 0xA2, 0x9A, 0x67, 0xFB, 0x4B, 0xB5];
    le16(&mut v, if v4 { 0 } else { 1 });
    le16(&mut v, if v4 { 4 } else { 3 });
    let fields: [(u8, Vec<u8>); 4] = [
        (2, pattern::bytes(seed, 16)),
        (3, vec![1, 0, 0, 0]),
        (4, pattern::bytes(seed + 1, 32)),
        (7, pattern::bytes(seed + 2, 16)),
    ];
    for (id, d) in fields.iter().chain([&(0u8, b"\r\n\r\n".to_vec())]) {
        v.push(*id);
        if v4 {
            le32(&mut v, d.len() as u32);
        } else {
            le16(&mut v, d.len() as u16);
        }
        v.extend(d);
    }
    if !v4 {
        v.extend(pattern::bytes(seed + 3, len.next_multiple_of(16)));
        return v;
    }
    v.extend(pattern::bytes(seed + 4, 64)); // header hash and HMAC
    for (k, size) in [len / 2, len - len / 2].into_iter().enumerate() {
        v.extend(pattern::bytes(seed + 10 + k as u64, 32));
        le32(&mut v, size as u32);
        v.extend(pattern::bytes(seed + 20 + k as u64, size));
    }
    v.extend(pattern::bytes(seed + 30, 32));
    le32(&mut v, 0);
    v
}

// ---------------------------------------------------------------- OneNote

/// A OneNote 2010 section: header, a root file node list fragment, noise.
pub fn onenote(seed: u64, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; 1024];
    v[..16].copy_from_slice(&[
        0xE4, 0x52, 0x5C, 0x7B, 0x8C, 0xD8, 0xA7, 0x4D, 0xAE, 0xB1, 0x53, 0x78, 0xD0, 0x29, 0x96, 0xD3,
    ]);
    v[16..32].copy_from_slice(&pattern::bytes(seed, 16));
    v[48..64].copy_from_slice(&[
        0x3F, 0xDD, 0x9A, 0x10, 0x1B, 0x91, 0xF5, 0x49, 0xA5, 0xD0, 0x17, 0x91, 0xED, 0xC8, 0xAE, 0xD8,
    ]);
    for at in [64, 68, 72, 76] {
        v[at..at + 4].copy_from_slice(&0x2Au32.to_le_bytes());
    }
    let root = 1024u64;
    let list_len = 512u32;
    v[172..180].copy_from_slice(&root.to_le_bytes());
    v[180..184].copy_from_slice(&list_len.to_le_bytes());
    let mut list = 0xA456_7AB1_F5F7_F4C4u64.to_le_bytes().to_vec();
    le32(&mut list, 0x10);
    le32(&mut list, 0);
    list.extend(pattern::bytes(seed + 1, list_len as usize - 16 - 8));
    list.extend(0x8BC2_15C3_8233_BA4Bu64.to_le_bytes());
    v.extend(list);
    v.extend(pattern::bytes(seed + 2, len));
    let total = v.len() as u64;
    v[196..204].copy_from_slice(&total.to_le_bytes());
    v
}

// ---------------------------------------------------------------- WordPerfect

/// A WordPerfect 6 document (length in its prefix), or a version 5 one
/// (no recorded length).
pub fn wordperfect(seed: u64, v6: bool, len: usize) -> Vec<u8> {
    let prefix = if v6 { 512 } else { 16 };
    let mut v = b"\xFFWPC".to_vec();
    le32(&mut v, prefix as u32);
    v.extend([1, 10, if v6 { 2 } else { 0 }, 1]);
    le16(&mut v, 0);
    le16(&mut v, if v6 { 0x200 } else { 0 });
    if v6 {
        le32(&mut v, 0);
        le32(&mut v, (prefix + len) as u32);
    }
    v.resize(prefix, 0);
    v.extend(words(seed, len).into_bytes());
    v
}

// ---------------------------------------------------------------- Access

/// An Access 2000–2003 (Jet 4) database of `pages` 4 KiB pages: header
/// page, then data, table-definition, index and usage-map pages.
pub fn mdb(seed: u64, pages: usize) -> Vec<u8> {
    let mut v = vec![0u8; 4096];
    v[..4].copy_from_slice(&[0, 1, 0, 0]);
    v[4..20].copy_from_slice(b"Standard Jet DB\0");
    v[20] = 1;
    v[24..4096].copy_from_slice(&pattern::bytes(seed, 4072));
    for i in 1..pages {
        let mut p = pattern::bytes(seed + i as u64, 4096);
        p[0] = [1, 2, 3, 4, 5][i % 5];
        p[1] = 1;
        v.extend(p);
    }
    v
}

// ---------------------------------------------------------------- Outlook Express

/// An Outlook Express 5/6 message folder: its header, then noise.
pub fn dbx(seed: u64, len: usize) -> Vec<u8> {
    let mut v = vec![0xCF, 0xAD, 0x12, 0xFE, 0xC5, 0xFD, 0x74, 0x6F];
    v.extend(b"f\xe3\xd1\x11\x9aN\0\xc0O\xa3\x09\xd4\x05\0\0\0\x05\0\0\0");
    v.extend(pattern::bytes(seed, 0x24BC - v.len() + len));
    v
}

// ---------------------------------------------------------------- Mobipocket

/// A Mobipocket book titled `title`: Palm database header, record list,
/// a MOBI header record, text records, and the end-of-file record.
pub fn mobi(seed: u64, title: &str, records: usize, len: usize) -> Vec<u8> {
    let n = records + 2;
    let mut rec0 = vec![0u8; 16];
    rec0[0..2].copy_from_slice(&2u16.to_be_bytes()); // PalmDOC compression
    rec0.extend(b"MOBI");
    rec0.extend(232u32.to_be_bytes());
    rec0.resize(16 + 232, 0);
    rec0[84..88].copy_from_slice(&((16 + 232) as u32).to_be_bytes());
    rec0[88..92].copy_from_slice(&(title.len() as u32).to_be_bytes());
    rec0.extend(title.as_bytes());
    rec0.resize(rec0.len().next_multiple_of(4), 0);
    let mut recs = vec![rec0];
    for i in 0..records {
        recs.push(pattern::bytes(seed + i as u64, len + i * 13));
    }
    recs.push(vec![0xE9, 0x8E, 0x0D, 0x0A]);
    let mut v = vec![0u8; 78];
    let name = title.replace(' ', "_");
    let name = &name.as_bytes()[..name.len().min(31)];
    v[..name.len()].copy_from_slice(name);
    // 2024-06-01 12:30:10 in seconds since 1970.
    v[36..40].copy_from_slice(&1_717_245_010u32.to_be_bytes());
    v[40..44].copy_from_slice(&1_717_245_010u32.to_be_bytes());
    v[60..68].copy_from_slice(b"BOOKMOBI");
    v[76..78].copy_from_slice(&(n as u16).to_be_bytes());
    let mut off = 78 + 8 * n + 2;
    for (i, r) in recs.iter().enumerate() {
        v.extend((off as u32).to_be_bytes());
        v.extend([0, 0, 0, (2 * i) as u8]);
        off += r.len();
    }
    v.extend([0, 0]);
    for r in recs {
        v.extend(r);
    }
    v
}

// ---------------------------------------------------------------- vCard, iCalendar, HTML

/// A contacts file of `cards` vCards.
pub fn vcf(seed: u64, cards: usize) -> Vec<u8> {
    let mut s = String::new();
    for i in 0..cards {
        let w = words(seed + i as u64, 12);
        let first = w.split(' ').next().unwrap_or("x");
        s.push_str(&format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ann Example {i}\r\nN:Example;Ann;;;\r\nTEL;TYPE=CELL:+1 555 0100 {i:03}\r\n\
             EMAIL:ann{i}@example.org\r\nNOTE:{} {}\r\nEND:VCARD\r\n",
            first,
            words(seed + 100 + i as u64, 200)
        ));
    }
    s.into_bytes()
}

/// A calendar named `name` with `events` events.
pub fn ics(seed: u64, name: &str, events: usize) -> Vec<u8> {
    let mut s = format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Example//Cal//EN\r\nX-WR-CALNAME:{name}\r\n");
    for i in 0..events {
        s.push_str(&format!(
            "BEGIN:VEVENT\r\nUID:{i}@example.org\r\nDTSTART:20240601T123010Z\r\nSUMMARY:Meeting {i}\r\nDESCRIPTION:{}\r\nEND:VEVENT\r\n",
            words(seed + i as u64, 300)
        ));
    }
    s.push_str("END:VCALENDAR\r\n");
    s.into_bytes()
}

/// A web page titled `title`, about `len` bytes long.
pub fn html(seed: u64, title: &str, len: usize) -> Vec<u8> {
    let mut s = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{title}</title>\n</head>\n<body>\n"
    );
    let mut i = 0;
    while s.len() < len {
        s.push_str(&format!("<p>{}</p>\n", words(seed + i, 400)));
        i += 1;
    }
    s.push_str("</body>\n</html>\n");
    s.into_bytes()
}

// ---------------------------------------------------------------- xz, bzip2

/// An xz stream of `blocks` LZMA2 blocks (CRC-32 check), each holding
/// about `len` bytes (half compressible, half noise).
pub fn xz(seed: u64, blocks: usize, len: usize) -> Vec<u8> {
    let data: Vec<Vec<u8>> = (0..blocks).map(|i| packable(seed + i as u64, len + i * 7)).collect();
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    crate::compress::xz(&refs, crate::compress::XzCheck::Crc32, false)
}

/// A bzip2 stream of `blocks` blocks, each holding about `len` bytes
/// (half compressible, half noise), at level 9.
pub fn bzip2(seed: u64, blocks: usize, len: usize) -> Vec<u8> {
    let data: Vec<Vec<u8>> = (0..blocks).map(|i| packable(seed + i as u64, len + i)).collect();
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    crate::compress::bzip2_blocks(&refs, 9)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_is_records() {
        let t = tar(1, "photos", 3, 2000);
        assert_eq!(t.len() % 10_240, 0);
        assert_eq!(&t[257..262], b"ustar");
    }

    #[test]
    fn sevenzip_numbers() {
        for (x, want) in [
            (5u64, vec![5u8]),
            (0x102, vec![0x81, 0x02]),
            (0x1234, vec![0x92, 0x34]),
            (0x12_3456, vec![0xC0 | 0x12, 0x56, 0x34]),
        ] {
            let mut v = Vec::new();
            sz_num(&mut v, x);
            assert_eq!(v, want, "{x:#x}");
        }
    }

    #[test]
    fn helpers() {
        let mut v = Vec::new();
        le16(&mut v, 1);
        le64(&mut v, 2);
        assert_eq!(v.len(), 10);
    }
}
