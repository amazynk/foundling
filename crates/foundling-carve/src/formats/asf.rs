//! ASF: Windows Media video and audio (`.wmv`, `.wma`, `.asf`).
//!
//! Top-level objects (header, data, indexes) each carry their size, and the
//! header's File Properties object records the whole file's size, so the
//! objects must add up to exactly that. With fixed-size packets the data
//! object must also hold exactly the packet count it states, and packets
//! that start with an error-correction byte must all do so: the first one
//! that doesn't is where the file was overwritten.
//!
//! Object GUIDs and layouts follow binal's `asf_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::{timestamp_from_secs, utf16le};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Asf;

const MAX_LEN: u64 = 16 << 30;

const HEADER: [u8; 16] = guid(0x75B2_2630, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const DATA: [u8; 16] = guid(0x75B2_2636, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const FILE_PROPS: [u8; 16] = guid(0x8CAB_DCA1, 0xA947, 0x11CF, [0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]);
const STREAM_PROPS: [u8; 16] = guid(0xB7DC_0791, 0xA9B7, 0x11CF, [0x8E, 0xE6, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]);
const CONTENT: [u8; 16] = guid(0x75B2_2633, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const VIDEO: [u8; 16] = guid(0xBC19_EFC0, 0x5B4D, 0x11CF, [0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44, 0x2B]);
const AUDIO: [u8; 16] = guid(0xF869_9E40, 0x5B4D, 0x11CF, [0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44, 0x2B]);

/// A GUID in its on-disk (mixed-endian) byte order.
pub const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let a = a.to_le_bytes();
    let b = b.to_le_bytes();
    let c = c.to_le_bytes();
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]
}

impl Format for Asf {
    fn name(&self) -> &'static str {
        "asf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[HEADER[0]])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let n = u32::from_le_bytes([h[24], h[25], h[26], h[27]]);
        h[..16] == HEADER && (1..=1000).contains(&n) && h[28] == 1 && h[29] == 2
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let header_size = r.u64le(start + 16)?;
        if !(30 + 24..=16 << 20).contains(&header_size) || header_size > avail {
            return why::not(why::TRUNCATED);
        }
        let header = r.bytes(start, header_size as usize)?;
        let le64 = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or_default());
        let le32 = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap_or_default());
        let mut pos = 30usize;
        let mut props = None;
        let (mut video, mut audio) = (false, false);
        let mut title = None;
        while pos < header.len() {
            if pos + 24 > header.len() {
                return why::not(why::FAILED_VALIDATION);
            }
            let size = le64(&header, pos + 16) as usize;
            if size < 24 || size > header.len() - pos {
                return why::not(why::FAILED_VALIDATION);
            }
            let obj = &header[pos..pos + size];
            match obj[..16].try_into().unwrap_or([0; 16]) {
                FILE_PROPS if size >= 104 => props = Some(obj.to_vec()),
                STREAM_PROPS if size >= 40 => {
                    video |= obj[24..40] == VIDEO;
                    audio |= obj[24..40] == AUDIO;
                }
                CONTENT if size >= 34 => title = content_title(&obj[24..]),
                _ => {}
            }
            pos += size;
        }
        let Some(props) = props else { return why::not(why::FAILED_VALIDATION) };
        let file_size = le64(&props, 40);
        let packets = le64(&props, 56);
        let broadcast = le32(&props, 88) & 1 != 0;
        let (min_packet, max_packet) = (u64::from(le32(&props, 92)), u64::from(le32(&props, 96)));
        // The data object must follow the header.
        if r.array::<16>(start + header_size) != Some(DATA) {
            return why::not(why::FAILED_VALIDATION);
        }
        let data_size = r.u64le(start + header_size + 16)?;
        let ext = if video {
            "wmv"
        } else if audio {
            "wma"
        } else {
            "asf"
        };
        let category = if video { Category::Video } else { Category::Audio };
        let mut check = Check::StructureOk;
        let fixed = min_packet == max_packet && min_packet > 0;
        if data_size < 50 || (fixed && !broadcast && Some(data_size - 50) != packets.checked_mul(min_packet)) {
            return why::not(why::FAILED_VALIDATION);
        }
        // Then indexes, up to the recorded size.
        let mut end = header_size.checked_add(data_size)?;
        let first = start.checked_add(header_size + 50)?;
        let framed = fixed && r.u8(first) == Some(0x82);
        let size = if broadcast || file_size == 0 { None } else { Some(file_size) };
        if let Some(s) = size {
            while end < s && end < avail && end < MAX_LEN {
                let Some(n) = r.u64le((start + end).checked_add(16)?).filter(|&n| n >= 24 && n <= s - end) else {
                    break;
                };
                end += n;
            }
            if end > s {
                // A metadata edit may have grown the header without
                // updating File Properties. Only accept a stale size in
                // the last packet, with two agreeing counts, the same
                // file ID and a complete, independently framed stream.
                if !framed
                    || packets < 2
                    || end - s >= min_packet
                    || end > avail
                    || r.u64le(start + header_size + 40)? != packets
                    || r.array::<16>(start + header_size + 24)? != props[24..40]
                {
                    return why::not(why::FAILED_VALIDATION);
                }
            } else if end < s {
                // The indexes after the data are missing.
                check = Check::DamagedFrom { intact: end.min(avail) };
            }
        }
        if end > avail.min(MAX_LEN) {
            end = avail.min(MAX_LEN);
            check = Check::DamagedFrom { intact: end };
        }
        // Packets that start with the error-correction flag all do.
        if framed {
            let mut p = 0u64;
            let count = end.saturating_sub(header_size + 50).div_ceil(min_packet).min(packets);
            while p < count {
                let at = first + p * min_packet;
                if r.u8(at) != Some(0x82) {
                    check = Check::DamagedFrom { intact: at - start };
                    break;
                }
                p += 1;
            }
        }
        let mut c = Carved::new(end, ext, category, check);
        c.title = title;
        // FILETIME: 100 ns ticks since 1601-01-01.
        let ft = le64(&props, 48);
        c.taken = i64::try_from(ft / 10_000_000).ok().and_then(|s| timestamp_from_secs(s, -134_774));
        Some(c)
    }
}

/// `Author - Title` from a Content Description object's body.
fn content_title(b: &[u8]) -> Option<String> {
    let len = |i: usize| usize::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let (t, a) = (len(0), len(2));
    let title = b.get(10..10 + t).and_then(utf16le);
    let author = b.get(10 + t..10 + t + a).and_then(utf16le);
    match (author, title) {
        (Some(a), Some(t)) => Some(format!("{a} - {t}")),
        (a, t) => t.or(a),
    }
}
