//! CD/DVD images (`.iso`, ISO 9660).
//!
//! An image starts with 32 KiB of system area, often blank (which the
//! carver skips), so it's recognised by its primary volume descriptor,
//! 32 KiB in ([`Format::lead`]). The descriptor records the volume's size
//! in blocks: the length is plainly recorded. Checks: the descriptor's
//! numbers, stored both little- and big-endian, agree; the descriptor set
//! ends with a terminator; the root directory's first entry points back at
//! itself; and the path table starts with the root.
//!
//! The image holds other files, so its content can be any bytes: an image
//! overwritten in the middle can't be told from a whole one, unless the
//! damage hits the structures above. Named from the volume label and dated
//! from the volume's creation date.

use foundling_core::Timestamp;

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Iso;

const LEAD: u64 = 0x8000;
const MAX_LEN: u64 = 128 << 30;

/// A both-endian 32-bit number (little-endian, then big-endian).
fn both32(b: &[u8], at: usize) -> Option<u32> {
    let le = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?);
    let be = u32::from_be_bytes(b.get(at + 4..at + 8)?.try_into().ok()?);
    (le == be).then_some(le)
}

fn both16(b: &[u8], at: usize) -> Option<u16> {
    let le = u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?);
    let be = u16::from_be_bytes(b.get(at + 2..at + 4)?.try_into().ok()?);
    (le == be).then_some(le)
}

/// `YYYYMMDDHHMMSScc` and a time zone in 15-minute steps.
fn date(b: &[u8]) -> Option<Timestamp> {
    let s = std::str::from_utf8(b.get(..14)?).ok()?;
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<u16>().ok();
    let t = Timestamp {
        year: n(0..4)?,
        month: n(4..6)? as u8,
        day: n(6..8)? as u8,
        hour: n(8..10)? as u8,
        minute: n(10..12)? as u8,
        second: n(12..14)? as u8,
        millis: 0,
        utc_offset_minutes: b.get(16).map(|&z| i16::from(z as i8) * 15),
    };
    ((1990..=2100).contains(&t.year) && (1..=12).contains(&t.month) && (1..=31).contains(&t.day) && t.hour < 24)
        .then_some(t)
}

impl Format for Iso {
    fn name(&self) -> &'static str {
        "iso"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[1])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The primary volume descriptor; its system identifier is text.
        h[..8] == [1, b'C', b'D', b'0', b'0', b'1', 1, 0] && h[8..32].iter().all(|&c| (0x20..0x7F).contains(&c))
    }

    fn lead(&self) -> u64 {
        LEAD
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let pvd = r.bytes(start + LEAD, 2048)?;
        let bad = || why::not(why::FAILED_VALIDATION);
        let (Some(blocks), Some(bs), Some(_), Some(ptl)) =
            (both32(&pvd, 80), both16(&pvd, 128), both16(&pvd, 120), both32(&pvd, 132))
        else {
            return bad();
        };
        let bs = u64::from(bs);
        if !matches!(bs, 512 | 1024 | 2048) || pvd[881] != 1 || blocks < 18 {
            return bad();
        }
        let len = u64::from(blocks) * bs;
        if len > MAX_LEN {
            return bad();
        }
        // The descriptor set ends with a terminator.
        let mut at = LEAD + 2048;
        loop {
            let Some(d) = r.bytes(start + at, 7).filter(|_| at + 2048 <= len.min(avail)) else {
                return bad();
            };
            if &d[1..6] != b"CD001" {
                return bad();
            }
            if d[0] == 255 {
                break;
            }
            at += 2048;
            if at > LEAD + 64 * 2048 {
                return bad();
            }
        }
        // The root directory.
        let root = &pvd[156..190];
        let (Some(extent), Some(size)) = (both32(root, 2), both32(root, 10)) else { return bad() };
        let extent = u64::from(extent) * bs;
        if root[0] != 34 || root[25] & 2 == 0 || u64::from(size) < 68 || extent + u64::from(size) > len {
            return bad();
        }
        if len > avail {
            let mut c = Carved::new(avail, "iso", Category::Archive, Check::DamagedFrom { intact: avail });
            c.title = label(&pvd);
            return Some(c);
        }
        let damaged = |at: u64| {
            let mut c = Carved::new(len, "iso", Category::Archive, Check::DamagedFrom { intact: at });
            c.title = label(&pvd);
            Some(c)
        };
        // Its first entry ("."), pointing at itself.
        let dot = r.bytes(start + extent, 34)?;
        if dot[0] < 34 || both32(&dot, 2).map(|e| u64::from(e) * bs) != Some(extent) || dot[32] != 1 || dot[33] != 0 {
            return damaged(extent);
        }
        // The path table's first record is the root.
        let pt = u64::from(u32::from_le_bytes(pvd[140..144].try_into().ok()?)) * bs;
        if ptl < 10 || pt + 10 > len {
            return damaged(LEAD);
        }
        let rec = r.bytes(start + pt, 10)?;
        if rec[0] != 1 || u64::from(u32::from_le_bytes(rec[2..6].try_into().ok()?)) * bs != extent || rec[8] != 0 {
            return damaged(pt);
        }
        let mut c = Carved::new(len, "iso", Category::Archive, Check::StructureOk);
        c.title = label(&pvd);
        c.taken = date(&pvd[813..830]);
        Some(c)
    }
}

/// The volume label, if it's more than a placeholder.
fn label(pvd: &[u8]) -> Option<String> {
    let s: String = pvd[40..72].iter().map(|&c| char::from(c)).collect();
    let s = s.trim().replace('_', " ");
    (!s.is_empty() && !s.eq_ignore_ascii_case("cdrom") && s.chars().all(|c| !c.is_control())).then_some(s)
}
