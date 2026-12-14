//! RAR archives of every generation, checked by their content: RAR 1.3,
//! 1.5, 2.0, 2.9 and 5, stored and compressed, solid, encrypted, in
//! volumes, damaged, cut off, and after a self-extractor's program.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_block::MemSource;
use foundling_carve::{Carved, Check, FileCheck, Reader, SearchSpace, check_file, formats};
use foundling_testkit::rar::{self as tk, Options, Version};

const ALL: [Version; 5] = [Version::V13, Version::V15, Version::V20, Version::V29, Version::V50];

/// The archive at the start of `data`, as the carver judges it.
fn judge(data: &[u8]) -> Option<Carved> {
    let src = MemSource::new(data.to_vec());
    let space = SearchSpace::whole(data.len() as u64);
    match check_file(&formats::Rar, &Reader::new(&src, &space)) {
        FileCheck::Parsed(c) => Some(c),
        _ => None,
    }
}

fn opts(store: bool, solid: bool) -> Options {
    Options { store, solid, ..Options::default() }
}

#[test]
fn every_generation_stored_and_compressed_is_verified() {
    for v in ALL {
        for (store, solid) in [(true, false), (false, false), (false, true)] {
            let a = tk::archive(1, "Holiday", 3, 5000, v, opts(store, solid));
            let c = judge(&a).unwrap_or_else(|| panic!("{v:?} store {store} solid {solid}: not found"));
            assert_eq!(c.len, a.len() as u64, "{v:?} store {store} solid {solid}: {c:?}");
            assert_eq!(c.check, Check::Verified, "{v:?} store {store} solid {solid}: {c:?}");
            // An end header (RAR 5), or headers that stop clear of a block
            // boundary: the end is known.
            let clear = a.len().next_multiple_of(512) - a.len() >= 32;
            assert_eq!(c.end_uncertain, v != Version::V50 && !clear, "{v:?} store {store} solid {solid}: {c:?}");
            assert_eq!(c.title.as_deref(), Some("Holiday"), "{v:?}");
        }
    }
}

/// A RAR 5 archive of one stored file whose header records a BLAKE2sp
/// hash (`blake`) as well as its CRC-32.
fn rar5_blake(data: &[u8], blake: [u8; 32]) -> Vec<u8> {
    fn header(body: &[u8]) -> Vec<u8> {
        let mut sized = vec![body.len() as u8];
        sized.extend(body);
        let mut v = crc32fast::hash(&sized).to_le_bytes().to_vec();
        v.extend(sized);
        v
    }
    let mut v = b"Rar!\x1a\x07\x01\x00".to_vec();
    v.extend(header(&[1, 0, 0]));
    let mut extra = vec![34, 2, 0];
    extra.extend(blake);
    let len = data.len() as u16;
    let mut b = vec![2, 0x03, extra.len() as u8, (len as u8) | 0x80, (len >> 7) as u8, 0x04];
    b.extend([(len as u8) | 0x80, (len >> 7) as u8, 0x20]);
    b.extend(crc32fast::hash(data).to_le_bytes());
    b.extend([0, 1, 5]);
    b.extend(b"a.txt");
    b.extend(extra);
    v.extend(header(&b));
    v.extend(data);
    v.extend(header(&[5, 0, 0]));
    v
}

#[test]
fn rar5_blake2sp_hashes_are_checked() {
    let data: Vec<u8> = (0..4097).map(|i| (i % 251) as u8).collect();
    let want: [u8; 32] = (0..32)
        .map(|i| {
            u8::from_str_radix(
                &"055d3f5f5440fe6c8dd0dcceb503b93caa03a533b71b1e47b4fdcb5577b8762a"[i * 2..i * 2 + 2],
                16,
            )
        })
        .collect::<Result<Vec<u8>, _>>()
        .unwrap()
        .try_into()
        .unwrap();
    let a = rar5_blake(&data, want);
    assert_eq!(judge(&a).unwrap().check, Check::Verified);
    let mut wrong = want;
    wrong[0] ^= 1;
    // The CRC-32 still matches: only the hash tells.
    let c = judge(&rar5_blake(&data, wrong)).unwrap();
    assert!(matches!(c.check, Check::DamagedFrom { .. }), "{c:?}");
}

