//! Older archive formats: ARJ (`.arj`), LHA/LZH (`.lzh`, `.lha`) and
//! StuffIt (`.sit`, classic and version 5).
//!
//! - **ARJ**: a main header and a header per file, each with a CRC-32 of
//!   itself and (for files) the compressed size, ending with an empty
//!   header. Every header CRC must match; an archive of stored files whose
//!   data CRCs match is verified.
//! - **LHA**: a header per file (levels 0, 1 and 2) with its compressed
//!   size and a checksum of the header (levels 0 and 1), ending with a zero
//!   byte. Stored (`-lh0-`) files whose CRC-16 matches verify the archive.
//! - **StuffIt**: the archive header records the total length; classic
//!   archives' member headers each carry a CRC-16 and must chain to exactly
//!   that length. StuffIt 5 entries aren't walked.
//!
//! Compressed data isn't decoded: an intruder inside it shows only as
//! another file's start at a block boundary. Layouts follow binal's
//! `archive/arj_content.rs`, `lha_content.rs`, `stuffit_content.rs` and
//! `stuffit5_content.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::fit::crc16;
use super::foreign_header_except;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Arj;

#[derive(Debug)]
pub struct Lzh;

#[derive(Debug)]
pub struct StuffIt;

const MAX_LEN: u64 = 16 << 30;
const MAX_MEMBERS: u32 = 1 << 20;

/// The verdict for an archive whose headers held together: an intruder at
/// a block boundary (other than a member's start) damages it.
fn verdict(r: &Reader<'_>, start: u64, from: u64, end: u64, members: &mut [u64], stored_ok: bool) -> Check {
    members.sort_unstable();
    match foreign_header_except(r, start + from, start + end, members) {
        Some(at) => Check::DamagedFrom { intact: at - start },
        None if stored_ok => Check::Verified,
        None => Check::StructureOk,
    }
}

impl Format for Arj {
    fn name(&self) -> &'static str {
        "arj"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x60])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let size = u16::from_le_bytes([h[2], h[3]]);
        h[..2] == [0x60, 0xEA] && (30..=2600).contains(&size) && (30..=size).contains(&u16::from(h[4])) && h[10] == 2
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let mut members = Vec::new();
        let mut stored_ok = true;
        let mut title = None;
        let mut first = true;
        for _ in 0..MAX_MEMBERS {
            let Some(id) = r.bytes(start + pos, 4) else { break };
            if id[..2] != [0x60, 0xEA] {
                break;
            }
            let size = u64::from(u16::from_le_bytes([id[2], id[3]]));
            if size == 0 {
                // The end of the archive.
                let end = pos + 4;
                let mut c =
                    Carved::new(end, "arj", Category::Archive, verdict(r, start, 1, end, &mut members, stored_ok));
                c.title = title;
                return Some(c);
            }
            if size > 2600 || pos + 4 + size + 4 > avail {
                break;
            }
            let h = r.bytes(start + pos + 4, size as usize + 4)?;
            let stored = u32::from_le_bytes(h[size as usize..].try_into().ok()?);
            if crc32fast::hash(&h[..size as usize]) != stored {
                break;
            }
            let mut at = pos + 4 + size + 4;
            // Extended headers, each with its CRC, until a zero size.
            loop {
                let ext = u64::from(r.u16le(start + at)?);
                at += 2;
                if ext == 0 {
                    break;
                }
                at += ext + 4;
                if at > avail {
                    return Some(Carved::new(avail, "arj", Category::Archive, Check::DamagedFrom { intact: pos }));
                }
            }
            let name: String =
                h[usize::from(h[0]).min(h.len())..].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect();
            if first {
                if h[6] != 2 {
                    return why::not(why::FAILED_VALIDATION);
                }
                title =
                    Some(name.trim_end_matches(".ARJ").trim_end_matches(".arj").to_string()).filter(|t| !t.is_empty());
                first = false;
                pos = at;
                continue;
            }
            let comp = u64::from(u32::from_le_bytes(h[12..16].try_into().ok()?));
            if at + comp > avail {
                return Some(Carved::new(avail, "arj", Category::Archive, Check::DamagedFrom { intact: at }));
            }
            if comp > 0 {
                members.push(start + at);
            }
            if h[5] == 0 {
                let crc = u32::from_le_bytes(h[20..24].try_into().ok()?);
                stored_ok &= r.bytes(start + at, comp as usize).is_some_and(|d| crc32fast::hash(&d) == crc);
            } else {
                stored_ok = false;
            }
            pos = at + comp;
        }
        if first {
            return why::not(why::FAILED_VALIDATION);
        }
        // The headers stop without the end marker.
        let len = super::open_end(r, start, pos, avail);
        let mut c = Carved::new(len, "arj", Category::Archive, Check::DamagedFrom { intact: pos });
        c.title = title;
        Some(c)
    }
}

