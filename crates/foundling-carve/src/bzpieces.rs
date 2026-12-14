//! bzip2 files in pieces, put back together with the blocks' own CRCs as
//! the judge, the way restart intervals let a split JPEG be joined (see
//! `crate::bifragment`).
//!
//! A bzip2 stream is a chain of blocks, each starting with a 48-bit
//! marker and the CRC-32 of what it decodes to, and an end marker with a
//! CRC combined from every block's. When one block fails (its symbols run
//! wrong, or its CRC doesn't match), the file was cut inside that block:
//!
//! 1. **Where the next block is.** The markers of the blocks after the
//!    broken one are still there, wherever the rest of the file went:
//!    they're looked for, bit by bit, within [`GapLimits::max_gap`] after
//!    the piece and [`GapLimits::max_gap_back`] before it, and each must
//!    start a block that decodes with a matching CRC on its own (or be an
//!    end marker).
//! 2. **The seam.** The broken block is then the first piece's bytes from
//!    the block's start to a split, followed by a next piece's bytes from
//!    its start up to that marker. Splits and piece starts lie on cluster
//!    boundaries ([`GapLimits::min_cluster`]), never in what another file
//!    or this one already holds. A quick check decodes the joined block's
//!    symbols: it must end exactly at the marker and use every selector
//!    its header lists. A join that passes is decoded in full, and its
//!    CRC must match.
//! 3. **On to the end.** The joined file is decoded on from there. If it
//!    goes bad again, the next seam is looked for the same way, up to
//!    [`GapLimits::max_pieces`] pieces; it must end with the combined CRC
//!    matching (multi-stream files: every stream's). Then every byte is
//!    checked by a CRC, and the file is whole.
//! 4. **Doubt.** The same join shifted by a cluster (both the split and
//!    the next piece's start) is checked too: if it also checks out with
//!    different bytes, the seam can't be vouched for, and nothing is
//!    joined.
//!
//! Not attempted: a piece that holds no block boundary (smaller than one
//! block's compressed data, up to about 1 MiB at `-9`) can't be told from
//! anything else and isn't looked for; nor are old "randomised" blocks.
//! Everything is bounded: [`MAX_CHECKS`] quick checks and
//! [`GapLimits::max_seam_bytes`] decoded for them (and for the markers) per file, [`MAX_MARKERS`] markers per seam, and
//! the run's candidate budget ([`GapLimits::max_candidates`]).

use std::ops::Range;

use crate::decomp::Stop;
use crate::decomp::bzip2::{Unit, unit};
use crate::formats::{GRID, any_header};
use crate::{Carved, Category, Check, GapLimits, GapStats, Reader, Reassembled};

const BLOCK: u64 = 0x3141_5926_5359;
const END: u64 = 0x1772_4538_5090;
const MASK48: u64 = (1 << 48) - 1;

/// Quick checks of a seam, per file.
pub(crate) const MAX_CHECKS: u32 = 512;
/// Candidate next-block markers looked at per seam.
pub(crate) const MAX_MARKERS: usize = 64;
/// Next-piece starts tried per split and marker, nearest the expected
/// one first.
const MAX_STARTS: usize = 48;
/// The longest file joined.
const MAX_LEN: u64 = 4 << 30;

/// The longest one block's compressed data can be at `level`.
fn max_unit(level: usize) -> u64 {
    level as u64 * 100_000 * 5 / 4 + 1024
}

/// The pieces so far: (offset in the file, stream offset). Each runs to
/// the next one's start; the last is open.
pub(crate) struct Pieces(pub(crate) Vec<(u64, u64)>);

impl Pieces {
    pub(crate) fn read(&self, r: &Reader<'_>, from: u64, n: u64) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut pos = from;
        let end = from.checked_add(n)?;
        while pos < end {
            let i = self.0.iter().rposition(|p| p.0 <= pos)?;
            let (f, st) = self.0[i];
            let piece_end = self.0.get(i + 1).map_or(u64::MAX, |p| p.0);
            let at = st + (pos - f);
            let take = (end.min(piece_end) - pos).min(r.len().saturating_sub(at));
            if take == 0 {
                break;
            }
            out.extend(r.bytes(at, take as usize)?);
            pos += take;
        }
        Some(out)
    }

    /// Stream offset of file offset `pos` (in the last piece at or
    /// before it).
    fn stream(&self, pos: u64) -> u64 {
        let (f, st) = self.0.iter().rev().find(|p| p.0 <= pos).copied().unwrap_or((0, 0));
        st + (pos - f)
    }

