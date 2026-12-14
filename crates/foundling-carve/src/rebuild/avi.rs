//! Rebuilding the index of a Motion JPEG AVI: a recording whose camera
//! (an older compact camera, a webcam, a dashcam) stopped before writing
//! `idx1` (or OpenDML's `indx`/`ix##`), and before filling in the sizes
//! of the `RIFF` and `movi` lists. Such a file holds every chunk with its
//! own header, so the walk needs no layout: it reads the `movi` list chunk
//! by chunk.
//!
//! Written from Microsoft's "AVI RIFF File Reference" and the OpenDML AVI
//! File Format Extensions 1.02 (the `indx` super index, `ix##` standard
//! indexes, `RIFF AVIX` continuations and `dmlh`).
//!
//! 1. **Learn from the reference** (an AVI that plays, from the same
//!    camera): its streams (`strh`, `strf`, `strn`, `vprp`), from its
//!    index the chunks of each stream, its pictures (one JPEG image each,
//!    or two for fields, checked by the carver's JPEG verifier; how much
//!    zero or `FF` padding the camera leaves after the image inside the
//!    chunk), and its sound: PCM by its block size, IMA ADPCM by the
//!    header of every block. Other sound (MP3, …) and other streams (text,
//!    GPS) are left out of the copy.
//! 2. **Walk the broken file's `movi`** from its start, chunk by chunk
//!    (`LIST rec ` groups, `JUNK`, stale `ix##` and `RIFF AVIX`
//!    continuations are stepped through): a picture must be a whole JPEG
//!    image of the reference's size, filling its chunk but for the
//!    padding the reference has; a zero-length video chunk is a dropped
//!    picture, as AVI allows; sound must be whole blocks (IMA ADPCM's block
//!    headers valid). The streams in the broken file's own header must be
//!    the reference's (codec, picture size, frame rate, sound format), or
//!    it was recorded with other settings.
//! 3. **Stop at the first chunk that doesn't check out**, or where the
//!    data ends inside one. Everything before is kept.
//! 4. **Write a new AVI**: the reference's header (counts filled in), the
//!    kept chunks with their data copied as they are (every sample is the
//!    broken file's bytes; only the 8-byte chunk headers are written anew,
//!    since left-out streams are dropped and the rest renumbered), then
//!    `idx1`. Past 1 GiB it becomes an OpenDML AVI: `RIFF AVIX` parts of
//!    at most 1 GiB, an `ix##` per stream and part, the `indx` super index
//!    in each stream's header, `dmlh` with the total, and `idx1` for the
//!    first part, for players that read only that.

use std::io::{self, Write};
use std::ops::{ControlFlow, Range};

use foundling_block::BlockSource;

use super::mjpeg;
use super::video::State;
use super::{RebuildError, Report, SoundKind, Stop, Timing, VideoCodec};
use crate::Reader;
use crate::formats::jpeg;

/// The most chunks a rebuilt AVI may hold (each costs 16 bytes here).
const MAX_CHUNKS: usize = 1 << 22;
/// The most of the reference's pictures checked to learn from.
const LEARN_PICTURES: usize = 4096;
/// The largest header (`hdrl`) read.
const MAX_HDRL: u64 = 1 << 20;
/// The largest chunk of a stream that is stepped over.
const MAX_OTHER_CHUNK: u64 = 16 << 20;
/// The largest a RIFF part of the new file may be: 1 GiB, as OpenDML
/// writers keep them (and the most an AVI 1.0 player reads).
pub(crate) const RIFF_MAX: u64 = 1 << 30;

const AVIF_HASINDEX: u32 = 0x10;
const AVIIF_KEYFRAME: u32 = 0x10;

fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Whether `r` starts as an AVI does.
pub(crate) fn is_avi(r: &Reader<'_>) -> bool {
    r.array::<12>(0).is_some_and(|h| &h[..4] == b"RIFF" && &h[8..12] == b"AVI ")
}

/// One stream of an AVI's header.
#[derive(Debug, Clone)]
struct StreamHeader {
    /// `strh` (at least 48 bytes).
    strh: Vec<u8>,
    strf: Vec<u8>,
    /// Other chunks of its `strl` kept as they are (`strn`, `strd`, `vprp`).
    extra: Vec<([u8; 4], Vec<u8>)>,
    /// The `indx` super index, if any.
    indx: Option<Vec<u8>>,
}

impl StreamHeader {
    fn kind(&self) -> [u8; 4] {
        self.strh[..4].try_into().unwrap_or_default()
    }

    fn scale_rate(&self) -> (u32, u32) {
        (le32(&self.strh, 20).unwrap_or(0), le32(&self.strh, 24).unwrap_or(0))
    }

    fn sample_size(&self) -> u32 {
        le32(&self.strh, 44).unwrap_or(0)
    }
}

/// What an AVI's header says.
#[derive(Debug, Clone)]
struct Header {
    avih: Vec<u8>,
    streams: Vec<StreamHeader>,
    /// Offset of the `movi` list's type (`movi`): chunk offsets in `idx1`
    /// count from here.
    movi: u64,
    /// The end of the `movi` list as its size says (unreliable in a
    /// broken file).
    movi_end: u64,
}

