//! The Brotli decoder (`foundling_carve::decomp::brotli`, the vendored
//! compcol behind an adapter) against RFC 7932 itself: streams written by
//! hand from the RFC's sections (each field derived and explained below),
//! the static dictionary and all 121 word transforms checked against the
//! RFC's own check values, then streams from compcol's encoder, and
//! hostile input (cut short, trailing data, bad padding, a large-window
//! header, limits).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_carve::decomp::{self, Decoded, Limits, Stop};
use foundling_testkit::compress as enc;
use foundling_testkit::pattern;

fn lim() -> Limits {
    Limits::default()
}

fn ok(d: &Decoded, input: usize, data: &[u8]) {
    assert_eq!(d.stop, None, "{d:?}");
    assert_eq!(d.consumed, input as u64, "{d:?}");
    assert_eq!(d.produced, data.len() as u64, "{d:?}");
    assert_eq!(d.crc32, crc32fast::hash(data), "{d:?}");
}

/// Packs fields the way RFC 7932 §1.5.1 says: integers from their least
/// significant bit, prefix codes from their most significant bit, both
/// into bytes from their least significant bit.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    n: usize,
}

impl Bits {
    /// An integer of `width` bits.
    fn int(&mut self, width: u32, v: u32) -> &mut Self {
        for i in 0..width {
            if self.n.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let last = self.bytes.len() - 1;
            self.bytes[last] |= (((v >> i) & 1) as u8) << (self.n % 8);
            self.n += 1;
        }
        self
    }
    /// A prefix code `code` of `len` bits.
    fn code(&mut self, len: u32, code: u32) -> &mut Self {
        for i in (0..len).rev() {
            self.int(1, (code >> i) & 1);
        }
        self
    }
    fn done(&self) -> Vec<u8> {
        self.bytes.clone()
    }
}

#[test]
fn bit_packing_follows_the_rfc_example() {
    // §1.5.1: 3-bit integer 6, 4-bit integer 2, prefix codes 110 and 10,
    // 12-bit integer 3628 pack into 10010110 11000101 11100010.
    let b = Bits::default().int(3, 6).int(4, 2).code(3, 0b110).code(2, 0b10).int(12, 3628).done();
    assert_eq!(b, [0b1001_0110, 0b1100_0101, 0b1110_0010]);
}

#[test]
fn hand_written_streams_from_the_rfc() {
    // The empty stream: WBITS 16 (one 0 bit), ISLAST 1, ISLASTEMPTY 1,
    // then zero padding: 0b110.
    ok(&decomp::brotli(&[0x06], &lim()), 1, b"");
    // §11.1's trivial compressor on "hello" (r = 5 - 1): the first byte,
    // 12 = 0b0000_1100, is WBITS 16 (a 0 bit) and an empty metadata block
    // (ISLAST 0, MNIBBLES 0 as bits 11, reserved 0, MSKIPBYTES 0, padding)
    // that brings the next meta-block to a byte boundary; that one is
    // ISLAST 0, MNIBBLES 4 (bits 00), MLEN - 1 = r over 16 bits from bit
    // 3 ((r & 31) << 3, r >> 5, r >> 13), ISUNCOMPRESSED (the 8), padding,
    // then the bytes; 3 is ISLAST 1, ISLASTEMPTY 1.
    let hello = [12, 4 << 3, 0, 8, b'h', b'e', b'l', b'l', b'o', 3];
    ok(&decomp::brotli(&hello, &lim()), hello.len(), b"hello");
    // The same, built field by field (§9.1, §9.2).
    let mut b = Bits::default();
    b.int(1, 0); // WBITS 16
    b.int(1, 0).int(2, 3).int(1, 0).int(2, 0).int(1, 0); // empty metadata, padding
    b.int(1, 0).int(2, 0).int(16, 4).int(1, 1); // not last, 4 nibbles, MLEN 5, uncompressed
    b.int(4, 0); // to the byte boundary
    for &c in b"hello" {
        b.int(8, u32::from(c));
    }
    // A metadata block (§9.2): ISLAST 0, MNIBBLES 0 (bits 11), reserved
    // 0, MSKIPBYTES 1, MSKIPLEN - 1 = 2, padding, three metadata bytes.
    b.int(1, 0).int(2, 3).int(1, 0).int(2, 1).int(8, 2).int(2, 0);
    for c in [0xAA, 0xBB, 0xCC] {
        b.int(8, c);
    }
    b.int(1, 1).int(1, 1); // ISLAST, ISLASTEMPTY
    let s = b.done();
    assert_eq!(&s[..9], &hello[..9]);
    ok(&decomp::brotli(&s, &lim()), s.len(), b"hello");
    // Window sizes (§9.1): WBITS 10 is 0100001, 24 is 1111, 17 0000001.
    for (bits, width) in [(0b010_0001, 7), (0b1111, 4), (0b000_0001, 7), (0b111_0001, 7)] {
        let s = Bits::default().int(width, bits).int(1, 1).int(1, 1).done();
        ok(&decomp::brotli(&s, &lim()), s.len(), b"");
    }
}

