//! The session's [`Message`]s in the window's language.
//!
//! One arm per message, so a new message doesn't build until it has its
//! words here (and then in `po/`). Counts go through [`trn`], so each
//! language picks its own plural; sentences about a kind of drive are
//! written out whole per kind, so no language has to fit a word into
//! someone else's grammar.

use foundling_api::{DriveKind, FactLabel, Message};

use crate::format;
use crate::tr::{tr, trf, trn};

/// A count for [`trn`].
fn count(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// `m` in the window's language.
pub fn render(m: &Message) -> String {
    use Message as M;
    let s: &str = match m {
        M::Sentences { parts } => {
            return parts.iter().map(render).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
        }

        M::PlanDontSearch => tr("Better not to search this drive"),
        M::PlanGoodChance { things } => {
            return trf("A good chance of getting your {what} back", &[("what", &format::matters_words(things))]);
        }
        M::PlanFairChance { things } => {
            return trf("A fair chance of getting your {what} back", &[("what", &format::matters_words(things))]);
        }
        M::PlanLowChance => tr("Chances are low, but it's worth a try"),

        M::PhoneStorage => tr("A phone's built-in storage can't be scanned from a computer."),
        M::NoisesTurnOff => tr("Turn it off now: those noises usually mean a mechanical failure."),
        M::NotDetected => tr("Foundling can only work with a drive the computer can see."),
        M::Struggling => tr("The drive is struggling, so copy it once and recover from the copy."),
        M::DeletedUnused => tr("Good chances: deleted files usually stay intact until something new is saved."),
        M::DeletedUsedALittle => tr("Fair chances: some deleted files may have been overwritten by the new ones."),
        M::DeletedUsedALot => tr("Some files will have been overwritten, but many can usually still be found."),
        M::FullFormat => tr("A full format usually overwrites the whole drive, so chances are low."),
        M::QuickFormatUnused => tr("Good chances: a quick format leaves the files themselves in place."),
        M::FormatThenUsed => tr(
            "Using it after the format overwrote the old folder records, so most files will be found by content, without their names.",
        ),
        M::IndexDamaged => tr("The file system's index is damaged, but the files are usually still there."),
        M::LookEverywhere => tr("Foundling will look everywhere: the file system, lost folders and file contents."),
        M::SystemDrive => {
            tr("Your computer is running from this drive, so it keeps writing to it (and, on an SSD, erasing).")
        }
        M::NoFileSystem => tr(
            "Foundling couldn't find a file system it can read, so it will look for files by their content. They come back without their names.",
        ),

        M::PhoneEncrypted => tr(
            "Modern phones encrypt their storage and only share files through a media connection (MTP), not as a disk.",
        ),
        M::PhoneCheckRecentlyDeleted => tr(
            "Check the phone's “Recently deleted” album and your cloud backup (Google Photos, iCloud, OneDrive) first.",
        ),
        M::PhoneTakeCardOut => tr("If the phone has a memory card, take the card out and search that instead."),
        M::NoisesEveryMinute => tr("Every minute it runs can scratch the platters and destroy more data."),
        M::NoisesLab => {
            tr("Software can't fix this. A professional recovery lab can often save the data if you stop now.")
        }
        M::NoisesBeepCable => tr(
            "For an external drive that beeps, first try a different cable and power supply. A weak USB port is a common cause.",
        ),
        M::NotDetectedTryPort => tr("Try another USB port, cable, card reader or computer."),
        M::NotDetectedLab => tr(
            "If it still doesn't appear, the electronics or controller have probably failed. That needs a recovery lab.",
        ),
        M::StrugglingImageFirst => {
            tr("Each read stresses a failing drive. Make a copy first and do everything else on the copy.")
        }
        M::FullFormatZeros => tr(
            "Since Windows Vista, a full format writes zeros everywhere. Camera “low-level” formats often do the same. A deep search will tell for sure.",
        ),
        M::QuickFormatNames => tr(
            "Folders below the top level usually come back with their names. Files that sat at the very top level lose their names and are found by content.",
        ),
        M::DontFormat => tr("Don't click “Format” or let a repair tool “fix” it. That can make things much worse."),
        M::SsdTrim => tr(
            "This is an SSD with TRIM. It usually erases deleted data by itself within minutes, so recovery is often impossible. Check backups and the Trash first.",
        ),
        M::ShutDownNow => tr(
            "Shut the computer down now, then search this drive from another computer, or start this one from a Linux live USB stick and run Foundling from there.",
        ),
        M::SsdCopyFirst => tr(
            "Copy it first and recover from the copy: once it's copied, nothing can erase what's left. Blank areas don't take up space in the copy.",
        ),
        M::RecoverToOtherDriveInternal => {
            tr("Recover to a different drive (a USB stick or external disk), never to this computer's own disk.")
        }
        M::RecoverToOtherDrive => tr("Stop using it until recovery is done, and recover to a different drive."),
        M::BitLockerNeedsKey => tr(
            "This drive is locked with BitLocker. When the search starts, Foundling asks for its 48-digit recovery key (or its password). Without it, nothing on the drive can be found.",
        ),
        M::LuksNeedsKey => tr(
            "This drive is encrypted (LUKS). When the search starts, Foundling asks for its password. Without it, nothing on the drive can be found.",
        ),
        M::HeadlineAndAdvice { headline, advice } => {
            let headline = render(headline);
            return match advice {
                Some(a) => trf("{headline}. {advice}", &[("headline", &headline), ("advice", &render(a))]),
                None => trf("{headline}.", &[("headline", &headline)]),
            };
        }

        M::HealthNeedsPermission => tr("Foundling can check this drive's health once it has permission"),
        M::HealthNoTool => tr("This drive's health can't be checked on this computer"),
        M::HealthInstallSmartmontools => tr("Installing smartmontools lets Foundling ask drives how they are."),
        M::HealthNotReported { kind } => match kind {
            DriveKind::SdCard => tr("Memory cards can't report their health"),
            DriveKind::UsbStick => tr("USB sticks can't report their health"),
            _ => tr("This drive doesn't report its health"),
        },
        M::HealthFailing => tr("This drive reports that it is failing"),
        M::HealthFailingAdvice => tr(
            "Copy it first, so it only has to be read once, and don't use it for anything else. Replace it once your files are safe.",
        ),
        M::HealthWorn => tr("This drive is showing signs of wear"),
        M::HealthWornAdvice => tr("Copying it first is the gentlest way to recover from it. Plan to replace it."),
        M::HealthGood => tr("The drive reports no problems"),
        M::HealthGoodSlowAdvice => tr("If reading is slow, try another cable or port."),
        M::SmartCheckFailed => tr("The drive's own check says it is failing."),
        M::PendingAreas { n } => {
            return trn(
                "{n} small area couldn't be read and is waiting to be replaced.",
                "{n} small areas couldn't be read and are waiting to be replaced.",
                count(*n),
                &[],
            );
        }
        M::UnreadableAreas { n } => {
            return trn(
                "The drive found {n} small area it can't read.",
                "The drive found {n} small areas it can't read.",
                count(*n),
                &[],
            );
        }
        M::MemoryErrors { n } => {
            return trn(
                "The drive has had {n} error reading or writing its memory.",
                "The drive has had {n} errors reading or writing its memory.",
                count(*n),
                &[],
            );
        }
        M::ReliabilityDegraded => tr("The drive reports that its reliability is degraded."),
        M::SwitchedToReadOnly => tr("The drive has switched itself to read-only to protect your data."),
        M::TooHot => tr("The drive is running too hot."),
        M::UncorrectedErrors { n } => {
            return trn(
                "The drive has reported {n} error it couldn't correct.",
                "The drive has reported {n} errors it couldn't correct.",
                count(*n),
                &[],
            );
        }
        M::ReplacedAreas { n } => {
            return trn(
                "{n} small area had to be replaced with a spare.",
                "{n} small areas had to be replaced with spares.",
                count(*n),
                &[],
            );
        }
        M::SpareAlmostGone => tr("The drive has almost run out of spare space for worn-out areas."),
        M::LifeUsed { percent } => {
            return trf("The drive has used {percent}% of its rated life.", &[("percent", percent)]);
        }
        M::ConnectionErrors { n } => {
            return trn(
                "There has been {n} error on the connection. A different cable or port may help; the drive itself may be fine.",
                "There have been {n} errors on the connection. A different cable or port may help; the drive itself may be fine.",
                count(*n),
                &[],
            );
        }

        M::ReadStruggling => tr(
            "This drive is having real trouble: many parts can't be read, or reading them is very slow. Each extra read can make a failing drive worse. Stop now and copy it first, so it only has to be read once.",
        ),
        M::ReadSkippingWhileCopying => tr(
            "Some parts of this drive can't be read. Foundling copies everything it can and skips those parts, so the drive only has to be read once. Files that use them may come back damaged.",
        ),
        M::ReadSlow => tr(
            "This drive is reading very slowly in places, which can be a sign that it is wearing out. Foundling carries on.",
        ),
        M::ReadSkipping => tr(
            "Some small parts of this drive can't be read. Foundling skips them and carries on. Files that use those parts may come back damaged.",
        ),

        M::ProtectTrimBlocked => tr("Erasing (TRIM) blocked"),
        M::ProtectNoAutomount => tr("Won't be opened by the computer on its own"),
        M::ProtectUnmounted => tr("Closed in the computer (unmounted)"),
        M::ProtectReadOnly => tr("Set to read-only"),
        M::ProtectSystemTrimOff => tr("Erasing (TRIM) paused for the whole computer"),
        M::ProtectUntilUnplugged => tr("Until you unplug it or restart the computer"),
        M::ProtectAlready => tr("Already the case"),
        M::ProtectNeedsAdmin => tr("Needs administrator rights"),
        M::ProtectNotPossible => tr("Not possible on this system"),
        M::ProtectFailed => tr("It didn't work"),

        M::LockedBitLocker { recovery_key, password } => match (recovery_key, password) {
            (true, true) => tr(
                "This drive is locked with BitLocker, Windows' drive encryption. Without its key, everything on it looks like random noise, so Foundling can't find anything on it, not even by searching by content. With its 48-digit recovery key or its password, Foundling can read it.",
            ),
            (false, true) => tr(
                "This drive is locked with BitLocker, Windows' drive encryption. Without its key, everything on it looks like random noise, so Foundling can't find anything on it, not even by searching by content. With its password, Foundling can read it.",
            ),
            _ => tr(
                "This drive is locked with BitLocker, Windows' drive encryption. Without its key, everything on it looks like random noise, so Foundling can't find anything on it, not even by searching by content. With its 48-digit recovery key, Foundling can read it.",
            ),
        },
        M::LockedBitLockerPaused => tr(
            "This drive uses BitLocker, Windows' drive encryption, but its protection is paused, so Foundling can read it without a key.",
        ),
        M::LockedLuks => tr(
            "This drive is encrypted with LUKS, Linux's disk encryption. Without its key, everything on it looks like random noise, so Foundling can't find anything on it, not even by searching by content. With its password (the one asked for when the computer starts or the drive is plugged in), Foundling can read it.",
        ),
        M::LockedVeraCrypt => tr(
            "This drive is encrypted with VeraCrypt or TrueCrypt. Without its password, everything on it looks like random noise, so Foundling can't find anything on it, not even by searching by content. With its password, Foundling can read it.",
        ),
        M::LockedUnsupported { scheme } => {
            return trf(
                "This drive is encrypted ({scheme}) in a way Foundling can't unlock yet, even with its key.",
                &[("scheme", scheme)],
            );
        }
        M::StaysLocked => tr(
            "It stays locked. Without its key its contents look like random noise, so nothing on it can be found, not even by searching by content.",
        ),
        M::UnlockWrongKey => tr("That key doesn't unlock this drive. Check it and try again."),
        M::UnlockNeedsKey => tr("This drive is locked; it needs its key."),
        M::RecoveryKeyLength { digits } => {
            return trf(
                "A BitLocker recovery key has 48 digits, in 8 groups of 6; this has {digits}.",
                &[("digits", digits)],
            );
        }
        M::RecoveryKeyNotDigits => tr("A BitLocker recovery key has only digits (and dashes between the groups)."),
        M::RecoveryKeyTypo { group } => {
            return trf("Group {group} of the recovery key has a typo: check those 6 digits.", &[("group", group)]);
        }
        M::NoRecoveryKey => tr("This BitLocker drive has no recovery key, only other ways to unlock it."),
        M::NoPassword => tr("This BitLocker drive has no password. It needs its 48-digit recovery key."),
        M::UnlockUnsupported => tr("Foundling can't unlock this kind of encryption yet, even with the right key."),
        M::UnlockDamaged => tr("The drive's encryption information is damaged, so it can't be unlocked."),
        M::UnlockUnreadable => tr("Part of the drive's encryption information can't be read."),

        M::VersionMismatch => {
            tr("This window and Foundling's drive reader are different versions. Reinstall Foundling.")
        }
        M::DriveNotInList => tr("That drive isn't in the list any more."),
        M::AlreadySearching => tr("A search is already running. Stop it before starting another."),
        M::AlreadySaving => tr("Foundling is already saving files. Wait until that's done."),
        M::NoSearchWaitingForKey => tr("There's no search waiting for a key. Start the search again."),
        M::DriveGone => tr("That drive isn't connected any more. Plug it back in and try again."),
        M::DriveDisconnected => tr("The drive isn't connected any more. Plug it back in and try again."),
        M::NotAnImage => tr("That's a drive, not a disk image. Pick it from the list instead."),
        M::ImageEmpty => tr("That file is empty, so there's nothing in it to search."),
        M::CantPutBack => tr(
            "Foundling couldn't put the drive fully back to normal. Unplugging it and plugging it back in, or restarting the computer, does that.",
        ),
        M::SystemRecordsUnavailable => {
            tr("Foundling couldn't read any file records. Try a deeper search to look for files by their contents.")
        }
        M::SystemDriveRefused => tr(
            "Your computer is running from this drive, so it keeps writing to it. Shut the computer down, then search this drive from another computer.",
        ),
        M::DriveStillOpen => {
            tr("The drive is still open in another program. Close any windows that show its files, then try again.")
        }
        M::NotSameDrive { kind } => match kind {
            DriveKind::SdCard => tr(
                "This doesn't look like the same memory card as last time, or something on it has changed since. Foundling can't carry on that search. Start a new one instead.",
            ),
            DriveKind::UsbStick => tr(
                "This doesn't look like the same USB stick as last time, or something on it has changed since. Foundling can't carry on that search. Start a new one instead.",
            ),
            DriveKind::Image => tr(
                "This doesn't look like the same disk image as last time, or something in it has changed since. Foundling can't carry on that search. Start a new one instead.",
            ),
            _ => tr(
                "This doesn't look like the same drive as last time, or something on it has changed since. Foundling can't carry on that search. Start a new one instead.",
            ),
        },
        M::NeedsAdminToRead => tr("Foundling needs administrator rights to read this drive."),
        M::CantOpenDrive => tr("Foundling couldn't open the drive."),
        M::CopyExists => {
            tr("There's already a file with that name where the copy should go. Choose another name or place.")
        }
        M::CopyOfOtherDrive => {
            tr("The copy already there is of a different drive. Choose another name or place for this copy.")
        }
        M::CopySourceGone => tr(
            "The drive went away during the copy. Plug it back in and start again: the copy carries on where it stopped.",
        ),
        M::CopyMapDamaged => tr(
            "The record of how far the copy got is damaged, so Foundling can't carry on with it. Choose a new name for the copy.",
        ),
        M::CopyNoSpace => tr(
            "There isn't enough free space for the copy. Choose a place with more room: the copy carries on where it stopped.",
        ),
        M::CopyCantWrite => tr("Foundling couldn't write the copy. Check that the place you chose is still connected."),
        M::CopyOnSameDrive => tr("The copy can't go on the drive you're recovering. Choose a place on another drive."),
        M::CopyUnreadable => tr("Foundling couldn't read the copy it just made."),
        M::SaveOntoSource => tr(
            "You can't save onto the drive you're recovering from: that could overwrite the very files you want back. Choose another place.",
        ),
        M::SaveNotAllowed => tr("Foundling isn't allowed to save there. Choose another place."),
        M::SaveCantMakeFolder => tr("Foundling couldn't make a folder there. Check that the place is still connected."),
        M::NotYoursToRead => {
            tr("Foundling can only search drives in its list, or image files that belong to you. Choose one of those.")
        }
        M::NotYoursToWrite => {
            tr("Foundling can only save into your own folders or onto a drive in the list. Choose another place.")
        }
        M::ImageUnsupported { file } => {
            return trf(
                "Foundling can't open “{file}”: it's a kind of disk image, or uses a feature, that Foundling doesn't read yet.",
                &[("file", file)],
            );
        }
        M::ImageDamaged { file } => return trf("“{file}” is damaged, so Foundling can't open it.", &[("file", file)]),
        M::ImageMissingPart { file, missing } => {
            return trf(
                "“{file}” needs “{missing}”, which isn't in the same folder. Put it next to “{file}” and try again.",
                &[("file", file), ("missing", missing)],
            );
        }
        M::FolderNoDiskImages => tr("No multi-disk NAS or RAID disk images were found in that folder."),
        M::ImageUnreadable { file } => return trf("Foundling couldn't read “{file}”.", &[("file", file)]),
        M::HelperStopped => tr(
            "The part of Foundling that reads the drive stopped unexpectedly. Nothing was written to your drive. Please try again.",
        ),
        M::LostContact => tr(
            "Foundling lost contact with the part that reads drives. Close Foundling and open it again. Nothing was written to your drive.",
        ),
        M::StorageTooFew { found, needed } => {
            return trn(
                "Only {n} of the {needed} disks this storage needs is connected, so it can't be read yet. Connect the others too, all at the same time.",
                "Only {n} of the {needed} disks this storage needs are connected, so it can't be read yet. Connect the others too, all at the same time.",
                *found as usize,
                &[("needed", needed)],
            );
        }
        M::StorageUnsupported => tr(
            "This storage is set up in a way Foundling can't read yet, such as thin volumes or a change of RAID layout that never finished. Nothing was written to its disks.",
        ),
        M::StorageDisagree => tr(
            "The disks of this storage don't agree with each other, so Foundling won't guess how to put them together. Check that the right disks are connected. Nothing was written to them.",
        ),

        M::SaveFailedNoRoom => tr("There's no room left where you're saving."),
        M::SaveFailedNotAllowed => tr("Foundling isn't allowed to save there."),
        M::SaveFailedReadOnly => tr("That place can't be written to."),
        M::SaveFailedUnreadable => tr("It couldn't be read from the drive."),
        M::SaveFailedOther => tr("It couldn't be saved."),
        M::SavedWithGaps => tr("Saved, but part of it couldn't be read. That part is left blank."),
        M::NotSavedEncrypted => tr(
            "Not saved: it's encrypted by Windows (EFS) and can only be opened on the Windows account that encrypted it.",
        ),
        M::NotSavedCompressed => tr("Not saved: it's stored in a way Foundling can't read yet."),

        M::EjectNotRemovable => tr("This drive can't be ejected from here."),
        M::EjectFailed => {
            tr("Foundling couldn't eject the drive. Use your computer's own Eject option before unplugging it.")
        }

        M::VideoNoPicture => {
            tr("Foundling can't show a picture from this kind of video yet, so here is what it says about itself.")
        }

        M::RepairReferenceUnreadable => tr("Foundling couldn't open the video you chose. Choose another one."),
        M::RepairReferenceNotMovie => {
            tr("The video you chose doesn't play either, or isn't an MP4, MOV or AVI video. Choose one that plays.")
        }
        M::RepairReferenceCodec => tr(
            "Foundling can't learn from the kind of video you chose. It repairs H.264, HEVC, AV1, ProRes and Motion JPEG videos, which most cameras and phones record.",
        ),
        M::RepairReferenceUnsupported => tr(
            "Foundling can't learn reliably from the way the video you chose is stored. Try another video from the same camera or phone.",
        ),
        M::RepairNotMovie => tr("This file isn't a video Foundling can repair."),
        M::RepairMismatch => tr(
            "The video you chose was recorded with other settings, or on another camera or phone. Choose one recorded on the same camera or phone with the same settings, such as the same resolution and frame rate.",
        ),
        M::RepairNothingFound => {
            tr("Foundling found nothing in this file it can rebuild a video from. It may have been overwritten.")
        }
        M::RepairUnreadable => tr("Part of this file couldn't be read, so it can't be repaired."),
        M::RepairStopped => tr("Repairing was stopped. Nothing was saved."),

        M::Unknown => tr(
            "Something happened that this version of Foundling can't describe. Installing the newest Foundling may help.",
        ),
    };
    s.to_string()
}

/// A preview fact's name in the window's language.
pub fn fact_label(l: FactLabel) -> &'static str {
    match l {
        FactLabel::Title => tr("Title"),
        FactLabel::Author => tr("Author"),
        FactLabel::Artist => tr("Artist"),
        FactLabel::From => tr("From"),
        FactLabel::To => tr("To"),
        FactLabel::Subject => tr("Subject"),
        FactLabel::Date => tr("Date"),
        FactLabel::Pages => tr("Pages"),
        FactLabel::Sheets => tr("Sheets"),
        FactLabel::Slides => tr("Slides"),
        FactLabel::Length => tr("Length"),
        FactLabel::Picture => tr("Picture"),
        FactLabel::Video => tr("Video"),
        FactLabel::Other => tr("Other"),
    }
}

