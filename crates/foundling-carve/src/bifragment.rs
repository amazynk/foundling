//! Bifragment gap carving for JPEG (Garfinkel, DFRWS 2007).
//! When a photo stops decoding part-way through, it was
//! probably split there, and the rest continues at a later (or earlier)
//! cluster. Then, when two pieces don't do it, the same step repeated, one
//! seam at a time, for up to [`GapLimits::max_pieces`] pieces.
//!
//! 1. **Where it was split.** The structure walk (restart markers, another
//!    file's header, zero runs) or, failing that, a check of every Huffman
//!    code gives the first byte that is wrong. The split is at a block
//!    boundary at or before it, after the last good restart marker but one.
//!    A handful of block boundaries are tried, nearest first.
//! 2. **Where the rest is.** Every block start within reach of the split is
//!    a candidate. One linear pass over that stretch notes every marker, and
//!    each candidate is judged by what follows it: the data must run, with
//!    restart markers in sequence and nothing a JPEG can't contain, to an
//!    EOI. Its first restart marker must be the one the first piece expects
//!    next, and the number of markers up to EOI must be exactly the number
//!    still missing. Random data, other files and other photos almost never
//!    pass this.
//! 3. **Proof.** A candidate that passes is joined to the first piece and
//!    checked in full: structure to EOI, a full decode, and every Huffman
//!    code of the scan, with each restart interval holding exactly the right
//!    number of MCUs. Only then is it accepted.
//!
//! **Three or more pieces.** Without restart markers, the markerless
//! search ranks candidate runs and checks whole two- and three-piece
//! chains. With restart markers, each interval provides a local check.
//! The same pass also notes runs ending before EOI as possible middle
//! pieces. They are joined one seam at a time.
//!
//! - **The seam.** Decoding resumes at the restart marker before the split
//!   (where the decoder's state is known: it resets there) and runs on into
//!   the candidate. The interval holding the seam must hold exactly the
//!   right number of MCUs, end on the marker the photo expects, and be
//!   padded the way the encoder pads; the next interval must fit too. A
//!   quick check decodes just those two, at most 4096 per photo; one that
//!   passes is decoded as far as it fits, which is where the piece goes
//!   bad, and the next piece is looked for from there the same way.
//! - **Where pieces can start.** Every piece starts on a cluster boundary
//!   and every piece but the last is whole clusters
//!   ([`GapLimits::min_cluster`], 4 KiB). And a piece starts where the data
//!   was cut: the restart interval that holds its first byte doesn't
//!   decode as one exact interval of this photo. The inside of a photo, a
//!   lookalike from the same camera above all, decodes exactly, so it is
//!   never taken for a piece start. Pieces are never taken from what
//!   another found file holds, nor from this photo's own pieces.
//! - **Proof and doubt.** The joined photo must check out in full, as
//!   above. The search then goes on (within budget) for another join that
//!   also checks out: if one does, with different bytes, neither can be
//!   vouched for, and the photo is damaged from the first byte where they
//!   differ. Likewise if moving any seam by a block either way also gives
//!   a photo that checks out with different bytes. Never whole on a guess.
//!
//! This is sequential, greedy gap carving with the format's own decoder as
//! the only judge: Garfinkel's bifragment carving repeated, as Cohen's
//! "mapping functions" generalise it (both published 2007). It doesn't
//! score blocks by pixel content, and it isn't Pal, Sencar and Memon's
//! sequential hypothesis testing (US 8,407,192) or parallel unique path reassembly.
//!
//! All of it is bounded: how far to look, how many splits, how many full
//! checks, how many seams are followed per photo ([`GapLimits::max_seams`],
//! each a further pass), and a budget of candidates for a whole run, so a
//! card full of noise or broken photos can't make the search explode.

use std::ops::Range;

use foundling_core::Extent;

use crate::formats::any_header;
use crate::formats::jpeg::{self, Damage};
use crate::formats::jpeg_huff::{Progress, ScanSpec, verify_from};
use crate::{Carved, Check, Reader, SearchSpace};

mod markerless;

/// How far the gap search may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GapLimits {
    /// Search for a second piece at all.
    pub enabled: bool,
    /// How far after a piece the next one may start, in bytes of the
    /// search space.
    pub max_gap: u64,
    /// How far before a piece the next one may start.
    pub max_gap_back: u64,
    /// The longest last piece looked for.
    pub max_tail: u64,
    /// How many split points to try per piece.
    pub max_splits: usize,
    /// How many joined files to check in full per file (and as many again
    /// when looking for three or more pieces).
    pub max_validations: u32,
    /// Candidate checks allowed in a whole run, over all files.
    pub max_candidates: u64,
    /// The most pieces one file is put back together from. 2 turns the
    /// search for three or more pieces off.
    pub max_pieces: u32,
    /// How many middle pieces whose seam checks out are followed per file,
    /// when looking for three or more pieces. Each costs a search for the
    /// piece after it.
    pub max_seams: u32,
    /// The smallest cluster assumed when following JPEG restart intervals:
    /// every piece then starts at a multiple of it on the disk, and every
    /// piece but the last is a whole number of them. 4 KiB holds for
    /// FAT32 and exFAT cards and NTFS drives alike.
    pub min_cluster: u64,
    /// How many bytes, per file, may be decoded or run through a CRC to
    /// check markerless JPEGs, bzip2 files and PNGs. The layout search
    /// also bounds the sum of the candidate input lengths by this value.
    pub max_seam_bytes: u64,
}

