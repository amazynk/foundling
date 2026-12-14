//! Keeps the translations honest (tests only):
//!
//! - `po/foundling-gui.pot` lists exactly the texts marked for translation:
//!   `@tr(...)` in `ui/*.slint`, and `tr`, `trf` and `trn` in `src/*.rs`. After changing texts, rewrite it with
//!   `FOUNDLING_UPDATE_POT=1 cargo test -p foundling-gui po::` and update
//!   each language with `msgmerge` (see `docs/translations.md`).
//! - every language translates every text, with plural forms where the
//!   English has them, and no placeholder the English doesn't have.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// One text to translate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub id: String,
    pub plural: Option<String>,
    /// "ui/app.slint:12" places it is used.
    pub refs: Vec<String>,
    /// From a `.slint` file: placeholders are `{}`, `{0}`, `{n}`.
    pub slint: bool,
}

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A string literal starting at `s[0] == '"'`: its value and its length.
/// `slint` strings have Slint's escapes (`\{` included).
fn literal(s: &str, slint: bool) -> Option<(String, usize)> {
    let mut chars = s.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, i + 1)),
            '\\' => {
                let (_, e) = chars.next()?;
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    '"' | '\\' | '\'' => out.push(e),
                    '{' if slint => out.push('{'),
                    'u' => {
                        let rest = &s[i + 2..];
                        let close = rest.find('}')?;
                        let code = u32::from_str_radix(&rest[1..close], 16).ok()?;
                        out.push(char::from_u32(code)?);
                        for _ in 0..close + 1 {
                            chars.next();
                        }
                    }
                    '\n' if !slint => {
                        // A line continuation: skip the next line's indent.
                        while chars.clone().next().is_some_and(|(_, c)| c.is_whitespace()) {
                            chars.next();
                        }
                    }
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            c => out.push(c),
        }
    }
    None
}

fn skip_space(s: &str) -> usize {
    s.len() - s.trim_start().len()
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

/// The texts in one `.slint` file.
pub fn from_slint(name: &str, text: &str) -> Vec<Msg> {
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = text[from..].find("@tr(") {
        let at = from + i;
        from = at + 4;
        let mut p = from + skip_space(&text[from..]);
        let Some((mut id, len)) = literal(&text[p..], true) else { continue };
        p += len;
        p += skip_space(&text[p..]);
        if text[p..].starts_with("=>") {
            // "context" => "text": no contexts are used.
            panic!("{name}:{}: translation contexts aren't used", line_of(text, at));
        }
        let mut plural = None;
        if text[p..].starts_with('|') {
            p += 1;
            p += skip_space(&text[p..]);
            if let Some((pl, len)) = literal(&text[p..], true) {
                plural = Some(pl);
                p += len;
            }
        }
        let _ = p;
        id.shrink_to_fit();
        out.push(Msg { id, plural, refs: vec![format!("{name}:{}", line_of(text, at))], slint: true });
    }
    out
}

/// The texts in one Rust file: the first literal(s) of `tr(`, `trf(` and
/// `trn(` (two), and `tr::` paths of them.
pub fn from_rust(name: &str, text: &str) -> Vec<Msg> {
    let mut out = vec![];
    for (func, plural) in [("tr(", false), ("trf(", false), ("trn(", true)] {
        let mut from = 0;
        while let Some(i) = text[from..].find(func) {
            let at = from + i;
            from = at + func.len();
            // A whole name: not `str(` or `retrn(`, nor `fn tr(`.
            let before = text[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            if text[..at].trim_end().ends_with("fn") {
                continue;
            }
            let mut p = from + skip_space(&text[from..]);
            let Some((id, len)) = literal(&text[p..], false) else { continue };
            p += len;
            let mut pl = None;
            if plural {
                p += skip_space(&text[p..]);
                if !text[p..].starts_with(',') {
                    continue;
                }
                p += 1;
                p += skip_space(&text[p..]);
                let Some((other, _)) = literal(&text[p..], false) else { continue };
                pl = Some(other);
            }
            out.push(Msg { id, plural: pl, refs: vec![format!("{name}:{}", line_of(text, at))], slint: false });
        }
    }
    out.sort_by_key(|m| m.refs[0].split(':').nth(1).and_then(|l| l.parse::<usize>().ok()).unwrap_or(0));
    out
}

fn files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == ext)).collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Every text, merged by text, in the order first used.
pub fn all() -> Vec<Msg> {
    let root = crate_dir();
    let mut list = vec![];
    for (sub, ext) in [("ui", "slint"), ("src", "rs")] {
        for f in files(&root.join(sub), ext) {
            let name = format!("{sub}/{}", f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
            // This file and the tests' own examples aren't texts.
            if name == "src/po.rs" || name == "src/tr.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            // Tests aren't shown to anyone.
            let text = match text.find("#[cfg(test)]\nmod tests") {
                Some(i) => &text[..i],
                None => &text[..],
            };
            list.extend(if ext == "slint" { from_slint(&name, text) } else { from_rust(&name, text) });
        }
    }
    let mut merged: Vec<Msg> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for m in list {
        match index.get(&m.id) {
            Some(&i) => {
                let e = &mut merged[i];
                assert_eq!(e.plural, m.plural, "{:?} is used with and without a plural ({:?})", m.id, m.refs);
                e.refs.extend(m.refs);
                e.slint |= m.slint;
            }
            None => {
                index.insert(m.id.clone(), merged.len());
                merged.push(m);
            }
        }
    }
    merged
}

fn quote(s: &str) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"").replace('\t', "\\t").replace('\r', "\\r");
    if !s.contains('\n') {
        return format!("\"{}\"", esc(s).replace('\n', "\\n"));
    }
    let mut out = String::from("\"\"");
    for p in s.split_inclusive('\n') {
        out.push_str(&format!("\n\"{}\"", esc(p).replace('\n', "\\n")));
    }
    out
}

