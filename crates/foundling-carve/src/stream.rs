//! The search space: the parts of a source worth carving, read as one
//! continuous stream.
//!
//! Foundling carves the *free* space (minus whatever the
//! filesystem pass already recovered) and treats it as one stream. So a
//! file that was written around a still-live file, and is fragmented around
//! it, reads back contiguously in the stream. That's how the common "file
//! continues in the next free cluster" case is solved without any search.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;

use foundling_block::{BlockSource, read_tolerant};
use foundling_core::{Extent, push_extent};

/// Sorted, disjoint physical byte ranges, read as one stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchSpace {
    ranges: Vec<Range<u64>>,
    /// `starts[i]` is the stream offset where `ranges[i]` begins.
    starts: Vec<u64>,
    len: u64,
}

impl SearchSpace {
    /// Build from any ranges: sorts, merges and drops empty ones.
    pub fn new(mut ranges: Vec<Range<u64>>) -> Self {
        ranges.retain(|r| r.start < r.end);
        ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<u64>> = Vec::new();
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        let mut starts = Vec::with_capacity(merged.len());
        let mut len = 0;
        for r in &merged {
            starts.push(len);
            len += r.end - r.start;
        }
        Self { ranges: merged, starts, len }
    }

    /// Physical ranges read in exactly this order, which needn't be sorted:
    /// a file put back together from pieces. Adjacent ranges are merged.
    /// Only reading and [`SearchSpace::extents`] make sense on the result.
    pub fn chain(ranges: impl IntoIterator<Item = Range<u64>>) -> Self {
        let mut merged: Vec<Range<u64>> = Vec::new();
        for r in ranges.into_iter().filter(|r| r.start < r.end) {
            match merged.last_mut() {
                Some(last) if last.end == r.start => last.end = r.end,
                _ => merged.push(r),
            }
        }
        let mut starts = Vec::with_capacity(merged.len());
        let mut len = 0;
        for r in &merged {
            starts.push(len);
            len += r.end - r.start;
        }
        Self { ranges: merged, starts, len }
    }

    /// The whole of `0..len`.
    pub fn whole(len: u64) -> Self {
        Self::new(vec![0..len])
    }

    /// Remove `holes` from the space.
    pub fn subtract(&self, holes: &[Range<u64>]) -> Self {
        let mut holes: Vec<Range<u64>> = holes.iter().filter(|h| h.start < h.end).cloned().collect();
        holes.sort_by_key(|h| h.start);
        let mut out = Vec::new();
        let mut hi = 0;
        for r in &self.ranges {
            let mut cur = r.start;
            while hi < holes.len() && holes[hi].end <= cur {
                hi += 1;
            }
            let mut k = hi;
            while cur < r.end {
                match holes.get(k) {
                    Some(h) if h.start < r.end => {
                        if h.start > cur {
                            out.push(cur..h.start);
                        }
                        cur = cur.max(h.end);
                        k += 1;
                    }
                    _ => {
                        out.push(cur..r.end);
                        break;
                    }
                }
            }
        }
        Self::new(out)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn ranges(&self) -> &[Range<u64>] {
        &self.ranges
    }

    fn index_of(&self, stream_off: u64) -> Option<usize> {
        if stream_off >= self.len {
            return None;
        }
        Some(self.starts.partition_point(|&s| s <= stream_off) - 1)
    }

    /// Physical offset of a stream offset.
    pub fn to_physical(&self, stream_off: u64) -> Option<u64> {
        let i = self.index_of(stream_off)?;
        Some(self.ranges[i].start + (stream_off - self.starts[i]))
    }

    /// The stream offset of the first byte at or after physical offset
    /// `phys` (the stream's length if there is none). Only meaningful for
    /// sorted spaces, not [`SearchSpace::chain`]s.
    pub fn stream_at_or_after(&self, phys: u64) -> u64 {
        let i = self.ranges.partition_point(|r| r.end <= phys);
        match self.ranges.get(i) {
            Some(r) => self.starts[i] + phys.saturating_sub(r.start),
            None => self.len,
        }
    }

    /// The physical extents behind `stream_off .. stream_off + len`.
    pub fn extents(&self, stream_off: u64, len: u64) -> Vec<Extent> {
        let mut out = Vec::new();
        let mut pos = stream_off;
        let end = (stream_off + len).min(self.len);
        while pos < end {
            let Some(i) = self.index_of(pos) else { break };
            let in_range = pos - self.starts[i];
            let avail = (self.ranges[i].end - self.ranges[i].start) - in_range;
            let n = avail.min(end - pos);
            push_extent(&mut out, Extent { offset: self.ranges[i].start + in_range, len: n });
            pos += n;
        }
        out
    }

    /// The portion of this search space from `stream_off` to the end.
    pub fn skip_stream(&self, stream_off: u64) -> Self {
        if stream_off == 0 {
            return self.clone();
        }
        if stream_off >= self.len {
            return Self::default();
        }
        let ranges =
            self.extents(stream_off, self.len - stream_off).into_iter().map(|e| e.offset..e.offset + e.len).collect();
        Self::new(ranges)
    }
}

const PAGE: u64 = 256 * 1024;
const PAGES_CACHED: usize = 64;

/// Random-access reads of the stream, with a small page cache. Format
/// parsers make many small reads.
///
/// Keep the physical ranges of zero-filled reads even after evicting the
/// associated page. Zeros can be legal data even in a checksummed format.
pub struct Reader<'a> {
    src: &'a dyn BlockSource,
    space: &'a SearchSpace,
    missing: RefCell<BTreeMap<u64, u64>>,
    cache: RefCell<VecDeque<(u64, Box<[u8]>)>>,
}

