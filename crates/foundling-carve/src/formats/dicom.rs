//! Medical images (`.dcm`, DICOM files).
//!
//! A DICOM file starts with a 128-byte preamble (often zeros) and `DICM`,
//! so it's recognised 128 bytes into a block ([`Format::sig_at`]). Then
//! come data elements, each a tag, (usually) a value representation and a
//! length: the file meta group, whose transfer syntax says how the rest is
//! written (explicit or implicit VR, little-endian, or deflated), then the
//! data set. Sequences and compressed pixel data of undefined length are
//! followed item by item to their delimiters.
//!
//! Nothing records where the file ends: the elements are followed until
//! they stop, as a stream's frames are. Tags must rise; after the pixel
//! data only padding and signatures may follow. The file is whole when the
//! elements stop cleanly (and no other file starts inside them),
//! damaged when one runs off the end. A deflated data set is inflated to
//! its end. Dated from the study (or content) date and time, named from
//! the study description or the modality. Element rules follow binal's
//! `scientific/dicom_content.rs` (MIT OR Apache-2.0, see
//! `docs/THIRD-PARTY.md`) and DICOM part 5.

use foundling_core::Timestamp;

use super::gzip::{End, inflate};
use super::{chain_end_known, foreign_header, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dicom;

const MAX_LEN: u64 = 4 << 30;
const MAX_ELEMENTS: u32 = 1 << 20;
const MAX_DEPTH: u32 = 16;
const UNDEFINED: u32 = u32::MAX;

/// Value representations with a 4-byte length after two reserved bytes.
fn long_vr(vr: &[u8]) -> bool {
    matches!(vr, b"OB" | b"OD" | b"OF" | b"OL" | b"OV" | b"OW" | b"SQ" | b"SV" | b"UC" | b"UN" | b"UR" | b"UT" | b"UV")
}

fn known_vr(vr: &[u8]) -> bool {
    long_vr(vr)
        || matches!(
            vr,
            b"AE"
                | b"AS"
                | b"AT"
                | b"CS"
                | b"DA"
                | b"DS"
                | b"DT"
                | b"FL"
                | b"FD"
                | b"IS"
                | b"LO"
                | b"LT"
                | b"PN"
                | b"SH"
                | b"SL"
                | b"SS"
                | b"ST"
                | b"TM"
                | b"UI"
                | b"UL"
                | b"US"
        )
}

/// How a data set is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Explicit,
    Implicit,
    BigEndian,
}

/// What the walk learned.
#[derive(Default)]
struct Found {
    date: Option<String>,
    time: Option<String>,
    content_date: Option<String>,
    content_time: Option<String>,
    description: Option<String>,
    modality: Option<String>,
    pixels: bool,
}

/// One element's header: tag, VR, value length, header length.
struct Element {
    tag: u32,
    vr: [u8; 2],
    len: u32,
    head: u64,
}

struct Walker<'a, 'r> {
    r: &'a Reader<'r>,
    start: u64,
    limit: u64,
    syntax: Syntax,
    elements: u32,
    found: Found,
    /// Where the last top-level element started.
    last_top: u64,
}

/// Why a walk stopped.
enum Stop {
    /// At this offset the bytes aren't an element: the data set ended.
    Clean(u64),
    /// An element runs past the end of what can be read.
    Cut(u64),
}

impl Walker<'_, '_> {
    fn u16(&self, at: u64) -> Option<u16> {
        if self.syntax == Syntax::BigEndian { self.r.u16be(self.start + at) } else { self.r.u16le(self.start + at) }
    }
    fn u32(&self, at: u64) -> Option<u32> {
        if self.syntax == Syntax::BigEndian { self.r.u32be(self.start + at) } else { self.r.u32le(self.start + at) }
    }

