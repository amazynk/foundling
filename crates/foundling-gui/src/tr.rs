//! Translations of the text the Rust side shows.
//!
//! The `.slint` files use Slint's `@tr(...)`; this is the same idea for Rust,
//! from the same files: `po/<lang>/LC_MESSAGES/foundling-gui.po`. Both are
//! built into the program (`build.rs` makes the tables here, and Slint's
//! `with_bundled_translations` its own), so nothing is loaded at run time.
//!
//! - [`tr`] `("Search finished")` for plain text;
//! - [`trf`] `("Copying to {to}", &[("to", name)])` with `{name}` placeholders,
//!   which translations may move around or leave out;
//! - [`trn`] `("{n} file", "{n} files", n, &[])` for anything with a count:
//!   each language picks its own form (its `Plural-Forms`), and `{n}` is the
//!   count written the local way ("1,204" or "1.204").
//!
//! The first arguments must be string literals: the test in `po.rs` finds
//! them to check `po/foundling-gui.pot` and that every language has them
//! all. See `docs/translations.md` for adding a language.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How a language picks its plural form, from its `Plural-Forms` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluralRule {
    /// `n != 1`: English, German, Dutch, Spanish, …
    NotOne,
    /// `n > 1`: French, Brazilian Portuguese, …
    MoreThanOne,
    /// `0`: languages without plurals (Japanese, Chinese, …). None is
    /// built in yet.
    #[allow(dead_code)]
    Never,
}

impl PluralRule {
    /// The index of the plural form for `n`.
    pub fn form(self, n: u64) -> usize {
        match self {
            PluralRule::NotOne => usize::from(n != 1),
            PluralRule::MoreThanOne => usize::from(n > 1),
            PluralRule::Never => 0,
        }
    }
}

/// One language's translations, as built from its `.po` file.
#[derive(Debug)]
pub struct Language {
    /// The folder name in `po/`: `de`, `fr`, `pt_BR`.
    pub code: &'static str,
    pub plural: PluralRule,
    /// (English, translation), sorted by English.
    pub texts: &'static [(&'static str, &'static str)],
    /// (English singular, translated forms), sorted by English.
    pub plurals: &'static [(&'static str, &'static [&'static str])],
}

impl Language {
    fn text(&self, english: &str) -> Option<&'static str> {
        let i = self.texts.binary_search_by(|(k, _)| (*k).cmp(english)).ok()?;
        Some(self.texts[i].1)
    }

    fn plural_forms(&self, one: &str) -> Option<&'static [&'static str]> {
        let i = self.plurals.binary_search_by(|(k, _)| (*k).cmp(one)).ok()?;
        Some(self.plurals[i].1)
    }
}

mod built {
    use super::{Language, PluralRule};
    include!(concat!(env!("OUT_DIR"), "/translations.rs"));
}

/// Every language built in (English, the original, isn't listed).
pub fn languages() -> &'static [Language] {
    built::LANGUAGES
}

const ENGLISH_INDEX: usize = usize::MAX;
static CURRENT: AtomicUsize = AtomicUsize::new(ENGLISH_INDEX);

thread_local! {
    /// Set while text is made that must stay English (the help summary).
    static ENGLISH: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// A language for this thread only (tests), and the texts it lacked.
    static TEST_LANGUAGE: Cell<Option<&'static Language>> = const { Cell::new(None) };
    static MISSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn current() -> Option<&'static Language> {
    if ENGLISH.with(Cell::get) {
        return None;
    }
    #[cfg(test)]
    if let Some(l) = TEST_LANGUAGE.with(Cell::get) {
        return Some(l);
    }
    let idx = CURRENT.load(Ordering::Relaxed);
    languages().get(idx)
}

/// Notes a text the language in use doesn't have (tests only).
fn missed(_english: &str) {
    #[cfg(test)]
    if TEST_LANGUAGE.with(Cell::get).is_some() {
        MISSED.with(|m| m.borrow_mut().push(_english.to_string()));
    }
}

/// Make text in `lang` on this thread, whatever the window speaks (tests).
/// Returns it with the texts `lang` had no translation for.
#[cfg(test)]
pub fn in_language<T>(lang: &'static Language, f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let was = TEST_LANGUAGE.with(|l| l.replace(Some(lang)));
    let before = MISSED.with(|m| std::mem::take(&mut *m.borrow_mut()));
    let out = f();
    TEST_LANGUAGE.with(|l| l.set(was));
    let missed = MISSED.with(|m| std::mem::replace(&mut *m.borrow_mut(), before));
    (out, missed)
}

/// The code of the language in use (`"en"` for English).
pub fn language() -> &'static str {
    current().map_or("en", |l| l.code)
}

