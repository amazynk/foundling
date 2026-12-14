//! Directory entries: 8.3 short entries, VFAT long-name entries, and how
//! deletion changes them.
//!
//! Every file has a 32-byte short entry: an 11-byte name (8 + 3, space
//! padded), attributes, timestamps, first cluster and size. A long name is
//! stored in up to 20 entries just before it (attribute `0x0F`), 13 UTF-16
//! units each, last part first. Each carries its sequence number and a
//! checksum of the short name, which ties the parts to their short entry.
//!
//! Deleting a file writes `0xE5` over the first byte of the short entry *and*
//! of each long-name entry. That costs the short name its first character and
//! the long-name entries their sequence numbers. The long name's characters
//! and its checksum survive, so:
//!
//! - the long name is read back from the deleted entries in on-disk order,
//!   up to its terminator, and
//! - the short name's first byte is the one value that makes the checksum
//!   match (the checksum is a bijection in that byte), cross-checked against
//!   the long name's own first character.

use foundling_core::Timestamp;

use crate::{time, u16le, u32le};

pub const ENTRY: usize = 32;

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_HIDDEN: u8 = 0x02;
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
pub const ATTR_LONG_NAME: u8 = 0x0F;

/// The first byte of a deleted entry.
pub const DELETED: u8 = 0xE5;
/// A long-name entry's flag for "last (highest-numbered) part".
pub const LAST_LONG_ENTRY: u8 = 0x40;
/// Long names are at most 255 units: 20 entries of 13.
pub const MAX_LFN_ENTRIES: usize = 20;
/// What stands in for a first character nothing can restore.
pub const SUBSTITUTE: u8 = b'_';

/// The short-name checksum stored in every long-name entry.
pub fn short_checksum(name: &[u8; 11]) -> u8 {
    name.iter().fold(0u8, |sum, &b| sum.rotate_right(1).wrapping_add(b))
}

/// How the first character of the name was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstChar {
    /// The entry isn't deleted, so nothing was lost.
    Intact,
    /// Restored from the long name's checksum.
    FromLongName,
    /// Lost; [`SUBSTITUTE`] stands in for it.
    Unknown,
}

/// One file or folder found in a directory, live or deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirItem {
    /// Byte offset of the short entry within the buffer.
    pub offset: usize,
    /// Byte offset of the first long-name entry, when a long name belongs to it.
    pub lfn_offset: Option<usize>,
    pub deleted: bool,
    pub attributes: u8,
    /// The 8.3 name with its first byte restored (or substituted).
    pub short_name: [u8; 11],
    pub first_char: FirstChar,
    pub long_name: Option<String>,
    /// What to show: the long name, or the short name with its case flags.
    pub name: String,
    /// A live long name whose sequence numbers and checksums all matched.
    pub long_name_verified: bool,
    pub first_cluster: u32,
    pub size: u32,
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
}

impl DirItem {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }
}

/// Everything in one directory's bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirContents {
    pub items: Vec<DirItem>,
    /// The volume label entry (only meaningful in the root).
    pub label: Option<String>,
    /// The `.` entry's cluster, when present.
    pub dot: Option<u32>,
    /// The `..` entry's cluster (0 means the root).
    pub dotdot: Option<u32>,
    /// Byte offset of the end-of-directory marker (an entry starting with 0).
    pub end: Option<usize>,
    /// Entries that didn't parse, by byte offset, with why (for the log).
    pub skipped: Vec<(usize, &'static str)>,
}

/// Code page 437, the OEM code page FAT short names default to, bytes 0x80–0xFF.
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{A0}";

fn oem_char(b: u8) -> char {
    if b < 0x80 { char::from(b) } else { CP437_HIGH.chars().nth(usize::from(b - 0x80)).unwrap_or('_') }
}

/// Decode space-padded OEM bytes (a label or one part of a short name).
pub fn oem_string(b: &[u8]) -> String {
    let s: String = b.iter().map(|&c| oem_char(c)).collect();
    s.trim_end_matches(' ').to_string()
}

