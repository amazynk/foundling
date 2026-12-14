//! Reading a file's bytes at any offset, decompressing where needed.

use std::ops::Range;

use foundling_block::{BlockSource, read_tolerant};

use crate::{Entry, Extent, Span, decmpfs, lznt1};

/// The largest compression unit that is decoded (NTFS's is 64 KiB). Larger
/// claims are damage, and never cause a large allocation.
pub const MAX_COMPRESSION_UNIT: u64 = 1 << 20;

/// Whether a compression unit size can be decoded.
pub(crate) fn unit_ok(unit: u64) -> bool {
    (512..=MAX_COMPRESSION_UNIT).contains(&unit) && unit.is_multiple_of(512)
}

/// Fill `buf` with `entry`'s contents from file offset `off`.
///
/// Works for every kind of entry: plain extents, sparse holes, data past
/// the valid length (zeros), and compressed data (see
/// [`crate::Evidence::Lznt1`]), which is decompressed unit by unit.
///
/// Returns the file ranges that couldn't be read or decoded, in order.
/// They are zeros in `buf`. Bytes past the end of the file are zeros too,
/// but aren't reported.
pub fn read_at(volume: &dyn BlockSource, entry: &Entry, off: u64, buf: &mut [u8]) -> Vec<Range<u64>> {
    read_with(volume, entry, &positioned(entry), off, buf)
}

/// [`read_at`] with the entry's [`positioned`] spans worked out already, for
/// callers that read a file piece by piece.
pub(crate) fn read_with(
    volume: &dyn BlockSource,
    entry: &Entry,
    spans: &[(u64, Span)],
    off: u64,
    buf: &mut [u8],
) -> Vec<Range<u64>> {
    buf.fill(0);
    let end = off.saturating_add(buf.len() as u64).min(entry.valid_size());
    let mut missing = Vec::new();
    if off >= end || entry.is_dir() {
        return missing;
    }
    if let Some(p) = entry.pieces() {
        crate::pieces::read_pieces(volume, p, off, end, buf, &mut missing);
        return merge(missing);
    }
    if let Some(t) = entry.decmpfs_type() {
        read_decmpfs(volume, spans, t, entry.size, off, end, buf, &mut missing);
        return merge(missing);
    }
    match entry.compression_unit() {
        None => read_plain(volume, spans, off, end, buf, &mut missing),
        Some(unit) if unit_ok(unit) => read_compressed(volume, spans, unit, off, end, buf, &mut missing),
        Some(_) => missing.push(off..end),
    }
    merge(missing)
}

/// Each span with the file offset it starts at.
pub(crate) fn positioned(entry: &Entry) -> Vec<(u64, Span)> {
    let mut pos = 0u64;
    entry
        .spans()
        .into_iter()
        .map(|s| {
            let at = pos;
            pos = pos.saturating_add(span_len(&s));
            (at, s)
        })
        .collect()
}

fn span_len(s: &Span) -> u64 {
    match s {
        Span::Data(e) => e.len,
        Span::Zeros(n) => *n,
    }
}

/// Read file bytes `off..end` of plain (uncompressed) data into `buf`.
fn read_plain(
    volume: &dyn BlockSource,
    spans: &[(u64, Span)],
    off: u64,
    end: u64,
    buf: &mut [u8],
    missing: &mut Vec<Range<u64>>,
) {
    let mut covered = off;
    for &(at, s) in spans {
        let s_end = at.saturating_add(span_len(&s));
        if s_end <= off {
            continue;
        }
        if at >= end {
            break;
        }
        let (lo, hi) = (at.max(off), s_end.min(end));
        if let Span::Data(e) = s {
            let disk = e.offset.saturating_add(lo - at);
            let rep = read_tolerant(volume, disk, &mut buf[(lo - off) as usize..(hi - off) as usize]);
            missing.extend(rep.missing.iter().map(|m| lo + (m.start - disk)..lo + (m.end - disk)));
        }
        covered = hi;
    }
    // Valid data that nothing describes.
    if covered < end {
        missing.push(covered..end);
    }
}

