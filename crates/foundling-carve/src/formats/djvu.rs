//! DjVu documents (`.djvu`): scanned books and papers.
//!
//! A DjVu file is an IFF form after an `AT&T` prefix: `AT&TFORM`, the
//! form's length, then `DJVU` (one page) or `DJVM` (several). The length is
//! plainly recorded. Checks: the chunks inside follow one another to
//! exactly the form's end, and a multi-page document's directory points at
//! a `FORM` for each page. The content is compressed, so inside it
//! another file's header at a block boundary is where it was overwritten. Chunk layout follows binal's `ebook/djvu.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::damage_in;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Djvu;

const MAX_LEN: u64 = 2 << 30;
const MAX_CHUNKS: u32 = 1 << 20;

impl Format for Djvu {
    fn name(&self) -> &'static str {
        "djvu"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"A")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..8] == b"AT&TFORM" && matches!(&h[12..16], b"DJVU" | b"DJVM" | b"DJVI")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let size = u64::from(r.u32be(start + 8)?);
        let len = 12 + size + (size & 1);
        if size < 12 || len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "djvu", Category::Document, Check::DamagedFrom { intact: avail }));
        }
        let damaged = |at: u64| Some(Carved::new(len, "djvu", Category::Document, Check::DamagedFrom { intact: at }));
        let multi = r.bytes(start + 12, 4)? == b"DJVM";
        let end = 12 + size;
        let mut pos = 16u64;
        let mut n = 0u32;
        while pos < end {
            n += 1;
            let (Some(id), Some(csize)) = (r.bytes(start + pos, 4), r.u32be(start + pos + 4)) else {
                return damaged(pos);
            };
            let csize = u64::from(csize);
            if n > MAX_CHUNKS || !id.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ') || pos + 8 + csize > end {
                return damaged(pos / 512 * 512);
            }
            if multi && n == 1 && &id[..] == b"DIRM" {
                // The bundled directory: offsets of each page's FORM.
                let d = r.bytes(start + pos + 8, csize.min(1 << 20) as usize)?;
                if d.first().is_some_and(|f| f & 0x80 != 0) {
                    let count = usize::from(u16::from_be_bytes([*d.get(1)?, *d.get(2)?]));
                    for k in 0..count {
                        let o = u64::from(u32::from_be_bytes(d.get(3 + 4 * k..7 + 4 * k)?.try_into().ok()?));
                        if o + 4 > end || r.bytes(start + o, 4).as_deref() != Some(b"FORM") {
                            return damaged(pos / 512 * 512);
                        }
                    }
                }
            }
            pos += 8 + csize + (csize & 1);
        }
        if pos != end + (size & 1) && pos != end {
            return damaged(pos / 512 * 512);
        }
        if let Some(at) = damage_in(r, start + 16, start + end, false) {
            return damaged(at - start);
        }
        Some(Carved::new(len, "djvu", Category::Document, Check::StructureOk))
    }
}
