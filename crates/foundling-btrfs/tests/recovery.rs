//! Btrfs recovery against volumes written by the testkit's independent
//! Btrfs writer (`foundling_testkit::btrfs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_btrfs::{BtrfsVolume, ScanOptions};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_testkit::btrfs::{BtrfsImage, Compression, Csum, FS_TREE, FileSpec, Options, Profile, ROOT_DIR, T0};

fn open(bytes: Vec<u8>) -> BtrfsVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    BtrfsVolume::open(src).unwrap()
}

fn scan_with(v: &BtrfsVolume, orphan_scan: bool) -> Listing {
    v.scan(ScanOptions { orphan_scan }, &mut |_| ControlFlow::Continue(()))
}

fn scan(v: &BtrfsVolume) -> Listing {
    scan_with(v, true)
}

fn paths(l: &Listing) -> Vec<String> {
    l.entries
        .iter()
        .map(|e| format!("{} {:?} {} {:?}", l.path(e.id).join("/"), e.origin, e.recoverability, e.evidence))
        .collect()
}

fn find<'a>(l: &'a Listing, path: &str) -> &'a Entry {
    l.entries
        .iter()
        .filter(|e| l.path(e.id).join("/") == path)
        .max_by_key(|e| e.origin == Origin::Live)
        .unwrap_or_else(|| panic!("{path} not found in {:#?}", paths(l)))
}

fn bytes(v: &BtrfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**v.source(), e, &mut out).unwrap_or_else(|err| panic!("{}: {err}", e.name));
    assert!(rep.unreadable.is_empty(), "{}: {:?}", e.name, rep.unreadable);
    out
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

fn text(n: usize) -> Vec<u8> {
    b"Holiday notes, day one: the beach. ".iter().cycle().take(n).copied().collect()
}

#[test]
fn live_files_folders_subvolumes_and_snapshots() {
    let mut img = BtrfsImage::format(Options::default());
    let docs = img.mkdir(FS_TREE, ROOT_DIR, "Documents");
    let a = data(300_000, 1);
    img.add_file(FS_TREE, docs, "report.pdf", &a);
    img.add_file(FS_TREE, ROOT_DIR, "small.txt", b"inline, in the leaf");
    let b = data(200_000, 2);
    img.add_file_with(FS_TREE, docs, "split.mov", FileSpec { fragments: 4, ..FileSpec::new(&b) });
    let home = img.create_subvolume(FS_TREE, ROOT_DIR, "home");
    let user = img.mkdir(home, ROOT_DIR, "anna");
    img.add_file(home, user, "photo.jpg", &a[..50_000]);
    img.snapshot(home, FS_TREE, ROOT_DIR, "home-snapshot");
    img.commit();
    let v = open(img.into_bytes());
    let info = v.info();
    assert_eq!(info.label.as_deref(), Some("LINUX"));
    assert_eq!(info.subvolumes, 2);
    let l = scan(&v);
    assert_eq!(bytes(&v, find(&l, "Documents/report.pdf")), a);
    assert_eq!(bytes(&v, find(&l, "small.txt")), b"inline, in the leaf");
    let s = find(&l, "Documents/split.mov");
    assert!(s.extents.len() >= 4, "{:?}", s.extents);
    assert_eq!(bytes(&v, s), b);
    assert_eq!(bytes(&v, find(&l, "home/anna/photo.jpg")), &a[..50_000]);
    assert_eq!(bytes(&v, find(&l, "home-snapshot/anna/photo.jpg")), &a[..50_000]);
    let m = find(&l, "small.txt").modified.unwrap();
    assert_eq!((m.year, m.month, m.day), (2023, 11, 14));
    assert!(l.entries.iter().all(|e| e.origin != Origin::Deleted), "{:#?}", paths(&l));
}

#[test]
fn deleted_files_come_back_from_older_trees_with_checksums_verified() {
    for csum in [Csum::Crc32c, Csum::Xxhash64, Csum::Sha256, Csum::Blake2b] {
        let mut img = BtrfsImage::format(Options { csum, ..Options::default() });
        let photos = img.mkdir(FS_TREE, ROOT_DIR, "Photos");
        let a = data(180_000, 3);
        let ia = img.add_file(FS_TREE, photos, "Beach.jpg", &a);
        img.add_file(FS_TREE, photos, "Keep.jpg", &data(10_000, 4));
        img.commit();
        img.set_clock(T0 + 3600);
        img.delete(FS_TREE, ia);
        img.commit();
        let v = open(img.into_bytes());
        let l = scan(&v);
        let e = find(&l, "Photos/Beach.jpg");
        assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{csum:?}: {:?}", e.evidence);
        assert!(e.evidence.contains(&Evidence::StructureValid), "{csum:?}: {:?}", e.evidence);
        assert_eq!(bytes(&v, e), a, "{csum:?}");
        assert_eq!(find(&l, "Photos/Keep.jpg").origin, Origin::Live);
    }
}

