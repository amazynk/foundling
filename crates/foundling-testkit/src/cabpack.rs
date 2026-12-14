//! Compressors for cabinet folders, to build test cabinets: LZX (verbatim,
//! aligned-offset and uncompressed blocks, repeated offsets, the E8 call
//! translation) and MSZIP (Deflate with the history carried across
//! blocks).
//!
//! The LZX encoder is written from Microsoft's documentation only:
//! [MS-PATCH] "LZX DELTA Compression and Decompression" (bitstream, trees,
//! pretree codes, position slots, the E8 translation) and the cabinet
//! SDK's "Microsoft LZX Data Compression Format" (32 KiB frames, each
//! ending word-aligned and making up one CFDATA block; no match crossing a
//! frame; window 2^15 to 2^21). It is independent of the decoder it tests
//! (compcol's). The MSZIP encoder ([MS-MCI]) emits fixed-code Deflate
//! blocks whose matches may reach into the previous blocks.

use std::collections::HashMap;

/// One 32 KiB frame per data block, but for the last.
pub const FRAME: usize = 0x8000;

/// The kinds of LZX block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzxBlock {
    Verbatim,
    Aligned,
    Uncompressed,
}

/// How to compress a folder with LZX.
#[derive(Debug, Clone)]
pub struct Lzx {
    /// The window: 15 to 21.
    pub window_bits: u8,
    /// The E8 translation size, if the E8 translation is on.
    pub e8: Option<u32>,
    /// The LZX blocks' kinds, in turn (repeated as needed).
    pub kinds: Vec<LzxBlock>,
    /// Bytes per LZX block (independent of the 32 KiB frames).
    pub block_len: usize,
}

/// Position slots' footer bits and bases ([MS-PATCH] 2.6.2).
fn slots() -> (Vec<u32>, Vec<u32>) {
    let (mut extra, mut base) = (Vec::new(), Vec::new());
    let mut b = 0u32;
    for s in 0..51u32 {
        let e = if s < 4 {
            0
        } else if s < 36 {
            (s - 2) / 2
        } else {
            17
        };
        extra.push(e);
        base.push(b);
        b += 1 << e;
    }
    (extra, base)
}

/// The number of position slots for a window ([MS-PATCH] 2.1.6).
fn slot_count(window_bits: u8) -> usize {
    let (_, base) = slots();
    base.iter().position(|&b| b >= 1 << window_bits).expect("window")
}

/// Huffman code lengths for `freq`, none longer than `max`; at least two
/// symbols get a code (a tree has at least two elements).
fn lengths(freq: &[u32], max: u8) -> Vec<u8> {
    let mut f: Vec<u64> = freq.iter().map(|&x| u64::from(x)).collect();
    let used = f.iter().filter(|&&x| x > 0).count();
    for x in f.iter_mut().filter(|x| **x == 0).take(2usize.saturating_sub(used)) {
        *x = 1;
    }
    loop {
        // Plain Huffman by repeatedly merging the two lightest.
        let mut nodes: Vec<(u64, Vec<usize>)> =
            f.iter().enumerate().filter(|(_, x)| **x > 0).map(|(i, &x)| (x, vec![i])).collect();
        let mut len = vec![0u8; f.len()];
        while nodes.len() > 1 {
            nodes.sort_by_key(|a| std::cmp::Reverse(a.0));
            let (wa, a) = nodes.pop().expect("node");
            let (wb, b) = nodes.pop().expect("node");
            for &i in a.iter().chain(&b) {
                len[i] += 1;
            }
            nodes.push((wa + wb, [a, b].concat()));
        }
        if len.iter().all(|&l| l <= max) {
            return len;
        }
        for x in f.iter_mut().filter(|x| **x > 0) {
            *x = (*x).div_ceil(2);
        }
    }
}

/// Canonical codes for `len` (shorter first, then by symbol).
fn codes(len: &[u8]) -> Vec<u32> {
    let mut code = vec![0u32; len.len()];
    let mut next = 0u32;
    for l in 1..=16u8 {
        for (s, _) in len.iter().enumerate().filter(|(_, x)| **x == l) {
            code[s] = next;
            next += 1;
        }
        next <<= 1;
    }
    code
}

/// LZX's bitstream: 16-bit little-endian words, filled most significant
/// bit first; whole bytes may follow (an uncompressed block's).
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u32, k: u32) {
        for i in (0..k).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1);
            self.n += 1;
            if self.n == 16 {
                self.out.extend((self.acc as u16).to_le_bytes());
                self.acc = 0;
                self.n = 0;
            }
        }
    }

    /// Pad with zero bits to the next word (none if there).
    fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 16 - self.n);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Token {
    Lit(u8),
    /// Length, formatted offset.
    Match(u32, u32),
}

