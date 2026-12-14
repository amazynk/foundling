//! XFS recovery against version 4 and version 5 volumes written by the
//! testkit's independent XFS writer (`foundling_testkit::xfs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_testkit::xfs::{Layout, Options, RtOptions, T0, XfsImage};
use foundling_xfs::{NAME_ONLY_REASON, Realtime, ScanOptions, XfsVolume};

fn open(bytes: Vec<u8>) -> XfsVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    XfsVolume::open(src).unwrap()
}

fn scan(v: &XfsVolume) -> Listing {
    v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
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
        .find(|e| l.path(e.id).join("/") == path)
        .unwrap_or_else(|| panic!("{path} not found in {:#?}", paths(l)))
}

fn bytes(v: &XfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**v.source(), e, &mut out).unwrap_or_else(|err| panic!("{}: {err}", e.name));
    assert!(rep.unreadable.is_empty(), "{}: {:?}", e.name, rep.unreadable);
    out
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

/// Enough names that `dir` is a block folder, not a short-form one
/// (whose removed names are overwritten as the rest move down).
fn fill(img: &mut XfsImage, dir: u64) {
    for i in 0..40 {
        img.add_file(dir, &format!("other {i:02}.txt"), b"x", Layout::Contiguous);
    }
}

fn both() -> [Options; 2] {
    [Options::v5(), Options::v4()]
}

#[test]
fn live_files_in_every_fork_and_folder_format() {
    for (k, opts) in both().into_iter().chain([Options { block_size: 1024, ..Options::v5() }]).enumerate() {
        let mut img = XfsImage::format(opts.clone());
        img.set_clock(T0);
        let root = img.root();
        let docs = img.mkdir(root, "Documents");
        let a = data(300_000, 1);
        img.add_file(docs, "report.pdf", &a, Layout::Contiguous);
        let b = data(200_000, 2);
        img.add_file(docs, "pieces.mov", &b, Layout::Fragmented(5));
        let c = data(400_000, 3);
        img.add_file(root, "many pieces.bin", &c, Layout::Fragmented(40));
        // Folders in short form, block form, and (many names) leaf/node form.
        let small = img.mkdir(root, "small");
        img.add_file(small, "one.txt", b"one", Layout::Contiguous);
        let big = img.mkdir(root, "big");
        let n = if opts.block_size == 1024 { 250 } else { 120 };
        for i in 0..n {
            img.add_file(big, &format!("file number {i:04}.txt"), format!("{i}").as_bytes(), Layout::Contiguous);
        }
        let v = open(img.into_bytes());
        assert_eq!(v.info().label.as_deref(), Some("DATA"), "{k}");
        let l = scan(&v);
        assert_eq!(bytes(&v, find(&l, "Documents/report.pdf")), a, "{k}");
        assert_eq!(bytes(&v, find(&l, "Documents/pieces.mov")), b, "{k}");
        assert_eq!(bytes(&v, find(&l, "many pieces.bin")), c, "{k}");
        assert_eq!(bytes(&v, find(&l, "small/one.txt")), b"one", "{k}");
        for i in [0, n / 2, n - 1] {
            assert_eq!(bytes(&v, find(&l, &format!("big/file number {i:04}.txt"))), format!("{i}").as_bytes(), "{k}");
        }
        let m = find(&l, "small/one.txt").modified.unwrap();
        assert_eq!((m.year, m.month, m.day), (2023, 11, 14), "{k}");
        assert!(l.entries.iter().all(|e| e.origin == Origin::Live), "{k}: {:#?}", paths(&l));
    }
}

#[test]
fn deleted_names_from_block_and_shortform_folders() {
    for opts in both() {
        let v5 = opts.version == foundling_testkit::xfs::Version::V5;
        let mut img = XfsImage::format(opts);
        img.set_clock(T0);
        let root = img.root();
        let photos = img.mkdir(root, "Photos");
        let mut ids = Vec::new();
        for i in 0..30 {
            ids.push(img.add_file(photos, &format!("IMG_{i:04}.JPG"), &data(20_000, i as u8), Layout::Contiguous));
        }
        let small = img.mkdir(root, "small");
        img.add_file(small, "a.txt", b"a", Layout::Contiguous);
        let gone_sf = img.add_file(small, "gone.txt", &data(5000, 99), Layout::Contiguous);
        img.set_clock(T0 + 3600);
        img.delete(ids[7]);
        img.delete(ids[8]);
        img.delete(gone_sf);
        let v = open(img.into_bytes());
        let l = scan(&v);
        for name in ["Photos/IMG_0007.JPG", "Photos/IMG_0008.JPG", "small/gone.txt"] {
            let e = find(&l, name);
            assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::NameOnly), "{name}");
            assert_eq!(e.unsupported(), Some(NAME_ONLY_REASON), "{name}");
            assert!(e.evidence.contains(&Evidence::MarkedDeleted));
            if v5 {
                assert!(e.evidence.contains(&Evidence::MetadataChecksumValid), "{name}: {:?}", e.evidence);
            }
            // Name, size and date survive for the content search.
            assert!(e.size > 0 && e.modified.unwrap().year == 2023, "{name}");
            assert!(!e.evidence.contains(&Evidence::NameMatchedByPosition));
        }
        assert_eq!(find(&l, "Photos/IMG_0007.JPG").size, 20_000);
        assert_eq!(find(&l, "Photos/IMG_0009.JPG").origin, Origin::Live);
        assert_eq!(find(&l, "small/a.txt").origin, Origin::Live);
    }
}

