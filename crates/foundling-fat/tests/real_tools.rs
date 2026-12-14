//! Cross-checks against volumes made by the real tools: `mkfs.fat`
//! (dosfstools) formats, `mtools` copies files in and deletes them, the
//! same way a camera or a computer would. Then the reader must give back
//! the names, folders, bytes and modification dates exactly.
//!
//! Skipped when the tools aren't installed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_fat::{FatType, FatVolume, ScanOptions};
use foundling_testkit::{find_tool, pattern};

struct Tools {
    mkfs: PathBuf,
    mmd: PathBuf,
    mcopy: PathBuf,
    mdel: PathBuf,
    mdeltree: PathBuf,
}

fn tools() -> Option<Tools> {
    let t = Tools {
        mkfs: find_tool("mkfs.fat")?,
        mmd: find_tool("mmd")?,
        mcopy: find_tool("mcopy")?,
        mdel: find_tool("mdel")?,
        mdeltree: find_tool("mdeltree")?,
    };
    Some(t)
}

fn run(tool: &Path, args: &[&str]) {
    let out = Command::new(tool).args(args).env("MTOOLS_SKIP_CHECK", "1").env("TZ", "UTC").output().unwrap();
    assert!(
        out.status.success(),
        "{} {args:?} failed:\n{}{}",
        tool.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `(type, mkfs -F, image size, sectors per cluster)`.
const VARIANTS: [(FatType, &str, u64, &str); 3] = [
    (FatType::Fat12, "12", 4 << 20, "4"),
    (FatType::Fat16, "16", 16 << 20, "4"),
    (FatType::Fat32, "32", 40 << 20, "1"),
];

struct Card {
    _dir: tempfile::TempDir,
    img: PathBuf,
    src: PathBuf,
}

impl Card {
    fn new(t: &Tools, fat: &str, size: u64, spc: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("card.img");
        std::fs::write(&img, vec![0u8; size as usize]).unwrap();
        run(&t.mkfs, &["-F", fat, "-s", spc, "-n", "REALCARD", "-i", "C0FFEE01", img.to_str().unwrap()]);
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        Self { _dir: dir, img, src }
    }

    fn i(&self) -> &str {
        self.img.to_str().unwrap()
    }

    /// Copy `data` in as `path`, with its modification time set to `mtime`
    /// (UTC, which is what FAT stores here since TZ=UTC).
    fn put(&self, t: &Tools, path: &str, data: &[u8], mtime: &str) {
        let f = self.src.join("f");
        std::fs::write(&f, data).unwrap();
        let out = Command::new("touch").arg("-d").arg(mtime).arg(&f).env("TZ", "UTC").output().unwrap();
        assert!(out.status.success());
        run(&t.mcopy, &["-m", "-o", "-i", self.i(), f.to_str().unwrap(), &format!("::{path}")]);
    }

    fn open(&self) -> FatVolume {
        let src: SharedSource = Arc::new(MemSource::new(std::fs::read(&self.img).unwrap()));
        FatVolume::open(src).unwrap()
    }
}

fn scan(vol: &FatVolume) -> Listing {
    vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| {
        let all: Vec<String> = l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect();
        panic!("{name} not found in {all:#?}")
    })
}

fn restored(vol: &FatVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty());
    out
}

fn modified(e: &Entry) -> String {
    let t = e.modified.unwrap();
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
}

/// One file the test writes: `(path, data, mtime)`.
struct File {
    path: &'static str,
    data: Vec<u8>,
    mtime: &'static str,
}

fn files() -> Vec<File> {
    let f = |path, seed, len, mtime| File { path, data: pattern::bytes(seed, len), mtime };
    vec![
        f("DCIM/100CANON/IMG_0001.JPG", 1, 30_000, "2023-05-06 07:08:10"),
        f("DCIM/100CANON/IMG_0002.JPG", 2, 45_001, "2023-05-06 07:09:12"),
        f("DCIM/100CANON/Holiday photo at the beach.jpg", 3, 12_345, "2023-07-14 18:03:58"),
        f("DCIM/100CANON/notes.txt", 4, 700, "2022-01-02 03:04:06"),
        f("Trip 2024/Day one.mov", 5, 20_480, "2024-02-29 23:59:58"),
        f("Trip 2024/b.txt", 6, 3, "2024-03-01 00:00:00"),
        f("Trip 2024/Nested folder/Deep file name.bin", 7, 9_999, "2024-03-02 10:20:30"),
        f("readme.txt", 8, 5, "2021-12-31 12:00:00"),
    ]
}

