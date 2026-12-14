//! Netpbm binary images (`.pbm`, `.pgm`, `.ppm`): a short text header with
//! width, height and maximum value, then exactly the pixels it describes.
//! The ASCII variants (P1 to P3) have no fixed length and aren't carved.
//!
//! Header parsing follows binal's `netpbm_content.rs` (MIT OR Apache-2.0,
//! see `docs/THIRD-PARTY.md`).

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Pnm;

const MAX_LEN: u64 = 512 << 20;

impl Format for Pnm {
    fn name(&self) -> &'static str {
        "pnm"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"P")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[0] == b'P'
            && matches!(h[1], b'4'..=b'6')
            && h[2].is_ascii_whitespace()
            && (h[3].is_ascii_digit() || h[3] == b'#')
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let head = r.bytes(start, 1024.min(avail as usize))?;
        let kind = head[1];
        let mut p = 2usize;
        let mut nums = [0u64; 3];
        let wanted = if kind == b'4' { 2 } else { 3 };
        for n in nums.iter_mut().take(wanted) {
            // Whitespace and comments, then digits.
            loop {
                match head.get(p)? {
                    c if c.is_ascii_whitespace() => p += 1,
                    b'#' => p += head[p..].iter().position(|&c| c == b'\n')? + 1,
                    _ => break,
                }
            }
            let digits = head[p..].iter().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 || digits > 5 {
                return why::not(why::FAILED_VALIDATION);
            }
            *n = std::str::from_utf8(&head[p..p + digits]).ok()?.parse().ok()?;
            p += digits;
        }
        // Exactly one whitespace byte before the pixels.
        if !head.get(p)?.is_ascii_whitespace() {
            return why::not(why::FAILED_VALIDATION);
        }
        p += 1;
        let [w, h, max] = nums;
        if w == 0 || h == 0 || (wanted == 3 && !(1..=65535).contains(&max)) {
            return why::not(why::FAILED_VALIDATION);
        }
        let sample = if max > 255 { 2 } else { 1 };
        let (pixels, ext) = match kind {
            b'4' => (w.div_ceil(8) * h, "pbm"),
            b'5' => (w * h * sample, "pgm"),
            _ => (w * h * 3 * sample, "ppm"),
        };
        let end = p as u64 + pixels;
        if end > MAX_LEN || pixels < 64 {
            return why::not(why::FAILED_VALIDATION);
        }
        if end > avail {
            return Some(Carved::new(avail, ext, Category::Photo, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + p as u64, start + end) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(end, ext, Category::Photo, check))
    }
}
