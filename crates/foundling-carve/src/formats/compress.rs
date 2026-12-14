//! More compressed files: Zstandard (`.zst`), LZ4 frames (`.lz4`),
//! Firefox's LZ4 files (`.jsonlz4`: bookmark backups, sessions) and lzop
//! (`.lzo`).
//!
//! - **Zstandard** and **LZ4** frames are chains of blocks, each with its
//!   size, ending with a last-block flag or an empty block: the length is
//!   exact. The data isn't decoded (`StructureOk`).
//! - **Firefox's** files record the decompressed size, and the LZ4 block
//!   after it is followed sequence by sequence to exactly that size.
//! - **lzop** has a header with its own checksum, then blocks with their
//!   sizes and (usually) checksums of the data, ending with an empty block.
//!   Every block checksum matching verifies the file.
//!
//! Undecoded data is checked only for another file starting inside it.
//! Layouts follow binal's `compression/zstd_content.rs`,
//! `lz4_frame_content.rs` and `lzop_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`) and the formats' specifications.

use super::damage_in;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Zstd;

#[derive(Debug)]
pub struct Lz4;

#[derive(Debug)]
pub struct Lzop;

const MAX_LEN: u64 = 16 << 30;
const MAX_BLOCKS: u64 = 1 << 24;

/// A whole stream's verdict: damaged where another file starts inside.
fn verdict(r: &Reader<'_>, start: u64, from: u64, len: u64, ok: Check) -> Check {
    match damage_in(r, start + from, start + len, false) {
        Some(at) => Check::DamagedFrom { intact: at - start },
        None => ok,
    }
}

fn cut(avail: u64, ext: &'static str, category: Category, intact: u64) -> Option<Carved> {
    Some(Carved::new(avail, ext, category, Check::DamagedFrom { intact: intact.min(avail) }))
}

/// One Zstandard frame at `at`: its length, or `Err(offset)` where it
/// breaks (or runs past `avail`).
fn zstd_frame(r: &Reader<'_>, at: u64, avail: u64) -> Result<u64, u64> {
    let fhd = r.u8(at + 4).ok_or(at)?;
    if fhd & 0x08 != 0 {
        return Err(at);
    }
    let single = fhd & 0x20 != 0;
    let did = [0u64, 1, 2, 4][usize::from(fhd & 3)];
    let fcs = match fhd >> 6 {
        0 => u64::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut pos = at + 5 + u64::from(!single) + did + fcs;
    for _ in 0..MAX_BLOCKS {
        let b = r.bytes(pos, 3).ok_or(pos)?;
        let h = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
        let (last, ty, size) = (h & 1 != 0, (h >> 1) & 3, u64::from(h >> 3));
        let body = match ty {
            0 | 2 => size,
            1 => 1,
            _ => return Err(pos),
        };
        if size > 128 * 1024 {
            return Err(pos);
        }
        pos += 3 + body;
        if pos > avail {
            return Err(avail);
        }
        if last {
            if fhd & 4 != 0 {
                pos += 4;
            }
            return if pos <= avail { Ok(pos - at) } else { Err(avail) };
        }
    }
    Err(pos)
}

impl Format for Zstd {
    fn name(&self) -> &'static str {
        "zstd"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x28])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The magic, a descriptor with its reserved bit clear, and a sane
        // window (when there is one).
        h[..4] == [0x28, 0xB5, 0x2F, 0xFD] && h[4] & 0x08 == 0 && (h[4] & 0x20 != 0 || h[5] >> 3 <= 21)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        loop {
            match zstd_frame(r, start + pos, start + avail) {
                Ok(n) => pos += n,
                Err(at) if pos == 0 => {
                    let at = at - start;
                    if at >= avail {
                        return cut(avail, "zst", Category::Archive, 4);
                    }
                    return why::not(why::FAILED_VALIDATION);
                }
                Err(_) => break,
            }
            // Further frames (multi-threaded compression writes several).
            if r.array::<4>(start + pos) != Some([0x28, 0xB5, 0x2F, 0xFD]) {
                break;
            }
        }
        Some(Carved::new(pos, "zst", Category::Archive, verdict(r, start, 4, pos, Check::StructureOk)))
    }
}

