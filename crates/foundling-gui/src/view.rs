//! What each screen shows, worked out from [`AppState`]. Pure functions
//! that return Slint's data types; the controller only copies them over.

use foundling_api::{
    DriveHealth, DriveKind, FactLabel, FileKind, FoundItem, FsFamily, HealthLevel, ItemId, Message, Outlook, Phase,
    PhoneKind, PlanStep, Preview, StepOutcome,
};
use slint::{Image, SharedString};

use crate::format::{self, Noun};
use crate::results;
use crate::state::{AppState, TargetStatus};
use crate::text::{fact_label, render};
use crate::tr::{tr, trf, trn};
use crate::{CardData, DestRow, DriveRow, Fact, PlanStepRow, ProtRow, TabRow};

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

pub fn drive_icon(k: DriveKind) -> i32 {
    match k {
        DriveKind::SdCard => 0,
        DriveKind::UsbStick => 1,
        DriveKind::ExternalSsd => 2,
        DriveKind::ExternalHdd | DriveKind::Unknown => 3,
        DriveKind::InternalSsd | DriveKind::InternalHdd => 4,
        DriveKind::Image => 5,
    }
}

pub fn kind_index(k: FileKind) -> i32 {
    match k {
        FileKind::Photo => 0,
        FileKind::Video => 1,
        FileKind::Audio => 2,
        FileKind::Document => 3,
        FileKind::Archive => 4,
        FileKind::Other => 5,
    }
}

// ---------------------------------------------------------------- drive

pub fn drive_rows(s: &AppState) -> Vec<DriveRow> {
    s.drives
        .iter()
        .map(|d| {
            let mut detail = format::drive_detail(d);
            if d.system {
                detail = trf("{drive} · Your computer is running from it", &[("drive", &detail)]);
            }
            let health = s.health.get(&d.id);
            let (badge, badge_tone) = health.map_or(("", 0), |h| health_badge(h.level));
            DriveRow {
                name: ss(format::drive_name(d)),
                detail: ss(detail),
                icon: drive_icon(d.kind),
                tag: ss(if d.in_use && !d.system { tr("Open in the computer") } else { "" }),
                tone: 0,
                system: d.system,
                selected: s.folder.is_none() && s.drive.as_ref() == Some(&d.id),
                health: ss(badge),
                health_tone: badge_tone,
                health_note: ss(match health {
                    Some(h) if !badge.is_empty() => render(&h.headline),
                    _ => String::new(),
                }),
            }
        })
        .collect()
}

/// The badge on a drive card: nothing for good or unknown health.
pub fn health_badge(level: HealthLevel) -> (&'static str, i32) {
    match level {
        HealthLevel::Good | HealthLevel::Unknown => ("", 0),
        HealthLevel::Worn => (tr("Wearing out"), 1),
        HealthLevel::Failing => (tr("Failing"), 2),
    }
}

/// The callout above the plan's steps for a worn or failing drive.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HealthCallout {
    pub show: bool,
    /// 1 worn (amber), 3 failing (red): the Banner kinds.
    pub kind: i32,
    pub title: String,
    pub details: Vec<SharedString>,
    pub advice: String,
}

pub fn health_callout(h: Option<&DriveHealth>) -> HealthCallout {
    let Some(h) = h else { return HealthCallout::default() };
    HealthCallout {
        show: true,
        kind: if h.level == HealthLevel::Failing { 3 } else { 1 },
        title: render(&h.headline),
        details: h.details.iter().map(|d| ss(render(d))).collect(),
        advice: h.advice.as_ref().map(render).unwrap_or_default(),
    }
}

/// The inline banner on the search screen about unreadable areas or a
/// drive whose health got worse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TroubleBanner {
    pub show: bool,
    pub bad: bool,
    pub title: String,
    pub text: String,
    pub size: String,
    /// Offer "Stop and copy it first" / "Keep going".
    pub ask: bool,
}

pub fn trouble_banner(s: &AppState) -> TroubleBanner {
    let st = &s.search;
    let running = st.finished.is_none();
    if let Some(t) = &st.trouble {
        let so_far = format::size(t.unreadable_bytes);
        let mut size = if t.unreadable_areas > 1 {
            trn(
                "{size} so far, in {n} place",
                "{size} so far, in {n} places",
                t.unreadable_areas as usize,
                &[("size", &so_far)],
            )
        } else {
            trf("{size} so far", &[("size", &so_far)])
        };
        if t.slow_reads > 0 {
            let slow = trn("{n} very slow read", "{n} very slow reads", t.slow_reads as usize, &[]);
            size = trf("{size} · {slow}", &[("size", &size), ("slow", &slow)]);
        }
        let mut text = render(&t.message);
        if let Some(h) = &st.health_worse {
            text = trf("{text} {headline}.", &[("text", &text), ("headline", &render(&h.headline))]);
        }
        return TroubleBanner {
            show: true,
            bad: t.struggling || st.health_worse.as_ref().is_some_and(|h| h.level == HealthLevel::Failing),
            title: s
                .drive_noun()
                .pick(
                    tr("Some parts of this card can't be read"),
                    tr("Some parts of this stick can't be read"),
                    tr("Some parts of this drive can't be read"),
                )
                .into(),
            text,
            size,
            ask: t.struggling && running && !st.trouble_dismissed,
        };
    }
    if let Some(h) = &st.health_worse {
        let mut parts: Vec<String> = h.details.iter().map(render).collect();
        parts.extend(h.advice.as_ref().map(render));
        let text = parts.join(" ");
        let failing = h.level == HealthLevel::Failing;
        return TroubleBanner {
            show: true,
            bad: failing,
            title: render(&h.headline),
            text,
            size: String::new(),
            ask: failing && running && !st.trouble_dismissed,
        };
    }
    TroubleBanner::default()
}

/// The advice about phones on the drive screen (and its sheet).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhoneView {
    pub title: String,
    pub steps: Vec<String>,
    /// Open it without being asked: a phone is plugged in, the person said
    /// the files were on one, or no drive that can be searched shows up.
    pub open: bool,
    /// A phone or camera was seen plugged in.
    pub detected: bool,
}

pub fn phone_view(s: &AppState) -> PhoneView {
    let kind = s.phones.first().map(|p| p.kind);
    let name = s.phones.first().map(|p| p.name.trim()).filter(|n| !n.is_empty());
    let title = match (kind, name) {
        (Some(PhoneKind::Camera), Some(n)) => {
            trf("“{name}” is plugged in by cable, but a camera can't be searched that way", &[("name", &n)])
        }
        (Some(PhoneKind::Camera), None) => {
            tr("A camera is plugged in by cable, but it can't be searched that way").into()
        }
        (Some(_), Some(n)) => trf("“{name}” is plugged in, but phones can't be searched directly", &[("name", &n)]),
        (Some(PhoneKind::Iphone), None) => tr("An iPhone is plugged in, but phones can't be searched directly").into(),
        (Some(_), None) => tr("A phone is plugged in, but phones can't be searched directly").into(),
        (None, _) if s.on_phone => tr("Files on a phone? Here's what to try").into(),
        (None, _) => tr("Phones don't show up here. They don't let any program read their storage directly.").into(),
    };
    let recently = tr(
        "Look in the phone's own “Recently deleted” first: in Photos (iPhone: Albums → Recently Deleted), or in Google Photos or Gallery (Library → Trash or Bin). Deleted photos stay there for 30 days or more.",
    );
    let cloud = tr(
        "Then your cloud: Google Photos and Google Drive, iCloud (icloud.com has its own Recently Deleted), OneDrive, Dropbox or Samsung Cloud each keep deleted files for a while. A backup on a computer may also still have them.",
    );
    let card = tr("If the phone has a memory card, take it out, put it in a card reader, and search the card here.");
    let locked = tr(
        "A phone's built-in storage is encrypted and only shares a list of files over USB (MTP, or Apple's own way), so no program can search it for deleted files.",
    );
    let steps: Vec<&str> = match kind {
        Some(PhoneKind::Camera) => vec![
            tr("Cameras plugged in by cable only hand over the photos that are still there, not the card itself."),
            tr(
                "Switch the camera off, take its memory card out, and put the card in a card reader (or the computer's card slot). It then shows up in this list.",
            ),
            tr("Don't take new photos on that card until you're done."),
        ],
        Some(PhoneKind::Iphone) => vec![
            tr("Open Photos → Albums → Recently Deleted. Deleted photos and videos stay there for 30 days."),
            tr(
                "Check iCloud: icloud.com/photos has its own Recently Deleted, and iCloud Drive keeps deleted files for 30 days.",
            ),
            tr("A backup made with Finder or iTunes on a computer may still have them."),
            tr(
                "iPhones have no memory card, and their storage is encrypted, so no program can search them for deleted files.",
            ),
        ],
        Some(PhoneKind::Android) => vec![recently, cloud, card, locked],
        None => vec![recently, cloud, card, locked],
    };
    PhoneView {
        title,
        steps: steps.into_iter().map(String::from).collect(),
        open: s.phone_likely(),
        detected: !s.phones.is_empty(),
    }
}

