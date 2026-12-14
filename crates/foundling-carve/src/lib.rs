//! Carving: finding files by their content when no filesystem record survives.
//!
//! A candidate passes through five checks.
//!
//! 1. **Search space.** Carve only free space minus what the filesystem
//!    pass already recovered ([`SearchSpace`]). This is faster, avoids
//!    duplicates, and joins files fragmented around live data.
//! 2. **Block-aligned headers.** Files start at cluster boundaries, so
//!    headers are only tested at block starts. The default block is 512
//!    bytes, so the old cluster grid is caught even after a reformat with a
//!    different cluster size.
//! 3. **Structure, not footers.** Each format walks its own structure for the
//!    true length: JPEG segments, PNG chunks, ISO-BMFF boxes, TIFF IFDs,
//!    RIFF chunks, ZIP central directories, PDF xref. A footer alone could
//!    belong to a different file.
//! 4. **Verify by checksums and decoding where possible.** PNG chunk CRCs,
//!    ZIP member CRCs, a full JPEG decode, MP4 sample tables, and xz,
//!    bzip2, `.lzma`, 7z and ZIP data decoded by the crate's own LZMA,
//!    LZMA2, bzip2, Deflate64 and PPMd decoders and filters ([`decomp`]).
//!    The result is an honest [`Check`]; a stream with no end marker that
//!    could have been cut where it stops is "end uncertain"
//!    ([`Carved::end_uncertain`]), never whole.
//! 5. **Photos and movies in pieces.** A JPEG that goes bad part-way is
//!    looked for in two pieces (bifragment gap carving), then in up to
//!    [`GapLimits::max_pieces`], one seam at a time (see
//!    [`reassemble_jpeg`]). bzip2 files and PNGs are joined the same way
//!    by their block and chunk CRCs. An MP4/MOV whose `moov` index lies elsewhere,
//!    or whose `mdat` is split, is put back together the same way from its
//!    own sample tables (see [`repair_movie`]). The layout search also
//!    tests adjacent runs in a different order and alternating writes.
//!    It leaves previously validated files alone.
//! 6. **Named from metadata.** EXIF/QuickTime/PDF/Office dates and camera
//!    models, song tags, e-mail subjects and document titles become the file
//!    name, instead of `f12345.jpg`.
//! 7. **Lost movie indexes, on request.** A movie whose `moov` was never
//!    written can be rebuilt with a reference video from the same camera
//!    ([`rebuild`]): not while carving, but when the person asks.
//!
//! Plain text is carved conservatively (see [`formats::Text`]): long runs
//! of real words only, and at most [`formats::text::MAX_PER_RUN`] files per
//! search, because text is the main source of junk floods.

use std::ops::ControlFlow;

use foundling_block::BlockSource;
use foundling_block::diag::Tally;
use foundling_core::{
    Entry, EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, Timestamp,
};

mod bifragment;
mod blank;
mod bzpieces;
pub mod decomp;
mod dispatch;
pub mod formats;
mod layout;
mod movie;
mod nested;
mod pngpieces;
pub mod rebuild;
mod slack;
pub use slack::recording_tail;
mod stream;
pub mod tiff;
pub mod why;

pub use bifragment::{GapLimits, GapStats, Reassembled, reassemble_jpeg};
pub use blank::{BlankSample, sample_blank};
pub use dispatch::Dispatch;
pub use movie::repair_movie;
pub use stream::{Reader, SearchSpace};

/// What kind of file, for grouping results the way people think about them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    Photo,
    RawPhoto,
    Video,
    Audio,
    Document,
    Archive,
    Email,
    Database,
    /// Everything else: fonts, programs, keys, activity tracks, project
    /// files of creative apps.
    Other,
}

impl Category {
    pub fn folder(self) -> &'static str {
        match self {
            Self::Photo => "Photos",
            Self::RawPhoto => "RAW photos",
            Self::Video => "Videos",
            Self::Audio => "Audio",
            Self::Document => "Documents",
            Self::Archive => "Archives",
            Self::Email => "Email",
            Self::Database => "Databases",
            Self::Other => "Other files",
        }
    }
}

/// How thoroughly a carved file was verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Structure complete and content verified: decoded, or every checksum matched.
    Verified,
    /// Structure complete and consistent; the content itself wasn't decoded.
    StructureOk,
    /// Good up to `intact` bytes, then overwritten, fragmented or cut off.
    DamagedFrom { intact: u64 },
    /// Structure looks complete, but the content fails to decode.
    DecodeFailed,
}

