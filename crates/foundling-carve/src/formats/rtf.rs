//! Rich Text Format (`.rtf`).
//!
//! An RTF document is one group, `{\rtf1 … }`: it ends at the brace that
//! closes the first one. Braces are counted (skipping escaped `\{` `\}`
//! and raw `\binN` data), so the end is exact. RTF is text: a control byte
//! (other than tab and line breaks) outside `\bin` data, or another file's
//! header at a block boundary, is where the document was cut off or
//! overwritten. Named from the `\title` in its `\info` group and dated from
//! `\creatim`.
//!
//! Plain text leaves anything that starts with `{` alone, so the two don't
//! compete.

use foundling_core::Timestamp;

use super::{GRID, binary_header, open_end};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Rtf;

const MAX_LEN: u64 = 512 << 20;
const MAX_DEPTH: u32 = 10_000;

/// Where the scanner is.
#[derive(Debug, Clone, Copy)]
enum State {
    Text,
    /// After a backslash.
    Escape,
    /// In a control word: whether it's `bin` so far, its letters, its
    /// number.
    Word {
        bin: bool,
        len: usize,
        n: Option<u64>,
    },
}

impl Format for Rtf {
    fn name(&self) -> &'static str {
        "rtf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"{")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"{\\rtf") && (h[5].is_ascii_digit() || h[5] == b'\\')
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        const CHUNK: u64 = 256 * 1024;
        let limit = (r.len() - start).min(MAX_LEN);
        let mut depth = 0u32;
        let mut pos = 0u64;
        // Bytes of `\bin` data still to skip.
        let mut skip = 0u64;
        let mut state = State::Text;
        let mut head: Vec<u8> = Vec::new();
        let damaged = |at: u64| {
            if at < 64 {
                return why::not(why::TRUNCATED);
            }
            let intact = at / GRID * GRID;
            Some(Carved::new(open_end(r, start, at, limit), "rtf", Category::Document, Check::DamagedFrom { intact }))
        };
        while pos < limit {
            let n = CHUNK.min(limit - pos);
            let buf = r.bytes(start + pos, n as usize)?;
            if head.len() < 64 * 1024 {
                head.extend_from_slice(&buf[..buf.len().min(64 * 1024 - head.len())]);
            }
            let mut i = 0usize;
            while i < buf.len() {
                let at = pos + i as u64;
                // Another file starting at a block boundary.
                if at > 0
                    && (start + at).is_multiple_of(GRID)
                    && r.array::<32>(start + at).is_some_and(|h| binary_header(&h))
                {
                    return damaged(at);
                }
                if skip > 0 {
                    // Raw `\bin` data, a block at a time so boundaries are
                    // still checked.
                    let to_boundary = GRID - (start + at) % GRID;
                    let k = skip.min((buf.len() - i) as u64).min(to_boundary);
                    skip -= k;
                    i += k as usize;
                    continue;
                }
                let b = buf[i];
                i += 1;
                match state {
                    State::Escape => {
                        state = if b.is_ascii_alphabetic() {
                            State::Word { bin: b == b'b', len: 1, n: None }
                        } else {
                            State::Text
                        };
                        continue;
                    }
                    State::Word { bin, len, n } => {
                        if b.is_ascii_alphabetic() && n.is_none() {
                            let bin = bin && len < 3 && b"bin"[len] == b;
                            state = State::Word { bin, len: len + 1, n: None };
                            continue;
                        }
                        if b.is_ascii_digit() || (b == b'-' && n.is_none()) {
                            let d = if b == b'-' { 0 } else { u64::from(b - b'0') };
                            state =
                                State::Word { bin, len, n: Some(n.unwrap_or(0).saturating_mul(10).saturating_add(d)) };
                            continue;
                        }
                        state = State::Text;
                        if bin
                            && len == 3
                            && let Some(n) = n
                        {
                            // `\binN`: N raw bytes follow its delimiting space.
                            skip = n;
                            if b != b' ' {
                                skip = n.saturating_sub(1);
                            }
                            if b == b' ' || n > 0 {
                                continue;
                            }
                        } else if b == b' ' {
                            continue;
                        }
                    }
                    State::Text => {}
                }
                match b {
                    b'\\' => state = State::Escape,
                    b'{' => {
                        depth += 1;
                        if depth > MAX_DEPTH {
                            return damaged(at);
                        }
                    }
                    b'}' => {
                        if depth == 0 {
                            return damaged(at);
                        }
                        depth -= 1;
                        if depth == 0 {
                            let mut end = at + 1;
                            // A line break.
                            for want in *b"\r\n" {
                                if end < limit && r.u8(start + end) == Some(want) {
                                    end += 1;
                                }
                            }
                            let mut c = Carved::new(end, "rtf", Category::Document, Check::StructureOk);
                            let s = String::from_utf8_lossy(&head);
                            c.title = group(&s, "\\title").map(|t| decode(&t)).filter(|t| !t.is_empty());
                            c.taken = group(&s, "\\creatim").and_then(|t| creatim(&t));
                            return Some(c);
                        }
                    }
                    b'\t' | b'\n' | b'\r' => {}
                    0..=0x1F | 0x7F => return damaged(at),
                    _ => {}
                }
            }
            pos += n;
        }
        damaged(limit)
    }
}

/// The text of the group that starts with `{` + `word`.
fn group(s: &str, word: &str) -> Option<String> {
    let i = s.find(&format!("{{{word}"))? + 1 + word.len();
    let rest = &s[i..];
    if rest.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut depth = 0;
    let mut end = rest.len();
    let mut esc = false;
    for (j, ch) in rest.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' => esc = true,
            '{' => depth += 1,
            '}' if depth == 0 => {
                end = j;
                break;
            }
            '}' => depth -= 1,
            _ => {}
        }
    }
    Some(rest[..rest.floor_char_boundary(end.min(2000))].to_string())
}

