//! Icons: Windows ICO/CUR (a directory of images, each a PNG or a headerless
//! bitmap) and Apple ICNS (typed elements that add up to the size in the
//! header).
//!
//! PNG images inside are checked chunk by chunk (CRCs) and must fill their
//! slots exactly.
//!
//! Directory checks follow binal's `icns_content.rs` (MIT OR Apache-2.0,
//! see `docs/THIRD-PARTY.md`).

use super::png::chunks;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Ico;

impl Format for Ico {
    fn name(&self) -> &'static str {
        "ico"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let n = u16::from_le_bytes([h[4], h[5]]);
        let off = u32::from_le_bytes([h[18], h[19], h[20], h[21]]);
        h[..2] == [0, 0]
            && matches!(h[2..4], [1, 0] | [2, 0])
            && (1..=64).contains(&n)
            && h[9] == 0
            && u32::from(n) * 16 + 6 <= off
            && off < 1 << 20
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let cur = r.u8(start + 2)? == 2;
        let n = u64::from(r.u16le(start + 4)?);
        let dir = r.bytes(start + 6, (n * 16) as usize)?;
        let mut images: Vec<(u64, u64)> = Vec::new();
        for e in dir.as_chunks::<16>().0 {
            let size = u64::from(u32::from_le_bytes([e[8], e[9], e[10], e[11]]));
            let off = u64::from(u32::from_le_bytes([e[12], e[13], e[14], e[15]]));
            let planes = u16::from_le_bytes([e[4], e[5]]);
            let bpp = u16::from_le_bytes([e[6], e[7]]);
            if e[3] != 0 || !(40..=16 << 20).contains(&size) || off < 6 + n * 16 {
                return why::not(why::FAILED_VALIDATION);
            }
            // CUR keeps the hotspot where ICO keeps planes and depth.
            if !cur && (planes > 1 || !matches!(bpp, 0 | 1 | 4 | 8 | 16 | 24 | 32)) {
                return why::not(why::FAILED_VALIDATION);
            }
            images.push((off, size));
        }
        images.sort_unstable();
        let mut end = 6 + n * 16;
        for &(off, size) in &images {
            if off < end {
                return why::not(why::FAILED_VALIDATION);
            }
            if off + size > avail {
                return why::or(
                    (end > 6 + n * 16)
                        .then(|| Carved::new(end, ext(cur), Category::Photo, Check::DamagedFrom { intact: end })),
                    why::TRUNCATED,
                );
            }
            let head = r.array::<8>(start + off)?;
            let png = &head == b"\x89PNG\r\n\x1a\n";
            let bmp = head[..4] == [40, 0, 0, 0];
            if !png && !bmp {
                let c = (end > 6 + n * 16)
                    .then(|| Carved::new(end, ext(cur), Category::Photo, Check::DamagedFrom { intact: end }));
                return why::or(c, why::FAILED_VALIDATION);
            }
            // A PNG inside must verify, and fill its slot exactly.
            if png && !png_ok(r, start + off, size) {
                return Some(Carved::new(off, ext(cur), Category::Photo, Check::DamagedFrom { intact: off }));
            }
            end = off + size;
        }
        Some(Carved::new(end, ext(cur), Category::Photo, Check::StructureOk))
    }
}

/// Whether a PNG of `size` bytes at `at` checks out.
fn png_ok(r: &Reader<'_>, at: u64, size: u64) -> bool {
    chunks(r, at, "png", b"IEND").is_some_and(|c| c.check == Check::Verified && c.len == size)
}

fn ext(cur: bool) -> &'static str {
    if cur { "cur" } else { "ico" }
}

#[derive(Debug)]
pub struct Icns;

impl Format for Icns {
    fn name(&self) -> &'static str {
        "icns"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"i")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let size = u64::from(u32::from_be_bytes([h[4], h[5], h[6], h[7]]));
        let first = u64::from(u32::from_be_bytes([h[12], h[13], h[14], h[15]]));
        &h[..4] == b"icns" && h[8..12].iter().all(u8::is_ascii_alphanumeric) && first >= 8 && first + 8 <= size
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let size = u64::from(r.u32be(start + 4)?);
        let avail = r.len() - start;
        if size > 64 << 20 {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut pos = 8u64;
        while pos < size {
            if pos + 8 > avail {
                return Some(Carved::new(pos, "icns", Category::Photo, Check::DamagedFrom { intact: pos }));
            }
            let ty = r.array::<4>(start + pos)?;
            let len = u64::from(r.u32be(start + pos + 4)?);
            if !ty.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ') || len < 8 || pos + len > size {
                let c =
                    (pos > 8).then(|| Carved::new(pos, "icns", Category::Photo, Check::DamagedFrom { intact: pos }));
                return why::or(c, why::FAILED_VALIDATION);
            }
            if pos + len > avail {
                return Some(Carved::new(avail, "icns", Category::Photo, Check::DamagedFrom { intact: pos }));
            }
            if r.array::<8>(start + pos + 8) == Some(*b"\x89PNG\r\n\x1a\n") && !png_ok(r, start + pos + 8, len - 8) {
                return Some(Carved::new(pos, "icns", Category::Photo, Check::DamagedFrom { intact: pos }));
            }
            pos += len;
        }
        Some(Carved::new(size, "icns", Category::Photo, Check::StructureOk))
    }
}
