//! The "Get help" summary: enough for a helper to understand the situation,
//! without file names, serial numbers, drive names or paths.

use foundling_api::{HealthLevel, Outlook, Phase, UsedSince, WhatHappened, WhenHappened};

use crate::format;
use crate::state::{AppState, Screen};

fn what(w: WhatHappened) -> &'static str {
    match w {
        WhatHappened::Deleted => "deleted files",
        WhatHappened::Formatted => "formatted",
        WhatHappened::WontOpen => "won't open",
        WhatHappened::NotSure => "not sure",
    }
}

fn when(w: WhenHappened) -> &'static str {
    match w {
        WhenHappened::Today => "today",
        WhenHappened::ThisWeek => "this week",
        WhenHappened::ThisMonth => "this month",
        WhenHappened::LongerAgo => "longer ago",
    }
}

fn os() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "macOS",
        "windows" => "Windows",
        other => other,
    }
}

/// Drop anything that looks like a path from a message.
pub fn scrub(message: &str) -> String {
    message.split(' ').map(|w| if w.contains('/') || w.contains('\\') { "…" } else { w }).collect::<Vec<_>>().join(" ")
}

/// The summary to paste into the community chat. Always in English, where
/// the people who help read it, whatever language the window speaks.
pub fn summary(s: &AppState) -> String {
    crate::tr::in_english(|| summary_text(s))
}

