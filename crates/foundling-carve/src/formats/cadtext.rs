//! CAD drawings and 3D models saved as text: AutoCAD's Drawing Interchange
//! Format (`.dxf`) and ASCII stereolithography models (`.stl`, for 3D
//! printing).
//!
//! Both run as text does (see [`super::text`]). A DXF file is pairs of
//! lines (a group code, then a value), starting with a `SECTION` and whole
//! when it reaches `EOF`; an STL model starts with `solid` and its first
//! `facet`, and is whole at `endsolid`. Without their end they're damaged.
//! STL models are named from the solid's name.

use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Dxf;

#[derive(Debug)]
pub struct Stl;

/// Not the middle of a longer text.
fn starts_text(r: &Reader<'_>, start: u64) -> bool {
    !(start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, true) && !b.contains(&0)))
}

/// `b` from its start up to the end of the line holding offset `at`.
fn line_end(b: &[u8], at: usize) -> usize {
    let mut end = at + b[at..].iter().position(|&c| c == b'\n').map_or(b.len() - at, |i| i + 1);
    if end < b.len() && b[end] == b'\r' {
        end += 1;
    }
    end
}

impl Format for Dxf {
    fn name(&self) -> &'static str {
        "dxf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b" 0")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let s = h.trim_ascii_start();
        let Some(rest) = s.strip_prefix(b"0") else { return false };
        let rest = rest.strip_prefix(b"\r").unwrap_or(rest);
        h.iter().take_while(|&&c| c == b' ').count() <= 3 && rest.starts_with(b"\nSECTION") && is_text(h, true)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if !starts_text(r, start) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, true);
        if run.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        let b = r.bytes(start, run.len as usize)?;
        // The last `0` / `EOF` pair.
        let eof = b.windows(4).rposition(|w| w == b"\nEOF").filter(|&i| {
            let before = b[..i].trim_ascii_end();
            before.ends_with(b"\n0") || before.ends_with(b" 0") || before == b"0"
        });
        let mut c = match eof {
            Some(i) => Carved::new(line_end(&b, i + 1) as u64, "dxf", Category::Other, Check::StructureOk),
            None => Carved::new(run.len, "dxf", Category::Other, Check::DamagedFrom { intact: run.intact }),
        };
        // The same floor for the file as for the run, so the answer
        // doesn't change when the input is cut right after the file.
        if c.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        c.title = None;
        Some(c)
    }
}

impl Format for Stl {
    fn name(&self) -> &'static str {
        "stl"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"s")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"solid")
            && matches!(h[5], b' ' | b'\n' | b'\r')
            && h.windows(5).any(|w| w == b"facet")
            && is_text(h, true)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if !starts_text(r, start) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, true);
        if run.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        let b = r.bytes(start, run.len as usize)?;
        let first = line_end(&b, 0);
        let name: String = String::from_utf8_lossy(&b[5..first]).trim().chars().take(80).collect();
        let mut c = match b.windows(8).rposition(|w| w == b"endsolid") {
            Some(i) if b.windows(8).filter(|w| w == b"endfacet").count() > 0 => {
                Carved::new(line_end(&b, i) as u64, "stl", Category::Other, Check::StructureOk)
            }
            _ => Carved::new(run.len, "stl", Category::Other, Check::DamagedFrom { intact: run.intact }),
        };
        // The same floor for the file as for the run, so the answer
        // doesn't change when the input is cut right after the file.
        if c.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        c.title = Some(name).filter(|n| !n.is_empty());
        Some(c)
    }
}
