//! GIMP images (`.xcf`).
//!
//! An XCF file is a header (size, colour mode, precision), a list of image
//! properties, then pointers to layers and channels. Each layer points to
//! a hierarchy, each hierarchy to levels, each level to its 64×64 tiles.
//! Nothing records where the last tile ends, so every tile is decoded: RLE
//! tiles must unpack to exactly their pixels and end where the next tile
//! starts, zlib tiles must inflate to exactly their pixels with a matching
//! Adler-32. The file ends with the last structure or tile. A file whose
//! tiles all decode is verified; uncompressed tiles have their size from
//! the layout (`StructureOk`).
//!
//! Version 11 and later use 64-bit pointers. Layout follows GIMP's
//! `devel-docs/xcf.txt`, with binal's `media/xcf_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`) as a check.

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Xcf;

const MAX_LEN: u64 = 4 << 30;
const MAX_ITEMS: usize = 65_536;
const TILE: u64 = 64;

/// Reads the file's structures, keeping track of where the last one ends.
struct Walk<'a, 'r> {
    r: &'a Reader<'r>,
    start: u64,
    avail: u64,
    wide: bool,
    compression: u8,
    /// Where the last structure or tile read so far ends.
    end: u64,
    tiles: u64,
}

/// Why a walk failed: a structure or tile at this offset didn't check out.
struct Bad(u64);

impl Walk<'_, '_> {
    fn u32(&self, at: u64) -> Result<u32, Bad> {
        if at + 4 > self.avail {
            return Err(Bad(at));
        }
        self.r.u32be(self.start + at).ok_or(Bad(at))
    }

    fn ptr(&self, at: u64) -> Result<u64, Bad> {
        if self.wide {
            if at + 8 > self.avail {
                return Err(Bad(at));
            }
            self.r.u64be(self.start + at).ok_or(Bad(at))
        } else {
            self.u32(at).map(u64::from)
        }
    }

    fn psize(&self) -> u64 {
        if self.wide { 8 } else { 4 }
    }

    fn note(&mut self, end: u64) {
        self.end = self.end.max(end);
    }

    /// A list of pointers ending with 0, from `at`; returns them and where
    /// the list ends.
    fn ptrs(&mut self, mut at: u64) -> Result<(Vec<u64>, u64), Bad> {
        let mut out = Vec::new();
        loop {
            let p = self.ptr(at)?;
            at += self.psize();
            if p == 0 {
                break;
            }
            if p >= self.avail || out.len() >= MAX_ITEMS {
                return Err(Bad(at - self.psize()));
            }
            out.push(p);
        }
        self.note(at);
        Ok((out, at))
    }

    /// Properties from `at` to `PROP_END`; returns where they end.
    fn props(&mut self, mut at: u64, image: bool) -> Result<u64, Bad> {
        for _ in 0..MAX_ITEMS {
            let (ty, len) = (self.u32(at)?, u64::from(self.u32(at + 4)?));
            if ty == 0 {
                if len != 0 {
                    return Err(Bad(at));
                }
                self.note(at + 8);
                return Ok(at + 8);
            }
            if ty > 0xFFFF || at + 8 + len > self.avail {
                return Err(Bad(at));
            }
            if image && ty == 17 {
                self.compression = self.r.u8(self.start + at + 8).ok_or(Bad(at))?;
                if self.compression > 2 {
                    return Err(Bad(at));
                }
            }
            at += 8 + len;
        }
        Err(Bad(at))
    }

    /// A string: length (with its NUL), then the bytes.
    fn string(&mut self, at: u64) -> Result<u64, Bad> {
        let n = u64::from(self.u32(at)?);
        if n > 1 << 16 || at + 4 + n > self.avail {
            return Err(Bad(at));
        }
        Ok(at + 4 + n)
    }

    /// A layer (or, with `channel`, a channel) at `at`.
    fn drawable(&mut self, at: u64, channel: bool) -> Result<(), Bad> {
        let (w, h) = (self.u32(at)?, self.u32(at + 4)?);
        if w == 0 || h == 0 || w > 1 << 19 || h > 1 << 19 {
            return Err(Bad(at));
        }
        let name = if channel { at + 8 } else { at + 12 };
        let props = self.string(name)?;
        let after = self.props(props, false)?;
        let hier = self.ptr(after)?;
        let mut next = after + self.psize();
        if !channel {
            let mask = self.ptr(next)?;
            next += self.psize();
            if mask != 0 {
                self.drawable(mask, true)?;
            }
        }
        self.note(next);
        self.hierarchy(hier)
    }

    fn hierarchy(&mut self, at: u64) -> Result<(), Bad> {
        let (w, h, bpp) = (self.u32(at)?, self.u32(at + 4)?, self.u32(at + 8)?);
        if w == 0 || h == 0 || !(1..=16).contains(&bpp) {
            return Err(Bad(at));
        }
        let (levels, _) = self.ptrs(at + 12)?;
        let first = *levels.first().ok_or(Bad(at))?;
        self.level(first, u64::from(bpp), true)?;
        // The rest are empty levels GIMP writes for compatibility.
        for &l in &levels[1..] {
            self.level(l, u64::from(bpp), false)?;
        }
        Ok(())
    }

