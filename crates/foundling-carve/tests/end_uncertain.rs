//! Streams with no end marker: whole only when nothing could have cut
//! them where they stop; otherwise "end uncertain", never whole.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;

use foundling_block::MemSource;
use foundling_carve::{CarveOptions, CarvedFile, Check, SearchSpace, append_to_listing, carve};
use foundling_core::{Evidence, Listing, Recoverability};
use foundling_testkit::{carving, media, pattern};

/// Carve `file` put at 64 KiB on a disk of zeros, with `after` right
/// after it.
fn found(file: &[u8], after: &[u8]) -> CarvedFile {
    let at = 64 << 10;
    let mut disk = vec![0u8; 4 << 20];
    disk[at..at + file.len()].copy_from_slice(file);
    disk[at + file.len()..at + file.len() + after.len()].copy_from_slice(after);
    let src = MemSource::new(disk.clone());
    let all =
        carve(
            &src,
            &SearchSpace::whole(disk.len() as u64),
            CarveOptions::default(),
            &mut |_| ControlFlow::Continue(()),
        );
    all.into_iter().find(|f| f.offset == at as u64).expect("found")
}

fn listed(f: &CarvedFile) -> (Recoverability, bool) {
    let mut listing = Listing::default();
    let ids = append_to_listing(&mut listing, std::slice::from_ref(f));
    let e = listing.get(ids[0]).unwrap();
    (e.recoverability, e.evidence.contains(&Evidence::EndUncertain))
}

/// Cut `chain` (frames from `frames`) at the first frame end past its
/// middle that is exactly on a block boundary (`on_boundary`) or over 64
/// bytes into a block.
fn cut_at_frame(chain: &[u8], frames: &[usize], on_boundary: bool) -> Option<Vec<u8>> {
    let ends: Vec<usize> = frames.windows(2).map(|w| w[1]).chain([chain.len()]).collect();
    let pick = ends
        .iter()
        .copied()
        .filter(|&e| e > chain.len() / 2)
        .find(|&e| (e % 512 == 0) == on_boundary && (on_boundary || e % 512 > 64))?;
    Some(chain[..pick].to_vec())
}

#[test]
fn audio_streams_that_stop_on_a_block_boundary_are_end_uncertain() {
    for (name, chain, starts) in [
        ("aac", carving::adts(1, 400), adts_frames as fn(&[u8]) -> Vec<usize>),
        ("amr", carving::amr(2, 600), amr_frames),
    ] {
        let starts = starts(&chain);
        // Stopping inside a block, with nothing after it: whole.
        let mid = cut_at_frame(&chain, &starts, false).expect("a frame ending mid-block");
        let f = found(&mid, &[]);
        assert!(matches!(f.carved.check, Check::StructureOk), "{name}: {:?}", f.carved);
        assert!(!f.carved.end_uncertain, "{name}: mid-block");
        assert_eq!(listed(&f), (Recoverability::Unverified, false), "{name}");
        // A last frame that crosses a block boundary, followed by noise:
        // the end is uncertain.
        let mut noise = pattern::bytes(3, 4096);
        noise[0] = 0; // not a frame header
        let (_, next) = starts
            .windows(2)
            .map(|w| (w[0], w[1]))
            .find(|&(s, n)| s > chain.len() / 2 && n / 512 > s / 512 && n % 512 != 0)
            .expect("a frame that crosses a block boundary");
        let f = found(&chain[..next], &noise);
        assert!(f.carved.end_uncertain, "{name}: {:?}", f.carved);
        assert_eq!(listed(&f), (Recoverability::Damaged, true), "{name}");
        // Stopping exactly on a block boundary: uncertain too.
        if let Some(edge) = cut_at_frame(&chain, &starts, true) {
            let f = found(&edge, &noise);
            assert!(f.carved.end_uncertain, "{name} on a boundary: {:?}", f.carved);
        }
    }
}

fn adts_frames(d: &[u8]) -> Vec<usize> {
    let mut v = Vec::new();
    let mut p = 0;
    while p + 7 <= d.len() && d[p] == 0xFF && d[p + 1] & 0xF0 == 0xF0 {
        v.push(p);
        let len = (usize::from(d[p + 3] & 3) << 11) | (usize::from(d[p + 4]) << 3) | usize::from(d[p + 5] >> 5);
        p += len;
    }
    v
}

fn amr_frames(d: &[u8]) -> Vec<usize> {
    const NB: [usize; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 0, 0, 0, 0, 0, 0, 1];
    let mut v = Vec::new();
    let mut p = 6;
    while p < d.len() {
        v.push(p);
        let size = NB[usize::from((d[p] >> 3) & 0xF)];
        if size == 0 {
            break;
        }
        p += size;
    }
    v
}

#[test]
fn mp3_with_a_frame_count_is_whole_wherever_it_stops() {
    let song = media::mp3(4, 300, None, true);
    let f = found(&song, &pattern::bytes(5, 4096));
    assert!(!f.carved.end_uncertain, "{:?}", f.carved);
}
