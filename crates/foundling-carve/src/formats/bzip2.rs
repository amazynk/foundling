//! bzip2 (`.bz2`; one that decodes to a tar archive is named `.tar.bz2`).
//!
//! A bzip2 stream is `BZh` and a block size, then compressed blocks, each
//! starting with a 48-bit marker (π) and the CRC of its content, then an
//! end marker (√π) and a CRC combined from every block's. The markers are
//! bit-aligned, not byte-aligned.
//!
//! Every block is decoded (see [`crate::decomp`]) and its CRC checked,
//! then the combined CRC: that gives the exact end and a verified file.
//! Streams joined end to end (`pbzip2`, `lbzip2`) are followed. A block
//! that fails to decode or whose CRC doesn't match is damaged from its
//! start (the end of the last block that checked out).
//!
//! A file that can't be decoded here (more than [`MAX_OUT`] bytes, or an
//! old "randomised" block) is judged by its framing alone, as before the
//! decoder: the markers are looked for bit by bit, and the stream is whole
//! when its end marker's combined CRC equals the one worked out from the
//! blocks found (a missing or extra block changes it), and no block is
//! longer than the block size allows. Inside the compressed data, another
//! file's header at a block boundary is where it was overwritten (a block
//! of zeros isn't: bzip2 output can hold one). The same walk gives the
//! length of a damaged file.
//!
//! Stream layout follows binal's `compression/bzip2_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::{GRID, damage_in, name_tar, open_end};
use crate::decomp::{self, Head, Input, Limits};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Bzip2;

const BLOCK: u64 = 0x3141_5926_5359;
const END: u64 = 0x1772_4538_5090;
const MASK48: u64 = (1 << 48) - 1;
const MAX_LEN: u64 = 16 << 30;
/// The most bytes decoded from one file; past that, the framing alone.
pub(crate) const MAX_OUT: u64 = 4 << 30;

/// The next block or end marker at or after bit `from`, before byte
/// `limit`: (bit offset of the marker, whether it's the end marker).
fn next_marker(r: &Reader<'_>, start: u64, from: u64, limit: u64, max_bytes: u64) -> Option<(u64, bool)> {
    const CHUNK: u64 = 256 * 1024;
    let first = from / 8;
    let stop = limit.min(first + max_bytes);
    let mut window = 0u64;
    let mut pos = first;
    while pos < stop {
        let n = CHUNK.min(stop - pos);
        let buf = r.bytes(start + pos, n as usize)?;
        for (i, &b) in buf.iter().enumerate() {
            window = (window << 8) | u64::from(b);
            let byte_end = (pos + i as u64 + 1) * 8;
            for k in (0..8).rev() {
                let m = (window >> k) & MASK48;
                if m == BLOCK || m == END {
                    let at = byte_end - k - 48;
                    if at >= from && byte_end >= 48 + k + first * 8 {
                        return Some((at, m == END));
                    }
                }
            }
        }
        pos += n;
    }
    None
}

/// 32 bits starting at bit `at`.
fn bits32(r: &Reader<'_>, start: u64, at: u64) -> Option<u32> {
    let first = start + at / 8;
    let n = if at % 8 == 0 { 4 } else { 5 };
    let mut b = [0u8; 5];
    b[..n].copy_from_slice(&r.bytes(first, n)?);
    let v = u64::from_be_bytes([0, 0, 0, b[0], b[1], b[2], b[3], b[4]]);
    Some((v >> (8 - at % 8)) as u32)
}

impl Format for Bzip2 {
    fn name(&self) -> &'static str {
        "bzip2"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"B")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The first block starts on a byte boundary right after the header.
        &h[..3] == b"BZh" && (b'1'..=b'9').contains(&h[3]) && h[4..10] == BLOCK.to_be_bytes()[2..]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut inp = Input::reader(r, start, start + limit);
        let mut budget = MAX_OUT;
        let mut good = start;
        let mut head = Head::default();
        loop {
            let stream = inp.pos();
            let lim = Limits { max_out: budget, ..Limits::default() };
            match decomp::bzip2::stream(&mut inp, &mut head, &lim, &mut good) {
                Ok(n) => budget -= n,
                Err(stop) if stop.is_damage() => {
                    // Known good up to the last block that checked out; the
                    // length from the framing.
                    let intact = (good - start) / GRID * GRID;
                    let checked_some = good > stream + 4 || stream > start;
                    return match structure(r, start) {
                        Some(c) => Some(Carved::new(c.len, "bz2", Category::Archive, Check::DamagedFrom { intact })),
                        // A block decoded and checked: it is bzip2.
                        None if checked_some => {
                            let len = open_end(r, start, good - start, limit);
                            Some(Carved::new(len, "bz2", Category::Archive, Check::DamagedFrom { intact }))
                        }
                        None => None,
                    };
                }
                // Too big, or randomised: the framing alone.
                Err(_) => return structure(r, start),
            }
            // Another stream may follow at once.
            let end = inp.pos();
            match r.array::<32>(end).filter(|_| end + 32 <= start + limit) {
                Some(h) if self.matches(&h) => {}
                _ => break,
            }
        }
        let mut c = Carved::new(inp.pos() - start, "bz2", Category::Archive, Check::Verified);
        name_tar(&mut c, &head.0, "tar.bz2");
        Some(c)
    }
}

/// The stream's end found from its framing alone (without decoding).
fn structure(r: &Reader<'_>, start: u64) -> Option<Carved> {
    let limit = (r.len() - start).min(MAX_LEN);
    let mut stream = 0u64;
    loop {
        let level = u64::from(r.u8(start + stream + 3)?.checked_sub(b'0')?);
        // A block of 100k×level bytes compresses to at most about that
        // much again, and a little.
        let max_block = level * 100_000 * 5 / 4 + 1024;
        let mut bit = (stream + 4) * 8;
        let mut combined = 0u32;
        // Damaged: the length is guessed from `at`, and it's known good up
        // to `intact`.
        let damaged = |at: u64, intact: u64| {
            let at = at.min(limit);
            let len = open_end(r, start, at, limit);
            Some(Carved::new(len, "bz2", Category::Archive, Check::DamagedFrom { intact: intact / GRID * GRID }))
        };
        let mut blocks = 0u32;
        let end = loop {
            let Some((at, is_end)) = next_marker(r, start, bit, limit, max_block) else {
                // No marker: the source ended first (cut off), or the data
                // was overwritten. Header and noise isn't a file.
                if stream == 0 && blocks <= 1 && bit / 8 + max_block <= limit {
                    return why::not(why::FAILED_VALIDATION);
                }
                return damaged(bit / 8, bit / 8);
            };
            if at != bit && at - bit < 48 + 32 + 8 {
                return damaged(bit / 8, bit / 8);
            }
            let crc = bits32(r, start, at + 48)?;
            if is_end {
                if crc != combined {
                    // A block went missing (or one too many was found).
                    return damaged(at / 8, stream);
                }
                break (at + 48 + 32).div_ceil(8);
            }
            blocks += 1;
            combined = combined.rotate_left(1) ^ crc;
            bit = at + 48 + 32 + 1;
        };
        let (a, b) = (start + stream + 10, start + end);
        if let Some(x) = damage_in(r, a, b, false) {
            return damaged(end, x - start);
        }
        stream = end;
        // Another stream may follow at once.
        let next = r.bytes(start + stream, 32).and_then(|h| <[u8; 32]>::try_from(h).ok());
        if !next.is_some_and(|h| Bzip2.matches(&h)) || stream >= limit {
            break;
        }
    }
    Some(Carved::new(stream, "bz2", Category::Archive, Check::StructureOk))
}
