//! JPEG 2000 and JPEG XL.
//!
//! - JP2/JPX/JPM and the JPEG XL container are chains of boxes after a
//!   12-byte signature box. A last box of size 0 runs to the end of the
//!   file; for JPEG 2000 that is the codestream, whose end is found from it.
//! - A bare JPEG 2000 codestream (`.j2k`) is marker segments, then tile-parts
//!   whose `SOT` gives each one's length, then `EOC`. Entropy-coded data
//!   never holds `FF` followed by a byte above `8F`, so `FF D9` can't occur
//!   inside it.
//!
//! Box and marker framing follow binal's `jpeg2000_content.rs` and
//! `jpeg_xl_content.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::{foreign_header, zero_block};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Jp2;

const MAX_LEN: u64 = 1 << 30;
const JP2_SIG: [u8; 12] = [0, 0, 0, 12, b'j', b'P', b' ', b' ', 0x0D, 0x0A, 0x87, 0x0A];
const JXL_SIG: [u8; 12] = [0, 0, 0, 12, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A];

impl Format for Jp2 {
    fn name(&self) -> &'static str {
        "jpeg2000"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0, 0xFF])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        ((h[..12] == JP2_SIG || h[..12] == JXL_SIG) && &h[16..20] == b"ftyp")
            // SOC, then SIZ with its fixed-size start.
            || (h[..4] == [0xFF, 0x4F, 0xFF, 0x51] && u16::from_be_bytes([h[4], h[5]]) >= 41)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let head = r.array::<12>(start)?;
        if head[..4] == [0xFF, 0x4F, 0xFF, 0x51] {
            return match codestream(r, start, limit)? {
                Ok(end) => Some(Carved::new(end, "j2k", Category::Photo, Check::StructureOk)),
                Err(at) => Some(Carved::new(at, "j2k", Category::Photo, Check::DamagedFrom { intact: at })),
            };
        }
        let jxl = head == JXL_SIG;
        let brand = r.array::<4>(start + 20)?;
        let ext = match (&brand, jxl) {
            (_, true) => "jxl",
            (b"jpx ", _) => "jpx",
            (b"jpm ", _) => "jpm",
            _ => "jp2",
        };
        let mut pos = 0u64;
        let mut has_image = false;
        while pos < limit {
            let Some(b) = r.bytes(start + pos, 16.min((limit - pos) as usize)).filter(|b| b.len() >= 8) else { break };
            let ty = [b[4], b[5], b[6], b[7]];
            // The boxes stop at something that isn't one: the file ended
            // in its last block.
            if !BOXES.contains(&&ty) {
                if pos < 32 {
                    return why::not(why::FAILED_VALIDATION);
                }
                break;
            }
            let size = match u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])) {
                // To the end of the file: a JPEG 2000 codestream says where.
                0 if &ty == b"jp2c" => {
                    return match codestream(r, start + pos + 8, limit - pos - 8)? {
                        Ok(end) => Some(Carved::new(pos + 8 + end, ext, Category::Photo, Check::StructureOk)),
                        Err(at) => damaged(pos + 8 + at, ext, true),
                    };
                }
                // A JPEG XL codestream has no end marker.
                0 => return damaged(pos, ext, has_image),
                1 if b.len() >= 16 => u64::from_be_bytes(b[8..16].try_into().ok()?),
                s if s >= 8 => s,
                _ => return damaged(pos, ext, has_image),
            };
            if pos + size > limit {
                return damaged(pos, ext, has_image);
            }
            if &ty == b"jp2c" {
                match codestream(r, start + pos + 8, size - 8) {
                    Some(Ok(n)) if n == size - 8 => {}
                    Some(Err(at)) => return damaged(pos + 8 + at, ext, true),
                    _ => return damaged(pos, ext, has_image),
                }
            }
            // A JPEG XL codestream can't be checked from here, but another
            // file starting inside it, or a block of zeros, means it was
            // overwritten or wiped.
            if matches!(&ty, b"jxlc" | b"jxlp")
                && let Some(at) = [
                    foreign_header(r, start + pos + 8, start + pos + size),
                    zero_block(r, start + pos + 8, start + pos + size),
                ]
                .into_iter()
                .flatten()
                .min()
            {
                return damaged(at - start, ext, true);
            }
            has_image |= matches!(&ty, b"jp2c" | b"jxlc" | b"jxlp");
            pos += size;
        }
        if !has_image {
            return why::not(why::TRUNCATED);
        }
        Some(Carved::new(pos, ext, Category::Photo, Check::StructureOk))
    }
}

