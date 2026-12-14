//! Deleted files whose data had to be placed by guesswork, checked by their
//! content, and put back together where they were split.
//!
//! When FAT or exFAT loses a deleted file's cluster chain, the reader
//! assumes the data was contiguous from the first cluster
//! ([`Evidence::ContiguityAssumed`]), skipping clusters live files hold. For
//! a file that was fragmented, that comes back wrong past the first piece:
//! often it runs into *another deleted file's* piece, which looks just as
//! free. And when two deleted records claim the same clusters, only one of
//! them can own the data there.
//!
//! So nothing placed that way, or contested that way, is called whole
//! until its content says so. Each such file whose type has a structure
//! that can be checked (photos, movies, songs, documents: see
//! [`foundling_carve::format_for_name`]) is read once and checked as that
//! type. One that doesn't check out is looked for again:
//!
//! 1. **Around the other deleted files.** The data is laid out again from
//!    the first cluster through the free space, now also skipping the files
//!    that checked out (and where every other deleted file starts). Two
//!    deleted files whose pieces interleave come apart this way, once one
//!    of them is known.
//! 2. **In pieces.** A photo's further pieces are looked for the way
//!    carving does ([`foundling_carve::reassemble_jpeg`]), and a movie's
//!    from its own sample tables ([`foundling_carve::repair_movie`]): two
//!    pieces first, then up to [`GapLimits::max_pieces`].
//!
//! A file put back together keeps its name and folder; only its extents
//! change. One that still doesn't check out is reported for what it is:
//! partial (good up to where it goes bad) or damaged, never full.

use std::ops::Range;

use foundling_block::BlockSource;
use foundling_block::diag::Tally;
use foundling_carve::{
    Check, FileCheck, Format, GapLimits, GapStats, Reader, SearchSpace, check_file, format_for_name, reassemble_jpeg,
    repair_movie,
};
use foundling_core::{Entry, EntryKind, Evidence, Extent, Listing, Origin, Recoverability};

use crate::OpenedVolume;

/// What [`check_deleted_files`] did in the gap search.
pub type MendStats = GapStats;

/// How many times the files that don't check out are looked for again.
/// Each round knows more files to skip, so interleaved pieces come apart
/// one file per round at worst. Bounded so a card full of broken files
/// stays quick; the gap search also has its own budget ([`GapLimits`]).
const ROUNDS: usize = 8;

