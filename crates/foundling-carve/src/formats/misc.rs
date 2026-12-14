//! Smaller formats with a recorded or walkable structure: BitTorrent files
//! (`.torrent`), network captures (`.pcap`, `.pcapng`), astronomy images
//! (`.fits`), MATLAB data (`.mat`), parity archives (`.par2`) and NES
//! game images (`.nes`).
//!
//! - **Torrent** files are one bencoded dictionary, followed to its end.
//!   Named from the torrent's name.
//! - **pcapng** blocks repeat their length at both ends; **pcap** records
//!   have a length no larger than the capture's snapshot length and times
//!   that move forward. Neither records where the file ends: the chain is
//!   whole when it stops cleanly, as a stream's frames are.
//! - **FITS** headers are 2880-byte blocks of 80-character cards; the data
//!   size follows from `BITPIX` and `NAXISn`. Extensions follow until there
//!   are no more. Named from `OBJECT`, dated from `DATE-OBS`.
//! - **MATLAB** files are a 128-byte header and a chain of data elements;
//!   compressed elements are inflated to their recorded size.
//! - **PAR2** packets each carry an MD5 of themselves: a chain of matching
//!   packets is verified.
//! - **NES** images record their program and graphics sizes; the content is
//!   any bytes.
//!
//! Written from the formats' public specifications (BEP 3, the pcap and
//! pcapng drafts, FITS 4.0, MATLAB's MAT-file format, PAR 2.0, iNES), with
//! binal's `network/pcap_content.rs`, `pcapng_content.rs`,
//! `scientific/fits.rs` and `serialization/matlab_mat_v5.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`) as a check.

use md5::{Digest, Md5};

use super::gzip::{End, inflate};
use super::{chain_end_known, damage_in, foreign_header, parse_iso_date};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Torrent;

#[derive(Debug)]
pub struct Pcap;

#[derive(Debug)]
pub struct Fits;

#[derive(Debug)]
pub struct Mat;

#[derive(Debug)]
pub struct Par2;

#[derive(Debug)]
pub struct Nes;

const MAX_LEN: u64 = 16 << 30;
const MAX_UNITS: u64 = 1 << 24;

/// A chain with no recorded end that stopped at `end`, its last unit at
/// `last`: whole unless it ran to the end of what can be read (it may go
/// on), or another (binary) file starts inside its last unit or right
/// where it stopped. Text doesn't count: units often hold some.
pub(crate) fn stream_end(r: &Reader<'_>, start: u64, last: u64, end: u64) -> Check {
    if start + end >= r.len() {
        return Check::DamagedFrom { intact: end };
    }
    match foreign_header(r, start + last + 1, (start + end + 32).min(r.len())) {
        Some(at) => Check::DamagedFrom { intact: at - start },
        None => Check::StructureOk,
    }
}

// ---------------------------------------------------------------- torrent

/// Follows bencoded values, remembering the torrent's name.
struct Bencode<'a> {
    b: &'a [u8],
    pos: usize,
    name: Option<String>,
}

impl Bencode<'_> {
    fn string(&mut self) -> Option<&[u8]> {
        let colon =
            self.pos + self.b.get(self.pos..(self.pos + 12).min(self.b.len()))?.iter().position(|&c| c == b':')?;
        let digits = &self.b[self.pos..colon];
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || (digits.len() > 1 && digits[0] == b'0') {
            return None;
        }
        let n: usize = std::str::from_utf8(digits).ok()?.parse().ok()?;
        let s = self.b.get(colon + 1..colon + 1 + n)?;
        self.pos = colon + 1 + n;
        Some(s)
    }

    /// One value; `in_info` when it is the top-level `info` dictionary,
    /// whose `name` names the torrent.
    fn value(&mut self, depth: u32, in_info: bool) -> Option<()> {
        if depth > 64 {
            return None;
        }
        match *self.b.get(self.pos)? {
            b'i' => {
                let end = self.pos
                    + self.b.get(self.pos..(self.pos + 24).min(self.b.len()))?.iter().position(|&c| c == b'e')?;
                let n = &self.b[self.pos + 1..end];
                let digits = n.strip_prefix(b"-").unwrap_or(n);
                if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                self.pos = end + 1;
            }
            b'l' => {
                self.pos += 1;
                while *self.b.get(self.pos)? != b'e' {
                    self.value(depth + 1, false)?;
                }
                self.pos += 1;
            }
            b'd' => {
                self.pos += 1;
                while *self.b.get(self.pos)? != b'e' {
                    let key = self.string()?.to_vec();
                    let at = self.pos;
                    self.value(depth + 1, depth == 0 && key == b"info")?;
                    if in_info && key == b"name" && self.b[at].is_ascii_digit() {
                        let mut p = Bencode { b: self.b, pos: at, name: None };
                        if let Some(s) = p.string() {
                            let t: String =
                                String::from_utf8_lossy(s).chars().filter(|c| !c.is_control()).take(100).collect();
                            self.name = Some(t).filter(|t| !t.trim().is_empty());
                        }
                    }
                }
                self.pos += 1;
            }
            b'0'..=b'9' => {
                self.string()?;
            }
            _ => return None,
        }
        Some(())
    }
}

