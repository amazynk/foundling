//! PostScript (`.ps`) and Encapsulated PostScript (`.eps`).
//!
//! - **Text PostScript** starts with `%!PS-Adobe-`, runs as text does, and
//!   is whole when it reaches its last `%%EOF`; without one it's damaged.
//!   An EPS says `EPSF` on its first line. Named from `%%Title:`.
//! - **DOS EPS** (the binary form with a preview) starts with `C5 D0 D3 C6`
//!   and a table of where its PostScript, WMF and TIFF parts are: the
//!   length is plainly recorded, and the PostScript part must start like
//!   one and be text.
//!
//! Section layout follows binal's `media/eps_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::foreign_header;
use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct PostScript;

#[derive(Debug)]
pub struct DosEps;

const MAX_LEN: u64 = 1 << 30;

fn title(b: &[u8]) -> Option<String> {
    let head = &b[..b.len().min(8192)];
    let s = String::from_utf8_lossy(head);
    let t = s.lines().take_while(|l| l.starts_with('%')).find_map(|l| l.strip_prefix("%%Title:"))?;
    let t = t.trim().trim_start_matches('(').trim_end_matches(')').trim();
    let t: String = t.chars().filter(|c| !c.is_control()).take(100).collect();
    (!t.is_empty() && !t.eq_ignore_ascii_case("untitled")).then_some(t)
}

impl Format for PostScript {
    fn name(&self) -> &'static str {
        "postscript"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"%")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"%!PS-Adobe-") && h[11].is_ascii_digit()
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, true) && !b.contains(&0)) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, true);
        if run.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        let b = r.bytes(start, run.len as usize)?;
        let first_line = &b[..b.iter().position(|&c| c == b'\n' || c == b'\r').unwrap_or(b.len()).min(80)];
        let ext = if first_line.windows(4).any(|w| w == b"EPSF") { "eps" } else { "ps" };
        let mut c = match b.windows(5).rposition(|w| w == b"%%EOF") {
            Some(i) => {
                let mut end = i + 5;
                for want in *b"\r\n" {
                    if b.get(end) == Some(&want) {
                        end += 1;
                    }
                }
                Carved::new(end as u64, ext, Category::Document, Check::StructureOk)
            }
            None => Carved::new(run.len, ext, Category::Document, Check::DamagedFrom { intact: run.intact }),
        };
        // The same floor for the file as for the run: a `%%EOF` in the
        // first line or two is no document (and the answer mustn't change
        // when the input is cut right after it).
        if c.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        c.title = title(&b);
        Some(c)
    }
}

impl Format for DosEps {
    fn name(&self) -> &'static str {
        "dos-eps"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xC5])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let u = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        h[..4] == [0xC5, 0xD0, 0xD3, 0xC6] && u(4) >= 30 && u(8) > 0
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 30)?;
        let u = |at: usize| u64::from(u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]));
        let mut end = 30u64;
        for (off, len) in [(u(4), u(8)), (u(12), u(16)), (u(20), u(24))] {
            if len == 0 {
                continue;
            }
            if off < 30 {
                return why::not(why::FAILED_VALIDATION);
            }
            end = end.max(off + len);
        }
        if end > MAX_LEN || r.bytes(start + u(4), 11).is_none_or(|p| !p.starts_with(b"%!PS-Adobe")) {
            return why::not(why::FAILED_VALIDATION);
        }
        if end > avail {
            return Some(Carved::new(avail, "eps", Category::Document, Check::DamagedFrom { intact: avail }));
        }
        // The PostScript part is text.
        let ps = r.bytes(start + u(4), u(8) as usize)?;
        if let Some(bad) =
            ps.iter().position(|&c| c == 0 || (c < 0x20 && !matches!(c, b'\t' | b'\n' | b'\r' | 0x0C | 4)))
        {
            return Some(Carved::new(end, "eps", Category::Document, Check::DamagedFrom { intact: u(4) + bad as u64 }));
        }
        // Each part may itself start like a file (the TIFF preview): look
        // for intruders after each part's start.
        let parts = [(u(4), u(8)), (u(12), u(16)), (u(20), u(24))];
        let check = match parts
            .iter()
            .filter(|p| p.1 > 0)
            .filter_map(|&(o, l)| foreign_header(r, start + o + 1, start + o + l))
            .min()
        {
            Some(at) => Check::DamagedFrom { intact: at - start },
            None => Check::StructureOk,
        };
        let mut c = Carved::new(end, "eps", Category::Document, check);
        c.title = r.bytes(start + u(4), u(8).min(8192) as usize).as_deref().and_then(title);
        Some(c)
    }
}
