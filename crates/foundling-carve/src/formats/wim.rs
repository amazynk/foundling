//! Windows imaging files (`.wim`, `.esd`, `.swm`): Windows installation
//! and backup images.
//!
//! The 208-byte header points to the lookup table, the XML description,
//! the boot metadata and the integrity table; the (uncompressed) lookup
//! table points to every other resource. The file ends with the last of
//! them: the length is plainly recorded. Resources hold compressed or raw
//! file data, so an intruder shows only as another file's start at a block
//! boundary that isn't a resource's own. Named from the first image's
//! name in the XML. Layout follows binal's `archive/wim_content.rs` (MIT
//! OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::foreign_header_except;
use crate::{Carved, Category, Check, Format, Reader, why};
use sha1::{Digest, Sha1};

#[derive(Debug)]
pub struct Wim;

const MAX_LEN: u64 = 64 << 30;
const MAX_RESOURCES: u64 = 1 << 20;

/// A resource header: flags, offset, size on disk.
fn reshdr(b: &[u8]) -> (u8, u64, u64) {
    let mut size = [0u8; 8];
    size[..7].copy_from_slice(&b[..7]);
    let off = u64::from_le_bytes(b[8..16].try_into().unwrap_or_default());
    (b[7], off, u64::from_le_bytes(size))
}

impl Format for Wim {
    fn name(&self) -> &'static str {
        "wim"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"MSWIM\0\0\0") && h[8..12] == [208, 0, 0, 0]
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        Self::inspect(r, start, None)
    }
}

/// An intact XML description alone says nothing about a splice inside
/// the resources. Require a matching stored digest across each cut.
/// WIM does not cover every byte this way, so keep StructureOk.
pub(crate) fn joined(r: &Reader<'_>, seams: [u64; 2]) -> Option<Carved> {
    Wim::inspect(r, 0, Some(seams))
}

impl Wim {
    fn inspect(r: &Reader<'_>, start: u64, seams: Option<[u64; 2]>) -> Option<Carved> {
        let mut covered = [false; 2];
        let mut budget = r.len();
        let avail = r.len() - start;
        let h = r.bytes(start, 208)?;
        let (part, parts) = (u16::from_le_bytes([h[40], h[41]]), u16::from_le_bytes([h[42], h[43]]));
        if part == 0 || parts == 0 || part > parts {
            return why::not(why::FAILED_VALIDATION);
        }
        let mut end = 208u64;
        let mut starts = Vec::new();
        let mut xml = None;
        for at in [48usize, 72, 96, 124] {
            let (flags, off, size) = reshdr(&h[at..at + 24]);
            if size == 0 {
                continue;
            }
            if off < 208 || off.checked_add(size).is_none_or(|e| e > MAX_LEN) {
                return why::not(why::FAILED_VALIDATION);
            }
            end = end.max(off + size);
            starts.push(start + off);
            if at == 72 {
                xml = Some((off, size));
            }
            // The lookup table, when stored uncompressed: every resource.
            if at == 48 && flags & 4 == 0 && size % 50 == 0 && size / 50 <= MAX_RESOURCES && off + size <= avail {
                let table = r.bytes(start + off, size as usize)?;
                for e in table.as_chunks::<50>().0 {
                    let (kind, roff, rsize) = reshdr(&e[..24]);
                    let rpart = u16::from_le_bytes([e[24], e[25]]);
                    if rpart != part || rsize == 0 {
                        continue;
                    }
                    if roff < 208 || roff.checked_add(rsize).is_none_or(|e| e > MAX_LEN) {
                        return Some(Carved::new(end, "wim", Category::Archive, Check::DamagedFrom { intact: off }));
                    }
                    end = end.max(roff + rsize);
                    starts.push(start + roff);
                    if let Some(cuts) = seams {
                        let spans = cuts.map(|cut| roff < cut && cut < roff + rsize);
                        if spans.contains(&true) {
                            // Only ordinary, uncompressed file data or metadata.
                            let raw = u64::from_le_bytes(e[16..24].try_into().ok()?);
                            if kind & !2 != 0 || raw != rsize || roff + raw > avail {
                                return None;
                            }
                            budget = budget.checked_sub(raw)?;
                            let mut hash = Sha1::new();
                            let mut pos = roff;
                            while pos < roff + raw {
                                let n = (roff + raw - pos).min(64 << 10);
                                hash.update(r.bytes(start + pos, n as usize)?);
                                pos += n;
                            }
                            if hash.finalize()[..] != e[30..50] {
                                return None;
                            }
                            covered[0] |= spans[0];
                            covered[1] |= spans[1];
                        }
                    }
                }
            }
        }
        if xml.is_none() || (seams.is_some() && covered != [true; 2]) {
            return why::not(why::FAILED_VALIDATION);
        }
        let title = xml.filter(|x| x.0 + x.1 <= avail).and_then(|(off, size)| {
            let b = r.bytes(start + off, size.min(64 * 1024) as usize)?;
            image_name(&b)
        });
        let make = |len: u64, check: Check| {
            let mut c = Carved::new(len, "wim", Category::Archive, check);
            c.title.clone_from(&title);
            Some(c)
        };
        if end > avail {
            return make(avail, Check::DamagedFrom { intact: avail });
        }
        // The XML description starts with a byte-order mark.
        if r.u16le(start + xml?.0) != Some(0xFEFF) {
            return make(end, Check::DamagedFrom { intact: xml?.0 });
        }
        starts.sort_unstable();
        match foreign_header_except(r, start + 208, start + end, &starts) {
            Some(at) => make(end, Check::DamagedFrom { intact: at - start }),
            None => make(end, Check::StructureOk),
        }
    }
}

/// The first `<NAME>` in the UTF-16LE XML description.
fn image_name(b: &[u8]) -> Option<String> {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let s = String::from_utf16_lossy(&units);
    let open = s.find("<NAME>")? + 6;
    let close = open + s[open..].find("</NAME>")?;
    let t: String = s[open..close].chars().filter(|c| !c.is_control()).take(100).collect();
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}