/// Top-level box types of JP2/JPX/JPM and the JPEG XL container.
const BOXES: &[&[u8; 4]] = &[
    b"jP  ", b"JXL ", b"ftyp", b"jp2h", b"jp2c", b"jp2i", b"xml ", b"uuid", b"uinf", b"rreq", b"ftbl", b"asoc",
    b"nlst", b"cgrp", b"jpch", b"jplh", b"dtbl", b"chck", b"mp7b", b"free", b"res ", b"mhdr", b"page", b"objc",
    b"jxll", b"jumb", b"Exif", b"jbrd", b"jxlc", b"jxlp", b"brob", b"jxli", b"lbl ", b"drep", b"resd",
];

fn damaged(at: u64, ext: &'static str, has_image: bool) -> Option<Carved> {
    let c = has_image.then(|| Carved::new(at, ext, Category::Photo, Check::DamagedFrom { intact: at }));
    why::or(c, why::TRUNCATED)
}

/// Walk a JPEG 2000 codestream at `at`: `Ok(length)` up to and including
/// `EOC`, `Err(intact)` when it breaks off, `None` when it isn't one.
fn codestream(r: &Reader<'_>, at: u64, limit: u64) -> Option<Result<u64, u64>> {
    let mut pos = 2u64;
    // Main header: marker segments up to the first SOT.
    loop {
        let m = r.u16be(at + pos)?;
        if m == 0xFF90 {
            break;
        }
        if m >> 8 != 0xFF || m < 0xFF50 {
            return why::not(why::FAILED_VALIDATION);
        }
        let len = u64::from(r.u16be(at + pos + 2)?);
        if len < 2 || pos + 2 + len > limit {
            return why::not(why::TRUNCATED);
        }
        pos += 2 + len;
    }
    let mut tiles = 0u32;
    loop {
        match r.u16be(at + pos) {
            Some(0xFF90) => {}
            Some(0xFFD9) if tiles > 0 => return Some(Ok(pos + 2)),
            _ => return Some(Err(pos)),
        }
        if r.u16be(at + pos + 2) != Some(10) {
            return Some(Err(pos));
        }
        let psot = u64::from(r.u32be(at + pos + 6)?);
        let end = if psot == 0 {
            // The last tile-part runs to EOC.
            match r.find(at + pos + 12, limit.saturating_sub(pos + 12), &[0xFF, 0xD9]) {
                Some(e) => e - at,
                None => return Some(Err(pos)),
            }
        } else if psot < 14 || pos + psot > limit {
            return Some(Err(pos));
        } else {
            pos + psot
        };
        if let Err(bad) = tile_part(r, at, pos + 12, end) {
            return Some(Err(bad));
        }
        tiles += 1;
        pos = end;
    }
}

/// Check a tile-part: header markers up to SOD, then packet data in which
/// `FF` is only ever followed by a byte up to `8F` (or SOP/EPH markers).
fn tile_part(r: &Reader<'_>, at: u64, mut pos: u64, end: u64) -> Result<(), u64> {
    loop {
        let m = r.u16be(at + pos).ok_or(pos)?;
        if m == 0xFF93 {
            pos += 2;
            break;
        }
        let len = u64::from(r.u16be(at + pos + 2).ok_or(pos)?);
        if m >> 8 != 0xFF || m < 0xFF50 || len < 2 || pos + 2 + len > end {
            return Err(pos);
        }
        pos += 2 + len;
    }
    if let Some(z) = zero_block(r, at + pos, at + end) {
        return Err(z - at);
    }
    const CHUNK: u64 = 1 << 20;
    while pos < end {
        let n = (end - pos).min(CHUNK);
        let b = r.bytes(at + pos, n as usize).ok_or(pos)?;
        // The last byte's follower is checked with the next chunk.
        for (i, w) in b.windows(2).enumerate() {
            if w[0] == 0xFF && w[1] > 0x8F && !matches!(w[1], 0x91 | 0x92) {
                return Err(pos + i as u64);
            }
        }
        if n == end - pos {
            break;
        }
        pos += n - 1;
    }
    Ok(())
}
