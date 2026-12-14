//! Movies in pieces: an MP4/MOV whose `mdat` was split by the file
//! system, or whose `moov` index ended up somewhere else.
//!
//! This works in the spirit of the JPEG gap search (`crate::bifragment`),
//! with the movie's own sample tables as the judge:
//!
//! 1. **The index.** If the `moov` is in the first piece (written at the
//!    start, "fast start"), it's used. Otherwise it's looked for: a camera
//!    writes it right after `mdat`, so in a later piece it sits at a block
//!    start plus the same remainder as the `mdat`'s end, up to
//!    [`GapLimits::max_gap`] after the first piece or
//!    [`GapLimits::max_gap_back`] before it. A candidate counts only if its
//!    samples tile this `mdat` exactly: every sample inside it, the last
//!    one ending exactly at its end.
//! 2. **Where it was split.** H.264/HEVC samples are chains of
//!    length-prefixed NAL units, so the first length field that is wrong
//!    shows where the first piece has gone bad. The split is a block
//!    boundary at or before it, and after the last length field that
//!    checked out.
//! 3. **Where the rest is.** With the `moov` found elsewhere, the split
//!    gives the last piece's start directly. With the `moov` in the first
//!    piece, block starts within reach are tried: the first sample after
//!    the split must be a clean NAL chain there, its length fields adding
//!    up to exactly that sample's size.
//! 4. **Proof.** The joined movie must have every remaining sample check
//!    out and carve as a whole, consistent ISO-BMFF file. At most
//!    [`GapLimits::max_validations`] two-piece joins (and as many again
//!    for three or more pieces) are checked per movie, following at most
//!    [`GapLimits::max_seams`] middle pieces across all candidates, and
//!    every candidate counts against [`GapLimits::max_candidates`] for
//!    the run.
//! 5. **Honesty about the seam.** Length fields are sparse (one per NAL
//!    unit, often tens of kilobytes apart), so the split is only known to
//!    lie between two of them. Every block boundary there is tried with the
//!    same next piece; if more than one fits, the bytes between can't be
//!    vouched for and the movie is reported damaged from the lowest one
//!    (it plays, with perhaps one frame wrong).
//!
//! **Three or more pieces.** When no two-piece join checks out, a piece
//! whose first sample checked out but that goes bad again is taken as a
//! middle piece: where it goes bad gives the next split, and the next
//! piece is found the same way (or, with the `moov` elsewhere, put where
//! the `moov` says the last piece starts). Up to [`GapLimits::max_pieces`]
//! pieces, following at most [`GapLimits::max_seams`] middle pieces and
//! three per split, never into what another found file holds. A middle
//! piece must hold at least one whole sample that checks out. Every seam
//! gets the same honesty as in 5: the movie is damaged from the lowest
//! point any seam could be.
//!
//! Not attempted: movies without H.264/HEVC video (their samples can't be
//! told from garbage) and a `moov` that isn't right after `mdat`. A lost
//! `moov` isn't rebuilt here: such movies stay "unplayable" until the
//! person repairs them with a reference video from the same camera (see
//! [`crate::rebuild`]).

use std::ops::Range;

use foundling_core::Extent;

use crate::formats::Bmff;
use crate::formats::bmff::{self, BoxHdr, Movie, Sample};
use crate::{Check, Format, GapLimits, GapStats, Reader, Reassembled, SearchSpace};

/// The longest `moov` looked at.
const MAX_MOOV: u64 = 64 << 20;

/// What the first piece says.
#[derive(Debug, Clone, Copy)]
struct Head {
    /// Stream offset of the movie.
    start: u64,
    mdat_data: u64,
    mdat_end: u64,
    /// The whole movie's length.
    len: u64,
}