/// Read an AVI's `hdrl` and find its `movi` list.
fn header(r: &Reader<'_>) -> Option<Header> {
    if !is_avi(r) {
        return None;
    }
    let mut pos = 12u64;
    let mut hdrl: Option<(Vec<u8>, Vec<StreamHeader>)> = None;
    for _ in 0..256 {
        let h = r.array::<12>(pos)?;
        let size = u64::from(le32(&h, 4)?);
        if &h[..4] == b"LIST" && &h[8..12] == b"hdrl" && hdrl.is_none() {
            if !(4..=MAX_HDRL).contains(&size) {
                return None;
            }
            hdrl = Some(parse_hdrl(&r.bytes(pos + 12, (size - 4) as usize)?)?);
        } else if &h[..4] == b"LIST" && &h[8..12] == b"movi" {
            let (avih, streams) = hdrl?;
            return Some(Header { avih, streams, movi: pos + 8, movi_end: pos.saturating_add(8).saturating_add(size) });
        } else if !h[..4].iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ' || *c == b'_') {
            return None;
        }
        pos = pos.checked_add(8 + size + (size & 1))?;
    }
    None
}

/// The chunks of a list body: (id, body).
fn chunks(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 8 <= b.len() && out.len() < 4096 {
        let id: [u8; 4] = b[p..p + 4].try_into().unwrap_or_default();
        let n = le32(b, p + 4).unwrap_or(0) as usize;
        let Some(body) = b.get(p + 8..(p + 8).saturating_add(n)) else { break };
        out.push((id, body));
        p = p + 8 + n + (n & 1);
    }
    out
}

fn parse_hdrl(b: &[u8]) -> Option<(Vec<u8>, Vec<StreamHeader>)> {
    let mut avih = None;
    let mut streams = Vec::new();
    for (id, body) in chunks(b) {
        if &id == b"avih" && body.len() >= 56 {
            avih = Some(body[..56].to_vec());
        } else if &id == b"LIST" && body.get(..4) == Some(b"strl") {
            let mut s = StreamHeader { strh: Vec::new(), strf: Vec::new(), extra: Vec::new(), indx: None };
            for (cid, cb) in chunks(&body[4..]) {
                match &cid {
                    b"strh" if cb.len() >= 48 => {
                        s.strh = cb.to_vec();
                        if s.strh.len() < 56 {
                            s.strh.resize(56, 0);
                        }
                    }
                    b"strf" => s.strf = cb.to_vec(),
                    b"indx" => s.indx = Some(cb.to_vec()),
                    b"strn" | b"strd" | b"vprp" => s.extra.push((cid, cb.to_vec())),
                    _ => {}
                }
            }
            if s.strh.is_empty() {
                return None;
            }
            streams.push(s);
        }
    }
    (streams.len() <= 99).then_some(())?;
    Some((avih?, streams))
}

/// A chunk of a stream: where its data is, how long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sample {
    at: u64,
    size: u32,
}

/// The stream number and the two letters after it in a chunk id (`01wb`).
fn stream_of(id: &[u8]) -> Option<(usize, [u8; 2])> {
    let (a, b) = (id.first()?, id.get(1)?);
    if !a.is_ascii_digit() || !b.is_ascii_digit() {
        return None;
    }
    let s = usize::from(a - b'0') * 10 + usize::from(b - b'0');
    Some((s, [*id.get(2)?, *id.get(3)?]))
}

/// The reference's chunks of each stream, from its index: OpenDML's
/// `indx` when every stream has one, else `idx1`.
fn index(r: &Reader<'_>, h: &Header) -> Option<Vec<Vec<Sample>>> {
    if h.streams.iter().all(|s| s.indx.is_some())
        && let Some(x) = odml_index(r, h)
    {
        return Some(x);
    }
    idx1(r, h)
}

fn odml_index(r: &Reader<'_>, h: &Header) -> Option<Vec<Vec<Sample>>> {
    let mut out = Vec::new();
    let mut total = 0usize;
    for s in &h.streams {
        let x = s.indx.as_deref()?;
        // wLongsPerEntry 4, an index of indexes.
        if le16(x, 0)? != 4 || x.get(3)? != &0 {
            return None;
        }
        let n = le32(x, 4)? as usize;
        let mut mine = Vec::new();
        for e in 0..n.min(4096) {
            let at = le64(x, 24 + e * 16)?;
            let ix = r.array::<32>(at)?;
            if &ix[..2] != b"ix" || le16(&ix, 8)? != 2 || ix[11] != 1 {
                return None;
            }
            let entries = le32(&ix, 12)? as usize;
            let base = le64(&ix, 20)?;
            total = total.checked_add(entries)?;
            if total > MAX_CHUNKS {
                return None;
            }
            let body = r.bytes(at + 32, entries.checked_mul(8)?)?;
            for k in 0..entries {
                let off = le32(&body, k * 8)?;
                let size = le32(&body, k * 8 + 4)? & 0x7FFF_FFFF;
                mine.push(Sample { at: base.checked_add(u64::from(off))?, size });
            }
        }
        out.push(mine);
    }
    Some(out)
}

