//! A pretend session that answers the same [`Command`]s as the real one with
//! scripted [`Event`]s, so the window can be developed, tested and
//! screenshotted without a drive.
//!
//! Two stories, as in the design prototype: wedding photos deleted from an
//! SD card, and an SSD that has already erased its free space. Environment
//! knobs (all optional):
//!
//! - `FOUNDLING_DEMO_SPEED=4` runs the search four times faster.
//! - `FOUNDLING_DEMO_UNPLUG=1` pulls the card out at 45% and plugs it back in
//!   a few seconds later.
//! - `FOUNDLING_DEMO_LOCKED=1` makes the card BitLocker-encrypted: the search
//!   waits for its recovery key (any well-formed one unlocks it).
//! - `FOUNDLING_DEMO_PHONE=1` has an iPhone plugged in by USB (it can't be
//!   searched; the drive screen explains what to do instead).
//! - `FOUNDLING_DEMO_RESUME=1` pretends the last search of the card didn't
//!   finish (the app was closed at 42%), so the window offers to carry on.
//!
//! "Open a disk image…" opens a made-up virtual machine disk ([`IMAGE`]).
//! The list also has the disks of a NAS whose third disk is gone, and the
//! NAS storage Foundling puts together from them (RAID 5 with one disk
//! missing, still readable; Btrfs on Synology SHR), with a story of its own.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Checkpoint, Command, Connection, DriveFingerprint, DriveGroup, DriveHealth, DriveId, DriveInfo, DriveKind,
    Event, FactLabel, FileKind, FoundItem, HealthLevel, ItemId, ItemState, Message, PROTOCOL_VERSION, Phase, PhoneInfo,
    PhoneKind, PictureSource, PlanStep, PlanSummary, Preview, ProtectLine, ReadTrouble, RepairResult, SaveTarget,
    StartScan, StepOutcome, Storage, Thumbnail, UsedSince, WhatHappened, WhenHappened,
};
use foundling_session::plan as planner;

use crate::format::Date;