impl Default for GapLimits {
    fn default() -> Self {
        Self {
            enabled: true,
            max_gap: 16 << 20,
            max_gap_back: 8 << 20,
            max_tail: 16 << 20,
            max_splits: 8,
            max_validations: 8,
            max_candidates: 1 << 22,
            max_pieces: 6,
            max_seams: 16,
            min_cluster: 4096,
            max_seam_bytes: 64 << 20,
        }
    }
}

/// What the gap search did, for tests and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GapStats {
    /// Files a second piece was looked for.
    pub searches: u64,
    /// Candidate positions for a next piece that were checked.
    pub candidates: u64,
    /// Joined files checked in full.
    pub validations: u64,
    /// Files put back together.
    pub reassembled: u64,
    /// Seams to a candidate middle piece checked (three or more pieces).
    pub seams: u64,
    /// Files put back together from three or more pieces.
    pub multi: u64,
}

/// A file put back together from two or more pieces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reassembled {
    /// Physical extents in file order: the first piece, then the others.
    pub extents: Vec<Extent>,
    /// Length of the first piece.
    pub split: u64,
    /// Stream offset of the second piece in the candidate space.
    pub second: Range<u64>,
    /// Stream offsets of every piece after the first, in file order (the
    /// second piece first). Nothing else may be carved from them.
    pub rest: Vec<Range<u64>>,
    /// How many pieces: 2 or more.
    pub pieces: u32,
    /// The joined file, as its format sees it.
    pub carved: Carved,
}

impl Reassembled {
    /// The first byte where two joins of the photo differ.
    pub(crate) fn first_difference(&self, b: &Self, source: &dyn foundling_block::BlockSource) -> u64 {
        let ra = SearchSpace::chain(self.extents.iter().map(|e| e.offset..e.end()));
        let rb = SearchSpace::chain(b.extents.iter().map(|e| e.offset..e.end()));
        let (x, y) = (Reader::new(source, &ra), Reader::new(source, &rb));
        let len = ra.len().min(rb.len());
        let mut at = 0;
        while at < len {
            let n = (len - at).min(1 << 16);
            match (x.bytes(at, n as usize), y.bytes(at, n as usize)) {
                (Some(p), Some(q)) => {
                    if x.first_missing(&self.extents).is_some() || y.first_missing(&b.extents).is_some() {
                        return at;
                    }
                    if let Some(i) = p.iter().zip(&q).position(|(u, v)| u != v) {
                        return at + i as u64;
                    }
                }
                _ => return at,
            }
            at += n;
        }
        len
    }
}

/// Put back together a JPEG whose data, read from `start` in `head`, goes
/// bad part-way. Further pieces are looked for in `space` (sorted, usually
/// the free space), at multiples of `block`, never inside `claimed`
/// (stream ranges of `space` other files hold). `None` if the photo is
/// intact, can't be judged, or no join proves itself.
pub fn reassemble_jpeg(
    head: &Reader<'_>,
    start: u64,
    space: &SearchSpace,
    block: u64,
    limits: &GapLimits,
    stats: &mut GapStats,
    claimed: &[Range<u64>],
) -> Option<Reassembled> {
    if !limits.enabled || stats.candidates >= limits.max_candidates {
        return None;
    }
    let damage = jpeg::find_damage(head, start)?;
    let mut s = Search {
        head,
        start,
        space,
        cand: Reader::new(head.source(), space),
        block: block.max(1),
        limits,
        stats,
        claimed,
        d: &damage,
        ones: false,
        validations_left: limits.max_validations,
        seams_left: limits.max_seams,
        checks_left: MAX_SEAM_CHECKS,
        chains: Vec::new(),
    };
    s.run()
}

/// One split point to try: where the piece being extended ends.
struct Split {
    /// Length of the file up to the split (all pieces so far).
    k: u64,
    /// The first restart marker the next piece must start with.
    next_rst: u8,
    /// Restart markers still to come; `None` without restart markers.
    remaining: Option<u64>,
    /// Lowest stream offset in `space` the next piece may start at.
    g_min: u64,
    /// Physical extents of the file up to the split.
    prefix: Vec<Extent>,
    /// Where the restart interval holding the split starts (offset in
    /// the file), and how many MCUs the scan still holds there.
    interval: u64,
    left: u64,
    /// Stream ranges of `space` the next piece must stay out of: other
    /// files, and this file's pieces so far. Sorted.
    taken: Vec<Range<u64>>,
    /// The split falls on a cluster boundary on the disk
    /// ([`GapLimits::min_cluster`]), as it must for a join of three or
    /// more pieces.
    aligned: bool,
}

impl Split {
    /// Whether `g..end` of `space` is free for this file's next piece.
    fn free(&self, g: u64, end: u64) -> bool {
        !self.taken.iter().any(|t| t.start < end && g < t.end)
    }

    /// Where the free room starting at `g` ends.
    fn room(&self, g: u64) -> u64 {
        self.taken.iter().filter(|t| t.start > g).map(|t| t.start).min().unwrap_or(u64::MAX)
    }
}

