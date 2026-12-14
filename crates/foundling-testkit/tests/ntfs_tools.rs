//! Check the NTFS image builder against the real ntfs-3g tools: `ntfsinfo`
//! must open its volumes, `ntfscat` must read its files by record number
//! and `ntfsundelete` must find and recover its deleted files. Skipped when
//! the tools aren't installed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_testkit::ntfs::{FileOptions, FormatOptions, Layout, NameKind, NtfsImage, Piece};
use foundling_testkit::{find_tool, pattern};

struct Written {
    dir: tempfile::TempDir,
    path: PathBuf,
}

fn write(img: &NtfsImage) -> Written {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.img");
    std::fs::write(&path, img.bytes()).unwrap();
    Written { dir, path }
}

fn run(tool: &Path, args: &[&str], img: &Path) -> (bool, Vec<u8>, String) {
    let out = Command::new(tool).args(args).arg(img).output().unwrap();
    (out.status.success(), out.stdout, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// `ntfscat -i <record>`: the file's contents as ntfs-3g reads them.
fn ntfscat(w: &Written, record: u64) -> Option<Vec<u8>> {
    let tool = find_tool("ntfscat")?;
    let out = Command::new(tool).arg("-i").arg(record.to_string()).arg(&w.path).output().unwrap();
    assert!(out.status.success(), "ntfscat -i {record} failed: {}", String::from_utf8_lossy(&out.stderr));
    Some(out.stdout)
}

#[test]
fn ntfsinfo_opens_fresh_and_populated_volumes() {
    let Some(info) = find_tool("ntfsinfo") else {
        eprintln!("ntfsinfo not installed; skipping");
        return;
    };
    for cs in [512u64, 4096, 16384] {
        let mut img = NtfsImage::format(16 << 20, cs, "BUILDER");
        let d = img.mkdir(img.root(), "Docs");
        img.add_file(d, "a.txt", b"hello", Layout::Resident);
        img.add_file(d, "b.bin", &pattern::bytes(1, 50_000), Layout::Contiguous);
        let w = write(&img);
        let (ok, out, err) = run(&info, &["-m"], &w.path);
        let text = String::from_utf8_lossy(&out);
        assert!(ok, "ntfsinfo rejected a {cs}-byte-cluster volume:\n{text}\n{err}");
        assert!(text.contains("Volume Name: BUILDER"), "{text}");
        assert!(text.contains(&format!("Cluster Size: {cs}")), "{text}");
        assert!(text.contains("Volume Version: 3.1"), "{text}");
    }
}

#[test]
fn ntfscat_reads_every_layout() {
    if find_tool("ntfscat").is_none() {
        eprintln!("ntfscat not installed; skipping");
        return;
    }
    let mut img = NtfsImage::format_with(16 << 20, 4096, "LAYOUTS", FormatOptions { fragmented_mft: true });
    let small = b"resident data, crossing nothing".to_vec();
    // Long enough that the value crosses the record's first 512-byte block,
    // so the update sequence has to be undone inside it.
    let edge = pattern::bytes(2, 600);
    let contiguous = pattern::fake_jpeg(3, 70_000);
    let fragmented = pattern::bytes(4, 5 * 4096 + 17);
    let listed = pattern::bytes(5, 6 * 4096);
    let base = img.cluster_count() / 2 + 100;
    let mut files = vec![
        (img.add_file(img.root(), "small.txt", &small, Layout::Resident), small),
        (img.add_file(img.root(), "edge.bin", &edge, Layout::Resident), edge),
        (img.add_file(img.root(), "photo.jpg", &contiguous, Layout::Contiguous), contiguous),
    ];
    let frag = img.add_file(
        img.root(),
        "fragmented.bin",
        &fragmented,
        Layout::Pieces(vec![
            Piece::At { lcn: base + 40, clusters: 2 },
            Piece::At { lcn: base, clusters: 3 },
            Piece::At { lcn: base + 300, clusters: 1 },
        ]),
    );
    files.push((frag, fragmented));
    let opts = FileOptions {
        attribute_list: true,
        name_kind: NameKind::Win32WithDos("LISTED~1.BIN"),
        ..FileOptions::default()
    };
    let pieces = vec![Piece::At { lcn: base + 500, clusters: 3 }, Piece::At { lcn: base + 450, clusters: 3 }];
    let l = img.add_file_with(img.root(), "listed with a long name.bin", &listed, Layout::Pieces(pieces), opts);
    assert_eq!(img.extension_records(l).len(), 2);
    files.push((l, listed));
    // Enough records to need the second piece of the fragmented MFT zone.
    for i in 0..80 {
        let n = img.add_file(img.root(), &format!("filler{i}.txt"), format!("filler {i}").as_bytes(), Layout::Resident);
        if i == 79 {
            files.push((n, b"filler 79".to_vec()));
        }
    }
    let w = write(&img);
    for (node, data) in &files {
        let rec = img.record_number(*node);
        assert_eq!(ntfscat(&w, rec).as_deref(), Some(&data[..]), "record {rec}");
    }
}

#[test]
fn ntfsundelete_finds_deleted_files() {
    let Some(tool) = find_tool("ntfsundelete") else {
        eprintln!("ntfsundelete not installed; skipping");
        return;
    };
    let mut img = NtfsImage::format(16 << 20, 4096, "UNDEL");
    let data = pattern::fake_jpeg(9, 40_000);
    let f = img.add_file(img.root(), "deleted photo.jpg", &data, Layout::Contiguous);
    img.delete(f);
    let w = write(&img);
    let (ok, out, err) = run(&tool, &[], &w.path);
    let text = String::from_utf8_lossy(&out);
    assert!(ok, "{text}\n{err}");
    assert!(text.contains("deleted photo.jpg"), "{text}");
    let rec = img.record_number(f).to_string();
    let out_dir = w.dir.path().join("out");
    std::fs::create_dir(&out_dir).unwrap();
    let (ok, _, err) = run(&tool, &["-u", "-f", "-i", &rec, "-o", "got", "-d", out_dir.to_str().unwrap()], &w.path);
    assert!(ok, "{err}");
    let got = std::fs::read(out_dir.join("got")).unwrap();
    assert_eq!(&got[..data.len()], &data[..]);
}

#[test]
fn ntfscat_reads_compressed_files() {
    if find_tool("ntfscat").is_none() {
        eprintln!("ntfscat not installed; skipping");
        return;
    }
    let mut img = NtfsImage::format(16 << 20, 4096, "PACKED");
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let text = "the quick brown fox jumps over the lazy dog. ".repeat(4000);
    let noise = pattern::bytes(30, 100_000);
    // A compressible unit, a unit of zeros (a hole), a unit of noise
    // (stored as is), then a short compressible tail.
    let mut mixed = text.as_bytes()[..65_536].to_vec();
    mixed.extend(vec![0u8; 65_536]);
    mixed.extend(pattern::bytes(31, 65_536));
    mixed.extend(&text.as_bytes()[..5000]);
    let files: Vec<(u64, Vec<u8>)> = [("text.txt", text.into_bytes()), ("noise.bin", noise), ("mixed.bin", mixed)]
        .into_iter()
        .map(|(name, data)| {
            let n = img.add_file_with(img.root(), name, &data, Layout::Contiguous, comp.clone());
            (img.record_number(n), data)
        })
        .collect();
    let w = write(&img);
    for (record, data) in &files {
        let got = ntfscat(&w, *record).unwrap();
        assert!(got == *data, "ntfscat disagrees about record {record} ({} vs {} bytes)", got.len(), data.len());
    }
}
