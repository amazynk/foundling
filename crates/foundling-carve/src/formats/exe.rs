//! Programs and libraries: Windows (`.exe`, `.dll`, PE), Linux (ELF) and
//! macOS (Mach-O, including universal binaries).
//!
//! - **PE**: the DOS header points to the `PE` header, whose section table
//!   gives each section's place in the file; the file ends with the last
//!   section, the certificate table (signed programs) or the COFF symbol
//!   table, whichever is last. When the header's checksum is set and
//!   matches the whole file, it's verified; a stale one (a program patched
//!   after linking) only makes it `StructureOk`, and damage shows as
//!   another file starting inside. Data appended after the image
//!   (installers' payloads) isn't recorded anywhere: when a known payload
//!   signature follows the image, the file is reported damaged with a
//!   guessed length rather than whole without its payload.
//! - **ELF**: the section header table, usually last, and every section
//!   and segment must lie inside the file; section 0 must be empty and the
//!   section name table must be a string table. Without section headers
//!   (stripped with `sstrip`), the program headers give the end: the
//!   last loaded segment's.
//! - **Mach-O**: the end of the last segment or `__LINKEDIT` data; a
//!   universal binary lists each architecture's slice, each a Mach-O.
//! - For both, data appended after the image (a self-extracting archive's
//!   payload, an AppImage's file system) isn't recorded either: when a
//!   payload or another file starts right at the image's end, or the next
//!   block starts an installer payload, it's damaged with a guessed length
//!   rather than whole without it. Anything else in the rest of the last
//!   block is the cluster's slack, not part of the program: the tables
//!   give its true end (see [`after_image`]).
//!
//! Code can be any bytes, so an intruder in the middle shows only if it
//! hits a header or table. System drives hold many programs, and people
//! seldom need them back, so at most [`MAX_PER_RUN`] of each kind are
//! reported per search. Header layouts follow binal's `executable/pe`,
//! `executable/elf` and `executable/macho` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`) and the formats' specifications.

use super::{GRID, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Pe;

#[derive(Debug)]
pub struct Elf;

#[derive(Debug)]
pub struct MachO;

/// At most this many programs of each kind per search.
pub const MAX_PER_RUN: u64 = 1000;
const MAX_LEN: u64 = 4 << 30;

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Installer-specific payload signatures appended after a program (NSIS,
/// Inno Setup, ARJ SFX): these never start standalone files.
fn installer_overlay(b: &[u8]) -> bool {
    b.get(4..20) == Some(b"\xEF\xBE\xAD\xDENullsoftInst".as_slice())
        || b.starts_with(b"zlb\x1a")
        || b.starts_with(b"rDlPtS")
        || b.starts_with(b"Inno Setup")
        || b.starts_with(b"ARJ_SFX")
}

/// Generic archive or SquashFS payloads appended after a self-extracting
/// program or AppImage: 7-Zip, ZIP, RAR (1.3 to 5), CAB, ARJ, SquashFS.
fn archive_overlay(b: &[u8]) -> bool {
    b.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C])
        || b.starts_with(b"PK\x03\x04")
        || b.starts_with(b"Rar!\x1a\x07")
        || b.starts_with(b"RE~^")
        || b.starts_with(b"MSCF\0\0\0\0")
        || b.starts_with(&[0x60, 0xEA])
        || b.starts_with(b"hsqs")
}

/// Payloads installers and self-extracting archives append after a program.
fn overlay(b: &[u8]) -> bool {
    installer_overlay(b) || archive_overlay(b)
}

