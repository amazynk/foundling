//! MP3: an optional ID3v2 tag, then a chain of MPEG audio Layer III frames.
//!
//! Every frame header gives the frame's exact length, so the frames chain
//! like boxes. A run needs 16 frames in a row with the same version and
//! sample rate (4 after an ID3 tag) before it counts, which random data and
//! the insides of other files almost never manage. A `Xing`/`Info` header
//! in the first frame says how many frames there should be, which tells a
//! song cut short from a whole one. An ID3v1 `TAG` and an APE tag at the end
//! are part of the file. Named `Artist - Title` from the ID3 tag.

use super::{any_header, chain_end_known, parse_iso_date};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Mp3;

const MAX_LEN: u64 = 1 << 30;
const MIN_BARE_FRAMES: u32 = 16;
const MIN_TAGGED_FRAMES: u32 = 4;
/// Zero padding allowed between the ID3 tag and the first frame.
const MAX_PAD: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Frame {
    len: u64,
    /// Version, layer and sample rate bits, which stay the same in a file.
    key: u32,
    mpeg1: bool,
    mono: bool,
}

fn frame(h: u32) -> Option<Frame> {
    if h >> 21 != 0x7FF {
        return None;
    }
    let ver = (h >> 19) & 3;
    let layer = (h >> 17) & 3;
    let br = ((h >> 12) & 0xF) as usize;
    let sr = ((h >> 10) & 3) as usize;
    if ver == 1 || layer != 1 || br == 0 || br == 15 || sr == 3 || h & 3 == 2 {
        return None;
    }
    const BR1: [u64; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const BR2: [u64; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let mpeg1 = ver == 3;
    let rate = [44_100u64, 48_000, 32_000][sr]
        >> if mpeg1 {
            0
        } else if ver == 2 {
            1
        } else {
            2
        };
    let pad = u64::from((h >> 9) & 1);
    let len = if mpeg1 { 144_000 * BR1[br] / rate + pad } else { 72_000 * BR2[br] / rate + pad };
    Some(Frame { len, key: h & 0xFFFE_0C00, mpeg1, mono: (h >> 6) & 3 == 3 })
}

/// Whether `h` starts an ID3v2 tag.
fn id3_header(h: &[u8]) -> bool {
    h.len() >= 10 && &h[..3] == b"ID3" && (2..=4).contains(&h[3]) && h[4] != 0xFF && h[6..10].iter().all(|b| *b < 0x80)
}

fn syncsafe(b: &[u8]) -> u64 {
    b.iter().take(4).fold(0u64, |a, &x| (a << 7) | u64::from(x & 0x7F))
}

impl Format for Mp3 {
    fn name(&self) -> &'static str {
        "mp3"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[b'I', 0xFF])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        id3_header(h) || frame(u32::from_be_bytes([h[0], h[1], h[2], h[3]])).is_some()
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let head = r.bytes(start, 10.min(limit as usize))?;
        let mut pos = 0u64;
        let mut tags = Tags::default();
        if id3_header(&head) {
            let size = syncsafe(&head[6..10]) + 10 + if head[5] & 0x10 != 0 { 10 } else { 0 };
            if size > limit {
                return None;
            }
            let tag = r.bytes(start, size.min(1 << 20) as usize)?;
            tags = read_id3(&tag);
            pos = size;
            // Padding after the tag, written by some taggers.
            while pos < limit.min(size + MAX_PAD) && r.u8(start + pos) == Some(0) {
                pos += 1;
            }
        }
        let tagged = pos > 0;
        let first = pos;
        let first_frame = frame(r.u32be(start + first)?)?;
        let expected = xing_frames(r, start + first, first_frame);
        let mut frames = 0u32;
        let mut last = pos;
        let mut cut_off = false;
        while let Some(f) = r.u32be(start + pos).and_then(frame).filter(|f| f.key == first_frame.key) {
            if pos + f.len > limit {
                cut_off = true;
                break;
            }
            frames += 1;
            last = pos;
            pos += f.len;
        }
        if frames < if tagged { MIN_TAGGED_FRAMES } else { MIN_BARE_FRAMES } {
            return crate::why::not(crate::why::TOO_SMALL);
        }
        let audio_end = pos;
        // Tags after the audio.
        if r.array::<8>(start + pos) == Some(*b"APETAGEX")
            && let Some(size) = r.u32le(start + pos + 12)
            && pos + 32 + u64::from(size) <= limit
        {
            pos += 32 + u64::from(size);
        }
        if r.array::<3>(start + pos) == Some(*b"TAG") && pos + 128 <= limit {
            pos += 128;
        }
        let another_file = || {
            let at = start + audio_end;
            at.is_multiple_of(512) && r.array::<32>(at).is_some_and(|h| any_header(&h) && !self.matches(&h))
        };
        let short = expected.is_some_and(|n| u64::from(frames) + 1 < u64::from(n));
        let check = if cut_off || short || (expected.is_none() && another_file()) {
            Check::DamagedFrom { intact: audio_end }
        } else {
            Check::StructureOk
        };
        // With no frame count and no tag after it, nothing says the audio
        // ends where its frames stop.
        let open = expected.is_none() && pos == audio_end && !chain_end_known(start + last, start + audio_end);
        let mut c = Carved::new(pos, "mp3", Category::Audio, check).end_uncertain_if(open);
        c.title = tags.title();
        c.taken = tags.date;
        Some(c)
    }
}

