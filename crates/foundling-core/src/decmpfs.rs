//! macOS file compression ("decmpfs"), as HFS+ and APFS store it.
//!
//! A compressed file has the `UF_COMPRESSED` flag, an empty data fork and a
//! `com.apple.decmpfs` extended attribute. The attribute starts with a
//! 16-byte header (magic `fpmc`, compression type, uncompressed size, all
//! little-endian). Small files keep their compressed bytes in the attribute
//! right after the header; larger ones keep them in the resource fork, in
//! blocks of 64 KiB of output each.
//!
//! | type | where | how |
//! |---|---|---|
//! | 1 | attribute | stored as is |
//! | 9 | attribute | stored as is after a `0xCC` byte |
//! | 3 | attribute | zlib, or as is after a `0xFF` byte |
//! | 4 | resource fork | zlib blocks behind a resource-fork block table |
//! | 7 | attribute | LZVN, or as is after a `0x06` byte |
//! | 8 | resource fork | LZVN blocks behind a table of offsets |
//!
//! LZFSE (11, 12) and LZBITMAP (13, 14) aren't decoded: readers mark those
//! files [`crate::Evidence::Unsupported`] with [`unsupported_reason`].

use std::ops::Range;

/// The extended attribute holding the header (and small files' data).
pub const XATTR_NAME: &str = "com.apple.decmpfs";
/// APFS keeps a file's resource fork as this extended attribute.
pub const RESOURCE_FORK_XATTR: &str = "com.apple.ResourceFork";
/// `UF_COMPRESSED` in a file's BSD flags.
pub const UF_COMPRESSED: u32 = 0x20;
/// Size of the attribute's header.
pub const HEADER_LEN: usize = 16;
/// Each block of a resource-fork stream decodes to this many bytes (the
/// last one to fewer).
pub const BLOCK: u64 = 64 << 10;
/// More blocks than this is damage (a 256 GiB file).
const MAX_BLOCKS: u64 = 1 << 22;

/// The `com.apple.decmpfs` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub compression_type: u32,
    pub uncompressed_size: u64,
}

/// Parse the attribute's header (`fpmc`, type, size).
pub fn parse_header(b: &[u8]) -> Option<Header> {
    if b.len() < HEADER_LEN || &b[0..4] != b"fpmc" {
        return None;
    }
    let compression_type = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let mut s = [0u8; 8];
    s.copy_from_slice(&b[8..16]);
    Some(Header { compression_type, uncompressed_size: u64::from_le_bytes(s) })
}

/// Whether the compressed bytes live in the resource fork (rather than in
/// the attribute after its header).
pub fn in_resource_fork(compression_type: u32) -> bool {
    matches!(compression_type, 4 | 8 | 10 | 12 | 14)
}

/// Whether [`crate::read_at`] can decode this type.
pub fn is_supported(compression_type: u32) -> bool {
    matches!(compression_type, 1 | 3 | 4 | 7 | 8 | 9)
}

/// Why a type can't be restored, in plain words.
pub fn unsupported_reason(compression_type: u32) -> String {
    match compression_type {
        11 | 12 => "compressed by macOS with LZFSE, which Foundling can't decompress yet".into(),
        13 | 14 => "compressed by macOS with LZBITMAP, which Foundling can't decompress yet".into(),
        t => format!("compressed by macOS in a way Foundling doesn't know (type {t})"),
    }
}

/// Why decoding stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The stream doesn't make sense (damaged, or overwritten).
    Corrupt,
}

/// The compressed stream of one file: where each block's bytes are in the
/// stream, and how many output bytes each block makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// `(stream range, output length)` per block, in order.
    pub blocks: Vec<(Range<u64>, u64)>,
}