/// The template's text.
pub fn pot(msgs: &[Msg]) -> String {
    let mut out = String::from(
        "# Foundling's texts to translate. Made from the sources: don't edit it by hand.\n\
         # See docs/translations.md.\n\
         # SPDX-License-Identifier: GPL-3.0-or-later\n\
         msgid \"\"\n\
         msgstr \"\"\n\
         \"Project-Id-Version: foundling-gui\\n\"\n\
         \"Language: \\n\"\n\
         \"MIME-Version: 1.0\\n\"\n\
         \"Content-Type: text/plain; charset=UTF-8\\n\"\n\
         \"Content-Transfer-Encoding: 8bit\\n\"\n\
         \"Plural-Forms: nplurals=INTEGER; plural=EXPRESSION;\\n\"\n",
    );
    for m in msgs {
        out.push('\n');
        if m.slint {
            out.push_str("#. Placeholders: {} and {0} are filled in order, {n} is the count.\n");
        }
        out.push_str(&format!("#: {}\n", m.refs.join(" ")));
        let placeholder = m.id.contains('{') || m.plural.as_ref().is_some_and(|p| p.contains('{'));
        if placeholder && !m.slint {
            out.push_str("#, rust-format\n");
        }
        out.push_str(&format!("msgid {}\n", quote(&m.id)));
        match &m.plural {
            Some(p) => {
                out.push_str(&format!("msgid_plural {}\n", quote(p)));
                out.push_str("msgstr[0] \"\"\nmsgstr[1] \"\"\n");
            }
            None => out.push_str("msgstr \"\"\n"),
        }
    }
    out
}