/// Whether `b` may appear in a short name (uppercase rules: drivers never
/// write lowercase letters there).
pub fn valid_short_char(b: u8) -> bool {
    b >= 0x20 && !b.is_ascii_lowercase() && !b"\"*+,./:;<=>?[\\]|\x7F".contains(&b)
}

/// The short name as shown: `NAME.EXT`, lowercased where the case flags in
/// byte 12 say so (Windows NT and Linux store `readme.txt` that way).
fn short_display(name: &[u8; 11], nt_case: u8) -> String {
    let mut n = *name;
    if n[0] == 0x05 {
        n[0] = DELETED; // 0xE5 is a real character in some code pages
    }
    let mut base = oem_string(&n[..8]);
    let mut ext = oem_string(&n[8..]);
    if nt_case & 0x08 != 0 {
        base = base.to_ascii_lowercase();
    }
    if nt_case & 0x10 != 0 {
        ext = ext.to_ascii_lowercase();
    }
    if ext.is_empty() { base } else { format!("{base}.{ext}") }
}

fn is_lfn(e: &[u8]) -> bool {
    e[11] & 0x3F == ATTR_LONG_NAME
}

/// A long-name entry that is structurally sound: type 0, cluster 0.
fn lfn_well_formed(e: &[u8]) -> bool {
    is_lfn(e) && e[12] == 0 && e[26] == 0 && e[27] == 0
}

fn lfn_units(e: &[u8]) -> impl Iterator<Item = u16> + '_ {
    (1..11).step_by(2).chain((14..26).step_by(2)).chain((28..32).step_by(2)).map(move |o| u16le(e, o))
}

/// Cluster number from an entry: FAT32 adds the high word, which FAT12/16
/// use for other things (OS/2 extended attributes).
pub fn entry_cluster(e: &[u8], fat32: bool) -> u32 {
    let lo = u32::from(u16le(e, 26));
    if fat32 { lo | u32::from(u16le(e, 20)) << 16 } else { lo }
}

/// Whether a short entry is plausible. `strict` is for entries nothing
/// vouches for (deleted ones, or ones found by scanning), where noise must be
/// kept out; live entries are only checked for impossible values.
fn short_entry_ok(e: &[u8], deleted: bool, strict: bool) -> bool {
    let attr = e[11];
    if attr & 0xC0 != 0 || e[12] & !0x18 != 0 {
        return false;
    }
    for (i, &b) in e[..11].iter().enumerate() {
        let ok = match i {
            0 if deleted => true,
            0 => b != b' ' && (b == 0x05 || valid_short_char(b) || (!strict && b.is_ascii_lowercase())),
            _ => valid_short_char(b) || (!strict && b.is_ascii_lowercase()),
        };
        if !ok {
            return false;
        }
    }
    if strict {
        let dates_ok = [16, 18, 24].iter().all(|&o| time::plausible_date(u16le(e, o)));
        if !dates_ok || e[13] > 199 || (attr & ATTR_DIRECTORY != 0 && u32le(e, 28) != 0) {
            return false;
        }
    }
    true
}

/// The live long name ending just before entry `i`: numbered 1, 2, … going
/// backwards, the last one flagged, every checksum matching the short name.
fn live_long_name(entries: &[[u8; ENTRY]], i: usize, short: &[u8; 11]) -> Option<(Vec<u16>, usize)> {
    let sum = short_checksum(short);
    let mut units = Vec::new();
    let mut j = i;
    for k in 1..=MAX_LFN_ENTRIES as u8 {
        let e = entries.get(j.checked_sub(1)?)?;
        if !lfn_well_formed(e) || e[0] == DELETED || e[0] & !LAST_LONG_ENTRY != k || e[13] != sum {
            return None;
        }
        units.extend(lfn_units(e));
        j -= 1;
        if e[0] & LAST_LONG_ENTRY != 0 {
            return terminate(units).map(|u| (u, j));
        }
    }
    None
}