/// Make text in English whatever the language: the summary people paste
/// into the community chat, where helpers read it.
pub fn in_english<T>(f: impl FnOnce() -> T) -> T {
    let was = ENGLISH.with(|e| e.replace(true));
    let out = f();
    ENGLISH.with(|e| e.set(was));
    out
}

/// "de-DE", "de_DE.UTF-8", "pt-BR" → ("de", Some("DE")) in lower case.
fn split_locale(locale: &str) -> (String, Option<String>) {
    let l = locale.split(['.', '@']).next().unwrap_or("").replace('-', "_").to_lowercase();
    match l.split_once('_') {
        Some((lang, region)) => (lang.to_string(), Some(region.to_string())),
        None => (l, None),
    }
}

/// The built-in language for the first of `wanted` (most wanted first) that
/// has one, or `None` for English. An English locale (or `C`) ends the
/// search: someone who prefers English over German gets English.
pub fn pick(wanted: impl IntoIterator<Item = String>, have: &[Language]) -> Option<&Language> {
    for w in wanted {
        let (lang, region) = split_locale(&w);
        if lang.is_empty() {
            continue;
        }
        if lang == "en" || lang == "c" || lang == "posix" {
            return None;
        }
        let code = |l: &Language| split_locale(l.code);
        // The exact region first ("pt_BR"), then the language alone.
        if let Some(region) = &region
            && let Some(l) = have.iter().find(|l| code(l) == (lang.clone(), Some(region.clone())))
        {
            return Some(l);
        }
        // Then the language without a region ("pt"), then any of its regions.
        if let Some(l) = have.iter().find(|l| code(l) == (lang.clone(), None)) {
            return Some(l);
        }
        if let Some(l) = have.iter().find(|l| code(l).0 == lang) {
            return Some(l);
        }
    }
    None
}

fn pick_index(wanted: impl IntoIterator<Item = String>, have: &[Language]) -> usize {
    let Some(chosen) = pick(wanted, have) else {
        return ENGLISH_INDEX;
    };
    have.iter().position(|l| l.code == chosen.code).unwrap_or(ENGLISH_INDEX)
}

fn resolve_index(env_lang: Option<&str>, saved_pref: Option<&str>, locales: &[String], have: &[Language]) -> usize {
    let mut wanted: Vec<String> = Vec::new();
    if let Some(v) = env_lang.map(str::trim).filter(|v| !v.is_empty()) {
        wanted.push(v.to_string());
    }
    if let Some(v) = saved_pref.map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("system")) {
        wanted.push(v.to_string());
    }
    wanted.extend(locales.iter().cloned());
    pick_index(wanted, have)
}

/// Choose the language from `FOUNDLING_LANG`, saved settings, or the system,
/// before any text is made. Returns its code (`"en"` for English).
pub fn init() -> &'static str {
    let env_lang = std::env::var("FOUNDLING_LANG").ok();
    let saved = crate::settings::load_language();
    let locales: Vec<String> = sys_locale::get_locales().collect();
    let idx = resolve_index(env_lang.as_deref(), saved.as_deref(), &locales, languages());
    CURRENT.store(idx, Ordering::Relaxed);
    log::info!("language {} (the system asks for {locales:?})", language());
    language()
}

/// Switch the active language immediately (`None` / `"system"` follows the
/// system locale or `FOUNDLING_LANG`). Returns the resolved code (`"en"` for English).
pub fn set_language(pref: Option<&str>) -> &'static str {
    let env_lang = std::env::var("FOUNDLING_LANG").ok();
    let idx = match pref.map(str::trim).filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("system")) {
        Some(code) => pick_index([code.to_string()], languages()),
        None => {
            let locales: Vec<String> = sys_locale::get_locales().collect();
            resolve_index(env_lang.as_deref(), None, &locales, languages())
        }
    };
    CURRENT.store(idx, Ordering::Relaxed);
    language()
}