#[test]
fn freed_inodes_that_kept_their_extents_come_back_whole() {
    for opts in both() {
        let mut img = XfsImage::format(opts);
        let root = img.root();
        let d = img.mkdir(root, "Work");
        fill(&mut img, d);
        let a = data(150_000, 5);
        let b = data(90_000, 6);
        let ia = img.add_file(d, "plan.odt", &a, Layout::Fragmented(3));
        let ib = img.add_file(d, "lost and found.bin", &b, Layout::Contiguous);
        img.add_file(d, "keep.txt", b"keep", Layout::Contiguous);
        img.delete_keeping_extents(ia);
        img.delete_keeping_extents(ib);
        // In a short-form folder the names are gone, but the inodes still
        // say where the data is: listed as files without a folder.
        let sf = img.mkdir(root, "short");
        let c = data(30_000, 13);
        let ic = img.add_file(sf, "first.txt", &c, Layout::Contiguous);
        img.add_file(sf, "second.txt", b"2", Layout::Contiguous);
        img.delete_keeping_extents(ic);
        let v = open(img.into_bytes());
        let l = scan(&v);
        let orphan = find(&l, &format!("Lost folders/Files without a folder/File (inode {ic})"));
        assert_eq!(orphan.origin, Origin::Orphaned);
        assert_eq!(bytes(&v, orphan), c);
        let e = find(&l, "Work/plan.odt");
        assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
        assert!(e.evidence.contains(&Evidence::ChainFollowed));
        assert_eq!(bytes(&v, e), a);
        assert_eq!(bytes(&v, find(&l, "Work/lost and found.bin")), b);
    }
}

#[test]
fn reused_blocks_are_never_called_whole() {
    let mut img = XfsImage::format(Options::v5());
    let root = img.root();
    fill(&mut img, root);
    // The new file takes the lowest free inode (the spacer's) and the
    // spacer's blocks, then runs on into the old file's.
    let spacer = img.add_file(root, "s", b"spacer", Layout::Contiguous);
    let a = data(100_000, 7);
    let ia = img.add_file(root, "old.mp4", &a, Layout::Contiguous);
    img.delete(spacer);
    img.delete_keeping_extents(ia);
    img.reuse_freed();
    img.add_file(root, "new.bin", &data(100_000, 8), Layout::Contiguous);
    let v = open(img.into_bytes());
    let l = scan(&v);
    // The new name may have taken the old one's place in the folder block.
    let e = l
        .entries
        .iter()
        .find(|e| e.name == "old.mp4" || e.name == format!("File (inode {ia})"))
        .unwrap_or_else(|| panic!("{:#?}", paths(&l)));
    assert!(matches!(e.origin, Origin::Deleted | Origin::Orphaned));
    assert_ne!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::ClustersInUse { .. })), "{:?}", e.evidence);
}

#[test]
fn deleted_folder_keeps_its_name() {
    let mut img = XfsImage::format(Options::v5());
    let root = img.root();
    fill(&mut img, root);
    let trip = img.mkdir(root, "Trip 2023");
    img.add_file(trip, "Sunset.heic", &data(30_000, 9), Layout::Contiguous);
    img.add_file(root, "keep.txt", b"keep", Layout::Contiguous);
    img.delete(trip);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let t = find(&l, "Trip 2023");
    assert!(t.is_dir() && t.origin == Origin::Deleted, "{:#?}", paths(&l));
    assert_eq!(find(&l, "keep.txt").origin, Origin::Live);
}

#[test]
fn damaged_inode_crc_is_reported() {
    let mut img = XfsImage::format(Options::v5());
    let root = img.root();
    let a = data(40_000, 10);
    let ia = img.add_file(root, "doc.pdf", &a, Layout::Contiguous);
    img.delete_keeping_extents(ia);
    let at = img.inode_offset(ia);
    // A byte of the inode's unused tail changes: its CRC no longer matches.
    img.poke(at + 500, &[0x42]);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "doc.pdf");
    assert!(e.evidence.contains(&Evidence::MetadataChecksumInvalid), "{:?}", e.evidence);
    assert_ne!(e.recoverability, Recoverability::Full);
}