/// The pieces joined so far; the last one (the open piece) goes bad.
struct Level {
    /// Physical extents of the pieces before the open one.
    closed: Vec<Extent>,
    /// Length of the first piece, once closed.
    first_len: Option<u64>,
    /// Stream ranges of the closed pieces after the first.
    rest: Vec<Range<u64>>,
    /// Offset in the file where the open piece starts, and its stream
    /// offset in `space` (`None`: it's the first piece, read from `head`).
    base: u64,
    open_at: Option<u64>,
    /// Offset in the file of the first byte known to be wrong.
    bad: u64,
    /// Offsets in the file of the good restart markers before `bad`.
    rsts: Vec<u64>,
    /// Pieces so far, the open one included.
    pieces: u32,
}

/// A piece that runs cleanly, restart markers in sequence, from `g` until
/// something a JPEG can't hold at `end`: a middle piece, maybe.
struct Partial {
    split: usize,
    g: u64,
    end: u64,
}

/// A join that checked out in full.
struct Join {
    split: usize,
    g: u64,
    tail: u64,
    extents: Vec<Extent>,
    carved: Carved,
}

/// The most candidate middle pieces noted per piece.
const MAX_PARTIALS: usize = 4096;
/// The most middle pieces whose seam checked out tried per piece.
const MAX_BRANCHES: usize = 3;
/// The most seams checked per file. Each check decodes two restart
/// intervals or so, read from at most [`QUICK`] bytes of the candidate.
const MAX_SEAM_CHECKS: u32 = 4096;
const QUICK: u64 = 256 << 10;

struct Search<'a, 'r> {
    head: &'a Reader<'r>,
    start: u64,
    space: &'a SearchSpace,
    cand: Reader<'a>,
    block: u64,
    limits: &'a GapLimits,
    stats: &'a mut GapStats,
    claimed: &'a [Range<u64>],
    d: &'a Damage,
    /// The encoder pads restart intervals with one-bits.
    ones: bool,
    validations_left: u32,
    seams_left: u32,
    checks_left: u32,
    /// Joins of three or more pieces that checked out in full: two that
    /// differ mean neither can be vouched for.
    chains: Vec<Reassembled>,
}

impl Search<'_, '_> {
    fn spec(&self) -> &ScanSpec {
        &self.d.spec
    }

    fn restart(&self) -> u64 {
        u64::from(self.d.trace.restart)
    }

    fn run(&mut self) -> Option<Reassembled> {
        let first = Level {
            closed: Vec::new(),
            first_len: None,
            rest: Vec::new(),
            base: 0,
            open_at: None,
            bad: self.d.at,
            rsts: self.d.trace.rsts.clone(),
            pieces: 1,
        };
        let splits = self.splits(&first);
        if splits.is_empty() {
            return None;
        }
        self.stats.searches += 1;
        // Two pieces, exactly as the plain bifragment search: the first
        // join that checks out in full.
        let more = self.restart() > 0 && self.limits.max_pieces > 2;
        if more {
            self.ones = self.pads_with_ones();
        }
        let mut partials = Vec::new();
        if let Some(j) = self.scan(&first, &splits, more.then_some(&mut partials)) {
            self.stats.reassembled += 1;
            return Some(self.finish(&first, &splits[j.split], j));
        }
        if self.restart() == 0 {
            self.validations_left = self.limits.max_validations;
            return self.markerless();
        }
        if !more || partials.is_empty() {
            return None;
        }
        // Three or more pieces, one seam at a time, on a cluster grid.
        let c = self.limits.min_cluster.max(1);
        if self.head.space().to_physical(self.start).is_none_or(|p| !p.is_multiple_of(c)) {
            return None;
        }
        self.validations_left = self.limits.max_validations;
        self.descend(&first, &splits, partials);
        let mut chains = std::mem::take(&mut self.chains);
        let mut found = chains.first().cloned()?;
        self.stats.reassembled += 1;
        self.stats.multi += 1;
        // Two different photos that check out: only what they agree on can
        // be vouched for. (The same bytes twice, a copy, is no doubt.)
        let differ = chains.get(1).map(|other| found.first_difference(other, self.head.source()));
        match differ {
            Some(intact) if intact < found.carved.len => found.carved.check = Check::DamagedFrom { intact },
            _ => self.seam_doubt(&mut found),
        }
        chains.clear();
        Some(found)
    }

    /// Whether the photo's first restart interval is padded with one-bits.
    fn pads_with_ones(&self) -> bool {
        let t = &self.d.trace;
        let Some(&first) = t.rsts.first() else { return false };
        let Some(data) = self.head.bytes(self.start + t.entropy_start, (first - t.entropy_start) as usize) else {
            return false;
        };
        let p = verify_from(&data, self.spec(), t.restart, 0, self.spec().mcus, false, None);
        p.intervals == 1 && p.pads_ones == 1
    }

    /// Bytes `from..to` of the file, both in the open piece of `lv`.
    fn open_bytes(&self, lv: &Level, from: u64, to: u64) -> Option<Vec<u8>> {
        let n = usize::try_from(to.checked_sub(from)?).ok()?;
        match lv.open_at {
            None => self.head.bytes(self.start + from, n),
            Some(g) => self.cand.bytes(g + from.checked_sub(lv.base)?, n),
        }
    }