fn summary_text(s: &AppState) -> String {
    let mut l = vec![format!("Foundling {} · {}", env!("CARGO_PKG_VERSION"), os())];
    l.push(match (s.what, s.when) {
        (Some(a), Some(b)) => format!("Problem: {}, {}", what(a), when(b)),
        (Some(a), None) => format!("Problem: {}", what(a)),
        _ => "Problem: not answered yet".into(),
    });
    if s.asks_used_since()
        && let Some(u) = s.used_since
    {
        let u = match u {
            UsedSince::No => "no",
            UsedSince::ALittle => "a little",
            UsedSince::ALot => "a lot",
            UsedSince::NotSure => "not sure",
        };
        l.push(format!("Used since: {u}"));
    }
    let matters = s.matters_kinds();
    l.push(format!("Matters most: {}", format::matters_words(&matters)));
    l.push(match s.drive_info() {
        Some(d) => {
            let fs = d.file_systems.first().map(String::as_str).unwrap_or("unknown file system");
            format!("Drive: {} ({fs})", format::drive_short(d))
        }
        None => "Drive: none chosen".into(),
    });
    if let Some(h) = s.drive.as_ref().and_then(|d| s.health.get(d)) {
        let level = match h.level {
            HealthLevel::Good => "good",
            HealthLevel::Unknown => "unknown",
            HealthLevel::Worn => "worn",
            HealthLevel::Failing => "failing",
        };
        l.push(format!("Drive health: {level} ({})", scrub(&h.headline.english())));
    }
    if let Some(p) = &s.plan {
        let o = match p.outlook {
            Outlook::Good => "good",
            Outlook::Fair => "fair",
            Outlook::Poor => "poor",
        };
        l.push(format!("Outlook: {o}"));
    }
    let step = match s.screen {
        Screen::Happened => "What happened".to_string(),
        Screen::Drive => "Drive".into(),
        Screen::Plan => "Plan".into(),
        Screen::Search => {
            let pct = s.search.progress.map(|p| (p.fraction() * 100.0).round() as u32).unwrap_or(0);
            let phase = match s.search.phase {
                Some(Phase::Protecting) => "protecting",
                Some(Phase::Copying) => "copying",
                Some(Phase::QuickCheck) => "quick check",
                Some(Phase::FileSystem) => "file system",
                Some(Phase::ContentSearch) => "content search",
                Some(Phase::Done) => "done",
                None => "starting",
            };
            format!("Search, {phase}, {pct}%")
        }
        Screen::Erased => "Search stopped: free space already blank".into(),
        Screen::Results => "Found".into(),
        Screen::Save => "Save".into(),
        Screen::Done => "Saved".into(),
    };
    l.push(format!("Step: {step}"));
    if s.search.phase.is_some() {
        l.push(format!("Protection: {}", if s.search.privileged { "full" } else { "without permission" }));
    }
    if let Some(b) = s.search.blank {
        l.push(format!("Free space blank: {}%", b.blank_percent));
    }
    if !s.items.is_empty() {
        l.push(format!("Found: {}", {
            let n = s.found_count();
            format!("{} {}", format::thousands(n as u64), if n == 1 { "file" } else { "files" })
        }));
    }
    if let Some(t) = &s.search.trouble {
        l.push(format!(
            "Unreadable: {} in {} areas, {} slow reads{}",
            format::size(t.unreadable_bytes),
            t.unreadable_areas,
            t.slow_reads,
            if t.struggling { ", drive struggling" } else { "" }
        ));
    }
    if s.search.gone {
        l.push("The drive was unplugged during the search".into());
    }
    if let Some(e) = s.search.error.as_ref().or(s.error.as_ref()).or(s.plan_error.as_ref()) {
        l.push(format!("Problem shown: {}", scrub(&e.english())));
    }
    l.push("No file names, serial numbers or paths are included.".into());
    l.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_api::{DriveId, DriveInfo, DriveKind, Event, FileKind, FoundItem, ItemId, ItemState};

    #[test]
    fn summary_has_no_names_or_paths() {
        let mut s = AppState::new();
        s.choose_what(0);
        s.choose_when(1);
        s.choose_used_since(1);
        s.apply(Event::Drives {
            drives: vec![DriveInfo {
                id: DriveId("/dev/sdb".into()),
                name: "SanDisk Extreme".into(),
                kind: DriveKind::SdCard,
                size: 64_000_000_000,
                labels: vec!["EOS_DIGITAL".into()],
                file_systems: vec!["exFAT".into()],
                system: false,
                in_use: true,
                group: None,
            }],
        });
        s.pick_drive(0);
        s.begin_search(true);
        s.apply(Event::Found {
            items: vec![FoundItem {
                volume_offset: None,
                id: ItemId(1),
                kind: FileKind::Photo,
                name: "IMG_2031.JPG".into(),
                folder: Some("DCIM/100CANON".into()),
                size: 1,
                state: ItemState::Complete,
                date: None,
                camera: None,
                tiny: false,
                reassembled: false,
                pieces: 0,
                name_guessed: false,
                repairable: false,
                earlier_version: None,
                name_only: false,
            }],
        });
        s.apply(Event::Health(foundling_api::DriveHealth {
            drive: DriveId("/dev/sdb".into()),
            level: HealthLevel::Worn,
            headline: foundling_api::Message::HealthWorn,
            details: vec![],
            advice: None,
        }));
        s.apply(Event::ReadTrouble(foundling_api::ReadTrouble {
            unreadable_bytes: 12_000_000,
            unreadable_areas: 3,
            slow_reads: 4,
            struggling: false,
            message: foundling_api::Message::ReadSkipping,
        }));
        s.apply(Event::Error { message: foundling_api::Message::ImageUnreadable { file: "/dev/sdb".into() } });
        let t = summary(&s);
        assert!(t.contains("Problem: deleted files, this week"), "{t}");
        assert!(t.contains("Used since: a little"), "{t}");
        assert!(t.contains("Drive: 64 GB SD card (exFAT)"), "{t}");
        assert!(t.contains("Found: 1 file"), "{t}");
        assert!(t.contains("Drive health: worn (This drive is showing signs of wear)"), "{t}");
        assert!(t.contains("Problem shown: Foundling couldn't read …"), "{t}");
        assert!(t.contains("Unreadable: 12 MB in 3 areas, 4 slow reads"), "{t}");
        for secret in ["IMG_2031", "DCIM", "/dev/sdb", "SanDisk", "EOS_DIGITAL"] {
            assert!(!t.contains(secret), "{secret} leaked: {t}");
        }
    }
}
