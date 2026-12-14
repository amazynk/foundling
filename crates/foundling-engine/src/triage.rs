//! Intake: ask what happened *before* scanning, and plan the recovery.
//!
//! Each situation calls for a different strategy:
//! - A file deleted from a card that wasn't used afterwards is fully
//!   described by the filesystem.
//! - A card quick-formatted and then reused needs carving, because the
//!   records naming the files are gone.
//! - A clicking drive must not be scanned at all.
//!
//! Asking first lets Foundling pick the right scans and set honest
//! expectations up front.
//!
//! The question flow lives here, not in a front end, so the CLI and the GUI
//! ask the same questions in the same words:
//!
//! ```
//! use foundling_engine::triage::{Situation, MediaFacts, plan};
//! let mut s = Situation::default();
//! while let Some(q) = s.next_question() {
//!     // A front end shows q.prompt and q.options and gets a choice back.
//!     let (answer, _label) = q.options.last().cloned().unwrap();
//!     s.answer(answer);
//! }
//! let p = plan(&s, &MediaFacts::default());
//! assert!(p.proceed);
//! ```

use foundling_api::Message as M;
use serde::Serialize;

use crate::DiscoverOptions;
use crate::ScanOptions;

/// What kind of storage this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Media {
    MemoryCard,
    UsbStick,
    ExternalHdd,
    ExternalSsd,
    InternalHdd,
    InternalSsd,
    /// A phone's built-in storage, as opposed to its SD card.
    PhoneInternal,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Happened {
    /// Files were deleted, or the Trash / Recycle Bin was emptied.
    Deleted,
    /// The card or drive was formatted (by a camera, phone or computer).
    Formatted,
    /// The computer wants to format it, calls it RAW or unreadable, or it
    /// suddenly looks empty.
    AsksToFormat,
    /// The drive isn't detected, makes noises, or is very slow.
    NotWorking,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Symptom {
    NotDetected,
    /// Clicking, grinding, beeping, repeated spin-up.
    Noises,
    SlowOrErrors,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatKind {
    /// Took seconds: the usual quick format, and what cameras do.
    Quick,
    /// Took minutes or hours: a full format or "low-level format", which
    /// usually overwrites everything.
    Full,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsedSince {
    No,
    ALittle,
    ALot,
    Unknown,
}

/// What the user has told us so far.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Situation {
    pub media: Option<Media>,
    pub happened: Option<Happened>,
    pub symptom: Option<Symptom>,
    pub format_kind: Option<FormatKind>,
    pub used_since: Option<UsedSince>,
}

/// One answer to one question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Answer {
    Media(Media),
    Happened(Happened),
    Symptom(Symptom),
    FormatKind(FormatKind),
    UsedSince(UsedSince),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionId {
    Media,
    Happened,
    Symptom,
    FormatKind,
    UsedSince,
}

/// A question for a front end to show. The last option is always the
/// "not sure" answer, so a beginner is never stuck.
#[derive(Debug, Clone, Serialize)]
pub struct Question {
    pub id: QuestionId,
    pub prompt: &'static str,
    pub help: Option<&'static str>,
    pub options: Vec<(Answer, &'static str)>,
}

impl Situation {
    /// The next question to ask, or `None` when there's enough to plan.
    pub fn next_question(&self) -> Option<Question> {
        use Answer as A;
        if self.media.is_none() {
            return Some(Question {
                id: QuestionId::Media,
                prompt: "What are we recovering from?",
                help: None,
                options: vec![
                    (A::Media(Media::MemoryCard), "A memory card (camera, phone, drone…)"),
                    (A::Media(Media::UsbStick), "A USB stick"),
                    (A::Media(Media::ExternalHdd), "An external hard drive"),
                    (A::Media(Media::ExternalSsd), "An external SSD"),
                    (A::Media(Media::InternalHdd), "A computer's internal hard drive"),
                    (A::Media(Media::InternalSsd), "A computer's internal SSD"),
                    (A::Media(Media::PhoneInternal), "A phone's built-in storage"),
                    (A::Media(Media::Unknown), "I'm not sure"),
                ],
            });
        }
        if self.media == Some(Media::PhoneInternal) {
            return None;
        }
        let Some(happened) = self.happened else {
            return Some(Question {
                id: QuestionId::Happened,
                prompt: "What happened?",
                help: None,
                options: vec![
                    (A::Happened(Happened::Deleted), "I deleted files, or emptied the Trash / Recycle Bin"),
                    (A::Happened(Happened::Formatted), "It was formatted (by me, a camera or a computer)"),
                    (
                        A::Happened(Happened::AsksToFormat),
                        "The computer wants to format it, says it's unreadable or RAW, or it suddenly looks empty",
                    ),
                    (A::Happened(Happened::NotWorking), "It isn't detected, makes noises, or is very slow"),
                    (A::Happened(Happened::Unknown), "I'm not sure"),
                ],
            });
        };
        match happened {
            Happened::NotWorking if self.symptom.is_none() => Some(Question {
                id: QuestionId::Symptom,
                prompt: "What does it do?",
                help: None,
                options: vec![
                    (A::Symptom(Symptom::Noises), "It clicks, grinds, beeps or keeps spinning up and down"),
                    (A::Symptom(Symptom::NotDetected), "The computer doesn't see it at all"),
                    (A::Symptom(Symptom::SlowOrErrors), "It shows up, but is very slow or gives read errors"),
                    (A::Symptom(Symptom::Unknown), "I'm not sure"),
                ],
            }),
            Happened::Formatted if self.format_kind.is_none() => Some(Question {
                id: QuestionId::FormatKind,
                prompt: "How long did the format take?",
                help: Some("Cameras and the usual computer format take seconds. A full format takes minutes or hours."),
                options: vec![
                    (A::FormatKind(FormatKind::Quick), "A few seconds"),
                    (A::FormatKind(FormatKind::Full), "Minutes or longer (a full or low-level format)"),
                    (A::FormatKind(FormatKind::Unknown), "I don't know"),
                ],
            }),
            Happened::Deleted | Happened::Formatted if self.used_since.is_none() => Some(Question {
                id: QuestionId::UsedSince,
                prompt: if happened == Happened::Deleted {
                    "Has anything been saved to it since the files were deleted?"
                } else {
                    "Has it been used since it was formatted (new photos, new files)?"
                },
                help: Some(
                    "New files can land exactly where the lost ones were. That's why it's best to stop using it now.",
                ),
                options: vec![
                    (A::UsedSince(UsedSince::No), "No, nothing new"),
                    (A::UsedSince(UsedSince::ALittle), "A few new files or photos"),
                    (A::UsedSince(UsedSince::ALot), "Yes, quite a lot"),
                    (A::UsedSince(UsedSince::Unknown), "I'm not sure"),
                ],
            }),
            _ => None,
        }
    }

    pub fn answer(&mut self, a: Answer) {
        match a {
            Answer::Media(m) => self.media = Some(m),
            Answer::Happened(h) => self.happened = Some(h),
            Answer::Symptom(s) => self.symptom = Some(s),
            Answer::FormatKind(f) => self.format_kind = Some(f),
            Answer::UsedSince(u) => self.used_since = Some(u),
        }
    }
}

/// What the OS reports about a device. All fields are optional, because an
/// image file has none of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MediaFacts {
    /// The device advertises TRIM/discard.
    pub supports_discard: Option<bool>,
    pub rotational: Option<bool>,
    pub usb: Option<bool>,
    pub removable: Option<bool>,
    /// The computer is running from this drive.
    pub system_disk: Option<bool>,
}

impl MediaFacts {
    /// A best guess at the media kind, so we don't ask what we already know.
    pub fn guess_media(&self) -> Option<Media> {
        match (self.usb, self.rotational, self.removable) {
            (Some(true), Some(true), _) => Some(Media::ExternalHdd),
            // Removable USB flash: a stick or a card in a reader. Either way
            // it behaves the same for recovery.
            (Some(true), _, Some(true)) => Some(Media::UsbStick),
            (Some(true), Some(false), _) => Some(Media::ExternalSsd),
            (Some(false), Some(true), _) => Some(Media::InternalHdd),
            (Some(false), Some(false), _) => Some(Media::InternalSsd),
            _ => None,
        }
    }
}

/// How hopeful to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outlook {
    Good,
    Fair,
    Poor,
    /// Don't scan: it could make things worse, or software can't help.
    StopAndGetHelp,
}

/// Whether a carving pass (finding files by their content, without names)
/// is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Carving {
    /// The filesystem should know about everything that's left.
    NotNeeded,
    /// Run it after the filesystem scan to catch what it missed.
    Recommended,
    /// The records naming the files are likely gone, so carving is the main tool.
    Required,
}

