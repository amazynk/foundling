//! Flash Video (`.flv`): a 9-byte header, then tags (audio, video, script
//! data), each followed by its own size, which must agree. The tags chain
//! to the end; the `onMetaData` script tag usually records the file size,
//! which then says whether the chain is complete.
//!
//! Tag framing follows binal's `flv_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Flv;

const MAX_LEN: u64 = 8 << 30;
const MIN_TAGS: u32 = 8;

impl Format for Flv {
    fn name(&self) -> &'static str {
        "flv"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"F")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..4] == b"FLV\x01"
            && h[4] & 0xFA == 0
            && h[5..9] == [0, 0, 0, 9]
            && h[9..13] == [0, 0, 0, 0]
            && matches!(h[13] & 0x1F, 8 | 9 | 18)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut pos = 13u64;
        let mut tags = 0u32;
        let mut video = false;
        let mut file_size = None;
        let mut ran_out = false;
        let mut last = pos;
        loop {
            let Some(t) = r.bytes(start + pos, 11).filter(|_| pos + 11 <= limit) else {
                ran_out = pos < limit;
                break;
            };
            let ty = t[0] & 0x1F;
            let size = u64::from(u32::from_be_bytes([0, t[1], t[2], t[3]]));
            if t[0] & 0xC0 != 0 || !matches!(ty, 8 | 9 | 18) || t[8..11] != [0, 0, 0] {
                break;
            }
            let end = pos + 11 + size + 4;
            if end > limit {
                ran_out = true;
                break;
            }
            if r.u32be(start + end - 4).map(u64::from) != Some(11 + size) {
                break;
            }
            if ty == 18 && tags < 2 && size <= 1 << 16 {
                file_size = r.bytes(start + pos + 11, size as usize).and_then(|d| meta_file_size(&d));
            }
            video |= ty == 9;
            tags += 1;
            last = pos;
            pos = end;
        }
        if tags < MIN_TAGS {
            return why::not(why::TOO_SMALL);
        }
        // Some writers leave a stale size; only a larger one says more
        // tags are missing.
        let cut = match file_size {
            Some(s) if s >= pos => s > pos,
            _ => ran_out,
        };
        let check = match (cut, stops_at_other_file(r, start + last, start + pos)) {
            (_, Some(at)) => Check::DamagedFrom { intact: at - start },
            (true, None) => Check::DamagedFrom { intact: pos },
            (false, None) => Check::StructureOk,
        };
        let category = if video { Category::Video } else { Category::Audio };
        // The recorded size, when there is one, says where it ends.
        let known = file_size == Some(pos) || chain_end_known(start + last, start + pos);
        Some(Carved::new(pos, "flv", category, check).end_uncertain_if(!known))
    }
}

/// The `filesize` number in an `onMetaData` script tag.
fn meta_file_size(d: &[u8]) -> Option<u64> {
    let i = d.windows(10).position(|w| w == b"\x00\x08filesize")?;
    let v = d.get(i + 10..i + 19)?;
    if v[0] != 0 {
        return None;
    }
    let n = f64::from_be_bytes(v[1..9].try_into().ok()?);
    (1.0..1e15).contains(&n).then_some(n as u64)
}
