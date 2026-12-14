//! Windows metafiles: Enhanced Metafiles (`.emf`) and the older Windows
//! Metafiles (`.wmf`), the vector pictures of clip art and Office.
//!
//! - **EMF** starts with a header record whose ` EMF` signature sits 40
//!   bytes in ([`Format::sig_at`]); it records the file's size and number
//!   of records. Every record (type, size) must chain to exactly that size,
//!   their count must match, and the last must be the end-of-file record.
//! - **WMF** has an optional "placeable" header (with a checksum of its
//!   own), then a header recording the size in 16-bit words. Its records
//!   must chain to exactly that size, ending with the end record.
//!
//! Records hold any bytes (embedded bitmaps), so an intruder inside one
//! shows only as another file's header at a block boundary. An EMF is
//! named from its description (the program and the picture's name).
//! Record layouts follow binal's `media/wmf_emf_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`) and Microsoft's [MS-EMF] and
//! [MS-WMF].

use super::{foreign_header, utf16le};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Emf;

#[derive(Debug)]
pub struct Wmf;

const MAX_LEN: u64 = 256 << 20;
const MAX_RECORDS: u64 = 4 << 20;

/// Damaged at `intact`, or (when the records hold together) whether an
/// intruder shows inside.
fn verdict(r: &Reader<'_>, start: u64, from: u64, len: u64, intact: Option<u64>) -> Check {
    match intact.or_else(|| foreign_header(r, start + from, start + len).map(|a| a - start)) {
        Some(at) => Check::DamagedFrom { intact: at },
        None => Check::StructureOk,
    }
}

impl Format for Emf {
    fn name(&self) -> &'static str {
        "emf"
    }

    fn sig_at(&self) -> u64 {
        40
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b" ")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // ` EMF`, version 1.0, the size, the record count, handles, and a
        // reserved zero.
        let size = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
        let records = u32::from_le_bytes([h[12], h[13], h[14], h[15]]);
        h[..8] == *b" EMF\0\0\x01\0" && size >= 108 && records >= 2 && h[18..20] == [0, 0]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 88)?;
        let u32at = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        let header = u64::from(u32at(4));
        let len = u64::from(u32at(48));
        let count = u64::from(u32at(52));
        if u32at(0) != 1 || header < 88 || header % 4 != 0 || header > len || len > MAX_LEN || count > MAX_RECORDS {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut title = None;
        let (n_desc, off_desc) = (u64::from(u32at(60)), u64::from(u32at(64)));
        if n_desc > 0 && off_desc >= 88 && off_desc + 2 * n_desc <= header {
            let d = r.bytes(start + off_desc, (2 * n_desc) as usize)?;
            // "Program\0Picture\0\0": the picture's name, else the program.
            let mut parts = d.as_chunks::<2>().0.split(|c| *c == [0, 0]).filter(|p| !p.is_empty());
            let (prog, pic) = (parts.next(), parts.next());
            title = pic.or(prog).and_then(|p| utf16le(p.as_flattened()));
        }
        let make = |len: u64, check: Check| {
            let mut c = Carved::new(len, "emf", Category::Photo, check);
            c.title.clone_from(&title);
            Some(c)
        };
        if len > avail {
            return make(avail, Check::DamagedFrom { intact: avail });
        }
        let mut pos = 0u64;
        let mut n = 0u64;
        let mut last = 0u32;
        let mut bad = None;
        while pos < len {
            let (Some(ty), Some(size)) = (r.u32le(start + pos), r.u32le(start + pos + 4)) else { return None };
            let size = u64::from(size);
            if !(1..=122).contains(&ty) || size < 8 || size % 4 != 0 || pos + size > len || n >= count {
                bad = Some(pos);
                break;
            }
            last = ty;
            pos += size;
            n += 1;
        }
        if bad.is_none() && (n != count || last != 14) {
            bad = Some(pos.saturating_sub(8).max(header));
        }
        if bad == Some(0) || n < 2 && bad.is_some() {
            return why::not(why::FAILED_VALIDATION);
        }
        make(len, verdict(r, start, header, len, bad))
    }
}

impl Format for Wmf {
    fn name(&self) -> &'static str {
        "wmf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xD7, 1, 2])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        if h[..4] == [0xD7, 0xCD, 0xC6, 0x9A] {
            let words: Vec<u16> = h[..22].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            let xor = words[..10].iter().fold(0u16, |a, w| a ^ w);
            let t = &h[22..];
            return h[4..6] == [0, 0]
                && xor == words[10]
                && matches!(t[..2], [1 | 2, 0])
                && t[2..4] == [9, 0]
                && matches!(t[4..6], [0, 1 | 3]);
        }
        wmf_header(h)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let lead = if r.array::<4>(start)? == [0xD7, 0xCD, 0xC6, 0x9A] { 22 } else { 0 };
        let h = r.bytes(start + lead, 18)?;
        if !wmf_header(&h) {
            return why::not(why::FAILED_VALIDATION);
        }
        let size = u64::from(u32::from_le_bytes([h[6], h[7], h[8], h[9]])) * 2;
        let max_rec = u64::from(u32::from_le_bytes([h[12], h[13], h[14], h[15]]));
        let len = lead + size;
        if size < 18 + 6 || len > MAX_LEN || max_rec < 3 {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "wmf", Category::Photo, Check::DamagedFrom { intact: avail }));
        }
        let mut pos = lead + 18;
        let mut bad = None;
        let mut n = 0u64;
        loop {
            let (Some(words), Some(func)) = (r.u32le(start + pos), r.u16le(start + pos + 4)) else { return None };
            let rec = u64::from(words) * 2;
            if rec < 6 || u64::from(words) > max_rec || pos + rec > len || n > MAX_RECORDS {
                bad = Some(pos);
                break;
            }
            pos += rec;
            n += 1;
            if func == 0 {
                // The end record: three words, and the end of the file.
                if rec != 6 || pos != len {
                    bad = Some(pos - rec);
                }
                break;
            }
            if pos >= len {
                bad = Some(pos - rec);
                break;
            }
        }
        if n < 2 {
            return why::not(why::FAILED_VALIDATION);
        }
        Some(Carved::new(len, "wmf", Category::Photo, verdict(r, start, lead + 18, len, bad)))
    }
}

/// The standard WMF header: type 1 or 2, nine words long, version 1 or 3,
/// no parameters.
fn wmf_header(h: &[u8]) -> bool {
    matches!(h[..2], [1 | 2, 0]) && h[2..4] == [9, 0] && matches!(h[4..6], [0, 1 | 3]) && h[16..18] == [0, 0]
}
