//! GIF: blocks and sub-blocks up to the `;` trailer, and every image's LZW
//! data decoded (code lengths only, no pixels) to exactly its pixel count.
//!
//! Block framing follows binal's `gif_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Gif;

const MAX_LEN: u64 = 256 << 20;
const MAX_GIF_BLOCKS: usize = 262_144;
const MAX_SUB_BLOCKS: usize = 1 << 20;

impl Format for Gif {
    fn name(&self) -> &'static str {
        "gif"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"G")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        (&h[..6] == b"GIF87a" || &h[..6] == b"GIF89a") && h[6..10] != [0, 0, 0, 0]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let lsd = r.bytes(start + 6, 7)?;
        let (sw, sh) =
            (u64::from(u16::from_le_bytes([lsd[0], lsd[1]])), u64::from(u16::from_le_bytes([lsd[2], lsd[3]])));
        let mut pos = 13u64;
        if lsd[4] & 0x80 != 0 {
            pos += 3 << ((lsd[4] & 7) + 1);
        }
        let mut images = 0u32;
        let mut blocks = 0usize;
        let mut decoded = true;
        let damaged = |at: u64, images: u32| {
            let c = (images > 0).then(|| Carved::new(at, "gif", Category::Photo, Check::DamagedFrom { intact: at }));
            why::or(c, why::TRUNCATED)
        };
        loop {
            blocks += 1;
            if blocks > MAX_GIF_BLOCKS || pos >= limit {
                return damaged(pos.min(limit), images);
            }
            match r.u8(start + pos)? {
                0x3B => {
                    if images == 0 {
                        return why::not(why::TOO_SMALL);
                    }
                    let check = if decoded { Check::Verified } else { Check::DecodeFailed };
                    return Some(Carved::new(pos + 1, "gif", Category::Photo, check));
                }
                0x21 => {
                    let Some(next_p) = pos.checked_add(2) else { return damaged(pos, images) };
                    let Some(end) = sub_blocks(r, start, next_p, limit, None) else { return damaged(pos, images) };
                    pos = end;
                }
                0x2C => {
                    let Some(d) =
                        r.bytes(start + pos + 1, 9).filter(|_| pos.checked_add(10).is_some_and(|e| e < limit))
                    else {
                        return damaged(pos, images);
                    };
                    let le = |i: usize| u64::from(u16::from_le_bytes([d[i], d[i + 1]]));
                    let (x, y, w, h) = (le(0), le(2), le(4), le(6));
                    let Some(px_count) = w.checked_mul(h) else {
                        return damaged(pos, images);
                    };
                    // Frames lie inside the logical screen (a little slack
                    // for encoders that get it slightly wrong).
                    if w == 0
                        || h == 0
                        || (sw > 0 && x.checked_add(w).is_none_or(|e| e > sw + 16))
                        || (sh > 0 && y.checked_add(h).is_none_or(|e| e > sh + 16))
                    {
                        return damaged(pos, images);
                    }
                    let mut p = pos + 10;
                    if d[8] & 0x80 != 0 {
                        p = p.saturating_add(3 << ((d[8] & 7) + 1));
                    }
                    let Some(min) = r.u8(start + p).filter(|m| (1..=11).contains(m)) else {
                        return damaged(pos, images);
                    };
                    let mut lzw = Lzw::new(min);
                    let Some(end) = sub_blocks(r, start, p + 1, limit, Some(&mut lzw)) else {
                        return damaged(pos, images);
                    };
                    if lzw.bad || lzw.pixels != px_count {
                        decoded = false;
                    }
                    images += 1;
                    pos = end;
                }
                _ => return damaged(pos, images),
            }
        }
    }
}

/// Skip a chain of sub-blocks starting at `p`, feeding the data to `lzw`.
/// Returns the offset after the terminating empty block.
fn sub_blocks(r: &Reader<'_>, start: u64, mut p: u64, limit: u64, mut lzw: Option<&mut Lzw>) -> Option<u64> {
    for _ in 0..MAX_SUB_BLOCKS {
        if p >= limit {
            return None;
        }
        let n = u64::from(r.u8(start.checked_add(p)?)?);
        let next = p.checked_add(1)?.checked_add(n)?;
        if next > limit {
            return None;
        }
        if n == 0 {
            return Some(p + 1);
        }
        if let Some(l) = lzw.as_deref_mut() {
            l.feed(&r.bytes(start.checked_add(p + 1)?, n as usize)?);
        }
        p = next;
    }
    None
}

/// An LZW decoder that tracks only how long each code's string is.
struct Lzw {
    min: u8,
    width: u8,
    next: u16,
    prev: Option<u16>,
    lens: Vec<u32>,
    acc: u32,
    bits: u8,
    pixels: u64,
    done: bool,
    bad: bool,
}

impl Lzw {
    fn new(min: u8) -> Self {
        let mut l = Self {
            min,
            width: 0,
            next: 0,
            prev: None,
            lens: vec![1; 4096],
            acc: 0,
            bits: 0,
            pixels: 0,
            done: false,
            bad: false,
        };
        l.reset();
        l
    }

    fn reset(&mut self) {
        self.width = self.min + 1;
        self.next = (1 << self.min) + 2;
        self.prev = None;
    }

    fn feed(&mut self, data: &[u8]) {
        for &b in data {
            if self.done || self.bad {
                return;
            }
            self.acc |= u32::from(b) << self.bits;
            self.bits += 8;
            while self.bits >= self.width && !self.done && !self.bad {
                let code = (self.acc & ((1 << self.width) - 1)) as u16;
                self.acc >>= self.width;
                self.bits -= self.width;
                self.code(code);
            }
        }
    }

    fn code(&mut self, code: u16) {
        let clear = 1u16 << self.min;
        if code == clear {
            self.reset();
            return;
        }
        if code == clear + 1 {
            self.done = true;
            return;
        }
        let len = match self.prev {
            None if code < clear => 1,
            None => {
                self.bad = true;
                return;
            }
            Some(p) => {
                let len = if code < self.next {
                    self.lens[usize::from(code)]
                } else if code == self.next {
                    self.lens[usize::from(p)] + 1
                } else {
                    self.bad = true;
                    return;
                };
                if self.next < 4096 {
                    self.lens[usize::from(self.next)] = self.lens[usize::from(p)] + 1;
                    self.next += 1;
                    if self.next == 1 << self.width && self.width < 12 {
                        self.width += 1;
                    }
                }
                len
            }
        };
        self.pixels = self.pixels.saturating_add(u64::from(len));
        self.prev = Some(code);
    }
}
