//! PNG files in pieces, joined by their chunks' CRCs.
//!
//! Every PNG chunk records its length and ends with the CRC-32 of its
//! type and data; image data is usually split into many `IDAT` chunks
//! (8 KiB each from libpng). When a chunk's CRC fails, the file was cut
//! inside it (or its header): the chunk's length, read from its header in
//! the first piece, says how many bytes are still missing. Every cluster
//! boundary inside the chunk is a possible split, and every cluster start
//! within [`GapLimits::max_gap`] after the piece or
//! [`GapLimits::max_gap_back`] before it a possible next piece. A join
//! must give the chunk's recorded CRC and be followed at once by a
//! sound chunk header; a split exactly at a chunk boundary needs a next
//! piece starting with a whole chunk whose CRC matches. The walk goes on
//! to `IEND`, up to [`GapLimits::max_pieces`] pieces. Every byte is then
//! covered by a CRC, as in a PNG found whole.
//!
//! **Doubt.** The same join shifted by a cluster (split and next piece
//! together) is checked too; if it also checks out with different bytes,
//! nothing is joined. Chunks longer than [`MAX_CHUNK`] aren't joined
//! (each try would cost a CRC over the whole chunk), and the CRC work per
//! file is bounded by [`GapLimits::max_seam_bytes`] and the run's
//! candidate budget.

use std::ops::Range;

use crate::bzpieces::Pieces;
use crate::{Carved, Category, Check, GapLimits, GapStats, Reader, Reassembled};

/// The longest chunk a seam is looked for in.
const MAX_CHUNK: u64 = 4 << 20;
/// The longest file joined.
const MAX_LEN: u64 = 1 << 30;

/// A chunk header that could be real: a length up to 2³¹ and a type of
/// four letters.
fn sound_header(h: &[u8]) -> bool {
    h.len() >= 8
        && u32::from_be_bytes([h[0], h[1], h[2], h[3]]) <= 1 << 31
        && h[4..8].iter().all(u8::is_ascii_alphabetic)
}

/// Put back together a PNG (or MNG/JNG, ending with chunk `last`) read
/// from `start` in `r` whose chunks go bad part-way. Pieces after the
/// first are never taken from `claimed`. `None` if it is whole, can't be
/// judged, or no join proves itself.
pub(crate) fn reassemble_png(
    r: &Reader<'_>,
    start: u64,
    ext: &'static str,
    last: &[u8; 4],
    limits: &GapLimits,
    stats: &mut GapStats,
    claimed: &[Range<u64>],
) -> Option<Reassembled> {
    if !limits.enabled || limits.max_pieces < 2 || stats.candidates >= limits.max_candidates {
        return None;
    }
    let mut s = Search { r, limits, stats, claimed, crc_left: limits.max_seam_bytes };
    let mut pieces = Pieces(vec![(0, start)]);
    let mut pos = 8u64;
    let mut searched = false;
    loop {
        if pos > MAX_LEN {
            return None;
        }
        let ok = match pieces.read(r, pos, 8) {
            Some(h) if sound_header(&h) => {
                let len = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
                let body = pieces.read(r, pos + 4, len + 8)?;
                let n = len as usize;
                (body.len() == n + 8 && crc32fast::hash(&body[..n + 4]).to_be_bytes() == body[n + 4..])
                    .then(|| (len, body[..4] == last[..]))
            }
            _ => None,
        };
        match ok {
            Some((len, is_last)) => {
                pos += 12 + len;
                if is_last {
                    break;
                }
            }
            None => {
                if pieces.0.len() as u32 >= limits.max_pieces {
                    return None;
                }
                if !searched {
                    s.stats.searches += 1;
                    searched = true;
                }
                let (split, next) = s.seam(&pieces, pos)?;
                pieces.0.push((split, next));
                s.stats.seams += 1;
            }
        }
    }
    if pieces.0.len() < 2 {
        return None;
    }
    let space = r.space();
    let ranges = pieces.held(pos);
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
        carved: Carved::new(pos, ext, Category::Photo, Check::Verified),
    })
}

struct Search<'a, 'r> {
    r: &'a Reader<'r>,
    limits: &'a GapLimits,
    stats: &'a mut GapStats,
    claimed: &'a [Range<u64>],
    crc_left: u64,
}

impl Search<'_, '_> {
    fn aligned(&self, stream: u64) -> bool {
        let c = self.limits.min_cluster.max(1);
        self.r.space().to_physical(stream).is_some_and(|p| p % c == 0)
    }

    fn spend(&mut self, n: u64) -> bool {
        self.stats.candidates += 1;
        if self.crc_left < n || self.stats.candidates > self.limits.max_candidates {
            self.crc_left = 0;
            return false;
        }
        self.crc_left -= n;
        true
    }

