//! HFS+ recovery against volumes formatted by the real `mkfs.hfsplus` and
//! written by the testkit, each checked by the real `fsck.hfsplus`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_hfs::{HeaderCopy, HfsVolume, ScanOptions};
use foundling_testkit::hfs::{Blank, Compression, FileSpec, HfsImage, Layout, fsck};

fn valid(img: &HfsImage) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(r) = fsck(dir.path(), img.bytes()) {
        r.unwrap_or_else(|e| panic!("fsck.hfsplus rejected the test image:\n{e}"));
    }
}

fn open(bytes: Vec<u8>) -> HfsVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    HfsVolume::open(src).unwrap()
}

fn scan(v: &HfsVolume) -> Listing {
    v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, path: &str) -> &'a Entry {
    l.entries
        .iter()
        .find(|e| l.path(e.id).join("/") == path)
        .unwrap_or_else(|| panic!("{path} not found in {:#?}", paths(l)))
}

fn paths(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{} {:?} {}", l.path(e.id).join("/"), e.origin, e.recoverability)).collect()
}

fn bytes(v: &HfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**v.source(), e, &mut out).unwrap_or_else(|err| panic!("{}: {err}", e.name));
    assert!(rep.unreadable.is_empty(), "{}: {:?}", e.name, rep.unreadable);
    out
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

const T0: i64 = 1_700_000_000;

#[test]
fn live_tree_names_sizes_dates_and_bytes() {
    let mut img = HfsImage::blank(Blank::Journaled);
    img.set_clock(T0);
    let root = img.root();
    let docs = img.mkdir(root, "Documents");
    let photos = img.mkdir(root, "Photos");
    let jpg = data(70_000, 1);
    let mov = data(300_000, 2);
    img.add_file(docs, "Notes.txt", b"hello from a Mac", Layout::Contiguous);
    img.add_file(photos, "IMG_0001.JPG", &jpg, Layout::Contiguous);
    img.add_file(photos, "clip.mov", &mov, Layout::Fragmented(11));
    img.add_file(root, "Cafe\u{301}.txt", b"accent", Layout::Contiguous);
    img.add_file_with(root, "Icon file", FileSpec { rsrc: Some(b"old Mac resources"), ..FileSpec::new(b"data fork") });
    valid(&img);
    let v = open(img.into_bytes());
    let info = v.info();
    assert_eq!(info.label.as_deref(), Some("Mac"));
    assert!(info.journaled && info.bitmap_readable && !info.hfsx);
    let l = scan(&v);
    let notes = find(&l, "Documents/Notes.txt");
    assert_eq!((notes.origin, notes.size), (Origin::Live, 16));
    assert_eq!(bytes(&v, notes), b"hello from a Mac");
    let m = notes.modified.unwrap();
    assert_eq!((m.year, m.month, m.day, m.hour, m.minute, m.second), (2023, 11, 14, 22, 13, 20));
    assert_eq!(bytes(&v, find(&l, "Photos/IMG_0001.JPG")), jpg);
    // Eleven pieces: three of them only in the extents overflow tree.
    let clip = find(&l, "Photos/clip.mov");
    assert!(clip.extents.len() >= 9, "{:?}", clip.extents);
    assert_eq!(bytes(&v, clip), mov);
    // Stored decomposed, shown composed.
    assert_eq!(bytes(&v, find(&l, "Caf\u{e9}.txt")), b"accent");
    assert_eq!(bytes(&v, find(&l, "Icon file")), b"data fork");
    assert_eq!(bytes(&v, find(&l, "Icon file (resource fork)")), b"old Mac resources");
    // The journal's own files aren't shown, and nothing is deleted.
    assert!(l.entries.iter().all(|e| !e.name.starts_with(".journal")), "{:#?}", paths(&l));
    assert!(l.entries.iter().all(|e| e.origin == Origin::Live), "{:#?}", paths(&l));
}

#[test]
fn deleted_files_come_back_from_the_journal() {
    let mut img = HfsImage::blank(Blank::Journaled);
    img.set_clock(T0);
    let root = img.root();
    let photos = img.mkdir(root, "Photos");
    let a = data(50_000, 3);
    let b = data(120_000, 4);
    let ia = img.add_file(photos, "Beach.jpg", &a, Layout::Contiguous);
    img.set_clock(T0 + 3600);
    let ib = img.add_file(photos, "Birthday.mov", &b, Layout::Fragmented(10));
    img.add_file(photos, "Zoo.jpg", &data(5000, 5), Layout::Contiguous);
    img.set_clock(T0 + 7200);
    img.delete(ia);
    img.delete(ib);
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "Photos/Beach.jpg");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert!(e.evidence.contains(&Evidence::MarkedDeleted));
    assert_eq!(e.modified.unwrap().year, 2023);
    assert_eq!(bytes(&v, e), a);
    // Fragmented: its extents beyond the eighth were in the extents
    // overflow tree, whose old nodes are in the journal too.
    let e = find(&l, "Photos/Birthday.mov");
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{:?}", e.evidence);
    assert_eq!(e.modified.unwrap().hour, 23);
    assert_eq!(bytes(&v, e), b);
    assert_eq!(find(&l, "Photos/Zoo.jpg").origin, Origin::Live);
}

