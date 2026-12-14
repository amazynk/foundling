//! Cabinet folders checked by decoding: LZX and MSZIP folders built by the
//! testkit's own compressors decode to exactly their data and recorded
//! sizes; damage to the compressed data or the sizes is caught (where the
//! codes can show it), also in cabinets without checksums.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_block::MemSource;
use foundling_carve::decomp::{self, Limits, Stop};
use foundling_carve::{Check, FileCheck, Reader, SearchSpace, check_file, format_for_name};
use foundling_testkit::cabpack::{self, FRAME, Lzx, LzxBlock};
use foundling_testkit::documents::{self as d, CabMethod};

fn lzx(window_bits: u8, e8: Option<u32>, kinds: &[LzxBlock], block_len: usize) -> Lzx {
    Lzx { window_bits, e8, kinds: kinds.to_vec(), block_len }
}

/// Decode a folder of `blocks` with the public entry point.
fn decode(kind: u16, blocks: &[(Vec<u8>, u16)]) -> decomp::Decoded {
    let refs: Vec<(&[u8], u16)> = blocks.iter().map(|(b, s)| (b.as_slice(), *s)).collect();
    decomp::cab_folder(kind, &refs, &Limits::default())
}

fn crc(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(data);
    h.finalize()
}

/// The LZX settings the tests cover.
fn settings() -> Vec<(&'static str, Lzx)> {
    use LzxBlock::{Aligned as A, Uncompressed as U, Verbatim as V};
    vec![
        ("verbatim, window 15", lzx(15, None, &[V], 50_000)),
        ("aligned, window 21", lzx(21, None, &[A], 70_000)),
        ("verbatim and aligned, E8", lzx(16, Some(12_000_000), &[V, A], 20_000)),
        ("uncompressed", lzx(17, None, &[U], 40_000)),
        ("mixed, window 21", lzx(21, None, &[A, U, V], 30_000)),
        ("one block per frame, E8", lzx(18, Some(1 << 20), &[V, A], FRAME)),
    ]
}

#[test]
fn lzx_folders_decode_to_their_data() {
    let data = d::cab_sample(1, 200_000);
    for (what, o) in settings() {
        let (kind, blocks) = d::cab_folder(&data, &CabMethod::Lzx(o));
        assert_eq!(blocks.len(), data.len().div_ceil(FRAME), "{what}");
        let got = decode(kind, &blocks);
        assert_eq!(got.stop, None, "{what}: {got:?}");
        assert_eq!((got.produced, got.crc32), (data.len() as u64, crc(&data)), "{what}");
        let packed: usize = blocks.iter().map(|b| b.0.len()).sum();
        assert_eq!(got.consumed, packed as u64, "{what}");
    }
}

#[test]
fn lzx_short_folders() {
    // Less than a frame, and exactly one frame.
    for len in [1, 9, 11, 1000, FRAME] {
        let data = d::cab_sample(2, len);
        for (what, o) in settings() {
            let (kind, blocks) = d::cab_folder(&data, &CabMethod::Lzx(o));
            let got = decode(kind, &blocks);
            assert_eq!((got.stop, got.produced, got.crc32), (None, len as u64, crc(&data)), "{what}, {len} bytes");
        }
    }
}

#[test]
fn lzx_e8_translation_is_undone() {
    // Mostly calls: without undoing the translation the data would differ.
    let mut data = Vec::new();
    for i in 0..30_000i32 {
        data.push(0xE8);
        data.extend((i * 31 - 4000).to_le_bytes());
        data.push(0x90);
    }
    for kinds in [[LzxBlock::Verbatim], [LzxBlock::Aligned]] {
        let o = lzx(16, Some(1 << 24), &kinds, 60_000);
        let (kind, blocks) = d::cab_folder(&data, &CabMethod::Lzx(o));
        let got = decode(kind, &blocks);
        assert_eq!((got.stop, got.produced, got.crc32), (None, data.len() as u64, crc(&data)), "{kinds:?}");
    }
}

/// A frame that ends inside an uncompressed block has its E8 translation
/// undone too (compcol handed it on untranslated until Foundling's fix).
#[test]
fn lzx_e8_translation_in_uncompressed_blocks() {
    let data = d::cab_sample(1, 100_000);
    let o = lzx(21, Some(1 << 20), &[LzxBlock::Uncompressed], 40_000);
    let (kind, blocks) = d::cab_folder(&data, &CabMethod::Lzx(o));
    let got = decode(kind, &blocks);
    assert_eq!((got.stop, got.produced, got.crc32), (None, data.len() as u64, crc(&data)));
}

