//! End-to-end recovery scenarios on images built by `foundling-testkit`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource, sim::FaultySource};
use foundling_core::{Entry, EntryKind, Evidence, Listing, Origin, Recoverability, restore_to};
use foundling_ntfs::{BootCopy, Limitation, MftSource, NtfsVolume, ScanOptions, ScanProgress, ScanResult};
use foundling_testkit::ntfs::{FileOptions, FormatOptions, Layout, NameKind, NtfsImage, Piece};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

fn open(bytes: Vec<u8>) -> NtfsVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    NtfsVolume::open(src).expect("volume should open")
}

fn scan(vol: &NtfsVolume) -> ScanResult {
    vol.scan_detailed(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn names(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found in {:#?}", names(l)))
}

fn absent(l: &Listing, name: &str) {
    assert!(l.entries.iter().all(|e| e.name != name), "{name} should be gone: {:#?}", names(l));
}

fn restored(vol: &NtfsVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert!(rep.unreadable.is_empty(), "unexpected unreadable ranges: {:?}", rep.unreadable);
    out
}

fn limitation(r: &ScanResult, e: &Entry) -> Option<Limitation> {
    r.limitations.iter().find(|(id, _)| *id == e.id).map(|(_, l)| *l)
}

#[test]
fn lists_live_tree_with_details() {
    let mut img = NtfsImage::format(8 * MB, 4096, "PORTABLE");
    let docs = img.mkdir(img.root(), "Documents");
    let taxes = img.mkdir(docs, "Taxes 2024");
    let data = pattern::bytes(1, 30_000);
    let f = img.add_file(taxes, "return.pdf", &data, Layout::Contiguous);
    let small = img.add_file(docs, "todo.txt", b"buy milk", Layout::Resident);
    let vol = open(img.bytes().to_vec());

    let info = vol.info();
    assert_eq!(info.label.as_deref(), Some("PORTABLE"));
    assert_eq!((info.cluster_size, info.record_size, info.version), (4096, 1024, Some((3, 1))));
    assert_eq!((info.boot_copy, info.mft_source), (BootCopy::Main, MftSource::Mft));
    assert!(info.bitmap_readable && !info.dirty);
    assert_eq!(info.unreadable_metadata_bytes, 0);

    let r = scan(&vol);
    let l = &r.listing;
    let e = find(l, "return.pdf");
    assert_eq!(l.path(e.id), ["Documents", "Taxes 2024", "return.pdf"]);
    assert_eq!((e.origin, e.kind, e.size), (Origin::Live, EntryKind::File, 30_000));
    assert_eq!(e.recoverability, Recoverability::Full);
    assert!(e.evidence.contains(&Evidence::MetadataChecksumValid));
    assert!(e.evidence.contains(&Evidence::ChainFollowed));
    assert_eq!(e.record_offset, Some(img.record_offset(f)));
    let t = e.modified.unwrap();
    assert_eq!((t.year, t.month, t.day, t.utc_offset_minutes), (2024, 6, 1, Some(0)));
    assert_eq!(restored(&vol, e), data);
    assert_eq!(restored(&vol, find(l, "todo.txt")), b"buy milk");
    assert_eq!(find(l, "todo.txt").record_offset, Some(img.record_offset(small)));
    assert_eq!(find(l, "Documents").kind, EntryKind::Directory);
    // System files and the root itself aren't listed.
    assert_eq!(l.entries.len(), 4, "{:#?}", names(l));
    assert!(r.limitations.is_empty());
}

#[test]
fn recovers_deleted_files_exactly() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let photos = img.mkdir(img.root(), "Photos");
    let big = pattern::fake_jpeg(2, 123_457);
    let small = pattern::bytes(3, 300);
    // 600 bytes: the value crosses the record's first 512-byte block, so two
    // of its bytes live in the update sequence array.
    let edge = pattern::bytes(4, 600);
    let a = img.add_file(photos, "IMG_0042.JPG", &big, Layout::Contiguous);
    let b = img.add_file(photos, "note.txt", &small, Layout::Resident);
    let c = img.add_file(photos, "edge.bin", &edge, Layout::Resident);
    for n in [a, b, c] {
        img.delete(n);
    }
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    for (name, data) in [("IMG_0042.JPG", &big), ("note.txt", &small), ("edge.bin", &edge)] {
        let e = find(&l, name);
        assert_eq!(e.origin, Origin::Deleted, "{name}");
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(e.evidence.contains(&Evidence::MarkedDeleted));
        assert!(e.evidence.contains(&Evidence::MetadataChecksumValid));
        assert_eq!(l.path(e.id), ["Photos", name]);
        assert_eq!(&restored(&vol, e), data, "{name}");
    }
    let edge_entry = find(&l, "edge.bin");
    assert!(edge_entry.extents.len() >= 3, "fixup bytes come from the USA: {:?}", edge_entry.extents);
}

#[test]
fn fragmented_deleted_file_follows_its_runlist() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let base = img.cluster_count() - 100;
    let data = pattern::bytes(5, 6 * 4096 - 100);
    // Out of order on disk, so the runlist needs negative deltas.
    let pieces = vec![
        Piece::At { lcn: base + 50, clusters: 2 },
        Piece::At { lcn: base + 3, clusters: 3 },
        Piece::At { lcn: base + 90, clusters: 1 },
    ];
    let f = img.add_file(img.root(), "video.mp4", &data, Layout::Pieces(pieces));
    img.delete(f);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "video.mp4");
    assert!(e.evidence.contains(&Evidence::ChainFollowed));
    assert_eq!(e.extents.len(), 3);
    assert_eq!(e.recoverability, Recoverability::Full);
    assert_eq!(restored(&vol, e), data);
}

