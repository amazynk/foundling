//! Earlier versions from the copies Windows keeps of an NTFS volume
//! (Volume Shadow Copies), through the engine: discovery, scanning and
//! restoring, on images the testkit writes with the copies' stores.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability};
use foundling_engine::{DiscoverOptions, OpenedVolume, ScanOptions, discover, open, recover_to_dir, scan};
use foundling_testkit::ntfs::{Layout, NtfsImage};
use foundling_testkit::pattern;
use foundling_testkit::vss::ShadowedNtfs;

const MB: u64 = 1 << 20;

fn opened(bytes: Vec<u8>) -> OpenedVolume {
    let disk: SharedSource = Arc::new(MemSource::new(bytes));
    let d = discover(&disk, DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    open(&disk, &d.volumes[0]).unwrap()
}

fn scan_all(v: &OpenedVolume) -> Listing {
    scan(v, ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn paths(l: &Listing) -> Vec<String> {
    l.entries.iter().filter(|e| !e.is_dir()).map(|e| l.path(e.id).join("/")).collect()
}

/// Files under "Earlier versions/<copy>/", by the path below that.
fn earlier<'a>(l: &'a Listing, path: &str) -> Vec<(&'a str, &'a Entry)> {
    l.entries
        .iter()
        .filter(|e| !e.is_dir())
        .filter_map(|e| {
            let p = l.path(e.id);
            (p.len() > 2 && p[0] == "Earlier versions" && p[2..].join("/") == path).then(|| (p[1], e))
        })
        .collect()
}

fn live<'a>(l: &'a Listing, path: &str) -> Vec<&'a Entry> {
    l.entries.iter().filter(|e| !e.is_dir() && l.path(e.id).join("/") == path).collect()
}

fn read(v: &OpenedVolume, e: &Entry) -> Vec<u8> {
    let mut b = vec![0u8; e.size as usize];
    let missing = foundling_core::read_at(&**v.source(), e, 0, &mut b);
    assert!(missing.is_empty(), "{missing:?}");
    b
}

