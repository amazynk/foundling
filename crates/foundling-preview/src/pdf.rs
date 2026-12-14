//! PDF: page count, title and author, the first pages' text, or the page
//! image of a scanned document.
//!
//! The file isn't parsed through its cross-reference table (carved and
//! damaged files often lose it): objects are found by scanning the first
//! few MiB (and the last 256 KiB) for `N G obj`, including those packed in
//! object streams. Text comes from the content streams' text operators,
//! decoded through the fonts' ToUnicode maps when they have one; text that
//! doesn't read as words is dropped rather than shown as gibberish.

use std::collections::HashMap;

use crate::ctx::{Ctx, INFLATE_MAX, MAX_DEPTH, PICTURE_MAX, fact, find, inflate, with_picture};
use crate::text::{TextOut, cp1252, cp1252_string, looks_like_words, utf16_string};
use crate::{PictureSource, Preview};

/// How much of the start of the file is scanned for objects.
const HEAD: usize = 4 << 20;
/// How much of the end (where incremental updates and the trailer go).
const TAIL: usize = 256 << 10;
/// Pages whose text is read, at most.
const TEXT_PAGES: usize = 10;
/// Content stream bytes interpreted in all.
const CONTENT_MAX: usize = 2 << 20;

pub(crate) fn is_pdf(h: &[u8]) -> bool {
    find(&h[..h.len().min(1024)], b"%PDF-", 0).is_some()
}

#[derive(Debug, Clone, PartialEq)]
enum Obj {
    Null,
    Bool,
    Num(f64),
    Str(Vec<u8>),
    Name(Vec<u8>),
    Arr(Vec<Obj>),
    Dict(Vec<(Vec<u8>, Obj)>),
    Ref(u32),
    Op(Vec<u8>),
}

