//! Apple Core Audio Format (`.caf`): a short header, then chunks with
//! 64-bit sizes, `desc` first. The file has no overall size; it ends after
//! its last chunk, so the chain stops at the first thing that isn't a CAF
//! chunk. A `data` chunk of unknown size (-1) runs to the end of the file:
//! then the end isn't recorded, and the file is reported damaged from
//! where the samples start.

use super::{foreign_header, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Caf;

const MAX_LEN: u64 = 4 << 30;
const CHUNKS: &[&[u8; 4]] = &[
    b"desc", b"data", b"pakt", b"kuki", b"chan", b"mark", b"regn", b"inst", b"midi", b"ovvw", b"peak", b"info",
    b"edct", b"uuid", b"strg", b"umid", b"free", b"lyrc", b"ldsc",
];

impl Format for Caf {
    fn name(&self) -> &'static str {
        "caf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"c")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"caff\0\x01\0\0desc\0\0\0\0\0\0\0\x20")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut pos = 8u64;
        let mut data = None;
        while let Some(ty) = r.array::<4>(start + pos).filter(|_| pos + 12 <= limit) {
            if !CHUNKS.contains(&&ty) {
                break;
            }
            let size = r.u64be(start + pos + 4)?;
            if &ty == b"data" && size == u64::MAX {
                let samples = pos + 12 + 4;
                let len = open_end(r, start, samples, MAX_LEN);
                return Some(Carved::new(len, "caf", Category::Audio, Check::DamagedFrom { intact: samples }));
            }
            let end = (pos + 12).checked_add(size)?;
            if end > limit {
                // Cut off: worth keeping once the samples have begun.
                let intact = if &ty == b"data" { pos + 12 } else { pos };
                let c = (data.is_some() || &ty == b"data")
                    .then(|| Carved::new(limit, "caf", Category::Audio, Check::DamagedFrom { intact }));
                return why::or(c, why::TRUNCATED);
            }
            if &ty == b"data" {
                data = Some((pos + 12, end));
            }
            pos = end;
        }
        let Some((from, to)) = data else { return why::not(why::FAILED_VALIDATION) };
        let check = match foreign_header(r, start + from, start + to) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(pos, "caf", Category::Audio, check))
    }
}
