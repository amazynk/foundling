//! JPEG: walk the marker segments and the entropy-coded data to the real
//! EOI, then decode the whole image to prove it's intact.
//!
//! These signals show where a JPEG goes wrong:
//! - **Restart markers** (`FFD0`–`FFD7`) must cycle in order. A break in the
//!   sequence means foreign data was spliced in, which happens when a file is
//!   fragmented or overwritten.
//! - **Another file's header at a block boundary** inside the entropy data:
//!   the photo was cut there, and a different file starts.
//! - **Long runs of zeros** don't occur in Huffman-coded data. They mean the
//!   space was wiped (TRIM) or never written.
//!
//! Any of these gives `DamagedFrom { intact }`, the point up to which the
//! photo is good.

use std::io::Cursor;

use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use super::any_header;
use super::jpeg_huff::{Huff, ScanComp, ScanSpec, verify_scan};
use crate::tiff::{self, TiffInfo};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Jpeg;

pub(crate) const MAX_LEN: u64 = 128 << 20;
/// Largest image (in pixels) worth fully decoding to verify.
const MAX_DECODE_PIXELS: usize = 80_000_000;
const BLOCK: u64 = 512;

enum Scan {
    /// The entropy data ended at a marker at this relative offset.
    Marker(u64),
    /// Damaged from this relative offset.
    Damaged(u64),
}

impl Format for Jpeg {
    fn name(&self) -> &'static str {
        "jpeg"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xFF])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[0] == 0xFF && h[1] == 0xD8 && h[2] == 0xFF && matches!(h[3], 0xE0..=0xEF | 0xDB | 0xC0..=0xC3 | 0xFE | 0xC4)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let mut t = Trace::default();
        let mut c = walk(r, start, true, Some(&mut t))?;
        // A decoder pads short data and ignores leftovers, so a photo
        // spliced with another one encoded the same way can still decode.
        // Every Huffman code in place, with each restart interval exactly
        // full, proves it isn't.
        if matches!(c.check, Check::Verified | Check::StructureOk) && huffman_ok(r, start, &t) == Some(false) {
            c.check = Check::DecodeFailed;
        }
        Some(c)
    }
}

/// What [`walk`] learnt about the last scan it entered, for gap carving.
#[derive(Debug, Default)]
pub(crate) struct Trace {
    /// Relative offset where the scan's entropy-coded data starts.
    pub entropy_start: u64,
    /// Relative offset of the marker that ends it, if it was reached.
    pub entropy_end: Option<u64>,
    /// Restart interval in MCUs; 0 for none.
    pub restart: u16,
    /// Relative offsets of the restart markers seen, in order.
    pub rsts: Vec<u64>,
    /// The scan, when it's a baseline (Huffman, sequential) scan that
    /// covers every component, so the image must end right after it.
    pub spec: Option<ScanSpec>,
}

#[derive(Default)]
struct Tables {
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
    frame: Option<Frame>,
}

/// What SOF says: its marker, the sample precision, and each component's
/// (id, h, v).
struct Frame {
    marker: u8,
    precision: u8,
    comps: Vec<(u8, u8, u8)>,
}

impl Tables {
    fn dht(&mut self, seg: &[u8]) {
        let mut i = 0;
        while i + 17 <= seg.len() {
            let (class, id) = (seg[i] >> 4, usize::from(seg[i] & 15));
            let counts = &seg[i + 1..i + 17];
            let n: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let Some(vals) = seg.get(i + 17..i + 17 + n) else { return };
            if id < 4 {
                let t = Huff::new(counts, vals);
                match class {
                    0 => self.dc[id] = t,
                    1 => self.ac[id] = t,
                    _ => {}
                }
            }
            i += 17 + n;
        }
    }

    fn sof(&mut self, m: u8, seg: &[u8]) {
        let Some(&nf) = seg.get(5) else { return };
        let comps: Vec<(u8, u8, u8)> = (0..usize::from(nf))
            .filter_map(|k| seg.get(6 + 3 * k..9 + 3 * k))
            .map(|c| (c[0], c[1] >> 4, c[1] & 15))
            .collect();
        if comps.len() == usize::from(nf) {
            self.frame = Some(Frame { marker: m, precision: seg[0], comps });
        }
    }

