//! Recovery file list and report export (CSV and JSON).
//!
//! Pure formatting logic with no UI or device side effects.

use std::io::Write;
use std::path::Path;

use foundling_api::{FileKind, FoundItem};
use serde::Serialize;

use crate::results::badge;
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
}

impl Format {
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("json") => Self::Json,
            _ => Self::Csv,
        }
    }
}

fn kind_name(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Photo => "Photo",
        FileKind::Video => "Video",
        FileKind::Audio => "Audio",
        FileKind::Document => "Document",
        FileKind::Archive => "Archive",
        FileKind::Other => "Other",
    }
}

fn item_status(it: &FoundItem) -> String {
    let mut s = badge(it).0.to_string();
    if it.repairable && !it.tiny {
        s.push_str(" (Repairable)");
    }
    s
}

/// Escape one RFC 4180 CSV cell. Quotes fields containing commas, quotes,
/// CR, or LF.
pub(crate) fn csv_cell(val: &str) -> String {
    if val.contains([',', '"', '\n', '\r']) {
        let escaped = val.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        val.to_string()
    }
}

#[derive(Serialize)]
struct JsonReport<'a> {
    foundling_version: &'static str,
    drive: Option<&'a str>,
    found_count: usize,
    selected_count: usize,
    items: Vec<JsonItem<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    save_result: Option<JsonSaveResult>,
}

#[derive(Serialize)]
struct JsonItem<'a> {
    id: u32,
    name: &'a str,
    folder: Option<&'a str>,
    kind: &'static str,
    size_bytes: u64,
    status: String,
    date: Option<&'a str>,
    camera: Option<&'a str>,
    tiny: bool,
    earlier_version: Option<&'a str>,
    reassembled: bool,
    pieces: u32,
    repairable: bool,
    selected: bool,
}

#[derive(Serialize)]
struct JsonSaveResult {
    folder: String,
    saved: u32,
    cancelled: bool,
    unreadable_bytes: u64,
    failed: Vec<JsonFailedItem>,
}

#[derive(Serialize)]
struct JsonFailedItem {
    name: String,
    reason: String,
}

/// Format all found items (and any completed save result) as CSV or JSON.
pub fn build(s: &AppState, format: Format) -> Result<String, String> {
    crate::tr::in_english(|| match format {
        Format::Csv => Ok(build_csv(s)),
        Format::Json => build_json(s),
    })
}