#[test]
fn free_space_holds_deleted_data_but_not_live_data() {
    let mut img = XfsImage::format(Options::v5());
    let root = img.root();
    let ia = img.add_file(root, "gone.bin", &data(50_000, 11), Layout::Contiguous);
    let il = img.add_file(root, "live.bin", &data(50_000, 12), Layout::Contiguous);
    let gone = img.file_blocks(ia);
    let live = img.file_blocks(il);
    img.delete(ia);
    let v = open(img.into_bytes());
    let free = v.free_byte_ranges();
    let inside = |o: u64| free.iter().any(|r| r.contains(&o));
    assert!(inside(gone[0].0));
    assert!(!inside(live[0].0));
    assert!(!inside(0));
}

// ------------------------------------------------------------ realtime groups

fn open_rt(data: Vec<u8>, rt: Vec<u8>) -> XfsVolume {
    let d: SharedSource = Arc::new(MemSource::new(data));
    let r: SharedSource = Arc::new(MemSource::new(rt));
    XfsVolume::open_with_rt(d, r).unwrap()
}

fn rt_base(v: &XfsVolume) -> u64 {
    match v.realtime() {
        Realtime::Here { offset, .. } => offset,
        other => panic!("no realtime device: {other:?}"),
    }
}

/// A volume with realtime groups: files on the data device and on the
/// realtime device, some in many pieces, one across a group's end.
fn rt_sample(opts: Options) -> (XfsImage, Vec<(u64, String, Vec<u8>)>) {
    let mut img = XfsImage::format(opts);
    img.set_clock(T0);
    let root = img.root();
    let videos = img.mkdir(root, "Videos");
    fill(&mut img, videos);
    let mut files = Vec::new();
    for (k, (name, n, layout)) in [
        ("clip.mov", 300_000, Layout::Contiguous),
        ("pieces.mov", 200_000, Layout::Fragmented(6)),
        // More pieces than fit in the inode: a B+tree data fork.
        ("many.mov", 400_000, Layout::Fragmented(40)),
        // Past the first group into the next.
        ("long.mov", 1_500_000, Layout::Contiguous),
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = data(n, 40 + k as u8);
        let ino = img.add_rt_file(videos, name, &bytes, layout);
        files.push((ino, format!("Videos/{name}"), bytes));
    }
    img.add_file(root, "notes.txt", b"on the data device", Layout::Contiguous);
    (img, files)
}

#[test]
fn realtime_files_are_read_from_the_realtime_device() {
    // Groups of 2^n blocks, and of 300 blocks (3-block extents) where
    // segmented numbers and device blocks differ.
    let odd = Options {
        rt: Some(RtOptions { blocks: 3000, extsize: 3, rg_extents: 100 }),
        block_size: 1024,
        ..Options::v5()
    };
    for (k, opts) in [Options::v5_rt(), odd].into_iter().enumerate() {
        let (img, files) = rt_sample(opts);
        let (d, r) = img.into_devices();
        let v = open_rt(d, r);
        assert!(matches!(v.realtime(), Realtime::Here { .. }), "{k}: {:?}", v.realtime());
        let l = scan(&v);
        for (_, path, want) in &files {
            let e = find(&l, path);
            assert_eq!(
                (e.origin, e.recoverability),
                (Origin::Live, Recoverability::Full),
                "{k} {path}: {:?}",
                e.evidence
            );
            assert!(!e.evidence.contains(&Evidence::DataOutOfRange), "{k} {path}");
            assert_eq!(&bytes(&v, e), want, "{k} {path}");
        }
        assert_eq!(bytes(&v, find(&l, "notes.txt")), b"on the data device");
        // The metadata directory isn't listed.
        assert!(!l.entries.iter().any(|e| e.name.contains("bitmap") || e.name == "rtgroups"), "{k}");
    }
}

#[test]
fn realtime_files_without_their_device_are_unreadable_not_zeros() {
    let (img, files) = rt_sample(Options::v5_rt());
    let (d, _) = img.into_devices();
    let v = open(d);
    let Realtime::Unreadable { reason } = v.realtime() else { panic!("{:?}", v.realtime()) };
    let l = scan(&v);
    for (_, path, want) in &files {
        let e = find(&l, path);
        assert_eq!(e.size, want.len() as u64, "{path}");
        assert_eq!(e.unsupported(), Some(reason), "{path}");
        assert!(e.extents.is_empty(), "{path}");
        assert_ne!(e.recoverability, Recoverability::Full, "{path}");
        let mut out = Vec::new();
        assert!(restore_to(&**v.source(), e, &mut out).is_err(), "{path}");
        assert!(out.is_empty(), "{path}");
    }
    assert_eq!(bytes(&v, find(&l, "notes.txt")), b"on the data device");
}

