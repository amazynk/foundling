//! Contacts (`.vcf`, vCard) and calendars (`.ics`, iCalendar).
//!
//! Both are text: `BEGIN:VCARD` … `END:VCARD` (a file may hold many
//! cards), and `BEGIN:VCALENDAR` … `END:VCALENDAR`. The file runs as far
//! as the text does (see [`super::text`]) and ends after its last `END`
//! line; every `BEGIN` must be closed, or it was cut off (damaged from the
//! end of the last complete one). A card that starts in the middle of a
//! run of text belongs to the file that run started, so it isn't a start.
//!
//! Named from the first contact's name (`FN`), or the calendar's name
//! (`X-WR-CALNAME`) or first event (`SUMMARY`). They're text, so they
//! don't count as "another file starts here" inside plain text.

use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Vcard;

#[derive(Debug)]
pub struct ICalendar;

/// The most of each found in one search.
const MAX_PER_RUN: u64 = 2000;

/// What tells the two apart.
struct Kind {
    begin: &'static str,
    end: &'static str,
    ext: &'static str,
    names: &'static [&'static str],
}

const VCARD: Kind = Kind { begin: "BEGIN:VCARD", end: "END:VCARD", ext: "vcf", names: &["FN"] };
const ICAL: Kind =
    Kind { begin: "BEGIN:VCALENDAR", end: "END:VCALENDAR", ext: "ics", names: &["X-WR-CALNAME", "SUMMARY"] };

fn head_matches(h: &[u8; 32], k: &Kind) -> bool {
    let h = h.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(h);
    h.len() > k.begin.len()
        && h[..k.begin.len()].eq_ignore_ascii_case(k.begin.as_bytes())
        && matches!(h[k.begin.len()], b'\r' | b'\n')
}

fn carve_kind(r: &Reader<'_>, start: u64, k: &Kind, category: Category) -> Option<Carved> {
    // Inside a longer text: part of the file that text started.
    if start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, false) && !b.contains(&0)) {
        return why::not("inside a longer text");
    }
    let run = text::run(r, start, false);
    let body = r.bytes(start, run.len as usize)?;
    let s = String::from_utf8_lossy(&body);
    let mut depth = 0u32;
    let mut pos = 0usize;
    // The end of the last complete object.
    let mut complete = None;
    for line in s.split_inclusive('\n') {
        pos += line.len();
        let l = line.trim_end_matches(['\r', '\n']);
        if l.eq_ignore_ascii_case(k.begin) {
            depth += 1;
        } else if l.eq_ignore_ascii_case(k.end) {
            if depth == 0 {
                break;
            }
            depth -= 1;
            if depth == 0 {
                complete = Some(pos);
            }
        } else if depth == 0 && !l.trim().is_empty() {
            // Other text after the last object: not part of it.
            break;
        }
    }
    let title = k.names.iter().find_map(|n| field(&s, n));
    let mut c = match (complete, depth) {
        (Some(end), 0) => Carved::new(end as u64, k.ext, category, Check::StructureOk),
        (done, _) => {
            if run.len < 64 {
                return why::not(why::TOO_SMALL);
            }
            let intact = done.map_or(0, |e| e as u64);
            Carved::new(run.len, k.ext, category, Check::DamagedFrom { intact })
        }
    };
    c.title = title;
    Some(c)
}

/// The first value of property `name` (parameters after `;` skipped,
/// folded lines joined, escapes undone).
fn field(s: &str, name: &str) -> Option<String> {
    let mut lines = s.split('\n').peekable();
    while let Some(line) = lines.next() {
        let l = line.trim_end_matches('\r');
        let Some((key, value)) = l.split_once(':') else { continue };
        let key = key.split(';').next().unwrap_or("");
        if !key.eq_ignore_ascii_case(name) {
            continue;
        }
        let mut v = value.to_string();
        while let Some(next) = lines.peek().filter(|n| n.starts_with([' ', '\t'])) {
            v.push_str(next.trim_end_matches('\r').get(1..).unwrap_or(""));
            lines.next();
        }
        let v = v.replace("\\,", ",").replace("\\;", ";").replace("\\n", " ").replace("\\N", " ");
        let v: String = v.chars().filter(|c| !c.is_control()).take(100).collect();
        let v = v.trim().to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    None
}

impl Format for Vcard {
    fn name(&self) -> &'static str {
        "vcard"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"Bb\xEF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        head_matches(h, &VCARD)
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        carve_kind(r, start, &VCARD, Category::Document)
    }
}

impl Format for ICalendar {
    fn name(&self) -> &'static str {
        "icalendar"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"Bb\xEF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        head_matches(h, &ICAL)
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        carve_kind(r, start, &ICAL, Category::Document)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields() {
        let s = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN;CHARSET=UTF-8:Ann\r\n  Smith\\, Jr.\r\nEND:VCARD\r\n";
        assert_eq!(field(s, "FN").as_deref(), Some("Ann Smith, Jr."));
        assert_eq!(field(s, "SUMMARY"), None);
    }
}
