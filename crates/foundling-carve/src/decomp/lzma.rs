//! LZMA and LZMA2, from the LZMA SDK's `lzma-specification.txt` (range
//! coder, literal, length and distance coding, the state machine) and the
//! `.xz` specification (LZMA2's chunks).
//!
//! The dictionary is a ring of at most [`Limits::max_window`] bytes that
//! grows only as output is made, so a header claiming a huge dictionary
//! costs nothing until the data reaches that far back; when it does, past
//! the window, it's [`Stop::Budget`]. A distance past what was decoded, or
//! past the declared dictionary, is [`Stop::Bad`].

use super::{Input, Limits, Out, Stop};

/// The smallest dictionary LZMA uses, whatever the header says.
const MIN_DICT: u32 = 4096;
const PROB_INIT: u16 = 1024;
const NUM_STATES: usize = 12;
/// The end marker's distance.
const MARKER: u32 = 0xFFFF_FFFF;

/// LZMA's properties: literal context bits, literal position bits,
/// position bits, and the dictionary size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Props {
    pub lc: u32,
    pub lp: u32,
    pub pb: u32,
    pub dict: u32,
}

impl Props {
    /// From the properties byte (`(pb × 5 + lp) × 9 + lc`).
    pub(crate) fn from_byte(d: u8, dict: u32) -> Option<Self> {
        let d = u32::from(d);
        (d < 9 * 5 * 5).then_some(Self { lc: d % 9, lp: d / 9 % 5, pb: d / 45, dict })
    }

    /// The properties byte and the dictionary size (little-endian), as the
    /// `.lzma` header, 7z and ZIP give them.
    pub(crate) fn parse(b: &[u8]) -> Option<Self> {
        let [d, a, b, c, e] = *b.get(..5)? else { return None };
        Self::from_byte(d, u32::from_le_bytes([a, b, c, e]))
    }
}

/// The dictionary size an LZMA2 property byte (xz, 7z) stands for.
pub(crate) fn lzma2_dict(b: u8) -> Option<u32> {
    match b {
        0..=39 => Some((2 | u32::from(b & 1)) << (b / 2 + 11)),
        40 => Some(u32::MAX),
        _ => None,
    }
}

/// The range decoder.
struct Rc {
    range: u32,
    code: u32,
}

impl Rc {
    fn new(inp: &mut Input<'_>) -> Result<Self, Stop> {
        if inp.byte()? != 0 {
            return Err(Stop::Bad);
        }
        let mut code = 0u32;
        for _ in 0..4 {
            code = (code << 8) | u32::from(inp.byte()?);
        }
        if code == u32::MAX {
            return Err(Stop::Bad);
        }
        Ok(Self { range: u32::MAX, code })
    }

    #[inline]
    fn normalize(&mut self, inp: &mut Input<'_>) -> Result<(), Stop> {
        if self.range < 1 << 24 {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(inp.byte()?);
        }
        Ok(())
    }

    #[inline]
    fn bit(&mut self, p: &mut u16, inp: &mut Input<'_>) -> Result<usize, Stop> {
        let bound = (self.range >> 11) * u32::from(*p);
        let bit = if self.code < bound {
            *p += (2048 - *p) >> 5;
            self.range = bound;
            0
        } else {
            *p -= *p >> 5;
            self.code -= bound;
            self.range -= bound;
            1
        };
        self.normalize(inp)?;
        Ok(bit)
    }

    /// `n` bits with probability one half each.
    fn direct(&mut self, n: u32, inp: &mut Input<'_>) -> Result<u32, Stop> {
        let mut res = 0u32;
        for _ in 0..n {
            self.range >>= 1;
            self.code = self.code.wrapping_sub(self.range);
            let t = 0u32.wrapping_sub(self.code >> 31);
            self.code = self.code.wrapping_add(self.range & t);
            if self.code == self.range {
                return Err(Stop::Bad);
            }
            self.normalize(inp)?;
            res = (res << 1).wrapping_add(t.wrapping_add(1));
        }
        Ok(res)
    }

