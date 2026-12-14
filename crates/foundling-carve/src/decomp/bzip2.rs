//! bzip2, from its documented format: a `BZh1`…`BZh9` header, blocks
//! (each a 48-bit marker, the CRC of its output, the Burrows–Wheeler
//! start pointer, the byte values in use, 2–6 Huffman tables and the
//! selectors choosing one per 50 symbols, then move-to-front and run
//! length coded symbols), and an end marker with the CRC combined from
//! every block's. Markers aren't byte-aligned; the stream is padded to a
//! byte only at its very end.
//!
//! Every block is decoded (Huffman, run lengths, move-to-front, the
//! inverse transform, the first run-length stage) and its CRC checked;
//! then the combined CRC. Old "randomised" blocks (bzip2 0.9.0) are
//! [`Stop::Unsupported`].

use super::crc::BzCrc;
use super::{Input, Limits, Out, Stop};

const BLOCK: u64 = 0x3141_5926_5359;
const END: u64 = 0x1772_4538_5090;
/// Symbols per selector.
const GROUP: usize = 50;
/// Selectors bzip2 itself keeps (it reads more, and ignores them).
const MAX_SELECTORS: usize = 18_002;
const MAX_CODE: usize = 20;
/// Codes this long or shorter are looked up in one step.
const FAST: u32 = 10;

/// Bits, most significant first. Past the input's end it reads zeros,
/// and using any of them is the input's error ([`Stop::Truncated`]).
struct Bits<'i, 'a> {
    inp: &'i mut Input<'a>,
    acc: u64,
    n: u32,
    /// The last `phantom` of the `n` bits aren't real.
    phantom: u32,
    err: Stop,
}

impl<'i, 'a> Bits<'i, 'a> {
    fn new(inp: &'i mut Input<'a>) -> Self {
        Self { inp, acc: 0, n: 0, phantom: 0, err: Stop::Truncated }
    }

    #[inline]
    fn fill(&mut self, k: u32) {
        while self.n < k {
            self.acc <<= 8;
            match self.inp.byte() {
                Ok(b) => self.acc |= u64::from(b),
                Err(e) => {
                    self.phantom += 8;
                    self.err = e;
                }
            }
            self.n += 8;
        }
    }

    #[inline]
    fn skip(&mut self, k: u32) -> Result<(), Stop> {
        self.n -= k;
        if self.n < self.phantom { Err(self.err) } else { Ok(()) }
    }

    /// The next `k` bits (at most 32) without using them.
    #[inline]
    fn peek(&mut self, k: u32) -> u32 {
        self.fill(k);
        ((self.acc >> (self.n - k)) & ((1u64 << k) - 1)) as u32
    }

    /// The next `k` bits (at most 32).
    #[inline]
    fn get(&mut self, k: u32) -> Result<u32, Stop> {
        let v = self.peek(k);
        self.skip(k)?;
        Ok(v)
    }

    /// The input offset, in bits, of the next unused bit.
    fn bit_pos(&self) -> u64 {
        (self.inp.pos() * 8).saturating_sub(u64::from(self.n.saturating_sub(self.phantom)))
    }

    /// Where the next unused whole byte is in the input.
    fn byte_pos(&self) -> u64 {
        self.inp.pos() - u64::from((self.n - self.phantom.min(self.n)) / 8)
    }
}

/// One Huffman table: canonical codes from code lengths, in order of
/// length then symbol (as bzip2 assigns them).
struct Table {
    /// For the next [`FAST`] bits: `symbol << 5 | length`, or 0.
    fast: Vec<u16>,
    count: [u16; MAX_CODE + 1],
    /// Symbols by code.
    sorted: Vec<u16>,
}