/// The "carry on?" sheet: title, text, and whether it waits for the drive.
pub fn close_confirm(s: &AppState) -> (&'static str, &'static str) {
    if s.save.saving {
        (
            tr("Stop saving and close?"),
            tr(
                "Foundling is still copying your files. Closing now stops the save; files already copied stay in the folder, and the rest won't be copied.",
            ),
        )
    } else if s.save.ejecting {
        (
            tr("Wait for eject to finish?"),
            tr("Foundling is still safely ejecting this drive. Closing now may leave it unfinished."),
        )
    } else if s.image_only_mode && s.running() {
        (
            tr("Stop copying and close?"),
            tr(
                "Foundling is still copying this drive to an image file. Closing now stops the copy before it finishes.",
            ),
        )
    } else if s.repair.as_ref().is_some_and(|r| r.batch_total > 1) {
        (
            tr("Stop repairing and close?"),
            tr(
                "Foundling is still repairing these videos. Closing now stops the repair and removes the unfinished copy.",
            ),
        )
    } else {
        (
            tr("Stop repairing and close?"),
            tr(
                "Foundling is still repairing this video. Closing now stops the repair and removes the unfinished copy.",
            ),
        )
    }
}

/// The "carry on?" sheet: title, text, and whether it waits for the drive.
pub fn resume_view(s: &AppState) -> (String, String, bool) {
    let Some(r) = s.resume_shown() else { return Default::default() };
    let noun = format::Noun::of(r.drive_kind);
    let name = format::name_or(&r.drive_name, r.drive_size, r.drive_kind);
    let (name, day, percent) = (&name, &r.day, r.percent());
    let unfinished = if r.total == 0 {
        trf("The search of “{name}” on {day} didn't finish.", &[("name", name), ("day", day)])
    } else if r.found == 0 {
        trf(
            "The search of “{name}” on {day} didn't finish: it had searched {percent}%.",
            &[("name", name), ("day", day), ("percent", &percent)],
        )
    } else {
        trn(
            "The search of “{name}” on {day} didn't finish: it had searched {percent}% and found {n} file.",
            "The search of “{name}” on {day} didn't finish: it had searched {percent}% and found {n} files.",
            r.found,
            &[("name", name), ("day", day), ("percent", &percent)],
        )
    };
    let unfinished = [("unfinished", &unfinished as &dyn std::fmt::Display)];
    let text = noun.pick(
        trf(
            "{unfinished} Foundling can carry on from there. It protects the card again first, finds the files from before again, and searches the rest.",
            &unfinished,
        ),
        trf(
            "{unfinished} Foundling can carry on from there. It protects the stick again first, finds the files from before again, and searches the rest.",
            &unfinished,
        ),
        trf(
            "{unfinished} Foundling can carry on from there. It protects the drive again first, finds the files from before again, and searches the rest.",
            &unfinished,
        ),
    );
    if s.resume_waiting {
        let plug = if r.drive_kind == DriveKind::Image {
            tr("Plug in the drive with the disk image to carry on")
        } else {
            noun.pick(
                tr("Put the card back in to carry on"),
                tr("Plug in the stick to carry on"),
                tr("Plug in the drive to carry on"),
            )
        };
        return (
            plug.into(),
            trf(
                "Foundling is waiting for “{name}”. Plug it in the way it was before; the search carries on by itself when it shows up.",
                &[("name", name)],
            ),
            true,
        );
    }
    (tr("Carry on with the last search?").into(), text, false)
}

pub fn system_why(s: &AppState) -> String {
    let hdd = s.drives.iter().any(|d| d.system && d.kind == DriveKind::InternalHdd);
    if hdd {
        tr("Your computer writes to this drive all the time, and every write can land on deleted files.").into()
    } else {
        tr("Your computer writes to this drive all the time, and an SSD erases deleted data as it goes. Every minute it keeps running costs files.").into()
    }
}

// ---------------------------------------------------------------- plan

pub fn eyebrow(s: &AppState) -> String {
    if let Some(f) = &s.folder {
        return f.label.to_uppercase();
    }
    s.drive_info()
        .map(|d| {
            if d.name.trim().is_empty() {
                format::drive_short(d).to_uppercase()
            } else {
                trf("{name} · {drive}", &[("name", &d.name), ("drive", &format::drive_short(d))]).to_uppercase()
            }
        })
        .unwrap_or_default()
}

/// The filled part of the outlook gauge, as SVG path commands.
pub fn gauge_path(o: Outlook) -> String {
    let a = match o {
        Outlook::Good => 0.82,
        Outlook::Fair => 0.5,
        Outlook::Poor => 0.16,
    };
    let ang = std::f64::consts::PI * (1.0 - a);
    let (x, y) = (42.0 + 32.0 * ang.cos(), 44.0 - 32.0 * ang.sin());
    format!("M 10 44 A 32 32 0 0 1 {x:.1} {y:.1}")
}

pub fn outlook_index(o: Outlook) -> i32 {
    match o {
        Outlook::Good => 0,
        Outlook::Fair => 1,
        Outlook::Poor => 2,
    }
}

pub fn plan_steps(s: &AppState) -> Vec<PlanStepRow> {
    let Some(p) = &s.plan else { return vec![] };
    let noun = s.drive_noun();
    let matters = format::matters_words(&s.matters_kinds());
    let size = s.drive_info().map(|d| d.size).unwrap_or(0);
    let ssd = s.drive_info().is_some_and(|d| matches!(d.kind, DriveKind::ExternalSsd | DriveKind::InternalSsd));
    let steps = p
        .steps
        .iter()
        .filter(|step| !s.image_only_mode || matches!(step, PlanStep::Protect | PlanStep::CopyFirst { .. }));
    steps
        .enumerate()
        .map(|(i, step)| {
            let (title, body, kind, recommended) = match step {
                PlanStep::Protect => (
                    noun.pick(tr("Protect the card"), tr("Protect the stick"), tr("Protect the drive")).to_string(),
                    tr("Stop the computer from erasing or changing anything on it while Foundling works.").to_string(),
                    0,
                    false,
                ),
                PlanStep::CopyFirst { recommended } => {
                    let needs = format::size(size);
                    let body = match s.copy_target() {
                        Some(t) => {
                            let a = [("target", &format::target_name(t) as &dyn std::fmt::Display), ("size", &needs)];
                            match (ssd, noun) {
                                (true, _) => trf(
                                    "Read the SSD once into a file on {target}, then search the copy. Erasing can't touch the copy. Needs {size} free.",
                                    &a,
                                ),
                                (false, Noun::Card) => trf(
                                    "Read the card once into a file on {target}, then search the copy. Erasing can't touch the copy. Needs {size} free.",
                                    &a,
                                ),
                                (false, Noun::Stick) => trf(
                                    "Read the stick once into a file on {target}, then search the copy. Erasing can't touch the copy. Needs {size} free.",
                                    &a,
                                ),
                                (false, Noun::Drive) => trf(
                                    "Read the drive once into a file on {target}, then search the copy. Erasing can't touch the copy. Needs {size} free.",
                                    &a,
                                ),
                            }
                        }
                        None => {
                            let a = [("size", &needs as &dyn std::fmt::Display)];
                            match (ssd, noun) {
                                (true, _) => trf(
                                    "Read the SSD once into a file on another drive, then search the copy. Needs {size} free on a drive that is plugged in.",
                                    &a,
                                ),
                                (false, Noun::Card) => trf(
                                    "Read the card once into a file on another drive, then search the copy. Needs {size} free on a drive that is plugged in.",
                                    &a,
                                ),
                                (false, Noun::Stick) => trf(
                                    "Read the stick once into a file on another drive, then search the copy. Needs {size} free on a drive that is plugged in.",
                                    &a,
                                ),
                                (false, Noun::Drive) => trf(
                                    "Read the drive once into a file on another drive, then search the copy. Needs {size} free on a drive that is plugged in.",
                                    &a,
                                ),
                            }
                        }
                    };
                    (tr("Make a safe copy first").to_string(), body, 1, *recommended)
                }
                PlanStep::QuickCheck => (
                    tr("Quick check").to_string(),
                    tr("Look at 512 spots in the free space to see whether anything is left. Takes a few seconds.").to_string(),
                    2,
                    false,
                ),
                PlanStep::FileSystem => (
                    tr("Look for deleted files").to_string(),
                    match p.file_system.as_deref().map(|fs| (fs, FsFamily::of(fs))) {
                        Some((fs, FsFamily::Linux)) => trf(
                            "Using the Linux drive's own records ({fs}). Files found this way keep their names and folders.",
                            &[("fs", &fs)],
                        ),
                        Some((fs, FsFamily::Mac)) => trf(
                            "Using the Mac drive's own records ({fs}). Files found this way keep their names and folders.",
                            &[("fs", &fs)],
                        ),
                        Some((fs, FsFamily::Encrypted)) => trf(
                            "The drive is encrypted ({fs}). Once it's unlocked, Foundling uses its own records. Files found this way keep their names and folders.",
                            &[("fs", &fs)],
                        ),
                        Some((fs, FsFamily::Other)) => trf(
                            "Using the {fs} file system. Files found this way keep their names and folders.",
                            &[("fs", &fs)],
                        ),
                        None => tr("Using the drive's own records. Files found this way keep their names and folders.").to_string(),
                    },
                    2,
                    false,
                ),
                PlanStep::ContentSearch => (
                    tr("Search the free space by content").to_string(),
                    trf(
                        "This finds {what} even after a format. Names are lost, but dates usually survive inside photos.",
                        &[("what", &matters)],
                    ),
                    2,
                    false,
                ),
            };
            PlanStepRow { number: i as i32 + 1, title: ss(title), body: ss(body), kind, recommended }
        })
        .collect()
}

