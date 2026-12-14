//! Small encoders for LZMA, LZMA2, xz and bzip2, written from the format
//! descriptions independently of the carver's decoders
//! (`foundling_carve::decomp`), so each checks the other: the LZMA SDK's
//! `lzma-specification.txt` for the range coder and LZMA, the `.xz`
//! specification for LZMA2 chunks and the container, and bzip2's
//! documented block format for bzip2.
//!
//! An LZO1X compressor too (for Btrfs's `compress=lzo`), from the kernel's
//! `Documentation/staging/lzo.rst`, independently of `foundling_core::lzo`:
//! greedy, with every match instruction and literal form.
//!
//! They aim at coverage, not ratio. The LZMA encoder is greedy: literals
//! (plain and "matched"), new matches from a small hash chain, repeats of
//! any of the four last distances, one-byte repeats, and the end marker.
//! The bzip2 encoder does every stage (run lengths, the Burrows–Wheeler
//! transform by sorting rotations, move-to-front, the zero-run coding)
//! with a fixed pair of Huffman tables.
//!
//! Brotli comes from the vendored `compcol`'s encoder instead (see
//! [`brotli`]).

use std::collections::HashMap;

// ---------------------------------------------------------------- CRCs

/// xz's CRC-64 (ECMA-182, reflected), bit by bit.
pub fn crc64(data: &[u8]) -> u64 {
    let mut c = !0u64;
    for &b in data {
        c ^= u64::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xC96C_5795_D787_0F42 } else { c >> 1 };
        }
    }
    !c
}

/// bzip2's CRC-32 (polynomial 0x04C11DB7, most significant bit first),
/// bit by bit.
pub fn bz_crc(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
    }
    !c
}

// ---------------------------------------------------------------- LZMA

struct RangeEnc {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl RangeEnc {
    fn new() -> Self {
        Self { low: 0, range: u32::MAX, cache: 0, cache_size: 1, out: Vec::new() }
    }

    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || self.low >> 32 != 0 {
            let carry = (self.low >> 32) as u8;
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add(carry));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    fn normalize(&mut self) {
        while self.range < 1 << 24 {
            self.range <<= 8;
            self.shift_low();
        }
    }

    fn bit(&mut self, p: &mut u16, bit: u32) {
        let bound = (self.range >> 11) * u32::from(*p);
        if bit == 0 {
            self.range = bound;
            *p += (2048 - *p) >> 5;
        } else {
            self.low += u64::from(bound);
            self.range -= bound;
            *p -= *p >> 5;
        }
        self.normalize();
    }

    fn direct(&mut self, value: u32, n: u32) {
        for i in (0..n).rev() {
            self.range >>= 1;
            if (value >> i) & 1 != 0 {
                self.low += u64::from(self.range);
            }
            self.normalize();
        }
    }

    fn tree(&mut self, probs: &mut [u16], bits: u32, value: u32) {
        let mut m = 1usize;
        for i in (0..bits).rev() {
            let b = (value >> i) & 1;
            self.bit(&mut probs[m], b);
            m = (m << 1) | b as usize;
        }
    }

    fn reverse(&mut self, probs: &mut [u16], base: usize, bits: u32, value: u32) {
        let mut m = 1usize;
        for i in 0..bits {
            let b = (value >> i) & 1;
            self.bit(&mut probs[base + m], b);
            m = (m << 1) | b as usize;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        self.out
    }
}

#[derive(Clone)]
struct LenEnc {
    choice: [u16; 2],
    low: Vec<[u16; 8]>,
    mid: Vec<[u16; 8]>,
    high: [u16; 256],
}

impl LenEnc {
    fn new() -> Self {
        Self { choice: [1024; 2], low: vec![[1024; 8]; 16], mid: vec![[1024; 8]; 16], high: [1024; 256] }
    }

