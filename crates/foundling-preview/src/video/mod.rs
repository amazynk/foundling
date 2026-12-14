//! Videos: facts from the container, and a picture only when one can be
//! had without a video decoder.
//!
//! There is no mature, safe, pure-Rust decoder for H.264, H.265, VP8/VP9
//! or AV1, and Foundling links no C libraries and uses no `unsafe`. So
//! videos are not decoded, with one exception: Motion JPEG, whose frames
//! are plain JPEG pictures (many older cameras and phones). For everything
//! else the preview shows a picture the file carries for the purpose
//! (cover art, a camera's thumbnail, an attached cover) when there is one,
//! the facts read from the container (length, picture size, codec), and,
//! without a picture, a note saying none can be shown ([`VIDEO_NOTE`]).

pub(crate) mod avi;
pub(crate) mod bmff;
pub(crate) mod mkv;

use crate::ctx::{Ctx, fact};
use crate::{PictureSource, Preview, VIDEO_NOTE};

/// What a video container told us.
#[derive(Debug, Default)]
pub(crate) struct VideoFacts {
    pub length: Option<f64>,
    pub size: Option<(u64, u64)>,
    pub codec: Option<String>,
    pub title: Option<String>,
}

/// The preview of a video: its picture (if any), facts in display order,
/// and the note when there is no picture.
pub(crate) fn finish(ctx: &Ctx<'_>, v: &VideoFacts, picture: Option<(crate::Thumb, PictureSource)>) -> Preview {
    let mut p = Preview::default();
    if let Some(l) = v.length.and_then(crate::ctx::length) {
        fact(&mut p, "Length", &l);
    }
    if let Some((w, h)) = v.size
        && let Some(s) = crate::ctx::picture_size(w, h)
    {
        fact(&mut p, "Picture", &s);
    }
    if let Some(c) = &v.codec {
        fact(&mut p, "Video", c);
    }
    if let Some(t) = &v.title {
        fact(&mut p, "Title", t);
    }
    match picture {
        Some((t, s)) => crate::ctx::with_picture(&mut p, Some(t), s),
        None => p.note = Some(VIDEO_NOTE.to_string()),
    }
    ctx.finish(p)
}

/// A plain name for a four-character video codec code (QuickTime sample
/// entries, AVI handlers and compressions).
pub(crate) fn fourcc_name(cc: &[u8]) -> Option<String> {
    let up: Vec<u8> = cc.iter().map(u8::to_ascii_uppercase).collect();
    let name = match up.as_slice() {
        b"AVC1" | b"AVC3" | b"H264" | b"X264" | b"DAVC" => "H.264",
        b"HVC1" | b"HEV1" | b"HEVC" | b"H265" | b"X265" => "H.265 (HEVC)",
        b"MP4V" | b"FMP4" => "MPEG-4",
        b"DIVX" | b"DX50" | b"XVID" | b"DIV3" | b"DIV4" | b"DIV5" | b"3IV2" => "DivX/Xvid (MPEG-4)",
        b"MP42" | b"MP43" | b"MPG4" => "MPEG-4 (Microsoft)",
        b"JPEG" | b"MJPA" | b"MJPB" | b"MJPG" | b"AVDJ" | b"DMB1" => "Motion JPEG",
        b"AP4H" | b"AP4X" | b"APCH" | b"APCN" | b"APCS" | b"APCO" => "ProRes",
        b"VP09" | b"VP90" => "VP9",
        b"VP08" | b"VP80" => "VP8",
        b"AV01" => "AV1",
        b"S263" | b"H263" => "H.263",
        b"DVSD" | b"DV25" | b"DV50" | b"DVHD" | b"DVH5" | b"DVH6" | b"DVCP" | b"DVC " | b"DVPP" | b"CDVC" => "DV",
        b"MPG2" | b"MX5P" | b"XDVC" | b"MPEG" | b"MPG1" => "MPEG-2",
        b"CVID" => "Cinepak",
        b"WMV1" | b"WMV2" | b"WMV3" | b"WVC1" => "Windows Media Video",
        b"RAW " | b"\0\0\0\0" => "Uncompressed",
        _ => {
            let s = std::str::from_utf8(cc).ok()?.trim();
            return (s.len() >= 2 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' ')).then(|| s.to_string());
        }
    };
    Some(name.to_string())
}

/// Whether frames in this format are plain JPEG pictures.
pub(crate) fn is_mjpeg(cc: &[u8]) -> bool {
    let up: Vec<u8> = cc.iter().map(u8::to_ascii_uppercase).collect();
    matches!(up.as_slice(), b"JPEG" | b"MJPA" | b"MJPG" | b"AVDJ" | b"DMB1")
}