/// The forward E8 translation of one frame ([MS-PATCH] 2.2.2).
fn e8_translate(frame: &mut [u8], offset: usize, size: u32) {
    if offset >= 0x4000_0000 || frame.len() <= 10 {
        return;
    }
    let size = i64::from(size);
    let mut i = 0;
    while i < frame.len() - 10 {
        if frame[i] == 0xE8 {
            let cur = (offset + i) as i64;
            let disp = i64::from(i32::from_le_bytes([frame[i + 1], frame[i + 2], frame[i + 3], frame[i + 4]]));
            let mut target = cur + disp;
            if target >= 0 && target < size + cur {
                if target >= size {
                    target = disp - size;
                }
                frame[i + 1..i + 5].copy_from_slice(&(target as u32).to_le_bytes());
            }
            i += 4;
        }
        i += 1;
    }
}

/// Compress `data` as one LZX folder: the compressed bytes of each data
/// block (one 32 KiB frame each, the last perhaps shorter).
pub fn lzx(data: &[u8], o: &Lzx) -> Vec<Vec<u8>> {
    assert!((15..=21).contains(&o.window_bits) && o.block_len > 0 && !o.kinds.is_empty());
    let mut src = data.to_vec();
    if let Some(size) = o.e8 {
        for (k, frame) in src.chunks_mut(FRAME).enumerate() {
            e8_translate(frame, k * FRAME, size);
        }
    }
    let (extra, base) = slots();
    let nslots = slot_count(o.window_bits);
    let max_offset = (1usize << o.window_bits) - 3;
    let mut w = Bits::default();
    let mut frames = Vec::new();
    let mut cut = 0usize;
    // The stream header: the E8 bit and translation size.
    match o.e8 {
        Some(size) => {
            w.put(1, 1);
            w.put(size >> 16, 16);
            w.put(size & 0xFFFF, 16);
        }
        None => w.put(0, 1),
    }
    let (mut r0, mut r1, mut r2) = (1u32, 1u32, 1u32);
    let mut main_prev = vec![0u8; 256 + 8 * nslots];
    let mut len_prev = vec![0u8; 249];
    let mut heads: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
    let mut pos = 0usize;
    let mut kind_i = 0;
    // A frame ends: pad to a word and cut.
    let frame_end = |w: &mut Bits, frames: &mut Vec<Vec<u8>>, cut: &mut usize| {
        w.align();
        frames.push(w.out[*cut..].to_vec());
        *cut = w.out.len();
    };
    while pos < src.len() {
        let kind = o.kinds[kind_i % o.kinds.len()];
        kind_i += 1;
        let end = (pos + o.block_len).min(src.len());
        w.put(
            match kind {
                LzxBlock::Verbatim => 1,
                LzxBlock::Aligned => 2,
                LzxBlock::Uncompressed => 3,
            },
            3,
        );
        w.put((end - pos) as u32, 24);
        if kind == LzxBlock::Uncompressed {
            // 1 to 16 bits of padding, R0-R2, the bytes, and a pad byte
            // after an odd count.
            w.put(0, if w.n == 0 { 16 } else { 16 - w.n });
            for r in [r0, r1, r2] {
                w.out.extend(r.to_le_bytes());
            }
            for i in pos..end {
                w.out.push(src[i]);
                heads
                    .entry([src[i], *src.get(i + 1).unwrap_or(&0), *src.get(i + 2).unwrap_or(&0)])
                    .or_default()
                    .push(i);
                if (i + 1).is_multiple_of(FRAME) && i + 1 < src.len() {
                    frames.push(w.out[cut..].to_vec());
                    cut = w.out.len();
                }
            }
            if !(end - pos).is_multiple_of(2) {
                assert!(!end.is_multiple_of(FRAME), "an odd uncompressed block ending a frame");
                w.out.push(0);
            }
            pos = end;
            continue;
        }
        // Parse the block into tokens: the longest match at each place
        // (repeated offsets first), never crossing the block or a frame.
        let mut tokens = Vec::new();
        let mut p = pos;
        while p < end {
            let limit = (end - p).min(FRAME - p % FRAME).min(257);
            let run = |d: usize| (0..limit).take_while(|&k| src[p + k] == src[p + k - d]).count();
            let mut best: Option<(usize, u32)> = None;
            for (slot, r) in [r0, r1, r2].into_iter().enumerate() {
                let d = r as usize;
                if d >= 1 && d <= p && d <= max_offset {
                    let n = run(d);
                    if n >= 2 && best.is_none_or(|(m, _)| n > m) {
                        best = Some((n, slot as u32));
                    }
                }
            }
            if limit >= 3
                && let Some(list) = heads.get(&[src[p], src[p + 1], src[p + 2]])
            {
                for &q in list.iter().rev().take(8) {
                    let d = p - q;
                    if d > max_offset {
                        break;
                    }
                    let n = run(d);
                    if n >= 3 && best.is_none_or(|(m, _)| n > m + 1) {
                        best = Some((n, d as u32 + 2));
                    }
                }
            }
            let step = match best {
                Some((n, f)) => {
                    match f {
                        0 => {}
                        1 => std::mem::swap(&mut r0, &mut r1),
                        2 => std::mem::swap(&mut r0, &mut r2),
                        _ => {
                            (r2, r1, r0) = (r1, r0, f - 2);
                        }
                    }
                    tokens.push(Token::Match(n as u32, f));
                    n
                }
                None => {
                    tokens.push(Token::Lit(src[p]));
                    1
                }
            };
            for i in p..p + step {
                if i + 2 < src.len() {
                    heads.entry([src[i], src[i + 1], src[i + 2]]).or_default().push(i);
                }
            }
            p += step;
        }
        // The trees.
        let slot_of = |f: u32| base.iter().rposition(|&b| b <= f).expect("slot");
        let mut main_f = vec![0u32; 256 + 8 * nslots];
        let mut len_f = vec![0u32; 249];
        let mut al_f = vec![0u32; 8];
        for t in &tokens {
            match *t {
                Token::Lit(b) => main_f[usize::from(b)] += 1,
                Token::Match(n, f) => {
                    let s = slot_of(f);
                    let lh = (n - 2).min(7);
                    main_f[256 + s * 8 + lh as usize] += 1;
                    if lh == 7 {
                        len_f[(n - 9) as usize] += 1;
                    }
                    if kind == LzxBlock::Aligned && extra[s] >= 3 {
                        al_f[((f - base[s]) & 7) as usize] += 1;
                    }
                }
            }
        }
        let main_len = lengths(&main_f, 16);
        let len_len = lengths(&len_f, 16);
        let al_len = lengths(&al_f, 7);
        if kind == LzxBlock::Aligned {
            for &l in &al_len {
                w.put(u32::from(l), 3);
            }
        }
        tree(&mut w, &main_prev[..256], &main_len[..256]);
        tree(&mut w, &main_prev[256..], &main_len[256..]);
        tree(&mut w, &len_prev, &len_len);
        main_prev.clone_from(&main_len);
        len_prev.clone_from(&len_len);
        let (main_c, len_c, al_c) = (codes(&main_len), codes(&len_len), codes(&al_len));
        // The tokens, cutting a frame after each 32 KiB.
        let mut at = pos;
        for t in tokens {
            match t {
                Token::Lit(b) => {
                    w.put(main_c[usize::from(b)], u32::from(main_len[usize::from(b)]));
                    at += 1;
                }
                Token::Match(n, f) => {
                    let s = slot_of(f);
                    let lh = (n - 2).min(7);
                    let sym = 256 + s * 8 + lh as usize;
                    w.put(main_c[sym], u32::from(main_len[sym]));
                    if lh == 7 {
                        let l = (n - 9) as usize;
                        w.put(len_c[l], u32::from(len_len[l]));
                    }
                    let footer = f - base[s];
                    if kind == LzxBlock::Aligned && extra[s] >= 3 {
                        w.put(footer >> 3, extra[s] - 3);
                        let a = (footer & 7) as usize;
                        w.put(al_c[a], u32::from(al_len[a]));
                    } else {
                        w.put(footer, extra[s]);
                    }
                    at += n as usize;
                }
            }
            if at.is_multiple_of(FRAME) && at < src.len() {
                frame_end(&mut w, &mut frames, &mut cut);
            }
        }
        pos = end;
    }
    frame_end(&mut w, &mut frames, &mut cut);
    frames
}