/// NDBITS (RFC 7932 §8 and Appendix A): log2 of the number of words of
/// each length.
const NDBITS: [u32; 25] = [0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5];

/// The static dictionary as vendored with compcol.
const DICT: &[u8] = include_bytes!("../../../vendor/compcol/src/brotli/dictionary.bin");

fn doffset(len: usize) -> usize {
    (4..len).map(|l| l << NDBITS[l]).sum()
}

#[test]
fn the_vendored_dictionary_is_the_rfcs() {
    // Appendix A: 122,784 bytes with CRC-32 0x5136cb04; §8: DICTSIZE is
    // DOFFSET[24] + 24 * NWORDS[24].
    assert_eq!(DICT.len(), 122_784);
    assert_eq!(crc32fast::hash(DICT), 0x5136_CB04);
    assert_eq!(doffset(25), DICT.len());
    // The first words of length 4 and 5, as Appendix A's hex begins
    // ("74696d65" ...) and as it stands at DOFFSET[5] = 4096.
    assert_eq!(&DICT[..16], b"timedownlifeleft");
    assert_eq!(doffset(5), 4096);
}

/// The word transforms of Appendix B: prefix, elementary transform (0
/// Identity, 1 FermentFirst, 2 FermentAll, 3..=11 OmitFirst1..9, 12..=20
/// OmitLast1..9), suffix.
const TRANSFORMS: [(&str, u8, &str); 121] = [
    ("", 0, ""),
    ("", 0, " "),
    (" ", 0, " "),
    ("", 3, ""),
    ("", 1, " "),
    ("", 0, " the "),
    (" ", 0, ""),
    ("s ", 0, " "),
    ("", 0, " of "),
    ("", 1, ""),
    ("", 0, " and "),
    ("", 4, ""),
    ("", 12, ""),
    (", ", 0, " "),
    ("", 0, ", "),
    (" ", 1, " "),
    ("", 0, " in "),
    ("", 0, " to "),
    ("e ", 0, " "),
    ("", 0, "\""),
    ("", 0, "."),
    ("", 0, "\">"),
    ("", 0, "\n"),
    ("", 14, ""),
    ("", 0, "]"),
    ("", 0, " for "),
    ("", 5, ""),
    ("", 13, ""),
    ("", 0, " a "),
    ("", 0, " that "),
    (" ", 1, ""),
    ("", 0, ". "),
    (".", 0, ""),
    (" ", 0, ", "),
    ("", 6, ""),
    ("", 0, " with "),
    ("", 0, "'"),
    ("", 0, " from "),
    ("", 0, " by "),
    ("", 7, ""),
    ("", 8, ""),
    (" the ", 0, ""),
    ("", 15, ""),
    ("", 0, ". The "),
    ("", 2, ""),
    ("", 0, " on "),
    ("", 0, " as "),
    ("", 0, " is "),
    ("", 18, ""),
    ("", 12, "ing "),
    ("", 0, "\n\t"),
    ("", 0, ":"),
    (" ", 0, ". "),
    ("", 0, "ed "),
    ("", 11, ""),
    ("", 9, ""),
    ("", 17, ""),
    ("", 0, "("),
    ("", 1, ", "),
    ("", 19, ""),
    ("", 0, " at "),
    ("", 0, "ly "),
    (" the ", 0, " of "),
    ("", 16, ""),
    ("", 20, ""),
    (" ", 1, ", "),
    ("", 1, "\""),
    (".", 0, "("),
    ("", 2, " "),
    ("", 1, "\">"),
    ("", 0, "=\""),
    (" ", 0, "."),
    (".com/", 0, ""),
    (" the ", 0, " of the "),
    ("", 1, "'"),
    ("", 0, ". This "),
    ("", 0, ","),
    (".", 0, " "),
    ("", 1, "("),
    ("", 1, "."),
    ("", 0, " not "),
    (" ", 0, "=\""),
    ("", 0, "er "),
    (" ", 2, " "),
    ("", 0, "al "),
    (" ", 2, ""),
    ("", 0, "='"),
    ("", 2, "\""),
    ("", 1, ". "),
    (" ", 0, "("),
    ("", 0, "ful "),
    (" ", 1, ". "),
    ("", 0, "ive "),
    ("", 0, "less "),
    ("", 2, "'"),
    ("", 0, "est "),
    (" ", 1, "."),
    ("", 2, "\">"),
    (" ", 0, "='"),
    ("", 1, ","),
    ("", 0, "ize "),
    ("", 2, "."),
    ("\u{a0}", 0, ""),
    (" ", 0, ","),
    ("", 1, "=\""),
    ("", 2, "=\""),
    ("", 0, "ous "),
    ("", 2, ", "),
    ("", 1, "='"),
    (" ", 1, ","),
    (" ", 2, "=\""),
    (" ", 2, ", "),
    ("", 2, ","),
    ("", 2, "("),
    ("", 2, ". "),
    (" ", 2, "."),
    ("", 2, "='"),
    (" ", 2, ". "),
    (" ", 1, "=\""),
    (" ", 2, "='"),
    (" ", 1, "='"),
];