#[test]
fn deleted_folder_with_contents() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let trip = img.mkdir(root, "Trip 2023");
    let day = img.mkdir(trip, "Day 1");
    let x = data(30_000, 7);
    img.add_file(day, "Sunset.heic", &x, Layout::Contiguous);
    img.add_file(trip, "plan.txt", b"go west", Layout::Contiguous);
    img.add_file(root, "keep.txt", b"keep", Layout::Contiguous);
    img.delete(trip);
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    assert_eq!(find(&l, "Trip 2023").origin, Origin::Deleted);
    assert_eq!(find(&l, "Trip 2023/Day 1").origin, Origin::Deleted);
    assert_eq!(bytes(&v, find(&l, "Trip 2023/Day 1/Sunset.heic")), x);
    assert_eq!(bytes(&v, find(&l, "Trip 2023/plan.txt")), b"go west");
    assert_eq!(find(&l, "keep.txt").origin, Origin::Live);
}

#[test]
fn deleted_record_in_node_slack_without_a_journal() {
    let mut img = HfsImage::blank(Blank::Plain);
    let root = img.root();
    let d = img.mkdir(root, "Album");
    // Fill a few leaf nodes, then delete a file whose record is the last
    // one in its node: nothing moves over it, so it stays whole in slack.
    let mut victim = None;
    for i in 0..60u32 {
        let name = format!("picture {i:02} from the summer holiday.jpg");
        img.add_file(d, &name, &data(2000, i as u8), Layout::Contiguous);
    }
    for i in 0..60u32 {
        let name = format!("picture {i:02} from the summer holiday.jpg");
        if img.is_last_in_node(d, &name) {
            victim = Some((i, name));
            break;
        }
    }
    let (i, name) = victim.expect("some record ends a node");
    let id = img.lookup(d, &name).unwrap();
    img.delete(id);
    valid(&img);
    let v = open(img.into_bytes());
    assert!(!v.info().journaled);
    let l = scan(&v);
    let e = find(&l, &format!("Album/{name}"));
    assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full));
    assert_eq!(bytes(&v, e), data(2000, i as u8));
}

#[test]
fn reused_blocks_are_reported() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let old = data(40_000, 11);
    let f = img.add_file(root, "old photo.jpg", &old, Layout::Contiguous);
    img.delete(f);
    // A new file lands on the freed blocks.
    img.add_file(root, "new.bin", &data(20_000, 12), Layout::Contiguous);
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let e = find(&l, "old photo.jpg");
    assert_eq!(e.origin, Origin::Deleted);
    assert!(matches!(e.recoverability, Recoverability::Partial { .. }), "{:?}", e.recoverability);
    assert!(e.evidence.iter().any(|x| matches!(x, Evidence::OverlapsNewerFile { .. })), "{:?}", e.evidence);
}

#[test]
fn compressed_files_decompress_live_and_deleted() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let text: Vec<u8> = b"compress me, a line of text that repeats. ".iter().cycle().take(200_000).copied().collect();
    let small = &text[..3000];
    let kinds = [
        ("zlib inline", Compression::ZlibInline, small),
        ("lzvn inline", Compression::LzvnInline, small),
        ("zlib rsrc", Compression::ZlibResource, &text[..]),
        ("lzvn rsrc", Compression::LzvnResource, &text[..]),
    ];
    let mut ids = Vec::new();
    for (name, c, d) in kinds {
        ids.push(img.add_file_with(root, name, FileSpec { compression: Some(c), ..FileSpec::new(d) }));
    }
    img.add_file_with(
        root,
        "lzfse",
        FileSpec { compression: Some(Compression::LzfseResource), ..FileSpec::new(small) },
    );
    let gone = img.add_file_with(
        root,
        "deleted zlib",
        FileSpec { compression: Some(Compression::ZlibInline), ..FileSpec::new(small) },
    );
    img.delete(gone);
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    for (name, c, d) in kinds {
        let e = find(&l, name);
        assert_eq!(e.size, d.len() as u64, "{name}");
        assert!(e.evidence.contains(&Evidence::Decmpfs { compression_type: c.decmpfs_type() }), "{name}");
        assert_eq!(bytes(&v, e), d, "{name}");
    }
    let e = find(&l, "lzfse");
    assert!(e.unsupported().is_some_and(|r| r.contains("LZFSE")), "{:?}", e.evidence);
    assert_eq!(e.recoverability, Recoverability::Damaged);
    assert!(restore_to(&**v.source(), e, &mut Vec::new()).is_err());
    // The deleted one: its record and its attribute both from the journal.
    let e = find(&l, "deleted zlib");
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(bytes(&v, e), small);
    // No resource-fork entries for files compressed into their resource fork.
    assert!(l.entries.iter().all(|e| !e.name.ends_with("(resource fork)")));
}

