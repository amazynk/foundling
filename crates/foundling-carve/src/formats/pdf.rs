//! A PDF can have multiple revisions. A later EOF belongs to this file only
//! when the new cross-reference section links to the previous one.

use super::parse_iso_date;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Pdf;

const MAX_LEN: u64 = 1 << 30;
/// After a valid end, look this far for an incremental update.
const UPDATE_WINDOW: u64 = 16 << 20;

impl Format for Pdf {
    fn name(&self) -> &'static str {
        "pdf"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"%")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..7] == b"%PDF-1." || &h[..7] == b"%PDF-2."
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut from = 8u64;
        let mut end: Option<u64> = None;
        let mut previous = None;
        let linear = linear_length(r, start, limit);
        // Bound work even if the source consists entirely of false trailers.
        for _ in 0..4096 {
            let window = match end {
                Some(e) => (e + UPDATE_WINDOW).min(limit).saturating_sub(from),
                None => linear.unwrap_or(limit).min(limit).saturating_sub(from),
            };
            let Some(abs) = r.find(start + from, window, b"%%EOF") else { break };
            let at = abs - start;
            from = at + 5;
            if let Some(xref) = trailer(r, start, at) {
                if let (Some(old_end), Some(old_xref)) = (end, previous)
                    && (xref < old_end || !extends(r, start, xref, at, old_xref))
                {
                    break;
                }
                // Include the line ending after %%EOF.
                let mut e = at + 5;
                for _ in 0..2 {
                    if matches!(r.u8(start + e), Some(b'\r' | b'\n')) && e < limit {
                        e += 1;
                    }
                }
                // In a linearized file the first xref is near the header.
                // Unrelated documents often use exactly the same offset.
                if end.is_none() && linear.is_some_and(|len| !(at + 5..=e).contains(&len)) {
                    continue;
                }
                previous = Some(xref);
                end = Some(e);
            }
        }
        let end = end?;
        let mut c = Carved::new(end, "pdf", Category::Document, Check::StructureOk);
        let meta = metadata_text(r, start, end);
        c.taken = find_after(&meta, b"/CreationDate").and_then(|s| parse_iso_date(&s));
        c.title = find_after(&meta, b"/Title").filter(|t| t.len() <= 80 && !t.is_empty());
        Some(c)
    }
}

/// A direct integer in a bounded dictionary. Do not match /Length as /L.
fn number(dict: &[u8], key: &[u8]) -> Option<u64> {
    let i = dict.windows(key.len() + 1).position(|w| w.starts_with(key) && w[key.len()].is_ascii_whitespace())?;
    let bytes = dict[i + key.len()..].trim_ascii_start();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    std::str::from_utf8(bytes.get(..digits)?).ok()?.parse().ok()
}

fn linear_length(r: &Reader<'_>, start: u64, limit: u64) -> Option<u64> {
    let h = r.bytes(start, limit.min(1024) as usize)?;
    let dict = &h[..h.windows(2).position(|w| w == b">>")?];
    number(dict, b"/Linearized")?;
    number(dict, b"/L").filter(|len| *len > 0)
}

fn extends(r: &Reader<'_>, start: u64, xref: u64, eof: u64, previous: u64) -> bool {
    let n = (eof - xref).min(16384);
    let Some(tail) = r.bytes(start + eof - n, n as usize) else { return false };
    let dictionary = if let Some(pos) = tail.windows(7).rposition(|w| w == b"trailer") {
        &tail[pos + 7..]
    } else {
        // Xref stream dictionaries precede their compressed bytes.
        let Some(h) = r.bytes(start + xref, n as usize) else { return false };
        let Some(end) = h.windows(6).position(|w| w == b"stream") else { return false };
        return number(&h[..end], b"/Prev") == Some(previous);
    };
    number(dictionary, b"/Prev") == Some(previous)
}

fn trailer(r: &Reader<'_>, start: u64, eof: u64) -> Option<u64> {
    let back = eof.min(64);
    let tail = r.bytes(start + eof - back, back as usize)?;
    let i = tail.windows(9).rposition(|w| w == b"startxref")?;
    let raw = tail[i + 9..].trim_ascii();
    if !raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let xref = std::str::from_utf8(raw).ok()?.parse::<u64>().ok()?;
    if xref == 0 || xref >= eof {
        return None;
    }
    let h = r.bytes(start + xref, (eof - xref).min(4096) as usize)?;
    if h.starts_with(b"xref") && h.get(4)?.is_ascii_whitespace() {
        return Some(xref);
    }
    let mut it = h.split(u8::is_ascii_whitespace).filter(|s| !s.is_empty());
    if !it.next()?.iter().all(u8::is_ascii_digit)
        || !it.next()?.iter().all(u8::is_ascii_digit)
        || !it.next()?.starts_with(b"obj")
    {
        return None;
    }
    let dict = &h[..h.windows(6).position(|s| s == b"stream")?];
    let ty = dict.windows(5).position(|s| s == b"/Type")?;
    dict[ty + 5..].trim_ascii_start().starts_with(b"/XRef").then_some(xref)
}

/// The Info dictionary usually sits near the start or the end of the file.
fn metadata_text(r: &Reader<'_>, start: u64, len: u64) -> Vec<u8> {
    const SPAN: u64 = 256 * 1024;
    if len <= 2 * SPAN {
        return r.bytes(start, len as usize).unwrap_or_default();
    }
    let mut v = r.bytes(start, SPAN as usize).unwrap_or_default();
    v.extend(r.bytes(start + len - SPAN, SPAN as usize).unwrap_or_default());
    v
}

/// Text of the `( … )` string after `key`, if any.
fn find_after(hay: &[u8], key: &[u8]) -> Option<String> {
    let i = hay.windows(key.len()).position(|w| w == key)? + key.len();
    let rest = &hay[i..hay.len().min(i + 200)];
    let open = rest.iter().position(|&c| c == b'(')?;
    if rest[..open].iter().any(|c| !c.is_ascii_whitespace()) {
        return None;
    }
    let close = rest[open..].iter().position(|&c| c == b')')? + open;
    let s: String =
        rest[open + 1..close].iter().filter(|c| c.is_ascii_graphic() || **c == b' ').map(|&c| c as char).collect();
    Some(s.trim().to_string())
}
