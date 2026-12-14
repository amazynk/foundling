//! The HFS+ writer's images must pass the real `fsck.hfsplus`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use foundling_testkit::hfs::{Blank, Compression, FileSpec, HfsImage, Layout, fsck};

fn check(img: &HfsImage) {
    let dir = tempfile::tempdir().unwrap();
    match fsck(dir.path(), img.bytes()) {
        None => eprintln!("fsck.hfsplus not installed; skipping the check"),
        Some(Ok(())) => {}
        Some(Err(e)) => panic!("fsck.hfsplus rejected the image:\n{e}"),
    }
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

#[test]
fn blanks_are_valid() {
    for b in [Blank::Journaled, Blank::Plain, Blank::CaseSensitive] {
        check(&HfsImage::blank(b));
    }
}

#[test]
fn files_folders_and_deletes_are_valid() {
    for b in [Blank::Journaled, Blank::Plain, Blank::CaseSensitive] {
        let mut img = HfsImage::blank(b);
        img.set_clock(1_700_000_000);
        let root = img.root();
        let docs = img.mkdir(root, "Documents");
        let photos = img.mkdir(root, "Photos");
        img.add_file(docs, "Notes.txt", b"hello from a Mac", Layout::Contiguous);
        img.add_file(photos, "IMG_0001.JPG", &data(40_000, 1), Layout::Contiguous);
        img.add_file(photos, "big fragmented.mov", &data(200_000, 2), Layout::Fragmented(12));
        let gone = img.add_file(photos, "zz deleted.jpg", &data(9000, 3), Layout::Contiguous);
        let sub = img.mkdir(docs, "Old");
        img.add_file(sub, "a.txt", b"aaa", Layout::Contiguous);
        img.add_file(root, "Caf\u{65}\u{301}.txt", b"accent", Layout::Contiguous);
        img.add_file_with(root, "with rsrc", FileSpec { rsrc: Some(b"resource fork bytes"), ..FileSpec::new(b"data") });
        check(&img);
        img.delete(gone);
        img.delete(sub);
        check(&img);
    }
}

#[test]
fn many_files_split_nodes() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let d = img.mkdir(root, "Many");
    let mut ids = Vec::new();
    for i in 0..120 {
        ids.push(img.add_file(
            d,
            &format!("file number {i:03} with a longish name.txt"),
            &data(100, i as u8),
            Layout::Contiguous,
        ));
    }
    check(&img);
    for id in ids.iter().step_by(3) {
        img.delete(*id);
    }
    check(&img);
}

#[test]
fn compressed_and_hard_links_are_valid() {
    let mut img = HfsImage::blank(Blank::Journaled);
    let root = img.root();
    let text: Vec<u8> = b"compress me please ".iter().cycle().take(150_000).copied().collect();
    for (i, c) in [Compression::ZlibInline, Compression::LzvnInline].into_iter().enumerate() {
        img.add_file_with(
            root,
            &format!("small{i}"),
            FileSpec { compression: Some(c), ..FileSpec::new(&text[..2000]) },
        );
    }
    for (i, c) in [Compression::ZlibResource, Compression::LzvnResource].into_iter().enumerate() {
        img.add_file_with(root, &format!("big{i}"), FileSpec { compression: Some(c), ..FileSpec::new(&text) });
    }
    check(&img);
    let f = img.add_file(root, "shared.txt", b"one file, two names", Layout::Contiguous);
    let d = img.mkdir(root, "Elsewhere");
    let l = img.hard_link(f, d, "also shared.txt");
    check(&img);
    img.delete(l);
    check(&img);
}
