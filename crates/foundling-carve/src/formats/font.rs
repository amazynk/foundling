//! Fonts: TrueType and OpenType (`.ttf`, `.otf`), collections (`.ttc`),
//! and the web's WOFF and WOFF2 (`.woff`, `.woff2`).
//!
//! - **TrueType/OpenType** start with a table directory: each table's tag,
//!   checksum, offset and length. The file ends with its last table (padded
//!   to four bytes). Every table's checksum is checked: a font whose sums
//!   all match is verified. Real fonts that work fine sometimes carry a
//!   stale checksum (`head`'s, most often, which is ignored), so a sum that
//!   doesn't match makes a font `StructureOk` rather than damaged; only
//!   another file starting inside it shows damage. A collection lists its
//!   fonts, which share tables.
//! - **WOFF** records its total length; each table is stored as it is or
//!   zlib-compressed, with its original length and checksum: every table is
//!   inflated and checked (verified).
//! - **WOFF2** records its total length too; its tables are one Brotli
//!   stream (RFC 7932), which is decoded: a font whose stream decodes to
//!   exactly the size its table directory adds up to (transformed lengths
//!   where a table is transformed), ends exactly where the header's
//!   `totalCompressedSize` says (then at most three zero bytes), and whose
//!   `head` tables carry their magic number has a sound structure, but
//!   isn't verified: Brotli carries no checksum, and in Huffman-coded data
//!   (as measured on CAB's MSZIP and LZX) a changed byte often still
//!   decodes to exactly the recorded sizes. A
//!   stream that fails to decode makes it damaged from about there. The
//!   metadata and private blocks after it are only checked for another
//!   file's start. Transformed `glyf`, `loca` and `hmtx` tables aren't
//!   reconstructed: their transformed form is measured, not checked.
//!
//! Named from the `name` table's full font name; dated from `head`'s
//! modification time (for WOFF2, once its tables decode). Table layouts
//! follow the W3C WOFF2 recommendation for WOFF2, and binal's
//! `media/font_content.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`)
//! and the OpenType and WOFF specifications.

use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;

use super::{GRID, damage_in, timestamp_from_secs};
use crate::decomp::{Limits, Out, Stop, brotli};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Font;

const MAX_LEN: u64 = 64 << 20;
const MAX_TABLES: usize = 128;

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// The OpenType checksum: the sum of big-endian words, zero-padded.
fn checksum(b: &[u8]) -> u32 {
    let (words, rest) = b.as_chunks::<4>();
    let mut sum = words.iter().fold(0u32, |s, w| s.wrapping_add(u32::from_be_bytes(*w)));
    if !rest.is_empty() {
        let mut w = [0u8; 4];
        w[..rest.len()].copy_from_slice(rest);
        sum = sum.wrapping_add(u32::from_be_bytes(w));
    }
    sum
}

/// Whether `h` starts an sfnt table directory.
fn sfnt_header(h: &[u8]) -> bool {
    let Some(n) = be16(h, 4) else { return false };
    let version = &h[..4];
    if !(version == [0, 1, 0, 0] || version == b"OTTO" || version == b"true") || n == 0 || n as usize > MAX_TABLES {
        return false;
    }
    // searchRange = 16 × the largest power of two ≤ n; the others follow.
    let pow = 1u16 << (15 - n.leading_zeros());
    let ok = be16(h, 6) == Some(pow * 16) && be16(h, 8) == Some(pow.trailing_zeros() as u16);
    // Some font tools leave these three zero.
    let zero = be16(h, 6) == Some(0) && be16(h, 8) == Some(0) && be16(h, 10) == Some(0);
    let tag_ok = h.get(12..16).is_some_and(|t| t.iter().all(|&c| (0x20..0x7F).contains(&c)));
    (ok && be16(h, 10) == Some(n * 16 - pow * 16) || zero) && tag_ok
}

/// One table of an sfnt font.
struct Table {
    tag: [u8; 4],
    sum: u32,
    off: u64,
    len: u64,
}

