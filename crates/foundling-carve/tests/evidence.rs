//! Independent originals, physical layouts, and negative controls.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use foundling_block::{BlockSource, MemSource, sim::FaultySource};
use foundling_carve::{CarveOptions, CarvedFile, Check, SearchSpace, carve, format_for_name, recording_tail};
use foundling_testkit::{pattern, samples};
use std::ops::ControlFlow;

fn scan(bytes: &[u8]) -> Vec<CarvedFile> {
    let src = MemSource::new(bytes.to_vec());
    carve(&src, &SearchSpace::whole(src.len()), CarveOptions::default(), &mut |_| ControlFlow::Continue(()))
}
fn read(disk: &[u8], file: &CarvedFile) -> Vec<u8> {
    file.extents.iter().flat_map(|x| &disk[x.offset as usize..x.end() as usize]).copied().collect()
}

#[test]
fn independent_pdfs_with_equal_xrefs_and_incremental_revisions() {
    let a = samples::pdf(1, 4000);
    let b = samples::pdf(2, 4000);
    let xref = a.windows(5).position(|w| w == b"xref\n").unwrap();
    assert_eq!(b.windows(5).position(|w| w == b"xref\n"), Some(xref));
    let mut disk = a.clone();
    disk.resize(a.len().next_multiple_of(512) + 4096, 0);
    disk.extend(&b);
    let found = scan(&disk);
    let pdfs: Vec<_> = found.iter().filter(|f| f.format == "pdf").map(|f| read(&disk, f)).collect();
    assert_eq!(pdfs, vec![a.clone(), b]);
    let mut updated = a.clone();
    updated.extend_from_slice(
        format!("xref\n0 1\n0000000000 65535 f \ntrailer << /Size 6 /Prev {xref} >>\nstartxref\n{}\n%%EOF\n", a.len())
            .as_bytes(),
    );
    assert_eq!(read(&updated, &scan(&updated)[0]), updated);
    let mut unrelated = a.clone();
    unrelated.extend_from_slice(
        format!("xref\n0 1\n0000000000 65535 f \ntrailer << /Size 6 /Prev 1 >>\nstartxref\n{}\n%%EOF\n", a.len())
            .as_bytes(),
    );
    assert_eq!(read(&unrelated, &scan(&unrelated)[0]), a);
}

#[test]
fn a_split_archive_can_wrap_a_complete_document() {
    let inner = samples::pdf(9, 4096);
    let outer = samples::zip(&[("photo", pattern::bytes(44, 22000))]);
    let mut disk = outer[..4096].to_vec();
    disk.extend(&inner);
    disk.resize(disk.len().next_multiple_of(512), 0);
    disk.extend(&outer[4096..]);
    let found = scan(&disk);
    assert!(found.iter().any(|f| f.fragments == 2 && f.carved.check == Check::Verified && read(&disk, f) == outer));
    assert!(found.iter().any(|f| f.offset == 4096 && read(&disk, f) == inner));
    // In an intact container an embedded header must not create a cut.
    let mut embedded = samples::pdf(3, 10000);
    embedded[512..512 + inner.len()].copy_from_slice(&inner);
    let intact = scan(&embedded);
    assert_eq!(intact.len(), 1);
    assert_eq!(read(&embedded, &intact[0]), embedded);
}

#[test]
fn a_checked_tail_before_the_header_can_wrap_but_corruption_cannot() {
    let archive = samples::zip(&[("notes.txt", pattern::bytes(345, 31_500))]);
    let split = 512 * 21;
    let mut disk = vec![0; 1024];
    disk.extend(&archive[split..]);
    disk.resize(disk.len().next_multiple_of(512), 0);
    let header = disk.len() as u64;
    disk.extend(&archive[..split]);
    disk.extend_from_slice(&[0; 512]);
    let found = scan(&disk);
    assert!(found.iter().any(|f| f.offset == header && f.fragments == 2 && read(&disk, f) == archive));
    disk[1374] ^= 1;
    assert!(!scan(&disk).iter().any(|f| f.offset == header && f.carved.check == Check::Verified));
}

#[test]
fn a_substituted_sector_is_damage_even_when_the_original_was_zero() {
    let mut archive = samples::wav(1, 8192);
    archive[1024..1536].fill(0);
    let src = FaultySource::new(MemSource::new(archive), vec![1024..1536]);
    let files =
        carve(&src, &SearchSpace::whole(src.len()), CarveOptions::default(), &mut |_| ControlFlow::Continue(()));
    assert!(files.iter().any(|f| f.offset == 0 && f.carved.check == Check::DamagedFrom { intact: 1024 }));
}

#[test]
fn markerless_jpeg_in_three_runs_requires_all_the_original_bytes() {
    let photo = samples::jpeg_without_restarts(33, 480, 320);
    assert!(!photo.windows(2).any(|s| s == [255, 221]));
    let mut disk = vec![0x87; 512 << 10];
    disk[..16384].copy_from_slice(&photo[..16384]);
    disk[65536..86016].copy_from_slice(&photo[16384..36864]);
    disk[131072..131072 + photo.len() - 36864].copy_from_slice(&photo[36864..]);
    let found = scan(&disk);
    assert!(found.iter().any(|f| f.fragments == 3 && f.carved.check == Check::Verified && read(&disk, f) == photo));
    disk[65536..86016].fill(0);
    assert!(!scan(&disk).iter().any(|f| f.offset == 0 && f.carved.check == Check::Verified));
}

#[test]
fn preallocated_video_slot_only_returns_the_older_clip_inside_it() {
    let active = samples::bmff_movie(9, b"isom", 8000);
    let old = samples::bmff_movie(10, b"isom", 16000);
    let mut disk = active.clone();
    disk.resize(disk.len().next_multiple_of(512) + 512, 0);
    disk.extend(&old);
    let end = disk.len() as u64;
    disk.resize(disk.len().next_multiple_of(512), 0);
    disk.extend(&old);
    let src = MemSource::new(disk.clone());
    for valid in [active.len() as u64, end] {
        let mut files = Vec::new();
        let mut budget = 1 << 20;
        let _ = recording_tail(
            &src,
            &SearchSpace::whole(end),
            format_for_name("slot.mp4").unwrap(),
            valid,
            &mut budget,
            &mut files,
            &mut || ControlFlow::Continue(()),
        );
        assert_eq!(files.len(), 1);
        assert_eq!(read(&disk, &files[0]), old);
    }
}
