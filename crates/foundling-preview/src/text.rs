//! Text: the tidy output every document reader writes into, character
//! sets, and plain text, e-mail and RTF files.

use crate::ctx::{Ctx, fact};
use crate::{PREVIEW_TEXT_CHARS, PREVIEW_TEXT_LINES, Preview};

/// Collects at most [`PREVIEW_TEXT_CHARS`] characters on at most
/// [`PREVIEW_TEXT_LINES`] lines: control characters dropped, runs of
/// spaces collapsed, at most one blank line in a row, no blank lines at
/// the start or spaces at line ends.
#[derive(Debug, Default)]
pub(crate) struct TextOut {
    s: String,
    chars: usize,
    lines: usize,
    space: bool,
    newlines: u8,
    after_cr: bool,
    full: bool,
}

impl TextOut {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    pub fn is_empty(&self) -> bool {
        self.s.is_empty()
    }

    pub fn newline(&mut self) {
        self.space = false;
        if !self.s.is_empty() {
            self.newlines = (self.newlines + 1).min(2);
        }
    }

    /// End a paragraph with an empty line after it.
    pub fn blank_line(&mut self) {
        self.newline();
        self.newline();
    }

    pub fn space(&mut self) {
        self.space = true;
    }

    pub fn push(&mut self, c: char) {
        if self.full {
            return;
        }
        let cr = self.after_cr;
        self.after_cr = c == '\r';
        match c {
            '\n' if cr => {}
            '\r' | '\n' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}' => self.newline(),
            c if c.is_whitespace() => self.space = true,
            c if c.is_control() || matches!(c, '\u{FEFF}' | '\u{FFFD}' | '\u{200B}' | '\u{AD}') => {}
            c => {
                if self.newlines > 0 {
                    let n = usize::from(self.newlines);
                    if self.lines + n >= PREVIEW_TEXT_LINES || self.chars + n >= PREVIEW_TEXT_CHARS {
                        self.full = true;
                        return;
                    }
                    for _ in 0..n {
                        self.s.push('\n');
                    }
                    self.lines += n;
                    self.chars += n;
                    self.newlines = 0;
                    self.space = false;
                } else if self.space && !self.s.is_empty() {
                    self.s.push(' ');
                    self.chars += 1;
                }
                self.space = false;
                if self.chars >= PREVIEW_TEXT_CHARS {
                    self.full = true;
                    return;
                }
                self.s.push(c);
                self.chars += 1;
                if self.chars >= PREVIEW_TEXT_CHARS {
                    self.full = true;
                }
            }
        }
    }

    pub fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            if self.full {
                return;
            }
            self.push(c);
        }
    }

    pub fn finish(self) -> Option<String> {
        let s = self.s.trim_end().to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// Whether `s` reads as words rather than glyph numbers or binary: mostly
/// letters, some of them grouped into words.
pub(crate) fn looks_like_words(s: &str) -> bool {
    let (mut letters, mut other, mut spaces) = (0usize, 0usize, 0usize);
    for c in s.chars() {
        if c.is_whitespace() {
            spaces += 1;
        } else if c.is_alphanumeric() {
            letters += 1;
        } else {
            other += 1;
        }
    }
    let total = letters + other;
    total > 0 && letters * 10 >= total * 6 && (spaces > 0 || total < 40)
}

// ---------------------------------------------------------------------------
// Character sets

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Cp1252,
}

const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D, 0, 0,
    0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
];

/// A Windows-1252 byte as a character (`None` for the five undefined ones).
pub(crate) fn cp1252(b: u8) -> Option<char> {
    match b {
        0x80..=0x9F => {
            let u = CP1252_HIGH[usize::from(b - 0x80)];
            (u != 0).then(|| char::from_u32(u32::from(u))).flatten()
        }
        _ => Some(char::from(b)),
    }
}

pub(crate) fn cp1252_string(d: &[u8]) -> String {
    d.iter().filter_map(|&b| cp1252(b)).collect()
}

pub(crate) fn utf16_string(d: &[u8], le: bool) -> String {
    let units = d.as_chunks::<2>().0.iter().map(|p| if le { u16::from_le_bytes(*p) } else { u16::from_be_bytes(*p) });
    char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')).collect()
}