    fn level(&mut self, at: u64, bpp: u64, real: bool) -> Result<(), Bad> {
        let (w, h) = (u64::from(self.u32(at)?), u64::from(self.u32(at + 4)?));
        let (tiles, _) = self.ptrs(at + 8)?;
        if !real {
            return if tiles.is_empty() { Ok(()) } else { Err(Bad(at)) };
        }
        let (cols, rows) = (w.div_ceil(TILE), h.div_ceil(TILE));
        if tiles.len() as u64 != cols * rows {
            return Err(Bad(at));
        }
        for (i, &t) in tiles.iter().enumerate() {
            let i = i as u64;
            let tw = (w - (i % cols) * TILE).min(TILE);
            let th = (h - (i / cols) * TILE).min(TILE);
            let pixels = tw * th;
            let next = tiles.get(i as usize + 1).copied();
            let end = match self.compression {
                0 => t + pixels * bpp,
                1 => self.rle(t, pixels, bpp)?,
                _ => self.zlib(t, pixels * bpp, next)?,
            };
            if end > self.avail || next.is_some_and(|n| n != end) {
                return Err(Bad(t));
            }
            self.tiles += 1;
            self.note(end);
        }
        Ok(())
    }

    /// An RLE tile: `bpp` streams of `pixels` bytes each; returns its end.
    fn rle(&self, at: u64, pixels: u64, bpp: u64) -> Result<u64, Bad> {
        let most = ((pixels * bpp) * 129 / 128 + 4 * bpp + 16).min(self.avail - at.min(self.avail));
        let b = self.r.bytes(self.start + at, most as usize).ok_or(Bad(at))?;
        let mut pos = 0usize;
        for _ in 0..bpp {
            let mut left = pixels;
            while left > 0 {
                let op = *b.get(pos).ok_or(Bad(at))?;
                let (count, used) = match op {
                    0..=126 => (u64::from(op) + 1, 2),
                    127 | 128 => {
                        let p = b.get(pos + 1..pos + 3).ok_or(Bad(at))?;
                        let p = u64::from(u16::from_be_bytes([p[0], p[1]]));
                        (p, if op == 127 { 4 } else { 3 + p as usize })
                    }
                    _ => (256 - u64::from(op), 1 + (256 - usize::from(op))),
                };
                if count == 0 || count > left {
                    return Err(Bad(at));
                }
                left -= count;
                pos += used;
                if pos > b.len() {
                    return Err(Bad(at));
                }
            }
        }
        Ok(at + pos as u64)
    }

    /// A zlib tile: inflated to exactly `size` bytes, its Adler-32 checked;
    /// returns its end.
    fn zlib(&self, at: u64, size: u64, next: Option<u64>) -> Result<u64, Bad> {
        let most = next.map_or(self.avail, |n| n.min(self.avail)).saturating_sub(at).min(size * 2 + 1024);
        let b = self.r.bytes(self.start + at, most as usize).ok_or(Bad(at))?;
        let mut d = Box::<DecompressorOxide>::default();
        let mut out = vec![0u8; size as usize + 1];
        let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
            | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
            | inflate_flags::TINFL_FLAG_COMPUTE_ADLER32;
        let (status, used, made) = decompress(&mut d, &b, &mut out, 0, flags);
        if status != TINFLStatus::Done || made as u64 != size {
            return Err(Bad(at));
        }
        Ok(at + used as u64)
    }
}

impl Format for Xcf {
    fn name(&self) -> &'static str {
        "xcf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"g")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"gimp xcf ")
            && (&h[9..14] == b"file\0" || (h[9] == b'v' && h[10..13].iter().all(u8::is_ascii_digit) && h[13] == 0))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 30)?;
        let version: u32 = if &h[9..13] == b"file" { 0 } else { std::str::from_utf8(&h[10..13]).ok()?.parse().ok()? };
        let mut w = Walk { r, start, avail, wide: version >= 11, compression: 0, end: 0, tiles: 0 };
        let base = u32::from_be_bytes(h[22..26].try_into().ok()?);
        if base > 2 {
            return why::not(why::FAILED_VALIDATION);
        }
        let props = if version >= 4 { 30 } else { 26 };
        let walked = (|| -> Result<(), Bad> {
            let after = w.props(props, true)?;
            let (layers, after) = w.ptrs(after)?;
            let (channels, _) = w.ptrs(after)?;
            if layers.is_empty() {
                return Err(Bad(after));
            }
            for l in layers {
                w.drawable(l, false)?;
            }
            for c in channels {
                w.drawable(c, true)?;
            }
            Ok(())
        })();
        match walked {
            Ok(()) => {
                let check = if w.compression == 0 { Check::StructureOk } else { Check::Verified };
                Some(Carved::new(w.end, "xcf", Category::Photo, check))
            }
            Err(Bad(at)) => {
                if w.tiles == 0 && at < 4096 {
                    return why::not(why::FAILED_VALIDATION);
                }
                let len = super::open_end(r, start, w.end.max(at), avail);
                Some(Carved::new(len, "xcf", Category::Photo, Check::DamagedFrom { intact: at }))
            }
        }
    }
}