    /// The seam for the chunk at file offset `pos`, which fails: (file
    /// offset of the split, stream offset of the next piece).
    fn seam(&mut self, pieces: &Pieces, pos: u64) -> Option<(u64, u64)> {
        let r = self.r;
        let cluster = self.limits.min_cluster.max(1);
        let (open_f, open_st) = *pieces.0.last()?;
        let here = open_st + (pos - open_f);
        let lo = here.saturating_sub(self.limits.max_gap_back);
        let hi = here.saturating_add(self.limits.max_gap).min(r.len());
        let starts = |held: &[Range<u64>], claimed: &[Range<u64>], need: u64| -> Vec<u64> {
            let mut v = Vec::new();
            let mut g = lo.next_multiple_of(cluster);
            while g + need <= hi {
                let free = !held.iter().chain(claimed).any(|t| t.start < g + need && g < t.end);
                if free {
                    v.push(g);
                }
                g += cluster;
            }
            v.sort_by_key(|&g| g.abs_diff(here));
            v
        };
        // Split right at the chunk boundary: the next piece starts with a
        // whole chunk.
        if pos > open_f && self.aligned(here) {
            let held = pieces.held(pos);
            for g in starts(&held, self.claimed, 12) {
                let Some(h) = r.bytes(g, 8).filter(|h| sound_header(h)) else { continue };
                let len = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
                if len > MAX_CHUNK || !self.spend(len + 8) {
                    if self.crc_left == 0 {
                        return None;
                    }
                    continue;
                }
                let Some(body) = r.bytes(g + 4, (len + 8) as usize) else { continue };
                let n = len as usize;
                if crc32fast::hash(&body[..n + 4]).to_be_bytes() == body[n + 4..] {
                    // A whole chunk at a cluster start is common (any
                    // PNG): only take it if what follows is sound too.
                    if r.bytes(g + 12 + len, 8).is_some_and(|h| sound_header(&h)) {
                        return Some((pos, g));
                    }
                }
            }
        }
        // The chunk's header must be in the open piece.
        let h = pieces.read(r, pos, 8)?;
        if !sound_header(&h) || r.len() < here + 8 {
            return None;
        }
        let len = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
        if len > MAX_CHUNK {
            return None;
        }
        let end = pos + 12 + len;
        let splits: Vec<u64> = (pos + 8..end.saturating_sub(3))
            .filter(|&f| f > open_f && self.aligned(open_st + (f - open_f)) && open_st + (f - open_f) <= r.len())
            .collect();
        for split in splits {
            let head = pieces.read(r, pos + 4, split - pos - 4)?;
            if head.len() as u64 != split - pos - 4 {
                return None;
            }
            let mut base = crc32fast::Hasher::new();
            base.update(&head);
            let need = end - split;
            let held = pieces.held(split);
            for g in starts(&held, self.claimed, need) {
                // The next chunk's header must follow; then the CRC.
                if !r.bytes(g + need, 8).is_some_and(|h| sound_header(&h)) {
                    continue;
                }
                if !self.spend(need) {
                    return None;
                }
                if self.fits(&base, g, need) {
                    // Doubt: the same join a cluster later or earlier.
                    for (s2, g2) in
                        [(split + cluster, g + cluster), (split.wrapping_sub(cluster), g.wrapping_sub(cluster))]
                    {
                        if s2 <= pos + 4 || s2 >= end || g2 > hi {
                            continue;
                        }
                        let Some(h2) = pieces.read(r, pos + 4, s2 - pos - 4) else { continue };
                        if h2.len() as u64 != s2 - pos - 4 {
                            continue;
                        }
                        let (a, b) = if s2 > split { (g, split) } else { (g2, s2) };
                        let same = r.bytes(a, cluster as usize) == pieces.read(r, b, cluster);
                        let mut hb = crc32fast::Hasher::new();
                        hb.update(&h2);
                        if !same && self.spend(end - s2) && self.fits(&hb, g2, end - s2) {
                            return None;
                        }
                    }
                    return Some((split, g));
                }
            }
        }
        None
    }

    /// Whether the chunk's first part (its CRC so far, `base`) and `need`
    /// bytes from stream offset `g` (the rest of its data and its CRC)
    /// check out.
    fn fits(&self, base: &crc32fast::Hasher, g: u64, need: u64) -> bool {
        let Some(tail) = self.r.bytes(g, need as usize) else { return false };
        if tail.len() < 4 {
            return false;
        }
        let (data, crc) = tail.split_at(tail.len() - 4);
        let mut h = base.clone();
        h.update(data);
        h.finalize().to_be_bytes() == crc
    }
}
