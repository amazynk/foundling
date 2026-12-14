//! Compiles the `.slint` user interface into Rust, notes the git commit
//! (for the log) when built from a git checkout, and, for Windows, puts the
//! app's icon and manifest into `foundling-gui.exe`. The translations in
//! `po/` are built in, for the `.slint` files by Slint and for the Rust
//! side as tables (`$OUT_DIR/translations.rs`, used by `src/tr.rs`).

#[path = "build/winres.rs"]
mod winres;

use std::path::PathBuf;

/// For Windows: the exe's icon (`packaging/icons/foundling.ico`) and its
/// application manifest, as a `.res` file handed to the linker. Nothing on
/// other systems.
fn windows_resources() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default());
    let ico_path = manifest_dir.join("../../packaging/icons/foundling.ico");
    println!("cargo::rerun-if-changed={}", ico_path.display());
    let res = std::fs::read(&ico_path)
        .map_err(|e| format!("can't read {}: {e}", ico_path.display()))
        .and_then(|ico| winres::res_file(&ico, winres::MANIFEST));
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            println!("cargo::error=the Windows icon and manifest: {e}");
            return;
        }
    };
    let res_path = out_dir.join("foundling.res");
    if let Err(e) = std::fs::write(&res_path, res) {
        println!("cargo::error=can't write {}: {e}", res_path.display());
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // link.exe and lld-link take a .res file as it is.
        println!("cargo::rustc-link-arg-bin=foundling-gui={}", res_path.display());
        return;
    }
    // GNU ld needs it as an object file: windres converts it, when it's there.
    let target = std::env::var("TARGET").unwrap_or_default();
    let triple = target.replace("-pc-windows-gnu", "-w64-mingw32").replace("-pc-windows-gnullvm", "-w64-mingw32");
    let obj = out_dir.join("foundling-res.o");
    let converted = [format!("{triple}-windres"), "windres".to_string()].iter().any(|windres| {
        std::process::Command::new(windres)
            .args(["-J", "res", "-O", "coff", "-i"])
            .arg(&res_path)
            .arg("-o")
            .arg(&obj)
            .status()
            .is_ok_and(|s| s.success())
    });
    if converted {
        println!("cargo::rustc-link-arg-bin=foundling-gui={}", obj.display());
    } else {
        println!("cargo::warning=no windres found: foundling-gui.exe gets no icon or manifest");
    }
}

/// The folder of the translations, next to `Cargo.toml`.
const PO_DIR: &str = "po";
/// Each language's file is `po/<lang>/LC_MESSAGES/<this>.po`, as Slint wants.
const DOMAIN: &str = "foundling-gui";

/// The plural rule in a `Plural-Forms` header, as `tr::PluralRule`.
fn plural_rule(header: Option<&String>) -> Result<&'static str, String> {
    let Some(h) = header else { return Ok("NotOne") };
    let expr = h
        .split(';')
        .find_map(|part| part.split_once('=').filter(|(k, _)| k.trim() == "plural").map(|(_, v)| v))
        .ok_or_else(|| format!("no plural= in {h:?}"))?;
    let expr: String = expr.chars().filter(|c| !c.is_whitespace() && *c != '(' && *c != ')').collect();
    match expr.as_str() {
        "n!=1" => Ok("NotOne"),
        "n>1" => Ok("MoreThanOne"),
        "0" => Ok("Never"),
        // Languages with more plural forms need a new PluralRule in src/tr.rs.
        other => Err(format!("plural rule {other:?} isn't known yet (see src/tr.rs, PluralRule)")),
    }
}

/// `$OUT_DIR/translations.rs`: every language's texts, for `src/tr.rs`.
fn rust_translations() -> Result<(), String> {
    use rspolib::prelude::*;
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let po_dir = manifest_dir.join(PO_DIR);
    println!("cargo::rerun-if-changed={}", po_dir.display());
    let mut dirs: Vec<_> = std::fs::read_dir(&po_dir)
        .map_err(|e| format!("can't read {}: {e}", po_dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("LC_MESSAGES").join(format!("{DOMAIN}.po")).is_file())
        .collect();
    dirs.sort();
    let mut out = String::from("pub static LANGUAGES: &[Language] = &[\n");
    for dir in dirs {
        let code = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let path = dir.join("LC_MESSAGES").join(format!("{DOMAIN}.po"));
        let po = rspolib::pofile(path.as_path()).map_err(|e| format!("{}: {e}", path.display()))?;
        let rule = plural_rule(po.metadata.get("Plural-Forms")).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut texts = std::collections::BTreeMap::new();
        let mut plurals = std::collections::BTreeMap::new();
        for e in po.entries.iter().filter(|e| e.translated() && e.msgctxt.is_none()) {
            if e.msgid_plural.is_some() {
                plurals.insert(e.msgid.clone(), e.msgstr_plural.clone());
            } else if let Some(s) = &e.msgstr {
                texts.insert(e.msgid.clone(), s.clone());
            }
        }
        out.push_str(&format!(
            "    Language {{\n        code: {code:?},\n        plural: PluralRule::{rule},\n        texts: &[\n"
        ));
        for (k, v) in &texts {
            out.push_str(&format!("            ({k:?}, {v:?}),\n"));
        }
        out.push_str("        ],\n        plurals: &[\n");
        for (k, v) in &plurals {
            out.push_str(&format!("            ({k:?}, &{v:?}),\n"));
        }
        out.push_str("        ],\n    },\n");
    }
    out.push_str("];\n");
    let out_path = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default()).join("translations.rs");
    std::fs::write(&out_path, out).map_err(|e| format!("can't write {}: {e}", out_path.display()))
}

fn main() {
    windows_resources();
    if let Err(e) = rust_translations() {
        println!("cargo::error=translations: {e}");
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        // The same .po files, built in: no files needed at run time.
        .with_bundled_translations(PO_DIR)
        // Plain msgids, no per-component context, so Rust and .slint share them.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    if let Err(e) = slint_build::compile_with_config("ui/app.slint", config) {
        println!("cargo::error=slint: {e}");
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo::rustc-env=FOUNDLING_GIT={commit}");
    // Again after a commit or checkout (not on every change to the index,
    // which would rebuild the whole interface each time).
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo::rerun-if-changed={head}");
    }
    if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &r])
    {
        println!("cargo::rerun-if-changed={path}");
    }
}
