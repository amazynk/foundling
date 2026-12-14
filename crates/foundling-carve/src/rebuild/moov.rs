//! Writing the new index: a `moov` with the reference's track descriptions
//! and sample tables made from what the walk found.

use super::learn::{Profile, Sound};
use super::walk::Walked;
use super::{RebuildError, timing};

pub(crate) fn bx(ty: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>, RebuildError> {
    let size = u32::try_from(payload.len() + 8).map_err(|_| RebuildError::TooBig)?;
    let mut b = Vec::with_capacity(payload.len() + 8);
    b.extend(size.to_be_bytes());
    b.extend(ty);
    b.extend(payload);
    Ok(b)
}

fn full(version: u8, flags: u32) -> Vec<u8> {
    let mut v = vec![version];
    v.extend(&flags.to_be_bytes()[1..]);
    v
}

/// One track's new sample tables.
#[derive(Debug, Default)]
struct Tables {
    sizes: Vec<u32>,
    /// One size for every sample (uncompressed sound), with the count.
    fixed: Option<(u32, u64)>,
    /// (offset in the new file, samples)
    chunks: Vec<(u64, u32)>,
    sync: Option<Vec<u32>>,
    /// Composition offsets, one per sample.
    ctts: Option<Vec<u32>>,
    delta: u32,
    /// Each sample's duration, when they differ (the stream's own timing).
    durations: Option<Vec<u32>>,
    count: u64,
}

/// What the new index says, for the report.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub pictures: u64,
    pub keyframes: u64,
    pub sound_frames: u64,
    pub video_ms: u64,
    /// The pictures are timed as the stream says, not as the reference.
    pub stream_timing: bool,
}

