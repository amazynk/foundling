//! What the reference teaches: which track is the video and how to split
//! it, the sound tracks and how to split them, which tracks can't be
//! split, and how the camera lays its chunks out in the `mdat`.

use super::codec::{self, Entry, Pics};
use super::reference::{RefMovie, RefTrack, child, sound_entry, sound_entry_len};
use super::video::{self, Coding, Hrd};
use super::{RebuildError, aac, timing};
use crate::Reader;

/// At most this many reference samples per track are read to learn from.
const LEARN_SAMPLES: usize = 3000;
/// At most this many Motion JPEG pictures (each one is decoded).
const LEARN_PICTURES: usize = 300;
/// The most sound tracks rebuilt; more are left out.
const MAX_SOUND_TRACKS: usize = 8;

/// What a stretch of the media data between video chunks belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A sound track that is split: an index into [`Profile::audio`].
    Audio(usize),
    /// A track that is stepped over, by index into the reference's tracks.
    Skip(usize),
}

/// How the sound is split.
#[derive(Debug, Clone)]
pub(crate) enum Sound {
    Aac(aac::Learned),
    /// Uncompressed: `bpf` bytes per sample frame.
    Pcm {
        bpf: u32,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct VideoProfile {
    pub track: usize,
    pub pics: Pics,
    pub delta: u32,
    /// The clock of the timing the stream carries, when the reference
    /// shows it can be trusted (see `timing`).
    pub timing: Option<Hrd>,
    /// Pictures per chunk, when every chunk but the last has the same number.
    pub per_chunk: Option<u32>,
    pub max_per_chunk: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioProfile {
    pub track: usize,
    pub sound: Sound,
    pub delta: u32,
    /// Samples (AAC frames, PCM sample frames) per chunk, when fixed.
    pub per_chunk: Option<u32>,
    pub max_bytes: u64,
    /// The reference's `stsz` gives one size for all samples (PCM).
    pub fixed_size: Option<u32>,
}

/// A track whose samples can't be checked: its chunks are stepped over.
#[derive(Debug, Clone)]
pub(crate) struct SkipProfile {
    pub track: usize,
    /// The bytes every one of its chunks starts with in the reference.
    pub magic: Option<[u8; 4]>,
    /// The size of every chunk, when they are all the same.
    pub fixed: Option<u64>,
    pub min_bytes: u64,
}

/// What lies between two video chunks (or before the first): these
/// tracks' chunks in this order, `min..=max` bytes in all.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Pattern {
    pub roles: Vec<Role>,
    /// How many of its track's chunks each role stands for.
    pub counts: Vec<u32>,
    /// The fewest and most samples each role held in the reference.
    pub samples: Vec<(u32, u32)>,
    pub min: u64,
    pub max: u64,
    pub seen: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct Profile {
    pub movie: RefMovie,
    pub ftyp: Vec<u8>,
    pub video: VideoProfile,
    /// The sound tracks that are split.
    pub audio: Vec<AudioProfile>,
    pub skips: Vec<SkipProfile>,
    /// Between video chunks, most common first.
    pub patterns: Vec<Pattern>,
    /// Before the first video chunk.
    pub pre: Option<Pattern>,
    /// Where the first chunk starts, from the start of the `mdat` payload.
    pub lead: u64,
    /// Every sound track of the reference, in its order: the index into
    /// `audio` of one that is split, `None` for one that can't be.
    pub sound_tracks: Vec<Option<usize>>,
}

impl Profile {
    pub fn track(&self, i: usize) -> &RefTrack {
        &self.movie.tracks[i]
    }

    pub fn skip(&self, track: usize) -> Option<&SkipProfile> {
        self.skips.iter().find(|s| s.track == track)
    }
}

/// One chunk of the reference, in file order.
#[derive(Debug, Clone, Copy)]
struct Chunk {
    track: usize,
    offset: u64,
    len: u64,
    /// Samples in it.
    n: u32,
}

/// Learn from the reference. `r` reads the reference file; `mdat_data` is
/// where its `mdat` payload starts.
pub(crate) fn learn(r: &Reader<'_>, movie: RefMovie, ftyp: Vec<u8>, mdat_data: u64) -> Result<Profile, RebuildError> {
    // The video: the first track whose codec can be rebuilt.
    let mut video = None;
    let mut other_video = false;
    for (i, t) in movie.tracks.iter().enumerate() {
        if &t.handler != b"vide" {
            continue;
        }
        match codec::entry(t) {
            Entry::Other => other_video = true,
            e => {
                video = Some((i, e));
                break;
            }
        }
    }
    let Some((vi, entry)) = video else {
        return Err(if other_video { RebuildError::ReferenceCodec } else { RebuildError::ReferenceNoVideo });
    };
    let vt = &movie.tracks[vi];
    let v_chunks = vt.chunk_counts().ok_or(RebuildError::ReferenceNotMovie)?;
    let delta = vt.delta().ok_or(RebuildError::ReferenceNotMovie)?;
    let most = if matches!(entry, Entry::Mjpeg | Entry::MjpegB) { LEARN_PICTURES } else { LEARN_SAMPLES };
    // Video samples in decode order, as (offset, size).
    let mut v_samples = Vec::new();
    'all: for &(off, n) in &v_chunks {
        let mut o = off;
        for _ in 0..n {
            let size = u64::from(vt.sizes.get(v_samples.len()).ok_or(RebuildError::ReferenceNotMovie)?);
            v_samples.push((o, size));
            o += size;
            if v_samples.len() >= most {
                break 'all;
            }
        }
    }
    if v_samples.is_empty() {
        return Err(RebuildError::ReferenceNotMovie);
    }
    if let Entry::Nal(params) = &entry
        && vt.has_ctts
        && params.codec == Coding::H264
        && params.sps.iter().any(|s| s.poc_type == 1)
    {
        // The display order can't be worked out for this kind of stream.
        return Err(RebuildError::ReferenceUnsupported);
    }
    let pics = Pics::learn(r, entry, &v_samples)?;
    let timing = stream_timing(r, &pics, vt, &v_samples, delta);
    let counts: Vec<u32> = v_chunks.iter().map(|c| c.1).collect();
    let per_chunk = fixed(&counts);
    let max_per_chunk = counts.iter().copied().max().unwrap_or(1).max(1);
    let video =
        VideoProfile { track: vi, pics, delta, timing, per_chunk, max_per_chunk: max_per_chunk.saturating_mul(2) };

    // Every chunk, in file order, with its length: from the sample sizes
    // (sound: the sample frames' bytes when uncompressed), checked against
    // where the next chunk starts.
    let mut chunks = Vec::new();
    let mut bpf_of = vec![None; movie.tracks.len()];
    for (i, t) in movie.tracks.iter().enumerate() {
        let Some(cc) = t.chunk_counts() else { continue };
        bpf_of[i] = if i != vi && &t.handler == b"soun" { pcm_bytes_per_frame(t) } else { None };
        let mut s = 0usize;
        for &(off, n) in &cc {
            let len = match bpf_of[i] {
                Some(bpf) => u64::from(n) * u64::from(bpf),
                None => (s..s + n as usize).map(|k| u64::from(t.sizes.get(k).unwrap_or(0))).sum(),
            };
            s += n as usize;
            chunks.push(Chunk { track: i, offset: off, len, n });
        }
    }
    chunks.sort_by_key(|c| c.offset);
    let mut pcm_fits = vec![true; movie.tracks.len()];
    for k in 0..chunks.len() {
        let Some(next) = chunks.get(k + 1).map(|n| n.offset) else { continue };
        let c = &mut chunks[k];
        let room = next - c.offset;
        if c.len > room {
            if c.track == vi {
                return Err(RebuildError::ReferenceNotMovie);
            }
            pcm_fits[c.track] = false;
        }
    }

    // The sound tracks, and the tracks that are stepped over.
    let mut audio: Vec<AudioProfile> = Vec::new();
    let mut sound_tracks = Vec::new();
    let mut skip_tracks = Vec::new();
    for (i, t) in movie.tracks.iter().enumerate() {
        if i == vi {
            continue;
        }
        let Some(cc) = t.chunk_counts() else { continue };
        if &t.handler == b"soun" {
            let pcm = bpf_of[i].filter(|_| pcm_fits[i]);
            let sound =
                if audio.len() < MAX_SOUND_TRACKS { sound_profile(r, t, &cc, pcm, bpf_of[i].is_some()) } else { None };
            match sound {
                Some(sound) => {
                    let counts: Vec<u32> = cc.iter().map(|c| c.1).collect();
                    let max_bytes = chunks.iter().filter(|c| c.track == i).map(|c| c.len).max().unwrap_or(0);
                    sound_tracks.push(Some(audio.len()));
                    audio.push(AudioProfile {
                        track: i,
                        delta: t.delta().unwrap_or(1),
                        per_chunk: fixed(&counts),
                        max_bytes,
                        fixed_size: match t.sizes {
                            super::reference::Sizes::Fixed { size, .. } => Some(size),
                            _ => None,
                        },
                        sound,
                    });
                    continue;
                }
                None => sound_tracks.push(None),
            }
        }
        skip_tracks.push(i);
    }
    // A stepped-over track's chunk is as long as the reference's layout
    // says: up to the next chunk.
    for k in 0..chunks.len() {
        if skip_tracks.contains(&chunks[k].track)
            && let Some(next) = chunks.get(k + 1).map(|n| n.offset)
        {
            chunks[k].len = next - chunks[k].offset;
        }
    }
    let lead = chunks.first().map_or(0, |c| c.offset.saturating_sub(mdat_data));
    let role = |t: usize| match audio.iter().position(|a| a.track == t) {
        Some(k) => Role::Audio(k),
        None => Role::Skip(t),
    };

    // What lies between video chunks, and before the first.
    let mut patterns: Vec<Pattern> = Vec::new();
    let mut pre = None;
    let mut run = Pattern::default();
    let mut last_video_end: Option<u64> = None;
    for c in chunks.iter().filter(|c| c.len > 0) {
        if c.track == vi {
            let p = std::mem::take(&mut run);
            match last_video_end {
                Some(e) => note(&mut patterns, p, c.offset.saturating_sub(e)),
                None if !p.roles.is_empty() => {
                    let bytes = c.offset.saturating_sub(mdat_data + lead);
                    pre = Some(Pattern { min: bytes, max: bytes, seen: 1, ..p });
                }
                None => {}
            }
            last_video_end = Some(c.offset + c.len);
        } else {
            let r = role(c.track);
            // Chunks of one track in a row are one stretch of its samples.
            match (run.roles.last(), run.counts.last_mut(), run.samples.last_mut()) {
                (Some(l), Some(n), Some(s)) if *l == r => {
                    *n += 1;
                    s.0 = s.0.saturating_add(c.n);
                    s.1 = s.0;
                }
                _ => {
                    run.roles.push(r);
                    run.counts.push(1);
                    run.samples.push((c.n, c.n));
                }
            }
        }
    }
    patterns.sort_by_key(|p| std::cmp::Reverse(p.seen));
    patterns.truncate(8);
    if patterns.is_empty() {
        // A single video chunk: whatever follows it is unknown.
        patterns.push(Pattern { seen: 1, ..Pattern::default() });
    }

    let skips = skip_tracks
        .iter()
        .map(|&t| {
            let mine: Vec<&Chunk> = chunks.iter().filter(|c| c.track == t && c.len > 0).collect();
            let firsts: Vec<Option<[u8; 4]>> = mine.iter().take(64).map(|c| r.array::<4>(c.offset)).collect();
            let magic = match firsts.first() {
                Some(Some(m)) if firsts.iter().all(|f| f == &Some(*m)) && m.iter().any(|&b| b != 0) => Some(*m),
                _ => None,
            };
            let lens: Vec<u64> = mine.iter().map(|c| c.len).collect();
            let fixed = lens.first().copied().filter(|&l| lens.iter().all(|&x| x == l));
            let min_bytes = lens.iter().copied().min().unwrap_or(0);
            SkipProfile { track: t, magic, fixed, min_bytes }
        })
        .collect();
    Ok(Profile { movie, ftyp, video, audio, skips, patterns, pre, lead, sound_tracks })
}

/// The timing an H.264 or HEVC stream carries in its SEI, if every one of the
/// reference's pictures learned from has it and the reference's own index
/// agrees with it.
fn stream_timing(r: &Reader<'_>, pics: &Pics, vt: &RefTrack, samples: &[(u64, u64)], delta: u32) -> Option<Hrd> {
    let Pics::Nal { params, learned } = pics else { return None };
    let hrd = params.hrd()?;
    let mut st = video::State::default();
    let mut t = Vec::with_capacity(samples.len());
    for &(at, size) in samples {
        let (au, next) = video::picture(r, at, at + size, params, learned, &st).ok()?;
        t.push(au.timing);
        st = next;
    }
    let ticks = timing::ticks(&t)?;
    let d = timing::durations(&ticks, &hrd, vt.timescale, delta)?;
    timing::agrees(vt, &d).then_some(hrd)
}

fn note(patterns: &mut Vec<Pattern>, p: Pattern, bytes: u64) {
    match patterns.iter_mut().find(|x| x.roles == p.roles && x.counts == p.counts) {
        Some(x) => {
            x.min = x.min.min(bytes);
            x.max = x.max.max(bytes);
            x.seen += 1;
            for (a, b) in x.samples.iter_mut().zip(&p.samples) {
                *a = (a.0.min(b.0), a.1.max(b.1));
            }
        }
        None => patterns.push(Pattern { min: bytes, max: bytes, seen: 1, ..p }),
    }
}

/// The value every entry but the last has, if there is one.
fn fixed(v: &[u32]) -> Option<u32> {
    let body = if v.len() > 1 { &v[..v.len() - 1] } else { v };
    let first = *body.first()?;
    body.iter().all(|&x| x == first).then_some(first)
}

/// Bytes per sample frame of an uncompressed sound track.
pub(crate) fn pcm_bytes_per_frame(t: &RefTrack) -> Option<u32> {
    let pcm = matches!(
        &t.format,
        b"sowt" | b"twos" | b"lpcm" | b"in24" | b"in32" | b"fl32" | b"fl64" | b"raw " | b"NONE" | b"ipcm" | b"fpcm"
    );
    if !pcm {
        return None;
    }
    let (version, channels, bits, bpf) = sound_entry(&t.entry)?;
    let bpf = match (version, bpf) {
        (1 | 2, Some(b)) => b,
        _ => {
            let bits = match &t.format {
                b"in24" => 24,
                b"in32" | b"fl32" => 32,
                b"fl64" => 64,
                _ => u32::from(bits),
            };
            u32::from(channels) * bits / 8
        }
    };
    (1..=1024).contains(&bpf).then_some(bpf)
}

/// How to split the reference's sound, if it can be.
fn sound_profile(r: &Reader<'_>, t: &RefTrack, chunks: &[(u64, u32)], pcm: Option<u32>, is_pcm: bool) -> Option<Sound> {
    if let Some(bpf) = pcm {
        return Some(Sound::Pcm { bpf });
    }
    if is_pcm {
        return None;
    }
    if &t.format != b"mp4a" {
        return None;
    }
    let (version, ..) = sound_entry(&t.entry)?;
    let esds = child(&t.entry, sound_entry_len(version), b"esds")?;
    let cfg = aac::config_from_esds(&esds)?;
    let mut frames = Vec::new();
    let mut k = 0usize;
    'all: for &(off, n) in chunks {
        let mut o = off;
        for _ in 0..n {
            let size = t.sizes.get(k)?;
            k += 1;
            frames.push(r.bytes(o, size as usize)?);
            o += u64::from(size);
            if frames.len() >= LEARN_SAMPLES {
                break 'all;
            }
        }
    }
    aac::Learned::from_frames(cfg, frames.iter().map(Vec::as_slice)).map(Sound::Aac)
}