pub fn protect_more(s: &AppState) -> Vec<SharedString> {
    let mut v =
        vec![ss(tr("Block erasing (TRIM). This lasts until you unplug it.")), ss(tr("Stop it from opening by itself"))];
    if let Some(d) = s.drive_info()
        && d.in_use
    {
        match d.labels.first() {
            Some(l) => v.push(ss(trf("Close it. It's open as “{name}”. Its files stay safe.", &[("name", l)]))),
            None => v.push(ss(tr("Close it. Its files stay safe."))),
        }
    }
    v.push(ss(tr("Make it read-only, so nothing can write to it")));
    v.push(ss(tr("Everything else goes back to normal when you're done.")));
    v
}

pub fn plan_estimate(s: &AppState) -> String {
    let Some(p) = &s.plan else { return String::new() };
    let time = format::duration(p.estimate_secs);
    let t = match s.drive_info() {
        Some(d) => trf("{time} for {size}.", &[("time", &time), ("size", &format::size(d.size))]),
        None => trf("{time}.", &[("time", &time)]),
    };
    // A capital letter first ("About 2 hours").
    let mut chars = t.chars();
    let t = chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default();
    if s.image_only_mode {
        trf("{estimate} You can pause or stop at any time.", &[("estimate", &t)])
    } else {
        trf("{estimate} You can pause or stop at any time, and keep what was found so far.", &[("estimate", &t)])
    }
}

// ---------------------------------------------------------------- search

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchView {
    pub head: String,
    pub sub: String,
    pub prot_title: String,
    pub prot: Vec<ProtRow>,
    pub prot_done: bool,
    pub prot_summary: String,
    pub show_progress: bool,
    pub prog_title: String,
    pub prog_right: String,
    pub prog_hint: String,
    pub progress: f32,
    pub running: bool,
    pub finished: bool,
    pub confirm_text: String,
    pub gone_title: String,
    pub gone_text: String,
}

fn mark(o: StepOutcome) -> (&'static str, i32) {
    match o {
        StepOutcome::Done => ("✓", 3),
        StepOutcome::NotNeeded => ("–", 0),
        StepOutcome::NeedsAdmin => ("!", 1),
        StepOutcome::Unsupported => ("–", 0),
        StepOutcome::Failed => ("✗", 2),
    }
}

pub fn folder_note(s: &AppState) -> Option<String> {
    if s.folder.is_none() || s.showing_all {
        return None;
    }
    let count = s.items.iter().filter(|i| i.folder.is_none() && (!s.hide_tiny || !i.tiny)).count();
    (count > 0).then(|| {
        trn(
            "{n} file was found by content. Its original folder is unknown.",
            "{n} files were found by content. Their original folders are unknown.",
            count,
            &[],
        )
    })
}

pub fn search_view(s: &AppState) -> SearchView {
    let noun = s.drive_noun();
    let st = &s.search;
    let found = s.found_count();
    let prot_title = noun.pick(tr("Protecting the card"), tr("Protecting the stick"), tr("Protecting the drive"));
    let mut v = SearchView { prot_title: prot_title.into(), ..SearchView::default() };
    v.finished = st.finished.is_some();
    v.running = !v.finished && st.error.is_none() && !st.stopping;

    let scanning = matches!(st.phase, Some(Phase::FileSystem | Phase::ContentSearch | Phase::Done));
    (v.head, v.sub) = match (st.finished, st.phase) {
        (Some(early), _) => (
            if early { tr("Search stopped").into() } else { tr("Search finished").into() },
            if found == 0 {
                tr("Nothing that could be brought back turned up.").into()
            } else {
                trn("Found {n} file.", "Found {n} files.", found, &[])
            },
        ),
        (None, Some(Phase::Copying)) => (
            tr("Making a safe copy").into(),
            noun.pick(
                tr("Once the copy is done, the card can be taken out. Everything else works from the copy."),
                tr("Once the copy is done, the stick can be unplugged. Everything else works from the copy."),
                tr("Once the copy is done, the drive can be unplugged. Everything else works from the copy."),
            )
            .into(),
        ),
        (None, Some(Phase::QuickCheck)) => (
            tr("Checking for erased space").into(),
            tr("If the free space is already blank, you'll know in seconds.").into(),
        ),
        (None, Some(Phase::FileSystem | Phase::ContentSearch | Phase::Done)) if st.resumed => (
            tr("Carrying on with the search").into(),
            tr("Files found last time come back first, then the search goes on from where it stopped. You can stop early at any time.")
                .into(),
        ),
        (None, Some(Phase::FileSystem | Phase::ContentSearch | Phase::Done)) => (
            tr("Searching").into(),
            tr("Files appear below as they are found. You can look through them once the search finishes, or stop early.")
                .into(),
        ),
        (None, _) => (
            tr("Getting ready").into(),
            if st.privileged {
                noun.pick(
                    tr("Foundling is locking the card so the computer can't change it. Nothing is written to it."),
                    tr("Foundling is locking the stick so the computer can't change it. Nothing is written to it."),
                    tr("Foundling is locking the drive so the computer can't change it. Nothing is written to it."),
                )
                .into()
            } else {
                noun.pick(
                    tr("Foundling is getting the card ready. Without permission it can't lock it completely."),
                    tr("Foundling is getting the stick ready. Without permission it can't lock it completely."),
                    tr("Foundling is getting the drive ready. Without permission it can't lock it completely."),
                )
                .into()
            },
        ),
    };

    if st.error.is_some() {
        v.head = tr("Search stopped").into();
        v.sub.clear();
    } else if st.system && st.finished.is_none() {
        v.head = match st.phase {
            Some(Phase::FileSystem) => tr("Looking for deleted files"),
            Some(Phase::ContentSearch) => tr("Searching the free space by content"),
            _ => tr("Checking the drive"),
        }
        .into();
        v.sub = if let Some(note) = folder_note(s) {
            note
        } else if let Some(f) = &s.folder {
            trf("Showing matches from {folder} and its subfolders first.", &[("folder", &f.label)])
        } else {
            tr("Files appear below as they are found. You can look through them once the search finishes, or stop early.").into()
        };
    }
    if s.folder.is_some() && v.finished && found == 0 {
        v.sub = tr("No matches in this folder").into();
    }
    v.prot = st
        .protection
        .iter()
        .map(|l| {
            let (m, tone) = mark(l.outcome);
            ProtRow {
                text: ss(render(&l.text)),
                note: ss(l.note.as_ref().map(render).unwrap_or_default()),
                mark: ss(m),
                tone,
            }
        })
        .collect();
    let past_protect = st.phase.is_some_and(|p| p != Phase::Protecting) || st.progress.is_some();
    let all_ok = !st.protection.is_empty()
        && st.protection.iter().all(|l| matches!(l.outcome, StepOutcome::Done | StepOutcome::NotNeeded));
    v.prot_done = past_protect && all_ok;
    if v.prot.is_empty() && st.phase.is_some() {
        v.prot = vec![ProtRow { text: ss(tr("Starting…")), note: ss(""), mark: ss("·"), tone: 0 }];
    }
    v.prot_summary = noun
        .pick(
            tr("Protected: read-only, closed, erasing blocked until you take the card out."),
            tr("Protected: read-only, closed, erasing blocked until you unplug the stick."),
            tr("Protected: read-only, closed, erasing blocked until you unplug the drive."),
        )
        .into();
    if past_protect && !all_ok {
        v.prot_title = noun
            .pick(
                tr("The card is only partly protected"),
                tr("The stick is only partly protected"),
                tr("The drive is only partly protected"),
            )
            .into();
    }

    let progress = st.progress;
    match (st.phase, progress) {
        (Some(Phase::Copying), Some(p)) if !v.finished => {
            v.show_progress = true;
            v.prog_title = match s.copy_target() {
                Some(t) => trf("Copying to {target}", &[("target", &format::target_name(t))]),
                None => tr("Copying to the other drive").into(),
            };
            v.prog_right = percent((p.fraction() * 100.0).floor());
            v.prog_hint = tr("Read once, gently. Bad spots are skipped and tried again at the end.").into();
            v.progress = p.fraction();
        }
        (Some(Phase::QuickCheck), Some(p)) if !v.finished => {
            v.show_progress = true;
            v.prog_title = tr("Quick check of the free space").into();
            v.prog_right = trn(
                "{done} of {n} spot",
                "{done} of {n} spots",
                p.total as usize,
                &[("done", &format::thousands(p.done))],
            );
            v.progress = p.fraction();
        }
        _ if scanning || v.finished => {
            v.show_progress = true;
            let p = progress.filter(|p| matches!(p.phase, Phase::FileSystem | Phase::ContentSearch));
            let frac = if v.finished && st.finished == Some(false) { 1.0 } else { p.map_or(0.0, |p| p.fraction()) };
            v.progress = frac;
            v.prog_title = if v.finished {
                if st.finished == Some(true) { tr("Stopped early").into() } else { tr("Search finished").into() }
            } else if st.phase == Some(Phase::FileSystem) {
                tr("Looking for deleted files").into()
            } else {
                tr("Searching the free space by content").into()
            };
            let pct = percent((frac * 100.0).floor());
            v.prog_right = if v.finished {
                pct
            } else if st.paused {
                trf("{percent} · paused", &[("percent", &pct)])
            } else {
                match p.and_then(|p| p.eta_secs) {
                    Some(eta) => trf("{percent} · {time} left", &[("percent", &pct), ("time", &format::duration(eta))]),
                    None => pct,
                }
            };
        }
        _ => {}
    }

    if st.system && !v.finished && progress.is_none_or(|p| Some(p.phase) != st.phase || p.total == 0) {
        v.show_progress = false;
    }
    v.confirm_text = if s.image_only_mode {
        tr("Foundling will stop copying this drive. You can start again later to finish the copy.").into()
    } else {
        trn(
            "You'll see the {n} file found so far, and can save it.",
            "You'll see the {n} files found so far, and can save them.",
            found,
            &[],
        )
    };
    v.gone_title =
        noun.pick(tr("The card was removed."), tr("The stick was removed."), tr("The drive was removed.")).into();
    v.gone_text = tr("Plug it back in to carry on. Nothing is lost. Foundling remembers where it stopped.").into();
    v
}