/// What reading a file's bytes as its type said.
enum Verdict {
    /// It holds together, with this check, within the file's size.
    Whole(Check),
    Short(u64),
    /// It doesn't: good up to `intact` bytes if that's known.
    Broken {
        intact: Option<u64>,
        why: &'static str,
    },
    /// Its type allows starts the check doesn't know.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Good(Check),
    Short(u64),
    Broken { intact: Option<u64>, why: &'static str },
    Unknown,
    Mended,
}

struct Todo {
    i: usize,
    format: &'static dyn Format,
    /// Placed by assumption (as opposed to only contested).
    assumed: bool,
    state: State,
}

/// The first `size` bytes of `extents`.
pub(crate) fn take(extents: &[Extent], size: u64) -> Vec<Extent> {
    let mut left = size;
    let mut out = Vec::new();
    for x in extents {
        if left == 0 {
            break;
        }
        let n = x.len.min(left);
        foundling_core::push_extent(&mut out, Extent { offset: x.offset, len: n });
        left -= n;
    }
    out
}

/// Read `size` bytes from `extents` and check them as `f`.
fn verdict(src: &dyn BlockSource, extents: &[Extent], size: u64, f: &dyn Format) -> Verdict {
    let space = SearchSpace::chain(take(extents, size).iter().map(|x| x.offset..x.end()));
    let r = Reader::new(src, &space);
    let checked = check_file(f, &r);
    if let Some(pos) = r.first_missing(extents) {
        return Verdict::Broken { intact: Some(pos), why: "unreadable sectors" };
    }
    match checked {
        FileCheck::Parsed(c) => match c.check {
            Check::Verified | Check::StructureOk if c.len < size => Verdict::Short(c.len),
            Check::Verified | Check::StructureOk if c.len == size && !c.end_uncertain => Verdict::Whole(c.check),
            Check::Verified | Check::StructureOk => Verdict::Broken { intact: None, why: "runs past the file's end" },
            Check::DamagedFrom { intact } => Verdict::Broken { intact: Some(intact), why: "goes bad part-way" },
            Check::DecodeFailed => Verdict::Broken { intact: None, why: "doesn't decode" },
        },
        FileCheck::Rejected(why) => Verdict::Broken { intact: None, why },
        FileCheck::Unknown => Verdict::Unknown,
    }
}

/// Whether `e`'s data was placed by guesswork rather than by a record.
fn placed_by_guess(e: &Entry) -> bool {
    e.evidence.iter().any(|v| {
        matches!(
            v,
            Evidence::ContiguityAssumed
                | Evidence::StartLocationRestored { .. }
                | Evidence::StartLocationUncertain { .. }
        )
    })
}

/// Whether the extents are the file's bytes as they are (not compressed,
/// not sparse, not something Foundling can't decode).
pub(crate) fn plain(e: &Entry) -> bool {
    e.unsupported().is_none()
        && !e.evidence.iter().any(|v| {
            matches!(
                v,
                Evidence::Lznt1 { .. }
                    | Evidence::Decmpfs { .. }
                    | Evidence::SparseHole { .. }
                    | Evidence::Pieces { .. }
            )
        })
}

fn not_live(e: &Entry) -> bool {
    !e.is_dir() && matches!(e.origin, Origin::Deleted | Origin::Orphaned)
}

/// Deleted entries whose extents overlap another deleted entry's.
fn contested(listing: &Listing) -> Vec<bool> {
    let mut spans: Vec<(u64, u64, usize)> = listing
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| not_live(e))
        .flat_map(|(i, e)| e.extents.iter().map(move |x| (x.offset, x.end(), i)))
        .collect();
    spans.sort_unstable();
    let mut out = vec![false; listing.entries.len()];
    let mut reach: Option<(u64, usize)> = None;
    for (start, end, i) in spans {
        if let Some((r, j)) = reach
            && start < r
            && j != i
        {
            out[i] = true;
            out[j] = true;
        }
        if reach.is_none_or(|(r, _)| end > r) {
            reach = Some((end, i));
        }
    }
    out
}

/// What the free space search must leave out for entry `me`: every other
/// file's data, except where that data was only assumed and hasn't been
/// confirmed. Of those, only the first cluster is left out: the record
/// says exactly where they start, and nothing else.
///
/// Extents start on cluster boundaries; the slack after a file's last byte
/// is its cluster too, so each is rounded up to whole clusters.
fn holes(listing: &Listing, me: usize, settled: &[bool], cluster: u64) -> Vec<Range<u64>> {
    let whole = |x: &Extent| x.offset..x.offset + x.len.next_multiple_of(cluster);
    let mut out = Vec::new();
    for (j, o) in listing.entries.iter().enumerate() {
        if j == me || o.is_dir() || matches!(o.origin, Origin::Synthetic | Origin::Carved) {
            continue;
        }
        if o.evidence.contains(&Evidence::ContiguityAssumed) && !settled[j] {
            if let Some(x) = o.extents.first() {
                out.push(x.offset..x.offset + cluster);
            }
        } else {
            out.extend(o.extents.iter().map(whole));
        }
    }
    out
}

/// A better placement for a file that didn't check out.
struct Mend {
    extents: Vec<Extent>,
    check: Check,
    /// How many pieces, for [`Evidence::Reassembled`].
    pieces: u32,
    how: &'static str,
}

