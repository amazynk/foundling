//! Apple Mail messages (`.emlx`).
//!
//! An `.emlx` file is a line with the message's length in bytes, the
//! message itself (RFC 5322), then (perhaps after a line break) an Apple
//! property list with the
//! message's flags. The message's length is plainly recorded: the list
//! must start exactly where it says, and the file is whole when the list
//! closes. Named from the Date and Subject, like an `.eml`. Layout follows
//! binal's `mail/emlx.rs` (MIT OR Apache-2.0, see `docs/THIRD-PARTY.md`).

use super::email::{decode_words, parse_headers, rfc5322_date};
use super::text;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Emlx;

const MAX_LEN: u64 = 256 << 20;

/// The length line: digits, optional spaces, a line break. Returns the
/// length and where the message starts.
fn length_line(h: &[u8]) -> Option<(u64, usize)> {
    let digits = h.iter().take_while(|c| c.is_ascii_digit()).count();
    if !(1..=10).contains(&digits) || h[0] == b'0' {
        return None;
    }
    let spaces = h[digits..].iter().take_while(|&&c| c == b' ').count();
    let at = digits + spaces;
    let len: u64 = std::str::from_utf8(&h[..digits]).ok()?.parse().ok()?;
    match h.get(at)? {
        b'\n' => Some((len, at + 1)),
        b'\r' if h.get(at + 1) == Some(&b'\n') => Some((len, at + 2)),
        _ => None,
    }
}

impl Format for Emlx {
    fn name(&self) -> &'static str {
        "emlx"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"123456789")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The length line, then a header field's name.
        length_line(h).is_some_and(|(len, at)| {
            let name = h[at..].iter().take_while(|&&c| c != b':').count();
            len >= 64 && name >= 2 && at + name < 32 && h[at..at + name].iter().all(|c| c.is_ascii_graphic())
        })
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.array::<32>(start)?;
        let (len, at) = why::or(length_line(&h), why::FAILED_VALIDATION)?;
        let head = r.bytes(start + at as u64, len.min(64 * 1024) as usize)?;
        let s = String::from_utf8_lossy(&head);
        let hd = why::or(parse_headers(&s), why::FAILED_VALIDATION)?;
        if hd.fields.len() < 3 || hd.get("From").is_none() {
            return why::not(why::FAILED_VALIDATION);
        }
        let plist = at as u64 + len;
        if plist > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        let make = |n: u64, check: Check| {
            let mut c = Carved::new(n, "emlx", Category::Email, check);
            c.taken = hd.get("Date").and_then(rfc5322_date);
            c.title = hd
                .get("Subject")
                .map(decode_words)
                .map(|t| t.chars().take(100).collect::<String>())
                .filter(|t| !t.trim().is_empty());
            Some(c)
        };
        if plist > avail {
            return make(avail, Check::DamagedFrom { intact: avail });
        }
        // The message must read as text all the way.
        let run = text::run(r, start, true);
        if run.len < plist {
            return make(run.len, Check::DamagedFrom { intact: run.intact.min(run.len) });
        }
        // The list follows at once, or after a line break.
        let Some(plist) = [0u64, 1, 2]
            .into_iter()
            .map(|k| plist + k)
            .find(|&p| p < run.len && r.bytes(start + p, 5).as_deref() == Some(b"<?xml"))
        else {
            return make(run.len, Check::DamagedFrom { intact: plist });
        };
        let tail = r.bytes(start + plist, (run.len - plist).min(64 * 1024) as usize)?;
        match tail.windows(8).position(|w| w == b"</plist>") {
            Some(i) => {
                let mut end = plist + i as u64 + 8;
                if tail.get(i + 8) == Some(&b'\n') {
                    end += 1;
                }
                make(end, Check::StructureOk)
            }
            None => make(run.len, Check::DamagedFrom { intact: plist }),
        }
    }
}
