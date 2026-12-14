//! MPEG program streams: `.mpg`/`.mpeg`, DVD `.vob`, and the `.mod`/`.tod`
//! files of JVC/Panasonic camcorders.
//!
//! A pack header, then packets (system header, PES), each with its length,
//! then the next pack, until the program end code `00 00 01 B9`. A stream
//! that reaches the end code is whole. One that just stops (DVD titles
//! split into 1 GB files have no end code) is cut off if it stops at a
//! block boundary where another file starts, or runs off the end; else it
//! is whole only if no block boundary lies inside its last packet or at its
//! end, and its end is uncertain otherwise.
//!
//! Pack and packet framing follow binal's `mpeg_ps_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct MpegPs;

const MAX_LEN: u64 = 8 << 30;

/// The length of a pack header at `b` (at least 14 bytes), if it is one.
fn pack_len(b: &[u8]) -> Option<u64> {
    if b[..4] != [0, 0, 1, 0xBA] {
        return None;
    }
    if b[4] & 0xC4 == 0x44 && b[6] & 4 == 4 && b[8] & 4 == 4 && b[9] & 1 == 1 && b[12] & 3 == 3 && b[13] & 0xF8 == 0xF8
    {
        // MPEG-2: marker bits, then stuffing.
        Some(14 + u64::from(b[13] & 7))
    } else if b[4] & 0xF1 == 0x21 && b[6] & 1 == 1 && b[8] & 1 == 1 && b[9] & 0x80 == 0x80 && b[11] & 1 == 1 {
        // MPEG-1.
        Some(12)
    } else {
        None
    }
}

impl Format for MpegPs {
    fn name(&self) -> &'static str {
        "mpeg-ps"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        pack_len(h).is_some()
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut pos = 0u64;
        let (mut packs, mut packets) = (0u64, 0u64);
        let mut nav = false;
        let mut ended = false;
        let mut ran_out = false;
        let mut last = 0u64;
        while pos < limit {
            let Some(b) = r.bytes(start + pos, 16.min((limit - pos) as usize)).filter(|b| b.len() >= 4) else {
                ran_out = true;
                break;
            };
            if b[..3] != [0, 0, 1] {
                break;
            }
            // The end code is only four bytes: it may be the input's last.
            if b[3] == 0xB9 {
                pos += 4;
                ended = true;
                break;
            }
            if b.len() < 6 {
                ran_out = true;
                break;
            }
            let step = match b[3] {
                0xBA => match (b.len() >= 14).then(|| pack_len(&b)).flatten() {
                    Some(n) => {
                        packs += 1;
                        n
                    }
                    None => break,
                },
                id @ 0xBB..=0xFF => {
                    packets += 1;
                    nav |= id == 0xBF && packs <= 2;
                    6 + u64::from(u16::from_be_bytes([b[4], b[5]]))
                }
                _ => break,
            };
            if pos + step > limit {
                ran_out = true;
                break;
            }
            last = pos;
            pos += step;
        }
        if packets == 0 || (!ended && packs < 4) {
            return why::not(why::TOO_SMALL);
        }
        let other = (!ended).then(|| stops_at_other_file(r, start + last, start + pos)).flatten();
        let check = match (ran_out, other) {
            (_, Some(at)) => Check::DamagedFrom { intact: at - start },
            (true, None) => Check::DamagedFrom { intact: pos },
            (false, None) => Check::StructureOk,
        };
        let open = !ended && !chain_end_known(start + last, start + pos);
        Some(Carved::new(pos, if nav { "vob" } else { "mpg" }, Category::Video, check).end_uncertain_if(open))
    }
}