fn populate(t: &Tools, card: &Card) -> Vec<File> {
    for d in ["DCIM", "DCIM/100CANON", "Trip 2024", "Trip 2024/Nested folder"] {
        run(&t.mmd, &["-i", card.i(), &format!("::{d}")]);
    }
    let files = files();
    for f in &files {
        card.put(t, f.path, &f.data, f.mtime);
    }
    files
}

#[test]
fn recovers_files_deleted_by_mtools() {
    let Some(t) = tools() else {
        eprintln!("mkfs.fat or mtools not installed; skipping");
        return;
    };
    for (ty, fat, size, spc) in VARIANTS {
        let card = Card::new(&t, fat, size, spc);
        let files = populate(&t, &card);
        for p in
            ["DCIM/100CANON/IMG_0002.JPG", "DCIM/100CANON/Holiday photo at the beach.jpg", "DCIM/100CANON/notes.txt"]
        {
            run(&t.mdel, &["-i", card.i(), &format!("::{p}")]);
        }
        run(&t.mdeltree, &["-i", card.i(), "::Trip 2024"]);

        let vol = card.open();
        let info = vol.info();
        assert_eq!(info.fat_type, ty);
        assert_eq!(info.label.as_deref(), Some("REALCARD"), "{ty}");
        assert_eq!(info.serial, Some(0xC0FF_EE01));
        let l = scan(&vol);

        // Live files are untouched.
        for (name, f) in [("IMG_0001.JPG", &files[0]), ("readme.txt", &files[7])] {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Live, "{ty} {name}");
            assert_eq!(restored(&vol, e), f.data, "{ty} {name}");
            assert_eq!(modified(e), f.mtime, "{ty} {name}");
        }

        // Deleted: (expected name, path, file). An 8.3 name with no long
        // name loses its first character.
        let expect = [
            ("_MG_0002.JPG", vec!["DCIM", "100CANON", "_MG_0002.JPG"], &files[1]),
            ("Holiday photo at the beach.jpg", vec!["DCIM", "100CANON", "Holiday photo at the beach.jpg"], &files[2]),
            ("_otes.txt", vec!["DCIM", "100CANON", "_otes.txt"], &files[3]),
            ("Day one.mov", vec!["Trip 2024", "Day one.mov"], &files[4]),
            ("_.txt", vec!["Trip 2024", "_.txt"], &files[5]),
            ("Deep file name.bin", vec!["Trip 2024", "Nested folder", "Deep file name.bin"], &files[6]),
        ];
        for (name, path, f) in expect {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Deleted, "{ty} {name}");
            assert_eq!(l.path(e.id), path, "{ty} {name}");
            assert_eq!(e.recoverability, Recoverability::Full, "{ty} {name}");
            assert!(e.evidence.contains(&Evidence::ContiguityAssumed), "{ty} {name}");
            assert_eq!(e.size, f.data.len() as u64);
            assert_eq!(restored(&vol, e), f.data, "{ty} {name}");
            assert_eq!(modified(e), f.mtime, "{ty} {name}");
            let unknown = e.evidence.iter().any(|v| matches!(v, Evidence::FirstCharacterUnknown { .. }));
            assert_eq!(unknown, name.starts_with('_'), "{ty} {name}");
        }
        assert_eq!(find(&l, "Trip 2024").origin, Origin::Deleted);
        assert_eq!(find(&l, "Nested folder").origin, Origin::Deleted);
    }
}