/// The valid UTF-8 prefix of `d`, allowing one character cut at the end.
fn utf8_prefix(d: &[u8]) -> Option<&str> {
    match std::str::from_utf8(d) {
        Ok(s) => Some(s),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&d[..e.valid_up_to()]).ok(),
        Err(_) => None,
    }
}

/// Text in a named character set (MIME, XML), UTF-8 or Windows-1252 when
/// unknown.
pub(crate) fn decode_named(d: &[u8], charset: &str) -> String {
    let cs = charset.trim().trim_matches('"').to_ascii_lowercase();
    match cs.as_str() {
        "utf-16" | "utf-16le" => utf16_string(d, true),
        "utf-16be" => utf16_string(d, false),
        "iso-8859-1" | "iso-8859-15" | "latin1" | "windows-1252" | "cp1252" | "us-ascii" | "ascii" => cp1252_string(d),
        _ => match std::str::from_utf8(d) {
            Ok(s) => s.to_string(),
            Err(_) if cs.is_empty() || cs == "utf-8" || cs == "utf8" => {
                utf8_prefix(d).map_or_else(|| cp1252_string(d), str::to_string)
            }
            Err(_) => String::from_utf8_lossy(d).into_owned(),
        },
    }
}

fn printable_ratio_ok(s: &str) -> bool {
    let (mut good, mut bad) = (0usize, 0usize);
    for c in s.chars() {
        if c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{0C}') || c == '\u{FFFD}' {
            bad += 1;
        } else {
            good += 1;
        }
    }
    good > 0 && bad * 100 <= (good + bad) * 5
}

/// The character set of a text file's head, or `None` for binary data.
pub(crate) fn sniff(head: &[u8]) -> Option<Charset> {
    let probe = &head[..head.len().min(64 << 10)];
    if probe.len() >= 2 && (probe[..2] == [0xFF, 0xFE] || probe[..2] == [0xFE, 0xFF]) {
        let le = probe[0] == 0xFF;
        let s = utf16_string(&probe[2..], le);
        return printable_ratio_ok(&s).then_some(if le { Charset::Utf16Le } else { Charset::Utf16Be });
    }
    if probe.contains(&0) {
        return None;
    }
    if let Some(s) = utf8_prefix(probe)
        && probe.len() - s.len() < 4
    {
        return printable_ratio_ok(s).then_some(Charset::Utf8);
    }
    let undefined = probe.iter().filter(|&&b| cp1252(b).is_none()).count();
    if undefined * 100 > probe.len() {
        return None;
    }
    printable_ratio_ok(&cp1252_string(probe)).then_some(Charset::Cp1252)
}

pub(crate) fn decode(d: &[u8], cs: Charset) -> String {
    match cs {
        Charset::Utf8 => {
            let d = d.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(d);
            utf8_prefix(d).map_or_else(|| String::from_utf8_lossy(d).into_owned(), str::to_string)
        }
        Charset::Utf16Le => utf16_string(d.get(2..).unwrap_or(&[]), true),
        Charset::Utf16Be => utf16_string(d.get(2..).unwrap_or(&[]), false),
        Charset::Cp1252 => cp1252_string(d),
    }
}

// ---------------------------------------------------------------------------
// Plain text, e-mail, RTF

/// How much of a text file is read.
const TEXT_READ: usize = 64 << 10;
/// How much of an e-mail is read (headers and attachments come first).
const MAIL_READ: usize = 512 << 10;

/// Text files: plain text, CSV, Markdown, e-mail, mailboxes, RTF.
pub(crate) fn plain(ctx: &Ctx<'_>, head: &[u8]) -> Option<Preview> {
    let cs = sniff(head)?;
    let mut p = Preview::default();
    if head.starts_with(b"{\\rtf") {
        let d = ctx.head(0, TEXT_READ * 4);
        let mut out = TextOut::new();
        rtf(&d, &mut out);
        p.text = out.finish();
        return Some(ctx.finish(p));
    }
    let probe = decode(&head[..head.len().min(4096)], cs);
    if is_mail(&probe) {
        let d = ctx.head(0, MAIL_READ);
        let s = decode(&d, cs);
        mail(&s, &mut p);
        return Some(ctx.finish(p));
    }
    let d = ctx.head(0, TEXT_READ);
    let mut out = TextOut::new();
    out.push_str(&decode(&d, cs));
    p.text = out.finish();
    // A file of nothing but spaces still is a text file.
    Some(ctx.finish(p))
}