/// A file a format recognised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carved {
    pub len: u64,
    pub ext: &'static str,
    pub category: Category,
    pub check: Check,
    pub taken: Option<Timestamp>,
    pub camera: Option<String>,
    pub title: Option<String>,
    /// The structure stops cleanly, but nothing records that it ends
    /// there (a chain of frames with no end marker that stops on a block
    /// boundary, or inside a frame that crosses one): it may have gone on
    /// in a piece stored elsewhere. Reported as "end uncertain"
    /// ([`Evidence::EndUncertain`]), never whole.
    pub end_uncertain: bool,
}

impl Carved {
    /// Mark the end uncertain when `uncertain` and the file would
    /// otherwise count as whole.
    pub fn end_uncertain_if(mut self, uncertain: bool) -> Self {
        self.end_uncertain = uncertain && matches!(self.check, Check::Verified | Check::StructureOk);
        self
    }

    /// A carved file of `len` bytes. Damage reported past the end (a walk
    /// that stopped at a header the input cuts off) is moved to the end:
    /// nothing past what is kept can be called intact.
    pub fn new(len: u64, ext: &'static str, category: Category, check: Check) -> Self {
        let check = match check {
            Check::DamagedFrom { intact } => Check::DamagedFrom { intact: intact.min(len) },
            c => c,
        };
        Self { len, ext, category, check, taken: None, camera: None, title: None, end_uncertain: false }
    }
}

/// One file format's recogniser.
pub trait Format: Sync + std::fmt::Debug {
    /// A short name such as `"jpeg"`.
    fn name(&self) -> &'static str;
    /// A cheap test of the first 32 bytes at a block start.
    fn matches(&self, head: &[u8; 32]) -> bool;
    /// Every first byte [`Format::matches`] can accept, so the carver asks
    /// only the formats that could match a block (see [`Dispatch`]).
    /// `None`, the default, means any byte: the format is asked at every
    /// block. Leaving out a byte `matches` accepts would lose files, so
    /// list them all; the test `first_bytes_cover_matches` checks this.
    fn first_bytes(&self) -> Option<&'static [u8]> {
        None
    }
    /// Parse the file starting at stream offset `start`. Return `None` if
    /// it isn't really this format. Only called where [`Format::matches`]
    /// accepted the header (at `start + lead() + sig_at()`), so a format
    /// may rely on what that test checked.
    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved>;
    /// Whether this format's header test also matches its own insides (an
    /// MP3 frame, a line of text). Then headers inside the intact part of a
    /// damaged file are skipped too, so one broken song isn't found again
    /// at every block.
    fn interior_matches(&self) -> bool {
        false
    }
    /// The most files of this format one search reports, for formats that
    /// could flood the results (plain text). `None` for no limit.
    fn max_per_run(&self) -> Option<u64> {
        None
    }
    /// How many bytes before the matched header the file starts (ISO 9660
    /// images: the volume descriptor comes after 32 KiB of system area,
    /// which is often blank). [`Format::carve`] is then asked at the true
    /// start. 0 for nearly every format.
    fn lead(&self) -> u64 {
        0
    }
    /// Whether [`Format::matches`] is too loose to say on its own that a
    /// file starts there (tar and Mobipocket begin with a name; their
    /// signature lies past the 32 bytes the test sees). Such headers don't
    /// count when looking for where another file cut one off.
    fn weak_header(&self) -> bool {
        false
    }
    /// Where in a block the bytes [`Format::matches`] sees are, for a
    /// signature that sits past the first 32 bytes but not on a block
    /// boundary (DICOM's `DICM` at 128, after a preamble that is often
    /// zeros; an EMF's ` EMF` at 40). The file still starts at the block.
    /// Such formats are asked at every block, after those matched by first
    /// byte, and [`Format::first_bytes`] lists the first byte at that
    /// offset. 0 for nearly every format.
    fn sig_at(&self) -> u64 {
        0
    }
}

/// A file found by carving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarvedFile {
    pub format: &'static str,
    /// Where the file starts on the source (physical, not stream, offset).
    pub offset: u64,
    pub extents: Vec<Extent>,
    pub carved: Carved,
    /// How many pieces the file was put back together from: 1 when it
    /// was found in one piece (even if that piece runs around live files),
    /// 2 or more when the gap search joined further pieces to it.
    pub fragments: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct CarveOptions {
    /// Header alignment in bytes. 512 catches any cluster grid. Use the
    /// cluster size when it's certain, for speed.
    pub block: u64,
    /// How hard to look for the further pieces of a photo or movie that
    /// goes bad.
    pub gap: GapLimits,
    /// Number of worker threads for chunk signature scanning (`None` = auto).
    pub threads: Option<usize>,
    /// Salvage intact embedded EXIF thumbnails when a carved JPEG's main
    /// image data was overwritten or corrupted.
    pub salvage_exif_thumbnails: bool,
}