/// `english` in the language in use.
pub fn tr(english: &'static str) -> &'static str {
    match current() {
        Some(l) => l.text(english).unwrap_or_else(|| {
            missed(english);
            english
        }),
        None => english,
    }
}

/// Put `args` into the `{name}` placeholders of `text`. A placeholder the
/// translation doesn't use is simply left out; `{{` and `}}` are kept as is.
pub fn fill(text: &str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if args.iter().any(|(k, _)| *k == &after[..close]) => {
                let name = &after[..close];
                if let Some((_, v)) = args.iter().find(|(k, _)| *k == name) {
                    out.push_str(&v.to_string());
                }
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `english` translated, with its `{name}` placeholders filled in.
pub fn trf(english: &'static str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    fill(tr(english), args)
}

/// The form for `n` of a text with a count: `one` and `other` are the
/// English singular and plural. `{n}` is the count, written the local way.
pub fn trn(one: &'static str, other: &'static str, n: usize, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    let n64 = n as u64;
    let text = match current() {
        Some(l) => {
            let t = l.plural_forms(one).and_then(|f| f.get(l.plural.form(n64)).copied());
            if t.is_none() {
                missed(one);
            }
            t
        }
        None => None,
    }
    .unwrap_or(if n == 1 { one } else { other });
    let count = crate::format::thousands(n64);
    let mut all: Vec<(&str, &dyn std::fmt::Display)> = vec![("n", &count)];
    all.extend_from_slice(args);
    fill(text, &all)
}

/// How numbers are written: (thousands separator, decimal mark).
pub fn number_marks() -> (&'static str, &'static str) {
    match language().split('_').next().unwrap_or("en") {
        // A narrow no-break space, as French typography has it.
        "fr" => ("\u{202f}", ","),
        "de" | "es" | "nl" | "it" | "pt" | "da" | "id" => (".", ","),
        _ => (",", "."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lang(code: &'static str) -> Language {
        Language { code, plural: PluralRule::NotOne, texts: &[], plurals: &[] }
    }

    #[test]
    fn placeholders() {
        assert_eq!(fill("Copying to {to}.", &[("to", &"Backup")]), "Copying to Backup.");
        assert_eq!(fill("{a} and {b}, {a}", &[("a", &1), ("b", &"x")]), "1 and x, 1");
        // Unknown names and lone braces stay as they are.
        assert_eq!(fill("{x} {", &[("a", &1)]), "{x} {");
        // A translation may leave a placeholder out.
        assert_eq!(fill("Kopie läuft", &[("to", &"Backup")]), "Kopie läuft");
    }

    #[test]
    fn plural_rules() {
        assert_eq!(PluralRule::NotOne.form(1), 0);
        assert_eq!(PluralRule::NotOne.form(0), 1);
        assert_eq!(PluralRule::NotOne.form(2), 1);
        assert_eq!(PluralRule::MoreThanOne.form(0), 0);
        assert_eq!(PluralRule::MoreThanOne.form(1), 0);
        assert_eq!(PluralRule::MoreThanOne.form(2), 1);
        assert_eq!(PluralRule::Never.form(5), 0);
    }

    #[test]
    fn english_without_a_language() {
        assert_eq!(trn("{n} file", "{n} files", 1, &[]), "1 file");
        assert_eq!(trn("{n} file", "{n} files", 1204, &[]), "1,204 files");
        assert_eq!(trn("Found {n} file on {d}.", "Found {n} files on {d}.", 0, &[("d", &"x")]), "Found 0 files on x.");
        assert_eq!(tr("Search finished"), "Search finished");
    }

    #[test]
    fn picking_a_language() {
        let have = [lang("de"), lang("fr"), lang("pt_BR"), lang("pt")];
        let p = |w: &[&str]| pick(w.iter().map(|s| s.to_string()), &have).map(|l| l.code);
        assert_eq!(p(&["de-DE"]), Some("de"));
        assert_eq!(p(&["de_AT.UTF-8"]), Some("de"));
        assert_eq!(p(&["fr_CA@euro"]), Some("fr"));
        assert_eq!(p(&["pt-BR"]), Some("pt_BR"));
        assert_eq!(p(&["pt-PT"]), Some("pt"));
        assert_eq!(p(&["ja-JP", "fr-FR"]), Some("fr"));
        // English first means English, even with German after it.
        assert_eq!(p(&["en-GB", "de-DE"]), None);
        assert_eq!(p(&["C"]), None);
        assert_eq!(p(&[]), None);
    }

    #[test]
    fn every_built_in_language_has_texts() {
        for l in languages() {
            assert!(l.texts.len() > 100, "{} has only {} texts", l.code, l.texts.len());
            assert!(l.texts.windows(2).all(|w| w[0].0 < w[1].0), "{} isn't sorted", l.code);
            assert!(l.plurals.windows(2).all(|w| w[0].0 < w[1].0), "{} isn't sorted", l.code);
        }
    }

    #[test]
    fn resolves_env_over_saved_setting_over_system_locale() {
        let have = [lang("de"), lang("es"), lang("fr"), lang("nl")];
        let locales = vec!["fr-FR".to_string()];
        // Saved preference overrides system locale when no env var is set.
        assert_eq!(resolve_index(None, Some("es"), &locales, &have), 1);
        // Env var overrides saved preference.
        assert_eq!(resolve_index(Some("nl"), Some("es"), &locales, &have), 3);
        // English saved preference overrides French system locale.
        assert_eq!(resolve_index(None, Some("en"), &locales, &have), ENGLISH_INDEX);
        // "system" or None falls through to system locale.
        assert_eq!(resolve_index(None, Some("system"), &locales, &have), 2);
        assert_eq!(resolve_index(None, None, &locales, &have), 2);
    }
}
