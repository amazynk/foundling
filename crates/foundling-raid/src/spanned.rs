//! DDF's spanned secondary RAID level (SRL 3, DDF 1.2 section 4.3.4), and
//! striping over basic virtual disks whose strip sizes differ (SRL 0,
//! section 4.3.1), read-only.
//!
//! The parts (basic VDs, in the order of their `Secondary_Element_Seq`)
//! are striped together: stripe `j` holds one strip of every part that
//! still has a strip `j`, in part order, each part's strip as long as that
//! part's own strip size (Eq. 92–97). With striping every part has the
//! same number of strips; spanned parts may have fewer, and drop out of
//! the stripes once they've run out (the specification writes the test as
//! `Jᵢ ≥ j`, with `Jᵢ` a number of stripes counted from 1 and `j` an index
//! from 0: a part takes part in stripes `0..Jᵢ`).

use std::io;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

use crate::array::ArrayError;

/// A run of stripes with the same parts in them.
#[derive(Debug, Clone)]
struct Zone {
    /// Where it starts in the volume, in bytes.
    start: u64,
    /// Bytes it spans.
    len: u64,
    /// Its first stripe.
    first_stripe: u64,
    /// The parts in each of its stripes, in order.
    parts: Vec<usize>,
    /// Bytes per stripe (the sum of those parts' strip sizes).
    stripe: u64,
}

/// One part: its source and strip size (bytes).
#[derive(Debug, Clone)]
pub struct Part {
    pub source: SharedSource,
    pub strip: u64,
}

/// Several parts striped together, each with its own strip size.
#[derive(Debug)]
pub struct Spanned {
    parts: Vec<Part>,
    zones: Vec<Zone>,
    len: u64,
    name: String,
}

impl Spanned {
    /// `parts` in order. With `equal` (striping, SRL 0) every part counts
    /// as many strips as the one with fewest; else (spanning, SRL 3) each
    /// has as many as fit in it.
    pub fn new(parts: Vec<Part>, equal: bool, name: String) -> Result<Self, ArrayError> {
        if parts.is_empty() || parts.len() > 256 {
            return Err(ArrayError::Invalid(format!("{} parts", parts.len())));
        }
        let mut strips = Vec::with_capacity(parts.len());
        for p in &parts {
            if p.strip < 512 || p.strip % 512 != 0 || p.strip > 1 << 30 {
                return Err(ArrayError::Invalid(format!("strip size {}", p.strip)));
            }
            strips.push(p.source.len() / p.strip);
        }
        if equal {
            let least = strips.iter().copied().min().unwrap_or(0);
            strips.iter_mut().for_each(|j| *j = least);
        }
        let mut ends: Vec<u64> = strips.clone();
        ends.sort_unstable();
        ends.dedup();
        let mut zones = Vec::new();
        let (mut first_stripe, mut start) = (0u64, 0u64);
        for end in ends {
            if end == 0 {
                continue;
            }
            let members: Vec<usize> = (0..parts.len()).filter(|&i| strips[i] >= end).collect();
            let stripe = members.iter().map(|&i| parts[i].strip).sum::<u64>();
            let len = (end - first_stripe).checked_mul(stripe).ok_or_else(|| ArrayError::Invalid("size".into()))?;
            zones.push(Zone { start, len, first_stripe, parts: members, stripe });
            start = start.checked_add(len).ok_or_else(|| ArrayError::Invalid("size".into()))?;
            first_stripe = end;
        }
        Ok(Self { parts, zones, len: start, name })
    }

    fn unreadable(&self, offset: u64) -> ReadError {
        ReadError::Io {
            offset,
            source: io::Error::new(io::ErrorKind::InvalidData, format!("{}: not readable", self.name)),
        }
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let i = self.zones.partition_point(|z| z.start <= off).checked_sub(1).ok_or_else(|| self.unreadable(off))?;
        let z = &self.zones[i];
        let zo = off - z.start;
        if zo >= z.len || z.stripe == 0 {
            return Err(self.unreadable(off));
        }
        let stripe = z.first_stripe + zo / z.stripe;
        let mut q = zo % z.stripe;
        for &p in &z.parts {
            let l = self.parts[p].strip;
            if q < l {
                let n = buf.len().min((l - q) as usize);
                let at = stripe.checked_mul(l).and_then(|a| a.checked_add(q)).ok_or_else(|| self.unreadable(off))?;
                self.parts[p].source.read_at(at, &mut buf[..n]).map_err(|e| crate::lvm::relocate(e, off))?;
                return Ok(n);
            }
            q -= l;
        }
        Err(self.unreadable(off))
    }
}

impl BlockSource for Spanned {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.parts.iter().map(|p| p.source.sector_size()).max().unwrap_or(512).max(512)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            pos += self.piece(offset + pos as u64, &mut buf[pos..])?;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} ({} parts spanned)", self.name, self.parts.len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foundling_block::MemSource;

    use super::*;

    #[test]
    fn stripes_follow_the_parts_that_still_have_strips() {
        // Part 0: strips of 1 KiB, 3 of them; part 1: 512 bytes, 1 strip.
        let a: Vec<u8> = (0..3072u32).map(|i| (i / 512) as u8).collect();
        let b = vec![0xbbu8; 512];
        let parts = vec![
            Part { source: Arc::new(MemSource::new(a)), strip: 1024 },
            Part { source: Arc::new(MemSource::new(b)), strip: 512 },
        ];
        let s = Spanned::new(parts.clone(), false, "t".into()).unwrap();
        assert_eq!(s.len(), 3584);
        let mut buf = vec![0u8; 3584];
        s.read_at(0, &mut buf).unwrap();
        // Stripe 0: part 0's strip 0, then part 1's; stripes 1–2: part 0 alone.
        assert_eq!((buf[0], buf[1023], buf[1024], buf[1536], buf[2559], buf[2560]), (0, 1, 0xbb, 2, 3, 4));
        let s = Spanned::new(parts, true, "t".into()).unwrap();
        assert_eq!(s.len(), 1536);
        assert!(s.read_at(1536, &mut [0u8; 1]).is_err());
    }
}