/// One LHA header at `h`: (header length, data length, method, CRC-16).
fn lzh_header(h: &[u8]) -> Option<(u64, u64, [u8; 5], u16)> {
    let method: [u8; 5] = h.get(2..7)?.try_into().ok()?;
    if method[0] != b'-' || method[1] != b'l' || !matches!(method[2], b'h' | b'z') || method[4] != b'-' {
        return None;
    }
    let comp = u64::from(u32::from_le_bytes(h.get(7..11)?.try_into().ok()?));
    match *h.get(20)? {
        0 | 1 => {
            // In level 1 the data size counts the extended headers too.
            let hl = usize::from(h[0]);
            let body = h.get(2..2 + hl)?;
            if hl < 22 || body.iter().fold(0u8, |a, &b| a.wrapping_add(b)) != h[1] {
                return None;
            }
            let n = usize::from(h[21]);
            let crc = u16::from_le_bytes(h.get(22 + n..24 + n)?.try_into().ok()?);
            Some((hl as u64 + 2, comp, method, crc))
        }
        2 => {
            let total = u64::from(u16::from_le_bytes([h[0], h[1]]));
            let crc = u16::from_le_bytes(h.get(21..23)?.try_into().ok()?);
            (total >= 26).then_some((total, comp, method, crc))
        }
        _ => None,
    }
}

impl Format for Lzh {
    fn name(&self) -> &'static str {
        "lzh"
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[2..4] == *b"-l"
            && matches!(
                &h[4..7],
                b"h0-" | b"h1-" | b"h4-" | b"h5-" | b"h6-" | b"h7-" | b"hd-" | b"zs-" | b"z5-" | b"z4-"
            )
            && match h[20] {
                0 | 1 => h[0] >= 22 && h[21] > 0,
                2 => u16::from_le_bytes([h[0], h[1]]) >= 26,
                _ => false,
            }
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let mut members = Vec::new();
        let mut stored_ok = true;
        let mut n = 0;
        for _ in 0..MAX_MEMBERS {
            let Some(b) = r.bytes(start + pos, 300.min(avail - pos) as usize) else { break };
            if b.first() == Some(&0) {
                // The end of the archive.
                let end = pos + 1;
                if n == 0 {
                    return why::not(why::FAILED_VALIDATION);
                }
                return Some(Carved::new(
                    end,
                    "lzh",
                    Category::Archive,
                    verdict(r, start, 1, end, &mut members, stored_ok),
                ));
            }
            let Some((hl, comp, method, crc)) = lzh_header(&b) else { break };
            let data = pos + hl;
            if data + comp > avail {
                if n == 0 {
                    return why::not(why::TRUNCATED);
                }
                return Some(Carved::new(avail, "lzh", Category::Archive, Check::DamagedFrom { intact: pos }));
            }
            let level = b[20];
            // Level 1: the size covers the extended headers before the data.
            let data_at = if level == 1 { ext_end(r, start + data)? - start } else { data };
            if &method == b"-lh0-" && comp > 0 {
                let d = r.bytes(start + data_at, (data + comp - data_at) as usize)?;
                stored_ok &= crc16(0, &d) == crc;
            } else if &method != b"-lhd-" {
                stored_ok = false;
            }
            if comp > 0 {
                members.push(start + data_at);
            }
            n += 1;
            pos = data + comp;
        }
        if n == 0 {
            return why::not(why::FAILED_VALIDATION);
        }
        let len = super::open_end(r, start, pos, avail);
        Some(Carved::new(len, "lzh", Category::Archive, Check::DamagedFrom { intact: pos }))
    }
}

