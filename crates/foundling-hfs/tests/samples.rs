//! Cross-checks against HFS+ volumes made by macOS: go-hfsplus's test
//! images (MIT, <https://github.com/netztronaut/go-hfsplus>, revision
//! ea6cd1ea, `testdata/images`). They're 16 MiB each unpacked, so they
//! aren't kept here: point `FOUNDLING_HFS_SAMPLES` at a folder holding the
//! unpacked `*.img` files. Without it these tests do nothing. (The engine's
//! `mac_samples` test compares whole volumes against the golden listings.)
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use foundling_block::{FileSource, SharedSource, Slice};
use foundling_core::{Origin, restore_to};
use foundling_hfs::{HfsVolume, ScanOptions};

fn sample(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("FOUNDLING_HFS_SAMPLES")?).join(name);
    p.is_file().then_some(p)
}

/// `dirty-jhfsplus-apm`: macOS made 40 folders and files, renamed one file,
/// deleted another and a folder, and the image was copied before those
/// transactions were written home (only the journal has them). An Apple
/// partition map puts the volume 32 KiB in.
#[test]
fn unreplayed_journal_is_replayed() {
    let Some(p) = sample("dirty-jhfsplus-apm.img") else { return };
    let file: SharedSource = Arc::new(FileSource::open(&p).unwrap());
    let src: SharedSource = Arc::new(Slice::new(file.clone(), 32 << 10, file.len() - (32 << 10)));
    let v = HfsVolume::open(src).unwrap();
    assert!(v.info().replayed_journal_blocks > 0, "{:?}", v.info());
    let l = v.scan(ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let find = |path: &str| l.entries.iter().find(|e| l.path(e.id).join("/") == path);
    for i in 0..40 {
        let e = find(&format!("after/d{i:02}/f")).unwrap_or_else(|| panic!("after/d{i:02}/f missing"));
        assert_eq!(e.origin, Origin::Live, "after/d{i:02}/f");
        let mut out = Vec::new();
        restore_to(&**v.source(), e, &mut out).unwrap();
        assert_eq!(out, format!("written after the last clean unmount {i}\n").into_bytes());
    }
    assert_eq!(find("a/b/renamed.txt").unwrap().origin, Origin::Live);
    assert!(find("a/b/file.txt").is_none_or(|e| e.origin != Origin::Live));
    assert!(find("empty-file").is_none_or(|e| e.origin == Origin::Deleted));
}