/// How much of the next row shows below (or above) a control that Tab
/// scrolled into view in the results grid, in logical pixels.
pub const REVEAL_PEEK: f32 = 40.0;

/// Where to scroll the results grid (its new `content-y`, 0 or less) so
/// the control Tab just moved to is in view, plus [`REVEAL_PEEK`] of what
/// comes after it in the direction it lies.
///
/// The grid is a `ListView`: only rows on screen exist, so Tab can only
/// move between those. Slint scrolls a focused control just into view and
/// no further, which leaves the next row off screen, not made, and out of
/// Tab's reach: Tab would jump from the last card on screen to the buttons
/// below. Showing a little of the next row makes it, so the next Tab goes
/// there.
///
/// `top` is the control's top relative to the top of the visible area;
/// `view` the visible height; `content` the grid's whole height.
pub fn reveal_y(content_y: f32, view: f32, content: f32, top: f32, height: f32) -> f32 {
    // A small window: never more than a quarter of it for the peek.
    let peek = REVEAL_PEEK.min(view / 4.0).max(0.0);
    // How far to move the content up (scroll down) to show it. Low in the
    // view, Tab is going down: show the peek below, but never at the cost
    // of the control's own top. Cut off at the top (or right at it, with
    // nothing of the row before showing), Tab is going up: the same
    // upwards. Anywhere else the row before or after already shows, and
    // nothing moves, so the grid doesn't jump between cards in one row.
    let shift = if top + height + peek > view {
        (top + height + peek - view).min(top.max(0.0))
    } else if top < 1.0 {
        (top - peek).max(top + height - view)
    } else {
        0.0
    };
    let lowest = -(content - view).max(0.0);
    (content_y - shift).clamp(lowest, 0.0)
}

/// "42%" ("42 %" in French).
pub fn percent(p: impl std::fmt::Display) -> String {
    trf("{percent}%", &[("percent", &p)])
}

pub fn counts(s: &AppState) -> Vec<crate::CountRow> {
    results::KIND_ORDER
        .iter()
        .filter_map(|&k| {
            let n = s.items.iter().filter(|i| i.kind == k && !i.tiny).count();
            (n > 0)
                .then(|| crate::CountRow { value: ss(format::thousands(n as u64)), label: ss(format::kind_names(k).1) })
        })
        .collect()
}

pub fn card(
    it: &FoundItem,
    thumb: Option<&Image>,
    preview: Option<&Preview>,
    selected: bool,
    active: bool,
) -> CardData {
    let (tag, tone) = results::badge(it);
    CardData {
        id: it.id.0 as i32,
        name: ss(&it.name),
        folder: ss(it.folder.as_deref().unwrap_or_else(|| tr("Free space"))),
        size: ss(format::size(it.size)),
        date: ss(format::date_time(it.date.as_deref())),
        tag: ss(tag),
        tone,
        kind: kind_index(it.kind),
        thumb: thumb.cloned().unwrap_or_default(),
        has_thumb: thumb.is_some(),
        snippet: ss(preview.map(snippet).unwrap_or_default()),
        caption: ss(preview.map(caption).unwrap_or_default()),
        selected,
        active,
    }
}

/// The start of a preview's text, for a card: a few short lines.
pub fn snippet(p: &Preview) -> String {
    let Some(t) = &p.text else { return String::new() };
    let mut out = String::new();
    for line in t.lines().map(str::trim).filter(|l| !l.is_empty()).take(12) {
        if out.chars().count() > 360 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if p.damaged {
        out.push_str(" …");
    }
    out
}

/// The small label on a card's picture: a video's or song's length, or a
/// document's number of pages.
pub fn caption(p: &Preview) -> String {
    let get = |k: FactLabel| p.facts.iter().find(|(key, _)| *key == k).map(|(_, v)| v.clone());
    if let Some(l) = get(FactLabel::Length) {
        return l;
    }
    match get(FactLabel::Pages).and_then(|n| n.parse::<usize>().ok()) {
        Some(n) => trn("{n} page", "{n} pages", n, &[]),
        None => String::new(),
    }
}

/// What the preview panel says under the facts about a picture or text
/// that isn't the whole story.
pub fn preview_note(it: &FoundItem, p: Option<&Preview>) -> String {
    let Some(p) = p else { return String::new() };
    let mut parts: Vec<String> = Vec::new();
    match p.picture {
        Some(foundling_api::PictureSource::Embedded) if it.kind == FileKind::Video => {
            parts.push(tr("The picture is the one the camera stored inside the video.").into())
        }
        Some(foundling_api::PictureSource::Embedded) if it.kind == FileKind::Document => {
            parts.push(tr("The picture is the small preview the document keeps of its first page.").into())
        }
        Some(foundling_api::PictureSource::Page) => parts.push(tr("The picture is the first page.").into()),
        _ => {}
    }
    if let Some(n) = &p.note {
        parts.push(render(n));
    }
    if p.damaged {
        parts.push(tr("Part of this file couldn't be read, so the preview stops early.").into());
    }
    parts.join(" ")
}

pub fn erased_hint(s: &AppState) -> String {
    let p = s.search.blank.map_or(99, |b| b.blank_percent);
    let rest = 100u32.saturating_sub(p).max(1);
    let t = s.plan.as_ref().map(|p| format::duration(p.estimate_secs)).unwrap_or_else(|| tr("hours").into());
    trf(
        "Searching the remaining {percent} might find a few pieces. It takes {time}.",
        &[("percent", &percent(rest)), ("time", &t)],
    )
}

// ---------------------------------------------------------------- results

pub fn tabs(s: &AppState) -> Vec<TabRow> {
    results::tabs_matching(&s.items, s.hide_tiny, s.quality, &s.query)
        .into_iter()
        .map(|(k, n)| TabRow {
            label: ss(format::kind_names(k).1),
            count: ss(format::thousands(n as u64)),
            selected: Some(k) == s.tab,
        })
        .collect()
}

pub fn tiny_text(s: &AppState) -> String {
    let n = s.items.iter().filter(|i| i.tiny && Some(i.kind) == s.tab).count();
    if n == 0 { String::new() } else { trn("Hide {n} tiny preview image", "Hide {n} tiny preview images", n, &[]) }
}

pub fn facts(it: &FoundItem, preview: Option<&Preview>) -> Vec<Fact> {
    let f = |k: &str, v: String| Fact { key: ss(k), value: ss(v) };
    let mut v = vec![f(tr("Size"), format::size(it.size))];
    v.push(f(if it.kind == FileKind::Photo { tr("Taken") } else { tr("Date") }, format::date_time(it.date.as_deref())));
    if let Some(c) = &it.camera {
        v.push(f(tr("Camera"), c.clone()));
    }
    v.push(f(tr("Where"), it.folder.clone().unwrap_or_else(|| tr("Free space").into())));
    if let Some(when) = &it.earlier_version {
        let d = format::Date::parse(when).map_or_else(|| tr("Date unknown").to_string(), |d| d.long());
        v.push(f(tr("Version from"), d));
    }
    // What the file says about itself: length, picture size, pages, title…
    for (k, val) in preview.map(|p| p.facts.as_slice()).unwrap_or_default().iter().take(4) {
        let k = fact_label(*k);
        if !v.iter().any(|x| x.key.as_str() == k) {
            v.push(f(k, val.clone()));
        }
    }
    v
}

pub fn group_header(g: &results::Group, selection: &std::collections::HashSet<ItemId>) -> (String, bool) {
    let mut count = format::thousands(g.items.len() as u64);
    if let Some(n) = g.note {
        count = trf("{count} · {note}", &[("count", &count), ("note", &n)]);
    }
    (count, g.items.iter().all(|i| selection.contains(i)))
}

// ---------------------------------------------------------------- save

pub fn save_title(s: &AppState) -> (String, String) {
    let n = s.selection.len();
    if s.save.saving {
        let to = s.save.target.and_then(|i| s.targets.get(i)).map(format::target_name).unwrap_or_default();
        (
            trn("Saving {n} file", "Saving {n} files", n, &[]),
            s.drive_noun().pick(
                trn(
                    "Copying it to {target}. The card isn't touched.",
                    "Copying them to {target}. The card isn't touched.",
                    n,
                    &[("target", &to)],
                ),
                trn(
                    "Copying it to {target}. The stick isn't touched.",
                    "Copying them to {target}. The stick isn't touched.",
                    n,
                    &[("target", &to)],
                ),
                trn(
                    "Copying it to {target}. The drive isn't touched.",
                    "Copying them to {target}. The drive isn't touched.",
                    n,
                    &[("target", &to)],
                ),
            ),
        )
    } else {
        (
            trn("Where should Foundling save {n} file?", "Where should Foundling save {n} files?", n, &[]),
            trn(
                "{size} in total. It goes into a new folder, so nothing you already have is changed.",
                "{size} in total. They go into a new folder, so nothing you already have is changed.",
                n,
                &[("size", &format::size(s.selected_bytes()))],
            ),
        )
    }
}

pub fn dests(s: &AppState) -> Vec<DestRow> {
    let needed = s.selected_bytes();
    let best = s.best_target(needed);
    s.targets
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let status = s.target_status(t, needed);
            let (detail, tag, tone) = match status {
                TargetStatus::Source => (
                    tr("This is the drive being recovered. Saving here could overwrite the files you are trying to get back.")
                        .to_string(),
                    tr("Not allowed"),
                    2,
                ),
                TargetStatus::TooSmall => (
                    trf("{free} free. Not enough room for {size}.", &[
                        ("free", &format::size(t.free)),
                        ("size", &format::size(needed)),
                    ]),
                    tr("Too full"),
                    0,
                ),
                TargetStatus::Ok => (
                    trf("{free} free", &[("free", &format::size(t.free))]),
                    if Some(i) == best { tr("Best choice") } else { "" },
                    3,
                ),
            };
            DestRow {
                name: ss(format::target_name(t)),
                detail: ss(detail),
                icon: drive_icon(t.kind),
                tag: ss(tag),
                tone,
                enabled: status == TargetStatus::Ok,
                selected: s.save.target == Some(i),
            }
        })
        .collect()
}

