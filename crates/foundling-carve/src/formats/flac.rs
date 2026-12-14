//! FLAC: `fLaC`, metadata blocks, then audio frames.
//!
//! Frames don't store their length, but every frame header carries a CRC-8
//! and every frame ends with a CRC-16 of the whole frame. A frame's length
//! comes from parsing its subframes and residuals, its CRC-16 must match,
//! and each frame must carry the next frame or sample number. The last
//! frame is the one that reaches STREAMINFO's sample count. A file whose
//! frames all check out is verified (without a sample count, the frames
//! just stop and it's taken on its structure); one whose frames stop early
//! is damaged from the first bad frame. Named `Artist - Title` from the
//! Vorbis comment.

use super::mp3::Tags;
use super::{chain_end_known, parse_iso_date};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Flac;

const MAX_LEN: u64 = 2 << 30;
/// The longest a frame may be when STREAMINFO doesn't say.
const MAX_FRAME: u64 = 1 << 20;

#[derive(Debug, Clone, Copy)]
struct Info {
    min_block: u64,
    max_block: u64,
    max_frame: u64,
    rate: u32,
    channels: u8,
    bps: u8,
    samples: u64,
}

/// A parsed frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    variable: bool,
    /// Frame number (fixed block size) or first sample (variable).
    number: u64,
    block: u64,
}

impl Format for Flac {
    fn name(&self) -> &'static str {
        "flac"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"f")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // STREAMINFO must come first and is always 34 bytes.
        &h[..4] == b"fLaC" && h[4] & 0x7F == 0 && h[5..8] == [0, 0, 34]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let si = r.bytes(start + 8, 34)?;
        let info = Info {
            min_block: u64::from(u16::from_be_bytes([si[0], si[1]])),
            max_block: u64::from(u16::from_be_bytes([si[2], si[3]])),
            max_frame: u64::from(u32::from_be_bytes([0, si[7], si[8], si[9]])),
            rate: (u32::from(si[10]) << 12) | (u32::from(si[11]) << 4) | u32::from(si[12] >> 4),
            channels: ((si[12] >> 1) & 7) + 1,
            bps: (((si[12] & 1) << 4) | (si[13] >> 4)) + 1,
            samples: (u64::from(si[13] & 0xF) << 32) | u64::from(u32::from_be_bytes([si[14], si[15], si[16], si[17]])),
        };
        if info.min_block < 16 || info.max_block < info.min_block || info.rate == 0 || info.rate > 655_350 {
            return None;
        }
        // Metadata blocks chain to the one flagged last.
        let mut pos = 4u64;
        let mut tags = Tags::default();
        let mut blocks = 0;
        loop {
            let h = r.array::<4>(start + pos)?;
            let ty = h[0] & 0x7F;
            let len = u64::from(u32::from_be_bytes([0, h[1], h[2], h[3]]));
            if ty == 127 || (blocks == 0) != (ty == 0) || pos + 4 + len > limit {
                return None;
            }
            if ty == 4 && len < 1 << 20 {
                tags = vorbis_comment(&r.bytes(start + pos + 4, len as usize)?);
            }
            pos += 4 + len;
            blocks += 1;
            if h[0] & 0x80 != 0 || blocks > 1000 {
                break;
            }
        }
        let max_frame = if info.max_frame > 0 { info.max_frame + 16 } else { MAX_FRAME };
        let (end, check, last) = walk_frames(r, start, pos, limit, &info, max_frame)?;
        // Without a sample count, the frames just stop: the end is known
        // only if no block boundary falls in the last frame.
        let open = info.samples == 0 && !chain_end_known(start + last, start + end);
        let mut c = Carved::new(end, "flac", Category::Audio, check).end_uncertain_if(open);
        c.title = tags.title();
        c.taken = tags.date;
        Some(c)
    }
}