impl Default for CarveOptions {
    fn default() -> Self {
        Self { block: 512, gap: GapLimits::default(), threads: None, salvage_exif_thumbnails: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarveProgress {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub found: u64,
}

/// Carve `space` on `src` with the built-in formats.
pub fn carve(
    src: &dyn BlockSource,
    space: &SearchSpace,
    opts: CarveOptions,
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    carve_with(src, space, opts, formats::all(), progress)
}

/// Carve with a chosen set of formats.
pub fn carve_with(
    src: &dyn BlockSource,
    space: &SearchSpace,
    opts: CarveOptions,
    formats: &[&dyn Format],
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    carve_each(src, space, opts, formats, &mut |_| {}, progress)
}

/// Like [`carve_with`], and also hands each file to `on_file` the moment
/// it is found, so a front end can show results while the search goes on.
pub fn carve_each(
    src: &dyn BlockSource,
    space: &SearchSpace,
    opts: CarveOptions,
    formats: &[&dyn Format],
    on_file: &mut dyn FnMut(&CarvedFile),
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> Vec<CarvedFile> {
    carve_counted(src, space, opts, formats, on_file, progress).0
}

/// [`carve_each`], also reporting what the gap search for split photos did.
pub fn carve_counted(
    src: &dyn BlockSource,
    space: &SearchSpace,
    opts: CarveOptions,
    formats: &[&dyn Format],
    on_file: &mut dyn FnMut(&CarvedFile),
    progress: &mut dyn FnMut(CarveProgress) -> ControlFlow<()>,
) -> (Vec<CarvedFile>, GapStats) {
    const CHUNK: u64 = 8 << 20;
    let block = opts.block.max(1);
    let reader = Reader::new(src, space);
    let total = space.len();
    let mut found = Vec::new();
    let mut pos = 0u64;
    // Headers inside an already verified file are its own embedded parts
    // (thumbnails, previews), not separate files.
    let mut skip_until = 0u64;
    // Later pieces of files put back together: not separate files either.
    let mut seconds: Vec<std::ops::Range<u64>> = Vec::new();
    // Stream ranges files found so far hold: no piece of another file is
    // taken from them.
    let mut claimed: Vec<std::ops::Range<u64>> = Vec::new();
    let mut nested_budget = opts.gap.max_candidates;
    // At most three adjacent headers, checked as a group. Publish each
    // only at its own offset so cancellation and output order stay intact.
    let mut plans = Vec::<layout::Plan>::new();
    let mut gap = GapStats::default();
    let mut per_format: Vec<(&'static str, u64)> = Vec::new();
    // For the log: what was turned down and why, what was kept damaged,
    // and what was put back together.
    let mut dropped = Tally::new(module_path!(), "carving: candidates dropped");
    let mut damaged = Tally::new(module_path!(), "carving: files kept, but damaged");
    let mut joined = Tally::new(module_path!(), "carving: broken files looked at again");
    let dispatch = Dispatch::new(formats);
    let n_threads =
        opts.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8))).max(1);

    let chunk_step = if block > 0 && CHUNK >= block { CHUNK - (CHUNK % block) } else { CHUNK.max(block).max(1) };

    while pos < total {
        let chunk_end = pos.saturating_add(chunk_step).min(total);
        if chunk_end == pos {
            break;
        }
        let p = CarveProgress { done_bytes: pos, total_bytes: total, found: found.len() as u64 };
        if progress(p).is_break() {
            break;
        }
        // Holes in a virtual disk are zeros: no file can start there.
        if space.extents(pos, chunk_end - pos).iter().all(|e| src.known_zeros(e.offset, e.len) >= e.len) {
            pos = chunk_end;
            continue;
        }
        let Some(buf) = reader.bytes(pos, (chunk_end - pos) as usize) else { break };
        'blocks: for at in dispatch.scan_chunk_candidates(&buf, pos, total, block, n_threads) {
            let i = (at - pos) as usize;
            if at < skip_until || seconds.iter().any(|r| r.contains(&at)) {
                continue;
            }
            if let Some(next) = plans.first() {
                if at < next.at {
                    continue;
                }
                // A later read may have failed or a header disappeared.
                // A stale plan must never suppress the rest of the scan.
                if at > next.at {
                    plans.clear();
                }
            }
            let mut head = [0u8; 32];
            let avail = (buf.len() - i).min(32);
            head[..avail].copy_from_slice(&buf[i..i + avail]);
            if avail < 32
                && let Some(more) =
                    reader.bytes(at + avail as u64, (32 - avail).min((total - at - avail as u64) as usize))
            {
                head[avail..avail + more.len()].copy_from_slice(&more);
            }
            // A block starting with zeros starts no file, except one whose
            // signature lies further in (after a blank preamble).
            let blank = head[..8].iter().all(|&x| x == 0);
            let firsts: &[&dyn Format] = if blank { &[] } else { dispatch.candidates(head[0]) };
            for &f in firsts.iter().chain(dispatch.late()) {
                if plans.first().is_some_and(|p| p.format != f.name()) {
                    continue;
                }
                let matched = match f.sig_at() {
                    0 => f.matches(&head),
                    s => late_head(&buf, i, &reader, at, s).is_some_and(|h| f.matches(&h)),
                };
                if !matched {
                    continue;
                }
                // Where the file starts, if its header isn't its first byte.
                let Some(at) = at.checked_sub(f.lead()).filter(|&s| s >= skip_until) else { continue };
                let count = per_format.iter().find(|(n, _)| *n == f.name()).map_or(0, |e| e.1);
                if f.max_per_run().is_some_and(|m| count >= m) {
                    dropped.note(f.name(), why::LIMIT, || format!("at {at}"));
                    continue;
                }
                why::clear();
                let original = if plans.is_empty() { f.carve(&reader, at) } else { None };
                let mut search = nested::Search {
                    reader: &reader,
                    dispatch: &dispatch,
                    limits: &opts.gap,
                    block,
                    claimed: &claimed,
                    budget: &mut nested_budget,
                };
                if plans.is_empty() {
                    plans = search.three(f, at, original.as_ref());
                }
                let nested = match plans.first() {
                    None => search.around(f, at, original.as_ref()),
                    Some(next) if next.at != at => continue 'blocks,
                    Some(_) => {
                        gap.multi += 1;
                        Some(plans.remove(0).join)
                    }
                };
                let Some(c) = nested.as_ref().map(|j| j.carved.clone()).or(original) else {
                    dropped.note(f.name(), why::take(), || format!("at {at}"));
                    if opts.salvage_exif_thumbnails
                        && f.name() == "jpeg"
                        && let Some((rel_off, thumb_carved)) =
                            formats::jpeg::salvage_exif_thumbnail(&reader, at, (total - at).min(formats::jpeg::MAX_LEN))
                    {
                        let thumb_start = at + rel_off;
                        let thumb_end = thumb_start + thumb_carved.len;
                        seconds.push(thumb_start..thumb_end);
                        claimed.push(thumb_start..thumb_end);
                        let thumb_file = CarvedFile {
                            format: "jpeg-exif-thumb",
                            offset: space.to_physical(thumb_start).unwrap_or(0),
                            extents: space.extents(thumb_start, thumb_carved.len),
                            carved: thumb_carved,
                            fragments: 1,
                        };
                        on_file(&thumb_file);
                        found.push(thumb_file);
                        break;
                    }
                    continue;
                };
                if c.len == 0 {
                    dropped.note(f.name(), why::EMPTY, || format!("at {at}"));
                    continue;
                }
                match per_format.iter_mut().find(|(n, _)| *n == f.name()) {
                    Some(e) => e.1 += 1,
                    None => per_format.push((f.name(), 1)),
                }
                let broken = matches!(c.check, Check::DamagedFrom { .. } | Check::DecodeFailed);
                let tried = if nested.is_some() {
                    gap.reassembled += 1;
                    let how = if nested.as_ref().is_some_and(|j| j.pieces == 3) {
                        "three runs joined"
                    } else {
                        "joined around a file or a storage boundary"
                    };
                    Some((how, "no validated continuation", nested))
                } else if f.name() == "jpeg" && broken {
                    Some((
                        "two pieces joined",
                        "no second piece found",
                        reassemble_jpeg(&reader, at, space, block, &opts.gap, &mut gap, &claimed),
                    ))
                } else if matches!(f.name(), "png" | "mng") && broken {
                    let (ext, last) = match reader.u8(at) {
                        Some(0x8A) => ("mng", b"MEND"),
                        Some(0x8B) => ("jng", b"IEND"),
                        _ => ("png", b"IEND"),
                    };
                    Some((
                        "joined by its chunk CRCs",
                        "no further piece found",
                        pngpieces::reassemble_png(&reader, at, ext, last, &opts.gap, &mut gap, &claimed),
                    ))
                } else if f.name() == "bzip2" && broken {
                    Some((
                        "joined by its block CRCs",
                        "no further piece found",
                        bzpieces::reassemble_bzip2(&reader, at, &opts.gap, &mut gap, &claimed),
                    ))
                } else if f.name() == "iso-bmff" && broken && c.category == Category::Video {
                    Some((
                        "repaired from its sample tables",
                        "couldn't be repaired",
                        repair_movie(&reader, at, block, &opts.gap, &mut gap, &claimed),
                    ))
                } else {
                    None
                };
                if let Some((done, not_done, result)) = &tried {
                    let outcome = if result.is_some() { done } else { not_done };
                    joined.note(f.name(), outcome, || match result {
                        Some(j) => format!("at {at}: {} pieces, split at +{}, then {:?}", j.pieces, j.split, j.rest),
                        None => format!("at {at}"),
                    });
                }
                let mut file = match tried.and_then(|t| t.2) {
                    Some(j) => {
                        // The first piece ends at the split; whatever sits
                        // in the gap is still carved on its own.
                        skip_until = at + j.split;
                        seconds.extend(j.rest.iter().cloned());
                        claimed.push(at..at + j.split);
                        claimed.extend(j.rest.iter().cloned());
                        CarvedFile {
                            format: f.name(),
                            offset: space.to_physical(at).unwrap_or(0),
                            extents: j.extents,
                            carved: j.carved,
                            fragments: j.pieces,
                        }
                    }
                    None => {
                        match c.check {
                            Check::Verified | Check::StructureOk => skip_until = at + c.len,
                            Check::DamagedFrom { intact } if f.interior_matches() => skip_until = at + intact,
                            _ => {}
                        }
                        match c.check {
                            Check::DamagedFrom { intact } => {
                                damaged.note(f.name(), why::TRUNCATED, || format!("at {at}: good for {intact} bytes"));
                            }
                            Check::DecodeFailed => damaged.note(f.name(), "doesn't decode", || format!("at {at}")),
                            Check::Verified | Check::StructureOk => {}
                        }
                        // A failed decode may have run through empty space
                        // to an unrelated end marker. Its header is real,
                        // but that speculative tail cannot reserve sectors.
                        let held = if c.check == Check::DecodeFailed { block.min(c.len) } else { c.len };
                        claimed.push(at..at + held);
                        CarvedFile {
                            format: f.name(),
                            offset: space.to_physical(at).unwrap_or(0),
                            extents: space.extents(at, c.len),
                            carved: c,
                            fragments: 1,
                        }
                    }
                };
                if let Some(intact) = reader.first_missing(&file.extents) {
                    file.carved.check = Check::DamagedFrom {
                        intact: match file.carved.check {
                            Check::DamagedFrom { intact: prev } => prev.min(intact),
                            _ => intact,
                        },
                    };
                }
                let salvaged = if opts.salvage_exif_thumbnails
                    && f.name() == "jpeg"
                    && matches!(file.carved.check, Check::DamagedFrom { .. } | Check::DecodeFailed)
                {
                    formats::jpeg::salvage_exif_thumbnail(&reader, at, (total - at).min(formats::jpeg::MAX_LEN)).map(
                        |(rel_off, thumb_carved)| {
                            let thumb_start = at + rel_off;
                            let thumb_end = thumb_start + thumb_carved.len;
                            seconds.push(thumb_start..thumb_end);
                            claimed.push(thumb_start..thumb_end);
                            CarvedFile {
                                format: "jpeg-exif-thumb",
                                offset: space.to_physical(thumb_start).unwrap_or(0),
                                extents: space.extents(thumb_start, thumb_carved.len),
                                carved: thumb_carved,
                                fragments: 1,
                            }
                        },
                    )
                } else {
                    None
                };
                on_file(&file);
                found.push(file);
                if let Some(thumb_file) = salvaged {
                    on_file(&thumb_file);
                    found.push(thumb_file);
                }
                break;
            }
        }
        pos = chunk_end;
    }
    let _ = progress(CarveProgress { done_bytes: total, total_bytes: total, found: found.len() as u64 });
    log::info!(
        "carving: {} files found in {total} bytes searched{}{}",
        found.len(),
        if per_format.is_empty() { "" } else { ": " },
        per_format.iter().map(|(n, k)| format!("{n} ×{k}")).collect::<Vec<_>>().join(", ")
    );
    dropped.log(log::Level::Info);
    damaged.log(log::Level::Info);
    joined.log(log::Level::Info);
    log::debug!("carving: gap search {gap:?}");
    (found, gap)
}

/// The 32 bytes at `off` into the block at stream offset `at` (buffer
/// index `i`), for a format with [`Format::sig_at`].
fn late_head(buf: &[u8], i: usize, reader: &Reader<'_>, at: u64, off: u64) -> Option<[u8; 32]> {
    let j = i + off as usize;
    match buf.get(j..j + 32) {
        Some(h) => h.try_into().ok(),
        None => reader.array::<32>(at + off),
    }
}

/// Turn carved files into listing entries under "Found by content/<category>/".
pub fn append_to_listing(listing: &mut Listing, files: &[CarvedFile]) -> Vec<EntryId> {
    if files.is_empty() {
        return Vec::new();
    }
    let top = listing
        .entries
        .iter()
        .find(|e| e.origin == Origin::Synthetic && e.parent.is_none() && e.name == "Found by content")
        .map(|e| e.id)
        .unwrap_or_else(|| listing.push(NewEntry::synthetic_dir(None, "Found by content")));
    let mut folders: Vec<(Category, EntryId)> = Vec::new();
    let mut ids = Vec::new();
    let mut sorted: Vec<&CarvedFile> = files.iter().collect();
    sorted.sort_by_key(|f| (f.carved.category, f.carved.taken, f.offset));
    for f in sorted {
        let cat = f.carved.category;
        let folder = match folders.iter().find(|(c, _)| *c == cat) {
            Some(&(_, id)) => id,
            None => {
                let id = listing
                    .entries
                    .iter()
                    .find(|e| e.origin == Origin::Synthetic && e.parent == Some(top) && e.name == cat.folder())
                    .map(|e| e.id)
                    .unwrap_or_else(|| listing.push(NewEntry::synthetic_dir(Some(top), cat.folder())));
                folders.push((cat, id));
                id
            }
        };
        let c = &f.carved;
        let mut evidence = vec![Evidence::CarvedAs { format: f.format.to_string() }];
        if f.fragments > 1 {
            evidence.push(Evidence::Reassembled { fragments: f.fragments });
        }
        let recoverability = match c.check {
            Check::StructureOk | Check::Verified if c.end_uncertain => {
                // It stops cleanly, but may have gone on elsewhere.
                evidence.push(Evidence::StructureValid);
                evidence.push(Evidence::EndUncertain);
                Recoverability::Damaged
            }
            Check::Verified => {
                evidence.push(Evidence::StructureValid);
                evidence.push(Evidence::ContentDecoded);
                Recoverability::Full
            }
            Check::StructureOk => {
                evidence.push(Evidence::StructureValid);
                Recoverability::Unverified
            }
            Check::DamagedFrom { intact } => {
                // A carved file that breaks off has no record of how long it
                // was meant to be, so a percentage would be invented. Report
                // it as damaged; the evidence keeps the intact length.
                evidence.push(Evidence::DamagedFrom { offset: intact });
                Recoverability::Damaged
            }
            Check::DecodeFailed => {
                evidence.push(Evidence::StructureValid);
                evidence.push(Evidence::DecodeFailed);
                Recoverability::Damaged
            }
        };
        ids.push(listing.push(NewEntry {
            parent: Some(folder),
            name: file_name(f),
            kind: EntryKind::File,
            origin: Origin::Carved,
            size: c.len,
            extents: f.extents.clone(),
            created: c.taken,
            modified: c.taken,
            accessed: None,
            recoverability,
            evidence,
            record_offset: Some(f.offset),
        }));
    }
    ids
}

/// A useful name: `2024-06-01 12-30-10 Canon EOS R6.jpg`, falling back to
/// `jpeg at 0x01a2b000.jpg`.
pub fn file_name(f: &CarvedFile) -> String {
    let c = &f.carved;
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = c.taken {
        parts.push(format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second));
    }
    if let Some(cam) = &c.camera {
        parts.push(cam.clone());
    }
    if let Some(title) = &c.title {
        parts.push(title.clone());
    }
    let clean: String = parts.join(" ").chars().filter(|ch| !ch.is_control() && !"/\\:*?\"<>|".contains(*ch)).collect();
    let clean = clean.trim();
    if clean.is_empty() {
        format!("{} at {:#010x}.{}", f.format, f.offset, c.ext)
    } else {
        // Disambiguate bursts shot in the same second.
        format!("{clean} ({:x}).{}", f.offset, c.ext)
    }
}