/// One of every message, for the tests. `index` makes sure none is left
/// out: it has to name every variant.
#[cfg(test)]
pub fn every_message() -> Vec<Message> {
    use Message as M;
    let k = || vec![foundling_api::FileKind::Photo, foundling_api::FileKind::Video];
    let kinds = [DriveKind::SdCard, DriveKind::UsbStick, DriveKind::Image, DriveKind::ExternalHdd];
    let mut v = vec![
        M::Sentences { parts: vec![M::DeletedUnused, M::NoFileSystem] },
        M::PlanDontSearch,
        M::PlanGoodChance { things: k() },
        M::PlanFairChance { things: vec![] },
        M::PlanLowChance,
        M::PhoneStorage,
        M::NoisesTurnOff,
        M::NotDetected,
        M::Struggling,
        M::DeletedUnused,
        M::DeletedUsedALittle,
        M::DeletedUsedALot,
        M::FullFormat,
        M::QuickFormatUnused,
        M::FormatThenUsed,
        M::IndexDamaged,
        M::LookEverywhere,
        M::SystemDrive,
        M::NoFileSystem,
        M::PhoneEncrypted,
        M::PhoneCheckRecentlyDeleted,
        M::PhoneTakeCardOut,
        M::NoisesEveryMinute,
        M::NoisesLab,
        M::NoisesBeepCable,
        M::NotDetectedTryPort,
        M::NotDetectedLab,
        M::StrugglingImageFirst,
        M::FullFormatZeros,
        M::QuickFormatNames,
        M::DontFormat,
        M::SsdTrim,
        M::ShutDownNow,
        M::SsdCopyFirst,
        M::RecoverToOtherDriveInternal,
        M::RecoverToOtherDrive,
        M::BitLockerNeedsKey,
        M::LuksNeedsKey,
        M::HeadlineAndAdvice { headline: Box::new(M::HealthFailing), advice: Some(Box::new(M::HealthFailingAdvice)) },
        M::HeadlineAndAdvice { headline: Box::new(M::HealthWorn), advice: None },
        M::HealthNeedsPermission,
        M::HealthNoTool,
        M::HealthInstallSmartmontools,
        M::HealthFailing,
        M::HealthFailingAdvice,
        M::HealthWorn,
        M::HealthWornAdvice,
        M::HealthGood,
        M::HealthGoodSlowAdvice,
        M::SmartCheckFailed,
        M::ReliabilityDegraded,
        M::SwitchedToReadOnly,
        M::TooHot,
        M::SpareAlmostGone,
        M::LifeUsed { percent: 93 },
        M::ReadStruggling,
        M::ReadSkippingWhileCopying,
        M::ReadSlow,
        M::ReadSkipping,
        M::ProtectTrimBlocked,
        M::ProtectNoAutomount,
        M::ProtectUnmounted,
        M::ProtectReadOnly,
        M::ProtectSystemTrimOff,
        M::ProtectUntilUnplugged,
        M::ProtectAlready,
        M::ProtectNeedsAdmin,
        M::ProtectNotPossible,
        M::ProtectFailed,
        M::LockedBitLocker { recovery_key: true, password: true },
        M::LockedBitLocker { recovery_key: false, password: true },
        M::LockedBitLocker { recovery_key: true, password: false },
        M::LockedBitLockerPaused,
        M::LockedLuks,
        M::LockedVeraCrypt,
        M::LockedUnsupported { scheme: "BitLocker".into() },
        M::StaysLocked,
        M::UnlockWrongKey,
        M::UnlockNeedsKey,
        M::RecoveryKeyLength { digits: 47 },
        M::RecoveryKeyNotDigits,
        M::RecoveryKeyTypo { group: 3 },
        M::NoRecoveryKey,
        M::NoPassword,
        M::UnlockUnsupported,
        M::UnlockDamaged,
        M::UnlockUnreadable,
        M::VersionMismatch,
        M::DriveNotInList,
        M::AlreadySearching,
        M::AlreadySaving,
        M::NoSearchWaitingForKey,
        M::DriveGone,
        M::DriveDisconnected,
        M::NotAnImage,
        M::ImageEmpty,
        M::CantPutBack,
        M::SystemDriveRefused,
        M::SystemRecordsUnavailable,
        M::DriveStillOpen,
        M::NeedsAdminToRead,
        M::CantOpenDrive,
        M::CopyExists,
        M::CopyOfOtherDrive,
        M::CopySourceGone,
        M::CopyMapDamaged,
        M::CopyNoSpace,
        M::CopyCantWrite,
        M::CopyOnSameDrive,
        M::CopyUnreadable,
        M::SaveOntoSource,
        M::SaveNotAllowed,
        M::SaveCantMakeFolder,
        M::NotYoursToRead,
        M::NotYoursToWrite,
        M::ImageUnsupported { file: "disk.vhdx".into() },
        M::ImageDamaged { file: "disk.vhdx".into() },
        M::ImageMissingPart { file: "disk.vmdk".into(), missing: "disk-flat.vmdk".into() },
        M::FolderNoDiskImages,
        M::ImageUnreadable { file: "disk.vhdx".into() },
        M::HelperStopped,
        M::LostContact,
        M::StorageTooFew { found: 1, needed: 2 },
        M::StorageTooFew { found: 2, needed: 3 },
        M::StorageUnsupported,
        M::StorageDisagree,
        M::SaveFailedNoRoom,
        M::SaveFailedNotAllowed,
        M::SaveFailedReadOnly,
        M::SaveFailedUnreadable,
        M::SaveFailedOther,
        M::SavedWithGaps,
        M::NotSavedEncrypted,
        M::NotSavedCompressed,
        M::EjectNotRemovable,
        M::EjectFailed,
        M::VideoNoPicture,
        M::RepairReferenceUnreadable,
        M::RepairReferenceNotMovie,
        M::RepairReferenceCodec,
        M::RepairReferenceUnsupported,
        M::RepairNotMovie,
        M::RepairMismatch,
        M::RepairNothingFound,
        M::RepairUnreadable,
        M::RepairStopped,
        M::Unknown,
    ];
    for kind in kinds {
        v.push(M::HealthNotReported { kind });
        v.push(M::NotSameDrive { kind });
    }
    // Counts: one, and several (French says "0" like "1").
    for n in [1, 12] {
        v.extend([
            M::PendingAreas { n },
            M::UnreadableAreas { n },
            M::MemoryErrors { n },
            M::UncorrectedErrors { n },
            M::ReplacedAreas { n },
            M::ConnectionErrors { n },
        ]);
    }
    v
}

