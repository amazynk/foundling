//! From the "What happened?" answers to a plan the window can show.

use foundling_api as api;
use foundling_api::{
    Answers, DriveHealth, DriveId, DriveKind, FileKind, HealthLevel, Message, Outlook, PlanStep, PlanSummary,
    WhatHappened, WhenHappened,
};
pub use foundling_engine::triage::MediaFacts;
use foundling_engine::triage::{self, Answer, Carving, FormatKind, Happened, Media, Plan, Situation, UsedSince};

/// The planner's media kind for a drive kind.
pub fn media_for(kind: DriveKind) -> Media {
    match kind {
        DriveKind::SdCard => Media::MemoryCard,
        DriveKind::UsbStick => Media::UsbStick,
        DriveKind::ExternalSsd => Media::ExternalSsd,
        DriveKind::ExternalHdd => Media::ExternalHdd,
        DriveKind::InternalSsd => Media::InternalSsd,
        DriveKind::InternalHdd => Media::InternalHdd,
        DriveKind::Image | DriveKind::Unknown => Media::Unknown,
    }
}

/// The planner's situation for these answers.
///
/// Whether the drive was used afterwards matters most. When the person
/// isn't sure, how long ago it happened stands in for it.
pub fn situation(a: &Answers, kind: DriveKind) -> Situation {
    let mut s = Situation::default();
    s.answer(Answer::Media(media_for(kind)));
    let used = match (a.used_since, a.when) {
        (api::UsedSince::No, _) => UsedSince::No,
        (api::UsedSince::ALittle, _) => UsedSince::ALittle,
        (api::UsedSince::ALot, _) => UsedSince::ALot,
        // Not sure: the longer ago, the likelier new files landed on top.
        (api::UsedSince::NotSure, WhenHappened::Today) => UsedSince::No,
        (api::UsedSince::NotSure, WhenHappened::ThisWeek) => UsedSince::Unknown,
        (api::UsedSince::NotSure, WhenHappened::ThisMonth) => UsedSince::ALittle,
        (api::UsedSince::NotSure, WhenHappened::LongerAgo) => UsedSince::ALot,
    };
    match a.what {
        WhatHappened::Deleted => {
            s.answer(Answer::Happened(Happened::Deleted));
            s.answer(Answer::UsedSince(used));
        }
        WhatHappened::Formatted => {
            s.answer(Answer::Happened(Happened::Formatted));
            s.answer(Answer::FormatKind(FormatKind::Unknown));
            s.answer(Answer::UsedSince(used));
        }
        WhatHappened::WontOpen => s.answer(Answer::Happened(Happened::AsksToFormat)),
        WhatHappened::NotSure => s.answer(Answer::Happened(Happened::Unknown)),
    }
    s
}

pub fn engine_plan(a: &Answers, kind: DriveKind, facts: &MediaFacts) -> Plan {
    triage::plan(&situation(a, kind), facts)
}

/// Whether to search by content: when the plan asks for it, or when there's
/// no file system to read at all.
pub fn carving(p: &Plan, file_system_found: bool) -> bool {
    p.carving >= Carving::Recommended || !file_system_found
}

/// Whether live (not deleted) files should be listed too: when the drive
/// won't open, the files people want are the ones still "there".
pub fn include_live(a: &Answers) -> bool {
    a.what == WhatHappened::WontOpen
}

/// "photos", "photos and videos", or "files".
pub fn things(matters: &[FileKind]) -> String {
    foundling_api::english_things(matters)
}

/// Reading speed for estimates, in bytes per second.
pub fn speed(kind: DriveKind) -> u64 {
    match kind {
        DriveKind::SdCard | DriveKind::UsbStick => 40_000_000,
        _ => 150_000_000,
    }
}

/// Rough seconds for the whole job.
pub fn estimate_secs(size: u64, kind: DriveKind, copy: bool, file_system: bool, carve: bool) -> u64 {
    let pass = size / speed(kind).max(1);
    let mut secs = 5;
    if copy {
        secs += pass;
    }
    if file_system {
        // The tree is quick; the search for lost folders reads free space.
        secs += pass / 4;
    }
    if carve {
        secs += pass;
    }
    secs
}

#[derive(Debug)]
pub struct PlanInput<'a> {
    pub drive: &'a DriveId,
    pub answers: &'a Answers,
    pub kind: DriveKind,
    pub size: u64,
    pub is_device: bool,
    pub file_system: Option<String>,
    /// What the drive says about its own health, if known.
    pub health: Option<&'a DriveHealth>,
}