/// Put back together a movie read from `start` in `r` that is damaged or
/// has no index. `None` if it can't be done soundly.
/// Pieces after the first are never taken from `claimed` (stream ranges
/// of `r` other files hold).
pub fn repair_movie(
    r: &Reader<'_>,
    start: u64,
    block: u64,
    limits: &GapLimits,
    stats: &mut GapStats,
    claimed: &[Range<u64>],
) -> Option<Reassembled> {
    if !limits.enabled || stats.candidates >= limits.max_candidates {
        return None;
    }
    let block = block.max(1);
    let (boxes, _, _) = bmff::top_boxes(r, start);
    let mdat = boxes.iter().find(|b| &b.ty == b"mdat")?;
    // The size the mdat claims, not what's left of the source.
    let declared = bmff::read_box(r, start, mdat.start, u64::MAX)?;
    if r.u32be(start + mdat.start)? == 0 {
        return None;
    }
    let mdat_data = mdat.start + mdat.header;
    let mdat_end = mdat.start + declared.size;
    let in_head = boxes.iter().find(|b| &b.ty == b"moov" && b.start < mdat.start).copied();
    stats.searches += 1;
    let mut left_count = limits.max_validations;
    let left = &mut left_count;
    let mut chain_validations = limits.max_validations;
    let mut seams_left = limits.max_seams;
    if let Some(moov) = in_head {
        let movie = bmff::parse_moov(r, start, &moov);
        let head = Head { start, mdat_data, mdat_end, len: mdat_end.max(moov.start + moov.size) };
        let samples = tiled(&movie, &head)?;
        let mut passed = Vec::new();
        if let Some(found) = search_tail(r, &head, &samples, block, limits, stats, left, claimed, &mut passed) {
            return Some(found);
        }
        // Not two pieces: maybe more, starting with one of the second
        // pieces whose first sample checked out.
        let mut c = Chain::new(
            r,
            &head,
            &samples,
            block,
            limits,
            stats,
            claimed,
            None,
            &mut chain_validations,
            &mut seams_left,
        );
        return c.first(Some(passed));
    }
    let head = Head { start, mdat_data, mdat_end, len: 0 };
    // Look for the moov at positions with the mdat end's remainder.
    let rem = (start + mdat_end) % block;
    let fwd_lo = start + mdat_end + block;
    let fwd_hi = (start + mdat_end).saturating_add(limits.max_gap).min(r.len());
    let back_lo = start.saturating_sub(limits.max_gap_back);
    let back = (back_lo / block * block + rem..start).step_by(block as usize);
    for p in (fwd_lo..fwd_hi).step_by(block as usize).chain(back) {
        if stats.candidates >= limits.max_candidates {
            return None;
        }
        stats.candidates += 1;
        if r.array::<4>(p + 4) != Some(*b"moov") {
            continue;
        }
        let Some(size) = r.u32be(p).map(u64::from).filter(|s| (16..=MAX_MOOV).contains(s)) else { continue };
        if p + size > r.len() {
            continue;
        }
        let movie = bmff::parse_moov(r, 0, &BoxHdr { ty: *b"moov", start: p, size, header: 8 });
        let head = Head { len: mdat_end + size, ..head };
        let Some(samples) = tiled(&movie, &head) else { continue };
        if *left > 0
            && let Some(found) = join_at_moov(r, &head, &samples, p, block, stats, left, claimed)
        {
            return Some(found);
        }
        // Not two pieces: maybe more, the last of them ending in this moov.
        if chain_validations > 0 && seams_left > 0 {
            let mut c = Chain::new(
                r,
                &head,
                &samples,
                block,
                limits,
                stats,
                claimed,
                Some(p),
                &mut chain_validations,
                &mut seams_left,
            );
            if let Some(found) = c.first(None) {
                return Some(found);
            }
        }
        if *left == 0 && (chain_validations == 0 || seams_left == 0) {
            break;
        }
    }
    None
}

/// The samples, if they tile this mdat exactly and some can be checked.
fn tiled(movie: &Movie, head: &Head) -> Option<Vec<Sample>> {
    let samples = movie.samples()?;
    let inside = samples
        .iter()
        .all(|s| s.offset >= head.mdat_data && s.offset.checked_add(s.size).is_some_and(|e| e <= head.mdat_end));
    let last = samples.iter().map(|s| s.offset.saturating_add(s.size)).max()?;
    (inside && last == head.mdat_end && samples.iter().any(|s| s.nal.is_some())).then_some(samples)
}

/// Where the first piece may end: block boundaries in `(floor, top]`.
/// `top` is the last one at or before the first bad NAL length field in
/// the first piece (the end of the `mdat` if there is none); `floor` is
/// the last length field before it that checked out.
#[derive(Debug, Clone, Copy)]
struct Window {
    floor: u64,
    top: u64,
}

