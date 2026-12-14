//! AIFF and AIFF-C audio: an IFF `FORM` whose big-endian chunks must chain
//! exactly to its stated size, with a `COMM` chunk and, for uncompressed
//! sound, an `SSND` chunk big enough for the frames `COMM` counts. Samples
//! can be any bytes, so another file's header at a block boundary inside
//! them is where the sound was overwritten. Named from `NAME`/`AUTH`.
//!
//! Chunk checks follow binal's `aiff_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::foreign_header;
use super::mp3::Tags;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Aiff;

const MAX_LEN: u64 = 4 << 30;
const MAX_CHUNKS: usize = 8192;

impl Format for Aiff {
    fn name(&self) -> &'static str {
        "aiff"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"F")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"FORM" && matches!(&h[8..12], b"AIFF" | b"AIFC") && h[12..16].iter().all(u8::is_ascii_graphic)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let size = u64::from(r.u32be(start + 4)?);
        let compressed = r.array::<4>(start + 8)? == *b"AIFC";
        let Some(form_end) = 8u64.checked_add(size) else {
            return why::not(why::FAILED_VALIDATION);
        };
        let Some(end) = form_end.checked_add(size & 1) else {
            return why::not(why::FAILED_VALIDATION);
        };
        let limit = form_end.min(avail);
        let mut pos = 12u64;
        let mut frames = None;
        let mut sound = None;
        let mut tags = Tags::default();
        let mut chunks = 0usize;
        while pos.checked_add(8).is_some_and(|e| e <= limit) {
            chunks += 1;
            if chunks > MAX_CHUNKS {
                return why::not(why::FAILED_VALIDATION);
            }
            let id = r.array::<4>(start + pos)?;
            let len = u64::from(r.u32be(start + pos + 4)?);
            let Some(chunk_end) = pos.checked_add(8).and_then(|x| x.checked_add(len)) else {
                return why::not(why::FAILED_VALIDATION);
            };
            if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') || chunk_end > form_end {
                return why::not(why::FAILED_VALIDATION);
            }
            match &id {
                b"COMM" if len >= 18 => {
                    let c = r.bytes(start + pos + 8, 18)?;
                    let channels = u64::from(u16::from_be_bytes([c[0], c[1]]));
                    let n = u64::from(u32::from_be_bytes([c[2], c[3], c[4], c[5]]));
                    let bits = u64::from(u16::from_be_bytes([c[6], c[7]]));
                    if channels == 0 || channels > 64 || !(1..=32).contains(&bits) {
                        return why::not(why::FAILED_VALIDATION);
                    }
                    frames = n.checked_mul(channels).and_then(|v| v.checked_mul(bits.div_ceil(8)));
                    if frames.is_none() {
                        return why::not(why::FAILED_VALIDATION);
                    }
                }
                b"SSND" => {
                    if len < 8 {
                        return why::not(why::FAILED_VALIDATION);
                    }
                    sound = Some((pos + 16, len - 8));
                }
                b"NAME" | b"AUTH" if len <= 256 => {
                    let s = r.bytes(start + pos + 8, len as usize)?;
                    let s: String = String::from_utf8_lossy(&s).trim_end_matches('\0').trim().to_string();
                    let s = (!s.is_empty()).then_some(s);
                    if &id == b"NAME" { tags.title = s } else { tags.artist = s }
                }
                _ => {}
            }
            let Some(next) = chunk_end.checked_add(len & 1) else {
                return why::not(why::FAILED_VALIDATION);
            };
            pos = next;
        }
        let Some(bytes) = frames else { return why::not(why::FAILED_VALIDATION) };
        let Some((at, n)) = sound else {
            return why::not(if end > avail { why::TRUNCATED } else { why::FAILED_VALIDATION });
        };
        if !compressed && n < bytes {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut c = if end > avail {
            Carved::new(avail, "aiff", Category::Audio, Check::DamagedFrom { intact: avail })
        } else if pos < form_end {
            return why::not(why::FAILED_VALIDATION);
        } else {
            let sound_start = start.checked_add(at)?;
            let sound_end = sound_start.checked_add(n)?;
            let check = match foreign_header(r, sound_start, sound_end) {
                Some(at) => Check::DamagedFrom { intact: at - start },
                None => Check::StructureOk,
            };
            Carved::new(end, "aiff", Category::Audio, check)
        };
        c.title = tags.title();
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foundling_block::MemSource;

    use super::*;

    #[test]
    fn aiff_rejects_excessive_empty_chunks_and_overflow() {
        // Construct a valid FORM AIFF claiming 10,000 tiny 8-byte JUNK chunks -> must stop cleanly.
        let mut data = Vec::from(&b"FORM\x00\x01\x38\x84AIFF"[..]);
        for _ in 0..9000 {
            data.extend_from_slice(b"JUNK\x00\x00\x00\x00");
        }
        let payload_len = (data.len() - 8) as u32;
        data[4..8].copy_from_slice(&payload_len.to_be_bytes());
        let len = data.len() as u64;
        let src = Arc::new(MemSource::new(data));
        let space = crate::SearchSpace::whole(len);
        let r = Reader::new(&*src, &space);
        assert!(Aiff.carve(&r, 0).is_none());
    }
}