impl Format for Lz4 {
    fn name(&self) -> &'static str {
        "lz4"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x04, b'm'])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        if h.starts_with(b"mozLz40\0") {
            return u32::from_le_bytes([h[8], h[9], h[10], h[11]]) > 0;
        }
        // Version 01, reserved bits clear, a block size of 64 KiB–4 MiB.
        h[..4] == [0x04, 0x22, 0x4D, 0x18] && h[4] >> 6 == 1 && h[4] & 2 == 0 && h[5] & 0x8F == 0 && h[5] >> 4 >= 4
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        if r.array::<8>(start)? == *b"mozLz40\0" {
            return mozlz4(r, start, avail);
        }
        let (flg, bd) = (r.u8(start + 4)?, r.u8(start + 5)?);
        let max_block = 1u64 << (8 + 2 * u64::from(bd >> 4));
        let mut pos = 6 + if flg & 8 != 0 { 8 } else { 0 } + if flg & 1 != 0 { 4 } else { 0 } + 1;
        for _ in 0..MAX_BLOCKS {
            let Some(size) = r.u32le(start + pos) else { return cut(avail, "lz4", Category::Archive, pos) };
            pos += 4;
            if size == 0 {
                if flg & 4 != 0 {
                    pos += 4;
                }
                if pos > avail {
                    return cut(avail, "lz4", Category::Archive, pos - 8);
                }
                return Some(Carved::new(pos, "lz4", Category::Archive, verdict(r, start, 7, pos, Check::StructureOk)));
            }
            let n = u64::from(size & 0x7FFF_FFFF);
            if n > max_block {
                if pos < 32 {
                    return why::not(why::FAILED_VALIDATION);
                }
                let len = super::open_end(r, start, pos, avail);
                return Some(Carved::new(len, "lz4", Category::Archive, Check::DamagedFrom { intact: pos - 4 }));
            }
            pos += n + if flg & 0x10 != 0 { 4 } else { 0 };
            if pos > avail {
                return cut(avail, "lz4", Category::Archive, pos - n);
            }
        }
        why::not(why::FAILED_VALIDATION)
    }
}