#[test]
fn recovers_folders_after_mkfs_quick_format() {
    let Some(t) = tools() else {
        eprintln!("mkfs.fat or mtools not installed; skipping");
        return;
    };
    for (ty, fat, size, spc) in VARIANTS {
        let card = Card::new(&t, fat, size, spc);
        let files = populate(&t, &card);
        run(&t.mdel, &["-i", card.i(), "::DCIM/100CANON/IMG_0002.JPG"]);
        // Format again over the top: a new boot sector, FATs and empty root.
        run(&t.mkfs, &["-F", fat, "-s", spc, "-n", "NEWCARD", card.i()]);

        let vol = card.open();
        assert_eq!(vol.info().label.as_deref(), Some("NEWCARD"));
        let quick = vol.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
        assert!(quick.entries.iter().all(|e| e.name != "IMG_0001.JPG"), "{ty}");

        let l = scan(&vol);
        // Entries that lived in subfolders survive; the names in the old
        // root (DCIM, Trip 2024, readme.txt) were overwritten.
        let expect = [
            ("IMG_0001.JPG", &["100CANON", "IMG_0001.JPG"][..], &files[0], false),
            ("_MG_0002.JPG", &["100CANON", "_MG_0002.JPG"][..], &files[1], true),
            ("Holiday photo at the beach.jpg", &["100CANON", "Holiday photo at the beach.jpg"][..], &files[2], false),
            ("notes.txt", &["100CANON", "notes.txt"][..], &files[3], false),
            ("Day one.mov", &["Day one.mov"][..], &files[4], false),
            ("Deep file name.bin", &["Nested folder", "Deep file name.bin"][..], &files[6], false),
        ];
        for (name, tail, f, deleted) in expect {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Orphaned, "{ty} {name}");
            let path = l.path(e.id);
            assert_eq!(path[0], "Lost folders", "{ty} {name}");
            assert!(path.ends_with(tail), "{ty} {name}: {path:?}");
            assert_eq!(e.evidence.contains(&Evidence::MarkedDeleted), deleted, "{ty} {name}");
            assert_eq!(e.recoverability, Recoverability::Full, "{ty} {name}");
            assert_eq!(restored(&vol, e), f.data, "{ty} {name}");
            assert_eq!(modified(e), f.mtime, "{ty} {name}");
        }
        assert!(l.entries.iter().all(|e| e.name != "readme.txt"), "{ty}");
    }
}

/// A plain freshly made volume: everything it lists is live, and the
/// metadata reads cleanly.
#[test]
fn reads_fresh_mkfs_volumes() {
    let Some(t) = tools() else {
        eprintln!("mkfs.fat not installed; skipping");
        return;
    };
    for (ty, fat, size, spc) in VARIANTS {
        let card = Card::new(&t, fat, size, spc);
        let vol = card.open();
        let info = vol.info();
        assert_eq!(info.fat_type, ty);
        assert!(info.fat_readable && info.unreadable_metadata_bytes == 0);
        let l = scan(&vol);
        assert!(l.entries.is_empty(), "{ty}: {:?}", l.entries);
    }
}

/// A folder filled past one cluster grows in steps, so its later clusters
/// sit after the files written in between. After `mdeltree`, every file
/// must come back in that folder with its exact name, bytes and date.
#[test]
fn rejoins_folder_that_grew_before_mdeltree() {
    let Some(t) = tools() else {
        eprintln!("mkfs.fat or mtools not installed; skipping");
        return;
    };
    for (ty, fat, size, spc) in VARIANTS {
        let card = Card::new(&t, fat, size, spc);
        run(&t.mmd, &["-i", card.i(), "::Album"]);
        let cs = 512 * spc.parse::<usize>().unwrap();
        // Three slots per file (two long-name parts and the short entry):
        // enough files for three clusters of entries.
        let n = cs / 32;
        let batch = card.src.join("batch");
        std::fs::create_dir(&batch).unwrap();
        let mut paths = Vec::new();
        let mut files = Vec::new();
        for i in 0..n {
            let name = format!("Photo number {i}.jpg");
            let data = pattern::bytes(500 + i as u64, cs * (1 + i % 3) - 7);
            let p = batch.join(&name);
            std::fs::write(&p, &data).unwrap();
            let out = Command::new("touch").arg("-d").arg("2024-08-09 10:11:12").arg(&p).env("TZ", "UTC").output();
            assert!(out.unwrap().status.success());
            paths.push(p.to_str().unwrap().to_string());
            files.push((name, data));
        }
        let mut args = vec!["-m", "-i", card.i()];
        args.extend(paths.iter().map(String::as_str));
        args.push("::Album");
        run(&t.mcopy, &args);
        run(&t.mdeltree, &["-i", card.i(), "::Album"]);

        let vol = card.open();
        let l = scan(&vol);
        for (name, data) in &files {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Deleted, "{ty} {name}");
            assert_eq!(l.path(e.id), ["Album", name.as_str()], "{ty}");
            assert_eq!(e.recoverability, Recoverability::Full, "{ty} {name}");
            assert_eq!(&restored(&vol, e), data, "{ty} {name}");
            assert_eq!(modified(e), "2024-08-09 10:11:12", "{ty} {name}");
        }
        assert!(l.entries.iter().all(|e| e.name != "Lost folders"), "{ty}");
        let album = find(&l, "Album");
        assert!(
            album.evidence.iter().any(|v| matches!(v, Evidence::FolderPartsJoined { parts } if *parts >= 1)),
            "{ty}: {:?}",
            album.evidence
        );
    }
}

