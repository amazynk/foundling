//! Mobipocket and Kindle e-books (`.mobi`, `.azw`, `.azw3`, `.prc`).
//!
//! A Mobipocket book is a Palm database: a 78-byte header (the book's name,
//! then `BOOKMOBI` 60 bytes in), a list of record offsets, then the
//! records. Books written since Mobipocket 6 end with a 4-byte
//! end-of-file record (`E9 8E 0D 0A`), which gives the exact length; a
//! book without one is reported damaged with a guessed length. Checks: the
//! record offsets increase and lie within the file, and the first record
//! holds a MOBI header.
//!
//! The header test sees only the database name, so it's loose ([`Format::weak_header`]);
//! `BOOKMOBI` is checked when carving. Named from the book's full title.
//! Layout follows binal's `ebook/mobipocket.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::tar::{NAME_FIRST, name_head};
use super::{open_end, timestamp_from_secs};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Mobi;

const MAX_LEN: u64 = 1 << 30;
const EOF_RECORD: [u8; 4] = [0xE9, 0x8E, 0x0D, 0x0A];
/// Days from 1904-01-01 (the Palm epoch) to 1970-01-01, negated.
const PALM_EPOCH_DAYS: i64 = -24_107;

impl Format for Mobi {
    fn name(&self) -> &'static str {
        "mobi"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&NAME_FIRST)
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        name_head(h)
    }

    fn weak_header(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if r.bytes(start + 60, 8)?.as_slice() != b"BOOKMOBI" {
            return why::not(why::FAILED_VALIDATION);
        }
        let limit = (r.len() - start).min(MAX_LEN);
        let n = u64::from(r.u16be(start + 76)?);
        if n < 2 {
            return why::not(why::FAILED_VALIDATION);
        }
        let list = r.bytes(start + 78, (n * 8) as usize)?;
        let offsets: Vec<u64> =
            list.as_chunks::<8>().0.iter().map(|e| u64::from(u32::from_be_bytes([e[0], e[1], e[2], e[3]]))).collect();
        if offsets[0] < 78 + n * 8 || offsets.windows(2).any(|w| w[1] <= w[0]) {
            return why::not(why::FAILED_VALIDATION);
        }
        let last = *offsets.last()?;
        // The first record: a PalmDOC header, then the MOBI header.
        let rec0 = offsets[0];
        if r.bytes(start + rec0 + 16, 4)?.as_slice() != b"MOBI" {
            return why::not(why::FAILED_VALIDATION);
        }
        let title = (|| {
            let off = u64::from(r.u32be(start + rec0 + 84)?);
            let len = u64::from(r.u32be(start + rec0 + 88)?).min(512);
            let b = r.bytes(start + rec0 + off, len as usize).filter(|_| rec0 + off + len <= offsets[1])?;
            let s = String::from_utf8_lossy(&b).trim().to_string();
            (!s.is_empty()).then_some(s)
        })();
        let made = r.u32be(start + 36).and_then(|t| {
            // Old writers count from 1904, newer ones from 1970.
            if t & 0x8000_0000 != 0 {
                timestamp_from_secs(i64::from(t), PALM_EPOCH_DAYS)
            } else {
                timestamp_from_secs(i64::from(t), 0)
            }
        });
        let mut c = if last + 4 <= limit && r.bytes(start + last, 4)?.as_slice() == EOF_RECORD {
            Carved::new(last + 4, "mobi", Category::Document, Check::StructureOk)
        } else if last >= limit {
            Carved::new(limit, "mobi", Category::Document, Check::DamagedFrom { intact: limit })
        } else {
            let len = open_end(r, start, last + 1, limit);
            Carved::new(len, "mobi", Category::Document, Check::DamagedFrom { intact: last })
        };
        c.title = title;
        c.taken = made;
        Some(c)
    }
}
