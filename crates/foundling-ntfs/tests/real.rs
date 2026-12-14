//! The reader against volumes made and changed by the real NTFS tools:
//! `mkntfs` formats, `ntfs-3g` (FUSE, no root needed) creates and deletes,
//! and `ntfscat` / `ntfsundelete` give independent answers to compare with.
//!
//! Each test is skipped, with a message, when the tools or `/dev/fuse` are
//! missing or the mount fails. Unix only: it mounts with FUSE.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use foundling_block::{FileSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_ntfs::{BootCopy, MftSource, NtfsVolume, ScanOptions, ScanResult};
use foundling_testkit::{find_tool, pattern};

const MB: u64 = 1 << 20;

struct Real {
    _dir: tempfile::TempDir,
    img: PathBuf,
    mnt: PathBuf,
}

/// A mounted volume; unmounting waits for `ntfs-3g` to finish writing.
struct Mount {
    child: Child,
    mnt: PathBuf,
}

impl Drop for Mount {
    fn drop(&mut self) {
        for _ in 0..50 {
            let ok = Command::new("fusermount").arg("-u").arg(&self.mnt).stderr(Stdio::null()).status();
            if ok.is_ok_and(|s| s.success()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.wait();
    }
}

impl Mount {
    fn path(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel)
    }

    fn write(&self, rel: &str, data: &[u8]) {
        std::fs::write(self.path(rel), data).unwrap();
    }
}

fn mkntfs(img: &Path, label: &str) -> bool {
    let Some(tool) = find_tool("mkntfs") else { return false };
    let out = Command::new(tool).args(["-F", "-Q", "-s", "512", "-c", "4096", "-L", label]).arg(img).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    true
}

impl Real {
    fn new(size: u64) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("real.img");
        let f = std::fs::File::create(&img).unwrap();
        f.set_len(size).unwrap();
        if !mkntfs(&img, "REAL") {
            eprintln!("mkntfs not installed; skipping");
            return None;
        }
        let mnt = dir.path().join("mnt");
        std::fs::create_dir(&mnt).unwrap();
        Some(Self { _dir: dir, img, mnt })
    }

    fn mount(&self) -> Option<Mount> {
        let tool = find_tool("ntfs-3g")?;
        if !Path::new("/dev/fuse").exists() || find_tool("fusermount").is_none() {
            eprintln!("FUSE unavailable; skipping");
            return None;
        }
        let parent_dev = std::fs::metadata(self.mnt.parent()?).ok()?.dev();
        let mut child = Command::new(tool)
            .args(["-o", "no_detach"])
            .arg(&self.img)
            .arg(&self.mnt)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if std::fs::metadata(&self.mnt).is_ok_and(|m| m.dev() != parent_dev) {
                return Some(Mount { child, mnt: self.mnt.clone() });
            }
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("ntfs-3g mount failed; skipping");
        None
    }

    fn open(&self) -> NtfsVolume {
        let src: SharedSource = Arc::new(FileSource::open(&self.img).unwrap());
        NtfsVolume::open(src).expect("volume should open")
    }

    /// `ntfscat` of a live file, as an independent reading.
    fn ntfscat(&self, path: &str) -> Option<Vec<u8>> {
        let out = Command::new(find_tool("ntfscat")?).arg(&self.img).arg(path).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    /// `ntfsundelete` of a deleted record, as an independent reading.
    fn ntfsundelete(&self, record: u64) -> Option<Vec<u8>> {
        let tool = find_tool("ntfsundelete")?;
        let out_dir = self._dir.path().join(format!("undel{record}"));
        std::fs::create_dir_all(&out_dir).ok()?;
        let st = Command::new(tool)
            .args(["-u", "-f", "-i", &record.to_string(), "-o", "out", "-d"])
            .arg(&out_dir)
            .arg(&self.img)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !st.success() {
            return None;
        }
        std::fs::read(out_dir.join("out")).ok()
    }
}

fn scan(vol: &NtfsVolume) -> ScanResult {
    vol.scan_detailed(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn names(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn find<'a>(l: &'a Listing, path: &[&str]) -> &'a Entry {
    l.entries.iter().find(|e| l.path(e.id) == path).unwrap_or_else(|| panic!("{path:?} not found in {:#?}", names(l)))
}

fn find_named<'a>(l: &'a Listing, name: &str) -> Vec<&'a Entry> {
    l.entries.iter().filter(|e| e.name == name).collect()
}

