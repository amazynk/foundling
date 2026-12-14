//! WordPerfect documents (`.wpd`), versions 5 and 6 on.
//!
//! WordPerfect 6 and later record the file's length in their 512-byte
//! prefix; that length, with the document area inside it, is taken, and
//! the document area must read like text (at least half letters, digits
//! and spaces; the rest are formatting codes). Old
//! WordPerfect 5 files don't record it: they're reported damaged with a
//! guessed length. Documents can embed pictures, so content isn't checked
//! for other files' headers. Header layout follows binal's
//! `document/wordperfect_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::open_end;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct WordPerfect;

const MAX_LEN: u64 = 256 << 20;

impl Format for WordPerfect {
    fn name(&self) -> &'static str {
        "wordperfect"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xFF])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // A document (product 1, file type 10), version 5 (0) or 6+ (2).
        &h[..4] == b"\xFFWPC" && h[8] == 1 && h[9] == 10 && matches!(h[10], 0 | 2)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 24)?;
        let doc = u64::from(u32::from_le_bytes(h[4..8].try_into().ok()?));
        let index = u16::from_le_bytes([h[14], h[15]]);
        if h[10] == 0 {
            if doc < 16 || doc >= limit {
                return why::not(why::FAILED_VALIDATION);
            }
            let len = open_end(r, start, doc + 1, limit);
            return Some(Carved::new(len, "wpd", Category::Document, Check::DamagedFrom { intact: doc }));
        }
        let len = u64::from(u32::from_le_bytes(h[20..24].try_into().ok()?));
        if (index != 0 && index != 512) || doc < 512 || doc >= len || len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > r.len() - start {
            let avail = r.len() - start;
            return Some(Carved::new(avail, "wpd", Category::Document, Check::DamagedFrom { intact: avail }));
        }
        // The document area is text with function codes between: mostly
        // letters, digits and spaces, as noise isn't.
        let sample = r.bytes(start + doc, (len - doc).min(64 * 1024) as usize)?;
        let good = sample.iter().filter(|c| c.is_ascii_alphanumeric() || **c == b' ').count();
        let check = if good * 2 >= sample.len() { Check::StructureOk } else { Check::DamagedFrom { intact: doc } };
        Some(Carved::new(len, "wpd", Category::Document, check))
    }
}