#[test]
fn the_transform_table_here_is_appendix_b() {
    // Appendix B's check: each transform as its prefix, a zero, its
    // elementary transform's number, its suffix, a zero: 648 bytes with
    // CRC-32 0x3d965f81. (Transform 102's prefix is the bytes C2 A0.)
    let mut seq = Vec::new();
    for (prefix, t, suffix) in TRANSFORMS {
        seq.extend(prefix.as_bytes());
        seq.push(0);
        seq.push(t);
        seq.extend(suffix.as_bytes());
        seq.push(0);
    }
    assert_eq!(seq.len(), 648);
    assert_eq!(crc32fast::hash(&seq), 0x3D96_5F81);
}

/// §8's Ferment, on `w[pos..]`: how many bytes it stepped over.
fn ferment(w: &mut [u8], pos: usize) -> usize {
    if w[pos] < 192 {
        if w[pos].is_ascii_lowercase() {
            w[pos] ^= 32;
        }
        1
    } else if w[pos] < 224 {
        if pos + 1 < w.len() {
            w[pos + 1] ^= 32;
        }
        2
    } else {
        if pos + 2 < w.len() {
            w[pos + 2] ^= 5;
        }
        3
    }
}

/// Transform `id` of `word`, per §8 and Appendix B.
fn transform(word: &[u8], id: usize) -> Vec<u8> {
    let (prefix, t, suffix) = TRANSFORMS[id];
    let mut w = word.to_vec();
    match t {
        0 => {}
        1 => {
            if !w.is_empty() {
                ferment(&mut w, 0);
            }
        }
        2 => {
            let mut i = 0;
            while i < w.len() {
                i += ferment(&mut w, i);
            }
        }
        3..=11 => w = w.get(usize::from(t - 2)..).unwrap_or_default().to_vec(),
        _ => w.truncate(w.len().saturating_sub(usize::from(t - 11))),
    }
    [prefix.as_bytes(), &w, suffix.as_bytes()].concat()
}