/// Read file bytes `off..end` of compressed data into `buf`, decoding each
/// unit they touch.
fn read_compressed(
    volume: &dyn BlockSource,
    spans: &[(u64, Span)],
    unit: u64,
    off: u64,
    end: u64,
    buf: &mut [u8],
    missing: &mut Vec<Range<u64>>,
) {
    let mut out = vec![0u8; unit as usize];
    for u in off / unit..end.div_ceil(unit) {
        let start = u * unit;
        let bad = decode_unit(volume, spans, start, &mut out);
        let (lo, hi) = (start.max(off), (start + unit).min(end));
        buf[(lo - off) as usize..(hi - off) as usize]
            .copy_from_slice(&out[(lo - start) as usize..(hi - start) as usize]);
        if let Some(b) = bad {
            let from = (start + b as u64).max(lo);
            if from < hi {
                buf[(from - off) as usize..(hi - off) as usize].fill(0);
                missing.push(from..hi);
            }
        }
    }
}

/// Decode the unit starting at file offset `start` into `out` (one unit
/// long). Returns the offset into the unit from which it couldn't be
/// read or decoded, if anywhere.
fn decode_unit(volume: &dyn BlockSource, spans: &[(u64, Span)], start: u64, out: &mut [u8]) -> Option<usize> {
    out.fill(0);
    let end = start + out.len() as u64;
    // The unit's pieces, clipped to it.
    let first = spans.partition_point(|(at, s)| at.saturating_add(span_len(s)) <= start);
    let mut pieces: Vec<(u64, Span)> = Vec::new();
    for &(at, s) in &spans[first..] {
        if at >= end {
            break;
        }
        let (lo, hi) = (at.max(start), at.saturating_add(span_len(&s)).min(end));
        let piece = match s {
            Span::Data(e) => Span::Data(Extent { offset: e.offset.saturating_add(lo - at), len: hi - lo }),
            Span::Zeros(_) => Span::Zeros(hi - lo),
        };
        pieces.push((lo - start, piece));
    }
    let stored: u64 = pieces.iter().filter(|(_, s)| matches!(s, Span::Data(_))).map(|(_, s)| span_len(s)).sum();
    let covered: u64 = pieces.iter().map(|(_, s)| span_len(s)).sum();
    if pieces.is_empty() {
        // Nothing says where this unit is.
        return Some(0);
    }
    if stored == 0 {
        // All hole: zeros.
        return None;
    }
    if stored == out.len() as u64 && covered == stored {
        // Stored as is.
        let mut bad: Option<usize> = None;
        for (at, s) in &pieces {
            if let Span::Data(e) = s {
                let at = *at as usize;
                let rep = read_tolerant(volume, e.offset, &mut out[at..at + e.len as usize]);
                if let Some(m) = rep.missing.first() {
                    let b = at + (m.start - e.offset) as usize;
                    bad = Some(bad.map_or(b, |x| x.min(b)));
                }
            }
        }
        return bad;
    }
    // Compressed: the data before the hole holds the LZNT1 stream.
    let mut input = Vec::with_capacity(stored as usize);
    let mut trusted: Option<usize> = None;
    for (_, s) in &pieces {
        let Span::Data(e) = s else { break };
        let at = input.len();
        input.resize(at + e.len as usize, 0);
        let rep = read_tolerant(volume, e.offset, &mut input[at..]);
        if trusted.is_none()
            && let Some(m) = rep.missing.first()
        {
            trusted = Some(at + (m.start - e.offset) as usize);
        }
    }
    let trusted = trusted.unwrap_or(input.len());
    lznt1::decompress_unit(&input, trusted, out).err()
}

/// The largest decmpfs stream piece read in one go: a whole attribute, a
/// block table, or one block. Larger claims are damage.
const MAX_DECMPFS_READ: u64 = 32 << 20;

/// Stream bytes `range` of a decmpfs file (its extents, in order), or `None`
/// if any of them can't be read or nothing describes them.
fn read_stream(volume: &dyn BlockSource, spans: &[(u64, Span)], range: Range<u64>) -> Option<Vec<u8>> {
    let len = range.end.checked_sub(range.start)?;
    if len > MAX_DECMPFS_READ {
        return None;
    }
    let mut out = vec![0u8; len as usize];
    let mut missing = Vec::new();
    read_plain(volume, spans, range.start, range.end, &mut out, &mut missing);
    missing.is_empty().then_some(out)
}

