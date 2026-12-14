//! The LZMA, LZMA2 and bzip2 decoders (`foundling_carve::decomp`) against
//! the testkit's encoders, which were written separately from the same
//! format descriptions, and against hostile input: cut short, corrupted,
//! with trailing data, a huge dictionary claimed, or bombs that expand
//! past the work limit.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_carve::decomp::{self, Decoded, Limits, Stop};
use foundling_testkit::compress as enc;
use foundling_testkit::pattern;

fn ok(d: &Decoded, input: usize, data: &[u8]) {
    assert_eq!(d.stop, None, "{d:?}");
    assert_eq!(d.consumed, input as u64, "{d:?}");
    assert_eq!(d.produced, data.len() as u64);
    assert_eq!(d.crc32, crc32fast::hash(data));
}

type Decoder = Box<dyn Fn(&[u8]) -> Decoded>;

fn lim() -> Limits {
    Limits::default()
}

fn inputs() -> Vec<Vec<u8>> {
    vec![
        b"a".to_vec(),
        b"hello hello hello hello, said the echo".to_vec(),
        enc::sample(1, 70_000),
        pattern::bytes(2, 9000),
        vec![0; 5000],
        [enc::sample(3, 3000), pattern::bytes(4, 3000), enc::sample(3, 3000)].concat(),
    ]
}

#[test]
fn lzma_alone_with_size_or_marker() {
    for data in inputs() {
        for known in [true, false] {
            let f = enc::lzma_alone(&data, 1 << 16, known);
            ok(&decomp::lzma_alone(&f, &lim()), f.len(), &data);
            // Followed by anything: still ends exactly there.
            let mut more = f.clone();
            more.extend(pattern::bytes(9, 700));
            ok(&decomp::lzma_alone(&more, &lim()), f.len(), &data);
        }
    }
}

#[test]
fn lzma_raw_with_every_kind_of_properties() {
    let data = enc::sample(5, 20_000);
    for (lc, lp, pb) in [(0, 0, 0), (3, 0, 2), (8, 0, 0), (0, 4, 4), (4, 2, 1), (1, 3, 3)] {
        for marker in [false, true] {
            let raw = enc::lzma_raw(&data, lc, lp, pb, 1 << 16, marker);
            let mut props = [enc::lzma_props(lc, lp, pb), 0, 0, 0, 0];
            props[1..].copy_from_slice(&(1u32 << 16).to_le_bytes());
            ok(&decomp::lzma_raw(&raw, props, Some(data.len() as u64), &lim()), raw.len(), &data);
            if marker {
                ok(&decomp::lzma_raw(&raw, props, None, &lim()), raw.len(), &data);
            }
        }
    }
}

#[test]
fn lzma2_chunks_of_every_kind() {
    for data in inputs() {
        for chunk in [1000, 16 * 1024] {
            let s = enc::lzma2(&data, 1 << 20, chunk);
            ok(&decomp::lzma2(&s, enc::lzma2_dict_prop(1 << 20), &lim()), s.len(), &data);
        }
    }
}

#[test]
fn bzip2_blocks_and_runs() {
    for data in inputs() {
        let s = enc::bzip2(&data);
        ok(&decomp::bzip2(&s, &lim()), s.len(), &data);
    }
    // Several blocks, odd sizes, all byte values, long runs.
    let a = enc::sample(6, 30_000);
    let b: Vec<u8> = (0..=255u8).cycle().take(4000).collect();
    let c = vec![b'x'; 2000];
    let s = enc::bzip2_blocks(&[&a, &b, &c, &a[..77]], 2);
    let all = [a.clone(), b, c, a[..77].to_vec()].concat();
    ok(&decomp::bzip2(&s, &lim()), s.len(), &all);
}

