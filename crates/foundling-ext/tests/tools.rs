//! Volumes made and changed by the real e2fsprogs (`mke2fs`, `debugfs -w`),
//! checked by `e2fsck -fn`. Skipped when e2fsprogs isn't installed.
//!
//! See `foundling_testkit::ext` for what `delete_like_linux` emulates.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foundling_block::{FileSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_ext::{ExtKind, ExtVolume, Found, SbCopy, ScanOptions, ScanResult};
use foundling_testkit::ext::{ExtImage, tools};
use foundling_testkit::pattern;

/// 2024-05-06 07:08:09 UTC, as debugfs takes it.
const MTIME: &str = "20240506070809";

fn have_tools() -> bool {
    if tools().is_none() {
        eprintln!("e2fsprogs (mke2fs, debugfs, e2fsck) not installed; skipping");
        return false;
    }
    true
}

struct Case {
    dir: tempfile::TempDir,
    img: ExtImage,
}

impl Drop for Case {
    /// FOUNDLING_EXT_KEEP=<folder> keeps each test's image there, for debugging.
    fn drop(&mut self) {
        if let Some(dir) = std::env::var_os("FOUNDLING_EXT_KEEP") {
            let name = std::thread::current().name().unwrap_or("image").replace("::", "-");
            let _ = std::fs::copy(&self.img.path, Path::new(&dir).join(format!("{name}.img")));
        }
    }
}

impl Case {
    fn new(kind: &str, size_kib: u64, args: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let img = ExtImage::format(&dir.path().join("vol.img"), kind, size_kib, args);
        Self { dir, img }
    }

    fn host(&self, seed: u64, len: usize) -> PathBuf {
        let p = self.dir.path().join(format!("src-{seed}-{len}"));
        std::fs::write(&p, pattern::bytes(seed, len)).unwrap();
        p
    }

    fn put(&self, dest: &str, seed: u64, len: usize) {
        self.img.write(&self.host(seed, len), dest, MTIME);
    }

    /// A file written earlier than the others. Its change time too: debugfs
    /// stamps it with the current second, which the files written next can
    /// share, and then which one is newer would be a toss-up.
    fn put_old(&self, dest: &str, seed: u64, len: usize) {
        const OLD: &str = "20230101000000";
        self.img.write(&self.host(seed, len), dest, OLD);
        self.img.debugfs(&[format!("sif {dest} ctime {OLD}")]);
    }

    fn scratch(&self) -> &Path {
        self.dir.path()
    }

    fn assert_clean(&self) {
        let (ok, report) = self.img.fsck();
        assert!(ok, "e2fsck -fn:\n{report}");
    }

    fn source(&self) -> SharedSource {
        Arc::new(FileSource::open(&self.img.path).unwrap())
    }
}

fn scan(src: &SharedSource, orphan_scan: bool) -> ScanResult {
    let r = ExtVolume::open(src.clone())
        .unwrap()
        .scan_detailed(ScanOptions { orphan_scan }, &mut |_| ControlFlow::Continue(()));
    // FOUNDLING_EXT_DUMP=1 prints what was found, for debugging.
    if std::env::var_os("FOUNDLING_EXT_DUMP").is_some() {
        for (id, f) in &r.found {
            let e = &r.listing.entries[id.0 as usize];
            eprintln!("{:<50} {:?} {} {:?} {f:?}", r.listing.path(*id).join("/"), e.origin, e.size, e.recoverability);
        }
    }
    r
}

fn entry<'a>(l: &'a Listing, path: &str) -> &'a Entry {
    l.entries.iter().find(|e| l.path(e.id).join("/") == path).unwrap_or_else(|| {
        let all: Vec<String> = l.entries.iter().map(|e| l.path(e.id).join("/")).collect();
        panic!("{path} not listed; have {all:#?}")
    })
}