#[test]
fn reports_partially_overwritten_file() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let old = pattern::bytes(11, 10 * 4096);
    let f = img.add_file(img.root(), "old.mov", &old, Layout::Contiguous);
    let first = img.clusters(f)[0];
    img.delete(f);
    // New data lands on 3 of the 10 freed clusters.
    let new = pattern::bytes(12, 3 * 4096);
    img.add_file(img.root(), "new.jpg", &new, Layout::At(first + 2));
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "old.mov");
    assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 70 });
    assert!(e.evidence.contains(&Evidence::ClustersInUse { in_use: 3, total: 10 }));
    assert!(e.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 3 }), "{:?}", e.evidence);
    let n = find(&l, "new.jpg");
    assert_eq!((n.origin, n.recoverability), (Origin::Live, Recoverability::Full));
    assert_eq!(restored(&vol, n), new);
}

#[test]
fn fully_overwritten_file_is_name_only() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let f = img.add_file(img.root(), "gone.doc", &pattern::bytes(13, 2 * 4096), Layout::Contiguous);
    let first = img.clusters(f)[0];
    img.delete(f);
    img.add_file(img.root(), "newer.doc", &pattern::bytes(14, 4 * 4096), Layout::At(first));
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    assert_eq!(find(&l, "gone.doc").recoverability, Recoverability::NameOnly);
}

#[test]
fn deleted_folder_and_its_contents() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let docs = img.mkdir(img.root(), "Documents");
    let trip = img.mkdir(docs, "Holiday");
    let inner = img.mkdir(trip, "Day 1");
    let a = pattern::fake_jpeg(20, 5000);
    let b = pattern::fake_jpeg(21, 70_000);
    img.add_file(trip, "beach.jpg", &a, Layout::Contiguous);
    img.add_file(inner, "sunset.jpg", &b, Layout::Contiguous);
    img.delete(trip);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let sunset = find(&l, "sunset.jpg");
    assert_eq!(l.path(sunset.id), ["Documents", "Holiday", "Day 1", "sunset.jpg"]);
    assert_eq!(sunset.origin, Origin::Deleted);
    assert_eq!(find(&l, "Holiday").origin, Origin::Deleted);
    assert_eq!(find(&l, "Documents").origin, Origin::Live);
    assert_eq!(restored(&vol, sunset), b);
    assert_eq!(restored(&vol, find(&l, "beach.jpg")), a);
    absent(&l, "Lost folders");
}

#[test]
fn reused_parent_record_sends_children_to_lost_folders() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    img.reuse_records = true;
    let dir = img.mkdir(img.root(), "Old folder");
    let data = pattern::bytes(30, 9000);
    let f = img.add_file(dir, "keep.bin", &data, Layout::Contiguous);
    let dir_record = img.record_number(dir);
    // The child goes first, so the folder's record is the lowest free one.
    img.delete(f);
    img.delete(dir);
    // A new folder takes over the old folder's record.
    let new_dir = img.mkdir(img.root(), "New folder");
    assert_eq!(img.record_number(new_dir), dir_record);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "keep.bin");
    assert_eq!(l.path(e.id), ["Lost folders", &format!("Folder 1 (record {dir_record})"), "keep.bin"]);
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(e.recoverability, Recoverability::Full);
    assert_eq!(restored(&vol, e), data);
    absent(&l, "Old folder");
    assert_eq!(find(&l, "New folder").origin, Origin::Live);
}

