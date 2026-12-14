//! A small, bounded TIFF/EXIF IFD walker: orientation, image sizes, and
//! embedded JPEGs (EXIF thumbnails, RAW previews).
//!
//! Every offset is a claim to verify. The walk visits at most `MAX_IFDS`
//! directories, each with at most `MAX_ENTRIES` entries, and never visits
//! the same offset twice.

use crate::source::Bytes;

const MAX_IFDS: usize = 32;
const MAX_ENTRIES: u16 = 1024;
const MAX_SUBIFDS: u32 = 8;

const TAG_WIDTH: u16 = 0x100;
const TAG_HEIGHT: u16 = 0x101;
const TAG_COMPRESSION: u16 = 0x103;
const TAG_STRIP_OFFSETS: u16 = 0x111;
const TAG_ORIENTATION: u16 = 0x112;
const TAG_STRIP_COUNTS: u16 = 0x117;
const TAG_SUBIFDS: u16 = 0x14A;
const TAG_JPEG_OFFSET: u16 = 0x201;
const TAG_JPEG_LENGTH: u16 = 0x202;
/// Panasonic RW2 `JpgFromRaw`.
const TAG_RW2_JPEG: u16 = 0x2E;

/// An embedded JPEG stream: offset and length relative to the TIFF start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Embedded {
    pub offset: u64,
    pub len: u64,
    /// Found in IFD1 of an EXIF block: the classic EXIF thumbnail.
    pub in_ifd1: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Summary {
    /// EXIF orientation (1–8) from IFD0.
    pub orientation: Option<u8>,
    /// Largest declared image size over the IFDs walked, except an IFD1
    /// that holds a JPEG (the EXIF thumbnail).
    pub max_dims: Option<(u32, u32)>,
    pub jpegs: Vec<Embedded>,
}

#[derive(Clone, Copy)]
struct Order {
    le: bool,
}