fn header_name(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    (!name.is_empty() && name.len() < 40 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then_some(name)
}

/// An e-mail (or a mailbox) starts with headers and has a few telltale ones.
fn is_mail(s: &str) -> bool {
    let mut lines = s.lines().peekable();
    let mbox = s.starts_with("From ");
    if mbox {
        lines.next();
    }
    let mut known = 0;
    let mut count = 0;
    for l in lines.take(60) {
        if l.is_empty() {
            break;
        }
        if l.starts_with([' ', '\t']) {
            continue;
        }
        let Some(name) = header_name(l) else { return false };
        count += 1;
        if ["from", "subject", "date", "to", "received", "return-path", "message-id", "mime-version"]
            .contains(&name.to_ascii_lowercase().as_str())
        {
            known += 1;
        }
    }
    count >= 2 && known >= 2 || mbox && known >= 1
}

/// Headers (names lowercased, continuation lines unfolded) and the body.
fn split_headers(s: &str) -> (Vec<(String, String)>, &str) {
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let (line, next) = match rest.find('\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            return (headers, next);
        }
        if line.starts_with([' ', '\t']) {
            if let Some(h) = headers.last_mut()
                && h.1.len() < 4096
            {
                h.1.push(' ');
                h.1.push_str(line.trim());
            }
        } else if let Some(name) = header_name(line) {
            if headers.len() < 200 {
                headers.push((name.to_ascii_lowercase(), line[name.len() + 1..].trim().to_string()));
            }
        } else {
            // Not a header: the body starts here.
            return (headers, rest);
        }
        rest = next;
    }
    (headers, rest)
}

fn header<'h>(h: &'h [(String, String)], name: &str) -> Option<&'h str> {
    h.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn mail(s: &str, p: &mut Preview) {
    let s = if s.starts_with("From ") { s.split_once('\n').map_or("", |x| x.1) } else { s };
    // A mailbox: only the first message.
    let s = s.find("\nFrom ").map_or(s, |i| &s[..i]);
    let (headers, body) = split_headers(s);
    for (name, label) in [("from", "From"), ("to", "To"), ("subject", "Subject"), ("date", "Date")] {
        if let Some(v) = header(&headers, name) {
            fact(p, label, &decode_words(v));
        }
    }
    let mut out = TextOut::new();
    if let Some(t) = part_text(&headers, body, 0, false).or_else(|| part_text(&headers, body, 0, true)) {
        out.push_str(&t);
    }
    p.text = out.finish();
}

