//! Plain text and CSV, carved conservatively.
//!
//! Text has no header and no length, and free space is full of fragments
//! of logs, settings and web pages, so the rules are strict:
//!
//! - **Where it starts.** A block start whose first 32 bytes are text with
//!   at least 16 letters, and whose 64 bytes before aren't text (otherwise
//!   it's the middle of a run, already judged from its start).
//! - **Where it ends.** At the first byte that isn't text: a NUL, a control
//!   character other than tab, newline, form feed and carriage return, or
//!   invalid UTF-8. Also at a block start where another format's file
//!   begins, and after [`MAX_LEN`].
//! - **What counts.** At least [`MIN_LEN`] bytes, at least three words, and
//!   mostly letters and spaces: 60% letters, digits and spaces, a space or
//!   line break every 40 bytes on average, no line over 20,000 characters,
//!   and few `{}<>;` (code and markup aren't what people look for). Text
//!   starting with `<`, `{` or `[` (HTML, XML, JSON) is left out.
//! - **CSV.** Three or more lines with the same number of commas,
//!   semicolons or tabs (outside quotes) in each is a `.csv`, whatever its
//!   letters.
//! - **At most [`MAX_PER_RUN`]** text files per search.
//!
//! A run that stops at a byte that isn't zero, at or shortly after a block
//! boundary (or later in that block, with what follows the boundary not
//! reading like words), probably continues somewhere else: it's reported
//! as damaged from that boundary. Otherwise it's complete as far as anyone
//! can tell, though one that ends exactly on a block boundary has an
//! uncertain end. Old data left in the slack after a file's end is kept if it
//! happens to be text.
//! Named from the first line.

use super::binary_header;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Text;

/// The longest text run followed.
pub const MAX_LEN: u64 = 64 << 20;
/// The shortest text kept.
pub const MIN_LEN: u64 = 128;
/// At most this many text files per search.
pub const MAX_PER_RUN: u64 = 5000;
const BLOCK: u64 = 512;

/// Where a run of text ends and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub len: u64,
    /// The run stopped at, or a few bytes after, a block boundary with data
    /// (not zeros) after it: it was probably cut off there.
    pub cut: bool,
    /// Where it was cut (`len` otherwise).
    pub intact: u64,
}

/// A run that stops this close after a block boundary, at a byte that
/// isn't zero, was probably cut there: other data took over, and its first
/// few bytes merely happened to look like text. So was one whose last
/// stretch since the boundary doesn't read like words (see [`wordish`]).
const CUT_SLACK: u64 = 16;

/// At least 60% letters, digits and white space, as text has and random
/// bytes (about 25%) don't.
fn wordish(b: &[u8]) -> bool {
    let good = b.iter().filter(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace()).count();
    good * 10 >= b.len() * 6
}

fn text_byte(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0C | b'\r' | 0x20..=0x7E)
}

/// Whether `b` is text, allowing a UTF-8 sequence cut off at its end. With
/// `eight_bit`, any byte from 0x80 up counts (old e-mail in Latin-1).
pub(crate) fn is_text(b: &[u8], eight_bit: bool) -> bool {
    if eight_bit {
        return b.iter().all(|&c| c >= 0x80 || text_byte(c));
    }
    let valid = match std::str::from_utf8(b) {
        Ok(s) => s.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => return false,
    };
    b[..valid].iter().all(|&c| c >= 0x80 || text_byte(c))
}

/// Follow a run of text from `start`.
pub(crate) fn run(r: &Reader<'_>, start: u64, eight_bit: bool) -> Run {
    const CHUNK: u64 = 256 * 1024;
    let limit = (r.len() - start).min(MAX_LEN);
    let mut pos = 0u64;
    let mut carry: Vec<u8> = Vec::new();
    while pos < limit {
        let n = CHUNK.min(limit - pos);
        let Some(buf) = r.bytes(start + pos, n as usize) else { break };
        // The bytes to judge: an unfinished UTF-8 sequence from the last
        // chunk, then this one.
        let base = pos - carry.len() as u64;
        let mut data = std::mem::take(&mut carry);
        data.extend_from_slice(&buf);
        let bad = first_non_text(&data, eight_bit, pos + n == limit);
        // Block boundaries where another file starts.
        let stop_at = bad.map_or(data.len(), |(i, _)| i);
        let mut b = (start + base).next_multiple_of(BLOCK) - start;
        while b < base + stop_at as u64 {
            let i = (b - base) as usize;
            let head = match data.get(i..i + 32) {
                Some(h) => <[u8; 32]>::try_from(h).ok(),
                None => r.array::<32>(start + b),
            };
            if b > 0 && head.is_some_and(|h| binary_header(&h)) {
                return Run { len: b, cut: true, intact: b };
            }
            b += BLOCK;
        }
        match bad {
            Some((i, incomplete)) if incomplete => {
                carry = data[i..].to_vec();
            }
            Some((i, _)) => {
                let end = base + i as u64;
                let boundary = ((start + end) / BLOCK * BLOCK).saturating_sub(start);
                let tail = data.get((boundary.max(base) - base) as usize..i).unwrap_or_default();
                let cut = data.get(i) != Some(&0)
                    && boundary > 0
                    && (end - boundary < CUT_SLACK || (boundary >= base && !wordish(tail)));
                return Run { len: end, cut, intact: if cut { boundary } else { end } };
            }
            None => {}
        }
        pos += n;
    }
    let len = pos - carry.len() as u64;
    Run { len, cut: len == limit && limit < MAX_LEN, intact: len }
}

