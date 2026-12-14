//! Colour profiles (`.icc`, `.icm`).
//!
//! A profile records its size in its first four bytes, then names its
//! class, colour space and connection space, with `acsp` 36 bytes in. Its
//! tag table lists each tag's offset and size, which must lie inside the
//! profile. Version 4 profiles carry an MD5 of themselves (the profile ID):
//! when it's there and matches, the profile is verified. A few profiles
//! that work carry a wrong ID, so one that doesn't match only makes the
//! profile `StructureOk`; damage shows as another file starting inside. Named from its
//! description tag. Header checks follow binal's `media/icc_profile.rs`
//! (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`) and the ICC
//! specification.

use md5::{Digest, Md5};

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Icc;

const MAX_LEN: u64 = 16 << 20;
const CLASSES: [&[u8; 4]; 7] = [b"scnr", b"mntr", b"prtr", b"link", b"spac", b"abst", b"nmcl"];

fn colour_space(s: &[u8]) -> bool {
    const SPACES: [&[u8; 4]; 12] = [
        b"XYZ ",
        b"Lab ",
        b"Luv ",
        b"YCbr",
        b"Yxy ",
        b"RGB ",
        b"GRAY",
        b"HSV ",
        b"HLS ",
        b"CMYK",
        b"CMY ",
        b"\0\0\0\0",
    ];
    // Also nCLR (n colours) and iccMAX's `nc` with a channel count.
    SPACES.iter().any(|x| s == *x) || (s[1..] == *b"CLR" && s[0].is_ascii_hexdigit()) || s[..2] == *b"nc"
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

impl Format for Icc {
    fn name(&self) -> &'static str {
        "icc"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let year = u16::from_be_bytes([h[24], h[25]]);
        let (month, day) = (u16::from_be_bytes([h[26], h[27]]), u16::from_be_bytes([h[28], h[29]]));
        (132..MAX_LEN as u32).contains(&size)
            && matches!(h[8], 2 | 4 | 5)
            && CLASSES.iter().any(|c| h[12..16] == **c)
            && colour_space(&h[16..20])
            && colour_space(&h[20..24])
            && (year == 0 || (1985..=2100).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 132)?;
        let len = u64::from(be32(&h, 0)?);
        let count = u64::from(be32(&h, 128)?);
        if &h[36..40] != b"acsp" || count == 0 || count > 1000 || 132 + 12 * count > len {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "icc", Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let data = r.bytes(start, len as usize)?;
        let mut desc = None;
        for i in 0..count as usize {
            let at = 132 + 12 * i;
            let (sig, off, size) =
                (&data[at..at + 4], u64::from(be32(&data, at + 4)?), u64::from(be32(&data, at + 8)?));
            if off < 132 + 12 * count || off + size > len || size < 8 {
                return Some(Carved::new(len, "icc", Category::Other, Check::DamagedFrom { intact: at as u64 }));
            }
            if sig == b"desc" {
                desc = data.get(off as usize..(off + size) as usize);
            }
        }
        let id = &data[84..100];
        let check = if id.iter().all(|&b| b == 0) {
            Check::StructureOk
        } else {
            // The MD5 of the profile with its flags, rendering intent and
            // ID zeroed.
            let mut copy = data.clone();
            copy[44..48].fill(0);
            copy[64..68].fill(0);
            copy[84..100].fill(0);
            if Md5::digest(&copy).as_slice() == id {
                Check::Verified
            } else {
                // Some working profiles carry a wrong ID: damage shows
                // only as another file starting inside.
                match super::foreign_header(r, start + 1, start + len) {
                    Some(at) => Check::DamagedFrom { intact: at - start },
                    None => Check::StructureOk,
                }
            }
        };
        let mut c = Carved::new(len, "icc", Category::Other, check);
        c.title = desc.and_then(description);
        Some(c)
    }
}

/// The text of a `desc` (v2) or `mluc` (v4) tag.
fn description(t: &[u8]) -> Option<String> {
    let s = match t.get(..4)? {
        b"desc" => {
            let n = be32(t, 8)? as usize;
            let raw = t.get(12..12 + n.min(256))?;
            raw.iter().take_while(|&&b| b != 0).map(|&b| char::from(b)).collect::<String>()
        }
        b"mluc" => {
            let (n, size) = (be32(t, 8)? as usize, be32(t, 12)? as usize);
            if n == 0 || size < 12 {
                return None;
            }
            let (len, off) = (be32(t, 20)? as usize, be32(t, 24)? as usize);
            let raw = t.get(off..off + len.min(512))?;
            let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
            String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
        }
        _ => return None,
    };
    let s: String = s.chars().filter(|c| !c.is_control()).take(100).collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}
