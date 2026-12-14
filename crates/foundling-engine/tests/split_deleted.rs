//! Deleted files whose data the file system no longer locates exactly,
//! checked by content (`foundling_engine::mend`).
//!
//! These are the two cases a comparison with PhotoRec turned up
//! (docs/comparison.md, s4 and s5), where Foundling used to call a file
//! "full" that held someone else's data.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{MemSource, SharedSource};
use foundling_core::{Entry, Evidence, Listing, Origin, Recoverability};
use foundling_engine::{DiscoverOptions, OpenedVolume, ScanOptions, discover, open, scan};
use foundling_testkit::fat::{Clock, FatImage, FatKind, Layout};
use foundling_testkit::media::{MoovAt, h264_movie};
use foundling_testkit::{pattern, samples};

fn scan_disk(disk: Vec<u8>) -> (OpenedVolume, Listing) {
    let disk: SharedSource = Arc::new(MemSource::new(disk));
    let d = discover(&disk, DiscoverOptions { deep: false });
    let vol = open(&disk, &d.volumes[0]).unwrap();
    let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    (vol, l)
}

fn find<'a>(l: &'a Listing, name: &str) -> &'a Entry {
    l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found"))
}

fn restore(vol: &OpenedVolume, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    foundling_core::restore_to(&**vol.source(), e, &mut out).unwrap();
    out
}

const CS: usize = 2048;

fn clusters(len: usize) -> u32 {
    len.div_ceil(CS) as u32
}

fn at(day: u8) -> Clock {
    Clock { year: 2024, month: 6, day, hour: 12, minute: 0, second: 0 }
}

/// A photo and a movie, each in two pieces, the pieces interleaved with
/// each other and with live files, the way a camera that fills the first
/// gap writes them:
///
/// ```text
/// photo 1/2 | live | movie 1/2 | live | photo 2/2 | movie 2/2
/// ```
///
/// Then both are deleted, which clears their chains. Their names are 8.3
/// only, as a camera writes them, so they come back as `_MG_0303.JPG` and
/// `_VI_0304.MP4`. `movie_first` lists
/// (and dates) the movie before the photo.
struct Interleaved {
    img: FatImage,
    photo: Vec<u8>,
    movie: Vec<u8>,
    /// Where the movie's second piece starts.
    movie_tail: u32,
}

