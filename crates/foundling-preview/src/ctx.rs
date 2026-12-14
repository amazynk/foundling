//! What one preview may read, and what it found on the way.
//!
//! Every format reader goes through a [`Ctx`]: it caps the bytes read, the
//! items visited (boxes, elements, objects, members), and remembers whether
//! anything it used sat on unreadable sectors.

use std::cell::Cell;

use crate::source::FileView;
use crate::{PictureSource, Preview, Thumb};

/// Bytes of metadata and text one preview may read (pictures aside).
pub(crate) const READ_BUDGET: u64 = 8 << 20;
/// Largest embedded picture (cover art, a frame, a page image) decoded.
pub(crate) const PICTURE_MAX: u64 = 16 << 20;
/// Bytes of embedded pictures one preview may read in all.
const PICTURE_BUDGET: u64 = 40 << 20;
/// Boxes, elements, objects, chunks or members one preview may visit.
pub(crate) const MAX_ITEMS: usize = 10_000;
/// How deep nested structures are followed.
pub(crate) const MAX_DEPTH: usize = 8;
/// Largest output of one inflate (a ZIP member, a PDF stream).
pub(crate) const INFLATE_MAX: usize = 8 << 20;

pub(crate) struct Ctx<'a> {
    pub f: FileView<'a>,
    pub max_side: u32,
    used: Cell<u64>,
    pictures: Cell<u64>,
    steps: Cell<usize>,
    damaged: Cell<bool>,
}

impl<'a> Ctx<'a> {
    pub fn new(f: FileView<'a>, max_side: u32) -> Self {
        Self { f, max_side, used: Cell::new(0), pictures: Cell::new(0), steps: Cell::new(0), damaged: Cell::new(false) }
    }

    pub fn size(&self) -> u64 {
        self.f.size()
    }

    /// Count one visited item; false once the cap is reached.
    pub fn step(&self) -> bool {
        let n = self.steps.get() + 1;
        self.steps.set(n);
        n <= MAX_ITEMS
    }

    pub fn mark_damaged(&self) {
        self.damaged.set(true);
    }

    fn take_budget(&self, len: usize) -> usize {
        let left = READ_BUDGET.saturating_sub(self.used.get());
        let n = (len as u64).min(left);
        self.used.set(self.used.get() + n);
        n as usize
    }

    /// Exactly `len` bytes at `off`, all readable, or `None` (out of range,
    /// over budget, or on unreadable sectors, which counts as damage).
    pub fn bytes(&self, off: u64, len: usize) -> Option<Vec<u8>> {
        if off.checked_add(len as u64)? > self.size() {
            return None;
        }
        if self.take_budget(len) < len {
            return None;
        }
        let c = self.f.read(off, len);
        if c.first_missing.is_some() {
            self.mark_damaged();
            return None;
        }
        (c.data.len() == len).then_some(c.data)
    }

    /// Up to `len` bytes at `off` (clamped to the file and the budget),
    /// cut at the first unreadable byte (which counts as damage).
    pub fn head(&self, off: u64, len: usize) -> Vec<u8> {
        if off >= self.size() {
            return Vec::new();
        }
        let len = (len as u64).min(self.size() - off) as usize;
        let len = self.take_budget(len);
        let mut c = self.f.read(off, len);
        if let Some(m) = c.first_missing {
            self.mark_damaged();
            c.data.truncate(m);
        }
        c.data
    }

    /// The picture stored in `len` bytes at `off` (a JPEG, PNG, GIF, BMP
    /// or WebP), damaged parts greyed.
    pub fn picture(&self, off: u64, len: u64) -> Option<Thumb> {
        if len == 0 || len > PICTURE_MAX || off.checked_add(len)? > self.size() {
            return None;
        }
        let total = self.pictures.get() + len;
        if total > PICTURE_BUDGET {
            return None;
        }
        self.pictures.set(total);
        let c = self.f.read(off, len as usize);
        self.picture_from(&c.data, c.first_missing)
    }

    /// The picture in `data`, whose bytes from `first_missing` on couldn't be read.
    pub fn picture_from(&self, data: &[u8], first_missing: Option<usize>) -> Option<Thumb> {
        self.picture_from_oriented(data, first_missing, None)
    }

