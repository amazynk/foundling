//! ISO base media files: MP4, MOV, 3GP, M4A, HEIC/AVIF and Canon CR3.
//!
//! The top-level boxes chain by their sizes, which gives the exact length,
//! and `mdat` before `moov` is fine. For movies, the `moov` sample table
//! (`stco`/`co64`) lists every chunk's file offset. They must all land
//! inside an `mdat`, which rejects files glued together from the wrong pieces.
//! For H.264 and HEVC video the sample sizes (`stsz`, `stsc`) go further:
//! every video sample must be a chain of length-prefixed NAL units that ends
//! exactly at the sample's end. A movie whose `mdat` was split by the
//! filesystem fails this exactly where the split is, and is then looked for
//! in two pieces (see `crate::movie`).
//!
//! A movie without `moov` (the camera lost power, or the index was
//! overwritten) is reported as unplayable, unless its `moov` turns up
//! elsewhere (see `crate::movie`). Carving doesn't rebuild a lost index:
//! without the codec settings stored in it, a rebuilt file wouldn't play
//! reliably. With a reference video from the same camera, which has those
//! settings, it can be rebuilt on request (see `crate::rebuild`).
//!
//! Named from the `mvhd` creation time and, for music, the iTunes-style
//! `©ART` and `©nam` tags.

use super::mp3::Tags;
use super::timestamp_from_secs;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Bmff;

const TOP_LEVEL: &[&[u8; 4]] = &[
    b"moov", b"mdat", b"free", b"skip", b"wide", b"uuid", b"meta", b"moof", b"mfra", b"styp", b"sidx", b"pdin",
    b"prft", b"emsg", b"ssix", b"pnot", b"udta", b"junk", b"PICT", b"idat",
];
const CONTAINERS: &[&[u8; 4]] = &[b"trak", b"mdia", b"minf", b"stbl", b"edts", b"dinf", b"udta"];
/// Days from 1904-01-01 (the QuickTime epoch) to 1970-01-01, negated.
const QT_EPOCH_DAYS: i64 = -24_107;
/// Sample tables longer than this aren't followed.
const MAX_SAMPLES: u64 = 1 << 22;
/// Check the NAL units of at most this many bytes of samples.
const NAL_BUDGET: u64 = 1 << 30;

#[derive(Debug, Clone, Copy)]
pub(crate) struct BoxHdr {
    pub ty: [u8; 4],
    pub start: u64,
    pub size: u64,
    pub header: u64,
}

/// How a track's samples are framed, when it can be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nal {
    pub len_size: u8,
    pub hevc: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Track {
    pub chunks: Vec<u64>,
    /// (first chunk, samples per chunk), 1-based chunks.
    stsc: Vec<(u32, u32)>,
    /// Sample sizes; `None` without an `stsz`.
    sizes: Option<Vec<u32>>,
    pub nal: Option<Nal>,
}

/// What a `moov` box says.
#[derive(Debug, Clone, Default)]
pub(crate) struct Movie {
    pub created: Option<u64>,
    pub tags: Tags,
    pub tracks: Vec<Track>,
}

/// One sample: file offset, size, and how to check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub offset: u64,
    pub size: u64,
    pub nal: Option<Nal>,
}

impl Movie {
    pub fn chunk_offsets(&self) -> impl Iterator<Item = u64> + '_ {
        self.tracks.iter().flat_map(|t| t.chunks.iter().copied())
    }

    /// Every sample of every track, by offset. `None` if a track has no
    /// sample sizes or its tables don't add up.
    pub fn samples(&self) -> Option<Vec<Sample>> {
        let mut out = Vec::new();
        for t in &self.tracks {
            let sizes = t.sizes.as_ref()?;
            let mut next = 0usize;
            for (i, &off) in t.chunks.iter().enumerate() {
                let chunk = i as u32 + 1;
                let per = t.stsc.get(t.stsc.partition_point(|e| e.0 <= chunk).checked_sub(1)?)?.1 as usize;
                let mut o = off;
                for _ in 0..per {
                    let s = u64::from(*sizes.get(next)?);
                    out.push(Sample { offset: o, size: s, nal: t.nal });
                    o += s;
                    next += 1;
                }
                if out.len() as u64 > MAX_SAMPLES {
                    return None;
                }
            }
            if next != sizes.len() {
                return None;
            }
        }
        out.sort_by_key(|s| s.offset);
        Some(out)
    }
}

