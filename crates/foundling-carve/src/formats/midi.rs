//! Standard MIDI files (`.mid`): an `MThd` chunk saying how many tracks
//! follow, then exactly that many `MTrk` chunks, each ending with the
//! End of Track event. The length is exact.
//!
//! Chunk checks follow binal's `smf_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Midi;

impl Format for Midi {
    fn name(&self) -> &'static str {
        "midi"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let format = u16::from_be_bytes([h[8], h[9]]);
        let tracks = u16::from_be_bytes([h[10], h[11]]);
        &h[..8] == b"MThd\0\0\0\x06"
            && format <= 2
            && tracks >= 1
            && (format != 0 || tracks == 1)
            && &h[14..18] == b"MTrk"
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let tracks = r.u16be(start + 10)?;
        let mut pos = 14u64;
        for _ in 0..tracks {
            if r.array::<4>(start + pos) != Some(*b"MTrk") {
                let c =
                    (pos > 14).then(|| Carved::new(pos, "mid", Category::Audio, Check::DamagedFrom { intact: pos }));
                return why::or(c, why::FAILED_VALIDATION);
            }
            let len = u64::from(r.u32be(start + pos + 4)?);
            if len > 64 << 20 {
                return why::not(why::FAILED_VALIDATION);
            }
            let end = pos + 8 + len;
            if end > avail {
                return Some(Carved::new(avail, "mid", Category::Audio, Check::DamagedFrom { intact: pos }));
            }
            if len < 3 || r.array::<3>(start + end - 3) != Some([0xFF, 0x2F, 0x00]) {
                let c =
                    (pos > 14).then(|| Carved::new(pos, "mid", Category::Audio, Check::DamagedFrom { intact: pos }));
                return why::or(c, why::FAILED_VALIDATION);
            }
            if let Some(at) = foreign_header(r, start + pos + 8, start + end) {
                return Some(Carved::new(end, "mid", Category::Audio, Check::DamagedFrom { intact: at - start }));
            }
            pos = end;
        }
        Some(Carved::new(pos, "mid", Category::Audio, Check::StructureOk))
    }
}
