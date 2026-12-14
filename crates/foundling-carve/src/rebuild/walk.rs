//! Walking the broken movie's `mdat`, chunk by chunk, the way the reference
//! lays them out.
//!
//! Video is the anchor: its pictures are split and checked one by one (see
//! `codec`). After a video chunk, the next one is looked for where the
//! reference's layout says the sound (and any tracks that are stepped
//! over) end; the bytes between are then split as the layout says, and
//! only if that works out exactly. The walk stops at the first place where
//! nothing checks out: what comes before is kept, the rest is not.

use std::ops::ControlFlow;

use super::codec::{Follow, Stretch};
use super::learn::{Pattern, Profile, Role, Sound};
use super::video::{self, Au, NoAu, State};
use super::{RebuildError, Stop, aac, mjpeg, prores};
use crate::Reader;

/// The most sample-table entries (pictures, compressed sound frames, and
/// uncompressed sound chunks) a rebuilt movie holds. Uncompressed PCM uses a
/// fixed sample size in `stsz`, so its table grows by chunks rather than by
/// individual PCM frames.
pub(crate) const MAX_SAMPLES: usize = 1 << 24;
/// The most bytes searched for the next video chunk.
const MAX_SEARCH: u64 = 32 << 20;
/// The most places tried for where one stretch of a layout ends.
const MAX_TRIES: usize = 512;

/// A run of pictures, at an offset of the broken file.
#[derive(Debug, Clone)]
pub(crate) struct VChunk {
    pub offset: u64,
    pub aus: Vec<Au>,
}