/// The table directory of the font at `at` (relative to `start`).
fn tables(r: &Reader<'_>, start: u64, at: u64) -> Option<Vec<Table>> {
    let h = r.bytes(start + at, 12)?;
    let n = usize::from(be16(&h, 4)?);
    let dir = r.bytes(start + at + 12, 16 * n)?;
    let mut out = Vec::with_capacity(n);
    for e in dir.as_chunks::<16>().0 {
        let tag = [e[0], e[1], e[2], e[3]];
        if !tag.iter().all(|&c| (0x20..0x7F).contains(&c)) {
            return None;
        }
        let off = u64::from(be32(e, 8)?);
        let len = u64::from(be32(e, 12)?);
        // In a collection, tables may sit anywhere after the headers.
        if off < 12 || off + len > MAX_LEN {
            return None;
        }
        out.push(Table { tag, sum: be32(e, 4)?, off, len });
    }
    Some(out)
}

/// The full name (ID 4, else the family, ID 1) from a `name` table.
fn font_name(t: &[u8]) -> Option<String> {
    let count = usize::from(be16(t, 2)?);
    let strings = usize::from(be16(t, 4)?);
    let mut best: Option<(u8, String)> = None;
    for i in 0..count.min(512) {
        let rec = t.get(6 + 12 * i..18 + 12 * i)?;
        let (platform, id) = (be16(rec, 0)?, be16(rec, 6)?);
        let (len, off) = (usize::from(be16(rec, 8)?), usize::from(be16(rec, 10)?));
        let rank = match id {
            4 => 2,
            1 => 1,
            _ => continue,
        };
        let Some(raw) = t.get(strings + off..strings + off + len) else { continue };
        let s = match platform {
            0 | 3 => {
                let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                String::from_utf16_lossy(&units)
            }
            1 => raw.iter().map(|&c| char::from(c)).collect(),
            _ => continue,
        };
        let s: String = s.chars().filter(|c| !c.is_control()).take(100).collect();
        let s = s.trim().to_string();
        if !s.is_empty() && best.as_ref().is_none_or(|b| rank > b.0) {
            best = Some((rank, s));
        }
    }
    best.map(|b| b.1)
}

/// Name and date from a font's `name` and `head` tables.
fn describe(c: &mut Carved, name: Option<&[u8]>, head: Option<&[u8]>) {
    c.title = name.and_then(font_name);
    if let Some(h) = head
        && let Some(m) = h.get(28..36)
    {
        let secs = i64::from_be_bytes(m.try_into().unwrap_or_default());
        // LONGDATETIME counts from 1904-01-01.
        c.taken = timestamp_from_secs(secs, -24_107);
    }
}

impl Format for Font {
    fn name(&self) -> &'static str {
        "font"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"\0Otw")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        if &h[..4] == b"ttcf" {
            let n = be32(h, 8).unwrap_or(0);
            return matches!(be32(h, 4), Some(0x0001_0000 | 0x0002_0000)) && (1..=256).contains(&n);
        }
        if &h[..4] == b"wOFF" || &h[..4] == b"wOF2" {
            let flavor = &h[4..8];
            let flavor_ok = flavor == [0, 1, 0, 0] || flavor == b"OTTO" || flavor == b"true" || flavor == b"ttcf";
            let n = be16(h, 12).unwrap_or(0);
            return flavor_ok && n > 0 && n as usize <= MAX_TABLES && be16(h, 14) == Some(0);
        }
        sfnt_header(h)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let magic = r.array::<4>(start)?;
        match &magic {
            b"wOFF" => woff(r, start),
            b"wOF2" => woff2(r, start),
            b"ttcf" => sfnt(r, start, true),
            _ => sfnt(r, start, false),
        }
    }
}

