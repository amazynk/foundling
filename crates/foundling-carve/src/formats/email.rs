//! E-mail saved as text: single messages (`.eml`, RFC 5322) and mailboxes
//! (`.mbox`, messages each after a `From ` line).
//!
//! A message starts with a header block: `Name: value` lines (long values
//! continue on lines starting with a space) up to an empty line. It counts
//! only with at least four header fields, among them `From`, one of `Date`,
//! `Message-ID` or `Received`, and one of `To` or `Subject`. The message
//! runs as far as the text does (see [`super::text`]); a MIME multipart
//! message must also reach its closing boundary, or it's reported damaged.
//! Named from the Date and Subject (MIME encoded words are decoded).
//! Outlook's `.msg` files are compound files, see [`super::cfb`].

use foundling_core::Timestamp;

use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Email;

const FIELDS: &[&str] = &[
    "return-path:",
    "received:",
    "from:",
    "to:",
    "subject:",
    "date:",
    "message-id:",
    "mime-version:",
    "delivered-to:",
    "reply-to:",
    "dkim-signature:",
    "x-",
];

/// The header block of one message.
#[derive(Debug, Default)]
pub(crate) struct Headers {
    pub fields: Vec<(String, String)>,
    /// Bytes up to and including the empty line.
    pub len: usize,
}

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub(crate) fn parse_headers(s: &str) -> Option<Headers> {
    let mut h = Headers::default();
    let mut pos = 0usize;
    for line in s.split_inclusive('\n') {
        pos += line.len();
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            h.len = pos;
            return Some(h);
        }
        if l.starts_with([' ', '\t']) {
            let (_, v) = h.fields.last_mut()?;
            v.push(' ');
            v.push_str(l.trim());
            continue;
        }
        let (name, value) = l.split_once(':')?;
        if name.is_empty() || name.len() > 76 || !name.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        h.fields.push((name.to_string(), value.trim().to_string()));
        if h.fields.len() > 500 {
            return None;
        }
    }
    None
}

impl Format for Email {
    fn name(&self) -> &'static str {
        "email"
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        if !is_text(h, true) {
            return false;
        }
        let lower = h.to_ascii_lowercase();
        lower.starts_with(b"from ") || FIELDS.iter().any(|f| lower.starts_with(f.as_bytes()))
    }

    fn interior_matches(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        // The middle of a run of text isn't a start.
        if start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, true) && !b.contains(&0)) {
            return None;
        }
        // The headers first (cheap), then how far the text runs.
        let head = r.bytes(start, (r.len() - start).min(64 * 1024) as usize)?;
        let head = &head[..head.iter().position(|&b| b == 0).unwrap_or(head.len())];
        let s = String::from_utf8_lossy(head);
        let mbox = s.starts_with("From ");
        let first_line = if mbox { s.find('\n')? + 1 } else { 0 };
        let h = parse_headers(&s[first_line..])?;
        let has = |n: &str| h.get(n).is_some();
        if h.fields.len() < 4
            || !has("From")
            || !(has("Date") || has("Message-ID") || has("Received"))
            || !(has("To") || has("Subject"))
        {
            return None;
        }
        let run = text::run(r, start, true);
        if ((first_line + h.len) as u64) > run.len {
            return None;
        }
        let mut check = if run.cut { Check::DamagedFrom { intact: run.intact } } else { Check::StructureOk };
        let mut closed = false;
        if !mbox
            && check == Check::StructureOk
            && let Some(b) =
                h.get("Content-Type").filter(|t| t.to_ascii_lowercase().starts_with("multipart/")).and_then(boundary)
        {
            let close = format!("--{b}--");
            let found = r.find(start, run.len, close.as_bytes());
            if found.is_none() {
                check = Check::DamagedFrom { intact: run.len };
            }
            closed = found.is_some();
        }
        // Like plain text, a message records no end (a multipart one closes
        // its last part): one that stops on a block boundary may go on.
        let open = !closed && (start + run.len).is_multiple_of(super::GRID);
        let mut c =
            Carved::new(run.len, if mbox { "mbox" } else { "eml" }, Category::Email, check).end_uncertain_if(open);
        c.taken = h.get("Date").and_then(rfc5322_date);
        c.title = h
            .get("Subject")
            .map(decode_words)
            .map(|t| t.chars().take(100).collect::<String>())
            .filter(|t| !t.trim().is_empty());
        Some(c)
    }
}