fn restored(vol: &NtfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "unexpected unreadable ranges: {:?}", rep.unreadable);
    out
}

fn record_number(vol: &NtfsVolume, e: &Entry) -> u64 {
    let b = vol.boot();
    (e.record_offset.unwrap() - b.mft_lcn * b.cluster_size()) / u64::from(b.record_size)
}

/// Every path under `dir`, relative to it.
fn walk(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        if e.file_type().unwrap().is_dir() {
            walk(&e.path(), &rel, out);
        }
        out.insert(rel);
    }
}

#[test]
fn real_volume_live_deleted_fragmented_resident() {
    let Some(real) = Real::new(24 * MB) else { return };
    let photo = pattern::fake_jpeg(1, 50_000);
    let small = b"a small file kept inside its MFT record".to_vec();
    let gone = pattern::fake_jpeg(2, 120_000);
    let gone_small = pattern::bytes(3, 300);
    let inner = [pattern::fake_jpeg(4, 30_000), pattern::fake_jpeg(5, 9_000)];
    let mut frag_a = Vec::new();
    let mut frag_b = Vec::new();
    let mut live_paths = BTreeSet::new();
    {
        let Some(m) = real.mount() else { return };
        std::fs::create_dir(m.path("Photos")).unwrap();
        m.write("Photos/beach.jpg", &photo);
        m.write("small.txt", &small);
        m.write("gone.jpg", &gone);
        m.write("gone small.txt", &gone_small);
        std::fs::create_dir_all(m.path("Trip/Day 1")).unwrap();
        m.write("Trip/Day 1/a.jpg", &inner[0]);
        m.write("Trip/b.jpg", &inner[1]);
        // Interleaved appends fragment both files.
        {
            use std::io::Write;
            let mut a = std::fs::File::create(m.path("frag-a.bin")).unwrap();
            let mut b = std::fs::File::create(m.path("frag-b.bin")).unwrap();
            for i in 0..40u64 {
                let ca = pattern::bytes(100 + i, 4096);
                let cb = pattern::bytes(200 + i, 4096);
                a.write_all(&ca).unwrap();
                a.sync_all().unwrap();
                b.write_all(&cb).unwrap();
                b.sync_all().unwrap();
                frag_a.extend(ca);
                frag_b.extend(cb);
            }
        }
    }
    {
        // Close FUSE's outstanding writes before unlinking the test files.
        let Some(m) = real.mount() else { return };
        std::fs::remove_file(m.path("gone.jpg")).unwrap();
        std::fs::remove_file(m.path("gone small.txt")).unwrap();
        std::fs::remove_file(m.path("frag-b.bin")).unwrap();
        std::fs::remove_dir_all(m.path("Trip")).unwrap();
        walk(&m.mnt, "", &mut live_paths);
    }

    let vol = real.open();
    let info = vol.info();
    assert_eq!(info.label.as_deref(), Some("REAL"));
    assert_eq!((info.cluster_size, info.record_size, info.version), (4096, 1024, Some((3, 1))));
    assert!(info.bitmap_readable);
    assert_eq!(info.mft_source, MftSource::Mft);
    assert_eq!(info.boot_copy, BootCopy::Main);

    let res = scan(&vol);
    let l = &res.listing;

    // The live tree matches what the mounted filesystem showed.
    let ours: BTreeSet<String> =
        l.entries.iter().filter(|e| e.origin == Origin::Live).map(|e| l.path(e.id).join("/")).collect();
    assert_eq!(ours, live_paths);

    let e = find(l, &["Photos", "beach.jpg"]);
    assert_eq!(restored(&vol, e), photo);
    assert_eq!(real.ntfscat("Photos/beach.jpg").as_deref(), Some(&photo[..]));
    let e = find(l, &["small.txt"]);
    assert!(e.extents.iter().all(|x| x.len < 1024), "resident data lives in the record");
    assert_eq!(restored(&vol, e), small);
    assert_eq!(restored(&vol, find(l, &["frag-a.bin"])), frag_a);
    assert!(find(l, &["frag-a.bin"]).extents.len() > 10, "should really be fragmented");

    // Deleted files, each checked against ntfsundelete as well.
    for (path, data) in
        [(&["gone.jpg"][..], &gone), (&["gone small.txt"][..], &gone_small), (&["frag-b.bin"][..], &frag_b)]
    {
        let e = find(l, path);
        assert_eq!(e.origin, Origin::Deleted, "{path:?}");
        assert_eq!(e.recoverability, Recoverability::Full, "{path:?}: {:?}", e.evidence);
        assert!(e.evidence.contains(&Evidence::MarkedDeleted));
        assert!(e.evidence.contains(&Evidence::MetadataChecksumValid));
        assert_eq!(&restored(&vol, e), data, "{path:?}");
        // ntfsundelete pads its output to whole clusters.
        if let Some(theirs) = real.ntfsundelete(record_number(&vol, e)) {
            assert!(
                theirs.len() >= data.len() && theirs[..data.len()] == data[..],
                "ntfsundelete disagrees about {path:?}"
            );
        }
    }

    // A deleted folder tree keeps its shape.
    let a = find(l, &["Trip", "Day 1", "a.jpg"]);
    assert_eq!(a.origin, Origin::Deleted);
    assert_eq!(find(l, &["Trip"]).origin, Origin::Deleted);
    assert_eq!(restored(&vol, a), inner[0]);
    assert_eq!(restored(&vol, find(l, &["Trip", "b.jpg"])), inner[1]);

    // The filesystem's own files aren't listed, and nothing is lost.
    assert!(l.entries.iter().all(|e| !e.name.starts_with('$')), "{:#?}", names(l));
    assert!(l.entries.iter().all(|e| e.name != "Lost folders"), "{:#?}", names(l));
    assert!(res.limitations.is_empty());
}