/// Firefox's `mozLz40` files: one LZ4 block of a recorded decoded size.
fn mozlz4(r: &Reader<'_>, start: u64, avail: u64) -> Option<Carved> {
    let size = u64::from(r.u32le(start + 8)?);
    // An LZ4 block is at most 1/255 larger than its output, plus a little.
    let most = (size + size / 255 + 16 + 12).min(avail);
    let b = r.bytes(start + 12, (most - 12) as usize)?;
    let mut pos = 0usize;
    let mut out = 0u64;
    let length = |b: &[u8], pos: &mut usize, mut n: u64| -> Option<u64> {
        if n == 15 {
            loop {
                let c = *b.get(*pos)?;
                *pos += 1;
                n += u64::from(c);
                if c != 255 {
                    break;
                }
            }
        }
        Some(n)
    };
    let broken = |at: usize| {
        if at < 64 {
            return why::not(why::FAILED_VALIDATION);
        }
        let len = super::open_end(r, start, 12 + at as u64, avail);
        Some(Carved::new(len, "jsonlz4", Category::Other, Check::DamagedFrom { intact: (12 + at as u64) / 512 * 512 }))
    };
    loop {
        let Some(&token) = b.get(pos) else { return broken(pos) };
        pos += 1;
        let Some(lit) = length(&b, &mut pos, u64::from(token >> 4)) else { return broken(pos) };
        pos += lit as usize;
        out += lit;
        if pos > b.len() || out > size {
            return broken(pos.min(b.len()));
        }
        if out == size {
            break;
        }
        let Some(off) = b.get(pos..pos + 2).map(|o| u64::from(u16::from_le_bytes([o[0], o[1]]))) else {
            return broken(pos);
        };
        pos += 2;
        let Some(m) = length(&b, &mut pos, u64::from(token & 15)) else { return broken(pos) };
        if off == 0 || off > out {
            return broken(pos);
        }
        out += m + 4;
        if out >= size {
            return broken(pos);
        }
    }
    let len = 12 + pos as u64;
    Some(Carved::new(len, "jsonlz4", Category::Other, verdict(r, start, 12, len, Check::StructureOk)))
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

const LZOP_MAGIC: [u8; 9] = [0x89, b'L', b'Z', b'O', 0, 0x0D, 0x0A, 0x1A, 0x0A];

impl Format for Lzop {
    fn name(&self) -> &'static str {
        "lzop"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x89])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..9] == LZOP_MAGIC
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start + 9, 64.min(avail.saturating_sub(9)) as usize)?;
        // A header the source cuts off is no file.
        let version = u16::from_be_bytes(h.get(..2)?.try_into().ok()?);
        let new = version >= 0x0940;
        let mut p = 4 + if new { 2 } else { 0 };
        let method = *h.get(p)?;
        p += 1 + usize::from(new);
        let flags = u32::from_be_bytes(h.get(p..p + 4)?.try_into().ok()?);
        p += 4;
        if flags & 0x800 != 0 {
            p += 4;
        }
        p += 8 + if new { 4 } else { 0 };
        let name_len = usize::from(*h.get(p)?);
        let name = h.get(p + 1..p + 1 + name_len)?.to_vec();
        p += 1 + name_len;
        if !(1..=3).contains(&method) || version < 0x0900 || name_len > 255 {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut hb = r.bytes(start + 9, p + 4)?;
        let stored = u32::from_be_bytes(hb[p..p + 4].try_into().ok()?);
        hb.truncate(p);
        let sum = if flags & 0x1000 != 0 { crc32fast::hash(&hb) } else { adler32(&hb) };
        if sum != stored {
            return why::not(why::CHECKSUM);
        }
        let mut pos = 9 + p as u64 + 4;
        if flags & 0x40 != 0 {
            let n = u64::from(r.u32be(start + pos)?);
            pos += 4 + n + 4;
        }
        let first = pos;
        let mut every = true;
        let title = String::from_utf8_lossy(&name).trim().to_string();
        let make = |len: u64, check: Check| {
            let mut c = Carved::new(len, "lzo", Category::Archive, check);
            c.title = Some(title.clone()).filter(|t| !t.is_empty());
            Some(c)
        };
        for _ in 0..MAX_BLOCKS {
            let Some(dst) = r.u32be(start + pos) else {
                return make(avail, Check::DamagedFrom { intact: pos.min(avail) });
            };
            pos += 4;
            if dst == 0 {
                let check = if every { Check::Verified } else { Check::StructureOk };
                return make(pos, verdict(r, start, first, pos, check));
            }
            let src = r.u32be(start + pos).unwrap_or(u32::MAX);
            pos += 4;
            if dst > 64 << 20 || src > dst || src == 0 {
                if pos < 64 {
                    return why::not(why::FAILED_VALIDATION);
                }
                let len = super::open_end(r, start, pos, avail);
                return make(len, Check::DamagedFrom { intact: pos - 8 });
            }
            let mut d_sums = Vec::new();
            for (bit, crc) in [(1u32, false), (0x100, true)] {
                if flags & bit != 0 {
                    d_sums.push((r.u32be(start + pos)?, crc));
                    pos += 4;
                }
            }
            let mut c_sums = Vec::new();
            if src < dst {
                for (bit, crc) in [(2u32, false), (0x200, true)] {
                    if flags & bit != 0 {
                        c_sums.push((r.u32be(start + pos)?, crc));
                        pos += 4;
                    }
                }
            }
            if pos + u64::from(src) > avail {
                return make(avail, Check::DamagedFrom { intact: pos - 8 });
            }
            // Stored blocks are checked by the data sums, compressed ones
            // by the sums of what's stored.
            let sums = if src == dst { &d_sums } else { &c_sums };
            if sums.is_empty() {
                every = false;
            } else {
                let data = r.bytes(start + pos, src as usize)?;
                for &(want, crc) in sums {
                    let got = if crc { crc32fast::hash(&data) } else { adler32(&data) };
                    if got != want {
                        let len = super::open_end(r, start, pos + u64::from(src), avail);
                        return make(len, Check::DamagedFrom { intact: pos - 8 });
                    }
                }
            }
            pos += u64::from(src);
        }
        why::not(why::FAILED_VALIDATION)
    }
}