/// Cut a long name at its 0 terminator. What follows it must be `0xFFFF`
/// padding.
fn terminate(mut units: Vec<u16>) -> Option<Vec<u16>> {
    if let Some(p) = units.iter().position(|&u| u == 0) {
        if units[p + 1..].iter().any(|&u| u != 0xFFFF) {
            return None;
        }
        units.truncate(p);
    } else if units.contains(&0xFFFF) {
        return None;
    }
    (!units.is_empty()).then_some(units)
}

/// The deleted long name ending just before entry `i`, plus the short name's
/// first byte recovered from its checksum.
///
/// The sequence numbers are gone, so the parts are taken in on-disk order
/// (nearest first) while they share one checksum, up to the part holding
/// the terminator.
fn deleted_long_name(entries: &[[u8; ENTRY]], i: usize, short: &[u8; 11]) -> Option<(Vec<u16>, usize, u8)> {
    let mut units = Vec::new();
    let mut sum = None;
    let mut j = i;
    while j > 0 && i - j < MAX_LFN_ENTRIES {
        let e = &entries[j - 1];
        if e[0] != DELETED || !lfn_well_formed(e) || sum.is_some_and(|s| s != e[13]) {
            break;
        }
        sum = Some(e[13]);
        let before = units.len();
        units.extend(lfn_units(e));
        j -= 1;
        if units[before..].contains(&0) {
            break;
        }
    }
    let sum = sum?;
    let units = terminate(units)?;
    // Exactly one first byte gives the stored checksum.
    let mut name = *short;
    let first = (0..=255u8).find(|&b| {
        name[0] = b;
        short_checksum(&name) == sum
    })?;
    if !(first == 0x05 || (first != b' ' && valid_short_char(first))) {
        return None;
    }
    name[0] = first;
    let long = String::from_utf16_lossy(&units);
    long_name_fits(&long, &name).then_some((units, j, first))
}

/// Whether `short` could be the short name a driver made for `long`: the
/// first character and the extension must agree. Characters outside ASCII
/// match anything, since their code-page mapping varies.
pub fn long_name_fits(long: &str, short: &[u8; 11]) -> bool {
    let fits = |c: char, b: u8| {
        if !c.is_ascii() {
            return true;
        }
        let u = c.to_ascii_uppercase() as u8;
        if valid_short_char(u) { b == u } else { b == SUBSTITUTE }
    };
    let body = long.trim_start_matches(['.', ' ']);
    let Some(c0) = body.chars().next() else { return false };
    if !fits(c0, short[0]) {
        return false;
    }
    let short_ext: Vec<u8> = short[8..].iter().copied().filter(|&b| b != b' ').collect();
    let long_ext: Vec<char> = match body.rfind('.') {
        Some(p) if p > 0 => body[p + 1..].chars().filter(|&c| c != ' ').take(3).collect(),
        _ => Vec::new(),
    };
    long_ext.len() == short_ext.len() && long_ext.iter().zip(&short_ext).all(|(&c, &b)| fits(c, b))
}

