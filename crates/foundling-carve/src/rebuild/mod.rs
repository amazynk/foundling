//! Rebuilding a lost index: a movie whose `mdat` was written but whose
//! `moov` never was (the camera's battery ran out, the card filled up, the
//! phone crashed), made playable again with the help of a reference: a
//! movie that plays, recorded on the same camera or phone with the same
//! settings.
//!
//! This is the well-known approach of tools such as untrunc, written
//! anew for Foundling (nothing of theirs is used):
//!
//! 1. **Learn from the reference.** Its `moov` gives the track layout and
//!    the codec settings (`stsd` with `avcC`/`hvcC` parameter sets, the
//!    sound's `esds` or PCM format), the timescales and usual sample
//!    durations, and how the camera interleaves chunks in the `mdat`. Its
//!    samples show which NAL unit types, reference flags and slice types
//!    the camera uses, how AAC frames start and end, and splitting them by
//!    picture must give back exactly the reference's own sample sizes, or
//!    the reference is refused.
//! 2. **Walk the broken `mdat`** (`walk`). Pictures are split by codec
//!    (`codec`: H.264 and HEVC by their NAL units and slice headers in
//!    `video`; AV1, ProRes and Motion JPEG by their own structure), each
//!    checked against the reference's settings (an in-band parameter set
//!    that differs means other settings: refused). The sound between two
//!    video chunks is split where the reference's layout puts it:
//!    uncompressed sound by its frame size, AAC by where frames can start
//!    and end, only if exactly one split fits (`aac`). Tracks whose samples
//!    can't be checked (timecode, GoPro's GPMF sensor data) are stepped
//!    over and left out.
//! 3. **Stop at the first sample that doesn't check out.** Everything up to
//!    there is kept; the rest is dropped. Nothing is invented: every sample
//!    in the new index is bytes of the broken file that checked out.
//! 4. **Write a new `moov`** (`moov`) after the kept data: `stts` with the
//!    reference's durations, `stss` from the IDR/IRAP/key-frame pictures,
//!    `ctts` from the picture order count when the reference reorders
//!    pictures, `stsc`, `stsz`, and `co64` when an offset passes 4 GiB.
//!
//! The data is streamed: the broken file is read through a small cache and
//! copied in 1 MiB pieces, and only the sample tables are held in memory.
//! A rebuilt movie is *repaired*, never "whole" or "verified": its timing
//! comes from the reference, not from the lost index.

use std::io::{self, Write};
use std::ops::{ControlFlow, Range};

use foundling_block::BlockSource;

use crate::formats::bmff;
use crate::{Reader, SearchSpace};

mod aac;
mod av1;
mod avi;
mod bits;
mod codec;
mod hevc;
mod learn;
mod mjpeg;
mod moov;
mod prores;
mod reference;
#[cfg(test)]
mod tests;
mod timing;
mod video;
mod walk;

pub use video::VideoCodec;

/// The longest `moov` read from the reference.
const MAX_MOOV: u64 = 64 << 20;

/// Why a movie couldn't be rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildError {
    /// The reference isn't a movie with a readable index.
    ReferenceNotMovie,
    /// The reference has no video track.
    ReferenceNoVideo,
    /// The reference's video isn't H.264, HEVC, AV1, ProRes or Motion JPEG.
    ReferenceCodec,
    /// The reference's video is stored in a way that can't be split
    /// reliably (its pictures don't split back into its own samples).
    ReferenceUnsupported,
    /// The broken file isn't an MP4/MOV (or, with an AVI reference, an
    /// AVI) with media data.
    BrokenNotMovie,
    /// The broken file holds video, but recorded with other settings (or
    /// another codec) than the reference.
    Mismatch,
    /// Nothing in the broken file is video Foundling can read.
    NothingFound,
    /// The rebuilt index would be too large.
    TooBig,
    Cancelled,
}

impl std::fmt::Display for RebuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ReferenceNotMovie => "the reference isn't a movie that plays (no readable index)",
            Self::ReferenceNoVideo => "the reference has no video",
            Self::ReferenceCodec => "the reference's video isn't H.264, HEVC, AV1, ProRes or Motion JPEG",
            Self::ReferenceUnsupported => "the reference's video is stored in a way that can't be split reliably",
            Self::BrokenNotMovie => "the broken file isn't an MP4, MOV or AVI movie with media data",
            Self::Mismatch => {
                "the broken file's video was recorded with other settings than the reference (or another camera)"
            }
            Self::NothingFound => "no video Foundling can read was found in the broken file",
            Self::TooBig => "the rebuilt index would be too large",
            Self::Cancelled => "cancelled",
        })
    }
}