fn idx1(r: &Reader<'_>, h: &Header) -> Option<Vec<Vec<Sample>>> {
    let at = h.movi_end.checked_add(h.movi_end & 1)?;
    let head = r.array::<8>(at)?;
    if &head[..4] != b"idx1" {
        return None;
    }
    let n = (le32(&head, 4)? / 16) as usize;
    if n > MAX_CHUNKS {
        return None;
    }
    let body = r.bytes(at + 8, n * 16)?;
    let entry = |k: usize| -> Option<([u8; 4], u32, u64, u32)> {
        let e = body.get(k * 16..k * 16 + 16)?;
        Some((e[..4].try_into().ok()?, le32(e, 4)?, u64::from(le32(e, 8)?), le32(e, 12)?))
    };
    // Offsets count from the `movi` type, or (some writers) from the file's
    // start: the first chunk's header tells.
    let first = (0..n).filter_map(entry).find(|e| e.1 & 1 == 0 && stream_of(&e.0).is_some())?;
    let base = [h.movi, 0].into_iter().find(|&b| {
        b.checked_add(first.2)
            .and_then(|p| r.array::<8>(p))
            .is_some_and(|c| c[..4] == first.0 && le32(&c, 4) == Some(first.3))
    })?;
    let mut out = vec![Vec::new(); h.streams.len()];
    for k in 0..n {
        let (id, flags, off, size) = entry(k)?;
        if flags & 1 != 0 {
            continue; // a LIST rec
        }
        let Some((s, _)) = stream_of(&id) else { continue };
        let at = base.checked_add(off)?.checked_add(8)?;
        out.get_mut(s)?.push(Sample { at, size });
    }
    Some(out)
}

/// How a stream is treated.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Video {
        learned: mjpeg::Learned,
        /// The most padding after the image(s) inside a chunk.
        pad: u64,
    },
    Pcm {
        block: u32,
        max: u64,
    },
    Adpcm {
        block: u32,
        channels: u16,
        max: u64,
    },
    /// Stepped over, left out of the copy (`sound` says how to report it).
    Skip {
        sound: bool,
    },
}

/// The JPEG image(s) of a picture chunk at `at`, `size` long: its images'
/// length and the padding after them, which must be all zero or all `FF`.
fn picture_len(r: &Reader<'_>, at: u64, size: u64) -> Option<(u64, u64)> {
    let end = at.checked_add(size)?;
    let mut p = at;
    for _ in 0..2 {
        if p >= end || r.array::<3>(p) != Some([0xFF, 0xD8, 0xFF]) {
            break;
        }
        let c = jpeg::verify_whole(r, p)?;
        p = p.checked_add(c.len)?;
        if p > end {
            return None;
        }
    }
    (p > at).then_some(())?;
    let pad = end - p;
    padding_ok(r, p, pad).then_some((p - at, pad))
}

/// Whether the `n` bytes at `at` are padding: all zero, or all `FF`.
fn padding_ok(r: &Reader<'_>, at: u64, n: u64) -> bool {
    if n == 0 {
        return true;
    }
    if n > 1 << 16 {
        return false;
    }
    r.bytes(at, n as usize).is_some_and(|b| b.iter().all(|&x| x == 0) || b.iter().all(|&x| x == 0xFF))
}

fn wave(strf: &[u8]) -> Option<(u16, u16, u32, u16)> {
    let tag = le16(strf, 0)?;
    // WAVE_FORMAT_EXTENSIBLE: the real format is the subformat GUID's first two bytes.
    let tag = if tag == 0xFFFE && le16(strf, 16)? >= 22 { le16(strf, 24)? } else { tag };
    Some((tag, le16(strf, 2)?, le32(strf, 4)?, le16(strf, 12)?))
}

/// The video's codec from its `strf` (`BITMAPINFOHEADER`).
fn is_mjpeg(s: &StreamHeader) -> bool {
    let c = s.strf.get(16..20).unwrap_or_default();
    let h = s.strh.get(4..8).unwrap_or_default();
    let mj =
        |x: &[u8]| matches!(x, b"MJPG" | b"mjpg" | b"AVRn" | b"AVDJ" | b"dmb1" | b"MJPA" | b"mjpa" | b"JPEG" | b"jpeg");
    mj(c) || (c == [0; 4] && mj(h))
}

/// What the reference teaches.
#[derive(Debug, Clone)]
struct Profile {
    header: Header,
    kinds: Vec<Kind>,
    video: usize,
}

