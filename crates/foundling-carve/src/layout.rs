//! Files written in three runs can occupy one uninterrupted stretch of
//! sectors. Try reordering adjacent runs, or undoing a round-robin write
//! involving two or three files. Geometry only proposes byte maps. Each
//! map must pass the format's checks and account for the last sector.
use std::ops::Range;

use crate::nested::{Search, complete};
use crate::{Carved, Check, Format, Reader, Reassembled, SearchSpace, formats};

mod continuity;

const MAX_WINDOW: u64 = 32 << 20;
const FILL_BLOCKS: u32 = 16;

pub(crate) struct Plan {
    pub at: u64,
    pub format: &'static str,
    pub join: Reassembled,
}

fn supported(f: &dyn Format, head: &[u8; 32]) -> bool {
    match f.name() {
        "zip" | "7z" | "rar" | "bzip2" | "jpeg" | "png" | "gzip" | "iso-bmff" | "flv" | "asf" | "wim" | "pdf"
        | "au" | "tiff" => true,
        "riff" => matches!(&head[8..12], b"AVI " | b"WAVE"),
        _ => false,
    }
}

// Limit both lists even on an input consisting entirely of headers.
struct Region<'f> {
    start: u64,
    end: u64,
    pads: Vec<u64>,
    heads: Vec<(u64, &'f dyn Format)>,
}

impl<'f> Search<'_, 'f> {
    fn region(&mut self, at: u64, pcm: bool) -> Option<Region<'f>> {
        let b = self.block;
        let window = self.limits.max_seam_bytes.min(MAX_WINDOW);
        let mut buf = [0u8; 4096];
        let sector = &mut buf[..b as usize];
        let mut start = at;
        let mut end = at;
        let mut pads = Vec::new();
        let mut heads = Vec::new();
        // Stop at a sustained run of one byte, not at a single blank
        // sector (common inside containers). The source edge also counts.
        for forward in [false, true] {
            let mut count = 0;
            let mut byte = 0;
            let mut pos = at;
            loop {
                let off = if forward {
                    if pos == self.reader.len() {
                        break;
                    }
                    pos
                } else {
                    if pos == 0 {
                        break;
                    }
                    pos.checked_sub(b)?
                };
                *self.budget = self.budget.checked_sub(1)?;
                if !self.reader.read(off, sector) {
                    return None;
                }
                pos = if forward { off.checked_add(b)? } else { off };
                if pos.abs_diff(at) > window.saturating_add(128 * b) {
                    return None;
                }
                if sector.iter().all(|v| *v == sector[0]) {
                    count = if byte == sector[0] { count + 1 } else { 1 };
                    byte = sector[0];
                    // A recording may start with a short silence.
                    let silence = pcm && forward && end == at + b && byte == 0;
                    let limit = if silence { 128 } else { FILL_BLOCKS };
                    if count >= limit {
                        break;
                    }
                    continue;
                }
                count = 0;
                if sector.ends_with(&[0; 8]) && pads.len() < 64 {
                    pads.push(off + b);
                }
                if forward {
                    end = pos;
                    if heads.len() < 4 && off > at && off - at <= self.limits.max_gap {
                        let h = sector.first_chunk::<32>()?;
                        if let Some(f) =
                            self.dispatch.candidates(h[0]).iter().copied().find(|&f| supported(f, h) && f.matches(h))
                        {
                            heads.push((off, f));
                        }
                    }
                } else {
                    start = pos;
                    if at - start > self.limits.max_gap_back.saturating_mul(2) {
                        return None;
                    }
                }
                if end - start > window {
                    return None;
                }
            }
        }
        if end - start < 3 * b
            || self.claimed.iter().any(|r| r.start < end && start < r.end)
            || self.reader.first_missing(&self.reader.space().extents(start, end - start)).is_some()
        {
            return None;
        }
        Some(Region { start, end, pads, heads })
    }

    pub fn three(&mut self, f: &dyn Format, at: u64, initial: Option<&Carved>) -> Vec<Plan> {
        let l = self.limits;
        if !l.enabled
            || l.max_pieces < 3
            || l.max_seams < 2
            || l.max_validations == 0
            || l.max_splits == 0
            || l.max_seam_bytes < 3 * 512
            || *self.budget == 0
            || l.max_gap == 0
            || !(512..=4096).contains(&self.block)
            || (initial.is_some_and(complete) && f.name() != "au")
            || !self.reader.array::<32>(at).is_some_and(|h| supported(f, &h))
        {
            return Vec::new();
        }
        let pcm = f.name() == "au" || (f.name() == "riff" && self.reader.array::<4>(at + 8) == Some(*b"WAVE"));
        let Some(region) = self.region(at, pcm) else { return Vec::new() };
        // Raw AU only records a size. Do not disturb an apparently
        // complete file unless its samples extend well into surrounding fill.
        if let Some(c) = initial.filter(|c| complete(c))
            && (region.start == at || c.len <= region.end - at + self.block * u64::from(FILL_BLOCKS))
        {
            return Vec::new();
        }
        let mut attempts = Attempts {
            search: self,
            left: l.max_validations.min(l.max_seams / 2).min(l.max_splits.min(12) as u32),
            bytes: l.max_seam_bytes,
        };
        if at == region.start && !region.heads.is_empty() {
            // A ZIP member can itself be the first physical block, ahead
            // of the real header. Only a full archive CRC can supersede it.
            if initial.is_some()
                && f.name() == "zip"
                && region.heads[0].1.name() == "zip"
                && let Some(plan) = attempts.reorder(&region, f, region.heads[0].0)
            {
                return vec![plan];
            }
            return attempts.interleaved(&region, f, initial);
        }
        if f.name() == "tiff" && at == region.start {
            return attempts.raster(&region, f).into_iter().collect();
        }
        attempts.reorder(&region, f, at).into_iter().collect()
    }
}

