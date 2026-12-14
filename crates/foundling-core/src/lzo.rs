//! LZO1X, the compression Linux's Btrfs uses with `compress=lzo`, and the
//! framing Btrfs wraps it in.
//!
//! Written from the stream format as the Linux kernel documents it
//! (`Documentation/staging/lzo.rst`) and the Btrfs "Compression" page.
//!
//! An LZO1X stream is a series of instructions. Each copies a run of
//! literal bytes from the input, or a block of earlier output (a match: a
//! length and a distance back). After every instruction except a long
//! literal run, 0 to 3 literals follow; how many (the *state*: 0 to 3, or
//! 4 after a literal run of four or more) changes what the next opcode
//! 0..15 means. The stream ends with a block copy from distance 16384 (the
//! three bytes `11 00 00`). Version 1 (LZO-RLE, `17 01` first) adds runs
//! of zeros; Btrfs writes version 0, but the kernel reads both, so both are
//! read here.
//!
//! The data comes from damaged or deleted files, so decoding is strictly
//! bounded: output never grows past a limit the caller gives, every length
//! and distance is checked, every step consumes input, and anything that
//! doesn't add up is an error, never a guess.

use std::fmt;

/// Why an LZO1X stream or a Btrfs LZO extent couldn't be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzoError {
    /// The input ends inside an instruction or before the end marker.
    Truncated,
    /// A block copy reaches back before the start of the output.
    BadDistance,
    /// It decodes to more than the limit allows.
    TooLong,
    /// A bitstream version other than 0 or 1.
    BadVersion,
    /// Bytes follow the end marker.
    TrailingInput,
    /// The Btrfs framing doesn't add up (a segment length of 0 or longer
    /// than any sector could compress to, an impossible sector size).
    BadFrame,
}

impl fmt::Display for LzoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LzoError::Truncated => "the LZO stream ends early",
            LzoError::BadDistance => "an LZO block copy reaches before the start",
            LzoError::TooLong => "the LZO stream decodes to more than allowed",
            LzoError::BadVersion => "unknown LZO bitstream version",
            LzoError::TrailingInput => "bytes after the end of the LZO stream",
            LzoError::BadFrame => "the Btrfs LZO framing is damaged",
        })
    }
}

impl std::error::Error for LzoError {}

/// Decode one LZO1X stream that must decode to at most `max_out` bytes.
pub fn decompress(input: &[u8], max_out: usize) -> Result<Vec<u8>, LzoError> {
    let mut out = Vec::new();
    decompress_into(input, &mut out, max_out)?;
    Ok(out)
}