#[test]
fn real_volume_reused_parent_record_goes_to_lost_folders() {
    let Some(real) = Real::new(16 * MB) else { return };
    let data = pattern::fake_jpeg(10, 20_000);
    {
        let Some(m) = real.mount() else { return };
        std::fs::create_dir(m.path("Old folder")).unwrap();
        m.write("Old folder/keep.jpg", &data);
    }
    {
        // Deleted in a fresh mount: a file the kernel still has open would
        // only be renamed to `.fuse_hidden…`, and the folder not be empty.
        let Some(m) = real.mount() else { return };
        std::fs::remove_dir_all(m.path("Old folder")).unwrap();
    }
    {
        // ntfs-3g hands out the lowest free record, so the new folder takes
        // over the old folder's record (with the next sequence number).
        let Some(m) = real.mount() else { return };
        std::fs::create_dir(m.path("New folder")).unwrap();
    }
    let vol = real.open();
    let l = scan(&vol).listing;
    let hits = find_named(&l, "keep.jpg");
    assert_eq!(hits.len(), 1);
    let e = hits[0];
    let path = l.path(e.id);
    assert_eq!(path[0], "Lost folders", "{path:?}");
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(restored(&vol, e), data);
    assert!(find_named(&l, "Old folder").is_empty(), "the old folder's record was reused");
    assert_eq!(find(&l, &["New folder"]).origin, Origin::Live);
}