/// TrueType/OpenType, or a collection of them.
fn sfnt(r: &Reader<'_>, start: u64, collection: bool) -> Option<Carved> {
    let avail = r.len() - start;
    let fonts: Vec<u64> = if collection {
        let h = r.bytes(start, 12)?;
        let n = be32(&h, 8)? as usize;
        let offs = r.bytes(start + 12, 4 * n)?;
        offs.as_chunks::<4>().0.iter().map(|o| u64::from(u32::from_be_bytes(*o))).collect()
    } else {
        vec![0]
    };
    let mut all: Vec<Table> = Vec::new();
    let mut otf = false;
    for &f in &fonts {
        let h = r.bytes(start + f, 16)?;
        if !sfnt_header(&h) {
            return why::not(why::FAILED_VALIDATION);
        }
        otf |= &h[..4] == b"OTTO";
        let t = why::or(tables(r, start, f), why::FAILED_VALIDATION)?;
        // Every font has these.
        let has = |tag: &[u8; 4]| t.iter().any(|x| &x.tag == tag);
        if !has(b"cmap") && !has(b"head") && !has(b"bhed") {
            return why::not(why::FAILED_VALIDATION);
        }
        for x in t {
            if !all.iter().any(|y| y.off == x.off && y.tag == x.tag) {
                all.push(x);
            }
        }
    }
    let mut end = all.iter().map(|t| t.off + t.len).max()?;
    if collection {
        // Version 2 may have a signature (`DSIG`) after the fonts.
        let h = r.bytes(start, 12 + 4 * fonts.len() + 12)?;
        if be32(&h, 4) == Some(0x0002_0000) && &h[12 + 4 * fonts.len()..16 + 4 * fonts.len()] == b"DSIG" {
            let len = u64::from(be32(&h, 16 + 4 * fonts.len())?);
            let off = u64::from(be32(&h, 20 + 4 * fonts.len())?);
            end = end.max(off + len);
        }
    }
    // Tables are padded to four bytes; the last one usually is too.
    let padded = end.next_multiple_of(4);
    if padded > end
        && padded <= avail
        && r.bytes(start + end, (padded - end) as usize).is_some_and(|p| p.iter().all(|&b| b == 0))
    {
        end = padded;
    }
    let ext = if collection {
        "ttc"
    } else if otf {
        "otf"
    } else {
        "ttf"
    };
    if end > avail {
        return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail }));
    }
    all.sort_by_key(|t| t.off);
    let mut name = None;
    let mut head = None;
    // Tables whose checksum doesn't match. Font tools often leave
    // `head`'s own stale, so it isn't counted.
    let mut stale = Vec::new();
    for t in &all {
        let b = r.bytes(start + t.off, t.len as usize)?;
        let mut sum = checksum(&b);
        if &t.tag == b"head" && b.len() >= 12 {
            sum = sum.wrapping_sub(u32::from_be_bytes(b[8..12].try_into().ok()?));
        }
        if sum != t.sum && &t.tag != b"head" {
            stale.push((t.off, t.len));
        }
        match &t.tag {
            b"name" => name = Some(b),
            b"head" => head = Some(b),
            _ => {}
        }
    }
    // A stale checksum is common in fonts that work, so it isn't damage on
    // its own: only another file's start inside such a table is. (Tables
    // whose sums match may hold whole pictures, as colour emoji do.)
    let intruder = stale.iter().find_map(|&(off, len)| damage_in(r, start + off, start + off + len, false));
    let check = match intruder {
        Some(at) => Check::DamagedFrom { intact: at - start },
        None if stale.is_empty() => Check::Verified,
        None => Check::StructureOk,
    };
    let mut c = Carved::new(end, ext, Category::Other, check);
    describe(&mut c, name.as_deref(), head.as_deref());
    Some(c)
}