impl Format for Bmff {
    fn name(&self) -> &'static str {
        "iso-bmff"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        &h[4..8] == b"ftyp"
            && (16..=512).contains(&size)
            && size.is_multiple_of(4)
            && h[8..12].iter().all(|c| c.is_ascii_graphic() || *c == b' ')
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let (boxes, end, truncated) = top_boxes(r, start);
        let ftyp = boxes.first().filter(|b| &b.ty == b"ftyp")?;
        let brand = r.array::<4>(start + ftyp.start + 8)?;
        let compat =
            r.bytes(start + ftyp.start + 16, (ftyp.size.saturating_sub(16) as usize).min(64)).unwrap_or_default();
        let has = |t: &[u8; 4]| boxes.iter().any(|b| &b.ty == t);
        let (ext, category) = classify(&brand, &compat);

        let mut c = Carved::new(end, ext, category, Check::StructureOk);
        if matches!(ext, "heic" | "avif") {
            if !has(b"meta") {
                return crate::why::not("no meta box");
            }
            if truncated {
                c.check = Check::DamagedFrom { intact: end };
            }
            return Some(c);
        }
        if !has(b"mdat") && !has(b"moov") {
            return crate::why::not(crate::why::TRUNCATED);
        }
        let Some(moov) = boxes.iter().find(|b| &b.ty == b"moov") else {
            // The media data is there but the index isn't: unplayable as is.
            c.check = if truncated { Check::DamagedFrom { intact: end } } else { Check::DecodeFailed };
            return Some(c);
        };
        let movie = parse_moov(r, start, moov);
        c.taken = movie.created.and_then(|s| timestamp_from_secs(s as i64, QT_EPOCH_DAYS));
        c.title = movie.tags.title();
        let mdats: Vec<(u64, u64)> =
            boxes.iter().filter(|b| &b.ty == b"mdat").map(|b| (b.start + b.header, b.start + b.size)).collect();
        let inside = |o: u64| mdats.iter().any(|&(a, b)| o >= a && o < b);
        let no_samples = movie.chunk_offsets().next().is_none() && category != Category::RawPhoto;
        if truncated {
            // The source ends inside the file: everything up to there is present.
            c.check = Check::DamagedFrom { intact: end };
        } else if no_samples || !movie.chunk_offsets().all(inside) {
            c.check = Check::DecodeFailed;
        } else if let Some(samples) = movie.samples()
            && let Some(bad) = first_bad_sample(r, start, &samples, end)
        {
            c.check = Check::DamagedFrom { intact: bad };
        }
        Some(c)
    }
}

/// The top-level boxes from `start`, where their chain ends, and whether the
/// source ends inside the last one.
pub(crate) fn top_boxes(r: &Reader<'_>, start: u64) -> (Vec<BoxHdr>, u64, bool) {
    let avail = r.len() - start;
    let mut boxes: Vec<BoxHdr> = Vec::new();
    let mut pos = 0u64;
    let mut truncated = false;
    while pos + 8 <= avail && boxes.len() < 10_000 {
        let Some(b) = read_box(r, start, pos, avail) else { break };
        if pos > 0 && !TOP_LEVEL.contains(&&b.ty) {
            break;
        }
        if b.start + b.size > avail {
            truncated = true;
            boxes.push(BoxHdr { size: avail - b.start, ..b });
            pos = avail;
            break;
        }
        boxes.push(b);
        pos += b.size;
    }
    (boxes, pos, truncated)
}

/// The first byte, relative to `start`, where a checkable sample isn't a
/// clean chain of NAL units, looking at no more than `len` bytes.
pub(crate) fn first_bad_sample(r: &Reader<'_>, start: u64, samples: &[Sample], len: u64) -> Option<u64> {
    let mut budget = NAL_BUDGET;
    for s in samples {
        let Some(nal) = s.nal else { continue };
        if s.offset + s.size > len {
            return Some(s.offset.min(len));
        }
        if budget < s.size {
            return None;
        }
        budget -= s.size;
        if let Err(at) = check_sample(r, start + s.offset, s.size, nal) {
            return Some(s.offset + at);
        }
    }
    None
}