pub fn save_path(s: &AppState) -> String {
    s.save
        .target
        .and_then(|i| s.targets.get(i))
        .map(|t| {
            let mut p = s.recovered_folder(t).display().to_string();
            p.push(std::path::MAIN_SEPARATOR);
            p
        })
        .unwrap_or_default()
}

pub fn save_progress(s: &AppState) -> (f32, String, String) {
    let Some((fd, ft, bd, bt)) = s.save.progress else { return (0.0, String::new(), String::new()) };
    let frac = if bt > 0 {
        bd as f32 / bt as f32
    } else if ft > 0 {
        fd as f32 / ft as f32
    } else {
        0.0
    };
    (
        frac,
        trn("{done} of {n} file", "{done} of {n} files", ft as usize, &[("done", &format::thousands(fd as u64))]),
        trf("{done} of {total}", &[("done", &format::size(bd)), ("total", &format::size(bt))]),
    )
}

// ---------------------------------------------------------------- repair

fn repair_outcome_notes(res: &foundling_api::RepairResult, timing_msg: &'static str) -> Vec<String> {
    let mut notes = Vec::new();
    if res.silent {
        notes.push(tr("Its sound couldn't be rebuilt, so the repaired copy has no sound.").to_string());
    }
    if res.left_out > 0 {
        notes.push(
            tr("Extra information the camera stores beside the picture and sound, such as timecode or sensor data, was left out.")
                .to_string(),
        );
    }
    notes.push(timing_msg.to_string());
    notes
}

fn repair_outcome_text(res: &foundling_api::RepairResult) -> String {
    let kept = format::length(res.kept_ms);
    if res.whole {
        trf("Repaired: {kept} kept.", &[("kept", &kept)])
    } else {
        trf(
            "Repaired: {kept} of about {total} kept. The rest didn't fit together and was left out.",
            &[("kept", &kept), ("total", &format::length(res.total_ms))],
        )
    }
}

/// The standalone video repair sheet (repairing any video file on disk).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StandaloneRepairView {
    /// 0 setup, 1 working, 2 done, 3 failed.
    pub stage: i32,
    pub title: String,
    pub text: String,
    pub broken_path: String,
    pub reference_path: String,
    pub target_path: String,
    pub can_start: bool,
    pub progress: f32,
    pub progress_text: String,
    pub cancelling: bool,
    pub result_path: String,
    pub notes: Vec<String>,
}

pub fn standalone_repair_view(s: &AppState) -> StandaloneRepairView {
    use crate::state::StandaloneRepairStage;
    let Some(r) = &s.standalone_repair else { return StandaloneRepairView::default() };
    let broken_path = r.broken.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let reference_path = r.reference.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let target = s.standalone_repair_target();
    let target_path = target.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let can_start = r.broken.is_some() && r.reference.is_some() && target.is_some();
    match &r.stage {
        StandaloneRepairStage::Setup => StandaloneRepairView {
            stage: 0,
            title: tr("Repair a video file").into(),
            text: tr(
                "Pick the broken video file and a working video recorded on the same camera or phone with the same settings. Foundling reads both without changing them and writes a repaired copy.",
            )
            .into(),
            broken_path,
            reference_path,
            target_path,
            can_start,
            ..StandaloneRepairView::default()
        },
        StandaloneRepairStage::Working { done, total, cancelling } => {
            let frac = if *total > 0 { (*done as f64 / *total as f64).clamp(0.0, 1.0) as f32 } else { 0.0 };
            StandaloneRepairView {
                stage: 1,
                title: tr("Repairing the video…").into(),
                text: tr(
                    "Foundling is rebuilding the video from what was recorded. The original file isn't changed.",
                )
                .into(),
                broken_path,
                reference_path,
                target_path,
                progress: frac,
                progress_text: percent((frac * 100.0).round()),
                cancelling: *cancelling,
                ..StandaloneRepairView::default()
            }
        }
        StandaloneRepairStage::Done(res) => {
            let notes = repair_outcome_notes(
                res,
                tr("Its timing comes from the reference video you chose. Check that it plays as you expect."),
            );
            StandaloneRepairView {
                stage: 2,
                title: tr("Video repaired").into(),
                text: repair_outcome_text(res),
                notes,
                result_path: res.file.display().to_string(),
                ..StandaloneRepairView::default()
            }
        }
        StandaloneRepairStage::Failed(m) => StandaloneRepairView {
            stage: 3,
            title: tr("The video couldn't be repaired").into(),
            text: crate::text::render(m),
            broken_path,
            reference_path,
            target_path,
            ..StandaloneRepairView::default()
        },
    }
}

/// The repair sheet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepairView {
    /// 0 explain, 1 choosing, 2 working, 3 done, 4 failed, 5 nowhere to save.
    pub stage: i32,
    pub title: String,
    pub text: String,
    pub hint: String,
    pub notes: Vec<String>,
    pub progress: f32,
    pub progress_text: String,
    pub cancelling: bool,
    /// Where the repaired copy is.
    pub path: String,
}

