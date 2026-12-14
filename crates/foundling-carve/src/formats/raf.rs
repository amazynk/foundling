//! Fujifilm RAF: a fixed header whose offset/length pairs locate the
//! embedded JPEG preview, the metadata and the raw sensor data.

use crate::tiff;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Raf;

const MAGIC: &[u8; 16] = b"FUJIFILMCCD-RAW ";
const MAX_LEN: u64 = 1 << 30;

impl Format for Raf {
    fn name(&self) -> &'static str {
        "raf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"F")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..16] == MAGIC
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let pair = |o: u64| Some((u64::from(r.u32be(start + o)?), u64::from(r.u32be(start + o + 4)?)));
        let (jpeg_off, jpeg_len) = pair(0x54)?;
        let mut end = 0x70u64;
        for (o, l) in [(jpeg_off, jpeg_len), pair(0x5C)?, pair(0x64)?] {
            if o == 0 || l == 0 {
                continue;
            }
            let e = o.checked_add(l)?;
            if e > limit {
                return None;
            }
            end = end.max(e);
        }
        if r.array::<2>(start + jpeg_off) != Some([0xFF, 0xD8]) {
            return None;
        }
        let model: String = r.bytes(start + 0x1C, 32)?.into_iter().take_while(|&b| b != 0).map(char::from).collect();
        let mut c = Carved::new(end, "raf", Category::RawPhoto, Check::StructureOk);
        let model = model.trim();
        if !model.is_empty() {
            c.camera = Some(format!("Fujifilm {model}"));
        }
        // The date is in the preview JPEG's EXIF block.
        if let Some(head) = r.bytes(start + jpeg_off, 4096.min(jpeg_len as usize))
            && let Some(i) = head.windows(6).position(|w| w == b"Exif\0\0")
            && let Some(info) = tiff::parse(&head[i + 6..], (head.len() - i - 6) as u64)
        {
            c.taken = info.date_original.or(info.date);
        }
        Some(c)
    }
}