/// Check one sample at stream offset `at`: NAL units whose lengths add up
/// to exactly `size`. On failure, where (relative to the sample) it broke.
pub(crate) fn check_sample(r: &Reader<'_>, at: u64, size: u64, nal: Nal) -> Result<(), u64> {
    let ls = u64::from(nal.len_size);
    let mut p = 0u64;
    let mut units = 0;
    while p < size {
        let Some(h) = r.bytes(at + p, (ls + 2) as usize) else { return Err(p) };
        let n = h[..ls as usize].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b));
        let (b0, b1) = (h[ls as usize], h[ls as usize + 1]);
        let ok_header = if nal.hevc {
            b0 & 0x80 == 0 && (b0 >> 1) & 0x3F <= 47 && b1 & 7 != 0
        } else {
            b0 & 0x80 == 0 && (1..=23).contains(&(b0 & 0x1F))
        };
        if n == 0 || p + ls + n > size || !ok_header {
            return Err(p);
        }
        p += ls + n;
        units += 1;
        if units > 100_000 {
            return Err(p);
        }
    }
    Ok(())
}

pub(crate) fn read_box(r: &Reader<'_>, start: u64, pos: u64, avail: u64) -> Option<BoxHdr> {
    let size32 = u64::from(r.u32be(start + pos)?);
    let ty = r.array::<4>(start + pos + 4)?;
    if !ty.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ' || *c == b'-' || *c == 0xA9) {
        return None;
    }
    let (size, header) = match size32 {
        0 => (avail - pos, 8), // runs to the end of the file
        1 => (r.u64be(start + pos + 8)?, 16),
        s => (s, 8),
    };
    (size >= header).then_some(BoxHdr { ty, start: pos, size, header })
}

/// Read a `moov` box at `moov.start` (relative to `start`).
pub(crate) fn parse_moov(r: &Reader<'_>, start: u64, moov: &BoxHdr) -> Movie {
    let mut m = Movie::default();
    walk(r, start, moov.start + moov.header, moov.start + moov.size, 0, &mut m);
    m
}

/// Collect tracks' sample tables, the creation time (mvhd) and tags.
fn walk(r: &Reader<'_>, start: u64, from: u64, to: u64, depth: u32, m: &mut Movie) {
    if depth > 8 {
        return;
    }
    let mut pos = from;
    while pos + 8 <= to {
        let Some(b) = read_box(r, start, pos, to) else { return };
        if b.size == 0 || pos + b.size > to {
            return;
        }
        let body = pos + b.header;
        let end = pos + b.size;
        let u32_at = |o: u64| r.u32be(start + o);
        match &b.ty {
            b"mvhd" => {
                if let Some(v) = r.u8(start + body) {
                    m.created =
                        if v == 1 { r.u64be(start + body + 4) } else { r.u32be(start + body + 4).map(u64::from) };
                }
            }
            b"trak" => {
                m.tracks.push(Track::default());
                walk(r, start, body, end, depth + 1, m);
            }
            b"stco" | b"co64" => {
                let wide = &b.ty == b"co64";
                let n = u64::from(u32_at(body + 4).unwrap_or(0)).min(MAX_SAMPLES);
                let step = if wide { 8 } else { 4 };
                if body + 8 + n * step <= end
                    && let Some(table) = r.bytes(start + body + 8, (n * step) as usize)
                    && let Some(t) = m.tracks.last_mut()
                {
                    t.chunks = table
                        .chunks_exact(step as usize)
                        .map(|e| e.iter().fold(0u64, |v, &x| (v << 8) | u64::from(x)))
                        .collect();
                }
            }
            b"stsc" => {
                let n = u64::from(u32_at(body + 4).unwrap_or(0)).min(MAX_SAMPLES);
                if body + 8 + n * 12 <= end
                    && let Some(table) = r.bytes(start + body + 8, (n * 12) as usize)
                    && let Some(t) = m.tracks.last_mut()
                {
                    t.stsc = table
                        .as_chunks::<12>()
                        .0
                        .iter()
                        .map(|e| {
                            (u32::from_be_bytes([e[0], e[1], e[2], e[3]]), u32::from_be_bytes([e[4], e[5], e[6], e[7]]))
                        })
                        .collect();
                }
            }
            b"stsz" => {
                let fixed = u32_at(body + 4).unwrap_or(0);
                let n = u64::from(u32_at(body + 8).unwrap_or(0));
                if n <= MAX_SAMPLES
                    && let Some(t) = m.tracks.last_mut()
                {
                    if fixed != 0 {
                        t.sizes = Some(vec![fixed; n as usize]);
                    } else if body + 12 + n * 4 <= end
                        && let Some(table) = r.bytes(start + body + 12, (n * 4) as usize)
                    {
                        t.sizes = Some(table.as_chunks::<4>().0.iter().map(|c| u32::from_be_bytes(*c)).collect());
                    }
                }
            }
            b"stsd" => {
                // The first sample entry: is it H.264 or HEVC, and how long
                // are its NAL length fields?
                let e = body + 8;
                if let Some(fmt) = r.array::<4>(start + e + 4)
                    && let Some(esize) = u32_at(e).map(u64::from)
                {
                    let hevc = matches!(&fmt, b"hvc1" | b"hev1");
                    if (hevc || matches!(&fmt, b"avc1" | b"avc3")) && e + esize <= end {
                        let cfg_ty = if hevc { b"hvcC" } else { b"avcC" };
                        // VisualSampleEntry: 8-byte header + 78 bytes, then boxes.
                        let mut p = e + 8 + 78;
                        while p + 8 <= e + esize {
                            let Some(cb) = read_box(r, start, p, e + esize) else { break };
                            if &cb.ty == cfg_ty {
                                let at = p + cb.header + if hevc { 21 } else { 4 };
                                if let Some(v) = r.u8(start + at)
                                    && let Some(t) = m.tracks.last_mut()
                                    && (v & 3) != 2
                                {
                                    t.nal = Some(Nal { len_size: (v & 3) + 1, hevc });
                                }
                                break;
                            }
                            p += cb.size.max(8);
                        }
                    }
                }
            }
            b"meta" => {
                // ISO 'meta' is a full box; QuickTime's isn't.
                let skip = if r.array::<4>(start + body + 4) == Some(*b"hdlr") { 0 } else { 4 };
                walk(r, start, body + skip, end, depth + 1, m);
            }
            b"ilst" => read_ilst(r, start, body, end, &mut m.tags),
            t if CONTAINERS.contains(&t) => walk(r, start, body, end, depth + 1, m),
            _ => {}
        }
        pos += b.size;
    }
}