    /// `len` is the match length less 2.
    fn encode(&mut self, rc: &mut RangeEnc, len: u32, pos_state: usize) {
        if len < 8 {
            rc.bit(&mut self.choice[0], 0);
            rc.tree(&mut self.low[pos_state], 3, len);
        } else if len < 16 {
            rc.bit(&mut self.choice[0], 1);
            rc.bit(&mut self.choice[1], 0);
            rc.tree(&mut self.mid[pos_state], 3, len - 8);
        } else {
            rc.bit(&mut self.choice[0], 1);
            rc.bit(&mut self.choice[1], 1);
            rc.tree(&mut self.high, 8, len - 16);
        }
    }
}

/// LZMA's model, mirrored from the specification's decoder.
#[derive(Clone)]
struct Model {
    lc: u32,
    lp: u32,
    pb: u32,
    literal: Vec<u16>,
    is_match: Vec<u16>,
    is_rep: [u16; 12],
    g0: [u16; 12],
    g1: [u16; 12],
    g2: [u16; 12],
    rep0_long: Vec<u16>,
    slot: Vec<[u16; 64]>,
    special: Vec<u16>,
    align: [u16; 16],
    len: LenEnc,
    rep_len: LenEnc,
    state: usize,
    reps: [u32; 4],
}

impl Model {
    fn new(lc: u32, lp: u32, pb: u32) -> Self {
        Self {
            lc,
            lp,
            pb,
            literal: vec![1024; 0x300 << (lc + lp)],
            is_match: vec![1024; 12 << 4],
            is_rep: [1024; 12],
            g0: [1024; 12],
            g1: [1024; 12],
            g2: [1024; 12],
            rep0_long: vec![1024; 12 << 4],
            slot: vec![[1024; 64]; 4],
            special: vec![1024; 115],
            align: [1024; 16],
            len: LenEnc::new(),
            rep_len: LenEnc::new(),
            state: 0,
            reps: [0; 4],
        }
    }
}

/// What to do at one position.
enum Op {
    Literal,
    Match { dist: u32, len: u32 },
    Rep { index: usize, len: u32 },
    ShortRep,
}

/// A greedy LZMA encoder over `data`, which may be encoded in several
/// pieces (LZMA2 chunks) sharing one history.
struct Encoder<'d> {
    data: &'d [u8],
    m: Model,
    dict: usize,
    /// Positions by their first three bytes (the last few).
    chains: HashMap<[u8; 3], Vec<usize>>,
    /// Where the history starts (the last dictionary reset).
    origin: usize,
}

impl<'d> Encoder<'d> {
    fn new(data: &'d [u8], lc: u32, lp: u32, pb: u32, dict: usize) -> Self {
        Self { data, m: Model::new(lc, lp, pb), dict, chains: HashMap::new(), origin: 0 }
    }

    fn remember(&mut self, pos: usize) {
        if let Some(k) = self.data.get(pos..pos + 3) {
            let v = self.chains.entry([k[0], k[1], k[2]]).or_default();
            v.push(pos);
            if v.len() > 24 {
                v.remove(0);
            }
        }
    }

    fn match_len(&self, pos: usize, dist: usize, max: usize) -> usize {
        if dist == 0 || dist > pos - self.origin || dist > self.dict {
            return 0;
        }
        (0..max).take_while(|&i| self.data[pos + i] == self.data[pos + i - dist]).count()
    }

    fn choose(&self, pos: usize, end: usize) -> Op {
        let max = (end - pos).min(273);
        if pos == self.origin {
            return Op::Literal;
        }
        let mut best_rep = (0usize, 0usize);
        for (i, &r) in self.m.reps.iter().enumerate() {
            let l = self.match_len(pos, r as usize + 1, max);
            if l > best_rep.1 {
                best_rep = (i, l);
            }
        }
        let mut best = (0usize, 0usize);
        if let Some(k) = self.data.get(pos..pos + 3)
            && let Some(cands) = self.chains.get(&[k[0], k[1], k[2]])
        {
            for &c in cands.iter().rev() {
                let l = self.match_len(pos, pos - c, max);
                if l > best.1 {
                    best = (pos - c, l);
                }
            }
        }
        if best_rep.1 >= 2 && best_rep.1 + 1 >= best.1 {
            Op::Rep { index: best_rep.0, len: best_rep.1 as u32 }
        } else if best.1 >= 3 {
            Op::Match { dist: best.0 as u32 - 1, len: best.1 as u32 }
        } else if self.match_len(pos, self.m.reps[0] as usize + 1, 1) == 1 && pos % 3 == 0 {
            Op::ShortRep
        } else {
            Op::Literal
        }
    }

    fn literal(&mut self, rc: &mut RangeEnc, pos: usize) {
        let m = &mut self.m;
        let total = (pos - self.origin) as u64;
        let prev = if total == 0 { 0 } else { u64::from(self.data[pos - 1]) };
        let state = ((total & ((1 << m.lp) - 1)) << m.lc) + (prev >> (8 - m.lc));
        let base = 0x300 * state as usize;
        let byte = u32::from(self.data[pos]);
        let mut matched = m.state >= 7;
        let mb = if matched { u32::from(self.data[pos - m.reps[0] as usize - 1]) } else { 0 };
        let probs = &mut m.literal[base..base + 0x300];
        let mut sym = 1usize;
        for i in (0..8).rev() {
            let bit = (byte >> i) & 1;
            if matched {
                let mbit = (mb >> i) & 1;
                rc.bit(&mut probs[((1 + mbit as usize) << 8) + sym], bit);
                matched = mbit == bit;
            } else {
                rc.bit(&mut probs[sym], bit);
            }
            sym = (sym << 1) | bit as usize;
        }
        m.state = match m.state {
            0..=3 => 0,
            s @ 4..=9 => s - 3,
            s => s - 6,
        };
    }