fn boundary(ct: &str) -> Option<String> {
    let i = ct.to_ascii_lowercase().find("boundary=")? + 9;
    let rest = &ct[i..];
    let b = match rest.strip_prefix('"') {
        Some(q) => &q[..q.find('"')?],
        None => rest.split([';', ' ']).next()?,
    };
    (!b.is_empty()).then(|| b.to_string())
}

/// `Tue, 4 Jun 2024 10:00:00 +0200`, keeping the sender's local time.
pub(crate) fn rfc5322_date(s: &str) -> Option<Timestamp> {
    let s = s.split_once(',').map_or(s, |(_, rest)| rest);
    let mut it = s.split_whitespace();
    let day: u8 = it.next()?.parse().ok()?;
    let month = it.next()?.to_ascii_lowercase();
    let month = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
        .iter()
        .position(|m| month.starts_with(m))? as u8
        + 1;
    let year: u16 = it.next()?.parse().ok()?;
    let year = if year < 100 { year + if year < 50 { 2000 } else { 1900 } } else { year };
    let mut hms = it.next()?.split(':').map(|x| x.parse::<u8>().ok());
    let (hour, minute) = (hms.next()??, hms.next()??);
    let second = hms.next().flatten().unwrap_or(0);
    let zone = it.next().and_then(|z| {
        let (sign, d) = match z.as_bytes().first()? {
            b'+' => (1, &z[1..]),
            b'-' => (-1, &z[1..]),
            _ => return (z.eq_ignore_ascii_case("GMT") || z.eq_ignore_ascii_case("UT")).then_some(0),
        };
        let n: i16 = d.get(..4)?.parse().ok()?;
        Some(sign * (n / 100 * 60 + n % 100))
    });
    ((1990..=2100).contains(&year) && (1..=31).contains(&day) && hour < 24 && minute < 60 && second < 61)
        .then_some(Timestamp { year, month, day, hour, minute, second, millis: 0, utc_offset_minutes: zone })
}

/// Decode MIME encoded words (`=?UTF-8?B?…?=`, `=?ISO-8859-1?Q?…?=`).
pub(crate) fn decode_words(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    let mut last_encoded = false;
    while let Some(i) = rest.find("=?") {
        let (before, after) = rest.split_at(i);
        let decoded = (|| {
            let body = &after[2..];
            let (charset, body) = body.split_once('?')?;
            let (enc, body) = body.split_once('?')?;
            let end = body.find("?=")?;
            let data = &body[..end];
            let bytes = match enc {
                "B" | "b" => base64(data)?,
                "Q" | "q" => quoted(data),
                _ => return None,
            };
            let text = if charset.to_ascii_lowercase().contains("utf-8") {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                bytes.iter().map(|&b| char::from(b)).collect()
            };
            Some((text, 2 + charset.len() + 1 + enc.len() + 1 + end + 2))
        })();
        // Whitespace between two encoded words is dropped.
        if !(last_encoded && before.trim().is_empty() && decoded.is_some()) {
            out.push_str(before);
        }
        last_encoded = decoded.is_some();
        match decoded {
            Some((t, used)) => {
                out.push_str(&t);
                rest = &after[used..];
            }
            None => {
                out.push_str("=?");
                rest = &after[2..];
            }
        }
    }
    out.push_str(rest);
    out.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

fn quoted(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'_' => out.push(b' '),
            b'=' => match b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'='),
            },
            c => out.push(c),
        }
        i += 1;
    }
    out
}

pub(crate) fn base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        acc = (acc << 6) | u32::from(val(c)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_words() {
        let t = rfc5322_date("Tue, 4 Jun 2024 10:05:06 +0200").expect("date");
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second), (2024, 6, 4, 10, 5, 6));
        assert_eq!(t.utc_offset_minutes, Some(120));
        assert_eq!(decode_words("=?UTF-8?B?R3LDvMOfZQ==?= aus Berlin"), "Grüße aus Berlin");
        assert_eq!(decode_words("=?ISO-8859-1?Q?Caf=E9_au_lait?="), "Café au lait");
        assert_eq!(decode_words("Plain subject"), "Plain subject");
        assert_eq!(boundary("multipart/mixed; boundary=\"abc 1\""), Some("abc 1".to_string()));
    }
}
