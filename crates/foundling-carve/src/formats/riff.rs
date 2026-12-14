//! RIFF containers: WAV, AVI (including OpenDML `AVIX` continuations),
//! WebP, animated cursors (`.ani`), Qualcomm voice memos (`.qcp`) and
//! CorelDRAW drawings up to version 13 (`.cdr`).

use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Riff;

impl Format for Riff {
    fn name(&self) -> &'static str {
        "riff"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"R")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"RIFF"
            && (matches!(&h[8..12], b"WAVE" | b"AVI " | b"WEBP" | b"ACON" | b"QLCM")
                || (&h[8..11] == b"CDR" || &h[8..11] == b"cdr") && h[11].is_ascii_alphanumeric())
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let form = r.array::<4>(start + 8)?;
        let (ext, category) = match &form {
            b"WAVE" => ("wav", Category::Audio),
            b"AVI " => ("avi", Category::Video),
            b"WEBP" => ("webp", Category::Photo),
            b"ACON" => ("ani", Category::Photo),
            b"QLCM" => ("qcp", Category::Audio),
            _ => ("cdr", Category::Photo),
        };
        let mut end = 0u64;
        let mut check = Check::StructureOk;
        // An AVI over 1 GiB continues in further RIFF "AVIX" lists.
        let mut first = true;
        loop {
            let mut size = u64::from(r.u32le(start + end + 4)?);
            // Some PCM writers counted the RIFF header in the size.
            // Require a canonical fmt/data pair, the independent sample
            // byte count and EOF or padding instead of another chunk.
            if ext == "wav"
                && size >= 44
                && size <= avail
                && r.array::<10>(start + 12) == Some(*b"fmt \x10\0\0\0\x01\0")
                && r.array::<4>(start + 36) == Some(*b"data")
                && u64::from(r.u32le(start + 40)?) + 44 == size
                && (avail == size || r.array::<8>(start + size) == Some([0; 8]))
            {
                size -= 8;
            }
            // An AVI whose camera stopped before filling in its size (and
            // writing its index): it runs as far as its chunks do, and won't
            // play as it is (its index can be rebuilt: `rebuild`).
            if first
                && ext == "avi"
                && (size < 4 || end + 8 + size > avail)
                && let Some(n) = unfinished_avi(r, start, avail)
            {
                return Some(Carved::new(n, ext, category, Check::DamagedFrom { intact: n }));
            }
            if size < 4 {
                return crate::why::not(crate::why::TOO_SMALL);
            }
            let riff_end = end + 8 + size + (size & 1);
            if riff_end > avail {
                check = Check::DamagedFrom { intact: avail };
                end = avail;
                break;
            }
            // The chunks inside must chain exactly to the end of the list.
            let mut pos = end + 12;
            while pos + 8 <= end + 8 + size {
                let id = r.array::<4>(start + pos)?;
                if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
                    if first {
                        return None;
                    }
                    check = Check::DamagedFrom { intact: pos };
                    break;
                }
                let len = u64::from(r.u32le(start + pos + 4)?);
                pos += 8 + len + (len & 1);
            }
            if pos < end + 8 + size - 1 || pos > riff_end {
                if first && pos > riff_end + 1 {
                    return None;
                }
                check = Check::DamagedFrom { intact: pos.min(riff_end) };
            }
            end = riff_end;
            first = false;
            if ext != "avi"
                || r.array::<4>(start + end) != Some(*b"RIFF")
                || r.array::<4>(start + end + 8) != Some(*b"AVIX")
            {
                break;
            }
        }
        Some(Carved::new(end, ext, category, check))
    }
}

/// How far an AVI whose sizes were never filled in runs: its header list,
/// then its `movi` chunks (stream chunks such as `00dc`/`01wb`, `JUNK`,
/// `ix##`, `LIST rec ` groups) as long as they chain whole. `None` unless
/// it has a header and at least one stream chunk.
fn unfinished_avi(r: &Reader<'_>, start: u64, avail: u64) -> Option<u64> {
    let mut pos = 12u64;
    // The header, up to the movi list.
    let mut hdrl = false;
    loop {
        let h = r.array::<12>(start + pos).filter(|_| pos + 12 <= avail)?;
        let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        match (&h[..4], &h[8..12]) {
            (b"LIST", b"hdrl") => hdrl = true,
            (b"LIST", b"movi") if hdrl => break,
            (b"LIST" | b"JUNK", _) => {}
            _ => return None,
        }
        pos = pos.checked_add(8 + size + (size & 1)).filter(|&p| p <= avail)?;
    }
    pos += 12;
    let mut chunks = 0u32;
    let mut end = pos;
    while pos + 8 <= avail {
        let Some(h) = r.array::<12>(start + pos) else { break };
        let id = &h[..4];
        let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        if id == b"LIST" && &h[8..12] == b"rec " {
            pos += 12;
            continue;
        }
        let stream = id[..2].iter().all(u8::is_ascii_digit) && id[2..].iter().all(u8::is_ascii_lowercase);
        let index = &id[..2] == b"ix" && id[2..].iter().all(u8::is_ascii_digit);
        if !(stream || index || id == b"JUNK") || pos + 8 + size > avail {
            break;
        }
        chunks += u32::from(stream);
        pos += 8 + size;
        end = pos;
        if size & 1 == 1 && pos < avail {
            pos += 1;
        }
    }
    (chunks > 0).then_some(end)
}