#[test]
fn reused_file_record_replaces_the_old_file() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    img.reuse_records = true;
    let old = img.add_file(img.root(), "old name.txt", b"old", Layout::Resident);
    let rec = img.record_number(old);
    img.delete(old);
    let new = img.add_file(img.root(), "new name.txt", b"new", Layout::Resident);
    assert_eq!(img.record_number(new), rec);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    absent(&l, "old name.txt");
    assert_eq!(restored(&vol, find(&l, "new name.txt")), b"new");
}

#[test]
fn stale_parent_reference_is_not_followed() {
    // The folder was deleted, its record reused by another folder that was
    // then deleted too: the sequence number moved on twice.
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    img.reuse_records = true;
    let dir = img.mkdir(img.root(), "First");
    let f = img.add_file(dir, "orphan.txt", b"from the first folder", Layout::Resident);
    img.delete(f);
    img.delete(dir);
    // The file's record is taken by a throwaway, then the folder record by "Second".
    let second = img.mkdir(img.root(), "Second");
    assert_eq!(img.record_number(second), img.record_number(dir));
    img.delete(second);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "orphan.txt");
    assert_eq!(l.path(e.id)[0], "Lost folders", "{:#?}", names(&l));
    assert_eq!(find(&l, "Second").origin, Origin::Deleted);
}

#[test]
fn prefers_win32_names_over_dos_aliases() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let opts = FileOptions { name_kind: NameKind::Win32WithDos("HOLIDA~1.JPG"), ..FileOptions::default() };
    img.add_file_with(img.root(), "Holiday photo, beach.jpg", b"jpeg", Layout::Resident, opts);
    let posix = FileOptions { name_kind: NameKind::Posix, ..FileOptions::default() };
    img.add_file_with(img.root(), "Case.Sensitive:name", b"posix", Layout::Resident, posix);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    assert_eq!(restored(&vol, find(&l, "Holiday photo, beach.jpg")), b"jpeg");
    absent(&l, "HOLIDA~1.JPG");
    assert_eq!(restored(&vol, find(&l, "Case.Sensitive:name")), b"posix");
}

#[test]
fn attribute_lists_live_and_deleted() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let base = img.cluster_count() - 200;
    let listed = FileOptions { attribute_list: true, ..FileOptions::default() };
    let a = pattern::bytes(40, 7 * 4096 - 5);
    let b = pattern::bytes(41, 4 * 4096);
    let c = pattern::bytes(42, 200);
    let pa = vec![Piece::At { lcn: base + 20, clusters: 4 }, Piece::At { lcn: base, clusters: 3 }];
    let pb = vec![Piece::At { lcn: base + 60, clusters: 2 }, Piece::At { lcn: base + 40, clusters: 2 }];
    let fa = img.add_file_with(img.root(), "live listed.bin", &a, Layout::Pieces(pa), listed.clone());
    let fb = img.add_file_with(img.root(), "deleted listed.bin", &b, Layout::Pieces(pb), listed.clone());
    let fc = img.add_file_with(img.root(), "resident listed.txt", &c, Layout::Resident, listed);
    assert_eq!(img.extension_records(fa).len(), 2);
    assert_eq!(img.extension_records(fc).len(), 1);
    img.delete(fb);
    img.delete(fc);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    assert_eq!(restored(&vol, find(&l, "live listed.bin")), a);
    for (name, data) in [("deleted listed.bin", &b), ("resident listed.txt", &c)] {
        let e = find(&l, name);
        assert_eq!((e.origin, e.recoverability), (Origin::Deleted, Recoverability::Full), "{name}: {:?}", e.evidence);
        assert_eq!(&restored(&vol, e), data);
    }
    // Extension records are never listed as files of their own.
    assert_eq!(l.entries.len(), 3, "{:#?}", names(&l));
}

