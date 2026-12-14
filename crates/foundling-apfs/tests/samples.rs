//! Cross-checks against APFS containers made by macOS.
//!
//! The images come from dfvfs's test data (Apache-2.0,
//! <https://github.com/log2timeline/dfvfs/tree/main/test_data>): `apfs.raw`
//! and `apfs_encrypted.dmg`. They're 4 MiB each, so they aren't kept in the
//! repository: point `FOUNDLING_APFS_SAMPLES` at a folder holding them.
//! Without it these tests do nothing.

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use foundling_apfs::{ApfsContainer, ScanOptions, probe};
use foundling_block::{FileSource, SharedSource, Slice};

fn sample(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("FOUNDLING_APFS_SAMPLES")?).join(name);
    p.is_file().then_some(p)
}

fn listing_paths(l: &foundling_core::Listing) -> Vec<String> {
    l.entries.iter().map(|e| l.path(e.id).join("/")).collect()
}

#[test]
fn dfvfs_apfs_raw() {
    let Some(p) = sample("apfs.raw") else { return };
    let src: SharedSource = Arc::new(FileSource::open(&p).unwrap());
    let pi = probe(&*src, 0).unwrap();
    eprintln!("{pi:?}");
    let c = ApfsContainer::open(src.clone()).unwrap();
    eprintln!("{:?}", c.info());
    let l = c.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    for e in &l.entries {
        eprintln!(
            "{} {:?} {} {:?} {:?} {:?}",
            l.path(e.id).join("/"),
            e.origin,
            e.size,
            e.modified,
            e.recoverability,
            e.evidence
        );
    }
    let paths = listing_paths(&l);
    assert!(paths.iter().any(|p| p.ends_with("a_directory/a_file")), "{paths:?}");
    let read = |path: &str| -> Vec<u8> {
        let e = l.entries.iter().find(|e| l.path(e.id).join("/") == path).unwrap();
        let mut out = Vec::new();
        let rep = foundling_core::restore_to(&**c.source(), e, &mut out).unwrap();
        assert!(rep.unreadable.is_empty());
        out
    };
    for p in [
        "apfs_test/a_directory/a_file",
        "apfs_test/a_directory/another_file",
        "apfs_test/a_directory/a_resourcefork (resource fork)",
    ] {
        eprintln!("{p}: {:?}", String::from_utf8_lossy(&read(p)));
    }
    assert_eq!(read("apfs_test/a_directory/a_file"), b"This is a text file.\n\nWe should be able to parse it.\n");
    assert_eq!(read("apfs_test/a_directory/another_file"), b"This is another file.\n");
}

#[test]
fn dfvfs_apfs_encrypted() {
    let Some(p) = sample("apfs_encrypted.dmg") else { return };
    let src: SharedSource = Arc::new(FileSource::open(&p).unwrap());
    let src: SharedSource = Arc::new(Slice::new(src.clone(), 20480, src.len() - 20480));
    let pi = probe(&*src, 0).unwrap();
    eprintln!("{pi:?}");
    assert!(pi.notes.iter().any(|n| n.contains("locked")), "{:?}", pi.notes);
}
