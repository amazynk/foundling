//! RPM packages (`.rpm`).
//!
//! A package is a 96-byte lead (with the package's name), a signature
//! header, the main header and the compressed payload. The signature
//! header records the size of the main header and payload together, so
//! the length is plainly recorded, and usually an MD5 of them: when it's
//! there and matches, the package is verified. Layout follows binal's
//! `archive/rpm_content.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`)
//! and the RPM file format description.

use md5::{Digest, Md5};

use super::foreign_header_except;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Rpm;

const MAX_LEN: u64 = 8 << 30;
const HEADER_MAGIC: [u8; 8] = [0x8E, 0xAD, 0xE8, 0x01, 0, 0, 0, 0];

/// A header at `at`: its entries (tag, type, offset, count), where its
/// data store starts, and its total length.
fn header(r: &Reader<'_>, at: u64) -> Option<(Vec<[u32; 4]>, u64, u64)> {
    let h = r.bytes(at, 16)?;
    if h[..8] != HEADER_MAGIC {
        return None;
    }
    let n = u64::from(u32::from_be_bytes(h[8..12].try_into().ok()?));
    let size = u64::from(u32::from_be_bytes(h[12..16].try_into().ok()?));
    if n == 0 || n > 65_536 || size > 256 << 20 {
        return None;
    }
    let idx = r.bytes(at + 16, (16 * n) as usize)?;
    let entries: Vec<[u32; 4]> = idx
        .as_chunks::<16>()
        .0
        .iter()
        .map(|e| std::array::from_fn(|i| u32::from_be_bytes([e[4 * i], e[4 * i + 1], e[4 * i + 2], e[4 * i + 3]])))
        .collect();
    if entries.iter().any(|e| u64::from(e[2]) > size || e[1] > 9) {
        return None;
    }
    Some((entries, at + 16 + 16 * n, 16 + 16 * n + size))
}

impl Format for Rpm {
    fn name(&self) -> &'static str {
        "rpm"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xED])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..4] == [0xED, 0xAB, 0xEE, 0xDB]
            && matches!(h[4], 3 | 4)
            && h[6] == 0
            && h[7] <= 1
            && h[10].is_ascii_graphic()
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let lead = r.bytes(start, 96)?;
        if lead[78..80] != [0, 5] {
            return why::not(why::FAILED_VALIDATION);
        }
        let (sig, store, sig_len) = why::or(header(r, start + 96), why::FAILED_VALIDATION)?;
        let main = 96 + sig_len.next_multiple_of(8);
        let value = |tag: u32| sig.iter().find(|e| e[0] == tag).map(|e| store + u64::from(e[2]));
        let size = if let Some(at) = value(270) {
            r.u64be(at)?
        } else if let Some(at) = value(1000) {
            u64::from(r.u32be(at)?)
        } else {
            return why::not(why::FAILED_VALIDATION);
        };
        let len = main + size;
        let Some((_, _, main_len)) = header(r, start + main).filter(|h| h.2 <= size && len <= MAX_LEN) else {
            return why::not(why::FAILED_VALIDATION);
        };
        // The payload (gzip, xz, zstd…) starts where the main header ends.
        let payload = [start + main + main_len];
        let intruder = || foreign_header_except(r, start + main, start + len, &payload);
        let title: String = lead[10..76].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect();
        let make = |len: u64, check: Check| {
            let mut c = Carved::new(len, "rpm", Category::Archive, check);
            c.title = Some(title.clone()).filter(|t| !t.is_empty());
            Some(c)
        };
        if len > avail {
            return make(avail, Check::DamagedFrom { intact: avail });
        }
        if let Some(at) = value(1004) {
            let want = r.bytes(at, 16)?;
            let mut md5 = Md5::new();
            let mut pos = main;
            while pos < len {
                let n = (len - pos).min(1 << 20);
                md5.update(r.bytes(start + pos, n as usize)?);
                pos += n;
            }
            if md5.finalize().as_slice() == want.as_slice() {
                return make(len, Check::Verified);
            }
            let intact = intruder().map_or(main, |a| a - start);
            return make(len, Check::DamagedFrom { intact });
        }
        let check = match intruder() {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        make(len, check)
    }
}