/// Ways of looking for a file's data again, cheapest and surest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Contiguous again, now skipping the files known to lie elsewhere.
    Around,
    /// A photo's second piece. Its seam is exact (every Huffman code and
    /// restart marker is checked), so photos go before movies.
    Photo,
    /// A movie's second piece. Its seam is only known to lie between two
    /// NAL length fields, so it may take a cluster that's another file's.
    Movie,
}

/// Look for `e`'s data again in `space` (the free space minus what other
/// files hold), starting from its first cluster.
#[allow(clippy::too_many_arguments)]
fn mend_one(
    src: &dyn BlockSource,
    e: &Entry,
    f: &dyn Format,
    phase: Phase,
    space: &SearchSpace,
    cluster: u64,
    limits: &GapLimits,
    stats: &mut GapStats,
) -> Option<Mend> {
    let size = e.size;
    let first = e.extents.first()?.offset;
    // The cluster size is known here: pieces of three or more lie on it.
    let limits = &GapLimits { min_cluster: cluster, ..*limits };
    let start = space.stream_at_or_after(first);
    // Its own first cluster taken by something else: overwritten, not moved.
    if space.to_physical(start) != Some(first) {
        return None;
    }
    let r = match (phase, f.name()) {
        (Phase::Around, _) => {
            let placed = space.extents(start, size);
            let complete = placed.iter().map(|x| x.len).sum::<u64>() == size;
            if !complete || placed == take(&e.extents, size) {
                return None;
            }
            let Verdict::Whole(check) = verdict(src, &placed, size, f) else { return None };
            let pieces = placed.len() as u32;
            return Some(Mend { extents: placed, check, pieces, how: "found around other deleted files" });
        }
        (Phase::Photo, "jpeg") => {
            let head = SearchSpace::chain(take(&e.extents, size).iter().map(|x| x.offset..x.end()));
            reassemble_jpeg(&Reader::new(src, &head), 0, space, cluster, limits, stats, &[])
        }
        (Phase::Movie, "iso-bmff") => repair_movie(&Reader::new(src, space), start, cluster, limits, stats, &[]),
        _ => None,
    }?;
    // Never attach unexplained data to a good reconstruction.
    if r.carved.len != size || r.carved.end_uncertain {
        return None;
    }
    let extents = r.extents;
    let how =
        if r.pieces > 2 { "put back together from three or more pieces" } else { "put back together from two pieces" };
    Some(Mend { extents: merge(extents), check: r.carved.check, pieces: r.pieces, how })
}

