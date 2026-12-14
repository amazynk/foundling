//! Motion JPEG as QuickTime stores it (`jpeg`, `mjpa`, `AVDJ`, `dmb1`):
//! every picture is one JPEG image, or two (one per field) for interlaced
//! video. A picture is split by its JPEG structure, from SOI to EOI, and
//! checked by the carver's JPEG verifier: every segment in place, every
//! Huffman code of its scan in place, and the image decoded.
//!
//! Two variants follow Apple's Motion-JPEG format description (the
//! "Motion JPEG Format" draft of 1996 and the QuickTime File Format's
//! "Video sample data"):
//!
//! - **Format A fields padded past their EOI**: each field's APP1 `mjpg`
//!   header gives the field's size, its size with the pad bytes some
//!   hardware appends, and the offset of the next field. When the
//!   reference's fields are padded, a field is its JPEG image (whose size
//!   must be the header's field size), then the pad bytes up to the padded
//!   size; the format doesn't say what the pad bytes are, so they aren't
//!   looked at, but how many there may be is bounded by the reference's.
//! - **Format B** (`mjpb`): no markers at all. Each field starts with a
//!   header (the same fields, then two reserved ones, a multiple of 16
//!   bytes) whose offsets lead to the quantization table, the Huffman
//!   table, the frame header, the scan header and the entropy-coded data,
//!   which isn't byte-stuffed. Every offset must lie inside the field, the
//!   tables must read whole, the image size must be the reference's, and
//!   the data must decode: the field is checked as the JPEG image those
//!   pieces make (built in memory only; the samples stay the file's bytes).
//!   The table contents are taken as the marker segments without their
//!   marker, starting with their length (ITU-T T.81 B.1.1.4 makes the
//!   length a segment's first parameter).

use super::video::{self, Au, NoAu, State};
use crate::Reader;
use crate::formats::jpeg;

/// What the reference's pictures look like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Learned {
    /// JPEG images per picture: 1, or 2 for fields.
    pub fields: u32,
    /// The frame header: width, height, components.
    pub dims: (u16, u16, u8),
    pub max_au: u64,
    /// How the fields are stored.
    pub layout: Layout,
    /// The most pad bytes after a field (and before the next) in the reference.
    pub max_pad: u64,
}

/// How Motion JPEG fields are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Layout {
    /// JPEG images back to back.
    #[default]
    Plain,
    /// Motion-JPEG format A, its fields padded as their APP1 `mjpg`
    /// headers say.
    PaddedA,
    /// Motion-JPEG format B (`mjpb`): no markers, a header per field.
    B,
}

impl Learned {
    fn au_bound(&self) -> u64 {
        self.max_au.saturating_mul(4).clamp(2 << 20, 256 << 20)
    }

    /// The most pad bytes a field may have.
    fn pad_bound(&self) -> u64 {
        self.max_pad.saturating_mul(2).max(4096)
    }
}

/// The JPEG frame header's width, height and number of components, read
/// from the segments before the first scan (at most 64, within `end`).
fn dims(r: &Reader<'_>, at: u64, end: u64) -> Option<(u16, u16, u8)> {
    let mut p = at.checked_add(2)?;
    for _ in 0..64 {
        let h = r.array::<4>(p).filter(|_| p + 4 <= end)?;
        if h[0] != 0xFF {
            return None;
        }
        let len = u64::from(u16::from_be_bytes([h[2], h[3]]));
        match h[1] {
            0xC0..=0xCF if !matches!(h[1], 0xC4 | 0xC8 | 0xCC) => {
                let s = r.array::<6>(p + 4).filter(|_| p + 10 <= end)?;
                return Some((u16::from_be_bytes([s[3], s[4]]), u16::from_be_bytes([s[1], s[2]]), s[5]));
            }
            0xDA | 0xD9 => return None,
            _ => {}
        }
        if len < 2 {
            return None;
        }
        p = p.checked_add(2 + len)?;
    }
    None
}

