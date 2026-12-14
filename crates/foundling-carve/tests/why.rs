//! The log says why carving turned candidates down, summed up per format
//! and reason, and what it kept damaged.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, SearchSpace, carve};
use foundling_testkit::{logcap, samples};

#[test]
fn the_log_sums_up_what_was_dropped_and_why() {
    logcap::install();
    let mut disk = vec![0u8; 1 << 20];
    // A PNG whose first chunk fails its CRC: dropped.
    let mut bad_crc = samples::png(1, 16, 16);
    bad_crc[29] ^= 0xFF;
    disk[0..bad_crc.len()].copy_from_slice(&bad_crc);
    // A PNG cut off after its first chunk: kept, damaged.
    let png = samples::png(2, 16, 16);
    disk[64 << 10..(64 << 10) + 33].copy_from_slice(&png[..33]);
    // A RIFF that claims to be 2 bytes long: too small, dropped.
    disk[128 << 10..(128 << 10) + 12].copy_from_slice(b"RIFF\x02\0\0\0WAVE");
    // Two of those, to see the count.
    disk[192 << 10..(192 << 10) + 12].copy_from_slice(b"RIFF\x02\0\0\0WAVE");
    // A good photo.
    let jpg = samples::jpeg(3, 64, 48, None);
    disk[256 << 10..(256 << 10) + jpg.len()].copy_from_slice(&jpg);

    let src = MemSource::new(disk);
    let found = carve(&src, &SearchSpace::whole(1 << 20), CarveOptions::default(), &mut |_| ControlFlow::Continue(()));
    assert!(found.iter().any(|f| f.format == "jpeg"), "{found:#?}");

    let dropped = logcap::matching(&["INFO", "carving: candidates dropped: "]);
    assert!(
        dropped.iter().any(|l| l.contains("riff too small ×2") && l.contains("png checksum failed ×1")),
        "{:#?}",
        logcap::lines()
    );
    let damaged = logcap::matching(&["INFO", "carving: files kept, but damaged: "]);
    assert!(damaged.iter().any(|l| l.contains("png truncated ×1")), "{:#?}", logcap::lines());
    // One line per drop, but only at trace.
    let each = logcap::matching(&["TRACE", "carving: candidates dropped: riff too small: at "]);
    assert_eq!(each.len(), 2, "{each:#?}");
    // The summary at info names no file and no offset.
    assert!(dropped.iter().all(|l| !l.contains(" at ")), "{dropped:#?}");
}
