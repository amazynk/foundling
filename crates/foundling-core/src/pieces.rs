//! Files stored as a list of pieces, some of them compressed (Linux's Btrfs
//! with `compress=zlib`, `compress=zstd` or `compress=lzo`).
//!
//! Each piece is a stretch of the file. Its bytes are stored in one place
//! on the volume (one or more extents, in order), either as they are or as
//! one compressed stream. A compressed stream decodes to `decoded_len`
//! bytes, of which the piece is the `len` bytes from `skip` on (a file can
//! use part of a compressed extent, after it was partly overwritten or
//! cloned). Stretches no piece covers are zeros (sparse holes).
//!
//! See [`crate::Evidence::Pieces`]; [`crate::read_at`] and
//! [`crate::restore_to`] decode them.

use std::io::Read;
use std::ops::Range;

use foundling_block::{BlockSource, read_tolerant};
use serde::{Deserialize, Serialize};

use crate::Extent;

/// How a piece's stored bytes become the file's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    /// Stored as they are.
    Plain,
    /// One zlib stream (Btrfs compression type 1).
    Zlib,
    /// One Zstandard frame (Btrfs compression type 3).
    Zstd,
    /// LZO1X segments in Btrfs's framing (compression type 2), each one
    /// decoding to at most a `sector` (the file system's sector size); see
    /// [`crate::lzo::decompress_btrfs`].
    Lzo { sector: u32 },
}

/// One stretch of a file (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Piece {
    /// Where in the file the piece starts.
    pub file_offset: u64,
    /// How many of the file's bytes it holds.
    pub len: u64,
    pub codec: Codec,
    /// Where its stored bytes are on the volume, in order.
    pub stored: Vec<Extent>,
    /// How far into the decoded bytes the piece starts.
    pub skip: u64,
    /// How many bytes the stored stream decodes to (for [`Codec::Plain`],
    /// the stored length).
    pub decoded_len: u64,
}

/// More decoded or stored bytes than this in one piece is damage: Btrfs
/// compresses at most 128 KiB at a time, and plain pieces are read in
/// slices.
pub const MAX_DECODED: u64 = 4 << 20;

/// Fill `buf` with file bytes `off..off + buf.len()` (clipped to `end`,
/// the end of the valid data). Returns the file ranges that couldn't be
/// read or decoded; they are zeros in `buf`.
pub(crate) fn read_pieces(
    volume: &dyn BlockSource,
    pieces: &[Piece],
    off: u64,
    end: u64,
    buf: &mut [u8],
    missing: &mut Vec<Range<u64>>,
) {
    // Holes between pieces are zeros.
    buf.fill(0);
    for p in pieces {
        let p_end = p.file_offset.saturating_add(p.len);
        if p_end <= off || p.file_offset >= end {
            continue;
        }
        let (lo, hi) = (p.file_offset.max(off), p_end.min(end));
        let out = &mut buf[(lo - off) as usize..(hi - off) as usize];
        let from = lo - p.file_offset;
        match p.codec {
            Codec::Plain => read_plain(volume, p, from, out, lo, missing),
            Codec::Zlib | Codec::Zstd | Codec::Lzo { .. } => match decode(volume, p) {
                Some(d) => {
                    let start = p.skip.saturating_add(from);
                    let avail = d.get(start.min(d.len() as u64) as usize..).unwrap_or(&[]);
                    let n = avail.len().min(out.len());
                    out[..n].copy_from_slice(&avail[..n]);
                    if n < out.len() {
                        out[n..].fill(0);
                        missing.push(lo + n as u64..hi);
                    }
                }
                None => {
                    out.fill(0);
                    missing.push(lo..hi);
                }
            },
        }
    }
}

/// Plain piece bytes from `from` (relative to the piece) into `out`.
fn read_plain(
    volume: &dyn BlockSource,
    p: &Piece,
    from: u64,
    out: &mut [u8],
    file_at: u64,
    missing: &mut Vec<Range<u64>>,
) {
    let mut pos = 0u64; // within the stored bytes
    let start = p.skip.saturating_add(from);
    let want = out.len() as u64;
    let mut filled = 0u64;
    for e in &p.stored {
        if filled >= want {
            break;
        }
        let e_end = pos.saturating_add(e.len);
        if e_end > start.saturating_add(filled) {
            let in_e = start.saturating_add(filled) - pos;
            let n = (e.len - in_e).min(want - filled);
            let dst = &mut out[filled as usize..(filled + n) as usize];
            let disk = e.offset.saturating_add(in_e);
            let rep = read_tolerant(volume, disk, dst);
            for m in rep.missing {
                missing.push(file_at + filled + (m.start - disk)..file_at + filled + (m.end - disk));
            }
            filled += n;
        }
        pos = e_end;
    }
    if filled < want {
        out[filled as usize..].fill(0);
        missing.push(file_at + filled..file_at + want);
    }
}