/// What follows a program whose structure ends at `end` (relative to
/// `start`), and so its length and verdict. The section and segment
/// tables (ELF) or load commands (Mach-O) give the image's true end, but
/// nothing records data appended after it (a self-extractor's payload,
/// an AppImage's file system), so:
///
/// - a known payload or any other file starting right at `end`, or a
///   known payload at the next block, is appended data: damaged from
///   `end`, with a guessed length, rather than whole without it;
/// - otherwise it's whole at `end`, whatever the rest of the last block
///   holds: on a disk that is the cluster's slack, old bytes of whatever
///   was there before. (Only zeros there, when the input itself ends in
///   that block, are kept: some programs end with a NUL past every
///   section.)
fn after_image(r: &Reader<'_>, start: u64, end: u64, avail: u64) -> (u64, Check) {
    let whole = (end, Check::StructureOk);
    if end >= avail {
        return whole;
    }
    let at_end = r.bytes(start + end, (avail - end).min(32) as usize).unwrap_or_default();
    let block_end = ((start + end).next_multiple_of(GRID) - start).min(avail);
    let appended = overlay(&at_end)
        || <[u8; 32]>::try_from(at_end.as_slice()).is_ok_and(|h| super::any_header(&h))
        || r.bytes(start + block_end, (avail - block_end).min(32) as usize).is_some_and(|b| overlay(&b));
    if !appended {
        if block_end == avail
            && block_end > end
            && r.bytes(start + end, (block_end - end) as usize).is_some_and(|b| b.iter().all(|&x| x == 0))
        {
            return (avail, Check::StructureOk);
        }
        return whole;
    }
    let len = open_end(r, start, end, avail.min(end + (1 << 30)));
    (len, Check::DamagedFrom { intact: end })
}