/// Decode one LZO1X stream onto the end of `out`, adding at most
/// `max_new` bytes. Block copies reach only into what this stream wrote.
/// On error, `out` may hold part of the stream's output.
fn decompress_into(input: &[u8], out: &mut Vec<u8>, max_new: usize) -> Result<(), LzoError> {
    let base = out.len();
    let limit = base.checked_add(max_new).ok_or(LzoError::TooLong)?;
    let mut r = Input { b: input, at: 0 };
    let mut v1 = false;
    if input.len() >= 5 && input[0] == 17 {
        match input[1] {
            0 => {}
            1 => v1 = true,
            _ => return Err(LzoError::BadVersion),
        }
        r.at = 2;
    }
    let mut state: u8 = 0;
    // The first byte may be a literal run of its own.
    let first = r.peek()?;
    if first > 17 {
        r.at += 1;
        let n = usize::from(first - 17);
        literals(&mut r, out, n, limit)?;
        state = if n < 4 { n as u8 } else { 4 };
    }
    loop {
        let op = r.byte()?;
        let (len, dist, s): (usize, usize, u8);
        match op {
            0..=15 if state == 0 => {
                // Long literal run.
                let n = 3 + if op == 0 { r.ext_len(15, limit)? } else { usize::from(op) };
                literals(&mut r, out, n, limit)?;
                state = 4;
                continue;
            }
            0..=15 => {
                let h = usize::from(r.byte()?);
                let d = usize::from(op >> 2) & 3;
                (len, dist) = if state == 4 { (3, (h << 2) + d + 2049) } else { (2, (h << 2) + d + 1) };
                s = op & 3;
            }
            16..=31 => {
                // Version 1: H = 1 and all 14 distance bits set is a run of
                // zeros, its length in LLL and a fourth byte.
                if v1
                    && op & 8 != 0
                    && let Some(&[lo, hi, x]) = r.b.get(r.at..r.at.saturating_add(3))
                    && u16::from_le_bytes([lo, hi]) >> 2 == 0x3fff
                {
                    r.at += 3;
                    let n = ((usize::from(x) << 3) | usize::from(op & 7)) + 4;
                    let end = out.len().checked_add(n).filter(|&e| e <= limit).ok_or(LzoError::TooLong)?;
                    out.resize(end, 0);
                    let s = lo & 3;
                    literals(&mut r, out, usize::from(s), limit)?;
                    state = s;
                    continue;
                }
                let n = 2 + if op & 7 == 0 { r.ext_len(7, limit)? } else { usize::from(op & 7) };
                let w = r.le16()?;
                let d = 16384 + (usize::from(op & 8) << 11) + usize::from(w >> 2);
                if d == 16384 {
                    // End of stream.
                    return if r.at == input.len() { Ok(()) } else { Err(LzoError::TrailingInput) };
                }
                (len, dist, s) = (n, d, (w & 3) as u8);
            }
            32..=63 => {
                let n = 2 + if op & 31 == 0 { r.ext_len(31, limit)? } else { usize::from(op & 31) };
                let w = r.le16()?;
                (len, dist, s) = (n, usize::from(w >> 2) + 1, (w & 3) as u8);
            }
            64..=127 => {
                let h = usize::from(r.byte()?);
                len = 3 + usize::from((op >> 5) & 1);
                dist = (h << 3) + usize::from((op >> 2) & 7) + 1;
                s = op & 3;
            }
            128..=255 => {
                let h = usize::from(r.byte()?);
                len = 5 + usize::from((op >> 5) & 3);
                dist = (h << 3) + usize::from((op >> 2) & 7) + 1;
                s = op & 3;
            }
        }
        copy_match(out, base, dist, len, limit)?;
        literals(&mut r, out, usize::from(s), limit)?;
        state = s;
    }
}

struct Input<'a> {
    b: &'a [u8],
    at: usize,
}

impl Input<'_> {
    fn peek(&self) -> Result<u8, LzoError> {
        self.b.get(self.at).copied().ok_or(LzoError::Truncated)
    }

    fn byte(&mut self) -> Result<u8, LzoError> {
        let v = self.peek()?;
        self.at += 1;
        Ok(v)
    }

    fn le16(&mut self) -> Result<u16, LzoError> {
        let lo = self.byte()?;
        let hi = self.byte()?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// An extended length: `base`, plus 255 for every zero byte, plus the
    /// first non-zero byte. More than `limit` can never fit the output.
    fn ext_len(&mut self, base: usize, limit: usize) -> Result<usize, LzoError> {
        let mut n = base;
        loop {
            let b = self.byte()?;
            if b != 0 {
                return n.checked_add(usize::from(b)).filter(|&n| n <= limit).ok_or(LzoError::TooLong);
            }
            n = n.checked_add(255).filter(|&n| n <= limit).ok_or(LzoError::TooLong)?;
        }
    }
}

/// Copy `n` literal bytes from the input.
fn literals(r: &mut Input<'_>, out: &mut Vec<u8>, n: usize, limit: usize) -> Result<(), LzoError> {
    if n == 0 {
        return Ok(());
    }
    if out.len().checked_add(n).is_none_or(|e| e > limit) {
        return Err(LzoError::TooLong);
    }
    let end = r.at.checked_add(n).ok_or(LzoError::Truncated)?;
    let src = r.b.get(r.at..end).ok_or(LzoError::Truncated)?;
    out.extend_from_slice(src);
    r.at = end;
    Ok(())
}

