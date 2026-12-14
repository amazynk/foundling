//! gzip (`.gz`), and tar archives compressed with it (`.tar.gz`).
//!
//! A gzip file is one or more members: a header (which may record the
//! original name and time), deflate-compressed data, then the CRC-32 and
//! length of what was compressed. Nothing records where the data ends, so
//! the data is inflated to find it, and the CRC and length checked: a whole
//! file is verified. Members are followed one after another (`pigz`, BGZF).
//! A file whose data stops inflating is damaged from the last block
//! boundary before where it went wrong, with its length a guess.
//!
//! Inflating costs time, so at most [`MAX_OUT`] bytes are inflated; a file
//! that holds more is reported damaged with a guessed length rather than
//! called whole.
//!
//! Named from the original file name in the header, or for a `.tar.gz`
//! from the folder its members are in. Files that programs save gzipped
//! are given their own extension from what's inside: Blender `.blend`,
//! Ableton `.als`, Premiere `.prproj`, GnuCash, KMyMoney `.kmy`, Minecraft
//! `.schematic`. Header fields follow binal's
//! `compression/gzip_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

use super::{GRID, open_end, tar, timestamp_from_secs};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Gzip;

const MAX_LEN: u64 = 16 << 30;
/// The most bytes inflated for one file.
pub(crate) const MAX_OUT: u64 = 16 << 30;
/// How much of the start of the data is kept, to see what it is.
const HEAD: usize = 64 * 1024;

/// How an inflate run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// The stream's last block ended.
    Done,
    /// The input ran out first.
    Truncated,
    /// The data isn't valid deflate.
    Bad,
    /// More than the budget would come out.
    Budget,
}

#[derive(Debug)]
pub(crate) struct Inflated {
    /// Input bytes used.
    pub consumed: u64,
    pub crc: u32,
    pub size: u64,
    /// The first [`HEAD`] bytes of output.
    pub head: Vec<u8>,
    pub end: End,
}

/// Inflate the raw deflate stream at stream offset `at`, reading at most
/// `avail` bytes, producing at most `max_out`, in constant memory.
pub(crate) fn inflate(r: &Reader<'_>, at: u64, avail: u64, max_out: u64) -> Inflated {
    const CHUNK: u64 = 256 * 1024;
    let mut d = Box::<DecompressorOxide>::default();
    let mut out = vec![0u8; 1 << 16];
    let mask = out.len() - 1;
    let mut res = Inflated { consumed: 0, crc: 0, size: 0, head: Vec::new(), end: End::Truncated };
    let mut crc = crc32fast::Hasher::new();
    let mut out_pos = 0usize;
    let mut buf: Vec<u8> = Vec::new();
    let mut used = 0usize;
    let mut read_to = 0u64;
    loop {
        if used == buf.len() {
            let n = CHUNK.min(avail - read_to);
            buf = r.bytes(at + read_to, n as usize).unwrap_or_default();
            used = 0;
            read_to += buf.len() as u64;
        }
        let more = read_to < avail;
        let flags = if more { inflate_flags::TINFL_FLAG_HAS_MORE_INPUT } else { 0 };
        let (status, n_in, n_out) = decompress(&mut d, &buf[used..], &mut out, out_pos, flags);
        used += n_in;
        res.consumed += n_in as u64;
        let written = &out[out_pos..out_pos + n_out];
        crc.update(written);
        if res.head.len() < HEAD {
            res.head.extend_from_slice(&written[..written.len().min(HEAD - res.head.len())]);
        }
        res.size += n_out as u64;
        out_pos = (out_pos + n_out) & mask;
        if res.size > max_out {
            res.end = End::Budget;
            break;
        }
        match status {
            TINFLStatus::Done => {
                res.end = End::Done;
                break;
            }
            TINFLStatus::HasMoreOutput => {}
            TINFLStatus::NeedsMoreInput if more || used < buf.len() => {}
            TINFLStatus::NeedsMoreInput => {
                res.end = End::Truncated;
                break;
            }
            _ => {
                res.end = End::Bad;
                break;
            }
        }
        if n_in == 0 && n_out == 0 && used == buf.len() && !more {
            res.end = End::Truncated;
            break;
        }
    }
    res.crc = crc.finalize();
    res
}

