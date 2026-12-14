//! XML documents (`.xml`, and by their root element `.svg` pictures,
//! `.gpx` GPS tracks, `.kml` places, `.plist` settings, `.fb2` books,
//! `.xmp` metadata, flat OpenDocument files) and JSON (`.json`).
//!
//! Both run as text does (see [`super::text`]). An XML document starts
//! with `<?xml` (or `<svg`, `<gpx`, `<kml`, `<plist`); its tags are
//! followed, each closing tag must match its opening one, and it's whole
//! when the root element closes. A JSON file starts with `{"` or a list
//! (`[` and then `{`, `"` or `[`); it must parse strictly, value after
//! value (JSON Lines), and is whole when the last value closes (what
//! follows isn't part of it).
//!
//! Text with markup isn't carved as plain text, so these are new finds,
//! not taken from it; they don't stop a run of plain text, and one that
//! starts in the middle of a run of text belongs to it. Programs keep many
//! such files, so at most [`MAX_PER_RUN`] of each per search. Named from
//! the picture's, track's or book's title; a GPS track is dated from its
//! first time.

use super::parse_iso_date;
use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Xml;

#[derive(Debug)]
pub struct Json;

/// At most this many XML or JSON files (each) per search.
pub const MAX_PER_RUN: u64 = 2000;
const MIN_LEN: u64 = 64;
const MAX_DEPTH: usize = 512;

fn strip_bom(h: &[u8]) -> &[u8] {
    h.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(h)
}

/// Not the middle of a longer text.
fn starts_text(r: &Reader<'_>, start: u64) -> bool {
    !(start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, true) && !b.contains(&0)))
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| from + i)
}

/// How following the tags went.
enum Walk {
    /// The root element closed here (just past its `>`).
    Closed { end: usize, root: (usize, usize) },
    /// Broke at this offset (a mismatched or unterminated tag, or the text
    /// ran out first).
    Broken(usize),
}

/// Follow the tags of the document in `b`.
fn walk(b: &[u8]) -> Walk {
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut root = None;
    let mut pos = 0usize;
    let name_end = |from: usize| {
        let mut i = from;
        while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/') {
            i += 1;
        }
        i
    };
    loop {
        let Some(lt) = b.get(pos..).and_then(|s| s.iter().position(|&c| c == b'<')).map(|i| pos + i) else {
            return Walk::Broken(b.len());
        };
        let rest = &b[lt..];
        let close = |needle: &[u8]| find(b, lt, needle).map(|i| i + needle.len());
        let next = if rest.starts_with(b"<?") {
            close(b"?>")
        } else if rest.starts_with(b"<!--") {
            close(b"-->")
        } else if rest.starts_with(b"<![CDATA[") {
            close(b"]]>")
        } else if rest.starts_with(b"<!") {
            // A DOCTYPE, perhaps with an internal subset in brackets.
            let mut depth = 0i32;
            let mut i = lt + 2;
            loop {
                match b.get(i) {
                    None => break None,
                    Some(b'[') => depth += 1,
                    Some(b']') => depth -= 1,
                    Some(b'>') if depth <= 0 => break Some(i + 1),
                    _ => {}
                }
                i += 1;
            }
        } else if rest.starts_with(b"</") {
            let ne = name_end(lt + 2);
            let Some(gt) = find(b, ne, b">") else { return Walk::Broken(b.len()) };
            if !b[ne..gt].iter().all(u8::is_ascii_whitespace) {
                return Walk::Broken(lt);
            }
            let Some(open) = stack.pop() else { return Walk::Broken(lt) };
            if b[open.0..open.1] != b[lt + 2..ne] {
                return Walk::Broken(lt);
            }
            if stack.is_empty() {
                return Walk::Closed { end: gt + 1, root: root.unwrap_or(open) };
            }
            Some(gt + 1)
        } else {
            let ne = name_end(lt + 1);
            if ne == lt + 1 || !(b[lt + 1].is_ascii_alphabetic() || b[lt + 1] == b'_') {
                return Walk::Broken(lt);
            }
            // The tag's end, skipping quoted attribute values.
            let mut i = ne;
            let mut quote = 0u8;
            let gt = loop {
                match b.get(i) {
                    None => return Walk::Broken(b.len()),
                    Some(&q) if quote != 0 => {
                        if q == quote {
                            quote = 0;
                        }
                    }
                    Some(&q @ (b'"' | b'\'')) => quote = q,
                    Some(b'<') => return Walk::Broken(i),
                    Some(b'>') => break i,
                    _ => {}
                }
                i += 1;
            };
            root.get_or_insert((lt + 1, ne));
            if b[gt - 1] == b'/' {
                if stack.is_empty() {
                    return Walk::Closed { end: gt + 1, root: (lt + 1, ne) };
                }
            } else {
                if stack.len() >= MAX_DEPTH {
                    return Walk::Broken(lt);
                }
                stack.push((lt + 1, ne));
            }
            Some(gt + 1)
        };
        match next {
            Some(n) => pos = n,
            None => return Walk::Broken(b.len()),
        }
    }
}