/// The new file's head (`ftyp` and the `mdat` header) and `moov`, for the
/// data `w.start..w.end` of the broken file copied in between.
pub(crate) fn build(p: &Profile, w: &Walked, ftyp: &[u8]) -> Result<(Vec<u8>, Vec<u8>, Counts), RebuildError> {
    let data = w.end.checked_sub(w.start).ok_or(RebuildError::NothingFound)?;
    let mut head = ftyp.to_vec();
    let large = data.checked_add(8).is_none_or(|n| n > u64::from(u32::MAX));
    if large {
        head.extend(1u32.to_be_bytes());
        head.extend(b"mdat");
        head.extend(data.checked_add(16).ok_or(RebuildError::TooBig)?.to_be_bytes());
    } else {
        head.extend(((data + 8) as u32).to_be_bytes());
        head.extend(b"mdat");
    }
    let base = head.len() as u64;
    let at = |off: u64| base + (off - w.start);

    // Video.
    let vp = &p.video;
    let mut v = Tables { delta: vp.delta, ..Tables::default() };
    let mut order = Vec::new();
    let mut sync = Vec::new();
    for c in &w.video {
        v.chunks.push((at(c.offset), u32::try_from(c.aus.len()).map_err(|_| RebuildError::TooBig)?));
        for a in &c.aus {
            v.sizes.push(u32::try_from(a.size).map_err(|_| RebuildError::TooBig)?);
            if a.sync {
                sync.push(u32::try_from(v.sizes.len()).map_err(|_| RebuildError::TooBig)?);
            }
            order.push(a.order);
        }
    }
    v.count = v.sizes.len() as u64;
    if v.count == 0 {
        return Err(RebuildError::NothingFound);
    }
    let keyframes = sync.len() as u64;
    if sync.len() as u64 != v.count {
        v.sync = Some(sync);
    }
    let vt = p.track(vp.track);
    let mut v_media_time = vt.media_time.filter(|&t| t > 0);
    let stream = vp.timing.as_ref().and_then(|hrd| {
        let t: Vec<_> = w.video.iter().flat_map(|c| c.aus.iter().map(|a| a.timing)).collect();
        timing::durations(&timing::ticks(&t)?, hrd, vt.timescale, vp.delta)
    });
    if let Some(d) = &stream {
        v.durations = Some(d.iter().map(|x| x.0).collect());
        if vt.has_ctts {
            // Shown at decode time plus the display delay; the edit starts
            // at the first picture shown.
            let mut dts = 0u64;
            let mut first_shown = u64::MAX;
            for &(dur, off) in d {
                first_shown = first_shown.min(dts + u64::from(off));
                dts += u64::from(dur);
            }
            v.ctts = Some(d.iter().map(|x| x.1).collect());
            v_media_time = i64::try_from(first_shown).ok().filter(|&m| m > 0);
        }
    } else if vt.has_ctts {
        let (offsets, shift) = composition(&order, vp.delta)?;
        v.ctts = Some(offsets);
        v_media_time = (shift > 0).then_some(shift);
    }

    // Sound.
    let mut sound = Vec::new();
    for (k, ap) in p.audio.iter().enumerate() {
        let mut t = Tables { delta: ap.delta, ..Tables::default() };
        for c in w.audio.iter().filter(|c| c.track == k) {
            let n = match (&c.sizes, &ap.sound) {
                (Some(s), _) => {
                    t.sizes.extend(s);
                    s.len() as u64
                }
                (None, Sound::Pcm { bpf }) => c.bytes / u64::from(*bpf),
                (None, Sound::Aac(_)) => 0,
            };
            if n > 0 {
                t.chunks.push((at(c.offset), u32::try_from(n).map_err(|_| RebuildError::TooBig)?));
                t.count += n;
            }
        }
        if let Sound::Pcm { bpf } = ap.sound {
            t.fixed = Some((ap.fixed_size.unwrap_or(bpf), t.count));
        }
        if t.count > 0 {
            sound.push((ap.track, t));
        }
    }

    // The movie.
    let movie_ts = u64::from(p.movie.timescale);
    let to_movie = |d: u64, ts: u32| -> u64 {
        let ts = u64::from(ts.max(1));
        u64::try_from((u128::from(d) * u128::from(movie_ts)).div_ceil(u128::from(ts))).unwrap_or(u64::MAX)
    };
    let mut traks = Vec::new();
    let mut longest = 0u64;
    let mut ids = Vec::new();
    let mut counts = Counts { pictures: v.count, keyframes, stream_timing: stream.is_some(), ..Counts::default() };
    let mut tracks = vec![(vp.track, v, v_media_time)];
    for (i, t) in sound {
        counts.sound_frames += t.count;
        let mt = p.track(i).media_time.filter(|&m| m > 0);
        tracks.push((i, t, mt));
    }
    for (i, t, media_time) in &tracks {
        let rt = p.track(*i);
        let media = match &t.durations {
            Some(d) => d.iter().map(|&x| u64::from(x)).sum(),
            None => t.count.checked_mul(u64::from(t.delta)).ok_or(RebuildError::TooBig)?,
        };
        if *i == vp.track {
            counts.video_ms = u64::try_from(u128::from(media) * 1000 / u128::from(rt.timescale.max(1))).unwrap_or(0);
        }
        let shown = media.saturating_sub(media_time.unwrap_or(0).max(0) as u64);
        let dur = to_movie(shown, rt.timescale);
        longest = longest.max(dur);
        ids.push(rt.track_id);
        traks.push(trak(rt, t, media, dur, *media_time)?);
    }
    let mut moov = mvhd(&p.movie.mvhd, p.movie.timescale, longest, ids.iter().max().map_or(2, |m| m + 1))?;
    for t in traks {
        moov.extend(t);
    }
    Ok((head, bx(b"moov", &moov)?, counts))
}