    /// Stream ranges held, up to file offset `upto`.
    pub(crate) fn held(&self, upto: u64) -> Vec<Range<u64>> {
        let mut v = Vec::new();
        for (i, &(f, st)) in self.0.iter().enumerate() {
            let end = self.0.get(i + 1).map_or(upto, |p| p.0).min(upto);
            if end > f {
                v.push(st..st + (end - f));
            }
        }
        v
    }
}

/// A join to try: its rank (whether its marker continues a block found,
/// how far its start is from the expected one, the split's rank), the
/// split, the marker's index and the next piece's start.
type Cand = ((bool, u64, usize), u64, usize, u64);

struct Search<'a, 'r> {
    r: &'a Reader<'r>,
    limits: &'a GapLimits,
    stats: &'a mut GapStats,
    claimed: &'a [Range<u64>],
    checks_left: u32,
    quick_left: u64,
    tt: Vec<u32>,
}

/// Put back together a bzip2 file read from `start` in `r` that goes bad
/// part-way. Pieces after the first are never taken from `claimed`
/// (stream ranges of `r` other files hold). `None` if the file is whole,
/// can't be judged, or no join proves itself.
pub(crate) fn reassemble_bzip2(
    r: &Reader<'_>,
    start: u64,
    limits: &GapLimits,
    stats: &mut GapStats,
    claimed: &[Range<u64>],
) -> Option<Reassembled> {
    if !limits.enabled || limits.max_pieces < 2 || stats.candidates >= limits.max_candidates {
        return None;
    }
    let mut s = Search { r, limits, stats, claimed, checks_left: MAX_CHECKS, quick_left: 0, tt: Vec::new() };
    let mut pieces = Pieces(vec![(0, start)]);
    let mut level = level_at(r, start)?;
    s.quick_left = limits.max_seam_bytes;
    let mut bit = 32u64;
    let mut combined = 0u32;
    // The last full block's length in bits: the next one is likely about
    // as long.
    let mut typical: Option<u64> = None;
    let mut searched = false;
    let file_end = loop {
        if bit / 8 > MAX_LEN {
            return None;
        }
        let from = bit / 8;
        let data = pieces.read(r, from, max_unit(level) + 16)?;
        match unit(&data, bit - from * 8, level, &mut s.tt, false) {
            Ok(Unit::Block { crc, end }) => {
                combined = combined.rotate_left(1) ^ crc;
                typical = Some(end - (bit - from * 8));
                bit = from * 8 + end;
            }
            Ok(Unit::End { crc, end }) => {
                if crc != combined {
                    return None;
                }
                let stream_end = (from * 8 + end).div_ceil(8);
                // Another stream may follow at once.
                match pieces.read(r, stream_end, 10).and_then(|h| stream_header(&h)) {
                    Some(l) => {
                        level = l;
                        bit = (stream_end + 4) * 8;
                        combined = 0;
                    }
                    None => break stream_end,
                }
            }
            Err(Stop::Budget | Stop::Unsupported) => return None,
            Err(_) => {
                if pieces.0.len() as u32 >= limits.max_pieces {
                    return None;
                }
                if !searched {
                    s.stats.searches += 1;
                    searched = true;
                }
                let (split, next) = s.seam(&pieces, bit, level, typical)?;
                pieces.0.push((split, next));
                s.stats.seams += 1;
            }
        }
    };
    if pieces.0.len() < 2 {
        return None;
    }
    let space = r.space();
    let ranges = pieces.held(file_end);
    let extents = ranges.iter().flat_map(|g| space.extents(g.start, g.end - g.start)).collect();
    let rest: Vec<Range<u64>> = ranges[1..].to_vec();
    s.stats.reassembled += 1;
    if pieces.0.len() > 2 {
        s.stats.multi += 1;
    }
    Some(Reassembled {
        extents,
        split: pieces.0[1].0,
        second: rest[0].clone(),
        rest,
        pieces: pieces.0.len() as u32,
        carved: Carved::new(file_end, "bz2", Category::Archive, Check::Verified),
    })
}

/// The block size of a stream header (`BZh1`…`BZh9`, then a block
/// marker) at the start of `h`.
fn stream_header(h: &[u8]) -> Option<usize> {
    (h.len() >= 10 && &h[..3] == b"BZh" && (b'1'..=b'9').contains(&h[3]) && h[4..10] == BLOCK.to_be_bytes()[2..])
        .then(|| usize::from(h[3] - b'0'))
}

fn level_at(r: &Reader<'_>, at: u64) -> Option<usize> {
    stream_header(&r.bytes(at, 10)?)
}