/// One JPEG image at `at`, whole and verified: its length.
fn image(r: &Reader<'_>, at: u64, end: u64, want: Option<(u16, u16, u8)>) -> Result<u64, NoAu> {
    if at.saturating_add(4) > end {
        return Err(NoAu::Cut);
    }
    match r.array::<3>(at) {
        Some([0xFF, 0xD8, 0xFF]) => {}
        Some(_) => return Err(NoAu::Bad),
        None => return Err(NoAu::Cut),
    }
    let Some(d) = dims(r, at, end) else {
        // No frame header before the data ends: cut short, or not a JPEG.
        return Err(if end - at < 4096 { NoAu::Cut } else { NoAu::Bad });
    };
    if want.is_some_and(|w| w != d) {
        return Err(NoAu::Mismatch);
    }
    match jpeg::verify_whole(r, at) {
        Some(c) if at.saturating_add(c.len) <= end => Ok(c.len),
        Some(_) => Err(NoAu::Cut),
        // Not whole: cut short when no end of image follows, else bad.
        None => Err(if r.find(at, end - at, &[0xFF, 0xD9]).is_none() { NoAu::Cut } else { NoAu::Bad }),
    }
}

/// The picture at `at`, no further than `end`.
pub(crate) fn picture(r: &Reader<'_>, at: u64, end: u64, l: &Learned, st: &State) -> Result<(Au, State), NoAu> {
    if l.layout != Layout::Plain {
        let size = framed(r, at, end, l)?;
        return Ok(video::plain(size, true, st));
    }
    let mut p = at;
    for _ in 0..l.fields {
        p += image(r, p, end, Some(l.dims))?;
        if p - at > l.au_bound() {
            return Err(NoAu::Bad);
        }
    }
    Ok(video::plain(p - at, true, st))
}

/// Learn from the reference's pictures (offset, size): each must be the
/// same number of whole JPEG images of the same size, back to back, and
/// nothing else; or, failing that, Motion-JPEG A fields padded as their
/// headers say.
pub(crate) fn learn(r: &Reader<'_>, samples: &[(u64, u64)]) -> Option<Learned> {
    learn_plain(r, samples).or_else(|| learn_framed(r, samples, Layout::PaddedA))
}

/// Learn from the reference's Motion-JPEG B pictures (`mjpb`).
pub(crate) fn learn_b(r: &Reader<'_>, samples: &[(u64, u64)]) -> Option<Learned> {
    learn_framed(r, samples, Layout::B)
}

fn learn_plain(r: &Reader<'_>, samples: &[(u64, u64)]) -> Option<Learned> {
    let mut l: Option<Learned> = None;
    for &(at, size) in samples {
        let end = at.checked_add(size)?;
        let first = dims(r, at, end)?;
        let (mut p, mut fields) = (at, 0u32);
        while p < end && fields < 2 {
            p += image(r, p, end, Some(first)).ok()?;
            fields += 1;
        }
        if p != end {
            return None;
        }
        let me = Learned { fields, dims: first, max_au: size, layout: Layout::Plain, max_pad: 0 };
        match &mut l {
            None => l = Some(me),
            Some(k) if k.fields == fields && k.dims == first => k.max_au = k.max_au.max(size),
            Some(_) => return None,
        }
    }
    l
}

/// A picture may start at `q`.
pub(crate) fn quick(r: &Reader<'_>, q: u64) -> bool {
    r.array::<3>(q) == Some([0xFF, 0xD8, 0xFF])
}

/// A Motion-JPEG B field may start at `q`.
pub(crate) fn quick_b(r: &Reader<'_>, q: u64) -> bool {
    r.array::<8>(q).is_some_and(|h| &h[4..8] == b"mjpg")
}

/// A picture of the reference's kind may start at `q`.
pub(crate) fn quick_learned(r: &Reader<'_>, q: u64, l: &Learned) -> bool {
    match l.layout {
        Layout::B => quick_b(r, q),
        _ => quick(r, q),
    }
}

/// What a field's `mjpg` header says (APP1 in format A, the field's own
/// header in format B): all offsets and sizes count from the field's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    size: u64,
    padded: u64,
    next: u64,
    dqt: u64,
    dht: u64,
    sof: u64,
    sos: u64,
    sod: u64,
}

impl Header {
    /// The header's fields from `h` (its bytes from `unused` on, at most
    /// 40). The start of scan and start of data offsets were added later
    /// and may be missing from a format A header: 0 then.
    fn read(h: &[u8]) -> Option<Self> {
        if h.get(4..8)? != b"mjpg" {
            return None;
        }
        let f = |i: usize| h.get(i * 4..i * 4 + 4).map(|b| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])));
        Some(Header {
            size: f(2)?,
            padded: f(3)?,
            next: f(4)?,
            dqt: f(5)?,
            dht: f(6)?,
            sof: f(7)?,
            sos: f(8).unwrap_or(0),
            sod: f(9).unwrap_or(0),
        })
    }
}

