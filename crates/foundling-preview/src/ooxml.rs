//! Word, Excel and PowerPoint files (Office Open XML) and OpenDocument
//! files: the thumbnail they carry, the first text, title, author, and
//! page, slide or sheet counts.

use crate::ctx::{Ctx, fact, with_picture};
use crate::text::{TextOut, decode_entities};
use crate::zip::{self, Member};
use crate::{PictureSource, Preview};

/// Largest XML part read.
const XML_MAX: usize = 8 << 20;
/// Largest metadata part read (core.xml, app.xml, meta.xml).
const META_MAX: usize = 256 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Excel,
    PowerPoint,
    OpenDocument,
}

pub(crate) fn preview(ctx: &Ctx<'_>) -> Option<Preview> {
    let members = zip::members(ctx);
    let get = |name: &str| members.iter().find(|m| m.name == name || m.name.eq_ignore_ascii_case(name));
    let kind = if get("word/document.xml").is_some() {
        Kind::Word
    } else if get("xl/workbook.xml").is_some() || get("xl/sharedStrings.xml").is_some() {
        Kind::Excel
    } else if get("ppt/presentation.xml").is_some() || members.iter().any(|m| m.name.starts_with("ppt/slides/")) {
        Kind::PowerPoint
    } else if get("content.xml").is_some() && get("mimetype").is_some_and(|m| is_odf(ctx, m)) {
        Kind::OpenDocument
    } else {
        return None;
    };
    let mut p = Preview::default();
    let text_of = |m: Option<&Member>, cap: usize| -> Option<String> {
        let (d, _) = zip::read(ctx, m?, cap)?;
        Some(String::from_utf8_lossy(&d).into_owned())
    };

    // Title and author; then counts.
    if kind == Kind::OpenDocument {
        if let Some(meta) = text_of(get("meta.xml"), META_MAX) {
            if let Some(t) = element_text(&meta, "dc:title") {
                fact(&mut p, "Title", &t);
            }
            if let Some(a) = element_text(&meta, "meta:initial-creator").or_else(|| element_text(&meta, "dc:creator")) {
                fact(&mut p, "Author", &a);
            }
            for (attr, label) in [("meta:page-count", "Pages"), ("meta:table-count", "Sheets")] {
                if let Some(n) = attribute(&meta, attr).filter(|n| n != "0") {
                    fact(&mut p, label, &n);
                    break;
                }
            }
        }
    } else {
        if let Some(core) = text_of(get("docProps/core.xml"), META_MAX) {
            if let Some(t) = element_text(&core, "dc:title") {
                fact(&mut p, "Title", &t);
            }
            if let Some(a) = element_text(&core, "dc:creator") {
                fact(&mut p, "Author", &a);
            }
        }
        if let Some(app) = text_of(get("docProps/app.xml"), META_MAX) {
            for (el, label) in [("Pages", "Pages"), ("Slides", "Slides")] {
                if let Some(n) = element_text(&app, el).filter(|n| n.parse::<u64>().is_ok_and(|v| v > 0)) {
                    fact(&mut p, label, &n);
                }
            }
        }
        if kind == Kind::Excel
            && let Some(wb) = text_of(get("xl/workbook.xml"), META_MAX)
        {
            let n = wb.matches("<sheet ").count();
            if n > 0 {
                fact(&mut p, "Sheets", &n.to_string());
            }
        }
    }

    // The thumbnail.
    let thumbs = members.iter().filter(|m| {
        let n = m.name.to_ascii_lowercase();
        n.starts_with("docprops/thumbnail.") || n == "thumbnails/thumbnail.png"
    });
    for m in thumbs.take(2) {
        if let Some((d, _)) = zip::read(ctx, m, crate::ctx::PICTURE_MAX as usize)
            && let Some(t) = ctx.picture_from(&d, None)
        {
            with_picture(&mut p, Some(t), PictureSource::Embedded);
            break;
        }
    }

    // The text.
    let mut out = TextOut::new();
    match kind {
        Kind::Word => {
            if let Some(x) = text_of(get("word/document.xml"), XML_MAX) {
                xml_text(&x, &WORD, &mut out);
            }
        }
        Kind::PowerPoint => {
            for n in 1..=20 {
                if out.is_full() {
                    break;
                }
                let Some(x) = text_of(get(&format!("ppt/slides/slide{n}.xml")), XML_MAX) else { continue };
                xml_text(&x, &SLIDE, &mut out);
                out.blank_line();
            }
        }
        Kind::Excel => {
            if let Some(x) = text_of(get("xl/sharedStrings.xml"), XML_MAX) {
                xml_text(&x, &SHARED_STRINGS, &mut out);
            }
        }
        Kind::OpenDocument => {
            if let Some(x) = text_of(get("content.xml"), XML_MAX) {
                xml_text(&x, &ODF, &mut out);
            }
        }
    }
    p.text = out.finish();
    Some(ctx.finish(p))
}

