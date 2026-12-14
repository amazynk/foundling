//! Sigma/Foveon X3F: a header, sections, and at the very end a directory of
//! those sections followed by a pointer back to the directory. The
//! directory is found by its `SECd` mark and accepted only when every
//! section it lists starts with its own `SEC` mark before it, and the
//! pointer right after it points back at it. That gives the exact length.

use super::{foreign_header, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct X3f;

const MAX_LEN: u64 = 256 << 20;

impl Format for X3f {
    fn name(&self) -> &'static str {
        "x3f"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"F")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // Version 2.x to 4.x, little-endian.
        &h[..4] == b"FOVb" && h[4] == 0 && h[5] == 0 && (2..=4).contains(&h[6]) && h[7] == 0
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut from = start + 8;
        while let Some(at) = r.find(from, limit.saturating_sub(from - start), b"SECd") {
            from = at + 4;
            let dir = at - start;
            if !dir.is_multiple_of(4) {
                continue;
            }
            let Some(n) = r.u32le(at + 8).map(u64::from).filter(|n| (1..=64).contains(n)) else { continue };
            let end = dir + 12 + n * 12 + 4;
            if end > limit || r.u32le(start + end - 4).map(u64::from) != Some(dir) {
                continue;
            }
            let Some(entries) = r.bytes(at + 12, (n * 12) as usize) else { continue };
            let ok = entries.as_chunks::<12>().0.iter().all(|e| {
                let off = u64::from(u32::from_le_bytes([e[0], e[1], e[2], e[3]]));
                let len = u64::from(u32::from_le_bytes([e[4], e[5], e[6], e[7]]));
                off >= 8 && off + len <= dir && r.array::<3>(start + off) == Some(*b"SEC")
            });
            if !ok {
                continue;
            }
            let check = match foreign_header(r, start + 0x40, start + dir) {
                Some(at) => Check::DamagedFrom { intact: at - start },
                None => Check::StructureOk,
            };
            let mut c = Carved::new(end, "x3f", Category::RawPhoto, check);
            c.camera = Some("Sigma".into());
            return Some(c);
        }
        // No directory: cut off before it, or overwritten.
        let header = 0x40;
        if limit < header {
            return why::not(why::TRUNCATED);
        }
        let len = open_end(r, start, header, MAX_LEN);
        Some(Carved::new(len, "x3f", Category::RawPhoto, Check::DamagedFrom { intact: header }))
    }
}