/// A field: how far its data and pad bytes reach (its padded size), and
/// the offset of the next field its header gives (0 for none).
type Field = (u64, u64);

fn is_sof(m: u8) -> bool {
    matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC)
}

/// A Motion-JPEG A field at `f`: its JPEG image, whole and verified, of
/// the size its APP1 `mjpg` header gives, padded as the header says.
fn field_a(r: &Reader<'_>, f: u64, end: u64, want: Option<(u16, u16, u8)>, pad_bound: u64) -> Result<Field, NoAu> {
    let n = image(r, f, end, want)?;
    let h = app1(r, f, f + n).ok_or(NoAu::Bad)?;
    if h.size != n || h.padded < n || h.padded - n > pad_bound {
        return Err(NoAu::Bad);
    }
    // The offsets it gives must lead to the markers they name.
    type Mark = (u64, fn(u8) -> bool);
    let marks: [Mark; 4] = [(h.dqt, |m| m == 0xDB), (h.dht, |m| m == 0xC4), (h.sof, is_sof), (h.sos, |m| m == 0xDA)];
    for (off, ok) in marks {
        let bad = off != 0 && (off + 2 > n || r.array::<2>(f + off).is_none_or(|m| m[0] != 0xFF || !ok(m[1])));
        if bad {
            return Err(NoAu::Bad);
        }
    }
    if h.next != 0 && (h.next < h.padded || h.next - h.padded > pad_bound) {
        return Err(NoAu::Bad);
    }
    if f.saturating_add(h.padded) > end {
        return Err(NoAu::Cut);
    }
    Ok((h.padded, h.next))
}

/// The APP1 `mjpg` header of the JPEG image at `f` (ending by `end`), from
/// the segments before its first scan.
fn app1(r: &Reader<'_>, f: u64, end: u64) -> Option<Header> {
    let mut p = f.checked_add(2)?;
    for _ in 0..64 {
        let h = r.array::<4>(p).filter(|_| p + 4 <= end)?;
        if h[0] != 0xFF || matches!(h[1], 0xDA | 0xD9) {
            return None;
        }
        let len = u64::from(u16::from_be_bytes([h[2], h[3]]));
        if len < 2 || p + 2 + len > end {
            return None;
        }
        if h[1] == 0xE1 && len >= 2 + 32 {
            let body = r.bytes(p + 4, (len - 2).min(40) as usize)?;
            if let Some(x) = Header::read(&body) {
                return Some(x);
            }
        }
        p += 2 + len;
    }
    None
}

/// The size of a Motion-JPEG B field's header: ten fields, two reserved
/// ones, a multiple of 16.
const B_HEADER: u64 = 48;

/// A Motion-JPEG B field at `f`: its header's offsets inside the field,
/// its tables whole, its image of the reference's size, and its data
/// decoded, checked as the JPEG image those pieces make (in memory only).
fn field_b(r: &Reader<'_>, f: u64, end: u64, want: Option<(u16, u16, u8)>, bound: u64) -> Result<Field, NoAu> {
    if f.saturating_add(B_HEADER) > end {
        return Err(NoAu::Cut);
    }
    let raw = r.bytes(f, 40).ok_or(NoAu::Cut)?;
    let h = Header::read(&raw).ok_or(NoAu::Bad)?;
    // Tables that aren't in the field come from the sample description
    // (`mjqt`, `mjht`): such fields aren't read here.
    let offsets = [h.dqt, h.dht, h.sof, h.sos, h.sod];
    if offsets.iter().any(|&o| o < B_HEADER || o >= h.size)
        || h.size > h.padded
        || h.padded > bound
        || (h.next != 0 && (h.next < h.padded || h.next > bound))
    {
        return Err(NoAu::Bad);
    }
    if f.saturating_add(h.padded) > end {
        return Err(NoAu::Cut);
    }
    let d = r.bytes(f, h.size as usize).ok_or(NoAu::Cut)?;
    let seg = |o: u64| -> Option<&[u8]> {
        let o = usize::try_from(o).ok()?;
        let len = usize::from(u16::from_be_bytes([*d.get(o)?, *d.get(o + 1)?]));
        if len < 2 {
            return None;
        }
        d.get(o..o.checked_add(len)?)
    };
    let (Some(dqt), Some(dht), Some(sof), Some(sos)) = (seg(h.dqt), seg(h.dht), seg(h.sof), seg(h.sos)) else {
        return Err(NoAu::Bad);
    };
    if sof.len() < 8 || h.sos + sos.len() as u64 > h.sod {
        return Err(NoAu::Bad);
    }
    let dims = (u16::from_be_bytes([sof[5], sof[6]]), u16::from_be_bytes([sof[3], sof[4]]), sof[7]);
    if want.is_some_and(|w| w != dims) {
        return Err(NoAu::Mismatch);
    }
    // The image the pieces make: the tables and headers behind their
    // markers, the entropy-coded data byte-stuffed, an end of image.
    let data = &d[h.sod as usize..];
    let mut img = Vec::with_capacity(d.len() + data.len() / 64 + 16);
    img.extend([0xFF, 0xD8]);
    for (m, s) in [(0xDB, dqt), (0xC4, dht), (0xC0, sof), (0xDA, sos)] {
        img.extend([0xFF, m]);
        img.extend(s);
    }
    for &b in data {
        img.push(b);
        if b == 0xFF {
            img.push(0);
        }
    }
    img.extend([0xFF, 0xD9]);
    let n = img.len() as u64;
    let src = foundling_block::MemSource::new(img);
    let space = crate::SearchSpace::whole(n);
    let rr = Reader::new(&src, &space);
    match jpeg::verify_whole(&rr, 0) {
        Some(c) if c.len == n => Ok((h.padded, h.next)),
        _ => Err(NoAu::Bad),
    }
}