#[test]
fn backup_roots_alone_bring_back_a_recent_deletion() {
    let mut img = BtrfsImage::format(Options::default());
    let a = data(40_000, 5);
    let ia = img.add_file(FS_TREE, ROOT_DIR, "draft.odt", &a);
    img.commit();
    img.delete(FS_TREE, ia);
    img.commit();
    let v = open(img.into_bytes());
    let l = scan_with(&v, false);
    let e = find(&l, "draft.odt");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert_eq!(bytes(&v, e), a);
}

#[test]
fn deleted_folder_and_old_generations_found_by_the_metadata_scan() {
    let mut img = BtrfsImage::format(Options::default());
    let trip = img.mkdir(FS_TREE, ROOT_DIR, "Trip 2023");
    let day = img.mkdir(FS_TREE, trip, "Day 1");
    let x = data(70_000, 7);
    img.add_file(FS_TREE, day, "Sunset.heic", &x);
    img.add_file(FS_TREE, ROOT_DIR, "keep.txt", b"keep");
    img.commit();
    img.delete(FS_TREE, trip);
    img.commit();
    // Many more transactions: the backup slots no longer reach back.
    for i in 0..8 {
        img.add_file(FS_TREE, ROOT_DIR, &format!("later {i}.txt"), b"later");
        img.commit();
    }
    let v = open(img.into_bytes());
    let quick = scan_with(&v, false);
    assert!(quick.entries.iter().all(|e| e.name != "Sunset.heic"), "{:#?}", paths(&quick));
    let l = scan(&v);
    assert_eq!(find(&l, "Trip 2023").origin, Origin::Deleted);
    let e = find(&l, "Trip 2023/Day 1/Sunset.heic");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert_eq!(bytes(&v, e), x);
}

#[test]
fn reused_space_is_never_called_whole() {
    let mut img = BtrfsImage::format(Options::default());
    let a = data(100_000, 9);
    let ia = img.add_file(FS_TREE, ROOT_DIR, "old.mp4", &a);
    img.commit();
    img.delete(FS_TREE, ia);
    img.commit();
    img.reuse_freed_data();
    img.add_file(FS_TREE, ROOT_DIR, "new.bin", &data(100_000, 10));
    img.commit();
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "old.mp4");
    assert_eq!(e.origin, Origin::Deleted);
    assert_ne!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::ClustersInUse { .. })), "{:?}", e.evidence);
    assert!(!e.evidence.contains(&Evidence::StructureValid));
}

#[test]
fn checksums_catch_data_overwritten_outside_the_file_system() {
    let mut img = BtrfsImage::format(Options::default());
    let a = data(64_000, 11);
    let ia = img.add_file(FS_TREE, ROOT_DIR, "notes.txt", &a);
    let ext = img.file_extents(FS_TREE, ia);
    img.commit();
    img.delete(FS_TREE, ia);
    img.commit();
    // Something wrote over the middle of the freed blocks.
    img.poke(ext[0].0 + 8192, &[0xAB; 4096]);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "notes.txt");
    assert_eq!(e.origin, Origin::Deleted);
    assert!(matches!(e.recoverability, Recoverability::Partial { .. }), "{:?} {:?}", e.recoverability, e.evidence);
}