#[test]
fn mszip_folders_decode_to_their_data() {
    for len in [1, 5000, FRAME, 150_000] {
        let data = d::cab_sample(3, len);
        let (kind, blocks) = d::cab_folder(&data, &CabMethod::Mszip);
        let got = decode(kind, &blocks);
        assert_eq!((got.stop, got.produced, got.crc32), (None, len as u64, crc(&data)), "{len}");
    }
}

/// A folder: what it is, its `typeCompress`, and its blocks.
type Folder = (String, u16, Vec<(Vec<u8>, u16)>);

/// Folders of every method the tests cover.
fn folders() -> Vec<Folder> {
    let data = d::cab_sample(4, 120_000);
    let mut v: Vec<_> = settings()
        .into_iter()
        .map(|(what, o)| {
            let (k, b) = d::cab_folder(&data, &CabMethod::Lzx(o));
            (what.to_string(), k, b)
        })
        .collect();
    let (k, b) = d::cab_folder(&data, &CabMethod::Mszip);
    v.push(("mszip".into(), k, b));
    v
}

#[test]
fn wrong_sizes_and_missing_blocks_do_not_decode() {
    for (what, kind, blocks) in folders() {
        // A wrong recorded size. (An LZX folder's last block recorded as a
        // little short decodes as far as recorded: compcol stops there and
        // doesn't say what it left unread. In a cabinet, the files then no
        // longer fit their folder.)
        let lzx = kind & 0x0F == 3;
        let mut wrong = vec![(0usize, -1i32), (blocks.len() - 1, 1)];
        if !lzx {
            wrong.push((blocks.len() - 1, -1));
        }
        for (i, delta) in wrong {
            let mut bad = blocks.clone();
            bad[i].1 = (i32::from(bad[i].1) + delta) as u16;
            let got = decode(kind, &bad);
            assert_eq!(got.stop, Some(Stop::Bad), "{what}: block {i} size {delta:+}: {got:?}");
        }
        // A block cut short.
        let mut cut = blocks.clone();
        let n = cut[1].0.len() - 8;
        cut[1].0.truncate(n);
        assert!(decode(kind, &cut).stop.is_some(), "{what}: cut");
        // An LZX block missing: the bitstream no longer lines up. (Not in
        // blocks stored as they are, nor in MSZIP, where every block is a
        // whole Deflate stream: the rest just moves up.)
        if lzx && what != "uncompressed" {
            let mut gap = blocks.clone();
            gap.remove(1);
            assert!(decode(kind, &gap).stop.is_some(), "{what}: a block missing");
        }
        // MSZIP: bytes after a block's Deflate stream.
        if !lzx {
            let mut long = blocks.clone();
            long[0].0.push(0);
            assert_eq!(decode(kind, &long).stop, Some(Stop::Bad), "{what}: longer");
        }
    }
}

#[test]
fn changed_bytes_are_often_caught_and_never_panic() {
    // The codes have no check of their own: a changed byte may still decode
    // to the right sizes. Many don't, and none may panic or overrun.
    for (what, kind, blocks) in folders() {
        let total: u64 = blocks.iter().map(|b| u64::from(b.1)).sum();
        let (mut caught, mut n) = (0, 0);
        for i in (0..blocks[1].0.len()).step_by(41) {
            let mut bad = blocks.clone();
            bad[1].0[i] ^= 0x5A;
            let got = decode(kind, &bad);
            assert!(got.produced <= total, "{what}: {got:?}");
            n += 1;
            caught += usize::from(got.stop.is_some());
        }
        // Blocks stored as they are (LZX uncompressed) can't show it.
        if what != "uncompressed" && what != "mixed, window 21" {
            assert!(caught * 4 >= n, "{what}: only {caught} of {n} caught");
        }
    }
}

// ------------------------------------------------------------- cabinets

fn judge(data: &[u8]) -> Check {
    let src = MemSource::new(data.to_vec());
    let space = SearchSpace::whole(data.len() as u64);
    match check_file(format_for_name("a.cab").expect("cab"), &Reader::new(&src, &space)) {
        FileCheck::Parsed(c) => {
            assert!(c.len <= data.len() as u64);
            c.check
        }
        other => panic!("{other:?}"),
    }
}

fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("Setup\\setup.exe", d::cab_sample(10, 70_000)),
        ("Setup\\readme.txt", d::words(11, 9000).into_bytes()),
        ("Setup\\data.bin", d::cab_sample(12, 40_001)),
    ]
}

fn cabinet(method: &CabMethod, sums: bool) -> Vec<u8> {
    let files = files();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
    d::cab_packed(&refs, method, sums)
}