    /// The scan an SOS header describes, if it's one [`verify_scan`] can check.
    fn scan(&self, seg: &[u8], dims: Option<(usize, usize)>) -> Option<ScanSpec> {
        let Frame { marker, precision, comps: frame } = self.frame.as_ref()?;
        if !matches!(marker, 0xC0 | 0xC1) {
            return None;
        }
        let ns = usize::from(*seg.first()?);
        // Spectral selection 0..63, no successive approximation.
        let tail = seg.get(1 + 2 * ns..4 + 2 * ns)?;
        if tail != [0, 63, 0] || (ns != frame.len()) {
            return None;
        }
        let mut comps = Vec::new();
        for k in 0..ns {
            let c = seg.get(1 + 2 * k..3 + 2 * k)?;
            let fi = frame.iter().position(|f| f.0 == c[0])?;
            let dc = self.dc.get(usize::from(c[1] >> 4))?.clone()?;
            let ac = self.ac.get(usize::from(c[1] & 15))?.clone()?;
            comps.push((fi, ScanComp { h: frame[fi].1, v: frame[fi].2, dc, ac }));
        }
        let (w, h) = dims?;
        let hv: Vec<(u8, u8)> = frame.iter().map(|f| (f.1, f.2)).collect();
        ScanSpec::new(u16::try_from(w).ok()?, u16::try_from(h).ok()?, *precision, &hv, comps)
    }
}

/// Walk a JPEG's segments and entropy data to its EOI. With `decode`, a
/// complete image is also decoded. With `trace`, the tables and restart
/// markers are recorded too.
pub(crate) fn walk(r: &Reader<'_>, start: u64, decode: bool, mut trace: Option<&mut Trace>) -> Option<Carved> {
    let limit = (r.len() - start).min(MAX_LEN);
    let at = |rel: u64| r.u8(start + rel);
    let mut pos = 2u64;
    let mut dims: Option<(usize, usize)> = None;
    let mut saw_sos = false;
    let mut restart = 0u16;
    let mut exif: Option<TiffInfo> = None;
    let mut tables = Tables::default();

    let end = loop {
        if pos + 2 > limit {
            return crate::why::or(saw_sos.then(|| damaged(pos)), crate::why::TRUNCATED);
        }
        if at(pos)? != 0xFF {
            return crate::why::or(saw_sos.then(|| damaged(pos)), crate::why::TRUNCATED);
        }
        let mut m = at(pos + 1)?;
        while m == 0xFF {
            pos += 1;
            m = at(pos + 1)?;
        }
        match m {
            0xD9 => break pos + 2,
            0xD8 => return saw_sos.then(|| damaged(pos)),
            0x01 | 0xD0..=0xD7 => {
                pos += 2;
                continue;
            }
            _ => {}
        }
        if pos + 4 > limit {
            return crate::why::or(saw_sos.then(|| damaged(pos)), crate::why::TRUNCATED);
        }
        let len = u64::from(r.u16be(start + pos + 2)?);
        if len < 2 || pos + 2 + len > limit {
            return crate::why::or(saw_sos.then(|| damaged(pos)), crate::why::TRUNCATED);
        }
        let body = pos + 4;
        if trace.is_some() && matches!(m, 0xC0..=0xCF | 0xDA) && m != 0xCC && m != 0xC8 {
            let seg = r.bytes(start + body, (len - 2) as usize)?;
            match m {
                0xC4 => tables.dht(&seg),
                0xDA => {}
                _ => tables.sof(m, &seg),
            }
        }
        match m {
            0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => {
                let h = r.u16be(start + body + 1)?;
                let w = r.u16be(start + body + 3)?;
                if h == 0 || w == 0 {
                    return crate::why::not("zero width or height");
                }
                dims = Some((usize::from(w), usize::from(h)));
            }
            0xDD => restart = r.u16be(start + body)?,
            0xE1 if exif.is_none() && len > 8 => {
                let seg = r.bytes(start + body, (len - 2) as usize)?;
                if seg.starts_with(b"Exif\0\0") {
                    exif = tiff::parse(&seg[6..], (seg.len() - 6) as u64);
                }
            }
            _ => {}
        }
        pos += 2 + len;
        if m == 0xDA {
            crate::why::or(dims, "image data before its frame header")?;
            saw_sos = true;
            let rsts = match trace.as_deref_mut() {
                Some(t) => {
                    let seg = r.bytes(start + body, (len - 2) as usize)?;
                    *t = Trace {
                        entropy_start: pos,
                        entropy_end: None,
                        restart,
                        rsts: Vec::new(),
                        spec: tables.scan(&seg, dims),
                    };
                    Some(&mut t.rsts)
                }
                None => None,
            };
            match scan_entropy(r, start, pos, limit, restart > 0, rsts) {
                Scan::Marker(p) => {
                    if let Some(t) = trace.as_deref_mut() {
                        t.entropy_end = Some(p);
                        // After a baseline scan of every component only the
                        // EOI (or a DNL) can follow; anything else is where
                        // other data begins.
                        if t.spec.is_some() && !matches!(at(p + 1), Some(0xD9 | 0xDC)) {
                            return Some(with_meta(damaged(p), exif.as_ref()));
                        }
                    }
                    pos = p;
                }
                Scan::Damaged(p) => return Some(with_meta(damaged(p), exif.as_ref())),
            }
        }
    };
    if !saw_sos {
        return crate::why::not("no image data");
    }

    let check = match dims {
        Some((w, h)) if decode && w.checked_mul(h).is_some_and(|px| px <= MAX_DECODE_PIXELS) => {
            match r.bytes(start, end as usize) {
                Some(data) => decode_check(&data),
                None => Check::StructureOk,
            }
        }
        _ => Check::StructureOk,
    };
    let c = Carved::new(end, "jpg", Category::Photo, check);
    Some(with_meta(c, exif.as_ref()))
}