/// The image size of the Motion-JPEG B field at `f`, from its frame header.
fn dims_b(r: &Reader<'_>, f: u64) -> Option<(u16, u16, u8)> {
    let o = u64::from(u32::from_be_bytes(r.array::<4>(f + 28)?));
    let s = r.array::<8>(f.checked_add(o)?)?;
    Some((u16::from_be_bytes([s[5], s[6]]), u16::from_be_bytes([s[3], s[4]]), s[7]))
}

/// A picture of padded format A or of format B fields at `at`: its size.
fn framed(r: &Reader<'_>, at: u64, end: u64, l: &Learned) -> Result<u64, NoAu> {
    let bound = l.au_bound();
    let mut f = at;
    for k in 0..l.fields {
        let (padded, next) = match l.layout {
            Layout::B => field_b(r, f, end, Some(l.dims), bound)?,
            _ => field_a(r, f, end, Some(l.dims), l.pad_bound())?,
        };
        let last = k + 1 == l.fields;
        f = f.checked_add(if !last && next != 0 { next } else { padded }).ok_or(NoAu::Bad)?;
        if f - at > bound {
            return Err(NoAu::Bad);
        }
    }
    Ok(f - at)
}

/// Learn from the reference's pictures of padded format A or of format B
/// fields: each must be one or two fields of the same size that fill the
/// sample exactly.
fn learn_framed(r: &Reader<'_>, samples: &[(u64, u64)], layout: Layout) -> Option<Learned> {
    let mut l: Option<Learned> = None;
    for &(at, size) in samples {
        let end = at.checked_add(size)?;
        let (mut f, mut fields, mut max_pad, mut dims) = (at, 0u32, 0u64, None);
        while f < end && fields < 2 {
            if dims.is_none() {
                dims = match layout {
                    Layout::B => dims_b(r, f),
                    _ => self::dims(r, f, end),
                };
            }
            let (padded, next) = match layout {
                Layout::B => field_b(r, f, end, dims, size).ok()?,
                _ => field_a(r, f, end, dims, size).ok()?,
            };
            let data = match layout {
                Layout::B => u64::from(u32::from_be_bytes(r.array::<4>(f + 8)?)),
                _ => app1(r, f, end)?.size,
            };
            let step = if f + padded < end && next != 0 { next } else { padded };
            max_pad = max_pad.max(step.checked_sub(data)?);
            fields += 1;
            f += step;
        }
        if f != end {
            return None;
        }
        let dims = dims?;
        let me = Learned { fields, dims, max_au: size, layout, max_pad };
        match &mut l {
            None => l = Some(me),
            Some(k) if k.fields == fields && k.dims == dims => {
                k.max_au = k.max_au.max(size);
                k.max_pad = k.max_pad.max(max_pad);
            }
            Some(_) => return None,
        }
    }
    // Format A without padding is plain Motion JPEG.
    l.filter(|l| layout == Layout::B || l.max_pad > 0)
}
