//! The decrypted view of a volume, as a read-only [`BlockSource`].
//!
//! It is laid out like a device-mapper table: a sorted list of segments
//! covering the whole view. A segment is decrypted from somewhere on the
//! encrypted volume or read as zeros (BitLocker's own metadata).

use std::ops::Range;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use crate::cipher::SectorCipher;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SegKind {
    /// Decrypt from `phys` on the encrypted volume. The IV comes from
    /// `iv` (a byte position) plus the offset into the segment.
    Crypt {
        phys: u64,
        iv: u64,
    },
    Zero,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    pub range: Range<u64>,
    pub kind: SegKind,
}

/// A decrypted, read-only view. Reads decrypt whole sectors (data units)
/// and never return ciphertext as data: a sector that can't be read fails
/// the read with the inner source's reason.
#[derive(Debug)]
pub struct Decrypted {
    inner: SharedSource,
    len: u64,
    unit: u32,
    segments: Vec<Segment>,
    cipher: SectorCipher,
    what: String,
}

/// Bytes decrypted per inner read.
const CHUNK: u64 = 1 << 20;

impl Decrypted {
    /// `segments` must be sorted, touching, start at 0 and be multiples of
    /// `unit`; the view's length is where the last one ends.
    pub(crate) fn new(
        inner: SharedSource,
        unit: u32,
        segments: Vec<Segment>,
        cipher: SectorCipher,
        what: String,
    ) -> Self {
        let len = segments.last().map_or(0, |s| s.range.end);
        debug_assert!(segments.windows(2).all(|w| w[0].range.end == w[1].range.start));
        Self { inner, len, unit, segments, cipher, what }
    }

    /// The cipher, for the log (never the key).
    pub fn cipher_name(&self) -> String {
        self.cipher.name()
    }

    /// The source the encrypted data is read from.
    pub fn inner(&self) -> &SharedSource {
        &self.inner
    }

    fn segment_at(&self, pos: u64) -> Option<&Segment> {
        let i = self.segments.partition_point(|s| s.range.end <= pos);
        self.segments.get(i).filter(|s| s.range.contains(&pos))
    }

    /// An error from the inner source, in this view's coordinates.
    fn translate(&self, e: ReadError, seg: &Segment, phys: u64) -> ReadError {
        let to_view = |o: u64| (o.saturating_sub(phys) + seg.range.start).clamp(seg.range.start, seg.range.end - 1);
        match e {
            ReadError::BadSector { offset } => ReadError::BadSector { offset: to_view(offset) },
            ReadError::NotImaged { offset } => ReadError::NotImaged { offset: to_view(offset) },
            ReadError::Io { offset, source } => ReadError::Io { offset: to_view(offset), source },
            // The volume claims more than the device holds (a truncated image).
            ReadError::OutOfBounds { offset, .. } => ReadError::BadSector { offset: to_view(offset) },
            other => other,
        }
    }

    fn read_crypt(&self, seg: &Segment, phys: u64, iv: u64, pos: u64, out: &mut [u8]) -> Result<(), ReadError> {
        let unit = u64::from(self.unit);
        let end = pos + out.len() as u64;
        let first = seg.range.start + (pos - seg.range.start) / unit * unit;
        let last = (seg.range.start + (end - seg.range.start).div_ceil(unit) * unit).min(seg.range.end);
        let mut buf = zeroize::Zeroizing::new(vec![0u8; (last - first).min(CHUNK) as usize]);
        let mut at = first;
        while at < last {
            let n = (last - at).min(CHUNK) as usize;
            let chunk = &mut buf[..n];
            let from = phys + (at - seg.range.start);
            self.inner.read_at(from, chunk).map_err(|e| self.translate(e, seg, phys))?;
            for (k, s) in chunk.chunks_mut(unit as usize).enumerate() {
                let rel = at - seg.range.start + (k as u64) * unit;
                self.cipher.decrypt(s, iv + rel);
            }
            // Copy out the part that was asked for.
            let lo = pos.max(at);
            let hi = end.min(at + n as u64);
            if lo < hi {
                out[(lo - pos) as usize..(hi - pos) as usize]
                    .copy_from_slice(&chunk[(lo - at) as usize..(hi - at) as usize]);
            }
            at += n as u64;
        }
        Ok(())
    }
}