/// Inspect a damaged JPEG's APP1 EXIF segment for an intact embedded IFD1
/// thumbnail (`JPEGInterchangeFormat` / `JPEGInterchangeFormatLength`) and
/// verify it decodes strictly with bounded dimensions (`<= 4096` px) and EOI.
pub(crate) fn salvage_exif_thumbnail(r: &Reader<'_>, start: u64, limit: u64) -> Option<(u64, Carved)> {
    const MAX_HEADER_SCAN: u64 = 512 * 1024;
    const MAX_THUMB_DIM: usize = 4096;
    let limit = limit.min(MAX_HEADER_SCAN);
    let mut pos = 2u64;
    while pos.checked_add(4).is_some_and(|e| e <= limit) {
        if r.u8(start + pos)? != 0xFF {
            return None;
        }
        let mut m = r.u8(start + pos + 1)?;
        while m == 0xFF {
            pos += 1;
            if pos + 4 > limit {
                return None;
            }
            m = r.u8(start + pos + 1)?;
        }
        if matches!(m, 0xD8..=0xDA) {
            return None;
        }
        if matches!(m, 0x01 | 0xD0..=0xD7) {
            pos += 2;
            continue;
        }
        let len = u64::from(r.u16be(start + pos + 2)?);
        if len < 2 || pos + 2 + len > limit {
            return None;
        }
        if m == 0xE1 && len > 16 {
            let body = pos + 4;
            let seg = r.bytes(start + body, (len - 2) as usize)?;
            if seg.starts_with(b"Exif\0\0") {
                let tiff_bytes = &seg[6..];
                if let Some(info) = tiff::parse(tiff_bytes, tiff_bytes.len() as u64)
                    && let Some((off, tlen)) = info.jpeg_preview
                    && (64..=512 * 1024).contains(&tlen)
                    && let Some(start_us) = usize::try_from(off).ok()
                    && let Some(len_us) = usize::try_from(tlen).ok()
                    && let Some(thumb_raw) = start_us.checked_add(len_us).and_then(|e| tiff_bytes.get(start_us..e))
                    && thumb_raw.starts_with(&[0xFF, 0xD8, 0xFF])
                    && let Some(trimmed_end) = thumb_raw.iter().rposition(|&b| b != 0).map(|i| i + 1)
                    && let Some(thumb_bytes) = thumb_raw.get(..trimmed_end)
                    && thumb_bytes.ends_with(&[0xFF, 0xD9])
                    && r.first_missing(&r.space().extents(start + body + 6 + off, trimmed_end as u64)).is_none()
                    && decode_check_capped(thumb_bytes, MAX_THUMB_DIM, MAX_THUMB_DIM) == Check::Verified
                {
                    let mut c = Carved::new(trimmed_end as u64, "jpg", Category::Photo, Check::Verified);
                    c.taken = info.date_original.or(info.date);
                    c.camera = info.camera();
                    c.title = Some("EXIF thumbnail".into());
                    return Some((body + 6 + off, c));
                }
            }
        }
        pos += 2 + len;
    }
    None
}

/// Where a JPEG stops being itself, and what [`walk`] traced of its scan.
#[derive(Debug)]
pub(crate) struct Damage {
    /// Relative offset of the first byte known to be wrong.
    pub at: u64,
    pub trace: Trace,
    pub spec: ScanSpec,
}

/// Where a JPEG at `start` stops being itself, found by its structure or,
/// when the structure holds, by checking every Huffman code of its scan.
/// `None` when it's intact, or not a JPEG this can judge.
pub(crate) fn find_damage(r: &Reader<'_>, start: u64) -> Option<Damage> {
    let mut t = Trace::default();
    let c = walk(r, start, false, Some(&mut t))?;
    let spec = t.spec.take()?;
    let at = match c.check {
        Check::DamagedFrom { intact } => intact,
        _ => {
            let end = t.entropy_end?;
            let data = r.bytes(start + t.entropy_start, (end - t.entropy_start) as usize)?;
            match verify_scan(&data, &spec, t.restart) {
                Ok(()) => return None,
                Err(p) => t.entropy_start + p,
            }
        }
    };
    // Restart markers past the damage belong to whatever follows.
    let good = t.rsts.partition_point(|&p| p < at);
    t.rsts.truncate(good);
    (at > t.entropy_start).then_some(Damage { at, trace: t, spec })
}