    /// A `bits`-bit number, most significant bit first.
    fn tree(&mut self, probs: &mut [u16], bits: u32, inp: &mut Input<'_>) -> Result<u32, Stop> {
        let mut m = 1usize;
        for _ in 0..bits {
            m = (m << 1) | self.bit(&mut probs[m], inp)?;
        }
        Ok((m - (1 << bits)) as u32)
    }

    /// A `bits`-bit number, least significant bit first, its probabilities
    /// at `probs[base + 1..]`.
    fn reverse(&mut self, probs: &mut [u16], base: usize, bits: u32, inp: &mut Input<'_>) -> Result<u32, Stop> {
        let mut m = 1usize;
        let mut sym = 0u32;
        for i in 0..bits {
            let bit = self.bit(&mut probs[base + m], inp)?;
            m = (m << 1) | bit;
            sym |= (bit as u32) << i;
        }
        Ok(sym)
    }
}

/// The dictionary: a ring over the last `cap` bytes, which also hands
/// what was decoded on to the output in pieces.
pub(crate) struct Window {
    buf: Vec<u8>,
    cap: usize,
    /// Where the next byte goes.
    pos: usize,
    /// Bytes since the last dictionary reset.
    total: u64,
    /// The declared dictionary size.
    dict: u64,
    /// Bytes not yet handed on.
    pending: usize,
    flush_at: usize,
    produced: u64,
    max_out: u64,
}

impl Window {
    pub(crate) fn new(dict: u32, lim: &Limits) -> Self {
        let dict = dict.max(MIN_DICT);
        let cap = usize::try_from(dict).unwrap_or(usize::MAX).min(lim.max_window.max(MIN_DICT as usize));
        Self {
            buf: Vec::new(),
            cap,
            pos: 0,
            total: 0,
            dict: u64::from(dict),
            pending: 0,
            flush_at: (cap / 2).min(256 * 1024),
            produced: 0,
            max_out: lim.max_out,
        }
    }

    /// Stop after `max_out` bytes produced in all (from here on).
    pub(crate) fn set_max_out(&mut self, max_out: u64) {
        self.max_out = max_out;
    }

    /// Bytes produced in all.
    pub(crate) fn produced(&self) -> u64 {
        self.produced
    }

    /// Hand everything decoded so far on to `out`.
    pub(crate) fn flush(&mut self, out: &mut dyn Out) -> Result<(), Stop> {
        let n = self.pending;
        self.pending = 0;
        if n <= self.pos {
            out.put(&self.buf[self.pos - n..self.pos])
        } else {
            let len = self.buf.len();
            out.put(&self.buf[len - (n - self.pos)..])?;
            out.put(&self.buf[..self.pos])
        }
    }

    #[inline]
    pub(crate) fn maybe_flush(&mut self, out: &mut dyn Out) -> Result<(), Stop> {
        if self.pending >= self.flush_at { self.flush(out) } else { Ok(()) }
    }

    /// Forget the dictionary (after flushing it).
    fn reset(&mut self) {
        self.buf.clear();
        self.pos = 0;
        self.total = 0;
    }

    #[inline]
    fn push(&mut self, b: u8) {
        if self.buf.len() < self.cap {
            self.buf.push(b);
        } else {
            self.buf[self.pos] = b;
        }
        self.pos += 1;
        if self.pos == self.cap {
            self.pos = 0;
        }
        self.total += 1;
        self.pending += 1;
        self.produced += 1;
    }

    #[inline]
    pub(crate) fn put(&mut self, b: u8) -> Result<(), Stop> {
        if self.produced >= self.max_out {
            return Err(Stop::Budget);
        }
        self.push(b);
        Ok(())
    }