/// The compressed methods the cabinet tests cover.
fn methods() -> Vec<CabMethod> {
    use LzxBlock::{Aligned as A, Uncompressed as U, Verbatim as V};
    vec![
        CabMethod::Mszip,
        CabMethod::Lzx(lzx(15, None, &[V, A], 25_000)),
        CabMethod::Lzx(lzx(21, Some(3_000_000), &[A, V], 30_000)),
        CabMethod::Lzx(lzx(19, None, &[A, U, V], 30_000)),
    ]
}

/// Where a cabinet built by the testkit has its data blocks.
fn block_starts(cab: &[u8]) -> Vec<usize> {
    let le16 = |o: usize| usize::from(u16::from_le_bytes([cab[o], cab[o + 1]]));
    let first = u32::from_le_bytes([cab[36], cab[37], cab[38], cab[39]]) as usize;
    let mut v = vec![first];
    for _ in 1..le16(40) {
        let at = *v.last().unwrap();
        v.push(at + 8 + le16(at + 4));
    }
    v
}

#[test]
fn compressed_cabinets_are_verified_by_their_checksums() {
    for m in methods() {
        assert_eq!(judge(&cabinet(&m, true)), Check::Verified, "{m:?} with checksums");
        // Decoding cleanly without checksums proves the structure only.
        assert_eq!(judge(&cabinet(&m, false)), Check::StructureOk, "{m:?} without");
    }
    assert_eq!(judge(&cabinet(&CabMethod::Stored, false)), Check::StructureOk);
    assert_eq!(judge(&cabinet(&CabMethod::Stored, true)), Check::Verified);
}

#[test]
fn damage_without_checksums_is_found_by_decoding() {
    for m in methods() {
        let good = cabinet(&m, false);
        let starts = block_starts(&good);
        // Bytes changed in the third block, one at a time: some show, none
        // is taken for verified, and the damage is never put after the change.
        let mut seen = false;
        for at in (starts[2] + 8..starts[3]).step_by(23) {
            let mut bad = good.clone();
            bad[at] ^= 0x5A;
            match judge(&bad) {
                Check::StructureOk => {}
                Check::DamagedFrom { intact } => {
                    assert!(intact as usize <= at, "{m:?}: intact {intact} past the change at {at}");
                    seen = true;
                }
                other => panic!("{m:?}: {other:?} with a byte changed at {at}"),
            }
        }
        assert!(seen, "{m:?}: no change found");
        // A wrong recorded size in the second block: damaged from there.
        let mut bad = good.clone();
        bad[starts[1] + 6] ^= 1;
        assert_eq!(judge(&bad), Check::DamagedFrom { intact: (starts[1] / 512 * 512) as u64 }, "{m:?}");
        // With checksums, the changed byte is found where it is.
        let good = cabinet(&m, true);
        let mut bad = good.clone();
        let at = starts[2] + 8 + (starts[3] - starts[2] - 8) / 2;
        bad[at] ^= 0x5A;
        let check = judge(&bad);
        assert!(matches!(check, Check::DamagedFrom { intact } if intact as usize <= starts[2]), "{m:?}: {check:?}");
    }
}

#[test]
fn files_must_fit_their_folder() {
    // A file recorded as larger than the folder holds.
    for m in methods() {
        for sums in [false, true] {
            let mut bad = cabinet(&m, sums);
            // The last file's size (the third CFFILE entry's first field).
            let table = 44;
            let name = |at: usize| bad[at + 16..].iter().position(|&b| b == 0).unwrap();
            let second = table + 16 + name(table) + 1;
            let third = second + 16 + name(second) + 1;
            bad[third] = bad[third].wrapping_add(1);
            assert!(matches!(judge(&bad), Check::DamagedFrom { .. }), "{m:?}");
        }
    }
}

#[test]
fn cut_off_cabinets_are_not_whole() {
    for m in methods() {
        let good = cabinet(&m, false);
        let check = judge(&good[..good.len() - 3000]);
        assert!(matches!(check, Check::DamagedFrom { .. }), "{m:?}: {check:?}");
    }
}

#[test]
fn lzx_window_sizes_follow_the_folder() {
    // The same stream labelled with a smaller window than it was made for
    // uses fewer position slots: it doesn't decode.
    let data = d::cab_sample(5, 100_000);
    let (_, blocks) = d::cab_folder(&data, &CabMethod::Lzx(lzx(21, None, &[LzxBlock::Verbatim], 100_000)));
    let got = decode(cabpack::lzx_type(15), &blocks);
    assert!(got.stop.is_some() || got.crc32 != crc(&data), "{got:?}");
    // No window outside 15..21.
    assert_eq!(decode(cabpack::lzx_type(22), &blocks).stop, Some(Stop::Bad));
    assert_eq!(decode(cabpack::lzx_type(14), &blocks).stop, Some(Stop::Bad));
}