impl BlockSource for Decrypted {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.unit
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let end = offset + buf.len() as u64;
        let mut pos = offset;
        while pos < end {
            let Some(seg) = self.segment_at(pos) else {
                return Err(ReadError::OutOfBounds { offset: pos, len: (end - pos) as usize, size: self.len });
            };
            let stop = seg.range.end.min(end);
            let out = &mut buf[(pos - offset) as usize..(stop - offset) as usize];
            match seg.kind {
                SegKind::Zero => out.fill(0),
                SegKind::Crypt { phys, iv } => self.read_crypt(seg, phys, iv, pos, out)?,
            }
            pos = stop;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} ({}, unlocked)", self.inner.describe(), self.what)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::cipher::Iv;
    use foundling_block::sim::FaultySource;
    use foundling_block::{MemSource, read_tolerant};
    use std::sync::Arc;

    fn plain() -> Vec<u8> {
        (0..64 * 512u32).map(|i| (i % 253) as u8).collect()
    }

    fn layout() -> (Vec<u8>, Vec<Segment>) {
        let key: Vec<u8> = (100..132).collect();
        let c = SectorCipher::xts(&key, Iv::Plain64, 512).unwrap();
        let p = plain();
        let mut disk = p.clone();
        // Sectors 0..4 are stored at 8..12, which read as zeros, like
        // BitLocker's relocated boot sectors.
        for s in 0..64u64 {
            let r = (s * 512) as usize..((s + 1) * 512) as usize;
            if (8..12).contains(&s) {
                let src = ((s - 8) * 512) as usize;
                disk[r.clone()].copy_from_slice(&p[src..src + 512]);
            }
            c.encrypt(&mut disk[r], s * 512);
        }
        let segs = vec![
            Segment { range: 0..2048, kind: SegKind::Crypt { phys: 4096, iv: 4096 } },
            Segment { range: 2048..4096, kind: SegKind::Crypt { phys: 2048, iv: 2048 } },
            Segment { range: 4096..6144, kind: SegKind::Zero },
            Segment { range: 6144..64 * 512, kind: SegKind::Crypt { phys: 6144, iv: 6144 } },
        ];
        (disk, segs)
    }

    fn view(disk: Vec<u8>, segs: Vec<Segment>, bad: Vec<Range<u64>>) -> Decrypted {
        let key: Vec<u8> = (100..132).collect();
        let inner: SharedSource = Arc::new(FaultySource::new(MemSource::new(disk), bad));
        Decrypted::new(inner, 512, segs, SectorCipher::xts(&key, Iv::Plain64, 512).unwrap(), "test".into())
    }

    #[test]
    fn segments_decrypt_redirect_and_zero() {
        let (disk, segs) = layout();
        let v = view(disk, segs, vec![]);
        let p = plain();
        let mut all = vec![0u8; p.len()];
        v.read_at(0, &mut all).unwrap();
        assert_eq!(&all[..4096], &p[..4096]);
        assert!(all[4096..6144].iter().all(|&b| b == 0));
        assert_eq!(&all[6144..], &p[6144..]);
        // Unaligned reads across segment edges.
        for (o, n) in [(1, 10), (2040, 20), (6000, 300), (48 * 512 - 7, 20), (100, 9000), (0, 64 * 512)] {
            let mut b = vec![0u8; n];
            v.read_at(o, &mut b).unwrap();
            assert_eq!(b, all[o as usize..o as usize + n], "{o}+{n}");
        }
        assert!(v.read_at(64 * 512 - 1, &mut [0u8; 2]).is_err());
    }

    #[test]
    fn bad_sectors_are_reported_where_they_appear_in_the_view() {
        let (disk, segs) = layout();
        // Sector 9 holds view sector 1; sector 20 is itself.
        let v = view(disk, segs, vec![9 * 512..10 * 512, 20 * 512..21 * 512]);
        let mut b = vec![0u8; 64 * 512];
        let t = read_tolerant(&v, 0, &mut b);
        assert_eq!(t.missing, vec![512..1024, 20 * 512..21 * 512]);
        assert_eq!(&b[1024..2048], &plain()[1024..2048]);
    }
}
