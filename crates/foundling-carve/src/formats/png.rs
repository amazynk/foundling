//! PNG, and its animated and JPEG-carrying siblings MNG and JNG: every
//! chunk carries a CRC, so a carved file verifies itself exactly.

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Png;

const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_LEN: u64 = 1 << 30;

impl Format for Png {
    fn name(&self) -> &'static str {
        "png"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x89])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..8] == SIG && &h[12..16] == b"IHDR"
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        chunks(r, start, "png", b"IEND")
    }
}

/// MNG (animations) and JNG (JPEG with PNG-style alpha).
#[derive(Debug)]
pub struct Mng;

const MNG_SIG: &[u8; 8] = b"\x8aMNG\r\n\x1a\n";
const JNG_SIG: &[u8; 8] = b"\x8bJNG\r\n\x1a\n";

impl Format for Mng {
    fn name(&self) -> &'static str {
        "mng"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x8A, 0x8B])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        (&h[..8] == MNG_SIG && &h[12..16] == b"MHDR") || (&h[..8] == JNG_SIG && &h[12..16] == b"JHDR")
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if r.u8(start)? == 0x8A { chunks(r, start, "mng", b"MEND") } else { chunks(r, start, "jng", b"IEND") }
    }
}

/// Walk CRC-checked chunks after the 8-byte signature up to `last`.
pub(crate) fn chunks(r: &Reader<'_>, start: u64, ext: &'static str, last: &[u8; 4]) -> Option<Carved> {
    let limit = (r.len() - start).min(MAX_LEN);
    let mut pos = 8u64;
    let mut taken = None;
    let mut first = true;
    loop {
        if pos + 12 > limit {
            let c = (!first).then(|| Carved::new(pos, ext, Category::Photo, Check::DamagedFrom { intact: pos }));
            return why::or(c, why::TRUNCATED);
        }
        let len = u64::from(r.u32be(start + pos)?);
        let ty = r.array::<4>(start + pos + 4)?;
        if !ty.iter().all(u8::is_ascii_alphabetic) || len > (1 << 31) || pos + 12 + len > limit {
            let c = (!first).then(|| Carved::new(pos, ext, Category::Photo, Check::DamagedFrom { intact: pos }));
            return why::or(c, why::TRUNCATED);
        }
        let data = r.bytes(start + pos + 4, (len + 4) as usize)?;
        let stored = r.u32be(start + pos + 8 + len)?;
        if crc32fast::hash(&data) != stored {
            let c = (!first).then(|| Carved::new(pos, ext, Category::Photo, Check::DamagedFrom { intact: pos }));
            return why::or(c, why::CHECKSUM);
        }
        if &ty == b"tIME" && len == 7 {
            let d = &data[4..];
            taken = Some(foundling_core::Timestamp {
                year: u16::from_be_bytes([d[0], d[1]]),
                month: d[2],
                day: d[3],
                hour: d[4],
                minute: d[5],
                second: d[6],
                millis: 0,
                utc_offset_minutes: Some(0),
            });
        }
        first = false;
        pos += 12 + len;
        if &ty == last {
            let mut c = Carved::new(pos, ext, Category::Photo, Check::Verified);
            c.taken = taken;
            return Some(c);
        }
    }
}
