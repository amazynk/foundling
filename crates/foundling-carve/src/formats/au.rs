//! Sun/NeXT audio (`.au`, `.snd`): a header with the data's offset and size.
//! A size of all ones means "unknown" (written while streaming); then the
//! end isn't recorded and the file is reported damaged from its data.

use super::{foreign_header, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Au;

const MAX_LEN: u64 = 2 << 30;

impl Format for Au {
    fn name(&self) -> &'static str {
        "au"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b".")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let be = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        &h[..4] == b".snd"
            && (24..=4096).contains(&be(4))
            && be(4) % 8 == 0
            && matches!(be(12), 1..=7 | 23..=27)
            && (2000..=384_000).contains(&be(16))
            && (1..=16).contains(&be(20))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let data = u64::from(r.u32be(start + 4)?);
        let size = r.u32be(start + 8)?;
        if size == u32::MAX {
            let len = open_end(r, start, data, MAX_LEN);
            return Some(Carved::new(len, "au", Category::Audio, Check::DamagedFrom { intact: data }));
        }
        let end = data + u64::from(size);
        if size == 0 {
            return why::not(why::EMPTY);
        }
        if end > avail {
            return Some(Carved::new(avail, "au", Category::Audio, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + data, start + end) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(end, "au", Category::Audio, check))
    }
}
