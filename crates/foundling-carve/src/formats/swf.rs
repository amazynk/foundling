//! Flash movies (`.swf`): a header with the movie's uncompressed length,
//! then (zlib-compressed for `CWS`) a frame rectangle and tags up to the
//! End tag, which must land exactly on that length. A compressed movie is
//! decoded to find where its compressed data ends: `CWS` inflated (zlib,
//! with its Adler-32), `ZWS` (Flash 11 on) with the crate's LZMA decoder.
//! A `ZWS` header records the compressed length too, and the LZMA data
//! must end exactly there (some encoders count the 5 property bytes in
//! it, some don't: either is taken).
//!
//! Header and tag layout follow binal's `swf_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

use crate::decomp::{Input, Keep, Limits, lzma};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Swf;

const MAX_LEN: u64 = 64 << 20;

impl Format for Swf {
    fn name(&self) -> &'static str {
        "swf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"FCZ")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        matches!(&h[..3], b"FWS" | b"CWS" | b"ZWS") && (1..=50).contains(&h[3]) && (21..1 << 26).contains(&len)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let len = u64::from(r.u32le(start + 4)?);
        let kind = r.u8(start)?;
        let compressed = kind != b'F';
        let (body, end) = if kind == b'C' {
            inflate(r, start + 8, avail.saturating_sub(8).min(MAX_LEN), len - 8)?
        } else if kind == b'Z' {
            match unlzma(r, start, avail.min(MAX_LEN), len - 8) {
                Ok(v) => v,
                Err(Some(intact)) => {
                    // Decoding failed part-way: a movie, cut off or
                    // overwritten there.
                    let clen = u64::from(r.u32le(start + 8)?);
                    let end = (17 + clen).min(avail);
                    return Some(Carved::new(end, "swf", Category::Video, Check::DamagedFrom { intact }));
                }
                Err(None) => return why::not(why::FAILED_VALIDATION),
            }
        } else {
            if len > avail {
                return Some(Carved::new(avail, "swf", Category::Video, Check::DamagedFrom { intact: avail }));
            }
            (r.bytes(start + 8, (len - 8) as usize)?, len)
        };
        if !tags_end_exactly(&body) {
            return why::not(why::FAILED_VALIDATION);
        }
        let check = if compressed { Check::Verified } else { Check::StructureOk };
        Some(Carved::new(end, "swf", Category::Video, check))
    }
}

/// Whether the movie body (after the 8-byte header) is a frame rectangle,
/// rate and count, then tags whose End tag finishes exactly at its end.
fn tags_end_exactly(b: &[u8]) -> bool {
    let Some(&first) = b.first() else { return false };
    let nbits = usize::from(first >> 3);
    let mut p = (5 + 4 * nbits).div_ceil(8) + 4;
    let mut tags = 0u32;
    while p + 2 <= b.len() {
        let v = u16::from_le_bytes([b[p], b[p + 1]]);
        p += 2;
        let mut len = usize::from(v & 0x3F);
        if len == 0x3F {
            let Some(l) = b.get(p..p + 4) else { return false };
            len = u32::from_le_bytes([l[0], l[1], l[2], l[3]]) as usize;
            p += 4;
        }
        if v >> 6 == 0 {
            return len == 0 && p == b.len() && tags > 0;
        }
        p = p.saturating_add(len);
        tags += 1;
    }
    false
}

/// Decode a `ZWS` movie's LZMA data (after its 17-byte header) to
/// exactly `want` bytes: the bytes and the file's end. `Err(Some(at))`:
/// it decodes well for a good part, then fails (damaged from `at`);
/// `Err(None)`: not a movie.
fn unlzma(r: &Reader<'_>, start: u64, avail: u64, want: u64) -> Result<(Vec<u8>, u64), Option<u64>> {
    let h = r.bytes(start + 8, 9).ok_or(None)?;
    let clen = u64::from(u32::from_le_bytes([h[0], h[1], h[2], h[3]]));
    let props = lzma::Props::parse(&h[4..9]).ok_or(None)?;
    let mut inp = Input::reader(r, start + 17, start + avail);
    let mut keep = Keep { data: Vec::new(), max: usize::try_from(want).map_err(|_| None)?.saturating_add(1) };
    let lim = Limits { max_out: want.saturating_add(1), ..Limits::default() };
    let res = lzma::decode(&mut inp, props, Some(want), true, &mut keep, &lim);
    let end = inp.pos() - start;
    match res {
        Ok(n) if n == want && (end == 17 + clen || end == 12 + clen) => Ok((keep.data, end)),
        // A good start (the frame rectangle and more than a few KiB):
        // a damaged movie, from where decoding stopped.
        Err(s) if s.is_damage() && keep.data.len() >= 4096 && tags_start(&keep.data) => Err(Some(end / 512 * 512)),
        _ => Err(None),
    }
}

/// Whether a movie body starts with a frame rectangle and one tag.
fn tags_start(b: &[u8]) -> bool {
    let Some(&first) = b.first() else { return false };
    let nbits = usize::from(first >> 3);
    let p = (5 + 4 * nbits).div_ceil(8) + 4;
    b.get(p..p + 2).is_some_and(|t| u16::from_le_bytes([t[0], t[1]]) >> 6 != 0)
}

/// Inflate the zlib stream at `at` to exactly `want` bytes: the bytes, and
/// where the stream ended (relative to the file start).
fn inflate(r: &Reader<'_>, at: u64, avail: u64, want: u64) -> Option<(Vec<u8>, u64)> {
    let mut d = DecompressorOxide::new();
    let mut out = vec![0u8; want as usize + 1];
    let (mut out_pos, mut in_pos) = (0usize, 0u64);
    const CHUNK: u64 = 1 << 20;
    loop {
        let n = CHUNK.min(avail - in_pos);
        let input = r.bytes(at + in_pos, n as usize)?;
        let more = in_pos + n < avail;
        let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
            | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF
            | if more { inflate_flags::TINFL_FLAG_HAS_MORE_INPUT } else { 0 };
        let (status, used, written) = decompress(&mut d, &input, &mut out, out_pos, flags);
        in_pos += used as u64;
        out_pos += written;
        match status {
            TINFLStatus::Done if out_pos as u64 == want => {
                out.truncate(out_pos);
                return Some((out, 8 + in_pos));
            }
            TINFLStatus::NeedsMoreInput if more => {}
            _ => return why::not(why::FAILED_VALIDATION),
        }
    }
}