/// Which message this is, by position: every variant must be named here.
#[cfg(test)]
pub fn index(m: &Message) -> usize {
    use Message as M;
    match m {
        M::Sentences { .. } => 0,
        M::PlanDontSearch => 1,
        M::PlanGoodChance { .. } => 2,
        M::PlanFairChance { .. } => 3,
        M::PlanLowChance => 4,
        M::PhoneStorage => 5,
        M::NoisesTurnOff => 6,
        M::NotDetected => 7,
        M::Struggling => 8,
        M::DeletedUnused => 9,
        M::DeletedUsedALittle => 10,
        M::DeletedUsedALot => 11,
        M::FullFormat => 12,
        M::QuickFormatUnused => 13,
        M::FormatThenUsed => 14,
        M::IndexDamaged => 15,
        M::LookEverywhere => 16,
        M::SystemDrive => 17,
        M::NoFileSystem => 18,
        M::PhoneEncrypted => 19,
        M::PhoneCheckRecentlyDeleted => 20,
        M::PhoneTakeCardOut => 21,
        M::NoisesEveryMinute => 22,
        M::NoisesLab => 23,
        M::NoisesBeepCable => 24,
        M::NotDetectedTryPort => 25,
        M::NotDetectedLab => 26,
        M::StrugglingImageFirst => 27,
        M::FullFormatZeros => 28,
        M::QuickFormatNames => 29,
        M::DontFormat => 30,
        M::SsdTrim => 31,
        M::ShutDownNow => 32,
        M::SsdCopyFirst => 33,
        M::RecoverToOtherDriveInternal => 34,
        M::RecoverToOtherDrive => 35,
        M::BitLockerNeedsKey => 36,
        M::LuksNeedsKey => 37,
        M::HeadlineAndAdvice { .. } => 38,
        M::HealthNeedsPermission => 39,
        M::HealthNoTool => 40,
        M::HealthInstallSmartmontools => 41,
        M::HealthNotReported { .. } => 42,
        M::HealthFailing => 43,
        M::HealthFailingAdvice => 44,
        M::HealthWorn => 45,
        M::HealthWornAdvice => 46,
        M::HealthGood => 47,
        M::HealthGoodSlowAdvice => 48,
        M::SmartCheckFailed => 49,
        M::PendingAreas { .. } => 50,
        M::UnreadableAreas { .. } => 51,
        M::MemoryErrors { .. } => 52,
        M::ReliabilityDegraded => 53,
        M::SwitchedToReadOnly => 54,
        M::TooHot => 55,
        M::UncorrectedErrors { .. } => 56,
        M::ReplacedAreas { .. } => 57,
        M::SpareAlmostGone => 58,
        M::LifeUsed { .. } => 59,
        M::ConnectionErrors { .. } => 60,
        M::ReadStruggling => 61,
        M::ReadSkippingWhileCopying => 62,
        M::ReadSlow => 63,
        M::ReadSkipping => 64,
        M::ProtectTrimBlocked => 65,
        M::ProtectNoAutomount => 66,
        M::ProtectUnmounted => 67,
        M::ProtectReadOnly => 68,
        M::ProtectSystemTrimOff => 69,
        M::ProtectUntilUnplugged => 70,
        M::ProtectAlready => 71,
        M::ProtectNeedsAdmin => 72,
        M::ProtectNotPossible => 73,
        M::ProtectFailed => 74,
        M::LockedBitLocker { .. } => 75,
        M::LockedBitLockerPaused => 76,
        M::LockedLuks => 77,
        M::LockedUnsupported { .. } => 78,
        M::StaysLocked => 79,
        M::UnlockWrongKey => 80,
        M::UnlockNeedsKey => 81,
        M::RecoveryKeyLength { .. } => 82,
        M::RecoveryKeyNotDigits => 83,
        M::RecoveryKeyTypo { .. } => 84,
        M::NoRecoveryKey => 85,
        M::NoPassword => 86,
        M::UnlockUnsupported => 87,
        M::UnlockDamaged => 88,
        M::UnlockUnreadable => 89,
        M::VersionMismatch => 90,
        M::DriveNotInList => 91,
        M::AlreadySearching => 92,
        M::AlreadySaving => 93,
        M::NoSearchWaitingForKey => 94,
        M::DriveGone => 95,
        M::DriveDisconnected => 96,
        M::NotAnImage => 97,
        M::ImageEmpty => 98,
        M::CantPutBack => 99,
        M::SystemDriveRefused => 100,
        M::DriveStillOpen => 101,
        M::NotSameDrive { .. } => 102,
        M::NeedsAdminToRead => 103,
        M::CantOpenDrive => 104,
        M::CopyExists => 105,
        M::CopyOfOtherDrive => 106,
        M::CopySourceGone => 107,
        M::CopyMapDamaged => 108,
        M::CopyNoSpace => 109,
        M::CopyCantWrite => 110,
        M::CopyOnSameDrive => 111,
        M::CopyUnreadable => 112,
        M::SaveOntoSource => 113,
        M::SaveNotAllowed => 114,
        M::SaveCantMakeFolder => 115,
        M::NotYoursToRead => 116,
        M::NotYoursToWrite => 117,
        M::ImageUnsupported { .. } => 118,
        M::ImageDamaged { .. } => 119,
        M::ImageMissingPart { .. } => 120,
        M::ImageUnreadable { .. } => 121,
        M::HelperStopped => 122,
        M::LostContact => 123,
        M::SaveFailedNoRoom => 124,
        M::SaveFailedNotAllowed => 125,
        M::SaveFailedReadOnly => 126,
        M::SaveFailedUnreadable => 127,
        M::SaveFailedOther => 128,
        M::SavedWithGaps => 129,
        M::NotSavedEncrypted => 130,
        M::NotSavedCompressed => 131,
        M::VideoNoPicture => 132,
        M::Unknown => 133,
        M::RepairReferenceUnreadable => 134,
        M::RepairReferenceNotMovie => 135,
        M::RepairReferenceCodec => 136,
        M::RepairReferenceUnsupported => 137,
        M::RepairNotMovie => 138,
        M::RepairMismatch => 139,
        M::RepairNothingFound => 140,
        M::RepairUnreadable => 141,
        M::RepairStopped => 142,
        M::StorageTooFew { .. } => 143,
        M::StorageUnsupported => 144,
        M::StorageDisagree => 145,
        M::EjectNotRemovable => 146,
        M::EjectFailed => 147,
        M::FolderNoDiskImages => 148,
        M::LockedVeraCrypt => 149,
        M::SystemRecordsUnavailable => 150,
    }
}