/// Follow the frames from `pos`: where they end, the verdict, and where
/// the last frame starts. `None` if there isn't even one good frame.
fn walk_frames(
    r: &Reader<'_>,
    start: u64,
    mut pos: u64,
    limit: u64,
    info: &Info,
    max_frame: u64,
) -> Option<(u64, Check, u64)> {
    let mut samples = 0u64;
    let mut last = pos;
    let mut expected_number = 0u64;
    let mut frames = 0u64;
    loop {
        if info.samples > 0 && samples >= info.samples {
            return Some((pos, Check::Verified, last));
        }
        let damaged = (frames > 0).then_some((pos, Check::DamagedFrom { intact: pos }, last));
        let Some(h) = header_at(r, start + pos, info) else {
            // Without a sample count, the frames simply stop.
            return if info.samples == 0 && frames > 0 { Some((pos, Check::StructureOk, last)) } else { damaged };
        };
        if h.number != expected_number {
            return damaged;
        }
        let window = max_frame.min(limit - pos);
        let Some(buf) = r.bytes(start + pos, window as usize) else { return damaged };
        let Some(len) = frame_len(&buf, &h, info) else { return damaged };
        // The CRC-16 of a frame including its own CRC is zero.
        if buf[..len].iter().fold(0u16, |c, &b| crc16_step(c, b)) != 0 {
            return damaged;
        }
        frames += 1;
        last = pos;
        samples += h.block;
        expected_number = if h.variable { h.number + h.block } else { h.number + 1 };
        pos += len as u64;
    }
}

/// Reads bits, most significant first.
struct Bits<'a> {
    d: &'a [u8],
    bit: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.d.get(self.bit / 8)?;
            v = (v << 1) | u64::from((byte >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(v)
    }

    fn skip(&mut self, n: u64) -> Option<()> {
        let to = self.bit.checked_add(usize::try_from(n).ok()?)?;
        (to <= self.d.len() * 8).then(|| self.bit = to)
    }

    /// Count zero bits up to the next one bit, and consume it.
    fn unary(&mut self) -> Option<u64> {
        let mut n = 0u64;
        loop {
            let byte = *self.d.get(self.bit / 8)?;
            let rest = byte << (self.bit % 8);
            if rest == 0 {
                n += 8 - (self.bit % 8) as u64;
                self.bit += 8 - self.bit % 8;
                continue;
            }
            let z = rest.leading_zeros();
            n += u64::from(z);
            self.bit += z as usize + 1;
            return Some(n);
        }
    }
}

/// The length of the frame in `buf` (header, subframes, padding, CRC-16),
/// from parsing every subframe and its residual.
fn frame_len(buf: &[u8], h: &Header, info: &Info) -> Option<usize> {
    let ch = buf[3] >> 4;
    let mut b = Bits { d: buf, bit: header_len(buf)? * 8 };
    let channels = if ch < 8 { usize::from(ch) + 1 } else { 2 };
    for c in 0..channels {
        // The side channel of a stereo pair has one bit more.
        let side = matches!((ch, c), (8, 1) | (9, 0) | (10, 1));
        let mut bps = u64::from(info.bps) + u64::from(side);
        if b.read(1)? != 0 {
            return None;
        }
        let ty = b.read(6)?;
        if b.read(1)? == 1 {
            let wasted = b.unary()? + 1;
            bps = bps.checked_sub(wasted)?;
        }
        let n = h.block;
        match ty {
            0 => b.skip(bps)?,
            1 => b.skip(bps * n)?,
            8..=12 => {
                let order = ty - 8;
                b.skip(bps * order)?;
                residual(&mut b, n, order)?;
            }
            32..=63 => {
                let order = ty - 31;
                b.skip(bps * order)?;
                let precision = b.read(4)?;
                if precision == 15 {
                    return None;
                }
                b.skip(5)?;
                b.skip((precision + 1) * order)?;
                residual(&mut b, n, order)?;
            }
            _ => return None,
        }
    }
    let end = b.bit.div_ceil(8) + 2;
    (end <= buf.len()).then_some(end)
}

fn residual(b: &mut Bits<'_>, block: u64, order: u64) -> Option<()> {
    let method = b.read(2)?;
    if method > 1 {
        return None;
    }
    let (param_bits, escape) = if method == 0 { (4, 15) } else { (5, 31) };
    let porder = b.read(4)?;
    let parts = 1u64 << porder;
    if !block.is_multiple_of(parts) || (block >> porder) < order {
        return None;
    }
    for p in 0..parts {
        let n = (block >> porder) - if p == 0 { order } else { 0 };
        let k = b.read(param_bits)?;
        if k == escape {
            let raw = b.read(5)?;
            b.skip(raw * n)?;
        } else {
            for _ in 0..n {
                b.unary()?;
                b.skip(k)?;
            }
        }
    }
    Some(())
}