/// A MIME parameter (`boundary`, `charset`) of a header value.
fn param(v: &str, name: &str) -> Option<String> {
    for part in v.split(';').skip(1) {
        let (k, val) = part.split_once('=')?;
        if k.trim().eq_ignore_ascii_case(name) {
            return Some(val.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// The text of the first text/plain part (or text/html with `html`).
fn part_text(headers: &[(String, String)], body: &str, depth: usize, html: bool) -> Option<String> {
    let ct = header(headers, "content-type").unwrap_or("text/plain");
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if mime.starts_with("multipart/") {
        if depth >= 4 {
            return None;
        }
        let b = param(ct, "boundary")?;
        let delim = format!("--{b}");
        let mut parts = body.split(delim.as_str()).skip(1).take(50);
        return parts.find_map(|part| {
            if part.starts_with("--") {
                return None;
            }
            let part = part.trim_start_matches([' ', '\t']);
            let part = part.strip_prefix("\r\n").or_else(|| part.strip_prefix('\n')).unwrap_or(part);
            let (h, b) = split_headers(part);
            part_text(&h, b, depth + 1, html)
        });
    }
    let want = if html { "text/html" } else { "text/plain" };
    if mime != want {
        return None;
    }
    if header(headers, "content-disposition").is_some_and(|d| d.trim().to_ascii_lowercase().starts_with("attachment")) {
        return None;
    }
    let cte = header(headers, "content-transfer-encoding").unwrap_or("").trim().to_ascii_lowercase();
    let body = &body[..body.len().min(256 << 10)];
    let text = match cte.as_str() {
        "base64" | "quoted-printable" => {
            let bytes =
                if cte == "base64" { base64(body.as_bytes()) } else { quoted_printable(body.as_bytes(), false) };
            decode_named(&bytes, &param(ct, "charset").unwrap_or_default())
        }
        _ => body.to_string(),
    };
    Some(if html { strip_html(&text) } else { text })
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

pub(crate) fn base64(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut n) = (0u32, 0);
    for &c in s {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        n += 1;
        if n == 4 {
            out.extend([(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            (acc, n) = (0, 0);
        }
    }
    match n {
        2 => out.push((acc >> 4) as u8),
        3 => out.extend([(acc >> 10) as u8, (acc >> 2) as u8]),
        _ => {}
    }
    out
}

/// Quoted-printable (with `underscore`, the Q encoding of header words).
fn quoted_printable(s: &[u8], underscore: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == b'=' {
            if s.get(i + 1) == Some(&b'\r') && s.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
            if s.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let (Some(h), Some(l)) = (s.get(i + 1).and_then(|&b| hex(b)), s.get(i + 2).and_then(|&b| hex(b))) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(if underscore && c == b'_' { b' ' } else { c });
        i += 1;
    }
    out
}

/// A header value with its RFC 2047 encoded words decoded.
pub(crate) fn decode_words(v: &str) -> String {
    let mut out = String::new();
    let mut rest = v;
    let mut last_was_word = false;
    while let Some(i) = rest.find("=?") {
        let (before, after) = rest.split_at(i);
        let word = after[2..].split_once('?').and_then(|(cs, r)| {
            let (enc, r) = r.split_once('?')?;
            let (text, r) = r.split_once("?=")?;
            let bytes = match enc {
                "B" | "b" => base64(text.as_bytes()),
                "Q" | "q" => quoted_printable(text.as_bytes(), true),
                _ => return None,
            };
            let cs = cs.split('*').next().unwrap_or(cs);
            Some((decode_named(&bytes, cs), r))
        });
        match word {
            Some((w, r)) => {
                if !(last_was_word && before.trim().is_empty()) {
                    out.push_str(before);
                }
                out.push_str(&w);
                rest = r;
                last_was_word = true;
            }
            None => {
                out.push_str(&rest[..i + 2]);
                rest = &rest[i + 2..];
                last_was_word = false;
            }
        }
    }
    out.push_str(rest);
    out
}

/// HTML as text, roughly: tags dropped (scripts and styles with their
/// content), block ends as new lines, entities decoded.
pub(crate) fn strip_html(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let (tag, tag_end) = match rest[i..].find('>') {
            Some(e) => (&rest[i + 1..i + e], i + e + 1),
            None => (&rest[i + 1..], rest.len()),
        };
        let tag = tag.to_ascii_lowercase();
        let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        rest = &rest[tag_end..];
        if (name == "script" || name == "style") && !tag.starts_with('/') {
            let close = format!("</{name}");
            let at = rest.as_bytes().windows(close.len()).position(|w| w.eq_ignore_ascii_case(close.as_bytes()));
            rest = at.map_or("", |j| &rest[j..]);
            continue;
        }
        if ["br", "p", "div", "tr", "li", "h1", "h2", "h3", "h4", "h5", "h6", "title", "table"].contains(&name.as_str())
        {
            out.push('\n');
        } else if name == "td" || name == "th" {
            out.push(' ');
        }
    }
    out.push_str(rest);
    decode_entities(&out)
}

/// XML/HTML character references and the common named entities.
pub(crate) fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => {
                    let n = name.strip_prefix('#')?;
                    let v = match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(v)?
                }
            };
            Some((c, e + 1))
        });
        match decoded {
            Some((c, n)) => {
                out.push(c);
                rest = &rest[n..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// RTF groups whose content isn't text.
const RTF_SKIP: &[&[u8]] = &[
    b"fonttbl",
    b"colortbl",
    b"stylesheet",
    b"info",
    b"pict",
    b"object",
    b"header",
    b"headerl",
    b"headerr",
    b"headerf",
    b"footer",
    b"footerl",
    b"footerr",
    b"footerf",
    b"listtable",
    b"listoverridetable",
    b"revtbl",
    b"rsidtbl",
    b"generator",
    b"xmlnstbl",
    b"themedata",
    b"colorschememapping",
    b"datastore",
    b"latentstyles",
    b"fldinst",
    b"filetbl",
];

/// RTF's text, crudely: groups that hold no text skipped, `\par` as a new
/// line, `\'hh` and `\uN` decoded.
pub(crate) fn rtf(d: &[u8], out: &mut TextOut) {
    let mut skip_stack: Vec<bool> = Vec::new();
    let mut skip = false;
    let mut uc = 1usize;
    let mut to_skip = 0usize;
    let mut i = 0;
    while i < d.len() && !out.is_full() {
        let c = d[i];
        match c {
            b'{' => {
                if skip_stack.len() >= 256 {
                    return;
                }
                skip_stack.push(skip);
                i += 1;
                if d.get(i..i + 2) == Some(b"\\*") {
                    skip = true;
                } else if d.get(i) == Some(&b'\\') {
                    let w: Vec<u8> =
                        d[i + 1..].iter().take(32).take_while(|b| b.is_ascii_alphabetic()).copied().collect();
                    if RTF_SKIP.contains(&w.as_slice()) {
                        skip = true;
                    }
                }
                continue;
            }
            b'}' => {
                skip = skip_stack.pop().unwrap_or(false);
                i += 1;
                continue;
            }
            b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            b'\\' => {
                i += 1;
                let Some(&n) = d.get(i) else { return };
                if n.is_ascii_alphabetic() {
                    let start = i;
                    while i < d.len() && d[i].is_ascii_alphabetic() && i - start < 32 {
                        i += 1;
                    }
                    let word = &d[start..i];
                    let pstart = i;
                    if d.get(i) == Some(&b'-') {
                        i += 1;
                    }
                    while i < d.len() && d[i].is_ascii_digit() && i - pstart < 10 {
                        i += 1;
                    }
                    let num: Option<i64> = std::str::from_utf8(&d[pstart..i]).ok().and_then(|s| s.parse().ok());
                    if d.get(i) == Some(&b' ') {
                        i += 1;
                    }
                    if to_skip > 0 {
                        to_skip -= 1;
                        continue;
                    }
                    if skip {
                        continue;
                    }
                    match word {
                        b"par" | b"line" | b"sect" | b"page" | b"row" => out.newline(),
                        b"tab" | b"cell" => out.space(),
                        b"uc" => uc = num.unwrap_or(1).clamp(0, 4) as usize,
                        b"u" => {
                            let n = num.unwrap_or(0);
                            let n = if n < 0 { n + 65_536 } else { n };
                            if let Some(ch) = u32::try_from(n).ok().and_then(char::from_u32) {
                                out.push(ch);
                            }
                            to_skip = uc;
                        }
                        b"emdash" => out.push('—'),
                        b"endash" => out.push('–'),
                        b"bullet" => out.push('•'),
                        b"lquote" => out.push('‘'),
                        b"rquote" => out.push('’'),
                        b"ldblquote" => out.push('“'),
                        b"rdblquote" => out.push('”'),
                        _ => {}
                    }
                    continue;
                }
                i += 1;
                match n {
                    b'\'' => {
                        let b = d.get(i).and_then(|&h| hex(h)).zip(d.get(i + 1).and_then(|&l| hex(l)));
                        i += 2;
                        if to_skip > 0 {
                            to_skip -= 1;
                        } else if !skip
                            && let Some((h, l)) = b
                            && let Some(ch) = cp1252(h << 4 | l)
                        {
                            out.push(ch);
                        }
                    }
                    b'\\' | b'{' | b'}' if !skip => out.push(char::from(n)),
                    b'~' if !skip => out.push(' '),
                    b'_' if !skip => out.push('-'),
                    b'\r' | b'\n' if !skip => out.newline(),
                    _ => {}
                }
                continue;
            }
            _ => {}
        }
        i += 1;
        if to_skip > 0 {
            to_skip -= 1;
        } else if !skip && let Some(ch) = cp1252(c) {
            out.push(ch);
        }
    }
}