fn window(r: &Reader<'_>, head: &Head, samples: &[Sample], block: u64) -> Option<Window> {
    let bad = bmff::first_bad_sample(r, head.start, samples, r.len() - head.start).unwrap_or(head.mdat_end);
    let checked = |s: &&Sample| s.nal.is_some();
    // The sample holding the bad field, if its first field checked out;
    // otherwise the checked sample before it.
    let floor = samples
        .iter()
        .filter(checked)
        .filter(|s| s.offset < bad)
        .map(|s| s.offset)
        .max()
        .unwrap_or(head.mdat_data)
        .max(head.mdat_data);
    // The bad byte may be anywhere in the length field and NAL header read there.
    let top = (bad + 6).min(head.mdat_end) / block * block;
    (top > floor).then_some(Window { floor, top })
}

/// The moov was found at stream offset `p`, which fixes where every byte
/// after the split is: the second piece starts at `p - (mdat_end - k)`.
#[allow(clippy::too_many_arguments)]
fn join_at_moov(
    r: &Reader<'_>,
    head: &Head,
    samples: &[Sample],
    p: u64,
    block: u64,
    stats: &mut GapStats,
    left: &mut u32,
    claimed: &[Range<u64>],
) -> Option<Reassembled> {
    let w = window(r, head, samples, block)?;
    let k = w.top;
    let g = p.checked_sub(head.mdat_end - k)?;
    let tail = head.len - k;
    if !(g >= head.start + k || g + tail <= head.start) || overlaps(claimed, g..g + tail) {
        return None;
    }
    let found = validate(r, head, samples, k, g, stats, left)?;
    Some(narrow(r, head, samples, w, block, found))
}

/// The moov is in the first piece: look for the second piece's start.
/// Second pieces whose first sample checked out but that didn't make a
/// whole movie go to `passed`, as candidate middle pieces.
#[allow(clippy::too_many_arguments)]
fn search_tail(
    r: &Reader<'_>,
    head: &Head,
    samples: &[Sample],
    block: u64,
    limits: &GapLimits,
    stats: &mut GapStats,
    left: &mut u32,
    claimed: &[Range<u64>],
    passed: &mut Vec<u64>,
) -> Option<Reassembled> {
    let w = window(r, head, samples, block)?;
    let k = w.top;
    // The first checkable sample starting at or after the split.
    let probe = samples.iter().find(|s| s.nal.is_some() && s.offset >= k)?;
    let nal = probe.nal?;
    let tail = head.len - k;
    let fwd = (head.start + k..(head.start + k).saturating_add(limits.max_gap).min(r.len())).step_by(block as usize);
    let back_lo = head.start.saturating_sub(limits.max_gap_back).next_multiple_of(block);
    let back = (back_lo..head.start).step_by(block as usize).filter(|g| g + tail <= head.start);
    for g in fwd.chain(back) {
        if stats.candidates >= limits.max_candidates {
            return None;
        }
        stats.candidates += 1;
        if bmff::check_sample(r, g + (probe.offset - k), probe.size, nal).is_err() {
            continue;
        }
        if overlaps(claimed, g..g + tail) {
            // A middle piece may still end before what another file holds.
            if !overlaps(claimed, g..g + (probe.offset + probe.size - k)) && passed.len() < MAX_PASSED {
                passed.push(g);
            }
            continue;
        }
        if let Some(found) = validate(r, head, samples, k, g, stats, left) {
            return Some(narrow(r, head, samples, w, block, found));
        }
        if passed.len() < MAX_PASSED {
            passed.push(g);
        }
        if *left == 0 {
            return None;
        }
    }
    None
}

/// At most this many block boundaries below the first found split are
/// checked for being just as good.
const MAX_WINDOW: u64 = 4096;

/// A join at the top of the window checked out. The true split may be
/// anywhere in the window where no NAL length field tells the pieces
/// apart: find how far down it could be. If it could be lower, the bytes
/// between can't be vouched for, and the movie is reported damaged from
/// the lowest possible split.
fn narrow(
    r: &Reader<'_>,
    head: &Head,
    samples: &[Sample],
    w: Window,
    block: u64,
    mut found: Reassembled,
) -> Reassembled {
    let k_top = found.split;
    let delta = found.second.start as i128 - k_top as i128;
    let near: Vec<Sample> = samples
        .iter()
        .filter(|s| s.nal.is_some() && s.offset < k_top.saturating_add(8) && s.offset.saturating_add(s.size) > w.floor)
        .copied()
        .collect();
    let mut lowest = k_top;
    let mut k = k_top;
    let mut steps = 0;
    while k >= w.floor.saturating_add(block) && steps < MAX_WINDOW {
        k -= block;
        steps += 1;
        let Ok(g) = u64::try_from(k as i128 + delta) else { break };
        let space = r.space();
        let mut extents = space.extents(head.start, k);
        extents.extend(space.extents(g, head.len - k));
        let joined = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let jr = Reader::new(r.source(), &joined);
        if joined.len() != head.len || bmff::first_bad_sample(&jr, 0, &near, head.len).is_some() {
            break;
        }
        lowest = k;
    }
    if lowest < k_top {
        found.carved.check = Check::DamagedFrom { intact: lowest };
    }
    found
}