/// Extents covered by `entries`. Used to keep files the filesystem pass
/// already found out of the carving search space.
pub fn claimed_ranges<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<std::ops::Range<u64>> {
    entries.into_iter().flat_map(|e| e.extents.iter().map(|x| x.offset..x.end())).collect()
}

/// The built-in format that can tell whether a file named `name` is whole,
/// judged by its extension. Only formats whose structure says plainly where
/// the file ends and whether it holds together are listed: photos, movies,
/// audio, documents, archives and the like. Plain text, e-mail and camera
/// RAW aren't, since their checks are about telling them from noise, not
/// about completeness; nor are streams with no recorded end (MPEG-TS/PS,
/// FLV, AAC, AMR, DV), or formats whose header test is stricter than every
/// real file (BMP, Windows icons, old Monkey's Audio), which would call an
/// odd but good file broken, or
/// whose end may legitimately go unrecorded (CAF, Sun audio), or isn't
/// recorded at all (Access, KeePass 1 and KDBX 3, WordPerfect 5, Outlook
/// Express, Mobipocket without its end record, HTML, vCard, iCalendar).
/// Programs aren't either (data an installer appends after its image isn't
/// recorded), nor chains with no recorded end (DICOM, network captures,
/// MATLAB, FITS with extensions, PAR2, `.a` archives) and text-like formats
/// (XML, JSON, keys, PostScript, DXF, STL).
pub fn format_for_name(name: &str) -> Option<&'static dyn Format> {
    let (_, ext) = name.rsplit_once('.')?;
    let f: &'static dyn Format = match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => &formats::Jpeg,
        "png" => &formats::Png,
        "mp4" | "m4v" | "mov" | "qt" | "3gp" | "3g2" | "m4a" | "heic" | "heif" | "avif" => &formats::Bmff,
        "mkv" | "mka" | "webm" => &formats::Ebml,
        "avi" | "wav" | "webp" => &formats::Riff,
        "pdf" => &formats::Pdf,
        "zip" | "docx" | "xlsx" | "pptx" | "vsdx" | "odt" | "ods" | "odp" | "odg" | "epub" | "pages" | "numbers" => {
            &formats::Zip
        }
        "gz" | "tgz" => &formats::Gzip,
        "xz" | "txz" => &formats::Xz,
        "lzma" | "tlz" => &formats::Lzma,
        "bz2" | "tbz2" => &formats::Bzip2,
        "7z" => &formats::SevenZip,
        "tar" => &formats::Tar,
        "rtf" => &formats::Rtf,
        "rar" => &formats::Rar,
        "pst" | "ost" => &formats::Pst,
        "cab" => &formats::Cab,
        "iso" => &formats::Iso,
        "djvu" | "djv" => &formats::Djvu,
        "one" | "onetoc2" => &formats::OneNote,
        // Not `.key` or `.pub`, which are as often SSH and PGP keys.
        "doc" | "xls" | "ppt" | "vsd" | "wps" => &formats::Cfb,
        "mp3" => &formats::Mp3,
        "flac" => &formats::Flac,
        "psd" => &formats::Psd,
        "sqlite" | "sqlite3" => &formats::Sqlite,
        "gif" => &formats::Gif,
        "mng" | "jng" => &formats::Mng,
        "jp2" | "jpx" | "jpm" | "j2k" | "j2c" => &formats::Jp2,
        "icns" => &formats::Icns,
        "wmv" | "wma" | "asf" => &formats::Asf,
        "ogg" | "oga" | "ogv" | "opus" | "spx" => &formats::Ogg,
        "aif" | "aiff" | "aifc" => &formats::Aiff,
        "wv" => &formats::WavPack,
        "mid" | "midi" => &formats::Midi,
        "rm" | "rmvb" | "ra" => &formats::Real,
        "dsf" | "dff" => &formats::Dsd,
        "swf" => &formats::Swf,
        "dpx" => &formats::Dpx,
        "fit" => &formats::Fit,
        "ttf" | "otf" | "ttc" | "woff" | "woff2" => &formats::Font,
        "emf" => &formats::Emf,
        "wmf" => &formats::Wmf,
        "icc" | "icm" => &formats::Icc,
        "chm" => &formats::Chm,
        "blend" => &formats::Blend,
        "3ds" => &formats::ThreeDs,
        "deb" => &formats::Ar,
        "rpm" => &formats::Rpm,
        "wim" | "esd" | "swm" => &formats::Wim,
        "arj" => &formats::Arj,
        "lzh" | "lha" => &formats::Lzh,
        "sit" => &formats::StuffIt,
        "zst" | "tzst" => &formats::Zstd,
        "lz4" | "jsonlz4" | "mozlz4" => &formats::Lz4,
        "lzo" => &formats::Lzop,
        "torrent" => &formats::Torrent,
        "xcf" => &formats::Xcf,
        _ => return None,
    };
    Some(f)
}

