//! Raw DV video (`.dv`), as MiniDV captures save it: frames of 120,000
//! bytes (525/60) or 144,000 bytes (625/50), each a fixed run of 80-byte DIF
//! blocks starting with a header block and then subcode blocks. Frames
//! chain to the end; there is no end marker, so a file that runs off the
//! end or stops at a block boundary where another file starts is reported
//! cut off.

use super::{GRID, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dv;

const MAX_LEN: u64 = 16 << 30;
const MIN_FRAMES: u64 = 10;

/// The frame size a DIF header block announces, if `h` is one.
fn frame_len(h: &[u8]) -> Option<u64> {
    if h.len() < 4 || h[..3] != [0x1F, 0x07, 0x00] || h[3] & 0x7F != 0x3F {
        return None;
    }
    Some(if h[3] & 0x80 != 0 { 144_000 } else { 120_000 })
}

/// Whether `f` is a whole DV frame: DIF sequences of 150 blocks of 80
/// bytes, each block's ID giving the section type its place calls for
/// (header, two subcode, three VAUX, then nine times an audio block and
/// fifteen video blocks) and its sequence number.
fn whole_frame(f: &[u8]) -> bool {
    f.as_chunks::<80>().0.iter().enumerate().all(|(k, b)| {
        let (seq, i) = (k / 150, k % 150);
        let sct = match i {
            0 => 0,
            1 | 2 => 1,
            3..=5 => 2,
            i if (i - 6) % 16 == 0 => 3,
            _ => 4,
        };
        b[0] >> 5 == sct && usize::from(b[1] >> 4) == seq
    })
}

impl Format for Dv {
    fn name(&self) -> &'static str {
        "dv"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x1F])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        frame_len(h).is_some()
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let step = frame_len(&r.bytes(start, 4)?)?;
        let mut pos = 0u64;
        let mut ran_out = false;
        loop {
            let ok = r.bytes(start + pos, 4).and_then(|h| frame_len(&h)) == Some(step)
                && r.array::<3>(start + pos + 80) == Some([0x3F, 0x07, 0x00]);
            if !ok {
                break;
            }
            if pos + step > limit {
                ran_out = true;
                break;
            }
            pos += step;
        }
        if pos < MIN_FRAMES * step {
            return why::not(why::TOO_SMALL);
        }
        let other = stops_at_other_file(r, start + pos - step, start + pos);
        let check = match (ran_out, other) {
            (_, Some(at)) => Check::DamagedFrom { intact: at - start },
            (true, None) => Check::DamagedFrom { intact: pos },
            (false, None) => Check::StructureOk,
        };
        // No end marker: the last frame must hold every DIF block in its
        // place (so no cut fell inside it), and it must not end on a block
        // boundary (where the next piece could have gone elsewhere).
        let known = !(start + pos).is_multiple_of(GRID)
            && r.bytes(start + pos - step, step as usize).is_some_and(|f| whole_frame(&f));
        Some(Carved::new(pos, "dv", Category::Video, check).end_uncertain_if(!known))
    }
}
