//! More sample files for carving tests: music, Matroska, old Office and
//! Outlook files, Photoshop, SQLite, e-mail, and H.264 movies with real
//! sample tables.
//!
//! Each is written from the format's specification, independently of the
//! carver, with pseudo-random content and exact structure. All carry the
//! date 2024-06-01 12:30:10 where the format has one.

use crate::pattern;

/// 2024-06-01 12:30:10 UTC as Unix seconds.
pub const UNIX_DATE: u64 = 1_717_245_010;

// ---------------------------------------------------------------- MP3

/// An MP3: an ID3v2.4 tag (title, artist, date) when `tag` is set, a Xing
/// frame giving the frame count when `xing` is set, then `frames` MPEG-1
/// Layer III frames at 128 kbit/s, 44.1 kHz (417 or 418 bytes each).
pub fn mp3(seed: u64, frames: usize, tag: Option<(&str, &str)>, xing: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some((artist, title)) = tag {
        let mut body = Vec::new();
        for (id, text) in [(b"TIT2", title), (b"TPE1", artist), (b"TDRC", "2024-06-01T12:30:10")] {
            body.extend(id);
            body.extend(syncsafe(text.len() as u32 + 1));
            body.extend([0, 0, 3]); // flags, UTF-8
            body.extend(text.as_bytes());
        }
        body.extend([0u8; 64]); // padding
        out.extend(b"ID3\x04\x00\x00");
        out.extend(syncsafe(body.len() as u32));
        out.extend(body);
    }
    let data = pattern::bytes(seed, frames * 420 + 420);
    let mut d = 0usize;
    let frame = |out: &mut Vec<u8>, pad: bool, body: &[u8]| {
        let h: u32 = 0xFFFB_9000 | if pad { 0x200 } else { 0 };
        out.extend(h.to_be_bytes());
        out.extend(&body[..if pad { 414 } else { 413 }]);
    };
    if xing {
        let mut body = vec![0u8; 32];
        body.extend(b"Xing");
        body.extend(1u32.to_be_bytes());
        body.extend((frames as u32).to_be_bytes());
        body.resize(414, 0);
        frame(&mut out, false, &body);
    }
    for i in 0..frames {
        let pad = i % 3 == 1;
        frame(&mut out, pad, &data[d..d + 414]);
        d += 414;
    }
    out
}

fn syncsafe(n: u32) -> [u8; 4] {
    [(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]
}

// ---------------------------------------------------------------- FLAC

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), acc: 0, n: 0 }
    }
    fn put(&mut self, v: u64, bits: u32) {
        for i in (0..bits).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                self.acc = 0;
                self.n = 0;
            }
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put(0, pad);
        }
        self.out
    }
}

fn crc8(d: &[u8]) -> u8 {
    let mut c = 0u8;
    for &b in d {
        c ^= b;
        for _ in 0..8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
        }
    }
    c
}

fn crc16(d: &[u8]) -> u16 {
    let mut c = 0u16;
    for &b in d {
        c ^= u16::from(b) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
        }
    }
    c
}

