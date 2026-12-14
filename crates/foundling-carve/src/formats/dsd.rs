//! DSD audio: Sony DSF (`.dsf`), whose header records the whole file's
//! size, and Philips DSDIFF (`.dff`), an IFF-style `FRM8` with 64-bit
//! sizes. Both give the exact length.
//!
//! Chunk layouts follow binal's `dsd_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dsd;

const MAX_LEN: u64 = 16 << 30;

impl Format for Dsd {
    fn name(&self) -> &'static str {
        "dsd"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"DF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        (h.starts_with(b"DSD \x1c\0\0\0\0\0\0\0") && &h[28..32] == b"fmt ")
            || (&h[..4] == b"FRM8" && &h[12..16] == b"DSD " && &h[16..20] == b"FVER")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let (len, data, ext) = if r.array::<4>(start)? == *b"DSD " {
            let size = r.u64le(start + 12)?;
            let meta = r.u64le(start + 20)?;
            let fmt = r.u64le(start + 32)?;
            if fmt != 52 || r.array::<4>(start + 28 + 52)? != *b"data" {
                return why::not(why::FAILED_VALIDATION);
            }
            let data_len = r.u64le(start + 28 + 52 + 4)?;
            let data_end = data_len.saturating_add(28 + 52);
            // Metadata (an ID3 tag), if any, runs from right after the data.
            if data_len < 12 || data_end > size || (meta != 0 && meta != data_end) || (meta == 0 && data_end != size) {
                return why::not(why::FAILED_VALIDATION);
            }
            (size, (28 + 52 + 12, data_end), "dsf")
        } else {
            // Sizes from the file: one past any file is no file.
            let size = r.u64be(start + 4)?.min(MAX_LEN);
            // Chunks inside must tile the form exactly.
            let mut pos = 16u64;
            let mut data = None;
            while pos < 12 + size && pos < avail {
                let id = r.array::<4>(start + pos)?;
                let n = r.u64be(start + pos + 4)?;
                if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') || n > size || pos + 12 + n > 12 + size {
                    return why::not(why::FAILED_VALIDATION);
                }
                if matches!(&id, b"DSD " | b"DST ") {
                    data = Some((pos + 12, pos + 12 + n));
                }
                pos += 12 + n + (n & 1);
            }
            let Some(data) = data else { return why::not(why::FAILED_VALIDATION) };
            (12 + size, data, "dff")
        };
        if len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, ext, Category::Audio, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + data.0, start + data.1) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(len, ext, Category::Audio, check))
    }
}
