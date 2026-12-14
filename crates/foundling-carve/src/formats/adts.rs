//! AAC in ADTS frames (`.aac`): raw AAC as some phones, voice recorders and
//! radio recordings write it. Each frame header gives the frame's length,
//! so the frames chain like MP3's. A run needs 16 frames in a row with the
//! same profile, sample rate and channels (4 after an ID3 tag), and ends
//! where the chain does, like MP3: cut off when it runs off the end or
//! stops at a block boundary where another file starts.
//!
//! Header fields follow binal's `aac_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Adts;

const MAX_LEN: u64 = 1 << 30;
const MIN_BARE_FRAMES: u32 = 16;
const MIN_TAGGED_FRAMES: u32 = 4;

/// (frame length, fields that stay the same within a file).
fn frame(h: &[u8]) -> Option<(u64, u32)> {
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return None;
    }
    let sf = (h[2] >> 2) & 0xF;
    let channels = ((h[2] & 1) << 2) | (h[3] >> 6);
    let len = (u64::from(h[3] & 3) << 11) | (u64::from(h[4]) << 3) | u64::from(h[5] >> 5);
    let header = if h[1] & 1 == 0 { 9 } else { 7 };
    // Sample rate indexes above 12 are reserved.
    if sf > 12 || len < header + 1 {
        return None;
    }
    // Version, profile, sample rate and channels.
    Some((len, u32::from_be_bytes([h[1] & 0x08, h[2] & 0xFC, 0, channels])))
}

fn id3_len(h: &[u8]) -> Option<u64> {
    if h.len() < 10 || &h[..3] != b"ID3" || !(2..=4).contains(&h[3]) || h[6..10].iter().any(|b| *b >= 0x80) {
        return None;
    }
    let size = h[6..10].iter().fold(0u64, |a, &x| (a << 7) | u64::from(x));
    Some(size + 10 + if h[5] & 0x10 != 0 { 10 } else { 0 })
}

impl Format for Adts {
    fn name(&self) -> &'static str {
        "aac"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xFF, b'I'])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        frame(h).is_some() || id3_len(h).is_some()
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let head = r.bytes(start, 10.min(limit as usize))?;
        let mut pos = id3_len(&head).unwrap_or(0);
        let tagged = pos > 0;
        let (_, key) = frame(&r.bytes(start + pos, 7)?)?;
        let mut frames = 0u32;
        let mut last = pos;
        let mut cut = false;
        while let Some((len, k)) = r.bytes(start + pos, 7).and_then(|h| frame(&h)) {
            if k != key {
                break;
            }
            if pos + len > limit {
                cut = true;
                break;
            }
            frames += 1;
            last = pos;
            pos += len;
        }
        if frames < if tagged { MIN_TAGGED_FRAMES } else { MIN_BARE_FRAMES } {
            return why::not(why::TOO_SMALL);
        }
        let other = stops_at_other_file(r, start + last, start + pos).map(|a| a - start);
        let check = match (cut, other) {
            (_, Some(at)) => Check::DamagedFrom { intact: at },
            (true, None) => Check::DamagedFrom { intact: pos },
            (false, None) => Check::StructureOk,
        };
        Some(
            Carved::new(pos, "aac", Category::Audio, check)
                .end_uncertain_if(!chain_end_known(start + last, start + pos)),
        )
    }
}
