//! Extra rejection tests where a valid header and length would accept
//! arbitrary data. Matching local signal statistics is never a checksum.
use crate::{Reader, tiff};

/// For each cut in a raster, compare blocks on both sides with the
/// corresponding columns across the cut, one row away. Demand a substantially
/// better fit than either adjacent block. Reject blank and repetitive rows.
pub(super) fn rows(r: &Reader<'_>, cuts: [u64; 2], block: u64) -> Option<()> {
    let (start, end, stride) = tiff::parse(&tiff::At { r, base: 0 }, r.len())?.rows?;
    if stride < 2 * block {
        return None;
    }
    for cut in cuts {
        let above = cut.checked_sub(stride)?;
        let below = cut + stride - block;
        if above < start + block || below + 2 * block > end {
            return None;
        }
        for (pos, reference) in [(cut, above), (cut - block, below)] {
            let row = r.bytes(pos, block as usize)?;
            let distance = |pos| -> Option<u64> {
                let other = r.bytes(pos, block as usize)?;
                Some(row.iter().zip(other).map(|(&x, y)| u64::from(x.abs_diff(y))).sum())
            };
            if 3 * distance(reference)? >= distance(reference - block)?.min(distance(reference + block)?) {
                return None;
            }
        }
    }
    Some(())
}

/// Signed stereo 16-bit PCM. Compare the step between the two frames
/// straddling each cut with steps on either side, and with the other
/// possible continuation. Silence and noise give no reliable direction.
pub(super) fn pcm(r: &Reader<'_>, cuts: [u64; 2], wav: bool) -> Option<()> {
    let sample = if wav {
        if r.array::<12>(12)? != *b"fmt \x10\0\0\0\x01\0\x02\0" || r.array::<8>(32)? != *b"\x04\0\x10\0data" {
            return None;
        }
        i16::from_le_bytes
    } else {
        if r.u32be(12)? != 3 || r.u32be(20)? != 2 || u64::from(r.u32be(4)?) > cuts[0].checked_sub(128)? {
            return None;
        }
        i16::from_be_bytes
    };
    let step = |a: &[u8; 4], b: &[u8; 4]| -> u64 {
        let left = |f: &[u8; 4]| sample([f[0], f[1]]);
        let right = |f: &[u8; 4]| sample([f[2], f[3]]);
        u64::from(left(a).abs_diff(left(b))) + u64::from(right(a).abs_diff(right(b)))
    };
    for (i, cut) in cuts.into_iter().enumerate() {
        let data = r.array::<256>(cut.checked_sub(128)?)?;
        let frames = data.as_chunks::<4>().0;
        let jump = step(&frames[31], &frames[32]);
        let other = step(&frames[31], &r.array::<4>(cuts[1 - i])?);
        let local = frames.windows(2).map(|w| step(&w[0], &w[1])).sum::<u64>() - jump;
        // 31 steps on each side of the seam.
        if local == 0 || 62 * jump > 2 * local || 62 * other < 4 * local || other <= 4 * jump {
            return None;
        }
    }
    Some(())
}