/// Length of the frame header in `b`, including its CRC-8.
fn header_len(b: &[u8]) -> Option<usize> {
    let lead = *b.get(4)?;
    let mut p = 5 + (lead.leading_ones() as usize).saturating_sub(1);
    p += match b.get(2)? >> 4 {
        6 => 1,
        7 => 2,
        _ => 0,
    };
    p += match b.get(2)? & 0xF {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };
    Some(p + 1)
}

/// Parse and CRC-8-check the frame header at `at`.
fn header_at(r: &Reader<'_>, at: u64, info: &Info) -> Option<Header> {
    let b = r.bytes(at, 16)?;
    if b[0] != 0xFF || b[1] & 0xFE != 0xF8 {
        return None;
    }
    let variable = b[1] & 1 == 1;
    let bs = b[2] >> 4;
    let sr = b[2] & 0xF;
    let ch = b[3] >> 4;
    let ss = (b[3] >> 1) & 7;
    if bs == 0 || sr == 15 || ch > 10 || ss == 3 || b[3] & 1 != 0 {
        return None;
    }
    // Channels and sample size, when given, must agree with STREAMINFO.
    let channels = if ch < 8 { ch + 1 } else { 2 };
    if channels != info.channels {
        return None;
    }
    let bits = [0u8, 8, 12, 0, 16, 20, 24, 32][usize::from(ss)];
    if bits != 0 && bits != info.bps {
        return None;
    }
    // The UTF-8-like coded frame or sample number.
    let mut p = 4usize;
    let lead = b[p];
    let extra = lead.leading_ones() as usize;
    if extra == 1 || extra > 7 {
        return None;
    }
    let mut number = u64::from(if extra == 0 { lead } else { lead & (0x7F >> extra) });
    p += 1;
    for _ in 1..extra.max(1) {
        let c = *b.get(p)?;
        if c & 0xC0 != 0x80 {
            return None;
        }
        number = (number << 6) | u64::from(c & 0x3F);
        p += 1;
    }
    let block = match bs {
        1 => 192,
        2..=5 => 576 << (bs - 2),
        6 => {
            p += 1;
            u64::from(*b.get(p - 1)?) + 1
        }
        7 => {
            p += 2;
            u64::from(u16::from_be_bytes([*b.get(p - 2)?, *b.get(p - 1)?])) + 1
        }
        _ => 256 << (bs - 8),
    };
    p += match sr {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };
    if crc8(b.get(..p)?) != *b.get(p)? || block > info.max_block {
        return None;
    }
    Some(Header { variable, number, block })
}

fn crc8(d: &[u8]) -> u8 {
    let mut c = 0u8;
    for &b in d {
        c ^= b;
        for _ in 0..8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
        }
    }
    c
}

fn crc16_step(crc: u16, b: u8) -> u16 {
    let mut c = crc ^ (u16::from(b) << 8);
    for _ in 0..8 {
        c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
    }
    c
}

/// TITLE, ARTIST and DATE from a Vorbis comment block.
pub(crate) fn vorbis_comment(d: &[u8]) -> Tags {
    let mut t = Tags::default();
    let le = |p: usize| d.get(p..p + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let Some(vendor) = le(0) else { return t };
    let mut p = 4 + vendor;
    let Some(n) = le(p) else { return t };
    p += 4;
    for _ in 0..n.min(1000) {
        let Some(len) = le(p) else { break };
        let Some(s) = d.get(p + 4..p + 4 + len) else { break };
        p += 4 + len;
        let s = String::from_utf8_lossy(s);
        let Some((k, v)) = s.split_once('=') else { continue };
        match k.to_ascii_uppercase().as_str() {
            "TITLE" if t.title.is_none() => t.title = Some(v.to_string()),
            "ARTIST" if t.artist.is_none() => t.artist = Some(v.to_string()),
            "DATE" => t.date = t.date.or_else(|| parse_iso_date(v)),
            _ => {}
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crcs() {
        // CRC-16/UMTS (poly 0x8005, init 0) of "123456789" is 0xFEE8.
        assert_eq!(b"123456789".iter().fold(0, |c, &b| crc16_step(c, b)), 0xFEE8);
        // CRC-8 (poly 0x07, init 0) of "123456789" is 0xF4.
        assert_eq!(crc8(b"123456789"), 0xF4);
    }
}
