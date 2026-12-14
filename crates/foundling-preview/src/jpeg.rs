//! JPEG: header walk, damage evidence, and a tolerant decode that reports
//! where the picture stops.
//!
//! zune-jpeg in non-strict mode keeps going when the data runs out: it
//! decodes the MCU row it was in from zero bits, then fills every later row
//! with exactly 128 (mid-grey). Progressive images truncated in their first
//! scan come out the same way, because missing DC coefficients are zero. So
//! when there's evidence the stream is cut short, the run of all-128 rows
//! at the bottom, plus one MCU row before it, is the damaged part.

use std::io::Cursor;
use std::ops::Range;

use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::{MAX_ALLOC, MAX_PIXELS, MAX_SIDE};

/// What the marker segments before the first scan say.
#[derive(Debug, Default, Clone)]
pub(crate) struct Header {
    /// Width and height from the SOF segment.
    pub dims: Option<(u32, u32)>,
    pub components: u8,
    pub progressive: bool,
    /// MCU height in pixels (8 × the largest vertical sampling factor).
    pub mcu_height: u32,
    /// Offset of the first SOS marker.
    pub sos: Option<usize>,
    /// The TIFF block of the first EXIF APP1 segment.
    pub exif: Option<Range<usize>>,
}

pub(crate) fn is_jpeg(h: &[u8]) -> bool {
    h.len() >= 3 && h[0] == 0xFF && h[1] == 0xD8 && h[2] == 0xFF
}

/// Walk the marker segments up to the first SOS (or the end of `d`).
pub(crate) fn parse_header(d: &[u8]) -> Option<Header> {
    if !is_jpeg(d) {
        return None;
    }
    let mut h = Header { mcu_height: 8, ..Header::default() };
    let mut pos = 2usize;
    // A segment walk visits at most a few hundred segments in a sane file.
    for _ in 0..4096 {
        if *d.get(pos)? != 0xFF {
            return Some(h);
        }
        let mut m = *d.get(pos + 1)?;
        while m == 0xFF {
            pos += 1;
            m = *d.get(pos + 1)?;
        }
        match m {
            0xD8 | 0xD9 => return Some(h),
            0x01 | 0xD0..=0xD7 => {
                pos += 2;
                continue;
            }
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes([*d.get(pos + 2)?, *d.get(pos + 3)?]));
        if len < 2 {
            return Some(h);
        }
        let seg_end = pos + 2 + len;
        let body = d.get(pos + 4..seg_end.min(d.len()))?;
        match m {
            0xDA => {
                h.sos = Some(pos);
                return Some(h);
            }
            0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => {
                if body.len() >= 6 && h.dims.is_none() {
                    let height = u32::from(u16::from_be_bytes([body[1], body[2]]));
                    let width = u32::from(u16::from_be_bytes([body[3], body[4]]));
                    h.components = body[5];
                    h.progressive = matches!(m, 0xC2 | 0xC6 | 0xCA | 0xCE);
                    let max_v = body[6..]
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .take(usize::from(h.components))
                        .map(|c| u32::from(c[1] & 0x0F))
                        .max()
                        .unwrap_or(1)
                        .clamp(1, 4);
                    h.mcu_height = 8 * max_v;
                    if width > 0 && height > 0 {
                        h.dims = Some((width, height));
                    }
                }
            }
            0xE1 if h.exif.is_none() && body.starts_with(b"Exif\0\0") && seg_end <= d.len() => {
                h.exif = Some(pos + 4 + 6..seg_end);
            }
            _ => {}
        }
        pos = seg_end;
    }
    Some(h)
}

/// Where the picture data of `d` stops being trustworthy, if before its
/// end: a run of zeros (wiped, trimmed or never-written sectors) inside
/// the entropy-coded data. Also says whether an EOI follows the first scan.
pub(crate) struct Evidence {
    pub cut: Option<usize>,
    pub has_eoi: bool,
    /// Offset just past the EOI marker.
    pub end: Option<usize>,
}

/// A run of zero bytes this long, starting on a 512-byte boundary, doesn't
/// occur in Huffman-coded data. A shorter run counts when it reaches the end.
const ZERO_RUN: usize = 4096;

pub(crate) fn evidence(d: &[u8], sos: usize) -> Evidence {
    let eoi = find_eoi(d, sos);
    let scan_end = eoi.unwrap_or(d.len());
    let mut block = sos.next_multiple_of(512);
    let mut cut = None;
    while block < scan_end {
        let end = (block + 512).min(scan_end);
        if d[block..end].iter().all(|&b| b == 0) {
            let run_end = d[block..scan_end].iter().position(|&b| b != 0).map_or(scan_end, |p| block + p);
            if run_end - block >= ZERO_RUN || run_end == scan_end {
                cut = Some(block);
                break;
            }
            block = run_end.next_multiple_of(512);
        } else {
            block += 512;
        }
    }
    Evidence { cut, has_eoi: eoi.is_some() && cut.is_none(), end: eoi.map(|e| e + 2) }
}

/// The first EOI marker after `from` (inside entropy data 0xFF is always
/// followed by 0x00 or a marker, so this is the real end).
fn find_eoi(d: &[u8], from: usize) -> Option<usize> {
    let tail = d.get(from..)?;
    tail.windows(2).position(|w| w == [0xFF, 0xD9]).map(|p| from + p)
}

/// A decoded JPEG: RGB8 pixels and the first damaged row, if any.
pub(crate) struct Decoded {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub damaged_from_row: Option<u32>,
}

/// Rough peak allocation of a decode, in bytes.
fn alloc_estimate(h: &Header, w: u64, ht: u64) -> u64 {
    let out = w * ht * 3;
    let comps = u64::from(h.components.max(1));
    // Progressive (and non-interleaved) images keep every coefficient.
    let coeffs = if h.progressive { w * ht * comps * 2 } else { 0 };
    out + coeffs
}

/// Decode `d`. With `truncated`, trailing grey rows are reported as damage.
pub(crate) fn decode(d: &[u8], header: &Header, truncated: bool) -> Option<Decoded> {
    let (w, h) = header.dims?;
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    if alloc_estimate(header, u64::from(w), u64::from(h)) > MAX_ALLOC {
        return None;
    }
    let opts = DecoderOptions::default()
        .set_strict_mode(false)
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = JpegDecoder::new_with_options(Cursor::new(d), opts);
    let rgb = dec.decode().ok()?;
    let info = dec.info()?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if rgb.len() != width as usize * height as usize * 3 || rgb.is_empty() {
        return None;
    }

    let row_len = width as usize * 3;
    let grey_rows = rgb.chunks_exact(row_len).rev().take_while(|r| r.iter().all(|&b| b == 128)).count() as u32;
    let damaged_from_row = if grey_rows == 0 {
        None
    } else if truncated {
        Some((height - grey_rows).saturating_sub(header.mcu_height))
    } else if strict_fails(d) {
        // Grey bottom rows but no sign of truncation: a strict decode tells
        // a mid-grey picture apart from one the decoder gave up on.
        Some((height - grey_rows).saturating_sub(header.mcu_height))
    } else {
        None
    };
    if damaged_from_row == Some(0) {
        // Nothing of the picture survived.
        return None;
    }
    Some(Decoded { width, height, rgb, damaged_from_row })
}

fn strict_fails(d: &[u8]) -> bool {
    let opts = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize);
    JpegDecoder::new_with_options(Cursor::new(d), opts).decode().is_err()
}
