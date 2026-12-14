//! Outlook Express mail folders (`.dbx`, Outlook Express 5 and 6).
//!
//! A message folder starts with a fixed magic and class identifier, but
//! its length isn't recorded anywhere this carver can rely on (the layout
//! was never published, only partly worked out). Folders are found and
//! reported damaged, with a guessed length that runs to the first blank
//! block or other file. The signature follows binal's
//! `mail/outlook_express_dbx.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`).

use super::open_end;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dbx;

/// The file magic, the message-folder class, and the rest of its
/// identifier with the 5.5 version marker.
const MAGIC: [u8; 8] = [0xCF, 0xAD, 0x12, 0xFE, 0xC5, 0xFD, 0x74, 0x6F];
const TAIL: &[u8; 20] = b"f\xe3\xd1\x11\x9aN\0\xc0O\xa3\x09\xd4\x05\0\0\0\x05\0\0\0";
const HEADER: u64 = 0x24BC;
const MAX_LEN: u64 = 2 << 30;

impl Format for Dbx {
    fn name(&self) -> &'static str {
        "dbx"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xCF])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..8] == MAGIC && h[8..28] == TAIL[..]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        if limit < HEADER {
            return why::not(why::TRUNCATED);
        }
        let len = open_end(r, start, HEADER, limit);
        Some(Carved::new(len, "dbx", Category::Email, Check::DamagedFrom { intact: HEADER }))
    }
}