/// Parse a directory's bytes: every live and deleted file and folder, the
/// label, and the `.`/`..` entries. Stops at the end-of-directory marker.
pub fn parse_dir(buf: &[u8], fat32: bool) -> DirContents {
    let entries = buf.as_chunks::<ENTRY>().0;
    let mut out = DirContents::default();
    for (i, e) in entries.iter().enumerate() {
        if e[0] == 0 {
            out.end = Some(i * ENTRY);
            break;
        }
        if is_lfn(e) {
            continue; // read when its short entry is reached
        }
        let deleted = e[0] == DELETED;
        let attr = e[11];
        if attr & ATTR_VOLUME_ID != 0 && attr & ATTR_DIRECTORY == 0 {
            if !deleted && out.label.is_none() && short_entry_ok(e, false, false) {
                out.label = Some(oem_string(&e[..11]));
            }
            continue;
        }
        if !deleted && e[0] == b'.' {
            if &e[..11] == b".          " {
                out.dot = Some(entry_cluster(e, fat32));
            } else if &e[..11] == b"..         " {
                out.dotdot = Some(entry_cluster(e, fat32));
            }
            continue;
        }
        if !short_entry_ok(e, deleted, deleted) {
            out.skipped.push((i * ENTRY, "implausible entry"));
            continue;
        }
        let mut short = [0u8; 11];
        short.copy_from_slice(&e[..11]);

        let (long, lfn_start, first_char) = if deleted {
            match deleted_long_name(entries, i, &short) {
                Some((units, j, first)) => {
                    short[0] = first;
                    (Some(units), Some(j), FirstChar::FromLongName)
                }
                None => {
                    short[0] = SUBSTITUTE;
                    (None, None, FirstChar::Unknown)
                }
            }
        } else {
            match live_long_name(entries, i, &short) {
                Some((units, j)) => (Some(units), Some(j), FirstChar::Intact),
                None => {
                    if i > 0 && is_lfn(&entries[i - 1]) && entries[i - 1][0] != DELETED {
                        out.skipped.push((i * ENTRY, "long name doesn't match its short entry; short name used"));
                    }
                    (None, None, FirstChar::Intact)
                }
            }
        };
        let long_name = long.map(|u| String::from_utf16_lossy(&u));
        let name = long_name.clone().unwrap_or_else(|| short_display(&short, e[12]));
        out.items.push(DirItem {
            offset: i * ENTRY,
            lfn_offset: lfn_start.map(|j| j * ENTRY),
            deleted,
            attributes: attr,
            short_name: short,
            first_char,
            long_name_verified: !deleted && long_name.is_some(),
            long_name,
            name,
            first_cluster: entry_cluster(e, fat32),
            size: u32le(e, 28),
            created: time::decode(u16le(e, 16), u16le(e, 14), e[13]),
            modified: time::decode(u16le(e, 24), u16le(e, 22), 0),
            accessed: time::decode(u16le(e, 18), 0, 0),
        });
    }
    out
}

/// If `buf` is the first cluster of a directory living at `cluster`, the
/// cluster of its parent (from `..`; 0 means the root).
///
/// Every directory but the root starts with `.` (pointing at itself) and
/// `..`, which makes lost folders recognisable in free space.
pub fn dir_head(buf: &[u8], cluster: u32, fat32: bool) -> Option<u32> {
    let (dot, dotdot) = (buf.get(..ENTRY)?, buf.get(ENTRY..2 * ENTRY)?);
    let is_dir = |e: &[u8]| e[11] & ATTR_DIRECTORY != 0 && e[11] & (ATTR_VOLUME_ID | 0xC0) == 0;
    (&dot[..11] == b".          "
        && &dotdot[..11] == b"..         "
        && is_dir(dot)
        && is_dir(dotdot)
        && entry_cluster(dot, fat32) == cluster)
        .then(|| entry_cluster(dotdot, fat32))
}

/// Whether `buf` could be a later cluster of a directory: every slot up to
/// the end marker is a plausible short or long-name entry, and there is at
/// least one. Used to skip data clusters during the lost-folder scan.
pub fn looks_like_dir_cluster(buf: &[u8]) -> bool {
    let mut any = false;
    for e in buf.as_chunks::<ENTRY>().0 {
        if e[0] == 0 {
            break;
        }
        let ok = if &e[..11] == b".          " || &e[..11] == b"..         " {
            e[11] & ATTR_DIRECTORY != 0
        } else if is_lfn(e) {
            let ord = e[0];
            lfn_well_formed(e) && (ord == DELETED || (1..=MAX_LFN_ENTRIES as u8).contains(&(ord & !LAST_LONG_ENTRY)))
        } else {
            short_entry_ok(e, e[0] == DELETED, true)
        };
        if !ok {
            return false;
        }
        any = true;
    }
    any
}