impl Obj {
    fn get(&self, key: &[u8]) -> Option<&Obj> {
        match self {
            Obj::Dict(d) => d.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn name(&self) -> Option<&[u8]> {
        match self {
            Obj::Name(n) => Some(n),
            _ => None,
        }
    }
    fn num(&self) -> Option<f64> {
        match self {
            Obj::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn is_type(&self, t: &[u8]) -> bool {
        self.get(b"Type").and_then(Obj::name) == Some(t)
    }
}

// ---------------------------------------------------------------------------
// Lexer and parser

fn is_ws(b: u8) -> bool {
    matches!(b, 0 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}
fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}
fn is_regular(b: u8) -> bool {
    !is_ws(b) && !is_delim(b)
}

fn skip_ws(d: &[u8], pos: &mut usize) {
    while *pos < d.len() {
        if is_ws(d[*pos]) {
            *pos += 1;
        } else if d[*pos] == b'%' {
            while *pos < d.len() && d[*pos] != b'\n' && d[*pos] != b'\r' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn hexval(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|v| v as u8)
}

fn literal(d: &[u8], pos: &mut usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut depth = 1usize;
    *pos += 1;
    while *pos < d.len() {
        let c = d[*pos];
        *pos += 1;
        match c {
            b'(' => {
                depth += 1;
                out.push(c);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                out.push(c);
            }
            b'\\' => {
                let Some(&e) = d.get(*pos) else { break };
                *pos += 1;
                match e {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'0'..=b'7' => {
                        let mut v = u32::from(e - b'0');
                        for _ in 0..2 {
                            match d.get(*pos) {
                                Some(&o @ b'0'..=b'7') => {
                                    v = v * 8 + u32::from(o - b'0');
                                    *pos += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push(v as u8);
                    }
                    b'\r' => {
                        if d.get(*pos) == Some(&b'\n') {
                            *pos += 1;
                        }
                    }
                    b'\n' => {}
                    _ => out.push(e),
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn hexstr(d: &[u8], pos: &mut usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut hi: Option<u8> = None;
    *pos += 1;
    while *pos < d.len() {
        let c = d[*pos];
        *pos += 1;
        if c == b'>' {
            break;
        }
        if let Some(v) = hexval(c) {
            match hi.take() {
                Some(h) => out.push(h << 4 | v),
                None => hi = Some(v),
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn regular_run(d: &[u8], pos: &mut usize) -> Vec<u8> {
    let start = *pos;
    while *pos < d.len() && is_regular(d[*pos]) {
        *pos += 1;
    }
    d[start..*pos].to_vec()
}

fn name(d: &[u8], pos: &mut usize) -> Vec<u8> {
    *pos += 1;
    let raw = regular_run(d, pos);
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'#'
            && let (Some(h), Some(l)) =
                (raw.get(i + 1).and_then(|&b| hexval(b)), raw.get(i + 2).and_then(|&b| hexval(b)))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn integer_at(d: &[u8], pos: &mut usize) -> Option<u64> {
    let start = *pos;
    while *pos < d.len() && d[*pos].is_ascii_digit() && *pos - start < 12 {
        *pos += 1;
    }
    std::str::from_utf8(&d[start..*pos]).ok()?.parse().ok()
}

/// One value at `pos`. Always moves `pos` forward unless at the end.
fn parse(d: &[u8], pos: &mut usize, depth: usize) -> Option<Obj> {
    skip_ws(d, pos);
    let &c = d.get(*pos)?;
    if depth > 32 {
        *pos += 1;
        return None;
    }
    match c {
        b'<' if d.get(*pos + 1) == Some(&b'<') => {
            *pos += 2;
            let mut entries = Vec::new();
            loop {
                skip_ws(d, pos);
                match d.get(*pos) {
                    None => break,
                    Some(b'>') => {
                        *pos += if d.get(*pos + 1) == Some(&b'>') { 2 } else { 1 };
                        break;
                    }
                    Some(b'/') => {
                        let k = name(d, pos);
                        let v = parse(d, pos, depth + 1).unwrap_or(Obj::Null);
                        if entries.len() < 4096 {
                            entries.push((k, v));
                        }
                    }
                    Some(_) => {
                        // Not a key: a broken dictionary. Skip the value.
                        let before = *pos;
                        let v = parse(d, pos, depth + 1);
                        if *pos == before {
                            *pos += 1;
                        }
                        if matches!(v, Some(Obj::Op(ref o)) if o == b"endobj" || o == b"stream") {
                            break;
                        }
                    }
                }
            }
            Some(Obj::Dict(entries))
        }
        b'<' => Some(Obj::Str(hexstr(d, pos))),
        b'(' => Some(Obj::Str(literal(d, pos))),
        b'[' => {
            *pos += 1;
            let mut items = Vec::new();
            loop {
                skip_ws(d, pos);
                match d.get(*pos) {
                    None => break,
                    Some(b']') => {
                        *pos += 1;
                        break;
                    }
                    Some(_) => {
                        let v = parse(d, pos, depth + 1);
                        if let Some(Obj::Op(o)) = &v
                            && (o == b"endobj" || o == b"stream")
                        {
                            break;
                        }
                        if let Some(v) = v
                            && items.len() < 65_536
                        {
                            items.push(v);
                        }
                    }
                }
            }
            Some(Obj::Arr(items))
        }
        b'/' => Some(Obj::Name(name(d, pos))),
        b'0'..=b'9' | b'+' | b'-' | b'.' => {
            let start = *pos;
            *pos += 1;
            while *pos < d.len() && (d[*pos].is_ascii_digit() || d[*pos] == b'.') && *pos - start < 32 {
                *pos += 1;
            }
            let text = std::str::from_utf8(&d[start..*pos]).ok()?;
            let v: f64 = text.parse().unwrap_or(0.0);
            // `N G R`: a reference.
            if c.is_ascii_digit() && !text.contains('.') {
                let save = *pos;
                skip_ws(d, pos);
                if integer_at(d, pos).is_some() {
                    skip_ws(d, pos);
                    if d.get(*pos) == Some(&b'R') && d.get(*pos + 1).is_none_or(|&b| !is_regular(b)) {
                        *pos += 1;
                        return Some(Obj::Ref(v.min(f64::from(u32::MAX)) as u32));
                    }
                }
                *pos = save;
            }
            Some(Obj::Num(v))
        }
        b')' | b'>' | b']' | b'{' | b'}' => {
            *pos += 1;
            None
        }
        _ => {
            let w = regular_run(d, pos);
            if w.is_empty() {
                *pos += 1;
                return None;
            }
            Some(match w.as_slice() {
                b"true" | b"false" => Obj::Bool,
                b"null" => Obj::Null,
                _ => Obj::Op(w),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Objects

/// Where a stream's data is in the file.
#[derive(Debug, Clone, Copy)]
struct StreamAt {
    off: u64,
    len: Option<u64>,
    /// Indirect /Length, resolved later.
    len_ref: Option<u32>,
}

#[derive(Debug)]
struct Entry {
    obj: Obj,
    stream: Option<StreamAt>,
}

struct Doc<'c, 'a> {
    ctx: &'c Ctx<'a>,
    /// (file offset, bytes) of the scanned regions.
    regions: Vec<(u64, Vec<u8>)>,
    objs: HashMap<u32, Entry>,
    /// Object numbers in the order found.
    order: Vec<u32>,
    trailers: Vec<Obj>,
    content_used: usize,
}

impl<'a> Doc<'_, 'a> {
    fn get<'s>(&'s self, o: &'s Obj) -> Option<&'s Obj> {
        match o {
            Obj::Ref(n) => self.objs.get(n).map(|e| &e.obj),
            o => Some(o),
        }
    }

    fn entry(&self, o: &Obj) -> Option<&Entry> {
        match o {
            Obj::Ref(n) => self.objs.get(n),
            _ => None,
        }
    }

    fn scan(&mut self) {
        for r in 0..self.regions.len() {
            let (base, data) = std::mem::take(&mut self.regions[r]);
            self.scan_region(base, &data);
            self.regions[r] = (base, data);
        }
        // Object streams (PDF 1.5+): many small objects packed and compressed.
        let stms: Vec<u32> = self.order.iter().copied().filter(|n| self.objs[n].obj.is_type(b"ObjStm")).collect();
        for n in stms.into_iter().take(64) {
            let Some(e) = self.objs.get(&n) else { continue };
            let (obj, stream) = (e.obj.clone(), e.stream);
            let Some(s) = stream else { continue };
            let Some((data, _)) = self.stream_data(&obj, s, INFLATE_MAX) else { continue };
            self.scan_objstm(&obj, &data);
        }
    }

    fn scan_region(&mut self, base: u64, d: &[u8]) {
        let mut from = 0;
        while let Some(at) = find(d, b"obj", from) {
            from = at + 3;
            if at == 0 || !is_ws(d[at - 1]) || d.get(at + 3).is_some_and(|&b| is_regular(b)) {
                continue;
            }
            // Back over `N G `.
            let mut i = at;
            let mut nums = [0u64; 2];
            let mut ok = true;
            for slot in nums.iter_mut().rev() {
                while i > 0 && is_ws(d[i - 1]) {
                    i -= 1;
                }
                let end = i;
                while i > 0 && d[i - 1].is_ascii_digit() && end - i < 10 {
                    i -= 1;
                }
                match std::str::from_utf8(&d[i..end]).ok().and_then(|s| s.parse().ok()) {
                    Some(v) => *slot = v,
                    None => ok = false,
                }
            }
            if !ok || (i > 0 && is_regular(d[i - 1])) || nums[0] > u64::from(u32::MAX) {
                continue;
            }
            if !self.ctx.step() {
                return;
            }
            let mut pos = at + 3;
            let Some(obj) = parse(d, &mut pos, 0) else { continue };
            // What the value spans isn't scanned again (an unclosed array
            // would otherwise be read once per `obj` inside it).
            from = from.max(pos);
            let mut stream = None;
            skip_ws(d, &mut pos);
            if d.get(pos..pos + 6) == Some(b"stream") {
                pos += 6;
                if d.get(pos) == Some(&b'\r') {
                    pos += 1;
                }
                if d.get(pos) == Some(&b'\n') {
                    pos += 1;
                }
                let off = base + pos as u64;
                let (len, len_ref) = match obj.get(b"Length") {
                    Some(Obj::Num(n)) if *n >= 0.0 && *n < 1e15 => (Some(*n as u64), None),
                    Some(Obj::Ref(r)) => (None, Some(*r)),
                    _ => (None, None),
                };
                let mut s = StreamAt { off, len, len_ref };
                // A /Length that doesn't land on `endstream` is a lie.
                if let Some(l) = s.len {
                    let end = pos as u64 + l;
                    let near = usize::try_from(end).ok().and_then(|e| d.get(e..e.saturating_add(32).min(d.len())));
                    let fits = off.saturating_add(l) <= self.ctx.size();
                    let lands = near.is_none_or(|n| find(n, b"endstream", 0).is_some());
                    if !fits || !lands {
                        s.len = None;
                    }
                }
                if s.len.is_none() && s.len_ref.is_none() {
                    s.len = find(d, b"endstream", pos).map(|e| {
                        let mut e = e;
                        while e > pos && matches!(d[e - 1], b'\r' | b'\n') {
                            e -= 1;
                        }
                        (e - pos) as u64
                    });
                }
                if let Some(l) = s.len
                    && let Some(e) = usize::try_from(pos as u64 + l).ok()
                    && e <= d.len()
                {
                    from = from.max(e);
                }
                stream = Some(s);
            }
            if obj.get(b"Root").is_some() && obj.is_type(b"XRef") {
                self.trailers.push(obj.clone());
            }
            let num = nums[0] as u32;
            if !self.objs.contains_key(&num) {
                self.order.push(num);
            }
            self.objs.insert(num, Entry { obj, stream });
        }
        let mut from = 0;
        for _ in 0..64 {
            let Some(at) = find(d, b"trailer", from) else { break };
            let mut pos = at + 7;
            if let Some(t @ Obj::Dict(_)) = parse(d, &mut pos, 0) {
                self.trailers.push(t);
            }
            from = pos.max(at + 7);
        }
    }

    fn scan_objstm(&mut self, stm: &Obj, d: &[u8]) {
        let n = stm.get(b"N").and_then(Obj::num).unwrap_or(0.0).clamp(0.0, 10_000.0) as usize;
        let first = stm.get(b"First").and_then(Obj::num).unwrap_or(0.0).max(0.0) as usize;
        let mut pos = 0;
        let mut pairs = Vec::new();
        for _ in 0..n {
            let (Some(Obj::Num(num)), Some(Obj::Num(off))) = (parse(d, &mut pos, 0), parse(d, &mut pos, 0)) else {
                break;
            };
            pairs.push((num as u32, off as usize));
        }
        for (num, off) in pairs {
            if !self.ctx.step() {
                return;
            }
            let mut p = first.saturating_add(off);
            if p >= d.len() || self.objs.contains_key(&num) {
                continue;
            }
            if let Some(obj) = parse(d, &mut p, 0) {
                self.order.push(num);
                self.objs.insert(num, Entry { obj, stream: None });
            }
        }
    }

    /// A stream's raw bytes (cut at the first unreadable byte) and whether
    /// all of it was there.
    fn raw(&self, s: StreamAt, cap: u64) -> Option<(Vec<u8>, bool)> {
        let len = match (s.len, s.len_ref) {
            (Some(l), _) => Some(l),
            (None, Some(r)) => self.objs.get(&r).and_then(|e| e.obj.num()).map(|n| n.max(0.0) as u64),
            _ => None,
        };
        let len = len.filter(|&l| s.off.saturating_add(l) <= self.ctx.size());
        let (want, known) = match len {
            Some(l) => (l.min(cap), l <= cap),
            None => ((self.ctx.size().saturating_sub(s.off)).min(cap), false),
        };
        // From a scanned region when it's there.
        for (base, data) in &self.regions {
            if s.off >= *base && s.off + want <= base + data.len() as u64 {
                let a = (s.off - base) as usize;
                return Some((data[a..a + want as usize].to_vec(), known));
            }
        }
        let d = self.ctx.head(s.off, want as usize);
        let whole = d.len() as u64 == want && known;
        Some((d, whole))
    }

    /// A stream decoded (no filter or FlateDecode).
    fn stream_data(&self, obj: &Obj, s: StreamAt, cap: usize) -> Option<(Vec<u8>, bool)> {
        let filters: Vec<&[u8]> = match obj.get(b"Filter") {
            None => Vec::new(),
            Some(Obj::Name(n)) => vec![n.as_slice()],
            Some(Obj::Arr(a)) => a.iter().filter_map(Obj::name).collect(),
            Some(_) => return None,
        };
        match filters.as_slice() {
            [] => self.raw(s, cap as u64),
            [b"FlateDecode" | b"Fl"] => {
                let (raw, whole) = self.raw(s, (cap as u64).min(INFLATE_MAX as u64))?;
                let (mut out, ok) = inflate(&raw, true, cap);
                if out.is_empty() && !ok {
                    out = inflate(&raw, false, cap).0;
                }
                Some((out, ok && whole))
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// The preview

pub(crate) fn preview(ctx: &Ctx<'_>, _head: &[u8]) -> Option<Preview> {
    let mut regions = vec![(0u64, ctx.head(0, HEAD))];
    if ctx.size() > HEAD as u64 {
        let off = ctx.size().saturating_sub(TAIL as u64).max(HEAD as u64);
        regions.push((off, ctx.head(off, TAIL)));
    }
    let mut doc = Doc { ctx, regions, objs: HashMap::new(), order: Vec::new(), trailers: Vec::new(), content_used: 0 };
    doc.scan();

    let mut p = Preview::default();
    info(&doc, &mut p);
    let pages = page_list(&doc);
    let count = doc
        .order
        .iter()
        .filter_map(|n| doc.objs[n].obj.is_type(b"Pages").then(|| doc.objs[n].obj.get(b"Count")?.num()).flatten())
        .fold(0.0f64, f64::max);
    let count = if count >= 1.0 {
        count as u64
    } else {
        doc.order.iter().filter(|n| doc.objs[*n].obj.is_type(b"Page")).count() as u64
    };
    if count > 0 && count < 1_000_000 {
        p.facts.insert(0, ("Pages".to_string(), count.to_string()));
    }

    // Text from the first pages; the first page's drawn images.
    let mut out = TextOut::new();
    let mut first_has_text = false;
    let mut first_images: Vec<Vec<u8>> = Vec::new();
    let mut first_res = None;
    for (i, (page, res)) in pages.iter().take(TEXT_PAGES).enumerate() {
        if out.is_full() {
            break;
        }
        let r = page_text(&mut doc, page, res.as_ref(), &mut out);
        if i == 0 {
            first_has_text = r.text_ops > 0;
            first_images = r.drawn;
            first_res = res.clone();
        }
        if i > 0 {
            out.blank_line();
        }
    }
    p.text = out.finish().filter(|t| looks_like_words(t));

    if !first_has_text && !pages.is_empty() {
        let t = scan_image(&doc, first_res.as_ref(), &first_images);
        with_picture(&mut p, t, PictureSource::Page);
    }
    if p.facts.is_empty() && p.text.is_none() && p.thumb.is_none() {
        return None;
    }
    Some(ctx.finish(p))
}

/// A PDF text string: UTF-16 with a BOM, UTF-8 with a BOM, else PDFDocEncoding (≈ Windows-1252).
fn text_string(b: &[u8]) -> String {
    if let Some(r) = b.strip_prefix(&[0xFE, 0xFF]) {
        utf16_string(r, false)
    } else if let Some(r) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(r).into_owned()
    } else {
        cp1252_string(b)
    }
}

fn info(doc: &Doc<'_, '_>, p: &mut Preview) {
    let from_trailer = doc.trailers.iter().rev().find_map(|t| doc.get(t.get(b"Info")?));
    let guess = || {
        doc.order.iter().map(|n| &doc.objs[n].obj).find(|o| {
            o.get(b"Type").is_none()
                && (o.get(b"Title").is_some() || o.get(b"Author").is_some())
                && [b"Producer".as_slice(), b"Creator", b"CreationDate", b"ModDate"].iter().any(|k| o.get(k).is_some())
        })
    };
    let Some(info) = from_trailer.filter(|o| matches!(o, Obj::Dict(_))).or_else(guess) else { return };
    for (key, label) in [(b"Title".as_slice(), "Title"), (b"Author", "Author")] {
        if let Some(Obj::Str(s)) = info.get(key).and_then(|v| doc.get(v)) {
            fact(p, label, &text_string(s));
        }
    }
}

/// The first pages in order, each with its (possibly inherited) resources.
fn page_list(doc: &Doc<'_, '_>) -> Vec<(Obj, Option<Obj>)> {
    let mut out = Vec::new();
    let root = doc
        .trailers
        .iter()
        .rev()
        .find_map(|t| doc.get(t.get(b"Root")?))
        .or_else(|| doc.order.iter().map(|n| &doc.objs[n].obj).find(|o| o.is_type(b"Catalog")));
    if let Some(pages) = root.and_then(|r| doc.get(r.get(b"Pages")?)) {
        let mut budget = 2000;
        walk_pages(doc, pages, None, 0, &mut budget, &mut out);
    }
    if out.is_empty() {
        for n in &doc.order {
            let o = &doc.objs[n].obj;
            if o.is_type(b"Page") {
                let res = o.get(b"Resources").and_then(|r| doc.get(r)).cloned();
                out.push((o.clone(), res));
                if out.len() >= TEXT_PAGES {
                    break;
                }
            }
        }
    }
    out
}

fn walk_pages(
    doc: &Doc<'_, '_>,
    node: &Obj,
    inherited: Option<&Obj>,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<(Obj, Option<Obj>)>,
) {
    if depth > MAX_DEPTH || out.len() >= TEXT_PAGES || *budget == 0 {
        return;
    }
    *budget -= 1;
    let res = node.get(b"Resources").and_then(|r| doc.get(r)).or(inherited);
    if let Some(Obj::Arr(kids)) = node.get(b"Kids").and_then(|k| doc.get(k)) {
        for k in kids.iter().take(1000) {
            if let Some(kid) = doc.get(k) {
                walk_pages(doc, kid, res, depth + 1, budget, out);
            }
            if out.len() >= TEXT_PAGES || *budget == 0 {
                return;
            }
        }
    } else if node.is_type(b"Page") || node.get(b"Contents").is_some() {
        out.push((node.clone(), res.cloned()));
    }
}

// ---------------------------------------------------------------------------
// Fonts

#[derive(Debug, Default)]
struct Font {
    two_byte: bool,
    map: Option<(HashMap<u32, String>, usize)>,
}

impl Font {
    fn decode(&self, s: &[u8]) -> Option<String> {
        if let Some((map, width)) = &self.map {
            let w = (*width).clamp(1, 4);
            let mut out = String::new();
            for code in s.chunks(w) {
                let c = code.iter().fold(0u32, |v, &b| (v << 8) | u32::from(b));
                if let Some(t) = map.get(&c) {
                    out.push_str(t);
                }
            }
            return Some(out);
        }
        if self.two_byte {
            return None;
        }
        Some(s.iter().filter_map(|&b| cp1252(b)).collect())
    }
}

fn fonts(doc: &Doc<'_, '_>, res: Option<&Obj>) -> HashMap<Vec<u8>, Font> {
    let mut out = HashMap::new();
    let Some(Obj::Dict(fd)) = res.and_then(|r| doc.get(r.get(b"Font")?)) else { return out };
    for (name, f) in fd.iter().take(64) {
        let Some(font) = doc.get(f) else { continue };
        let mut ft = Font { two_byte: font.get(b"Subtype").and_then(Obj::name) == Some(b"Type0"), map: None };
        if let Some(tu @ Obj::Ref(_)) = font.get(b"ToUnicode")
            && let Some(e) = doc.entry(tu)
            && let Some(s) = e.stream
            && let Some((data, _)) = doc.stream_data(&e.obj, s, 1 << 20)
        {
            ft.map = cmap(&data, if ft.two_byte { 2 } else { 1 });
        }
        out.insert(name.clone(), ft);
    }
    out
}

/// A ToUnicode CMap's `bfchar` and `bfrange` entries, and the code width.
fn cmap(d: &[u8], default_width: usize) -> Option<(HashMap<u32, String>, usize)> {
    let mut map = HashMap::new();
    let mut width = 0usize;
    let mut pos = 0;
    let mut toks = Vec::new();
    while pos < d.len() && toks.len() < 200_000 {
        let Some(t) = parse(d, &mut pos, 0) else { continue };
        toks.push(t);
    }
    let code = |b: &[u8]| b.iter().take(4).fold(0u32, |v, &x| (v << 8) | u32::from(x));
    let mut i = 0;
    let mut mode = 0;
    while i < toks.len() && map.len() < 20_000 {
        match &toks[i] {
            Obj::Op(o) if o == b"beginbfchar" => mode = 1,
            Obj::Op(o) if o == b"beginbfrange" => mode = 2,
            Obj::Op(_) => mode = 0,
            Obj::Str(src) if mode == 1 => {
                if let Some(Obj::Str(dst)) = toks.get(i + 1) {
                    width = width.max(src.len());
                    map.insert(code(src), utf16_string(dst, false));
                    i += 1;
                }
            }
            Obj::Str(lo) if mode == 2 => {
                if let (Some(Obj::Str(hi)), Some(dst)) = (toks.get(i + 1), toks.get(i + 2)) {
                    width = width.max(lo.len());
                    let (lo_c, hi_c) = (code(lo), code(hi));
                    let n = hi_c.saturating_sub(lo_c).min(4096);
                    match dst {
                        Obj::Str(base) => {
                            for k in 0..=n {
                                let mut u = base.clone();
                                if let Some(last) = u.len().checked_sub(1) {
                                    let v = u16::from(u[last]) + k as u16;
                                    u[last] = v as u8;
                                    if v > 0xFF && last > 0 {
                                        u[last - 1] = u[last - 1].wrapping_add((v >> 8) as u8);
                                    }
                                }
                                map.insert(lo_c + k, utf16_string(&u, false));
                            }
                        }
                        Obj::Arr(items) => {
                            for (k, it) in items.iter().take(n as usize + 1).enumerate() {
                                if let Obj::Str(u) = it {
                                    map.insert(lo_c + k as u32, utf16_string(u, false));
                                }
                            }
                        }
                        _ => {}
                    }
                    i += 2;
                }
            }
            _ => {}
        }
        i += 1;
    }
    (!map.is_empty()).then_some((map, if width == 0 { default_width } else { width }))
}

// ---------------------------------------------------------------------------
// Content streams

#[derive(Debug, Default)]
struct PageText {
    text_ops: usize,
    /// XObjects drawn with `Do`.
    drawn: Vec<Vec<u8>>,
}

fn page_text(doc: &mut Doc<'_, '_>, page: &Obj, res: Option<&Obj>, out: &mut TextOut) -> PageText {
    let mut r = PageText::default();
    let refs: Vec<Obj> = match page.get(b"Contents") {
        Some(Obj::Arr(a)) => a.iter().take(64).cloned().collect(),
        Some(o) => vec![o.clone()],
        None => return r,
    };
    let fonts = fonts(doc, res);
    let mut content = Vec::new();
    for c in refs {
        let left = CONTENT_MAX.saturating_sub(doc.content_used);
        if left == 0 {
            break;
        }
        let Some(e) = doc.entry(&c) else { continue };
        let Some(s) = e.stream else { continue };
        if let Some((d, _)) = doc.stream_data(&e.obj, s, left.min(INFLATE_MAX)) {
            doc.content_used += d.len();
            content.extend(d);
            content.push(b'\n');
        }
    }
    run_content(&content, &fonts, out, &mut r);
    r
}

fn run_content(d: &[u8], fonts: &HashMap<Vec<u8>, Font>, out: &mut TextOut, r: &mut PageText) {
    let mut pos = 0;
    let mut ops: Vec<Obj> = Vec::new();
    let mut font: Option<&Font> = None;
    let plain = Font::default();
    let mut line_y: Option<f64> = None;
    let mut wrote = false;
    while pos < d.len() && !out.is_full() {
        let Some(t) = parse(d, &mut pos, 0) else { continue };
        let Obj::Op(op) = t else {
            if ops.len() < 64 {
                ops.push(t);
            }
            continue;
        };
        let num = |i: usize| ops.get(i).and_then(Obj::num).unwrap_or(0.0);
        let show = |s: &[u8], out: &mut TextOut, wrote: &mut bool| {
            let f = font.unwrap_or(&plain);
            if let Some(text) = f.decode(s) {
                let bad = text.chars().filter(|c| c.is_control() && !c.is_whitespace()).count();
                if bad * 10 <= text.chars().count() {
                    out.push_str(&text);
                    *wrote = true;
                }
            }
        };
        match op.as_slice() {
            b"BT" => {
                if wrote {
                    out.space();
                }
            }
            b"Tf" => {
                font = ops.first().and_then(Obj::name).and_then(|n| fonts.get(n));
            }
            b"Td" | b"TD" => {
                let (tx, ty) = (num(0), num(1));
                if ty.abs() > 0.5 {
                    out.newline();
                } else if tx > 0.0 {
                    out.space();
                }
                line_y = None;
            }
            b"Tm" => {
                let y = num(5);
                if line_y.is_some_and(|l| (l - y).abs() > 0.5) {
                    out.newline();
                } else {
                    out.space();
                }
                line_y = Some(y);
            }
            b"T*" => out.newline(),
            b"Tj" | b"'" | b"\"" => {
                r.text_ops += 1;
                if op != b"Tj" {
                    out.newline();
                }
                if let Some(Obj::Str(s)) = ops.last() {
                    show(s, out, &mut wrote);
                }
            }
            b"TJ" => {
                r.text_ops += 1;
                if let Some(Obj::Arr(items)) = ops.last() {
                    for it in items {
                        match it {
                            Obj::Str(s) => show(s, out, &mut wrote),
                            Obj::Num(n) if *n < -200.0 => out.space(),
                            _ => {}
                        }
                    }
                }
            }
            b"Do" => {
                if let Some(n) = ops.first().and_then(Obj::name)
                    && r.drawn.len() < 16
                {
                    r.drawn.push(n.to_vec());
                }
            }
            b"BI" => {
                // An inline image: binary data between ID and EI.
                if let Some(id) = find(d, b"ID", pos) {
                    let mut e = id + 2;
                    loop {
                        match find(d, b"EI", e) {
                            Some(x) if x > 0 && is_ws(d[x - 1]) && d.get(x + 2).is_none_or(|&b| !is_regular(b)) => {
                                pos = x + 2;
                                break;
                            }
                            Some(x) => e = x + 2,
                            None => {
                                pos = d.len();
                                break;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        ops.clear();
    }
}

/// The page image of a scan: a DCTDecode image the first page draws, or
/// failing that the first DCTDecode image in the file.
fn scan_image(doc: &Doc<'_, '_>, res: Option<&Obj>, drawn: &[Vec<u8>]) -> Option<crate::Thumb> {
    let is_jpeg_image = |o: &Obj| {
        o.get(b"Subtype").and_then(Obj::name) == Some(b"Image")
            && match o.get(b"Filter") {
                Some(Obj::Name(n)) => n == b"DCTDecode" || n == b"DCT",
                Some(Obj::Arr(a)) => a.len() == 1 && a[0].name().is_some_and(|n| n == b"DCTDecode" || n == b"DCT"),
                _ => false,
            }
    };
    let mut cands: Vec<&Entry> = Vec::new();
    if let Some(Obj::Dict(xo)) = res.and_then(|r| doc.get(r.get(b"XObject")?)) {
        for n in drawn {
            if let Some((_, v)) = xo.iter().find(|(k, _)| k == n)
                && let Some(e) = doc.entry(v)
                && is_jpeg_image(&e.obj)
            {
                cands.push(e);
            }
        }
    }
    if cands.is_empty() {
        cands.extend(doc.order.iter().map(|n| &doc.objs[n]).filter(|e| is_jpeg_image(&e.obj)).take(1));
    }
    for e in cands.into_iter().take(2) {
        let Some(s) = e.stream else { continue };
        let Some((data, _)) = doc.raw(s, PICTURE_MAX) else { continue };
        if let Some(t) = doc.ctx.picture_from(&data, None) {
            return Some(t);
        }
    }
    None
}