    /// Physical extents of the open piece of `lv` from its start to `k`.
    fn open_extents(&self, lv: &Level, k: u64) -> Vec<Extent> {
        match lv.open_at {
            None => self.head.space().extents(self.start + lv.base, k - lv.base),
            Some(g) => self.space.extents(g, k - lv.base),
        }
    }

    /// Where the open piece of `lv` may end: block boundaries (counted
    /// from the piece's start) at or before its first bad byte, after its
    /// last good restart marker but one.
    fn splits(&self, lv: &Level) -> Vec<Split> {
        let t = &self.d.trace;
        let restart = self.restart();
        let mcus = self.spec().mcus;
        let total_rsts = if restart > 0 { mcus.div_ceil(restart).saturating_sub(1) } else { 0 };
        let floor = match lv.rsts.len() {
            n if n >= 2 => lv.rsts[n - 2] + 2,
            1 => lv.rsts[0] + 2,
            _ => t.entropy_start,
        }
        .max(t.entropy_start)
        .max(lv.base);
        // Without restart markers a wrong split can't be told from a right
        // one until the full check, so fewer are tried.
        let max_splits = if restart > 0 { self.limits.max_splits } else { self.limits.max_splits.min(2) };
        let block = self.block;
        let lo = self.space.len().min(self.span_lo(lv));
        let mut out = Vec::new();
        let mut k = lv.base + (lv.bad.saturating_sub(lv.base)) / block * block;
        while k > floor && out.len() < max_splits {
            let n = lv.rsts.partition_point(|&p| p + 2 <= k);
            let mut prefix = lv.closed.clone();
            prefix.extend(self.open_extents(lv, k));
            let len: u64 = prefix.iter().map(|e| e.len).sum();
            if let (true, Some(phys_end)) = (len == k, prefix.last().map(Extent::end)) {
                let mut taken: Vec<Range<u64>> = self
                    .claimed
                    .iter()
                    .filter(|c| c.end > lo)
                    .cloned()
                    .chain(
                        prefix
                            .iter()
                            .map(|e| self.space.stream_at_or_after(e.offset)..self.space.stream_at_or_after(e.end())),
                    )
                    .filter(|r| r.start < r.end)
                    .collect();
                taken.sort_by_key(|r| r.start);
                let n64 = n as u64;
                out.push(Split {
                    k,
                    next_rst: (n % 8) as u8,
                    remaining: (restart > 0).then(|| total_rsts.saturating_sub(n64)),
                    g_min: self.space.stream_at_or_after(phys_end),
                    prefix,
                    interval: if n > 0 { lv.rsts[n - 1] + 2 } else { t.entropy_start },
                    left: mcus.saturating_sub(n64 * restart),
                    taken,
                    aligned: phys_end.is_multiple_of(self.limits.min_cluster.max(1)),
                });
            }
            k -= block;
        }
        out
    }

    /// The lowest stream offset a next piece of `lv` may be looked for at.
    fn span_lo(&self, lv: &Level) -> u64 {
        self.open_stream(lv).saturating_sub(self.limits.max_gap_back)
    }

    /// Stream offset in `space` where the open piece of `lv` starts.
    fn open_stream(&self, lv: &Level) -> u64 {
        match lv.open_at {
            Some(g) => g,
            None => self
                .head
                .space()
                .to_physical(self.start + lv.base)
                .map_or(self.space.len(), |p| self.space.stream_at_or_after(p)),
        }
    }

    /// Look for the piece after the open one of `lv`: forward first, then
    /// backward. A piece that runs to an EOI and checks out in full ends
    /// the search; with `partials`, pieces that run cleanly but stop short
    /// are noted, as candidate middle pieces.
    fn scan(&mut self, lv: &Level, splits: &[Split], partials: Option<&mut Vec<Partial>>) -> Option<Join> {
        let block = self.block;
        let limits = *self.limits;
        let budget = limits.max_candidates.saturating_sub(self.stats.candidates);
        let first_stream = self.open_stream(lv);
        let mut ctx = Ctx {
            first_stream,
            src: self.head.source(),
            space: self.space,
            splits,
            validations_left: self.validations_left,
            found: None,
            stats: self.stats,
            restart: self.d.trace.restart > 0,
            partials,
            // Past the first piece, every piece is on the cluster grid.
            align: if lv.pieces > 1 { self.limits.min_cluster.max(1) } else { 1 },
            part_align: self.limits.min_cluster.max(1),
            reader: &self.cand,
            judge: (self.d.trace.restart > 0).then_some((&self.d.spec, self.d.trace.restart, self.ones)),
        };
        let space = self.space;
        // Forward: the usual case, the camera skipped clusters in use.
        let lo = splits.iter().map(|s| s.g_min).min()?.next_multiple_of(block);
        let hi = lo.saturating_add(limits.max_gap).min(space.len());
        let end = hi.saturating_add(limits.max_tail).min(space.len());
        let used = scan_candidates(&self.cand, lo..hi, end, block, budget, &mut ctx);
        if ctx.found.is_none() {
            // Backward: the next piece sits before this one.
            let s = first_stream / block * block;
            let lo = s.saturating_sub(limits.max_gap_back).next_multiple_of(block);
            if lo < s {
                scan_candidates(&self.cand, lo..s, s, block, budget.saturating_sub(used), &mut ctx);
            }
        }
        self.validations_left = ctx.validations_left;
        ctx.found.take()
    }