/// Streaming PE checksum over `start..start+end` (whose 4-byte checksum field
/// starts at `field` bytes into the image), using O(1) memory even for multi-GiB files.
fn pe_checksum_stream(r: &Reader<'_>, start: u64, end: u64, field: u64) -> Option<u32> {
    const CHUNK: u64 = 65_536;
    let mut sum: u64 = 0;
    let mut off = 0u64;
    let field_end = field.saturating_add(4);
    while off < end {
        let n = CHUNK.min(end - off) as usize;
        let mut buf = r.bytes(start.checked_add(off)?, n)?;
        let chunk_end = off + n as u64;
        if off < field_end && chunk_end > field {
            let z_lo = field.saturating_sub(off) as usize;
            let z_hi = (field_end - off).min(n as u64) as usize;
            buf[z_lo..z_hi].fill(0);
        }
        let (words, rest) = buf.as_chunks::<2>();
        for w in words {
            sum += u64::from(u16::from_le_bytes(*w));
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        if let Some(&b) = rest.first() {
            sum += u64::from(b);
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        off = chunk_end;
    }
    sum = (sum & 0xFFFF) + (sum >> 16);
    Some((sum as u32).wrapping_add(end as u32))
}

#[cfg(test)]
fn pe_checksum(data: &[u8], field: usize) -> u32 {
    let mut sum: u64 = 0;
    let (words, rest) = data.as_chunks::<2>();
    for (i, w) in words.iter().enumerate() {
        if i * 2 == field || i * 2 == field + 2 {
            continue;
        }
        sum += u64::from(u16::from_le_bytes(*w));
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    if let Some(&b) = rest.first() {
        sum += u64::from(b);
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum = (sum & 0xFFFF) + (sum >> 16);
    (sum as u32).wrapping_add(data.len() as u32)
}

impl Format for Pe {
    fn name(&self) -> &'static str {
        "pe"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"M")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // `MZ`, a header of at least four paragraphs, and the relocation
        // table where new-style executables put it.
        &h[..2] == b"MZ" && u16::from_le_bytes([h[8], h[9]]) >= 4 && u16::from_le_bytes([h[24], h[25]]) >= 0x40
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    /// `MZ` and two header fields match random data now and then: the
    /// `PE` header, further in, is checked when carving.
    fn weak_header(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let pe = u64::from(r.u32le(start + 0x3C)?);
        if !(0x40..=0x1000).contains(&pe) || r.array::<4>(start + pe)? != *b"PE\0\0" {
            return why::not(why::FAILED_VALIDATION);
        }
        let coff = r.bytes(start + pe + 4, 20)?;
        let sections = usize::from(le16(&coff, 2)?);
        let (symtab, nsyms) = (u64::from(le32(&coff, 8)?), u64::from(le32(&coff, 12)?));
        let opt_size = u64::from(le16(&coff, 16)?);
        let chars = le16(&coff, 18)?;
        let opt_at = pe + 24;
        let opt = r.bytes(start + opt_at, opt_size as usize)?;
        let magic = le16(&opt, 0)?;
        let dirs_at = match magic {
            0x10B => 96usize,
            0x20B => 112usize,
            _ => return why::not(why::FAILED_VALIDATION),
        };
        if sections == 0 || sections > 96 || chars & 2 == 0 {
            // Not an executable image (object files aren't wanted).
            return why::not(why::FAILED_VALIDATION);
        }
        let file_align = u64::from(le32(&opt, 36)?);
        let headers = u64::from(le32(&opt, 60)?);
        let stored_sum = le32(&opt, 64)?;
        let subsystem = le16(&opt, 68)?;
        let ndirs = le32(&opt, dirs_at - 4)?;
        if !file_align.is_power_of_two() || !(0x200..=0x10000).contains(&file_align) && file_align != 0x20 {
            return why::not(why::FAILED_VALIDATION);
        }
        let table = opt_at + opt_size;
        let sec = r.bytes(start + table, 40 * sections)?;
        let mut end = headers.max(table + 40 * sections as u64);
        for s in sec.as_chunks::<40>().0 {
            let (raw_size, raw_at) = (u64::from(le32(s, 16)?), u64::from(le32(s, 20)?));
            if raw_size > 0 {
                end = end.max(raw_at + raw_size);
            }
        }
        // The certificate table (its "address" is a file offset).
        if ndirs > 4 {
            let cert_at = u64::from(le32(&opt, dirs_at + 32)?);
            let cert_size = u64::from(le32(&opt, dirs_at + 36)?);
            if cert_size > 0 {
                end = end.max(cert_at + cert_size);
            }
        }
        // A COFF symbol table and its string table (MinGW builds).
        if symtab > 0 && nsyms > 0 {
            let strings = symtab + 18 * nsyms;
            if let Some(n) = r.u32le(start + strings).filter(|&n| n >= 4 && strings + u64::from(n) <= avail) {
                end = end.max(strings + u64::from(n));
            }
        }
        if end > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        let ext = if chars & 0x2000 != 0 {
            "dll"
        } else if subsystem == 1 {
            "sys"
        } else if (10..=13).contains(&subsystem) {
            "efi"
        } else {
            "exe"
        };
        if end > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let check = if stored_sum != 0 {
            if pe_checksum_stream(r, start, end, opt_at + 64)? == stored_sum {
                Check::Verified
            } else {
                // A stale checksum (a program patched after linking) is
                // common enough not to count as damage on its own.
                match super::foreign_header(r, start + 1, start + end) {
                    Some(at) => Check::DamagedFrom { intact: at - start },
                    None => Check::StructureOk,
                }
            }
        } else {
            Check::StructureOk
        };
        // An installer's payload after the image. Installer-only signatures
        // (NSIS, Inno Setup, ARJ SFX) never start standalone files, so they
        // mark a payload even on a stub whose own checksum matches. Generic
        // archive signatures (ZIP, 7z, RAR, CAB, SquashFS) could simply be the
        // next file on disk after a checksum-verified program, so they only
        // extend an unverified image (and the archive itself is still carved).
        let has_payload = r
            .bytes(start + end, 32)
            .is_some_and(|b| installer_overlay(&b) || (check == Check::StructureOk && archive_overlay(&b)));
        if has_payload {
            let len = open_end(r, start, end + 1, avail.min(end + (1 << 30)));
            return Some(Carved::new(len, ext, Category::Other, Check::DamagedFrom { intact: end }));
        }
        Some(Carved::new(end, ext, Category::Other, check))
    }
}

/// Reads ELF fields of either width and byte order.
struct ElfHead<'a> {
    b: &'a [u8],
    wide: bool,
    be: bool,
}

impl ElfHead<'_> {
    fn u16(&self, at: usize) -> Option<u64> {
        let w: [u8; 2] = self.b.get(at..at + 2)?.try_into().ok()?;
        Some(u64::from(if self.be { u16::from_be_bytes(w) } else { u16::from_le_bytes(w) }))
    }
    fn u32(&self, at: usize) -> Option<u64> {
        let w: [u8; 4] = self.b.get(at..at + 4)?.try_into().ok()?;
        Some(u64::from(if self.be { u32::from_be_bytes(w) } else { u32::from_le_bytes(w) }))
    }
    fn u64(&self, at: usize) -> Option<u64> {
        let w: [u8; 8] = self.b.get(at..at + 8)?.try_into().ok()?;
        Some(if self.be { u64::from_be_bytes(w) } else { u64::from_le_bytes(w) })
    }
    /// A word: 4 bytes in 32-bit files, 8 in 64-bit ones.
    fn word(&self, at32: usize, at64: usize) -> Option<u64> {
        if self.wide { self.u64(at64) } else { self.u32(at32) }
    }
}

impl Format for Elf {
    fn name(&self) -> &'static str {
        "elf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x7F])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let be = h[5] == 2;
        let ty = if be { u16::from_be_bytes([h[16], h[17]]) } else { u16::from_le_bytes([h[16], h[17]]) };
        &h[..4] == b"\x7FELF"
            && matches!(h[4], 1 | 2)
            && matches!(h[5], 1 | 2)
            && h[6] == 1
            && h[9..16].iter().all(|&b| b == 0)
            && matches!(ty, 2 | 3)
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let b = r.bytes(start, 64)?;
        let h = ElfHead { b: &b, wide: b[4] == 2, be: b[5] == 2 };
        let bad = || why::not(why::FAILED_VALIDATION);
        let (phoff, shoff) = (h.word(28, 32)?, h.word(32, 40)?);
        let (ehsize, phentsize, phnum) = (
            h.u16(if h.wide { 52 } else { 40 })?,
            h.u16(if h.wide { 54 } else { 42 })?,
            h.u16(if h.wide { 56 } else { 44 })?,
        );
        let (shentsize, mut shnum, shstrndx) = (
            h.u16(if h.wide { 58 } else { 46 })?,
            h.u16(if h.wide { 60 } else { 48 })?,
            h.u16(if h.wide { 62 } else { 50 })?,
        );
        let (want_eh, want_ph, want_sh) = if h.wide { (64, 56, 64) } else { (52, 32, 40) };
        if h.u32(20)? != 1 || ehsize != want_eh || (phnum > 0 && phentsize != want_ph) {
            return bad();
        }
        let mut end = ehsize;
        if phnum > 0 {
            if phoff < ehsize || phnum > 4096 {
                return bad();
            }
            let ph = r.bytes(start + phoff, (phnum * phentsize) as usize)?;
            let p = ElfHead { b: &ph, wide: h.wide, be: h.be };
            end = end.max(phoff + phnum * phentsize);
            for i in 0..phnum as usize {
                let base = i * phentsize as usize;
                let (off, filesz) =
                    if h.wide { (p.u64(base + 8)?, p.u64(base + 32)?) } else { (p.u32(base + 4)?, p.u32(base + 16)?) };
                if off.checked_add(filesz).is_none_or(|e| e > MAX_LEN) {
                    return bad();
                }
                end = end.max(off + filesz);
            }
        }
        if shoff == 0 {
            // No section headers (a program stripped of them with
            // `sstrip`): the program headers give the end of everything
            // that is loaded, which is all such a program holds.
            if phnum == 0 {
                return bad();
            }
            if end > avail {
                return Some(Carved::new(avail, "elf", Category::Other, Check::DamagedFrom { intact: avail }));
            }
            let (len, check) = after_image(r, start, end, avail);
            return Some(Carved::new(len, "elf", Category::Other, check));
        }
        if shentsize != want_sh || shoff < ehsize || shoff > MAX_LEN {
            return bad();
        }
        let ext = if is_library(r, start, &h, phoff, phnum, phentsize) { "so" } else { "elf" };
        if shoff + shentsize > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail.min(end) }));
        }
        // Section 0 is empty, and in extended numbering holds the count.
        let s0 = r.bytes(start + shoff, shentsize as usize)?;
        let z = ElfHead { b: &s0, wide: h.wide, be: h.be };
        if shnum == 0 {
            shnum = z.word(20, 32)?;
        }
        if shnum == 0 || shnum > 65_536 || shstrndx >= shnum && shstrndx != 0xFFFF {
            return bad();
        }
        let table_end = shoff + shnum * shentsize;
        end = end.max(table_end);
        if table_end > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: shoff }));
        }
        let known = end.min(avail);
        let damaged = |at: u64| Some(Carved::new(known, ext, Category::Other, Check::DamagedFrom { intact: at }));
        if !s0[..(if h.wide { 32 } else { 20 })].iter().all(|&x| x == 0) {
            return damaged(shoff);
        }
        let sh = r.bytes(start + shoff, (shnum * shentsize) as usize)?;
        let s = ElfHead { b: &sh, wide: h.wide, be: h.be };
        for i in 1..shnum as usize {
            let base = i * shentsize as usize;
            let ty = s.u32(base + 4)?;
            let (off, size) = (s.word(base + 16, base + 24)?, s.word(base + 20, base + 32)?);
            // NOBITS sections take no room in the file.
            if ty != 8 && size > 0 {
                if off.checked_add(size).is_none_or(|e| e > MAX_LEN) {
                    return damaged(shoff + base as u64);
                }
                end = end.max(off + size);
            }
            if i as u64 == shstrndx && ty != 3 {
                return damaged(shoff + base as u64);
            }
        }
        if end > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail.min(shoff) }));
        }
        // The section name table starts with an empty name.
        if shstrndx != 0xFFFF && shstrndx > 0 {
            let base = shstrndx as usize * shentsize as usize;
            let off = s.word(base + 16, base + 24)?;
            if r.u8(start + off) != Some(0) {
                return damaged(off);
            }
        }
        let (len, check) = after_image(r, start, end, avail);
        Some(Carved::new(len, ext, Category::Other, check))
    }
}