#[test]
fn lost_extension_record_breaks_the_file_honestly() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let base = img.cluster_count() - 200;
    let listed = FileOptions { attribute_list: true, ..FileOptions::default() };
    let data = pattern::bytes(43, 6 * 4096);
    let pieces = vec![Piece::At { lcn: base, clusters: 3 }, Piece::At { lcn: base + 10, clusters: 3 }];
    let f = img.add_file_with(img.root(), "split.bin", &data, Layout::Pieces(pieces), listed);
    img.delete(f);
    // The second half's extension record is overwritten by something else.
    let second = img.extension_records(f)[1];
    let off = img.record_offset_of(second);
    img.poke(off, &[0u8; 1024]);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "split.bin");
    assert_eq!(e.recoverability, Recoverability::Damaged, "{:?}", e.evidence);
    assert!(e.evidence.contains(&Evidence::MetadataChecksumInvalid));
    assert!(e.evidence.contains(&Evidence::DamagedFrom { offset: 3 * 4096 }), "{:?}", e.evidence);
    // What's left is exact.
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), e, &mut out).unwrap();
    assert_eq!(&out[..3 * 4096], &data[..3 * 4096]);
    assert_eq!(rep.unreadable, vec![3 * 4096..6 * 4096]);
}

#[test]
fn torn_records() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let photo = pattern::fake_jpeg(50, 20_000);
    let edge = pattern::bytes(51, 700);
    let p = img.add_file(img.root(), "photo.jpg", &photo, Layout::Contiguous);
    let r = img.add_file(img.root(), "resident.bin", &edge, Layout::Resident);
    let h = img.add_file(img.root(), "header.txt", b"x", Layout::Resident);
    for n in [p, r, h] {
        img.delete(n);
    }
    img.tear(p, 1); // block 1 holds nothing this record needs
    img.tear(r, 1); // ...but this one's data reaches into it
    img.tear(h, 0); // a torn header block makes the record unusable
    let vol = open(img.into_bytes());
    let res = scan(&vol);
    let l = &res.listing;

    let e = find(l, "photo.jpg");
    assert!(e.evidence.contains(&Evidence::MetadataChecksumInvalid));
    assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 50 });
    assert_eq!(restored(&vol, e), photo);

    let e = find(l, "resident.bin");
    assert!(e.evidence.contains(&Evidence::MetadataChecksumInvalid));
    assert_eq!(e.recoverability, Recoverability::Damaged);
    assert!(e.extents.is_empty(), "torn data must not be offered: {:?}", e.extents);

    absent(l, "header.txt");
}

#[test]
fn compressed_encrypted_and_sparse_files_are_reported_honestly() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let base = img.cluster_count() - 100;
    let raw = pattern::bytes(60, 3 * 4096);
    let enc = FileOptions { encrypted: true, ..FileOptions::default() };
    img.add_file_with(img.root(), "secret.docx", &raw, Layout::Contiguous, enc);
    let mut sparse = pattern::bytes(61, 6 * 4096);
    sparse[2 * 4096..4 * 4096].fill(0);
    let pieces = vec![
        Piece::At { lcn: base, clusters: 2 },
        Piece::Sparse { clusters: 2 },
        Piece::At { lcn: base + 10, clusters: 2 },
    ];
    img.add_file(img.root(), "disk.vhd", &sparse, Layout::Pieces(pieces));
    let vol = open(img.into_bytes());
    let res = scan(&vol);
    let l = &res.listing;

    let e = find(l, "secret.docx");
    assert_eq!(limitation(&res, e), Some(Limitation::Encrypted));
    assert_eq!(e.recoverability, Recoverability::Damaged);
    assert_eq!(
        e.unsupported(),
        Some("encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted it")
    );
    // Encrypted data is never restored: no zeros, no ciphertext.
    let mut out = Vec::new();
    assert!(matches!(restore_to(&**vol.source(), e, &mut out), Err(foundling_core::RestoreError::Unsupported(_))));
    assert!(out.is_empty());

    let e = find(l, "disk.vhd");
    assert_eq!(limitation(&res, e), None);
    assert!(e.evidence.contains(&Evidence::SparseHole { offset: 2 * 4096, len: 2 * 4096 }));
    assert_eq!(e.recoverability, Recoverability::Full);
    assert_eq!(restored(&vol, e), sparse);
}

