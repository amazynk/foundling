//! Recovery from containers made by the testkit's APFS writer.

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_apfs::{ApfsContainer, ScanOptions, probe};
use foundling_block::{MemSource, SharedSource, Slice};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_testkit::apfs::{ApfsImage, BASE_TIME_NS, Compression, Layout, VolumeOptions};
use foundling_testkit::pattern::bytes as pattern;

const MB: u64 = 1 << 20;

fn open(img: &ApfsImage) -> (SharedSource, ApfsContainer) {
    let src: SharedSource = Arc::new(MemSource::new(img.bytes().to_vec()));
    let c = ApfsContainer::open(src.clone()).unwrap_or_else(|e| panic!("{e}"));
    (src, c)
}

fn scan(c: &ApfsContainer, orphan_scan: bool) -> Listing {
    c.scan(ScanOptions { orphan_scan }, &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, path: &str) -> &'a Entry {
    l.entries.iter().find(|e| l.path(e.id).join("/") == path).unwrap_or_else(|| panic!("{path} not in {:#?}", paths(l)))
}

fn paths(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{} {:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn restore(src: &SharedSource, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**src, e, &mut out).unwrap_or_else(|err| panic!("{}: {err}", e.name));
    assert!(rep.unreadable.is_empty(), "{}: {:?}", e.name, rep.unreadable);
    out
}

#[test]
fn live_tree_with_dates_fragments_and_xattrs() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Macintosh HD", VolumeOptions::default());
    let photos = img.mkdir(v, img.root(), "Photos");
    let trip = img.mkdir(v, photos, "Trip");
    let jpg = pattern(3, 50_000);
    let f = img.add_file(v, trip, "IMG_0001.JPG", &jpg, Layout::Contiguous);
    let t = BASE_TIME_NS + 86_400_000_000_000 + 250_000_000;
    img.set_times(v, f, t, t + 60_000_000_000);
    img.set_xattr(v, f, "com.apple.quarantine", b"0081;6650a1;Safari;");
    let frag = pattern(4, 70_000);
    img.add_file(v, img.root(), "notes.txt", &frag, Layout::Fragmented(4));
    img.add_file(v, img.root(), "empty", b"", Layout::Contiguous);
    img.commit();

    let p = probe(&MemSource::new(img.bytes().to_vec()), 0).unwrap();
    assert_eq!((p.block_size, p.volume_names.clone()), (4096, vec!["Macintosh HD".to_string()]));
    let (src, c) = open(&img);
    let info = c.info();
    assert_eq!(info.label.as_deref(), Some("Macintosh HD"));
    assert!(info.bitmap_readable && info.notes.is_empty(), "{info:?}");
    let l = scan(&c, true);
    let e = find(&l, "Macintosh HD/Photos/Trip/IMG_0001.JPG");
    assert_eq!((e.origin, e.size, e.recoverability), (Origin::Live, 50_000, Recoverability::Full));
    assert_eq!(restore(&src, e), jpg);
    let created = e.created.unwrap();
    assert_eq!((created.year, created.month, created.day, created.hour, created.millis), (2024, 6, 2, 12, 250));
    assert_eq!(e.modified.unwrap().minute, 1);
    let n = find(&l, "Macintosh HD/notes.txt");
    assert!(n.extents.len() >= 4, "{:?}", n.extents);
    assert_eq!(restore(&src, n), frag);
    assert_eq!(find(&l, "Macintosh HD/empty").size, 0);
    assert!(!l.entries.iter().any(|e| e.origin == Origin::Deleted), "{:#?}", paths(&l));
}

#[test]
fn deleted_files_and_folders_come_back_whole() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let keep = pattern(1, 10_000);
    img.add_file(v, img.root(), "keep.txt", &keep, Layout::Contiguous);
    let docs = img.mkdir(v, img.root(), "Documents");
    let old = img.mkdir(v, docs, "Old letters");
    let letter = pattern(2, 30_000);
    img.add_file(v, old, "letter.doc", &letter, Layout::Fragmented(3));
    let photo = pattern(5, 9_000);
    let ph = img.add_file(v, docs, "photo.jpg", &photo, Layout::Contiguous);
    let t = BASE_TIME_NS + 3_600_000_000_000;
    img.set_times(v, ph, t, t);
    img.commit();
    img.delete(v, ph);
    img.delete(v, old);
    img.commit();

    for orphan_scan in [false, true] {
        let (src, c) = open(&img);
        let l = scan(&c, orphan_scan);
        let e = find(&l, "Untitled/Documents/photo.jpg");
        assert_eq!(e.origin, Origin::Deleted);
        assert!(e.evidence.contains(&Evidence::MarkedDeleted));
        assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
        assert_eq!(restore(&src, e), photo);
        assert_eq!(e.modified.unwrap().hour, 13);
        let d = find(&l, "Untitled/Documents/Old letters");
        assert_eq!(d.origin, Origin::Deleted);
        let e = find(&l, "Untitled/Documents/Old letters/letter.doc");
        assert_eq!(restore(&src, e), letter);
        assert_eq!(find(&l, "Untitled/keep.txt").origin, Origin::Live);
        // The deleted file's blocks are free space.
        let free = c.free_byte_ranges();
        let ext = e.extents[0];
        assert!(free.iter().any(|r| r.start <= ext.offset && ext.end() <= r.end));
    }
}