fn is_odf(ctx: &Ctx<'_>, m: &Member) -> bool {
    zip::read(ctx, m, 128).is_some_and(|(d, _)| d.starts_with(b"application/vnd.oasis.opendocument"))
}

/// Which elements of an XML part hold text, end paragraphs, or stand for
/// a space or a line break.
pub(crate) struct XmlRules {
    text: &'static [&'static str],
    para: &'static [&'static str],
    space: &'static [&'static str],
    brk: &'static [&'static str],
}

const WORD: XmlRules = XmlRules { text: &["w:t"], para: &["w:p"], space: &["w:tab"], brk: &["w:br", "w:cr"] };
const SLIDE: XmlRules = XmlRules { text: &["a:t"], para: &["a:p"], space: &["a:tab"], brk: &["a:br"] };
const SHARED_STRINGS: XmlRules = XmlRules { text: &["t"], para: &["si"], space: &[], brk: &[] };
const ODF: XmlRules = XmlRules {
    text: &["text:p", "text:h"],
    para: &["text:p", "text:h"],
    space: &["text:s", "text:tab"],
    brk: &["text:line-break"],
};

/// The text of an XML part, by `rules`; markup, comments and processing
/// instructions dropped, entities decoded.
pub(crate) fn xml_text(x: &str, rules: &XmlRules, out: &mut TextOut) {
    let mut inside = 0usize;
    let mut rest = x;
    // Phonetic guides in spreadsheets repeat the text in another script.
    let mut skip = 0usize;
    while !out.is_full() {
        let Some(lt) = rest.find('<') else {
            if inside > 0 && skip == 0 {
                out.push_str(&decode_entities(rest));
            }
            return;
        };
        if inside > 0 && skip == 0 && lt > 0 {
            out.push_str(&decode_entities(&rest[..lt]));
        }
        rest = &rest[lt..];
        if let Some(r) = rest.strip_prefix("<!--") {
            rest = r.find("-->").map_or("", |e| &r[e + 3..]);
            continue;
        }
        if let Some(r) = rest.strip_prefix("<![CDATA[") {
            let e = r.find("]]>").unwrap_or(r.len());
            if inside > 0 && skip == 0 {
                out.push_str(&r[..e]);
            }
            rest = r.get(e + 3..).unwrap_or("");
            continue;
        }
        if rest.starts_with("<?") || rest.starts_with("<!") {
            rest = rest.find('>').map_or("", |e| &rest[e + 1..]);
            continue;
        }
        // A tag: find its end, minding quoted attribute values.
        let bytes = rest.as_bytes();
        let mut i = 1;
        let mut quote = 0u8;
        while i < bytes.len() {
            let b = bytes[i];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'>' {
                break;
            }
            i += 1;
        }
        let tag = &rest[1..i.min(rest.len())];
        rest = rest.get(i + 1..).unwrap_or("");
        let closing = tag.starts_with('/');
        let self_closing = tag.ends_with('/');
        let name = tag.trim_start_matches('/').split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        if name == "rPh" {
            if closing {
                skip = skip.saturating_sub(1);
            } else if !self_closing {
                skip += 1;
            }
            continue;
        }
        let is_text = rules.text.contains(&name);
        if closing {
            if is_text {
                inside = inside.saturating_sub(1);
            }
            if rules.para.contains(&name) {
                out.newline();
            }
        } else {
            if is_text && !self_closing {
                inside += 1;
            }
            if rules.space.contains(&name) {
                out.space();
            }
            if rules.brk.contains(&name) {
                out.newline();
            }
            if self_closing && rules.para.contains(&name) {
                out.newline();
            }
        }
    }
}

/// The text of the first `<qname>` element.
pub(crate) fn element_text(x: &str, qname: &str) -> Option<String> {
    let open = format!("<{qname}");
    let mut from = 0;
    for _ in 0..16 {
        let at = from + x.get(from..)?.find(&open)?;
        let after = &x[at + open.len()..];
        from = at + open.len();
        match after.chars().next() {
            Some('>') | Some(' ') | Some('\t') | Some('\n') | Some('\r') => {}
            Some('/') => return None,
            _ => continue,
        }
        let gt = after.find('>')?;
        if after[..gt].ends_with('/') {
            return None;
        }
        let body = &after[gt + 1..];
        let end = body.find(&format!("</{qname}"))?;
        let mut out = TextOut::new();
        out.push_str(&decode_entities(&body[..end]));
        return out.finish();
    }
    None
}

/// The value of the first `name="…"` attribute.
fn attribute(x: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let at = x.find(&key)? + key.len();
    let v = &x[at..];
    let end = v.find('"')?;
    Some(decode_entities(&v[..end]))
}
