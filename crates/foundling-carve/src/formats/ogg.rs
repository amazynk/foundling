//! Ogg: Vorbis and Opus audio, FLAC in Ogg, Theora video, OGM.
//!
//! An Ogg file is a chain of pages, each with its own CRC-32. Every logical
//! stream begins with a page marked "beginning of stream" and ends with one
//! marked "end of stream", and its pages are numbered in order. The file
//! is complete when every stream it started has ended (chained files, one
//! song after another, start new streams after that). Every page's CRC is
//! checked, so a complete file is verified. Named from the Vorbis comment.
//!
//! Page framing follows binal's `ogg_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::flac::vorbis_comment;
use super::mp3::Tags;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Ogg;

const MAX_LEN: u64 = 8 << 30;

impl Format for Ogg {
    fn name(&self) -> &'static str {
        "ogg"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"O")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The first page of a stream: version 0, BOS only, granule 0,
        // sequence number 0, one segment.
        &h[..4] == b"OggS" && h[4] == 0 && h[5] == 2 && h[6..14] == [0; 8] && h[18..22] == [0; 4] && h[26] == 1
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        // Open streams: serial and the next page number expected.
        let mut open: Vec<(u32, u32)> = Vec::new();
        let mut kind = Kind::default();
        let mut tags = Tags::default();
        let mut pages = 0u64;
        let mut bad = None;
        loop {
            let Some(page) = read_page(r, start + pos, limit - pos) else {
                bad = Some(pos);
                break;
            };
            let serial = u32::from_le_bytes([page[14], page[15], page[16], page[17]]);
            let seq = u32::from_le_bytes([page[18], page[19], page[20], page[21]]);
            let flags = page[5];
            let body = &page[27 + usize::from(page[26])..];
            if flags & 2 != 0 {
                if open.iter().any(|s| s.0 == serial) {
                    bad = Some(pos);
                    break;
                }
                if pages > 0 && open.is_empty() && !kind.chained_ok() {
                    // A new file of another kind: this one ended before it.
                    break;
                }
                kind.note(body);
                open.push((serial, seq));
            }
            let Some(s) = open.iter_mut().find(|s| s.0 == serial) else {
                bad = Some(pos);
                break;
            };
            if s.1 != seq {
                bad = Some(pos);
                break;
            }
            s.1 += 1;
            if seq == 1 && tags == Tags::default() {
                tags = comment(body);
            }
            if flags & 4 != 0 {
                open.retain(|s| s.0 != serial);
            }
            pages += 1;
            pos += page.len() as u64;
            if open.is_empty() {
                // Chained: another stream may follow straight away.
                let next = r.array::<32>(start + pos);
                if !next.is_some_and(|h| self.matches(&h)) {
                    break;
                }
            }
        }
        if pages < 2 {
            return why::not(why::TOO_SMALL);
        }
        let (ext, category) = kind.ext();
        let check = match bad {
            Some(at) if !open.is_empty() => Check::DamagedFrom { intact: at },
            _ => Check::Verified,
        };
        let mut c = Carved::new(pos, ext, category, check);
        c.title = tags.title();
        c.taken = tags.date;
        Some(c)
    }
}

/// The whole page at `at`, if its header holds together and its CRC matches.
fn read_page(r: &Reader<'_>, at: u64, avail: u64) -> Option<Vec<u8>> {
    let h = r.bytes(at, 27).filter(|_| avail >= 27)?;
    if &h[..4] != b"OggS" || h[4] != 0 || h[5] & !7 != 0 {
        return None;
    }
    let n = usize::from(h[26]);
    let segs = r.bytes(at + 27, n)?;
    let len = 27 + n + segs.iter().map(|&s| usize::from(s)).sum::<usize>();
    if len as u64 > avail {
        return None;
    }
    let mut page = r.bytes(at, len)?;
    let stored = u32::from_le_bytes([page[22], page[23], page[24], page[25]]);
    page[22..26].fill(0);
    if crc(&page) != stored {
        return None;
    }
    page[22..26].copy_from_slice(&stored.to_le_bytes());
    Some(page)
}

/// Ogg's CRC-32: polynomial 0x04C11DB7, not reflected, no final XOR.
fn crc(d: &[u8]) -> u32 {
    static TABLE: std::sync::LazyLock<[u32; 256]> = std::sync::LazyLock::new(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            }
            *e = c;
        }
        t
    });
    d.iter().fold(0u32, |c, &b| (c << 8) ^ TABLE[((c >> 24) as u8 ^ b) as usize])
}

/// What the streams carry, from their first packets.
#[derive(Debug, Default)]
struct Kind {
    vorbis: bool,
    opus: bool,
    flac: bool,
    speex: bool,
    video: bool,
}

impl Kind {
    fn note(&mut self, p: &[u8]) {
        self.vorbis |= p.starts_with(b"\x01vorbis");
        self.opus |= p.starts_with(b"OpusHead");
        self.flac |= p.starts_with(b"\x7fFLAC");
        self.speex |= p.starts_with(b"Speex   ");
        self.video |= p.starts_with(b"\x80theora") || p.starts_with(b"\x01video") || p.starts_with(b"BBCD");
    }

    /// Whether a chained stream after this one belongs to the same file
    /// (a chained audio file); a video file doesn't chain.
    fn chained_ok(&self) -> bool {
        !self.video
    }

    fn ext(&self) -> (&'static str, Category) {
        if self.video {
            ("ogv", Category::Video)
        } else if self.opus && !self.vorbis {
            ("opus", Category::Audio)
        } else if self.flac && !self.vorbis {
            ("oga", Category::Audio)
        } else if self.speex && !self.vorbis {
            ("spx", Category::Audio)
        } else {
            ("ogg", Category::Audio)
        }
    }
}

/// Tags from a Vorbis or Opus comment packet at the start of `body`.
fn comment(body: &[u8]) -> Tags {
    if let Some(rest) = body.strip_prefix(b"\x03vorbis") {
        vorbis_comment(rest)
    } else if let Some(rest) = body.strip_prefix(b"OpusTags") {
        vorbis_comment(rest)
    } else {
        Tags::default()
    }
}