/// Copy `len` bytes from `dist` back (the copy may overlap what it writes).
fn copy_match(out: &mut Vec<u8>, base: usize, dist: usize, len: usize, limit: usize) -> Result<(), LzoError> {
    if dist == 0 || dist > out.len() - base {
        return Err(LzoError::BadDistance);
    }
    if out.len().checked_add(len).is_none_or(|e| e > limit) {
        return Err(LzoError::TooLong);
    }
    let from = out.len() - dist;
    if dist >= len {
        out.extend_from_within(from..from + len);
    } else {
        for i in 0..len {
            let b = out[from + i];
            out.push(b);
        }
    }
    Ok(())
}

/// The most an LZO1X stream of one `sector` can take: its worst case for
/// incompressible data.
fn worst_segment(sector: usize) -> usize {
    sector + sector / 16 + 64 + 3
}

/// Decode a Btrfs LZO extent (regular or inline) holding at most `limit`
/// bytes, with the file system's `sector` size.
///
/// The layout: a 4-byte little-endian total length (this header
/// included), then segments, each a 4-byte little-endian length and an
/// LZO1X stream decoding to at most one sector. Each segment is decoded on
/// its own. A segment header never straddles a sector: when fewer than 4
/// bytes are left in the sector, the rest of it is padding.
///
/// Returns the bytes decoded, and whether decoding went to the end. On
/// error, the bytes are those of the segments before the damaged one, all
/// good; the damaged segment's are left out.
pub fn decompress_btrfs(input: &[u8], sector: u32, limit: usize) -> (Vec<u8>, Result<(), LzoError>) {
    let mut out = Vec::new();
    let res = btrfs_segments(input, sector, limit, &mut out);
    out.truncate(limit);
    (out, res)
}