#[test]
fn compressed_files_are_decompressed_live_and_deleted() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let text = "Dear diary, today the backup drive was compressed. ".repeat(3000);
    let noise = pattern::bytes(64, 3 * 4096);
    // Compressed, then a unit of zeros (a hole), then noise stored as is,
    // then a short compressed tail.
    let mut mixed = text.as_bytes()[..65_536].to_vec();
    mixed.extend(vec![0u8; 65_536]);
    mixed.extend(pattern::bytes(65, 65_536));
    mixed.extend(&text.as_bytes()[..7000]);
    let files = [
        ("letter.txt", text.as_bytes().to_vec(), false),
        ("noise.bin", noise.clone(), false),
        ("mixed.bin", mixed.clone(), false),
        ("letter deleted.txt", text.as_bytes().to_vec(), true),
        ("mixed deleted.bin", mixed, true),
    ];
    let mut gone = Vec::new();
    for (name, data, delete) in &files {
        let n = img.add_file_with(img.root(), name, data, Layout::Contiguous, comp.clone());
        if *delete {
            gone.push(n);
        }
    }
    for n in gone {
        img.delete(n);
    }
    let vol = open(img.into_bytes());
    let res = scan(&vol);
    let l = &res.listing;
    assert!(res.limitations.is_empty(), "{:?}", res.limitations);
    for (name, data, delete) in &files {
        let e = find(l, name);
        assert_eq!(e.origin, if *delete { Origin::Deleted } else { Origin::Live }, "{name}");
        assert_eq!(e.size, data.len() as u64, "{name}");
        assert_eq!(e.compression_unit(), Some(65_536), "{name}");
        assert!(e.unsupported().is_none(), "{name}");
        assert_eq!(e.recoverability, Recoverability::Full, "{name}: {:?}", e.evidence);
        assert!(&restored(&vol, e) == data, "{name} didn't come back byte for byte");
        // Any window reads the same, across unit boundaries too.
        let at = if data.len() > 70_000 { 60_000 } else { data.len() / 2 };
        let mut window = vec![0u8; 10_000];
        assert!(foundling_core::read_at(&**vol.source(), e, at as u64, &mut window).is_empty());
        let end = data.len().min(at + 10_000);
        assert_eq!(window[..end - at], data[at..end], "{name}");
    }
    // Compression really happened: the text takes far fewer clusters.
    let e = find(l, "letter.txt");
    assert!(e.extents.iter().map(|x| x.len).sum::<u64>() < 40_000, "{:?}", e.extents);
}

#[test]
fn deleted_compressed_file_still_claims_its_clusters() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let p = img.add_file_with(img.root(), "packed.bin", &pattern::bytes(62, 4 * 4096), Layout::Contiguous, comp);
    let first = img.clusters(p)[0];
    let old = img.add_file(img.root(), "older.bin", &pattern::bytes(63, 4 * 4096), Layout::At(first + 100));
    img.delete(old);
    // A live compressed file sits on the deleted file's clusters.
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    assert_eq!(find(&l, "older.bin").recoverability, Recoverability::Full);
}

#[test]
fn initialized_size_shorter_than_data_size() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let mut data = pattern::bytes(70, 10_000);
    let opts = FileOptions { initialized: Some(6000), ..FileOptions::default() };
    img.add_file_with(img.root(), "download.part", &data, Layout::Contiguous, opts);
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "download.part");
    assert!(e.evidence.contains(&Evidence::ValidDataLength { valid: 6000 }));
    data[6000..].fill(0);
    assert_eq!(restored(&vol, e), data);
}

#[test]
fn quick_format_leaves_old_records_for_the_orphan_scan() {
    let mut img = NtfsImage::format(16 * MB, 4096, "BEFORE");
    let dcim = img.mkdir(img.root(), "DCIM");
    let cam = img.mkdir(dcim, "100CANON");
    let photos: Vec<Vec<u8>> = (0..5).map(|i| pattern::fake_jpeg(100 + i, 40_000 + i as usize * 1000)).collect();
    for (i, p) in photos.iter().enumerate() {
        img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, Layout::Contiguous);
    }
    let top = img.add_file(img.root(), "readme.txt", b"top level", Layout::Resident);
    let deleted = img.add_file(img.root(), "deleted before.txt", b"already deleted", Layout::Resident);
    img.delete(deleted);
    let _ = top;
    img.quick_format();
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().label.as_deref(), Some("BEFORE"));

    let quick = vol.scan(ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
    assert!(quick.entries.is_empty(), "{:#?}", names(&quick));

    let l = scan(&vol).listing;
    for (i, p) in photos.iter().enumerate() {
        let name = format!("IMG_{:04}.JPG", i + 1);
        let e = find(&l, &name);
        assert_eq!(e.origin, Origin::Orphaned);
        assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
        assert_eq!(l.path(e.id), ["Lost folders", "Earlier top folder", "DCIM", "100CANON", &name]);
        assert_eq!(&restored(&vol, e), p);
    }
    // NTFS keeps names in each file's own record, so top-level names survive.
    let e = find(&l, "readme.txt");
    assert_eq!(restored(&vol, e), b"top level");
    let d = find(&l, "deleted before.txt");
    assert_eq!(d.origin, Origin::Orphaned);
    assert!(d.evidence.contains(&Evidence::MarkedDeleted));
}