/// The recovery plan for a situation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub outlook: Outlook,
    /// One sentence for the top of the screen.
    pub summary: M,
    /// Plain-language advice, most important first.
    pub advice: Vec<M>,
    /// Whether scanning should go ahead at all.
    pub proceed: bool,
    /// Copy the device to an image first and scan the copy: for a failing
    /// drive (each read stresses it) and for an SSD (once copied, nothing
    /// can TRIM it).
    pub image_first: bool,
    pub carving: Carving,
    #[serde(skip)]
    pub discover: DiscoverOptions,
    #[serde(skip)]
    pub scan: ScanOptions,
}

/// Turn a situation (plus anything the OS knows) into a plan.
pub fn plan(s: &Situation, facts: &MediaFacts) -> Plan {
    let media = s.media.or_else(|| facts.guess_media()).unwrap_or(Media::Unknown);
    let mut p = Plan {
        outlook: Outlook::Good,
        summary: M::LookEverywhere,
        advice: Vec::new(),
        proceed: true,
        image_first: false,
        carving: Carving::NotNeeded,
        discover: DiscoverOptions { deep: false },
        scan: ScanOptions { orphan_scan: true },
    };
    let worse = |p: &mut Plan, o: Outlook| p.outlook = p.outlook.max(o);
    let need_carving = |p: &mut Plan, c: Carving| p.carving = p.carving.max(c);

    if media == Media::PhoneInternal {
        p.outlook = Outlook::StopAndGetHelp;
        p.proceed = false;
        p.summary = M::PhoneStorage;
        p.advice = vec![M::PhoneEncrypted, M::PhoneCheckRecentlyDeleted, M::PhoneTakeCardOut];
        return p;
    }

    match s.happened.unwrap_or(Happened::Unknown) {
        Happened::NotWorking => match s.symptom {
            Some(Symptom::Noises) => {
                p.outlook = Outlook::StopAndGetHelp;
                p.proceed = false;
                p.summary = M::NoisesTurnOff;
                p.advice = vec![M::NoisesEveryMinute, M::NoisesLab, M::NoisesBeepCable];
                return p;
            }
            Some(Symptom::NotDetected) => {
                p.outlook = Outlook::StopAndGetHelp;
                p.proceed = false;
                p.summary = M::NotDetected;
                p.advice = vec![M::NotDetectedTryPort, M::NotDetectedLab];
                return p;
            }
            _ => {
                worse(&mut p, Outlook::Fair);
                p.image_first = true;
                p.summary = M::Struggling;
                p.advice.push(M::StrugglingImageFirst);
                need_carving(&mut p, Carving::Recommended);
            }
        },
        Happened::Deleted => match s.used_since.unwrap_or(UsedSince::Unknown) {
            UsedSince::No => {
                p.summary = M::DeletedUnused;
            }
            UsedSince::ALittle | UsedSince::Unknown => {
                worse(&mut p, Outlook::Fair);
                p.summary = M::DeletedUsedALittle;
                need_carving(&mut p, Carving::Recommended);
            }
            UsedSince::ALot => {
                worse(&mut p, Outlook::Poor);
                p.summary = M::DeletedUsedALot;
                need_carving(&mut p, Carving::Recommended);
            }
        },
        Happened::Formatted => {
            match (s.format_kind.unwrap_or(FormatKind::Unknown), s.used_since.unwrap_or(UsedSince::Unknown)) {
                (FormatKind::Full, _) => {
                    worse(&mut p, Outlook::Poor);
                    p.summary = M::FullFormat;
                    p.advice.push(M::FullFormatZeros);
                    need_carving(&mut p, Carving::Required);
                }
                (_, UsedSince::No) => {
                    p.summary = M::QuickFormatUnused;
                    p.advice.push(M::QuickFormatNames);
                    need_carving(&mut p, Carving::Recommended);
                }
                (_, used) => {
                    worse(&mut p, if used == UsedSince::ALot { Outlook::Poor } else { Outlook::Fair });
                    p.summary = M::FormatThenUsed;
                    need_carving(&mut p, Carving::Required);
                }
            }
        }
        Happened::AsksToFormat => {
            worse(&mut p, Outlook::Fair);
            p.summary = M::IndexDamaged;
            p.advice.insert(0, M::DontFormat);
            p.discover.deep = true;
            need_carving(&mut p, Carving::Recommended);
        }
        Happened::Unknown => {
            worse(&mut p, Outlook::Fair);
            p.summary = M::LookEverywhere;
            p.discover.deep = true;
            need_carving(&mut p, Carving::Recommended);
        }
    }

    // TRIM: on an internal SSD the controller erases deleted data on its own,
    // usually within minutes. The questions can't change that; set
    // expectations now.
    let trims = match media {
        Media::InternalSsd => facts.supports_discard != Some(false),
        Media::ExternalSsd => facts.supports_discard == Some(true),
        _ => false,
    };
    if trims && matches!(s.happened, Some(Happened::Deleted | Happened::Formatted)) {
        worse(&mut p, Outlook::Poor);
        // This replaces the explanation: "Good chances: deleted files usually
        // stay intact…" would contradict the low-chance headline.
        p.summary = M::SsdTrim;
    }
    if facts.system_disk == Some(true) && p.proceed {
        p.proceed = false;
        worse(&mut p, Outlook::Poor);
        p.summary = M::SystemDrive;
        p.advice.insert(0, M::ShutDownNow);
    }

    // Whatever TRIM hasn't erased yet, the computer can still erase while
    // Foundling works. A copy can't be trimmed.
    let ssd = matches!(media, Media::InternalSsd | Media::ExternalSsd) && facts.supports_discard != Some(false);
    if ssd && p.proceed {
        p.image_first = true;
        p.advice.push(M::SsdCopyFirst);
    }

    if p.proceed {
        let place = if matches!(media, Media::InternalHdd | Media::InternalSsd) {
            M::RecoverToOtherDriveInternal
        } else {
            M::RecoverToOtherDrive
        };
        p.advice.push(place);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(answers: &[Answer]) -> (Situation, Plan) {
        let mut s = Situation::default();
        for &a in answers {
            s.answer(a);
        }
        let p = plan(&s, &MediaFacts::default());
        (s, p)
    }

    #[test]
    fn deleted_from_unused_card_needs_no_carving() {
        let (s, p) = run(&[
            Answer::Media(Media::MemoryCard),
            Answer::Happened(Happened::Deleted),
            Answer::UsedSince(UsedSince::No),
        ]);
        assert!(s.next_question().is_none());
        assert_eq!(p.outlook, Outlook::Good);
        assert_eq!(p.carving, Carving::NotNeeded);
        assert!(p.proceed);
    }

    #[test]
    fn reused_after_quick_format_requires_carving() {
        let (_, p) = run(&[
            Answer::Media(Media::MemoryCard),
            Answer::Happened(Happened::Formatted),
            Answer::FormatKind(FormatKind::Quick),
            Answer::UsedSince(UsedSince::ALittle),
        ]);
        assert_eq!(p.carving, Carving::Required);
        assert!(p.scan.orphan_scan);
    }

    #[test]
    fn noises_stop_everything() {
        let (_, p) = run(&[
            Answer::Media(Media::ExternalHdd),
            Answer::Happened(Happened::NotWorking),
            Answer::Symptom(Symptom::Noises),
        ]);
        assert_eq!(p.outlook, Outlook::StopAndGetHelp);
        assert!(!p.proceed);
    }

    #[test]
    fn internal_ssd_deletion_is_poor_because_of_trim() {
        let (_, p) = run(&[
            Answer::Media(Media::InternalSsd),
            Answer::Happened(Happened::Deleted),
            Answer::UsedSince(UsedSince::No),
        ]);
        assert_eq!(p.outlook, Outlook::Poor);
        assert_eq!(p.summary, M::SsdTrim);
        assert!(!p.advice.contains(&M::SsdTrim));
    }

    #[test]
    fn asks_to_format_searches_deep() {
        let (_, p) = run(&[Answer::Media(Media::UsbStick), Answer::Happened(Happened::AsksToFormat)]);
        assert!(p.discover.deep);
        assert!(p.advice[0].to_string().contains("Format"));
    }

    #[test]
    fn question_flow_asks_only_relevant_follow_ups() {
        let mut s = Situation::default();
        let mut asked = Vec::new();
        let script = [
            Answer::Media(Media::UsbStick),
            Answer::Happened(Happened::Formatted),
            Answer::FormatKind(FormatKind::Quick),
            Answer::UsedSince(UsedSince::No),
        ];
        let mut it = script.iter();
        while let Some(q) = s.next_question() {
            asked.push(q.id);
            assert!(q.options.len() >= 2);
            s.answer(*it.next().unwrap_or(&Answer::UsedSince(UsedSince::Unknown)));
        }
        assert_eq!(asked, [QuestionId::Media, QuestionId::Happened, QuestionId::FormatKind, QuestionId::UsedSince]);
    }

    #[test]
    fn device_facts_skip_the_media_question() {
        let facts = MediaFacts {
            usb: Some(true),
            removable: Some(true),
            rotational: Some(false),
            supports_discard: None,
            system_disk: None,
        };
        assert_eq!(facts.guess_media(), Some(Media::UsbStick));
    }

    #[test]
    fn ssd_is_copied_first() {
        let (_, p) = run(&[
            Answer::Media(Media::ExternalSsd),
            Answer::Happened(Happened::Deleted),
            Answer::UsedSince(UsedSince::No),
        ]);
        assert!(p.image_first);
        assert!(p.advice.iter().any(|a| a.to_string().contains("Copy it first")));
        // A memory card isn't: few readers pass TRIM through.
        let (_, p) = run(&[
            Answer::Media(Media::MemoryCard),
            Answer::Happened(Happened::Deleted),
            Answer::UsedSince(UsedSince::No),
        ]);
        assert!(!p.image_first);
    }

    #[test]
    fn startup_drive_stops_with_shutdown_advice() {
        let mut s = Situation::default();
        for a in
            [Answer::Media(Media::InternalHdd), Answer::Happened(Happened::Deleted), Answer::UsedSince(UsedSince::No)]
        {
            s.answer(a);
        }
        let p = plan(&s, &MediaFacts { system_disk: Some(true), ..MediaFacts::default() });
        assert!(!p.proceed);
        assert!(p.advice[0].to_string().starts_with("Shut the computer down"));
    }

    #[test]
    fn every_question_ends_with_unknown_option() {
        let branches: &[&[Answer]] = &[
            &[],
            &[Answer::Media(Media::UsbStick)],
            &[Answer::Media(Media::UsbStick), Answer::Happened(Happened::NotWorking)],
            &[Answer::Media(Media::UsbStick), Answer::Happened(Happened::Formatted)],
            &[Answer::Media(Media::UsbStick), Answer::Happened(Happened::Deleted)],
        ];
        for answers in branches {
            let mut s = Situation::default();
            for &a in *answers {
                s.answer(a);
            }
            let q = s.next_question().expect("expected question");
            let last = q.options.last().expect("at least one option").0;
            assert!(
                matches!(
                    last,
                    Answer::Media(Media::Unknown)
                        | Answer::Happened(Happened::Unknown)
                        | Answer::Symptom(Symptom::Unknown)
                        | Answer::FormatKind(FormatKind::Unknown)
                        | Answer::UsedSince(UsedSince::Unknown)
                ),
                "question {:?} does not end with Unknown: {:?}",
                q.id,
                q.options
            );
        }
    }
}
