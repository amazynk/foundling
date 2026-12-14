//! Folders that grew in steps: a folder gets its next cluster wherever free
//! space is when it fills up, usually past the files written since. Once
//! it's deleted (or the card is formatted) nothing links the parts. They
//! must be joined back when the evidence is strong, and only then.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, restore_to};
use foundling_fat::{FatVolume, ScanOptions};
use foundling_testkit::fat::{FatImage, FatKind, Layout};
use foundling_testkit::pattern;

const MB: u64 = 1 << 20;

const KINDS: [(FatKind, u64, u64); 3] =
    [(FatKind::Fat12, 4 * MB, 1024), (FatKind::Fat16, 16 * MB, 2048), (FatKind::Fat32, 34 * MB, 512)];

fn each(mut f: impl FnMut(FatImage, &str)) {
    for (kind, size, cs) in KINDS {
        f(FatImage::format(kind, size, cs, "CARD"), &format!("{kind:?}"));
    }
}

fn open(bytes: Vec<u8>) -> FatVolume {
    let src: SharedSource = Arc::new(MemSource::new(bytes));
    FatVolume::open(src).expect("volume should open")
}

fn scan(vol: &FatVolume) -> Listing {
    vol.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()))
}

fn names(l: &Listing) -> Vec<String> {
    l.entries.iter().map(|e| format!("{}:{:?}", l.path(e.id).join("/"), e.origin)).collect()
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found in {:#?}", names(l)))
}

fn restored(vol: &FatVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    restore_to(&**vol.source(), e, &mut out).unwrap();
    out
}

fn joined(e: &Entry) -> u32 {
    e.evidence
        .iter()
        .find_map(|v| match v {
            Evidence::FolderPartsJoined { parts } => Some(*parts),
            _ => None,
        })
        .unwrap_or(0)
}

/// Fill `dir` with `n` small files with long names, growing it in steps.
fn fill(img: &mut FatImage, dir: foundling_testkit::fat::Node, prefix: &str, n: u64) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| {
            let name = format!("{prefix} number {i}.dat");
            let data = pattern::bytes(1000 + i + n * prefix.len() as u64, 100 + i as usize);
            img.add_file(dir, &name, &data, Layout::Contiguous);
            (name, data)
        })
        .collect()
}

#[test]
fn deleted_folder_that_grew_comes_back_whole() {
    each(|mut img, what| {
        let cs = img.cluster_size();
        let dir = img.mkdir(img.root(), "Many");
        let files = fill(&mut img, dir, "file", cs / 32 * 2);
        let parts = img.clusters(dir).len();
        assert!(parts >= 3, "{what}");
        img.delete(dir);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        for (name, data) in &files {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Deleted, "{what} {name}");
            assert_eq!(l.path(e.id), ["Many", name.as_str()], "{what}");
            assert_eq!(&restored(&vol, e), data, "{what} {name}");
        }
        assert!(l.entries.iter().all(|e| e.name != "Lost folders"), "{what}: {:#?}", names(&l));
        assert_eq!(joined(find(&l, "Many")), parts as u32 - 1, "{what}");
    });
}

#[test]
fn grown_folder_after_quick_format_is_one_lost_folder() {
    each(|mut img, what| {
        let cs = img.cluster_size();
        let dir = img.mkdir(img.root(), "Album");
        let files = fill(&mut img, dir, "picture", cs / 32 * 2);
        assert!(img.clusters(dir).len() >= 3, "{what}");
        img.quick_format();
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let mut parents = HashSet::new();
        for (name, data) in &files {
            let e = find(&l, name);
            assert_eq!(e.origin, Origin::Orphaned, "{what}");
            let path = l.path(e.id);
            assert_eq!(path[0], "Lost folders", "{what}");
            assert_eq!(path.len(), 3, "{what}: {path:?}");
            parents.insert(e.parent);
            assert_eq!(&restored(&vol, e), data, "{what} {name}");
        }
        assert_eq!(parents.len(), 1, "{what}: one folder, not several: {:#?}", names(&l));
    });
}