/// Composition offsets (one per picture, in units of `delta`) that put the
/// pictures in display order, and the media time the display starts at.
///
/// A picture's place is worked out from its picture order count: between
/// two points where the count starts again, pictures are shown one count
/// step apart (the step is what all the counts' differences have in
/// common, usually 1 or 2). A picture missing at the very end (the
/// recording stopped before it was written) then leaves its place empty
/// rather than moving the later ones forward.
fn composition(order: &[(u32, i64)], delta: u32) -> Result<(Vec<u32>, i64), RebuildError> {
    let n = order.len();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by_key(|&i| (order[i], i));
    let mut shown = vec![0i64; n];
    let step = idx
        .windows(2)
        .filter(|w| order[w[0]].0 == order[w[1]].0)
        .fold(0i64, |g, w| gcd(g, order[w[1]].1 - order[w[0]].1))
        .max(1);
    let mut base = 0i64;
    let mut k = 0;
    while k < n {
        let epoch = order[idx[k]].0;
        let end = idx[k..].iter().position(|&i| order[i].0 != epoch).map_or(n, |p| k + p);
        let pocs: Vec<i64> = idx[k..end].iter().map(|&i| order[i].1).collect();
        let distinct = pocs.windows(2).all(|w| w[1] > w[0]);
        let first = pocs[0];
        let mut last = base;
        for (r, &i) in idx[k..end].iter().enumerate() {
            // Equal counts (no reordering information): decode order.
            shown[i] = if distinct { base + (order[i].1 - first) / step } else { base + r as i64 };
            last = last.max(shown[i]);
        }
        base = last + 1;
        k = end;
    }
    let shift = (0..n).map(|i| i as i64 - shown[i]).max().unwrap_or(0).max(0);
    let d = i64::from(delta);
    let offsets = (0..n)
        .map(|i| u32::try_from((shown[i] - i as i64 + shift) * d).map_err(|_| RebuildError::TooBig))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((offsets, shift * d))
}