impl Order {
    fn u16(self, b: &[u8]) -> Option<u16> {
        let a: [u8; 2] = b.get(..2)?.try_into().ok()?;
        Some(if self.le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) })
    }
    fn u32(self, b: &[u8]) -> Option<u32> {
        let a: [u8; 4] = b.get(..4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
}

struct Field {
    tag: u16,
    ty: u16,
    count: u32,
    /// The raw 4-byte value/offset field.
    raw: [u8; 4],
}

impl Field {
    /// The first value, for SHORT/LONG/IFD fields.
    fn first(&self, o: Order) -> Option<u32> {
        match self.ty {
            3 => o.u16(&self.raw).map(u32::from),
            4 | 13 => o.u32(&self.raw),
            _ => None,
        }
    }
}

/// Byte order and first IFD offset, if `b` starts with a TIFF header.
/// Accepts the TIFF magic (42) and the RAW variants that reuse the layout
/// (Olympus ORF "RO"/"RS", Panasonic RW2 0x55).
fn header<B: Bytes + ?Sized>(b: &B) -> Option<(Order, u64)> {
    let h = b.bytes(0, 8)?;
    let o = match &h[..2] {
        b"II" => Order { le: true },
        b"MM" => Order { le: false },
        _ => return None,
    };
    let magic = o.u16(&h[2..])?;
    if !matches!(magic, 42 | 0x4F52 | 0x5352 | 0x55) {
        return None;
    }
    Some((o, u64::from(o.u32(&h[4..])?)))
}

pub(crate) fn is_tiff(h: &[u8]) -> bool {
    header(h).is_some()
}

/// Walk IFD0, its chain, and sub-IFDs.
pub(crate) fn summarize<B: Bytes + ?Sized>(b: &B) -> Option<Summary> {
    let (o, first) = header(b)?;
    let mut s = Summary::default();
    let mut seen: Vec<u64> = Vec::new();
    // (offset, index in the IFD0 chain, is a sub-IFD)
    let mut queue: Vec<(u64, usize, bool)> = vec![(first, 0, false)];
    while let Some((off, chain_idx, is_sub)) = queue.pop() {
        if off < 8 || seen.contains(&off) || seen.len() >= MAX_IFDS {
            continue;
        }
        seen.push(off);
        let Some(fields) = read_ifd(b, o, off) else { continue };
        let mut w = None;
        let mut h = None;
        let mut compression = None;
        let mut strip = (None, None, 0u32);
        let mut jpeg = (None, None);
        for f in &fields.entries {
            match f.tag {
                TAG_WIDTH => w = f.first(o),
                TAG_HEIGHT => h = f.first(o),
                TAG_COMPRESSION => compression = f.first(o),
                TAG_ORIENTATION if chain_idx == 0 && !is_sub => {
                    s.orientation = f.first(o).and_then(|v| u8::try_from(v).ok()).filter(|v| (1..=8).contains(v));
                }
                TAG_STRIP_OFFSETS => strip = (f.first(o), strip.1, f.count),
                TAG_STRIP_COUNTS => strip.1 = f.first(o),
                TAG_JPEG_OFFSET => jpeg.0 = f.first(o),
                TAG_JPEG_LENGTH => jpeg.1 = f.first(o),
                TAG_RW2_JPEG if f.ty == 7 && f.count > 4 => {
                    if let Some(p) = o.u32(&f.raw) {
                        s.jpegs.push(Embedded { offset: u64::from(p), len: u64::from(f.count), in_ifd1: false });
                    }
                }
                TAG_SUBIFDS => {
                    let n = f.count.min(MAX_SUBIFDS);
                    if f.count == 1 {
                        if let Some(p) = f.first(o) {
                            queue.push((u64::from(p), chain_idx, true));
                        }
                    } else if matches!(f.ty, 4 | 13)
                        && let Some(p) = o.u32(&f.raw)
                        && let Some(arr) = b.bytes(u64::from(p), n as usize * 4)
                    {
                        for c in arr.as_chunks::<4>().0 {
                            if let Some(v) = o.u32(c) {
                                queue.push((u64::from(v), chain_idx, true));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let (Some(w), Some(h)) = (w, h)
            && w > 0
            && h > 0
            && !(chain_idx == 1 && !is_sub && jpeg.0.is_some())
        {
            let (mw, mh) = s.max_dims.unwrap_or((0, 0));
            if u64::from(w) * u64::from(h) > u64::from(mw) * u64::from(mh) {
                s.max_dims = Some((w, h));
            }
        }
        if let (Some(p), Some(n)) = jpeg {
            s.jpegs.push(Embedded { offset: u64::from(p), len: u64::from(n), in_ifd1: chain_idx == 1 && !is_sub });
        }
        // Old-style / new-style JPEG compression in one strip (CR2 IFD0,
        // DNG previews): the strip is a complete JPEG stream.
        if matches!(compression, Some(6 | 7))
            && strip.2 == 1
            && let (Some(p), Some(n)) = (strip.0, strip.1)
        {
            s.jpegs.push(Embedded { offset: u64::from(p), len: u64::from(n), in_ifd1: false });
        }
        if !is_sub && fields.next != 0 {
            queue.push((u64::from(fields.next), chain_idx + 1, false));
        }
    }
    s.jpegs.retain(|j| j.len >= 4 && j.offset.checked_add(j.len).is_some_and(|e| e <= b.len()));
    s.jpegs.dedup();
    Some(s)
}

struct Ifd {
    entries: Vec<Field>,
    next: u32,
}

fn read_ifd<B: Bytes + ?Sized>(b: &B, o: Order, off: u64) -> Option<Ifd> {
    let n = o.u16(&b.bytes(off, 2)?)?;
    if n == 0 || n > MAX_ENTRIES {
        return None;
    }
    let body = b.bytes(off + 2, usize::from(n) * 12)?;
    let entries = body
        .as_chunks::<12>()
        .0
        .iter()
        .filter_map(|e| {
            Some(Field {
                tag: o.u16(e)?,
                ty: o.u16(&e[2..])?,
                count: o.u32(&e[4..])?,
                raw: e.get(8..12)?.try_into().ok()?,
            })
        })
        .collect();
    let next = b.bytes(off + 2 + u64::from(n) * 12, 4).and_then(|v| o.u32(&v)).unwrap_or(0);
    Some(Ifd { entries, next })
}
