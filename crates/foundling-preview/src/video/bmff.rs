//! ISO-BMFF and QuickTime: MP4, MOV, M4V, 3GP, M4A, and Canon CR3.
//!
//! Only box headers are read on the way to `moov` (which is often at the
//! end, after gigabytes of `mdat`), then the few boxes that matter.

use super::{VideoFacts, fourcc_name, is_mjpeg};
use crate::ctx::{Ctx, MAX_DEPTH, PICTURE_MAX, be16, be32, be64, fact, find, length, with_picture};
use crate::{PictureSource, Preview, Thumb};

/// Top-level box types an old QuickTime movie may start with.
const FIRST: [&[u8; 4]; 7] = [b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip", b"pnot"];

pub(crate) fn is_bmff(h: &[u8]) -> bool {
    let Some(ty) = h.get(4..8) else { return false };
    if ty == b"ftyp" {
        // Still images in a BMFF wrapper (HEIC, AVIF) aren't movies.
        let brand = h.get(8..12).unwrap_or(&[]);
        return !matches!(
            brand,
            b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif"
        );
    }
    if !FIRST.iter().any(|f| f.as_slice() == ty) {
        return false;
    }
    let size = be32(h, 0).unwrap_or(0) as usize;
    if ty == b"moov" || ty == b"mdat" {
        return size >= 8 || size == 1;
    }
    // A padding box: the next one must be a known type too.
    size >= 8 && h.get(size + 4..size + 8).is_some_and(|t| FIRST.iter().any(|f| f.as_slice() == t))
}

#[derive(Debug, Clone, Copy)]
struct Bx {
    ty: [u8; 4],
    data: u64,
    end: u64,
}

fn read_box(ctx: &Ctx<'_>, off: u64, limit: u64) -> Option<Bx> {
    if off.checked_add(8)? > limit {
        return None;
    }
    let h = ctx.bytes(off, 8)?;
    let size = u64::from(be32(&h, 0)?);
    let ty: [u8; 4] = h[4..8].try_into().ok()?;
    let (mut data, end) = match size {
        0 => (off + 8, limit),
        1 => {
            let l = be64(&ctx.bytes(off + 8, 8)?, 0)?;
            if l < 16 {
                return None;
            }
            (off + 16, off.saturating_add(l))
        }
        s if s < 8 => return None,
        s => (off + 8, off + s),
    };
    let end = end.min(limit);
    if &ty == b"uuid" {
        data += 16;
    }
    (data <= end).then_some(Bx { ty, data, end })
}

/// The child boxes of `[data, end)`, in order.
fn children(ctx: &Ctx<'_>, data: u64, end: u64) -> Vec<Bx> {
    let mut out = Vec::new();
    let mut off = data;
    while out.len() < 1000 && ctx.step() {
        let Some(b) = read_box(ctx, off, end) else { break };
        out.push(b);
        if b.end <= off {
            break;
        }
        off = b.end;
    }
    out
}

fn child(ctx: &Ctx<'_>, b: &Bx, ty: &[u8; 4]) -> Option<Bx> {
    children(ctx, b.data, b.end).into_iter().find(|c| &c.ty == ty)
}

#[derive(Debug, Default)]
struct Track {
    handler: Option<[u8; 4]>,
    tkhd_size: Option<(u64, u64)>,
    fourcc: Option<[u8; 4]>,
    entry_size: Option<(u64, u64)>,
    first_chunk: Option<u64>,
    first_sample: Option<u64>,
}

impl Track {
    fn is_video(&self) -> bool {
        self.handler == Some(*b"vide") || self.fourcc.is_some_and(|f| fourcc_name(&f).is_some() && is_video_cc(&f))
    }
}

fn is_video_cc(f: &[u8; 4]) -> bool {
    matches!(
        f,
        b"avc1"
            | b"avc3"
            | b"hvc1"
            | b"hev1"
            | b"mp4v"
            | b"jpeg"
            | b"mjpa"
            | b"mjpb"
            | b"ap4h"
            | b"apch"
            | b"apcn"
            | b"apcs"
            | b"apco"
            | b"vp09"
            | b"av01"
            | b"s263"
    )
}

#[derive(Debug, Default)]
struct Movie {
    duration: Option<f64>,
    tracks: Vec<Track>,
    /// Cover art (`covr/data` payload), as (offset, len).
    cover: Option<(u64, u64)>,
    /// Boxes that may hold a camera's JPEG thumbnail.
    thumbs: Vec<(u64, u64)>,
    title: Option<String>,
    artist: Option<String>,
}

pub(crate) fn preview(ctx: &Ctx<'_>, head: &[u8]) -> Option<Preview> {
    let brand: [u8; 4] = if head.get(4..8) == Some(b"ftyp") { head.get(8..12)?.try_into().ok()? } else { *b"qt  " };
    let mut m = Movie::default();
    let mut moov = None;
    for b in children(ctx, 0, ctx.size()) {
        match &b.ty {
            b"moov" if moov.is_none() => moov = Some(b),
            b"uuid" if m.thumbs.len() < 8 => m.thumbs.push((b.data, b.end - b.data)),
            _ => {}
        }
    }
    if let Some(moov) = moov {
        parse_moov(ctx, &moov, &mut m, 0);
    }

    let photo = &brand == b"crx ";
    let video = m.tracks.iter().find(|t| t.is_video());
    let audio = video.is_none()
        && (m.tracks.iter().any(|t| t.handler == Some(*b"soun"))
            || matches!(&brand, b"M4A " | b"M4B " | b"M4P " | b"F4A "));

    // The picture: cover art, a camera thumbnail, a Motion-JPEG frame.
    let mut pic: Option<(Thumb, PictureSource)> = None;
    if let Some((off, len)) = m.cover {
        pic = ctx.picture(off, len).map(|t| (t, PictureSource::Embedded));
    }
    if pic.is_none() {
        let src = if photo { PictureSource::Image } else { PictureSource::Embedded };
        pic = m.thumbs.iter().take(8).find_map(|&(off, len)| embedded_jpeg(ctx, off, len)).map(|t| (t, src));
    }
    if pic.is_none()
        && let Some(v) = video
        && v.fourcc.is_some_and(|f| is_mjpeg(&f))
        && let (Some(off), Some(len)) = (v.first_chunk, v.first_sample)
        && len <= PICTURE_MAX
    {
        pic = ctx.picture(off, len).map(|t| (t, PictureSource::VideoFrame));
    }

    if photo || audio {
        if !photo && moov.is_none() && pic.is_none() {
            return None;
        }
        let mut p = Preview::default();
        if audio {
            if let Some(l) = m.duration.and_then(length) {
                fact(&mut p, "Length", &l);
            }
            if let Some(t) = &m.title {
                fact(&mut p, "Title", t);
            }
            if let Some(a) = &m.artist {
                fact(&mut p, "Artist", a);
            }
        }
        if let Some((t, s)) = pic {
            with_picture(&mut p, Some(t), s);
        }
        if p.thumb.is_none() && p.facts.is_empty() {
            return None;
        }
        return Some(ctx.finish(p));
    }

    let mut v = VideoFacts { length: m.duration, title: m.title.clone(), ..VideoFacts::default() };
    if let Some(t) = video {
        v.size = t.tkhd_size.or(t.entry_size);
        v.codec = t.fourcc.and_then(|f| fourcc_name(&f));
    }
    Some(super::finish(ctx, &v, pic))
}

fn parse_moov(ctx: &Ctx<'_>, moov: &Bx, m: &mut Movie, depth: usize) {
    for b in children(ctx, moov.data, moov.end) {
        match &b.ty {
            b"mvhd" => m.duration = mvhd(ctx, &b),
            b"trak" if m.tracks.len() < 64 => {
                let mut t = Track::default();
                parse_trak(ctx, &b, &mut t, 0);
                m.tracks.push(t);
            }
            b"udta" => parse_udta(ctx, &b, m, depth),
            b"meta" => parse_meta(ctx, &b, m),
            b"uuid" if m.thumbs.len() < 8 => m.thumbs.push((b.data, b.end - b.data)),
            _ => {}
        }
    }
}

fn mvhd(ctx: &Ctx<'_>, b: &Bx) -> Option<f64> {
    let d = ctx.bytes(b.data, (b.end - b.data).min(32) as usize)?;
    let (scale, dur) = if d.first() == Some(&1) {
        (be32(&d, 20)?, be64(&d, 24)?)
    } else {
        let dur = be32(&d, 16)?;
        (be32(&d, 12)?, if dur == u32::MAX { 0 } else { u64::from(dur) })
    };
    (scale > 0 && dur > 0 && dur != u64::MAX).then(|| dur as f64 / f64::from(scale))
}

fn parse_trak(ctx: &Ctx<'_>, b: &Bx, t: &mut Track, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for c in children(ctx, b.data, b.end) {
        match &c.ty {
            b"tkhd" => {
                if let Some(d) = ctx.bytes(c.data, (c.end - c.data).min(96) as usize) {
                    let at = if d.first() == Some(&1) { 88 } else { 76 };
                    if let (Some(w), Some(h)) = (be32(&d, at), be32(&d, at + 4)) {
                        let (w, h) = (u64::from(w >> 16), u64::from(h >> 16));
                        if w > 0 && h > 0 {
                            t.tkhd_size = Some((w, h));
                        }
                    }
                }
            }
            b"mdia" | b"minf" | b"stbl" => parse_trak(ctx, &c, t, depth + 1),
            b"hdlr" => {
                if let Some(d) = ctx.bytes(c.data, (c.end - c.data).min(12) as usize) {
                    t.handler = d.get(8..12).and_then(|h| h.try_into().ok());
                }
            }
            b"stsd" => {
                if let Some(d) = ctx.bytes(c.data, (c.end - c.data).min(48) as usize) {
                    t.fourcc = d.get(12..16).and_then(|h| h.try_into().ok());
                    if let (Some(w), Some(h)) = (be16(&d, 40), be16(&d, 42))
                        && w > 0
                        && h > 0
                    {
                        t.entry_size = Some((u64::from(w), u64::from(h)));
                    }
                }
            }
            b"stco" | b"co64" => {
                let wide = &c.ty == b"co64";
                let n = if wide { 8 } else { 4 };
                if let Some(d) = ctx.bytes(c.data, (c.end - c.data).min(8 + n) as usize)
                    && be32(&d, 4).is_some_and(|k| k > 0)
                {
                    t.first_chunk = if wide { be64(&d, 8) } else { be32(&d, 8).map(u64::from) };
                }
            }
            b"stsz" => {
                if let Some(d) = ctx.bytes(c.data, (c.end - c.data).min(16) as usize) {
                    let uniform = be32(&d, 4).unwrap_or(0);
                    let count = be32(&d, 8).unwrap_or(0);
                    t.first_sample = match (uniform, count) {
                        (_, 0) => None,
                        (0, _) => be32(&d, 12).map(u64::from),
                        (u, _) => Some(u64::from(u)),
                    };
                }
            }
            _ => {}
        }
    }
}

