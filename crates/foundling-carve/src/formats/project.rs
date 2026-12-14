//! Project files of creative programs: Blender scenes (`.blend`), FL
//! Studio projects (`.flp`) and 3D Studio models (`.3ds`).
//!
//! - **Blender** files are a 12-byte header (pointer size, byte order,
//!   version) and a chain of blocks, each with a code and a length, ending
//!   with an `ENDB` block; the chain must also hold the `DNA1` block that
//!   describes the data. Compressed `.blend` files are gzip (found by the
//!   gzip format and named `.blend` from what's inside); Zstandard ones
//!   aren't recognised as Blender files. Blender 5's new file header isn't
//!   handled.
//! - **FL Studio** projects are an `FLhd` header and an `FLdt` chunk of
//!   recorded length, holding events whose sizes follow from their IDs: they
//!   must fill it exactly, and include the FL Studio version.
//! - **3D Studio** models are one chunk of recorded length whose sub-chunks
//!   must fill it exactly.
//!
//! Written from the formats' public descriptions (Blender's file header and
//! block header; the FLP event encoding; the 3DS chunk tree).

use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Blend;

#[derive(Debug)]
pub struct Flp;

#[derive(Debug)]
pub struct ThreeDs;

const MAX_LEN: u64 = 4 << 30;
const MAX_BLOCKS: u64 = 16 << 20;

/// A block code: two to four capital letters or digits, then zeros.
fn code_ok(c: &[u8]) -> bool {
    let n = c.iter().take_while(|&&b| b != 0).count();
    n >= 2 && c[..n].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) && c[n..].iter().all(|&b| b == 0)
}

impl Format for Blend {
    fn name(&self) -> &'static str {
        "blend"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"B")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"BLENDER")
            && matches!(h[7], b'_' | b'-')
            && matches!(h[8], b'v' | b'V')
            && h[9..12].iter().all(u8::is_ascii_digit)
            && code_ok(&h[12..16])
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 12)?;
        let ptr = if h[7] == b'-' { 8 } else { 4 };
        let be = h[8] == b'V';
        let head = 16 + ptr;
        let mut pos = 12u64;
        let mut dna = false;
        for _ in 0..MAX_BLOCKS {
            let Some(b) = r.bytes(start + pos, 8) else {
                return Some(Carved::new(avail, "blend", Category::Other, Check::DamagedFrom { intact: pos }));
            };
            let len = if be {
                i32::from_be_bytes([b[4], b[5], b[6], b[7]])
            } else {
                i32::from_le_bytes([b[4], b[5], b[6], b[7]])
            };
            if !code_ok(&b[..4]) || len < 0 {
                if pos == 12 {
                    return why::not(why::FAILED_VALIDATION);
                }
                let len = super::open_end(r, start, pos, avail);
                return Some(Carved::new(len, "blend", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            let next = pos + head + len as u64;
            if &b[..4] == b"DNA1" {
                dna = r.array::<4>(start + pos + head) == Some(*b"SDNA");
            }
            if &b[..4] == b"ENDB" {
                // The end block itself cut short is no whole file either.
                let check = if dna && next <= avail { Check::StructureOk } else { Check::DamagedFrom { intact: pos } };
                return Some(Carved::new(next.min(avail), "blend", Category::Other, check));
            }
            if next > avail {
                return Some(Carved::new(avail, "blend", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            pos = next;
        }
        why::not(why::FAILED_VALIDATION)
    }
}

impl Format for Flp {
    fn name(&self) -> &'static str {
        "flp"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"F")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"FLhd\x06\0\0\0") && &h[14..18] == b"FLdt"
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let len = 22 + u64::from(r.u32le(start + 18)?);
        if !(24..=MAX_LEN).contains(&len) {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "flp", Category::Audio, Check::DamagedFrom { intact: avail }));
        }
        let b = r.bytes(start, len as usize)?;
        let mut pos = 22usize;
        // Any byte is an event, so the walk alone could fit noise: the
        // project must also record FL Studio's version (event 199) as text.
        let mut version = false;
        while pos < b.len() {
            if b[pos] == 199 {
                let n = usize::from(*b.get(pos + 1)?);
                version |= (4..0x80).contains(&n)
                    && b.get(pos + 2..pos + 2 + n).is_some_and(|v| {
                        let v = v.strip_suffix(&[0]).unwrap_or(v);
                        v.iter().all(|c| c.is_ascii_digit() || *c == b'.') && v.contains(&b'.')
                    });
            }
            let id = b[pos];
            pos += 1;
            pos += match id {
                0..=63 => 1,
                64..=127 => 2,
                128..=191 => 4,
                _ => {
                    // A variable-length size, then that many bytes.
                    let mut size = 0usize;
                    let mut shift = 0;
                    while let Some(&c) = b.get(pos) {
                        pos += 1;
                        size |= usize::from(c & 0x7F) << shift;
                        shift += 7;
                        if c & 0x80 == 0 || shift > 28 {
                            break;
                        }
                    }
                    size
                }
            };
        }
        if pos != b.len() || !version {
            return Some(Carved::new(len, "flp", Category::Audio, Check::DamagedFrom { intact: 22 }));
        }
        Some(Carved::new(len, "flp", Category::Audio, Check::StructureOk))
    }
}

impl Format for ThreeDs {
    fn name(&self) -> &'static str {
        "3ds"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x4D])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The main chunk, then its version chunk (10 bytes long).
        h[..2] == [0x4D, 0x4D] && h[6..12] == [2, 0, 10, 0, 0, 0] && u32::from_le_bytes([h[2], h[3], h[4], h[5]]) >= 32
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let len = u64::from(r.u32le(start + 2)?);
        if len > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if len > avail {
            return Some(Carved::new(avail, "3ds", Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let mut pos = 6u64;
        let mut n = 0;
        while pos < len {
            let (Some(id), Some(size)) = (r.u16le(start + pos), r.u32le(start + pos + 2)) else { return None };
            let size = u64::from(size);
            // Known top-level chunks: version, editor, keyframer, mesh version.
            if size < 6 || pos + size > len || !matches!(id, 0x0002 | 0x3D3D | 0xB000 | 0x3D3E | 0x0100) {
                return Some(Carved::new(len, "3ds", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            // The editor and keyframer chunks hold chunks that must fill them.
            if matches!(id, 0x3D3D | 0xB000) && !tiles(r, start + pos + 6, start + pos + size) {
                return Some(Carved::new(len, "3ds", Category::Other, Check::DamagedFrom { intact: pos }));
            }
            pos += size;
            n += 1;
        }
        if n < 2 {
            return why::not(why::FAILED_VALIDATION);
        }
        // Mesh data can be any bytes: only another file's start shows.
        let check = match super::foreign_header(r, start + 6, start + len) {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        Some(Carved::new(len, "3ds", Category::Other, check))
    }
}

/// Whether chunks (id, size) fill `from..to` exactly.
fn tiles(r: &Reader<'_>, from: u64, to: u64) -> bool {
    let mut pos = from;
    let mut n = 0u32;
    while pos < to && n < 1 << 20 {
        let Some(size) = r.u32le(pos + 2) else { return false };
        if size < 6 {
            return false;
        }
        pos += u64::from(size);
        n += 1;
    }
    pos == to
}