/// `{name}` and `{}` placeholders in `s`.
pub fn placeholders(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = s;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        match after.find('}') {
            Some(j) if after[..j].chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') => {
                out.insert(after[..j].to_string());
                rest = &after[j + 1..];
            }
            _ => rest = after,
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use rspolib::prelude::*;

    #[test]
    fn literals() {
        assert_eq!(literal(r#""a\"b\\c" x"#, false), Some(("a\"b\\c".into(), 9)));
        assert_eq!(literal(r#""\u{2019}""#, false).map(|l| l.0), Some("\u{2019}".into()));
        assert_eq!(literal("\"a\\\n    b\"", false).map(|l| l.0), Some("ab".into()));
        assert_eq!(literal(r#""Step \{n}""#, true).map(|l| l.0), Some("Step {n}".into()));
    }

    #[test]
    fn finding_texts() {
        let rs = "let a = tr(\"One\");\nlet b = trn(\n    \"{n} file\",\n    \"{n} files\",\n    n, &[]);\nstr(\"no\"); fn tr(x)";
        let m = from_rust("x.rs", rs);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].id, "One");
        assert_eq!(m[1].plural.as_deref(), Some("{n} files"));
        assert_eq!(m[1].refs, ["x.rs:2"]);
        let sl = "text: @tr(\"Hello {}\", name);\ntext: @tr(\"{n} file\" | \"{n} files\" % count);";
        let m = from_slint("a.slint", sl);
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].plural.as_deref(), Some("{n} files"));
        assert_eq!(
            placeholders("{} and {0}, {n} {name} {{"),
            ["", "0", "n", "name"].iter().map(|s| s.to_string()).collect()
        );
    }

    #[test]
    fn the_template_is_up_to_date() {
        let msgs = all();
        assert!(msgs.len() > 200, "only {} texts found", msgs.len());
        let want = pot(&msgs);
        let path = crate_dir().join("po/foundling-gui.pot");
        if std::env::var_os("FOUNDLING_UPDATE_POT").is_some() {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            have == want,
            "po/foundling-gui.pot is out of date: run `FOUNDLING_UPDATE_POT=1 cargo test -p foundling-gui po::`, \
             then msgmerge each language (docs/translations.md)"
        );
    }

    /// A drive noun put into someone else's sentence ("Protect the {word}")
    /// can't take the article, gender or case another language needs, so
    /// sentences about the drive are written out whole per kind of drive
    /// (`format::Noun`).
    #[test]
    fn no_text_puts_a_drive_word_into_a_sentence() {
        for m in all() {
            for text in std::iter::once(&m.id).chain(m.plural.as_ref()) {
                let p = placeholders(text);
                for bad in ["word", "drive_word", "noun", "kind_word"] {
                    assert!(!p.contains(bad), "{:?} ({:?}) puts a drive word into the sentence", text, m.refs);
                }
            }
        }
    }

    #[test]
    fn every_language_is_complete() {
        let msgs = all();
        let dir = crate_dir().join("po");
        let mut langs = 0;
        for lang in std::fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
            let path = lang.path().join("LC_MESSAGES/foundling-gui.po");
            if !path.is_file() {
                continue;
            }
            langs += 1;
            let code = lang.file_name().to_string_lossy().to_string();
            let po = rspolib::pofile(path.as_path()).unwrap();
            let forms = match po.metadata.get("Plural-Forms").map(String::as_str) {
                Some(h) => h
                    .split(';')
                    .find_map(|p| p.trim().strip_prefix("nplurals="))
                    .and_then(|n| n.trim().parse::<usize>().ok())
                    .unwrap(),
                None => 2,
            };
            let by_id: HashMap<&str, &rspolib::POEntry> =
                po.entries.iter().filter(|e| !e.obsolete).map(|e| (e.msgid.as_str(), e)).collect();
            let mut problems = vec![];
            for m in &msgs {
                let Some(e) = by_id.get(m.id.as_str()) else {
                    problems.push(format!("missing: {:?}", m.id));
                    continue;
                };
                if !e.translated() {
                    problems.push(format!("not translated (or fuzzy): {:?}", m.id));
                    continue;
                }
                let mut english = placeholders(&m.id);
                let translations: Vec<&str> = match &m.plural {
                    Some(p) => {
                        english.extend(placeholders(p));
                        if e.msgstr_plural.len() != forms {
                            problems.push(format!("{:?} needs {forms} plural forms", m.id));
                        }
                        e.msgstr_plural.iter().map(String::as_str).collect()
                    }
                    None => vec![e.msgstr.as_deref().unwrap_or("")],
                };
                for t in translations {
                    let theirs = placeholders(t);
                    if !theirs.is_subset(&english) {
                        problems.push(format!("{:?} → {t:?} has placeholders the English doesn't", m.id));
                    }
                    // Slint fills `{}` in order: every one must stay.
                    if m.slint && english.contains("") && t.matches("{}").count() != m.id.matches("{}").count() {
                        problems.push(format!("{:?} → {t:?} must keep every {{}}", m.id));
                    }
                }
            }
            assert!(problems.is_empty(), "po/{code}: {} problems:\n{}", problems.len(), problems.join("\n"));
        }
        assert!(langs >= 4, "only {langs} languages");
    }
}