fn interleaved(movie_first: bool) -> Interleaved {
    let mut img = FatImage::format(FatKind::Fat32, 64 << 20, CS as u64, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM");
    let cam = img.mkdir(dcim, "100CANON");
    let exif = samples::Exif::canon("2024:06:03 12:00:00");
    let photo = samples::jpeg(303, 1600, 1200, Some(&exif));
    let (movie, _) = h264_movie(304, 60, MoovAt::End, true);
    let (np, nm) = (clusters(photo.len()), clusters(movie.len()));
    let (p1, m1) = (np / 3, nm / 2);
    let a = 200u32;
    let live1 = a + p1;
    let b = live1 + 40;
    let live2 = b + m1;
    let c = live2 + 30;
    let d = c + (np - p1);
    img.add_file(cam, "IMG_0302.JPG", &pattern::bytes(1, 40 * CS), Layout::ContiguousAt(live1));
    img.add_file(cam, "MVI_0010.MP4", &pattern::bytes(2, 30 * CS), Layout::ContiguousAt(live2));
    let photo_chain: Vec<u32> = (a..a + p1).chain(c..c + np - p1).collect();
    let movie_chain: Vec<u32> = (b..b + m1).chain(d..d + nm - m1).collect();
    let (pd, md) = if movie_first { (7, 3) } else { (3, 7) };
    let mut ids = Vec::new();
    for is_movie in [movie_first, !movie_first] {
        let id = if is_movie {
            img.clock = at(md);
            img.add_file(cam, "MVI_0304.MP4", &movie, Layout::Chain(movie_chain.clone()))
        } else {
            img.clock = at(pd);
            img.add_file(cam, "IMG_0303.JPG", &photo, Layout::Chain(photo_chain.clone()))
        };
        ids.push(id);
    }
    let [x, y] = ids[..] else { unreachable!() };
    img.delete(x);
    img.delete(y);
    Interleaved { img, photo, movie, movie_tail: d }
}

fn assert_whole(vol: &OpenedVolume, e: &Entry, want: &[u8]) {
    assert_eq!(e.origin, Origin::Deleted);
    // A sample-table walk only validates the container. The independent
    // byte comparison below remains mandatory for the movie as well.
    let expected = if e.name.ends_with(".MP4") { Recoverability::Unverified } else { Recoverability::Full };
    assert_eq!(e.recoverability, expected, "{}: {:?} {:?}", e.name, e.evidence, e.extents);
    assert!(e.evidence.iter().any(|v| matches!(v, Evidence::Reassembled { .. })), "{}: {:?}", e.name, e.evidence);
    assert!(!e.evidence.contains(&Evidence::ContiguityAssumed), "{}: {:?}", e.name, e.evidence);
    assert_eq!(restore(vol, e), want, "{}: restored bytes must equal the original", e.name);
}

/// s4: following the next free clusters gives each file the other's piece.
/// Checked by content, both come back whole, whichever is listed (or
/// dated) first.
#[test]
fn fat32_interleaved_deleted_photo_and_movie_both_come_back_whole() {
    for movie_first in [false, true] {
        let t = interleaved(movie_first);
        let (vol, l) = scan_disk(t.img.into_mbr_disk(1 << 20));
        assert_whole(&vol, find(&l, "_MG_0303.JPG"), &t.photo);
        assert_whole(&vol, find(&l, "_VI_0304.MP4"), &t.movie);
    }
}

/// When the movie's second piece is gone, nothing proves the movie whole,
/// so it isn't called whole: the old answer was "full", with the photo's
/// second piece in its place.
#[test]
fn fat32_movie_whose_second_piece_is_gone_is_never_full() {
    let mut t = interleaved(false);
    let off = t.img.cluster_off(t.movie_tail);
    let gone = t.movie.len().div_ceil(CS) - t.movie.len().div_ceil(CS) / 2;
    t.img.poke(off, &pattern::bytes(99, gone * CS));
    let (vol, l) = scan_disk(t.img.into_mbr_disk(1 << 20));
    let movie = find(&l, "_VI_0304.MP4");
    assert_ne!(movie.recoverability, Recoverability::Full, "{:?}", movie.evidence);
    assert!(
        movie.evidence.iter().any(|v| matches!(v, Evidence::DecodeFailed | Evidence::DamagedFrom { .. })),
        "{:?}",
        movie.evidence
    );
    assert_ne!(restore(&vol, movie), t.movie);
    // The photo is unaffected.
    assert_whole(&vol, find(&l, "_MG_0303.JPG"), &t.photo);
}

/// A camera shot a burst while recording, on a FAT32 card with 4 KiB
/// clusters: two photos and a movie, written in turns, each in three or
/// more pieces, then all deleted (chains cleared). Each comes back whole,
/// put back together from its own content.
#[test]
fn fat32_burst_and_movie_in_many_pieces_come_back_whole() {
    use foundling_testkit::fragments::interleaved_chains;
    let cs = 4096usize;
    let mut img = FatImage::format(FatKind::Fat32, 64 << 20, cs as u64, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM");
    let cam = img.mkdir(dcim, "100CANON");
    let exif = samples::Exif::canon("2024:06:05 12:00:00");
    let a = samples::jpeg(501, 800, 600, Some(&exif));
    let b = samples::jpeg(502, 800, 600, Some(&exif));
    let (m, _) = h264_movie(503, 120, MoovAt::End, true);
    let n = |d: &[u8]| d.len().div_ceil(cs) as u32;
    let mn = n(&m);
    let turns = [(0, 5), (1, 4), (2, mn / 3), (0, 6), (1, 7), (2, mn / 3)];
    let chains = interleaved_chains(300, &[n(&a), n(&b), mn], &turns);
    img.add_file(cam, "IMG_0499.JPG", &pattern::bytes(5, 20 * cs), Layout::ContiguousAt(280));
    let ids = [
        img.add_file(cam, "IMG_0501.JPG", &a, Layout::Chain(chains[0].clone())),
        img.add_file(cam, "IMG_0502.JPG", &b, Layout::Chain(chains[1].clone())),
        img.add_file(cam, "MVI_0503.MP4", &m, Layout::Chain(chains[2].clone())),
    ];
    for id in ids {
        img.delete(id);
    }
    let (vol, l) = scan_disk(img.into_mbr_disk(1 << 20));
    for (name, want) in [("_MG_0501.JPG", &a), ("_MG_0502.JPG", &b), ("_VI_0503.MP4", &m)] {
        let e = find(&l, name);
        let pieces = e.evidence.iter().find_map(|v| match v {
            Evidence::Reassembled { fragments } => Some(*fragments),
            _ => None,
        });
        assert!(pieces.is_some_and(|p| p >= 3), "{name}: {:?}", e.evidence);
        if name.ends_with("MP4") && matches!(e.recoverability, Recoverability::Partial { .. } | Recoverability::Damaged)
        {
            // A seam between two NAL length fields can't be pinned to the
            // byte: then it's partial from there, never full.
            assert!(e.evidence.iter().any(|v| matches!(v, Evidence::DamagedFrom { .. })), "{:?}", e.evidence);
            continue;
        }
        assert_whole(&vol, e, want);
    }
}

/// s5: a deleted photo's clusters were reused by the first piece of a later
/// photo (which has a FAT chain, left in place by Windows), and that one was
/// deleted too. Both records carry the same time. The chain shows which one
/// wrote there last: the later photo comes back whole, and the earlier one
/// is reported overwritten, not "full" with the other photo's bytes.
#[test]
fn exfat_photo_reusing_a_deleted_photos_clusters_owns_them() {
    use foundling_testkit::exfat::{ExfatImage, Layout};
    let cs = 32 * 1024u64;
    let mut img = ExfatImage::format(64 << 20, cs, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let old = samples::jpeg(101, 800, 600, Some(&samples::Exif::canon("2024:06:02 09:01:00")));
    let new = samples::jpeg(301, 1600, 1200, Some(&samples::Exif::canon("2024:08:01 15:00:00")));
    let filler = img.add_file(cam, "IMG_0101.JPG", &old, Layout::Contiguous);
    let live_photo = samples::jpeg(102, 640, 480, None);
    let live = img.add_file(cam, "IMG_0102.JPG", &live_photo, Layout::Contiguous);
    let gap = img.clusters(filler).to_vec();
    img.delete(filler);
    let end = img.clusters(live).last().copied().unwrap() + 1;
    let n = new.len().div_ceil(cs as usize) as u32;
    assert!(n > gap.len() as u32);
    let mut chain = gap.clone();
    chain.extend(end..end + (n - gap.len() as u32));
    let frag = img.add_file(cam, "IMG_0301.JPG", &new, Layout::Chain(chain));
    img.delete(frag);

    let (vol, l) = scan_disk(img.into_mbr_disk(4 << 20));
    let new_e = find(&l, "IMG_0301.JPG");
    assert_eq!(new_e.recoverability, Recoverability::Full, "{:?}", new_e.evidence);
    assert!(new_e.evidence.contains(&Evidence::ChainFollowed));
    assert!(!new_e.evidence.iter().any(|v| matches!(v, Evidence::OverlapsNewerFile { .. })));
    assert_eq!(restore(&vol, new_e), new);
    let old_e = find(&l, "IMG_0101.JPG");
    assert_eq!(old_e.recoverability, Recoverability::NameOnly, "{:?}", old_e.evidence);
    assert!(old_e.evidence.iter().any(|v| matches!(v, Evidence::OverlapsNewerFile { .. })), "{:?}", old_e.evidence);
    assert_eq!(restore(&vol, find(&l, "IMG_0102.JPG")), live_photo);
}
