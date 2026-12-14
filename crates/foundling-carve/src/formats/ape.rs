//! Monkey's Audio (`.ape`, version 3.98 and later): the descriptor records
//! the size of every part of the file (header, seek table, WAV header,
//! frame data, trailing data), so the length is exact. An APEv2 tag and an
//! ID3v1 tag may follow, and name the file.
//!
//! Descriptor layout follows binal's `monkeys_audio_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::foreign_header;
use super::mp3::Tags;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Ape;

const MAX_LEN: u64 = 4 << 30;

impl Format for Ape {
    fn name(&self) -> &'static str {
        "ape"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let version = u16::from_le_bytes([h[4], h[5]]);
        &h[..4] == b"MAC " && (3980..=5000).contains(&version) && h[8..12] == [52, 0, 0, 0]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let d = r.bytes(start, 52 + 24)?;
        let le32 = |o: usize| u64::from(u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]));
        let le16 = |o: usize| u16::from_le_bytes([d[o], d[o + 1]]);
        let (desc, header, seek, wav, frames, frames_high, term) =
            (le32(8), le32(12), le32(16), le32(20), le32(24), le32(28), le32(32));
        let total_frames = le32(52 + 12);
        let (compression, bits, channels, rate) = (le16(52), le16(52 + 16), le16(52 + 18), le32(52 + 20));
        if header < 24
            || !matches!(compression, 1000 | 2000 | 3000 | 4000 | 5000)
            || !matches!(bits, 8 | 16 | 24 | 32)
            || !(1..=32).contains(&channels)
            || !(1..=768_000).contains(&rate)
            || total_frames == 0
            || (seek != 0 && !(total_frames * 4..=total_frames * 4 + 1024).contains(&seek))
        {
            return why::not(why::FAILED_VALIDATION);
        }
        let data = desc + header + seek + wav;
        let Some(audio_end) = ((frames_high << 32) | frames).checked_add(data + term).filter(|&e| e <= MAX_LEN) else {
            return why::not(why::FAILED_VALIDATION);
        };
        if audio_end > avail {
            return Some(Carved::new(avail, "ape", Category::Audio, Check::DamagedFrom { intact: avail }));
        }
        let (end, tags) = trailing_tags(r, start, audio_end, avail);
        let check = match foreign_header(r, start + data, start + audio_end) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        let mut c = Carved::new(end, "ape", Category::Audio, check);
        c.title = tags.title();
        Some(c)
    }
}

/// An APEv2 tag and then an ID3v1 tag at `at` (relative to `start`), as
/// Monkey's Audio and WavPack files end: where they end, and the song tags.
pub(crate) fn trailing_tags(r: &Reader<'_>, start: u64, at: u64, avail: u64) -> (u64, Tags) {
    let mut end = at;
    let mut tags = Tags::default();
    if let Some((len, t)) = ape_tag(r, start + at, avail - at) {
        end += len;
        tags = t;
    }
    if end + 128 <= avail && r.array::<3>(start + end) == Some(*b"TAG") {
        if tags == Tags::default()
            && let Some(b) = r.bytes(start + end, 128)
        {
            let text = |s: &[u8]| {
                let s: String = s.iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect();
                let s = s.trim().to_string();
                (!s.is_empty()).then_some(s)
            };
            tags.title = text(&b[3..33]);
            tags.artist = text(&b[33..63]);
        }
        end += 128;
    }
    (end, tags)
}

/// An APEv2 tag at `at`: its length and the artist and title in it. The
/// tag either starts with a header or is items closed by a footer.
fn ape_tag(r: &Reader<'_>, at: u64, avail: u64) -> Option<(u64, Tags)> {
    let footer = |p: u64| -> Option<(u64, u32)> {
        let f = r.bytes(p, 32)?;
        (&f[..8] == b"APETAGEX").then(|| {
            (
                u64::from(u32::from_le_bytes([f[12], f[13], f[14], f[15]])),
                u32::from_le_bytes([f[20], f[21], f[22], f[23]]),
            )
        })
    };
    let (items_at, len) = match footer(at) {
        // A header: the size counts the items and the footer.
        Some((size, flags)) if flags & (1 << 29) != 0 => (at + 32, 32 + size),
        Some(_) => return None,
        None => {
            // Items, then a footer whose size reaches back to `at`.
            let mut p = at;
            let mut found = None;
            for _ in 0..=64 {
                if let Some((size, _)) = footer(p)
                    && p + 32 - at == size
                {
                    found = Some(size);
                    break;
                }
                let n = u64::from(r.u32le(p)?);
                let key = r.bytes(p + 8, 256.min((avail.saturating_sub(p - at + 8)) as usize))?;
                let k = key.iter().position(|&c| c == 0)? as u64;
                p += 8 + k + 1 + n;
                if p - at > avail || n > 16 << 20 {
                    return None;
                }
            }
            (at, found?)
        }
    };
    if len > avail || len < 32 {
        return None;
    }
    let mut tags = Tags::default();
    // A header's size counts the footer: one smaller than that is no tag.
    let items = r.bytes(items_at, (at + len - 32).checked_sub(items_at)? as usize)?;
    let mut p = 0usize;
    while p + 8 < items.len() {
        let n = u32::from_le_bytes([items[p], items[p + 1], items[p + 2], items[p + 3]]) as usize;
        let Some(k) = items[p + 8..].iter().position(|&c| c == 0) else { break };
        let key = String::from_utf8_lossy(&items[p + 8..p + 8 + k]).to_ascii_lowercase();
        let Some(v) = items.get(p + 9 + k..p + 9 + k + n) else { break };
        let v = String::from_utf8_lossy(v).trim().to_string();
        match key.as_str() {
            "title" if !v.is_empty() => tags.title = Some(v),
            "artist" if !v.is_empty() => tags.artist = Some(v),
            _ => {}
        }
        p += 9 + k + n;
    }
    Some((len, tags))
}