    /// The file a join made: its pieces and verdict.
    fn finish(&self, lv: &Level, s: &Split, j: Join) -> Reassembled {
        let mut rest = lv.rest.clone();
        if let Some(g) = lv.open_at {
            rest.push(g..g + (s.k - lv.base));
        }
        rest.push(j.g..j.g + j.tail);
        Reassembled {
            extents: j.extents,
            split: lv.first_len.unwrap_or(s.k),
            second: rest[0].clone(),
            pieces: rest.len() as u32 + 1,
            rest,
            carved: j.carved,
        }
    }

    /// Try the candidate middle pieces after the open piece of `lv`,
    /// nearest first, and from each one whose seam checks out, the pieces
    /// after it.
    fn descend(&mut self, lv: &Level, splits: &[Split], partials: Vec<Partial>) {
        let mut tried = 0;
        for c in partials {
            if self.done() {
                return;
            }
            self.checks_left -= 1;
            self.stats.seams += 1;
            let s = &splits[c.split];
            if self.check_seam(lv, s, &c, Some(2)).is_none() {
                continue;
            }
            if self.seams_left == 0 {
                return;
            }
            self.seams_left -= 1;
            let Some(next) = self.seam(lv, s, &c) else { continue };
            self.level(next);
            tried += 1;
            if tried >= MAX_BRANCHES {
                break;
            }
        }
    }

    /// Whether the search for three or more pieces is over: two different
    /// joins found, or a budget spent.
    fn done(&self) -> bool {
        self.chains.len() >= 2 || self.checks_left == 0 || self.stats.candidates >= self.limits.max_candidates
    }

    /// Look for what follows the open piece of `lv`.
    fn level(&mut self, lv: Level) {
        let splits: Vec<Split> = self.splits(&lv).into_iter().filter(|s| s.aligned).collect();
        if splits.is_empty() || self.done() {
            return;
        }
        let more = lv.pieces + 2 <= self.limits.max_pieces;
        let mut partials = Vec::new();
        if let Some(j) = self.scan(&lv, &splits, more.then_some(&mut partials)) {
            let found = self.finish(&lv, &splits[j.split], j);
            if !self.chains.iter().any(|c| c.extents == found.extents) {
                self.chains.push(found);
            }
            return;
        }
        if more && !partials.is_empty() {
            self.descend(&lv, &splits, partials);
        }
    }

    /// Join candidate `c` to the file split at `s`, and check the seam:
    /// the restart interval holding it must hold exactly the right number
    /// of MCUs and end on the marker the file expects, and the piece must
    /// go on to hold at least one more whole interval. Then the joined
    /// file, with `c` as its open piece.
    fn seam(&self, lv: &Level, s: &Split, c: &Partial) -> Option<Level> {
        let p = self.check_seam(lv, s, c, None)?;
        let bad = s.interval + p.at;
        if bad <= s.k {
            return None;
        }
        let n = lv.rsts.partition_point(|&r| r + 2 <= s.k);
        let mut rsts = lv.rsts[..n].to_vec();
        rsts.extend(p.rsts.iter().map(|&r| s.interval + r));
        let mut rest = lv.rest.clone();
        if let Some(g) = lv.open_at {
            rest.push(g..g + (s.k - lv.base));
        }
        Some(Level {
            closed: s.prefix.clone(),
            first_len: lv.first_len.or(Some(s.k)),
            rest,
            base: s.k,
            open_at: Some(c.g),
            bad,
            rsts,
            pieces: lv.pieces + 1,
        })
    }

    /// Decode from the start of the interval holding split `s` on into
    /// candidate `c`: the seam's interval and the next must fit, with
    /// their markers. With `stop`, only that many intervals are decoded
    /// (a quick check); otherwise as far as the piece fits.
    fn check_seam(&self, lv: &Level, s: &Split, c: &Partial, stop: Option<u64>) -> Option<Progress> {
        let pre = self.open_bytes(lv, s.interval, s.k)?;
        let pre_len = pre.len() as u64;
        // A quick check reads a little first, and more only if two
        // intervals didn't fit in it.
        let caps: &[u64] = if stop.is_some() { &[16 << 10, 64 << 10, QUICK] } else { &[self.limits.max_tail] };
        let mut last = 0;
        for &cap in caps {
            let end = c.end.min(c.g.saturating_add(cap)).min(self.space.len());
            if end <= last {
                break;
            }
            last = end;
            let tail = self.cand.bytes(c.g, usize::try_from(end.checked_sub(c.g)?).ok()?)?;
            let mut data = pre.clone();
            data.extend_from_slice(&tail);
            let p = verify_from(&data, self.spec(), self.d.trace.restart, s.next_rst, s.left, self.ones, stop);
            // Markers in the piece itself: the seam interval's, and the next.
            if !p.done && p.rsts.iter().filter(|&&r| r >= pre_len).count() >= 2 {
                return Some(p);
            }
            // Gone wrong before the data ran out: more won't help.
            if p.at + 64 < data.len() as u64 {
                return None;
            }
        }
        None
    }