/// How many variants [`index`] names.
#[cfg(test)]
pub const VARIANTS: usize = 151;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::tr;

    #[test]
    fn every_variant_has_a_sample() {
        let mut seen = [false; VARIANTS];
        for m in every_message() {
            seen[index(&m)] = true;
        }
        let missing: Vec<usize> = seen.iter().enumerate().filter(|(_, s)| !**s).map(|(i, _)| i).collect();
        assert!(missing.is_empty(), "no sample in every_message() for variant(s) {missing:?}");
    }

    #[test]
    fn english_matches_the_session_wording_mostly() {
        // Without a language the window shows its own English; for plain
        // sentences it's the same as the session's.
        assert_eq!(render(&Message::PendingAreas { n: 12 }), Message::PendingAreas { n: 12 }.english());
        assert_eq!(render(&Message::HealthWorn), Message::HealthWorn.english());
        assert_eq!(render(&Message::StaysLocked), Message::StaysLocked.english());
        assert_eq!(render(&Message::RepairMismatch), Message::RepairMismatch.english());
        assert_eq!(render(&Message::RepairReferenceNotMovie), Message::RepairReferenceNotMovie.english());
        assert_eq!(render(&Message::RepairReferenceCodec), Message::RepairReferenceCodec.english());
        assert_eq!(
            render(&Message::LockedBitLocker { recovery_key: true, password: true }),
            Message::LockedBitLocker { recovery_key: true, password: true }.english()
        );
    }

    #[test]
    fn every_message_is_german_with_no_english_left() {
        let de = tr::languages().iter().find(|l| l.code == "de").unwrap();
        let mut problems = vec![];
        for m in every_message() {
            let (german, missed) = tr::in_language(de, || render(&m));
            let english = render(&m);
            if !missed.is_empty() {
                problems.push(format!("{m:?}: no German for {missed:?}"));
            }
            if german == english {
                problems.push(format!("{m:?}: German is the same as English: {german:?}"));
            }
        }
        for l in FactLabel::ALL.into_iter().chain([FactLabel::Other]) {
            let (german, missed) = tr::in_language(de, || fact_label(l));
            if !missed.is_empty() {
                problems.push(format!("{l:?}: no German ({german})"));
            }
        }
        assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems.join("\n"));
    }

    #[test]
    fn counts_and_kinds_in_german() {
        let de = tr::languages().iter().find(|l| l.code == "de").unwrap();
        let one = tr::in_language(de, || render(&Message::PendingAreas { n: 1 })).0;
        let many = tr::in_language(de, || render(&Message::PendingAreas { n: 1204 })).0;
        assert_ne!(one, many);
        assert!(many.contains("1.204"), "{many}");
        let card = tr::in_language(de, || render(&Message::NotSameDrive { kind: DriveKind::SdCard })).0;
        let stick = tr::in_language(de, || render(&Message::NotSameDrive { kind: DriveKind::UsbStick })).0;
        assert_ne!(card, stick);
    }
}