/// A one-command stream whose output is a static dictionary word: `len`
/// (4 to 24) is the copy length, `distance` the backward distance, which
/// past the (empty) output is the word `distance - 1` (§8: max allowed
/// distance 0, word_id = distance - 1, its low NDBITS[len] bits the word,
/// the rest the transform). `mlen` is the meta-block's length.
///
/// The meta-block (§9.2): ISLAST 1, ISLASTEMPTY 0, MNIBBLES 4, MLEN - 1;
/// one block type in each category (NBLTYPESx 1: a 0 bit each);
/// NPOSTFIX 0, NDIRECT 0; context mode LSB6 (2 bits); one tree each
/// (NTREESL and NTREESD). Then three simple prefix codes (§3.4) of one symbol each (HSKIP 1,
/// NSYM - 1 = 0, the symbol), which take no bits to decode: literal 0
/// (8 bits), the insert-and-copy symbol (10 bits; §5: insert code 0, copy
/// code c, an explicit distance: cell 128 for copy codes 0..7, 192 for
/// 8..15, 384 for 16..23, plus c & 7), and the distance symbol (alphabet
/// 16 + 48 = 64: 6 bits). Then the command: the copy length's extra bits,
/// the distance's extra bits (§4, NPOSTFIX 0, NDIRECT 0: distance - 1 + 4
/// = (2 + h) << n + extra, symbol 16 + 2 (n - 1) + h).
fn dictionary_stream(len: u32, distance: u32, mlen: u32) -> Vec<u8> {
    const COPY: [(u32, u32); 24] = [
        (0, 2),
        (0, 3),
        (0, 4),
        (0, 5),
        (0, 6),
        (0, 7),
        (0, 8),
        (0, 9),
        (1, 10),
        (1, 12),
        (2, 14),
        (2, 18),
        (3, 22),
        (3, 30),
        (4, 38),
        (4, 54),
        (5, 70),
        (5, 102),
        (6, 134),
        (7, 198),
        (8, 326),
        (9, 582),
        (10, 1094),
        (24, 2118),
    ];
    let c = (0..24).rev().find(|&c| COPY[c].1 <= len).unwrap();
    let cell = [128, 192, 384][c / 8];
    let v = distance - 1 + 4;
    let n = 31 - v.leading_zeros() - 1;
    let h = (v >> n) & 1;
    let dcode = 16 + 2 * (n - 1) + h;
    let mut b = Bits::default();
    b.int(1, 0); // WBITS 16
    b.int(1, 1).int(1, 0).int(2, 0).int(16, mlen - 1);
    b.int(1, 0).int(1, 0).int(1, 0); // NBLTYPESL, I, D = 1
    b.int(2, 0).int(4, 0).int(2, 0); // NPOSTFIX, NDIRECT, CMODE
    b.int(1, 0).int(1, 0); // NTREESL, NTREESD = 1
    b.int(2, 1).int(2, 0).int(8, 0); // literals
    b.int(2, 1).int(2, 0).int(10, cell + (c as u32 & 7)); // insert and copy
    b.int(2, 1).int(2, 0).int(6, dcode); // distances
    b.int(COPY[c].0, len - COPY[c].1);
    b.int(n, v - ((2 + h) << n));
    b.done()
}

#[test]
fn dictionary_words_with_every_transform() {
    // "time", the first word of length 4: distance 1 (word_id 0).
    let s = dictionary_stream(4, 1, 4);
    ok(&decomp::brotli(&s, &lim()), s.len(), b"time");
    // FermentFirst (transform 9) of the same word: word_id 9 << 10.
    let s = dictionary_stream(4, (9 << 10) + 1, 4);
    ok(&decomp::brotli(&s, &lim()), s.len(), b"Time");
    // Every transform of the first word of each length, against the
    // table above (checked against Appendix B's CRC).
    for len in [4u32, 5, 9, 12, 18, 24] {
        let at = doffset(len as usize);
        for (id, idx) in (0..121u32).zip((0..).step_by(7)) {
            let idx = idx % (1 << NDBITS[len as usize]);
            let at = at + (idx as usize) * len as usize;
            let word = &DICT[at..at + len as usize];
            let want = transform(word, id as usize);
            if want.is_empty() {
                continue;
            }
            let distance = (id << NDBITS[len as usize]) + idx + 1;
            let s = dictionary_stream(len, distance, want.len() as u32);
            ok(&decomp::brotli(&s, &lim()), s.len(), &want);
        }
    }
    // Known effects on a known word: "life" (index 2).
    for (id, want) in [
        (44, &b"LIFE"[..]),
        (3, b"ife"),
        (12, b"lif"),
        (41, b" the life"),
        (73, b" the life of the "),
        (102, b"\xc2\xa0life"),
    ] {
        let s = dictionary_stream(4, (id << 10) + 2 + 1, want.len() as u32);
        ok(&decomp::brotli(&s, &lim()), s.len(), want);
    }
}