fn learn(r: &Reader<'_>) -> Result<Profile, RebuildError> {
    let header = header(r).ok_or(RebuildError::ReferenceNotMovie)?;
    let samples = index(r, &header).ok_or(RebuildError::ReferenceNotMovie)?;
    let video = header.streams.iter().position(|s| &s.kind() == b"vids").ok_or(RebuildError::ReferenceNoVideo)?;
    if !is_mjpeg(&header.streams[video]) {
        return Err(RebuildError::ReferenceCodec);
    }
    let mut kinds = Vec::new();
    for (i, s) in header.streams.iter().enumerate() {
        let mine = &samples[i];
        let max = mine.iter().map(|x| u64::from(x.size)).max().unwrap_or(0);
        let k = if i == video {
            let mut pics = Vec::new();
            let mut pad = 0u64;
            for x in mine.iter().filter(|x| x.size > 0).take(LEARN_PICTURES) {
                let (len, p) = picture_len(r, x.at, u64::from(x.size)).ok_or(RebuildError::ReferenceUnsupported)?;
                pad = pad.max(p);
                pics.push((x.at, len));
            }
            let learned = mjpeg::learn(r, &pics).ok_or(RebuildError::ReferenceUnsupported)?;
            Kind::Video { learned, pad }
        } else if &s.kind() == b"auds" {
            match wave(&s.strf) {
                Some((1, ch, _, block)) if block > 0 && ch > 0 => {
                    if mine.iter().any(|x| x.size % u32::from(block) != 0) {
                        Kind::Skip { sound: true }
                    } else {
                        Kind::Pcm { block: u32::from(block), max }
                    }
                }
                Some((0x11, ch, _, block)) if ch > 0 && block >= 4 * ch && block % (4 * ch) == 0 => {
                    let ok = mine
                        .iter()
                        .all(|x| x.size > 0 && x.size % u32::from(block) == 0 && adpcm_ok(r, x.at, x.size, block, ch));
                    if ok {
                        Kind::Adpcm { block: u32::from(block), channels: ch, max }
                    } else {
                        Kind::Skip { sound: true }
                    }
                }
                _ => Kind::Skip { sound: true },
            }
        } else {
            Kind::Skip { sound: false }
        };
        kinds.push(k);
    }
    Ok(Profile { header, kinds, video })
}

/// Every IMA ADPCM block's header: per channel a predictor, a step index
/// of at most 88 and a zero byte.
fn adpcm_ok(r: &Reader<'_>, at: u64, size: u32, block: u16, channels: u16) -> bool {
    let Some(b) = r.bytes(at, size as usize) else { return false };
    b.chunks(usize::from(block)).all(|blk| {
        (0..usize::from(channels))
            .all(|c| blk.get(c * 4 + 2).is_some_and(|&x| x <= 88) && blk.get(c * 4 + 3) == Some(&0))
    })
}

/// Whether the broken file's own header describes the same streams.
fn same_streams(a: &Header, b: &Header) -> bool {
    a.streams.len() == b.streams.len()
        && a.streams.iter().zip(&b.streams).all(|(x, y)| {
            if x.kind() != y.kind() || x.scale_rate() != y.scale_rate() {
                return false;
            }
            match &x.kind() {
                // Size and codec of the pictures.
                b"vids" => x.strf.get(4..12) == y.strf.get(4..12) && x.strf.get(16..20) == y.strf.get(16..20),
                // The sound's format, up to its block size and bits.
                b"auds" => x.strf.get(..16) == y.strf.get(..16),
                _ => true,
            }
        })
}

/// A kept chunk: its data in the broken file, its new stream, whether it
/// is a key frame (every Motion JPEG picture is, but a dropped one).
#[derive(Debug, Clone, Copy)]
struct Kept {
    at: u64,
    size: u32,
    stream: u8,
    key: bool,
}

struct Walked {
    kept: Vec<Kept>,
    stop: Stop,
    end: u64,
}

