//! Images made by the real Linux ext4 driver (Linux 7.0.14, in a throwaway
//! virtual machine; see `data/make-kernel-images.sh`): files written,
//! synced, then deleted with `rm`, as on a real computer.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource};
use foundling_core::{Entry, Listing, Origin, Recoverability, restore_to};
use foundling_ext::{ExtVolume, Found, ScanOptions, ScanResult};

fn load(name: &str) -> SharedSource {
    let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_end(&mut out).unwrap();
    Arc::new(MemSource::new(out))
}

fn scan(src: &SharedSource) -> ScanResult {
    let v = ExtVolume::open(src.clone()).unwrap();
    v.scan_detailed(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

/// The test data the image script writes (`content` there).
pub fn content(seed: u64, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0u64;
    while out.len() < n {
        out.extend_from_slice(format!("{seed:03}:{i:010}\n").as_bytes());
        i += 1;
    }
    out.truncate(n);
    out
}

fn entry<'a>(l: &'a Listing, path: &str) -> &'a Entry {
    l.entries.iter().find(|e| l.path(e.id).join("/") == path).unwrap_or_else(|| panic!("{path} not listed"))
}

fn restored(src: &SharedSource, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**src, e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "{}: {rep:?}", e.name);
    out
}

fn found(r: &ScanResult, e: &Entry) -> Found {
    r.found.iter().find(|(id, _)| *id == e.id).map(|x| x.1).unwrap()
}

/// What the kernel image must give back: path, seed, size, deleted.
const EXT4_FILES: &[(&str, u64, usize, bool)] = &[
    ("Photos/2024/IMG_0001.JPG", 1, 200_000, true),
    ("Photos/2024/IMG_0002.JPG", 2, 70_000, false),
    ("Documents/report.pdf", 3, 123_457, true),
    ("notes.txt", 4, 5000, true),
    ("Trip/a.jpg", 5, 40_000, true),
    ("Trip/b.jpg", 6, 30_000, true),
    ("tiny.txt", 7, 100, true),
    ("keep.txt", 8, 9000, false),
    ("Documents/keep-link.txt", 8, 9000, false),
    ("big.bin", 9, 262_144, true),
    ("Documents/small.txt", 10, 150, true),
];

#[test]
fn kernel_ext4_deleted_files_come_back_byte_exact_with_names_and_dates() {
    let src = load("ext4-kernel.img.gz");
    let r = scan(&src);
    let l = &r.listing;
    for &(path, seed, len, deleted) in EXT4_FILES {
        let e = entry(l, path);
        assert_eq!(e.origin, if deleted { Origin::Deleted } else { Origin::Live }, "{path}");
        assert_eq!(e.recoverability, Recoverability::Full, "{path}: {:?}", e.evidence);
        assert_eq!(e.size, len as u64, "{path}");
        assert_eq!(restored(&src, e), content(seed, len), "{path}");
        let m = e.modified.unwrap();
        assert_eq!((m.year, m.month, m.day, m.hour, m.minute, m.second), (2024, 5, 6, 7, 8, 9), "{path}");
        assert!(e.created.is_some(), "{path}: crtime");
    }
    // Deleting a file empties its inode on ext4: these were placed from an
    // older copy of the inode in the journal, and their names came from
    // older copies of their folders (Linux wipes deleted entries).
    for path in ["Photos/2024/IMG_0001.JPG", "big.bin", "Trip/a.jpg", "notes.txt", "Documents/report.pdf"] {
        assert!(matches!(found(&r, entry(l, path)), Found::Journal { .. }), "{path}");
    }
    // Tiny files kept inline in the inode survive deletion as they were.
    assert_eq!(found(&r, entry(l, "tiny.txt")), Found::Inode);
    // big.bin was written into 16 KiB gaps: more extents than an inode
    // holds, so its map was in a separate extent block.
    assert!(entry(l, "big.bin").extents.len() > 4, "{:?}", entry(l, "big.bin").extents);
    assert_eq!(entry(l, "Trip").origin, Origin::Deleted);
    // The htree folder: 200 entries, every 20th deleted.
    let many: Vec<&Entry> = l.entries.iter().filter(|e| l.path(e.id).first() == Some(&"Many") && !e.is_dir()).collect();
    assert_eq!(many.len(), 200);
    assert_eq!(many.iter().filter(|e| e.origin == Origin::Deleted).count(), 10);
    assert_eq!(restored(&src, entry(l, "Many/an-entry-with-a-rather-long-name-40.txt")), b"entry 40\n");
    // A hole at the start of sparse.bin, data after it.
    let mut want = vec![0u8; 40960];
    want.extend(content(11, 33333));
    assert_eq!(restored(&src, entry(l, "sparse.bin")), want);
    // Symlinks are links, not files.
    assert!(!l.entries.iter().any(|e| e.name == "link-to-keep"));
    assert!(!l.entries.iter().any(|e| e.name.starts_with("File (inode")), "every deleted file kept its name");
}

