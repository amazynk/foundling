//! Microsoft Access databases: `.mdb` (Jet 3/4, Access 97–2003) and
//! `.accdb` (ACE, Access 2007 on).
//!
//! An Access database is a run of fixed-size pages (2 KiB for Jet 3, 4 KiB
//! after), each starting with its type, but nothing records how many there
//! are. The pages are followed while they look like Access pages (a known
//! type, or blank); the database is reported damaged with that length as a
//! guess, never whole. Opening it in Access (or "Compact and Repair")
//! tells whether it's all there. Header layout follows binal's
//! `database/access_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Access;

const MAX_LEN: u64 = 2 << 30;

impl Format for Access {
    fn name(&self) -> &'static str {
        "access"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..4] == [0, 1, 0, 0] && (&h[4..20] == b"Standard Jet DB\0" || &h[4..20] == b"Standard ACE DB\0") && h[20] <= 6
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 21)?;
        let ace = &h[4..20] == b"Standard ACE DB\0";
        let page: u64 = if h[20] == 0 { 2048 } else { 4096 };
        let ext = if ace { "accdb" } else { "mdb" };
        // Page 1 onwards: a known page type (data, table definition, index,
        // usage map), or a blank page. Trailing blank pages aren't counted.
        let mut last_used = 1u64;
        let mut n = 1u64;
        while (n + 1) * page <= limit {
            let Some(p) = r.bytes(start + n * page, page as usize) else { break };
            let blank = p.iter().all(|&b| b == 0);
            if !blank && !(matches!(p[0], 1..=5) && p[1] == 1) {
                break;
            }
            if !blank {
                last_used = n + 1;
            }
            n += 1;
        }
        if last_used < 3 {
            return why::not(why::TOO_SMALL);
        }
        let len = last_used * page;
        Some(Carved::new(len, ext, Category::Database, Check::DamagedFrom { intact: len }))
    }
}