fn found(r: &ScanResult, e: &Entry) -> Found {
    r.found.iter().find(|(id, _)| *id == e.id).map(|x| x.1).unwrap()
}

fn restored(src: &SharedSource, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**src, e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "{}: {rep:?}", e.name);
    out
}

/// A deleted file, back byte for byte with its folder and date.
fn assert_back(src: &SharedSource, l: &Listing, path: &str, seed: u64, len: usize) {
    let e = entry(l, path);
    assert_eq!(e.origin, Origin::Deleted, "{path}");
    assert_eq!(e.recoverability, Recoverability::Full, "{path}: {:?}", e.evidence);
    assert_eq!(e.size, len as u64, "{path}");
    assert!(restored(src, e) == pattern::bytes(seed, len), "{path}: contents differ");
    let m = e.modified.unwrap();
    assert_eq!((m.year, m.month, m.day, m.hour, m.minute, m.second), (2024, 5, 6, 7, 8, 9), "{path}");
}

#[test]
fn ext2_deleted_files_keep_their_block_pointers() {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext2", 8192, &["-b", "1024"]);
    c.img.mkdir("Photos");
    c.put("/Photos/IMG_0001.JPG", 1, 300_000); // double-indirect at 1 KiB blocks
    c.put("/Photos/IMG_0002.JPG", 2, 5_000);
    c.put("/notes.txt", 3, 777);
    c.img.delete_keep_map("/Photos/IMG_0001.JPG");
    c.img.delete_keep_map("/notes.txt");
    c.assert_clean();
    let src = c.source();
    assert_eq!(ExtVolume::open(src.clone()).unwrap().info().kind, ExtKind::Ext2);
    let r = scan(&src, true);
    assert_back(&src, &r.listing, "Photos/IMG_0001.JPG", 1, 300_000);
    assert_back(&src, &r.listing, "notes.txt", 3, 777);
    assert_eq!(found(&r, entry(&r.listing, "notes.txt")), Found::Inode);
    assert_eq!(entry(&r.listing, "Photos/IMG_0002.JPG").origin, Origin::Live);
}

#[test]
fn ext3_deleted_file_found_through_the_journal() {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext3", 16384, &["-b", "1024"]);
    c.img.mkdir("Music");
    c.put("/Music/song.mp3", 4, 150_000);
    c.put("/keep.txt", 5, 100);
    c.img.delete_like_linux("/Music/song.mp3", c.scratch());
    c.assert_clean();
    let src = c.source();
    let r = scan(&src, true);
    assert_back(&src, &r.listing, "Music/song.mp3", 4, 150_000);
    assert!(matches!(found(&r, entry(&r.listing, "Music/song.mp3")), Found::Journal { .. }));
}

#[test]
fn ext4_deleted_files_found_through_the_journal_including_a_fragmented_one() {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext4", 32768, &["-b", "4096"]);
    c.img.mkdir("Documents");
    // Fill, then free every other file, so the big one lands in the gaps.
    for i in 0..24 {
        c.put_old(&format!("/fill{i}"), 100 + i, 8192);
    }
    for i in (0..24).step_by(2) {
        c.img.delete_keep_map(&format!("/fill{i}"));
    }
    c.put("/Documents/big.mov", 6, 600_000);
    c.put("/Documents/letter.odt", 7, 12_345);
    let big_blocks = c.img.blocks_of("/Documents/big.mov");
    c.img.delete_all_like_linux(&["/Documents/big.mov", "/Documents/letter.odt"], c.scratch());
    c.assert_clean();
    let src = c.source();
    let r = scan(&src, true);
    let l = &r.listing;
    assert_back(&src, l, "Documents/big.mov", 6, 600_000);
    assert_back(&src, l, "Documents/letter.odt", 7, 12_345);
    let big = entry(l, "Documents/big.mov");
    assert!(matches!(found(&r, big), Found::Journal { .. }));
    // Really fragmented: more pieces than an inode holds itself.
    assert!(big.extents.len() > 4, "{} blocks in {:?}", big_blocks.len(), big.extents);
}