#[test]
fn compressed_files_live_and_deleted() {
    let mut img = BtrfsImage::format(Options::default());
    let t = text(400_000);
    img.add_file_with(FS_TREE, ROOT_DIR, "zlib.txt", FileSpec { compression: Compression::Zlib, ..FileSpec::new(&t) });
    let iz = img.add_file_with(
        FS_TREE,
        ROOT_DIR,
        "zstd.txt",
        FileSpec { compression: Compression::Zstd, ..FileSpec::new(&t[..300_001]) },
    );
    img.add_file_with(
        FS_TREE,
        ROOT_DIR,
        "lzo.txt",
        FileSpec { compression: Compression::Lzo, ..FileSpec::new(&t[..9000]) },
    );
    img.add_file_with(
        FS_TREE,
        ROOT_DIR,
        "tiny.txt",
        FileSpec { compression: Compression::Zlib, inline: Some(true), ..FileSpec::new(&t[..1500]) },
    );
    img.commit();
    img.delete(FS_TREE, iz);
    img.commit();
    let v = open(img.into_bytes());
    let l = scan(&v);
    let z = find(&l, "zlib.txt");
    assert!(z.pieces().is_some());
    assert_eq!(bytes(&v, z), t);
    assert_eq!(bytes(&v, find(&l, "tiny.txt")), &t[..1500]);
    let d = find(&l, "zstd.txt");
    assert_eq!((d.origin, d.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", d.evidence);
    assert_eq!(bytes(&v, d), &t[..300_001]);
    let lzo = find(&l, "lzo.txt");
    assert!(lzo.pieces().is_some() && lzo.unsupported().is_none(), "{:?}", lzo.evidence);
    assert_eq!(bytes(&v, lzo), &t[..9000]);
}

/// A first sector of `r` incompressible bytes, then text: its LZO1X
/// segment grows with `r`.
fn lzo_head(r: usize) -> Vec<u8> {
    let mut v = foundling_testkit::pattern::bytes(77, r);
    v.extend(text(4096 - r));
    v
}

#[test]
fn lzo_files_with_matches_padding_and_deletion() {
    use foundling_testkit::compress::lzo1x;
    let mut img = BtrfsImage::format(Options::default());
    let mut files = Vec::new();
    // The first segment ends 1, 2 or 3 bytes before the sector's end (the
    // next segment length starts the next sector), or exactly 4 before.
    for gap in 1..=4usize {
        let want = 4096 - 8 - gap;
        let r = (3500..4096).find(|&r| lzo1x(&lzo_head(r)).len() == want).expect("a prefix length for the gap");
        let mut d = lzo_head(r);
        d.extend(data(3 * 4096 + 1234, gap as u8));
        d.extend(foundling_testkit::pattern::bytes(gap as u64, 5000));
        d.extend(text(20_000));
        let framed = foundling_testkit::btrfs::lzo_btrfs(&d, 4096);
        let len = |at: usize| u32::from_le_bytes(framed[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!((len(4), 8 + len(4)), (want, 4096 - gap));
        let name = format!("gap{gap}.bin");
        img.add_file_with(FS_TREE, ROOT_DIR, &name, FileSpec { compression: Compression::Lzo, ..FileSpec::new(&d) });
        files.push((name, d));
    }
    // Several 128 KiB extents, an inline file, a deleted file.
    let big: Vec<u8> = (0..60).flat_map(|i| [text(5000), data(1000, i)].concat()).collect();
    img.add_file_with(FS_TREE, ROOT_DIR, "big.txt", FileSpec { compression: Compression::Lzo, ..FileSpec::new(&big) });
    files.push(("big.txt".into(), big));
    let small = text(1800);
    img.add_file_with(
        FS_TREE,
        ROOT_DIR,
        "small.txt",
        FileSpec { compression: Compression::Lzo, inline: Some(true), ..FileSpec::new(&small) },
    );
    files.push(("small.txt".into(), small));
    let gone = [data(50_000, 9), text(50_000)].concat();
    let ig = img.add_file_with(
        FS_TREE,
        ROOT_DIR,
        "gone.txt",
        FileSpec { compression: Compression::Lzo, ..FileSpec::new(&gone) },
    );
    img.commit();
    img.delete(FS_TREE, ig);
    img.commit();
    let v = open(img.into_bytes());
    let l = scan(&v);
    for (name, d) in &files {
        let e = find(&l, name);
        assert!(e.pieces().is_some() && e.unsupported().is_none(), "{name}: {:?}", e.evidence);
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(bytes(&v, e) == *d, "{name} differs");
        // Preview: a stretch from the middle.
        let at = d.len() / 3;
        let mut buf = vec![0u8; (d.len() - at).min(3000)];
        assert!(foundling_core::read_at(&**v.source(), e, at as u64, &mut buf).is_empty(), "{name}");
        assert!(buf == d[at..at + buf.len()], "{name} preview differs");
    }
    let e = find(&l, "gone.txt");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert!(bytes(&v, e) == gone);
}

#[test]
fn damaged_lzo_extent_is_not_invented() {
    let mut img = BtrfsImage::format(Options::default());
    let d = [data(20_000, 3), text(20_000)].concat();
    let ino =
        img.add_file_with(FS_TREE, ROOT_DIR, "d.bin", FileSpec { compression: Compression::Lzo, ..FileSpec::new(&d) });
    let ext = img.file_extents(FS_TREE, ino);
    // The second segment's LZO1X data: a copy from before its start.
    let framed = foundling_testkit::btrfs::lzo_btrfs(&d, 4096);
    let first = u32::from_le_bytes(framed[4..8].try_into().unwrap()) as usize;
    let mut second = 8 + first;
    if 4096 - second % 4096 < 4 {
        second = second.next_multiple_of(4096);
    }
    img.commit();
    img.delete(FS_TREE, ino);
    img.commit();
    img.poke(ext[0].0 + second as u64 + 4, &[0x10, 1, 0xff, 0x7f]);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "d.bin");
    assert_ne!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    let mut buf = vec![0xAAu8; d.len()];
    let missing = foundling_core::read_at(&**v.source(), e, 0, &mut buf);
    // The first sector decodes; the rest of the extent is missing, not made up.
    assert_eq!(&buf[..4096], &d[..4096]);
    assert_eq!(missing, vec![4096..d.len() as u64]);
    assert!(buf[4096..].iter().all(|&b| b == 0));
}

#[test]
fn every_profile_on_one_device() {
    for (data_p, meta) in [
        (Profile::Single, Profile::Single),
        (Profile::Single, Profile::Dup),
        (Profile::Raid0, Profile::Raid1),
        (Profile::Raid1, Profile::Raid1c3),
        (Profile::Raid1c4, Profile::Raid10),
        (Profile::Raid10, Profile::Raid1c4),
    ] {
        let mut img =
            BtrfsImage::format(Options { data: data_p, metadata: meta, size: 256 << 20, ..Options::default() });
        let a = data(500_000, 12);
        let ia = img.add_file(FS_TREE, ROOT_DIR, "big.bin", &a);
        img.add_file(FS_TREE, ROOT_DIR, "live.bin", &a[..1000]);
        img.commit();
        img.delete(FS_TREE, ia);
        img.commit();
        let v = open(img.into_bytes());
        let l = scan(&v);
        assert_eq!(bytes(&v, find(&l, "live.bin")), &a[..1000], "{data_p:?}/{meta:?}");
        let e = find(&l, "big.bin");
        assert_eq!(
            (e.origin, e.recoverability),
            (Origin::Deleted, Recoverability::Full),
            "{data_p:?}/{meta:?} {:?}",
            e.evidence
        );
        assert_eq!(bytes(&v, e), a, "{data_p:?}/{meta:?}");
    }
}

#[test]
fn a_damaged_mirror_copy_is_read_from_the_other() {
    let mut img = BtrfsImage::format(Options { metadata: Profile::Dup, ..Options::default() });
    img.add_file(FS_TREE, ROOT_DIR, "safe.txt", b"two copies of every tree block");
    img.commit();
    // Wreck the first copy of every current tree block (the first copy of
    // each block comes first in the list).
    let mut ranges = img.tree_block_ranges();
    ranges.sort_unstable();
    let half = ranges.len() / 2;
    for &(off, _) in &ranges[..half] {
        img.poke(off + 200, &[0x55; 64]);
    }
    let v = open(img.into_bytes());
    let l = scan(&v);
    assert_eq!(bytes(&v, find(&l, "safe.txt")), b"two copies of every tree block");
}

#[test]
fn a_damaged_primary_superblock_falls_back_to_the_mirror() {
    let mut img = BtrfsImage::format(Options { size: 96 << 20, ..Options::default() });
    img.add_file(FS_TREE, ROOT_DIR, "still.txt", b"here");
    img.commit();
    assert!(img.superblock_offsets().contains(&(64 << 20)));
    img.poke(65536 + 0x100, &[0; 16]);
    let v = open(img.into_bytes());
    assert!(v.notes().iter().any(|n| n.contains("copy")), "{:?}", v.notes());
    assert_eq!(bytes(&v, find(&scan(&v), "still.txt")), b"here");
}

#[test]
fn files_on_other_drives_are_reported_not_guessed() {
    let mut img = BtrfsImage::format(Options { data: Profile::Raid0, num_devices: 2, ..Options::default() });
    let a = data(400_000, 13);
    img.add_file(FS_TREE, ROOT_DIR, "striped.bin", &a);
    img.commit();
    let v = open(img.into_bytes());
    assert!(v.notes().iter().any(|n| n.contains("2 drives")), "{:?}", v.notes());
    let l = scan(&v);
    let e = find(&l, "striped.bin");
    assert_ne!(e.recoverability, Recoverability::Full);
    assert!(e.evidence.contains(&Evidence::DataOutOfRange));
    let mut out = Vec::new();
    let rep = restore_to(&**v.source(), e, &mut out).unwrap();
    assert!(!rep.unreadable.is_empty());
    assert_eq!(out.len(), a.len());
}

#[test]
fn free_space_holds_deleted_data_but_not_live_data() {
    let mut img = BtrfsImage::format(Options::default());
    let a = data(60_000, 14);
    let ia = img.add_file(FS_TREE, ROOT_DIR, "gone.bin", &a);
    let live = img.add_file(FS_TREE, ROOT_DIR, "live.bin", &a);
    let gone = img.file_extents(FS_TREE, ia);
    let kept = img.file_extents(FS_TREE, live);
    img.commit();
    img.delete(FS_TREE, ia);
    img.commit();
    let v = open(img.into_bytes());
    let free = v.free_byte_ranges();
    let inside = |o: u64| free.iter().any(|r| r.contains(&o));
    assert!(inside(gone[0].0));
    assert!(!inside(kept[0].0));
    assert!(!inside(65536));
}
