//! OneNote sections (`.one`) and notebook tables of contents (`.onetoc2`),
//! OneNote 2010 on (MS-ONESTORE).
//!
//! The 1 KiB header names the file type and format by GUID and records the
//! file's expected length. Checks: both GUIDs, and the root file node list
//! it points to starts and ends with that list's magic numbers. The content
//! holds embedded files and pictures as they are, so an overwritten middle
//! can't be told from content unless it hits that list.

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct OneNote;

/// {7B5C52E4-D88C-4DA7-AEB1-5378D02996D3}: a section.
const SECTION: [u8; 16] =
    [0xE4, 0x52, 0x5C, 0x7B, 0x8C, 0xD8, 0xA7, 0x4D, 0xAE, 0xB1, 0x53, 0x78, 0xD0, 0x29, 0x96, 0xD3];
/// {43FF2FA1-EFD9-4C76-9EE2-10EA5722765F}: a table of contents.
const TOC: [u8; 16] = [0xA1, 0x2F, 0xFF, 0x43, 0xD9, 0xEF, 0x76, 0x4C, 0x9E, 0xE2, 0x10, 0xEA, 0x57, 0x22, 0x76, 0x5F];
/// {109ADD3F-911B-49F5-A5D0-1791EDC8AED8}: the revision store format.
const FORMAT: [u8; 16] =
    [0x3F, 0xDD, 0x9A, 0x10, 0x1B, 0x91, 0xF5, 0x49, 0xA5, 0xD0, 0x17, 0x91, 0xED, 0xC8, 0xAE, 0xD8];
const LIST_HEADER: u64 = 0xA456_7AB1_F5F7_F4C4;
const LIST_FOOTER: u64 = 0x8BC2_15C3_8233_BA4B;
const MAX_LEN: u64 = 16 << 30;

impl Format for OneNote {
    fn name(&self) -> &'static str {
        "onenote"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[SECTION[0], TOC[0]])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..16] == SECTION || h[..16] == TOC
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 1024)?;
        if h[48..64] != FORMAT {
            return why::not(why::FAILED_VALIDATION);
        }
        let ext = if h[..16] == SECTION { "one" } else { "onetoc2" };
        let le64 = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap_or_default());
        let len = le64(196);
        let (root, root_len) = (le64(172), u64::from(u32::from_le_bytes(h[180..184].try_into().ok()?)));
        if !(1024..=MAX_LEN).contains(&len) || root < 1024 || root_len < 24 || root + root_len > len {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, ext, Category::Document, Check::DamagedFrom { intact: avail }));
        }
        let head = r.u64le(start + root)?;
        let foot = r.u64le(start + root + root_len - 8)?;
        let check = if head == LIST_HEADER && foot == LIST_FOOTER {
            Check::StructureOk
        } else {
            Check::DamagedFrom { intact: root / 512 * 512 }
        };
        Some(Carved::new(len, ext, Category::Document, check))
    }
}
