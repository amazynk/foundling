//! A quick look at free space before a long scan: is there anything left?
//!
//! After TRIM, an SSD returns zeros for the deleted blocks. A full format
//! writes zeros too, and a never-used card reads as zeros or `0xFF`. Old
//! files, in contrast, are full of varied bytes. Reading a few hundred
//! samples spread evenly over the search space tells the two apart in
//! seconds, so the user hears "this was already erased" before waiting
//! hours, not after.
//!
//! The figure is by area and covers the whole free space, the lost files
//! included: a quick format or a deletion leaves them in space the file
//! system calls free, and they're exactly what there is to find. So on a
//! mostly empty card a few lost photos can sit in the 1% that isn't blank.
//! Only a drive that erases by itself (TRIM) makes "mostly blank" mean
//! "erased"; elsewhere it may just mean "never written".

use foundling_block::BlockSource;

use crate::SearchSpace;

const SAMPLE: u64 = 4096;

/// What a sample of the search space found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlankSample {
    /// Bytes read.
    pub sampled: u64,
    /// Bytes in blocks that were all `0x00` or all `0xFF`.
    pub blank: u64,
    /// Bytes that couldn't be read.
    pub unreadable: u64,
    /// Size of the space the samples were spread over.
    pub space: u64,
}

impl BlankSample {
    /// Share of the readable sample that is blank, in percent.
    pub fn blank_percent(&self) -> u32 {
        let readable = self.sampled.saturating_sub(self.unreadable);
        (self.blank * 100).checked_div(readable).unwrap_or(0) as u32
    }

    /// Enough was sampled to say anything.
    pub fn conclusive(&self) -> bool {
        self.sampled.saturating_sub(self.unreadable) >= 64 * SAMPLE
    }

    /// Almost all of it is blank: never written, or erased (by TRIM or a
    /// full format). Not by itself proof that deleted files are gone: a
    /// mostly empty card holds its few lost files in the rest.
    pub fn mostly_blank(&self) -> bool {
        self.conclusive() && self.blank_percent() >= 98
    }

    /// Roughly how many bytes of the space hold data, scaled up from the
    /// sample. `0` when nothing readable was sampled.
    pub fn data_estimate(&self) -> u64 {
        let readable = self.sampled.saturating_sub(self.unreadable);
        let data = readable.saturating_sub(self.blank);
        if readable == 0 {
            return 0;
        }
        (u128::from(self.space) * u128::from(data) / u128::from(readable)) as u64
    }

    /// Two samples taken as one (several volumes on one drive).
    pub fn merge(self, o: BlankSample) -> BlankSample {
        BlankSample {
            sampled: self.sampled + o.sampled,
            blank: self.blank + o.blank,
            unreadable: self.unreadable + o.unreadable,
            space: self.space + o.space,
        }
    }
}

/// Read up to `samples` 4 KiB blocks spread evenly over `space`.
pub fn sample_blank(src: &dyn BlockSource, space: &SearchSpace, samples: u32) -> BlankSample {
    let mut out = BlankSample { space: space.len(), ..BlankSample::default() };
    let blocks = space.len() / SAMPLE;
    let n = u64::from(samples).min(blocks);
    if n == 0 {
        return out;
    }
    let step = space.len() / n;
    let mut buf = vec![0u8; SAMPLE as usize];
    for i in 0..n {
        let stream_off = (i * step) / SAMPLE * SAMPLE;
        // Each sample must lie within one physical range.
        let Some(phys) = space.extents(stream_off, SAMPLE).first().map(|e| (e.offset, e.len)) else { continue };
        let (off, len) = phys;
        let b = &mut buf[..len as usize];
        out.sampled += len;
        // A hole in a virtual disk is blank without reading it.
        if src.known_zeros(off, len) >= len {
            out.blank += len;
            continue;
        }
        match src.read_at(off, b) {
            Ok(()) => {
                if matches!(b.first(), Some(&(0x00 | 0xFF))) && b.iter().all(|&x| x == b[0]) {
                    out.blank += len;
                }
            }
            Err(_) => out.unreadable += len,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;

    #[test]
    fn zeros_are_blank_and_data_is_not() {
        let mut data = vec![0u8; 8 << 20];
        let src = MemSource::new(data.clone());
        let s = sample_blank(&src, &SearchSpace::whole(src.len()), 256);
        assert!(s.mostly_blank(), "{s:?}");

        let mut x = 0x1234_5678u32;
        for b in &mut data[..4 << 20] {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        let src = MemSource::new(data);
        let s = sample_blank(&src, &SearchSpace::whole(src.len()), 256);
        assert!(!s.mostly_blank());
        assert!((45..=55).contains(&s.blank_percent()), "{s:?}");
    }

    #[test]
    fn tiny_spaces_are_inconclusive() {
        let src = MemSource::new(vec![0u8; 16 * 1024]);
        let s = sample_blank(&src, &SearchSpace::whole(src.len()), 256);
        assert!(!s.conclusive() && !s.mostly_blank());
    }
}
