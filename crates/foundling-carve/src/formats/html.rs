//! Web pages (`.html`).
//!
//! A page starts with `<!DOCTYPE html` or `<html` and runs as far as the
//! text does (see [`super::text`], allowing 8-bit characters for pages in
//! older encodings). It's whole when it reaches its closing `</html>`;
//! without one it was cut off, or never had one, and is reported damaged.
//! A page that starts in the middle of a run of text isn't a start. Named
//! from its `<title>`.
//!
//! Browsers keep many pages in their caches, so at most [`MAX_PER_RUN`]
//! are reported per search. Plain text leaves anything starting with `<`
//! alone, and pages don't count as "another file starts here" inside text.

use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Html;

/// At most this many pages per search.
pub const MAX_PER_RUN: u64 = 2000;

impl Format for Html {
    fn name(&self) -> &'static str {
        "html"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"<\xEF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let h = h.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(h);
        let lower = h.to_ascii_lowercase();
        (lower.starts_with(b"<!doctype html") && matches!(lower.get(14), Some(b'>' | b' ' | b'\r' | b'\n')))
            || (lower.starts_with(b"<html") && matches!(lower.get(5), Some(b'>' | b' ' | b'\r' | b'\n')))
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, true) && !b.contains(&0)) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, true);
        if run.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        let body = r.bytes(start, run.len as usize)?;
        let lower = body.to_ascii_lowercase();
        let close = lower.windows(7).rposition(|w| w == b"</html>");
        let mut c = match close {
            Some(i) => {
                let mut end = i + 7;
                for want in *b"\r\n" {
                    if body.get(end) == Some(&want) {
                        end += 1;
                    }
                }
                Carved::new(end as u64, "html", Category::Document, Check::StructureOk)
            }
            None => {
                Carved::new(run.len, "html", Category::Document, Check::DamagedFrom { intact: run.intact.min(run.len) })
            }
        };
        // The same floor for the file as for the run, so the answer
        // doesn't change when the input is cut right after the file.
        if c.len < 64 {
            return why::not(why::TOO_SMALL);
        }
        c.title = title(&body, &lower);
        Some(c)
    }
}

fn title(body: &[u8], lower: &[u8]) -> Option<String> {
    let open = lower.windows(6).position(|w| w == b"<title")?;
    let gt = open + lower[open..].iter().position(|&b| b == b'>')? + 1;
    let close = gt + lower[gt..].windows(8).position(|w| w == b"</title>")?;
    let raw = String::from_utf8_lossy(&body[gt..close.min(gt + 1000)]);
    let t = raw
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
    (!t.is_empty()).then_some(t)
}