pub fn summarize(i: &PlanInput<'_>, p: &Plan) -> PlanSummary {
    let carve = carving(p, i.file_system.is_some());
    let what = i.answers.matters.clone();
    let worn = i.health.filter(|h| h.level >= HealthLevel::Worn);
    let failing = worn.is_some_and(|h| h.level == HealthLevel::Failing);
    let outlook = match (p.outlook, failing) {
        (triage::Outlook::Good, false) => Outlook::Good,
        (triage::Outlook::Good, true) | (triage::Outlook::Fair, false) => Outlook::Fair,
        _ => Outlook::Poor,
    };
    // A worn or failing drive should be read once: copy it first.
    let image_first = p.image_first || worn.is_some();
    let mut advice = p.advice.clone();
    if let Some(h) = worn {
        advice.insert(
            0,
            Message::HeadlineAndAdvice {
                headline: Box::new(h.headline.clone()),
                advice: h.advice.clone().map(Box::new),
            },
        );
    }
    let headline = if !p.proceed {
        Message::PlanDontSearch
    } else {
        match outlook {
            Outlook::Good => Message::PlanGoodChance { things: what },
            Outlook::Fair => Message::PlanFairChance { things: what },
            Outlook::Poor => Message::PlanLowChance,
        }
    };
    let mut explanation = vec![p.summary.clone()];
    if p.proceed && i.file_system.is_none() {
        explanation.push(Message::NoFileSystem);
    }
    let explanation = Message::sentences(explanation);
    let mut steps = Vec::new();
    if p.proceed {
        if i.is_device {
            steps.push(PlanStep::Protect);
            steps.push(PlanStep::CopyFirst { recommended: image_first });
        }
        steps.push(PlanStep::QuickCheck);
        if i.file_system.is_some() {
            steps.push(PlanStep::FileSystem);
        }
        if carve {
            steps.push(PlanStep::ContentSearch);
        }
    }
    let copy = i.is_device && image_first;
    PlanSummary {
        drive: i.drive.clone(),
        outlook,
        headline,
        explanation,
        advice,
        steps,
        file_system: i.file_system.clone(),
        proceed: p.proceed,
        estimate_secs: estimate_secs(i.size, i.kind, copy, i.file_system.is_some(), carve),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(what: WhatHappened, when: WhenHappened) -> Answers {
        Answers {
            what,
            when,
            matters: vec![FileKind::Photo, FileKind::Video],
            used_since: foundling_api::UsedSince::NotSure,
        }
    }

    #[test]
    fn fresh_deletion_from_a_card_is_good_and_needs_no_content_search() {
        let a = answers(WhatHappened::Deleted, WhenHappened::Today);
        let p = engine_plan(&a, DriveKind::SdCard, &MediaFacts::default());
        let input = PlanInput {
            drive: &DriveId("/dev/sdx".into()),
            answers: &a,
            kind: DriveKind::SdCard,
            size: 64_000_000_000,
            is_device: true,
            file_system: Some("exFAT".into()),
            health: None,
        };
        let s = summarize(&input, &p);
        assert_eq!(s.outlook, Outlook::Good);
        assert_eq!(s.headline.to_string(), "A good chance of getting your photos and videos back");
        assert!(s.proceed);
        assert_eq!(
            s.steps,
            [PlanStep::Protect, PlanStep::CopyFirst { recommended: false }, PlanStep::QuickCheck, PlanStep::FileSystem]
        );
        // 64 GB at 40 MB/s is 1600 s per pass; a quarter of that for the file system.
        assert_eq!(s.estimate_secs, 5 + 400);
    }

    #[test]
    fn reused_after_format_searches_by_content() {
        let a = answers(WhatHappened::Formatted, WhenHappened::LongerAgo);
        let p = engine_plan(&a, DriveKind::SdCard, &MediaFacts::default());
        assert!(carving(&p, true));
        assert_eq!(p.carving, Carving::Required);
    }

    #[test]
    fn no_file_system_means_content_search() {
        let a = answers(WhatHappened::Deleted, WhenHappened::Today);
        let p = engine_plan(&a, DriveKind::Image, &MediaFacts::default());
        let input = PlanInput {
            drive: &DriveId("card.img".into()),
            answers: &a,
            kind: DriveKind::Image,
            size: 1 << 30,
            is_device: false,
            file_system: None,
            health: None,
        };
        let s = summarize(&input, &p);
        assert_eq!(s.steps, [PlanStep::QuickCheck, PlanStep::ContentSearch]);
        assert!(s.explanation.to_string().contains("by their content"));
    }

    #[test]
    fn startup_drive_does_not_proceed() {
        let a = answers(WhatHappened::Deleted, WhenHappened::Today);
        let facts = MediaFacts { system_disk: Some(true), ..MediaFacts::default() };
        let p = engine_plan(&a, DriveKind::InternalSsd, &facts);
        let input = PlanInput {
            drive: &DriveId("/dev/nvme0n1".into()),
            answers: &a,
            kind: DriveKind::InternalSsd,
            size: 1 << 40,
            is_device: true,
            file_system: None,
            health: None,
        };
        let s = summarize(&input, &p);
        assert!(!s.proceed);
        assert!(s.steps.is_empty());
        assert_eq!(s.outlook, Outlook::Poor);
    }

    #[test]
    fn wording() {
        assert_eq!(things(&[]), "files");
        assert_eq!(things(&[FileKind::Photo, FileKind::Video, FileKind::Document]), "photos, videos and documents");
    }

    #[test]
    fn failing_drive_recommends_copying_first() {
        let a = answers(WhatHappened::Deleted, WhenHappened::Today);
        let p = engine_plan(&a, DriveKind::ExternalHdd, &MediaFacts::default());
        let drive = DriveId("/dev/sdx".into());
        let health = DriveHealth {
            drive: drive.clone(),
            level: HealthLevel::Failing,
            headline: Message::HealthFailing,
            details: vec![Message::PendingAreas { n: 12 }],
            advice: Some(Message::HealthFailingAdvice),
        };
        let mut input = PlanInput {
            drive: &drive,
            answers: &a,
            kind: DriveKind::ExternalHdd,
            size: 1 << 40,
            is_device: true,
            file_system: Some("exFAT".into()),
            health: None,
        };
        let before = summarize(&input, &p);
        input.health = Some(&health);
        let s = summarize(&input, &p);
        assert!(s.steps.contains(&PlanStep::CopyFirst { recommended: true }));
        assert!(s.advice[0].to_string().starts_with("This drive reports that it is failing. Copy it first,"));
        assert!(s.outlook as u8 > before.outlook as u8 || s.outlook == Outlook::Poor);
    }
}