#[test]
fn solid_archives_really_are_solid() {
    // RAR 1.3 and 1.5: the archive's solid flag; 2.x and 2.9: the second
    // file's; 5: its compression information. A solid member decoded on
    // its own, without the history before it, isn't what was stored.
    let a = tk::archive(1, "Holiday", 3, 5000, Version::V13, opts(false, true));
    assert_ne!(a[6] & 0x08, 0);
    let a = tk::archive(1, "Holiday", 3, 5000, Version::V15, opts(false, true));
    assert_ne!(a[10] & 0x08, 0);
    for v in [Version::V20, Version::V29] {
        let a = tk::archive(1, "Holiday", 3, 5000, v, opts(false, true));
        let name = find(&a, b"Holiday/clip1.txt").unwrap();
        assert_ne!(a[name - 32 + 3] & 0x10, 0, "{v:?}");
    }
    let a = tk::archive(1, "Holiday", 3, 5000, Version::V50, opts(false, true));
    let name = find(&a, b"Holiday/clip1.txt").unwrap();
    // Compression information is the vint before the host OS and the
    // name's length, both one byte here.
    let comp = u16::from(a[name - 4]) | u16::from(a[name - 3]) << 7;
    assert_ne!(comp & 0x40, 0, "{:02x?}", &a[name - 8..name]);
}

/// Where `needle` first is in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn damaged(c: &Carved) -> u64 {
    match c.check {
        Check::DamagedFrom { intact } => intact,
        other => panic!("not damaged: {other:?} ({c:?})"),
    }
}

#[test]
fn encrypted_members_keep_their_structure_but_are_never_verified() {
    for v in [Version::V20, Version::V29, Version::V50] {
        let o = Options { password: Some("secret"), ..Options::default() };
        let a = tk::archive(2, "Taxes", 2, 4000, v, o);
        let c = judge(&a).unwrap();
        assert_eq!((c.len, c.check), (a.len() as u64, Check::StructureOk), "{v:?}: {c:?}");
        assert_eq!(c.title.as_deref(), Some("Taxes"), "{v:?}");
    }
}

#[test]
fn encrypted_headers_are_kept_with_an_uncertain_end() {
    for v in [Version::V29, Version::V50] {
        let o = Options { password: Some("secret"), header_encryption: true, ..Options::default() };
        let a = tk::archive(3, "Taxes", 2, 4000, v, o);
        let c = judge(&a).unwrap();
        assert_eq!(c.check, Check::StructureOk, "{v:?}: {c:?}");
        assert!(c.end_uncertain && c.len >= a.len() as u64, "{v:?}: {c:?}");
    }
}

#[test]
fn one_volume_of_a_set_is_not_claimed_whole() {
    for v in [Version::V20, Version::V29, Version::V50] {
        for store in [true, false] {
            let vols = tk::volumes(4, "Set", 1, 30_000, v, opts(store, false), 8000);
            assert!(vols.len() >= 3, "{v:?}: {} volumes", vols.len());
            for (i, vol) in vols.iter().enumerate() {
                let c = judge(vol).unwrap_or_else(|| panic!("{v:?} volume {i}"));
                assert_eq!(c.len, vol.len() as u64, "{v:?} volume {i}: {c:?}");
                // Every volume here holds a member split across volumes.
                assert_eq!(c.check, Check::StructureOk, "{v:?} store {store} volume {i}: {c:?}");
            }
        }
    }
}

#[test]
fn a_header_whose_crc_fails_is_damage_from_that_header() {
    for v in [Version::V15, Version::V20, Version::V29, Version::V50] {
        let mut a = tk::archive(5, "Notes", 3, 5000, v, opts(false, false));
        let name = find(&a, b"clip1.txt").unwrap();
        a[name + 4] ^= 0x20;
        let c = judge(&a).unwrap();
        let intact = damaged(&c);
        assert!(intact > 0 && intact <= name as u64 && name as u64 - intact < 64, "{v:?}: {c:?}, name at {name}");
    }
}

#[test]
fn a_corrupted_compressed_member_is_damage_from_its_start() {
    for v in ALL {
        let clean = tk::archive(6, "Notes", 2, 20_000, v, opts(false, false));
        let second = find(&clean, b"LIP1.TXT").or_else(|| find(&clean, b"lip1.txt")).unwrap();
        for at in [clean.len() / 4, second + 200] {
            let mut a = clean.clone();
            a[at] ^= 0x55;
            let c = judge(&a).unwrap();
            let intact = damaged(&c);
            assert!(intact <= at as u64 && intact % 512 == 0, "{v:?} flip at {at}: {c:?}");
            if at > second {
                // The first member checks out.
                assert!(intact + 512 >= (second as u64) / 512 * 512, "{v:?} flip at {at}: {c:?}");
            }
        }
    }
}