impl std::error::Error for RebuildError {}

/// Why the walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// It reached the end of the data: everything was kept.
    End,
    /// The data ends inside a sample (the recording was cut short there).
    Cut,
    /// From stream offset `at` of the broken file on, nothing checks out.
    NoMatch { at: u64 },
    /// From `at` on, the video was recorded with other settings.
    Mismatch { at: u64 },
    /// The most samples a rebuilt movie may hold were reached.
    Limit,
}

/// Where the rebuilt pictures' timing comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// Every picture lasts as long as the reference's usually do: a camera
    /// that varied its frame rate plays at the reference's.
    Reference,
    /// As the stream itself times each picture (H.264 or HEVC picture
    /// timing SEI),
    /// which the reference's own index agreed with.
    Stream,
}

/// What happened to the sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundKind {
    /// The reference has none.
    None,
    Aac,
    Pcm,
    /// IMA ADPCM (in an AVI).
    Adpcm,
    /// The reference has sound that can't be split: the rebuilt movie is silent.
    LeftOut,
}

/// What was rebuilt, honestly: how much was kept, and what was left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub video: VideoCodec,
    /// The first sound track; `LeftOut` only when no sound track could be
    /// rebuilt.
    pub sound: SoundKind,
    /// Every sound track of the reference, in its order: `Aac`, `Pcm` or
    /// `Adpcm` when rebuilt, `LeftOut` when it couldn't be (the copy lacks
    /// it).
    pub sound_tracks: Vec<SoundKind>,
    pub timing: Timing,
    /// Other tracks of the reference that were left out, by kind
    /// (`tmcd` timecode, `meta` such as GoPro's sensor data, …).
    pub left_out: Vec<String>,
    pub pictures: u64,
    pub keyframes: u64,
    pub sound_frames: u64,
    /// The length of the video kept, in milliseconds (timed as the reference).
    pub kept_ms: u64,
    /// About how long the whole recording was, judged by how much of the
    /// media data was kept (the same as `kept_ms` when all of it was).
    pub total_ms: u64,
    /// Bytes of the broken file's media data kept, of `media_bytes`.
    pub kept_bytes: u64,
    pub media_bytes: u64,
    pub stop: Stop,
    /// The new file's size.
    pub len: u64,
}

/// A movie rebuilt from a broken one: its new head, the broken file's
/// bytes to copy, and the new index. Write it with [`Rebuilt::write_to`].
#[derive(Debug, Clone)]
pub struct Rebuilt {
    head: Vec<u8>,
    copy: Range<u64>,
    moov: Vec<u8>,
    /// An AVI instead: its header, the kept chunks and their indexes.
    avi: Option<avi::Plan>,
    pub report: Report,
}

impl Rebuilt {
    /// The new file's size.
    pub fn len(&self) -> u64 {
        self.report.len
    }

    pub fn is_empty(&self) -> bool {
        self.report.len == 0
    }