/// WOFF 1: every table inflated and checked.
fn woff(r: &Reader<'_>, start: u64) -> Option<Carved> {
    let avail = r.len() - start;
    let h = r.bytes(start, 44)?;
    let len = u64::from(be32(&h, 8)?);
    let n = usize::from(be16(&h, 12)?);
    if len < 44 + 20 * n as u64 || len > MAX_LEN {
        return why::not(why::FAILED_VALIDATION);
    }
    let dir = r.bytes(start + 44, 20 * n)?;
    let mut ends = vec![44 + 20 * n as u64];
    // Metadata and private data blocks.
    for (o, l) in [(24, 28), (36, 40)] {
        let (off, size) = (u64::from(be32(&h, o)?), u64::from(be32(&h, l)?));
        if size > 0 {
            if off + size > len {
                return why::not(why::FAILED_VALIDATION);
            }
            ends.push(off + size);
        }
    }
    let mut entries = Vec::with_capacity(n);
    for e in dir.as_chunks::<20>().0 {
        let tag = [e[0], e[1], e[2], e[3]];
        let (off, comp, orig, sum) =
            (u64::from(be32(e, 4)?), u64::from(be32(e, 8)?), u64::from(be32(e, 12)?), be32(e, 16)?);
        if !tag.iter().all(|&c| (0x20..0x7F).contains(&c)) || comp > orig || off + comp > len {
            return why::not(why::FAILED_VALIDATION);
        }
        ends.push(off + comp);
        entries.push((tag, off, comp, orig, sum));
    }
    // The blocks fill the file, up to four bytes of padding.
    if ends.iter().max().is_none_or(|&e| e + 4 <= len) {
        return why::not(why::FAILED_VALIDATION);
    }
    if len > avail {
        return Some(Carved::new(avail, "woff", Category::Other, Check::DamagedFrom { intact: avail }));
    }
    let (mut name, mut head) = (None, None);
    for (tag, off, comp, orig, sum) in entries {
        let raw = r.bytes(start + off, comp as usize)?;
        let data = if comp < orig { decompress_to_vec_zlib_with_limit(&raw, orig as usize).ok() } else { Some(raw) };
        let good = data.as_ref().is_some_and(|d| {
            let mut s = checksum(d);
            if &tag == b"head" && d.len() >= 12 {
                s = s.wrapping_sub(u32::from_be_bytes([d[8], d[9], d[10], d[11]]));
            }
            d.len() as u64 == orig && s == sum
        });
        if !good {
            let intact = damage_in(r, start + off, start + off + comp, false).map_or(off, |a| a - start);
            return Some(Carved::new(len, "woff", Category::Other, Check::DamagedFrom { intact }));
        }
        match &tag {
            b"name" => name = data,
            b"head" => head = data,
            _ => {}
        }
    }
    let mut c = Carved::new(len, "woff", Category::Other, Check::Verified);
    describe(&mut c, name.as_deref(), head.as_deref());
    Some(c)
}

