//! A file may continue after another complete file, or wrap to an
//! earlier run. Sector boundaries propose joins. Only a format check
//! can admit one.
//! Validate both objects independently and keep the inner start visible to
//! the main scan. Never cut a hole in an already valid container.
use super::{Carved, Check, Dispatch, Format, GapLimits, Reader, Reassembled, SearchSpace};
use std::ops::Range;

const WINDOW: u64 = 64 << 20;
const MAX_HEAD: u64 = 16 << 20;

pub(crate) struct Search<'a, 'f> {
    pub reader: &'a Reader<'a>,
    pub dispatch: &'a Dispatch<'f>,
    pub limits: &'a GapLimits,
    pub block: u64,
    pub claimed: &'a [Range<u64>],
    pub budget: &'a mut u64,
}

fn supported(name: &str) -> bool {
    matches!(name, "pdf" | "zip" | "gif" | "asf" | "riff" | "flv" | "iso-bmff" | "7z" | "gzip")
}

pub(crate) fn complete(c: &Carved) -> bool {
    !c.end_uncertain && matches!(c.check, Check::Verified | Check::StructureOk)
}

impl Search<'_, '_> {
    pub fn around(&mut self, outer: &dyn Format, at: u64, initial: Option<&Carved>) -> Option<Reassembled> {
        if !self.limits.enabled
            || self.limits.max_pieces < 2
            || self.block < 512
            || self.limits.max_gap == 0
            || self.limits.max_splits == 0
        {
            return None;
        }
        if initial.is_some_and(complete) {
            return None;
        }
        let mut tries = self.limits.max_validations.min(12);
        if let Some(rotated) = self.wrap(outer, at, &mut tries) {
            return Some(rotated);
        }
        self.join(outer, at, initial, 0, &mut tries)
    }

    // The last allocation can be just before the first. Look for a
    // transition from filled sectors to data on each side of the start.
    // Require a validated file ending in the sector just before its own
    // header. Never rotate raw samples, weak signatures or a claimed run.
    fn wrap(&mut self, f: &dyn Format, at: u64, tries: &mut u32) -> Option<Reassembled> {
        let b = self.block;
        if *tries == 0
            || at < b
            || b > 4096
            || self.limits.max_gap_back < b
            || !matches!(f.name(), "pdf" | "zip" | "7z" | "gzip" | "rar" | "png" | "gif" | "iso-bmff" | "riff")
        {
            return None;
        }
        let r = self.reader;
        if f.name() == "riff" && r.array::<4>(at.checked_add(8)?) != Some(*b"AVI ") {
            return None;
        }
        let mut scratch = [0u8; 4096];
        let mut filled = |offset: u64| -> Option<bool> {
            *self.budget = self.budget.checked_sub(1)?;
            let buf = &mut scratch[..b as usize];
            r.read(offset, buf).then(|| buf.iter().all(|&v| v == buf[0]))
        };
        let mut start = at;
        while start >= b && !filled(start - b)? {
            start -= b;
            if at - start > self.limits.max_gap_back.min(self.limits.max_tail) {
                return None;
            }
        }
        if start == at || self.claimed.iter().any(|p| p.start < at && p.end > start) {
            return None;
        }
        let mut end = at.checked_add(b)?;
        while end < r.len() && !filled(end)? {
            end = end.checked_add(b)?;
            if end - at > MAX_HEAD.min(self.limits.max_gap) {
                return None;
            }
        }
        if end > r.len()
            || end - at > self.limits.max_gap
            || end - start > self.limits.max_seam_bytes
            || self.claimed.iter().any(|p| p.start < end && p.end > at)
        {
            return None;
        }
        *tries -= 1;
        let split = end - at;
        let first = r.space().extents(at, split);
        let last = r.space().extents(start, at - start);
        let chain = SearchSpace::chain(first.iter().chain(&last).map(|x| x.offset..x.end()));
        let view = Reader::new(r.source(), &chain);
        let carved = f.carve(&view, 0)?;
        if !complete(&carved)
            || carved.len <= split
            || carved.len > chain.len()
            || chain.len() - carved.len >= b
            || (carved.check != Check::Verified && !matches!(carved.ext, "pdf" | "mp4" | "mov" | "avi"))
            || (carved.ext == "avi" && view.find(split, carved.len - split, b"idx1").is_none())
        {
            return None;
        }
        let extents = chain.extents(0, carved.len);
        if view.first_missing(&extents).is_some() {
            return None;
        }
        let second = start..start.checked_add(carved.len - split)?;
        Some(Reassembled { extents, split, rest: vec![second.clone()], second, pieces: 2, carved })
    }