fn walk(
    r: &Reader<'_>,
    p: &Profile,
    renum: &[Option<u8>],
    movi: u64,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<Walked, RebuildError> {
    let len = r.len();
    let mut kept = Vec::new();
    let mut pos = movi + 4;
    let mut end = pos;
    let mut st = State::default();
    let mut step = 0u32;
    let stop = loop {
        step = step.wrapping_add(1);
        if step % 64 == 0 && progress(pos - movi, len - movi).is_break() {
            return Err(RebuildError::Cancelled);
        }
        if pos >= len {
            break Stop::End;
        }
        let Some(h) = r.array::<8>(pos).filter(|_| pos + 8 <= len) else { break Stop::Cut };
        let size = u64::from(le32(&h, 4).unwrap_or(0));
        let data = pos + 8;
        let next = data.saturating_add(size).saturating_add(size & 1);
        let id = &h[..4];
        // Lists the chunks sit in: step into them.
        if id == b"LIST" || id == b"RIFF" {
            match r.array::<4>(data) {
                Some(t) if (id == b"LIST" && (&t == b"rec " || &t == b"movi")) || (id == b"RIFF" && &t == b"AVIX") => {
                    pos = data + 4;
                    continue;
                }
                Some(_) => break Stop::NoMatch { at: pos },
                None => break Stop::Cut,
            }
        }
        if id == b"JUNK" || id == b"idx1" || (&id[..2] == b"ix" && id[2..].iter().all(u8::is_ascii_digit)) {
            if data.saturating_add(size) > len {
                break Stop::Cut;
            }
            pos = next;
            continue;
        }
        let Some((s, tail)) = stream_of(id) else { break Stop::NoMatch { at: pos } };
        let Some(kind) = p.kinds.get(s) else { break Stop::NoMatch { at: pos } };
        if data.saturating_add(size) > len {
            break Stop::Cut;
        }
        let key = match kind {
            Kind::Video { learned, pad } => {
                if !matches!(&tail, b"dc" | b"db") {
                    break Stop::NoMatch { at: pos };
                }
                if size == 0 {
                    false
                } else {
                    match mjpeg::picture(r, data, data + size, learned, &st) {
                        Ok((au, next_st))
                            if size - au.size <= *pad && padding_ok(r, data + au.size, size - au.size) =>
                        {
                            st = next_st;
                            true
                        }
                        Ok(_) | Err(super::video::NoAu::Bad | super::video::NoAu::Cut) => {
                            break Stop::NoMatch { at: pos };
                        }
                        Err(super::video::NoAu::Mismatch) => break Stop::Mismatch { at: pos },
                    }
                }
            }
            Kind::Pcm { block, max } => {
                let bound = max.saturating_mul(4).max(1 << 20);
                if &tail != b"wb" || size == 0 || size % u64::from(*block) != 0 || size > bound {
                    break Stop::NoMatch { at: pos };
                }
                true
            }
            Kind::Adpcm { block, channels, max } => {
                let bound = max.saturating_mul(4).max(1 << 20);
                let ok = &tail == b"wb"
                    && size > 0
                    && size % u64::from(*block) == 0
                    && size <= bound
                    && adpcm_ok(r, data, size as u32, *block as u16, *channels);
                if !ok {
                    break Stop::NoMatch { at: pos };
                }
                true
            }
            Kind::Skip { .. } => {
                if size > MAX_OTHER_CHUNK {
                    break Stop::NoMatch { at: pos };
                }
                pos = next;
                end = data + size;
                continue;
            }
        };
        let Some(stream) = renum[s] else { break Stop::NoMatch { at: pos } };
        if kept.len() >= MAX_CHUNKS {
            break Stop::Limit;
        }
        kept.push(Kept { at: data, size: size as u32, stream, key });
        end = data + size;
        pos = next;
    };
    let _ = progress(len - movi, len - movi);
    Ok(Walked { kept, stop, end })
}

/// A part of the new file: a RIFF list holding a `movi` list.
#[derive(Debug, Clone)]
struct Part {
    /// Where its RIFF header is in the new file.
    at: u64,
    /// Kept chunks in it.
    chunks: Range<usize>,
    /// Where its `movi` type is.
    movi: u64,
    /// Each kept stream's `ix##` in it: (offset, whole size, duration),
    /// none for a stream without chunks there (OpenDML only).
    ix: Vec<Option<(u64, u32, u32)>>,
    /// Its size, header included.
    len: u64,
}

/// The new AVI: how it is laid out, and what to copy.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    hdrl: Vec<u8>,
    parts: Vec<Part>,
    kept: Vec<Kept>,
    /// Each new stream's chunk suffix (`dc`, `wb`) and whether its
    /// duration counts bytes (in units of its sample size) or chunks.
    ids: Vec<[u8; 2]>,
    sample_size: Vec<u32>,
    odml: bool,
}

/// The size of one chunk with its header and padding.
fn chunk_len(size: u32) -> u64 {
    8 + u64::from(size) + u64::from(size & 1)
}

const IX_HEAD: u64 = 8 + 24;

impl Plan {
    /// Lay out `kept` in parts of at most `riff_max` bytes; `hdrl_len` is
    /// the header's size.
    fn layout(kept: &[Kept], streams: usize, odml: bool, hdrl_len: u64, riff_max: u64) -> Option<Vec<Part>> {
        let mut parts = Vec::new();
        let mut i = 0usize;
        let mut at = 0u64;
        loop {
            let first = parts.is_empty();
            // RIFF header and type, (hdrl), LIST movi header and type.
            let head = 12 + if first { hdrl_len } else { 0 } + 12;
            let mut len = head;
            let mut per: Vec<u32> = vec![0; streams];
            let start = i;
            while let Some(k) = kept.get(i) {
                let mut add = chunk_len(k.size);
                if odml {
                    add += 8;
                    if per[usize::from(k.stream)] == 0 {
                        add += IX_HEAD;
                    }
                }
                if first {
                    add += 16; // its idx1 entry
                }
                let idx1_head = if first { 8 } else { 0 };
                if len + add + idx1_head > riff_max + 8 && i > start {
                    break;
                }
                len += add;
                per[usize::from(k.stream)] += 1;
                i += 1;
            }
            if first {
                len += 8;
            }
            if !odml && i < kept.len() {
                return None;
            }
            let movi = at + 12 + if first { hdrl_len } else { 0 } + 8;
            parts.push(Part { at, chunks: start..i, movi, ix: vec![None; streams], len });
            at = at.checked_add(len)?;
            if i >= kept.len() {
                break;
            }
        }
        Some(parts)
    }