fn parse_udta(ctx: &Ctx<'_>, b: &Bx, m: &mut Movie, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for c in children(ctx, b.data, b.end) {
        match &c.ty {
            b"meta" => parse_meta(ctx, &c, m),
            b"CNTH" | b"THMB" | b"uuid" if m.thumbs.len() < 8 => m.thumbs.push((c.data, c.end - c.data)),
            _ => {}
        }
    }
}

fn parse_meta(ctx: &Ctx<'_>, b: &Bx, m: &mut Movie) {
    // MP4's `meta` is a full box (4 bytes of version and flags); QuickTime's isn't.
    let mut data = b.data;
    if let Some(h) = ctx.bytes(b.data, 8)
        && h[4..] != *b"hdlr"
        && h[..4] == [0, 0, 0, 0]
    {
        data += 4;
    }
    let Some(ilst) = children(ctx, data, b.end).into_iter().find(|c| &c.ty == b"ilst") else { return };
    for item in children(ctx, ilst.data, ilst.end) {
        let Some(d) = child(ctx, &item, b"data") else { continue };
        // `data`: type, locale, then the value.
        let (off, len) = (d.data + 8, d.end.saturating_sub(d.data + 8));
        match &item.ty {
            b"covr" if m.cover.is_none() && len > 0 => m.cover = Some((off, len)),
            b"\xA9nam" | b"\xA9ART" if len > 0 && len < 1024 => {
                let s = ctx.bytes(off, len as usize).map(|v| String::from_utf8_lossy(&v).into_owned());
                if &item.ty == b"\xA9nam" {
                    m.title = m.title.take().or(s);
                } else {
                    m.artist = m.artist.take().or(s);
                }
            }
            _ => {}
        }
    }
}

/// A JPEG somewhere inside `len` bytes at `off` (Canon keeps its movie
/// thumbnails in `uuid` and `CNTH` boxes).
fn embedded_jpeg(ctx: &Ctx<'_>, off: u64, len: u64) -> Option<Thumb> {
    let len = len.min(4 << 20) as usize;
    let d = ctx.head(off, len);
    let mut from = 0;
    for _ in 0..16 {
        let at = find(&d, &[0xFF, 0xD8, 0xFF], from)?;
        if let Some(t) = ctx.picture_from(&d[at..], None) {
            return Some(t);
        }
        from = at + 3;
    }
    None
}