    fn element(&self, at: u64, syntax: Syntax) -> Option<Element> {
        let le = syntax != Syntax::BigEndian;
        let b = self.r.bytes(self.start + at, 12)?;
        let g = if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) };
        let e = if le { u16::from_le_bytes([b[2], b[3]]) } else { u16::from_be_bytes([b[2], b[3]]) };
        let tag = (u32::from(g) << 16) | u32::from(e);
        let u32of = |o: usize| {
            let w = [b[o], b[o + 1], b[o + 2], b[o + 3]];
            if le { u32::from_le_bytes(w) } else { u32::from_be_bytes(w) }
        };
        // Items and delimiters have no VR, whatever the syntax.
        if g == 0xFFFE {
            return Some(Element { tag, vr: *b"  ", len: u32of(4), head: 8 });
        }
        if syntax == Syntax::Implicit {
            return Some(Element { tag, vr: *b"  ", len: u32of(4), head: 8 });
        }
        let vr = [b[4], b[5]];
        if !known_vr(&vr) {
            return None;
        }
        if long_vr(&vr) {
            if b[6..8] != [0, 0] {
                return None;
            }
            Some(Element { tag, vr, len: u32of(8), head: 12 })
        } else {
            let len = if le { u16::from_le_bytes([b[6], b[7]]) } else { u16::from_be_bytes([b[6], b[7]]) };
            Some(Element { tag, vr, len: u32::from(len), head: 8 })
        }
    }

    /// Walk a data set from `at` until `end` (if known), or a delimiter
    /// `until` (item or sequence delimiter), or (at the top) until the
    /// elements stop. Returns where it ended.
    fn data_set(&mut self, mut at: u64, end: Option<u64>, until: Option<u32>, depth: u32) -> Result<u64, Stop> {
        if depth > MAX_DEPTH {
            return Err(Stop::Cut(at));
        }
        let top = depth == 0 && end.is_none() && until.is_none();
        let mut last = 0u32;
        loop {
            if end == Some(at) {
                return Ok(at);
            }
            if at >= self.limit {
                // The elements run to the end of what can be read: they
                // may go on.
                return Err(Stop::Cut(at));
            }
            self.elements += 1;
            if self.elements > MAX_ELEMENTS {
                return Err(Stop::Cut(at));
            }
            let Some(e) = self.element(at, self.syntax) else {
                return if top { Err(Stop::Clean(at)) } else { Err(Stop::Cut(at)) };
            };
            if Some(e.tag) == until {
                return Ok(at + e.head);
            }
            if top {
                self.last_top = at;
            }
            let group = e.tag >> 16;
            // Tags rise; groups 1, 3, 5, 7 and FFFF don't exist; after the
            // pixel data only padding and signatures follow.
            let plausible = e.tag > last
                && !matches!(group, 1 | 3 | 5 | 7 | 0xFFFF)
                && (group != 0xFFFE)
                && (last < 0x7FE0_0010 || group >= 0xFFFA)
                && (e.len == UNDEFINED || e.len % 2 == 0);
            if !plausible {
                return if top { Err(Stop::Clean(at)) } else { Err(Stop::Cut(at)) };
            }
            last = e.tag;
            let value = at + e.head;
            if e.len == UNDEFINED {
                let sequence = &e.vr == b"SQ" || &e.vr == b"UN" || self.syntax == Syntax::Implicit;
                if e.tag == 0x7FE0_0010 {
                    at = self.fragments(value)?;
                    self.found.pixels = true;
                } else if sequence {
                    at = self.sequence(value, depth)?;
                } else {
                    return if top { Err(Stop::Clean(at)) } else { Err(Stop::Cut(at)) };
                }
            } else {
                let next = value + u64::from(e.len);
                if next > self.limit {
                    return Err(Stop::Cut(at));
                }
                if &e.vr == b"SQ" && e.len > 0 {
                    self.sequence_defined(value, next, depth)?;
                } else if depth == 0 {
                    self.note(e.tag, value, e.len);
                }
                if e.tag == 0x7FE0_0010 {
                    self.found.pixels = true;
                }
                at = next;
            }
        }
    }

    /// Items of a sequence of undefined length, to its delimiter.
    fn sequence(&mut self, mut at: u64, depth: u32) -> Result<u64, Stop> {
        loop {
            let Some(e) = self.element(at, self.syntax) else { return Err(Stop::Cut(at)) };
            match e.tag {
                0xFFFE_E0DD => return Ok(at + 8),
                0xFFFE_E000 => {
                    at = if e.len == UNDEFINED {
                        self.data_set(at + 8, None, Some(0xFFFE_E00D), depth + 1)?
                    } else {
                        let end = at + 8 + u64::from(e.len);
                        self.data_set(at + 8, Some(end), None, depth + 1)?
                    };
                }
                _ => return Err(Stop::Cut(at)),
            }
        }
    }

    /// Items of a sequence of known length.
    fn sequence_defined(&mut self, mut at: u64, end: u64, depth: u32) -> Result<(), Stop> {
        while at < end {
            let Some(e) = self.element(at, self.syntax).filter(|e| e.tag == 0xFFFE_E000) else {
                return Err(Stop::Cut(at));
            };
            at = if e.len == UNDEFINED {
                self.data_set(at + 8, None, Some(0xFFFE_E00D), depth + 1)?
            } else {
                let item_end = at + 8 + u64::from(e.len);
                self.data_set(at + 8, Some(item_end), None, depth + 1)?
            };
        }
        if at == end { Ok(()) } else { Err(Stop::Cut(end)) }
    }

    /// Compressed pixel data: items of known length to the delimiter.
    fn fragments(&mut self, mut at: u64) -> Result<u64, Stop> {
        for _ in 0..MAX_ELEMENTS {
            let (Some(g), Some(e), Some(len)) = (self.u16(at), self.u16(at + 2), self.u32(at + 4)) else {
                return Err(Stop::Cut(at));
            };
            match (g, e) {
                (0xFFFE, 0xE0DD) => return Ok(at + 8),
                (0xFFFE, 0xE000) if len != UNDEFINED => {
                    at += 8 + u64::from(len);
                    if at > self.limit {
                        return Err(Stop::Cut(at - 8 - u64::from(len)));
                    }
                }
                _ => return Err(Stop::Cut(at)),
            }
        }
        Err(Stop::Cut(at))
    }

    /// Keep the few elements used for naming.
    fn note(&mut self, tag: u32, at: u64, len: u32) {
        if len == 0 || len > 256 {
            return;
        }
        let slot = match tag {
            0x0008_0020 => &mut self.found.date,
            0x0008_0030 => &mut self.found.time,
            0x0008_0023 => &mut self.found.content_date,
            0x0008_0033 => &mut self.found.content_time,
            0x0008_1030 => &mut self.found.description,
            0x0008_0060 => &mut self.found.modality,
            _ => return,
        };
        if let Some(b) = self.r.bytes(self.start + at, len as usize) {
            let s: String = b.iter().map(|&c| char::from(c)).filter(|c| !c.is_control()).collect();
            let s = s.trim_matches([' ', '\0']).to_string();
            if !s.is_empty() {
                *slot = Some(s);
            }
        }
    }
}