/// Start a demo session on a background thread.
pub fn connect(privileged: bool) -> Connection {
    let (ctx, crx) = std::sync::mpsc::channel();
    let (etx, erx) = std::sync::mpsc::channel();
    let speed = std::env::var("FOUNDLING_DEMO_SPEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1.0f64).max(0.05);
    let unplug = std::env::var_os("FOUNDLING_DEMO_UNPLUG").is_some_and(|v| v != "0");
    std::thread::spawn(move || Demo::new(etx, privileged, speed, unplug).run(crx));
    Connection { commands: ctx, events: erx, privileged }
}

const SD: &str = "/dev/demo-sd";
const SSD: &str = "/dev/demo-ssd";
const BACKUP: &str = "/dev/demo-backup";
const SYSTEM: &str = "/dev/demo-system";
/// An old photo drive that is wearing out.
const OLD: &str = "/dev/demo-old";
/// Two of the three disks of a NAS, in USB docks.
const NAS_DISK1: &str = "/dev/demo-nas1";
const NAS_DISK2: &str = "/dev/demo-nas2";
/// The NAS storage put together from them.
pub const NAS: &str = "foundling-assembled:md-3a914e41532d746573742d6172726179";
/// What "Open a disk image…" opens in the demo.
pub const IMAGE: &str = "/home/you/Old laptop.vhdx";

/// The made-up disk image, as the session would describe it.
fn image_drive() -> DriveInfo {
    DriveInfo {
        id: DriveId(IMAGE.into()),
        name: "Old laptop.vhdx".into(),
        kind: DriveKind::Image,
        size: 128_000_000_000,
        labels: vec!["Windows".into()],
        file_systems: vec!["NTFS".into()],
        system: false,
        in_use: false,
        group: None,
    }
}

/// The demo card's fingerprint (the same every time).
fn fingerprint() -> DriveFingerprint {
    DriveFingerprint {
        size: 64_000_000_000,
        serial: Some("DEMO0001".into()),
        model: None,
        head: "5eed5eed5eed5eed".into(),
    }
}

/// With `FOUNDLING_DEMO_RESUME=1`: the card search from earlier today
/// that was cut short at 42%.
pub fn unfinished() -> Option<crate::resume::Saved> {
    if !std::env::var_os("FOUNDLING_DEMO_RESUME").is_some_and(|v| v != "0") {
        return None;
    }
    let found = story(false).iter().filter(|x| x.at <= 42.0 && !x.item.tiny).count();
    Some(crate::resume::Saved {
        version: crate::resume::VERSION,
        day: Date::today().short(),
        drive: DriveId(SD.into()),
        drive_name: "SanDisk Extreme".into(),
        drive_kind: DriveKind::SdCard,
        drive_size: 64_000_000_000,
        answers: Answers {
            what: WhatHappened::Deleted,
            when: WhenHappened::ThisWeek,
            used_since: UsedSince::No,
            matters: vec![FileKind::Photo],
        },
        image_to: None,
        search_anyway: false,
        fingerprint: Some(fingerprint()),
        done: 420,
        total: 1000,
        spots: vec![],
        found,
    })
}

/// The text and facts a demo file shows besides (or instead of) its picture.
pub fn preview_of(s: &Scripted) -> Option<Preview> {
    let it = &s.item;
    let p = |picture, text: Option<&str>, facts: &[(FactLabel, &str)], note: Option<Message>| Preview {
        item: it.id,
        picture,
        text: text.map(Into::into),
        damaged: it.state == ItemState::MayBeDamaged,
        facts: facts.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        note,
    };
    match it.kind {
        // A video without its index says nothing about itself.
        FileKind::Video if s.seed == UNPLAYABLE => None,
        FileKind::Video if s.seed == NO_PICTURE => Some(p(
            None,
            None,
            &[(FactLabel::Length, "2:41"), (FactLabel::Picture, "3840 × 2160"), (FactLabel::Video, "H.265 (HEVC)")],
            Some(Message::VideoNoPicture),
        )),
        FileKind::Video => {
            let secs = 20 + s.seed % 140;
            let len = format!("{}:{:02}", secs / 60, secs % 60);
            Some(p(
                Some(PictureSource::Embedded),
                None,
                &[(FactLabel::Length, &len), (FactLabel::Picture, "1920 × 1080"), (FactLabel::Video, "H.264")],
                None,
            ))
        }
        FileKind::Document => {
            let (text, facts): (&str, Vec<(FactLabel, &str)>) = match s.seed {
                700 => (
                    "Order of service\nSaturday 13 June 2026, St Mary's\n\nArrival of the bride\nWelcome and introduction\nReading: Sonnet 116\nThe vows\nSigning of the register\nRecessional: Here Comes the Sun",
                    vec![(FactLabel::Pages, "2"), (FactLabel::Title, "Order of service")],
                ),
                701 => (
                    "Thank you all for coming today. When Anna first told me about Tom, she said three things: he's kind, he's funny, and he can't cook. Two out of three isn't bad.\n\nI've known Anna since we were seven…",
                    vec![(FactLabel::Pages, "3"), (FactLabel::Author, "Kate")],
                ),
                702 => (
                    "Table 1: Anna, Tom, Kate, James\nTable 2: Mum, Dad, Grandma Rose, Uncle Ben\nTable 3: Priya, Sam, Lucy, Mark\nTable 4: Jo, Chris, Alex, Maria",
                    vec![],
                ),
                _ => (
                    "Invoice 2026-031\nPhotography, 13 June 2026\nFull day coverage\nEdited photos (about 600)\nTotal: £1,450",
                    vec![(FactLabel::Pages, "1")],
                ),
            };
            Some(p(None, Some(text), &facts, None))
        }
        _ => None,
    }
}

/// The video "picked" as the reference for a repair in the demo.
pub const REFERENCE: &str = "/home/you/Videos/MVI_4879.MP4";

/// The seed of the one demo video Foundling can't show a picture of.
const NO_PICTURE: u32 = 960;
/// The seed of the demo video the camera never finished writing.
const UNPLAYABLE: u32 = 961;
/// That video's item, for the tour.
pub const REPAIRABLE_ITEM: i32 = 79;

pub fn drives() -> Vec<DriveInfo> {
    let d = |id: &str, name: &str, kind, size, label: Option<&str>, fs: &str, system, in_use| DriveInfo {
        id: DriveId(id.into()),
        name: name.into(),
        kind,
        size,
        labels: label.map(|l| vec![l.to_string()]).unwrap_or_default(),
        file_systems: vec![fs.into()],
        system,
        in_use,
        group: None,
    };
    vec![
        d(SD, "SanDisk Extreme", DriveKind::SdCard, 64_000_000_000, Some("EOS_DIGITAL"), "exFAT", false, true),
        d(SSD, "Samsung T7", DriveKind::ExternalSsd, 1_000_000_000_000, Some("T7"), "exFAT", false, false),
        d(BACKUP, "WD Elements", DriveKind::ExternalHdd, 2_000_000_000_000, Some("Backup"), "NTFS", false, true),
        d(
            OLD,
            "Seagate Expansion",
            DriveKind::ExternalHdd,
            1_000_000_000_000,
            Some("Photos 2019"),
            "exFAT",
            false,
            false,
        ),
        // No useful model name: the window calls it "512 GB internal SSD".
        d(SYSTEM, "", DriveKind::InternalSsd, 512_000_000_000, None, "ext4", true, true),
        // Two disks out of a Synology box whose third disk failed, and the
        // NAS storage they still make (8 TB, RAID 5, Btrfs on SHR).
        DriveInfo { group: Some(member()), labels: vec![], file_systems: vec![], ..nas_disk(NAS_DISK1) },
        DriveInfo { group: Some(member()), labels: vec![], file_systems: vec![], ..nas_disk(NAS_DISK2) },
        DriveInfo {
            id: DriveId(NAS.into()),
            name: String::new(),
            kind: DriveKind::ExternalHdd,
            size: 8_000_000_000_000,
            labels: vec!["Family".into()],
            file_systems: vec!["Btrfs".into()],
            system: false,
            in_use: false,
            group: Some(DriveGroup::Assembled { storage: Storage::Nas, level: Some(5), found: 2, of: 3, stale: 0 }),
        },
    ]
}

fn member() -> DriveGroup {
    DriveGroup::Member { storage: Storage::Nas, complete: true }
}

fn nas_disk(id: &str) -> DriveInfo {
    DriveInfo {
        id: DriveId(id.into()),
        name: "WD Red Plus".into(),
        kind: DriveKind::ExternalHdd,
        size: 4_000_000_000_000,
        labels: vec![],
        file_systems: vec![],
        system: false,
        in_use: false,
        group: None,
    }
}

/// What each demo drive says about its own health.
pub fn health(drive: &DriveId) -> DriveHealth {
    let id = drive.0.to_str().unwrap_or("");
    let (level, headline, details, advice) = match id {
        OLD => (
            HealthLevel::Worn,
            Message::HealthWorn,
            vec![Message::ReplacedAreas { n: 24 }, Message::UncorrectedErrors { n: 3 }],
            Some(Message::HealthWornAdvice),
        ),
        SD => (HealthLevel::Unknown, Message::HealthNotReported { kind: DriveKind::SdCard }, vec![], None),
        _ => (HealthLevel::Good, Message::HealthGood, vec![], None),
    };
    DriveHealth { drive: drive.clone(), level, headline, details, advice }
}

fn targets() -> Vec<SaveTarget> {
    vec![
        SaveTarget {
            path: "/media/you/Backup".into(),
            name: "Backup".into(),
            kind: DriveKind::ExternalHdd,
            free: 1_340_000_000_000,
            drive: Some(DriveId(BACKUP.into())),
            home: false,
        },
        SaveTarget {
            path: "/home/you".into(),
            name: String::new(),
            kind: DriveKind::InternalSsd,
            free: 41_000_000_000,
            drive: Some(DriveId(SYSTEM.into())),
            home: true,
        },
        SaveTarget {
            path: "/media/you/EOS_DIGITAL".into(),
            name: "SanDisk Extreme (EOS_DIGITAL)".into(),
            kind: DriveKind::SdCard,
            free: 30_000_000_000,
            drive: Some(DriveId(SD.into())),
            home: false,
        },
        SaveTarget {
            path: "/media/you/T7".into(),
            name: "Samsung T7".into(),
            kind: DriveKind::ExternalSsd,
            free: 412_000_000_000,
            drive: Some(DriveId(SSD.into())),
            home: false,
        },
    ]
}

// ------------------------------------------------------------------ data

/// mulberry32: tiny, deterministic, good enough for pretend data.
#[derive(Debug, Clone)]
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Rng {
        Rng(seed)
    }
    pub fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6D2B_79F5);
        let mut t = self.0;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
}

/// A found item plus when (in percent of the search) it turns up, and the
/// seed its pretend picture is drawn from.
#[derive(Debug, Clone)]
pub struct Scripted {
    pub item: FoundItem,
    pub at: f64,
    pub seed: u32,
}