/// A WOFF2 `UIntBase128`.
fn base128(b: &[u8], pos: &mut usize) -> Option<u32> {
    let mut v: u32 = 0;
    for i in 0..5 {
        let c = *b.get(*pos)?;
        *pos += 1;
        if i == 0 && c == 0x80 {
            return None;
        }
        v = v.checked_mul(128)?.checked_add(u32::from(c & 0x7F))?;
        if c & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// A WOFF2 `255UInt16`.
fn uint255(b: &[u8], pos: &mut usize) -> Option<u16> {
    let mut next = || -> Option<u16> {
        let v = *b.get(*pos)?;
        *pos += 1;
        Some(u16::from(v))
    };
    Some(match next()? {
        253 => {
            let hi = next()?;
            (hi << 8) | next()?
        }
        254 => 506 + next()?,
        255 => 253 + next()?,
        c => c,
    })
}

/// WOFF2's known table tags, by the flag byte's low six bits (63: the tag
/// follows).
const KNOWN_TAGS: [&[u8; 4]; 63] = [
    b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm", b"glyf", b"loca",
    b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp", b"hdmx", b"kern", b"LTSH", b"PCLT", b"VDMX", b"vhea",
    b"vmtx", b"BASE", b"GDEF", b"GPOS", b"GSUB", b"EBSC", b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL",
    b"SVG ", b"sbix", b"acnt", b"avar", b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc", b"feat", b"fmtx", b"fvar",
    b"gvar", b"hsty", b"just", b"lcar", b"mort", b"morx", b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat",
    b"Gloc", b"Feat", b"Sill",
];

/// One table of a WOFF2 font's directory.
struct Entry {
    tag: [u8; 4],
    version: u8,
    orig: u32,
    transformed: Option<u32>,
}

impl Entry {
    /// Its size in the decompressed table data.
    fn stored(&self) -> u32 {
        self.transformed.unwrap_or(self.orig)
    }

    /// Whether its transform is one the specification defines: `glyf` and
    /// `loca` version 0 (transformed; a transformed `loca` takes no room)
    /// or 3 (as is), `hmtx` 0 (as is) or 1 (transformed), any other table
    /// 0 (as is).
    fn known_transform(&self) -> bool {
        match &self.tag {
            b"glyf" => matches!(self.version, 0 | 3),
            b"loca" => self.version == 3 || self.version == 0 && self.transformed == Some(0),
            b"hmtx" => self.version <= 1,
            _ => self.version == 0,
        }
    }
}

/// The WOFF2 table directory at `dir[0..]`: its entries and its length.
fn woff2_tables(dir: &[u8], n: usize) -> Option<(Vec<Entry>, usize)> {
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let flags = *dir.get(pos)?;
        pos += 1;
        let tag = if flags & 0x3F == 0x3F {
            let t: [u8; 4] = dir.get(pos..pos + 4)?.try_into().ok()?;
            if !t.iter().all(|&c| (0x20..0x7F).contains(&c)) {
                return None;
            }
            pos += 4;
            t
        } else {
            *KNOWN_TAGS[usize::from(flags & 0x3F)]
        };
        let orig = base128(dir, &mut pos)?;
        let version = flags >> 6;
        // A transformed length follows unless the transform is the null
        // one: version 3 for glyf and loca, 0 for every other table.
        let null = if &tag == b"glyf" || &tag == b"loca" { version == 3 } else { version == 0 };
        let transformed = if null { None } else { Some(base128(dir, &mut pos)?) };
        out.push(Entry { tag, version, orig, transformed });
    }
    Some((out, pos))
}

/// The length of the WOFF2 collection directory at `b[0..]`, whose fonts
/// index the `n` tables of the table directory.
fn collection_dir(b: &[u8], n: usize) -> Option<usize> {
    let version = be32(b, 0)?;
    if version != 0x0001_0000 && version != 0x0002_0000 {
        return None;
    }
    let mut pos = 4;
    let fonts = uint255(b, &mut pos)?;
    if fonts == 0 {
        return None;
    }
    for _ in 0..fonts {
        let tables = uint255(b, &mut pos)?;
        // The font's flavor.
        b.get(pos..pos + 4)?;
        pos += 4;
        for _ in 0..tables {
            if usize::from(uint255(b, &mut pos)?) >= n {
                return None;
            }
        }
    }
    Some(pos)
}

/// WOFF 2: length from the header, structure from the table directory,
/// content from decoding the tables' Brotli stream.
fn woff2(r: &Reader<'_>, start: u64) -> Option<Carved> {
    let avail = r.len() - start;
    let h = r.bytes(start, 48)?;
    let len = u64::from(be32(&h, 8)?);
    let n = usize::from(be16(&h, 12)?);
    let compressed = u64::from(be32(&h, 20)?);
    if !(48..=MAX_LEN).contains(&len) {
        return why::not(why::FAILED_VALIDATION);
    }
    // The directory: as much as there is (a cut-off font is still a font).
    let dir = r.bytes(start + 48, (len - 48).min(16 * 1024 + 20 * n as u64).min(avail - 48) as usize)?;
    let (entries, pos) = why::or(woff2_tables(&dir, n), why::FAILED_VALIDATION)?;
    let tables_end = 48 + pos as u64;
    if &h[4..8] == b"ttcf" {
        // The collection directory follows, then the data.
        let cdir = r.bytes(start + tables_end, (len.saturating_sub(tables_end)).min(64 * 1024) as usize);
        let data = cdir.and_then(|c| collection_dir(&c, n)).map(|l| tables_end + l as u64);
        return woff2_end(r, start, &h, Layout { len, avail, tables_end, data }, &entries);
    }
    let data = tables_end + compressed;
    // Metadata and private blocks follow, each on a 4-byte boundary.
    let mut end = data;
    for (o, l) in [(28, 32), (40, 44)] {
        let (off, size) = (u64::from(be32(&h, o)?), u64::from(be32(&h, l)?));
        if size > 0 {
            if off < data || off + size > len {
                return why::not(why::FAILED_VALIDATION);
            }
            end = end.max(off + size);
        }
    }
    if end > len || end + 4 <= len {
        return why::not(why::FAILED_VALIDATION);
    }
    woff2_end(r, start, &h, Layout { len, avail, tables_end, data: Some(tables_end) }, &entries)
}

/// Where a WOFF2 font's parts lie (offsets in the font).
struct Layout {
    /// Its length, from the header.
    len: u64,
    /// How much of it the stream holds.
    avail: u64,
    /// Where the table directory ends.
    tables_end: u64,
    /// Where the compressed data starts, if known (a collection's
    /// directory may not parse).
    data: Option<u64>,
}

/// What decoding a WOFF2 font's tables came to.
enum Content {
    /// They decode to exactly the sizes the directory gives, ending where
    /// the header says, and `head` is a `head`: the font's `name` and
    /// `head` tables, and where the compressed block (with its padding)
    /// ends.
    Whole { name: Option<Vec<u8>>, head: Vec<u8>, end: u64 },
    /// Damaged from this offset in the font.
    Damaged(u64),
    /// Can't be checked here (too large, a transform the specification
    /// doesn't define, a stream this decoder doesn't do).
    Unchecked,
}

/// The largest decompressed table data decoded.
const MAX_TABLE_DATA: u64 = 1 << 30;
/// The largest `name` table kept (for the font's name).
const MAX_NAME: u32 = 256 * 1024;

/// Takes the decompressed tables: counts them, keeps the first `name` and
/// every `head`, and refuses more than the directory adds up to.
struct Tables<'a> {
    entries: &'a [Entry],
    /// Where each table starts in the decompressed data.
    at: Vec<u64>,
    pos: u64,
    total: u64,
    /// The index of the `name` table kept.
    name_at: Option<usize>,
    name: Option<Vec<u8>>,
    heads: Vec<Vec<u8>>,
}