/// A run of sound samples of one sound track.
#[derive(Debug, Clone)]
pub(crate) struct AChunk {
    /// Which of the profile's sound tracks.
    pub track: usize,
    pub offset: u64,
    pub bytes: u64,
    /// AAC frame sizes; `None` for uncompressed sound (`bytes / bpf` frames).
    pub sizes: Option<Vec<u32>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Walked {
    pub video: Vec<VChunk>,
    pub audio: Vec<AChunk>,
    /// Where the kept data starts and ends.
    pub start: u64,
    pub end: u64,
    pub stop: Stop,
}

struct Walker<'a, 'r> {
    r: &'a Reader<'r>,
    p: &'a Profile,
    /// The broken `mdat` payload.
    ds: u64,
    de: u64,
    progress: &'a mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    samples: usize,
    cancelled: bool,
    /// The `mdat`'s written size ends the data: it wasn't cut short.
    end_known: bool,
}

/// Walk `ds..de` of `r` (the broken movie's media data).
pub(crate) fn walk(
    r: &Reader<'_>,
    p: &Profile,
    ds: u64,
    de: u64,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<Walked, RebuildError> {
    let end_known = declared_end(r, ds) == Some(de);
    let mut w = Walker { r, p, ds, de, progress, samples: 0, cancelled: false, end_known };
    w.run()
}

/// Where the `mdat` whose payload starts at `ds` ends by the size written
/// in its header (`None` when that size is 0, or too small to be real).
fn declared_end(r: &Reader<'_>, ds: u64) -> Option<u64> {
    let h = r.array::<8>(ds.checked_sub(8)?)?;
    if &h[4..8] == b"mdat" {
        let size = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
        return (size > 8).then(|| (ds - 8).checked_add(size)).flatten();
    }
    let h = r.array::<16>(ds.checked_sub(16)?)?;
    if &h[4..8] == b"mdat" && h[..4] == [0, 0, 0, 1] {
        let size = u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
        return (size > 16).then(|| (ds - 16).checked_add(size)).flatten();
    }
    None
}

impl Walker<'_, '_> {
    /// The picture at `q`, the `k`th of its chunk.
    fn video_at(&self, q: u64, st: &State, k: usize) -> Result<(Au, State), NoAu> {
        let vp = &self.p.video;
        let between = self.p.patterns.iter().any(|p| !p.roles.is_empty());
        let direct = self.p.patterns.iter().any(|p| p.roles.is_empty());
        let stretch = |x: u64, s: &State| self.stretch_at(x, s);
        let stretch = &stretch as &Stretch<'_>;
        // What may follow the `k`th picture of a chunk: in a chunk the
        // camera always fills with as many pictures, only its last is
        // followed by the layout's next stretch.
        let follows = |k: usize| {
            let last = vp.per_chunk.map(|n| k + 1 >= n as usize);
            let picture = last != Some(true) || direct;
            (picture, (between && last != Some(false)).then_some(stretch))
        };
        let (picture, stretch_k1) = follows(k + 1);
        let end_known = self.end_known;
        let then = Follow { picture, stretch: stretch_k1, then: None, end_known };
        let (picture, stretch_k) = follows(k);
        let follow = Follow { picture, stretch: stretch_k, then: picture.then_some(&then), end_known };
        vp.pics.picture(self.r, q, self.de, st, &follow)
    }

    /// Whether the stretch the layout puts after a video chunk could start
    /// at `q` and check out (the video being at `st`): the next video
    /// chunk after a stretch of fixed size, AAC frames, the bytes a
    /// stepped-over track's chunks start with. Uncompressed sound can start
    /// anywhere. If so, the later places its AAC frames start (see
    /// `Follow::stretch`).
    fn stretch_at(&self, q: u64, st: &State) -> Option<Vec<u64>> {
        let mut out = None;
        for pat in self.p.patterns.iter().filter(|p| !p.roles.is_empty()) {
            if let Some(size) = self.fixed_size(pat) {
                let Some(n) = q.checked_add(size) else { continue };
                if n == self.de || (n < self.de && self.quick(n) && self.p.video.pics.starts(self.r, n, self.de, st)) {
                    out.get_or_insert_with(Vec::new);
                }
                continue;
            }
            match pat.roles[0] {
                Role::Audio(a) => match &self.p.audio[a].sound {
                    Sound::Aac(l) => {
                        // A first look at a few bytes; the frames that follow
                        // only where one starts.
                        let head = self.de.saturating_sub(q).min(256);
                        if !self.r.bytes(q, head as usize).is_some_and(|d| l.starts(&d)) {
                            continue;
                        }
                        let room = self.de.saturating_sub(q).min(1 << 16);
                        let Some(d) = self.r.bytes(q, room as usize) else { continue };
                        let v = out.get_or_insert_with(Vec::new);
                        // The frames that follow it, as far as they chain.
                        let sizes = aac::split(&d, l, false, aac::Count::Within(1, MAX_FRAMES)).unwrap_or_default();
                        let mut x = q;
                        for s in sizes {
                            x += u64::from(s);
                            v.push(x);
                        }
                    }
                    Sound::Pcm { .. } => {
                        out.get_or_insert_with(Vec::new);
                    }
                },
                Role::Skip(t) => {
                    if self.p.skip(t).is_none_or(|s| s.magic.is_none_or(|m| self.r.array::<4>(q) == Some(m))) {
                        out.get_or_insert_with(Vec::new);
                    }
                }
            }
        }
        out
    }

    /// A cheap first look: could a picture start at `q`?
    fn quick(&self, q: u64) -> bool {
        self.p.video.pics.quick(self.r, q, self.de)
    }

    fn run(&mut self) -> Result<Walked, RebuildError> {
        let (mut v, pre_audio) = self.first()?;
        let mut out = Walked { video: vec![], audio: pre_audio, start: self.ds, end: v, stop: Stop::End };
        out.start = out.audio.iter().map(|a| a.offset).min().map_or(v, |a| a.min(v));
        let mut st = State::default();
        let vp = &self.p.video;
        loop {
            if (self.progress)(v - self.ds, self.de - self.ds).is_break() {
                return Err(RebuildError::Cancelled);
            }
            // The pictures of this chunk.
            let mut aus: Vec<(Au, State)> = Vec::new();
            let mut pos = v;
            let mut why = None;
            let mut cur = st;
            loop {
                if vp.per_chunk.is_some_and(|n| aus.len() >= n as usize) || aus.len() >= vp.max_per_chunk as usize {
                    break;
                }
                if self.samples + aus.len() >= MAX_SAMPLES {
                    why = Some(Stop::Limit);
                    break;
                }
                match self.video_at(pos, &cur, aus.len()) {
                    Ok((au, next)) => {
                        aus.push((au, cur));
                        pos += au.size;
                        cur = next;
                    }
                    Err(e) => {
                        why = Some(match e {
                            NoAu::Cut => Stop::Cut,
                            NoAu::Mismatch => Stop::Mismatch { at: pos },
                            NoAu::Bad => Stop::NoMatch { at: pos },
                        });
                        break;
                    }
                }
            }
            if aus.is_empty() {
                out.stop = why.unwrap_or(Stop::NoMatch { at: v });
                break;
            }
            // Where the next video chunk is. If the chunk size varies, the
            // last pictures may really be sound that looked like video:
            // try a few fewer.
            let backs = if vp.per_chunk.is_some() { 0 } else { 3.min(aus.len() - 1) };
            let mut found = None;
            if !matches!(why, Some(Stop::Limit | Stop::Mismatch { .. })) {
                for back in 0..=backs {
                    let k = aus.len() - back;
                    let e = v + aus[..k].iter().map(|a| a.0.size).sum::<u64>();
                    let after = if k < aus.len() { aus[k].1 } else { cur };
                    if let Some((q, chunks)) = self.next(e, &after, k) {
                        found = Some((k, q, chunks, after));
                        break;
                    }
                }
            }
            if self.cancelled {
                return Err(RebuildError::Cancelled);
            }
            match found {
                Some((k, q, chunks, after)) => {
                    let pics: Vec<Au> = aus[..k].iter().map(|a| a.0).collect();
                    self.samples += pics.len() + chunks.iter().map(chunk_entries).sum::<usize>();
                    out.video.push(VChunk { offset: v, aus: pics });
                    out.end = chunks.iter().map(|c| c.offset + c.bytes).max().unwrap_or(0).max(q.min(self.de));
                    out.end = out.end.max(v + aus[..k].iter().map(|a| a.0.size).sum::<u64>());
                    out.audio.extend(chunks);
                    st = after;
                    v = q;
                    if v >= self.de {
                        out.stop = Stop::End;
                        break;
                    }
                }
                None => {
                    // Keep this chunk's pictures (each checked out) and
                    // whatever sound after them can be confirmed.
                    let pics: Vec<Au> = aus.iter().map(|a| a.0).collect();
                    let e = v + pics.iter().map(|a| a.size).sum::<u64>();
                    self.samples += pics.len();
                    out.video.push(VChunk { offset: v, aus: pics });
                    out.end = e;
                    // How far the data is explained: kept, or a stretch of
                    // a track that is stepped over.
                    let mut explained = e;
                    // A chunk the camera always fills with as many pictures,
                    // ended early by bytes that aren't a picture: what
                    // follows is those bytes, not sound.
                    let short = vp.per_chunk.is_some_and(|n| aus.len() < n as usize)
                        && matches!(why, Some(Stop::NoMatch { .. }));
                    if !short && !matches!(why, Some(Stop::Limit | Stop::Mismatch { .. })) {
                        let (tail, upto) = self.tail(e, aus.len());
                        if let Some(end) = tail.iter().map(|t| t.offset + t.bytes).max() {
                            out.end = end;
                        }
                        explained = upto.max(out.end);
                        out.audio.extend(tail);
                    }
                    out.stop = match why {
                        Some(s @ (Stop::Limit | Stop::Mismatch { .. })) => s,
                        _ if explained >= self.de => Stop::End,
                        Some(Stop::Cut) => Stop::Cut,
                        _ if self.de - explained <= self.slack() => Stop::Cut,
                        _ => Stop::NoMatch { at: explained },
                    };
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Bytes left over at the end that are taken for a recording cut
    /// short, rather than for data that doesn't fit.
    fn slack(&self) -> u64 {
        let a = self.p.audio.iter().map(|a| a.max_bytes).max().unwrap_or(0);
        self.p.video.pics.max_au().max(a).saturating_mul(2).max(4096)
    }

    /// Where the first video chunk starts, and the sound before it.
    fn first(&mut self) -> Result<(u64, Vec<AChunk>), RebuildError> {
        let st = State::default();
        let lead = self.ds.saturating_add(self.p.lead);
        let mut starts = vec![lead, self.ds];
        starts.dedup();
        if self.p.pre.is_none() {
            for &s in &starts {
                match self.video_at(s, &st, 0) {
                    Ok((au, _)) if au.sync => return Ok((s, vec![])),
                    Err(NoAu::Mismatch) => return Err(RebuildError::Mismatch),
                    _ => {}
                }
            }
        }
        let reach =
            self.p.pre.as_ref().map_or(0, |p| p.max.saturating_mul(2)).max(self.p.lead.saturating_mul(2)).max(4 << 20);
        let hi = self.ds.saturating_add(reach).min(self.de);
        let mut q = self.ds;
        while q < hi {
            if q.is_multiple_of(1 << 20) && (self.progress)(0, self.de - self.ds).is_break() {
                return Err(RebuildError::Cancelled);
            }
            if self.quick(q) {
                match self.video_at(q, &st, 0) {
                    // The camera's own parameter sets say other settings.
                    Err(NoAu::Mismatch) => return Err(RebuildError::Mismatch),
                    Ok((au, _)) if au.sync => {
                        let pre = match &self.p.pre {
                            Some(pat) => self.fill(lead.min(q), q, pat, None).unwrap_or_default(),
                            None => vec![],
                        };
                        return Ok((q, pre));
                    }
                    _ => {}
                }
            }
            q += 1;
        }
        let looks = starts.iter().any(|&s| {
            video::looks_like_video(self.r, s, self.de)
                || mjpeg::quick(self.r, s)
                || mjpeg::quick_b(self.r, s)
                || prores::quick(self.r, s)
        });
        Err(if looks { RebuildError::Mismatch } else { RebuildError::NothingFound })
    }

    /// The next video chunk after a chunk ending at `e`, with the sound
    /// between.
    fn next(&mut self, e: u64, st: &State, pics: usize) -> Option<(u64, Vec<AChunk>)> {
        if e >= self.de {
            return None;
        }
        let pats = self.p.patterns.clone();
        // Layouts whose size is fixed: one place to look.
        for pat in &pats {
            if let Some(size) = self.fixed_size(pat) {
                let q = e.checked_add(size)?;
                if q < self.de
                    && self.video_at(q, st, 0).is_ok()
                    && let Some(a) = self.fill(e, q, pat, Some(pics))
                {
                    return Some((q, a));
                }
            }
        }
        let lo = pats.iter().map(|p| p.min / 2).min().unwrap_or(0);
        let hi = pats.iter().map(bound).max().unwrap_or(0).min(MAX_SEARCH);
        let mut q = e + lo;
        let end = e.saturating_add(hi).min(self.de);
        while q <= end && q < self.de {
            if (q - e).is_multiple_of(1 << 20) && (self.progress)(e - self.ds, self.de - self.ds).is_break() {
                self.cancelled = true;
                return None;
            }
            if self.quick(q) && self.video_at(q, st, 0).is_ok() {
                for pat in &pats {
                    let gap = q - e;
                    if gap < pat.min / 2 || gap > bound(pat) {
                        continue;
                    }
                    if let Some(a) = self.fill(e, q, pat, Some(pics)) {
                        return Some((q, a));
                    }
                }
            }
            q += 1;
        }
        None
    }

    /// The length of role `k` of `pat`, when it can only be one.
    fn known_len(&self, pat: &Pattern, k: usize) -> Option<u64> {
        match pat.roles[k] {
            Role::Skip(t) => self.p.skip(t)?.fixed,
            Role::Audio(a) => {
                let a = &self.p.audio[a];
                match (&a.sound, a.per_chunk) {
                    (Sound::Pcm { bpf }, Some(n)) => {
                        Some(u64::from(*bpf) * u64::from(n) * u64::from(pat.counts.get(k).copied().unwrap_or(1)))
                    }
                    _ => None,
                }
            }
        }
    }

    /// How long role `k` of `pat` can be, when it is AAC sound: as many
    /// frames as it may hold, each as long as the reference's frames can be.
    fn aac_len(&self, pat: &Pattern, k: usize, pics: Option<usize>) -> Option<(u64, u64)> {
        let Role::Audio(a) = pat.roles[k] else { return None };
        let Sound::Aac(l) = &self.p.audio[a].sound else { return None };
        let (lo, hi) = match self.count(pat, k, pics) {
            aac::Count::Exactly(n) => (n, n),
            aac::Count::Within(a, b) => (a, b),
        };
        let (small, large) = l.frame_sizes();
        Some(((lo as u64).saturating_mul(small), (hi as u64).saturating_mul(large)))
    }

    /// The fewest bytes role `k` of `pat` takes.
    fn min_len(&self, pat: &Pattern, k: usize) -> u64 {
        match pat.roles[k] {
            Role::Skip(t) => self.p.skip(t).map_or(0, |s| s.min_bytes),
            Role::Audio(_) => 2,
        }
    }

    /// The size of what lies between video chunks in this layout, if it
    /// can only be one.
    fn fixed_size(&self, pat: &Pattern) -> Option<u64> {
        if pat.min != pat.max {
            return None;
        }
        let sum: Option<u64> = (0..pat.roles.len()).map(|k| self.known_len(pat, k)).sum();
        sum.filter(|&s| s == pat.min)
    }

    /// Split `e..q` as the layout `pat` says: where each of its stretches
    /// starts, each checked as what it is. Only the sound is kept.
    ///
    /// A stretch's ends come first from lengths that can only be one (a
    /// stepped-over track's fixed chunk, uncompressed sound's fixed frame
    /// count), counted from either end. The ends still open are then tried
    /// from the front, where the next stretch can start (the bytes a
    /// stepped-over track's chunks always start with, the start of an AAC
    /// frame) or where AAC sound can end, and the first way in which every
    /// stretch checks out is taken.
    fn fill(&self, e: u64, q: u64, pat: &Pattern, pics: Option<usize>) -> Option<Vec<AChunk>> {
        let n = pat.roles.len();
        if !pat.roles.iter().any(|r| matches!(r, Role::Audio(_))) {
            // Nothing is kept: the bytes between are stepped over.
            return Some(vec![]);
        }
        if q < e {
            return None;
        }
        let mut b: Vec<Option<u64>> = vec![None; n + 1];
        b[0] = Some(e);
        b[n] = Some(q);
        for _ in 0..=n {
            let mut changed = false;
            for k in 0..n {
                let Some(len) = self.known_len(pat, k) else { continue };
                match (b[k], b[k + 1]) {
                    (Some(s), None) => {
                        b[k + 1] = Some(s.checked_add(len).filter(|&t| t <= q)?);
                        changed = true;
                    }
                    (None, Some(t)) => {
                        b[k] = Some(t.checked_sub(len).filter(|&s| s >= e)?);
                        changed = true;
                    }
                    (Some(s), Some(t)) if s.checked_add(len) != Some(t) => return None,
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
        let mut out = Vec::new();
        let mut tries = 0usize;
        self.place(pat, &b, 0, e, pics, &mut tries, &mut out).then_some(out)
    }

    /// Role `k` of `pat` starts at `pos`: place it and the ones after it
    /// (`b`: the ends known already), pushing the sound kept onto `out`.
    #[allow(clippy::too_many_arguments)]
    fn place(
        &self,
        pat: &Pattern,
        b: &[Option<u64>],
        k: usize,
        pos: u64,
        pics: Option<usize>,
        tries: &mut usize,
        out: &mut Vec<AChunk>,
    ) -> bool {
        let n = pat.roles.len();
        if k == n {
            return true;
        }
        if b[k].is_some_and(|x| x != pos) {
            return false;
        }
        let attempt = |t: u64, tries: &mut usize, out: &mut Vec<AChunk>| -> bool {
            *tries += 1;
            if *tries > MAX_TRIES {
                return false;
            }
            let Some(c) = self.check(pat, k, pos, t, pics) else { return false };
            let len = out.len();
            out.extend(c);
            if self.place(pat, b, k + 1, t, pics, tries, out) {
                return true;
            }
            out.truncate(len);
            false
        };
        if let Some(t) = b[k + 1] {
            return attempt(t, tries, out);
        }
        // The next known end bounds where this stretch can end.
        let Some(mut limit) = b[k + 1..].iter().flatten().next().copied() else { return false };
        let mut from = pos.saturating_add(self.min_len(pat, k).max(1));
        // AAC sound is as long as its frames can be.
        if let Some((lo, hi)) = self.aac_len(pat, k, pics) {
            from = from.max(pos.saturating_add(lo));
            limit = limit.min(pos.saturating_add(hi).saturating_add(1));
        }
        if from >= limit || limit - from > MAX_SEARCH {
            return false;
        }
        let Some(d) = self.r.bytes(from, (limit - from) as usize) else { return false };
        let aac_of = |r: Role| match r {
            Role::Audio(a) => match &self.p.audio[a].sound {
                Sound::Aac(l) => Some(l),
                Sound::Pcm { .. } => None,
            },
            Role::Skip(_) => None,
        };
        let (this, next) = (aac_of(pat.roles[k]), aac_of(pat.roles[k + 1]));
        let magic = match pat.roles[k + 1] {
            Role::Skip(t) => self.p.skip(t).and_then(|s| s.magic),
            Role::Audio(_) => None,
        };
        if magic.is_none() && next.is_none() && this.is_none() {
            // Neither end can be told: no way to split.
            return false;
        }
        for i in 0..d.len() {
            // `d[i]` is where the next stretch would start.
            let ok = match (magic, next) {
                (Some(m), _) => d[i..].starts_with(&m),
                (None, Some(l)) => l.starts(&d[i..]),
                (None, None) => true,
            };
            let ends = || {
                let at = from + i as u64;
                let before = self.r.array::<2>(at - 2);
                before.is_some_and(|x| aac::ends_well(x[0], x[1]))
            };
            if ok && this.is_none_or(|l| !l.end_check || ends()) && attempt(from + i as u64, tries, out) {
                return true;
            }
            if *tries > MAX_TRIES {
                return false;
            }
        }
        false
    }

    /// Whether `s..t` checks out as role `k` of `pat`: `None` if not, else
    /// the sound kept (if it's sound).
    fn check(&self, pat: &Pattern, k: usize, s: u64, t: u64, pics: Option<usize>) -> Option<Option<AChunk>> {
        if t <= s {
            return None;
        }
        let bytes = t - s;
        match pat.roles[k] {
            Role::Skip(tr) => {
                let sk = self.p.skip(tr)?;
                let ok =
                    sk.fixed.is_none_or(|f| f == bytes) && sk.magic.is_none_or(|m| self.r.array::<4>(s) == Some(m));
                ok.then_some(None)
            }
            Role::Audio(a) => {
                let ap = &self.p.audio[a];
                match &ap.sound {
                    Sound::Pcm { bpf } => {
                        let ok =
                            bytes.is_multiple_of(u64::from(*bpf)) && self.known_len(pat, k).is_none_or(|f| f == bytes);
                        ok.then_some(Some(AChunk { track: a, offset: s, bytes, sizes: None }))
                    }
                    Sound::Aac(l) => {
                        if bytes > MAX_SEARCH {
                            return None;
                        }
                        let d = self.r.bytes(s, bytes as usize)?;
                        let sizes = aac::split(&d, l, true, self.count(pat, k, pics))?;
                        Some(Some(AChunk { track: a, offset: s, bytes, sizes: Some(sizes) }))
                    }
                }
            }
        }
    }

    /// How many sound frames role `k` of `pat` holds after `pics`
    /// pictures: what the camera always writes, or about as long as the
    /// pictures last.
    fn count(&self, pat: &Pattern, k: usize, pics: Option<usize>) -> aac::Count {
        let Role::Audio(a) = pat.roles[k] else { return aac::Count::Within(1, MAX_FRAMES) };
        let a = &self.p.audio[a];
        if let Some(n) = a.per_chunk {
            return aac::Count::Exactly(n as usize * pat.counts.get(k).copied().unwrap_or(1).max(1) as usize);
        }
        // As many as the reference's stretches of this layout held, give
        // or take a quarter, when it was seen often enough to tell.
        if pat.seen >= 4
            && let Some(&(lo, hi)) = pat.samples.get(k)
        {
            let (lo, hi) = (lo as usize, hi as usize);
            return aac::Count::Within((lo - lo / 4).saturating_sub(1).max(1), hi + hi / 4 + 1);
        }
        let Some(pics) = pics else { return aac::Count::Within(1, MAX_FRAMES) };
        let v = &self.p.video;
        let vts = u128::from(self.p.track(v.track).timescale.max(1));
        let ats = u128::from(self.p.track(a.track).timescale.max(1));
        let secs_num = pics as u128 * u128::from(v.delta) * ats;
        let frames = (secs_num / (vts * u128::from(a.delta.max(1)))) as usize;
        aac::Count::Within(frames / 2, frames * 2 + 2)
    }

    /// The sound after the last video chunk, as far as it can be
    /// confirmed, and how far the data is explained by it and by the
    /// stretches of stepped-over tracks after it.
    fn tail(&self, e: u64, pics: usize) -> (Vec<AChunk>, u64) {
        // The usual layout, running exactly to the end of the data.
        if e < self.de {
            // (A layout with nothing between video chunks explains no bytes.)
            for pat in self.p.patterns.iter().filter(|p| !p.roles.is_empty()) {
                if let Some(a) = self.fill(e, self.de, pat, Some(pics)) {
                    return (a, self.de);
                }
            }
        }
        // Otherwise the recording was cut short: the most common layout's
        // stretches in order, as far as each can be confirmed.
        let Some(pat) = self.p.patterns.first() else { return (vec![], e) };
        let mut out = Vec::new();
        let mut pos = e;
        let mut partial = false;
        for k in 0..pat.roles.len() {
            if pos >= self.de {
                break;
            }
            let rest = self.de - pos;
            match pat.roles[k] {
                Role::Audio(a) => {
                    if partial {
                        break;
                    }
                    let (c, whole) = self.tail_sound(pat, k, a, pos);
                    match c {
                        Some(c) => {
                            pos = c.offset + c.bytes;
                            out.push(c);
                            partial = !whole;
                        }
                        None => break,
                    }
                }
                Role::Skip(t) => {
                    let Some(s) = self.p.skip(t) else { break };
                    let magic_ok = s.magic.is_none_or(|m| self.r.array::<4>(pos) == Some(m));
                    match s.fixed {
                        Some(f) if f <= rest && magic_ok && !partial => pos += f,
                        Some(f) if f == rest => pos = self.de,
                        _ if s.magic.is_some() && magic_ok && rest >= s.min_bytes => {
                            // Its chunk runs to the end of the data.
                            pos = self.de;
                        }
                        _ => break,
                    }
                    partial = false;
                }
            }
        }
        (out, pos)
    }

    /// The sound of role `k` (sound track `a`) at `e`, as far as it can be
    /// confirmed, and whether it is the whole stretch the layout calls for.
    fn tail_sound(&self, pat: &Pattern, k: usize, a: usize, e: u64) -> (Option<AChunk>, bool) {
        let audio = &self.p.audio[a];
        let room = self.de - e;
        let chunks = u64::from(pat.counts.get(k).copied().unwrap_or(1).max(1));
        match &audio.sound {
            Sound::Pcm { bpf } => {
                let bpf = u64::from(*bpf);
                let (want, whole) = match audio.per_chunk {
                    Some(n) => (u64::from(n) * bpf * chunks, true),
                    None => ((room.min(audio.max_bytes.saturating_mul(2))) / bpf * bpf, false),
                };
                if want > 0 && want <= room {
                    (Some(AChunk { track: a, offset: e, bytes: want, sizes: None }), whole)
                } else {
                    (None, false)
                }
            }
            Sound::Aac(l) => {
                let n = room.min(audio.max_bytes.saturating_mul(2 * chunks).max(1 << 16)).min(MAX_SEARCH);
                let Some(d) = self.r.bytes(e, n as usize) else { return (None, false) };
                let per = audio.per_chunk.map(|p| p as usize * chunks as usize);
                // A whole stretch that ends exactly where the data does,
                // with as many frames as the camera always writes.
                if let Some(per) = per
                    && n == room
                    && let Some(sizes) = aac::split(&d, l, true, aac::Count::Exactly(per))
                {
                    return (Some(AChunk { track: a, offset: e, bytes: n, sizes: Some(sizes) }), true);
                }
                let count = aac::Count::Within(1, per.unwrap_or(MAX_FRAMES));
                match aac::split(&d, l, false, count) {
                    Some(sizes) if !sizes.is_empty() => {
                        let bytes = sizes.iter().map(|&s| u64::from(s)).sum();
                        (Some(AChunk { track: a, offset: e, bytes, sizes: Some(sizes) }), false)
                    }
                    _ => (None, false),
                }
            }
        }
    }
}

/// The most AAC frames between two video chunks.
const MAX_FRAMES: usize = 100_000;

/// How far past a video chunk the next one is looked for in this layout.
fn bound(p: &Pattern) -> u64 {
    p.max.saturating_mul(3) / 2 + 4096
}

/// Sample-table entries in a sound chunk (one per compressed frame, or 1 for
/// an uncompressed PCM chunk because PCM uses a fixed `stsz` sample size).
fn chunk_entries(c: &AChunk) -> usize {
    c.sizes.as_ref().map_or(1, Vec::len)
}