    /// A photo from three or more pieces checked out in full. Every seam
    /// is exact when moving it by a block, either way, gives a photo that
    /// doesn't check out (or the same bytes). If one does, the bytes
    /// there can't be vouched for: the photo is damaged from the lowest
    /// such point, never whole.
    fn seam_doubt(&mut self, found: &mut Reassembled) {
        let b = self.block;
        let file = SearchSpace::chain(found.extents.iter().map(|e| e.offset..e.end()));
        // Each piece: offset in the file, length, stream offset in `space`
        // (`None` for the first), physical extents.
        let mut pieces: Vec<(u64, u64, Option<u64>, Vec<Extent>)> =
            vec![(0, found.split, None, file.extents(0, found.split))];
        let mut at = found.split;
        for r in &found.rest {
            let len = r.end - r.start;
            pieces.push((at, len, Some(r.start), self.space.extents(r.start, len)));
            at += len;
        }
        let mut lowest = u64::MAX;
        for j in 1..pieces.len() {
            let (k, len, Some(g), _) = pieces[j].clone() else { continue };
            let prev_len = pieces[j - 1].1;
            // Down: the next piece starts a block earlier.
            if prev_len > b && g >= b {
                let before = SearchSpace::chain(pieces[j - 1].3.iter().map(|e| e.offset..e.end()));
                let alt = (before.extents(0, prev_len - b), self.space.extents(g - b, len + b));
                if self.doubtful(&pieces, j, alt, g - b..g, &file, k - b..k) {
                    lowest = lowest.min(k - b);
                }
            }
            // Up: the piece before runs a block further.
            if len > b {
                let last = pieces[j - 1].3.last().map_or(0, Extent::end);
                let after = pieces[j - 1].2.map_or_else(|| self.space.stream_at_or_after(last), |p| p + prev_len);
                if self.space.to_physical(after) == Some(last) {
                    let mut grown = pieces[j - 1].3.clone();
                    grown.extend(self.space.extents(after, b));
                    let alt = (grown, self.space.extents(g + b, len - b));
                    if self.doubtful(&pieces, j, alt, after..after + b, &file, k..k + b) {
                        lowest = lowest.min(k);
                    }
                }
            }
        }
        if lowest < found.carved.len {
            found.carved.check = Check::DamagedFrom { intact: lowest };
        }
    }

    /// Whether replacing pieces `j - 1` and `j` with `alt` (which takes
    /// stream range `extra` of `space` that the photo doesn't use) gives a
    /// photo that also checks out, with different bytes in `diff`.
    fn doubtful(
        &mut self,
        pieces: &[(u64, u64, Option<u64>, Vec<Extent>)],
        j: usize,
        alt: (Vec<Extent>, Vec<Extent>),
        extra: Range<u64>,
        file: &SearchSpace,
        diff: Range<u64>,
    ) -> bool {
        let total = file.len();
        let theirs = self.claimed.iter().any(|c| c.start < extra.end && extra.start < c.end);
        let ours = self
            .space
            .extents(extra.start, extra.end - extra.start)
            .iter()
            .any(|m| pieces.iter().flat_map(|p| p.3.iter()).any(|x| x.offset < m.end() && m.offset < x.end()));
        if theirs || ours {
            return false;
        }
        let mut extents = Vec::new();
        for (i, p) in pieces.iter().enumerate() {
            match i {
                _ if i + 1 == j => extents.extend(alt.0.iter().copied()),
                _ if i == j => extents.extend(alt.1.iter().copied()),
                _ => extents.extend(p.3.iter().copied()),
            }
        }
        if extents.iter().map(|e| e.len).sum::<u64>() != total {
            return false;
        }
        let other = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let (a, o) = (Reader::new(self.head.source(), file), Reader::new(self.head.source(), &other));
        let n = (diff.end.min(total) - diff.start) as usize;
        if a.bytes(diff.start, n) == o.bytes(diff.start, n) {
            return false;
        }
        self.checks_out(&extents, total)
    }

    /// Whether the photo in `extents` checks out in full, `total` bytes long.
    fn checks_out(&mut self, extents: &[Extent], total: u64) -> bool {
        self.stats.validations += 1;
        let joined = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let r = Reader::new(self.head.source(), &joined);
        jpeg::verify_whole(&r, 0).is_some_and(|c| c.len == total)
    }
}

struct Ctx<'a, 'r> {
    /// Stream offset in `space` where the open piece starts: a next piece
    /// before it must end by then.
    first_stream: u64,
    src: &'r dyn foundling_block::BlockSource,
    space: &'a SearchSpace,
    splits: &'a [Split],
    validations_left: u32,
    found: Option<Join>,
    stats: &'a mut GapStats,
    restart: bool,
    partials: Option<&'a mut Vec<Partial>>,
    /// The cluster grid a last piece must start on (1 for any block), and
    /// the one a middle piece must.
    align: u64,
    part_align: u64,
    /// The candidates' reader, and the photo's scan, restart interval and
    /// padding, to tell where data was cut ([`Ctx::spliced`]).
    reader: &'a Reader<'r>,
    judge: Option<(&'a ScanSpec, u16, bool)>,
}

/// A candidate next piece: where it starts, the first restart marker in
/// it, how many restart markers lead from there to the EOI, and where the
/// EOI is.
struct Run {
    g: u64,
    first_rst: Option<u8>,
    rsts: u64,
    eoi: u64,
    /// Where the first marker after `g` is (the EOI for a run without
    /// restart markers), and the restart marker before it in the same run,
    /// if any: the interval between them holds `g` (see [`Ctx::spliced`]).
    first_at: u64,
    prev: Option<u64>,
}

impl Ctx<'_, '_> {
    /// Judge a run against every split. Returns true once a photo is found.
    fn consider(&mut self, run: &Run) -> bool {
        for (i, s) in self.splits.iter().enumerate() {
            let after = run.g >= s.g_min;
            let before = run.eoi + 2 <= self.first_stream;
            if !after && !before {
                continue;
            }
            let fits = if self.restart {
                s.remaining.is_none_or(|r| r == run.rsts) && run.first_rst.is_none_or(|i| i == s.next_rst)
            } else {
                run.rsts == 0
            };
            let chained = self.align > 1;
            if !fits
                || !s.free(run.g, run.eoi + 2)
                || (chained
                    && !(self.on_grid(s, run.g, self.align)
                        && self.spliced(run.prev, run.first_at, run.first_rst.is_none())))
            {
                continue;
            }
            if self.validations_left == 0 {
                return false;
            }
            self.validations_left -= 1;
            self.stats.validations += 1;
            if let Some(j) = self.validate(i, s, run) {
                self.found = Some(j);
                return true;
            }
        }
        false
    }

