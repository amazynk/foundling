//! WOFF2 fonts, checked by decoding their Brotli stream: a sound structure
//! (never verified: no checksum covers the content) only when it decodes to exactly the size the table directory adds up to and
//! ends exactly where the header says; damaged where decoding fails, or
//! when the stream ends early or late, or its padding isn't zero.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_block::MemSource;
use foundling_carve::{Carved, Check, FileCheck, Reader, SearchSpace, check_file, format_for_name};
use foundling_testkit::other::{self as o, Woff2Extra};

fn judge(data: &[u8]) -> Option<Carved> {
    let src = MemSource::new(data.to_vec());
    let space = SearchSpace::whole(data.len() as u64);
    match check_file(format_for_name("font.woff2").expect("woff2"), &Reader::new(&src, &space)) {
        FileCheck::Parsed(c) => Some(c),
        _ => None,
    }
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn set32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Where a (single, untransformed) WOFF2 font's Brotli stream starts and
/// ends, from its table directory.
fn stream(f: &[u8]) -> (usize, usize) {
    let n = u16::from_be_bytes([f[12], f[13]]);
    let mut pos = 48;
    for _ in 0..n {
        let flags = f[pos];
        pos += 1;
        if flags & 0x3F == 0x3F {
            pos += 4;
        }
        while f[pos] & 0x80 != 0 {
            pos += 1;
        }
        pos += 1;
    }
    (pos, pos + be32(f, 20) as usize)
}

#[test]
fn whole_fonts_are_sound() {
    let fonts = [
        o::woff2(1, "Web Serif", 20_000),
        o::woff2(2, "Tiny", 10),
        o::woff2_with(
            3,
            "With Metadata",
            5000,
            &Woff2Extra { metadata: Some("<metadata/>".into()), ..Default::default() },
        ),
        o::woff2_with(4, "With Private", 5000, &Woff2Extra { private: Some(vec![7; 33]), ..Default::default() }),
        o::woff2_with(
            5,
            "Both",
            5000,
            &Woff2Extra { metadata: Some("<m/>".into()), private: Some(vec![1, 2, 3]), ..Default::default() },
        ),
        o::woff2_with(6, "Transformed", 5000, &Woff2Extra { transformed_glyf: true, ..Default::default() }),
        o::woff2_collection(7, &["One", "Two", "Three"], 4000),
    ];
    for f in &fonts {
        let c = judge(f).expect("parsed");
        assert_eq!((c.len, c.check), (f.len() as u64, Check::StructureOk), "{c:?}");
    }
    // Named and dated from the decoded `name` and `head`.
    let c = judge(&fonts[0]).unwrap();
    assert_eq!(c.title.as_deref(), Some("Web Serif"));
    assert!(c.taken.is_some());
}

fn not_sound(f: &[u8], what: &str) {
    if let Some(c) = judge(f) {
        assert!(c.check != Check::Verified && c.check != Check::StructureOk, "{what}: {c:?}");
    }
}

#[test]
fn damaged_fonts_are_not_sound() {
    let font = o::woff2(11, "Damaged", 20_000);
    let (data, end) = stream(&font);
    // A flipped byte in the stream's meta-block header.
    let mut f = font.clone();
    f[data + 1] ^= 0xFF;
    not_sound(&f, "flipped");
    // Cut short: damaged from where it ends.
    let cut = &font[..font.len() * 2 / 3];
    let c = judge(cut).expect("parsed");
    assert_eq!(c.check, Check::DamagedFrom { intact: cut.len() as u64 });
    // A total length that's wrong either way.
    for delta in [4i64, -4] {
        let mut f = font.clone();
        set32(&mut f, 8, (font.len() as i64 + delta) as u32);
        if delta > 0 {
            f.extend([0; 4]);
        }
        not_sound(&f, "wrong length");
    }
    // A stream that ends before the header says: four more bytes recorded
    // (and present, as zeros).
    let mut f = font[..end].to_vec();
    f.extend([0; 4]);
    f.extend(&font[end..]);
    set32(&mut f, 20, be32(&font, 20) + 4);
    let total = f.len() as u32;
    set32(&mut f, 8, total);
    not_sound(&f, "ends early");
    // One that runs past it: a byte fewer recorded.
    let mut f = font.clone();
    set32(&mut f, 20, be32(&font, 20) - 1);
    not_sound(&f, "ends late");
}

#[test]
fn padding_after_the_stream_must_be_zero() {
    let font = (0..20).map(|g| o::woff2(12, "Padded", 3000 + g)).find(|f| stream(f).1 < f.len()).expect("padded");
    let (_, end) = stream(&font);
    let mut f = font.clone();
    f[end] = 1;
    not_sound(&f, "padding");
}