impl Table {
    fn new(lens: &[u8]) -> Result<Self, Stop> {
        let mut count = [0u16; MAX_CODE + 1];
        for &l in lens {
            count[usize::from(l)] += 1;
        }
        // An over-full code can't come from an encoder.
        let room: u64 = (1..=MAX_CODE).map(|l| u64::from(count[l]) << (MAX_CODE - l)).sum();
        if room > 1 << MAX_CODE {
            return Err(Stop::Bad);
        }
        let mut sorted = Vec::with_capacity(lens.len());
        for l in 1..=MAX_CODE as u8 {
            sorted.extend((0..lens.len()).filter(|&s| lens[s] == l).map(|s| s as u16));
        }
        let mut fast = vec![0u16; 1 << FAST];
        let mut code = 0u32;
        let mut i = 0usize;
        for l in 1..=FAST {
            for _ in 0..count[l as usize] {
                let sym = sorted[i];
                i += 1;
                let shift = FAST - l;
                for e in &mut fast[(code << shift) as usize..((code + 1) << shift) as usize] {
                    *e = sym << 5 | l as u16;
                }
                code += 1;
            }
            code <<= 1;
        }
        Ok(Self { fast, count, sorted })
    }

    #[inline]
    fn decode(&self, bits: &mut Bits<'_, '_>) -> Result<usize, Stop> {
        let e = self.fast[bits.peek(FAST) as usize];
        if e != 0 {
            bits.skip(u32::from(e & 31))?;
            return Ok(usize::from(e >> 5));
        }
        // A longer code: one bit at a time.
        let (mut code, mut first, mut index) = (0i64, 0i64, 0i64);
        for l in 1..=MAX_CODE {
            code |= i64::from(bits.get(1)?);
            let count = i64::from(self.count[l]);
            if code - first < count {
                return Ok(usize::from(self.sorted[(index + code - first) as usize]));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(Stop::Bad)
    }
}

/// What comes out of a block: the first run-length stage undone, into
/// the block's CRC and on to `out`.
struct Emit<'o> {
    out: &'o mut dyn Out,
    crc: BzCrc,
    buf: Vec<u8>,
    produced: u64,
    max_out: u64,
}

impl Emit<'_> {
    #[inline]
    fn push(&mut self, b: u8, n: usize) -> Result<(), Stop> {
        self.produced += n as u64;
        if self.produced > self.max_out {
            return Err(Stop::Budget);
        }
        for _ in 0..n {
            self.crc.byte(b);
            self.buf.push(b);
        }
        if self.buf.len() >= 1 << 16 {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Stop> {
        let r = self.out.put(&self.buf);
        self.buf.clear();
        r
    }
}

/// What a block's first stage found: its CRC as recorded, the transform's
/// start, how often each byte value occurs, and whether every selector
/// was used (an encoder writes exactly as many as it needs).
struct Coded {
    want: u32,
    orig_ptr: usize,
    counts: [u32; 256],
    all_selectors: bool,
}

/// One block, after its marker: its CRC, once it checks out.
fn block(bits: &mut Bits<'_, '_>, level: usize, tt: &mut Vec<u32>, emit: &mut Emit<'_>) -> Result<u32, Stop> {
    let c = coded(bits, level, tt)?;
    unbwt(tt, &c, emit)
}

/// A block's header and symbols (Huffman, run lengths, move-to-front)
/// into `tt`: everything but the inverse transform.
fn coded(bits: &mut Bits<'_, '_>, level: usize, tt: &mut Vec<u32>) -> Result<Coded, Stop> {
    let want = bits.get(32)?;
    if bits.get(1)? != 0 {
        return Err(Stop::Unsupported);
    }
    let orig_ptr = bits.get(24)? as usize;
    // The byte values in use.
    let used16 = bits.get(16)?;
    let mut seq: Vec<u8> = Vec::with_capacity(256);
    for i in 0..16 {
        if used16 & (0x8000 >> i) != 0 {
            let m = bits.get(16)?;
            seq.extend((0..16).filter(|j| m & (0x8000 >> j) != 0).map(|j| (i * 16 + j) as u8));
        }
    }
    if seq.is_empty() {
        return Err(Stop::Bad);
    }
    let alpha = seq.len() + 2;
    let groups = bits.get(3)? as usize;
    if !(2..=6).contains(&groups) {
        return Err(Stop::Bad);
    }
    let nsel = bits.get(15)? as usize;
    if nsel == 0 {
        return Err(Stop::Bad);
    }
    let mut order: [u8; 6] = [0, 1, 2, 3, 4, 5];
    let mut selectors = Vec::with_capacity(nsel.min(MAX_SELECTORS));
    for i in 0..nsel {
        let mut j = 0usize;
        while bits.get(1)? == 1 {
            j += 1;
            if j >= groups {
                return Err(Stop::Bad);
            }
        }
        let v = order[j];
        order.copy_within(0..j, 1);
        order[0] = v;
        if i < MAX_SELECTORS {
            selectors.push(v);
        }
    }
    let mut tables = Vec::with_capacity(groups);
    for _ in 0..groups {
        let mut len = bits.get(5)? as i32;
        let mut lens = Vec::with_capacity(alpha);
        for _ in 0..alpha {
            loop {
                if !(1..=MAX_CODE as i32).contains(&len) {
                    return Err(Stop::Bad);
                }
                if bits.get(1)? == 0 {
                    break;
                }
                len += if bits.get(1)? == 0 { 1 } else { -1 };
            }
            lens.push(len as u8);
        }
        tables.push(Table::new(&lens)?);
    }

    // Huffman, run lengths (RUNA, RUNB), move-to-front.
    let max_block = 100_000 * level;
    let eob = alpha - 1;
    let mut mtf: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut counts = [0u32; 256];
    tt.clear();
    let mut left = 0usize;
    let mut next_sel = 0usize;
    let mut table = &tables[0];
    let mut run = 0usize;
    let mut weight = 1usize;
    loop {
        if left == 0 {
            let s = *selectors.get(next_sel).ok_or(Stop::Bad)?;
            next_sel += 1;
            table = tables.get(usize::from(s)).ok_or(Stop::Bad)?;
            left = GROUP;
        }
        left -= 1;
        let sym = table.decode(bits)?;
        if sym <= 1 {
            if weight > 1 << 21 {
                return Err(Stop::Bad);
            }
            run += (sym + 1) * weight;
            weight <<= 1;
            continue;
        }
        if run > 0 {
            let b = seq[usize::from(mtf[0])];
            if tt.len() + run > max_block {
                return Err(Stop::Bad);
            }
            counts[usize::from(b)] += run as u32;
            tt.resize(tt.len() + run, u32::from(b));
            run = 0;
            weight = 1;
        }
        if sym == eob {
            break;
        }
        let j = sym - 1;
        let v = mtf[j];
        mtf.copy_within(0..j, 1);
        mtf[0] = v;
        let b = seq[usize::from(v)];
        if tt.len() >= max_block {
            return Err(Stop::Bad);
        }
        counts[usize::from(b)] += 1;
        tt.push(u32::from(b));
    }
    if orig_ptr >= tt.len() {
        return Err(Stop::Bad);
    }
    Ok(Coded { want, orig_ptr, counts, all_selectors: next_sel == nsel })
}

/// The inverse transform and the first run-length stage: the block's
/// output, to `emit`, and its CRC once it matches.
fn unbwt(tt: &mut [u32], c: &Coded, emit: &mut Emit<'_>) -> Result<u32, Stop> {
    let (want, orig_ptr, counts) = (c.want, c.orig_ptr, c.counts);
    // The inverse transform: each entry's high bits point to the next.
    let mut start = [0u32; 256];
    let mut sum = 0u32;
    for (s, c) in start.iter_mut().zip(counts) {
        *s = sum;
        sum += c;
    }
    for i in 0..tt.len() {
        let c = (tt[i] & 0xFF) as usize;
        let k = start[c] as usize;
        tt[k] |= (i as u32) << 8;
        start[c] += 1;
    }
    emit.crc = BzCrc::default();
    let mut t = (tt[orig_ptr] >> 8) as usize;
    // The first run-length stage: four equal bytes, then a count of more.
    let mut last = None;
    let mut same = 0;
    let mut count_next = false;
    for _ in 0..tt.len() {
        let e = tt[t];
        t = (e >> 8) as usize;
        let b = (e & 0xFF) as u8;
        if count_next {
            if let Some(l) = last {
                emit.push(l, usize::from(b))?;
            }
            count_next = false;
            last = None;
            same = 0;
            continue;
        }
        emit.push(b, 1)?;
        if last == Some(b) {
            same += 1;
            if same == 4 {
                count_next = true;
            }
        } else {
            last = Some(b);
            same = 1;
        }
    }
    emit.flush()?;
    let got = emit.crc.finish();
    if got != want {
        return Err(Stop::Bad);
    }
    Ok(got)
}

/// Decode one bzip2 stream, leaving `inp` just past it. `good` follows
/// where the checked part ends: the header, then each block that checked
/// out (the byte its last bit is in, rounded down). Returns the bytes
/// produced.
pub(crate) fn stream(inp: &mut Input<'_>, out: &mut dyn Out, lim: &Limits, good: &mut u64) -> Result<u64, Stop> {
    let h = inp.take(4)?;
    if &h[..3] != b"BZh" || !(b'1'..=b'9').contains(&h[3]) {
        return Err(Stop::Bad);
    }
    let level = usize::from(h[3] - b'0');
    *good = inp.pos();
    let mut emit =
        Emit { out, crc: BzCrc::default(), buf: Vec::with_capacity(1 << 16), produced: 0, max_out: lim.max_out };
    let mut bits = Bits::new(inp);
    let mut combined = 0u32;
    let mut tt = Vec::new();
    loop {
        let marker = u64::from(bits.get(24)?) << 24 | u64::from(bits.get(24)?);
        match marker {
            BLOCK => {
                let crc = block(&mut bits, level, &mut tt, &mut emit)?;
                combined = combined.rotate_left(1) ^ crc;
                *good = bits.byte_pos();
            }
            END => {
                if bits.get(32)? != combined {
                    return Err(Stop::Bad);
                }
                break;
            }
            _ => return Err(Stop::Bad),
        }
    }
    let end = bits.byte_pos();
    let produced = emit.produced;
    inp.seek(end);
    Ok(produced)
}

/// A block or the end marker, as [`unit`] finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    /// A block that checked out: its CRC, and the bit just after it.
    Block { crc: u32, end: u64 },
    /// The end marker: the combined CRC it records, and the bit after it.
    End { crc: u32, end: u64 },
}

/// The block or end marker that starts at bit `bit` of `data` (bits
/// counted from `data[0]`, most significant first), in a stream of block
/// size `level`. With `quick`, a block is decoded only as far as its
/// symbols, it must use every selector, and its CRC isn't checked: for
/// trying many joins cheaply before checking one in full.
pub(crate) fn unit(data: &[u8], bit: u64, level: usize, tt: &mut Vec<u32>, quick: bool) -> Result<Unit, Stop> {
    let at = usize::try_from(bit / 8).map_err(|_| Stop::Truncated)?;
    let mut inp = Input::slice(data.get(at..).ok_or(Stop::Truncated)?);
    let mut bits = Bits::new(&mut inp);
    bits.get((bit % 8) as u32)?;
    let marker = u64::from(bits.get(24)?) << 24 | u64::from(bits.get(24)?);
    let base = bit / 8 * 8;
    match marker {
        BLOCK => {
            if quick {
                let c = coded(&mut bits, level, tt)?;
                if !c.all_selectors {
                    return Err(Stop::Bad);
                }
                return Ok(Unit::Block { crc: c.want, end: base + bits.bit_pos() });
            }
            let mut count = super::Count::default();
            let mut emit =
                Emit { out: &mut count, crc: BzCrc::default(), buf: Vec::new(), produced: 0, max_out: u64::MAX };
            let crc = block(&mut bits, level, tt, &mut emit)?;
            Ok(Unit::Block { crc, end: base + bits.bit_pos() })
        }
        END => {
            let crc = bits.get(32)?;
            Ok(Unit::End { crc, end: base + bits.bit_pos() })
        }
        _ => Err(Stop::Bad),
    }
}