fn gcd(a: i64, b: i64) -> i64 {
    let (mut a, mut b) = (a.abs(), b.abs());
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn mvhd(src: &[u8], ts: u32, duration: u64, next_id: u32) -> Result<Vec<u8>, RebuildError> {
    // After the times, timescale and duration: rate … next_track_ID, 80 bytes.
    let rest = if src.first() == Some(&1) { src.get(32..112) } else { src.get(20..100) };
    let rest = rest.ok_or(RebuildError::ReferenceNotMovie)?;
    let mut b = full(1, 0);
    b.extend([0u8; 16]); // created, modified: unknown
    b.extend(ts.to_be_bytes());
    b.extend(duration.to_be_bytes());
    b.extend(&rest[..76]);
    b.extend(next_id.to_be_bytes());
    bx(b"mvhd", &b)
}

fn trak(
    rt: &super::reference::RefTrack,
    t: &Tables,
    media: u64,
    dur: u64,
    media_time: Option<i64>,
) -> Result<Vec<u8>, RebuildError> {
    let src = &rt.tkhd;
    let (flags, rest) =
        if src.first() == Some(&1) { (src.get(1..4), src.get(36..96)) } else { (src.get(1..4), src.get(24..84)) };
    let (Some(flags), Some(rest)) = (flags, rest) else { return Err(RebuildError::ReferenceNotMovie) };
    let mut tkhd = vec![1u8];
    tkhd.extend(flags);
    tkhd.extend([0u8; 16]);
    tkhd.extend(rt.track_id.to_be_bytes());
    tkhd.extend([0u8; 4]);
    tkhd.extend(dur.to_be_bytes());
    tkhd.extend(rest);
    let mut trak = bx(b"tkhd", &tkhd)?;
    if let Some(m) = media_time {
        let mut elst = full(1, 0);
        elst.extend(1u32.to_be_bytes());
        elst.extend(dur.to_be_bytes());
        elst.extend(m.to_be_bytes());
        elst.extend(0x0001_0000u32.to_be_bytes());
        trak.extend(bx(b"edts", &bx(b"elst", &elst)?)?);
    }
    let lang = rt.mdhd.get(rt.mdhd.len().saturating_sub(4)..).unwrap_or(&[0x55, 0xC4, 0, 0]);
    let mut mdhd = full(1, 0);
    mdhd.extend([0u8; 16]);
    mdhd.extend(rt.timescale.to_be_bytes());
    mdhd.extend(media.to_be_bytes());
    mdhd.extend(lang);
    let mut minf = rt.mhd.clone().unwrap_or_default();
    minf.extend(match &rt.dinf {
        Some(d) => d.clone(),
        None => {
            let mut dref = full(0, 0);
            dref.extend(1u32.to_be_bytes());
            dref.extend(bx(b"url ", &full(0, 1))?);
            bx(b"dinf", &bx(b"dref", &dref)?)?
        }
    });
    minf.extend(bx(b"stbl", &stbl(rt, t)?)?);
    let mut mdia = bx(b"mdhd", &mdhd)?;
    mdia.extend(&rt.hdlr);
    mdia.extend(bx(b"minf", &minf)?);
    trak.extend(bx(b"mdia", &mdia)?);
    bx(b"trak", &trak)
}

fn stbl(rt: &super::reference::RefTrack, t: &Tables) -> Result<Vec<u8>, RebuildError> {
    let n32 = |n: u64| u32::try_from(n).map_err(|_| RebuildError::TooBig);
    let mut s = rt.stsd.clone();
    // stts: every sample the reference's usual duration, or as the
    // stream times it.
    let runs: Vec<(u32, u32)> = match &t.durations {
        Some(d) => {
            let mut runs: Vec<(u32, u32)> = Vec::new();
            for &x in d {
                match runs.last_mut() {
                    Some(r) if r.1 == x => r.0 += 1,
                    _ => runs.push((1, x)),
                }
            }
            runs
        }
        None => vec![(n32(t.count)?, t.delta)],
    };
    let mut stts = full(0, 0);
    stts.extend(n32(runs.len() as u64)?.to_be_bytes());
    for (n, d) in runs {
        stts.extend(n.to_be_bytes());
        stts.extend(d.to_be_bytes());
    }
    s.extend(bx(b"stts", &stts)?);
    if let Some(c) = &t.ctts {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for &o in c {
            match runs.last_mut() {
                Some(r) if r.1 == o => r.0 += 1,
                _ => runs.push((1, o)),
            }
        }
        let mut ctts = full(0, 0);
        ctts.extend(n32(runs.len() as u64)?.to_be_bytes());
        for (n, o) in runs {
            ctts.extend(n.to_be_bytes());
            ctts.extend(o.to_be_bytes());
        }
        s.extend(bx(b"ctts", &ctts)?);
    }
    if let Some(sync) = &t.sync {
        let mut stss = full(0, 0);
        stss.extend(n32(sync.len() as u64)?.to_be_bytes());
        for k in sync {
            stss.extend(k.to_be_bytes());
        }
        s.extend(bx(b"stss", &stss)?);
    }
    // stsc: runs of chunks with the same number of samples.
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (i, &(_, n)) in t.chunks.iter().enumerate() {
        if runs.last().is_none_or(|r| r.1 != n) {
            runs.push((n32(i as u64 + 1)?, n));
        }
    }
    let mut stsc = full(0, 0);
    stsc.extend(n32(runs.len() as u64)?.to_be_bytes());
    for (first, n) in runs {
        stsc.extend(first.to_be_bytes());
        stsc.extend(n.to_be_bytes());
        stsc.extend(1u32.to_be_bytes());
    }
    s.extend(bx(b"stsc", &stsc)?);
    let mut stsz = full(0, 0);
    match t.fixed {
        Some((size, count)) => {
            stsz.extend(size.to_be_bytes());
            stsz.extend(n32(count)?.to_be_bytes());
        }
        None => {
            stsz.extend(0u32.to_be_bytes());
            stsz.extend(n32(t.sizes.len() as u64)?.to_be_bytes());
            for z in &t.sizes {
                stsz.extend(z.to_be_bytes());
            }
        }
    }
    s.extend(bx(b"stsz", &stsz)?);
    let wide = t.chunks.iter().any(|c| c.0 > u64::from(u32::MAX));
    let mut co = full(0, 0);
    co.extend(n32(t.chunks.len() as u64)?.to_be_bytes());
    for &(o, _) in &t.chunks {
        if wide {
            co.extend(o.to_be_bytes());
        } else {
            co.extend((o as u32).to_be_bytes());
        }
    }
    s.extend(bx(if wide { b"co64" } else { b"stco" }, &co)?);
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_order() {
        // I P B B in decode order, shown I B B P.
        let order = [(1, 0), (1, 6), (1, 2), (1, 4)];
        let (offsets, shift) = composition(&order, 10).unwrap_or_default();
        // Decode times 0 10 20 30, shown at 10 40 20 30: I B B P from 10 on.
        assert_eq!(offsets, vec![10, 30, 0, 0]);
        assert_eq!(shift, 10);
    }
}