    /// The new file's size.
    fn len(&self) -> u64 {
        self.parts.iter().map(|p| p.len).sum()
    }

    fn id(&self, stream: u8) -> [u8; 4] {
        let t = self.ids[usize::from(stream)];
        [b'0' + stream / 10, b'0' + stream % 10, t[0], t[1]]
    }

    /// Where each chunk of a part lands, and the end of its chunks.
    fn walk_part(&self, p: &Part, mut f: impl FnMut(&Kept, u64)) -> u64 {
        let mut o = p.movi + 4;
        for k in &self.kept[p.chunks.clone()] {
            f(k, o);
            o += chunk_len(k.size);
        }
        o
    }

    /// Fill in where each part's `ix##` go (OpenDML).
    fn place_indexes(&mut self) {
        let streams = self.ids.len();
        for pi in 0..self.parts.len() {
            let p = self.parts[pi].clone();
            let mut count = vec![0u32; streams];
            let mut bytes = vec![0u64; streams];
            let mut o = self.walk_part(&p, |k, _| {
                count[usize::from(k.stream)] += 1;
                bytes[usize::from(k.stream)] += u64::from(k.size);
            });
            for s in 0..streams {
                if count[s] == 0 {
                    continue;
                }
                let size = IX_HEAD + 8 * u64::from(count[s]);
                let dur = match self.sample_size[s] {
                    0 => count[s],
                    n => u32::try_from(bytes[s] / u64::from(n)).unwrap_or(u32::MAX),
                };
                self.parts[pi].ix[s] = Some((o, size as u32, dur));
                o += size;
            }
        }
    }

    /// The standard index of stream `s` in part `p`.
    fn ix(&self, p: &Part, s: u8) -> Vec<u8> {
        let mut entries = Vec::new();
        self.walk_part(p, |k, o| {
            if k.stream == s {
                let off = (o + 8 - p.at) as u32;
                entries.extend_from_slice(&off.to_le_bytes());
                entries.extend_from_slice(&(k.size | if k.key { 0 } else { 1 << 31 }).to_le_bytes());
            }
        });
        let mut v = Vec::with_capacity(entries.len() + 32);
        v.extend_from_slice(&[b'i', b'x', b'0' + s / 10, b'0' + s % 10]);
        v.extend_from_slice(&((24 + entries.len()) as u32).to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.push(0);
        v.push(1); // an index of chunks
        v.extend_from_slice(&((entries.len() / 8) as u32).to_le_bytes());
        v.extend_from_slice(&self.id(s));
        v.extend_from_slice(&p.at.to_le_bytes());
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&entries);
        v
    }

    fn idx1(&self, p: &Part) -> Vec<u8> {
        let n = p.chunks.len();
        let mut v = Vec::with_capacity(8 + n * 16);
        v.extend_from_slice(b"idx1");
        v.extend_from_slice(&((n * 16) as u32).to_le_bytes());
        self.walk_part(p, |k, o| {
            v.extend_from_slice(&self.id(k.stream));
            v.extend_from_slice(&(if k.key { AVIIF_KEYFRAME } else { 0 }).to_le_bytes());
            v.extend_from_slice(&((o - p.movi) as u32).to_le_bytes());
            v.extend_from_slice(&k.size.to_le_bytes());
        });
        v
    }