impl Out for Tables<'_> {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        let end = self.pos + data.len() as u64;
        if end > self.total {
            return Err(Stop::Bad);
        }
        for (i, (e, &at)) in self.entries.iter().zip(&self.at).enumerate() {
            let is_name = Some(i) == self.name_at;
            let t_end = at + u64::from(e.stored());
            if !(is_name || &e.tag == b"head") || t_end <= self.pos || at >= end {
                continue;
            }
            let (from, to) = (at.max(self.pos), t_end.min(end));
            let piece = &data[(from - self.pos) as usize..(to - self.pos) as usize];
            if is_name {
                self.name.get_or_insert_with(Vec::new).extend_from_slice(piece);
                continue;
            }
            if from == at {
                self.heads.push(Vec::new());
            }
            if let Some(b) = self.heads.last_mut() {
                b.extend_from_slice(piece);
            }
        }
        self.pos = end;
        Ok(())
    }
}

/// Decode the font data block at `data` (an offset in the font), which the
/// header says is `compressed` bytes long and is followed by padding up
/// to `next` (the metadata or private block, or the font's end).
fn woff2_content(r: &Reader<'_>, start: u64, data: u64, compressed: u64, next: u64, entries: &[Entry]) -> Content {
    if entries.iter().any(|e| !e.known_transform()) {
        return Content::Unchecked;
    }
    let mut at = Vec::with_capacity(entries.len());
    let mut total = 0u64;
    for e in entries {
        at.push(total);
        total += u64::from(e.stored());
    }
    if total > MAX_TABLE_DATA {
        return Content::Unchecked;
    }
    let stream_end = data + compressed;
    if stream_end > next {
        return Content::Damaged(data);
    }
    let Some(raw) = r.bytes(start + data, compressed as usize) else { return Content::Damaged(data) };
    let name_at = entries.iter().position(|e| &e.tag == b"name" && e.transformed.is_none() && e.orig <= MAX_NAME);
    let mut t = Tables { entries, at, pos: 0, total, name_at, name: None, heads: Vec::new() };
    let lim = Limits { max_out: total, ..Limits::default() };
    let (res, used) = brotli::decode(&raw, &mut t, &lim);
    // Damaged from about where decoding stopped (the block boundary before).
    let from = |used: u64| ((data + used) / GRID * GRID).max(data);
    match res {
        Err(Stop::Budget | Stop::Unsupported) => return Content::Unchecked,
        Err(_) => return Content::Damaged(from(used)),
        Ok(()) => {}
    }
    // It ended cleanly: where the header says, with every table.
    if used != compressed || t.pos != total {
        return Content::Damaged(from(used));
    }
    let heads = entries.iter().filter(|e| &e.tag == b"head").count();
    let magic = |h: &Vec<u8>| h.len() >= 54 && h[12..16] == [0x5F, 0x0F, 0x3C, 0xF5];
    if heads == 0 || t.heads.len() != heads || !t.heads.iter().all(magic) {
        return Content::Damaged(data);
    }
    // Then nothing but up to three zero bytes before the next block.
    let pad = next - stream_end;
    let zeros = pad == 0 || r.bytes(start + stream_end, pad as usize).is_some_and(|p| p.iter().all(|&b| b == 0));
    if pad >= 4 || !zeros {
        return Content::Damaged(from(compressed));
    }
    let head = t.heads.swap_remove(0);
    Content::Whole { name: t.name, head, end: next }
}