#[test]
fn real_volume_compressed_sparse_and_attribute_list() {
    let Some(real) = Real::new(16 * MB) else { return };
    let many = pattern::bytes(20, 100_000);
    let many_deleted = pattern::bytes(21, 70_000);
    let have_setfattr = find_tool("setfattr").is_some();
    {
        let Some(m) = real.mount() else { return };
        // Sparse: a hole, then data.
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::File::create(m.path("sparse.bin")).unwrap();
            f.write_all(&[7u8; 4096]).unwrap();
            f.seek(SeekFrom::Start(200_000)).unwrap();
            f.write_all(&[9u8; 5000]).unwrap();
        }
        // Many named streams (xattrs) push the data into extension records.
        for (name, data) in [("many.bin", &many), ("many-deleted.bin", &many_deleted)] {
            m.write(name, data);
            if have_setfattr {
                for i in 0..40 {
                    let st = Command::new("setfattr")
                        .args(["-n", &format!("user.s{i}"), "-v", &"x".repeat(300)])
                        .arg(m.path(name))
                        .status()
                        .unwrap();
                    assert!(st.success());
                }
            }
        }
        if have_setfattr {
            std::fs::create_dir(m.path("packed")).unwrap();
            let st = Command::new("setfattr")
                .args(["-n", "system.ntfs_attrib_be", "-v", "0x00000800"])
                .arg(m.path("packed"))
                .status()
                .unwrap();
            assert!(st.success());
            m.write("packed/notes.txt", "hello world ".repeat(5000).as_bytes());
        }
    }
    {
        // A fresh mount prevents FUSE from renaming an open file to
        // .fuse_hidden* instead of deleting its original directory entry.
        let Some(m) = real.mount() else { return };
        std::fs::remove_file(m.path("many-deleted.bin")).unwrap();
    }
    let vol = real.open();
    let res = scan(&vol);
    let l = &res.listing;
    let limitation = |e: &Entry| res.limitations.iter().find(|(id, _)| *id == e.id).map(|(_, x)| *x);

    let sparse = find(l, &["sparse.bin"]);
    assert_eq!(sparse.size, 205_000);
    assert_eq!(limitation(sparse), None);
    assert!(
        sparse.evidence.iter().any(|e| matches!(e, Evidence::SparseHole { offset: 4096, .. })),
        "{:?}",
        sparse.evidence
    );
    assert_eq!(sparse.recoverability, Recoverability::Full);
    // The hole comes back as zeros, and the data after it is in place.
    let mut expect = vec![0u8; 205_000];
    expect[..4096].fill(7);
    expect[200_000..].fill(9);
    assert_eq!(restored(&vol, sparse), expect);

    assert_eq!(restored(&vol, find(l, &["many.bin"])), many);
    // With xattrs, ntfs-3g moves the $FILE_NAME into an extension record,
    // and on delete it strips that attribute: the name is truly gone (Windows
    // doesn't do this). The data is still found, under a placeholder name.
    let del = if have_setfattr {
        let e = l
            .entries
            .iter()
            .find(|e| {
                l.path(e.id).starts_with(&["Lost folders", "Files with no name"]) && e.size == many_deleted.len() as u64
            })
            .unwrap_or_else(|| panic!("nameless deleted file missing: {:#?}", names(l)));
        assert!(e.name.starts_with("Record "));
        e
    } else {
        // Without the extra streams the name fits in the base record.
        find(l, &["many-deleted.bin"])
    };
    assert_eq!(del.origin, Origin::Deleted);
    assert_eq!(del.recoverability, Recoverability::Full, "{:?}", del.evidence);
    assert_eq!(restored(&vol, del), many_deleted);

    if have_setfattr {
        let c = find(l, &["packed", "notes.txt"]);
        assert_eq!(limitation(c), None);
        assert_eq!(c.compression_unit(), Some(65_536));
        assert_eq!(c.size, 60_000);
        assert_eq!(restored(&vol, c), "hello world ".repeat(5000).as_bytes());
    }
}

/// Mark a folder compressed, as Explorer's "Compress contents to save disk
/// space" does: files created in it are compressed by ntfs-3g.
fn compress_folder(dir: &Path) -> bool {
    if find_tool("setfattr").is_none() {
        eprintln!("setfattr not installed; skipping");
        return false;
    }
    let st = Command::new("setfattr").args(["-n", "system.ntfs_attrib_be", "-v", "0x00000800"]).arg(dir).status();
    assert!(st.unwrap().success());
    true
}

