//! Deflate (RFC 1951) and Deflate64, for 7z's Deflate and Deflate64
//! coders and ZIP's method 9, and MSZIP for cabinets.
//!
//! Deflate64 is Deflate with three changes, as PKWARE's APPNOTE and the
//! descriptions of it agree: a 64 KiB window, length code 285 taking 16
//! extra bits on a base of 3 (instead of meaning 258), and distance codes
//! 30 and 31 (base 32769 and 49153, 14 extra bits) in use.
//!
//! Written from RFC 1951; the window is the LZMA decoder's ring (so output
//! goes on in pieces and the work limit applies the same way). Codes are
//! read with a 9-bit lookup table and, for longer ones, bit by bit over
//! the canonical code's counts.

use super::lzma::Window;
use super::{Input, Limits, Out, Stop};

/// The bits of the input, least significant first.
struct Bits<'i, 'a> {
    inp: &'i mut Input<'a>,
    buf: u32,
    n: u32,
}

impl Bits<'_, '_> {
    /// Have at least `want` bits, if the input has them (errors are left
    /// for [`Bits::need`] to report).
    fn fill(&mut self, want: u32) {
        while self.n < want {
            match self.inp.byte() {
                Ok(b) => {
                    self.buf |= u32::from(b) << self.n;
                    self.n += 8;
                }
                Err(_) => return,
            }
        }
    }

    fn need(&mut self, want: u32) -> Result<(), Stop> {
        while self.n < want {
            let b = self.inp.byte()?;
            self.buf |= u32::from(b) << self.n;
            self.n += 8;
        }
        Ok(())
    }

    /// The next `k` bits (at most 16).
    fn get(&mut self, k: u32) -> Result<u32, Stop> {
        if k == 0 {
            return Ok(0);
        }
        self.need(k)?;
        let v = self.buf & ((1 << k) - 1);
        self.buf >>= k;
        self.n -= k;
        Ok(v)
    }

    /// Drop the bits up to the next byte boundary.
    fn align(&mut self) {
        let k = self.n % 8;
        self.buf >>= k;
        self.n -= k;
    }

    /// Hand back whole bytes read ahead, so the input stands just past
    /// the last byte used.
    fn give_back(&mut self) {
        let k = self.n / 8;
        let pos = self.inp.pos();
        self.inp.seek(pos - u64::from(k));
        self.buf = 0;
        self.n = 0;
    }
}

const FAST: u32 = 9;

/// A canonical Huffman code.
struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
    /// For the next 9 bits: `symbol << 4 | length`, or 0 for a longer code.
    fast: Vec<u16>,
}

impl Huff {
    /// The code with these lengths (0: unused). Over-subscribed is bad;
    /// incomplete only for a lone code of one bit (as zlib allows), or no
    /// code at all when `empty_ok`.
    fn new(lengths: &[u8], empty_ok: bool) -> Result<Self, Stop> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        let used: u16 = counts.iter().sum();
        let mut left: i32 = 1;
        for &c in &counts[1..] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(Stop::Bad);
            }
        }
        if left > 0 && !(used == 1 && counts[1] == 1 || used == 0 && empty_ok) {
            return Err(Stop::Bad);
        }
        let mut offs = [0u16; 16];
        for l in 1..15 {
            offs[l + 1] = offs[l] + counts[l];
        }
        let mut symbols = vec![0u16; usize::from(used)];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[usize::from(offs[usize::from(l)])] = s as u16;
                offs[usize::from(l)] += 1;
            }
        }
        // The fast table: codes in order of length, then symbol.
        let mut fast = vec![0u16; 1 << FAST];
        let mut code = 0u32;
        let mut k = 0usize;
        for len in 1..=FAST {
            for _ in 0..counts[len as usize] {
                let rev = code.reverse_bits() >> (32 - len);
                let entry = symbols[k] << 4 | len as u16;
                let mut f = rev;
                while f < 1 << FAST {
                    fast[f as usize] = entry;
                    f += 1 << len;
                }
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Ok(Self { counts, symbols, fast })
    }

    fn decode(&self, bits: &mut Bits<'_, '_>) -> Result<u16, Stop> {
        bits.fill(FAST);
        if bits.n >= FAST {
            let e = self.fast[(bits.buf & ((1 << FAST) - 1)) as usize];
            if e != 0 {
                let len = u32::from(e & 15);
                bits.buf >>= len;
                bits.n -= len;
                return Ok(e >> 4);
            }
        }
        // Bit by bit (RFC 1951's canonical order).
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.get(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - first < count {
                return self.symbols.get((index + code - first) as usize).copied().ok_or(Stop::Bad);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(Stop::Bad)
    }
}

const LEN_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u32; 32] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577, 32769, 49153,
];
const DIST_EXTRA: [u8; 32] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14];
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// The longest piece of a match copied before output is handed on (a
/// Deflate64 match can be longer than the window).
const COPY_STEP: u64 = 4096;