    fn distance(&mut self, rc: &mut RangeEnc, dist: u32, len: u32) {
        let m = &mut self.m;
        let ls = len.min(3) as usize;
        if dist < 4 {
            rc.tree(&mut m.slot[ls], 6, dist);
            return;
        }
        let n = 31 - dist.leading_zeros();
        let slot = 2 * n + ((dist >> (n - 1)) & 1);
        rc.tree(&mut m.slot[ls], 6, slot);
        let direct = (slot >> 1) - 1;
        let base = (2 | (slot & 1)) << direct;
        let rem = dist - base;
        if slot < 14 {
            rc.reverse(&mut m.special, (base - slot) as usize, direct, rem);
        } else {
            rc.direct(rem >> 4, direct - 4);
            rc.reverse(&mut m.align, 0, 4, rem & 15);
        }
    }

    /// Encode `start..end` with `rc`.
    fn encode(&mut self, rc: &mut RangeEnc, start: usize, end: usize) {
        let mut pos = start;
        while pos < end {
            let op = self.choose(pos, end);
            let pos_state = (pos - self.origin) & ((1 << self.m.pb) - 1);
            let st = self.m.state;
            let ms = (st << 4) + pos_state;
            let n = match op {
                Op::Literal => {
                    rc.bit(&mut self.m.is_match[ms], 0);
                    self.literal(rc, pos);
                    1
                }
                Op::ShortRep => {
                    rc.bit(&mut self.m.is_match[ms], 1);
                    rc.bit(&mut self.m.is_rep[st], 1);
                    rc.bit(&mut self.m.g0[st], 0);
                    rc.bit(&mut self.m.rep0_long[ms], 0);
                    self.m.state = if st < 7 { 9 } else { 11 };
                    1
                }
                Op::Rep { index, len } => {
                    let m = &mut self.m;
                    rc.bit(&mut m.is_match[ms], 1);
                    rc.bit(&mut m.is_rep[st], 1);
                    if index == 0 {
                        rc.bit(&mut m.g0[st], 0);
                        rc.bit(&mut m.rep0_long[ms], 1);
                    } else {
                        rc.bit(&mut m.g0[st], 1);
                        if index == 1 {
                            rc.bit(&mut m.g1[st], 0);
                        } else {
                            rc.bit(&mut m.g1[st], 1);
                            rc.bit(&mut m.g2[st], u32::from(index == 3));
                        }
                        let d = m.reps[index];
                        for k in (1..=index).rev() {
                            m.reps[k] = m.reps[k - 1];
                        }
                        m.reps[0] = d;
                    }
                    m.rep_len.encode(rc, len - 2, pos_state);
                    m.state = if st < 7 { 8 } else { 11 };
                    len as usize
                }
                Op::Match { dist, len } => {
                    rc.bit(&mut self.m.is_match[ms], 1);
                    rc.bit(&mut self.m.is_rep[st], 0);
                    self.m.len.encode(rc, len - 2, pos_state);
                    self.m.state = if st < 7 { 7 } else { 10 };
                    self.distance(rc, dist, len - 2);
                    let m = &mut self.m;
                    m.reps = [dist, m.reps[0], m.reps[1], m.reps[2]];
                    len as usize
                }
            };
            for p in pos..pos + n {
                self.remember(p);
            }
            pos += n;
        }
    }