/// A compressed piece's whole decoded stream, or `None` if it can't be
/// read or decoded.
fn decode(volume: &dyn BlockSource, p: &Piece) -> Option<Vec<u8>> {
    let stored: u64 = p.stored.iter().try_fold(0u64, |a, e| a.checked_add(e.len))?;
    if stored > MAX_DECODED || p.decoded_len > MAX_DECODED || stored == 0 {
        return None;
    }
    let mut input = vec![0u8; stored as usize];
    let mut at = 0usize;
    for e in &p.stored {
        let dst = &mut input[at..at + e.len as usize];
        if !read_tolerant(volume, e.offset, dst).is_complete() {
            return None;
        }
        at += e.len as usize;
    }
    let limit = p.decoded_len as usize;
    match p.codec {
        Codec::Plain => Some(input),
        Codec::Zlib => inflate(&input, limit),
        Codec::Zstd => unzstd(&input, limit),
        Codec::Lzo { sector } => unlzo(&input, sector, limit),
    }
}

/// A zlib stream (the stored extent is padded to whole sectors after it).
/// Like Linux, the 2-byte header is skipped and the deflate data inflated
/// as is.
fn inflate(input: &[u8], limit: usize) -> Option<Vec<u8>> {
    let (&h0, rest) = input.split_first()?;
    let (&h1, body) = rest.split_first()?;
    let header_ok = h0 & 0x0f == 8 && h1 & 0x20 == 0 && ((u16::from(h0) << 8) | u16::from(h1)) % 31 == 0;
    if !header_ok {
        return None;
    }
    match miniz_oxide::inflate::decompress_to_vec_with_limit(body, limit) {
        Ok(v) => Some(v),
        // More output than the extent should hold: keep what it should.
        Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => Some(e.output),
        // Cut short: what decoded is still good, the rest is reported missing.
        Err(e) if !e.output.is_empty() => Some(e.output),
        Err(_) => None,
    }
}

/// One Zstandard frame (padding after it is ignored).
fn unzstd(input: &[u8], limit: usize) -> Option<Vec<u8>> {
    let dec = ruzstd::decoding::StreamingDecoder::new(input).ok()?;
    let mut out = Vec::with_capacity(limit.min(1 << 20));
    // A damaged frame stops decoding; what came out before it is kept.
    let _ = dec.take(limit as u64).read_to_end(&mut out);
    (!out.is_empty()).then_some(out)
}

/// Btrfs LZO segments (the stored extent is padded to whole sectors after
/// them). The segments before a damaged one are kept; the rest is
/// reported missing.
fn unlzo(input: &[u8], sector: u32, limit: usize) -> Option<Vec<u8>> {
    let (out, res) = crate::lzo::decompress_btrfs(input, sector, limit);
    if let Err(e) = res {
        log::debug!("LZO piece: {e} after {} bytes", out.len());
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;

    fn zstd_raw(data: &[u8]) -> Vec<u8> {
        // Magic, a single-segment frame header with a 4-byte content size,
        // one last raw block.
        let mut v = vec![0x28, 0xB5, 0x2F, 0xFD, 0xA0];
        v.extend((data.len() as u32).to_le_bytes());
        let h = ((data.len() as u32) << 3) | 1;
        v.extend(&h.to_le_bytes()[..3]);
        v.extend(data);
        v
    }

    #[test]
    fn decodes_zlib_zstd_and_plain_pieces() {
        let text: Vec<u8> = b"Foundling reads Btrfs. ".iter().cycle().take(10_000).copied().collect();
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&text, 6);
        let zs = zstd_raw(&text);
        let mut disk = vec![0u8; 65536];
        disk[4096..4096 + z.len()].copy_from_slice(&z);
        disk[20480..20480 + zs.len()].copy_from_slice(&zs);
        disk[40960..40960 + 100].copy_from_slice(&text[..100]);
        let src = MemSource::new(disk);
        let pieces = vec![
            Piece {
                file_offset: 0,
                len: 5000,
                codec: Codec::Zlib,
                stored: vec![Extent { offset: 4096, len: z.len().next_multiple_of(4096) as u64 }],
                skip: 100,
                decoded_len: text.len() as u64,
            },
            Piece {
                file_offset: 6000,
                len: 10_000,
                codec: Codec::Zstd,
                stored: vec![Extent { offset: 20480, len: zs.len() as u64 }],
                skip: 0,
                decoded_len: text.len() as u64,
            },
            Piece {
                file_offset: 16_000,
                len: 100,
                codec: Codec::Plain,
                stored: vec![Extent { offset: 40960, len: 50 }, Extent { offset: 41010, len: 50 }],
                skip: 0,
                decoded_len: 100,
            },
        ];
        let mut buf = vec![0xAA; 16_100];
        let mut missing = Vec::new();
        read_pieces(&src, &pieces, 0, 16_100, &mut buf, &mut missing);
        assert!(missing.is_empty(), "{missing:?}");
        assert_eq!(&buf[..5000], &text[100..5100]);
        assert!(buf[5000..6000].iter().all(|&b| b == 0));
        assert_eq!(&buf[6000..16_000], &text[..]);
        assert_eq!(&buf[16_000..], &text[..100]);
        // A damaged stream is reported, never invented.
        let mut bad = pieces[0].clone();
        bad.stored[0].offset = 30_000;
        let mut missing = Vec::new();
        read_pieces(&src, &[bad], 0, 5000, &mut buf[..5000], &mut missing);
        assert_eq!(missing, vec![0..5000]);
    }
}
