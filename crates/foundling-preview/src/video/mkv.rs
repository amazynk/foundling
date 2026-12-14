//! Matroska and WebM: Info (length, title), Tracks (codec, picture size),
//! Attachments (cover art), and the first frame of a Motion-JPEG track.
//!
//! Elements are read header by header; only small ones are read whole.
//! Elements of unknown size (live WebM recordings) run to the end of
//! their parent.

use super::VideoFacts;
use crate::ctx::{Ctx, MAX_DEPTH};
use crate::{PictureSource, Preview, Thumb};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const INFO: u32 = 0x1549_A966;
const TRACKS: u32 = 0x1654_AE6B;
const ATTACHMENTS: u32 = 0x1941_A469;
const CLUSTER: u32 = 0x1F43_B675;

/// Largest element read whole (Info, a TrackEntry, a Seek).
const SMALL: u64 = 256 << 10;

#[derive(Debug, Clone, Copy)]
struct El {
    id: u32,
    data: u64,
    /// The end of the payload (the parent's end for unknown sizes).
    end: u64,
    unknown: bool,
}

fn vint(d: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize, bool)> {
    let first = *d.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = if keep_marker { u64::from(first) } else { u64::from(first) & (0xFF >> len) };
    for i in 1..len {
        v = (v << 8) | u64::from(*d.get(at + i)?);
    }
    let all_ones = !keep_marker && v == (1u64 << (7 * len)) - 1;
    Some((v, len, all_ones))
}

/// An element header in a byte slice: (id, size or None, header length).
fn header_in(d: &[u8], at: usize) -> Option<(u32, Option<u64>, usize)> {
    let (id, il, _) = vint(d, at, true)?;
    if il > 4 {
        return None;
    }
    let (size, sl, unknown) = vint(d, at + il, false)?;
    Some((id as u32, (!unknown).then_some(size), il + sl))
}

fn read_el(ctx: &Ctx<'_>, off: u64, limit: u64) -> Option<El> {
    if off >= limit {
        return None;
    }
    let n = (limit - off).min(12) as usize;
    let h = ctx.bytes(off, n)?;
    let (id, size, hl) = header_in(&h, 0)?;
    let data = off + hl as u64;
    if data > limit {
        return None;
    }
    let (end, unknown) = match size {
        Some(s) => (data.saturating_add(s).min(limit), false),
        None => (limit, true),
    };
    Some(El { id, data, end, unknown })
}

/// Child elements of `[from, end)`. An unknown-size child ends the list
/// after it (it runs to the parent's end).
fn children(ctx: &Ctx<'_>, from: u64, end: u64, max: usize) -> Vec<El> {
    let mut out = Vec::new();
    let mut off = from;
    while out.len() < max && ctx.step() {
        let Some(e) = read_el(ctx, off, end) else { break };
        out.push(e);
        if e.unknown || e.end <= off {
            break;
        }
        off = e.end;
    }
    out
}

/// Elements of a small, fully read payload.
fn parse_small(d: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while out.len() < 512 {
        let Some((id, size, hl)) = header_in(d, at) else { break };
        let start = at + hl;
        let end = match size {
            Some(s) => start.saturating_add(usize::try_from(s).unwrap_or(usize::MAX)).min(d.len()),
            None => d.len(),
        };
        let Some(body) = d.get(start..end) else { break };
        out.push((id, body));
        if end <= at {
            break;
        }
        at = end;
    }
    out
}

fn uint(d: &[u8]) -> Option<u64> {
    (!d.is_empty() && d.len() <= 8).then(|| d.iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)))
}

fn float(d: &[u8]) -> Option<f64> {
    match d.len() {
        4 => Some(f64::from(f32::from_be_bytes(d.try_into().ok()?))),
        8 => Some(f64::from_be_bytes(d.try_into().ok()?)),
        _ => None,
    }
}

fn small(ctx: &Ctx<'_>, e: &El) -> Option<Vec<u8>> {
    let len = e.end - e.data;
    if len > SMALL {
        return None;
    }
    ctx.bytes(e.data, len as usize)
}