#[test]
fn leftover_nodes_in_free_space_once_checkpoints_are_gone() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let data = pattern(7, 20_000);
    let f = img.add_file(v, img.root(), "report.pdf", &data, Layout::Contiguous);
    img.commit();
    img.delete(v, f);
    img.commit();
    // Ten more transactions: the checkpoint ring (8 deep) forgets the
    // tree that still had the file.
    for i in 0..10 {
        img.add_file(v, img.root(), &format!("new{i}.txt"), b"x", Layout::Contiguous);
        img.commit();
    }
    let (src, c) = open(&img);
    let quick = scan(&c, false);
    assert!(!quick.entries.iter().any(|e| e.name == "report.pdf"), "{:#?}", paths(&quick));
    let l = scan(&c, true);
    let e = find(&l, "Untitled/report.pdf");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full));
    assert_eq!(restore(&src, e), data);
}

#[test]
fn reused_blocks_lower_the_verdict() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let f = img.add_file(v, img.root(), "big.mov", &pattern(9, 200_000), Layout::Contiguous);
    img.commit();
    img.delete(v, f);
    img.commit();
    img.reuse_freed_blocks();
    img.add_file(v, img.root(), "new.mov", &pattern(10, 150_000), Layout::Contiguous);
    img.commit();
    let (_, c) = open(&img);
    let l = scan(&c, true);
    let e = l.entries.iter().find(|e| e.name == "big.mov").unwrap_or_else(|| panic!("{:#?}", paths(&l)));
    assert_eq!(e.origin, Origin::Deleted);
    assert_ne!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::ClustersInUse { .. })), "{:?}", e.evidence);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::OverlapsNewerFile { .. })), "{:?}", e.evidence);
}

