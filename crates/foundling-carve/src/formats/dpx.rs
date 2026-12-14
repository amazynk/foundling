//! DPX film scans (`.dpx`): the header gives the file's total size in
//! either byte order, and where the image data starts.

use super::foreign_header;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dpx;

impl Format for Dpx {
    fn name(&self) -> &'static str {
        "dpx"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"SX")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        (&h[..4] == b"SDPX" || &h[..4] == b"XPDS") && (&h[8..12] == b"V1.0" || &h[8..12] == b"V2.0") && h[12] == 0
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let be = r.array::<4>(start)? == *b"SDPX";
        let get = |o: u64| {
            r.array::<4>(start + o).map(|b| u64::from(if be { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }))
        };
        let (data, size) = (get(4)?, get(16)?);
        if data < 768 + 640 || data >= size || size > 1 << 30 {
            return why::not(why::FAILED_VALIDATION);
        }
        if size > avail {
            return Some(Carved::new(avail, "dpx", Category::Photo, Check::DamagedFrom { intact: avail }));
        }
        let check = match foreign_header(r, start + data, start + size) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(size, "dpx", Category::Photo, check))
    }
}