#[test]
fn overwrite_before_quick_format_is_still_detected() {
    let mut img = NtfsImage::format(16 * MB, 4096, "CARD");
    let cam = img.mkdir(img.root(), "100CANON");
    let old = img.add_file(cam, "IMG_0004.JPG", &pattern::fake_jpeg(4, 10 * 4096), Layout::Contiguous);
    let first = img.clusters(old)[0];
    img.delete(old);
    let newer = pattern::fake_jpeg(7, 4 * 4096);
    img.add_file(cam, "IMG_0007.JPG", &newer, Layout::At(first + 6));
    img.quick_format();
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    // The new bitmap is empty, but the surviving records show the overlap.
    let e = find(&l, "IMG_0004.JPG");
    assert_eq!(e.recoverability, Recoverability::Partial { intact_percent: 60 });
    assert!(e.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 4 }));
    let n = find(&l, "IMG_0007.JPG");
    assert_eq!(n.recoverability, Recoverability::Full);
    assert_eq!(restored(&vol, n), newer);
}

#[test]
fn files_written_after_a_quick_format_win_their_clusters() {
    let mut img = NtfsImage::format(16 * MB, 4096, "CARD");
    let before = img.add_file(img.root(), "before.bin", &pattern::bytes(80, 4096), Layout::Contiguous);
    // Enough files that the next one's record is past what the new MFT
    // formats when it first grows (records 64..128).
    for i in 0..70 {
        img.add_file(img.root(), &format!("pad{i}"), b"", Layout::Resident);
    }
    let old = pattern::bytes(81, 2 * 4096);
    let survivor = img.add_file(img.root(), "survivor.bin", &old, Layout::Contiguous);
    assert!(img.record_number(survivor) >= 128);
    let first = img.clusters(survivor)[0];
    img.quick_format();
    // The first new file takes record 64 (before.bin's) and lands on half
    // of survivor.bin's clusters.
    let after = pattern::bytes(82, 4096);
    let a = img.add_file(img.root(), "after.bin", &after, Layout::At(first + 1));
    assert_eq!(img.record_number(a), img.record_number(before));
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let a = find(&l, "after.bin");
    assert_eq!((a.origin, a.recoverability), (Origin::Live, Recoverability::Full));
    assert_eq!(restored(&vol, a), after);
    absent(&l, "before.bin");
    let s = find(&l, "survivor.bin");
    assert_eq!(s.origin, Origin::Orphaned);
    assert_eq!(s.recoverability, Recoverability::Partial { intact_percent: 50 });
    assert!(s.evidence.contains(&Evidence::OverlapsNewerFile { clusters: 1 }), "{:?}", s.evidence);
    assert!(s.evidence.contains(&Evidence::ClustersInUse { in_use: 1, total: 2 }));
    let mut out = Vec::new();
    restore_to(&**vol.source(), s, &mut out).unwrap();
    assert_eq!(&out[..4096], &old[..4096]);
}

#[test]
fn falls_back_to_backup_boot_sector() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let data = pattern::bytes(90, 9000);
    img.add_file(img.root(), "keep.bin", &data, Layout::Contiguous);
    img.poke(0, &[0u8; 512]);
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().boot_copy, BootCopy::Backup);
    let l = scan(&vol).listing;
    assert_eq!(restored(&vol, find(&l, "keep.bin")), data);
}

#[test]
fn boot_sector_pointing_at_garbage_loses_to_the_backup() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    img.add_file(img.root(), "keep.bin", b"kept", Layout::Resident);
    // A plausible main boot sector whose MFT pointer is wrong.
    img.poke(0x30, &3000u64.to_le_bytes());
    img.poke(0x38, &3001u64.to_le_bytes());
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().boot_copy, BootCopy::Backup);
    assert_eq!(restored(&vol, find(&scan(&vol).listing, "keep.bin")), b"kept");
}