pub fn story(ssd: bool) -> Vec<Scripted> {
    let mut r = Rng::new(if ssd { 5 } else { 11 });
    let mut out = Vec::new();
    let sector = |r: &mut Rng| format!("f{:08}", (200_000.0 + r.next() * 120_000_000.0) as u64);
    let mut push = |kind,
                    name: String,
                    folder: Option<&str>,
                    size: f64,
                    state,
                    date: Option<&str>,
                    camera: Option<&str>,
                    tiny,
                    at,
                    seed| {
        let id = ItemId(out.len() as u32);
        out.push(Scripted {
            item: FoundItem {
                volume_offset: None,
                id,
                kind,
                name,
                folder: folder.map(Into::into),
                size: size as u64,
                state,
                date: date.map(Into::into),
                camera: camera.map(Into::into),
                tiny,
                reassembled: false,
                pieces: 0,
                name_guessed: false,
                repairable: false,
                earlier_version: None,
                name_only: false,
            },
            at,
            seed,
        });
    };
    if ssd {
        let n = sector(&mut r);
        push(FileKind::Document, format!("{n}.pdf"), None, 1.4e6, ItemState::NameLost, None, None, false, 22.0, 1);
        let n = sector(&mut r);
        push(
            FileKind::Photo,
            format!("{n}.jpg"),
            None,
            2.1e6,
            ItemState::MayBeDamaged,
            Some("2026-03-03T18:20:41"),
            Some("Pixel 9"),
            false,
            51.0,
            2,
        );
        let n = sector(&mut r);
        push(FileKind::Document, format!("{n}.docx"), None, 3.8e5, ItemState::NameLost, None, None, false, 80.0, 3);
        return out;
    }
    for i in 0..56u32 {
        let n = 4821 + i;
        let (date, hour) = if i < 44 { ("2026-06-13", 13 + i / 8) } else { ("2026-06-14", 10 + (i - 44) / 4) };
        let date = format!("{date}T{hour:02}:{:02}:{:02}", (i * 7) % 60, (i * 13) % 60);
        let state = if i == 17 || i == 40 { ItemState::MayBeDamaged } else { ItemState::Complete };
        push(
            FileKind::Photo,
            format!("IMG_{n}.JPG"),
            Some("DCIM/100CANON"),
            5e6 + r.next() * 4e6,
            state,
            Some(&date),
            Some("Canon EOS R6"),
            false,
            1.0 + f64::from(i) * 0.5,
            n,
        );
    }
    for i in 0..4u32 {
        let date = format!("2026-06-13T{:02}:30:00", 14 + i);
        push(
            FileKind::Video,
            format!("MVI_{}.MP4", 4880 + i),
            Some("DCIM/100CANON"),
            8e7 + r.next() * 3e8,
            ItemState::Complete,
            Some(&date),
            Some("Canon EOS R6"),
            false,
            6.0 + f64::from(i) * 6.0,
            900 + i,
        );
    }
    for i in 0..8u32 {
        let n = sector(&mut r);
        let date = (i < 5).then(|| format!("2026-06-06T{:02}:12:00", 11 + i));
        let state = if i == 3 { ItemState::MayBeDamaged } else { ItemState::NameLost };
        let camera = (i < 5).then_some("Canon EOS R6");
        push(
            FileKind::Photo,
            format!("{n}.jpg"),
            None,
            4e6 + r.next() * 4e6,
            state,
            date.as_deref(),
            camera,
            false,
            36.0 + f64::from(i) * 7.5,
            300 + i,
        );
    }
    for i in 0..2u32 {
        let n = sector(&mut r);
        push(
            FileKind::Video,
            format!("{n}.mp4"),
            None,
            2e8 + r.next() * 2e8,
            ItemState::NameLost,
            Some("2026-06-06T16:40:00"),
            Some("Canon EOS R6"),
            false,
            55.0 + f64::from(i) * 25.0,
            950 + i,
        );
    }
    // A 4K clip recorded on a phone: no picture Foundling can show.
    push(
        FileKind::Video,
        "MVI_4884.MP4".into(),
        Some("DCIM/100CANON"),
        6.1e8,
        ItemState::Complete,
        Some("2026-06-13T19:05:00"),
        None,
        false,
        70.0,
        NO_PICTURE,
    );
    // Documents that were carried on the card.
    let n = sector(&mut r);
    push(
        FileKind::Document,
        format!("{n}.pdf"),
        None,
        2.4e5,
        ItemState::NameLost,
        Some("2026-06-10T09:12:00"),
        None,
        false,
        62.0,
        700,
    );
    push(
        FileKind::Document,
        "Best man speech.docx".into(),
        Some("Wedding"),
        3.1e4,
        ItemState::Complete,
        Some("2026-06-12T23:40:00"),
        None,
        false,
        14.0,
        701,
    );
    push(
        FileKind::Document,
        "Seating plan.txt".into(),
        Some("Wedding"),
        1.2e3,
        ItemState::Complete,
        Some("2026-06-11T20:02:00"),
        None,
        false,
        15.0,
        702,
    );
    let n = sector(&mut r);
    push(FileKind::Document, format!("{n}.pdf"), None, 9.0e4, ItemState::MayBeDamaged, None, None, false, 88.0, 703);
    for i in 0..4u32 {
        let n = sector(&mut r);
        push(
            FileKind::Photo,
            format!("{n}.jpg"),
            None,
            1.8e4,
            ItemState::NameLost,
            None,
            None,
            true,
            45.0 + f64::from(i) * 12.0,
            500 + i,
        );
    }
    // The camera's battery ran out while it was recording: the video was
    // written, but not the index it needs to play. It can be repaired.
    push(
        FileKind::Video,
        "MVI_4886.MP4".into(),
        Some("DCIM/100CANON"),
        2.9e8,
        ItemState::MayBeDamaged,
        Some("2026-06-13T21:47:00"),
        None,
        false,
        58.0,
        UNPLAYABLE,
    );
    if let Some(s) = out.last_mut() {
        s.item.repairable = true;
    }
    out
}