#[test]
fn deleted_realtime_files() {
    let (mut img, files) = rt_sample(Options::v5_rt());
    img.set_clock(T0 + 60);
    let (gone, kept) = (&files[0], &files[1]);
    img.delete(gone.0);
    img.delete_keeping_extents(kept.0);
    let (d, r) = img.into_devices();
    let v = open_rt(d, r);
    let l = scan(&v);
    // Extent list emptied: name, size and dates, for the content search.
    let e = find(&l, &gone.1);
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::NameOnly));
    assert_eq!(e.unsupported(), Some(NAME_ONLY_REASON));
    assert_eq!(e.size, gone.2.len() as u64);
    // Extent records left: followed, and the bitmap says they're free.
    let e = find(&l, &kept.1);
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert!(e.evidence.contains(&Evidence::ChainFollowed));
    assert_eq!(bytes(&v, e), kept.2);
    for (_, path, want) in &files[2..] {
        assert_eq!(&bytes(&v, find(&l, path)), want, "{path}");
    }
}

#[test]
fn reused_realtime_extents_are_never_called_whole() {
    let mut img = XfsImage::format(Options::v5_rt());
    let root = img.root();
    fill(&mut img, root);
    // The new file takes the spacer's inode and name slot, and the old
    // file's extents.
    let spacer = img.add_file(root, "s", b"spacer", Layout::Contiguous);
    let a = data(100_000, 7);
    let ia = img.add_rt_file(root, "old.mov", &a, Layout::Contiguous);
    img.delete(spacer);
    img.delete_keeping_extents(ia);
    img.reuse_freed();
    img.add_rt_file(root, "new.mov", &data(60_000, 8), Layout::Contiguous);
    let (d, r) = img.into_devices();
    let v = open_rt(d, r);
    let l = scan(&v);
    let e = l
        .entries
        .iter()
        .find(|e| e.name == "old.mov" || e.name == format!("File (inode {ia})"))
        .unwrap_or_else(|| panic!("{:#?}", paths(&l)));
    assert_ne!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::ClustersInUse { .. })), "{:?}", e.evidence);
}

#[test]
fn realtime_free_space_holds_deleted_data_but_not_live_data() {
    let mut img = XfsImage::format(Options::v5_rt());
    let root = img.root();
    let ia = img.add_rt_file(root, "gone.mov", &data(50_000, 11), Layout::Contiguous);
    let il = img.add_rt_file(root, "live.mov", &data(50_000, 12), Layout::Contiguous);
    let gone = img.file_blocks(ia);
    let live = img.file_blocks(il);
    img.delete(ia);
    let (d, r) = img.into_devices();
    let v = open_rt(d, r);
    let base = rt_base(&v);
    let free = v.free_byte_ranges();
    let inside = |o: u64| free.iter().any(|r| r.contains(&o));
    assert!(inside(base + gone[0].0));
    assert!(!inside(base + live[0].0));
    // The realtime superblock isn't free space.
    assert!(!inside(base));
    let len = v.source().len();
    assert!(free.iter().all(|r| r.start < r.end && r.end <= len));
}

#[test]
fn unreadable_bitmap_leaves_deleted_realtime_files_unsure() {
    let mut img = XfsImage::format(Options::v5_rt());
    let root = img.root();
    let a = data(40_000, 3);
    let ia = img.add_rt_file(root, "a.mov", &a, Layout::Contiguous);
    img.delete_keeping_extents(ia);
    let bm = img.rt_bitmap_offsets(0)[0];
    img.poke(bm + 100, &[0x55]);
    let (d, r) = img.into_devices();
    let v = open_rt(d, r);
    let l = scan(&v);
    let e = find(&l, "a.mov");
    // Readable, but whether the blocks were reused can't be told.
    assert_eq!(e.recoverability, Recoverability::Damaged, "{:?}", e.evidence);
    assert_eq!(bytes(&v, e), a);
}

#[test]
fn odd_group_size_needs_the_bitmap() {
    // 300-block groups: without group 0's bitmap a zoned device (whose
    // mapping differs) can't be ruled out.
    let opts = Options {
        rt: Some(RtOptions { blocks: 3000, extsize: 3, rg_extents: 100 }),
        block_size: 1024,
        ..Options::v5()
    };
    let (mut img, files) = rt_sample(opts);
    let bm = img.rt_bitmap_offsets(0)[0];
    img.poke(bm, b"XXXX");
    let (d, r) = img.into_devices();
    let v = open_rt(d, r);
    assert!(matches!(v.realtime(), Realtime::Unreadable { .. }), "{:?}", v.realtime());
    let l = scan(&v);
    let e = find(&l, &files[0].1);
    assert!(e.unsupported().is_some() && e.extents.is_empty());
}