/// The text of the first `<tag>…</tag>` after `from`.
fn element_text(b: &[u8], from: usize, tag: &str) -> Option<String> {
    let open = find(b, from, format!("<{tag}").as_bytes())?;
    let gt = find(b, open, b">")? + 1;
    let close = find(b, gt, format!("</{tag}>").as_bytes())?;
    let raw = String::from_utf8_lossy(&b[gt..close.min(gt + 1000)]);
    let t = raw
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect();
    (!t.is_empty() && !t.contains('<')).then_some(t)
}

/// The extension and category for a root element.
fn kind(b: &[u8], root: &[u8]) -> (&'static str, Category) {
    let local = root.rsplit(|&c| c == b':').next().unwrap_or(root);
    match local {
        b"svg" => ("svg", Category::Photo),
        b"gpx" => ("gpx", Category::Other),
        b"kml" => ("kml", Category::Other),
        b"plist" => ("plist", Category::Other),
        b"FictionBook" => ("fb2", Category::Document),
        b"xmpmeta" | b"xapmeta" => ("xmp", Category::Other),
        b"html" => ("html", Category::Document),
        b"document" if root.starts_with(b"office:") => {
            let head = &b[..b.len().min(4096)];
            let ext = if find(head, 0, b"opendocument.spreadsheet").is_some() {
                "fods"
            } else if find(head, 0, b"opendocument.presentation").is_some() {
                "fodp"
            } else if find(head, 0, b"opendocument.graphics").is_some() {
                "fodg"
            } else {
                "fodt"
            };
            (ext, Category::Document)
        }
        _ => ("xml", Category::Other),
    }
}

/// `end` plus the white space (blank lines) after it.
fn with_newline(b: &[u8], mut end: usize) -> usize {
    while b.get(end).is_some_and(|c| matches!(c, b'\r' | b'\n' | b' ' | b'\t')) {
        end += 1;
    }
    end
}

impl Format for Xml {
    fn name(&self) -> &'static str {
        "xml"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"<\xEF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let b = strip_bom(h);
        let tag = |t: &[u8]| b.starts_with(t) && matches!(b.get(t.len()), Some(b' ' | b'\r' | b'\n' | b'\t' | b'>'));
        is_text(h, true) && (b.starts_with(b"<?xml ") || tag(b"<svg") || tag(b"<gpx") || tag(b"<kml") || tag(b"<plist"))
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if !starts_text(r, start) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, true);
        if run.len < MIN_LEN {
            return why::not(why::TOO_SMALL);
        }
        let b = r.bytes(start, run.len as usize)?;
        match walk(&b) {
            Walk::Closed { end, root } => {
                // The same floor for the file as for the run, so the answer
                // doesn't change when the input is cut right after the file.
                if (with_newline(&b, end) as u64) < MIN_LEN {
                    return why::not(why::TOO_SMALL);
                }
                let (ext, category) = kind(&b, &b[root.0..root.1]);
                let mut c = Carved::new(with_newline(&b, end) as u64, ext, category, Check::StructureOk);
                describe(&mut c, &b[..end], ext);
                Some(c)
            }
            Walk::Broken(at) => {
                if at < 64 {
                    return why::not(why::FAILED_VALIDATION);
                }
                // The root element, for the type.
                let root = find(&b, 0, b"<")
                    .and_then(|_| first_element(&b))
                    .map_or(("xml", Category::Other), |(s, e)| kind(&b, &b[s..e]));
                let intact = if at >= b.len() { run.intact } else { (at as u64).min(run.intact) };
                let mut c = Carved::new(run.len, root.0, root.1, Check::DamagedFrom { intact });
                describe(&mut c, &b, root.0);
                Some(c)
            }
        }
    }
}