#[derive(Debug, Default)]
struct Movie {
    scale: Option<u64>,
    duration: Option<f64>,
    title: Option<String>,
    video_track: Option<u64>,
    codec: Option<String>,
    size: Option<(u64, u64)>,
    /// (offset, len, is cover) of attached pictures.
    pictures: Vec<(u64, u64, bool)>,
    seen: Vec<u32>,
}

pub(crate) fn preview(ctx: &Ctx<'_>) -> Option<Preview> {
    let size = ctx.size();
    let ebml = read_el(ctx, 0, size)?;
    let seg = children(ctx, ebml.end, size, 16).into_iter().find(|e| e.id == SEGMENT)?;
    let mut m = Movie::default();
    let mut seeks: Vec<(u32, u64)> = Vec::new();
    let mut first_cluster = None;
    for e in children(ctx, seg.data, seg.end, 256) {
        match e.id {
            SEEK_HEAD => seek_head(ctx, &e, seg.data, &mut seeks),
            CLUSTER => {
                first_cluster = Some(e);
                break;
            }
            _ => element(ctx, &e, &mut m),
        }
    }
    // Info, Tracks or Attachments after the clusters: where the SeekHead says.
    for (id, pos) in seeks.into_iter().take(16) {
        if matches!(id, INFO | TRACKS | ATTACHMENTS)
            && !m.seen.contains(&id)
            && let Some(e) = read_el(ctx, pos, seg.end)
            && e.id == id
        {
            element(ctx, &e, &mut m);
        }
    }

    let mut pic: Option<(Thumb, PictureSource)> = None;
    m.pictures.sort_by_key(|p| !p.2);
    for &(off, len, _) in m.pictures.iter().take(4) {
        if let Some(t) = ctx.picture(off, len) {
            pic = Some((t, PictureSource::Embedded));
            break;
        }
    }
    if pic.is_none()
        && m.codec.as_deref() == Some("Motion JPEG")
        && let (Some(c), Some(track)) = (first_cluster, m.video_track)
    {
        pic = first_frame(ctx, &c, track).map(|t| (t, PictureSource::VideoFrame));
    }
    let scale = m.scale.unwrap_or(1_000_000) as f64;
    let v = VideoFacts {
        length: m.duration.map(|d| d * scale / 1e9),
        size: m.size,
        codec: m.codec.clone(),
        title: m.title.clone(),
    };
    Some(super::finish(ctx, &v, pic))
}

fn seek_head(ctx: &Ctx<'_>, e: &El, seg_data: u64, seeks: &mut Vec<(u32, u64)>) {
    let Some(d) = small(ctx, e) else { return };
    for (id, body) in parse_small(&d) {
        if id != 0x4DBB {
            continue;
        }
        let mut sid = None;
        let mut pos = None;
        for (cid, cb) in parse_small(body) {
            match cid {
                0x53AB => sid = uint(cb).map(|v| v as u32),
                0x53AC => pos = uint(cb),
                _ => {}
            }
        }
        if let (Some(i), Some(p)) = (sid, pos)
            && seeks.len() < 64
        {
            seeks.push((i, seg_data.saturating_add(p)));
        }
    }
}

fn element(ctx: &Ctx<'_>, e: &El, m: &mut Movie) {
    match e.id {
        INFO => {
            m.seen.push(INFO);
            let Some(d) = small(ctx, e) else { return };
            for (id, b) in parse_small(&d) {
                match id {
                    0x2A_D7B1 => m.scale = uint(b).filter(|&s| s > 0),
                    0x4489 => m.duration = float(b).filter(|d| d.is_finite() && *d > 0.0),
                    0x7BA9 => m.title = Some(String::from_utf8_lossy(b).into_owned()),
                    _ => {}
                }
            }
        }
        TRACKS => {
            m.seen.push(TRACKS);
            for t in children(ctx, e.data, e.end, 64) {
                if t.id == 0xAE
                    && m.video_track.is_none()
                    && let Some(d) = small(ctx, &t)
                {
                    track(&d, m);
                }
            }
        }
        ATTACHMENTS => {
            m.seen.push(ATTACHMENTS);
            for a in children(ctx, e.data, e.end, 64) {
                if a.id == 0x61A7 {
                    attached_file(ctx, &a, m);
                }
            }
        }
        _ => {}
    }
}