    /// Note a run that stops short of an EOI at `end`, as a middle piece
    /// for every split it could follow.
    #[allow(clippy::too_many_arguments)]
    fn partial(&mut self, g: u64, first_rst: u8, rsts: u64, end: u64, first_at: u64, prev: Option<u64>) {
        // A seam is only checked on a piece holding two restart markers.
        if !self.restart || rsts < 2 {
            return;
        }
        let c = self.part_align;
        if !self.space.to_physical(g).is_some_and(|p| p.is_multiple_of(c)) {
            return;
        }
        let Some(list) = self.partials.as_deref() else { return };
        let mut add = Vec::new();
        for (i, s) in self.splits.iter().enumerate() {
            if list.len() + add.len() >= MAX_PARTIALS {
                break;
            }
            // No count of markers to the end: a middle piece's run may go
            // on into some other file, markers in step by chance.
            if !s.aligned || first_rst != s.next_rst {
                continue;
            }
            // The piece ends before anything another file holds.
            let end = end.min(s.room(g));
            let after = g >= s.g_min;
            let before = end <= self.first_stream;
            if (after || before) && s.free(g, g + 1) && end > g {
                add.push(Partial { split: i, g, end });
            }
        }
        // Only where the data was cut (checked last: it decodes).
        if add.is_empty() || !self.spliced(prev, first_at, false) {
            return;
        }
        if let Some(list) = self.partials.as_deref_mut() {
            list.extend(add);
        }
    }

    /// Whether a piece starting in the restart interval that ends at
    /// `first_at` (after the marker at `prev`) starts where the data was
    /// cut: that interval doesn't decode as one exact interval of this
    /// photo, so whatever precedes the piece isn't its own continuation.
    /// Without a marker before it in the run, the run broke there anyway.
    /// The inside of a photo, a lookalike's above all, decodes exactly:
    /// past the second piece, only pieces that start at a cut are joined.
    /// `last`: the interval is the scan's last (it ends at the EOI).
    fn spliced(&self, prev: Option<u64>, first_at: u64, last: bool) -> bool {
        let (Some(prev), Some((spec, restart, ones))) = (prev, self.judge) else { return true };
        let r = u64::from(restart);
        let n = if last && !spec.mcus.is_multiple_of(r) { spec.mcus % r } else { r };
        let len = first_at.saturating_sub(prev + 2);
        let Some(data) = (len <= QUICK).then(|| self.reader.bytes(prev + 2, len as usize)).flatten() else {
            return true;
        };
        // As the last interval when it is one, else a middle one.
        let left = if last { n } else { n + 1 };
        let p = verify_from(&data, spec, restart, 0, left, ones, None);
        !(p.intervals == 1 && p.at == len)
    }

    /// Whether stream offset `g` is on the cluster grid `c` on the disk.
    fn on_grid(&self, s: &Split, g: u64, c: u64) -> bool {
        s.aligned && self.space.to_physical(g).is_some_and(|p| p.is_multiple_of(c))
    }

    fn validate(&self, i: usize, s: &Split, run: &Run) -> Option<Join> {
        let tail = run.eoi + 2 - run.g;
        let mut extents = s.prefix.clone();
        if extents.iter().map(|e| e.len).sum::<u64>() != s.k {
            return None;
        }
        let second = self.space.extents(run.g, tail);
        extents.extend(second.iter().copied());
        let joined = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let r = Reader::new(self.src, &joined);
        let carved = jpeg::verify_whole(&r, 0)?;
        (carved.len == s.k + tail && r.first_missing(&extents).is_none()).then_some(Join {
            split: i,
            g: run.g,
            tail,
            extents,
            carved,
        })
    }
}

/// What a byte position holds, for judging candidates.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Rst(u8),
    Eoi,
    /// Something no JPEG scan contains here.
    Bad,
}

/// Candidates, and the run of in-sequence restart markers they're part of.
struct Runs {
    next_g: u64,
    cand_end: u64,
    block: u64,
    checked: u64,
    /// Candidates whose first marker is a restart marker in the current
    /// run: (g, that marker, markers before it in the run, where that
    /// marker is, where the one before it in the run is).
    pending: Vec<(u64, u8, u64, u64, Option<u64>)>,
    run_len: u64,
    last_rst: Option<u8>,
    /// Where the run's last restart marker is.
    last_at: Option<u64>,
}