/// Inflate one Deflate (or, with `deflate64`, Deflate64) stream from
/// `inp` to `out`: the bytes produced. The input is left just past the
/// stream's last byte.
pub(crate) fn inflate(inp: &mut Input<'_>, out: &mut dyn Out, deflate64: bool, lim: &Limits) -> Result<u64, Stop> {
    let mut win = Window::new(if deflate64 { 1 << 16 } else { 1 << 15 }, lim);
    stream(inp, &mut win, out, deflate64)?;
    Ok(win.produced())
}

/// Inflate one stream into `win`, which may already hold history (an
/// MSZIP block's predecessors), and hand what it adds on to `out`.
fn stream(inp: &mut Input<'_>, win: &mut Window, out: &mut dyn Out, deflate64: bool) -> Result<(), Stop> {
    let mut bits = Bits { inp, buf: 0, n: 0 };
    let dists = if deflate64 { 32 } else { 30 };
    loop {
        let last = bits.get(1)? == 1;
        match bits.get(2)? {
            0 => {
                bits.align();
                let len = bits.get(16)?;
                let nlen = bits.get(16)?;
                if len != !nlen & 0xFFFF {
                    return Err(Stop::Bad);
                }
                for _ in 0..len {
                    let b = bits.get(8)? as u8;
                    win.put(b)?;
                    win.maybe_flush(out)?;
                }
            }
            kind @ (1 | 2) => {
                let (lit, dist) = if kind == 1 { fixed()? } else { dynamic(&mut bits, dists)? };
                block(&mut bits, win, out, &lit, &dist, deflate64)?;
            }
            _ => return Err(Stop::Bad),
        }
        if last {
            break;
        }
    }
    bits.align();
    bits.give_back();
    win.flush(out)
}

/// MSZIP, a cabinet folder's Deflate ([MS-MCI]): each data block is "CK"
/// and then a whole Deflate stream (its last block marked final) of at
/// most 32 KiB, which may refer back into the blocks before it in the
/// folder: the 32 KiB history carries over, the codes don't.
pub(crate) struct Mszip {
    win: Window,
    max_out: u64,
}

impl Mszip {
    pub(crate) fn new(lim: &Limits) -> Self {
        Self { win: Window::new(1 << 15, lim), max_out: lim.max_out }
    }

    /// Decode one block, all of `inp` up to its limit, to exactly `size`
    /// bytes.
    pub(crate) fn block(&mut self, inp: &mut Input<'_>, size: u64, out: &mut dyn Out) -> Result<(), Stop> {
        if size > 1 << 15 || inp.byte()? != b'C' || inp.byte()? != b'K' {
            return Err(Stop::Bad);
        }
        let want = self.win.produced().saturating_add(size);
        // More output than the block records is a fault of the block;
        // more than the work limit allows is not.
        let recorded = want <= self.max_out;
        self.win.set_max_out(want.min(self.max_out));
        match stream(inp, &mut self.win, out, false) {
            Err(Stop::Budget) if recorded => return Err(Stop::Bad),
            r => r?,
        }
        if self.win.produced() != want || inp.pos() != inp.limit() {
            return Err(Stop::Bad);
        }
        Ok(())
    }
}