impl Format for Dicom {
    fn name(&self) -> &'static str {
        "dicom"
    }

    fn sig_at(&self) -> u64 {
        128
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"D")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // `DICM`, then the first meta element, group 2, explicit VR.
        &h[..4] == b"DICM" && h[4..6] == [2, 0] && known_vr(&h[8..10])
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut w =
            Walker { r, start, limit, syntax: Syntax::Explicit, elements: 0, found: Found::default(), last_top: 0 };
        // The file meta group: explicit VR little-endian, group 2 only.
        let mut at = 132u64;
        let mut syntax_uid = String::new();
        while let Some(e) = w.element(at, Syntax::Explicit) {
            if e.tag >> 16 != 2 {
                break;
            }
            let next = at + e.head + u64::from(e.len);
            if e.len == UNDEFINED || next > limit {
                return Some(Carved::new(limit, "dcm", Category::Photo, Check::DamagedFrom { intact: at }));
            }
            if e.tag == 0x0002_0010 {
                let b = r.bytes(start + at + e.head, e.len.min(64) as usize)?;
                syntax_uid = String::from_utf8_lossy(&b).trim_matches(['\0', ' ']).to_string();
            }
            at = next;
        }
        if syntax_uid.is_empty() {
            return why::not(why::FAILED_VALIDATION);
        }
        let meta_end = at;
        w.syntax = match syntax_uid.as_str() {
            "1.2.840.10008.1.2" => Syntax::Implicit,
            "1.2.840.10008.1.2.2" => Syntax::BigEndian,
            _ => Syntax::Explicit,
        };
        if syntax_uid == "1.2.840.10008.1.2.1.99" {
            // Deflated: the data set is a raw deflate stream to the end.
            let inf = inflate(r, start + meta_end, limit - meta_end, MAX_LEN);
            let end = meta_end + inf.consumed;
            let check = if inf.end == End::Done { Check::StructureOk } else { Check::DamagedFrom { intact: meta_end } };
            return Some(Carved::new(end, "dcm", Category::Photo, check));
        }
        let (end, check) = match w.data_set(meta_end, None, None, 0) {
            Err(Stop::Clean(end)) | Ok(end) => {
                if end <= meta_end {
                    return why::not(why::TOO_SMALL);
                }
                // Pixel data can be any bytes: only another file's start
                // inside shows an intruder.
                match foreign_header(r, start + meta_end, start + end) {
                    Some(at) => (end, Check::DamagedFrom { intact: at - start }),
                    None => (end, Check::StructureOk),
                }
            }
            Err(Stop::Cut(at)) => {
                if at <= meta_end {
                    return why::not(why::FAILED_VALIDATION);
                }
                (open_end(r, start, at, limit), Check::DamagedFrom { intact: at })
            }
        };
        let f = &w.found;
        // Nothing records the end: elements that stop cleanly may go on
        // elsewhere, unless no block boundary lies in the last one.
        let open = !chain_end_known(start + w.last_top, start + end);
        let mut c = Carved::new(end, "dcm", Category::Photo, check).end_uncertain_if(open);
        c.taken = date(f.date.as_deref(), f.time.as_deref())
            .or_else(|| date(f.content_date.as_deref(), f.content_time.as_deref()));
        c.title = f.description.clone().or_else(|| f.modality.clone()).map(|s| s.chars().take(80).collect());
        Some(c)
    }
}

/// `YYYYMMDD` and `HHMMSS.frac`.
fn date(d: Option<&str>, t: Option<&str>) -> Option<Timestamp> {
    let d = d?;
    let t: String = t.unwrap_or("000000").chars().filter(char::is_ascii_digit).take(6).collect();
    super::parse_iso_date(&format!("{d}{t:0<6}"))
}