    fn end_marker(&mut self, rc: &mut RangeEnc, pos: usize) {
        let pos_state = (pos - self.origin) & ((1 << self.m.pb) - 1);
        let st = self.m.state;
        rc.bit(&mut self.m.is_match[(st << 4) + pos_state], 1);
        rc.bit(&mut self.m.is_rep[st], 0);
        self.m.len.encode(rc, 0, pos_state);
        self.m.state = if st < 7 { 7 } else { 10 };
        self.distance(rc, u32::MAX, 0);
    }
}

/// Raw LZMA data for `data` (no header), with literal context bits `lc`,
/// literal position bits `lp`, position bits `pb`, and the end marker if
/// asked.
pub fn lzma_raw(data: &[u8], lc: u32, lp: u32, pb: u32, dict: u32, marker: bool) -> Vec<u8> {
    let mut e = Encoder::new(data, lc, lp, pb, dict as usize);
    let mut rc = RangeEnc::new();
    e.encode(&mut rc, 0, data.len());
    if marker {
        e.end_marker(&mut rc, data.len());
    }
    rc.finish()
}

/// The LZMA properties byte.
pub fn lzma_props(lc: u32, lp: u32, pb: u32) -> u8 {
    ((pb * 5 + lp) * 9 + lc) as u8
}

/// A `.lzma` file: the 13-byte header, then the data. With `known_size`
/// the header gives the size (and no end marker follows); without, the
/// size is all ones and the data ends with the marker.
pub fn lzma_alone(data: &[u8], dict: u32, known_size: bool) -> Vec<u8> {
    let mut v = vec![lzma_props(3, 0, 2)];
    v.extend(dict.to_le_bytes());
    v.extend(if known_size { data.len() as u64 } else { u64::MAX }.to_le_bytes());
    v.extend(lzma_raw(data, 3, 0, 2, dict, !known_size));
    v
}

/// An LZMA2 stream for `data`: chunks of at most `chunk` bytes, the first
/// resetting the dictionary and setting properties; then by turns no
/// reset, a state reset, and new properties; every fourth chunk stored.
/// `dict` is the dictionary size the property byte stands for.
pub fn lzma2(data: &[u8], dict: u32, chunk: usize) -> Vec<u8> {
    let (lc, lp, pb) = (3, 0, 2);
    let mut e = Encoder::new(data, lc, lp, pb, dict as usize);
    let mut v = Vec::new();
    let mut pos = 0;
    let mut i = 0usize;
    let mut after_stored = false;
    while pos < data.len() {
        let end = (pos + chunk).min(data.len());
        if i % 4 == 3 {
            // Stored (no dictionary reset).
            for p in pos..end {
                e.remember(p);
            }
            v.push(if i == 0 { 1 } else { 2 });
            v.extend(((end - pos - 1) as u16).to_be_bytes());
            v.extend(&data[pos..end]);
            after_stored = true;
        } else {
            let mode: u8 = match i % 4 {
                _ if i == 0 => 3,
                _ if after_stored => 1,
                1 => 0,
                2 => 2,
                _ => 1,
            };
            if mode >= 1 {
                e.m = Model::new(lc, lp, pb);
            }
            let mut rc = RangeEnc::new();
            e.encode(&mut rc, pos, end);
            let packed = rc.finish();
            assert!(packed.len() <= 1 << 16, "chunk too big");
            let u = end - pos - 1;
            v.push(0x80 | (mode << 5) | (u >> 16) as u8);
            v.extend(((u & 0xFFFF) as u16).to_be_bytes());
            v.extend(((packed.len() - 1) as u16).to_be_bytes());
            if mode >= 2 {
                v.push(lzma_props(lc, lp, pb));
            }
            v.extend(packed);
            after_stored = false;
        }
        pos = end;
        i += 1;
    }
    v.push(0);
    v
}

/// The LZMA2 dictionary property byte for at least `dict` bytes.
pub fn lzma2_dict_prop(dict: u32) -> u8 {
    (0..40u8).find(|&b| (2 | u32::from(b & 1)) << (b / 2 + 11) >= dict).unwrap_or(40)
}

// ---------------------------------------------------------------- xz

/// xz's integrity check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XzCheck {
    None,
    Crc32,
    Crc64,
    Sha256,
}

fn vli(v: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        v.push((x as u8) | 0x80);
        x >>= 7;
    }
    v.push(x as u8);
}

/// An xz stream with one block per element of `blocks` (each LZMA2 in
/// 16 KiB chunks), with `check`; `sizes` also records each block's sizes
/// in its header (as multi-threaded xz does).
pub fn xz(blocks: &[&[u8]], check: XzCheck, sizes: bool) -> Vec<u8> {
    xz_with(blocks, check, sizes, None)
}

/// Like [`xz`], with filter `filter` (no properties) listed before LZMA2
/// in every block, though not applied: for filters a decoder doesn't
/// know, such as an undefined ID (0x0F).
pub fn xz_with(blocks: &[&[u8]], check: XzCheck, sizes: bool, filter: Option<u8>) -> Vec<u8> {
    let (id, check_len) = match check {
        XzCheck::None => (0u8, 0usize),
        XzCheck::Crc32 => (1, 4),
        XzCheck::Crc64 => (4, 8),
        XzCheck::Sha256 => (10, 32),
    };
    let mut v = vec![0xFD, b'7', b'z', b'X', b'Z', 0, 0, id];
    v.extend(crc32fast::hash(&[0, id]).to_le_bytes());
    let dict = 1 << 20;
    let mut records = Vec::new();
    for data in blocks {
        let packed = lzma2(data, dict, 16 * 1024);
        let mut h = vec![0u8, if sizes { 0xC0 } else { 0 } | u8::from(filter.is_some())];
        if sizes {
            vli(&mut h, packed.len() as u64);
            vli(&mut h, data.len() as u64);
        }
        if let Some(f) = filter {
            h.extend([f, 0]);
        }
        h.extend([0x21, 1, lzma2_dict_prop(dict)]);
        h.resize((h.len() + 4).next_multiple_of(4) - 4, 0);
        h[0] = ((h.len() + 4) / 4 - 1) as u8;
        let crc = crc32fast::hash(&h);
        h.extend(crc.to_le_bytes());
        let start = v.len();
        v.extend(&h);
        v.extend(&packed);
        let unpadded = v.len() - start + check_len;
        v.resize(v.len().next_multiple_of(4), 0);
        match check {
            XzCheck::None => {}
            XzCheck::Crc32 => v.extend(crc32fast::hash(data).to_le_bytes()),
            XzCheck::Crc64 => v.extend(crc64(data).to_le_bytes()),
            XzCheck::Sha256 => {
                use sha2::Digest;
                v.extend(sha2::Sha256::digest(data));
            }
        }
        records.push((unpadded as u64, data.len() as u64));
    }
    let mut index = vec![0u8];
    vli(&mut index, records.len() as u64);
    for (u, c) in &records {
        vli(&mut index, *u);
        vli(&mut index, *c);
    }
    index.resize(index.len().next_multiple_of(4), 0);
    let crc = crc32fast::hash(&index);
    index.extend(crc.to_le_bytes());
    let backward = (index.len() / 4 - 1) as u32;
    v.extend(&index);
    let mut foot = backward.to_le_bytes().to_vec();
    foot.extend([0, id]);
    v.extend(crc32fast::hash(&foot).to_le_bytes());
    v.extend(foot);
    v.extend(b"YZ");
    v
}