#[test]
fn ext4_name_without_data_is_listed_with_the_reason() {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext4", 8192, &["-b", "1024", "-O", "^has_journal"]);
    c.put("/gone.jpg", 8, 30_000);
    c.put("/stays.txt", 9, 10);
    // No journal to remember it: the name stays in the folder, the map is gone.
    c.img.delete_like_linux("/gone.jpg", c.scratch());
    c.assert_clean();
    let src = c.source();
    let r = scan(&src, true);
    let e = entry(&r.listing, "gone.jpg");
    assert_eq!(e.recoverability, Recoverability::NameOnly);
    assert_eq!(found(&r, e), Found::NameOnly);
    assert_eq!(e.unsupported(), Some("name found, but where its data was is gone"));
    assert!(e.modified.is_some(), "the freed inode still has its dates");
}

#[test]
fn ext4_inline_data_and_htree_folder() {
    // mke2fs picks the folder-name hash seed at random, so where each name
    // lands in the index differs from run to run.
    inline_data_and_htree_folder(None);
}

/// With these hash seeds, a deleted file's name sorts first in its leaf
/// block, so deleting it clears its inode number instead of merging it into
/// the entry before (there is none). The name must still be tied to its
/// freed inode: 0050's sits between 0049's and 0051's, 0000's between the
/// folder's own and 0001's.
#[test]
fn ext4_htree_deleted_entry_that_led_its_block() {
    inline_data_and_htree_folder(Some(("3327ce54-ba89-4e0f-a821-ddb488a1c1a2", 50)));
    inline_data_and_htree_folder(Some(("86aa458d-27fb-4091-bc30-a05352398a3c", 0)));
}

/// `pinned`: the folder-name hash seed, and which deleted file it puts
/// first in a block.
fn inline_data_and_htree_folder(pinned: Option<(&str, u32)>) {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext4", 16384, &["-b", "4096", "-O", "inline_data", "-I", "256"]);
    if let Some((seed, _)) = pinned {
        c.img.set_hash_seed(seed);
    }
    c.img.mkdir("Many");
    let mut reqs = vec!["cd /Many".to_string()];
    let src_file = c.host(10, 40);
    for i in 0..300 {
        reqs.push(format!("write {} file-with-a-long-name-number-{i:04}.txt", src_file.display()));
    }
    c.img.debugfs(&reqs);
    c.img.index_folders();
    c.put("/tiny.txt", 11, 50); // inline in i_block
    c.put("/small.txt", 12, 150); // inline, continued in system.data
    c.img.delete_keep_map("/tiny.txt");
    c.img.delete_keep_map("/small.txt");
    for i in (0..300).step_by(50) {
        c.img.delete_keep_map(&format!("/Many/file-with-a-long-name-number-{i:04}.txt"));
    }
    assert!(c.img.debugfs(&["htree /Many".into()]).contains("Root node dump"), "Many should be indexed");
    if let Some((_, first)) = pinned {
        // The case the seed is for: a deleted name at the start of a block,
        // which debugfs lists in the chain with inode 0 (not as a gap find).
        let listed = c.img.debugfs(&["ls -l -d /Many".into()]);
        let name = format!("file-with-a-long-name-number-{first:04}.txt");
        assert!(
            listed.lines().any(|l| l.trim_start().starts_with("0 ") && l.ends_with(&name)),
            "{name} should lead its block with its inode cleared:\n{listed}"
        );
    }
    c.assert_clean();
    let src = c.source();
    let r = scan(&src, true);
    let l = &r.listing;
    assert_back(&src, l, "tiny.txt", 11, 50);
    assert_back(&src, l, "small.txt", 12, 150);
    let many: Vec<&Entry> = l.entries.iter().filter(|e| l.path(e.id).first() == Some(&"Many") && !e.is_dir()).collect();
    assert_eq!(many.len(), 300);
    let deleted: Vec<&&Entry> = many.iter().filter(|e| e.origin == Origin::Deleted).collect();
    let mut names: Vec<&str> = deleted.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    let want: Vec<String> = (0..300).step_by(50).map(|i| format!("file-with-a-long-name-number-{i:04}.txt")).collect();
    assert_eq!(names, want);
    for e in &deleted {
        assert_eq!(restored(&src, e), pattern::bytes(10, 40));
    }
    // The name whose link was cleared is tied to its file by position, and
    // says so; names read with their inode numbers don't.
    if let Some((_, first)) = pinned {
        let led = format!("file-with-a-long-name-number-{first:04}.txt");
        for e in &deleted {
            let guessed = e.evidence.contains(&Evidence::NameMatchedByPosition);
            assert_eq!(guessed, e.name == led, "{}: {:?}", e.name, e.evidence);
        }
    }
}