/// Two folders filled in turn, one file each: their parts interleave. A
/// part may only be joined to a folder it really belongs to.
#[test]
fn interleaved_folders_are_never_mixed_up() {
    each(|mut img, what| {
        let cs = img.cluster_size();
        let a = img.mkdir(img.root(), "Alpha");
        let b = img.mkdir(img.root(), "Beta");
        let n = cs / 32;
        let mut all = Vec::new();
        for i in 0..n {
            for (dir, p) in [(a, "alpha"), (b, "beta")] {
                let name = format!("{p} picture {i}.dat");
                let data = pattern::bytes(5000 + i * 2 + p.len() as u64, 200);
                img.add_file(dir, &name, &data, Layout::Contiguous);
                all.push((name, data, p));
            }
        }
        assert!(img.clusters(a).len() >= 2 && img.clusters(b).len() >= 2, "{what}");
        img.delete(a);
        img.delete(b);
        let vol = open(img.into_bytes());
        let l = scan(&vol);
        let mut found = 0;
        for (name, data, p) in &all {
            let Some(e) = l.entries.iter().find(|e| e.name == *name) else { continue };
            found += 1;
            let top = l.path(e.id)[0];
            let ok = match *p {
                "alpha" => top == "Alpha" || top == "Lost folders",
                _ => top == "Beta" || top == "Lost folders",
            };
            assert!(ok, "{what}: {name} put in {top}");
            assert_eq!(&restored(&vol, e), data, "{what} {name}");
        }
        assert!(found >= all.len() * 3 / 4, "{what}: only {found} of {} found", all.len());
    });
}

/// The folder's files are fragmented far away, and a deleted file of
/// another folder sits between the folder's parts, so nothing about the
/// space between them ties them together. A long name split across the
/// step does, and is enough. Without one, the part stays a lost folder.
#[test]
fn split_long_name_alone_joins_but_nothing_weaker_does() {
    for split in [true, false] {
        each(|mut img, what| {
            let cs = img.cluster_size();
            let dir = img.mkdir(img.root(), "Frag");
            let other = img.add_file(img.root(), "other.bin", &pattern::bytes(1, 3 * cs as usize), Layout::Contiguous);
            let far = img.cluster_count() - 400;
            // Three long-name parts plus the short entry: 4 slots, so with
            // `.` and `..` the last name in the first cluster straddles.
            let per = (cs / 32 - 2) / if split { 4 } else { 1 };
            let mut files = Vec::new();
            for i in 0..per + 4 {
                let name =
                    if split { format!("Fragmented holiday video {i:02}.mp4") } else { format!("FRAG{i:04}.DAT") };
                // An 8.3 name with no long name loses its first letter.
                let shown = if split { name.clone() } else { format!("_{}", &name[1..]) };
                let data = pattern::bytes(70 + i, 2 * cs as usize);
                let at = far + i as u32 * 5;
                let f = img.add_file(dir, &name, &data, Layout::Chain(vec![at, at + 3]));
                files.push((shown, data, f));
            }
            let parts = img.clusters(dir).to_vec();
            assert_eq!(parts.len(), 2, "{what}");
            assert!(parts[1] > parts[0] + 1, "{what}: the second part sits apart");
            img.delete(other);
            img.delete(dir);
            let vol = open(img.into_bytes());
            let l = scan(&vol);
            let frag = find(&l, "Frag");
            assert_eq!(joined(frag) == 1, split, "{what} split={split}: {:?}", frag.evidence);
            for (i, (name, data, _)) in files.iter().enumerate() {
                let e = find(&l, name);
                let path = l.path(e.id);
                let in_first = (i as u64) < per;
                if split || in_first {
                    assert_eq!(path, ["Frag", name.as_str()], "{what} split={split}");
                } else {
                    assert_eq!(path[0], "Lost folders", "{what} split={split}");
                }
                // What carving's fragment rebuilding works from: the first
                // run of clusters, the size, and the contiguity assumption.
                assert!(e.evidence.contains(&Evidence::ContiguityAssumed));
                assert_eq!(e.size, data.len() as u64);
                assert_eq!(restored(&vol, e)[..cs as usize], data[..cs as usize], "{what} {name}: first fragment");
            }
        });
    }
}