pub fn repair_view(s: &AppState) -> RepairView {
    use crate::state::RepairStage;
    let Some(r) = &s.repair else { return RepairView::default() };
    let name = s.item(r.item).map(|i| i.name.clone()).unwrap_or_default();
    let batch = r.batch_total > 1;
    let choose = tr(
        "Choose a video that plays, recorded on the same camera or phone with the same settings, such as the same resolution and frame rate. Foundling learns from it how this video was stored. The video you choose isn't changed.",
    );
    match &r.stage {
        RepairStage::Explain | RepairStage::Choosing => RepairView {
            stage: if r.stage == RepairStage::Explain { 0 } else { 1 },
            title: if batch {
                trn("Repair {n} video", "Repair {n} videos", r.batch_total, &[])
            } else {
                trf("Repair “{name}”", &[("name", &name)])
            },
            text: if batch {
                tr(
                    "These videos won't play because the part that tells players where their pictures and sound are is missing or damaged. Foundling can rebuild all of them one after another using one video that plays from the same camera.",
                )
            } else {
                tr(
                    "This video won't play because the part that tells players where its pictures and sound are is missing or damaged, for example because the battery ran out while it was recording. Foundling can rebuild that part.",
                )
            }
            .into(),
            hint: if r.stage == RepairStage::Choosing {
                tr("Choose the video in the window that opened.").into()
            } else {
                choose.into()
            },
            ..RepairView::default()
        },
        RepairStage::Working { done, total, cancelling } => {
            let clip_frac = if *total > 0 { (*done as f64 / *total as f64).clamp(0.0, 1.0) } else { 0.0 };
            let frac = if batch {
                ((r.batch_done as f64 + clip_frac) / r.batch_total as f64).clamp(0.0, 1.0) as f32
            } else {
                clip_frac as f32
            };
            let current = (r.batch_done + 1).min(r.batch_total);
            let pct = percent((frac * 100.0).round());
            RepairView {
                stage: 2,
                title: if batch {
                    trf("Repairing video {current} of {total}…", &[
                        ("current", &format::thousands(current as u64)),
                        ("total", &format::thousands(r.batch_total as u64)),
                    ])
                } else {
                    tr("Repairing the video…").into()
                },
                text: s
                    .drive_noun()
                    .pick(
                        tr("Foundling is rebuilding the video from what was recorded. The repaired copy is saved with your recovered files, never on the card you're recovering."),
                        tr("Foundling is rebuilding the video from what was recorded. The repaired copy is saved with your recovered files, never on the stick you're recovering."),
                        tr("Foundling is rebuilding the video from what was recorded. The repaired copy is saved with your recovered files, never on the drive you're recovering."),
                    )
                    .into(),
                progress: frac,
                progress_text: if batch && !name.is_empty() {
                    trf("{name} · {percent}", &[("name", &name), ("percent", &pct)])
                } else {
                    pct
                },
                cancelling: *cancelling,
                ..RepairView::default()
            }
        }
        RepairStage::Done(res) => {
            let text = repair_outcome_text(res);
            let notes = repair_outcome_notes(
                res,
                tr("Its timing comes from the video you chose. Check that it plays as you expect."),
            );
            let file = res.file.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            RepairView {
                stage: 3,
                title: tr("Video repaired").into(),
                text,
                hint: trf("Saved as “{file}”, with your recovered files:", &[("file", &file)]),
                notes,
                path: res.folder.display().to_string(),
                ..RepairView::default()
            }
        }
        RepairStage::BatchDone(sum) => {
            let title = if sum.cancelled { tr("Repair stopped") } else { tr("Videos repaired") };
            let text = if sum.failed > 0 {
                let done = trn(
                    "Repaired {n} of {total} video",
                    "Repaired {n} of {total} videos",
                    sum.repaired,
                    &[("total", &format::thousands(sum.total as u64))],
                );
                let failed = trn("{n} couldn't be repaired", "{n} couldn't be repaired", sum.failed, &[]);
                trf("{done} ({failed}).", &[("done", &done), ("failed", &failed)])
            } else if sum.cancelled {
                trn(
                    "Repaired {n} of {total} video before you stopped.",
                    "Repaired {n} of {total} videos before you stopped.",
                    sum.repaired,
                    &[("total", &format::thousands(sum.total as u64))],
                )
            } else {
                trn(
                    "Repaired all {n} video.",
                    "Repaired all {n} videos.",
                    sum.repaired,
                    &[],
                )
            };
            let mut notes = Vec::new();
            if let Some(err) = &sum.last_error {
                notes.push(crate::text::render(err));
            }
            notes.push(tr("Their timing comes from the video you chose. Check that they play as you expect.").to_string());
            let path = sum.folder.as_ref().map(|f| f.display().to_string()).unwrap_or_default();
            RepairView {
                stage: 3,
                title: title.into(),
                text,
                hint: if path.is_empty() {
                    String::new()
                } else {
                    tr("Saved in the folder with your recovered files:").into()
                },
                notes,
                path,
                ..RepairView::default()
            }
        }
        RepairStage::Failed(m) => RepairView {
            stage: 4,
            title: if batch { tr("The videos couldn't be repaired") } else { tr("The video couldn't be repaired") }.into(),
            text: crate::text::render(m),
            ..RepairView::default()
        },
        RepairStage::NoPlace => RepairView {
            stage: 5,
            title: if batch { tr("The videos couldn't be repaired") } else { tr("The video couldn't be repaired") }.into(),
            text: if batch {
                tr("There's nowhere to save the repaired copies. Plug in another drive or USB stick with enough free space, then try again.")
            } else {
                tr("There's nowhere to save the repaired copy. Plug in another drive or USB stick with enough free space, then try again.")
            }
            .into(),
            ..RepairView::default()
        },
    }
}

// ---------------------------------------------------------------- done

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoneView {
    pub title: String,
    pub sub: String,
    pub path: String,
    pub failed: String,
    pub drive_title: String,
    pub drive_text: String,
    pub unreadable: String,
    pub can_eject: bool,
    pub ejecting: bool,
    pub ejected: bool,
    pub can_save_more: bool,
    pub image_copy: bool,
    pub eject_error: String,
}

fn done_drive_note(s: &AppState) -> (String, String) {
    let noun = s.drive_noun();
    let (drive_title, drive_text) = if s.save.ejected {
        noun.pick(
            (tr("You can take the card out now"), tr("Foundling ejected the card safely.")),
            (tr("You can unplug the stick now"), tr("Foundling ejected the stick safely.")),
            (tr("You can unplug the drive now"), tr("Foundling ejected the drive safely.")),
        )
    } else if s.search.privileged {
        noun.pick(
            (
                tr("The card stays protected for now"),
                tr("It goes back to normal when you start over or close Foundling. Erasing stays blocked until you take it out. Before you use the card again, check the recovered files."),
            ),
            (
                tr("The stick stays protected for now"),
                tr("It goes back to normal when you start over or close Foundling. Erasing stays blocked until you unplug it. Before you use the stick again, check the recovered files."),
            ),
            (
                tr("The drive stays protected for now"),
                tr("It goes back to normal when you start over or close Foundling. Erasing stays blocked until you unplug it. Before you use the drive again, check the recovered files."),
            ),
        )
    } else {
        noun.pick(
            (
                tr("The card wasn't changed"),
                tr("Before you use the card again, check the recovered files. Anything new saved to it can cover what's left."),
            ),
            (
                tr("The stick wasn't changed"),
                tr("Before you use the stick again, check the recovered files. Anything new saved to it can cover what's left."),
            ),
            (
                tr("The drive wasn't changed"),
                tr("Before you use the drive again, check the recovered files. Anything new saved to it can cover what's left."),
            ),
        )
    };
    (drive_title.to_string(), drive_text.to_string())
}

pub fn done_view(s: &AppState) -> DoneView {
    if let Some(r) = &s.image_copy_result {
        let sub = if r.target_name.is_empty() {
            tr("The copy was saved as a disk image file.").to_string()
        } else {
            trf("The copy was saved as a disk image on {target}.", &[("target", &r.target_name)])
        };
        let (drive_title, drive_text) = done_drive_note(s);
        let unreadable = if r.unreadable > 0 {
            trf("{size} couldn't be read; files there may be damaged.", &[("size", &format::size(r.unreadable))])
        } else {
            String::new()
        };
        return DoneView {
            title: tr("Drive copy is ready").into(),
            sub,
            path: r.image_path.display().to_string(),
            failed: String::new(),
            drive_title,
            drive_text,
            unreadable,
            can_eject: s.can_eject(),
            ejecting: s.save.ejecting,
            ejected: s.save.ejected,
            can_save_more: false,
            image_copy: true,
            eject_error: s.save.eject_error.as_ref().map(render).unwrap_or_default(),
        };
    }
    let Some(r) = &s.save.result else { return DoneView::default() };
    let title = match r.saved {
        n if r.cancelled => trn(
            "Saved {saved} of {n} file before you stopped",
            "Saved {saved} of {n} files before you stopped",
            r.asked,
            &[("saved", &format::thousands(u64::from(n)))],
        ),
        0 => tr("Nothing could be saved").to_string(),
        n => trn("{n} file is safe", "{n} files are safe", n as usize, &[]),
    };
    let mut sub = if r.target_name.is_empty() {
        tr("They're in a new folder.").to_string()
    } else {
        trf("They're in a new folder on {target}.", &[("target", &r.target_name)])
    };
    if r.damaged > 0 {
        let damaged = trn(
            "{n} file may be damaged; it's saved anyway, in case part of it is all you need.",
            "{n} files may be damaged; they're saved anyway, in case part of them is all you need.",
            r.damaged,
            &[],
        );
        sub = trf("{saved} {damaged}", &[("saved", &sub), ("damaged", &damaged)]);
    }
    let failed = if r.failed.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = r
            .failed
            .iter()
            .take(5)
            .map(|f| trf("{name} ({reason})", &[("name", &f.name), ("reason", &render(&f.reason))]))
            .collect();
        let list = list.join(tr(", "));
        let more = r.failed.len().saturating_sub(5);
        if more > 0 {
            trn(
                "{n} file couldn't be saved: {list}, and {more} more.",
                "{n} files couldn't be saved: {list}, and {more} more.",
                r.failed.len(),
                &[("list", &list), ("more", &format::thousands(more as u64))],
            )
        } else {
            trn(
                "{n} file couldn't be saved: {list}.",
                "{n} files couldn't be saved: {list}.",
                r.failed.len(),
                &[("list", &list)],
            )
        }
    };
    let failed = if cfg!(windows) && r.failed.iter().any(|f| f.reason == Message::SaveFailedNotAllowed) {
        trf(
            "{failed} {hint}",
            &[
                ("failed", &failed),
                (
                    "hint",
                    &tr(
                        "On Windows, Controlled Folder Access (Ransomware protection in Windows Security) can block saving to your home folder. Save to another drive, or allow Foundling in Windows Security.",
                    ),
                ),
            ],
        )
    } else {
        failed
    };
    let (drive_title, drive_text) = done_drive_note(s);
    let mut path = r.folder.display().to_string();
    path.push(std::path::MAIN_SEPARATOR);
    let unreadable = if r.unreadable > 0 {
        trf("{size} couldn't be read; files there may be damaged.", &[("size", &format::size(r.unreadable))])
    } else {
        String::new()
    };
    let eject_error = s.save.eject_error.as_ref().map(render).unwrap_or_default();
    DoneView {
        title,
        sub,
        path,
        failed,
        drive_title,
        drive_text,
        unreadable,
        can_eject: s.can_eject(),
        ejecting: s.save.ejecting,
        ejected: s.save.ejected,
        can_save_more: !s.save.ejected && !s.save.released,
        image_copy: false,
        eject_error,
    }
}