/// The block table at the start of a resource-fork stream (`head` is its
/// first bytes, at least enough to hold the table, else `None`), for a file
/// of `size` bytes. `stream_len` is how long the stream is.
///
/// Returns `Err(n)` when `head` is too short and `n` bytes are needed.
pub fn resource_layout(
    compression_type: u32,
    head: &[u8],
    size: u64,
    stream_len: u64,
) -> Result<Option<Layout>, usize> {
    let nblocks = size.div_ceil(BLOCK);
    if nblocks > MAX_BLOCKS {
        return Ok(None);
    }
    let out_len = |i: u64| (size - i * BLOCK).min(BLOCK);
    let le32 = |o: usize| head.get(o..o + 4).map(|s| u64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])));
    let be32 = |o: usize| head.get(o..o + 4).map(|s| u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])));
    let mut blocks = Vec::with_capacity(nblocks as usize);
    match compression_type {
        4 => {
            // A classic resource fork: the data starts where its header says
            // (0x100), with a 4-byte length, then the block table: a count,
            // then (offset, length) pairs relative to the table.
            let Some(data_off) = be32(0) else { return Err(16) };
            let table = data_off.saturating_add(4);
            let need = table.saturating_add(4 + 8 * nblocks);
            if need > stream_len {
                return Ok(None);
            }
            if (head.len() as u64) < need {
                return Err(need as usize);
            }
            let t = table as usize;
            let Some(count) = le32(t) else { return Ok(None) };
            if count != nblocks {
                return Ok(None);
            }
            for i in 0..nblocks {
                let e = t + 4 + 8 * i as usize;
                let (Some(off), Some(len)) = (le32(e), le32(e + 4)) else { return Ok(None) };
                let start = table + off;
                let end = start.saturating_add(len);
                if end > stream_len || len == 0 {
                    return Ok(None);
                }
                blocks.push((start..end, out_len(i)));
            }
        }
        8 => {
            // A table of nblocks + 1 offsets from the start of the stream:
            // block i is offsets[i]..offsets[i + 1]. The first offset is the
            // table's own size.
            let need = 4 * (nblocks + 1);
            if need > stream_len {
                return Ok(None);
            }
            if (head.len() as u64) < need {
                return Err(need as usize);
            }
            if le32(0) != Some(need) {
                return Ok(None);
            }
            for i in 0..nblocks {
                let i = i as usize;
                let (Some(a), Some(b)) = (le32(4 * i), le32(4 * i + 4)) else { return Ok(None) };
                if b <= a || b > stream_len {
                    return Ok(None);
                }
                blocks.push((a..b, out_len(i as u64)));
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(Layout { blocks }))
}

/// Decode one block (or the whole attribute payload, for the types kept in
/// the attribute) of `compression_type` into `out`, which is exactly as
/// long as the block's output.
pub fn decode_block(compression_type: u32, input: &[u8], out: &mut [u8]) -> Result<(), DecodeError> {
    out.fill(0);
    match compression_type {
        1 => copy_exact(input, out),
        // As stored by macOS 26 (seen in binal's authentic capture of a
        // Tahoe `com.apple.decmpfs` attribute): a 0xCC marker, then the bytes.
        9 => match input.split_first() {
            Some((0xCC, rest)) => copy_exact(rest, out),
            _ => Err(DecodeError::Corrupt),
        },
        3 | 4 => {
            if input.first().is_some_and(|b| b & 0x0F == 0x0F) {
                return copy_exact(&input[1..], out);
            }
            let got = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(input, out.len())
                .map_err(|_| DecodeError::Corrupt)?;
            if got.len() != out.len() {
                return Err(DecodeError::Corrupt);
            }
            out.copy_from_slice(&got);
            Ok(())
        }
        7 | 8 => {
            if input.first() == Some(&0x06) {
                return copy_exact(&input[1..], out);
            }
            let n = lzvn_decode(input, out)?;
            if n != out.len() { Err(DecodeError::Corrupt) } else { Ok(()) }
        }
        _ => Err(DecodeError::Corrupt),
    }
}

fn copy_exact(input: &[u8], out: &mut [u8]) -> Result<(), DecodeError> {
    let src = input.get(..out.len()).ok_or(DecodeError::Corrupt)?;
    out.copy_from_slice(src);
    Ok(())
}

/// Decode an LZVN stream into `out`. Returns how many bytes were written
/// when the end-of-stream opcode was reached (or `out` filled up).
///
/// Each opcode copies up to a few literal bytes that follow it, then a
/// match: bytes from `distance` back in the output. The opcode families:
///
/// | bits | name | literals | match | distance |
/// |---|---|---|---|---|
/// | `LLMMMDDD D8` | small distance | L | M+3 | D (11 bits) |
/// | `101LLMMM DDDDDDMM D8` | medium distance | L | M+3 (5 bits) | 14 bits |
/// | `LLMMM111 D16` | large distance | L | M+3 | 16 bits |
/// | `LLMMM110` | previous distance | L | M+3 | previous |
/// | `1111MMMM` / `11110000 M8` | match only | 0 | M / M+16 | previous |
/// | `1110LLLL` / `11100000 L8` | literals only | L / L+16 | 0 | |
///
/// `0x06` ends the stream, `0x0E` and `0x16` do nothing, and `0x1E`–`0x3E`
/// (step 8) and `0x70`–`0x7F` are invalid.
pub fn lzvn_decode(input: &[u8], out: &mut [u8]) -> Result<usize, DecodeError> {
    let mut ip = 0usize;
    let mut op = 0usize;
    let mut dist = 0usize;
    let byte = |i: usize| input.get(i).copied().ok_or(DecodeError::Corrupt);
    loop {
        if op == out.len() {
            // Everything asked for is there; an end marker may follow.
            return Ok(op);
        }
        let c = byte(ip)?;
        let (lits, mlen, hdr): (usize, usize, usize);
        match c {
            0x06 => return Ok(op),
            0x0E | 0x16 => {
                ip += 1;
                continue;
            }
            0x1E | 0x26 | 0x2E | 0x36 | 0x3E | 0x70..=0x7F => return Err(DecodeError::Corrupt),
            0xA0..=0xBF => {
                let b1 = usize::from(byte(ip + 1)?);
                let b2 = usize::from(byte(ip + 2)?);
                lits = usize::from((c >> 3) & 3);
                mlen = ((usize::from(c & 7) << 2) | (b1 & 3)) + 3;
                dist = (b2 << 6) | (b1 >> 2);
                hdr = 3;
            }
            0xE0 => {
                lits = usize::from(byte(ip + 1)?) + 16;
                mlen = 0;
                hdr = 2;
            }
            0xE1..=0xEF => {
                lits = usize::from(c & 0x0F);
                mlen = 0;
                hdr = 1;
            }
            0xF0 => {
                lits = 0;
                mlen = usize::from(byte(ip + 1)?) + 16;
                hdr = 2;
            }
            0xF1..=0xFF => {
                lits = 0;
                mlen = usize::from(c & 0x0F);
                hdr = 1;
            }
            _ => {
                lits = usize::from(c >> 6);
                mlen = usize::from((c >> 3) & 7) + 3;
                match c & 7 {
                    6 => hdr = 1,
                    7 => {
                        dist = usize::from(u16::from_le_bytes([byte(ip + 1)?, byte(ip + 2)?]));
                        hdr = 3;
                    }
                    d => {
                        dist = (usize::from(d) << 8) | usize::from(byte(ip + 1)?);
                        hdr = 2;
                    }
                }
            }
        }
        ip += hdr;
        // Literals.
        let src = input.get(ip..ip + lits).ok_or(DecodeError::Corrupt)?;
        let room = out.len() - op;
        let n = lits.min(room);
        out[op..op + n].copy_from_slice(&src[..n]);
        op += n;
        ip += lits;
        if n < lits {
            return Ok(op);
        }
        // Match.
        if mlen > 0 {
            if dist == 0 || dist > op {
                return Err(DecodeError::Corrupt);
            }
            let n = mlen.min(out.len() - op);
            for k in 0..n {
                out[op + k] = out[op + k - dist];
            }
            op += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lzvn_opcodes() {
        // Three literals; one literal and a match of 3 at distance 4
        // (small distance); a match of 2 at the same distance; the end.
        let s = [0xE3, b'a', b'b', b'c', 0x40, 0x04, b'd', 0xF2, 0x06, 0, 0, 0, 0, 0, 0, 0];
        let mut out = [0u8; 9];
        assert_eq!(lzvn_decode(&s, &mut out), Ok(9));
        assert_eq!(&out, b"abcdabcda");
        // Large distance and previous distance forms.
        let s = [0xE2, b'x', b'y', 0b00_000_111, 2, 0, 0b01_001_110, b'z', 0x06];
        let mut out = [0u8; 2 + 3 + 1 + 4];
        assert_eq!(lzvn_decode(&s, &mut out), Ok(10));
        assert_eq!(&out, b"xyxyxzxzxz");
    }

    #[test]
    fn lzvn_rejects_bad_distance() {
        let mut out = [0u8; 8];
        assert!(lzvn_decode(&[0x00, 0x05, 0x06], &mut out).is_err());
        assert!(lzvn_decode(&[0x70], &mut out).is_err());
    }

    #[test]
    fn type_9_has_a_marker() {
        let mut out = [0u8; 3];
        assert_eq!(decode_block(9, &[0xCC, 1, 2, 3], &mut out), Ok(()));
        assert_eq!(out, [1, 2, 3]);
        assert!(decode_block(9, &[1, 2, 3], &mut out).is_err());
        assert_eq!(decode_block(1, &[4, 5, 6], &mut out), Ok(()));
        assert_eq!(out, [4, 5, 6]);
    }

    #[test]
    fn header() {
        let mut h = b"fpmc".to_vec();
        h.extend(8u32.to_le_bytes());
        h.extend(70_000u64.to_le_bytes());
        assert_eq!(parse_header(&h), Some(Header { compression_type: 8, uncompressed_size: 70_000 }));
        assert!(in_resource_fork(8) && !in_resource_fork(7));
    }
}