impl std::fmt::Debug for Reader<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reader").field("len", &self.space.len).finish()
    }
}

impl<'a> Reader<'a> {
    pub fn new(src: &'a dyn BlockSource, space: &'a SearchSpace) -> Self {
        Self { src, space, missing: RefCell::default(), cache: RefCell::new(VecDeque::new()) }
    }

    pub fn len(&self) -> u64 {
        self.space.len
    }

    pub fn is_empty(&self) -> bool {
        self.space.len == 0
    }

    pub fn space(&self) -> &SearchSpace {
        self.space
    }

    pub fn source(&self) -> &'a dyn BlockSource {
        self.src
    }

    fn record_missing(&self, mut hole: Range<u64>) {
        let mut missing = self.missing.borrow_mut();
        if let Some((&start, &end)) = missing.range(..=hole.start).next_back()
            && end >= hole.start
        {
            hole.start = start;
            hole.end = end.max(hole.end);
            missing.remove(&start);
        }
        while let Some((&start, &end)) = missing.range(hole.start..=hole.end).next() {
            missing.remove(&start);
            hole.end = end.max(hole.end);
        }
        // Bound memory on extremely damaged media. Err on the side of doubt.
        if missing.len() >= 65536 {
            missing.clear();
            hole = 0..u64::MAX;
        }
        missing.insert(hole.start, hole.end);
    }

    /// First byte of the file that a read had to substitute, in file order.
    pub fn first_missing(&self, extents: &[Extent]) -> Option<u64> {
        let missing = self.missing.borrow();
        if missing.is_empty() {
            return None;
        }
        let mut pos = 0u64;
        for e in extents {
            if missing.range(..=e.offset).next_back().is_some_and(|(_, end)| *end > e.offset) {
                return Some(pos);
            }
            if let Some((&at, _)) = missing.range(e.offset..e.offset.saturating_add(e.len)).next() {
                return Some(pos.saturating_add(at - e.offset));
            }
            pos = pos.saturating_add(e.len);
        }
        None
    }

    fn load_page(&self, page: u64) -> Box<[u8]> {
        let start = page * PAGE;
        let n = PAGE.min(self.space.len - start) as usize;
        let mut buf = vec![0u8; n].into_boxed_slice();
        let mut filled = 0usize;
        for e in self.space.extents(start, n as u64) {
            let chunk = &mut buf[filled..filled + e.len as usize];
            for hole in read_tolerant(self.src, e.offset, chunk).missing {
                self.record_missing(hole);
            }
            filled += e.len as usize;
        }
        buf
    }

    /// Fill `buf` from stream offset `off`. Returns false if that runs past the end.
    pub fn read(&self, off: u64, buf: &mut [u8]) -> bool {
        let Some(end) = off.checked_add(buf.len() as u64) else { return false };
        if end > self.space.len {
            return false;
        }
        let mut pos = off;
        let mut done = 0usize;
        while done < buf.len() {
            let page = pos / PAGE;
            let within = (pos % PAGE) as usize;
            let mut cache = self.cache.borrow_mut();
            let idx = match cache.iter().position(|(p, _)| *p == page) {
                Some(i) => i,
                None => {
                    if cache.len() >= PAGES_CACHED {
                        cache.pop_back();
                    }
                    cache.push_front((page, self.load_page(page)));
                    0
                }
            };
            let data = &cache[idx].1;
            let n = (data.len() - within).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&data[within..within + n]);
            done += n;
            pos += n as u64;
        }
        true
    }

    pub fn bytes(&self, off: u64, n: usize) -> Option<Vec<u8>> {
        // Lengths come from the data: check them before allocating, so a
        // bogus 4 GiB field costs nothing.
        if off.checked_add(n as u64).is_none_or(|end| end > self.space.len) {
            return None;
        }
        let mut v = vec![0u8; n];
        self.read(off, &mut v).then_some(v)
    }

    pub fn array<const N: usize>(&self, off: u64) -> Option<[u8; N]> {
        let mut a = [0u8; N];
        self.read(off, &mut a).then_some(a)
    }

    pub fn u8(&self, off: u64) -> Option<u8> {
        self.array::<1>(off).map(|a| a[0])
    }
    pub fn u16be(&self, off: u64) -> Option<u16> {
        self.array(off).map(u16::from_be_bytes)
    }
    pub fn u16le(&self, off: u64) -> Option<u16> {
        self.array(off).map(u16::from_le_bytes)
    }
    pub fn u32be(&self, off: u64) -> Option<u32> {
        self.array(off).map(u32::from_be_bytes)
    }
    pub fn u32le(&self, off: u64) -> Option<u32> {
        self.array(off).map(u32::from_le_bytes)
    }
    pub fn u64be(&self, off: u64) -> Option<u64> {
        self.array(off).map(u64::from_be_bytes)
    }
    pub fn u64le(&self, off: u64) -> Option<u64> {
        self.array(off).map(u64::from_le_bytes)
    }

    /// Find `needle` at or after `from`, searching at most `limit` bytes.
    pub fn find(&self, from: u64, limit: u64, needle: &[u8]) -> Option<u64> {
        const CHUNK: usize = 1 << 20;
        let end = from.saturating_add(limit).min(self.space.len);
        let mut pos = from;
        let overlap = needle.len().saturating_sub(1) as u64;
        while pos < end {
            let n = (end - pos).min(CHUNK as u64) as usize;
            let buf = self.bytes(pos, n)?;
            if let Some(i) = buf.windows(needle.len()).position(|w| w == needle) {
                return Some(pos + i as u64);
            }
            if pos + n as u64 >= end {
                break;
            }
            pos += (n as u64).saturating_sub(overlap).max(1);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;

    #[test]
    fn subtract_and_map() {
        let s = SearchSpace::whole(100).subtract(&[10..20, 50..60, 95..200]);
        assert_eq!(s.ranges(), &[0..10, 20..50, 60..95]);
        assert_eq!(s.len(), 75);
        assert_eq!(s.to_physical(10), Some(20));
        assert_eq!(s.to_physical(40), Some(60));
        assert_eq!(s.extents(5, 10), vec![Extent { offset: 5, len: 5 }, Extent { offset: 20, len: 5 }]);
    }

    #[test]
    fn reader_skips_holes() {
        let data: Vec<u8> = (0..=255u8).collect();
        let src = MemSource::new(data);
        let s = SearchSpace::whole(256).subtract(&[4..8]);
        let r = Reader::new(&src, &s);
        assert_eq!(r.bytes(2, 4), Some(vec![2, 3, 8, 9]));
        assert_eq!(r.find(0, 1000, &[200, 201]), Some(196));
        assert!(r.bytes(250, 10).is_none());
        // A length read from the data that runs past the end is refused
        // before anything is allocated.
        assert!(r.bytes(0, usize::MAX).is_none());
        assert!(r.bytes(u64::MAX, 2).is_none());
    }

    #[test]
    fn chain_keeps_order() {
        let data: Vec<u8> = (0..=255u8).collect();
        let src = MemSource::new(data);
        let s = SearchSpace::chain([200..204, 10..12, 12..14]);
        assert_eq!(s.ranges(), &[200..204, 10..14]);
        let r = Reader::new(&src, &s);
        assert_eq!(r.bytes(2, 4), Some(vec![202, 203, 10, 11]));
        assert_eq!(s.extents(3, 3), vec![Extent { offset: 203, len: 1 }, Extent { offset: 10, len: 2 }]);
        let sorted = SearchSpace::whole(100).subtract(&[10..20]);
        assert_eq!(sorted.stream_at_or_after(5), 5);
        assert_eq!(sorted.stream_at_or_after(15), 10);
        assert_eq!(sorted.stream_at_or_after(25), 15);
        assert_eq!(sorted.stream_at_or_after(500), 90);
    }

    #[test]
    fn skip_stream_trims_prefix() {
        let s = SearchSpace::whole(100).subtract(&[10..20, 50..60]);
        assert_eq!(s.len(), 80);
        assert_eq!(s.skip_stream(0), s);
        let skipped = s.skip_stream(15);
        assert_eq!(skipped.len(), 65);
        assert_eq!(skipped.ranges(), &[25..50, 60..100]);
        assert!(s.skip_stream(80).is_empty());
        assert!(s.skip_stream(200).is_empty());
    }
}