/// Read file bytes `off..end` of a file macOS stored compressed (see
/// [`crate::Evidence::Decmpfs`]), decoding the blocks they touch.
#[allow(clippy::too_many_arguments)]
fn read_decmpfs(
    volume: &dyn BlockSource,
    spans: &[(u64, Span)],
    compression_type: u32,
    size: u64,
    off: u64,
    end: u64,
    buf: &mut [u8],
    missing: &mut Vec<Range<u64>>,
) {
    let stream_len: u64 = spans.iter().map(|(_, s)| span_len(s)).sum();
    if !decmpfs::is_supported(compression_type) {
        missing.push(off..end);
        return;
    }
    if !decmpfs::in_resource_fork(compression_type) {
        // The whole file is one block, kept in the attribute.
        let decoded =
            (size <= MAX_DECMPFS_READ).then(|| read_stream(volume, spans, 0..stream_len)).flatten().and_then(|input| {
                let mut out = vec![0u8; size as usize];
                decmpfs::decode_block(compression_type, &input, &mut out).ok().map(|()| out)
            });
        match decoded {
            Some(out) => buf.copy_from_slice(&out[off as usize..end as usize]),
            None => missing.push(off..end),
        }
        return;
    }
    // The block table first: a guess at its size, then exactly what it needs.
    let mut head_len = stream_len.min(4096);
    let layout = loop {
        let Some(head) = read_stream(volume, spans, 0..head_len) else { break None };
        match decmpfs::resource_layout(compression_type, &head, size, stream_len) {
            Ok(l) => break l,
            Err(need) if (need as u64) > head_len && (need as u64) <= stream_len => head_len = need as u64,
            Err(_) => break None,
        }
    };
    let Some(layout) = layout else {
        missing.push(off..end);
        return;
    };
    let first = (off / decmpfs::BLOCK) as usize;
    let mut out = vec![0u8; decmpfs::BLOCK as usize];
    for (i, (range, out_len)) in layout.blocks.iter().enumerate().skip(first) {
        let start = i as u64 * decmpfs::BLOCK;
        if start >= end {
            break;
        }
        let (lo, hi) = (start.max(off), (start + out_len).min(end));
        if lo >= hi {
            continue;
        }
        let out = &mut out[..*out_len as usize];
        let ok = read_stream(volume, spans, range.clone())
            .is_some_and(|input| decmpfs::decode_block(compression_type, &input, out).is_ok());
        if ok {
            buf[(lo - off) as usize..(hi - off) as usize]
                .copy_from_slice(&out[(lo - start) as usize..(hi - start) as usize]);
        } else {
            missing.push(lo..hi);
        }
    }
}