/// Whether a long name begins at the end of `tail` (one directory cluster)
/// and finishes at the start of `head` (another cluster), which ties the two
/// together as consecutive parts of one folder.
///
/// A folder that grows while files are added gets its next cluster wherever
/// free space is, and a long name can straddle the step. Its parts all carry
/// the checksum of the short entry that follows them, so:
///
/// - a live name must have every sequence number and checksum right across
///   the boundary, and
/// - a deleted name (sequence numbers gone) must have parts on *both* sides
///   with one checksum, a terminator in the right part, and a short name that
///   fits it. With no part after the boundary, nothing on the far side would
///   be checked against the near side, so that doesn't count.
pub fn long_name_spans(tail: &[u8], head: &[u8], fat32: bool) -> bool {
    let te = tail.as_chunks::<ENTRY>().0;
    let he = head.as_chunks::<ENTRY>().0;
    if te.is_empty() || has_end_marker(tail) {
        return false;
    }
    let dangling = te.iter().rev().take_while(|e| is_lfn(&e[..])).count();
    let leading = he.iter().take_while(|e| e[0] != 0 && is_lfn(&e[..])).count();
    let Some(short) = he.get(leading) else { return false };
    if dangling == 0 || short[0] == 0 || short[0] == b'.' {
        return false;
    }
    let mut buf = Vec::with_capacity(tail.len() + head.len());
    buf.extend_from_slice(&tail[..te.len() * ENTRY]);
    buf.extend_from_slice(head);
    let at = te.len() * ENTRY + leading * ENTRY;
    let Some(it) = parse_dir(&buf, fat32).items.into_iter().find(|it| it.offset == at) else { return false };
    if it.lfn_offset.is_none_or(|o| o >= te.len() * ENTRY) {
        return false;
    }
    if it.deleted { leading >= 1 && it.first_char == FirstChar::FromLongName } else { it.long_name_verified }
}