/// Check every deleted file whose data was placed by assumption, or that
/// shares clusters with another deleted file, against its type; put back
/// together the ones that turn out to be in pieces, and report the rest
/// honestly (see the module docs).
///
/// Each such file is read once; the search runs only for files that go
/// bad, within [`GapLimits`].
pub fn check_deleted_files(vol: &OpenedVolume, listing: &mut Listing, limits: &GapLimits) -> MendStats {
    let mut stats = GapStats::default();
    let cluster = vol.info().cluster_size.max(512);
    let src = &**vol.source();
    let contested = contested(listing);
    for (i, e) in listing.entries.iter_mut().enumerate() {
        if contested[i] && !e.evidence.contains(&Evidence::ContestedPlacement) {
            e.evidence.push(Evidence::ContestedPlacement);
        }
    }
    let mut todo: Vec<Todo> = listing
        .entries
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            e.kind == EntryKind::File
                && not_live(e)
                && e.size > 0
                && !e.extents.is_empty()
                && e.recoverability != Recoverability::NameOnly
                && plain(e)
                && (placed_by_guess(e) || contested[*i])
        })
        .filter_map(|(i, e)| {
            let format = format_for_name(&e.name)?;
            let assumed = e.evidence.contains(&Evidence::ContiguityAssumed);
            Some(Todo { i, format, assumed, state: State::Unknown })
        })
        .collect();

    let mut outcome = Tally::new(module_path!(), "checking deleted files by content: outcomes");

    // As the file system placed them.
    for t in &mut todo {
        let e = &listing.entries[t.i];
        t.state = match verdict(src, &e.extents, e.size, t.format) {
            Verdict::Whole(check) => State::Good(check),
            Verdict::Short(parsed) => State::Short(parsed),
            Verdict::Broken { intact, why } => State::Broken { intact, why },
            Verdict::Unknown => State::Unknown,
        };
    }

    // Those that don't check out, looked for again. Each file that checks
    // out narrows the search for the others.
    if todo.iter().any(|t| t.assumed && matches!(t.state, State::Broken { .. })) {
        let free = SearchSpace::new(vol.fs.free_space());
        // Entries whose data is known to be where it's listed.
        let mut settled = vec![false; listing.entries.len()];
        for t in todo.iter().filter(|t| matches!(t.state, State::Good(Check::Verified))) {
            settled[t.i] = true;
        }
        'rounds: for _ in 0..ROUNDS {
            // Start again from the surest way as soon as anything is found:
            // it changes what the others may skip.
            for phase in [Phase::Around, Phase::Photo, Phase::Movie] {
                let mut progress = false;
                for t in &mut todo {
                    if !t.assumed || !matches!(t.state, State::Broken { .. }) {
                        continue;
                    }
                    let space = free.subtract(&holes(listing, t.i, &settled, cluster));
                    let e = &listing.entries[t.i];
                    let f = t.format;
                    let Some(m) = mend_one(src, e, f, phase, &space, cluster, limits, &mut stats) else { continue };
                    outcome.note(f.name(), m.how, || format!("{:?}: {} extents", e.name, m.extents.len()));
                    apply(&mut listing.entries[t.i], m);
                    t.state = State::Mended;
                    settled[t.i] = true;
                    progress = true;
                }
                if progress {
                    continue 'rounds;
                }
            }
            break;
        }
    }

    for t in &todo {
        let e = &mut listing.entries[t.i];
        match t.state {
            State::Short(parsed) => {
                e.evidence.push(Evidence::UnexplainedTail { parsed });
            }
            State::Good(check) => {
                outcome.note(t.format.name(), "checks out as placed", || format!("{:?}", e.name));
                if check == Check::Verified && !e.evidence.contains(&Evidence::ContentDecoded) {
                    e.evidence.push(Evidence::ContentDecoded);
                }
                if e.recoverability == Recoverability::Full && !e.evidence.contains(&Evidence::StructureValid) {
                    e.evidence.push(Evidence::StructureValid);
                }
            }
            State::Broken { intact, why } => {
                outcome.note(t.format.name(), why, || format!("{:?}: good for {intact:?} of {} bytes", e.name, e.size));
                downgrade(e, intact);
            }
            State::Unknown => outcome.note(t.format.name(), "can't be judged", || format!("{:?}", e.name)),
            State::Mended => {}
        }
    }
    // This also covers unknown extensions, unsupported encodings and empty
    // work queues. Lack of a validator supplies no evidence for a guess.
    for e in listing.entries.iter_mut().filter(|e| not_live(e)) {
        e.refine_recoverability();
    }
    log::debug!("checking deleted files by content: {} checked; gap search {stats:?}", todo.len());
    outcome.log(log::Level::Info);
    stats
}

