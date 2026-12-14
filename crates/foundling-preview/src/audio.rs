//! Songs: the cover picture and tags of MP3 (ID3v2) and FLAC files.
//! (M4A songs go through the movie reader.)

use crate::ctx::{Ctx, PICTURE_MAX, be32, fact, length, with_picture};
use crate::text::{cp1252_string, utf16_string};
use crate::{PictureSource, Preview};

/// Largest tag read.
const TAG_MAX: u64 = 16 << 20;

pub(crate) fn preview(ctx: &Ctx<'_>, head: &[u8]) -> Option<Preview> {
    let mut p = Preview::default();
    if head.starts_with(b"ID3") {
        id3(ctx, &mut p)?;
    } else {
        flac(ctx, &mut p)?;
    }
    (p.thumb.is_some() || !p.facts.is_empty()).then(|| ctx.finish(p))
}

fn syncsafe(b: &[u8]) -> u32 {
    b.iter().take(4).fold(0, |v, &x| (v << 7) | u32::from(x & 0x7F))
}

/// An ID3 text in its encoding byte's character set.
fn id3_text(enc: u8, b: &[u8]) -> String {
    let s = match enc {
        1 if b.len() >= 2 => {
            let le = b[..2] != [0xFE, 0xFF];
            let b = if b[..2] == [0xFF, 0xFE] || b[..2] == [0xFE, 0xFF] { &b[2..] } else { b };
            utf16_string(b, le)
        }
        2 => utf16_string(b, false),
        3 => String::from_utf8_lossy(b).into_owned(),
        _ => cp1252_string(b),
    };
    s.split('\0').next().unwrap_or("").to_string()
}

fn id3(ctx: &Ctx<'_>, p: &mut Preview) -> Option<()> {
    let h = ctx.bytes(0, 10)?;
    let major = h[3];
    if !(3..=4).contains(&major) {
        return Some(());
    }
    let size = u64::from(syncsafe(&h[6..10])).min(TAG_MAX);
    let mut off = 10u64;
    if h[5] & 0x40 != 0 {
        // An extended header.
        let e = ctx.bytes(10, 4)?;
        off += if major == 4 { u64::from(syncsafe(&e)) } else { u64::from(be32(&e, 0)?) + 4 };
    }
    let end = (10 + size).min(ctx.size());
    let mut picture = None;
    while off + 10 <= end && ctx.step() {
        let f = ctx.bytes(off, 10)?;
        if f[0] == 0 {
            break;
        }
        let len = if major == 4 { u64::from(syncsafe(&f[4..8])) } else { u64::from(be32(&f, 4)?) };
        let data = off + 10;
        if len == 0 || data + len > end {
            break;
        }
        match &f[..4] {
            b"TIT2" | b"TPE1" if len < 4096 => {
                if let Some(d) = ctx.bytes(data, len as usize)
                    && let Some((&enc, rest)) = d.split_first()
                {
                    let label = if &f[..4] == b"TIT2" { "Title" } else { "Artist" };
                    fact(p, label, &id3_text(enc, rest));
                }
            }
            b"APIC" if picture.is_none() && len <= PICTURE_MAX => {
                // Encoding, MIME type, picture type, description, then the picture.
                let d = ctx.bytes(data, (len as usize).min(1024))?;
                let enc = d[0];
                let mime_end = d.iter().skip(1).position(|&b| b == 0)? + 1;
                let mut at = mime_end + 2;
                if matches!(enc, 1 | 2) {
                    while d.get(at..at + 2).is_some_and(|w| w != [0, 0]) {
                        at += 2;
                    }
                    at += 2;
                } else {
                    at += d.get(at..)?.iter().position(|&b| b == 0)? + 1;
                }
                picture = Some((data + at as u64, len.saturating_sub(at as u64)));
            }
            _ => {}
        }
        off = data + len;
    }
    if let Some((o, l)) = picture {
        with_picture(p, ctx.picture(o, l), PictureSource::Embedded);
    }
    Some(())
}

fn flac(ctx: &Ctx<'_>, p: &mut Preview) -> Option<()> {
    let mut off = 4u64;
    let mut picture = None;
    let mut len_secs = None;
    for _ in 0..64 {
        if !ctx.step() {
            break;
        }
        let h = ctx.bytes(off, 4)?;
        let last = h[0] & 0x80 != 0;
        let kind = h[0] & 0x7F;
        let len = u64::from(u32::from_be_bytes([0, h[1], h[2], h[3]]));
        let data = off + 4;
        match kind {
            0 if len >= 18 => {
                let d = ctx.bytes(data, 18)?;
                let rate = (u32::from(d[10]) << 12) | (u32::from(d[11]) << 4) | (u32::from(d[12]) >> 4);
                let total = (u64::from(d[13] & 0x0F) << 32) | u64::from(be32(&d, 14)?);
                if rate > 0 && total > 0 {
                    len_secs = Some(total as f64 / f64::from(rate));
                }
            }
            4 if len < 1 << 20 => {
                if let Some(d) = ctx.bytes(data, len as usize) {
                    vorbis_comments(&d, p);
                }
            }
            6 if picture.is_none() => {
                let d = ctx.bytes(data, (len as usize).min(4096))?;
                let mime = be32(&d, 4)? as usize;
                let desc = be32(&d, 8 + mime)? as usize;
                let at = 8 + mime + 4 + desc + 16;
                let plen = u64::from(be32(&d, at)?);
                picture = Some((data + at as u64 + 4, plen.min(len)));
            }
            _ => {}
        }
        if last {
            break;
        }
        off = data + len;
    }
    if let Some(l) = len_secs.and_then(length) {
        p.facts.insert(0, ("Length".to_string(), l));
    }
    if let Some((o, l)) = picture {
        with_picture(p, ctx.picture(o, l), PictureSource::Embedded);
    }
    Some(())
}

fn vorbis_comments(d: &[u8], p: &mut Preview) {
    let le = |at: usize| Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?) as usize);
    let Some(vendor) = le(0) else { return };
    let mut at = 4 + vendor;
    let Some(n) = le(at) else { return };
    at += 4;
    for _ in 0..n.min(256) {
        let Some(l) = le(at) else { return };
        let Some(c) = d.get(at + 4..(at + 4).saturating_add(l)) else { return };
        let c = String::from_utf8_lossy(c);
        if let Some((k, v)) = c.split_once('=') {
            match k.to_ascii_uppercase().as_str() {
                "TITLE" => fact(p, "Title", v),
                "ARTIST" => fact(p, "Artist", v),
                _ => {}
            }
        }
        at += 4 + l;
    }
}