    /// Like [`picture_from`], applying an optional fallback EXIF orientation (`1..=8`).
    pub fn picture_from_oriented(
        &self,
        data: &[u8],
        first_missing: Option<usize>,
        orientation: Option<u8>,
    ) -> Option<Thumb> {
        let t = crate::picture_from_bytes_oriented(data, first_missing, orientation, self.max_side)?;
        if t.damaged_from_row.is_some() {
            self.mark_damaged();
        }
        Some(t)
    }

    /// The finished preview, with the damage seen on the way.
    pub fn finish(&self, mut p: Preview) -> Preview {
        p.damaged |= self.damaged.get();
        if p.thumb.is_none() {
            p.source = None;
        }
        p
    }
}

/// A preview showing `thumb` from `source`.
pub(crate) fn with_picture(p: &mut Preview, thumb: Option<Thumb>, source: PictureSource) {
    if p.thumb.is_none()
        && let Some(t) = thumb
    {
        p.thumb = Some(t);
        p.source = Some(source);
    }
}

/// Add a fact, tidied to one short line; empty values are skipped.
pub(crate) fn fact(p: &mut Preview, label: &str, value: &str) {
    let mut v = String::new();
    let mut space = false;
    for c in value.chars() {
        if c.is_whitespace() {
            space = !v.is_empty();
        } else if !c.is_control() && c != '\u{FEFF}' && c != '\u{FFFD}' {
            if space {
                v.push(' ');
                space = false;
            }
            v.push(c);
        }
        if v.chars().count() >= 200 {
            v.push('…');
            break;
        }
    }
    if !v.is_empty() && !p.facts.iter().any(|(l, _)| l == label) {
        p.facts.push((label.to_string(), v));
    }
}

/// "m:ss" or "h:mm:ss"; `None` for nonsense lengths.
pub(crate) fn length(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 || secs > 1000.0 * 3600.0 {
        return None;
    }
    let s = (secs.round() as u64).max(1);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    Some(if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") })
}

/// "W × H", for sane sizes.
pub(crate) fn picture_size(w: u64, h: u64) -> Option<String> {
    (w > 0 && h > 0 && w <= 100_000 && h <= 100_000).then(|| format!("{w} × {h}"))
}

pub(crate) fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at + 2)?.try_into().ok()?))
}
pub(crate) fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}
pub(crate) fn be64(d: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(d.get(at..at + 8)?.try_into().ok()?))
}
pub(crate) fn le16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?))
}
pub(crate) fn le32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// Find `needle` in `hay` from `from`.
pub(crate) fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let tail = hay.get(from..)?;
    let first = needle[0];
    let mut i = 0;
    while let Some(p) = tail.get(i..)?.iter().position(|&b| b == first) {
        let at = i + p;
        if tail.get(at..at + needle.len())? == needle {
            return Some(from + at);
        }
        i = at + 1;
    }
    None
}

/// Raw deflate (or zlib, with `zlib`) data inflated to at most `limit`
/// bytes. Truncated or corrupt input gives what came out before the
/// trouble, and `false`.
pub(crate) fn inflate(input: &[u8], zlib: bool, limit: usize) -> (Vec<u8>, bool) {
    use miniz_oxide::inflate::TINFLStatus;
    use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};
    let mut flags = inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | inflate_flags::TINFL_FLAG_IGNORE_ADLER32;
    if zlib {
        flags |= inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER;
    }
    let mut out = vec![0u8; input.len().saturating_mul(4).max(1024).min(limit.max(1))];
    let mut dec = Box::<DecompressorOxide>::default();
    let mut inp = input;
    let mut pos = 0usize;
    loop {
        let (status, used, made) = decompress(&mut dec, inp, &mut out, pos, flags);
        pos += made;
        inp = inp.get(used..).unwrap_or(&[]);
        match status {
            TINFLStatus::Done => {
                out.truncate(pos);
                return (out, true);
            }
            TINFLStatus::HasMoreOutput if out.len() < limit => {
                let n = out.len().saturating_mul(2).min(limit);
                out.resize(n, 0);
            }
            _ => {
                out.truncate(pos);
                return (out, false);
            }
        }
    }
}