// ---------------------------------------------------------------- bzip2

/// Bits, most significant first.
#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, value: u64, bits: u32) {
        for i in (0..bits).rev() {
            self.acc = (self.acc << 1) | ((value >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                self.acc = 0;
                self.n = 0;
            }
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push((self.acc << (8 - self.n)) as u8);
        }
        self.out
    }
}

/// The first run-length stage: runs of 4 to 259 equal bytes become 4
/// bytes and a count of the rest.
fn rle1(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        let run = data[i..].iter().take(259).take_while(|&&x| x == b).count();
        if run >= 4 {
            v.extend([b; 4]);
            v.push((run - 4) as u8);
        } else {
            v.extend(std::iter::repeat_n(b, run));
        }
        i += run;
    }
    v
}

/// Canonical codes (by length, then symbol) for `lens`.
fn canonical(lens: &[u32]) -> Vec<u32> {
    let mut codes = vec![0u32; lens.len()];
    let mut code = 0u32;
    for l in 1..=20 {
        for (s, &sl) in lens.iter().enumerate() {
            if sl == l {
                codes[s] = code;
                code += 1;
            }
        }
        code <<= 1;
    }
    codes
}

/// One block of `data` (at most what fits once run-length coded).
fn bz_block(w: &mut BitWriter, data: &[u8]) -> u32 {
    let crc = bz_crc(data);
    let block = rle1(data);
    let n = block.len();
    // The Burrows–Wheeler transform, by sorting rotations.
    let doubled: Vec<u8> = block.iter().chain(&block).copied().collect();
    let mut rot: Vec<usize> = (0..n).collect();
    rot.sort_by(|&a, &b| doubled[a..a + n].cmp(&doubled[b..b + n]));
    let orig = rot.iter().position(|&r| r == 0).unwrap_or(0);
    let last: Vec<u8> = rot.iter().map(|&r| block[(r + n - 1) % n]).collect();
    // Move-to-front over the byte values in use, zero runs as RUNA/RUNB.
    let mut used = [false; 256];
    for &b in &block {
        used[usize::from(b)] = true;
    }
    let seq: Vec<u8> = (0..=255u8).filter(|&b| used[usize::from(b)]).collect();
    let mut mtf = seq.clone();
    let eob = seq.len() + 1;
    let mut syms: Vec<usize> = Vec::new();
    let mut zeros = 0usize;
    let flush = |syms: &mut Vec<usize>, zeros: &mut usize| {
        let mut r = *zeros;
        while r > 0 {
            if r & 1 == 1 {
                syms.push(0);
                r = (r - 1) / 2;
            } else {
                syms.push(1);
                r = (r - 2) / 2;
            }
        }
        *zeros = 0;
    };
    for &b in &last {
        let j = mtf.iter().position(|&x| x == b).unwrap_or(0);
        if j == 0 {
            zeros += 1;
            continue;
        }
        flush(&mut syms, &mut zeros);
        mtf.remove(j);
        mtf.insert(0, b);
        syms.push(j + 1);
    }
    flush(&mut syms, &mut zeros);
    syms.push(eob);
    // Two fixed tables: all codes one length, and short RUNA/RUNB.
    let alpha = seq.len() + 2;
    let flat = (usize::BITS - (alpha - 1).leading_zeros()).max(1);
    let rest = (usize::BITS - (alpha - 2).saturating_sub(1).leading_zeros()) + 1;
    let tables: [Vec<u32>; 2] = [vec![flat; alpha], (0..alpha).map(|s| if s < 2 { 2 } else { rest }).collect()];
    let codes = [canonical(&tables[0]), canonical(&tables[1])];

    w.put(0x3141_5926_5359, 48);
    w.put(u64::from(crc), 32);
    w.put(0, 1);
    w.put(orig as u64, 24);
    let mut used16 = 0u64;
    for i in 0..16 {
        if used[i * 16..i * 16 + 16].iter().any(|&u| u) {
            used16 |= 0x8000 >> i;
        }
    }
    w.put(used16, 16);
    for i in 0..16 {
        if used16 & (0x8000 >> i) != 0 {
            let mut m = 0u64;
            for j in 0..16 {
                if used[i * 16 + j] {
                    m |= 0x8000 >> j;
                }
            }
            w.put(m, 16);
        }
    }
    w.put(2, 3);
    let groups = syms.len().div_ceil(50);
    w.put(groups as u64, 15);
    // Selectors alternate 0, 1, 0…; move-to-front makes each a 1 then a 0
    // after the first.
    for g in 0..groups {
        if g == 0 {
            w.put(0, 1);
        } else {
            w.put(0b10, 2);
        }
    }
    for t in &tables {
        let mut cur = t[0];
        w.put(u64::from(cur), 5);
        for &l in t {
            while cur < l {
                w.put(0b10, 2);
                cur += 1;
            }
            while cur > l {
                w.put(0b11, 2);
                cur -= 1;
            }
            w.put(0, 1);
        }
    }
    for (i, &s) in syms.iter().enumerate() {
        let t = (i / 50) % 2;
        w.put(u64::from(codes[t][s]), tables[t][s]);
    }
    crc
}

