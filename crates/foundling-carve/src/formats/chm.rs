//! Windows help files (`.chm`, Microsoft HTML Help).
//!
//! A help file starts with an `ITSF` header pointing to two header
//! sections: the first records the file's size, the second is the
//! directory (`ITSP`). The length is plainly recorded. The pages inside
//! are LZX-compressed, which isn't decoded: an intruder shows only as
//! another file's start at a block boundary. Layout follows binal's
//! `ebook/chm.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::damage_in;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Chm;

const MAX_LEN: u64 = 4 << 30;

impl Format for Chm {
    fn name(&self) -> &'static str {
        "chm"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"I")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // `ITSF`, version 2 or 3 with its header size, and the start of
        // the format's GUID.
        &h[..4] == b"ITSF"
            && matches!((h[4], h[8]), (2, 0x58) | (3, 0x60))
            && h[5..8] == [0, 0, 0]
            && h[9..12] == [0, 0, 0]
            && h[24..32] == [0x10, 0xFD, 0x01, 0x7C, 0xAA, 0x7B, 0xD0, 0x11]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let (s0, s0_len) = (r.u64le(start + 0x38)?, r.u64le(start + 0x40)?);
        let (s1, s1_len) = (r.u64le(start + 0x48)?, r.u64le(start + 0x50)?);
        let hlen = u64::from(r.u32le(start + 8)?);
        if s0 < hlen || s0_len < 0x18 || s1 < hlen || s1_len < 0x54 {
            return why::not(why::FAILED_VALIDATION);
        }
        let sec0 = r.bytes(start + s0, 0x18)?;
        let len = u64::from_le_bytes(sec0[8..16].try_into().ok()?);
        if sec0[..8] != [0xFE, 1, 0, 0, 0, 0, 0, 0] || len > MAX_LEN || len < s1 + s1_len || len < s0 + s0_len {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "chm", Category::Document, Check::DamagedFrom { intact: avail }));
        }
        if r.array::<4>(start + s1)? != *b"ITSP" {
            return Some(Carved::new(len, "chm", Category::Document, Check::DamagedFrom { intact: s1 }));
        }
        let check = match damage_in(r, start + s1 + s1_len, start + len, false) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(len, "chm", Category::Document, check))
    }
}