    /// Whether `dist` bytes back (1 = the last byte) can be read.
    #[inline]
    fn check(&self, dist: u64) -> Result<(), Stop> {
        if dist == 0 || dist > self.total || dist > self.dict {
            Err(Stop::Bad)
        } else if dist > self.cap as u64 {
            Err(Stop::Budget)
        } else {
            Ok(())
        }
    }

    /// The byte `dist` back, already checked.
    #[inline]
    fn at(&self, dist: usize) -> u8 {
        let i = if self.pos >= dist { self.pos - dist } else { self.pos + self.buf.len() - dist };
        self.buf[i]
    }

    fn get(&self, dist: u64) -> Result<u8, Stop> {
        self.check(dist)?;
        Ok(self.at(dist as usize))
    }

    fn last(&self) -> u8 {
        if self.total == 0 { 0 } else { self.at(1) }
    }

    pub(crate) fn copy(&mut self, dist: u64, n: u64) -> Result<(), Stop> {
        self.check(dist)?;
        if self.produced.saturating_add(n) > self.max_out {
            return Err(Stop::Budget);
        }
        let d = dist as usize;
        for _ in 0..n {
            let b = self.at(d);
            self.push(b);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct LenDec {
    choice: u16,
    choice2: u16,
    low: [[u16; 8]; 16],
    mid: [[u16; 8]; 16],
    high: [u16; 256],
}

impl LenDec {
    fn new() -> Self {
        Self {
            choice: PROB_INIT,
            choice2: PROB_INIT,
            low: [[PROB_INIT; 8]; 16],
            mid: [[PROB_INIT; 8]; 16],
            high: [PROB_INIT; 256],
        }
    }

    /// A match length less 2 (0 to 271).
    fn decode(&mut self, rc: &mut Rc, inp: &mut Input<'_>, pos_state: usize) -> Result<u32, Stop> {
        if rc.bit(&mut self.choice, inp)? == 0 {
            return rc.tree(&mut self.low[pos_state], 3, inp);
        }
        if rc.bit(&mut self.choice2, inp)? == 0 {
            return Ok(8 + rc.tree(&mut self.mid[pos_state], 3, inp)?);
        }
        Ok(16 + rc.tree(&mut self.high, 8, inp)?)
    }
}

/// LZMA's adaptive model and state.
struct Model {
    lc: u32,
    lp: u32,
    pb: u32,
    literal: Vec<u16>,
    is_match: [u16; NUM_STATES << 4],
    is_rep: [u16; NUM_STATES],
    is_rep_g0: [u16; NUM_STATES],
    is_rep_g1: [u16; NUM_STATES],
    is_rep_g2: [u16; NUM_STATES],
    is_rep0_long: [u16; NUM_STATES << 4],
    slot: [[u16; 64]; 4],
    special: [u16; 115],
    align: [u16; 16],
    len: LenDec,
    rep_len: LenDec,
    state: usize,
    reps: [u32; 4],
}

impl Model {
    fn new(p: &Props) -> Self {
        Self {
            lc: p.lc,
            lp: p.lp,
            pb: p.pb,
            literal: vec![PROB_INIT; 0x300 << (p.lc + p.lp)],
            is_match: [PROB_INIT; NUM_STATES << 4],
            is_rep: [PROB_INIT; NUM_STATES],
            is_rep_g0: [PROB_INIT; NUM_STATES],
            is_rep_g1: [PROB_INIT; NUM_STATES],
            is_rep_g2: [PROB_INIT; NUM_STATES],
            is_rep0_long: [PROB_INIT; NUM_STATES << 4],
            slot: [[PROB_INIT; 64]; 4],
            special: [PROB_INIT; 115],
            align: [PROB_INIT; 16],
            len: LenDec::new(),
            rep_len: LenDec::new(),
            state: 0,
            reps: [0; 4],
        }
    }

    /// Back to the initial state, same properties.
    fn reset(&mut self) {
        self.literal.fill(PROB_INIT);
        self.is_match.fill(PROB_INIT);
        self.is_rep.fill(PROB_INIT);
        self.is_rep_g0.fill(PROB_INIT);
        self.is_rep_g1.fill(PROB_INIT);
        self.is_rep_g2.fill(PROB_INIT);
        self.is_rep0_long.fill(PROB_INIT);
        self.slot = [[PROB_INIT; 64]; 4];
        self.special.fill(PROB_INIT);
        self.align.fill(PROB_INIT);
        self.len = LenDec::new();
        self.rep_len = LenDec::new();
        self.state = 0;
        self.reps = [0; 4];
    }

    fn literal(&mut self, rc: &mut Rc, inp: &mut Input<'_>, win: &mut Window) -> Result<(), Stop> {
        let prev = u64::from(win.last());
        let lit_state = ((win.total & ((1 << self.lp) - 1)) << self.lc) + (prev >> (8 - self.lc));
        let base = 0x300 * lit_state as usize;
        let matched = if self.state >= 7 { Some(win.get(u64::from(self.reps[0]) + 1)?) } else { None };
        let probs = &mut self.literal[base..base + 0x300];
        let mut sym = 1usize;
        if let Some(mb) = matched {
            let mut mb = usize::from(mb);
            while sym < 0x100 {
                let mbit = (mb >> 7) & 1;
                mb <<= 1;
                let bit = rc.bit(&mut probs[((1 + mbit) << 8) + sym], inp)?;
                sym = (sym << 1) | bit;
                if mbit != bit {
                    break;
                }
            }
        }
        while sym < 0x100 {
            sym = (sym << 1) | rc.bit(&mut probs[sym], inp)?;
        }
        win.put((sym - 0x100) as u8)?;
        self.state = match self.state {
            0..=3 => 0,
            s @ 4..=9 => s - 3,
            s => s - 6,
        };
        Ok(())
    }

    /// A match distance less one (or [`MARKER`]), after a length `len`
    /// less 2.
    fn distance(&mut self, rc: &mut Rc, inp: &mut Input<'_>, len: u32) -> Result<u32, Stop> {
        let slot = rc.tree(&mut self.slot[len.min(3) as usize], 6, inp)?;
        if slot < 4 {
            return Ok(slot);
        }
        let direct = (slot >> 1) - 1;
        let mut dist = (2 | (slot & 1)) << direct;
        if slot < 14 {
            let base = (dist - slot) as usize;
            dist = dist.wrapping_add(rc.reverse(&mut self.special, base, direct, inp)?);
        } else {
            dist = dist.wrapping_add(rc.direct(direct - 4, inp)? << 4);
            dist = dist.wrapping_add(rc.reverse(&mut self.align, 0, 4, inp)?);
        }
        Ok(dist)
    }

    /// Decode until `size` more bytes are out (when known) and the range
    /// coder is finished, or (with `marker_ok`, or no size) until the end
    /// marker.
    fn run(
        &mut self,
        rc: &mut Rc,
        inp: &mut Input<'_>,
        win: &mut Window,
        out: &mut dyn Out,
        size: Option<u64>,
        marker_ok: bool,
    ) -> Result<(), Stop> {
        let pb_mask = (1u64 << self.pb) - 1;
        let mut left = size;
        loop {
            win.maybe_flush(out)?;
            if left == Some(0) {
                if rc.code == 0 {
                    return Ok(());
                }
                if !marker_ok {
                    return Err(Stop::Bad);
                }
            }
            let pos_state = (win.total & pb_mask) as usize;
            let st = self.state;
            if rc.bit(&mut self.is_match[(st << 4) + pos_state], inp)? == 0 {
                if left == Some(0) {
                    return Err(Stop::Bad);
                }
                self.literal(rc, inp, win)?;
                left = left.map(|l| l - 1);
                continue;
            }
            let len;
            if rc.bit(&mut self.is_rep[st], inp)? != 0 {
                if left == Some(0) || win.total == 0 {
                    return Err(Stop::Bad);
                }
                if rc.bit(&mut self.is_rep_g0[st], inp)? == 0 {
                    if rc.bit(&mut self.is_rep0_long[(st << 4) + pos_state], inp)? == 0 {
                        // A single byte from the last distance.
                        self.state = if st < 7 { 9 } else { 11 };
                        let b = win.get(u64::from(self.reps[0]) + 1)?;
                        win.put(b)?;
                        left = left.map(|l| l - 1);
                        continue;
                    }
                } else {
                    let dist;
                    if rc.bit(&mut self.is_rep_g1[st], inp)? == 0 {
                        dist = self.reps[1];
                    } else {
                        if rc.bit(&mut self.is_rep_g2[st], inp)? == 0 {
                            dist = self.reps[2];
                        } else {
                            dist = self.reps[3];
                            self.reps[3] = self.reps[2];
                        }
                        self.reps[2] = self.reps[1];
                    }
                    self.reps[1] = self.reps[0];
                    self.reps[0] = dist;
                }
                len = self.rep_len.decode(rc, inp, pos_state)?;
                self.state = if st < 7 { 8 } else { 11 };
            } else {
                self.reps[3] = self.reps[2];
                self.reps[2] = self.reps[1];
                self.reps[1] = self.reps[0];
                len = self.len.decode(rc, inp, pos_state)?;
                self.state = if st < 7 { 7 } else { 10 };
                let dist = self.distance(rc, inp, len)?;
                if dist == MARKER {
                    // Only at the end: before the recorded size is short.
                    let at_end = left.is_none_or(|l| l == 0);
                    return if marker_ok && at_end && rc.code == 0 { Ok(()) } else { Err(Stop::Bad) };
                }
                if left == Some(0) {
                    return Err(Stop::Bad);
                }
                self.reps[0] = dist;
            }
            let mut n = u64::from(len) + 2;
            let mut short = false;
            if let Some(l) = left
                && l < n
            {
                n = l;
                short = true;
            }
            win.copy(u64::from(self.reps[0]) + 1, n)?;
            left = left.map(|l| l - n);
            if short {
                return Err(Stop::Bad);
            }
        }
    }
}

/// Decode raw LZMA data: `size` bytes if known (an end marker may still
/// follow, as 7z and ZIP allow), else up to the end marker.
pub(crate) fn decode(
    inp: &mut Input<'_>,
    props: Props,
    size: Option<u64>,
    marker_ok: bool,
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<u64, Stop> {
    let mut win = Window::new(props.dict, lim);
    let mut m = Model::new(&props);
    let mut rc = Rc::new(inp)?;
    m.run(&mut rc, inp, &mut win, out, size, marker_ok || size.is_none())?;
    win.flush(out)?;
    Ok(win.produced())
}

/// The `.lzma` header's checks, beyond the properties: a dictionary of
/// 2ⁿ or 2ⁿ + 2ⁿ⁻¹ bytes (what every encoder writes), and a size that is
/// unknown (all ones) or under 256 GiB.
pub(crate) fn plausible_alone_header(h: &[u8]) -> bool {
    let Some(p) = Props::parse(h) else { return false };
    let Some(size) = h.get(5..13).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes) else { return false };
    let d = p.dict;
    let dict_ok = d.is_power_of_two() || d.count_ones() == 2 && d & (d >> 1) != 0;
    dict_ok && (size == u64::MAX || size < 1 << 38)
}

/// Decode a `.lzma` file: the 13-byte header (properties, dictionary
/// size, uncompressed size or all ones), then the data.
pub(crate) fn alone(inp: &mut Input<'_>, out: &mut dyn Out, lim: &Limits) -> Result<u64, Stop> {
    let h = inp.take(13)?;
    let props = Props::parse(&h).ok_or(Stop::Bad)?;
    let size = u64::from_le_bytes(h[5..13].try_into().map_err(|_| Stop::Bad)?);
    decode(inp, props, (size != u64::MAX).then_some(size), true, out, lim)
}

/// Decode an LZMA2 stream (chunks up to the end byte, 0) with dictionary
/// size `dict`.
pub(crate) fn lzma2(inp: &mut Input<'_>, dict: u32, out: &mut dyn Out, lim: &Limits) -> Result<u64, Stop> {
    let mut win = Window::new(dict, lim);
    let mut model: Option<Model> = None;
    let mut need_dict = true;
    let mut need_props = true;
    loop {
        let control = inp.byte()?;
        if control == 0 {
            win.flush(out)?;
            return Ok(win.produced());
        }
        if control >= 0xE0 || control == 1 {
            // A dictionary reset; the next LZMA chunk sets properties.
            win.flush(out)?;
            win.reset();
            need_props = true;
            need_dict = false;
        } else if need_dict {
            return Err(Stop::Bad);
        }
        if control < 0x80 {
            // Stored.
            if control > 2 {
                return Err(Stop::Bad);
            }
            let n = (u16::from(inp.byte()?) << 8 | u16::from(inp.byte()?)) as u32 + 1;
            for _ in 0..n {
                let b = inp.byte()?;
                win.put(b)?;
                win.maybe_flush(out)?;
            }
            continue;
        }
        let b = inp.take(4)?;
        let unpacked = (u64::from(control & 0x1F) << 16 | u64::from(b[0]) << 8 | u64::from(b[1])) + 1;
        let packed = (u64::from(b[2]) << 8 | u64::from(b[3])) + 1;
        match control >> 5 {
            4 | 5 if need_props => return Err(Stop::Bad),
            4 => {}
            5 => {
                if let Some(m) = &mut model {
                    m.reset();
                }
            }
            _ => {
                let p = Props::from_byte(inp.byte()?, dict).ok_or(Stop::Bad)?;
                if p.lc + p.lp > 4 {
                    return Err(Stop::Bad);
                }
                match &mut model {
                    Some(m) if (m.lc, m.lp) == (p.lc, p.lp) => {
                        m.pb = p.pb;
                        m.reset();
                    }
                    _ => model = Some(Model::new(&p)),
                }
                need_props = false;
            }
        }
        let m = model.as_mut().ok_or(Stop::Bad)?;
        let outer = inp.limit();
        let end = inp.pos().saturating_add(packed);
        inp.set_limit(end.min(outer));
        let mut rc = Rc::new(inp)?;
        m.run(&mut rc, inp, &mut win, out, Some(unpacked), false)?;
        if inp.pos() != end {
            return Err(Stop::Bad);
        }
        inp.set_limit(outer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties() {
        assert_eq!(Props::from_byte(0x5D, 1 << 16), Some(Props { lc: 3, lp: 0, pb: 2, dict: 1 << 16 }));
        assert_eq!(Props::from_byte(225, 0), None);
        assert_eq!(lzma2_dict(0), Some(4096));
        assert_eq!(lzma2_dict(1), Some(6144));
        assert_eq!(lzma2_dict(18), Some(2 << 20));
        assert_eq!(lzma2_dict(41), None);
        let mut h = vec![0x5D, 0, 0, 0x80, 0];
        h.extend(u64::MAX.to_le_bytes());
        assert!(plausible_alone_header(&h));
        h[3] = 0xC0;
        assert!(plausible_alone_header(&h));
        h[3] = 0x81;
        assert!(!plausible_alone_header(&h));
    }

    #[test]
    fn a_huge_dictionary_costs_nothing_up_front() {
        let w = Window::new(u32::MAX, &Limits::default());
        assert_eq!(w.cap, 64 << 20);
        assert!(w.buf.capacity() < 1 << 20);
    }
}