/// The fixed codes (RFC 1951, 3.2.6): all 32 five-bit distance codes make a
/// whole code, though plain Deflate never uses the last two (a block that
/// does is rejected where it is decoded).
fn fixed() -> Result<(Huff, Huff), Stop> {
    let mut l = [0u8; 288];
    l[..144].fill(8);
    l[144..256].fill(9);
    l[256..280].fill(7);
    l[280..].fill(8);
    let d = [5u8; 32];
    Ok((Huff::new(&l, false)?, Huff::new(&d, false)?))
}

fn dynamic(bits: &mut Bits<'_, '_>, dists: usize) -> Result<(Huff, Huff), Stop> {
    let hlit = bits.get(5)? as usize + 257;
    let hdist = bits.get(5)? as usize + 1;
    let hclen = bits.get(4)? as usize + 4;
    if hlit > 286 || hdist > dists {
        return Err(Stop::Bad);
    }
    let mut cl = [0u8; 19];
    for &o in &ORDER[..hclen] {
        cl[o] = bits.get(3)? as u8;
    }
    let clh = Huff::new(&cl, false)?;
    let mut lens = vec![0u8; hlit + hdist];
    let mut i = 0;
    while i < lens.len() {
        let sym = clh.decode(bits)?;
        let (val, rep) = match sym {
            0..=15 => (sym as u8, 1),
            16 => (*lens.get(i.wrapping_sub(1)).ok_or(Stop::Bad)?, 3 + bits.get(2)? as usize),
            17 => (0, 3 + bits.get(3)? as usize),
            18 => (0, 11 + bits.get(7)? as usize),
            _ => return Err(Stop::Bad),
        };
        if i + rep > lens.len() {
            return Err(Stop::Bad);
        }
        lens[i..i + rep].fill(val);
        i += rep;
    }
    if lens[256] == 0 {
        return Err(Stop::Bad);
    }
    // A block of literals only may have no distance code at all.
    Ok((Huff::new(&lens[..hlit], false)?, Huff::new(&lens[hlit..], true)?))
}