/// Extra platform-specific permission hint and button label for top-level
/// errors (macOS Full Disk Access, Windows Controlled Folder Access).
pub fn error_guidance(err: Option<&Message>, is_macos: bool, is_windows: bool) -> (String, String) {
    if is_macos && matches!(err, Some(Message::NeedsAdminToRead | Message::CantOpenDrive | Message::SaveNotAllowed)) {
        return (
            tr("On a Mac, Foundling may also need Full Disk Access in System Settings → Privacy & Security before macOS lets it read this drive or save there.").into(),
            tr("Open System Settings").into(),
        );
    }
    if is_windows && matches!(err, Some(Message::SaveNotAllowed)) {
        return (
            tr("On Windows, Controlled Folder Access (Ransomware protection in Windows Security) can block saving to your home folder. Save to another drive, or allow Foundling in Windows Security.").into(),
            tr("Open Windows Security").into(),
        );
    }
    (String::new(), String::new())
}

/// Title and text of the "no permission" sheet.
pub fn no_admin(declined: bool) -> (String, String) {
    let effect = tr(
        "Without permission, Foundling can still read the drive, but it can't block erasing (TRIM) or make the drive read-only. On a card or hard drive that's usually fine. On an SSD, deleted files may vanish while you search.",
    );
    if declined {
        (tr("Search without full protection?").into(), effect.into())
    } else {
        (
            tr("Foundling couldn't get permission").into(),
            trf("The part of Foundling that protects drives didn't start. {effect}", &[("effect", &effect)]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;
    use crate::state::Screen;
    use foundling_api::{Event, ProtectLine};

    fn sd_state() -> AppState {
        let mut s = AppState::new();
        s.choose_what(0);
        s.choose_when(1);
        s.choose_used_since(1);
        for d in demo::drives() {
            s.apply(Event::Health(demo::health(&d.id)));
        }
        s.apply(Event::Drives { drives: demo::drives() });
        s.pick_drive(0);
        s
    }

    #[test]
    fn tab_reveals_a_control_and_a_little_of_the_next_row() {
        let (view, content) = (400.0, 2000.0);
        // Already in view with room around it: nothing moves.
        assert_eq!(reveal_y(-100.0, view, content, 120.0, 150.0), -100.0);
        // The last card on screen, cut off at the bottom (Tab went down):
        // scrolled up so all of it and 40 px of the next row show.
        let y = reveal_y(-100.0, view, content, 300.0, 150.0);
        assert_eq!(y, -100.0 - (300.0 + 150.0 + REVEAL_PEEK - view));
        let top_after = 300.0 + (y + 100.0);
        assert_eq!(top_after + 150.0 + REVEAL_PEEK, view);
        // Just below the visible area (Slint showed it exactly at the edge).
        assert_eq!(reveal_y(0.0, view, content, 250.0, 150.0), -REVEAL_PEEK);
        // Above the view (Shift+Tab went up): its top and 40 px above show.
        assert_eq!(reveal_y(-600.0, view, content, -150.0, 150.0), -600.0 + 150.0 + REVEAL_PEEK);
        // Near the top with part of the row before showing: left alone.
        assert_eq!(reveal_y(-300.0, view, content, 6.0, 150.0), -300.0);
        // Never past the start or the end.
        assert_eq!(reveal_y(-10.0, view, content, 0.0, 150.0), 0.0);
        assert_eq!(reveal_y(-1600.0, view, content, 250.0, 150.0), -1600.0);
        // Taller than the view: its top shows.
        assert_eq!(reveal_y(0.0, view, content, 100.0, 900.0), -100.0);
        // A tiny window: the peek shrinks to a quarter of it.
        assert_eq!(reveal_y(0.0, 100.0, content, 40.0, 70.0), -(40.0 + 70.0 + 25.0 - 100.0));
        // Fits without scrolling.
        assert_eq!(reveal_y(0.0, view, 300.0, 200.0, 150.0), 0.0);
    }

    /// Sentences about the drive are whole sentences per kind of drive,
    /// with the article and case each language needs.
    #[test]
    fn drive_sentences_are_written_out_per_kind() {
        let de = crate::tr::languages().iter().find(|l| l.code == "de").unwrap();
        for (kind, en, german) in [
            (DriveKind::SdCard, "card", ["Speicherkarte wird geschützt", "Die Speicherkarte wurde entfernt."]),
            (DriveKind::UsbStick, "stick", ["USB-Stick wird geschützt", "Der USB-Stick wurde entfernt."]),
            (DriveKind::ExternalHdd, "drive", ["Laufwerk wird geschützt", "Das Laufwerk wurde entfernt."]),
        ] {
            let mut s = AppState::new();
            let mut drives = demo::drives();
            drives[0].kind = kind;
            s.apply(Event::Drives { drives });
            s.pick_drive(0);
            s.begin_search(true);
            let v = search_view(&s);
            assert_eq!(v.prot_title, format!("Protecting the {en}"));
            assert_eq!(v.gone_title, format!("The {en} was removed."));
            let ((title, gone), missed) = crate::tr::in_language(de, || {
                let v = search_view(&s);
                (v.prot_title, v.gone_title)
            });
            assert!(missed.is_empty(), "{missed:?}");
            assert_eq!([title.as_str(), gone.as_str()], german);
        }
    }

    #[test]
    fn the_system_drive_explains_itself() {
        let s = sd_state();
        let rows = drive_rows(&s);
        assert_eq!(rows.len(), 8);
        assert!(rows[0].selected);
        assert_eq!(rows[0].tag, "Open in the computer");
        assert_eq!(rows[0].detail, "64 GB SD card · named “EOS_DIGITAL”");
        assert!(rows[4].system);
        assert!(rows[4].detail.ends_with("Your computer is running from it"));
        assert_eq!(rows[3].health, "Wearing out");
        assert_eq!(rows[3].health_note, "This drive is showing signs of wear");
        assert_eq!(rows[4].name, "512 GB internal SSD");
        assert_eq!(rows[0].health, "");
    }

    #[test]
    fn gauge_ends_where_the_outlook_says() {
        assert_eq!(gauge_path(Outlook::Fair), "M 10 44 A 32 32 0 0 1 42.0 12.0");
        assert!(gauge_path(Outlook::Good).starts_with("M 10 44 A 32 32 0 0 1 6"));
    }

    #[test]
    fn search_texts_follow_the_phases() {
        let mut s = sd_state();
        s.begin_search(true);
        assert_eq!(search_view(&s).head, "Getting ready");
        s.apply(Event::Protection {
            lines: vec![ProtectLine {
                text: foundling_api::Message::ProtectReadOnly,
                outcome: StepOutcome::Done,
                note: None,
            }],
        });
        s.apply(Event::Phase { phase: Phase::QuickCheck });
        s.apply(Event::Progress { phase: Phase::QuickCheck, done: 256, total: 512, eta_secs: None });
        let v = search_view(&s);
        assert_eq!(v.head, "Checking for erased space");
        assert_eq!(v.prog_right, "256 of 512 spots");
        assert!(v.prot_done);
        s.apply(Event::Phase { phase: Phase::ContentSearch });
        s.apply(Event::Progress { phase: Phase::ContentSearch, done: 420, total: 1000, eta_secs: Some(900) });
        let v = search_view(&s);
        assert_eq!(v.prog_right, "42% · about 15 min left");
        assert!(v.running);
        s.apply(Event::DriveGone);
        assert_eq!(search_view(&s).gone_title, "The card was removed.");
        s.apply(Event::Finished { stopped_early: false });
        let v = search_view(&s);
        assert_eq!(v.head, "Search finished");
        assert!(!v.running);
        assert_eq!(v.progress, 1.0);
    }

    #[test]
    fn partial_protection_stays_visible() {
        let mut s = sd_state();
        s.begin_search(false);
        s.apply(Event::Protection {
            lines: vec![ProtectLine {
                text: foundling_api::Message::ProtectTrimBlocked,
                outcome: StepOutcome::NeedsAdmin,
                note: None,
            }],
        });
        s.apply(Event::Phase { phase: Phase::FileSystem });
        let v = search_view(&s);
        assert!(!v.prot_done);
        assert_eq!(v.prot_title, "The card is only partly protected");
        assert_eq!(v.prot[0].mark, "!");
    }

    #[test]
    fn save_destinations_explain_why_not() {
        let backup = std::path::Path::new(if cfg!(windows) { r"E:\Backup" } else { "/media/you/Backup" });
        let mut s = sd_state();
        s.screen = Screen::Results;
        s.apply(Event::Found { items: demo::story(false).into_iter().map(|x| x.item).collect() });
        s.apply(Event::Targets { targets: vec![] });
        s.go_to_save();
        s.apply(Event::Targets {
            targets: vec![
                foundling_api::SaveTarget {
                    path: backup.into(),
                    name: "Backup".into(),
                    kind: DriveKind::ExternalHdd,
                    free: 820_000_000_000,
                    drive: None,
                    home: false,
                },
                foundling_api::SaveTarget {
                    path: if cfg!(windows) { r"F:\" } else { "/media/card" }.into(),
                    name: "Card".into(),
                    kind: DriveKind::SdCard,
                    free: 1,
                    drive: s.drive.clone(),
                    home: false,
                },
            ],
        });
        let d = dests(&s);
        assert_eq!(d[0].tag, "Best choice");
        assert!(d[0].selected);
        assert_eq!(d[1].tag, "Not allowed");
        assert!(!d[1].enabled);
        let displayed = save_path(&s);
        let folder = std::path::Path::new(&displayed);
        assert_eq!(folder.parent().unwrap(), backup.join("Foundling"));
        assert!(folder.file_name().unwrap().to_string_lossy().starts_with("Recovered "));
        assert!(displayed.ends_with(std::path::MAIN_SEPARATOR));
        let (t, _) = save_title(&s);
        assert_eq!(t, "Where should Foundling save 64 files?");
    }

    #[test]
    fn trouble_banner_wording() {
        let mut s = sd_state();
        s.begin_search(true);
        assert!(!trouble_banner(&s).show);
        s.apply(Event::ReadTrouble(foundling_api::ReadTrouble {
            unreadable_bytes: 12_000_000,
            unreadable_areas: 3,
            slow_reads: 0,
            struggling: false,
            message: foundling_api::Message::ReadSkipping,
        }));
        let b = trouble_banner(&s);
        assert_eq!(b.title, "Some parts of this card can't be read");
        assert_eq!(b.size, "12 MB so far, in 3 places");
        assert!(!b.bad && !b.ask);
        s.apply(Event::ReadTrouble(foundling_api::ReadTrouble {
            unreadable_bytes: 48_000_000,
            unreadable_areas: 9,
            slow_reads: 31,
            struggling: true,
            message: foundling_api::Message::ReadStruggling,
        }));
        let b = trouble_banner(&s);
        assert!(b.bad && b.ask);
        assert_eq!(b.size, "48 MB so far, in 9 places · 31 very slow reads");
        s.keep_going();
        assert!(!trouble_banner(&s).ask);
        assert_eq!(health_badge(HealthLevel::Worn), ("Wearing out", 1));
        assert_eq!(health_badge(HealthLevel::Unknown), ("", 0));
    }

    #[test]
    fn facts_for_a_carved_photo() {
        let st = demo::story(false);
        let carved = st.iter().find(|x| x.item.folder.is_none() && !x.item.tiny).map(|x| x.item.clone());
        let f = facts(&carved.unwrap_or_else(|| st[0].item.clone()), None);
        assert_eq!(f.last().map(|f| f.value.as_str()), Some("Free space"));
        assert_eq!(f[1].key, "Taken");
    }

    #[test]
    fn documents_show_their_first_lines_and_videos_their_length() {
        let st = demo::story(false);
        let doc = st.iter().find(|x| x.seed == 700).unwrap();
        let p = demo::preview_of(doc).unwrap();
        let c = card(&doc.item, None, Some(&p), false, false);
        assert!(c.snippet.starts_with("Order of service\nSaturday"), "{}", c.snippet);
        assert_eq!(c.caption, "2 pages");
        let f = facts(&doc.item, Some(&p));
        assert!(f.iter().any(|f| f.key == "Title" && f.value == "Order of service"));
        let clip = st.iter().find(|x| x.item.name == "MVI_4884.MP4").unwrap();
        let p = demo::preview_of(clip).unwrap();
        assert_eq!(caption(&p), "2:41");
        assert!(preview_note(&clip.item, Some(&p)).contains("can't show a picture"));
        let damaged = st.iter().find(|x| x.seed == 703).unwrap();
        let p = demo::preview_of(damaged).unwrap();
        assert!(snippet(&p).ends_with('…'));
        assert!(preview_note(&damaged.item, Some(&p)).contains("couldn't be read"));
    }

    #[test]
    fn phone_advice_fits_the_phone() {
        let mut s = AppState::new();
        let v = phone_view(&s);
        assert!(!v.open && !v.detected);
        assert_eq!(v.steps.len(), 4);
        s.apply(Event::Phones {
            phones: vec![foundling_api::PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone }],
        });
        let v = phone_view(&s);
        assert!(v.open && v.detected);
        assert_eq!(v.title, "“iPhone” is plugged in, but phones can't be searched directly");
        assert!(v.steps[0].contains("Recently Deleted"));
        s.apply(Event::Phones {
            phones: vec![foundling_api::PhoneInfo { name: String::new(), kind: PhoneKind::Camera }],
        });
        assert!(phone_view(&s).steps[1].contains("card reader"));
    }

    #[test]
    fn the_carry_on_offer_says_how_far_it_got() {
        let mut s = AppState::new();
        let saved = crate::resume::Saved {
            version: crate::resume::VERSION,
            day: "12 Nov 2026".into(),
            drive: foundling_api::DriveId("/dev/sdb".into()),
            drive_name: "SanDisk Extreme".into(),
            drive_kind: DriveKind::SdCard,
            drive_size: 64_000_000_000,
            answers: foundling_api::Answers {
                what: foundling_api::WhatHappened::Deleted,
                when: foundling_api::WhenHappened::Today,
                used_since: foundling_api::UsedSince::No,
                matters: vec![],
            },
            image_to: None,
            search_anyway: false,
            fingerprint: None,
            done: 425,
            total: 1000,
            spots: vec![],
            found: 31,
        };
        s.offer_resume(saved);
        let (t, x, waiting) = resume_view(&s);
        assert_eq!(t, "Carry on with the last search?");
        assert!(
            x.starts_with(
                "The search of “SanDisk Extreme” on 12 Nov 2026 didn't finish: it had searched 42% and found 31 files."
            ),
            "{x}"
        );
        assert!(!waiting);
        s.carry_on();
        let (t, _, waiting) = resume_view(&s);
        assert_eq!(t, "Put the card back in to carry on");
        assert!(waiting);
    }

    #[test]
    fn platform_error_guidance_matches_os_and_error() {
        let (hint, action) = error_guidance(Some(&Message::CantOpenDrive), true, false);
        assert!(hint.contains("Full Disk Access"));
        assert_eq!(action, "Open System Settings");

        let (hint, action) = error_guidance(Some(&Message::SaveNotAllowed), false, true);
        assert!(hint.contains("Controlled Folder Access"));
        assert_eq!(action, "Open Windows Security");

        assert_eq!(error_guidance(Some(&Message::SaveNotAllowed), false, false), (String::new(), String::new()));
        assert_eq!(error_guidance(None, true, true), (String::new(), String::new()));
    }

    #[test]
    fn standalone_repair_and_image_copy_views_format_cleanly() {
        let mut s = sd_state();
        s.open_standalone_repair(Some("/tmp/broken.mp4".into()));
        let v0 = standalone_repair_view(&s);
        assert_eq!(v0.stage, 0);
        assert!(!v0.can_start);
        assert_eq!(v0.broken_path, "/tmp/broken.mp4");
        s.set_standalone_reference("/tmp/good.mp4".into());
        assert!(!standalone_repair_view(&s).can_start, "should not default onto broken video's parent");
        s.set_standalone_target("/mnt/safe".into());
        let v0 = standalone_repair_view(&s);
        assert!(v0.can_start);

        s.start_standalone_repair();
        s.apply(Event::RepairProgress { item: foundling_api::STANDALONE_REPAIR_ITEM, done: 1, total: 4 });
        let v1 = standalone_repair_view(&s);
        assert_eq!(v1.stage, 1);
        assert_eq!(v1.progress_text, "25%");

        s.start_image_only_mode();
        s.pick_drive(0);
        s.continue_to_plan();
        s.apply(Event::Plan(foundling_api::PlanSummary {
            drive: s.drive.clone().unwrap(),
            outlook: Outlook::Good,
            headline: Message::PlanGoodChance { things: vec![] },
            explanation: Message::DeletedUnused,
            advice: vec![],
            steps: vec![PlanStep::Protect, PlanStep::QuickCheck, PlanStep::FileSystem],
            file_system: Some("exFAT".into()),
            proceed: true,
            estimate_secs: 120,
        }));
        let steps = plan_steps(&s);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].number, 1);
        assert_eq!(steps[1].number, 2);

        s.image_copy_result = Some(crate::state::ImageCopyResult {
            image_path: "/mnt/backup/Foundling/copy.img".into(),
            drive_name: "EOS_DIGITAL".into(),
            target_name: "Backup".into(),
            unreadable: 4096,
        });
        s.screen = Screen::Done;
        let dv = done_view(&s);
        assert!(dv.image_copy);
        assert_eq!(dv.title, "Drive copy is ready");
        assert!(!dv.can_save_more);
        assert!(dv.unreadable.contains("couldn't be read"));
    }
}