/// The first byte that isn't text, and whether it's only an unfinished
/// UTF-8 sequence at the end (more data may complete it).
fn first_non_text(d: &[u8], eight_bit: bool, last: bool) -> Option<(usize, bool)> {
    let (valid, err) = if eight_bit {
        (d.len(), None)
    } else {
        match std::str::from_utf8(d) {
            Ok(s) => (s.len(), None),
            Err(e) => (e.valid_up_to(), Some(e.error_len())),
        }
    };
    if let Some(j) = d[..valid].iter().position(|&c| c < 0x80 && !text_byte(c)) {
        return Some((j, false));
    }
    match err {
        None => None,
        Some(None) => Some((valid, !last)),
        Some(Some(_)) => Some((valid, false)),
    }
}

impl Format for Text {
    fn name(&self) -> &'static str {
        "text"
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let first = h.iter().copied().find(|c| !c.is_ascii_whitespace()).unwrap_or(b'<');
        is_text(h, false)
            && h.iter().filter(|c| c.is_ascii_alphabetic()).count() >= 16
            && !matches!(first, b'<' | b'{' | b'[')
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        // The middle of a run isn't a start.
        if start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, false) && !b.contains(&0)) {
            return crate::why::not("inside a longer text");
        }
        let run = run(r, start, false);
        if run.len < MIN_LEN {
            return crate::why::not(crate::why::TOO_SMALL);
        }
        let sample = r.bytes(start, run.len.min(1 << 20) as usize)?;
        let s = String::from_utf8_lossy(&sample);
        let ext = if is_csv(&s) {
            "csv"
        } else if is_prose(&s) {
            "txt"
        } else {
            return crate::why::not("not words");
        };
        let check = if run.cut { Check::DamagedFrom { intact: run.intact } } else { Check::StructureOk };
        // Text records no end: one that stops on a block boundary may go
        // on elsewhere.
        let open = (start + run.len).is_multiple_of(super::GRID);
        let mut c = Carved::new(run.len, ext, Category::Document, check).end_uncertain_if(open);
        if ext == "txt" {
            let line: String =
                s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(60).collect();
            let line = line.trim();
            if line.chars().count() >= 3 {
                c.title = Some(line.to_string());
            }
        }
        Some(c)
    }
}

/// Mostly words: letters, spaces and line breaks in the right proportions.
fn is_prose(s: &str) -> bool {
    let n = s.chars().count().max(1);
    let wordish = s.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).count();
    let breaks = s.chars().filter(|c| *c == ' ' || *c == '\n').count();
    let code = s.chars().filter(|c| "{}<>;".contains(*c)).count();
    let words = s.split_whitespace().filter(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2).count();
    let longest = s.lines().map(str::len).max().unwrap_or(0);
    wordish * 10 >= n * 6 && breaks * 40 >= n && code * 50 <= n && words >= 3 && longest <= 20_000
}

/// Three or more lines with the same number of separators in each.
fn is_csv(s: &str) -> bool {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).take(21).collect();
    // The last line may be cut off.
    let lines = &lines[..lines.len().saturating_sub(1).max(lines.len().min(3))];
    if lines.len() < 3 {
        return false;
    }
    [',', ';', '\t'].iter().any(|&sep| {
        let count = |l: &str| {
            let mut quoted = false;
            l.chars()
                .filter(|&c| {
                    if c == '"' {
                        quoted = !quoted;
                    }
                    c == sep && !quoted
                })
                .count()
        };
        let first = count(lines[0]);
        first >= 1 && lines.iter().all(|l| count(l) == first)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judging() {
        assert!(is_text("héllo wörld".as_bytes(), false));
        assert!(!is_text(b"abc\x00def", false));
        assert!(!is_text(b"abc\xff\xfedef", false));
        // A UTF-8 sequence cut off at the end is still text.
        assert!(is_text(&"aé".as_bytes()[..2], false));
        assert!(is_csv("name,date,amount\nAnn,2024-06-01,12.50\nBob,2024-06-02,\"1,000\"\n"));
        assert!(!is_csv("Dear Ann, thanks.\nSee you.\nBye\n"));
        assert!(is_prose("Dear Ann,\nThanks for the photos from the trip. See you soon!\n"));
        assert!(!is_prose("QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFB"));
        assert!(!is_prose("function f(a) { return a < 1; } var x = { y: [1, 2] }; if (a > b) { c(); }"));
    }
}
