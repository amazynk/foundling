//! Baseline JPEGs without restart markers. Rank runs by the discontinuities
//! on either side of them. A run is only a hypothesis until the joined
//! Huffman stream accounts for *every* MCU and the whole photo decodes.

use super::{Reader, Reassembled, Search, SearchSpace, jpeg};
use crate::formats::jpeg_huff::verify_scan;
use std::ops::Range;

const MAX_RUNS: usize = 128;
const MAX_GRID: u64 = 128 << 10;

impl Search<'_, '_> {
    pub(super) fn markerless(&mut self) -> Option<Reassembled> {
        let grid = self.limits.min_cluster.max(self.block);
        if !(512..=MAX_GRID).contains(&grid)
            || self.limits.max_pieces < 2
            || self.limits.max_validations == 0
            || self.limits.max_splits == 0
        {
            return None;
        }
        let first = self.head.space().to_physical(self.start)?;
        let origin = self.space.stream_at_or_after(first);
        if self.space.to_physical(origin) != Some(first) || !first.is_multiple_of(grid) {
            return None;
        }
        let entropy = self.d.trace.entropy_start;
        let mut split = self.d.at.min(self.limits.max_seam_bytes) / grid * grid;
        if split <= entropy {
            return None;
        }
        // A sector filled with a repeated byte can decode as plausible
        // Huffman codes for a long way into the gap.
        let mut k = entropy.checked_next_multiple_of(grid)?;
        while k < split {
            let h = self.head.array::<512>(self.start.checked_add(k)?)?;
            if h.iter().all(|b| *b == h[0]) {
                split = k;
                break;
            }
            k = k.checked_add(grid)?;
        }
        let anchor = origin.checked_add(split)?;
        let low = origin.saturating_sub(self.limits.max_gap_back).checked_next_multiple_of(grid)?;
        let high = anchor.saturating_add(self.limits.max_gap).min(self.space.len());
        let mut middles = Vec::new();
        let mut tails = Vec::new();
        let mut buf = vec![0; grid as usize];
        let mut at = low;
        let mut begin = low;
        let mut prev_ff = false;
        // One linear pass. Skip the original head and claimed runs.
        while at < high && self.stats.candidates < self.limits.max_candidates && middles.len() + tails.len() < MAX_RUNS
        {
            self.stats.candidates += 1;
            let end = at.saturating_add(grid).min(self.space.len());
            let block = &mut buf[..(end - at) as usize];
            let occupied = at < anchor && end > origin || self.claimed.iter().any(|p| p.start < end && p.end > at);
            if occupied || !self.cand.read(at, block) || block.iter().all(|b| *b == block[0]) {
                if begin < at {
                    middles.push(begin..at);
                }
                begin = end;
                prev_ff = false;
            } else {
                let marker = block.iter().enumerate().find(|(i, b)| {
                    let ff = if *i == 0 { prev_ff } else { block[*i - 1] == 0xff };
                    ff && **b != 0 && **b != 0xff
                });
                if let Some((i, m)) = marker {
                    if *m == 0xd9 && (at + i as u64 + 1).saturating_sub(begin) >= 2 {
                        tails.push(begin..at + i as u64 + 1);
                    } else if begin < at {
                        middles.push(begin..at);
                    }
                    begin = end;
                    prev_ff = false;
                } else {
                    prev_ff = block.last() == Some(&0xff);
                }
            }
            at = end;
        }
        if tails.is_empty() {
            return None;
        }
        middles.sort_by_key(|s| s.start.abs_diff(anchor));
        // A lone EOI in a sector of noise is much less compelling than
        // an EOI after one or more clean clusters.
        tails.sort_by_key(|s| (s.end - s.start < grid, s.start.abs_diff(anchor)));
        // A continuation can also begin inside another clean run (two
        // photos interleaved). Test aligned suffixes after strong starts.
        let roots = tails.len();
        for i in 0..roots {
            let tail = tails[i].clone();
            let mut g = tail.start.saturating_add(grid);
            while g < tail.end.saturating_sub(2) && tails.len() < MAX_RUNS {
                tails.push(g..tail.end);
                g = g.saturating_add(grid);
            }
        }
        let mut left = self.limits.max_seam_bytes.min(64 << 20);
        let mut checks = self.limits.max_seams.min(48);
        let mut best: Option<Reassembled> = None;
        // First try the strongest tail starts, then one intervening run,
        // and finally less certain tail starts. No partial decode can win.
        let plans = std::iter::once((None, &tails[..roots]))
            .chain(
                middles
                    .iter()
                    .take(if self.limits.max_pieces >= 3 { 8 } else { 0 })
                    .map(|m| (Some(m), &tails[..roots])),
            )
            .chain(std::iter::once((None, &tails[roots..])));
        'plans: for (middle, ends) in plans {
            for tail in ends {
                if checks == 0 || self.validations_left == 0 {
                    break 'plans;
                }
                let pieces: Vec<_> = middle.into_iter().chain([tail]).cloned().collect();
                let size = split + pieces.iter().map(|p| p.end - p.start).sum::<u64>();
                if size > left || size > jpeg::MAX_LEN || tail.end - tail.start > self.limits.max_tail {
                    continue;
                }
                left -= size;
                checks -= 1;
                self.stats.seams += 1;
                if let Some(join) = self.try_chain(split, pieces) {
                    if let Some(other) = &best {
                        if other.first_difference(&join, self.head.source()) < join.carved.len.max(other.carved.len) {
                            return None;
                        }
                    } else {
                        best = Some(join);
                    }
                }
            }
        }
        let result = best?;
        self.stats.reassembled += 1;
        if result.pieces > 2 {
            self.stats.multi += 1;
        }
        Some(result)
    }

    fn try_chain(&mut self, split: u64, rest: Vec<Range<u64>>) -> Option<Reassembled> {
        let mut extents = self.head.space().extents(self.start, split);
        for p in &rest {
            let next = self.space.extents(p.start, p.end - p.start);
            if next.iter().any(|n| extents.iter().any(|e| n.offset < e.end() && n.end() > e.offset)) {
                return None;
            }
            extents.extend(next);
        }
        let space = SearchSpace::chain(extents.iter().map(|e| e.offset..e.end()));
        let r = Reader::new(self.head.source(), &space);
        let from = self.d.trace.entropy_start;
        let bytes = r.bytes(from, usize::try_from(space.len().checked_sub(from + 2)?).ok()?)?;
        verify_scan(&bytes, self.spec(), 0).ok()?;
        self.validations_left -= 1;
        self.stats.validations += 1;
        let carved = jpeg::verify_whole(&r, 0)?;
        if carved.len != space.len() || r.first_missing(&extents).is_some() {
            return None;
        }
        Some(Reassembled { split, second: rest.first()?.clone(), pieces: rest.len() as u32 + 1, rest, extents, carved })
    }
}