/// A member header: its length, original name and time.
fn member_header(r: &Reader<'_>, at: u64, limit: u64) -> Option<(u64, Option<String>, u32)> {
    let h = r.bytes(at, 10)?;
    if h[..3] != [0x1F, 0x8B, 8] || h[3] & 0xE0 != 0 {
        return None;
    }
    let flags = h[3];
    let mtime = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
    let mut pos = 10u64;
    if flags & 4 != 0 {
        pos += 2 + u64::from(r.u16le(at + pos)?);
    }
    let mut name = None;
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            let n = r.find(at + pos, (limit.saturating_sub(pos)).min(4096), &[0])? - at;
            if bit == 8 {
                let b = r.bytes(at + pos, (n - pos) as usize)?;
                // Latin-1, by the specification.
                name = Some(b.iter().map(|&c| char::from(c)).collect::<String>());
            }
            pos = n + 1;
        }
    }
    if flags & 2 != 0 {
        pos += 2;
    }
    (pos < limit).then_some((pos, name, mtime))
}

impl Format for Gzip {
    fn name(&self) -> &'static str {
        "gzip"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x1F])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..3] == [0x1F, 0x8B, 8] && h[3] & 0xE0 == 0 && matches!(h[8], 0 | 2 | 4) && (h[9] <= 13 || h[9] == 255)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let (hlen, name, mtime) = why::or(member_header(r, start, limit), why::FAILED_VALIDATION)?;
        let mut pos = 0u64;
        let mut first: Option<Vec<u8>> = None;
        let mut budget = MAX_OUT;
        let mut hlen = hlen;
        let first_hlen = hlen;
        // Damaged where inflating stopped at `at`; known good up to the
        // block boundary before it, or (a checksum that doesn't match)
        // only the header.
        let damaged = |at: u64, sure: bool| {
            if at < first_hlen + 64 {
                // Hardly anything inflated: not a gzip file at all.
                return why::not(why::FAILED_VALIDATION);
            }
            let intact = if sure { (at / GRID * GRID).max(first_hlen) } else { first_hlen };
            let len = open_end(r, start, at, limit);
            Some(Carved::new(len, "gz", Category::Archive, Check::DamagedFrom { intact }))
        };
        loop {
            let data = start + pos + hlen;
            let inf = inflate(r, data, limit - pos - hlen, budget);
            let at = pos + hlen + inf.consumed;
            if first.is_none() {
                first = Some(inf.head.clone());
            }
            match inf.end {
                End::Done => {}
                End::Truncated if at >= limit => return damaged(limit, true),
                End::Truncated | End::Bad | End::Budget => return damaged(at, true),
            }
            let Some(t) = r.bytes(start + at, 8).filter(|_| at + 8 <= limit) else { return damaged(at, true) };
            let crc = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
            let size = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
            if crc != inf.crc || size != inf.size as u32 {
                return damaged(at, false);
            }
            budget -= inf.size;
            pos = at + 8;
            // Another member may follow.
            match member_header(r, start + pos, limit - pos) {
                Some((h, _, _)) if r.u8(start + pos + h).is_some() => hlen = h,
                _ => break,
            }
        }
        let head = first.unwrap_or_default();
        let walk = (head.len() >= 512 && tar::header(&head).is_some()).then(|| {
            // How far the tar runs, judged from what was inflated.
            tar::walk(|at| head.get(at as usize..at as usize + 512).map(<[u8]>::to_vec), head.len() as u64)
        });
        let is_tar = walk.is_some();
        let (ext, category) = match inner_kind(&head) {
            Some(k) => k,
            None => (if is_tar { "tar.gz" } else { "gz" }, Category::Archive),
        };
        let mut c = Carved::new(pos, ext, category, Check::Verified);
        c.title = name
            .map(|n| n.trim_end_matches(".tar").trim().to_string())
            .filter(|n| !n.is_empty())
            .or_else(|| walk.flatten().and_then(|w| w.folder));
        c.taken = timestamp_from_secs(i64::from(mtime), 0).filter(|_| mtime != 0);
        Some(c)
    }
}

/// Programs that save their own files gzip-compressed, known from what's
/// inside: Blender scenes, Ableton Live sets, Premiere projects, GnuCash
/// and KMyMoney books, Minecraft schematics.
fn inner_kind(head: &[u8]) -> Option<(&'static str, Category)> {
    let start = &head[..head.len().min(1024)];
    let has = |needle: &[u8]| start.windows(needle.len()).any(|w| w == needle);
    if head.starts_with(b"BLENDER") {
        Some(("blend", Category::Other))
    } else if head.starts_with(b"<?xml") && has(b"<Ableton ") {
        Some(("als", Category::Audio))
    } else if head.starts_with(b"<?xml") && has(b"<PremiereData ") {
        Some(("prproj", Category::Other))
    } else if head.starts_with(b"<?xml") && has(b"<gnc-v2") {
        Some(("gnucash", Category::Other))
    } else if has(b"<!DOCTYPE KMYMONEY-FILE>") {
        Some(("kmy", Category::Other))
    } else if head.starts_with(b"\x0a\0\x09Schematic") {
        Some(("schematic", Category::Other))
    } else {
        None
    }
}