fn block(
    bits: &mut Bits<'_, '_>,
    win: &mut Window,
    out: &mut dyn Out,
    lit: &Huff,
    dist: &Huff,
    deflate64: bool,
) -> Result<(), Stop> {
    loop {
        let sym = lit.decode(bits)?;
        match sym {
            0..=255 => {
                win.put(sym as u8)?;
                win.maybe_flush(out)?;
            }
            256 => return Ok(()),
            257..=285 => {
                let k = usize::from(sym - 257);
                let len = if deflate64 && sym == 285 {
                    3 + u64::from(bits.get(16)?)
                } else {
                    u64::from(LEN_BASE[k]) + u64::from(bits.get(u32::from(LEN_EXTRA[k]))?)
                };
                let d = usize::from(dist.decode(bits)?);
                if d >= if deflate64 { 32 } else { 30 } {
                    return Err(Stop::Bad);
                }
                let distance = u64::from(DIST_BASE[d]) + u64::from(bits.get(u32::from(DIST_EXTRA[d]))?);
                let mut left = len;
                while left > 0 {
                    let n = left.min(COPY_STEP);
                    win.copy(distance, n)?;
                    win.maybe_flush(out)?;
                    left -= n;
                }
            }
            _ => return Err(Stop::Bad),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decomp::Keep;

    fn run(data: &[u8], d64: bool) -> (Result<u64, Stop>, Vec<u8>, u64) {
        let mut inp = Input::slice(data);
        let mut keep = Keep { data: Vec::new(), max: 1 << 26 };
        let r = inflate(&mut inp, &mut keep, d64, &Limits::default());
        (r, keep.data, inp.pos())
    }

    #[test]
    fn agrees_with_miniz() {
        let mut text = Vec::new();
        for i in 0..20_000u32 {
            text.extend_from_slice(format!("line {} of {} ", i % 97, i % 13).as_bytes());
            text.push((i.wrapping_mul(2_654_435_761) >> 24) as u8);
        }
        for level in [0u8, 1, 6, 9] {
            let mut z = miniz_oxide::deflate::compress_to_vec(&text, level);
            let n = z.len() as u64;
            z.extend_from_slice(b"trailing");
            let (r, got, used) = run(&z, false);
            assert_eq!(r, Ok(text.len() as u64), "level {level}");
            assert_eq!(got, text);
            assert_eq!(used, n);
        }
    }

    #[test]
    fn damage_is_caught_or_bounded() {
        let text: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8 ^ (i / 7) as u8).collect();
        let z = miniz_oxide::deflate::compress_to_vec(&text, 6);
        let (r, _, _) = run(&z[..z.len() / 2], false);
        assert_eq!(r, Err(Stop::Truncated));
        for i in (0..z.len()).step_by(37) {
            let mut bad = z.clone();
            bad[i] ^= 0x5A;
            let _ = run(&bad, false);
            let _ = run(&bad, true);
        }
    }

    #[test]
    fn deflate64_long_match_and_far_distance() {
        // A fixed-code block by hand: literal 'a', then a match of
        // length code 285 (16 extra bits: 3 + 1000) at distance 1, then
        // end of block.
        let mut w = BitWriter::default();
        w.put(1, 1); // last
        w.put(1, 2); // fixed
        w.code(0x30 + u32::from(b'a'), 8);
        w.code(0xC0 + (285 - 280), 8);
        w.put(1000, 16);
        w.code(0, 5); // distance code 0: 1
        w.code(0, 7); // 256
        let (r, got, _) = run(&w.done(), true);
        assert_eq!(r, Ok(1004));
        assert!(got.iter().all(|&b| b == b'a'));
        // In plain Deflate, 285 means 258 and takes no extra bits: the
        // same bits mean something else (and here run out).
        assert_ne!(run(&w.done(), false).0, Ok(1004));
    }

    #[test]
    fn plain_deflate_fixed_codes() {
        // Fixed codes in plain Deflate (what encoders use for short data):
        // 'a', then length 4 at distance 1, then end of block.
        let mut w = BitWriter::default();
        w.put(1, 1);
        w.put(1, 2);
        w.code(0x30 + u32::from(b'a'), 8);
        w.code(258 - 256, 7);
        w.code(0, 5);
        w.code(0, 7);
        let (r, got, _) = run(&w.done(), false);
        assert_eq!(r, Ok(5));
        assert_eq!(got, b"aaaaa");
        // Distance code 30 exists only in Deflate64.
        let mut w = BitWriter::default();
        w.put(1, 1);
        w.put(1, 2);
        w.code(0x30 + u32::from(b'a'), 8);
        w.code(258 - 256, 7);
        w.code(30, 5);
        w.put(0, 14);
        w.code(0, 7);
        assert_eq!(run(&w.done(), false).0, Err(Stop::Bad));
    }

    #[derive(Default)]
    struct BitWriter {
        out: Vec<u8>,
        acc: u32,
        n: u32,
    }

    impl BitWriter {
        fn put(&mut self, v: u32, k: u32) {
            for i in 0..k {
                self.acc |= ((v >> i) & 1) << self.n;
                self.n += 1;
                if self.n == 8 {
                    self.out.push(self.acc as u8);
                    self.acc = 0;
                    self.n = 0;
                }
            }
        }
        /// A Huffman code, most significant bit first.
        fn code(&mut self, c: u32, len: u32) {
            for i in (0..len).rev() {
                self.put((c >> i) & 1, 1);
            }
        }
        fn done(&self) -> Vec<u8> {
            let mut o = self.out.clone();
            if self.n > 0 {
                o.push(self.acc as u8);
            }
            o
        }
    }
}