/// A FLAC file: STREAMINFO, a Vorbis comment (title, artist, date), then
/// `blocks` frames of 4096 stereo 16-bit samples and a last, shorter frame
/// of 1000. The left channel is stored verbatim, the right as a fixed
/// predictor with a Rice-coded residual, so both subframe kinds are there.
pub fn flac(seed: u64, blocks: usize, artist: &str, title: &str) -> Vec<u8> {
    let total = blocks as u64 * 4096 + 1000;
    let mut out = b"fLaC".to_vec();
    let mut si = Vec::new();
    si.extend(4096u16.to_be_bytes());
    si.extend(4096u16.to_be_bytes());
    si.extend([0u8; 6]); // min/max frame size unknown
    // 20 bits rate, 3 bits channels-1, 5 bits bps-1, 36 bits samples.
    let packed: u64 = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | total;
    si.extend(packed.to_be_bytes());
    si.extend([0u8; 16]); // MD5 not computed
    out.extend([0x00, 0, 0, 34]);
    out.extend(si);
    let mut vc = Vec::new();
    let vendor = b"foundling-testkit";
    vc.extend((vendor.len() as u32).to_le_bytes());
    vc.extend(vendor);
    let comments = [format!("TITLE={title}"), format!("ARTIST={artist}"), "DATE=2024-06-01T12:30:10".to_string()];
    vc.extend((comments.len() as u32).to_le_bytes());
    for c in &comments {
        vc.extend((c.len() as u32).to_le_bytes());
        vc.extend(c.as_bytes());
    }
    out.push(0x84);
    out.extend(&(vc.len() as u32).to_be_bytes()[1..]);
    out.extend(vc);

    let noise = pattern::bytes(seed, (blocks + 1) * 4096 * 4);
    let mut ni = 0usize;
    for f in 0..=blocks {
        let n = if f == blocks { 1000u64 } else { 4096 };
        let mut hdr = vec![0xFF, 0xF8];
        let bs_code = if n == 4096 { 12u8 } else { 7 };
        hdr.push((bs_code << 4) | 9); // 44.1 kHz
        hdr.push((1 << 4) | (4 << 1)); // 2 independent channels, 16 bits
        // Frame number, UTF-8 coded.
        let num = f as u32;
        if num < 0x80 {
            hdr.push(num as u8);
        } else {
            hdr.push(0xC0 | (num >> 6) as u8);
            hdr.push(0x80 | (num & 0x3F) as u8);
        }
        if bs_code == 7 {
            hdr.extend(((n - 1) as u16).to_be_bytes());
        }
        hdr.push(crc8(&hdr));
        let mut w = BitWriter::new();
        // Left: verbatim.
        w.put(0b0000_0010, 8);
        for _ in 0..n {
            w.put(u64::from(u16::from_le_bytes([noise[ni], noise[ni + 1]])), 16);
            ni += 2;
        }
        // Right: fixed order 1 with a Rice residual, parameter 3.
        w.put(0b0001_0010, 8);
        w.put(u64::from(u16::from_le_bytes([noise[ni], noise[ni + 1]])), 16); // warm-up
        w.put(0, 2); // Rice, 4-bit parameters
        w.put(0, 4); // one partition
        w.put(3, 4);
        for i in 1..n {
            let v = noise[ni + i as usize % 1024];
            w.put(1, u32::from(v % 4) + 1); // unary quotient: zeros then a one
            w.put(u64::from(v >> 5), 3);
        }
        ni += 2;
        let mut frame = hdr;
        frame.extend(w.finish());
        let c = crc16(&frame);
        frame.extend(c.to_be_bytes());
        out.extend(frame);
    }
    out
}

// ---------------------------------------------------------------- Matroska

fn ebml_id(id: u32) -> Vec<u8> {
    id.to_be_bytes().into_iter().skip_while(|&b| b == 0).collect()
}

/// An EBML element with an 8-byte size.
pub fn ebml(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = ebml_id(id);
    v.push(0x01);
    v.extend(&(payload.len() as u64).to_be_bytes()[1..]);
    v.extend(payload);
    v
}

/// An EBML element of unknown size (live recordings).
fn ebml_unknown(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = ebml_id(id);
    v.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    v.extend(payload);
    v
}

fn ebml_uint(id: u32, v: u64) -> Vec<u8> {
    ebml(id, &v.to_be_bytes())
}

/// A Matroska (or WebM) movie: EBML header, a Segment with a SeekHead
/// pointing at Info and Tracks, Info (title, date), one video track, and
/// `clusters` clusters of SimpleBlocks. `live` writes the Segment and
/// Clusters with unknown sizes, as browsers record WebM.
pub fn matroska(seed: u64, webm: bool, clusters: usize, title: &str, live: bool) -> Vec<u8> {
    let mut hdr = Vec::new();
    hdr.extend(ebml_uint(0x4286, 1));
    hdr.extend(ebml_uint(0x42F7, 1));
    hdr.extend(ebml_uint(0x42F2, 4));
    hdr.extend(ebml_uint(0x42F3, 8));
    hdr.extend(ebml(0x4282, if webm { b"webm" } else { b"matroska" }));
    hdr.extend(ebml_uint(0x4287, 4));
    hdr.extend(ebml_uint(0x4285, 2));
    let mut out = ebml(0x1A45_DFA3, &hdr);

    let mut info = Vec::new();
    info.extend(ebml_uint(0x2A_D7B1, 1_000_000));
    info.extend(ebml(0x7BA9, title.as_bytes()));
    info.extend(ebml_uint(0x4461, (UNIX_DATE - 978_307_200) * 1_000_000_000));
    info.extend(ebml(0x4D80, b"foundling-testkit"));
    let info = ebml(0x1549_A966, &info);
    let mut entry = Vec::new();
    entry.extend(ebml_uint(0xD7, 1));
    entry.extend(ebml_uint(0x73C5, 1));
    entry.extend(ebml_uint(0x83, 1));
    entry.extend(ebml(0x86, if webm { b"V_VP8" } else { b"V_MPEG4/ISO/AVC" }));
    let tracks = ebml(0x1654_AE6B, &ebml(0xAE, &entry));
    let seek = |id: u32, pos: u64| {
        let mut s = ebml(0x53AB, &id.to_be_bytes());
        s.extend(ebml_uint(0x53AC, pos));
        ebml(0x4DBB, &s)
    };
    // Every Seek is the same size, so the SeekHead's length is known first.
    let sh_len = ebml(0x114D_9B74, &[seek(0, 0), seek(0, 0)].concat()).len() as u64;
    let seek_head =
        ebml(0x114D_9B74, &[seek(0x1549_A966, sh_len), seek(0x1654_AE6B, sh_len + info.len() as u64)].concat());
    let mut seg = [seek_head, info, tracks].concat();
    let noise = pattern::bytes(seed, clusters * 8 * 3000);
    let mut ni = 0;
    for c in 0..clusters {
        let mut cl = ebml_uint(0xE7, c as u64 * 1000);
        for b in 0..8u16 {
            let len = 1500 + (noise[ni] as usize) * 4;
            let mut block = vec![0x81];
            block.extend((b * 40).to_be_bytes());
            block.push(if b == 0 { 0x80 } else { 0 });
            block.extend(&noise[ni..ni + len]);
            ni += len;
            cl.extend(ebml(0xA3, &block));
        }
        seg.extend(if live { ebml_unknown(0x1F43_B675, &cl) } else { ebml(0x1F43_B675, &cl) });
    }
    out.extend(if live { ebml_unknown(0x1853_8067, &seg) } else { ebml(0x1853_8067, &seg) });
    out
}

