//! Windows bitmaps (BMP/DIB): the file header's size agrees with the pixel
//! array the info header describes (rows padded to 4 bytes), or, for RLE
//! compression, with an RLE stream that runs exactly to its end-of-bitmap
//! code. Pixels can be any bytes, so another file's header at a block
//! boundary inside them is where the picture was overwritten.
//!
//! Header checks follow binal's `bmp_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Bmp;

const MAX_LEN: u64 = 512 << 20;

impl Format for Bmp {
    fn name(&self) -> &'static str {
        "bmp"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"B")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let le32 = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        &h[..2] == b"BM"
            && le32(6) == 0
            && matches!(le32(14), 12 | 40 | 52 | 56 | 64 | 108 | 124)
            && (14 + le32(14)..1 << 20).contains(&le32(10))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 14 + 124.min(avail.saturating_sub(14) as usize))?;
        let le32 = |o: usize| h.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let le16 = |o: usize| h.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let file_size = u64::from(le32(2)?);
        let data = u64::from(le32(10)?);
        let dib = le32(14)?;
        let (w, ht, planes, bpp, comp, image_size) = if dib == 12 {
            (u64::from(le16(18)?), u64::from(le16(20)?), le16(22)?, le16(24)?, 0, 0)
        } else {
            let height = le32(22)? as i32;
            (u64::from(le32(18)?), u64::from(height.unsigned_abs()), le16(26)?, le16(28)?, le32(30)?, le32(34)?)
        };
        if planes != 1
            || w == 0
            || ht == 0
            || w > 1 << 16
            || ht > 1 << 16
            || !matches!(bpp, 1 | 2 | 4 | 8 | 16 | 24 | 32)
        {
            return why::not(why::FAILED_VALIDATION);
        }
        let pixels_end = match comp {
            // Uncompressed, or bit fields over uncompressed pixels.
            0 | 3 | 6 => data + (w * u64::from(bpp)).div_ceil(32) * 4 * ht,
            // RLE8 and RLE4.
            1 if bpp == 8 => data + rle_len(r, start + data, image_size, false, avail.checked_sub(data)?)?,
            2 if bpp == 4 => data + rle_len(r, start + data, image_size, true, avail.checked_sub(data)?)?,
            // JPEG or PNG inside: only the recorded sizes to go on.
            4 | 5 if image_size > 0 => data + u64::from(image_size),
            _ => return why::not(why::FAILED_VALIDATION),
        };
        // A V5 header may put a colour profile after the pixels.
        let mut end = pixels_end;
        if dib == 124 {
            let (off, size) = (u64::from(le32(14 + 112)?), u64::from(le32(14 + 116)?));
            if size > 0 && off > 0 {
                end = end.max(14 + off + size);
            }
        }
        // Writers pad the file a little or leave the size at zero.
        if file_size != 0 && !(end..=end + 4).contains(&file_size) {
            return why::not(why::FAILED_VALIDATION);
        }
        let len = if file_size != 0 { file_size } else { end };
        if len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "bmp", Category::Photo, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + data, start + len) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(len, "bmp", Category::Photo, check))
    }
}

/// The length of an RLE8/RLE4 stream up to and including its end-of-bitmap
/// code, which must come within `image_size` (when set) and `limit`.
fn rle_len(r: &Reader<'_>, at: u64, image_size: u32, four: bool, limit: u64) -> Option<u64> {
    let limit = if image_size > 0 { limit.min(u64::from(image_size)) } else { limit };
    let buf = r.bytes(at, limit.min(64 << 20) as usize)?;
    let mut p = 0usize;
    while p + 1 < buf.len() {
        let (n, v) = (buf[p], buf[p + 1]);
        p += 2;
        if n > 0 {
            continue;
        }
        match v {
            0 => {}
            1 => return Some(p as u64),
            2 => p += 2,
            n => {
                let bytes = if four { usize::from(n).div_ceil(2) } else { usize::from(n) };
                p += bytes + (bytes & 1);
            }
        }
    }
    None
}