impl Format for Torrent {
    fn name(&self) -> &'static str {
        "torrent"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"d")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        const KEYS: [&[u8]; 7] = [
            b"8:announce",
            b"13:announce-list",
            b"7:comment",
            b"10:created by",
            b"13:creation date",
            b"8:encoding",
            b"4:info",
        ];
        h[0] == b'd' && KEYS.iter().any(|k| h[1..].starts_with(k))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let b = r.bytes(start, avail.min(64 << 20) as usize)?;
        let mut p = Bencode { b: &b, pos: 0, name: None };
        if p.value(0, false).is_none() {
            if p.pos >= b.len() || p.pos + 16 >= b.len() {
                return Some(Carved::new(
                    avail,
                    "torrent",
                    Category::Other,
                    Check::DamagedFrom { intact: p.pos as u64 },
                ));
            }
            // Broken part-way: damaged if it got far, else not one.
            if p.pos < 64 {
                return why::not(why::FAILED_VALIDATION);
            }
            let len = super::open_end(r, start, p.pos as u64, avail);
            return Some(Carved::new(
                len,
                "torrent",
                Category::Other,
                Check::DamagedFrom { intact: p.pos as u64 / 512 * 512 },
            ));
        }
        // The piece hashes can be any bytes.
        let check = match foreign_header(r, start + 1, start + p.pos as u64) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        let mut c = Carved::new(p.pos as u64, "torrent", Category::Other, check);
        c.title = p.name;
        Some(c)
    }
}

// ---------------------------------------------------------------- pcap

