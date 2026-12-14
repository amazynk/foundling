//! WavPack (`.wv`): a chain of `wvpk` blocks, each giving its own size, the
//! samples it covers and, in the first, the file's total sample count. The
//! file is complete when the blocks reach that count; an APEv2 or ID3v1 tag
//! may follow and names the file.
//!
//! Block header layout follows binal's `wavpack_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::ape::trailing_tags;
use super::{chain_end_known, stops_at_other_file};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct WavPack;

const MAX_LEN: u64 = 4 << 30;
const FINAL_BLOCK: u32 = 0x1000;

struct Block {
    len: u64,
    total: Option<u64>,
    index: u64,
    samples: u64,
    flags: u32,
}

fn block(h: &[u8]) -> Option<Block> {
    if h.len() < 32 || &h[..4] != b"wvpk" {
        return None;
    }
    let le32 = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
    let size = u64::from(le32(4));
    let version = u16::from_le_bytes([h[8], h[9]]);
    if !(0x402..=0x410).contains(&version) || !(24..=1 << 20).contains(&size) || size % 2 != 0 {
        return None;
    }
    let total = (le32(12) != u32::MAX).then(|| (u64::from(h[11]) << 32) | u64::from(le32(12)));
    Some(Block {
        len: size + 8,
        total,
        index: (u64::from(h[10]) << 32) | u64::from(le32(16)),
        samples: u64::from(le32(20)),
        flags: le32(24),
    })
}

impl Format for WavPack {
    fn name(&self) -> &'static str {
        "wavpack"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"w")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The first block of a file starts at sample 0.
        block(h).is_some_and(|b| b.index == 0)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let first = block(&r.bytes(start, 32)?)?;
        let mut pos = 0u64;
        let mut reached = 0u64;
        let mut last_final = false;
        let mut blocks = 0u32;
        let mut ran_out = false;
        let mut last = 0u64;
        while let Some(b) = r.bytes(start + pos, 32).and_then(|h| block(&h)) {
            if b.index > reached {
                break;
            }
            if pos + b.len > limit {
                ran_out = true;
                break;
            }
            reached = reached.max(b.index + b.samples);
            last_final = b.flags & FINAL_BLOCK != 0;
            blocks += 1;
            last = pos;
            pos += b.len;
            if first.total.is_some_and(|t| reached >= t) && last_final {
                break;
            }
        }
        if blocks < 2 && first.total.is_none_or(|t| reached < t) {
            return why::not(why::TOO_SMALL);
        }
        let complete = match first.total {
            Some(t) => reached == t && last_final,
            None => !ran_out && stops_at_other_file(r, start + last, start + pos).is_none(),
        };
        if !complete {
            return Some(Carved::new(pos, "wv", Category::Audio, Check::DamagedFrom { intact: pos }));
        }
        let (end, tags) = trailing_tags(r, start, pos, limit);
        // Without a total sample count, the blocks just stop.
        let open = first.total.is_none() && !chain_end_known(start + last, start + pos);
        let mut c = Carved::new(end, "wv", Category::Audio, Check::StructureOk).end_uncertain_if(open);
        c.title = tags.title();
        Some(c)
    }
}