#[test]
fn damaged_primary_superblock_falls_back_to_a_backup() {
    if !have_tools() {
        return;
    }
    for (bs, size) in [("1024", 16384u64), ("4096", 200_000)] {
        let c = Case::new("ext4", size, &["-b", bs]);
        c.put("/photo.jpg", 13, 20_000);
        c.img.delete_like_linux("/photo.jpg", c.scratch());
        let mut data = std::fs::read(&c.img.path).unwrap();
        data[1024..2048].fill(0xAA);
        std::fs::write(&c.img.path, &data).unwrap();
        let src = c.source();
        let v = ExtVolume::open(src.clone()).unwrap();
        assert!(matches!(v.info().sb_copy, SbCopy::Backup { group: 1 }), "{bs}: {:?}", v.info().sb_copy);
        let probe = foundling_ext::probe(&*src, 0).unwrap();
        assert!(probe.groups_ok);
        let r = scan(&src, true);
        assert_back(&src, &r.listing, "photo.jpg", 13, 20_000);
    }
}

#[test]
fn quick_reformat_leaves_deeper_files_findable() {
    if !have_tools() {
        return;
    }
    let c = Case::new("ext4", 32768, &["-b", "4096"]);
    // A new file system rewrites the first inode-table block (inodes 1-16):
    // files that lived there are gone. A used drive's files mostly aren't.
    for i in 0..8 {
        c.put(&format!("/old{i}.txt"), 200 + i, 100);
    }
    c.img.mkdir("Holiday");
    c.img.mkdir("Holiday/Beach");
    c.put("/Holiday/Beach/IMG_1.JPG", 14, 90_000);
    c.put("/Holiday/IMG_2.JPG", 15, 45_000);
    c.put("/top.txt", 16, 3000);
    // Format again over it, the same size, without erasing.
    let again = ExtImage::format(&c.img.path, "ext4", 32768, &["-b", "4096"]);
    let (ok, report) = again.fsck();
    assert!(ok, "{report}");
    let src = c.source();
    let r = scan(&src, true);
    let l = &r.listing;
    // The new root overwrote the old one, so the top-level names are gone,
    // but everything in folders survives with its name, under Lost folders.
    for (name, seed, len) in [("IMG_1.JPG", 14, 90_000usize), ("IMG_2.JPG", 15, 45_000)] {
        let e = l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found"));
        assert_eq!(e.origin, Origin::Orphaned, "{name}");
        assert_eq!(l.path(e.id)[0], "Lost folders");
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(restored(&src, e) == pattern::bytes(seed, len), "{name}");
    }
    let beach = l.entries.iter().find(|e| e.name == "IMG_1.JPG").unwrap();
    assert_eq!(l.get(beach.parent.unwrap()).unwrap().name, "Beach");
    // Without the orphan scan, only the new, empty file system is seen.
    let quick = scan(&src, false);
    assert!(!quick.listing.entries.iter().any(|e| e.name == "IMG_1.JPG"));
}