fn track(d: &[u8], m: &mut Movie) {
    let mut number = None;
    let mut kind = None;
    let mut codec = None;
    let mut size = (None, None);
    for (id, b) in parse_small(d) {
        match id {
            0xD7 => number = uint(b),
            0x83 => kind = uint(b),
            0x86 => codec = Some(String::from_utf8_lossy(b).trim_end_matches('\0').to_string()),
            0xE0 => {
                for (vid, vb) in parse_small(b) {
                    match vid {
                        0xB0 => size.0 = uint(vb),
                        0xBA => size.1 = uint(vb),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if kind != Some(1) {
        return;
    }
    m.video_track = number.or(Some(1));
    m.codec = codec.as_deref().map(codec_name);
    if let (Some(w), Some(h)) = size
        && w > 0
        && h > 0
    {
        m.size = Some((w, h));
    }
}

fn codec_name(id: &str) -> String {
    match id {
        "V_MPEG4/ISO/AVC" => "H.264",
        "V_MPEGH/ISO/HEVC" => "H.265 (HEVC)",
        "V_VP8" => "VP8",
        "V_VP9" => "VP9",
        "V_AV1" => "AV1",
        "V_MJPEG" => "Motion JPEG",
        "V_MPEG1" => "MPEG-1",
        "V_MPEG2" => "MPEG-2",
        "V_THEORA" => "Theora",
        "V_PRORES" => "ProRes",
        s if s.starts_with("V_MPEG4/") => "MPEG-4",
        s if s.starts_with("V_REAL/") => "RealVideo",
        s => return s.strip_prefix("V_").unwrap_or(s).chars().take(32).collect(),
    }
    .to_string()
}

fn attached_file(ctx: &Ctx<'_>, a: &El, m: &mut Movie) {
    let mut name = String::new();
    let mut mime = String::new();
    let mut data = None;
    for c in children(ctx, a.data, a.end, 16) {
        match c.id {
            0x466E | 0x4660 => {
                if let Some(d) = small(ctx, &c) {
                    let s = String::from_utf8_lossy(&d).to_ascii_lowercase();
                    if c.id == 0x466E { name = s } else { mime = s }
                }
            }
            0x465C => data = Some((c.data, c.end - c.data)),
            _ => {}
        }
    }
    let picture = mime == "image/jpeg" || mime == "image/png" || name.starts_with("cover.");
    if picture
        && let Some((off, len)) = data
        && m.pictures.len() < 16
    {
        m.pictures.push((off, len, name.starts_with("cover")));
    }
}

/// The first frame of `track` in a cluster (SimpleBlock or Block).
fn first_frame(ctx: &Ctx<'_>, cluster: &El, track: u64) -> Option<Thumb> {
    let mut els = children(ctx, cluster.data, cluster.end, 512);
    let mut depth = 0;
    let mut tries = 0;
    while depth < MAX_DEPTH {
        let group = els.iter().find(|e| e.id == 0xA0).copied();
        for e in &els {
            if e.id != 0xA3 && e.id != 0xA1 {
                continue;
            }
            let h = ctx.bytes(e.data, (e.end - e.data).min(12) as usize)?;
            let (num, nl, _) = vint(&h, 0, false)?;
            let lacing = h.get(nl + 2).map_or(0, |f| f & 0x06);
            if num != track || lacing != 0 {
                continue;
            }
            let start = e.data + nl as u64 + 3;
            tries += 1;
            if let Some(t) = ctx.picture(start, e.end.saturating_sub(start)) {
                return Some(t);
            }
            if tries >= 3 {
                return None;
            }
        }
        // A BlockGroup holds its Block one level down.
        let g = group?;
        els = children(ctx, g.data, g.end, 16);
        depth += 1;
    }
    None
}
