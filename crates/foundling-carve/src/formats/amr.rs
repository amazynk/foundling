//! AMR and AMR-WB speech (`.amr`), as phones and voice recorders write it:
//! a magic line, then frames whose one-byte header gives the frame type and
//! so its size. The frames chain to the end; there is no end marker, so a
//! file that runs off the end or stops at a block boundary where another
//! file starts is reported cut off.

use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Amr;

const MAX_LEN: u64 = 256 << 20;
const MIN_FRAMES: u32 = 10;
/// Frame sizes with the header byte, by frame type; 0 for types not allowed.
const NB: [u64; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 0, 0, 0, 0, 0, 0, 1];
const WB: [u64; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 0, 0, 0, 0, 1, 1];

impl Format for Amr {
    fn name(&self) -> &'static str {
        "amr"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"#")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"#!AMR\n") || h.starts_with(b"#!AMR-WB\n")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let wb = r.array::<9>(start)? == *b"#!AMR-WB\n";
        let (mut pos, sizes) = if wb { (9u64, &WB) } else { (6u64, &NB) };
        let mut frames = 0u32;
        let mut ran_out = false;
        let mut last = pos;
        while pos < limit {
            let Some(h) = r.u8(start + pos) else { break };
            // Padding bits zero, and the quality bit set (real recordings).
            let size = sizes[usize::from((h >> 3) & 0xF)];
            if h & 0x83 != 0 || h & 0x04 == 0 || size == 0 {
                break;
            }
            if pos + size > limit {
                ran_out = true;
                break;
            }
            frames += 1;
            last = pos;
            pos += size;
        }
        if frames < MIN_FRAMES {
            return why::not(why::TOO_SMALL);
        }
        let other = stops_at_other_file(r, start + last, start + pos);
        let check = match (ran_out, other) {
            (_, Some(at)) => Check::DamagedFrom { intact: at - start },
            (true, None) => Check::DamagedFrom { intact: pos },
            (false, None) => Check::StructureOk,
        };
        Some(
            Carved::new(pos, "amr", Category::Audio, check)
                .end_uncertain_if(!chain_end_known(start + last, start + pos)),
        )
    }
}