#[test]
fn a_cut_archive_is_damaged() {
    for v in ALL {
        let a = tk::archive(7, "Cut", 3, 5000, v, opts(false, false));
        let cut = a.len() * 2 / 3;
        let c = judge(&a[..cut]).unwrap();
        assert!(damaged(&c) <= cut as u64, "{v:?}: {c:?}");
    }
}

#[test]
fn rar13_ends_where_its_headers_stop() {
    let a = tk::archive(8, "OLD", 2, 3000, Version::V13, opts(false, false));
    assert_eq!(&a[..4], b"RE~^");
    // Noise after it in its last block: the walk ends at the archive's end.
    let mut more = a.clone();
    more.extend(foundling_testkit::pattern::bytes(9, 3000));
    let c = judge(&more).unwrap();
    let clear = a.len().next_multiple_of(512) - a.len() >= 32;
    assert!(clear, "the sample ends clear of a block boundary");
    assert_eq!((c.len, c.check, c.end_uncertain), (a.len() as u64, Check::Verified, false), "{c:?}");
    // Ending on a block boundary, it may go on in a piece elsewhere.
    let on_grid = (1..600)
        .map(|n| tk::archive(8, &"O".repeat(n), 1, 3000, Version::V13, opts(true, false)))
        .find(|a| a.len() % 512 == 0)
        .expect("a length on the grid");
    let c = judge(&on_grid).unwrap();
    assert_eq!((c.len, c.check), (on_grid.len() as u64, Check::Verified), "{c:?}");
    assert!(c.end_uncertain, "{c:?}");
}

#[test]
fn a_self_extractor_s_archive_is_found_after_its_program() {
    use foundling_carve::{CarveOptions, carve};
    use std::ops::ControlFlow;
    let exe = foundling_testkit::other::pe(10, 2, true);
    assert_eq!(exe.len() % 512, 0);
    for v in [Version::V13, Version::V29, Version::V50] {
        let rar = tk::archive(11, "Setup", 2, 4000, v, opts(false, false));
        let mut disk = vec![0u8; 4096];
        disk.extend(&exe);
        disk.extend(&rar);
        disk.resize(disk.len().next_multiple_of(4096) + 8192, 0);
        let src = MemSource::new(disk.clone());
        let space = SearchSpace::whole(disk.len() as u64);
        let found = carve(&src, &space, CarveOptions::default(), &mut |_| ControlFlow::Continue(()));
        let r = found.iter().find(|f| f.carved.ext == "rar").unwrap_or_else(|| panic!("{v:?}: {found:?}"));
        assert_eq!(r.offset, (4096 + exe.len()) as u64, "{v:?}");
        assert_eq!((r.carved.len, r.carved.check), (rar.len() as u64, Check::Verified), "{v:?}");
        assert!(found.iter().any(|f| f.offset == 4096), "{v:?}: the program, {found:?}");
    }
}

#[test]
fn the_decoders_stay_within_limits() {
    use foundling_carve::decomp::{self, Limits, Stop};
    let lim = Limits { max_out: 1 << 20, max_window: 1 << 20 };
    // Noise decodes to nothing whole, and never to more than asked.
    for v in [15u8, 20, 29, 50] {
        for seed in 0..20 {
            let data = foundling_testkit::pattern::bytes(seed, 300);
            let d = decomp::rar(v, &data, 5000, &lim);
            assert!(d.produced <= 5000 && (d.stop.is_some() || d.produced == 5000), "{v} {seed}: {d:?}");
            assert_eq!(decomp::rar(v, &data, 5000, &lim), d, "{v} {seed}: twice");
        }
        let d = decomp::rar(v, &[], 2 << 20, &lim);
        assert_eq!(d.stop, Some(Stop::Budget), "{v}");
    }
    // A member's packed data decodes whole, the same cut right after its
    // end, and not to more than its size.
    let text = foundling_testkit::compress::sample(6, 1600);
    for (n, v) in [(15u8, Version::V15), (20, Version::V20), (29, Version::V29), (50, Version::V50)] {
        let p = tk::packed(v, &text);
        let d = decomp::rar(n, &p, text.len() as u64, &lim);
        assert_eq!((d.stop, d.produced, d.crc32), (None, 1600, crc32fast::hash(&text)), "{n}: {d:?}");
        assert_eq!(decomp::rar(n, &p[..d.consumed as usize], 1600, &lim), d, "{n}");
        let short = decomp::rar(n, &p, 1000, &lim);
        assert!(short.produced <= 1000, "{n}: {short:?}");
    }
}