    fn join(
        &mut self,
        outer: &dyn Format,
        at: u64,
        initial: Option<&Carved>,
        depth: u8,
        tries: &mut u32,
    ) -> Option<Reassembled> {
        if !supported(outer.name()) || initial.is_some_and(complete) || depth >= 3 || *tries == 0 {
            return None;
        }
        // Raw pixels or PCM could be arbitrary bytes. A size field by
        // itself cannot distinguish a hole from an overwrite.
        if outer.name() == "riff" && self.reader.array::<4>(at.checked_add(8)?) != Some(*b"AVI ") {
            return None;
        }
        let r = self.reader;
        let limit = r.len().saturating_sub(at).min(WINDOW).min(self.limits.max_seam_bytes);
        let head = initial
            .map_or(MAX_HEAD, |c| c.len.saturating_add(256 << 10).min(MAX_HEAD))
            .min(limit)
            .min(self.limits.max_gap);
        let mut split = self.block;
        while split < head && *self.budget > 0 && *tries > 0 {
            *self.budget -= 1;
            let inside = at.checked_add(split)?;
            let h = r.array::<32>(inside)?;
            let Some(inner) = self.dispatch.candidates(h[0]).iter().copied().find(|f| {
                let name = f.name();
                (supported(name) || matches!(name, "jpeg" | "png" | "tiff" | "mpeg-ps" | "rar" | "bzip2" | "xz"))
                    && f.matches(&h)
            }) else {
                split = split.checked_add(self.block)?;
                continue;
            };
            *tries -= 1;
            let inner_space = window(r, inside, limit - split);
            let view = Reader::new(r.source(), &inner_space);
            let c = inner.carve(&view, 0);
            let skip = if let Some(c) = c.as_ref().filter(|c| {
                complete(c)
                    || (inner.name() == "mpeg-ps"
                        && c.check == Check::StructureOk
                        && c.len >= self.block.saturating_mul(4))
            }) {
                if view.first_missing(&inner_space.extents(0, c.len)).is_some() {
                    return None;
                }
                c.len
            } else if let Some(j) = self.join(inner, inside, c.as_ref(), depth + 1, tries) {
                j.second.end.checked_sub(inside)?
            } else {
                split = split.checked_add(self.block)?;
                continue;
            };
            let after = inside.checked_add(skip.checked_next_multiple_of(self.block)?)?;
            if skip == 0 || after >= at + limit {
                return None;
            }
            let first = r.space().extents(at, split);
            let last = r.space().extents(after, at + limit - after);
            let chain = SearchSpace::chain(first.iter().chain(&last).map(|x| x.offset..x.end()));
            let joined = Reader::new(r.source(), &chain);
            let carved = outer.carve(&joined, 0)?;
            if !complete(&carved) || carved.len <= split || carved.len > chain.len() {
                return None;
            }
            // For AVI make sure the recovered continuation actually
            // contains the closing index, not just an arbitrary movi tail.
            if carved.ext == "avi"
                && joined.find(split, carved.len - split, b"idx1").is_none()
                && joined.find(split, carved.len - split, b"indx").is_none()
            {
                return None;
            }
            let second = after..after.checked_add(carved.len - split)?;
            if self.claimed.iter().any(|p| p.start < second.end && p.end > after) {
                return None;
            }
            let extents = chain.extents(0, carved.len);
            if joined.first_missing(&extents).is_some() {
                return None;
            }
            return Some(Reassembled { extents, split, rest: vec![second.clone()], second, pieces: 2, carved });
        }
        None
    }
}

fn window(r: &Reader<'_>, start: u64, len: u64) -> SearchSpace {
    SearchSpace::chain(r.space().extents(start, len).iter().map(|e| e.offset..e.end()))
}