/// Whether the directory ends (has an end-of-directory marker) within `buf`.
pub fn has_end_marker(buf: &[u8]) -> bool {
    buf.as_chunks::<ENTRY>().0.iter().any(|e| e[0] == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; ENTRY] {
        let mut e = [0u8; ENTRY];
        e[..11].copy_from_slice(name);
        e[11] = attr;
        e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        e[24..26].copy_from_slice(&((44u16 << 9) | (6 << 5) | 1).to_le_bytes());
        e
    }

    /// Long-name entries for `name`, in on-disk order (last part first).
    fn lfn(name: &str, sum: u8) -> Vec<[u8; ENTRY]> {
        let mut units: Vec<u16> = name.encode_utf16().collect();
        if !units.len().is_multiple_of(13) {
            units.push(0);
            while !units.len().is_multiple_of(13) {
                units.push(0xFFFF);
            }
        }
        let n = units.len() / 13;
        let mut out = Vec::new();
        for k in (0..n).rev() {
            let mut e = [0u8; ENTRY];
            e[0] = (k + 1) as u8 | if k + 1 == n { LAST_LONG_ENTRY } else { 0 };
            e[11] = ATTR_LONG_NAME;
            e[13] = sum;
            let offs = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
            for (slot, &o) in offs.iter().enumerate() {
                e[o..o + 2].copy_from_slice(&units[k * 13 + slot].to_le_bytes());
            }
            out.push(e);
        }
        out
    }

    fn dir(entries: &[[u8; ENTRY]]) -> Vec<u8> {
        let mut v: Vec<u8> = entries.iter().flatten().copied().collect();
        v.resize(v.len() + 64, 0);
        v
    }

    #[test]
    fn checksum_matches_spec_example() {
        // Matches what mtools wrote for "Holiday photo.jpg" (see the FAT tests).
        assert_eq!(short_checksum(b"HOLIDA~1JPG"), 0xAE);
    }

    #[test]
    fn cp437_table_is_complete() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
        assert_eq!(oem_char(0x81), 'ü');
        assert_eq!(oem_char(0xE5), 'σ');
    }

    #[test]
    fn live_long_name_and_case_flags() {
        let sfn = b"HOLIDA~1JPG";
        let mut es = lfn("Holiday photo from the beach.jpg", short_checksum(sfn));
        es.push(short(sfn, ATTR_ARCHIVE, 5, 100));
        let mut lower = short(b"README  TXT", ATTR_ARCHIVE, 9, 10);
        lower[12] = 0x18;
        es.push(lower);
        let d = parse_dir(&dir(&es), true);
        assert_eq!(d.items.len(), 2);
        assert_eq!(d.items[0].name, "Holiday photo from the beach.jpg");
        assert!(d.items[0].long_name_verified);
        assert_eq!(d.items[0].lfn_offset, Some(0));
        assert_eq!(d.items[1].name, "readme.txt");
        assert_eq!(d.items[1].first_cluster, 9);
        assert!(d.end.is_some());
    }

    #[test]
    fn mismatched_live_long_name_is_ignored() {
        let mut es = lfn("Something else.txt", 0x12);
        es.push(short(b"FILE    TXT", ATTR_ARCHIVE, 5, 100));
        let d = parse_dir(&dir(&es), false);
        assert_eq!(d.items[0].name, "FILE.TXT");
        assert!(!d.items[0].long_name_verified);
    }

    #[test]
    fn deleted_entry_recovers_first_char_from_long_name() {
        let sfn = *b"HOLIDA~1JPG";
        let mut es = lfn("Holiday photo.jpg", short_checksum(&sfn));
        es.push(short(&sfn, ATTR_ARCHIVE, 5, 100));
        for e in &mut es {
            e[0] = DELETED;
        }
        let d = parse_dir(&dir(&es), true);
        let it = &d.items[0];
        assert!(it.deleted);
        assert_eq!(it.name, "Holiday photo.jpg");
        assert_eq!(it.first_char, FirstChar::FromLongName);
        assert_eq!(&it.short_name, b"HOLIDA~1JPG");
    }

    #[test]
    fn deleted_entry_without_long_name_gets_substitute() {
        let mut e = short(b"PHOTO   JPG", ATTR_ARCHIVE, 5, 100);
        e[0] = DELETED;
        let d = parse_dir(&dir(&[e]), true);
        assert_eq!(d.items[0].name, "_HOTO.JPG");
        assert_eq!(d.items[0].first_char, FirstChar::Unknown);
    }

    #[test]
    fn stale_long_name_of_another_file_is_not_borrowed() {
        // A deleted long name whose short entry was reused by another
        // deleted file: the checksum always yields *some* first byte, but
        // it doesn't fit the long name.
        let mut es = lfn("zebra.png", short_checksum(b"ZEBRA   PNG"));
        es.push(short(b"MOVIE   MP4", ATTR_ARCHIVE, 5, 100));
        for e in &mut es {
            e[0] = DELETED;
        }
        let d = parse_dir(&dir(&es), true);
        assert_eq!(d.items[0].name, "_OVIE.MP4");
    }

    #[test]
    fn deleted_noise_is_dropped() {
        let mut junk = [0x41u8; ENTRY];
        junk[0] = DELETED;
        junk[11] = 0xFF;
        let mut text = *b"\xE5his is just some text in a file";
        text[0] = DELETED;
        let d = parse_dir(&dir(&[junk, text]), true);
        assert!(d.items.is_empty(), "{:?}", d.items);
    }

    #[test]
    fn dir_heads_and_continuations() {
        let dot = short(b".          ", ATTR_DIRECTORY, 70_000, 0);
        let dotdot = short(b"..         ", ATTR_DIRECTORY, 0, 0);
        let f = short(b"A       TXT", ATTR_ARCHIVE, 70_001, 3);
        let buf = dir(&[dot, dotdot, f]);
        assert_eq!(dir_head(&buf, 70_000, true), Some(0));
        assert_eq!(dir_head(&buf, 70_000 & 0xFFFF, false), Some(0));
        assert_eq!(dir_head(&buf, 5, true), None);
        assert!(looks_like_dir_cluster(&buf));
        assert!(!looks_like_dir_cluster(&[0u8; 512]));
        assert!(!looks_like_dir_cluster(&[0x20u8; 512]));
        let text = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do".repeat(8);
        assert!(!looks_like_dir_cluster(&text));
    }

    #[test]
    fn long_name_fit_rules() {
        assert!(long_name_fits("Holiday photo.jpg", b"HOLIDA~1JPG"));
        assert!(long_name_fits(".bashrc", b"BASHRC     "));
        assert!(long_name_fits("+plus.txt", b"_PLUS   TXT"));
        assert!(long_name_fits("über.txt", b"\x9aBER    TXT"));
        assert!(!long_name_fits("photo.jpg", b"QHOTO   JPG"));
        assert!(!long_name_fits("photo.jpeg", b"PHOTO~1 PNG"));
        assert!(!long_name_fits("noext", b"NOEXT   TXT"));
    }

    /// Two 512-byte clusters with `es` laid across them: the first `at`
    /// entries end the first cluster, the rest start the second.
    fn split(es: &[[u8; ENTRY]], at: usize) -> (Vec<u8>, Vec<u8>) {
        let mut tail = vec![0x20u8; 512];
        let fill = short(b"FILLER  TXT", ATTR_ARCHIVE, 3, 1);
        for i in 0..16 - at {
            tail[i * ENTRY..(i + 1) * ENTRY].copy_from_slice(&fill);
        }
        for (i, e) in es[..at].iter().enumerate() {
            let o = (16 - at + i) * ENTRY;
            tail[o..o + ENTRY].copy_from_slice(e);
        }
        let mut head = dir(&es[at..]);
        head.resize(512, 0);
        (tail, head)
    }

    #[test]
    fn long_names_split_across_clusters() {
        let sfn = *b"HOLIDA~1JPG";
        let mut es = lfn("Holiday photo from the beach.jpg", short_checksum(&sfn)); // 3 parts
        es.push(short(&sfn, ATTR_ARCHIVE, 5, 100));
        // Live: any split point works.
        for at in 1..=3 {
            let (t, h) = split(&es, at);
            assert!(long_name_spans(&t, &h, true), "live split at {at}");
        }
        // Another file's head doesn't continue it.
        let mut other = lfn("Some other file name.txt", short_checksum(b"SOMEOT~1TXT"));
        other.push(short(b"SOMEOT~1TXT", ATTR_ARCHIVE, 9, 1));
        let (t, _) = split(&es, 2);
        let (_, h2) = split(&other, 1);
        assert!(!long_name_spans(&t, &h2, true));
        // Deleted: parts are needed on both sides of the boundary.
        let mut del = es.clone();
        for e in &mut del {
            e[0] = DELETED;
        }
        for at in 1..=2 {
            let (t, h) = split(&del, at);
            assert!(long_name_spans(&t, &h, true), "deleted split at {at}");
        }
        let (t, h) = split(&del, 3);
        assert!(!long_name_spans(&t, &h, true), "only the short entry after the step proves nothing");
        // A folder that ended doesn't continue.
        let (mut t, h) = split(&es, 2);
        t[0] = 0;
        assert!(!long_name_spans(&t, &h, true));
    }

    #[test]
    fn hostile_bytes_never_panic() {
        let mut x = 0x1234_5678_9abc_def0u64;
        for _ in 0..200 {
            let buf: Vec<u8> = (0..4096)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let _ = parse_dir(&buf, true);
            let _ = parse_dir(&buf[..1000], false);
            let _ = looks_like_dir_cluster(&buf);
            let _ = dir_head(&buf[..10], 2, true);
        }
    }
}