/// Sort and join touching ranges.
fn merge(mut v: Vec<Range<u64>>) -> Vec<Range<u64>> {
    v.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(l) if r.start <= l.end => l.end = l.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntryKind, Evidence, Listing, NewEntry, Origin, Recoverability};
    use foundling_block::{MemSource, sim::FaultySource};

    fn file(size: u64, extents: Vec<Extent>, evidence: Vec<Evidence>) -> Entry {
        let mut l = Listing::default();
        let id = l.push(NewEntry {
            parent: None,
            name: "f".into(),
            kind: EntryKind::File,
            origin: Origin::Live,
            size,
            extents,
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence,
            record_offset: None,
        });
        l.entries.swap_remove(id.0 as usize)
    }

    /// LZNT1 with one uncompressed chunk per 4 KiB: valid, simple to make.
    fn stored_raw(data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        for c in data.chunks(4096) {
            v.extend((((c.len() - 1) as u16) | 0x3000).to_le_bytes());
            v.extend(c);
        }
        v
    }

    #[test]
    fn plain_reads_match_restore_and_report_gaps() {
        let vol = MemSource::new((0..8192u32).map(|i| i as u8).collect::<Vec<_>>());
        let e = file(
            300,
            vec![Extent { offset: 1000, len: 100 }, Extent { offset: 3000, len: 50 }],
            vec![Evidence::SparseHole { offset: 100, len: 100 }],
        );
        let mut buf = vec![0xEE; 300];
        let missing = read_at(&vol, &e, 0, &mut buf);
        assert_eq!(buf[0], 1000u32 as u8);
        assert!(buf[100..200].iter().all(|&b| b == 0));
        assert_eq!(buf[200], 3000u32 as u8);
        // The extents stop 50 bytes short of the size.
        assert_eq!(missing, vec![250..300]);
        let mut mid = vec![0; 20];
        assert!(read_at(&vol, &e, 90, &mut mid).is_empty());
        assert_eq!(mid[..10], buf[90..100]);
    }

    #[test]
    fn compressed_units_plain_compressed_and_hole() {
        // Unit size 8 KiB on a 512-byte "cluster" volume. Unit 0 is stored
        // as is (all on disk), unit 1 compressed (data, then a hole), unit 2
        // all hole, unit 3 compressed and the file ends inside it.
        let unit = 8192u64;
        let plain: Vec<u8> = (0..unit).map(|i| (i * 7) as u8).collect();
        // Unit 1 holds two raw chunks: 6096 bytes, then zeros to its end.
        let packed: Vec<u8> = (0..6096u32).map(|i| (i % 251) as u8).collect();
        let tail: Vec<u8> = (0..3000u32).map(|i| (i % 13) as u8).collect();
        let s1 = stored_raw(&packed);
        let s3 = stored_raw(&tail);
        let mut disk = vec![0u8; 64 << 10];
        disk[0..unit as usize].copy_from_slice(&plain);
        let a1 = 20_000usize;
        disk[a1..a1 + s1.len()].copy_from_slice(&s1);
        let a3 = 40_000usize;
        disk[a3..a3 + s3.len()].copy_from_slice(&s3);
        let r = |n: usize| (n as u64).next_multiple_of(512);
        let (l1, l3) = (r(s1.len()), r(s3.len()));
        let e = file(
            3 * unit + 3000,
            vec![
                Extent { offset: 0, len: unit },
                Extent { offset: a1 as u64, len: l1 },
                Extent { offset: a3 as u64, len: l3 },
            ],
            vec![
                Evidence::SparseHole { offset: unit + l1, len: unit - l1 + unit },
                Evidence::SparseHole { offset: 3 * unit + l3, len: unit - l3 },
                Evidence::Lznt1 { unit },
            ],
        );
        assert!(l1 < unit, "a compressed unit is stored in less than a unit");
        let mut expect = plain.clone();
        expect.extend(&packed);
        expect.extend(vec![0u8; unit as usize - packed.len()]);
        expect.extend(vec![0u8; unit as usize]);
        expect.extend(&tail);

        let vol = MemSource::new(disk.clone());
        let mut buf = vec![0u8; expect.len()];
        assert!(read_at(&vol, &e, 0, &mut buf).is_empty());
        assert_eq!(buf, expect);
        // Any window reads the same bytes.
        let mut w = vec![0u8; 5000];
        assert!(read_at(&vol, &e, unit - 100, &mut w).is_empty());
        assert_eq!(w, expect[unit as usize - 100..unit as usize + 4900]);

        let mut out = Vec::new();
        let rep = crate::restore_to(&vol, &e, &mut out).unwrap_or_else(|err| panic!("{err}"));
        assert!(rep.unreadable.is_empty());
        assert_eq!(out, expect);

        // A bad sector in unit 1's stored data: that unit is unreadable from
        // the chunk it hits, and nothing else is.
        let bad = FaultySource::new(MemSource::new(disk), vec![a1 as u64 + 5000..a1 as u64 + 5512]);
        let missing = read_at(&bad, &e, 0, &mut buf);
        assert_eq!(missing, vec![unit + 4096..2 * unit]);
        assert_eq!(buf[..(unit + 4096) as usize], expect[..(unit + 4096) as usize]);
        assert_eq!(buf[2 * unit as usize..], expect[2 * unit as usize..]);
    }

    /// A resource fork of `blocks` in the given compression type's layout.
    fn rsrc(t: u32, blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut v = Vec::new();
        if t == 4 {
            v.extend(0x100u32.to_be_bytes());
            v.resize(0x104, 0);
            let table = 4 + 8 * blocks.len();
            v.extend((blocks.len() as u32).to_le_bytes());
            let mut at = table;
            for b in blocks {
                v.extend((at as u32).to_le_bytes());
                v.extend((b.len() as u32).to_le_bytes());
                at += b.len();
            }
        } else {
            let mut at = 4 * (blocks.len() + 1);
            v.extend((at as u32).to_le_bytes());
            for b in blocks {
                at += b.len();
                v.extend((at as u32).to_le_bytes());
            }
        }
        for b in blocks {
            v.extend(b);
        }
        v
    }

    #[test]
    fn decmpfs_resource_fork_and_inline() {
        let size = 2 * crate::decmpfs::BLOCK + 1000;
        let plain: Vec<u8> = (0..size).map(|i| (i / 300) as u8 ^ (i as u8 & 3)).collect();
        let chunks: Vec<&[u8]> = plain.chunks(crate::decmpfs::BLOCK as usize).collect();
        // zlib blocks, one stored raw behind 0xFF.
        let mut z: Vec<Vec<u8>> = chunks.iter().map(|c| miniz_oxide::deflate::compress_to_vec_zlib(c, 6)).collect();
        z[1] = [&[0xFFu8][..], chunks[1]].concat();
        // LZVN blocks stored raw behind 0x06, the last as literals only.
        let mut l: Vec<Vec<u8>> = chunks.iter().map(|c| [&[0x06u8][..], c].concat()).collect();
        let last = chunks[2];
        let mut lit = Vec::new();
        for part in last.chunks(271) {
            lit.push(0xE0);
            lit.push((part.len() - 16) as u8);
            lit.extend(part);
        }
        lit.extend([0x06, 0, 0, 0, 0, 0, 0, 0]);
        l[2] = lit;
        for (t, stream) in [(4u32, rsrc(4, &z)), (8, rsrc(8, &l))] {
            // Split the stream over two extents.
            let mut disk = vec![0u8; 3 << 20];
            let cut = stream.len() / 3;
            disk[4096..4096 + cut].copy_from_slice(&stream[..cut]);
            disk[1 << 20..(1 << 20) + stream.len() - cut].copy_from_slice(&stream[cut..]);
            let e = file(
                size,
                vec![
                    Extent { offset: 4096, len: cut as u64 },
                    Extent { offset: 1 << 20, len: (stream.len() - cut) as u64 },
                ],
                vec![Evidence::Decmpfs { compression_type: t }],
            );
            let vol = MemSource::new(disk);
            let mut buf = vec![0u8; size as usize];
            assert!(read_at(&vol, &e, 0, &mut buf).is_empty(), "type {t}");
            assert!(buf == plain, "type {t}");
            let mut w = vec![0u8; 3000];
            assert!(read_at(&vol, &e, crate::decmpfs::BLOCK - 10, &mut w).is_empty());
            assert_eq!(w[..], plain[crate::decmpfs::BLOCK as usize - 10..][..3000]);
            let mut out = Vec::new();
            let rep = crate::restore_to(&vol, &e, &mut out).unwrap_or_else(|err| panic!("{err}"));
            assert!(rep.unreadable.is_empty() && out == plain, "type {t}");
        }
        // Inline zlib.
        let small = b"hello hello hello hello, a small compressed file".to_vec();
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&small, 9);
        let mut disk = vec![0u8; 8192];
        disk[100..100 + z.len()].copy_from_slice(&z);
        let e = file(
            small.len() as u64,
            vec![Extent { offset: 100, len: z.len() as u64 }],
            vec![Evidence::Decmpfs { compression_type: 3 }],
        );
        let mut out = Vec::new();
        crate::restore_to(&MemSource::new(disk.clone()), &e, &mut out).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(out, small);
        // Damage: the stream is garbage -> unreadable, never garbage out.
        disk[100..100 + z.len()].fill(0x55);
        let mut buf = vec![0u8; small.len()];
        assert_eq!(read_at(&MemSource::new(disk), &e, 0, &mut buf), vec![0..small.len() as u64]);
        // LZFSE is refused.
        let e = file(10, vec![Extent { offset: 0, len: 10 }], vec![Evidence::Decmpfs { compression_type: 12 }]);
        assert!(crate::restore_to(&MemSource::new(vec![0u8; 512]), &e, &mut Vec::new()).is_err());
    }
}