/// Give `e` the extents `m` found, and the verdict its content earned.
fn apply(e: &mut Entry, m: Mend) {
    e.extents = merge(m.extents);
    e.evidence.retain(|v| {
        !matches!(
            v,
            Evidence::ContiguityAssumed
                | Evidence::ClustersInUse { .. }
                | Evidence::SkippedClustersInUse { .. }
                | Evidence::OverlapsNewerFile { .. }
                | Evidence::DamagedFrom { .. }
                | Evidence::DecodeFailed
                | Evidence::StructureValid
                | Evidence::ContentDecoded
                | Evidence::ContestedPlacement
                | Evidence::Reassembled { .. }
        )
    });
    e.evidence.push(Evidence::Reassembled { fragments: m.pieces.max(2) });
    e.evidence.push(Evidence::StructureValid);
    match m.check {
        Check::Verified => {
            e.evidence.push(Evidence::ContentDecoded);
            e.recoverability = Recoverability::Full;
        }
        Check::StructureOk => e.recoverability = Recoverability::Unverified,
        Check::DamagedFrom { intact } => {
            // A movie whose seam can't be pinned down to the byte.
            e.evidence.push(Evidence::DamagedFrom { offset: intact });
            e.recoverability = partial(intact, e.size);
        }
        Check::DecodeFailed => {
            e.evidence.push(Evidence::DecodeFailed);
            e.recoverability = Recoverability::Damaged;
        }
    }
}

/// Good for the first `intact` of `size` bytes.
fn partial(intact: u64, size: u64) -> Recoverability {
    match (intact.saturating_mul(100) / size.max(1)).min(99) {
        0 => Recoverability::Damaged,
        p => Recoverability::Partial { intact_percent: p as u8 },
    }
}

/// The content doesn't check out: never "full", and no better than what
/// the content shows.
fn downgrade(e: &mut Entry, intact: Option<u64>) {
    let by_content = intact.map_or(Recoverability::Damaged, |k| partial(k, e.size));
    e.recoverability = match (e.recoverability, by_content) {
        (Recoverability::Full | Recoverability::Unverified, r) => r,
        (Recoverability::Partial { intact_percent: a }, Recoverability::Partial { intact_percent: b }) => {
            Recoverability::Partial { intact_percent: a.min(b) }
        }
        (r, _) => r,
    };
    e.evidence.retain(|v| !matches!(v, Evidence::StructureValid | Evidence::ContentDecoded));
    let ev = intact.map_or(Evidence::DecodeFailed, |offset| Evidence::DamagedFrom { offset });
    if !e.evidence.contains(&ev) {
        e.evidence.push(ev);
    }
}