/// iTunes-style tags: `©nam`, `©ART`, each holding a `data` box.
fn read_ilst(r: &Reader<'_>, start: u64, from: u64, to: u64, tags: &mut Tags) {
    let mut pos = from;
    while pos + 8 <= to {
        let Some(b) = read_box(r, start, pos, to) else { return };
        if pos + b.size > to {
            return;
        }
        let d = pos + b.header;
        if r.array::<4>(start + d + 4) == Some(*b"data")
            && let Some(dsize) = r.u32be(start + d).map(u64::from)
            && (16..=4096).contains(&dsize)
            && let Some(v) = r.bytes(start + d + 16, (dsize - 16) as usize)
        {
            let s = String::from_utf8_lossy(&v).trim().to_string();
            match &b.ty {
                [0xA9, b'n', b'a', b'm'] => tags.title = Some(s),
                [0xA9, b'A', b'R', b'T'] => tags.artist = Some(s),
                _ => {}
            }
        }
        pos += b.size;
    }
}

fn classify(brand: &[u8; 4], compat: &[u8]) -> (&'static str, Category) {
    let has = |b: &[u8; 4]| compat.as_chunks::<4>().0.iter().any(|c| c == b);
    match brand {
        b"qt  " => ("mov", Category::Video),
        b"crx " => ("cr3", Category::RawPhoto),
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" => ("heic", Category::Photo),
        b"avif" | b"avis" => ("avif", Category::Photo),
        b"mif1" | b"msf1" if has(b"avif") => ("avif", Category::Photo),
        b"mif1" | b"msf1" => ("heic", Category::Photo),
        b"M4A " | b"M4B " => ("m4a", Category::Audio),
        b"M4V " | b"M4VH" | b"M4VP" => ("m4v", Category::Video),
        b"3gp4" | b"3gp5" | b"3gp6" | b"3gp7" | b"3ge6" | b"3ge7" | b"3gg6" => ("3gp", Category::Video),
        b"3g2a" | b"3g2b" | b"3g2c" => ("3g2", Category::Video),
        _ => ("mp4", Category::Video),
    }
}