    /// Write the new file.
    pub(crate) fn write_to(
        &self,
        broken: &dyn BlockSource,
        out: &mut dyn Write,
        progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> io::Result<u64> {
        let total = self.len();
        let mut done = 0u64;
        let mut buf = vec![0u8; 1 << 20];
        for (pi, p) in self.parts.iter().enumerate() {
            let first = pi == 0;
            let mut head = Vec::new();
            head.extend_from_slice(b"RIFF");
            head.extend_from_slice(&((p.len - 8) as u32).to_le_bytes());
            head.extend_from_slice(if first { b"AVI " } else { b"AVIX" });
            if first {
                head.extend_from_slice(&self.hdrl);
            }
            let chunks_end = self.walk_part(p, |_, _| {});
            let ix_len: u64 = p.ix.iter().flatten().map(|x| u64::from(x.1)).sum();
            head.extend_from_slice(b"LIST");
            head.extend_from_slice(&((chunks_end - p.movi + ix_len) as u32).to_le_bytes());
            head.extend_from_slice(b"movi");
            out.write_all(&head)?;
            done += head.len() as u64;
            for k in &self.kept[p.chunks.clone()] {
                if progress(done, total).is_break() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                let mut h = self.id(k.stream).to_vec();
                h.extend_from_slice(&k.size.to_le_bytes());
                out.write_all(&h)?;
                let mut pos = k.at;
                let end = k.at + u64::from(k.size);
                while pos < end {
                    let n = (end - pos).min(buf.len() as u64) as usize;
                    broken.read_at(pos, &mut buf[..n]).map_err(io::Error::other)?;
                    out.write_all(&buf[..n])?;
                    pos += n as u64;
                }
                if k.size & 1 == 1 {
                    out.write_all(&[0])?;
                }
                done += chunk_len(k.size);
            }
            for s in 0..self.ids.len() {
                if p.ix[s].is_some() {
                    let ix = self.ix(p, s as u8);
                    out.write_all(&ix)?;
                    done += ix.len() as u64;
                }
            }
            if first {
                let idx = self.idx1(p);
                out.write_all(&idx)?;
                done += idx.len() as u64;
            }
        }
        let _ = progress(done, total);
        Ok(done)
    }
}

/// The new header: the reference's, for the kept streams, with counts
/// and (OpenDML) super indexes filled in. `entries` is the number of
/// super index entries each stream gets.
fn hdrl(p: &Profile, keep: &[usize], plan: &Plan, entries: usize, totals: &[(u32, u64, u32)]) -> Vec<u8> {
    fn chunk(v: &mut Vec<u8>, id: &[u8], body: &[u8]) {
        v.extend_from_slice(id);
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
    }
    let first = plan.parts.first();
    let video_new = keep.iter().position(|&s| s == p.video).unwrap_or(0);
    let count_in_first = |s: usize| {
        first.map_or(0, |f| plan.kept[f.chunks.clone()].iter().filter(|k| usize::from(k.stream) == s).count())
    };
    let max_chunk = totals.iter().map(|t| t.2).max().unwrap_or(0);
    let mut avih = p.header.avih.clone();
    let flags = le32(&avih, 12).unwrap_or(0) | AVIF_HASINDEX;
    avih[12..16].copy_from_slice(&flags.to_le_bytes());
    let frames = if plan.odml { count_in_first(video_new) as u32 } else { totals[video_new].0 };
    avih[16..20].copy_from_slice(&frames.to_le_bytes());
    avih[24..28].copy_from_slice(&(keep.len() as u32).to_le_bytes());
    avih[28..32].copy_from_slice(&max_chunk.saturating_add(8).to_le_bytes());
    let mut body = b"hdrl".to_vec();
    chunk(&mut body, b"avih", &avih);
    for (n, &s) in keep.iter().enumerate() {
        let src = &p.header.streams[s];
        let (chunks, bytes, max) = totals[n];
        let mut strh = src.strh.clone();
        let length = match src.sample_size() {
            0 => chunks,
            k => u32::try_from(bytes / u64::from(k)).unwrap_or(u32::MAX),
        };
        strh[32..36].copy_from_slice(&length.to_le_bytes());
        strh[36..40].copy_from_slice(&max.to_le_bytes());
        let mut strl = b"strl".to_vec();
        chunk(&mut strl, b"strh", &strh);
        chunk(&mut strl, b"strf", &src.strf);
        for (id, b) in &src.extra {
            chunk(&mut strl, id, b);
        }
        if plan.odml {
            let mut x = Vec::new();
            x.extend_from_slice(&4u16.to_le_bytes());
            x.push(0);
            x.push(0); // an index of indexes
            let used: Vec<_> = plan.parts.iter().filter_map(|pt| pt.ix[n]).collect();
            x.extend_from_slice(&(used.len() as u32).to_le_bytes());
            x.extend_from_slice(&plan.id(n as u8));
            x.extend_from_slice(&[0; 12]);
            for i in 0..entries {
                let (o, sz, d) = used.get(i).copied().unwrap_or_default();
                x.extend_from_slice(&o.to_le_bytes());
                x.extend_from_slice(&sz.to_le_bytes());
                x.extend_from_slice(&d.to_le_bytes());
            }
            chunk(&mut strl, b"indx", &x);
        }
        chunk(&mut body, b"LIST", &strl);
    }
    if plan.odml {
        let mut dmlh = totals[video_new].0.to_le_bytes().to_vec();
        dmlh.resize(248, 0);
        let mut odml = b"odml".to_vec();
        chunk(&mut odml, b"dmlh", &dmlh);
        chunk(&mut body, b"LIST", &odml);
    }
    let mut out = Vec::new();
    chunk(&mut out, b"LIST", &body);
    out
}

/// Rebuild a Motion JPEG AVI.
pub(crate) fn rebuild(
    rr: &Reader<'_>,
    br: &Reader<'_>,
    riff_max: u64,
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<(Plan, Report), RebuildError> {
    let profile = learn(rr)?;
    if !is_avi(br) {
        return Err(RebuildError::BrokenNotMovie);
    }
    let bh = header(br).ok_or(RebuildError::BrokenNotMovie)?;
    if !same_streams(&profile.header, &bh) {
        return Err(RebuildError::Mismatch);
    }
    // The streams kept, renumbered in order.
    let keep: Vec<usize> =
        (0..profile.kinds.len()).filter(|&s| !matches!(profile.kinds[s], Kind::Skip { .. })).collect();
    let mut renum = vec![None; profile.kinds.len()];
    for (n, &s) in keep.iter().enumerate() {
        renum[s] = Some(n as u8);
    }
    let walked = walk(br, &profile, &renum, bh.movi, progress)?;
    if !walked.kept.iter().any(|k| renum[profile.video] == Some(k.stream) && k.size > 0) {
        return Err(match walked.stop {
            Stop::Mismatch { .. } => RebuildError::Mismatch,
            _ => RebuildError::NothingFound,
        });
    }
    let ids: Vec<[u8; 2]> = keep.iter().map(|&s| if s == profile.video { *b"dc" } else { *b"wb" }).collect();
    let sample_size: Vec<u32> = keep.iter().map(|&s| profile.header.streams[s].sample_size()).collect();
    let mut totals = vec![(0u32, 0u64, 0u32); keep.len()];
    for k in &walked.kept {
        let t = &mut totals[usize::from(k.stream)];
        t.0 += 1;
        t.1 += u64::from(k.size);
        t.2 = t.2.max(k.size);
    }
    // AVI 1.0 when it all fits in one part, else OpenDML; the header's
    // size depends on how many parts there are, so try until it agrees.
    let mut plan = Plan { hdrl: Vec::new(), parts: Vec::new(), kept: walked.kept, ids, sample_size, odml: false };
    let mut entries = 0usize;
    let mut tries = 0;
    loop {
        tries += 1;
        if tries > 64 {
            return Err(RebuildError::TooBig);
        }
        let hdrl_len = hdrl(&profile, &keep, &plan, entries, &totals).len() as u64;
        match Plan::layout(&plan.kept, keep.len(), plan.odml, hdrl_len, riff_max) {
            Some(parts) => {
                let n = parts.len();
                plan.parts = parts;
                if plan.odml {
                    plan.place_indexes();
                    if n > entries {
                        entries = n;
                        continue;
                    }
                }
                break;
            }
            None if !plan.odml => {
                plan.odml = true;
                entries = 1;
            }
            None => return Err(RebuildError::TooBig),
        }
    }
    plan.hdrl = hdrl(&profile, &keep, &plan, entries, &totals);

    let video_new = renum[profile.video].unwrap_or(0);
    let pictures = u64::from(totals[usize::from(video_new)].0);
    let keyframes = plan.kept.iter().filter(|k| k.stream == video_new && k.key).count() as u64;
    let (scale, rate) = profile.header.streams[profile.video].scale_rate();
    let kept_ms = if rate == 0 {
        0
    } else {
        u64::try_from(u128::from(pictures) * u128::from(scale) * 1000 / u128::from(rate)).unwrap_or(u64::MAX)
    };
    let movi_data = bh.movi + 4;
    let media_bytes = br.len().saturating_sub(movi_data);
    let kept_bytes = walked.end.saturating_sub(movi_data);
    let total_ms = if walked.stop == Stop::End || kept_bytes == 0 {
        kept_ms
    } else {
        u64::try_from(u128::from(kept_ms) * u128::from(media_bytes.max(kept_bytes)) / u128::from(kept_bytes))
            .unwrap_or(u64::MAX)
    };
    let mut sound_tracks = Vec::new();
    let mut left_out = Vec::new();
    for (s, k) in profile.kinds.iter().enumerate() {
        match k {
            Kind::Pcm { .. } => sound_tracks.push(SoundKind::Pcm),
            Kind::Adpcm { .. } => sound_tracks.push(SoundKind::Adpcm),
            Kind::Skip { sound: true } => sound_tracks.push(SoundKind::LeftOut),
            Kind::Skip { sound: false } => {
                left_out.push(String::from_utf8_lossy(&profile.header.streams[s].kind()).trim().to_string());
            }
            Kind::Video { .. } => {}
        }
    }
    let sound = match sound_tracks.iter().find(|k| **k != SoundKind::LeftOut) {
        Some(k) => *k,
        None if !sound_tracks.is_empty() => SoundKind::LeftOut,
        None => SoundKind::None,
    };
    let sound_frames = plan.kept.iter().filter(|k| k.stream != video_new).count() as u64;
    let report = Report {
        video: VideoCodec::Mjpeg,
        sound,
        sound_tracks,
        timing: Timing::Reference,
        left_out,
        pictures,
        keyframes,
        sound_frames,
        kept_ms,
        total_ms: total_ms.max(kept_ms),
        kept_bytes,
        media_bytes,
        stop: walked.stop,
        len: plan.len(),
    };
    Ok((plan, report))
}

/// Every sample an AVI's index points at, as byte ranges of the file:
/// for checking a rebuilt AVI against what it was rebuilt from.
pub(crate) fn sample_ranges(r: &Reader<'_>) -> Option<Vec<Range<u64>>> {
    let h = header(r)?;
    let idx = index(r, &h)?;
    Some(idx.into_iter().flatten().map(|s| s.at..s.at + u64::from(s.size)).collect())
}