    /// Write the rebuilt movie, reading the kept media data from `broken`
    /// (the same source it was rebuilt from) in 1 MiB pieces. `progress`
    /// gets (bytes written, bytes to write) and may stop it.
    pub fn write_to(
        &self,
        broken: &dyn BlockSource,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> io::Result<u64> {
        if let Some(plan) = &self.avi {
            return plan.write_to(broken, out, progress);
        }
        let (head, copy, moov) = (&self.head, &self.copy, &self.moov);
        let total = self.len();
        out.write_all(head)?;
        let mut done = head.len() as u64;
        let mut buf = vec![0u8; 1 << 20];
        let mut pos = copy.start;
        while pos < copy.end {
            if progress(done, total).is_break() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = (copy.end - pos).min(buf.len() as u64) as usize;
            broken.read_at(pos, &mut buf[..n]).map_err(io::Error::other)?;
            out.write_all(&buf[..n])?;
            pos += n as u64;
            done += n as u64;
        }
        out.write_all(moov)?;
        done += moov.len() as u64;
        let _ = progress(done, total);
        Ok(done)
    }
}

/// Rebuild the index of `broken` with what `reference` (a movie that plays,
/// from the same camera with the same settings) teaches. `progress` gets
/// (bytes walked, bytes to walk) and may stop it.
pub fn rebuild(
    reference: &dyn BlockSource,
    broken: &dyn BlockSource,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<Rebuilt, RebuildError> {
    let rspace = SearchSpace::whole(reference.len());
    let rr = Reader::new(reference, &rspace);
    if avi::is_avi(&rr) {
        return rebuild_avi(reference, broken, avi::RIFF_MAX, progress);
    }
    let (top, _, _) = bmff::top_boxes(&rr, 0);
    let ftyp = top.iter().find(|b| &b.ty == b"ftyp" && b.start == 0 && (16..=512).contains(&b.size));
    let ftyp = ftyp.and_then(|b| rr.bytes(b.start, b.size as usize)).ok_or(RebuildError::ReferenceNotMovie)?;
    let moov = top.iter().find(|b| &b.ty == b"moov").ok_or(RebuildError::ReferenceNotMovie)?;
    if moov.size > MAX_MOOV || moov.start + moov.size > rr.len() {
        return Err(RebuildError::ReferenceNotMovie);
    }
    let moov_bytes = rr
        .bytes(moov.start + moov.header, (moov.size - moov.header) as usize)
        .ok_or(RebuildError::ReferenceNotMovie)?;
    let movie = reference::parse_moov(&moov_bytes)?;
    let ref_mdat = top.iter().find(|b| &b.ty == b"mdat").map_or(0, |b| b.start + b.header);
    let profile = learn::learn(&rr, movie, ftyp, ref_mdat)?;
    log::debug!(
        "rebuild: reference {:?} video (track {}), sound {:?}, {} tracks stepped over, layouts {:?}, lead {}",
        profile.video.pics.codec(),
        profile.video.track,
        profile.audio.iter().map(|a| a.track).collect::<Vec<_>>(),
        profile.skips.len(),
        profile.patterns,
        profile.lead
    );

    let bspace = SearchSpace::whole(broken.len());
    let br = Reader::new(broken, &bspace);
    let (ds, de) = media_data(&br).ok_or(RebuildError::BrokenNotMovie)?;
    let own_ftyp = br
        .array::<8>(0)
        .filter(|h| &h[4..8] == b"ftyp")
        .map(|h| u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]])))
        .filter(|s| (16..=512).contains(s) && s % 4 == 0)
        .and_then(|s| br.bytes(0, s as usize));
    let walked = walk::walk(&br, &profile, ds, de, progress)?;
    let (head, moov, counts) = moov::build(&profile, &walked, own_ftyp.as_deref().unwrap_or(&profile.ftyp))?;
    let kept_bytes = walked.end - walked.start;
    let media_bytes = de - ds;
    let total_ms = if kept_bytes == 0 {
        counts.video_ms
    } else {
        u64::try_from(u128::from(counts.video_ms) * u128::from(media_bytes.max(kept_bytes)) / u128::from(kept_bytes))
            .unwrap_or(u64::MAX)
    };
    let kind = |a: &learn::AudioProfile| match a.sound {
        learn::Sound::Aac(_) => SoundKind::Aac,
        learn::Sound::Pcm { .. } => SoundKind::Pcm,
    };
    let sound_tracks: Vec<SoundKind> =
        profile.sound_tracks.iter().map(|t| t.map_or(SoundKind::LeftOut, |k| kind(&profile.audio[k]))).collect();
    let sound = match profile.audio.first() {
        Some(a) => kind(a),
        None if !sound_tracks.is_empty() => SoundKind::LeftOut,
        None => SoundKind::None,
    };
    let left_out = profile
        .skips
        .iter()
        .map(|s| profile.track(s.track))
        .filter(|t| &t.handler != b"soun")
        .map(|t| String::from_utf8_lossy(&t.handler).trim().to_string())
        .collect();
    let len = head.len() as u64 + kept_bytes + moov.len() as u64;
    let report = Report {
        video: profile.video.pics.codec(),
        sound,
        sound_tracks,
        timing: if counts.stream_timing { Timing::Stream } else { Timing::Reference },
        left_out,
        pictures: counts.pictures,
        keyframes: counts.keyframes,
        sound_frames: counts.sound_frames,
        kept_ms: counts.video_ms,
        total_ms: if walked.stop == Stop::End { counts.video_ms } else { total_ms },
        kept_bytes,
        media_bytes,
        stop: walked.stop,
        len,
    };
    log::debug!("rebuild: {report:?}");
    Ok(Rebuilt { head, copy: walked.start..walked.end, moov, avi: None, report })
}