/// A bzip2 stream at level `level` (1 to 9) with one block per element of
/// `blocks` (each must fit a block once run-length coded).
pub fn bzip2_blocks(blocks: &[&[u8]], level: u8) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(u64::from(b'B'), 8);
    w.put(u64::from(b'Z'), 8);
    w.put(u64::from(b'h'), 8);
    w.put(u64::from(b'0' + level), 8);
    let mut combined = 0u32;
    for b in blocks {
        assert!(rle1(b).len() <= usize::from(level) * 100_000 - 19, "block too big");
        let crc = bz_block(&mut w, b);
        combined = combined.rotate_left(1) ^ crc;
    }
    w.put(0x1772_4538_5090, 48);
    w.put(u64::from(combined), 32);
    w.finish()
}

/// A bzip2 stream of `data` at level 1, cut into blocks as they fill.
pub fn bzip2(data: &[u8]) -> Vec<u8> {
    let mut blocks: Vec<&[u8]> = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        // Grow the block while it fits once run-length coded.
        let mut n = rest.len().min(90_000);
        while rle1(&rest[..n]).len() > 99_981 {
            n -= n / 8 + 1;
        }
        blocks.push(&rest[..n]);
        rest = &rest[n..];
    }
    bzip2_blocks(&blocks, 1)
}

// ---------------------------------------------------------------- ZIP

/// A ZIP archive whose members are compressed with `method`: 12 (bzip2)
/// or 14 (LZMA, with the end marker when `marker`, as flag bit 1 says).
pub fn zip(members: &[(&str, Vec<u8>)], method: u16, marker: bool) -> Vec<u8> {
    let packed: Vec<(&str, Vec<u8>, Vec<u8>)> = members
        .iter()
        .map(|(name, data)| {
            let comp = match method {
                12 => bzip2(data),
                _ => {
                    let mut v = vec![9, 20, 5, 0, lzma_props(3, 0, 2)];
                    v.extend((1u32 << 16).to_le_bytes());
                    v.extend(lzma_raw(data, 3, 0, 2, 1 << 16, marker));
                    v
                }
            };
            (*name, data.clone(), comp)
        })
        .collect();
    let flags: u16 = if method == 14 && marker { 2 } else { 0 };
    zip_packed(&packed, method, flags)
}