#[test]
fn kernel_ext4_reused_space_is_reported() {
    // The volume was filled with 16 KiB files and every other one deleted;
    // the files written afterwards went into their space. Those deleted
    // files must say so, and the ones left alone must come back whole.
    let src = load("ext4-kernel.img.gz");
    let r = scan(&src);
    let l = &r.listing;
    let fill: Vec<&Entry> =
        l.entries.iter().filter(|e| l.path(e.id).first() == Some(&"fill") && e.origin == Origin::Deleted).collect();
    assert!(fill.len() > 100, "{}", fill.len());
    let reused = fill.iter().filter(|e| e.recoverability != Recoverability::Full).count();
    assert!(reused > 0 && reused < fill.len(), "{reused} of {}", fill.len());
    for e in fill.iter().filter(|e| e.recoverability == Recoverability::Full) {
        assert_eq!(restored(&src, e), content(100, 16384), "{}", e.name);
    }
}

#[test]
fn kernel_ext3_deleted_files_come_back_from_the_journal() {
    let src = load("ext3-kernel.img.gz");
    let v = ExtVolume::open(src.clone()).unwrap();
    assert_eq!(v.info().kind, foundling_ext::ExtKind::Ext3);
    let r = scan(&src);
    let l = &r.listing;
    for (path, seed, len) in [("Music/song.mp3", 12, 20_000usize), ("old.doc", 13, 48_000)] {
        let e = entry(l, path);
        assert_eq!(e.origin, Origin::Deleted);
        assert_eq!(e.recoverability, Recoverability::Full, "{path}: {:?}", e.evidence);
        assert!(matches!(found(&r, e), Found::Journal { .. }));
        // Both need an indirect block (1 KiB blocks), which the kernel
        // zeroed too: its older copy came from the journal as well.
        assert_eq!(restored(&src, e), content(seed, len), "{path}");
        let m = e.modified.unwrap();
        assert_eq!((m.year, m.month, m.day, m.hour, m.minute, m.second), (2023, 1, 2, 3, 4, 5));
    }
}

/// With the journal gone, a large file's extent block is still in free
/// space, and its checksum says whose it is.
#[test]
fn kernel_ext4_extent_block_found_in_free_space_without_the_journal() {
    let src = load("ext4-kernel.img.gz");
    let bs = ExtVolume::open(src.clone()).unwrap().info().block_size;
    let mut img = vec![0u8; src.len() as usize];
    src.read_at(0, &mut img).unwrap();
    let (start, len) = journal_extent(&img, bs);
    img[start as usize..(start + len) as usize].fill(0);
    let src: SharedSource = Arc::new(MemSource::new(img));
    let r = scan(&src);
    let l = &r.listing;
    let big: Vec<&Entry> =
        r.found.iter().filter(|(_, f)| *f == Found::ExtentBlocks).filter_map(|(id, _)| l.get(*id)).collect();
    // The three deleted files fragmented enough to need an extent block:
    // IMG_0001.JPG, report.pdf and big.bin. Their names were only in the
    // journal, so they're nameless now, and their sizes are whole blocks.
    let mut seeds: Vec<u64> = big
        .iter()
        .map(|e| {
            let data = restored(&src, e);
            let (seed, len) = [(1u64, 200_000usize), (3, 123_457), (9, 262_144)]
                .into_iter()
                .find(|&(seed, len)| data.len() >= len && data[..len] == content(seed, len)[..])
                .unwrap_or_else(|| panic!("{} matches no deleted file", e.name));
            assert_eq!(data.len() as u64, (len as u64).div_ceil(4096) * 4096);
            assert_eq!(e.origin, Origin::Deleted);
            seed
        })
        .collect();
    seeds.sort_unstable();
    assert_eq!(seeds, [1, 3, 9]);
}

/// Byte range of the journal (inode 8's first extent) in a 4 KiB-block,
/// single-group ext4 image.
fn journal_extent(img: &[u8], bs: u64) -> (u64, u64) {
    let le32 = |o: usize| u64::from(u32::from_le_bytes(img[o..o + 4].try_into().unwrap()));
    let le16 = |o: usize| u64::from(u16::from_le_bytes(img[o..o + 2].try_into().unwrap()));
    assert_eq!(bs, 4096);
    let isz = le16(1024 + 0x58);
    let itable = le32(bs as usize + 8) * bs;
    let ext = (itable + 7 * isz) as usize + 0x28 + 12;
    let start = (le32(ext + 8) | le16(ext + 6) << 32) * bs;
    (start, le16(ext + 4) * bs)
}

// Found by fuzzing (docs/fuzzing.md): a volume cut short (a truncated
// image) listed free blocks past the end of its source, which carving
// then searched.
#[test]
fn free_space_stays_inside_a_truncated_source() {
    let full = load("ext3-kernel.img.gz");
    let mut bytes = vec![0u8; full.len() as usize];
    full.read_at(0, &mut bytes).unwrap();
    for len in [bytes.len() / 2, bytes.len() / 2 + 1000, bytes.len() - 1] {
        let src: SharedSource = Arc::new(MemSource::new(bytes[..len].to_vec()));
        let Ok(v) = ExtVolume::open(src) else { continue };
        let free = v.free_byte_ranges();
        assert!(!free.is_empty());
        assert!(free.iter().all(|r| r.start < r.end && r.end <= len as u64), "{len}: {free:?}");
    }
}