/// Join the first `k` bytes with the rest from `g`, and check it all.
fn validate(
    r: &Reader<'_>,
    head: &Head,
    samples: &[Sample],
    k: u64,
    g: u64,
    stats: &mut GapStats,
    left: &mut u32,
) -> Option<Reassembled> {
    if *left == 0 {
        return None;
    }
    *left -= 1;
    stats.validations += 1;
    let tail = head.len - k;
    if g + tail > r.len() {
        return None;
    }
    let space = r.space();
    let mut extents = space.extents(head.start, k);
    extents.extend(space.extents(g, tail));
    let joined = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
    let jr = Reader::new(r.source(), &joined);
    let rest: Vec<Sample> = samples.iter().filter(|s| s.offset.saturating_add(s.size) > k).copied().collect();
    if bmff::first_bad_sample(&jr, 0, &rest, head.len).is_some() {
        return None;
    }
    let carved = Bmff.carve(&jr, 0)?;
    if carved.len != head.len || carved.check != Check::StructureOk || jr.first_missing(&extents).is_some() {
        return None;
    }
    stats.reassembled += 1;
    Some(Reassembled { extents, split: k, second: g..g + tail, rest: vec![g..g + tail], pieces: 2, carved })
}

/// Whether `r` meets any of `claimed`.
fn overlaps(claimed: &[Range<u64>], r: Range<u64>) -> bool {
    claimed.iter().any(|c| c.start < r.end && r.start < c.end)
}

/// The most second pieces kept as candidate middle pieces.
const MAX_PASSED: usize = 64;
/// The most middle pieces whose first sample checked out tried per piece.
const MAX_BRANCHES: usize = 3;

/// Movies in three or more pieces: each piece found the way the second
/// one is, from where the one before goes bad.
struct Chain<'a, 'r> {
    r: &'a Reader<'r>,
    head: &'a Head,
    samples: &'a [Sample],
    block: u64,
    limits: &'a GapLimits,
    stats: &'a mut GapStats,
    claimed: &'a [Range<u64>],
    /// Stream offset of the moov, when it isn't in the first piece: it
    /// ends the last piece, which fixes where that piece starts.
    anchor: Option<u64>,
    validations_left: &'a mut u32,
    seams_left: &'a mut u32,
}

/// A piece: stream offset in `r`, and length.
type Piece = (u64, u64);

