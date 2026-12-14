//! Timing the stream itself carries: the picture timing SEI of H.264 and
//! HEVC (Annex D of each), whose `cpb_removal_delay` (HEVC:
//! `au_cpb_removal_delay_minus1 + 1`) gives each picture's decode time and
//! `dpb_output_delay` its display time, in ticks of the clock the SPS's
//! VUI (HEVC: or VPS) declares (Annex E). Both count a picture's decode
//! time from the first picture of the buffering period before. A camera that varies its frame rate and writes
//! these lets the rebuilt index time every picture as recorded.
//!
//! It is only used when the reference shows it can be trusted: the
//! reference's own index must give each of its pictures the duration (and
//! display offset) its SEI does. Otherwise every picture gets the
//! reference's usual duration, and the report says the timing came from
//! the reference.

use super::reference::RefTrack;
use super::video::{Hrd, PicTiming};

/// Each picture's decode time and display delay, in clock ticks, from
/// its SEI. `None` unless every picture has its delays, the first one
/// starts a buffering period, and decode times only go up.
pub(crate) fn ticks(t: &[Option<PicTiming>]) -> Option<Vec<(u64, u64)>> {
    let mut out = Vec::with_capacity(t.len());
    let mut base = 0u64;
    let mut prev: Option<u64> = None;
    for (i, x) in t.iter().enumerate() {
        let x = (*x)?;
        let (cpb, dpb) = x.delays?;
        // `cpb_removal_delay` counts from the last buffering period's
        // first picture.
        let dts = if i == 0 {
            if !x.bp {
                return None;
            }
            0
        } else {
            base.checked_add(u64::from(cpb))?
        };
        if prev.is_some_and(|p| dts <= p) {
            return None;
        }
        if x.bp {
            base = dts;
        }
        prev = Some(dts);
        out.push((dts, u64::from(dpb)));
    }
    Some(out)
}

/// Ticks of `hrd`'s clock in units of `timescale`, rounded.
fn media(ticks: u64, hrd: &Hrd, timescale: u32) -> Option<u64> {
    let num = u128::from(ticks) * u128::from(hrd.num_units_in_tick) * u128::from(timescale);
    let den = u128::from(hrd.time_scale);
    u64::try_from((num + den / 2) / den).ok()
}

/// Each picture's duration and display offset in `timescale` units. The
/// last picture lasts as long as the one before it (or `fallback`).
pub(crate) fn durations(t: &[(u64, u64)], hrd: &Hrd, timescale: u32, fallback: u32) -> Option<Vec<(u32, u32)>> {
    let mut out = Vec::with_capacity(t.len());
    for (i, &(dts, dpb)) in t.iter().enumerate() {
        let d0 = media(dts, hrd, timescale)?;
        let dur = match t.get(i + 1) {
            Some(&(n, _)) => u32::try_from(media(n, hrd, timescale)?.checked_sub(d0)?).ok()?,
            None => out.last().map_or(fallback, |&(d, _)| d),
        };
        let off = u32::try_from(media(dts.checked_add(dpb)?, hrd, timescale)?.checked_sub(d0)?).ok()?;
        out.push((dur, off));
    }
    Some(out)
}

/// Whether the reference's index times its first `n` pictures as their
/// SEI does (`d`: duration and display offset of each): durations equal
/// to within one unit (rounding), display offsets equal up to a shift
/// common to all of them. The last picture's duration isn't compared (its
/// SEI doesn't say).
pub(crate) fn agrees(t: &RefTrack, d: &[(u32, u32)]) -> bool {
    if d.len() < 2 {
        return false;
    }
    let mut stts = t.stts.iter().flat_map(|&(n, delta)| std::iter::repeat_n(delta, n as usize));
    for &(dur, _) in &d[..d.len() - 1] {
        match stts.next() {
            Some(x) if x.abs_diff(dur) <= 1 => {}
            _ => return false,
        }
    }
    if t.has_ctts {
        let mut ctts = t.ctts.iter().flat_map(|&(n, o)| std::iter::repeat_n(o, n as usize));
        let mut shift = None;
        for &(_, off) in d {
            let Some(c) = ctts.next() else { return false };
            let s = c - i64::from(off);
            match shift {
                None => shift = Some(s),
                Some(x) if (x - s).abs() <= 1 => {}
                Some(_) => return false,
            }
        }
    } else if d.iter().any(|&(_, off)| off != d[0].1) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(bp: bool, cpb: u32, dpb: u32) -> Option<PicTiming> {
        Some(PicTiming { bp, delays: Some((cpb, dpb)) })
    }

    #[test]
    fn decode_times_from_buffering_periods() {
        // 50 ticks a second, two ticks a frame; a buffering period at 0 and 3.
        let t = [pt(true, 0, 2), pt(false, 2, 2), pt(false, 6, 2), pt(true, 8, 2), pt(false, 2, 2)];
        let ticks = ticks(&t).unwrap_or_default();
        assert_eq!(ticks.iter().map(|x| x.0).collect::<Vec<_>>(), vec![0, 2, 6, 8, 10]);
        let hrd = Hrd { num_units_in_tick: 1, time_scale: 50, cpb_len: 24, dpb_len: 24, hevc: None };
        let d = durations(&ticks, &hrd, 25_000, 1000).unwrap_or_default();
        assert_eq!(d, vec![(1000, 1000), (2000, 1000), (1000, 1000), (1000, 1000), (1000, 1000)]);
        // No buffering period first, a picture without delays, time going back.
        assert!(super::ticks(&[pt(false, 0, 2)]).is_none());
        assert!(super::ticks(&[pt(true, 0, 2), None]).is_none());
        assert!(super::ticks(&[pt(true, 0, 2), pt(false, 0, 2)]).is_none());
    }
}