#[test]
fn real_volume_compressed_files_live_and_deleted_come_back_byte_for_byte() {
    let Some(real) = Real::new(32 * MB) else { return };
    let text = "Minutes of the allotment society, page after page. ".repeat(6000).into_bytes();
    let noise = pattern::bytes(70, 150_000);
    let photo = pattern::fake_jpeg(71, 210_000);
    let mut mixed = text[..65_536].to_vec();
    mixed.extend(vec![0u8; 65_536]);
    mixed.extend(pattern::bytes(72, 65_536 + 3000));
    mixed.extend(&text[..20_000]);
    let zeros = vec![0u8; 200_000];
    let small = b"a small note".to_vec();
    let live: Vec<(&str, Vec<u8>)> = vec![
        ("Packed/minutes.txt", text.clone()),
        ("Packed/noise.bin", noise.clone()),
        ("Packed/photo.jpg", photo.clone()),
        ("Packed/mixed.bin", mixed.clone()),
        ("Packed/zeros.bin", zeros),
        ("Packed/small.txt", small),
    ];
    let deleted: Vec<(&str, Vec<u8>)> = vec![
        ("Packed/minutes old.txt", text[1000..].to_vec()),
        ("Packed/noise old.bin", pattern::bytes(73, 99_999)),
        ("Packed/photo old.jpg", pattern::fake_jpeg(74, 140_000)),
        ("Packed/mixed old.bin", mixed[5..].to_vec()),
    ];
    let mut frag = (Vec::new(), Vec::new());
    {
        let Some(m) = real.mount() else { return };
        std::fs::create_dir(m.path("Packed")).unwrap();
        if !compress_folder(&m.path("Packed")) {
            return;
        }
        for (path, data) in live.iter().chain(&deleted) {
            m.write(path, data);
        }
        // Interleaved appends, a unit at a time, fragment two compressed
        // files: one is kept, one deleted.
        {
            use std::io::Write;
            let mut a = std::fs::File::create(m.path("Packed/frag-a.log")).unwrap();
            let mut b = std::fs::File::create(m.path("Packed/frag-b.log")).unwrap();
            for i in 0..6u64 {
                let ca = if i % 2 == 0 { text[..65_536].to_vec() } else { pattern::bytes(80 + i, 65_536) };
                let cb = if i % 2 == 1 { text[100..65_636].to_vec() } else { pattern::bytes(90 + i, 65_536) };
                a.write_all(&ca).unwrap();
                a.sync_all().unwrap();
                b.write_all(&cb).unwrap();
                b.sync_all().unwrap();
                frag.0.extend(ca);
                frag.1.extend(cb);
            }
        }
    }
    {
        // Deleted afterwards, in a fresh mount: a file the kernel still has
        // open would only be renamed to `.fuse_hidden…` until it's closed.
        let Some(m) = real.mount() else { return };
        for (path, _) in &deleted {
            std::fs::remove_file(m.path(path)).unwrap();
        }
        std::fs::remove_file(m.path("Packed/frag-b.log")).unwrap();
    }

    let vol = real.open();
    let res = scan(&vol);
    let l = &res.listing;
    assert!(res.limitations.is_empty(), "{:?}", res.limitations);
    let mut saw_compressed_unit = false;
    let check = |path: &str, data: &[u8], origin: Origin| {
        let parts: Vec<&str> = path.split('/').collect();
        let e = find(l, &parts);
        assert_eq!(e.origin, origin, "{path}");
        assert_eq!(e.recoverability, Recoverability::Full, "{path}: {:?}", e.evidence);
        assert!(e.unsupported().is_none(), "{path}");
        let got = restored(&vol, e);
        assert!(got == data, "{path} didn't come back byte for byte ({} vs {} bytes)", got.len(), data.len());
        e.compression_unit().is_some() && e.evidence.iter().any(|x| matches!(x, Evidence::SparseHole { .. }))
    };
    for (path, data) in &live {
        saw_compressed_unit |= check(path, data, Origin::Live);
        // ntfs-3g's own reading agrees.
        if let Some(theirs) = real.ntfscat(path) {
            assert!(theirs == *data, "ntfscat disagrees about {path}");
        }
    }
    for (path, data) in &deleted {
        saw_compressed_unit |= check(path, data, Origin::Deleted);
    }
    check("Packed/frag-a.log", &frag.0, Origin::Live);
    check("Packed/frag-b.log", &frag.1, Origin::Deleted);
    assert!(saw_compressed_unit, "some units should really be compressed");
    let e = find(l, &["Packed", "minutes.txt"]);
    assert_eq!(e.compression_unit(), Some(65_536));
    assert!(e.extents.iter().map(|x| x.len).sum::<u64>() < text.len() as u64 / 4, "{:?}", e.extents);
    assert!(find(l, &["Packed", "frag-a.log"]).extents.len() > 1, "should really be fragmented");
}

