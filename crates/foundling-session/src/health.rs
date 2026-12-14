//! A drive's health, in the words the window shows.

use foundling_api::{DriveHealth, DriveId, DriveKind, HealthLevel, Message};
use foundling_sys::health::{self, Issue, Unavailable, Verdict};

/// Ask the drive how it is. Slow-ish (it runs smartctl): call it off the
/// command thread.
pub fn check(drive: &DriveId, kind: DriveKind) -> DriveHealth {
    let t = std::time::Instant::now();
    let said = health::read(&drive.0);
    let ms = t.elapsed().as_millis();
    match &said {
        Ok(r) => log::info!(
            "health of {:?} (smartctl {}, {ms} ms): verdict {:?}, {r:?}",
            drive.0,
            health::smartctl_name(&drive.0),
            r.verdict()
        ),
        Err(why) => log::info!(
            "health of {:?} ({kind:?}) unknown after {ms} ms: {why:?} ({})",
            drive.0,
            match why {
                Unavailable::NoTool => "smartctl isn't installed or couldn't be started",
                Unavailable::NeedsAdmin => "smartctl needs administrator rights",
                Unavailable::NotSupported =>
                    "the drive or its adapter has no health report, or smartctl's output was unusable",
            }
        ),
    }
    let h = describe(drive, kind, said.map(|r| r.findings()));
    log::info!(
        "health of {:?}: {:?}: {}; details {:?}",
        drive.0,
        h.level,
        h.headline,
        h.details.iter().map(Message::english).collect::<Vec<_>>()
    );
    h
}

/// One finding, for the person.
pub fn issue_message(i: Issue) -> Message {
    match i {
        Issue::CheckFailed => Message::SmartCheckFailed,
        Issue::Pending(n) => Message::PendingAreas { n },
        Issue::Uncorrectable(n) => Message::UnreadableAreas { n },
        Issue::MediaErrors(n) => Message::MemoryErrors { n },
        Issue::Degraded => Message::ReliabilityDegraded,
        Issue::ReadOnly => Message::SwitchedToReadOnly,
        Issue::TooHot => Message::TooHot,
        Issue::ReportedUncorrect(n) => Message::UncorrectedErrors { n },
        Issue::Reallocated(n) => Message::ReplacedAreas { n },
        Issue::SpareLow => Message::SpareAlmostGone,
        Issue::LifeUsed(percent) => Message::LifeUsed { percent },
        Issue::CableErrors(n) => Message::ConnectionErrors { n },
    }
}

/// Turn what the drive said (or why it couldn't) into a [`DriveHealth`].
pub fn describe(drive: &DriveId, kind: DriveKind, said: Result<Vec<health::Finding>, Unavailable>) -> DriveHealth {
    let unknown = |headline: Message, details: Vec<Message>| DriveHealth {
        drive: drive.clone(),
        level: HealthLevel::Unknown,
        headline,
        details,
        advice: None,
    };
    let findings = match said {
        Ok(f) => f,
        Err(Unavailable::NeedsAdmin) => return unknown(Message::HealthNeedsPermission, Vec::new()),
        Err(Unavailable::NoTool) => {
            return unknown(Message::HealthNoTool, vec![Message::HealthInstallSmartmontools]);
        }
        Err(Unavailable::NotSupported) => return unknown(Message::HealthNotReported { kind }, Vec::new()),
    };
    let worst = findings.first().map_or(Verdict::Good, |f| f.verdict);
    let (level, headline, advice) = match worst {
        Verdict::Failing => (HealthLevel::Failing, Message::HealthFailing, Some(Message::HealthFailingAdvice)),
        Verdict::Worn => (HealthLevel::Worn, Message::HealthWorn, Some(Message::HealthWornAdvice)),
        Verdict::Good => {
            (HealthLevel::Good, Message::HealthGood, findings.first().map(|_| Message::HealthGoodSlowAdvice))
        }
    };
    DriveHealth {
        drive: drive.clone(),
        level,
        headline,
        details: findings.into_iter().map(|f| issue_message(f.issue)).collect(),
        advice,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_sys::health::Finding;

    fn id() -> DriveId {
        DriveId("/dev/sdx".into())
    }

    #[test]
    fn failing_drive_says_copy_first() {
        let f = vec![
            Finding { verdict: Verdict::Failing, issue: Issue::Pending(12) },
            Finding { verdict: Verdict::Worn, issue: Issue::Reallocated(8) },
        ];
        let h = describe(&id(), DriveKind::ExternalHdd, Ok(f));
        assert_eq!(h.level, HealthLevel::Failing);
        assert_eq!(h.details.len(), 2);
        assert_eq!(h.details[0].to_string(), "12 small areas couldn't be read and are waiting to be replaced.");
        assert!(h.advice.is_some_and(|a| a.to_string().starts_with("Copy it first")));
    }

    #[test]
    fn healthy_drive_says_nothing_more() {
        let h = describe(&id(), DriveKind::InternalSsd, Ok(Vec::new()));
        assert_eq!((h.level, h.advice), (HealthLevel::Good, None));
    }

    #[test]
    fn cards_cant_say() {
        let h = describe(&id(), DriveKind::SdCard, Err(Unavailable::NotSupported));
        assert_eq!(h.level, HealthLevel::Unknown);
        assert_eq!(h.headline.to_string(), "Memory cards can't report their health");
    }
}