/// How a file checked out against its format (see [`check_file`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCheck {
    /// The format parsed it, with this verdict.
    Parsed(Carved),
    /// It isn't this format, or not readably so: the reason (a [`why`]
    /// constant, or "doesn't start like one").
    Rejected(&'static str),
    /// It doesn't start with the format's usual header, but the format also
    /// allows other starts (old QuickTime movies, bare MP3 frames), so
    /// nothing can be said.
    Unknown,
}

/// Check the whole of `r` (one file's bytes, in order) as format `f`.
pub fn check_file(f: &dyn Format, r: &Reader<'_>) -> FileCheck {
    let mut head = [0u8; 32];
    let lead = f.lead() + f.sig_at();
    if let Some(b) = r.bytes(lead, (r.len().saturating_sub(lead).min(32)) as usize) {
        head[..b.len()].copy_from_slice(&b);
    }
    if !f.matches(&head) {
        // Movies and songs don't have to start with the header the
        // carver looks for.
        return if matches!(f.name(), "iso-bmff" | "mp3") {
            FileCheck::Unknown
        } else {
            FileCheck::Rejected("doesn't start like one")
        };
    }
    why::clear();
    match f.carve(r, 0) {
        Some(c) => FileCheck::Parsed(c),
        None => FileCheck::Rejected(why::take()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_block::MemSource;
    use foundling_testkit::samples;

    #[test]
    fn parallel_carving_matches_single_threaded() {
        let mut disk = vec![0u8; 4 << 20];
        let jpg = samples::jpeg(42, 640, 480, None);
        let pdf = samples::pdf(1, 1024);
        disk[4096..4096 + jpg.len()].copy_from_slice(&jpg);
        let off2 = (2 << 20) + 8192;
        disk[off2..off2 + pdf.len()].copy_from_slice(&pdf);

        let src = MemSource::new(disk);
        let space = SearchSpace::whole(src.len());
        let opts1 = CarveOptions { threads: Some(1), ..CarveOptions::default() };
        let opts4 = CarveOptions { threads: Some(4), ..CarveOptions::default() };
        let r1 = carve(&src, &space, opts1, &mut |_| ControlFlow::Continue(()));
        let r4 = carve(&src, &space, opts4, &mut |_| ControlFlow::Continue(()));
        assert_eq!(r1, r4);
        assert!(r1.iter().any(|c| c.format == "jpeg" && c.carved.check == Check::Verified));
        assert!(r1.iter().any(|c| c.format == "pdf"));
    }

    #[test]
    fn salvages_intact_exif_thumbnail_when_main_jpeg_is_overwritten() {
        let thumb = samples::jpeg(7, 160, 120, None);
        let main_jpg = samples::jpeg(8, 800, 600, None);

        // Minimal TIFF/EXIF header pointing IFD0 (1 tag Make) -> IFD1 (tags 513 & 514) to thumb.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II*\0");
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        // IFD0: 1 entry -> IFD1 at 26
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&271u16.to_le_bytes()); // Make
        tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        tiff.extend_from_slice(&4u32.to_le_bytes());
        tiff.extend_from_slice(b"Cam\0");
        tiff.extend_from_slice(&26u32.to_le_bytes()); // next IFD = 26
        // IFD1 at 26: 2 entries (513 offset, 514 len), thumb data starts at 56
        let thumb_off = 56u32;
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&513u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&thumb_off.to_le_bytes());
        tiff.extend_from_slice(&514u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&(thumb.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), thumb_off as usize);
        tiff.extend_from_slice(&thumb);

        let mut damaged_jpeg = Vec::new();
        damaged_jpeg.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        let app1_len = (2 + 6 + tiff.len()) as u16;
        damaged_jpeg.extend_from_slice(&app1_len.to_be_bytes());
        damaged_jpeg.extend_from_slice(b"Exif\0\0");
        damaged_jpeg.extend_from_slice(&tiff);
        // Append valid JPEG tables + frame + SOS header + initial entropy bytes, then overwrite tail with zeros.
        let sos_pos = main_jpg.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        let partial_end = (sos_pos + 256).min(main_jpg.len() - 64);
        damaged_jpeg.extend_from_slice(&main_jpg[2..partial_end]);
        damaged_jpeg.resize(damaged_jpeg.len() + 4096, 0x00);

        let mut disk = vec![0u8; 256 * 1024];
        disk[4096..4096 + damaged_jpeg.len()].copy_from_slice(&damaged_jpeg);
        let src = MemSource::new(disk);
        let found =
            carve(&src, &SearchSpace::whole(src.len()), CarveOptions::default(), &mut |_| ControlFlow::Continue(()));
        assert!(
            found.iter().any(|c| c.format == "jpeg" && !matches!(c.carved.check, Check::Verified | Check::StructureOk)),
            "expected damaged main jpeg: {found:?}"
        );
        let salvaged = found.iter().find(|c| c.format == "jpeg-exif-thumb").expect("expected salvaged EXIF thumbnail");
        assert_eq!(salvaged.carved.check, Check::Verified);
        assert_eq!(salvaged.carved.len, thumb.len() as u64);
        assert_eq!(salvaged.carved.title.as_deref(), Some("EXIF thumbnail"));
    }
}
