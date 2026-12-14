#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::sim::FaultySource;
use foundling_block::{BlockSource, BlockState, FileSource, MappedImage, MemSource, ReadError, SectorMap};
use foundling_image::{ImageError, ImageOptions, default_map_path, image};

fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// 8 MiB: data, then 4 MiB of zeros (trimmed), then data.
fn disk() -> Vec<u8> {
    let mut d = noise(8 << 20, 7);
    d[2 << 20..6 << 20].fill(0);
    d
}

fn go(_: foundling_image::ImageProgress) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

#[test]
fn copies_exactly_and_leaves_blank_areas_sparse() {
    // Small gaps can be allocated by the filesystem when the two ends
    // are written. Keep the same four MiB of data and the same allocation
    // ceiling, but exercise a gap big enough to remain sparse on APFS.
    let mut data = disk();
    data.splice(2 << 20..2 << 20, std::iter::repeat_n(0, 24 << 20));
    let src = MemSource::new(data.clone());
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("card.img");
    let map = default_map_path(&img);
    let r = image(&src, &img, &map, ImageOptions::default(), &mut go).unwrap();
    assert!(r.is_complete() && !r.cancelled);
    assert_eq!(r.finished, data.len() as u64);
    assert_eq!(r.written, 4 << 20, "blank chunks aren't written");
    assert_eq!(std::fs::read(&img).unwrap(), data);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let allocated = std::fs::metadata(&img).unwrap().blocks() * 512;
        assert!(allocated < 6 << 20, "image should be sparse, {allocated} bytes allocated");
    }
    let m = SectorMap::parse(&std::fs::read_to_string(&map).unwrap(), data.len() as u64).unwrap();
    assert_eq!(m.bytes_in(BlockState::Finished), data.len() as u64);
}

#[test]
fn bad_sectors_are_mapped_exactly_and_never_passed_off_as_data() {
    let data = disk();
    let bad = vec![1_000_448..1_001_472, 7_000_064..7_000_576];
    let src = FaultySource::new(MemSource::new(data.clone()), bad.clone());
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("card.img");
    let map = default_map_path(&img);
    let r = image(&src, &img, &map, ImageOptions::default(), &mut go).unwrap();
    assert_eq!(r.bad, 1024 + 512);
    assert!(r.is_complete());

    let m = SectorMap::parse(&std::fs::read_to_string(&map).unwrap(), data.len() as u64).unwrap();
    for b in &bad {
        assert_eq!(m.state_at(b.start), Some(BlockState::BadSector));
        assert_eq!(m.state_at(b.end), Some(BlockState::Finished));
        assert_eq!(m.state_at(b.start - 1), Some(BlockState::Finished));
    }
    // Every good byte made it, including the rest of each failed 1 MiB chunk.
    let copy = std::fs::read(&img).unwrap();
    for (i, (a, b)) in copy.iter().zip(&data).enumerate() {
        if !bad.iter().any(|r| r.contains(&(i as u64))) {
            assert_eq!(a, b, "byte {i}");
        }
    }
    // Scanning the image with its map reports the bad sectors, not zeros.
    let mapped = MappedImage::new(Arc::new(FileSource::open(&img).unwrap()), m);
    let mut buf = [0u8; 512];
    assert!(matches!(mapped.read_at(1_000_448, &mut buf), Err(ReadError::BadSector { .. })));
    assert!(mapped.read_at(1_001_472, &mut buf).is_ok());
}

#[test]
fn interrupted_copy_resumes_where_it_stopped() {
    let data = disk();
    let src = FaultySource::new(MemSource::new(data.clone()), vec![5_000_192..5_000_704]);
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("card.img");
    let map = default_map_path(&img);
    let mut calls = 0;
    let r = image(&src, &img, &map, ImageOptions::default(), &mut |_| {
        calls += 1;
        if calls == 3 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    })
    .unwrap();
    assert!(r.cancelled && !r.is_complete());
    assert_eq!(r.finished, 3 << 20);

    let mut reads_again = 0;
    let r = image(&src, &img, &map, ImageOptions::default(), &mut |_| {
        reads_again += 1;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert!(r.is_complete());
    assert_eq!(r.bad, 512);
    assert!(reads_again < 8 + 2048, "the first 3 MiB are not read again");
    let copy = std::fs::read(&img).unwrap();
    assert_eq!(copy[..5_000_192], data[..5_000_192]);
    assert_eq!(copy[5_000_704..], data[5_000_704..]);
}

#[test]
fn copy_only_leaves_failed_chunks_for_later() {
    let data = disk();
    let src = FaultySource::new(MemSource::new(data), vec![1_000_448..1_000_960]);
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("card.img");
    let map = default_map_path(&img);
    let r = image(&src, &img, &map, ImageOptions { scrape: false, ..ImageOptions::default() }, &mut go).unwrap();
    assert_eq!(r.pending, 1 << 20, "the whole failed chunk waits for scraping");
    let text = std::fs::read_to_string(&map).unwrap();
    assert!(text.lines().any(|l| l.ends_with('*')), "{text}");
    // A later run with scraping finishes the job.
    let r = image(&src, &img, &map, ImageOptions::default(), &mut go).unwrap();
    assert!(r.is_complete());
    assert_eq!(r.bad, 512);
}

#[test]
fn refuses_an_existing_file_without_a_map() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("precious.img");
    std::fs::write(&img, b"someone's data").unwrap();
    let src = MemSource::new(disk());
    let e = image(&src, &img, &default_map_path(&img), ImageOptions::default(), &mut go).unwrap_err();
    assert!(matches!(e, ImageError::ExistsWithoutMap { .. }), "{e}");
    assert_eq!(std::fs::read(&img).unwrap(), b"someone's data");
}