#[test]
fn hard_links_sparse_files_and_clones() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions { case_insensitive: false, ..VolumeOptions::default() });
    let a = img.mkdir(v, img.root(), "a");
    let b = img.mkdir(v, img.root(), "b");
    let data = pattern(11, 12_345);
    let f = img.add_file(v, a, "linked.txt", &data, Layout::Contiguous);
    img.hard_link(v, f, b, "also.txt");
    let mut sparse = pattern(12, 5 * 4096);
    sparse[4096..3 * 4096].fill(0);
    img.add_file(v, img.root(), "disk.img", &sparse, Layout::Sparse(vec![4096..3 * 4096]));
    let orig = pattern(13, 40_000);
    let o = img.add_file(v, img.root(), "original.mov", &orig, Layout::Contiguous);
    img.clone_file(v, o, b, "copy.mov");
    img.commit();
    let (src, c) = open(&img);
    let l = scan(&c, true);
    let x = find(&l, "Untitled/a/linked.txt");
    let y = find(&l, "Untitled/b/also.txt");
    assert_eq!((restore(&src, x), restore(&src, y)), (data.clone(), data));
    let s = find(&l, "Untitled/disk.img");
    assert!(
        s.evidence.iter().any(|e| matches!(e, Evidence::SparseHole { offset: 4096, len: 8192 })),
        "{:?}",
        s.evidence
    );
    assert_eq!(restore(&src, s), sparse);
    assert_eq!(restore(&src, find(&l, "Untitled/b/copy.mov")), orig);

    // Deleting the original leaves the clone: the deleted file's blocks
    // are still its data, so it isn't counted as overwritten.
    img.delete(v, o);
    img.commit();
    let (src, c) = open(&img);
    let l = scan(&c, true);
    let d = find(&l, "Untitled/original.mov");
    assert_eq!((d.origin, d.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", d.evidence);
    assert_eq!(restore(&src, d), orig);
    assert_eq!(find(&l, "Untitled/b/copy.mov").origin, Origin::Live);
}

#[test]
fn compressed_files_decode() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let text: Vec<u8> = b"The quick brown fox jumps over the lazy dog. ".iter().copied().cycle().take(3000).collect();
    let big: Vec<u8> = (0..150_000u32).map(|i| ((i / 7) % 251) as u8 ^ (i % 3) as u8).collect();
    let cases = [
        ("zlib-inline.txt", Compression::ZlibInline, text.clone(), 3),
        ("lzvn-inline.txt", Compression::LzvnInline, text.clone(), 7),
        ("zlib-rsrc.bin", Compression::ZlibResourceFork, big.clone(), 4),
        ("lzvn-rsrc.bin", Compression::LzvnResourceFork, big.clone(), 8),
    ];
    for (name, comp, data, _) in &cases {
        img.add_file(v, img.root(), name, data, Layout::Compressed(*comp));
    }
    img.add_file(v, img.root(), "lzfse.bin", &text, Layout::Compressed(Compression::LzfseResourceFork));
    let gone = img.add_file(v, img.root(), "deleted-lzvn.bin", &big, Layout::Compressed(Compression::LzvnResourceFork));
    img.commit();
    img.delete(v, gone);
    img.commit();
    let (src, c) = open(&img);
    let l = scan(&c, true);
    for (name, _, data, t) in &cases {
        let e = find(&l, &format!("Untitled/{name}"));
        assert!(e.evidence.contains(&Evidence::Decmpfs { compression_type: *t }), "{name}: {:?}", e.evidence);
        assert_eq!(e.size, data.len() as u64);
        assert_eq!(&restore(&src, e), data, "{name}");
    }
    let e = find(&l, "Untitled/lzfse.bin");
    assert!(e.unsupported().is_some_and(|r| r.contains("LZFSE")), "{:?}", e.evidence);
    let d = find(&l, "Untitled/deleted-lzvn.bin");
    assert_eq!((d.origin, d.recoverability), (Origin::Deleted, Recoverability::Full));
    assert_eq!(restore(&src, d), big);
}

