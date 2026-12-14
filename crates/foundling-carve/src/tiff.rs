//! TIFF structures, the container behind EXIF and most camera RAW formats
//! (CR2, NEF, ARW, DNG, PEF…).
//!
//! A TIFF has no end marker. Its length is the furthest byte any IFD
//! references: strips, tiles, previews, maker notes, sub-IFDs. Walking every
//! IFD and taking that maximum gives a RAW file's exact size.

use std::collections::HashSet;

use foundling_core::Timestamp;

use crate::Reader;

/// Random access to bytes, from a slice or from the carving stream.
pub trait Bytes {
    fn get(&self, off: u64, n: usize) -> Option<Vec<u8>>;
}

impl Bytes for [u8] {
    fn get(&self, off: u64, n: usize) -> Option<Vec<u8>> {
        let s = usize::try_from(off).ok()?;
        <[u8]>::get(self, s..s.checked_add(n)?).map(<[u8]>::to_vec)
    }
}

/// The stream, viewed from `base`.
#[derive(Debug)]
pub struct At<'r, 'a> {
    pub r: &'r Reader<'a>,
    pub base: u64,
}

impl Bytes for At<'_, '_> {
    fn get(&self, off: u64, n: usize) -> Option<Vec<u8>> {
        self.r.bytes(self.base.checked_add(off)?, n)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TiffInfo {
    /// One past the furthest byte referenced, relative to the TIFF header.
    pub end: u64,
    pub make: Option<String>,
    pub model: Option<String>,
    pub date_original: Option<Timestamp>,
    pub date: Option<Timestamp>,
    pub dng: bool,
    pub ifd_count: usize,
    pub entry_count: usize,
    /// An embedded JPEG preview as (offset, length).
    pub jpeg_preview: Option<(u64, u64)>,
    /// The furthest image data that has an offset but no length (strips
    /// without byte counts), so the file's end isn't known.
    pub uncounted: Option<u64>,
    /// Contiguous, uncompressed single-row strips (start, end, row bytes).
    pub(crate) rows: Option<(u64, u64, u64)>,
}

impl TiffInfo {
    /// "Canon EOS R6", without repeating the make when the model already has it.
    pub fn camera(&self) -> Option<String> {
        match (self.make.as_deref(), self.model.as_deref()) {
            (Some(make), Some(model))
                if model.to_lowercase().contains(&make.split_whitespace().next()?.to_lowercase()) =>
            {
                Some(model.to_string())
            }
            (Some(make), Some(model)) => Some(format!("{make} {model}")),
            (None, Some(m)) | (Some(m), None) => Some(m.to_string()),
            (None, None) => None,
        }
    }
}

fn type_size(t: u16) -> Option<u64> {
    Some(match t {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

/// Parse a TIFF structure. `limit` caps how far references may point.
/// Anything beyond it means this isn't a real TIFF, or it's truncated.
pub fn parse<B: Bytes + ?Sized>(b: &B, limit: u64) -> Option<TiffInfo> {
    let h = b.get(0, 8)?;
    let le = match &h[..4] {
        // Olympus ORF and Panasonic RW2 change only the magic number.
        [b'I', b'I', 42, 0] | [b'I', b'I', b'R', b'O' | b'S'] | [b'I', b'I', 0x55, 0] => true,
        [b'M', b'M', 0, 42] | [b'M', b'M', b'O', b'R'] => false,
        _ => return None,
    };
    let u16_ = |v: &[u8]| if le { u16::from_le_bytes([v[0], v[1]]) } else { u16::from_be_bytes([v[0], v[1]]) };
    let u32_ = |v: &[u8]| {
        if le { u32::from_le_bytes([v[0], v[1], v[2], v[3]]) } else { u32::from_be_bytes([v[0], v[1], v[2], v[3]]) }
    };

    let mut info = TiffInfo { end: 8, ..TiffInfo::default() };
    let mut queue: Vec<u64> = vec![u64::from(u32_(&h[4..8]))];
    let mut seen = HashSet::new();
    let mut strips: Vec<(Vec<u64>, Vec<u64>)> = Vec::new();

    while let Some(ifd) = queue.pop() {
        if ifd < 8 || ifd >= limit || !seen.insert(ifd) || seen.len() > 64 {
            continue;
        }
        let Some(cnt) = b.get(ifd, 2) else { continue };
        let n = u64::from(u16_(&cnt));
        if n == 0 || n > 1000 {
            continue;
        }
        let Some(raw) = b.get(ifd + 2, (n * 12 + 4) as usize) else { continue };
        info.ifd_count += 1;
        info.entry_count += n as usize;
        info.end = info.end.max(ifd + 2 + n * 12 + 4);

        let mut offs: Vec<u64> = Vec::new();
        let mut counts: Vec<u64> = Vec::new();
        let mut toffs: Vec<u64> = Vec::new();
        let mut tcounts: Vec<u64> = Vec::new();
        let mut jpeg = (None, None);
        let mut uncompressed = false;
        let mut single_row = false;
        for e in raw[..(n * 12) as usize].as_chunks::<12>().0 {
            let tag = u16_(&e[0..2]);
            let ty = u16_(&e[2..4]);
            let count = u64::from(u32_(&e[4..8]));
            let Some(sz) = type_size(ty) else { continue };
            let bytes = count.saturating_mul(sz);
            let data: Option<Vec<u8>> = if bytes <= 4 {
                Some(e[8..8 + bytes as usize].to_vec())
            } else {
                let off = u64::from(u32_(&e[8..12]));
                if off.saturating_add(bytes) > limit {
                    return None; // points outside: not a TIFF we can trust
                }
                info.end = info.end.max(off + bytes);
                // Only fetch values for the tags we use, and keep them small.
                matches!(tag, 271 | 272 | 306 | 36867 | 273 | 279 | 324 | 325 | 330)
                    .then(|| b.get(off, bytes.min(1 << 20) as usize))
                    .flatten()
            };
            let ints = |d: &[u8]| -> Vec<u64> {
                match ty {
                    3 => d.as_chunks::<2>().0.iter().map(|c| u64::from(u16_(c))).collect(),
                    4 | 13 => d.as_chunks::<4>().0.iter().map(|c| u64::from(u32_(c))).collect(),
                    _ => Vec::new(),
                }
            };
            let text = |d: &[u8]| {
                let s: String = d.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
                let s = s.trim().to_string();
                (!s.is_empty()).then_some(s)
            };
            let Some(d) = data else { continue };
            match tag {
                259 => uncompressed = ints(&d).as_slice() == [1],
                278 => single_row = ints(&d).as_slice() == [1],
                271 => info.make = text(&d),
                272 => info.model = text(&d),
                306 => info.date = text(&d).and_then(|s| parse_exif_date(&s)),
                36867 => info.date_original = text(&d).and_then(|s| parse_exif_date(&s)),
                273 => offs = ints(&d),
                279 => counts = ints(&d),
                324 => toffs = ints(&d),
                325 => tcounts = ints(&d),
                513 => jpeg.0 = ints(&d).first().copied(),
                514 => jpeg.1 = ints(&d).first().copied(),
                330 | 34665 | 34853 => queue.extend(ints(&d)),
                50706 => info.dng = true,
                _ => {}
            }
        }
        if uncompressed
            && single_row
            && offs.len() >= 4
            && offs.len() == counts.len()
            && counts.iter().all(|&n| n == counts[0])
            && offs.windows(2).all(|a| a[0] + counts[0] == a[1])
        {
            info.rows = Some((offs[0], offs.last()? + counts[0], counts[0]));
        }
        strips.push((offs, counts));
        strips.push((toffs, tcounts));
        if let (Some(o), Some(l)) = jpeg {
            if o.saturating_add(l) > limit {
                return None;
            }
            info.end = info.end.max(o + l);
            info.jpeg_preview = Some((o, l));
        }
        let next = u64::from(u32_(&raw[(n * 12) as usize..]));
        if next != 0 {
            queue.push(next);
        }
    }
    for (offs, counts) in strips {
        for (i, o) in offs.iter().enumerate() {
            if counts.get(i).is_none_or(|&c| c == 0) && *o < limit {
                info.uncounted = info.uncounted.max(Some(*o));
            }
        }
        for (o, c) in offs.iter().zip(&counts) {
            let end = o.saturating_add(*c);
            if end > limit {
                return None;
            }
            info.end = info.end.max(end);
        }
    }
    (info.ifd_count > 0).then_some(info)
}

/// Parse `"YYYY:MM:DD HH:MM:SS"`.
pub fn parse_exif_date(s: &str) -> Option<Timestamp> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u16> { std::str::from_utf8(&b[r]).ok()?.parse().ok() };
    let t = Timestamp {
        year: num(0..4)?,
        month: num(5..7)? as u8,
        day: num(8..10)? as u8,
        hour: num(11..13)? as u8,
        minute: num(14..16)? as u8,
        second: num(17..19)? as u8,
        millis: 0,
        utc_offset_minutes: None,
    };
    let ok = (1990..=2100).contains(&t.year)
        && (1..=12).contains(&t.month)
        && (1..=31).contains(&t.day)
        && t.hour < 24
        && t.minute < 60
        && t.second < 61;
    ok.then_some(t)
}