#[test]
fn real_quick_format_leaves_old_records_in_free_space() {
    let Some(real) = Real::new(16 * MB) else { return };
    let photos: Vec<Vec<u8>> = (0..4).map(|i| pattern::fake_jpeg(30 + i, 20_000 + i as usize * 3000)).collect();
    let top = pattern::bytes(40, 9000);
    {
        let Some(m) = real.mount() else { return };
        std::fs::create_dir_all(m.path("DCIM/100CANON")).unwrap();
        for (i, p) in photos.iter().enumerate() {
            m.write(&format!("DCIM/100CANON/IMG_{i:04}.JPG"), p);
        }
        m.write("top.txt", &top);
    }
    assert!(mkntfs(&real.img, "AFTER"));
    let vol = real.open();
    assert_eq!(vol.info().label.as_deref(), Some("AFTER"));

    let quick = vol.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
    assert!(find_named(&quick, "IMG_0000.JPG").is_empty());

    let l = scan(&vol).listing;
    for (i, p) in photos.iter().enumerate() {
        let name = format!("IMG_{i:04}.JPG");
        let hits = find_named(&l, &name);
        assert_eq!(hits.len(), 1, "{name}: {:#?}", names(&l));
        let e = hits[0];
        assert_eq!(e.origin, Origin::Orphaned);
        assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
        // Unlike FAT, NTFS keeps each name in the file's own record, so
        // even top-level names survive the format.
        assert_eq!(l.path(e.id), ["Lost folders", "Earlier top folder", "DCIM", "100CANON", &name]);
        assert_eq!(&restored(&vol, e), p);
    }
    let t = find(&l, &["Lost folders", "Earlier top folder", "top.txt"]);
    assert_eq!(restored(&vol, t), top);
}

#[test]
fn real_volume_survives_damaged_boot_sector_and_mft_record_zero() {
    let Some(real) = Real::new(16 * MB) else { return };
    let data = pattern::bytes(50, 30_000);
    {
        let Some(m) = real.mount() else { return };
        m.write("survivor.bin", &data);
    }
    let mut bytes = std::fs::read(&real.img).unwrap();
    let (mft_off, rs) = {
        let vol = real.open();
        let b = vol.boot();
        (b.mft_lcn * b.cluster_size(), b.record_size as usize)
    };
    bytes[0..512].fill(0);
    // Tear record 0 of $MFT: its second block no longer ends in the USN.
    bytes[mft_off as usize + rs - 2] ^= 0xFF;
    bytes[mft_off as usize + 0x100..mft_off as usize + 0x180].fill(0xEE);
    std::fs::write(&real.img, &bytes).unwrap();

    let vol = real.open();
    let info = vol.info();
    assert_eq!(info.boot_copy, BootCopy::Backup);
    let l = scan(&vol).listing;
    assert_eq!(restored(&vol, find(&l, &["survivor.bin"])), data);
}

#[test]
fn real_volume_hard_links_are_listed_in_each_folder() {
    let Some(real) = Real::new(16 * MB) else { return };
    let photo = pattern::fake_jpeg(60, 80_000);
    {
        let Some(m) = real.mount() else { return };
        for d in ["Camera", "Album", "Shared"] {
            std::fs::create_dir(m.path(d)).unwrap();
        }
        m.write("Camera/IMG_0001.JPG", &photo);
        std::fs::hard_link(m.path("Camera/IMG_0001.JPG"), m.path("Album/beach.jpg")).unwrap();
        // A second name in the same folder adds nothing worth listing.
        std::fs::hard_link(m.path("Camera/IMG_0001.JPG"), m.path("Camera/copy.jpg")).unwrap();
        std::fs::hard_link(m.path("Camera/IMG_0001.JPG"), m.path("Shared/IMG_0001.JPG")).unwrap();
        assert_eq!(std::fs::metadata(m.path("Album/beach.jpg")).unwrap().nlink(), 4);
    }
    let vol = real.open();
    let l = scan(&vol).listing;
    // Either of the two names in Camera may be shown, but only one.
    let in_camera: Vec<&Entry> =
        l.entries.iter().filter(|e| l.path(e.id).first() == Some(&"Camera") && !e.is_dir()).collect();
    assert_eq!(in_camera.len(), 1, "one name per folder: {:#?}", names(&l));
    let a = in_camera[0];
    assert!(["IMG_0001.JPG", "copy.jpg"].contains(&a.name.as_str()), "{}", a.name);
    let b = find(&l, &["Album", "beach.jpg"]);
    let c = find(&l, &["Shared", "IMG_0001.JPG"]);
    for e in [a, b, c] {
        assert_eq!(e.origin, Origin::Live);
        assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
        assert_eq!(e.extents, a.extents, "hard links share their data");
        assert_eq!(restored(&vol, e), photo);
    }
}