struct Attempts<'a, 's, 'f> {
    search: &'a mut Search<'s, 'f>,
    left: u32,
    bytes: u64,
}

// Try either side of a predicted block boundary. Keep the search small
// even when a caller sets very large budgets.
fn nearby(mid: u64, b: u64) -> impl Iterator<Item = u64> {
    std::iter::once(mid)
        .chain((1..=6).flat_map(move |i| [mid.checked_sub(i * b), mid.checked_add(i * b)].into_iter().flatten()))
}

impl Attempts<'_, '_, '_> {
    fn check(&mut self, f: &dyn Format, parts: [Range<u64>; 3], last: bool) -> Option<Plan> {
        let [a, b, c] = &parts;
        let s = &mut self.search;
        let limits = s.limits;
        let block = s.block;
        if parts.iter().any(|p| p.is_empty() || p.end > s.reader.len())
            || parts.windows(2).any(|w| {
                if w[1].start < w[0].start {
                    w[0].start - w[1].start > limits.max_gap_back
                } else {
                    w[1].start.saturating_sub(w[0].end) > limits.max_gap
                }
            })
        {
            return None;
        }
        let n = parts.iter().map(|p| p.end - p.start).sum::<u64>();
        self.bytes = self.bytes.checked_sub(n)?;
        *s.budget = s.budget.checked_sub(n.div_ceil(block))?;
        let chain = SearchSpace::chain(
            parts.iter().flat_map(|p| s.reader.space().extents(p.start, p.end - p.start)).map(|e| e.offset..e.end()),
        );
        let view = Reader::new(s.reader.source(), &chain);
        let split = a.end - a.start;
        let cuts = [split, split + (b.end - b.start)];
        let carved = match f.name() {
            "jpeg" => formats::jpeg::verify_whole(&view, 0)?,
            "wim" => formats::wim::joined(&view, cuts)?,
            _ => f.carve(&view, 0)?,
        };
        let tail = carved.len.checked_sub(cuts[1])?;
        if !complete(&carved)
            || tail == 0
            || tail > limits.max_tail
            || carved.len > n
            || (last && n - carved.len >= block)
        {
            return None;
        }
        match carved.ext {
            "tif" => continuity::rows(&view, cuts, block)?,
            "wav" | "au" => continuity::pcm(&view, cuts, carved.ext == "wav")?,
            "avi" => {
                view.find(cuts[1], tail, b"idx1")?;
            }
            "mp4" | "mov" | "wmv" | "wma" | "flv" | "wim" | "pdf" => {}
            _ if carved.check == Check::Verified => {}
            _ => return None,
        }
        let extents = chain.extents(0, carved.len);
        if view.first_missing(&extents).is_some() {
            return None;
        }
        let third = c.start..c.start.checked_add(tail)?;
        let join = Reassembled { extents, split, second: b.clone(), rest: vec![b.clone(), third], pieces: 3, carved };
        Some(Plan { at: a.start, format: f.name(), join })
    }

    // Of the six permutations, three collapse to one or two runs.
    // In B A C the prefix gives B's width. In C B A the suffix gives
    // A's width. In A C B, a padded final sector can tell us where B
    // starts. A repeated allocation width is a hypothesis, never proof.
    fn reorder(&mut self, r: &Region<'_>, f: &dyn Format, at: u64) -> Option<Plan> {
        if f.name() == "pdf" || (f.name() == "riff" && self.search.reader.array::<4>(at + 8) != Some(*b"WAVE")) {
            return None;
        }
        let b = self.search.block;
        let span = r.end - r.start;
        let mut choices = Vec::new();
        if at == r.start {
            let typical = span / b / 3 * b;
            let mut widths: Vec<_> = r.pads.iter().map(|p| r.end - p).filter(|&w| w > 0 && w < span / 2).collect();
            widths.sort_by_key(|w| w.abs_diff(typical));
            widths.truncate(2);
            // The end of C fixes the width of B independently of A.
            // Also try uneven cuts and a short final allocation.
            for &y in &widths {
                choices.push((y, y));
            }
            for &y in &widths {
                for x in nearby(y, b).skip(1).take(2) {
                    if x > 0 && x < span - y {
                        choices.push((x, y));
                    }
                }
            }
            for x in nearby(typical, b) {
                if x != 0 && x < span / 2 && !choices.contains(&(x, x)) {
                    choices.push((x, x));
                }
            }
        } else {
            let head = r.end - at;
            let prefix = at - r.start;
            // When C precedes B, its sector padding gives the cut
            // directly, even when B is much longer or shorter than A.
            if prefix > head
                && let Some(&cut) = r.pads.iter().filter(|&&p| p < at).min_by_key(|&&p| (at - p).abs_diff(head))
            {
                choices.push((head, at - cut));
            }
            for w in nearby(prefix.min(head), b) {
                if w > 0 && w < head {
                    choices.push((w, prefix));
                }
                if w > 0 && w < prefix && !choices.contains(&(head, w)) {
                    choices.push((head, w));
                }
            }
        }
        let mut result: Option<Plan> = None;
        for (x, y) in choices {
            if self.left == 0 {
                break;
            }
            self.left -= 1;
            let ranges = if at == r.start {
                [at..at + x, r.end - y..r.end, at + x..r.end - y]
            } else if x == r.end - at {
                [at..r.end, at - y..at, r.start..at - y]
            } else {
                [at..at + x, r.start..at, at + x..r.end]
            };
            let Some(p) = self.check(f, ranges, true) else { continue };
            if let Some(best) = &mut result {
                if f.name() != "jpeg" {
                    return None;
                }
                // A second byte order can decode to exactly the expected
                // MCU count. Keep the preferred layout for salvage, but
                // only the common prefix is trustworthy.
                let cut = best.join.first_difference(&p.join, self.search.reader.source());
                if cut < best.join.carved.len.max(p.join.carved.len) {
                    let intact = match best.join.carved.check {
                        Check::DamagedFrom { intact } => cut.min(intact),
                        _ => cut,
                    };
                    best.join.carved.check = Check::DamagedFrom { intact };
                }
            } else {
                result = Some(p);
            }
        }
        result
    }

    // A TIFF may have its directory in the last sector. Its logical
    // offset and the padded physical end constrain the sum of both gaps,
    // even when the intervening data has no recognizable signature.
    fn raster(&mut self, r: &Region<'_>, f: &dyn Format) -> Option<Plan> {
        let b = self.search.block;
        let reader = self.search.reader;
        let dir = match &reader.array::<4>(r.start)? {
            b"II*\0" => reader.u32le(r.start + 4)?,
            b"MM\0*" => reader.u32be(r.start + 4)?,
            _ => return None,
        };
        let len = (u64::from(dir) + 6).checked_next_multiple_of(b)?;
        if len == r.end - r.start {
            return self.reorder(r, f, r.start);
        }
        let mut result = None;
        for &end in &r.pads {
            let shift = (end - r.start).saturating_sub(len);
            if shift == 0 || !shift.is_multiple_of(2 * b) {
                continue;
            }
            let gap = shift / 2;
            for width in nearby(len / b / 3 * b, b).take(3) {
                if width == 0 || width >= len / 2 || self.left == 0 {
                    continue;
                }
                self.left -= 1;
                let second = r.start + width + gap;
                let third = second + width + gap;
                if let Some(p) = self.check(f, [r.start..r.start + width, second..second + width, third..end], true) {
                    if result.is_some() {
                        return None;
                    }
                    result = Some(p);
                }
            }
        }
        result
    }

    fn interleaved(&mut self, r: &Region<'_>, f: &dyn Format, initial: Option<&Carved>) -> Vec<Plan> {
        let b = self.search.block;
        let span = r.end - r.start;
        let mid = span / b / 3 * b;
        let mut heads = vec![(r.start, f)];
        heads.extend(r.heads.iter().copied().take_while(|(p, _)| p - r.start < span / 2));
        if !(2..=3).contains(&heads.len()) {
            return Vec::new();
        }
        // A size, closing index or PDF trailer can survive arbitrary
        // changes in the middle. Require another writer with stronger
        // evidence, such as packet framing or member CRCs.
        if heads.iter().all(|h| matches!(h.1.name(), "au" | "pdf" | "riff" | "tiff")) {
            return Vec::new();
        }
        // The first header distance gives the first writer's width.
        // A recorded length and a padded final sector also give a
        // stride even when the last round is much shorter or longer.
        let width = heads[1].0 - r.start;
        let mut strides = Vec::new();
        if let Some(len) = initial.and_then(|c| c.len.checked_next_multiple_of(b)).filter(|&n| n > 2 * width) {
            for &pad in &r.pads {
                let extra = (pad - r.start).saturating_sub(len);
                if extra > 0 && extra.is_multiple_of(2 * b) && strides.len() < 2 {
                    strides.push(width + extra / 2);
                }
            }
        }
        for s in nearby(mid, b) {
            if !strides.contains(&s) {
                strides.push(s);
            }
        }
        let mut result = Vec::new();
        for stride in strides {
            if self.left == 0 {
                break;
            }
            if stride <= heads[heads.len() - 1].0 - r.start || stride >= span / 2 {
                continue;
            }
            self.left -= 1;
            let mut tail = r.start + 2 * stride;
            let mut plans = Vec::new();
            for (i, &(at, format)) in heads.iter().enumerate() {
                let end = heads.get(i + 1).map_or(r.start + stride, |h| h.0);
                let Some(p) =
                    self.check(format, [at..end, at + stride..end + stride, tail..r.end], i + 1 == heads.len())
                else {
                    break;
                };
                let Some(next) = p.join.rest[1].end.checked_next_multiple_of(b) else { break };
                tail = next;
                plans.push(p);
            }
            if plans.len() == heads.len() {
                if !result.is_empty() {
                    return Vec::new();
                }
                // Never dismantle a complete neighbour. Its ordinary
                // carve has not run yet because we are at the first head.
                for &(at, format) in &heads[1..] {
                    let len = r.end - at;
                    let Some(bytes) = self.bytes.checked_sub(len) else { return Vec::new() };
                    self.bytes = bytes;
                    let reader = self.search.reader;
                    let window = SearchSpace::chain(reader.space().extents(at, len).iter().map(|e| e.offset..e.end()));
                    if format.carve(&Reader::new(reader.source(), &window), 0).as_ref().is_some_and(complete) {
                        return Vec::new();
                    }
                }
                result = plans;
            }
        }
        result
    }
}