#[test]
fn invalid_dictionary_references_are_bad() {
    // Transform 121 doesn't exist.
    let s = dictionary_stream(4, (121 << 10) + 1, 4);
    assert_eq!(decomp::brotli(&s, &lim()).stop, Some(Stop::Bad));
    // A word that would overrun its meta-block's length.
    let s = dictionary_stream(4, 1, 3);
    assert_eq!(decomp::brotli(&s, &lim()).stop, Some(Stop::Bad));
    // The empty-output copy of length 3: no words that short.
    let s = dictionary_stream(3, 1, 3);
    assert_eq!(decomp::brotli(&s, &lim()).stop, Some(Stop::Bad));
}

fn inputs() -> Vec<Vec<u8>> {
    vec![
        b"a".to_vec(),
        b"the time of the life of the people in the world, and the time to come".to_vec(),
        enc::sample(1, 20_000),
        pattern::bytes(2, 5000),
        vec![0; 100_000],
        [enc::sample(3, 2000), pattern::bytes(4, 2000), enc::sample(3, 2000)].concat(),
    ]
}

#[test]
fn compcols_encoder_round_trips_at_several_qualities() {
    for data in inputs() {
        for q in [0, 3, 6] {
            let s = enc::brotli(&data, q);
            ok(&decomp::brotli(&s, &lim()), s.len(), &data);
            // Followed by anything: still ends exactly there.
            let mut more = s.clone();
            more.extend(pattern::bytes(9, 700));
            ok(&decomp::brotli(&more, &lim()), s.len(), &data);
            // Cut anywhere: never whole.
            for cut in [1, s.len() / 2, s.len() - 1] {
                let d = decomp::brotli(&s[..cut], &lim());
                assert_eq!(d.stop, Some(Stop::Truncated), "q{q} cut at {cut}: {d:?}");
            }
        }
    }
}

#[test]
fn padding_after_the_last_meta_block_must_be_zero() {
    // 0x06 with a bit set in its spare bits.
    assert_eq!(decomp::brotli(&[0x0E], &lim()).stop, Some(Stop::Bad));
    // §11.1's "hello" ending 0x83 instead of 0x03.
    let hello = [12, 4 << 3, 0, 8, b'h', b'e', b'l', b'l', b'o', 0x83];
    let d = decomp::brotli(&hello, &lim());
    assert_eq!((d.stop, d.consumed), (Some(Stop::Bad), hello.len() as u64));
    // Followed by more: the same.
    let d = decomp::brotli(&[&hello[..], b"more"].concat(), &lim());
    assert_eq!((d.stop, d.consumed), (Some(Stop::Bad), hello.len() as u64));
}

#[test]
fn large_windows_and_limits() {
    // §9.1's one invalid pattern, 0010001, is the large-window form
    // (not RFC 7932): unsupported, not damage.
    let s = Bits::default().int(7, 0b001_0001).int(1, 1).int(1, 1).done();
    assert_eq!(decomp::brotli(&s, &lim()).stop, Some(Stop::Unsupported));
    // WBITS 24: a 16 MiB window, more than a smaller limit allows.
    let s = Bits::default().int(4, 0b1111).int(1, 1).int(1, 1).done();
    let small = Limits { max_window: 1 << 20, ..lim() };
    assert_eq!(decomp::brotli(&s, &small).stop, Some(Stop::Budget));
    // A bomb stops at the work limit.
    let s = enc::brotli(&vec![0u8; 3 << 20], 5);
    let d = decomp::brotli(&s, &Limits { max_out: 1 << 20, ..lim() });
    assert_eq!((d.stop, d.produced), (Some(Stop::Budget), 1 << 20));
}

#[test]
fn damage_is_found_and_garbage_never_panics() {
    let data = enc::sample(7, 40_000);
    let s = enc::brotli(&data, 9);
    let mut bad = 0;
    for at in (0..s.len()).step_by(97) {
        let mut x = s.clone();
        x[at] ^= 0x5A;
        let d = decomp::brotli(&x, &lim());
        assert!(d.consumed <= x.len() as u64);
        if d.stop.is_some() || d.crc32 != crc32fast::hash(&data) {
            bad += 1;
        }
    }
    assert!(bad > 0);
    for seed in 0..300u64 {
        let g = pattern::bytes(seed, 600);
        let d = decomp::brotli(&g, &Limits { max_out: 1 << 20, max_window: 1 << 20 });
        assert!(d.consumed <= g.len() as u64 && d.produced <= 1 << 20, "{d:?}");
    }
}