/// Whether a block of the disk at `at` looks like it isn't compressed
/// data: zeros, another file's start, or few distinct byte values.
fn foreign(r: &Reader<'_>, at: u64) -> bool {
    let Some(b) = r.bytes(at, GRID as usize) else { return false };
    if b.iter().all(|&x| x == 0) {
        return true;
    }
    if b.len() >= 32 && any_header(&b[..32].try_into().unwrap_or([0; 32])) {
        return true;
    }
    let mut seen = [false; 256];
    b.iter().for_each(|&x| seen[usize::from(x)] = true);
    seen.iter().filter(|&&x| x).count() < 150
}

impl Search<'_, '_> {
    fn aligned(&self, stream: u64) -> bool {
        let c = self.limits.min_cluster.max(1);
        self.r.space().to_physical(stream).is_some_and(|p| p % c == 0)
    }

    fn free(&self, held: &[Range<u64>], a: u64, b: u64) -> bool {
        !held.iter().chain(self.claimed).any(|t| t.start < b && a < t.end)
    }

    /// The seam for the block starting at file bit `bit`, which fails:
    /// (file offset of the split, stream offset of the next piece).
    fn seam(&mut self, pieces: &Pieces, bit: u64, level: usize, typical: Option<u64>) -> Option<(u64, u64)> {
        let r = self.r;
        let unit_max = max_unit(level);
        let (open_f, open_st) = *pieces.0.last()?;
        let first = bit.div_ceil(8).max(open_f + 1);
        // Splits: cluster boundaries inside the open piece, after the
        // block's start; those where foreign data starts first.
        let mut splits: Vec<u64> = (first..=(bit / 8 + unit_max))
            .filter(|&f| {
                let st = open_st + (f - open_f);
                st < r.len() && self.aligned(st)
            })
            .collect();
        if splits.is_empty() {
            return None;
        }
        splits.sort_by_key(|&f| (!foreign(r, open_st + (f - open_f)), f));
        let here = open_st + (bit / 8 - open_f);
        let lo = here.saturating_sub(self.limits.max_gap_back);
        let hi = here.saturating_add(self.limits.max_gap).saturating_add(unit_max).min(r.len());
        let markers = self.markers(pieces, bit, lo, hi, level);
        if markers.is_empty() {
            return None;
        }
        let cluster = self.limits.min_cluster.max(1);
        // Every (split, marker, next-piece start) worth a try, the likeliest
        // first: a block about as long as the last one, then short tails.
        let mut cands: Vec<Cand> = Vec::new();
        for (rank, &split) in splits.iter().enumerate() {
            let head_bits = split * 8 - bit;
            let held = pieces.held(split);
            for (mi, &(m, is_end, chained)) in markers.iter().enumerate() {
                let tail_max = (unit_max * 8).saturating_sub(head_bits);
                let m_byte = m / 8;
                let lowest = m.saturating_sub(tail_max).div_ceil(8);
                let want = typical.filter(|_| !is_end).map(|t| m.saturating_sub(t.saturating_sub(head_bits)) / 8);
                let mut starts: Vec<(u64, u64)> = Vec::new();
                let mut g = m_byte - m_byte % cluster;
                while g >= lowest && starts.len() < 4 * MAX_STARTS {
                    if self.aligned(g) && self.free(&held, g, m_byte + 1) {
                        let score = match want {
                            Some(w) => g.abs_diff(w) / cluster,
                            None => 64 + (m_byte - g) / cluster,
                        };
                        starts.push((score, g));
                    }
                    if g < cluster {
                        break;
                    }
                    g -= cluster;
                }
                starts.sort_unstable();
                starts.truncate(MAX_STARTS);
                cands.extend(starts.into_iter().map(|(score, g)| ((chained, score, rank), split, mi, g)));
            }
        }
        cands.sort_unstable();
        let mut head_for: Option<(u64, Vec<u8>)> = None;
        for (_, split, mi, g) in cands {
            if self.checks_left == 0 || self.quick_left == 0 || self.stats.candidates >= self.limits.max_candidates {
                return None;
            }
            let (m, _, _) = markers[mi];
            let m_byte = m / 8;
            if head_for.as_ref().is_none_or(|h| h.0 != split) {
                head_for = Some((split, pieces.read(r, bit / 8, split - bit / 8)?));
            }
            let (_, head) = head_for.as_ref()?;
            let head = head.clone();
            if !self.joins(&head, bit, g, m, level) {
                continue;
            }
            // Doubt: the same join a cluster either way.
            let shifted = [(split + cluster, g + cluster), (split.wrapping_sub(cluster), g.wrapping_sub(cluster))];
            for (s2, g2) in shifted {
                if s2 < first || g2 > m_byte || s2 > split + cluster {
                    continue;
                }
                let Some(h2) = pieces.read(r, bit / 8, s2 - bit / 8) else { continue };
                if h2.len() as u64 != s2 - bit / 8 {
                    continue;
                }
                let same = if s2 > split {
                    r.bytes(g, cluster as usize).as_deref() == Some(&h2[(split - bit / 8) as usize..])
                } else {
                    r.bytes(g2, cluster as usize).as_deref() == Some(&head[(s2 - bit / 8) as usize..])
                };
                if !same && self.joins(&h2, bit, g2, m, level) {
                    return None;
                }
            }
            return Some((split, g));
        }
        None
    }