impl Format for Pcap {
    fn name(&self) -> &'static str {
        "pcap"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xD4, 0xA1, 0x4D, 0x0A])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        match h[..4] {
            [0x0A, 0x0D, 0x0D, 0x0A] => {
                matches!(h[8..12], [0x4D, 0x3C, 0x2B, 0x1A] | [0x1A, 0x2B, 0x3C, 0x4D]) && h[12..16].contains(&1)
            }
            [0xD4, 0xC3, 0xB2, 0xA1] | [0x4D, 0x3C, 0xB2, 0xA1] => h[4..8] == [2, 0, 4, 0] && h[8..16] == [0; 8],
            [0xA1, 0xB2, 0xC3, 0xD4] | [0xA1, 0xB2, 0x3C, 0x4D] => h[4..8] == [0, 2, 0, 4] && h[8..16] == [0; 8],
            _ => false,
        }
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let magic = r.array::<4>(start)?;
        if magic == [0x0A, 0x0D, 0x0D, 0x0A] {
            return pcapng(r, start, avail);
        }
        let be = magic[0] == 0xA1;
        let nano = matches!(magic, [0x4D, ..] | [_, _, 0x3C, 0x4D]);
        let u = |at: u64| if be { r.u32be(start + at) } else { r.u32le(start + at) };
        let snap = u64::from(u(16)?).clamp(1, 1 << 20);
        let mut pos = 24u64;
        let mut last = pos;
        let mut prev: Option<u64> = None;
        let mut n = 0u64;
        for _ in 0..MAX_UNITS {
            let (Some(sec), Some(frac), Some(incl), Some(orig)) = (u(pos), u(pos + 4), u(pos + 8), u(pos + 12)) else {
                break;
            };
            let (sec, incl) = (u64::from(sec), u64::from(incl));
            let frac_ok = if nano { frac < 1_000_000_000 } else { frac < 1_000_000 };
            let time_ok = prev.is_none_or(|p| sec + 1 >= p && sec <= p + 86_400);
            if !frac_ok || !time_ok || incl > snap || u64::from(orig) < incl || sec == 0 {
                break;
            }
            if pos + 16 + incl > avail {
                if n == 0 {
                    return why::not(why::TRUNCATED);
                }
                return Some(Carved::new(avail, "pcap", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            prev = Some(sec);
            last = pos;
            pos += 16 + incl;
            n += 1;
        }
        // A few packets in a row, so that one header's worth of packet
        // followed by noise isn't taken for a capture.
        if n < 4 {
            return why::not(why::TOO_SMALL);
        }
        Some(
            Carved::new(pos, "pcap", Category::Other, stream_end(r, start, last, pos))
                .end_uncertain_if(!chain_end_known(start + last, start + pos)),
        )
    }
}

fn pcapng(r: &Reader<'_>, start: u64, avail: u64) -> Option<Carved> {
    let be = r.array::<4>(start + 8)? == [0x1A, 0x2B, 0x3C, 0x4D];
    let u = |at: u64| if be { r.u32be(start + at) } else { r.u32le(start + at) };
    let mut pos = 0u64;
    let mut last = 0u64;
    let mut n = 0u64;
    for _ in 0..MAX_UNITS {
        let (Some(_), Some(len)) = (u(pos), u(pos + 4)) else { break };
        let len = u64::from(len);
        if len < 12 || len % 4 != 0 || len > 64 << 20 {
            break;
        }
        if pos + len > avail {
            if n == 0 {
                return why::not(why::TRUNCATED);
            }
            return Some(Carved::new(avail, "pcapng", Category::Other, Check::DamagedFrom { intact: pos }));
        }
        if u(pos + len - 4).map(u64::from) != Some(len) {
            // A block whose header fits but whose closing length doesn't
            // match was overwritten inside.
            if n >= 2 && matches!(u(pos), Some(1..=10 | 0x0A0D_0D0A)) {
                let end = super::open_end(r, start, pos + len, avail);
                return Some(Carved::new(end, "pcapng", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            break;
        }
        last = pos;
        pos += len;
        n += 1;
    }
    // The section and interface headers, and at least one packet.
    if n < 3 {
        return why::not(why::TOO_SMALL);
    }
    Some(
        Carved::new(pos, "pcapng", Category::Other, stream_end(r, start, last, pos))
            .end_uncertain_if(!chain_end_known(start + last, start + pos)),
    )
}

// ---------------------------------------------------------------- FITS

const CARD: usize = 80;
const FITS_BLOCK: u64 = 2880;

/// One header: its keywords (key, value) and length in bytes.
fn fits_header(r: &Reader<'_>, at: u64, avail: u64) -> Option<(Vec<(String, String)>, u64)> {
    let mut keys = Vec::new();
    let mut pos = 0u64;
    while pos < 64 * FITS_BLOCK {
        if at + pos + FITS_BLOCK > avail {
            return None;
        }
        let block = r.bytes(at + pos, FITS_BLOCK as usize)?;
        if !block.iter().all(|&c| (0x20..0x7F).contains(&c)) {
            return None;
        }
        pos += FITS_BLOCK;
        for card in block.chunks(CARD) {
            let key = String::from_utf8_lossy(&card[..8]).trim_end().to_string();
            if key == "END" {
                return Some((keys, pos));
            }
            if &card[8..10] == b"= " {
                let v = String::from_utf8_lossy(&card[10..]);
                let v = v.split(" /").next().unwrap_or("").trim().trim_matches('\'').trim().to_string();
                keys.push((key, v));
            }
        }
    }
    None
}

/// The size of the data after a header.
fn fits_data(keys: &[(String, String)]) -> Option<u64> {
    let get = |k: &str| keys.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let num = |k: &str| get(k).and_then(|v| v.parse::<i64>().ok());
    let bitpix = num("BITPIX")?;
    if !matches!(bitpix, 8 | 16 | 32 | 64 | -32 | -64) {
        return None;
    }
    let naxis = num("NAXIS")?;
    if !(0..=999).contains(&naxis) {
        return None;
    }
    if naxis == 0 {
        return Some(0);
    }
    let mut n: u64 = 1;
    for i in 1..=naxis {
        let a = u64::try_from(num(&format!("NAXIS{i}"))?).ok()?;
        n = n.checked_mul(a)?;
    }
    let pcount = num("PCOUNT").unwrap_or(0).max(0) as u64;
    let gcount = num("GCOUNT").unwrap_or(1).max(1) as u64;
    let bits = n.checked_add(pcount)?.checked_mul(gcount)?.checked_mul(bitpix.unsigned_abs())?;
    Some((bits / 8).next_multiple_of(FITS_BLOCK))
}

impl Format for Fits {
    fn name(&self) -> &'static str {
        "fits"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"S")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..30] == *b"SIMPLE  =                    T" && h[30..].iter().all(|&c| c == b' ' || c == b'/')
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let (keys, hl) = why::or(fits_header(r, start, avail), why::FAILED_VALIDATION)?;
        let data = why::or(fits_data(&keys), why::FAILED_VALIDATION)?;
        let get = |k: &str| keys.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let title = get("OBJECT").filter(|t| !t.is_empty()).map(|t| t.chars().take(80).collect::<String>());
        let taken = get("DATE-OBS").and_then(|d| parse_iso_date(&d));
        let make = |len: u64, check: Check| {
            let mut c = Carved::new(len, "fits", Category::Photo, check);
            c.title.clone_from(&title);
            c.taken = taken;
            Some(c)
        };
        let mut pos = hl + data;
        if pos > avail {
            return make(avail, Check::DamagedFrom { intact: hl });
        }
        let mut last = hl;
        // Extensions follow, each with its own header.
        for _ in 0..1000 {
            if r.bytes(start + pos, 10).as_deref() != Some(b"XTENSION= ") {
                break;
            }
            let Some((k, xl)) = fits_header(r, start + pos, start + avail) else {
                return make(pos, Check::DamagedFrom { intact: pos });
            };
            let Some(d) = fits_data(&k) else { return make(pos, Check::DamagedFrom { intact: pos }) };
            if pos + xl + d > avail {
                return make(avail, Check::DamagedFrom { intact: pos + xl });
            }
            last = pos + xl;
            pos += xl + d;
        }
        // Pixel data can be any bytes.
        if let Some(at) = foreign_header(r, start + hl, start + pos) {
            return make(pos, Check::DamagedFrom { intact: at - start });
        }
        make(pos, stream_end(r, start, last, pos))
            .map(|c| c.end_uncertain_if(!chain_end_known(start + last, start + pos)))
    }
}

// ---------------------------------------------------------------- MATLAB

impl Format for Mat {
    fn name(&self) -> &'static str {
        "mat"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"MATLAB 5.0 MAT-file")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let endian = r.array::<2>(start + 126)?;
        let be = match &endian {
            b"IM" => false,
            b"MI" => true,
            _ => return why::not(why::FAILED_VALIDATION),
        };
        let u = |at: u64| if be { r.u32be(start + at) } else { r.u32le(start + at) };
        let mut pos = 128u64;
        let mut last = pos;
        let mut n = 0u64;
        for _ in 0..MAX_UNITS {
            let (Some(ty), Some(size)) = (u(pos), u(pos + 4)) else { break };
            let (len, small) = if ty >> 16 != 0 { (8u64, true) } else { (8 + u64::from(size), false) };
            let ty = if small { ty & 0xFFFF } else { ty };
            // At the top level: matrices, compressed or not.
            if !matches!(ty, 14 | 15) || small {
                break;
            }
            // Uncompressed elements end on an 8-byte boundary.
            let padded = if ty == 15 || small { len } else { (pos + len).next_multiple_of(8) - pos };
            if pos + padded > avail {
                if n == 0 {
                    return why::not(why::TRUNCATED);
                }
                return Some(Carved::new(avail, "mat", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            if ty == 15 {
                // zlib: a 2-byte header, deflate, an Adler-32.
                let inf = inflate(r, start + pos + 10, u64::from(size).saturating_sub(2), 4 << 30);
                if inf.end != End::Done || inf.consumed + 2 + 4 != u64::from(size) {
                    if n == 0 {
                        return why::not(why::FAILED_VALIDATION);
                    }
                    return Some(Carved::new(pos + padded, "mat", Category::Other, Check::DamagedFrom { intact: pos }));
                }
            }
            last = pos;
            pos += padded;
            n += 1;
        }
        if n == 0 {
            return why::not(why::FAILED_VALIDATION);
        }
        // Uncompressed matrices can be any bytes.
        if let Some(at) = damage_in(r, start + 128, start + pos, false) {
            return Some(Carved::new(pos, "mat", Category::Other, Check::DamagedFrom { intact: at - start }));
        }
        Some(
            Carved::new(pos, "mat", Category::Other, stream_end(r, start, last, pos))
                .end_uncertain_if(!chain_end_known(start + last, start + pos)),
        )
    }
}

// ---------------------------------------------------------------- PAR2

impl Format for Par2 {
    fn name(&self) -> &'static str {
        "par2"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"P")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let len = u64::from_le_bytes(h[8..16].try_into().unwrap_or_default());
        h.starts_with(b"PAR2\0PKT") && len >= 64 && len % 4 == 0
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let mut last = 0u64;
        let mut n = 0u64;
        for _ in 0..MAX_UNITS {
            if r.array::<8>(start + pos) != Some(*b"PAR2\0PKT") {
                break;
            }
            let len = r.u64le(start + pos + 8)?;
            if len < 64 || len % 4 != 0 || len > 1 << 30 {
                break;
            }
            if pos + len > avail {
                if n == 0 {
                    return why::not(why::TRUNCATED);
                }
                return Some(Carved::new(avail, "par2", Category::Archive, Check::DamagedFrom { intact: pos }));
            }
            let want = r.bytes(start + pos + 16, 16)?;
            let mut md5 = Md5::new();
            let mut at = pos + 32;
            while at < pos + len {
                let k = (pos + len - at).min(1 << 20);
                md5.update(r.bytes(start + at, k as usize)?);
                at += k;
            }
            if md5.finalize().as_slice() != want.as_slice() {
                if n == 0 {
                    return why::not(why::CHECKSUM);
                }
                let end = super::open_end(r, start, pos + len, avail);
                return Some(Carved::new(end, "par2", Category::Archive, Check::DamagedFrom { intact: pos }));
            }
            last = pos;
            pos += len;
            n += 1;
        }
        if n == 0 {
            return why::not(why::FAILED_VALIDATION);
        }
        let check = match stream_end(r, start, last, pos) {
            Check::StructureOk => Check::Verified,
            other => other,
        };
        Some(
            Carved::new(pos, "par2", Category::Archive, check)
                .end_uncertain_if(!chain_end_known(start + last, start + pos)),
        )
    }
}

// ---------------------------------------------------------------- NES

impl Format for Nes {
    fn name(&self) -> &'static str {
        "nes"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"N")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // iNES: sizes, then (unless NES 2.0) zero padding.
        let nes2 = h[7] & 0x0C == 0x08;
        h.starts_with(b"NES\x1A") && h[4] > 0 && (nes2 || h[11..16] == [0; 5])
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 16)?;
        let nes2 = h[7] & 0x0C == 0x08;
        let (prg_hi, chr_hi) = if nes2 { (u64::from(h[9] & 0x0F), u64::from(h[9] >> 4)) } else { (0, 0) };
        if prg_hi == 0x0F || chr_hi == 0x0F {
            // Exponent-multiplier sizes: rare, not followed.
            return why::not(why::FAILED_VALIDATION);
        }
        let prg = ((prg_hi << 8) | u64::from(h[4])) * 16_384;
        let chr = ((chr_hi << 8) | u64::from(h[5])) * 8192;
        let trainer = if h[6] & 4 != 0 { 512 } else { 0 };
        let len = 16 + trainer + prg + chr;
        if len > avail {
            return Some(Carved::new(avail, "nes", Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + 16, start + len) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(len, "nes", Category::Other, check))
    }
}