#[test]
fn hard_links_show_in_each_folder() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let d = img.mkdir(root, "Elsewhere");
    let x = data(12_000, 13);
    let f = img.add_file(root, "shared.jpg", &x, Layout::Contiguous);
    img.hard_link(f, d, "also shared.jpg");
    let e2 = img.mkdir(root, "Third");
    let l3 = img.hard_link(f, e2, "third name.jpg");
    img.delete(l3);
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let a = find(&l, "shared.jpg");
    let b = find(&l, "Elsewhere/also shared.jpg");
    assert_eq!((a.origin, b.origin), (Origin::Live, Origin::Live));
    assert_eq!(bytes(&v, a), x);
    assert_eq!(bytes(&v, b), x);
    assert_eq!(a.recoverability, Recoverability::Full);
    // The deleted third link still points at the live inode.
    let c = find(&l, "Third/third name.jpg");
    assert_eq!(c.origin, Origin::Deleted);
    assert_eq!(bytes(&v, c), x);
    assert_eq!(c.recoverability, Recoverability::Full, "{:?}", c.evidence);
    // The private folder is hidden.
    assert!(
        l.entries.iter().all(|e| !e.name.contains("Private Data") && !e.name.starts_with("iNode")),
        "{:#?}",
        paths(&l)
    );
}

#[test]
fn hfsx_case_sensitive_names() {
    let mut img = HfsImage::blank(Blank::CaseSensitive);
    let root = img.root();
    img.add_file(root, "readme", b"lower", Layout::Contiguous);
    img.add_file(root, "README", b"upper", Layout::Contiguous);
    valid(&img);
    let v = open(img.into_bytes());
    assert!(v.info().hfsx);
    let l = scan(&v);
    assert_eq!(bytes(&v, find(&l, "readme")), b"lower");
    assert_eq!(bytes(&v, find(&l, "README")), b"upper");
}

#[test]
fn damaged_main_header_uses_the_alternate() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    img.add_file(root, "safe.txt", b"still here", Layout::Contiguous);
    valid(&img);
    img.poke(1024, &[0u8; 512]);
    let v = open(img.into_bytes());
    assert_eq!(v.info().header_copy, HeaderCopy::Alternate);
    let l = scan(&v);
    assert_eq!(bytes(&v, find(&l, "safe.txt")), b"still here");
}

#[test]
fn many_files_and_node_splits() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let d = img.mkdir(root, "Many");
    let mut ids = Vec::new();
    for i in 0..150u32 {
        let name = format!("photo {i:03} with a fairly long name to fill nodes.jpg");
        ids.push((img.add_file(d, &name, &data(3000 + i as usize, i as u8), Layout::Contiguous), name, i));
    }
    for (id, _, i) in &ids {
        if i % 3 == 0 {
            img.delete(*id);
        }
    }
    valid(&img);
    let v = open(img.into_bytes());
    let l = scan(&v);
    let mut deleted = 0;
    for (_, name, i) in &ids {
        let path = format!("Many/{name}");
        match l.entries.iter().find(|e| l.path(e.id).join("/") == path) {
            Some(e) if i % 3 != 0 => {
                assert_eq!(e.origin, Origin::Live);
                assert_eq!(bytes(&v, e), data(3000 + *i as usize, *i as u8));
            }
            Some(e) => {
                deleted += 1;
                assert_eq!(e.origin, Origin::Deleted);
                if e.recoverability == Recoverability::Full {
                    assert_eq!(bytes(&v, e), data(3000 + *i as usize, *i as u8), "{name}");
                }
            }
            None => assert!(i % 3 == 0, "live {name} missing"),
        }
    }
    // The journal wraps on a 512 KiB journal, so not every deleted record
    // survives, but most do.
    assert!(deleted >= 25, "only {deleted} of 50 deleted files found");
}

#[test]
fn quick_scan_without_orphan_scan_still_reads_the_journal() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let f = img.add_file(root, "gone.txt", b"bye", Layout::Contiguous);
    img.add_file(root, "here.txt", b"hi", Layout::Contiguous);
    img.delete(f);
    let v = open(img.into_bytes());
    let l = v.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
    assert_eq!(bytes(&v, find(&l, "gone.txt")), b"bye");
}

#[test]
fn unplugged_without_ejecting_the_journal_is_replayed() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    img.add_file(root, "before.txt", b"written home", Layout::Contiguous);
    let old = img.add_file(root, "old.txt", b"deleted while unplugged", Layout::Contiguous);
    valid(&img);
    img.unplug();
    let d = img.mkdir(root, "New folder");
    let x = data(20_000, 21);
    img.add_file(d, "new photo.jpg", &x, Layout::Fragmented(9));
    img.delete(old);
    let v = open(img.unplugged_bytes());
    assert!(v.info().replayed_journal_blocks > 0);
    let l = scan(&v);
    let e = find(&l, "New folder/new photo.jpg");
    assert_eq!(e.origin, Origin::Live);
    assert_eq!(bytes(&v, e), x);
    assert_eq!(find(&l, "before.txt").origin, Origin::Live);
    let e = find(&l, "old.txt");
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(bytes(&v, e), b"deleted while unplugged");
}