/// A shared library: a position-independent file with no interpreter.
fn is_library(r: &Reader<'_>, start: u64, h: &ElfHead<'_>, phoff: u64, phnum: u64, phentsize: u64) -> bool {
    if h.u16(16) != Some(3) {
        return false;
    }
    let Some(ph) = r.bytes(start + phoff, (phnum * phentsize) as usize) else { return false };
    let p = ElfHead { b: &ph, wide: h.wide, be: h.be };
    !(0..phnum as usize).any(|i| p.u32(i * phentsize as usize) == Some(3))
}

/// Mach-O magic numbers: (64-bit, big-endian).
fn macho_magic(m: [u8; 4]) -> Option<(bool, bool)> {
    match m {
        [0xFE, 0xED, 0xFA, 0xCE] => Some((false, true)),
        [0xFE, 0xED, 0xFA, 0xCF] => Some((true, true)),
        [0xCE, 0xFA, 0xED, 0xFE] => Some((false, false)),
        [0xCF, 0xFA, 0xED, 0xFE] => Some((true, false)),
        _ => None,
    }
}

impl Format for MachO {
    fn name(&self) -> &'static str {
        "macho"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xFE, 0xCE, 0xCF, 0xCA])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        if h[..4] == [0xCA, 0xFE, 0xBA, 0xBE] || h[..4] == [0xCA, 0xFE, 0xBA, 0xBF] {
            // Universal: a few architectures (a Java class file has its
            // version, 45 or more, here).
            let n = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
            return (1..=16).contains(&n) && macho_cpu(u32::from_be_bytes([h[8], h[9], h[10], h[11]]));
        }
        let Some((_, be)) = macho_magic([h[0], h[1], h[2], h[3]]) else { return false };
        let u = |at: usize| {
            let w = [h[at], h[at + 1], h[at + 2], h[at + 3]];
            if be { u32::from_be_bytes(w) } else { u32::from_le_bytes(w) }
        };
        macho_cpu(u(4)) && matches!(u(12), 1..=12) && (1..=1024).contains(&u(16))
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let m = r.array::<4>(start)?;
        if m == [0xCA, 0xFE, 0xBA, 0xBE] || m == [0xCA, 0xFE, 0xBA, 0xBF] {
            let wide = m[3] == 0xBF;
            let n = u64::from(r.u32be(start + 4)?);
            let entry = if wide { 32 } else { 20 };
            let header = 8 + n * entry;
            let mut end = header;
            let mut ext = "macho";
            for i in 0..n {
                let at = start + 8 + i * entry;
                let (off, size) = if wide {
                    (r.u64be(at + 8)?, r.u64be(at + 16)?)
                } else {
                    (u64::from(r.u32be(at + 8)?), u64::from(r.u32be(at + 12)?))
                };
                if off < header || off.checked_add(size).is_none_or(|e| e > MAX_LEN) {
                    return why::not(why::FAILED_VALIDATION);
                }
                if off + size > avail {
                    return Some(Carved::new(
                        avail,
                        ext,
                        Category::Other,
                        Check::DamagedFrom { intact: off.min(avail) },
                    ));
                }
                let Some(slice) = macho(r, start + off, size) else {
                    return Some(Carved::new(
                        (off + size).max(end).min(avail),
                        ext,
                        Category::Other,
                        Check::DamagedFrom { intact: off },
                    ));
                };
                ext = slice.1;
                end = end.max(off + size);
            }
            let (len, check) = after_image(r, start, end, avail);
            return Some(Carved::new(len, ext, Category::Other, check));
        }
        let (end, ext) = why::or(macho(r, start, avail), why::FAILED_VALIDATION)?;
        if end > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let (len, check) = after_image(r, start, end, avail);
        Some(Carved::new(len, ext, Category::Other, check))
    }
}

