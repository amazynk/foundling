//! AVI: the main header (length, picture size), the video stream's codec,
//! and the first frame when it is Motion JPEG.

use super::{VideoFacts, fourcc_name, is_mjpeg};
use crate::ctx::{Ctx, le32};
use crate::{PictureSource, Preview};

#[derive(Debug, Clone, Copy)]
struct Chunk {
    id: [u8; 4],
    data: u64,
    end: u64,
}

/// The chunks of `[from, end)` (RIFF chunks are padded to even sizes).
fn chunks(ctx: &Ctx<'_>, from: u64, end: u64, max: usize) -> Vec<Chunk> {
    let mut out = Vec::new();
    let mut off = from;
    while out.len() < max && off + 8 <= end && ctx.step() {
        let Some(h) = ctx.bytes(off, 8) else { break };
        let Some(len) = le32(&h, 4) else { break };
        let id: [u8; 4] = [h[0], h[1], h[2], h[3]];
        let data = off + 8;
        let cend = data.saturating_add(u64::from(len)).min(end);
        out.push(Chunk { id, data, end: cend });
        off = data.saturating_add(u64::from(len) + u64::from(len & 1));
    }
    out
}

fn list_type(ctx: &Ctx<'_>, c: &Chunk) -> Option<[u8; 4]> {
    if &c.id != b"LIST" {
        return None;
    }
    ctx.bytes(c.data, 4)?.try_into().ok()
}

#[derive(Debug, Default)]
struct Stream {
    video: bool,
    handler: Option<[u8; 4]>,
    compression: Option<[u8; 4]>,
    size: Option<(u64, u64)>,
}

pub(crate) fn preview(ctx: &Ctx<'_>) -> Option<Preview> {
    let h = ctx.bytes(0, 12)?;
    let riff_end = 8u64.saturating_add(u64::from(le32(&h, 4)?)).min(ctx.size());
    let riff_end = if riff_end <= 12 { ctx.size() } else { riff_end };
    let mut v = VideoFacts::default();
    let mut streams: Vec<Stream> = Vec::new();
    let mut movi = None;
    for c in chunks(ctx, 12, riff_end, 64) {
        match list_type(ctx, &c).as_ref() {
            Some(b"hdrl") => hdrl(ctx, &c, &mut v, &mut streams),
            Some(b"movi") => {
                movi = Some(c);
                break;
            }
            _ => {}
        }
    }
    let vid = streams.iter().position(|s| s.video);
    let mut pic = None;
    if let Some(i) = vid {
        let s = &streams[i];
        let cc = s.compression.filter(|c| c != &[0; 4]).or(s.handler);
        v.codec = s.compression.and_then(|c| fourcc_name(&c)).or_else(|| s.handler.and_then(|h| fourcc_name(&h)));
        if v.size.is_none() {
            v.size = s.size;
        }
        let mjpeg = cc.is_some_and(|c| is_mjpeg(&c)) || s.handler.is_some_and(|c| is_mjpeg(&c));
        if mjpeg && let Some(m) = movi {
            pic = first_frame(ctx, &m, i).map(|t| (t, PictureSource::VideoFrame));
        }
    }
    Some(super::finish(ctx, &v, pic))
}

fn hdrl(ctx: &Ctx<'_>, list: &Chunk, v: &mut VideoFacts, streams: &mut Vec<Stream>) {
    for c in chunks(ctx, list.data + 4, list.end, 64) {
        if &c.id == b"avih" {
            let Some(d) = ctx.bytes(c.data, 40.min((c.end - c.data) as usize)) else { continue };
            let (Some(us), Some(frames)) = (le32(&d, 0), le32(&d, 16)) else { continue };
            let secs = f64::from(us) * f64::from(frames) / 1e6;
            v.length = (secs > 0.0).then_some(secs);
            if let (Some(w), Some(h)) = (le32(&d, 32), le32(&d, 36))
                && w > 0
                && h > 0
            {
                v.size = Some((u64::from(w), u64::from(h)));
            }
        } else if list_type(ctx, &c).as_ref() == Some(b"strl") && streams.len() < 16 {
            let mut s = Stream::default();
            for sc in chunks(ctx, c.data + 4, c.end, 16) {
                match &sc.id {
                    b"strh" => {
                        if let Some(d) = ctx.bytes(sc.data, 8.min((sc.end - sc.data) as usize)) {
                            s.video = &d[..4] == b"vids";
                            s.handler = d.get(4..8).and_then(|h| h.try_into().ok());
                        }
                    }
                    b"strf" if s.video => {
                        if let Some(d) = ctx.bytes(sc.data, 20.min((sc.end - sc.data) as usize)) {
                            s.compression = d.get(16..20).and_then(|h| h.try_into().ok());
                            if let (Some(w), Some(h)) = (le32(&d, 4), le32(&d, 8)) {
                                let h = i64::from(h as i32).unsigned_abs();
                                if w > 0 && h > 0 {
                                    s.size = Some((u64::from(w), h));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            streams.push(s);
        }
    }
}

/// The first non-empty frame of stream `index` in `movi`, as a picture.
fn first_frame(ctx: &Ctx<'_>, movi: &Chunk, index: usize) -> Option<crate::Thumb> {
    let tag = format!("{index:02}");
    let tag = tag.as_bytes();
    let mut lists = vec![(movi.data + 4, movi.end)];
    let mut tries = 0;
    while let Some((from, end)) = lists.pop() {
        for c in chunks(ctx, from, end, 2000) {
            if list_type(ctx, &c).as_ref() == Some(b"rec ") && lists.len() < 4 {
                lists.push((c.data + 4, c.end));
                break;
            }
            if c.id[..2] == *tag && matches!(&c.id[2..], b"dc" | b"db") && c.end > c.data {
                tries += 1;
                if let Some(t) = ctx.picture(c.data, c.end - c.data) {
                    return Some(t);
                }
                if tries >= 3 {
                    return None;
                }
            }
        }
    }
    None
}