/// What the NAS storage gives back: a family's photos and papers deleted
/// from the shared folders of a Btrfs volume, found by Btrfs's own
/// records, and a few more found by their contents.
pub fn nas_story() -> Vec<Scripted> {
    let mut r = Rng::new(23);
    let mut out: Vec<Scripted> = Vec::new();
    let mut push = |kind, name: String, folder: Option<&str>, size: f64, state, date: Option<&str>, at, seed| {
        let id = ItemId(out.len() as u32);
        out.push(Scripted {
            item: FoundItem {
                volume_offset: None,
                id,
                kind,
                name,
                folder: folder.map(Into::into),
                size: size as u64,
                state,
                date: date.map(Into::into),
                camera: None,
                tiny: false,
                reassembled: false,
                pieces: 0,
                name_guessed: false,
                repairable: false,
                earlier_version: None,
                name_only: false,
            },
            at,
            seed,
        });
    };
    for i in 0..24u32 {
        let date = format!("2019-08-{:02}T{:02}:{:02}:00", 3 + i / 6, 9 + i % 9, (i * 11) % 60);
        let state = if i == 9 { ItemState::MayBeDamaged } else { ItemState::Complete };
        let size = 3e6 + r.next() * 5e6;
        push(
            FileKind::Photo,
            format!("DSC_{:04}.JPG", 412 + i),
            Some("photo/2019/Holiday in Cornwall"),
            size,
            state,
            Some(&date),
            2.0 + f64::from(i) * 0.8,
            1200 + i,
        );
    }
    for i in 0..3u32 {
        let date = format!("2019-08-{:02}T17:20:00", 4 + i);
        let size = 1.5e8 + r.next() * 2e8;
        push(
            FileKind::Video,
            format!("VID_2019080{}_1720.mp4", 4 + i),
            Some("photo/2019/Holiday in Cornwall"),
            size,
            ItemState::Complete,
            Some(&date),
            12.0 + f64::from(i) * 4.0,
            1300 + i,
        );
    }
    for (i, (name, size)) in
        [("Mortgage offer.pdf", 3.2e5), ("Tax return 2023.pdf", 2.1e5), ("Car insurance.pdf", 1.4e5)]
            .into_iter()
            .enumerate()
    {
        push(
            FileKind::Document,
            name.into(),
            Some("homes/anna/Documents"),
            size,
            ItemState::Complete,
            Some("2024-02-11T20:15:00"),
            25.0 + i as f64 * 3.0,
            703,
        );
    }
    for i in 0..5u32 {
        let n = format!("f{:08}", (400_000.0 + r.next() * 900_000_000.0) as u64);
        push(
            FileKind::Photo,
            format!("{n}.jpg"),
            None,
            2e6 + r.next() * 4e6,
            ItemState::NameLost,
            None,
            45.0 + f64::from(i) * 9.0,
            1400 + i,
        );
    }
    out
}

fn hsl(h: f64, s: f64, l: f64) -> [u8; 3] {
    let h = h.rem_euclid(360.0) / 360.0;
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |t: f64| {
        let t = t.rem_euclid(1.0);
        let v = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    };
    [f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0)]
}