fn macho_cpu(cpu: u32) -> bool {
    // x86, ARM, PowerPC, with or without the 64-bit flag.
    matches!(cpu & 0x00FF_FFFF, 7 | 12 | 18) && cpu & 0xFE00_0000 == 0
}

/// One Mach-O file at `at`, at most `max` long: its length (as its load
/// commands say) and extension. The length may exceed `max` (cut off).
fn macho(r: &Reader<'_>, at: u64, max: u64) -> Option<(u64, &'static str)> {
    let (wide, be) = macho_magic(r.array::<4>(at)?)?;
    let hsize = if wide { 32 } else { 28 };
    let h = r.bytes(at, hsize)?;
    let u = |b: &[u8], o: usize| -> Option<u64> {
        let w: [u8; 4] = b.get(o..o + 4)?.try_into().ok()?;
        Some(u64::from(if be { u32::from_be_bytes(w) } else { u32::from_le_bytes(w) }))
    };
    let u8b = |b: &[u8], o: usize| -> Option<u64> {
        let w: [u8; 8] = b.get(o..o + 8)?.try_into().ok()?;
        Some(if be { u64::from_be_bytes(w) } else { u64::from_le_bytes(w) })
    };
    let (filetype, ncmds, sizeofcmds) = (u(&h, 12)?, u(&h, 16)?, u(&h, 20)?);
    if !(1..=12).contains(&filetype)
        || ncmds == 0
        || ncmds > 4096
        || sizeofcmds > 1 << 20
        || hsize as u64 + sizeofcmds > max
    {
        return None;
    }
    let cmds = r.bytes(at + hsize as u64, sizeofcmds as usize)?;
    let mut pos = 0usize;
    let mut end = hsize as u64 + sizeofcmds;
    let align = if wide { 8 } else { 4 };
    for _ in 0..ncmds {
        let (cmd, size) = (u(&cmds, pos)?, u(&cmds, pos + 4)? as usize);
        if size < 8 || size % align != 0 || pos + size > cmds.len() {
            return None;
        }
        let c = &cmds[pos..pos + size];
        let range = match cmd & 0x7FFF_FFFF {
            // LC_SEGMENT, LC_SEGMENT_64: file offset and size.
            0x1 => Some((u(c, 32)?, u(c, 36)?)),
            0x19 => Some((u8b(c, 40)?, u8b(c, 48)?)),
            // LC_SYMTAB: symbols and strings.
            0x2 => {
                let entry = if wide { 16 } else { 12 };
                end = end.max(u(c, 8)? + u(c, 12)? * entry);
                Some((u(c, 16)?, u(c, 20)?))
            }
            // linkedit_data commands: code signature, function starts,
            // data in code, chained fixups, exports trie…
            0x1D | 0x1E | 0x26 | 0x29 | 0x2B | 0x2E | 0x33 | 0x34 => Some((u(c, 8)?, u(c, 12)?)),
            _ => None,
        };
        if let Some((off, len)) = range
            && len > 0
        {
            end = end.max(off.checked_add(len)?);
        }
        pos += size;
    }
    if end > MAX_LEN {
        return None;
    }
    let ext = match filetype {
        6 => "dylib",
        8 => "bundle",
        _ => "macho",
    };
    Some((end, ext))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foundling_block::MemSource;

    use super::*;

    #[test]
    fn streaming_pe_checksum_matches_in_memory_over_multiple_chunks() {
        let mut data = vec![0u8; 150_000];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i.wrapping_mul(37) ^ (i >> 5)) as u8;
        }
        let field = 128usize;
        let expected = pe_checksum(&data, field);
        data[field..field + 4].copy_from_slice(&expected.to_le_bytes());

        let len = data.len() as u64;
        let src = Arc::new(MemSource::new(data));
        let space = crate::SearchSpace::whole(len);
        let r = Reader::new(&*src, &space);
        assert_eq!(pe_checksum_stream(&r, 0, len, field as u64), Some(expected));
    }
}