/// Rebuild a Motion JPEG AVI (what [`rebuild`] does when the reference
/// is an AVI), writing RIFF parts of at most `riff_max` bytes (1 GiB in
/// [`rebuild`]; smaller to test OpenDML on small files).
#[doc(hidden)]
pub fn rebuild_avi(
    reference: &dyn BlockSource,
    broken: &dyn BlockSource,
    riff_max: u64,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<Rebuilt, RebuildError> {
    let rspace = SearchSpace::whole(reference.len());
    let rr = Reader::new(reference, &rspace);
    let bspace = SearchSpace::whole(broken.len());
    let br = Reader::new(broken, &bspace);
    let (plan, report) = avi::rebuild(&rr, &br, riff_max.max(1 << 16), progress)?;
    log::debug!("rebuild (AVI): {report:?}");
    Ok(Rebuilt { head: Vec::new(), copy: 0..0, moov: Vec::new(), avi: Some(plan), report })
}

/// Every sample of a movie's index, as byte ranges of the file (in no
/// particular order): for checking a rebuilt movie against what it was
/// rebuilt from. Uncompressed sound counts its frames' bytes. `None`
/// without a readable index.
pub fn sample_ranges(file: &[u8]) -> Option<Vec<Range<u64>>> {
    if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"AVI ") {
        let src = foundling_block::MemSource::new(file.to_vec());
        let space = SearchSpace::whole(src.len());
        return avi::sample_ranges(&Reader::new(&src, &space));
    }
    let top = reference::boxes(file, 0, file.len());
    let m = top.iter().find(|b| &b.ty == b"moov")?;
    let movie = reference::parse_moov(&file[m.body.0..m.body.1]).ok()?;
    let mut out = Vec::new();
    for t in &movie.tracks {
        let bpf = if &t.handler == b"soun" { learn::pcm_bytes_per_frame(t) } else { None };
        let mut k = 0usize;
        for (off, n) in t.chunk_counts()? {
            let mut o = off;
            for _ in 0..n {
                let size = match bpf {
                    Some(b) => u64::from(b),
                    None => u64::from(t.sizes.get(k)?),
                };
                out.push(o..o.checked_add(size)?);
                o += size;
                k += 1;
            }
        }
    }
    Some(out)
}

/// Length-prefixed camera samples sometimes survive with an mdat box
/// but no ftyp or index. Require consecutive NAL headers before offering
/// the fragment to the existing reference-based repair path.
pub(crate) fn orphan_media(r: &Reader<'_>, start: u64) -> Option<u64> {
    let b = bmff::read_box(r, start, 0, r.len().checked_sub(start)?)?;
    if &b.ty != b"mdat" || b.size < 1024 || b.size > r.len() - start || r.u32be(start) == Some(0) {
        return None;
    }
    video::looks_like_video(r, start + b.header, start + b.size).then_some(b.size)
}

/// Where the broken movie's media data is: the first `mdat`'s payload, up
/// to the end it declares or the end of the file, whichever comes first.
/// A size of 0 (or one too small to be real: a placeholder the camera
/// never updated) runs to the end of the file.
fn media_data(r: &Reader<'_>) -> Option<(u64, u64)> {
    let mut pos = 0u64;
    for _ in 0..64 {
        let h = r.array::<8>(pos)?;
        let size32 = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
        let ty = &h[4..8];
        if !ty.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ') {
            return None;
        }
        let (size, header) = match size32 {
            1 => (r.u64be(pos + 8)?, 16),
            s => (s, 8),
        };
        if ty == b"mdat" {
            let ds = pos + header;
            let de = if size <= header { r.len() } else { pos.saturating_add(size).min(r.len()) };
            return (de > ds).then_some((ds, de));
        }
        if size < header {
            return None;
        }
        pos = pos.checked_add(size)?;
    }
    None
}