fn mix(a: [u8; 3], b: [u8; 3], t: f64) -> [u8; 3] {
    let m = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// A pretend photo: sky, sun and ground, like the prototype's thumbnails.
pub fn picture(kind: FileKind, seed: u32, max_side: u32) -> (u32, u32, Vec<u8>) {
    let w = max_side.clamp(8, 1200);
    let h = w * 3 / 4;
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    let mut r = Rng::new(seed);
    let (hue, hue2, sx, hz) = {
        let hue = (r.next() * 360.0).floor();
        let hue2 = (hue + 40.0 + r.next() * 90.0) % 360.0;
        (hue, hue2, 0.15 + r.next() * 0.7, 0.42 + r.next() * 0.22)
    };
    let (sky_top, sky_low) = (hsl(hue, 0.45, 0.70), hsl(hue, 0.40, 0.83));
    let (ground_top, ground_low) = (hsl(hue2, 0.32, 0.44), hsl(hue2, 0.36, 0.28));
    let sun = hsl(hue, 0.9, 0.88);
    let (v0, v1) = (hsl(f64::from(seed % 360), 0.25, 0.32), hsl(f64::from((seed * 7) % 360), 0.30, 0.14));
    let sun_r = 0.07 * f64::from(w.max(h));
    for y in 0..h {
        let fy = f64::from(y) / f64::from(h);
        // Colours change by row; only the sun and the video's diagonal need x.
        let row =
            if fy < hz { mix(sky_top, sky_low, fy / hz) } else { mix(ground_top, ground_low, (fy - hz) / (1.0 - hz)) };
        let sun_dy = (fy - (hz - 0.18)) * f64::from(h);
        for x in 0..w {
            let fx = f64::from(x) / f64::from(w);
            let c = if kind == FileKind::Video {
                mix(v0, v1, (fx * 0.4 + fy * 0.9) / 1.3)
            } else if fy < hz && {
                let sun_dx = (fx - sx) * f64::from(w);
                sun_dx * sun_dx + sun_dy * sun_dy < sun_r * sun_r
            } {
                sun
            } else {
                row
            };
            rgba.extend_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    (w, h, rgba)
}

// ------------------------------------------------------------------ session

#[derive(Debug)]
struct Job {
    quick: bool,
    ssd: bool,
    script: Vec<Scripted>,
    /// Indexes into `script`, in the order the items turn up.
    order: Vec<usize>,
    released: usize,
    image: bool,
    image_only: bool,
    /// Elapsed "work" time in seconds (doesn't run while paused).
    t: f64,
    pct: f64,
    phase: Phase,
    paused: bool,
    gone_until: Option<Instant>,
    unplugged_once: bool,
    /// The worn drive, which reads badly partway through.
    old: bool,
    /// Search even if the SSD's free space is already blank.
    anyway: bool,
    trouble_sent: u8,
    blank_sent: bool,
    finished: bool,
    protect_sent: usize,
    estimate: u64,
    /// Carrying on from here (percent), after a pretend restart.
    resume_pct: f64,
    /// When the last checkpoint was sent (percent).
    last_checkpoint: f64,
}

impl Job {
    /// The scripted read problems: two bad spots on the card; on the worn
    /// drive, a few bad areas and then a drive that struggles.
    fn trouble(&mut self, pct: f64) -> Option<ReadTrouble> {
        let t = |bytes, areas, slow, struggling, message| ReadTrouble {
            unreadable_bytes: bytes,
            unreadable_areas: areas,
            slow_reads: slow,
            struggling,
            message,
        };
        let next = match (self.old, self.trouble_sent) {
            (false, 0) if !self.ssd && pct >= 52.0 => t(1024, 2, 0, false, Message::ReadSkipping),
            (true, 0) if pct >= 30.0 => t(12_000_000, 3, 4, false, Message::ReadSkipping),
            (true, 1) if pct >= 60.0 => t(48_000_000, 9, 31, true, Message::ReadStruggling),
            _ => return None,
        };
        self.trouble_sent += 1;
        Some(next)
    }
}

#[derive(Debug)]
struct SaveJob {
    sizes: Vec<u64>,
    into: PathBuf,
    started: Instant,
    /// Seconds per file.
    step: f64,
    sent: usize,
    cancel: bool,
}

/// A pretend repair of a video.
#[derive(Debug)]
struct RepairJob {
    item: ItemId,
    name: String,
    into: PathBuf,
    started: Instant,
    /// `FOUNDLING_DEMO_REPAIR=mismatch`: the reference is from another camera.
    mismatch: bool,
}

#[derive(Debug)]
struct Demo {
    saving: Option<SaveJob>,
    repairing: Option<RepairJob>,
    tx: Sender<Event>,
    privileged: bool,
    speed: f64,
    unplug: bool,
    job: Option<Job>,
    last: Instant,
    /// The demo card is encrypted and its key hasn't been given yet.
    locked: bool,
}

impl Demo {
    fn new(tx: Sender<Event>, privileged: bool, speed: f64, unplug: bool) -> Demo {
        Demo {
            saving: None,
            repairing: None,
            tx,
            privileged,
            speed,
            unplug,
            job: None,
            last: Instant::now(),
            locked: false,
        }
    }

    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
    }

    fn run(mut self, rx: Receiver<Command>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(c) => self.command(c),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.tick();
        }
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::Hello { .. } => self.send(Event::Hello { version: PROTOCOL_VERSION, privileged: self.privileged }),
            Command::ListDrives => {
                let mut all = drives();
                if std::env::var_os("FOUNDLING_DEMO_LAPTOP").is_some_and(|v| v != "0") {
                    all.retain(|d| d.system);
                }
                for d in &all {
                    self.send(Event::Health(health(&d.id)));
                }
                self.send(Event::Drives { drives: all });
                let phones = if std::env::var_os("FOUNDLING_DEMO_PHONE").is_some_and(|v| v != "0") {
                    vec![PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone }]
                } else {
                    vec![]
                };
                self.send(Event::Phones { phones });
            }
            Command::OpenImage { path } => {
                std::thread::sleep(Duration::from_millis(300));
                if path == std::path::Path::new(IMAGE) {
                    self.send(Event::ImageOpened { drive: image_drive() });
                } else if path.is_dir() {
                    self.send(Event::Error { message: Message::FolderNoDiskImages });
                } else {
                    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.send(Event::Error { message: Message::ImageUnsupported { file } });
                }
            }
            Command::CheckHealth { drive } => self.send(Event::Health(health(&drive))),
            Command::ListTargets { .. } => self.send(Event::Targets { targets: targets() }),
            Command::Plan { drive, answers } => match plan(&drive, &answers) {
                Some(p) => {
                    std::thread::sleep(Duration::from_millis(250));
                    self.send(Event::Health(health(&drive)));
                    self.send(Event::Plan(p));
                }
                None => self.send(Event::Error { message: Message::DriveGone }),
            },
            Command::Start(s) => self.start(s, None),
            Command::StartSystem { drive, answers, deep } => self.start(StartScan::system(drive, answers), Some(deep)),
            Command::Pause => {
                if let Some(j) = self.job.as_mut().filter(|j| !j.finished) {
                    j.paused = true;
                    self.send(Event::Paused);
                }
            }
            Command::Resume => {
                if let Some(j) = self.job.as_mut().filter(|j| !j.finished) {
                    j.paused = false;
                    self.send(Event::Resumed);
                }
            }
            Command::Stop => {
                if let Some(j) = &mut self.job
                    && !j.finished
                {
                    j.finished = true;
                    self.send(Event::Phase { phase: Phase::Done });
                    self.send(Event::Finished { stopped_early: true });
                }
            }
            Command::Thumbnail { item, max_side } => {
                let Some(j) = &self.job else { return };
                let Some(s) = j.script.get(item.0 as usize) else { return };
                let pictured = matches!(s.item.kind, FileKind::Photo | FileKind::Video)
                    && s.seed != NO_PICTURE
                    && s.seed != UNPLAYABLE;
                if pictured {
                    let (width, height, rgba) = picture(s.item.kind, s.seed, max_side);
                    let damaged_from_row = (s.item.state == ItemState::MayBeDamaged && s.item.kind == FileKind::Photo)
                        .then(|| height * (55 + s.seed % 25) / 100);
                    self.send(Event::Thumbnail(Thumbnail { item, width, height, rgba, damaged_from_row }));
                }
                if let Some(p) = preview_of(s) {
                    self.send(Event::Preview(p));
                }
            }
            Command::Save { items, into } => self.save(&items, into),
            Command::RepairVideo { item, into, .. } => {
                if self.saving.is_some() || self.repairing.is_some() {
                    self.send(Event::RepairFailed { item, message: Message::AlreadySaving });
                    return;
                }
                let name = self
                    .job
                    .as_ref()
                    .and_then(|j| j.script.get(item.0 as usize))
                    .map_or_else(|| "video.mp4".to_string(), |s| s.item.name.clone());
                let mismatch = std::env::var("FOUNDLING_DEMO_REPAIR").is_ok_and(|v| v == "mismatch");
                self.repairing = Some(RepairJob { item, name, into, started: Instant::now(), mismatch });
            }
            Command::RepairVideoFile { broken, into, .. } => {
                let item = foundling_api::STANDALONE_REPAIR_ITEM;
                if self.saving.is_some() || self.repairing.is_some() {
                    self.send(Event::RepairFailed { item, message: Message::AlreadySaving });
                    return;
                }
                let name = broken
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "video.mp4".to_string());
                let mismatch = std::env::var("FOUNDLING_DEMO_REPAIR").is_ok_and(|v| v == "mismatch");
                self.repairing = Some(RepairJob { item, name, into, started: Instant::now(), mismatch });
            }
            Command::CancelRepair => {
                if let Some(r) = self.repairing.take() {
                    self.send(Event::RepairFailed { item: r.item, message: Message::RepairStopped });
                }
            }
            Command::CancelSave => {
                if let Some(sv) = &mut self.saving {
                    sv.cancel = true;
                }
            }
            Command::Release => {
                self.job = None;
                self.send(Event::Released);
            }
            Command::Eject { drive } => {
                self.job = None;
                self.send(Event::Ejected { drive });
            }
            Command::Unprotect => {
                self.send(Event::Unprotected { restored: 0, failed: 0 });
            }
            Command::Shutdown => {}
            // The demo card isn't encrypted.
            Command::Unlock { volume, key } if self.locked => {
                if crate::unlock::typo(key.expose(), true).is_some() || key.expose().len() < 6 {
                    self.send(Event::UnlockFailed { volume, message: Message::UnlockWrongKey, retry: true });
                } else {
                    self.locked = false;
                    self.send(Event::Unlocked { volume, file_systems: vec!["exFAT".into()] });
                    if let Some(j) = self.job.as_mut() {
                        j.paused = false;
                    }
                }
            }
            Command::SkipUnlock { volume } if self.locked => {
                self.locked = false;
                self.send(Event::LeftLocked { volume, message: Message::StaysLocked });
                if let Some(j) = self.job.as_mut() {
                    j.paused = false;
                }
            }
            Command::Unlock { .. } | Command::SkipUnlock { .. } => {}
        }
    }

    fn start(&mut self, s: StartScan, system: Option<bool>) {
        if self.job.as_ref().is_some_and(|j| !j.finished) {
            self.send(Event::Error { message: Message::AlreadySearching });
            return;
        }
        let ssd = s.drive.0.to_str() == Some(SSD);
        let old = s.drive.0.to_str() == Some(OLD);
        let nas = s.drive.0.to_str() == Some(NAS);
        // The made-up disk image holds the same story as the card.
        if s.drive.0.to_str() != Some(SD)
            && s.drive.0.to_str() != Some(IMAGE)
            && !ssd
            && !old
            && !nas
            && !(system.is_some() && s.drive.0.to_str() == Some(SYSTEM))
        {
            self.send(Event::Error { message: Message::CantOpenDrive });
            return;
        }
        let size = if nas {
            8e12
        } else if ssd || old {
            1e12
        } else {
            64e9
        };
        self.send(Event::Health(health(&s.drive)));
        let mut script = if nas { nas_story() } else { story(ssd) };
        if system.is_some() {
            for file in &mut script {
                if file.seed == 700 {
                    file.item.name = "Tickets.pdf".into();
                    file.item.state = ItemState::Complete;
                    file.item.folder = Some("Downloads".into());
                    file.at = 10.0;
                }
                if file.item.folder.is_some() {
                    let i = match file.item.kind {
                        FileKind::Photo => (file.item.id.0 as usize / 14).min(3),
                        FileKind::Video | FileKind::Document => 0,
                        _ => 1,
                    };
                    let folder = if std::env::var_os("FOUNDLING_DEMO_EMPTY").is_some_and(|v| v != "0") {
                        "Desktop"
                    } else {
                        crate::location::NAMES[i]
                    };
                    file.item.folder = Some(format!("Users/Alex/{folder}"));
                }
            }
        }
        let phase = if system.is_some() { Phase::QuickCheck } else { Phase::Protecting };
        let mut order: Vec<usize> = (0..script.len()).collect();
        order.sort_by(|&a, &b| script[a].at.total_cmp(&script[b].at));
        self.job = Some(Job {
            quick: system == Some(false),
            ssd,
            script,
            order,
            released: 0,
            image: s.image_to.is_some(),
            image_only: s.image_only,
            anyway: s.search_anyway,
            t: 0.0,
            pct: 0.0,
            phase,
            paused: false,
            gone_until: None,
            unplugged_once: false,
            old,
            trouble_sent: 0,
            blank_sent: false,
            finished: false,
            protect_sent: 0,
            estimate: (size / 1e9 * 0.4 * 60.0) as u64,
            resume_pct: s.resume.as_ref().map_or(0.0, |r| (r.done as f64 / 10.0).clamp(0.0, 99.0)),
            last_checkpoint: 0.0,
        });
        if system.is_none() && (s.resume.is_none() || ssd) {
            self.send(Event::Checkpoint(Checkpoint {
                fingerprint: fingerprint(),
                phase: Phase::FileSystem,
                done: 0,
                total: 0,
                spots: vec![],
            }));
        }
        self.last = Instant::now();
        self.send(Event::Phase { phase });
        if system.is_none() {
            self.send(Event::Protection { lines: vec![] });
        }
        if std::env::var_os("FOUNDLING_DEMO_LOCKED").is_some_and(|v| v != "0") {
            self.locked = true;
            if let Some(j) = self.job.as_mut() {
                j.paused = true;
            }
            self.send(Event::Locked(foundling_api::LockedVolume {
                volume: 0,
                scheme: "BitLocker To Go".into(),
                key: foundling_api::KeyKind::RecoveryKey,
                label: Some("EOS_DIGITAL".into()),
                size: 64_000_000_000,
                reason: Message::LockedBitLocker { recovery_key: true, password: true },
            }));
        }
    }

    fn protect_lines(&self, done: usize, _ssd: bool) -> Vec<ProtectLine> {
        let p = self.privileged;
        let admin = |done: Option<Message>| {
            if p { (StepOutcome::Done, done) } else { (StepOutcome::NeedsAdmin, Some(Message::ProtectNeedsAdmin)) }
        };
        let lines = [
            (Message::ProtectTrimBlocked, admin(Some(Message::ProtectUntilUnplugged))),
            (Message::ProtectNoAutomount, admin(None)),
            (Message::ProtectUnmounted, (StepOutcome::Done, None)),
            (Message::ProtectReadOnly, admin(None)),
        ];
        lines.into_iter().take(done).map(|(text, (outcome, note))| ProtectLine { text, outcome, note }).collect()
    }

    fn tick(&mut self) {
        self.tick_save();
        self.tick_repair();
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64() * self.speed;
        self.last = now;
        let unplug = self.unplug;
        let Some(mut job) = self.job.take() else { return };
        if job.finished || job.paused {
            self.job = Some(job);
            return;
        }
        if let Some(until) = job.gone_until {
            if now >= until {
                job.gone_until = None;
                self.send(Event::DriveBack);
            }
            self.job = Some(job);
            return;
        }
        job.t += dt;
        match job.phase {
            Phase::Protecting => {
                let n = ((job.t / 0.6) as usize + 1).min(4);
                if n != job.protect_sent {
                    job.protect_sent = n;
                    self.send(Event::Protection { lines: self.protect_lines(n, job.ssd) });
                }
                if job.t >= 2.6 {
                    job.t = 0.0;
                    job.phase = if job.image { Phase::Copying } else { Phase::QuickCheck };
                    self.send(Event::Phase { phase: job.phase });
                }
            }
            Phase::Copying => {
                let total = 1_000_000_000_000u64;
                let f = (job.t / 4.0).min(1.0);
                self.send(Event::Progress {
                    phase: Phase::Copying,
                    done: (total as f64 * f) as u64,
                    total,
                    eta_secs: Some(((1.0 - f) * 7200.0) as u64),
                });
                if f >= 1.0 {
                    job.t = 0.0;
                    if job.image_only {
                        job.finished = true;
                        job.phase = Phase::Done;
                        self.send(Event::Phase { phase: Phase::Done });
                        self.send(Event::Finished { stopped_early: false });
                    } else {
                        job.phase = Phase::QuickCheck;
                        self.send(Event::Phase { phase: job.phase });
                    }
                }
            }
            Phase::QuickCheck => {
                let f = (job.t / 1.4).min(1.0);
                self.send(Event::Progress {
                    phase: Phase::QuickCheck,
                    done: (512.0 * f) as u64,
                    total: 512,
                    eta_secs: None,
                });
                if f >= 1.0 && !job.blank_sent {
                    job.blank_sent = true;
                    let (pct, mostly) = if job.ssd { (99, true) } else { (31, false) };
                    self.send(Event::BlankCheck { blank_percent: pct, conclusive: true, mostly_blank: mostly });
                    if mostly && !job.anyway {
                        // As the real session does for a self-erasing drive:
                        // end the job, the window explains.
                        job.finished = true;
                        job.phase = Phase::Done;
                        self.send(Event::Phase { phase: Phase::Done });
                        self.send(Event::Finished { stopped_early: false });
                        self.job = Some(job);
                        return;
                    }
                    job.t = 0.0;
                    job.phase = Phase::FileSystem;
                    self.send(Event::Phase { phase: job.phase });
                }
            }
            Phase::FileSystem | Phase::ContentSearch => {
                // Carrying on: what was found before comes back at once.
                job.pct = (job.pct + dt * 4.2).max(job.resume_pct).min(100.0);
                if job.pct - job.last_checkpoint >= 5.0 && job.phase == Phase::ContentSearch {
                    job.last_checkpoint = job.pct;
                    self.send(Event::Checkpoint(Checkpoint {
                        fingerprint: fingerprint(),
                        phase: Phase::ContentSearch,
                        done: (job.pct * 10.0) as u64,
                        total: 1000,
                        spots: vec![],
                    }));
                }
                if !job.quick && job.pct >= 30.0 && job.phase == Phase::FileSystem {
                    job.phase = Phase::ContentSearch;
                    self.send(Event::Phase { phase: job.phase });
                }
                let mut new: Vec<FoundItem> = job.order[job.released..]
                    .iter()
                    .map(|&i| &job.script[i])
                    .take_while(|s| s.at <= job.pct)
                    .map(|s| s.item.clone())
                    .collect();
                job.released += new.len();
                if job.quick {
                    new.retain(|i| i.folder.is_some());
                }
                if !new.is_empty() {
                    self.send(Event::Found { items: new });
                }
                let left = (100.0 - job.pct) / 100.0 * job.estimate as f64;
                self.send(Event::Progress {
                    phase: job.phase,
                    done: (job.pct * 10.0) as u64,
                    total: 1000,
                    eta_secs: Some(left as u64),
                });
                if let Some(t) = job.trouble(job.pct) {
                    self.send(Event::ReadTrouble(t));
                }
                if unplug && !job.ssd && !job.unplugged_once && job.pct >= 45.0 {
                    job.unplugged_once = true;
                    job.gone_until = Some(now + Duration::from_secs(5));
                    self.send(Event::DriveGone);
                }
                if job.pct >= 100.0 {
                    job.finished = true;
                    job.phase = Phase::Done;
                    self.send(Event::Phase { phase: Phase::Done });
                    self.send(Event::Finished { stopped_early: false });
                }
            }
            Phase::Done => {}
        }
        self.job = Some(job);
    }

    /// About six seconds of pretend work, then the result.
    fn tick_repair(&mut self) {
        let Some(r) = self.repairing.take() else { return };
        let secs = r.started.elapsed().as_secs_f64() * self.speed;
        if r.mismatch && secs >= 1.0 {
            self.send(Event::RepairFailed { item: r.item, message: Message::RepairMismatch });
            return;
        }
        if secs < 6.0 {
            self.send(Event::RepairProgress { item: r.item, done: (secs * 1000.0) as u64, total: 6000 });
            self.repairing = Some(r);
            return;
        }
        let folder = r.into.join("Foundling").join(format!("Recovered {}", Date::today().short()));
        let stem = r.name.rsplit_once('.').map_or(r.name.as_str(), |(s, _)| s);
        let file = folder.join(format!("{stem} (repaired).MP4"));
        let result = RepairResult {
            file,
            folder,
            kept_ms: 192_000,
            total_ms: 220_000,
            whole: false,
            silent: false,
            left_out: 0,
        };
        self.send(Event::RepairProgress { item: r.item, done: 6000, total: 6000 });
        self.send(Event::Repaired { item: r.item, result });
    }

    fn save(&mut self, items: &[ItemId], into: PathBuf) {
        let Some(job) = &self.job else {
            // Nothing found yet, so nothing to save.
            self.send(Event::Saved { folder: into, saved: 0, failed: vec![], cancelled: false });
            return;
        };
        let sizes: Vec<u64> =
            items.iter().filter_map(|id| job.script.get(id.0 as usize)).map(|s| s.item.size).collect();
        // About 3 seconds for a typical selection, never slower than 5 files a second.
        let step = (3.0 / sizes.len().max(1) as f64).min(0.2) / self.speed;
        self.saving = Some(SaveJob { sizes, into, started: Instant::now(), step, sent: 0, cancel: false });
    }

    /// Copy (pretend) as many files as the time allows; stop after the
    /// current one when cancelled.
    fn tick_save(&mut self) {
        let Some(mut sv) = self.saving.take() else { return };
        let n = sv.sizes.len();
        let due = ((sv.started.elapsed().as_secs_f64() / sv.step) as usize).min(n);
        let due = if sv.cancel { (sv.sent + 1).min(due.max(sv.sent)) } else { due };
        let total: u64 = sv.sizes.iter().sum();
        if due > sv.sent {
            sv.sent = due;
            self.send(Event::SaveProgress {
                files_done: due as u32,
                files_total: n as u32,
                bytes_done: sv.sizes[..due].iter().sum(),
                bytes_total: total,
            });
        }
        if sv.sent == n || sv.cancel {
            let folder = sv.into.join("Foundling").join(format!("Recovered {}", Date::today().short()));
            self.send(Event::Saved {
                folder,
                saved: sv.sent as u32,
                failed: vec![],
                cancelled: sv.cancel && sv.sent < n,
            });
            return;
        }
        self.saving = Some(sv);
    }
}