/// The frame count from a `Xing`/`Info` header in the first frame, if any.
fn xing_frames(r: &Reader<'_>, at: u64, f: Frame) -> Option<u32> {
    let side = match (f.mpeg1, f.mono) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    let x = at + 4 + side;
    let id = r.array::<4>(x)?;
    if &id != b"Xing" && &id != b"Info" {
        return None;
    }
    let flags = r.u32be(x + 4)?;
    (flags & 1 != 0).then(|| r.u32be(x + 8)).flatten().filter(|&n| n > 0)
}

/// Song tags used for the file name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub date: Option<foundling_core::Timestamp>,
}

impl Tags {
    /// `Artist - Title`, or whichever of the two there is.
    pub fn title(&self) -> Option<String> {
        let clean = |s: &Option<String>| s.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        match (clean(&self.artist), clean(&self.title)) {
            (Some(a), Some(t)) => Some(format!("{a} - {t}")),
            (a, t) => t.or(a),
        }
        .map(|s| s.chars().take(100).collect())
    }
}

fn read_id3(tag: &[u8]) -> Tags {
    let mut t = Tags::default();
    let major = tag.get(3).copied().unwrap_or(0);
    let mut p = 10usize;
    // Skip an extended header.
    if tag.get(5).is_some_and(|f| f & 0x40 != 0) && major >= 3 {
        let n = tag.get(10..14).map_or(0, |b| {
            if major == 4 { syncsafe(b) as usize } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize + 4 }
        });
        p += n;
    }
    let (id_len, hdr) = if major == 2 { (3, 6) } else { (4, 10) };
    while let Some(h) = tag.get(p..p + hdr) {
        if h[0] == 0 {
            break;
        }
        let id = &h[..id_len];
        let size = match major {
            2 => (usize::from(h[3]) << 16) | (usize::from(h[4]) << 8) | usize::from(h[5]),
            3 => u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize,
            _ => syncsafe(&h[4..8]) as usize,
        };
        let Some(body) = tag.get(p + hdr..p + hdr + size) else { break };
        match id {
            b"TIT2" | b"TT2" => t.title = id3_text(body),
            b"TPE1" | b"TP1" => t.artist = id3_text(body),
            b"TDRC" | b"TDOR" => t.date = t.date.or_else(|| id3_text(body).and_then(|s| parse_iso_date(&s))),
            _ => {}
        }
        p += hdr + size;
    }
    t
}

/// An ID3 text frame's first string.
fn id3_text(body: &[u8]) -> Option<String> {
    let (&enc, rest) = body.split_first()?;
    let s = match enc {
        0 => rest.iter().take_while(|&&b| b != 0).map(|&b| char::from(b)).collect(),
        1 | 2 => {
            let mut be = enc == 2;
            let mut d = rest;
            if d.len() >= 2 && (d[..2] == [0xFE, 0xFF] || d[..2] == [0xFF, 0xFE]) {
                be = d[0] == 0xFE;
                d = &d[2..];
            }
            let units: Vec<u16> = d
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| if be { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) })
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(&rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]).into_owned(),
    };
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_lengths() {
        // MPEG-1 Layer III, 128 kbit/s, 44.1 kHz, no padding: 417 bytes.
        assert_eq!(frame(0xFFFB_9000).map(|f| f.len), Some(417));
        // With padding: 418.
        assert_eq!(frame(0xFFFB_9200).map(|f| f.len), Some(418));
        // Layer I, a reserved version, a bad bitrate: not MP3 frames.
        assert_eq!(frame(0xFFFF_9000), None);
        assert_eq!(frame(0xFFEB_9000), None);
        assert_eq!(frame(0xFFFB_F000), None);
    }

    #[test]
    fn id3_names() {
        let mut tag = b"ID3\x03\0\0".to_vec();
        let mut frames = Vec::new();
        for (id, text) in [(b"TIT2", "Song"), (b"TPE1", "Band")] {
            frames.extend(id);
            frames.extend((text.len() as u32 + 1).to_be_bytes());
            frames.extend([0, 0, 0]);
            frames.extend(text.as_bytes());
        }
        let n = frames.len() as u32;
        tag.extend([(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
        tag.extend(frames);
        assert_eq!(read_id3(&tag).title().as_deref(), Some("Band - Song"));
    }
}