impl<'a, 'r> Chain<'a, 'r> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        r: &'a Reader<'r>,
        head: &'a Head,
        samples: &'a [Sample],
        block: u64,
        limits: &'a GapLimits,
        stats: &'a mut GapStats,
        claimed: &'a [Range<u64>],
        anchor: Option<u64>,
        validations_left: &'a mut u32,
        seams_left: &'a mut u32,
    ) -> Self {
        Self { r, head, samples, block, limits, stats, claimed, anchor, validations_left, seams_left }
    }

    /// Start from the first piece. `given`: second pieces already known
    /// to start well; otherwise they're looked for.
    fn first(&mut self, given: Option<Vec<u64>>) -> Option<Reassembled> {
        if self.limits.max_pieces < 3 {
            return None;
        }
        let w = window(self.r, self.head, self.samples, self.block)?;
        let found = self.next(&[], &[], self.head.start, 0, w, given)?;
        self.stats.reassembled += 1;
        self.stats.multi += 1;
        Some(found)
    }

    /// Whether `g..end` is free for a piece after `pieces`.
    fn free(&self, pieces: &[Piece], g: u64, end: u64) -> bool {
        end <= self.r.len() && !overlaps(self.claimed, g..end) && !pieces.iter().any(|&(p, n)| p < end && g < p + n)
    }

    /// The physical extents of `pieces`.
    fn extents(&self, pieces: &[Piece]) -> Vec<Extent> {
        let space = self.r.space();
        pieces.iter().flat_map(|&(g, n)| space.extents(g, n)).collect()
    }

    /// Where the free room starting at `g` ends: the first byte another
    /// file or an earlier piece holds.
    fn room(&self, pieces: &[Piece], g: u64) -> u64 {
        let taken = self.claimed.iter().cloned().chain(pieces.iter().map(|&(p, n)| p..p + n));
        taken.filter(|t| t.end > g).map(|t| t.start.max(g)).min().unwrap_or(u64::MAX).min(self.r.len())
    }

    /// The open piece starts at `g`, `base` bytes into the movie, after
    /// `closed`; `floors` holds, for each seam so far, the lowest it could
    /// be. Prove the movie whole, or find where the open piece ends and
    /// what follows it.
    fn open(&mut self, closed: &[Piece], floors: &[u64], g: u64, base: u64) -> Option<Reassembled> {
        let head = *self.head;
        // The open piece can't run into another file or an earlier piece.
        let reach = base + (self.room(closed, g) - g);
        let mut pieces = closed.to_vec();
        pieces.push((g, head.len - base));
        let extents = self.extents(&pieces);
        let joined = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let jr = Reader::new(self.r.source(), &joined);
        let rest: Vec<Sample> =
            self.samples.iter().filter(|s| s.offset.saturating_add(s.size) > base).copied().collect();
        let bad = if joined.len() == head.len {
            bmff::first_bad_sample(&jr, 0, &rest, head.len)
        } else {
            Some(bmff::first_bad_sample(&jr, 0, &rest, joined.len()).unwrap_or(joined.len()))
        };
        let bad = match bad {
            None if reach >= head.len => return self.prove(&pieces, floors, &jr, extents),
            None => reach,
            Some(b) => b.min(reach),
        };
        // A middle piece: it must hold at least one whole checked sample.
        if !rest
            .iter()
            .any(|s| s.nal.is_some() && s.offset >= base && s.offset.checked_add(s.size).is_some_and(|e| e <= bad))
        {
            return None;
        }
        let w = window_at(self.samples, &head, base, bad, self.block)?;
        self.next(closed, floors, g, base, w, None)
    }

    /// The open piece at `g` (`base` bytes in) ends in window `w`: close
    /// it at the top of the window and look for the next piece.
    fn next(
        &mut self,
        closed: &[Piece],
        floors: &[u64],
        g: u64,
        base: u64,
        w: Window,
        given: Option<Vec<u64>>,
    ) -> Option<Reassembled> {
        let head = *self.head;
        let k = w.top;
        let mut closed = closed.to_vec();
        closed.push((g, k - base));
        let mut floors = floors.to_vec();
        floors.push(w.floor);
        if closed.len() + 1 > self.limits.max_pieces as usize {
            return None;
        }
        let tail = head.len - k;
        // With the moov found elsewhere, the last piece's start is known.
        let anchored = self.anchor.and_then(|p| p.checked_sub(head.mdat_end - k));
        if let Some(a) = anchored
            && closed.len() >= 2
            && self.free(&closed, a, a + tail)
            && let Some(found) = self.open(&closed, &floors, a, k)
        {
            return Some(found);
        }
        // Otherwise block starts within reach, judged by the first sample
        // after the split.
        let probe = *self.samples.iter().find(|s| s.nal.is_some() && s.offset >= k)?;
        let nal = probe.nal?;
        let block = self.block;
        let here = g + (k - base);
        let counted = given.is_none();
        let cands: Vec<u64> = match given {
            Some(v) => v,
            None => {
                let fwd = (here..here.saturating_add(self.limits.max_gap).min(self.r.len())).step_by(block as usize);
                let lo = g.saturating_sub(self.limits.max_gap_back).next_multiple_of(block);
                fwd.chain((lo..g).step_by(block as usize)).collect()
            }
        };
        let mut tried = 0;
        for c in cands {
            if self.stats.candidates >= self.limits.max_candidates || *self.seams_left == 0 {
                return None;
            }
            if counted {
                self.stats.candidates += 1;
            }
            let Some(probe_end) = probe.offset.checked_add(probe.size) else { continue };
            if Some(c) == anchored || !self.free(&closed, c, c.saturating_add(probe_end.saturating_sub(k))) {
                continue;
            }
            if bmff::check_sample(self.r, c + (probe.offset - k), probe.size, nal).is_err() {
                continue;
            }
            *self.seams_left -= 1;
            self.stats.seams += 1;
            if let Some(found) = self.open(&closed, &floors, c, k) {
                return Some(found);
            }
            tried += 1;
            if tried >= MAX_BRANCHES {
                break;
            }
        }
        None
    }

    /// The pieces make a whole movie: every sample after the first piece
    /// checks out and it carves as one consistent file.
    fn prove(
        &mut self,
        pieces: &[Piece],
        floors: &[u64],
        jr: &Reader<'_>,
        extents: Vec<Extent>,
    ) -> Option<Reassembled> {
        if pieces.len() < 3 || *self.validations_left == 0 {
            return None;
        }
        *self.validations_left -= 1;
        self.stats.validations += 1;
        let head = *self.head;
        let k1 = pieces[0].1;
        let rest: Vec<Sample> = self.samples.iter().filter(|s| s.offset.saturating_add(s.size) > k1).copied().collect();
        if bmff::first_bad_sample(jr, 0, &rest, head.len).is_some() {
            return None;
        }
        let carved = Bmff.carve(jr, 0)?;
        if carved.len != head.len || carved.check != Check::StructureOk || jr.first_missing(&extents).is_some() {
            return None;
        }
        let rest: Vec<Range<u64>> = pieces[1..].iter().map(|&(g, n)| g..g.saturating_add(n)).collect();
        let mut found =
            Reassembled { extents, split: k1, second: rest[0].clone(), pieces: pieces.len() as u32, rest, carved };
        self.doubt(pieces, floors, &mut found);
        Some(found)
    }

    /// Length fields are sparse, so each seam is only known to lie
    /// between the last one before it (`floors`) and where it was put.
    /// Every block boundary there is tried with the same pieces; if a lower
    /// one fits too, the bytes between can't be vouched for, and the movie
    /// is reported damaged from the lowest such point, never whole.
    fn doubt(&self, pieces: &[Piece], floors: &[u64], found: &mut Reassembled) {
        let head = *self.head;
        let mut lowest = u64::MAX;
        let mut k_top = 0u64;
        for j in 1..pieces.len() {
            k_top = k_top.saturating_add(pieces[j - 1].1);
            let floor = floors.get(j - 1).copied().unwrap_or(k_top);
            let near: Vec<Sample> = self
                .samples
                .iter()
                .filter(|s| {
                    s.nal.is_some() && s.offset < k_top.saturating_add(8) && s.offset.saturating_add(s.size) > floor
                })
                .copied()
                .collect();
            let mut k = k_top;
            let mut steps = 0;
            while k >= floor.saturating_add(self.block) && steps < MAX_WINDOW {
                k -= self.block;
                steps += 1;
                let d = k_top - k;
                let (Some(prev), Some(g)) = (pieces[j - 1].1.checked_sub(d), pieces[j].0.checked_sub(d)) else {
                    break;
                };
                let mut alt = pieces.to_vec();
                alt[j - 1].1 = prev;
                alt[j] = (g, pieces[j].1 + d);
                let ext = self.extents(&alt);
                let joined = SearchSpace::chain(ext.iter().map(|e| e.offset..e.end()));
                let jr = Reader::new(self.r.source(), &joined);
                if joined.len() != head.len || bmff::first_bad_sample(&jr, 0, &near, head.len).is_some() {
                    break;
                }
                lowest = lowest.min(k);
            }
        }
        if lowest < head.len {
            found.carved.check = Check::DamagedFrom { intact: lowest };
        }
    }
}

/// Where a piece starting `base` bytes into the movie may end, given the
/// first bad NAL length field `bad` (see [`window`]).
fn window_at(samples: &[Sample], head: &Head, base: u64, bad: u64, block: u64) -> Option<Window> {
    let floor = samples
        .iter()
        .filter(|s| s.nal.is_some() && s.offset < bad)
        .map(|s| s.offset)
        .max()
        .unwrap_or(head.mdat_data)
        .max(head.mdat_data)
        .max(base);
    let top = base + ((bad + 6).min(head.mdat_end) - base) / block * block;
    (top > floor && top > base).then_some(Window { floor, top })
}