#[test]
fn cut_short_is_truncated() {
    let data = enc::sample(7, 40_000);
    let files: Vec<(&str, Vec<u8>, Decoder)> = vec![
        ("lzma", enc::lzma_alone(&data, 1 << 16, false), Box::new(|b: &[u8]| decomp::lzma_alone(b, &lim()))),
        ("lzma2", enc::lzma2(&data, 1 << 20, 8000), Box::new(|b: &[u8]| decomp::lzma2(b, 16, &lim()))),
        ("bzip2", enc::bzip2(&data), Box::new(|b: &[u8]| decomp::bzip2(b, &lim()))),
    ];
    for (name, f, dec) in &files {
        for cut in [1, 5, 13, 20, f.len() / 3, f.len() - 1] {
            let d = dec(&f[..cut]);
            assert!(d.stop.is_some_and(Stop::is_damage), "{name} cut at {cut}: {d:?}");
        }
        // Every corrupted byte is noticed (a CRC, a size, or the end).
        for at in [7, f.len() / 2, f.len() - 3] {
            let mut bad = f.clone();
            bad[at] ^= 0x55;
            let d = dec(&bad);
            assert!(d.stop.is_some_and(Stop::is_damage) || d.crc32 != crc32fast::hash(&data), "{name} at {at}");
        }
    }
}

#[test]
fn bzip2_crcs_are_checked() {
    let data = enc::sample(8, 5000);
    let s = enc::bzip2(&data);
    // The block CRC: right after the 4-byte header and the 6-byte marker.
    let mut bad = s.clone();
    bad[12] ^= 1;
    assert_eq!(decomp::bzip2(&bad, &lim()).stop, Some(Stop::Bad));
    // The combined CRC: the stream's last bits.
    let mut bad = s.clone();
    let n = bad.len();
    bad[n - 2] ^= 0x10;
    assert_eq!(decomp::bzip2(&bad, &lim()).stop, Some(Stop::Bad));
}

#[test]
fn a_huge_dictionary_claim_costs_nothing() {
    let data = enc::sample(9, 10_000);
    let mut f = enc::lzma_alone(&data, 1 << 16, true);
    f[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
    ok(&decomp::lzma_alone(&f, &Limits { max_window: 1 << 20, ..lim() }), f.len(), &data);
    let s = enc::lzma2(&data, 1 << 20, 4000);
    ok(&decomp::lzma2(&s, 40, &Limits { max_window: 1 << 20, ..lim() }), s.len(), &data);
}

#[test]
fn reaching_past_the_window_is_budget_not_damage() {
    // A match 40 KiB back, with a window of only 32 KiB allowed.
    let mut data = pattern::bytes(10, 40_000);
    data.extend_from_within(..1000);
    let f = enc::lzma_alone(&data, 1 << 16, true);
    let d = decomp::lzma_alone(&f, &Limits { max_window: 32 << 10, ..lim() });
    assert_eq!(d.stop, Some(Stop::Budget), "{d:?}");
}

#[test]
fn bombs_stop_at_the_work_limit() {
    let data = vec![0u8; 3 << 20];
    let small = Limits { max_out: 1 << 20, ..lim() };
    let f = enc::lzma_alone(&data, 1 << 16, false);
    assert_eq!(decomp::lzma_alone(&f, &small).stop, Some(Stop::Budget));
    let s = enc::lzma2(&data, 1 << 20, 1 << 20);
    assert_eq!(decomp::lzma2(&s, 16, &small).stop, Some(Stop::Budget));
    let b = enc::bzip2(&data);
    assert_eq!(decomp::bzip2(&b, &small).stop, Some(Stop::Budget));
}

#[test]
fn garbage_never_panics() {
    for seed in 0..300u64 {
        let mut g = pattern::bytes(seed, 600);
        let lim = Limits { max_out: 1 << 20, max_window: 1 << 20 };
        let a = decomp::lzma_alone(&g, &lim);
        assert!(a.consumed <= g.len() as u64);
        g[0] = 0x5D;
        g[5..13].fill(0xFF);
        g[13] = 0;
        decomp::lzma_alone(&g, &lim);
        decomp::lzma2(&g, (seed % 41) as u8, &lim);
        g[..4].copy_from_slice(b"BZh9");
        g[4..10].copy_from_slice(&[0x31, 0x41, 0x59, 0x26, 0x53, 0x59]);
        let d = decomp::bzip2(&g, &lim);
        assert!(d.stop.is_some(), "{d:?}");
    }
}