/// One tree's path lengths, as deltas from `prev` coded with a pretree
/// ([MS-PATCH] 2.5): runs of zeros with codes 17 and 18, runs of a length
/// (over elements that had the same length before) with code 19.
fn tree(w: &mut Bits, prev: &[u8], new: &[u8]) {
    let delta = |i: usize| u32::from((17 + prev[i] - new[i]) % 17);
    let mut ops: Vec<(u32, u32, u32)> = Vec::new(); // code, extra bits, extra value
    let mut i = 0;
    while i < new.len() {
        let zeros = new[i..].iter().take_while(|&&l| l == 0).count();
        let same = (i..new.len()).take_while(|&j| new[j] == new[i] && prev[j] == prev[i]).count();
        if zeros >= 20 {
            let n = zeros.min(51);
            ops.push((18, 5, (n - 20) as u32));
            i += n;
        } else if zeros >= 4 {
            ops.push((17, 4, (zeros - 4) as u32));
            i += zeros;
        } else if same >= 4 {
            let n = same.min(5);
            ops.push((19, 1, (n - 4) as u32));
            ops.push((delta(i), 0, 0));
            i += n;
        } else {
            ops.push((delta(i), 0, 0));
            i += 1;
        }
    }
    let mut f = vec![0u32; 20];
    for &(c, ..) in &ops {
        f[c as usize] += 1;
    }
    let pl = lengths(&f, 15);
    let pc = codes(&pl);
    for &l in &pl {
        w.put(u32::from(l), 4);
    }
    for (c, k, v) in ops {
        w.put(pc[c as usize], u32::from(pl[c as usize]));
        w.put(v, k);
    }
}