/// RTF text with escapes: `\'e9` (Windows-1252), `\uN?` and control words
/// dropped.
fn decode(t: &str) -> String {
    let b = t.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut skip_next = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if b.get(i + 1) == Some(&b'\'') => {
                let v = b.get(i + 2..i + 4).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
                if let Some(v) = v {
                    if skip_next > 0 {
                        skip_next -= 1;
                    } else {
                        out.push(cp1252(v));
                    }
                }
                i += 4;
            }
            b'\\' if b.get(i + 1).is_some_and(u8::is_ascii_alphabetic) => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let name = &t[i + 1..j];
                let k = j;
                while j < b.len() && (b[j].is_ascii_digit() || (b[j] == b'-' && j == k)) {
                    j += 1;
                }
                if name == "u"
                    && let Ok(n) = t[k..j].parse::<i32>()
                {
                    let n = if n < 0 { n + 65_536 } else { n };
                    if let Some(c) = char::from_u32(n as u32) {
                        out.push(c);
                    }
                    skip_next = 1;
                }
                if b.get(j) == Some(&b' ') {
                    j += 1;
                }
                i = j;
            }
            b'\\' => {
                if let Some(&c) = b.get(i + 1) {
                    out.push(char::from(c));
                }
                i += 2;
            }
            b'{' | b'}' | b'\r' | b'\n' => i += 1,
            _ => {
                // An escape above may have stepped into a character.
                let Some(ch) = t.get(i..).and_then(|s| s.chars().next()) else {
                    i += 1;
                    continue;
                };
                if skip_next > 0 {
                    skip_next -= 1;
                } else {
                    out.push(ch);
                }
                i += ch.len_utf8();
            }
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect()
}

fn cp1252(v: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];
    if (0x80..0xA0).contains(&v) { HIGH[usize::from(v - 0x80)] } else { char::from(v) }
}

/// `\yr2024\mo6\dy1\hr12\min30`.
fn creatim(t: &str) -> Option<Timestamp> {
    let get = |k: &str| -> Option<u16> {
        let mut from = 0;
        while let Some(i) = t[from..].find(k) {
            let at = from + i + k.len();
            let digits: String = t[at..].chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() {
                return digits.parse().ok();
            }
            from = at;
        }
        None
    };
    let (year, month, day) = (get("\\yr")?, get("\\mo")?, get("\\dy")?);
    let ts = Timestamp {
        year,
        month: month as u8,
        day: day as u8,
        hour: get("\\hr").unwrap_or(0) as u8,
        minute: get("\\min").unwrap_or(0) as u8,
        second: get("\\sec").unwrap_or(0) as u8,
        millis: 0,
        utc_offset_minutes: None,
    };
    ((1990..=2100).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day) && ts.hour < 24)
        .then_some(ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info() {
        let s = r"{\rtf1{\info{\title Caf\'e9 \u8364? plan}{\creatim\yr2024\mo6\dy1\hr12\min30}}}";
        assert_eq!(group(s, "\\title").map(|t| decode(&t)).as_deref(), Some("Café € plan"));
        let t = creatim(&group(s, "\\creatim").expect("group")).expect("date");
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute), (2024, 6, 1, 12, 30));
    }
}