/// The plan, made the way the real session makes it (the same words), for
/// what the demo drives are like.
pub(crate) fn plan(drive: &DriveId, a: &Answers) -> Option<PlanSummary> {
    let d = drives().into_iter().chain([image_drive()]).find(|d| &d.id == drive)?;
    let ssd = matches!(d.kind, DriveKind::ExternalSsd | DriveKind::InternalSsd);
    let hdd = matches!(d.kind, DriveKind::ExternalHdd | DriveKind::InternalHdd);
    let health = health(drive);
    let worn = health.level >= HealthLevel::Worn;
    let is_device = d.kind != DriveKind::Image;
    let facts = planner::MediaFacts {
        supports_discard: Some(ssd),
        rotational: (ssd || hdd).then_some(hdd),
        usb: Some(!matches!(d.kind, DriveKind::InternalSsd | DriveKind::InternalHdd)),
        removable: Some(matches!(d.kind, DriveKind::SdCard | DriveKind::UsbStick)),
        system_disk: Some(d.system),
    };
    let p = planner::engine_plan(a, d.kind, &facts);
    let input = planner::PlanInput {
        drive,
        answers: a,
        kind: d.kind,
        size: d.size,
        is_device,
        file_system: d.file_systems.first().cloned(),
        health: is_device.then_some(&health),
    };
    let mut summary = planner::summarize(&input, &p);
    // The steps the pretend search runs through.
    if summary.proceed {
        let mut steps = vec![PlanStep::Protect];
        if ssd || worn {
            steps.push(PlanStep::CopyFirst { recommended: true });
        }
        steps.extend([PlanStep::QuickCheck, PlanStep::FileSystem, PlanStep::ContentSearch]);
        summary.steps = steps;
    }
    summary.estimate_secs = (d.size as f64 / 1e9 * 0.4 * 60.0) as u64;
    Some(summary)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn collect_until(rx: &Receiver<Event>, done: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut out = vec![];
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(e) = rx.recv_timeout(Duration::from_millis(200)) {
                let stop = done(&e);
                out.push(e);
                if stop {
                    break;
                }
            }
        }
        out
    }

    #[test]
    fn the_sd_card_story_runs_to_the_end() {
        // SAFETY of the test: env vars are read once in `connect`.
        let c = connect(true);
        c.commands.send(Command::ListDrives).unwrap();
        let evs = collect_until(&c.events, |e| matches!(e, Event::Drives { .. }));
        assert!(matches!(evs.last(), Some(Event::Drives { drives }) if drives.len() == 8));
        assert!(evs.iter().any(|e| matches!(e, Event::Health(h) if h.level == HealthLevel::Worn)));
        let answers = Answers {
            what: WhatHappened::Deleted,
            when: foundling_api::WhenHappened::ThisWeek,
            used_since: foundling_api::UsedSince::No,
            matters: vec![FileKind::Photo],
        };
        c.commands.send(Command::Plan { drive: DriveId(SD.into()), answers: answers.clone() }).unwrap();
        let evs = collect_until(&c.events, |e| matches!(e, Event::Plan(_)));
        assert!(matches!(evs.last(), Some(Event::Plan(p)) if p.outlook == foundling_api::Outlook::Good && p.proceed));

        let mut demo = Demo::new(std::sync::mpsc::channel().0, true, 1.0, false);
        demo.start(
            StartScan {
                drive: DriveId(SD.into()),
                answers,
                protect: true,
                image_to: None,
                search_anyway: false,
                resume: None,
                include_live: false,
                include_overwritten: false,
                image_only: false,
            },
            None,
        );
        assert!(demo.job.is_some());
    }

    #[test]
    fn the_nas_storage_is_listed_with_its_disks_and_searched() {
        let all = drives();
        let nas = all.iter().find(|d| d.id.0.to_str() == Some(NAS)).unwrap();
        assert_eq!(
            nas.group,
            Some(DriveGroup::Assembled { storage: Storage::Nas, level: Some(5), found: 2, of: 3, stale: 0 })
        );
        let members = all.iter().filter(|d| matches!(d.group, Some(DriveGroup::Member { .. }))).count();
        assert_eq!(members, 2);
        let s = nas_story();
        assert!(s.iter().any(|x| x.item.folder.as_deref() == Some("photo/2019/Holiday in Cornwall")));
        assert!(s.iter().any(|x| x.item.folder.is_none()));
        assert!(s.windows(2).all(|w| w[0].item.id.0 + 1 == w[1].item.id.0));
        let answers = Answers {
            what: WhatHappened::Deleted,
            when: WhenHappened::ThisWeek,
            used_since: UsedSince::No,
            matters: vec![],
        };
        assert!(plan(&DriveId(NAS.into()), &answers).is_some_and(|p| p.proceed));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut demo = Demo::new(tx, true, 1.0, false);
        demo.start(
            StartScan {
                drive: DriveId(NAS.into()),
                answers,
                protect: true,
                image_to: None,
                search_anyway: false,
                resume: None,
                include_live: false,
                include_overwritten: false,
                image_only: false,
            },
            None,
        );
        assert_eq!(demo.job.as_ref().map(|j| j.script.len()), Some(s.len()));
        assert!(!rx.try_iter().any(|e| matches!(e, Event::Error { .. })));
    }

    #[test]
    fn story_has_both_named_and_carved_items() {
        let s = story(false);
        assert_eq!(s.len(), 80);
        assert!(s.iter().any(|s| s.item.folder.is_none()));
        assert!(s.iter().any(|s| s.item.tiny));
        assert!(s.windows(2).all(|w| w[0].item.id.0 + 1 == w[1].item.id.0));
        assert_eq!(story(true).len(), 3);
        // One video won't play as it is, and the tour opens it.
        let repairable: Vec<&Scripted> = s.iter().filter(|x| x.item.repairable).collect();
        assert_eq!(repairable.len(), 1);
        assert_eq!(repairable[0].item.id, ItemId(REPAIRABLE_ITEM as u32));
    }

    #[test]
    fn pictures_have_the_right_shape() {
        let (w, h, rgba) = picture(FileKind::Photo, 7, 256);
        assert_eq!((w, h), (256, 192));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert_eq!(hsl(0.0, 1.0, 0.5), [255, 0, 0]);
    }
}