fn build_csv(s: &AppState) -> String {
    let mut out = String::from(
        "id,name,folder,kind,size_bytes,status,date,camera,earlier_version,reassembled,pieces,repairable,selected\n",
    );
    for it in &s.items {
        let row = [
            it.id.0.to_string(),
            csv_cell(&it.name),
            csv_cell(it.folder.as_deref().unwrap_or("")),
            kind_name(it.kind).to_string(),
            it.size.to_string(),
            csv_cell(&item_status(it)),
            csv_cell(it.date.as_deref().unwrap_or("")),
            csv_cell(it.camera.as_deref().unwrap_or("")),
            csv_cell(it.earlier_version.as_deref().unwrap_or("")),
            it.reassembled.to_string(),
            it.pieces.to_string(),
            it.repairable.to_string(),
            s.selection.contains(&it.id).to_string(),
        ];
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

fn build_json(s: &AppState) -> Result<String, String> {
    let drive = s.drive_info().map(|d| d.name.as_str());
    let items: Vec<JsonItem<'_>> = s
        .items
        .iter()
        .map(|it| JsonItem {
            id: it.id.0,
            name: &it.name,
            folder: it.folder.as_deref(),
            kind: kind_name(it.kind),
            size_bytes: it.size,
            status: item_status(it),
            date: it.date.as_deref(),
            camera: it.camera.as_deref(),
            tiny: it.tiny,
            earlier_version: it.earlier_version.as_deref(),
            reassembled: it.reassembled,
            pieces: it.pieces,
            repairable: it.repairable,
            selected: s.selection.contains(&it.id),
        })
        .collect();
    let save_result = s.save.result.as_ref().map(|r| JsonSaveResult {
        folder: r.folder.display().to_string(),
        saved: r.saved,
        cancelled: r.cancelled,
        unreadable_bytes: r.unreadable,
        failed: r
            .failed
            .iter()
            .map(|f| JsonFailedItem { name: f.name.clone(), reason: crate::text::render(&f.reason) })
            .collect(),
    });
    let report = JsonReport {
        foundling_version: env!("CARGO_PKG_VERSION"),
        drive,
        found_count: s.items.len(),
        selected_count: s.selection.len(),
        items,
        save_result,
    };
    serde_json::to_string_pretty(&report).map_err(|e| format!("couldn't format JSON report: {e}"))
}

/// Replace only a regular file. A separate, private file in this directory
/// keeps even an existing hard link from redirecting a write to its target.
pub fn write_file(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    match path.symlink_metadata() {
        Ok(m) if !m.is_file() => return Err(std::io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut report = tempfile::NamedTempFile::new_in(parent)?;
    report.write_all(content.as_bytes())?;
    report.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::state::SaveResult;
    use foundling_api::{ItemId, ItemState, Message, SaveFailure};

    #[test]
    fn report_replaces_only_the_chosen_file() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("original");
        let export = dir.path().join("report.csv");
        std::fs::write(&original, "keep")?;
        std::fs::hard_link(&original, &export)?;
        write_file(&export, "new")?;
        assert_eq!(std::fs::read_to_string(&export)?, "new");
        #[cfg(unix)]
        {
            std::fs::remove_file(&export)?;
            std::os::unix::fs::symlink(&original, &export)?;
            assert!(write_file(&export, "lost").is_err());
        }
        assert_eq!(std::fs::read_to_string(original)?, "keep");
        Ok(())
    }

    fn sample_state() -> AppState {
        let mut s = AppState::new();
        s.items = vec![
            FoundItem {
                volume_offset: None,
                id: ItemId(1),
                kind: FileKind::Photo,
                name: "a \"quoted\", pic.jpg".into(),
                folder: Some("DCIM/100".into()),
                size: 4096,
                state: ItemState::Complete,
                date: Some("2026-05-01T12:00:00".into()),
                camera: Some("Canon R6".into()),
                tiny: false,
                reassembled: true,
                pieces: 2,
                name_guessed: false,
                repairable: false,
                earlier_version: None,
                name_only: false,
            },
            FoundItem {
                volume_offset: None,
                id: ItemId(2),
                kind: FileKind::Video,
                name: "clip.mp4".into(),
                folder: None,
                size: 8192,
                state: ItemState::NameLost,
                date: None,
                camera: None,
                tiny: false,
                reassembled: false,
                pieces: 0,
                name_guessed: false,
                repairable: true,
                earlier_version: None,
                name_only: false,
            },
        ];
        s.selection.insert(ItemId(1));
        s
    }

    #[test]
    fn picks_format_from_extension() {
        assert_eq!(Format::from_path(Path::new("/tmp/list.json")), Format::Json);
        assert_eq!(Format::from_path(Path::new("/tmp/list.JSON")), Format::Json);
        assert_eq!(Format::from_path(Path::new("/tmp/list.csv")), Format::Csv);
        assert_eq!(Format::from_path(Path::new("/tmp/list")), Format::Csv);
    }

    #[test]
    fn csv_escapes_quotes_commas_and_newlines() {
        assert_eq!(csv_cell("plain"), "plain");
        assert_eq!(csv_cell("a,b"), "\"a,b\"");
        assert_eq!(csv_cell("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell("line1\nline2"), "\"line1\nline2\"");

        let s = sample_state();
        let csv = build(&s, Format::Csv).unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("id,name,folder,"));
        assert!(lines[1].contains("\"a \"\"quoted\"\", pic.jpg\",DCIM/100,Photo,4096,Looks complete,"));
        assert!(lines[1].ends_with(",true,2,false,true"));
        assert!(lines[2].contains(",Name lost (Repairable),"));
        assert!(lines[2].ends_with(",false,0,true,false"));
    }

    #[test]
    fn json_includes_items_and_optional_save_result() {
        let mut s = sample_state();
        let v: serde_json::Value = serde_json::from_str(&build(&s, Format::Json).unwrap()).unwrap();
        assert_eq!(v["found_count"], 2);
        assert_eq!(v["selected_count"], 1);
        assert!(v.get("save_result").is_none());
        assert_eq!(v["items"][0]["selected"], true);
        assert_eq!(v["items"][1]["repairable"], true);

        s.save.result = Some(SaveResult {
            folder: "/tmp/Foundling".into(),
            saved: 1,
            failed: vec![SaveFailure { name: "clip.mp4".into(), reason: Message::SaveFailedUnreadable }],
            damaged: 0,
            target_name: "Home".into(),
            cancelled: false,
            asked: 2,
            unreadable: 512,
        });
        let v: serde_json::Value = serde_json::from_str(&build(&s, Format::Json).unwrap()).unwrap();
        assert_eq!(v["save_result"]["saved"], 1);
        assert_eq!(v["save_result"]["unreadable_bytes"], 512);
        assert_eq!(v["save_result"]["failed"][0]["name"], "clip.mp4");
    }
}