#[test]
fn resource_forks_are_listed_beside_their_file() {
    let mut img = ApfsImage::format(4 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let f = img.add_file(v, img.root(), "Icon", b"data", Layout::Contiguous);
    img.set_resource_fork(v, f, b"resource bytes");
    img.commit();
    let (src, c) = open(&img);
    let l = scan(&c, true);
    assert_eq!(restore(&src, find(&l, "Untitled/Icon (resource fork)")), b"resource bytes");
}

#[test]
fn several_volumes_and_a_locked_one() {
    let mut img = ApfsImage::format(8 * MB);
    let a = img.add_volume("Macintosh HD", VolumeOptions { role: 1, ..VolumeOptions::default() });
    let b = img.add_volume("Data", VolumeOptions { role: 64, ..VolumeOptions::default() });
    let s = img.add_volume("Secret", VolumeOptions { encrypted: true, ..VolumeOptions::default() });
    img.add_file(a, img.root(), "System file", b"sys", Layout::Contiguous);
    let f = img.add_file(b, img.root(), "Budget.xlsx", &pattern(20, 7000), Layout::Contiguous);
    img.add_file(s, img.root(), "diary.txt", b"private", Layout::Contiguous);
    img.commit();
    img.delete(b, f);
    img.commit();
    let p = probe(&MemSource::new(img.bytes().to_vec()), 0).unwrap();
    assert_eq!(p.volume_names, ["Macintosh HD", "Data", "Secret"]);
    assert!(p.notes.iter().any(|n| n.contains("\"Secret\"") && n.contains("locked")), "{:?}", p.notes);
    let (src, c) = open(&img);
    let info = c.info();
    assert_eq!(info.label.as_deref(), Some("Macintosh HD, Data, Secret"));
    assert_eq!(info.volumes.iter().map(|v| v.locked).collect::<Vec<_>>(), [false, false, true]);
    let l = scan(&c, true);
    find(&l, "Macintosh HD/System file");
    let d = find(&l, "Data/Budget.xlsx");
    assert_eq!(d.origin, Origin::Deleted);
    assert_eq!(restore(&src, d), pattern(20, 7000));
    let locked = find(&l, "Secret");
    assert!(locked.unsupported().is_some_and(|r| r.contains("FileVault")));
    assert!(!l.entries.iter().any(|e| e.name == "diary.txt"));
    // Each volume's deleted files stay in their own volume.
    assert!(!l.entries.iter().any(|e| l.path(e.id).join("/") == "Macintosh HD/Budget.xlsx"));
}

#[test]
fn damaged_newest_checkpoint_falls_back() {
    let mut img = ApfsImage::format(4 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    img.add_file(v, img.root(), "first.txt", b"one", Layout::Contiguous);
    img.commit();
    img.add_file(v, img.root(), "second.txt", b"two", Layout::Contiguous);
    img.commit();
    let newest = img.newest_checkpoint_block() as usize * 4096;
    img.poke(newest + 200, b"garbage");
    img.poke(200, b"garbage"); // and its copy in block 0
    let p = probe(&MemSource::new(img.bytes().to_vec()), 0).unwrap();
    assert!(p.notes.iter().any(|n| n.contains("older")), "{:?}", p.notes);
    let (_, c) = open(&img);
    assert_eq!(c.info().xid, img.xid() - 1);
    let l = scan(&c, true);
    find(&l, "Untitled/first.txt");
}

#[test]
fn snapshots_keep_deleted_files_and_earlier_versions() {
    let mut img = ApfsImage::format(8 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    let docs = img.mkdir(v, img.root(), "Docs");
    let draft1 = pattern(30, 9000);
    let d = img.add_file(v, docs, "draft.txt", &draft1, Layout::Contiguous);
    let gone = pattern(31, 15_000);
    let g = img.add_file(v, docs, "gone.txt", &gone, Layout::Contiguous);
    img.snapshot(v, "com.apple.TimeMachine.2024-06-01-120000.local");
    // Save a new version (a new file in its place) and delete another.
    img.delete(v, d);
    let draft2 = pattern(32, 4000);
    let d2 = img.add_file(v, docs, "draft.txt", &draft2, Layout::Contiguous);
    img.delete(v, g);
    img.commit();
    // A busy disk afterwards: freed blocks are reused, snapshot blocks aren't.
    img.reuse_freed_blocks();
    for i in 0..4 {
        img.add_file(v, img.root(), &format!("fill{i}"), &pattern(40 + i, 60_000), Layout::Contiguous);
        img.commit();
    }
    let _ = d2;
    let (src, c) = open(&img);
    assert_eq!(c.info().volumes[0].snapshots, 1);
    let l = scan(&c, false);
    // The old draft is an earlier version, not a deleted file beside the new one.
    assert_eq!(l.entries.iter().filter(|e| e.name == "draft.txt").count(), 2, "{:#?}", paths(&l));
    let e = find(&l, "Untitled/Docs/gone.txt");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert_eq!(restore(&src, e), gone);
    assert_eq!(restore(&src, find(&l, "Untitled/Docs/draft.txt")), draft2);
    let old = find(&l, "Untitled/Earlier versions/com.apple.TimeMachine.2024-06-01-120000.local/Docs/draft.txt");
    assert_eq!(restore(&src, old), draft1);
}

#[test]
fn found_inside_a_bigger_disk() {
    let mut img = ApfsImage::format(4 * MB);
    let v = img.add_volume("Stick", VolumeOptions::default());
    img.add_file(v, img.root(), "a.txt", b"hello", Layout::Contiguous);
    img.commit();
    let mut disk = vec![0u8; MB as usize];
    disk.extend_from_slice(img.bytes());
    let disk: SharedSource = Arc::new(MemSource::new(disk));
    assert!(probe(&*disk, 0).is_none());
    let p = probe(&*disk, MB).unwrap();
    assert_eq!(p.size_bytes, 4 * MB);
    let c = ApfsContainer::open(Arc::new(Slice::new(disk.clone(), MB, 4 * MB))).unwrap();
    let l = scan(&c, true);
    assert_eq!(restore(c.source(), find(&l, "Stick/a.txt")), b"hello");
}

#[test]
fn progress_can_stop_the_scan() {
    let mut img = ApfsImage::format(4 * MB);
    let v = img.add_volume("Untitled", VolumeOptions::default());
    img.add_file(v, img.root(), "a.txt", b"hello", Layout::Contiguous);
    img.commit();
    let (_, c) = open(&img);
    let mut calls = 0;
    let l = c.scan(ScanOptions::default(), &mut |_| {
        calls += 1;
        ControlFlow::Break(())
    });
    assert_eq!(calls, 1);
    assert!(l.entries.iter().any(|e| e.name == "a.txt"));
}