    /// Block and end markers in stream `lo..hi`, outside what this file
    /// holds before the block at file bit `bit` and what other files
    /// hold: (stream bit offset, whether it's the end marker, whether a
    /// block found ends right there), those that start a run of blocks
    /// first, then nearest first. A block marker counts only if its block decodes and checks
    /// out on its own.
    fn markers(&mut self, pieces: &Pieces, bit: u64, lo: u64, hi: u64, level: usize) -> Vec<(u64, bool, bool)> {
        const CHUNK: u64 = 256 * 1024;
        let r = self.r;
        let held = pieces.held(bit / 8);
        let here = pieces.stream(bit / 8) * 8;
        let mut found: Vec<(u64, bool)> = Vec::new();
        // Where each block found ends: a marker right there continues a
        // block already found, so it is unlikely to be the first after a
        // gap.
        let mut ends: Vec<u64> = Vec::new();
        let mut tries = 0usize;
        let mut window = 0u64;
        let mut pos = lo;
        while pos < hi && found.len() < MAX_MARKERS && tries < 2 * MAX_MARKERS {
            let n = CHUNK.min(hi - pos);
            let Some(buf) = r.bytes(pos, n as usize) else { break };
            for (i, &b) in buf.iter().enumerate() {
                window = (window << 8) | u64::from(b);
                let byte_end = (pos + i as u64 + 1) * 8;
                for k in (0..8).rev() {
                    let w = (window >> k) & MASK48;
                    if w != BLOCK && w != END {
                        continue;
                    }
                    let Some(at) = byte_end.checked_sub(k + 48).filter(|&a| a >= lo * 8) else { continue };
                    let byte = at / 8;
                    if !self.free(&held, byte, (at + 47) / 8 + 1) {
                        continue;
                    }
                    if w == END {
                        found.push((at, true));
                        continue;
                    }
                    tries += 1;
                    if self.quick_left == 0 {
                        break;
                    }
                    let Some(data) = r.bytes(byte, max_unit(level).min(r.len() - byte) as usize) else { continue };
                    self.quick_left = self.quick_left.saturating_sub(data.len() as u64);
                    if let Ok(Unit::Block { end, .. }) = unit(&data, at % 8, level, &mut self.tt, false) {
                        found.push((at, false));
                        ends.push(byte * 8 + end);
                    }
                }
            }
            pos += n;
        }
        let mut found: Vec<(u64, bool, bool)> = found.into_iter().map(|(m, e)| (m, e, ends.contains(&m))).collect();
        found.sort_by_key(|&(m, _, chained)| (chained, m.abs_diff(here)));
        found
    }

    /// Whether the block starting at file bit `bit`, made of `head` (its
    /// bytes in the open piece, from byte `bit / 8` to the split) and the
    /// stream from `g` up to the marker at stream bit `m`, ends exactly
    /// at the marker and checks out.
    fn joins(&mut self, head: &[u8], bit: u64, g: u64, m: u64, level: usize) -> bool {
        let r = self.r;
        let Some(tail) = r.bytes(g, (m / 8 + 8 - g).min(r.len() - g) as usize) else { return false };
        let mut joined = head.to_vec();
        joined.extend_from_slice(&tail);
        let at = bit % 8;
        let want_end = head.len() as u64 * 8 + (m - g * 8);
        self.checks_left -= 1;
        self.quick_left = self.quick_left.saturating_sub(joined.len() as u64);
        self.stats.candidates += 1;
        match unit(&joined, at, level, &mut self.tt, true) {
            Ok(Unit::Block { end, .. }) if end == want_end => {}
            _ => return false,
        }
        self.stats.validations += 1;
        matches!(unit(&joined, at, level, &mut self.tt, false), Ok(Unit::Block { end, .. }) if end == want_end)
    }
}