#[test]
fn damaged_mft_record_zero_uses_the_mirror_then_assumes() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let data = pattern::bytes(91, 20_000);
    img.add_file(img.root(), "keep.bin", &data, Layout::Contiguous);
    let mft = img.cluster_off(img.mft_lcn());
    img.poke(mft, b"JUNK");
    let mirrored = img.bytes().to_vec();
    let vol = open(mirrored);
    assert_eq!(vol.info().mft_source, MftSource::Mirror);
    assert_eq!(vol.info().label.as_deref(), Some("DISK"));
    assert_eq!(restored(&vol, find(&scan(&vol).listing, "keep.bin")), data);

    let mirror = img.cluster_off(img.mirror_lcn());
    img.poke(mirror, b"JUNK");
    let vol = open(img.into_bytes());
    assert_eq!(vol.info().mft_source, MftSource::Assumed);
    assert_eq!(restored(&vol, find(&scan(&vol).listing, "keep.bin")), data);
}

#[test]
fn fragmented_mft_and_small_clusters() {
    for cs in [512u64, 4096] {
        let mut img = NtfsImage::format_with(16 * MB, cs, "FRAG", FormatOptions { fragmented_mft: true });
        let dir = img.mkdir(img.root(), "Many");
        let mut expect = Vec::new();
        for i in 0..150 {
            let data = pattern::bytes(200 + i, 100 + (i as usize % 20) * 31 + (i as usize % 3 == 0) as usize * 9000);
            let layout = if i % 3 == 0 { Layout::Contiguous } else { Layout::Resident };
            let n = img.add_file(dir, &format!("file{i:03}.bin"), &data, layout);
            expect.push((format!("file{i:03}.bin"), data, n));
        }
        // Delete one that lives in the second part of the MFT.
        img.delete(expect[140].2);
        let vol = open(img.bytes().to_vec());
        assert!(vol.info().mft_records > 128);
        let l = scan(&vol).listing;
        for (name, data, _) in &expect {
            let e = find(&l, name);
            assert_eq!(l.path(e.id), ["Many", name.as_str()]);
            assert_eq!(&restored(&vol, e), data, "{name} with {cs}-byte clusters");
        }
        assert_eq!(find(&l, "file140.bin").origin, Origin::Deleted);
    }
}

#[test]
fn bad_sectors_degrade_instead_of_aborting() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let a = pattern::bytes(92, 20_000);
    let fa = img.add_file(img.root(), "a.bin", &a, Layout::Contiguous);
    let b = pattern::bytes(93, 300);
    let fb = img.add_file(img.root(), "b.txt", &b, Layout::Resident);
    let c = pattern::bytes(94, 300);
    img.add_file(img.root(), "c.txt", &c, Layout::Resident);
    let bad_data = img.cluster_off(img.clusters(fa)[1]) + 512;
    let bad_record = img.record_offset(fb);
    let src: SharedSource = Arc::new(FaultySource::new(
        MemSource::new(img.into_bytes()),
        vec![bad_data..bad_data + 512, bad_record..bad_record + 512],
    ));
    let vol = NtfsVolume::open(src).unwrap();
    let l = scan(&vol).listing;
    let ea = find(&l, "a.bin");
    let mut out = Vec::new();
    let rep = restore_to(&**vol.source(), ea, &mut out).unwrap();
    assert_eq!(rep.unreadable, vec![4096 + 512..4096 + 1024]);
    assert_eq!(&out[..4096 + 512], &a[..4096 + 512]);
    // The unreadable record is skipped; its neighbour is fine.
    absent(&l, "b.txt");
    assert_eq!(restored(&vol, find(&l, "c.txt")), c);
}

#[test]
fn parent_cycles_terminate() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let a = img.mkdir(img.root(), "A");
    let b = img.mkdir(a, "B");
    img.add_file(b, "inside.txt", b"in the loop", Layout::Resident);
    // Point A's parent at B: A -> B -> A.
    let off = img.record_offset(a) as usize;
    let root_ref = 5u64 | (5 << 48);
    let b_ref = img.record_number(b) | (1 << 48);
    let rec = &img.bytes()[off..off + 1024];
    let at = rec.windows(8).position(|w| w == root_ref.to_le_bytes()).unwrap();
    img.poke((off + at) as u64, &b_ref.to_le_bytes());
    let vol = open(img.into_bytes());
    let l = scan(&vol).listing;
    let e = find(&l, "inside.txt");
    assert_eq!(l.path(e.id)[0], "Lost folders", "{:#?}", names(&l));
    assert_eq!(restored(&vol, e), b"in the loop");
}