fn btrfs_segments(input: &[u8], sector: u32, limit: usize, out: &mut Vec<u8>) -> Result<(), LzoError> {
    if !(4096..=65536).contains(&sector) || !sector.is_power_of_two() {
        return Err(LzoError::BadFrame);
    }
    let sector = sector as usize;
    let le32 = |at: usize| -> Option<usize> {
        let b = input.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let total = le32(0).ok_or(LzoError::Truncated)?;
    if total < 4 {
        return Err(LzoError::BadFrame);
    }
    // A total past the stored bytes: what's there is still decoded, and the
    // shortfall reported.
    let end = total.min(input.len());
    let mut pos = 4usize;
    while pos < end && out.len() < limit {
        let seg_len = le32(pos).filter(|_| pos + 4 <= end).ok_or(LzoError::Truncated)?;
        pos += 4;
        if seg_len == 0 || seg_len > worst_segment(sector) {
            return Err(LzoError::BadFrame);
        }
        let seg_end = pos.checked_add(seg_len).filter(|&e| e <= end).ok_or(LzoError::Truncated)?;
        let before = out.len();
        if let Err(e) = decompress_into(&input[pos..seg_end], out, sector) {
            out.truncate(before);
            return Err(e);
        }
        pos = seg_end;
        let left = sector - pos % sector;
        if left < 4 {
            pos += left;
        }
    }
    if total > input.len() && out.len() < limit {
        return Err(LzoError::Truncated);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const END: [u8; 3] = [0x11, 0, 0];

    fn stream(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn empty_stream_and_end_marker() {
        assert_eq!(decompress(&END, 100), Ok(vec![]));
        // End marker with an extended length and state bits still ends it.
        assert_eq!(decompress(&[0x10, 0, 5, 3, 0], 1000), Ok(vec![]));
        assert_eq!(decompress(&[], 100), Err(LzoError::Truncated));
        assert_eq!(decompress(&[0x11, 0], 100), Err(LzoError::Truncated));
        assert_eq!(decompress(&[0x11, 0, 0, 0], 100), Err(LzoError::TrailingInput));
    }

    #[test]
    fn first_byte_literals() {
        // 18..20: 1..3 literals, state 1..3.
        assert_eq!(decompress(&stream(&[&[18], b"a", &END]), 10), Ok(b"a".to_vec()));
        assert_eq!(decompress(&stream(&[&[20], b"abc", &END]), 10), Ok(b"abc".to_vec()));
        // 21..255: 4..238 literals.
        assert_eq!(decompress(&stream(&[&[21], b"abcd", &END]), 10), Ok(b"abcd".to_vec()));
        let lit = vec![7u8; 238];
        assert_eq!(decompress(&stream(&[&[255], &lit, &END]), 238), Ok(lit.clone()));
        assert_eq!(decompress(&stream(&[&[255], &lit, &END]), 237), Err(LzoError::TooLong));
        // First byte 0..15 at state 0: a long literal run.
        assert_eq!(decompress(&stream(&[&[1], b"abcd", &END]), 10), Ok(b"abcd".to_vec()));
        // 3 + 15 + 255 * 2 + 7 = 535 literals.
        let lit = vec![9u8; 535];
        assert_eq!(decompress(&stream(&[&[0, 0, 0, 7], &lit, &END]), 1000), Ok(lit));
        // First byte 16 copies from an empty dictionary.
        assert_eq!(decompress(&[0x10, 1, 4, 0x11, 0, 0], 100), Err(LzoError::BadDistance));
    }

    #[test]
    fn short_matches_after_literals() {
        // State 1..3 then 0000DDSS: 2 bytes from (H << 2) + D + 1 back.
        // "ab" + copy 2 from 2 back (D=1, H=0) + 1 literal "c".
        let s = stream(&[&[19], b"ab", &[0b0000_0101, 0], b"c", &END]);
        assert_eq!(decompress(&s, 100), Ok(b"ababc".to_vec()));
        // After that literal (state 1) another one: H=1, D=0 → distance 5.
        let s = stream(&[&[19], b"ab", &[0b0000_0101, 0], b"c", &[0b0000_0000, 1], &END]);
        assert_eq!(decompress(&s, 100), Ok(b"ababcab".to_vec()));
        // State 4 then 0000DDSS: 3 bytes from (H << 2) + D + 2049 back.
        let lit: Vec<u8> = (0..2100u32).map(|i| (i * 7 % 251) as u8).collect();
        // 2100 = 3 + 15 + 255 * 8 + 42: the opcode and 8 zero bytes, then 42.
        let mut s = vec![0u8; 9];
        s.push(42);
        s.extend(&lit);
        // distance 2049 + (3 << 2) + 2 = 2063.
        s.extend([0b0000_1000 | 2, 3]);
        s.extend(b"xy");
        s.extend(END);
        let mut want = lit.clone();
        let at = want.len() - 2063;
        want.extend_from_within(at..at + 3);
        want.extend(b"xy");
        assert_eq!(decompress(&s, 10_000), Ok(want));
    }

    #[test]
    fn m2_matches() {
        // 01LDDDSS: 3 + L bytes, distance (H << 3) + D + 1.
        let s = stream(&[&[21], b"abcd", &[0b0110_1100, 0], &END]);
        // L=1 → 4 bytes, D=3 → distance 4.
        assert_eq!(decompress(&s, 100), Ok(b"abcdabcd".to_vec()));
        // 1LLDDDSS: 5 + L bytes, distance 1 (a run), 2 literals after.
        let s = stream(&[&[18], b"z", &[0b1110_0010, 0], b"!?", &END]);
        assert_eq!(decompress(&s, 100), Ok(b"zzzzzzzzz!?".to_vec()));
    }

    #[test]
    fn m3_and_m4_matches() {
        // 001LLLLL: 2 + L bytes, distance D + 1 from the LE16.
        let s = stream(&[&[21], b"wxyz", &[0b0010_0011], &((3u16 << 2) | 1).to_le_bytes(), b"!", &END]);
        assert_eq!(decompress(&s, 100), Ok(b"wxyzwxyzw!".to_vec()));
        // Extended: L=0 → 2 + 31 + 255 + 4 = 292 bytes of a 1-byte run.
        let s = stream(&[&[18], b"q", &[0b0010_0000, 0, 4], &0u16.to_le_bytes(), &END]);
        assert_eq!(decompress(&s, 1000), Ok(vec![b'q'; 293]));
        // 0001HLLL: distance 16384 + (H << 14) + D.
        let lit: Vec<u8> = (0..20_000u32).map(|i| (i * 13 % 241) as u8).collect();
        let n = lit.len() - 18;
        let mut s = vec![0u8; n / 255 + 1];
        s.push((n % 255) as u8); // 19,982 = 255 * 78 + 92
        s.extend(&lit);
        // H=0, L=5 → 7 bytes, D=100 → 16484 back.
        s.push(0b0001_0101);
        s.extend((100u16 << 2).to_le_bytes());
        // H=1 is 32768 + D: too far in 20,000 bytes.
        let mut far = s.clone();
        s.extend(END);
        let mut want = lit.clone();
        let at = want.len() - 16484;
        want.extend_from_within(at..at + 7);
        assert_eq!(decompress(&s, 100_000), Ok(want));
        far.extend([0b0001_1101, 0, 0]);
        far.extend(END);
        assert_eq!(decompress(&far, 100_000), Err(LzoError::BadDistance));
    }

    #[test]
    fn version_one_zero_runs() {
        // 17 01, then "ab", a zero run of ((2 << 3) | 3) + 4 = 23, one literal.
        let s = stream(&[&[17, 1, 19], b"ab", &[0b0001_1011, 0xfd, 0xff, 2], b"c", &END]);
        let mut want = b"ab".to_vec();
        want.extend([0; 23]);
        want.push(b'c');
        assert_eq!(decompress(&s, 100), Ok(want));
        // In version 0 the same bytes are a copy from 49151 back.
        let s0 = stream(&[&[19], b"ab", &[0b0001_1011, 0xfd, 0xff, 2], b"c", &END]);
        assert_eq!(decompress(&s0, 100), Err(LzoError::BadDistance));
        assert_eq!(decompress(&[17, 2, 18, b'a', 0x11, 0, 0], 100), Err(LzoError::BadVersion));
        assert_eq!(decompress(&[17, 0, 18, b'a', 0x11, 0, 0], 100), Ok(b"a".to_vec()));
    }

    #[test]
    fn hostile_streams_fail_cleanly() {
        // Distance before the start.
        assert_eq!(decompress(&[18, b'a', 0b0100_0100, 0, 0x11, 0, 0], 100), Err(LzoError::BadDistance));
        // Output past the limit, by literal and by match.
        assert_eq!(decompress(&[21, 1, 2, 3, 4, 0x11, 0, 0], 3), Err(LzoError::TooLong));
        assert_eq!(decompress(&[18, b'a', 0b1110_0000, 0, 0x11, 0, 0], 5), Err(LzoError::TooLong));
        // A huge extended length is refused before reading on.
        let mut s = vec![18, b'a', 0b0010_0000];
        s.extend(vec![0u8; 10_000]);
        assert_eq!(decompress(&s, 1 << 20), Err(LzoError::TooLong));
        assert_eq!(decompress(&s, usize::MAX), Err(LzoError::Truncated));
        // Truncated anywhere: never a panic.
        let good = stream(&[&[21], b"abcd", &[0b0110_1100, 0], &[0b0010_0011], &4u16.to_le_bytes(), &END]);
        assert!(decompress(&good, 100).is_ok());
        for cut in 0..good.len() {
            assert!(decompress(&good[..cut], 100).is_err(), "{cut}");
        }
        // Random bytes.
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..20_000 {
            let n = (x % 64) as usize;
            let v: Vec<u8> = (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            if let Ok(o) = decompress(&v, 4096) {
                assert!(o.len() <= 4096);
            }
            let (o, _) = decompress_btrfs(&v, 4096, 8192);
            assert!(o.len() <= 8192);
        }
    }

    fn literal_segment(data: &[u8]) -> Vec<u8> {
        // Long literal run then end.
        let n = data.len() - 3;
        let mut s = if n <= 15 {
            vec![n as u8]
        } else {
            let r = n - 15;
            let mut v = vec![0u8; 1 + (r - 1) / 255];
            v.push((r - (r - 1) / 255 * 255) as u8);
            v
        };
        s.extend(data);
        s.extend(END);
        s
    }

    fn frame(segs: &[Vec<u8>], sector: usize) -> Vec<u8> {
        let mut out = vec![0u8; 4];
        for s in segs {
            let left = sector - out.len() % sector;
            if left < 4 {
                out.resize(out.len() + left, 0);
            }
            out.extend((s.len() as u32).to_le_bytes());
            out.extend(s);
        }
        let total = out.len() as u32;
        out[..4].copy_from_slice(&total.to_le_bytes());
        out
    }

    #[test]
    fn btrfs_framing_with_padding() {
        let data: Vec<u8> = (0..4096 * 2 + 100).map(|i| (i % 253) as u8).collect();
        // The first segment ends 1, 2, 3, 4 bytes before the sector's end
        // (after 4 + 4 + its length), then exactly at it.
        for gap in [1usize, 2, 3, 4, 4096] {
            let first_len = 4096 - 8 - gap % 4096; // stored bytes of segment 1
            // A literal segment of n bytes takes n + 5 + its zero bytes.
            let n = (first_len - 40..first_len).find(|&n| literal_segment(&data[..n]).len() == first_len).unwrap();
            let segs = vec![
                literal_segment(&data[..n]),
                literal_segment(&data[n..n + 4096]),
                literal_segment(&data[n + 4096..]),
            ];
            let f = frame(&segs, 4096);
            let (out, res) = decompress_btrfs(&f, 4096, data.len());
            assert_eq!(res, Ok(()), "gap {gap}");
            assert_eq!(out, data, "gap {gap}");
            // A limit cuts the output.
            let (out, res) = decompress_btrfs(&f, 4096, 5000);
            assert_eq!((res, out.as_slice()), (Ok(()), &data[..5000]));
        }
    }

    #[test]
    fn btrfs_framing_damage() {
        let data = b"Foundling reads Btrfs LZO".repeat(100);
        let segs = vec![literal_segment(&data[..2000]), literal_segment(&data[2000..])];
        let f = frame(&segs, 4096);
        assert_eq!(decompress_btrfs(&f, 4096, 10_000), (data.clone(), Ok(())));
        // Bad sector sizes.
        assert_eq!(decompress_btrfs(&f, 1000, 10_000).1, Err(LzoError::BadFrame));
        assert_eq!(decompress_btrfs(&f, 2048, 10_000).1, Err(LzoError::BadFrame));
        // A segment decoding to more than a sector.
        let big = frame(&[literal_segment(&vec![1u8; 4097])], 4096);
        assert_eq!(decompress_btrfs(&big, 4096, 10_000), (vec![], Err(LzoError::TooLong)));
        // Damage in the second segment keeps the first.
        let mut bad = f.clone();
        let second = 4 + 4 + segs[0].len() + 4;
        bad[second] = 0x10; // a copy from before the start
        bad[second + 1] = 1;
        assert_eq!(decompress_btrfs(&bad, 4096, 10_000), (data[..2000].to_vec(), Err(LzoError::BadDistance)));
        // Cut short: the total says more than is there.
        let (out, res) = decompress_btrfs(&f[..f.len() - 10], 4096, 10_000);
        assert_eq!((out.as_slice(), res), (&data[..2000], Err(LzoError::Truncated)));
        // Zero and oversized segment lengths, tiny totals, short headers.
        let mut z = f.clone();
        z[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress_btrfs(&z, 4096, 10_000).1, Err(LzoError::BadFrame));
        z[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decompress_btrfs(&z, 4096, 10_000).1, Err(LzoError::BadFrame));
        let mut t = f.clone();
        t[..4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(decompress_btrfs(&t, 4096, 10_000).1, Err(LzoError::BadFrame));
        t[..4].copy_from_slice(&6u32.to_le_bytes());
        assert_eq!(decompress_btrfs(&t, 4096, 10_000).1, Err(LzoError::Truncated));
        assert_eq!(decompress_btrfs(&f[..3], 4096, 10_000).1, Err(LzoError::Truncated));
        // Nothing past the header.
        assert_eq!(decompress_btrfs(&4u32.to_le_bytes(), 4096, 10), (vec![], Ok(())));
        // Trailing bytes inside a segment.
        let mut seg = literal_segment(b"abcdef");
        seg.push(0);
        assert_eq!(decompress_btrfs(&frame(&[seg], 4096), 4096, 100).1, Err(LzoError::TrailingInput));
    }

    /// Data the testkit's compressor (written apart from this decoder)
    /// turns into every instruction there is.
    fn every_instruction() -> Vec<u8> {
        let rnd = |seed, n| foundling_testkit::pattern::bytes(seed, n);
        // A short first literal run, then a match.
        let mut d = rnd(1, 20);
        d.extend(b"hello hello hello");
        d.extend(rnd(8, 200));
        // A 3-byte match from 2..3 KiB back, after a long literal run.
        d.extend(b"XYZa");
        d.extend(rnd(2, 2200));
        d.extend(b"XYZb");
        // A match, one literal, then a 2-byte match within 1 KiB.
        d.extend(b"PQr");
        d.extend(rnd(3, 100));
        d.extend(&d[d.len() - 60..d.len() - 50].to_vec());
        d.push(b'k');
        d.extend(b"PQs");
        d.extend(rnd(4, 40));
        // Short and long runs, long matches near and far.
        d.extend([0u8; 1000]);
        d.extend(b"abcabcabcabcabcab");
        d.extend(rnd(5, 40_000));
        // From 16..32 KiB back (H = 0) and from 32..48 KiB back (H = 1).
        let far = d[d.len() - 19_000..d.len() - 18_900].to_vec();
        d.extend(&far);
        d.extend(rnd(6, 10));
        let far = d[d.len() - 39_000..d.len() - 38_990].to_vec();
        d.extend(&far);
        d.extend(rnd(7, 3));
        d
    }

    #[test]
    fn decodes_the_testkit_compressor() {
        let d = every_instruction();
        let (s, c) = foundling_testkit::compress::lzo1x_counted(&d);
        assert!(
            [c.first_literals, c.long_literals, c.m1_near, c.m1_far, c.m2, c.m3, c.m4, c.short_literals, c.extended]
                .iter()
                .all(|&n| n > 0),
            "{c:?}"
        );
        assert!(decompress(&s, d.len()) == Ok(d.clone()));
        assert_eq!(decompress(&s, d.len() - 1), Err(LzoError::TooLong));
        // Many shapes and sizes.
        for seed in 0..40u64 {
            let len = [0, 1, 3, 4, 17, 238, 239, 4095, 4096, 9000, 70_000][seed as usize % 11];
            let mut d = foundling_testkit::compress::sample(seed, len);
            if seed % 3 == 0 {
                // Few symbols: lots of short matches.
                d.iter_mut().for_each(|b| *b %= 3);
            }
            let s = foundling_testkit::compress::lzo1x(&d);
            assert!(decompress(&s, d.len()) == Ok(d.clone()), "seed {seed}");
            // Every cut is an error, never a panic or a wrong success.
            for cut in [0, 1, s.len() / 2, s.len() - 1] {
                assert!(decompress(&s[..cut], d.len()).is_err(), "seed {seed} cut {cut}");
            }
        }
    }

    #[test]
    fn decodes_testkit_btrfs_frames() {
        let d = every_instruction();
        let chunk = &d[..d.len().min(40_000)];
        let f = foundling_testkit::btrfs::lzo_btrfs(chunk, 4096);
        assert!(f.len() < chunk.len());
        assert!(decompress_btrfs(&f, 4096, chunk.len()) == (chunk.to_vec(), Ok(())));
        // Bigger sectors: segments of 16 KiB.
        let f = foundling_testkit::btrfs::lzo_btrfs(chunk, 16384);
        assert!(decompress_btrfs(&f, 16384, chunk.len()) == (chunk.to_vec(), Ok(())));
        // Read with the wrong sector size, the 16 KiB segments are too long.
        assert!(decompress_btrfs(&f, 4096, chunk.len()).1.is_err());
    }
}