/// Where a level-1 header's extended headers end (stream offset), starting
/// with the size field at `at - 2`.
fn ext_end(r: &Reader<'_>, at: u64) -> Option<u64> {
    let mut next = u64::from(r.u16le(at - 2)?);
    let mut pos = at;
    for _ in 0..256 {
        if next == 0 {
            return Some(pos);
        }
        let size = next;
        if size < 3 {
            return None;
        }
        next = u64::from(r.u16le(pos + size - 2)?);
        pos += size;
    }
    None
}

const SIT5_BANNER: &[u8] = b"StuffIt (c)1997-";

impl Format for StuffIt {
    fn name(&self) -> &'static str {
        "stuffit"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"SS")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let classic =
            matches!(&h[..4], b"SIT!" | b"ST46" | b"ST50" | b"ST60" | b"ST65" | b"STin" | b"STi2" | b"STi3" | b"STi4")
                && &h[10..14] == b"rLau";
        classic
            || (h.starts_with(SIT5_BANNER) && h[16..20].iter().all(u8::is_ascii_digit) && &h[20..32] == b" Aladdin Sys")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let five = r.array::<16>(start)?.starts_with(SIT5_BANNER);
        let (len, first) = if five {
            if r.u8(start + 82)? != 5 {
                return why::not(why::FAILED_VALIDATION);
            }
            (u64::from(r.u32be(start + 84)?), u64::from(r.u32be(start + 94)?))
        } else {
            (u64::from(r.u32be(start + 6)?), 22)
        };
        if len < first + 4 || len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "sit", Category::Archive, Check::DamagedFrom { intact: avail }));
        }
        let mut members = Vec::new();
        let mut title = None;
        if five {
            if r.u32be(start + first)? != 0xA5A5_A5A5 {
                return Some(Carved::new(len, "sit", Category::Archive, Check::DamagedFrom { intact: first }));
            }
        } else {
            let mut pos = first;
            while pos < len {
                let Some(h) = r.bytes(start + pos, 112).filter(|_| pos + 112 <= len) else {
                    return Some(Carved::new(len, "sit", Category::Archive, Check::DamagedFrom { intact: pos }));
                };
                if crc16(0, &h[..110]) != u16::from_be_bytes([h[110], h[111]]) {
                    if pos == first {
                        return why::not(why::CHECKSUM);
                    }
                    return Some(Carved::new(len, "sit", Category::Archive, Check::DamagedFrom { intact: pos }));
                }
                let folder = matches!(h[0], 32 | 33) || matches!(h[1], 32 | 33);
                if pos == first && h[0] == 32 {
                    let n = usize::from(h[2]).min(63);
                    title = Some(h[3..3 + n].iter().map(|&c| char::from(c)).collect::<String>())
                        .filter(|t| !t.trim().is_empty());
                }
                pos += 112;
                if !folder {
                    let packed = u64::from(u32::from_be_bytes(h[92..96].try_into().ok()?))
                        + u64::from(u32::from_be_bytes(h[96..100].try_into().ok()?));
                    members.push(start + pos);
                    pos += packed;
                }
            }
            if pos != len {
                return Some(Carved::new(len, "sit", Category::Archive, Check::DamagedFrom { intact: first }));
            }
        }
        let mut c = Carved::new(len, "sit", Category::Archive, verdict(r, start, first, len, &mut members, false));
        c.title = title;
        Some(c)
    }
}