/// The first element's name (after the prolog and comments).
fn first_element(b: &[u8]) -> Option<(usize, usize)> {
    let mut pos = 0;
    loop {
        let lt = find(b, pos, b"<")?;
        match b.get(lt + 1)? {
            b'?' | b'!' => pos = lt + 2,
            c if c.is_ascii_alphabetic() => {
                let end = (lt + 1..b.len()).find(|&i| matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'))?;
                return Some((lt + 1, end));
            }
            _ => return None,
        }
    }
}

fn describe(c: &mut Carved, b: &[u8], ext: &str) {
    match ext {
        "svg" | "html" => c.title = element_text(b, 0, "title"),
        "gpx" => {
            c.title = element_text(b, 0, "name");
            c.taken = element_text(b, 0, "time").as_deref().and_then(parse_iso_date);
        }
        "kml" => c.title = element_text(b, 0, "name"),
        "fb2" => c.title = element_text(b, 0, "book-title"),
        _ => {}
    }
}

/// A strict JSON reader over bytes.
struct JsonParser<'a> {
    b: &'a [u8],
    pos: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.b.get(self.pos).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.b.get(self.pos) == Some(&c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn string(&mut self) -> Option<()> {
        if !self.eat(b'"') {
            return None;
        }
        loop {
            let c = *self.b.get(self.pos)?;
            self.pos += 1;
            match c {
                b'"' => return Some(()),
                b'\\' => {
                    let e = *self.b.get(self.pos)?;
                    self.pos += 1;
                    match e {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let hex = self.b.get(self.pos..self.pos + 4)?;
                            if !hex.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.pos += 4;
                        }
                        _ => return None,
                    }
                }
                0..=0x1F => return None,
                _ => {}
            }
        }
    }

    fn number(&mut self) -> Option<()> {
        self.eat(b'-');
        let digits = |p: &mut Self| {
            let s = p.pos;
            while p.b.get(p.pos).is_some_and(u8::is_ascii_digit) {
                p.pos += 1;
            }
            p.pos > s
        };
        if !self.eat(b'0') && !digits(self) {
            return None;
        }
        if self.eat(b'.') && !digits(self) {
            return None;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            if !digits(self) {
                return None;
            }
        }
        Some(())
    }

    /// One value, with an explicit stack for nesting.
    fn value(&mut self) -> Option<()> {
        // Each open container: whether it's an object.
        let mut stack: Vec<bool> = Vec::new();
        loop {
            self.ws();
            match *self.b.get(self.pos)? {
                b'{' => {
                    self.pos += 1;
                    self.ws();
                    if self.eat(b'}') {
                        // Empty: fall through to "after a value".
                    } else {
                        stack.push(true);
                        if stack.len() > MAX_DEPTH {
                            return None;
                        }
                        self.string()?;
                        self.ws();
                        if !self.eat(b':') {
                            return None;
                        }
                        continue;
                    }
                }
                b'[' => {
                    self.pos += 1;
                    self.ws();
                    if !self.eat(b']') {
                        stack.push(false);
                        if stack.len() > MAX_DEPTH {
                            return None;
                        }
                        continue;
                    }
                }
                b'"' => self.string()?,
                b't' if self.b[self.pos..].starts_with(b"true") => self.pos += 4,
                b'f' if self.b[self.pos..].starts_with(b"false") => self.pos += 5,
                b'n' if self.b[self.pos..].starts_with(b"null") => self.pos += 4,
                b'-' | b'0'..=b'9' => self.number()?,
                _ => return None,
            }
            // After a value: close containers or move to the next item.
            loop {
                let Some(&object) = stack.last() else { return Some(()) };
                self.ws();
                if self.eat(b',') {
                    if object {
                        self.ws();
                        self.string()?;
                        self.ws();
                        if !self.eat(b':') {
                            return None;
                        }
                    }
                    break;
                }
                if self.eat(if object { b'}' } else { b']' }) {
                    stack.pop();
                    continue;
                }
                return None;
            }
        }
    }
}

impl Format for Json {
    fn name(&self) -> &'static str {
        "json"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"{[\xEF")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        let b = strip_bom(h);
        let mut it = b.iter().copied().filter(|c| !c.is_ascii_whitespace());
        let (first, second) = (it.next(), it.next());
        is_text(h, false)
            && b.first().is_some_and(|c| matches!(c, b'{' | b'['))
            && match first {
                Some(b'{') => second == Some(b'"'),
                Some(b'[') => matches!(second, Some(b'{' | b'"' | b'[')),
                _ => false,
            }
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if !starts_text(r, start) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, false);
        if run.len < MIN_LEN {
            return why::not(why::TOO_SMALL);
        }
        let b = r.bytes(start, run.len as usize)?;
        let bom = if b.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
        let mut p = JsonParser { b: &b, pos: bom };
        let mut end = None;
        loop {
            let from = p.pos;
            if p.value().is_none() {
                if end.is_none() {
                    // Ran out of text inside the first value: cut off.
                    if p.pos >= b.len() && from == bom && b.len() as u64 >= 256 {
                        return Some(Carved::new(
                            run.len,
                            "json",
                            Category::Other,
                            Check::DamagedFrom { intact: run.intact.min(b.len() as u64) },
                        ));
                    }
                    return why::not(why::FAILED_VALIDATION);
                }
                break;
            }
            end = Some(p.pos);
            // JSON Lines, or values one after another: another value.
            p.ws();
            if !matches!(b.get(p.pos), Some(b'{' | b'[')) {
                break;
            }
        }
        let end = with_newline(&b, end?);
        if (end as u64) < MIN_LEN {
            return why::not(why::TOO_SMALL);
        }
        Some(Carved::new(end as u64, "json", Category::Other, Check::StructureOk))
    }
}