/// Whether every Huffman code of the traced scan is in place; `None` when
/// that can't be checked (progressive, or the scan didn't end).
fn huffman_ok(r: &Reader<'_>, start: u64, t: &Trace) -> Option<bool> {
    let spec = t.spec.as_ref()?;
    let end = t.entropy_end?;
    let data = r.bytes(start + t.entropy_start, (end - t.entropy_start) as usize)?;
    Some(verify_scan(&data, spec, t.restart).is_ok())
}

/// The JPEG at `start`, only if it's whole and provably so: structure to
/// EOI, decoded, and every Huffman code of its scan in place.
pub(crate) fn verify_whole(r: &Reader<'_>, start: u64) -> Option<Carved> {
    let mut t = Trace::default();
    let c = walk(r, start, true, Some(&mut t))?;
    (matches!(c.check, Check::Verified | Check::StructureOk)
        && huffman_ok(r, start, &t) == Some(true)
        && r.first_missing(&r.space().extents(start, c.len)).is_none())
    .then_some(c)
}

fn damaged(intact: u64) -> Carved {
    Carved::new(intact, "jpg", Category::Photo, Check::DamagedFrom { intact })
}

fn with_meta(mut c: Carved, exif: Option<&TiffInfo>) -> Carved {
    if let Some(e) = exif {
        c.taken = e.date_original.or(e.date);
        c.camera = e.camera();
    }
    c
}

/// Decode the whole image in strict mode. Spliced or corrupted data fails here.
fn decode_check(data: &[u8]) -> Check {
    decode_check_capped(data, 1 << 16, 1 << 16)
}

fn decode_check_capped(data: &[u8], max_width: usize, max_height: usize) -> Check {
    let opts = DecoderOptions::default().set_strict_mode(true).set_max_width(max_width).set_max_height(max_height);
    let mut d = JpegDecoder::new_with_options(Cursor::new(data), opts);
    match d.decode() {
        Ok(_) => Check::Verified,
        Err(_) => Check::DecodeFailed,
    }
}

/// Scan entropy-coded data starting at relative `pos` until the next real marker.
fn scan_entropy(
    r: &Reader<'_>,
    start: u64,
    mut pos: u64,
    limit: u64,
    restart: bool,
    mut rsts: Option<&mut Vec<u64>>,
) -> Scan {
    const CHUNK: u64 = 64 * 1024;
    let mut next_rst = 0u8;
    let mut zeros = 0u64;
    let mut zero_start = pos;
    while pos < limit {
        let n = CHUNK.min(limit - pos);
        let Some(buf) = r.bytes(start + pos, n as usize) else { return Scan::Damaged(pos) };
        let mut i = 0usize;
        while i < buf.len() {
            let abs = start + pos + i as u64;
            // At each block boundary, check whether another file starts here.
            if abs.is_multiple_of(BLOCK)
                && i + 32 <= buf.len()
                && let Ok(head) = <[u8; 32]>::try_from(&buf[i..i + 32])
                && any_header(&head)
            {
                return Scan::Damaged(pos + i as u64);
            }
            let b = buf[i];
            if b == 0 {
                if zeros == 0 {
                    zero_start = pos + i as u64;
                }
                zeros += 1;
                if zeros >= 2048 {
                    return Scan::Damaged(zero_start);
                }
                i += 1;
                continue;
            }
            zeros = 0;
            if b != 0xFF {
                i += 1;
                continue;
            }
            let next = match buf.get(i + 1) {
                Some(&x) => x,
                None => match r.u8(start + pos + i as u64 + 1) {
                    Some(x) => x,
                    None => return Scan::Damaged(pos + i as u64),
                },
            };
            match next {
                0x00 | 0xFF => i += 1,
                0xD0..=0xD7 => {
                    if restart {
                        if next - 0xD0 != next_rst {
                            return Scan::Damaged(pos + i as u64);
                        }
                        next_rst = (next_rst + 1) % 8;
                        if let Some(v) = rsts.as_deref_mut() {
                            v.push(pos + i as u64);
                        }
                    }
                    i += 2;
                }
                _ => return Scan::Marker(pos + i as u64),
            }
        }
        pos += buf.len() as u64;
    }
    Scan::Damaged(limit)
}
