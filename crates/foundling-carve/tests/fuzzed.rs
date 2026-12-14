//! Inputs the fuzzers found (`fuzz/`, see `docs/fuzzing.md`), kept so the
//! normal test suite guards the fixes without cargo-fuzz.
//!
//! Each file in `tests/fuzzed/` is named `<format>-<what>.bin`: it is
//! carved as that format at offset 0 (or, for `full-…`, searched with the
//! whole carve loop) and must meet the fuzz targets' invariants: no panic,
//! nothing reported past the input, the same answer twice, a whole file
//! still whole when the input is cut right after it (or, for a chain with
//! no recorded end, damaged from its end: it may go on), and a format that
//! records its end doesn't call a file one byte short of it whole.
//!
//! `cargo run --bin reproduce` in `fuzz/` turns a carving target's crash
//! input into such a file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::path::Path;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, Carved, Check, Format, Reader, SearchSpace, format_for_name, formats};

fn whole(c: &Carved) -> bool {
    matches!(c.check, Check::Verified | Check::StructureOk)
}

/// Carve `data` as `f` at 0, if `f` accepts its header (the carver asks
/// `matches` first, always).
fn carve_at_0(f: &dyn Format, data: &[u8]) -> Option<Carved> {
    let at = (f.lead() + f.sig_at()) as usize;
    let mut head = [0u8; 32];
    if let Some(h) = data.get(at..) {
        head[..h.len().min(32)].copy_from_slice(&h[..h.len().min(32)]);
    }
    if !f.matches(&head) {
        return None;
    }
    let src = MemSource::new(data.to_vec());
    let space = SearchSpace::whole(data.len() as u64);
    let c = f.carve(&Reader::new(&src, &space), 0)?;
    assert!(c.len <= data.len() as u64, "{}: {} bytes reported from {}", f.name(), c.len, data.len());
    if let Check::DamagedFrom { intact } = c.check {
        assert!(intact <= c.len, "{}: intact {intact} past the length {}", f.name(), c.len);
    }
    Some(c)
}

/// Extensions `format_for_name` maps: the formats whose structure records
/// where they end.
const RECORDED_END: &[&str] = &[
    "jpg", "png", "mp4", "mkv", "avi", "pdf", "zip", "gz", "xz", "bz2", "7z", "tar", "rtf", "rar", "pst", "cab", "iso",
    "djvu", "one", "doc", "mp3", "flac", "psd", "sqlite", "gif", "mng", "jp2", "icns", "wmv", "ogg", "aiff", "wv",
    "mid", "rm", "dsf", "swf", "dpx", "fit", "ttf", "emf", "wmf", "icc", "chm", "blend", "3ds", "deb", "rpm", "wim",
    "arj", "lzh", "sit", "zst", "lz4", "lzo", "torrent", "xcf", "lzma",
];

fn check_one(f: &dyn Format, data: &[u8]) {
    let Some(c) = carve_at_0(f, data) else { return };
    assert_eq!(carve_at_0(f, data), Some(c.clone()), "{}: a second carve differs", f.name());
    if !whole(&c) || c.len == 0 || c.len as usize == data.len() {
        return;
    }
    let exact = &data[..c.len as usize];
    let t = carve_at_0(f, exact).unwrap_or_else(|| panic!("{}: rejected when cut after its end", f.name()));
    let records = RECORDED_END.iter().any(|e| format_for_name(&format!("x.{e}")).is_some_and(|g| g.name() == f.name()));
    // A chain with no recorded end that runs to the end of the input may go on.
    let may_go_on = !records && t.check == (Check::DamagedFrom { intact: c.len });
    assert!((whole(&t) || may_go_on) && t.len == c.len, "{}: {:?} when cut after its end", f.name(), (t.len, t.check));
    // A line break after a closing brace or `%%EOF` is optional.
    if records && exact.len() >= 2 && !exact.ends_with(b"\n") && !exact.ends_with(b"\r") {
        let short = &exact[..exact.len() - 1];
        if let Some(t) = carve_at_0(f, short) {
            assert!(!(whole(&t) && t.len == short.len() as u64), "{}: whole one byte short", f.name());
        }
    }
}

fn check_full(data: &[u8]) {
    let src = MemSource::new(data.to_vec());
    let space = SearchSpace::whole(data.len() as u64);
    let run = || foundling_carve::carve(&src, &space, CarveOptions::default(), &mut |_| ControlFlow::Continue(()));
    let found = run();
    for f in &found {
        let total: u64 = f.extents.iter().map(|e| e.len).sum();
        assert_eq!(total, f.carved.len, "{}", f.format);
        assert!(f.extents.iter().all(|e| e.offset + e.len <= data.len() as u64), "{}", f.format);
    }
    assert_eq!(run(), found);
}

#[test]
fn fuzzer_findings_stay_fixed() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fuzzed");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let path = e.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let data = std::fs::read(&path).unwrap();
        if name.starts_with("full-") {
            check_full(&data);
        } else {
            // The longest format name the file name starts with (some have
            // dashes: `iso-bmff`, `mpeg-ts`).
            let f = formats::all()
                .iter()
                .filter(|f| name.starts_with(&format!("{}-", f.name())))
                .max_by_key(|f| f.name().len())
                .unwrap_or_else(|| panic!("{name}: no format"));
            check_one(*f, &data);
        }
        n += 1;
    }
    assert!(n > 0);
}