/// Windows clears the high 16 bits of a deleted file's first cluster on
/// FAT32. mtools doesn't, so the delete is finished by hand here: the files
/// are put past cluster 65 535 by a real `mkfs.fat` volume and `mcopy`,
/// deleted with `mdel`, and then their high bits are zeroed as Windows would.
#[test]
fn windows_style_delete_on_a_real_fat32_volume() {
    let Some(t) = tools() else {
        eprintln!("mkfs.fat or mtools not installed; skipping");
        return;
    };
    let card = Card::new(&t, "32", 72 << 20, "1");
    run(&t.mmd, &["-i", card.i(), "::DCIM"]);
    // Older data that stays, filling the clusters below 65 536.
    card.put(&t, "DCIM/older.bin", &pattern::bytes(1, 34 << 20), "2020-01-01 00:00:00");
    let photo = foundling_testkit::samples::jpeg(2, 64, 48, None);
    let movie = foundling_testkit::samples::bmff_movie(3, b"qt  ", 20_000);
    card.put(&t, "DCIM/Beach day.jpg", &photo, "2024-05-05 05:05:04");
    card.put(&t, "DCIM/Clip of the sea.mov", &movie, "2024-05-05 05:06:06");
    run(&t.mdel, &["-i", card.i(), "::DCIM/Beach day.jpg"]);
    run(&t.mdel, &["-i", card.i(), "::DCIM/Clip of the sea.mov"]);

    let mut img = std::fs::read(&card.img).unwrap();
    for short in [b"EACHD~1JPG", b"LIPOF~1MOV"] {
        let at = (0..img.len() / 32)
            .map(|i| i * 32)
            .find(|&o| img[o] == 0xE5 && &img[o + 1..o + 11] == short)
            .unwrap_or_else(|| panic!("deleted entry {} not found", String::from_utf8_lossy(short)));
        assert_ne!(u16::from_le_bytes([img[at + 20], img[at + 21]]), 0, "the file should start past 65 535");
        img[at + 20..at + 22].fill(0);
    }
    let vol = FatVolume::open(Arc::new(MemSource::new(img))).unwrap();
    assert!(vol.info().cluster_count > 131_072);
    let l = scan(&vol);
    for (name, data, mtime) in
        [("Beach day.jpg", &photo, "2024-05-05 05:05:04"), ("Clip of the sea.mov", &movie, "2024-05-05 05:06:06")]
    {
        let e = find(&l, name);
        assert_eq!(l.path(e.id), ["DCIM", name]);
        assert!(
            e.evidence.iter().any(|v| matches!(v, Evidence::StartLocationRestored { .. })),
            "{name}: {:?}",
            e.evidence
        );
        assert_eq!(e.recoverability, Recoverability::Full, "{name}");
        assert_eq!(&restored(&vol, e), data, "{name}");
        assert_eq!(modified(e), mtime);
    }
}