/// The verdict on a WOFF2 font whose structure fits.
fn woff2_end(r: &Reader<'_>, start: u64, h: &[u8], at: Layout, entries: &[Entry]) -> Option<Carved> {
    let Layout { len, avail, tables_end, data } = at;
    if tables_end >= len {
        return why::not(why::FAILED_VALIDATION);
    }
    if len > avail {
        return Some(Carved::new(avail, "woff2", Category::Other, Check::DamagedFrom { intact: avail }));
    }
    let content = match data {
        Some(data) => {
            let compressed = u64::from(be32(h, 20)?);
            // The block after the font data: metadata, else private data,
            // else the font's end.
            let block = |o: usize, l: usize| be32(h, o).map(u64::from).filter(|_| be32(h, l).is_some_and(|s| s > 0));
            let next = block(28, 32).or_else(|| block(40, 44)).unwrap_or(len);
            woff2_content(r, start, data, compressed, next, entries)
        }
        None => Content::Unchecked,
    };
    let intruder = |from: u64| damage_in(r, start + from, start + len, false).map(|x| x - start);
    let (check, name, head) = match content {
        Content::Whole { name, head, end } => {
            // Metadata and private data aren't decoded: only checked for
            // another file's start. No checksum covers the content, so a
            // clean decode is a sound structure, not proof.
            let check = match intruder(end) {
                Some(at) => Check::DamagedFrom { intact: at },
                None => Check::StructureOk,
            };
            (check, name, Some(head))
        }
        Content::Damaged(at) => {
            let intact = intruder(tables_end).map_or(at, |x| x.min(at));
            (Check::DamagedFrom { intact }, None, None)
        }
        Content::Unchecked => {
            let check = match intruder(tables_end) {
                Some(at) => Check::DamagedFrom { intact: at },
                None => Check::StructureOk,
            };
            (check, None, None)
        }
    };
    let mut c = Carved::new(len, "woff2", Category::Other, check);
    describe(&mut c, name.as_deref(), head.as_deref());
    Some(c)
}