/// A ZIP archive of members already compressed: (name, data, compressed
/// data), all with `method` and general-purpose `flags`.
pub fn zip_packed(members: &[(&str, Vec<u8>, Vec<u8>)], method: u16, flags: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data, comp) in members {
        let local = out.len() as u32;
        let header = |sig: u32, central_dir: bool| {
            let mut h = sig.to_le_bytes().to_vec();
            if central_dir {
                h.extend(63u16.to_le_bytes());
            }
            h.extend(63u16.to_le_bytes());
            h.extend(flags.to_le_bytes());
            h.extend(method.to_le_bytes());
            h.extend(0x6000u16.to_le_bytes());
            h.extend(0x58C1u16.to_le_bytes());
            h.extend(crc32fast::hash(data).to_le_bytes());
            h.extend((comp.len() as u32).to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes());
            if central_dir {
                h.extend([0u8; 6]);
                h.extend(0u32.to_le_bytes());
                h.extend(local.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend(comp);
        central.extend(header(0x0201_4b50, true));
    }
    let cd_off = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((members.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(cd_off.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

/// Text-like data that compresses: words, repeats, and runs, with some
/// noise.
pub fn sample(seed: u64, len: usize) -> Vec<u8> {
    let noise = crate::pattern::bytes(seed, len);
    let words = crate::documents::words(seed + 1, len).into_bytes();
    let mut v = Vec::with_capacity(len);
    let mut i = 0;
    while v.len() < len {
        match noise[i % len] % 8 {
            0 => v.extend(std::iter::repeat_n(noise[(i + 1) % len], 3 + usize::from(noise[(i + 2) % len] % 40))),
            1 => v.extend(&noise[i % len..(i % len + 37).min(len)]),
            2 if v.len() > 300 => {
                let from = v.len() - 1 - usize::from(noise[(i + 3) % len]);
                for k in 0..20 {
                    v.push(v[from + k]);
                }
            }
            _ => v.extend(&words[i % len..(i % len + 50).min(len)]),
        }
        i += 51;
    }
    v.truncate(len);
    v
}

// ---------------------------------------------------------------- LZO1X

/// How many of each LZO1X instruction [`lzo1x_counted`] wrote.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LzoCounts {
    /// A literal run in the first byte (18..255).
    pub first_literals: usize,
    /// `0000LLLL` after a match with no literals: 4 or more literals.
    pub long_literals: usize,
    /// `0000DDSS` after 1..3 literals: 2 bytes from at most 1 KiB back.
    pub m1_near: usize,
    /// `0000DDSS` after 4 or more literals: 3 bytes from 2..3 KiB back.
    pub m1_far: usize,
    /// `01LDDDSS` and `1LLDDDSS`: 3..8 bytes from at most 2 KiB back.
    pub m2: usize,
    /// `001LLLLL`: from at most 16 KiB back.
    pub m3: usize,
    /// `0001HLLL`: from 16..48 KiB back.
    pub m4: usize,
    /// 1..3 literals carried in a match's last two bits.
    pub short_literals: usize,
    /// Lengths that needed extra bytes (zero bytes and a last one).
    pub extended: usize,
}

/// An LZO1X stream (bitstream version 0, as Linux's `lzo1x_1_compress`
/// writes for Btrfs) of `data`.
pub fn lzo1x(data: &[u8]) -> Vec<u8> {
    lzo1x_counted(data).0
}

/// A match the tokenizer picked: length, distance, and its instruction.
#[derive(Clone, Copy)]
enum LzoCopy {
    Near(usize),
    Far(usize),
    M2(usize, usize),
    M3(usize, usize),
    M4(usize, usize),
}

/// [`lzo1x`], with the instructions it used. Written from the format
/// description in the kernel's `Documentation/staging/lzo.rst`, apart
/// from (and checking) `foundling_core::lzo`. Greedy: the longest match
/// from a hash chain of 3-byte prefixes, a 2-byte match when 1..3
/// literals came before and nothing longer is there, a 3-byte match from
/// 2..3 KiB back after a longer literal run.
pub fn lzo1x_counted(data: &[u8]) -> (Vec<u8>, LzoCounts) {
    const MAX_DIST: usize = 49151;
    let n = data.len();
    // Each run of literals, then the match after it (the last has none).
    let mut runs: Vec<(usize, usize, Option<LzoCopy>)> = Vec::new();
    // Hash chains of 3-byte prefixes: the latest position per hash, and
    // for each position the one before it with the same hash.
    const NONE: usize = usize::MAX;
    let hash = |at: usize| {
        let v = (u32::from(data[at]) << 16) | (u32::from(data[at + 1]) << 8) | u32::from(data[at + 2]);
        (v.wrapping_mul(0x9E37_79B1) >> 18) as usize
    };
    let mut head = vec![NONE; 1 << 14];
    let mut prev = vec![NONE; n];
    let mut lit = 0;
    let mut i = 0;
    let add = |head: &mut [usize], prev: &mut [usize], at: usize| {
        if at + 3 <= n {
            let h = hash(at);
            prev[at] = head[h];
            head[h] = at;
        }
    };
    while i < n {
        let pending = i - lit;
        let state = pending.min(4);
        let mut best = (0usize, 0usize);
        if i + 3 <= n {
            let mut j = head[hash(i)];
            for _ in 0..16 {
                if j == NONE || i - j > MAX_DIST {
                    break;
                }
                let dist = i - j;
                let mut len = 0;
                while i + len < n && len < 1000 && data[j + len] == data[i + len] {
                    len += 1;
                }
                if len > best.0 {
                    best = (len, dist);
                }
                j = prev[j];
            }
        }
        let copy = if best.0 >= 3 {
            let (len, dist) = best;
            Some(if state == 4 && len == 3 && (2049..=3072).contains(&dist) {
                LzoCopy::Far(dist)
            } else if len <= 8 && dist <= 2048 {
                LzoCopy::M2(len, dist)
            } else if dist <= 16384 {
                LzoCopy::M3(len, dist)
            } else {
                LzoCopy::M4(len, dist)
            })
        } else if (1..=3).contains(&state) && i + 2 <= n {
            (1..=1024.min(i)).find(|&d| data[i - d..i - d + 2] == data[i..i + 2]).map(LzoCopy::Near)
        } else {
            None
        };
        let len = match copy {
            None => {
                add(&mut head, &mut prev, i);
                i += 1;
                continue;
            }
            Some(LzoCopy::Near(_)) => 2,
            Some(LzoCopy::Far(_)) => 3,
            Some(LzoCopy::M2(l, _) | LzoCopy::M3(l, _) | LzoCopy::M4(l, _)) => l,
        };
        runs.push((lit, i, copy));
        for k in i..i + len {
            add(&mut head, &mut prev, k);
        }
        i += len;
        lit = i;
    }
    runs.push((lit, n, None));

    let mut c = LzoCounts::default();
    let mut out = Vec::new();
    // `v` in the opcode's low bits when it fits `max`, else 0 and extra
    // bytes: a zero for every 255, then the rest.
    let ext = |out: &mut Vec<u8>, op: u8, v: usize, max: usize, c: &mut LzoCounts| {
        if v <= max {
            out.push(op | v as u8);
        } else {
            c.extended += 1;
            out.push(op);
            let mut rest = v - max;
            while rest > 255 {
                out.push(0);
                rest -= 255;
            }
            out.push(rest as u8);
        }
    };
    for (k, &(from, to, copy)) in runs.iter().enumerate() {
        let lits = &data[from..to];
        if k == 0 && (1..=238).contains(&lits.len()) {
            c.first_literals += 1;
            out.push(17 + lits.len() as u8);
        } else if lits.len() >= 4 {
            c.long_literals += 1;
            ext(&mut out, 0, lits.len() - 3, 15, &mut c);
        } else if !lits.is_empty() {
            c.short_literals += 1;
        }
        out.extend(lits);
        let Some(copy) = copy else { break };
        let next = runs.get(k + 1).map_or(0, |r| r.1 - r.0);
        let s = if (1..=3).contains(&next) { next as u8 } else { 0 };
        match copy {
            LzoCopy::Near(dist) | LzoCopy::Far(dist) => {
                let d = if matches!(copy, LzoCopy::Near(_)) {
                    c.m1_near += 1;
                    dist - 1
                } else {
                    c.m1_far += 1;
                    dist - 2049
                };
                out.push((((d & 3) as u8) << 2) | s);
                out.push((d >> 2) as u8);
            }
            LzoCopy::M2(len, dist) => {
                c.m2 += 1;
                let d = dist - 1;
                let op = if len <= 4 { 0x40 | ((len - 3) << 5) } else { 0x80 | ((len - 5) << 5) };
                out.push(op as u8 | (((d & 7) as u8) << 2) | s);
                out.push((d >> 3) as u8);
            }
            LzoCopy::M3(len, dist) => {
                c.m3 += 1;
                ext(&mut out, 0x20, len - 2, 31, &mut c);
                out.extend(((((dist - 1) as u16) << 2) | u16::from(s)).to_le_bytes());
            }
            LzoCopy::M4(len, dist) => {
                c.m4 += 1;
                let d = dist - 16384;
                ext(&mut out, 0x10 | (((d >> 14) as u8) << 3), len - 2, 7, &mut c);
                out.extend(((((d & 0x3fff) as u16) << 2) | u16::from(s)).to_le_bytes());
            }
        }
    }
    out.extend([0x11, 0, 0]);
    (out, c)
}

/// An LZO1X stream of `data` (at least 4 bytes) that is all literals: one
/// long literal run, then the end.
pub fn lzo1x_literals(data: &[u8]) -> Vec<u8> {
    assert!(data.len() >= 4, "a literal-only stream holds at least 4 bytes");
    let mut out = Vec::with_capacity(data.len() + 16);
    let v = data.len() - 3;
    if v <= 15 {
        out.push(v as u8);
    } else {
        out.push(0);
        let mut rest = v - 15;
        while rest > 255 {
            out.push(0);
            rest -= 255;
        }
        out.push(rest as u8);
    }
    out.extend(data);
    out.extend([0x11, 0, 0]);
    out
}

/// Raw Deflate (RFC 1951) of `data` at `level` (0 stores), by
/// `miniz_oxide`.
pub fn deflate(data: &[u8], level: u8) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec(data, level)
}

/// `data` compressed with Brotli (RFC 7932) at `quality` (0 to 11), by the
/// encoder of the vendored `compcol` (MIT, see `docs/THIRD-PARTY.md`).
/// Unlike the encoders above it isn't independent of the decoder the
/// carver uses (compcol's too); the decoder tests also take streams built
/// by hand from the RFC.
pub fn brotli(data: &[u8], quality: u8) -> Vec<u8> {
    use compcol::Encoder as _;
    let mut e = compcol::brotli::Encoder::with_config(compcol::brotli::EncoderConfig { quality });
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut rest = data;
    while !rest.is_empty() {
        let (p, _) = e.encode(rest, &mut buf).expect("brotli encode");
        rest = &rest[p.consumed..];
        out.extend_from_slice(&buf[..p.written]);
    }
    loop {
        let (p, status) = e.finish(&mut buf).expect("brotli finish");
        out.extend_from_slice(&buf[..p.written]);
        if status == compcol::Status::StreamEnd {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_values() {
        assert_eq!(crc64(b"123456789"), 0x995D_C9BB_DF19_39FA);
        assert_eq!(bz_crc(b"123456789"), 0xFC89_1918);
    }

    #[test]
    fn bzip2_zero_runs() {
        assert_eq!(rle1(&[7; 10]), vec![7, 7, 7, 7, 6]);
        assert_eq!(rle1(&[1, 2, 2, 2]), vec![1, 2, 2, 2]);
    }

    #[test]
    fn lzma_starts_with_a_zero() {
        let d = lzma_raw(b"hello hello hello", 3, 0, 2, 1 << 16, true);
        assert_eq!(d[0], 0);
        assert_eq!(lzma2_dict_prop(1 << 20), 16);
    }
}