fn merge(list: Vec<Extent>) -> Vec<Extent> {
    let mut out = Vec::with_capacity(list.len());
    for x in list {
        foundling_core::push_extent(&mut out, x);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoverOptions, ScanOptions, discover, open, scan};
    use foundling_block::{MemSource, SharedSource};
    use foundling_testkit::samples;
    use std::ops::ControlFlow;
    use std::sync::Arc;

    fn restore(vol: &OpenedVolume, e: &Entry) -> Vec<u8> {
        let mut out = Vec::new();
        foundling_core::restore_to(&**vol.source(), e, &mut out).unwrap();
        out
    }

    fn check_mended(disk: Vec<u8>, name: &str, folder: &[&str], photo: &[u8]) {
        let disk: SharedSource = Arc::new(MemSource::new(disk));
        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let e = l.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("{name} not found"));
        assert_eq!(e.origin, Origin::Deleted);
        assert!(e.evidence.contains(&Evidence::Reassembled { fragments: 2 }), "{:?}", e.evidence);
        assert!(!e.evidence.contains(&Evidence::ContiguityAssumed));
        assert_eq!(e.recoverability, Recoverability::Full);
        assert_eq!(e.extents.len(), 2, "{:?}", e.extents);
        let path = l.path(e.id);
        assert_eq!(&path[..path.len() - 1], folder);
        assert_eq!(restore(&vol, e), photo, "restored bytes must equal the photo");
    }

    /// A camera wrote a photo around another file. Both were deleted, and
    /// exFAT zeroed the chain, so only the first cluster is known.
    #[test]
    fn exfat_deleted_photo_in_two_pieces_comes_back_whole() {
        use foundling_testkit::exfat::{DeletePolicy, ExfatImage, Layout};
        let cs = 32 * 1024u64;
        let mut img = ExfatImage::format(32 << 20, cs, "EOS_DIGITAL");
        img.delete_policy = DeletePolicy::ZeroFat;
        let dcim = img.mkdir(img.root(), "DCIM", 1);
        let cam = img.mkdir(dcim, "100CANON", 1);
        let exif = samples::Exif::canon("2024:06:01 12:30:10");
        let photo = samples::jpeg(7, 1024, 768, Some(&exif));
        let other = samples::jpeg(8, 320, 240, None);
        let n = photo.len().div_ceil(cs as usize) as u32;
        let first = 40u32;
        let split = n / 2;
        let gap = (other.len() as u64).div_ceil(cs) as u32;
        let b = img.add_file(cam, "IMG_0002.JPG", &other, Layout::ContiguousAt(first + split));
        let chain: Vec<u32> = (first..first + split).chain(first + split + gap..first + n + gap).collect();
        let a = img.add_file(cam, "IMG_0001.JPG", &photo, Layout::Chain(chain));
        img.delete(a);
        img.delete(b);
        check_mended(img.into_mbr_disk(1 << 20), "IMG_0001.JPG", &["DCIM", "100CANON"], &photo);
    }

    /// The same on FAT32, where deleting always zeroes the chain.
    #[test]
    fn fat32_deleted_photo_in_two_pieces_comes_back_whole() {
        use foundling_testkit::fat::{FatImage, FatKind, Layout};
        let mut img = FatImage::format(FatKind::Fat32, 40 << 20, 512, "CAMERA");
        let cs = img.cluster_size() as usize;
        let dcim = img.mkdir(img.root(), "DCIM");
        let cam = img.mkdir(dcim, "100CANON");
        let photo = samples::jpeg(9, 800, 600, None);
        let other = samples::jpeg(10, 320, 240, None);
        let n = photo.len().div_ceil(cs) as u32;
        let first = 3000u32;
        let split = n / 3;
        let gap = other.len().div_ceil(cs) as u32 + 2;
        let b = img.add_file(cam, "OTHER.JPG", &other, Layout::ContiguousAt(first + split + 1));
        let chain: Vec<u32> = (first..first + split).chain(first + split + gap..first + n + gap).collect();
        let a = img.add_file(cam, "Holiday at the sea.jpg", &photo, Layout::Chain(chain));
        img.delete(a);
        img.delete(b);
        check_mended(img.into_mbr_disk(1 << 20), "Holiday at the sea.jpg", &["DCIM", "100CANON"], &photo);
    }

    #[test]
    fn intact_and_unrelated_files_are_left_alone() {
        use foundling_testkit::fat::{FatImage, FatKind, Layout};
        let mut img = FatImage::format(FatKind::Fat32, 40 << 20, 512, "CAMERA");
        let photo = samples::jpeg(11, 640, 480, None);
        let a = img.add_file(img.root(), "Whole photo.jpg", &photo, Layout::Contiguous);
        img.delete(a);
        let disk: SharedSource = Arc::new(MemSource::new(img.into_mbr_disk(1 << 20)));
        let d = discover(&disk, DiscoverOptions { deep: false });
        let vol = open(&disk, &d.volumes[0]).unwrap();
        let l = scan(&vol, ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
        let e = l.entries.iter().find(|e| e.name == "Whole photo.jpg").unwrap();
        assert!(e.evidence.contains(&Evidence::ContiguityAssumed));
        assert!(e.evidence.contains(&Evidence::StructureValid));
        assert!(!e.evidence.iter().any(|v| matches!(v, Evidence::Reassembled { .. })));
        assert_eq!(e.recoverability, Recoverability::Full);
        assert_eq!(restore(&vol, e), photo);
    }

    #[test]
    fn partial_never_rounds_up_to_whole() {
        assert_eq!(partial(0, 100), Recoverability::Damaged);
        assert_eq!(partial(999, 1000), Recoverability::Partial { intact_percent: 99 });
        assert_eq!(partial(1, 1000), Recoverability::Damaged);
        assert_eq!(partial(400, 1000), Recoverability::Partial { intact_percent: 40 });
    }
}