#[test]
fn a_file_deleted_and_overwritten_since_comes_back_whole() {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    let docs = img.mkdir(img.root(), "Documents");
    let thesis = pattern::bytes(1, 300_000);
    let f = img.add_file(docs, "Thesis.odt", &thesis, Layout::Contiguous);
    let small = b"a note kept inside its MFT record".to_vec();
    let s = img.add_file(docs, "note.txt", &small, Layout::Resident);
    img.add_file(docs, "kept.txt", &pattern::bytes(2, 40_000), Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    v.snapshot();
    v.change(|img| {
        let at = img.clusters(f)[0];
        img.delete(f);
        img.delete(s);
        // Something new right where the thesis was.
        img.add_file(img.root(), "download.bin", &pattern::bytes(3, 300_000), Layout::At(at));
    });
    let vol = opened(v.finish());
    let l = scan_all(&vol);

    // The live volume's deleted record is there, but its data is gone.
    let gone = live(&l, "Documents/Thesis.odt");
    assert_eq!(gone.len(), 1, "{:#?}", paths(&l));
    assert_eq!(gone[0].origin, Origin::Deleted);
    assert_ne!(gone[0].recoverability, Recoverability::Full);

    // The earlier copy has it whole.
    let e = earlier(&l, "Documents/Thesis.odt");
    assert_eq!(e.len(), 1, "{:#?}", paths(&l));
    let (when, e) = e[0];
    assert_eq!(e.origin, Origin::Deleted);
    assert_eq!(e.recoverability, Recoverability::Full, "{:?}", e.evidence);
    assert!(matches!(Evidence::shadow_copy(&e.evidence), Some(Some(_))));
    assert_eq!(read(&vol, e), thesis);

    // The small file came back from the live record already: not twice.
    assert_eq!(live(&l, "Documents/note.txt").len(), 1);
    assert_eq!(read(&vol, live(&l, "Documents/note.txt")[0]), small);
    assert!(earlier(&l, "Documents/note.txt").is_empty(), "{:#?}", paths(&l));
    // Unchanged files and the store itself aren't offered again.
    assert!(earlier(&l, "Documents/kept.txt").is_empty());
    assert!(!paths(&l).iter().any(|p| p.starts_with("Earlier versions") && p.contains("System Volume Information")));

    // Restored into its own folder, beside nothing it could clash with.
    let out = tempfile::tempdir().unwrap();
    let rep = recover_to_dir(&**vol.source(), &l, &[e.id], out.path(), &mut |_| {}).unwrap();
    assert_eq!(rep.files_written, 1);
    let p = out.path().join("Earlier versions").join(when).join("Documents/Thesis.odt");
    assert_eq!(std::fs::read(p).unwrap(), thesis);
}

#[test]
fn a_file_whose_record_was_reused_comes_back_from_the_copy() {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    img.reuse_records = true;
    let old = pattern::bytes(4, 64_000);
    let f = img.add_file(img.root(), "budget.xlsx", &old, Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    v.snapshot();
    v.change(|img| {
        let at = img.clusters(f)[0];
        img.delete(f);
        img.add_file(img.root(), "other.bin", &pattern::bytes(5, 64_000), Layout::At(at));
    });
    let vol = opened(v.finish());
    let l = scan_all(&vol);
    assert!(live(&l, "budget.xlsx").is_empty(), "the record was reused: {:#?}", paths(&l));
    let e = earlier(&l, "budget.xlsx");
    assert_eq!(e.len(), 1, "{:#?}", paths(&l));
    assert_eq!(read(&vol, e[0].1), old);
}

#[test]
fn a_file_changed_since_is_offered_in_both_versions() {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    let docs = img.mkdir(img.root(), "Documents");
    let v1 = pattern::bytes(6, 50_000);
    let f = img.add_file(docs, "story.txt", &v1, Layout::Contiguous);
    let saved = pattern::bytes(7, 20_000);
    let g = img.add_file(docs, "letter.txt", &saved, Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    v.snapshot();
    // Edited in place, and saved as a new file in the old one's place.
    let at = v.img.cluster_off(v.img.clusters(f)[0]);
    let v2 = pattern::bytes(8, 50_000);
    let letter2 = pattern::bytes(9, 25_000);
    v.change(|img| {
        img.poke(at, &v2);
        img.delete(g);
        img.add_file(docs, "letter.txt", &letter2, Layout::Contiguous);
    });
    let vol = opened(v.finish());
    let l = scan_all(&vol);

    let now = live(&l, "Documents/story.txt");
    assert_eq!(now.len(), 1);
    assert_eq!((now[0].origin, read(&vol, now[0])), (Origin::Live, v2));
    let then = earlier(&l, "Documents/story.txt");
    assert_eq!(then.len(), 1, "{:#?}", paths(&l));
    assert_eq!(read(&vol, then[0].1), v1);

    // The old letter's data wasn't overwritten, so the live volume's
    // deleted record gives it back already: it isn't offered twice.
    let letters = live(&l, "Documents/letter.txt");
    assert_eq!(letters.len(), 2, "{:#?}", paths(&l));
    let old = letters.iter().find(|e| e.origin == Origin::Deleted).unwrap();
    assert_eq!((old.recoverability, read(&vol, old)), (Recoverability::Full, saved));
    assert!(earlier(&l, "Documents/letter.txt").is_empty(), "{:#?}", paths(&l));
}

#[test]
fn two_copies_each_give_their_own_version() {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    let a = pattern::bytes(10, 70_000);
    let f = img.add_file(img.root(), "plan.txt", &a, Layout::Contiguous);
    let same = pattern::bytes(11, 30_000);
    img.add_file(img.root(), "same.txt", &same, Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    let at = v.img.cluster_off(v.img.clusters(f)[0]);
    let first = v.snapshot();
    let b = pattern::bytes(12, 70_000);
    v.change(|img| img.poke(at, &b));
    let second = v.snapshot();
    let c = pattern::bytes(13, 70_000);
    v.change(|img| img.poke(at, &c));
    assert!(first < second);
    let vol = opened(v.finish());
    let l = scan_all(&vol);

    assert_eq!(read(&vol, live(&l, "plan.txt")[0]), c);
    let mut versions = earlier(&l, "plan.txt");
    assert_eq!(versions.len(), 2, "{:#?}", paths(&l));
    // Folder names sort by time: the older copy first.
    versions.sort_by_key(|v| v.0);
    assert_eq!(read(&vol, versions[0].1), a, "the older copy reads its own store first");
    assert_eq!(read(&vol, versions[1].1), b);
    assert!(earlier(&l, "same.txt").is_empty());
}

#[test]
fn a_version_in_several_copies_is_offered_once() {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    let a = pattern::bytes(14, 40_000);
    let f = img.add_file(img.root(), "photo.raw", &a, Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    v.snapshot();
    v.snapshot();
    v.change(|img| {
        let at = img.clusters(f)[0];
        img.delete(f);
        img.add_file(img.root(), "x.bin", &pattern::bytes(15, 40_000), Layout::At(at));
    });
    let vol = opened(v.finish());
    let l = scan_all(&vol);
    let e = earlier(&l, "photo.raw");
    assert_eq!(e.len(), 1, "{:#?}", paths(&l));
    assert_eq!(read(&vol, e[0].1), a);
}

/// A volume with one copy and a file deleted and overwritten since, and the
/// same volume as its live listing alone.
fn with_and_without() -> (Vec<u8>, foundling_testkit::vss::Written, Vec<String>) {
    let mut img = NtfsImage::format(32 * MB, 4096, "C");
    let f = img.add_file(img.root(), "a.txt", &pattern::bytes(16, 50_000), Layout::Contiguous);
    img.add_file(img.root(), "b.txt", &pattern::bytes(17, 5_000), Layout::Contiguous);
    let mut v = ShadowedNtfs::new(img, 4 * MB);
    v.snapshot();
    v.change(|img| {
        let at = img.clusters(f)[0];
        img.delete(f);
        img.add_file(img.root(), "c.bin", &pattern::bytes(18, 50_000), Layout::At(at));
    });
    let (bytes, w) = v.finish_with();
    let mut plain = bytes.clone();
    plain[0x1E00..0x2000].fill(0);
    let l = scan_all(&opened(plain));
    assert!(!paths(&l).iter().any(|p| p.starts_with("Earlier versions")));
    let mut p = paths(&l);
    p.sort();
    (bytes, w, p)
}

fn sorted_paths(l: &Listing) -> Vec<String> {
    let mut p = paths(l);
    p.sort();
    p
}

#[test]
fn a_damaged_catalog_leaves_the_live_results_as_they_are() {
    let (mut bytes, w, plain) = with_and_without();
    assert!(!earlier(&scan_all(&opened(bytes.clone())), "a.txt").is_empty());
    let c = w.catalog as usize;
    bytes[c..c + 16].fill(0x77);
    assert_eq!(sorted_paths(&scan_all(&opened(bytes))), plain);
}

#[test]
fn a_damaged_store_leaves_the_live_results_as_they_are() {
    let (mut bytes, w, plain) = with_and_without();
    // The block list points outside the volume.
    let b = w.stores[0].block_list as usize + 128;
    bytes[b + 16..b + 24].copy_from_slice(&(1u64 << 60).to_le_bytes());
    assert_eq!(sorted_paths(&scan_all(&opened(bytes))), plain);
}

#[test]
fn a_volume_header_with_garbage_offsets_is_harmless() {
    let (mut bytes, _, plain) = with_and_without();
    bytes[0x1E00 + 48..0x1E00 + 56].copy_from_slice(&u64::MAX.to_le_bytes());
    assert_eq!(sorted_paths(&scan_all(&opened(bytes))), plain);
}

#[test]
fn without_copies_nothing_changes() {
    let mut img = NtfsImage::format(16 * MB, 4096, "D");
    let f = img.add_file(img.root(), "a.txt", &pattern::bytes(19, 9_000), Layout::Contiguous);
    img.delete(f);
    let l = scan_all(&opened(img.into_bytes()));
    assert_eq!(sorted_paths(&l), ["a.txt"]);
    assert!(l.entries.iter().all(|e| Evidence::shadow_copy(&e.evidence).is_none()));
}

#[test]
fn a_file_already_deleted_in_the_copy_is_judged_by_the_drive_now() {
    let mut v = ShadowedNtfs::new(NtfsImage::format(32 * MB, 4096, "C"), 4 * MB);
    let img = &mut v.img;
    let f = img.add_file(img.root(), "old.txt", &pattern::bytes(20, 64_000), Layout::Contiguous);
    let at = img.clusters(f)[0];
    img.delete(f);
    v.snapshot();
    // Windows didn't keep the free clusters; half of them are reused now,
    // by a file in the old one's MFT record.
    v.change(|img| {
        img.reuse_records = true;
        img.add_file(img.root(), "new.bin", &pattern::bytes(21, 32_000), Layout::At(at));
    });
    let vol = opened(v.finish());
    let l = scan_all(&vol);
    assert!(live(&l, "old.txt").is_empty(), "{:#?}", paths(&l));
    let e = earlier(&l, "old.txt");
    assert_eq!(e.len(), 1, "{:#?}", paths(&l));
    assert!(matches!(e[0].1.recoverability, Recoverability::Partial { .. }), "{:?}", e[0].1);
}