impl Runs {
    /// The current run stops at `p` short of an EOI: its candidates may be
    /// middle pieces.
    fn stop_short(&mut self, p: u64, ctx: &mut Ctx<'_, '_>) {
        if ctx.partials.is_some() {
            for &(g, i, before, at, prev) in &self.pending {
                ctx.partial(g, i, self.run_len - before, p, at, prev);
            }
        }
        self.pending.clear();
        self.run_len = 0;
        self.last_at = None;
    }

    /// Handle the event at `p`. Returns true once a photo is found.
    fn event(&mut self, p: u64, ev: Event, ctx: &mut Ctx<'_, '_>) -> bool {
        // Candidates up to here have this event as their first.
        let first = self.next_g;
        while self.next_g <= p && self.next_g < self.cand_end {
            self.next_g += self.block;
            self.checked += 1;
            ctx.stats.candidates += 1;
        }
        let attached = (first..self.next_g).step_by(self.block as usize);
        match ev {
            Event::Bad => {
                self.stop_short(p, ctx);
                self.last_rst = None;
            }
            Event::Rst(i) => {
                if self.last_rst.is_some_and(|l| (l + 1) % 8 != i) {
                    self.stop_short(p, ctx);
                }
                let before = self.run_len;
                let prev = self.last_at;
                self.pending.extend(attached.map(|g| (g, i, before, p, prev)));
                self.run_len += 1;
                self.last_rst = Some(i);
                self.last_at = Some(p);
            }
            Event::Eoi => {
                let mut runs: Vec<Run> = self
                    .pending
                    .drain(..)
                    .map(|(g, i, before, at, prev)| Run {
                        g,
                        first_rst: Some(i),
                        rsts: self.run_len - before,
                        eoi: p,
                        first_at: at,
                        prev,
                    })
                    .collect();
                let direct =
                    attached.map(|g| Run { g, first_rst: None, rsts: 0, eoi: p, first_at: p, prev: self.last_at });
                if ctx.restart {
                    runs.extend(direct);
                } else {
                    // Without restart markers every block of a JPEG's tail
                    // runs cleanly to its EOI; only the first one can be
                    // where a piece starts (the block before it isn't clean).
                    runs.extend(direct.take(1));
                }
                self.run_len = 0;
                self.last_rst = None;
                self.last_at = None;
                // A middle piece's run may carry on into some other
                // photo's tail, markers in step by chance, to its EOI.
                if ctx.partials.is_some() {
                    for r in runs.iter().filter(|r| r.first_rst.is_some()) {
                        ctx.partial(r.g, r.first_rst.unwrap_or(0), r.rsts, r.eoi, r.first_at, r.prev);
                    }
                }
                for run in &runs {
                    if ctx.consider(run) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Pass once over `cands` (and on up to `limit`, to see how the last runs
/// end), handing every candidate that runs cleanly to an EOI to `ctx`.
/// Returns how many candidates were checked.
fn scan_candidates(
    r: &Reader<'_>,
    cands: Range<u64>,
    limit: u64,
    block: u64,
    budget: u64,
    ctx: &mut Ctx<'_, '_>,
) -> u64 {
    const CHUNK: u64 = 1 << 20;
    const MAX_ZEROS: u32 = 512;
    let mut runs = Runs {
        next_g: cands.start,
        cand_end: cands.end.min(cands.start.saturating_add(budget.saturating_mul(block))),
        block,
        checked: 0,
        pending: Vec::new(),
        run_len: 0,
        last_rst: None,
        last_at: None,
    };
    let mut zeros = 0u32;
    let mut pos = cands.start;
    while pos < limit {
        if runs.next_g >= runs.cand_end && runs.pending.is_empty() {
            break;
        }
        let n = CHUNK.min(limit - pos);
        // A little more, to see a marker's second byte and whole headers.
        let extra = 32.min(r.len() - pos - n);
        let Some(buf) = r.bytes(pos, (n + extra) as usize) else { break };
        let mut i = 0usize;
        while (i as u64) < n {
            let abs = pos + i as u64;
            if abs.is_multiple_of(block)
                && let Some(h) = buf.get(i..i + 32)
                && let Ok(h) = <&[u8; 32]>::try_from(h)
                && any_header(h)
                && runs.event(abs, Event::Bad, ctx)
            {
                return runs.checked;
            }
            let b = buf[i];
            if b == 0 {
                zeros += 1;
                if zeros >= MAX_ZEROS {
                    zeros = 0;
                    if runs.event(abs, Event::Bad, ctx) {
                        return runs.checked;
                    }
                }
                i += 1;
                continue;
            }
            zeros = 0;
            if b != 0xFF {
                i += 1;
                continue;
            }
            let ev = match buf.get(i + 1) {
                None | Some(0x00 | 0xFF) => {
                    i += 1;
                    continue;
                }
                Some(&m @ 0xD0..=0xD7) => Event::Rst(m - 0xD0),
                Some(0xD9) => Event::Eoi,
                Some(_) => Event::Bad,
            };
            if runs.event(abs, ev, ctx) {
                return runs.checked;
            }
            i += 2;
        }
        pos += n;
    }
    // Runs still open at the limit never reached an EOI in range.
    runs.checked
}