/// The LZX `typeCompress` for a window.
pub fn lzx_type(window_bits: u8) -> u16 {
    3 | (u16::from(window_bits) << 8)
}

/// Compress `data` as one MSZIP folder: each block "CK" and a final
/// fixed-code Deflate block of up to 32 KiB, whose matches may reach back
/// up to 32 KiB, into the blocks before.
pub fn mszip(data: &[u8]) -> Vec<Vec<u8>> {
    let mut heads: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
    let mut blocks = Vec::new();
    for start in (0..data.len()).step_by(FRAME) {
        let end = (start + FRAME).min(data.len());
        let mut w = Deflate { out: b"CK".to_vec(), acc: 0, n: 0 };
        w.put(1, 1);
        w.put(1, 2);
        let mut p = start;
        while p < end {
            let limit = (end - p).min(258);
            let mut best = (0usize, 0usize);
            if limit >= 3
                && let Some(list) = heads.get(&[data[p], data[p + 1], data[p + 2]])
            {
                for &q in list.iter().rev().take(8) {
                    let d = p - q;
                    if d > FRAME {
                        break;
                    }
                    let n = (0..limit).take_while(|&k| data[p + k] == data[p + k - d]).count();
                    if n > best.0 {
                        best = (n, d);
                    }
                }
            }
            let step = if best.0 >= 3 {
                w.length(best.0);
                w.distance(best.1);
                best.0
            } else {
                w.literal(u32::from(data[p]));
                1
            };
            for i in p..p + step {
                if i + 2 < data.len() {
                    heads.entry([data[i], data[i + 1], data[i + 2]]).or_default().push(i);
                }
            }
            p += step;
        }
        w.literal(256);
        if w.n > 0 {
            w.out.push(w.acc as u8);
        }
        blocks.push(w.out);
    }
    blocks
}

/// Deflate's bitstream (least significant bit first; Huffman codes most
/// significant bit first), with the fixed codes.
struct Deflate {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Deflate {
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

    fn code(&mut self, c: u32, len: u32) {
        for i in (0..len).rev() {
            self.put((c >> i) & 1, 1);
        }
    }

    fn literal(&mut self, s: u32) {
        match s {
            0..=143 => self.code(0x30 + s, 8),
            144..=255 => self.code(0x190 + s - 144, 9),
            256..=279 => self.code(s - 256, 7),
            _ => self.code(0xC0 + s - 280, 8),
        }
    }

    fn length(&mut self, n: usize) {
        const BASE: [usize; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195,
            227, 258,
        ];
        const EXTRA: [u32; 29] =
            [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
        let k = BASE.iter().rposition(|&b| b <= n).expect("length");
        self.literal(257 + k as u32);
        self.put((n - BASE[k]) as u32, EXTRA[k]);
    }

    fn distance(&mut self, d: usize) {
        let k = (0..30).rposition(|k| dist_base(k) <= d).expect("distance");
        self.code(k as u32, 5);
        self.put((d - dist_base(k)) as u32, dist_extra(k));
    }
}

fn dist_extra(k: usize) -> u32 {
    if k < 4 { 0 } else { (k as u32 - 2) / 2 }
}

fn dist_base(k: usize) -> usize {
    (0..k).map(|j| 1usize << dist_extra(j)).sum::<usize>() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_counts_follow_the_window() {
        let n: Vec<usize> = (15..=21).map(slot_count).collect();
        assert_eq!(n, [30, 32, 34, 36, 38, 42, 50]);
    }

    #[test]
    fn mszip_blocks_inflate_with_history() {
        let data: Vec<u8> = (0..100_000u32).map(|i| b"abcdefgh"[(i as usize * 7 / 3) % 8] ^ (i / 5000) as u8).collect();
        let blocks = mszip(&data);
        assert_eq!(blocks.len(), 4);
        // The first block alone is a whole Deflate stream.
        let first = miniz_oxide::inflate::decompress_to_vec(&blocks[0][2..]).expect("inflate");
        assert_eq!(first, &data[..FRAME]);
    }

    #[test]
    fn e8_translation() {
        let mut f = vec![0u8; 40];
        f[3] = 0xE8;
        f[4..8].copy_from_slice(&100i32.to_le_bytes());
        e8_translate(&mut f, 0, 1000);
        assert_eq!(i32::from_le_bytes([f[4], f[5], f[6], f[7]]), 103);
    }
}