#[test]
fn progress_reports_and_stop() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    for i in 0..20 {
        img.add_file(img.root(), &format!("f{i}"), b"x", Layout::Resident);
    }
    let vol = open(img.into_bytes());
    let mut seen = Vec::new();
    let l = vol.scan(ScanOptions::default(), &mut |p| {
        seen.push(p);
        ControlFlow::Continue(())
    });
    assert_eq!(l.entries.len(), 20);
    let mft_total = vol.info().mft_records;
    assert!(seen.contains(&ScanProgress::ReadingMft { done_records: mft_total, total_records: mft_total }));
    assert!(
        matches!(seen.last(), Some(ScanProgress::OrphanScan { done_clusters, total_clusters }) if done_clusters == total_clusters)
    );

    // Stopping right away gives an empty but valid listing.
    let l = vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Break(()));
    assert!(l.entries.is_empty());
    // Stopping during the orphan scan keeps the MFT results.
    let l = vol.scan(ScanOptions::default(), &mut |p| match p {
        ScanProgress::OrphanScan { .. } => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    });
    assert_eq!(l.entries.len(), 20);
}

#[test]
fn allocation_queries_for_carving() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    let live = img.add_file(img.root(), "live.bin", &pattern::bytes(95, 3 * 4096), Layout::Contiguous);
    let gone = img.add_file(img.root(), "gone.bin", &pattern::bytes(96, 2 * 4096), Layout::Contiguous);
    let live_c = img.clusters(live);
    let gone_c = img.clusters(gone);
    img.delete(gone);
    let total = img.cluster_count();
    let vol = open(img.into_bytes());
    let boot = vol.boot();
    assert_eq!(boot.cluster_count(), total);
    assert_eq!(boot.cluster_offset(live_c[0]), Some(live_c[0] * 4096));
    assert_eq!(boot.cluster_at(live_c[0] * 4096 + 7), Some(live_c[0]));
    assert_eq!(boot.cluster_offset(total), None);
    assert!(live_c.iter().all(|&c| vol.is_allocated(c) == Some(true)));
    assert!(gone_c.iter().all(|&c| vol.is_allocated(c) == Some(false)));
    assert_eq!(vol.is_allocated(0), Some(true), "the boot sector's cluster");
    assert_eq!(vol.allocated_in(live_c[0]..live_c[0] + 3), Some(3));
    let free = vol.free_clusters();
    let free_count: u64 = free.iter().map(|r| r.end - r.start).sum();
    let counted = (0..total).filter(|&c| vol.is_allocated(c) == Some(false)).count() as u64;
    assert_eq!(free_count, counted);
    assert!(free.iter().any(|r| r.contains(&gone_c[0])));
    assert!(!free.iter().any(|r| r.contains(&live_c[0])));
    assert_eq!(vol.allocated_in(0..total), Some(total - counted));
    let bytes = vol.free_byte_ranges();
    assert_eq!(bytes[0].start, free[0].start * 4096);
}

#[test]
fn probe_finds_volumes_by_main_or_backup_sector() {
    let mut img = NtfsImage::format(8 * MB, 4096, "DISK");
    img.add_file(img.root(), "x", b"x", Layout::Resident);
    let vol_bytes = img.into_bytes();
    let pad = MB as usize;
    let mut disk = vec![0u8; pad];
    disk.extend(&vol_bytes);
    let src = MemSource::new(disk.clone());
    let r = foundling_ntfs::probe(&src, pad as u64).unwrap();
    assert_eq!((r.copy, r.mft_found), (BootCopy::Main, true));
    assert!(foundling_ntfs::probe(&src, 0).is_none());
    // A search that hits the backup sector can work out where the volume starts.
    let backup_at = (pad + vol_bytes.len() - 512) as u64;
    assert_eq!(foundling_ntfs::boot::volume_start_for_backup(backup_at, &r.boot), Some(pad as u64));
    assert_eq!(r.boot.partition_bytes(), vol_bytes.len() as u64);
    // With the main sector gone, the backup at the end of the source is used.
    disk[pad..pad + 512].fill(0);
    let r = foundling_ntfs::probe(&MemSource::new(disk), pad as u64).unwrap();
    assert_eq!(r.copy, BootCopy::Backup);
}