// ---------------------------------------------------------------- CFB

const FREE: u32 = 0xFFFF_FFFF;
const END: u32 = 0xFFFF_FFFE;
const FATSECT: u32 = 0xFFFF_FFFD;
const NOSTREAM: u32 = 0xFFFF_FFFF;

/// A compound file (version 3, 512-byte sectors) holding `streams` in the
/// root storage (a name ending in `/` is an empty storage). Streams under 4096 bytes go in the mini stream, as the
/// specification requires. Laid out: header, FAT, directory, mini FAT,
/// mini stream, then the large streams.
pub fn cfb(streams: &[(&str, Vec<u8>)]) -> Vec<u8> {
    const S: usize = 512;
    let sectors = |n: usize| n.div_ceil(S);
    // The mini stream.
    let mut mini = Vec::new();
    let mut minifat: Vec<u32> = Vec::new();
    let mut mini_start = Vec::new();
    for (_, d) in streams {
        if d.len() < 4096 && !d.is_empty() {
            let first = minifat.len() as u32;
            let n = d.len().div_ceil(64);
            for i in 0..n {
                minifat.push(if i + 1 == n { END } else { first + i as u32 + 1 });
            }
            mini_start.push(first);
            mini.extend(d);
            mini.resize(minifat.len() * 64, 0);
        } else {
            mini_start.push(END);
        }
    }
    let n_dir = sectors((streams.len() + 1) * 128);
    let n_minifat = sectors(minifat.len() * 4);
    let n_mini = sectors(mini.len());
    let n_big: usize = streams.iter().filter(|(_, d)| d.len() >= 4096).map(|(_, d)| sectors(d.len())).sum();
    let other = n_dir + n_minifat + n_mini + n_big;
    let mut n_fat = 1;
    while n_fat * 128 < other + n_fat {
        n_fat += 1;
    }
    let mut fat = vec![FREE; n_fat * 128];
    for e in fat.iter_mut().take(n_fat) {
        *e = FATSECT;
    }
    let mut next = n_fat;
    let mut chain = |fat: &mut Vec<u32>, n: usize| -> u32 {
        if n == 0 {
            return END;
        }
        let first = next;
        for i in 0..n {
            fat[first + i] = if i + 1 == n { END } else { (first + i + 1) as u32 };
        }
        next += n;
        first as u32
    };
    let dir_start = chain(&mut fat, n_dir);
    let minifat_start = chain(&mut fat, n_minifat);
    let mini_sector = chain(&mut fat, n_mini);
    let mut big_start = Vec::new();
    for (_, d) in streams {
        big_start.push(if d.len() >= 4096 { chain(&mut fat, sectors(d.len())) } else { END });
    }

    let entry = |name: &str, ty: u8, child: u32, right: u32, start: u32, size: u32| {
        let mut e = vec![0u8; 128];
        let units: Vec<u16> = name.encode_utf16().collect();
        for (i, u) in units.iter().enumerate() {
            e[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        e[64..66].copy_from_slice(&((units.len() as u16 + 1) * 2).to_le_bytes());
        e[66] = ty;
        e[67] = 1; // black
        e[68..72].copy_from_slice(&NOSTREAM.to_le_bytes());
        e[72..76].copy_from_slice(&right.to_le_bytes());
        e[76..80].copy_from_slice(&child.to_le_bytes());
        e[116..120].copy_from_slice(&start.to_le_bytes());
        e[120..124].copy_from_slice(&size.to_le_bytes());
        e
    };
    let mut dir = entry(
        "Root Entry",
        5,
        if streams.is_empty() { NOSTREAM } else { 1 },
        NOSTREAM,
        if mini.is_empty() { END } else { mini_sector },
        mini.len() as u32,
    );
    for (i, (name, d)) in streams.iter().enumerate() {
        let right = if i + 1 < streams.len() { i as u32 + 2 } else { NOSTREAM };
        let start = if d.len() >= 4096 { big_start[i] } else { mini_start[i] };
        let start = if d.is_empty() { END } else { start };
        // A name ending in `/` is an (empty) storage.
        match name.strip_suffix('/') {
            Some(storage) => dir.extend(entry(storage, 1, NOSTREAM, right, 0, 0)),
            None => dir.extend(entry(name, 2, NOSTREAM, right, start, d.len() as u32)),
        }
    }
    while dir.len() < n_dir * S {
        let mut e = vec![0u8; 128];
        e[68..80].fill(0xFF);
        dir.extend(e);
    }

    let mut h = vec![0u8; 512];
    h[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    h[24..26].copy_from_slice(&0x3Eu16.to_le_bytes());
    h[26..28].copy_from_slice(&3u16.to_le_bytes());
    h[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    h[30..32].copy_from_slice(&9u16.to_le_bytes());
    h[32..34].copy_from_slice(&6u16.to_le_bytes());
    h[44..48].copy_from_slice(&(n_fat as u32).to_le_bytes());
    h[48..52].copy_from_slice(&dir_start.to_le_bytes());
    h[56..60].copy_from_slice(&4096u32.to_le_bytes());
    h[60..64].copy_from_slice(&(if n_minifat > 0 { minifat_start } else { END }).to_le_bytes());
    h[64..68].copy_from_slice(&(n_minifat as u32).to_le_bytes());
    h[68..72].copy_from_slice(&END.to_le_bytes());
    for i in 0..109 {
        let v = if i < n_fat { i as u32 } else { FREE };
        h[76 + i * 4..80 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    let mut out = h;
    for v in &fat {
        out.extend(v.to_le_bytes());
    }
    let pad = |out: &mut Vec<u8>| out.resize((out.len() - 512).next_multiple_of(S) + 512, 0);
    out.extend(&dir);
    let mut mf: Vec<u8> = minifat.iter().flat_map(|v| v.to_le_bytes()).collect();
    mf.resize(n_minifat * S, 0xFF);
    out.extend(mf);
    out.extend(&mini);
    pad(&mut out);
    for (_, d) in streams.iter().filter(|(_, d)| d.len() >= 4096) {
        out.extend(d);
        pad(&mut out);
    }
    out
}

/// FILETIME of 2024-06-01 12:30:10 UTC.
pub const FILETIME_DATE: u64 = (UNIX_DATE + 11_644_473_600) * 10_000_000;

/// A SummaryInformation property set with a title and creation time.
pub fn summary_information(title: &str) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend(0xFFFEu16.to_le_bytes());
    v.extend(0u16.to_le_bytes());
    v.extend(0u32.to_le_bytes());
    v.extend([0u8; 16]);
    v.extend(1u32.to_le_bytes());
    // FMTID_SummaryInformation {F29F85E0-4FF9-1068-AB91-08002B27B3D9}.
    v.extend([0xE0, 0x85, 0x9F, 0xF2, 0xF9, 0x4F, 0x68, 0x10, 0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3, 0xD9]);
    v.extend(48u32.to_le_bytes());
    let mut t = title.as_bytes().to_vec();
    t.push(0);
    let tlen = t.len() as u32;
    t.resize(t.len().next_multiple_of(4), 0);
    let p1 = 8 + 2 * 8;
    let p2 = p1 + 8 + t.len();
    let size = p2 + 12;
    v.extend((size as u32).to_le_bytes());
    v.extend(2u32.to_le_bytes());
    v.extend(2u32.to_le_bytes());
    v.extend((p1 as u32).to_le_bytes());
    v.extend(12u32.to_le_bytes());
    v.extend((p2 as u32).to_le_bytes());
    v.extend(0x1Eu32.to_le_bytes());
    v.extend(tlen.to_le_bytes());
    v.extend(t);
    v.extend(0x40u32.to_le_bytes());
    v.extend(FILETIME_DATE.to_le_bytes());
    v
}

/// The Office kinds a compound file can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Office {
    Doc,
    Xls,
    Ppt,
}

/// An old-style Office file with a title, a main stream of `main_len` bytes
/// and a small second stream.
pub fn office(seed: u64, kind: Office, title: &str, main_len: usize) -> Vec<u8> {
    let (main, second) = match kind {
        Office::Doc => ("WordDocument", "1Table"),
        Office::Xls => ("Workbook", "CompObj"),
        Office::Ppt => ("PowerPoint Document", "Current User"),
    };
    cfb(&[
        (main, pattern::bytes(seed, main_len)),
        (second, pattern::bytes(seed + 1, 300)),
        ("\u{5}SummaryInformation", summary_information(title)),
    ])
}

/// An Outlook message: subject (UTF-16) and the properties stream with the
/// sent time, plus a body.
pub fn outlook_msg(seed: u64, subject: &str) -> Vec<u8> {
    let subj: Vec<u8> = subject.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut props = vec![0u8; 32];
    props.extend(0x0039_0040u32.to_le_bytes());
    props.extend(6u32.to_le_bytes());
    props.extend(FILETIME_DATE.to_le_bytes());
    let body: Vec<u8> = pattern::bytes(seed, 6000).iter().map(|b| b'a' + b % 26).collect();
    cfb(&[("__substg1.0_0037001F", subj), ("__substg1.0_1000001E", body), ("__properties_version1.0", props)])
}

// ---------------------------------------------------------------- PSD

/// A Photoshop document: RGB, 8 bits, `w`×`h`, an XMP block with a
/// creation date and title, no layers, and an RLE (PackBits) merged image.
pub fn psd(seed: u64, w: u32, h: u32, title: &str) -> Vec<u8> {
    let mut out = b"8BPS".to_vec();
    out.extend(1u16.to_be_bytes());
    out.extend([0u8; 6]);
    out.extend(3u16.to_be_bytes());
    out.extend(h.to_be_bytes());
    out.extend(w.to_be_bytes());
    out.extend(8u16.to_be_bytes());
    out.extend(3u16.to_be_bytes());
    out.extend(0u32.to_be_bytes()); // colour mode data
    let xmp = format!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF><rdf:Description xmp:CreateDate=\"2024-06-01T12:30:10\"><dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">{title}</rdf:li></rdf:Alt></dc:title></rdf:Description></rdf:RDF></x:xmpmeta>"
    );
    let mut res = b"8BIM".to_vec();
    res.extend(0x0424u16.to_be_bytes());
    res.extend([0, 0]); // empty name, padded
    res.extend((xmp.len() as u32).to_be_bytes());
    res.extend(xmp.as_bytes());
    if xmp.len() % 2 == 1 {
        res.push(0);
    }
    out.extend((res.len() as u32).to_be_bytes());
    out.extend(res);
    out.extend(0u32.to_be_bytes()); // no layers
    out.extend(1u16.to_be_bytes()); // RLE
    let noise = pattern::bytes(seed, (3 * h * w) as usize);
    let mut rows = Vec::new();
    for r in 0..(3 * h) as usize {
        let row = &noise[r * w as usize..(r + 1) * w as usize];
        let mut enc = Vec::new();
        let mut i = 0;
        while i < row.len() {
            // A short repeat run every so often, literals otherwise.
            if i % 50 == 0 && i + 4 <= row.len() {
                enc.push((1 - 4i8) as u8);
                enc.push(row[i]);
                i += 4;
                continue;
            }
            let n = (row.len() - i).min(40);
            enc.push((n - 1) as u8);
            enc.extend(&row[i..i + n]);
            i += n;
        }
        rows.push(enc);
    }
    for r in &rows {
        out.extend((r.len() as u16).to_be_bytes());
    }
    for r in &rows {
        out.extend(r);
    }
    out
}

/// What a PackBits row of `psd` unpacks to, for checking.
pub fn psd_row_len(w: u32) -> usize {
    w as usize
}

// ---------------------------------------------------------------- SQLite

fn varint(mut v: u64) -> Vec<u8> {
    if v < 0x80 {
        return vec![v as u8];
    }
    let mut groups = Vec::new();
    while v > 0 {
        groups.push((v & 0x7F) as u8);
        v >>= 7;
    }
    groups.reverse();
    let n = groups.len();
    groups.iter().enumerate().map(|(i, &g)| if i + 1 < n { g | 0x80 } else { g }).collect()
}

fn record(values: &[Option<&[u8]>]) -> Vec<u8> {
    // Text values only (or NULL).
    let types: Vec<u8> = values.iter().flat_map(|v| varint(v.map_or(0, |t| t.len() as u64 * 2 + 13))).collect();
    let mut r = varint(types.len() as u64 + 1);
    r.extend(types);
    for v in values.iter().flatten() {
        r.extend(*v);
    }
    r
}

fn btree_page(page_no: u32, page: usize, ty: u8, cells: &[Vec<u8>], right: Option<u32>) -> Vec<u8> {
    let mut p = vec![0u8; page];
    let h = if page_no == 1 { 100 } else { 0 };
    let hdr_len = if right.is_some() { 12 } else { 8 };
    let mut content = page;
    let mut ptrs = Vec::new();
    for c in cells {
        content -= c.len();
        p[content..content + c.len()].copy_from_slice(c);
        ptrs.push(content as u16);
    }
    p[h] = ty;
    p[h + 3..h + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    p[h + 5..h + 7].copy_from_slice(&(content as u16).to_be_bytes());
    if let Some(r) = right {
        p[h + 8..h + 12].copy_from_slice(&r.to_be_bytes());
    }
    for (i, ptr) in ptrs.iter().enumerate() {
        let at = h + hdr_len + i * 2;
        p[at..at + 2].copy_from_slice(&ptr.to_be_bytes());
    }
    p
}

/// A SQLite database (4096-byte pages) with one table, `notes`, of `rows`
/// rows of text, in a two-level b-tree when it doesn't fit one page.
pub fn sqlite(seed: u64, rows: usize) -> Vec<u8> {
    const PAGE: usize = 4096;
    let noise = pattern::bytes(seed, rows * 64);
    let leaf_cells: Vec<Vec<u8>> = (0..rows)
        .map(|i| {
            let body: Vec<u8> = noise[i * 64..i * 64 + 60].iter().map(|b| b'a' + b % 26).collect();
            let rec = record(&[None, Some(&body)]);
            let mut c = varint(rec.len() as u64);
            c.extend(varint(i as u64 + 1));
            c.extend(rec);
            c
        })
        .collect();
    // Fill leaves.
    let mut leaves: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
    let mut used = 8;
    for c in leaf_cells {
        if used + c.len() + 2 > PAGE - 16 {
            leaves.push(Vec::new());
            used = 8;
        }
        used += c.len() + 2;
        if let Some(l) = leaves.last_mut() {
            l.push(c);
        }
    }
    let mut pages = Vec::new();
    let sql = b"CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)";
    let root = 2u32;
    let schema = {
        let rec = {
            let mut types = Vec::new();
            for t in [&b"table"[..], b"notes", b"notes"] {
                types.extend(varint(t.len() as u64 * 2 + 13));
            }
            types.push(1); // rootpage, 1-byte int
            types.extend(varint(sql.len() as u64 * 2 + 13));
            let mut r = varint(types.len() as u64 + 1);
            r.extend(types);
            r.extend(b"tablenotesnotes");
            r.push(root as u8);
            r.extend(sql);
            r
        };
        let mut c = varint(rec.len() as u64);
        c.extend(varint(1));
        c.extend(rec);
        c
    };
    pages.push(btree_page(1, PAGE, 13, &[schema], None));
    if leaves.len() == 1 {
        pages.push(btree_page(2, PAGE, 13, &leaves[0], None));
    } else {
        // Page 2 is the interior root; leaves follow from page 3.
        let mut cells = Vec::new();
        let mut rowid = 0u64;
        for (i, l) in leaves.iter().enumerate() {
            rowid += l.len() as u64;
            if i + 1 < leaves.len() {
                let mut c = (i as u32 + 3).to_be_bytes().to_vec();
                c.extend(varint(rowid));
                cells.push(c);
            }
        }
        pages.push(btree_page(2, PAGE, 5, &cells, Some(leaves.len() as u32 + 2)));
        for (i, l) in leaves.iter().enumerate() {
            pages.push(btree_page(i as u32 + 3, PAGE, 13, l, None));
        }
    }
    let n = pages.len() as u32;
    let mut out: Vec<u8> = pages.concat();
    let h = &mut out[..100];
    h[..16].copy_from_slice(b"SQLite format 3\0");
    h[16..18].copy_from_slice(&(PAGE as u16).to_be_bytes());
    h[18] = 1;
    h[19] = 1;
    h[21] = 64;
    h[22] = 32;
    h[23] = 32;
    h[24..28].copy_from_slice(&1u32.to_be_bytes());
    h[28..32].copy_from_slice(&n.to_be_bytes());
    h[40..44].copy_from_slice(&1u32.to_be_bytes());
    h[44..48].copy_from_slice(&4u32.to_be_bytes());
    h[56..60].copy_from_slice(&1u32.to_be_bytes());
    h[92..96].copy_from_slice(&1u32.to_be_bytes());
    h[96..100].copy_from_slice(&3_045_000u32.to_be_bytes());
    out
}

// ---------------------------------------------------------------- E-mail

/// A MIME e-mail with a text part and a base64 attachment of
/// `attachment` bytes.
pub fn eml(seed: u64, subject: &str, attachment: usize) -> Vec<u8> {
    let b64 = base64(&pattern::bytes(seed, attachment));
    let lines: Vec<&str> = b64.as_bytes().chunks(76).map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
    format!(
        "Return-Path: <ann@example.org>\r\nReceived: from mail.example.org by mx.example.net; Sat, 1 Jun 2024 12:30:12 +0000\r\nFrom: Ann <ann@example.org>\r\nTo: Bob <bob@example.net>\r\nSubject: {subject}\r\nDate: Sat, 1 Jun 2024 12:30:10 +0000\r\nMessage-ID: <{seed}@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b-{seed}\"\r\n\r\n--b-{seed}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHi Bob,\r\nhere are the photos from the trip. See you soon!\r\nAnn\r\n\r\n--b-{seed}\r\nContent-Type: image/jpeg\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--b-{seed}--\r\n",
        lines.join("\r\n")
    )
    .into_bytes()
}

/// A mailbox of `n` short messages.
pub fn mbox(n: usize) -> Vec<u8> {
    let mut s = String::new();
    for i in 0..n {
        s += &format!(
            "From ann@example.org Sat Jun  1 12:30:{i:02} 2024\nFrom: Ann <ann@example.org>\nTo: Bob <bob@example.net>\nSubject: Note {i}\nDate: Sat, 1 Jun 2024 12:30:10 +0000\nMessage-ID: <m{i}@example.org>\n\nThis is message number {i}, with a few words of text in it.\nBest wishes, Ann\n\n"
        );
    }
    s.into_bytes()
}

fn base64(d: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in d.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

// ---------------------------------------------------------------- H.264 movies

/// Where a movie keeps its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoovAt {
    /// `ftyp, mdat, moov`, as cameras write it.
    End,
    /// `ftyp, moov, mdat` ("fast start").
    Start,
}

/// An H.264 movie with real sample tables: `samples` video samples, each
/// one to three length-prefixed NAL units, in chunks of five, interleaved
/// with AAC-like audio chunks when `audio` is set. Returns the file and
/// the range of the `mdat` payload.
pub fn h264_movie(seed: u64, samples: usize, at: MoovAt, audio: bool) -> (Vec<u8>, std::ops::Range<usize>) {
    let samples = samples.next_multiple_of(5);
    let noise = pattern::bytes(seed, samples * 24_000 + 100_000);
    let mut ni = 0usize;
    let mut take = |n: usize| {
        let v = noise[ni..ni + n].to_vec();
        ni += n;
        v
    };
    // Build the media data with chunk offsets relative to the mdat payload.
    let mut mdat = Vec::new();
    let mut v_sizes = Vec::new();
    let mut v_chunks = Vec::new();
    let mut a_sizes = Vec::new();
    let mut a_chunks = Vec::new();
    let mut s = 0;
    while s < samples {
        v_chunks.push(mdat.len() as u64);
        for _ in 0..5.min(samples - s) {
            let mut sample = Vec::new();
            let units = 1 + take(1)[0] as usize % 3;
            for u in 0..units {
                let len = 200 + (u16::from_le_bytes([take(1)[0], take(1)[0]]) as usize % 8000);
                let mut nal = take(len);
                nal[0] = if s == 0 && u == units - 1 {
                    0x65
                } else if u == 0 && units > 1 {
                    0x06
                } else {
                    0x41
                };
                sample.extend((len as u32).to_be_bytes());
                sample.extend(nal);
            }
            v_sizes.push(sample.len() as u32);
            mdat.extend(sample);
            s += 1;
        }
        if audio {
            a_chunks.push(mdat.len() as u64);
            for _ in 0..3 {
                let n = 300 + take(1)[0] as usize;
                a_sizes.push(n as u32);
                mdat.extend(take(n));
            }
        }
    }
    let ftyp = {
        let mut f = b"isom".to_vec();
        f.extend(0x200u32.to_be_bytes());
        f.extend(b"isomiso2avc1mp41");
        bx(b"ftyp", &f)
    };
    let moov_for = |base: u64| {
        let created: u32 = (UNIX_DATE + 2_082_844_800) as u32;
        let mut mvhd = vec![0u8; 4];
        mvhd.extend(created.to_be_bytes());
        mvhd.extend(created.to_be_bytes());
        mvhd.extend(1000u32.to_be_bytes());
        mvhd.extend(5000u32.to_be_bytes());
        mvhd.resize(100, 0);
        let mut moov = bx(b"mvhd", &mvhd);
        let mut avc1 = vec![0u8; 6];
        avc1.extend(1u16.to_be_bytes());
        avc1.extend([0u8; 16]);
        avc1.extend(640u16.to_be_bytes());
        avc1.extend(480u16.to_be_bytes());
        avc1.extend(0x0048_0000u32.to_be_bytes());
        avc1.extend(0x0048_0000u32.to_be_bytes());
        avc1.extend(0u32.to_be_bytes());
        avc1.extend(1u16.to_be_bytes());
        avc1.extend([0u8; 32]);
        avc1.extend(0x18u16.to_be_bytes());
        avc1.extend((-1i16).to_be_bytes());
        let sps = [0x67u8, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40];
        let pps = [0x68u8, 0xEB, 0xE3, 0xCB];
        let mut avcc = vec![1, 0x64, 0, 0x1F, 0xFF, 0xE1];
        avcc.extend((sps.len() as u16).to_be_bytes());
        avcc.extend(sps);
        avcc.push(1);
        avcc.extend((pps.len() as u16).to_be_bytes());
        avcc.extend(pps);
        avc1.extend(bx(b"avcC", &avcc));
        let track = |handler: &[u8; 4], entry: Vec<u8>, sizes: &[u32], chunks: &[u64], per: u32| {
            let mut stsd = vec![0u8; 4];
            stsd.extend(1u32.to_be_bytes());
            stsd.extend(entry);
            let mut stsc = vec![0u8; 4];
            stsc.extend(1u32.to_be_bytes());
            stsc.extend(1u32.to_be_bytes());
            stsc.extend(per.to_be_bytes());
            stsc.extend(1u32.to_be_bytes());
            let mut stsz = vec![0u8; 4];
            stsz.extend(0u32.to_be_bytes());
            stsz.extend((sizes.len() as u32).to_be_bytes());
            for s in sizes {
                stsz.extend(s.to_be_bytes());
            }
            let mut stco = vec![0u8; 4];
            stco.extend((chunks.len() as u32).to_be_bytes());
            for c in chunks {
                stco.extend(((base + c) as u32).to_be_bytes());
            }
            let stbl = [bx(b"stsd", &stsd), bx(b"stsc", &stsc), bx(b"stsz", &stsz), bx(b"stco", &stco)].concat();
            let mut hdlr = vec![0u8; 8];
            hdlr.extend(handler);
            hdlr.extend([0u8; 13]);
            let minf = bx(b"minf", &bx(b"stbl", &stbl));
            let mdia = bx(b"mdia", &[bx(b"hdlr", &hdlr), minf].concat());
            bx(b"trak", &mdia)
        };
        // The video track's last chunk may hold fewer samples; stsc can
        // say so with a second entry, but keeping all chunks full is
        // simpler: pad the sample count to a multiple of five.
        moov.extend(track(b"vide", bx(b"avc1", &avc1), &v_sizes, &v_chunks, 5));
        if audio {
            moov.extend(track(b"soun", bx(b"mp4a", &[0u8; 28]), &a_sizes, &a_chunks, 3));
        }
        bx(b"moov", &moov)
    };
    let mdat_box_len = mdat.len() + 8;
    match at {
        MoovAt::End => {
            let base = (ftyp.len() + 8) as u64;
            let start = base as usize;
            let out = [ftyp, bx(b"mdat", &mdat), moov_for(base)].concat();
            (out, start..start + mdat_box_len - 8)
        }
        MoovAt::Start => {
            let moov_len = moov_for(0).len();
            let base = (ftyp.len() + moov_len + 8) as u64;
            let start = base as usize;
            let out = [ftyp, moov_for(base), bx(b"mdat", &mdat)].concat();
            (out, start..start + mdat_box_len - 8)
        }
    }
}

fn bx(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend(ty);
    b.extend(payload);
    b
}

/// An M4A song with iTunes-style artist and title tags.
pub fn m4a(seed: u64, artist: &str, title: &str, len: usize) -> Vec<u8> {
    let mut ftyp = b"M4A ".to_vec();
    ftyp.extend(0u32.to_be_bytes());
    ftyp.extend(b"M4A isommp42");
    let ftyp = bx(b"ftyp", &ftyp);
    let base = (ftyp.len() + 8) as u32;
    let mut stco = vec![0u8; 4];
    stco.extend(2u32.to_be_bytes());
    stco.extend(base.to_be_bytes());
    stco.extend((base + len as u32 / 2).to_be_bytes());
    let trak = bx(b"trak", &bx(b"mdia", &bx(b"minf", &bx(b"stbl", &bx(b"stco", &stco)))));
    let item = |ty: &[u8; 4], text: &str| {
        let mut d = 1u32.to_be_bytes().to_vec();
        d.extend(0u32.to_be_bytes());
        d.extend(text.as_bytes());
        bx(ty, &bx(b"data", &d))
    };
    let ilst = bx(b"ilst", &[item(b"\xA9nam", title), item(b"\xA9ART", artist)].concat());
    let mut hdlr = vec![0u8; 8];
    hdlr.extend(b"mdir");
    hdlr.extend([0u8; 13]);
    let mut meta = vec![0u8; 4];
    meta.extend(bx(b"hdlr", &hdlr));
    meta.extend(ilst);
    let udta = bx(b"udta", &bx(b"meta", &meta));
    let mut mvhd = vec![0u8; 4];
    let created: u32 = (UNIX_DATE + 2_082_844_800) as u32;
    mvhd.extend(created.to_be_bytes());
    mvhd.resize(100, 0);
    let moov = bx(b"moov", &[bx(b"mvhd", &mvhd), trak, udta].concat());
    [ftyp, bx(b"mdat", &pattern::bytes(seed, len)), moov].concat()
}
