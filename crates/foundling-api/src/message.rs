//! Every sentence the person using Foundling sees that doesn't come from the
//! window itself: the plan, drive health, read trouble, encrypted drives,
//! protection steps, errors.
//!
//! The engine and the session don't know the window's language, so they
//! never send finished sentences. They send a [`Message`]: which sentence,
//! plus what goes into it (counts, sizes, the kind of drive, names). The
//! window words each one in its own language (`foundling-gui/src/text.rs`,
//! one match arm per variant). [`Message::english`] (also its `Display`) is
//! the one English wording, for the command line, the logs, and the "Get
//! help" summary that helpers read.
//!
//! On the wire a message is a JSON object tagged by `"msg"`, e.g.
//! `{"msg":"pending_areas","n":12}`. A message this build doesn't know (from
//! a newer helper) arrives as [`Message::Unknown`].

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{DriveKind, FileKind};

/// A sentence (or a few) for the person, in no language yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum Message {
    /// Several messages, one after the other, as one paragraph.
    Sentences {
        parts: Vec<Message>,
    },

    // ------------------------------------------------------------ plan: headline
    PlanDontSearch,
    PlanGoodChance {
        /// What matters most; empty means "files".
        things: Vec<FileKind>,
    },
    PlanFairChance {
        things: Vec<FileKind>,
    },
    PlanLowChance,

    // ------------------------------------------------------------ plan: why (from the intake)
    PhoneStorage,
    NoisesTurnOff,
    NotDetected,
    Struggling,
    DeletedUnused,
    DeletedUsedALittle,
    DeletedUsedALot,
    FullFormat,
    QuickFormatUnused,
    FormatThenUsed,
    IndexDamaged,
    LookEverywhere,
    SystemDrive,
    /// Added to the explanation when no readable file system was found.
    NoFileSystem,

    // ------------------------------------------------------------ plan: advice
    PhoneEncrypted,
    PhoneCheckRecentlyDeleted,
    PhoneTakeCardOut,
    NoisesEveryMinute,
    NoisesLab,
    NoisesBeepCable,
    NotDetectedTryPort,
    NotDetectedLab,
    StrugglingImageFirst,
    FullFormatZeros,
    QuickFormatNames,
    DontFormat,
    SsdTrim,
    ShutDownNow,
    SsdCopyFirst,
    RecoverToOtherDriveInternal,
    RecoverToOtherDrive,
    BitLockerNeedsKey,
    LuksNeedsKey,
    /// A drive health headline and its advice, as one line of the plan.
    HeadlineAndAdvice {
        headline: Box<Message>,
        advice: Option<Box<Message>>,
    },

    // ------------------------------------------------------------ drive health
    HealthNeedsPermission,
    HealthNoTool,
    HealthInstallSmartmontools,
    /// Memory cards, USB sticks and some drives can't say how they are.
    HealthNotReported {
        kind: DriveKind,
    },
    HealthFailing,
    HealthFailingAdvice,
    HealthWorn,
    HealthWornAdvice,
    HealthGood,
    HealthGoodSlowAdvice,
    /// From the drive's own health report (S.M.A.R.T.).
    SmartCheckFailed,
    PendingAreas {
        n: u64,
    },
    UnreadableAreas {
        n: u64,
    },
    MemoryErrors {
        n: u64,
    },
    ReliabilityDegraded,
    SwitchedToReadOnly,
    TooHot,
    UncorrectedErrors {
        n: u64,
    },
    ReplacedAreas {
        n: u64,
    },
    SpareAlmostGone,
    LifeUsed {
        percent: u64,
    },
    ConnectionErrors {
        n: u64,
    },

    // ------------------------------------------------------------ reading
    ReadStruggling,
    ReadSkippingWhileCopying,
    ReadSlow,
    ReadSkipping,

    // ------------------------------------------------------------ protection
    ProtectTrimBlocked,
    ProtectNoAutomount,
    ProtectUnmounted,
    ProtectReadOnly,
    ProtectSystemTrimOff,
    ProtectUntilUnplugged,
    ProtectAlready,
    ProtectNeedsAdmin,
    ProtectNotPossible,
    ProtectFailed,

    // ------------------------------------------------------------ encrypted drives
    /// What a BitLocker drive needs: which of its key and password it has.
    LockedBitLocker {
        recovery_key: bool,
        password: bool,
    },
    LockedBitLockerPaused,
    LockedLuks,
    LockedVeraCrypt,
    /// Encrypted in a way Foundling can't unlock, even with the key.
    /// `scheme` is "BitLocker", "LUKS2", …
    LockedUnsupported {
        scheme: String,
    },
    StaysLocked,
    UnlockWrongKey,
    UnlockNeedsKey,
    RecoveryKeyLength {
        digits: u64,
    },
    RecoveryKeyNotDigits,
    RecoveryKeyTypo {
        /// 1 to 8.
        group: u64,
    },
    NoRecoveryKey,
    NoPassword,
    UnlockUnsupported,
    UnlockDamaged,
    UnlockUnreadable,

    // ------------------------------------------------------------ problems
    VersionMismatch,
    DriveNotInList,
    AlreadySearching,
    AlreadySaving,
    NoSearchWaitingForKey,
    DriveGone,
    DriveDisconnected,
    NotAnImage,
    ImageEmpty,
    CantPutBack,
    SystemDriveRefused,
    SystemRecordsUnavailable,
    DriveStillOpen,
    /// Carrying on a search: the drive isn't the one searched before.
    NotSameDrive {
        kind: DriveKind,
    },
    NeedsAdminToRead,
    CantOpenDrive,
    CopyExists,
    CopyOfOtherDrive,
    CopySourceGone,
    CopyMapDamaged,
    CopyNoSpace,
    CopyCantWrite,
    CopyOnSameDrive,
    CopyUnreadable,
    SaveOntoSource,
    SaveNotAllowed,
    SaveCantMakeFolder,
    NotYoursToRead,
    NotYoursToWrite,
    /// A disk image or virtual machine disk of a kind or with a feature
    /// Foundling doesn't read. `file` is its file name.
    ImageUnsupported {
        file: String,
    },
    ImageDamaged {
        file: String,
    },
    /// A file the image needs (a parent disk, a segment) isn't next to it.
    ImageMissingPart {
        file: String,
        missing: String,
    },
    ImageUnreadable {
        file: String,
    },
    FolderNoDiskImages,
    /// The privileged helper went away without being asked to.
    HelperStopped,
    /// The window lost its connection to the session.
    LostContact,
    /// Storage Foundling puts together from several disks (a NAS's RAID,
    /// LVM): too few of its disks are connected.
    StorageTooFew {
        found: u32,
        needed: u32,
    },
    /// …stored in a way Foundling doesn't read (thin volumes, a RAID
    /// layout change that never finished, …).
    StorageUnsupported,
    /// …its disks contradict each other, or what they say is damaged.
    StorageDisagree,

    // ------------------------------------------------------------ saving one file
    SaveFailedNoRoom,
    SaveFailedNotAllowed,
    SaveFailedReadOnly,
    SaveFailedUnreadable,
    SaveFailedOther,
    SavedWithGaps,
    NotSavedEncrypted,
    NotSavedCompressed,

    // ------------------------------------------------------------ ejecting
    EjectNotRemovable,
    EjectFailed,

    // ------------------------------------------------------------ previews
    VideoNoPicture,

    // ------------------------------------------------------------ repairing a video
    /// The video the person chose couldn't be opened.
    RepairReferenceUnreadable,
    /// The chosen video has no index of its own (it doesn't play either),
    /// or isn't an MP4, MOV or AVI video.
    RepairReferenceNotMovie,
    /// The chosen video isn't H.264, HEVC, AV1, ProRes or Motion JPEG.
    RepairReferenceCodec,
    /// The chosen video is stored in a way Foundling can't learn from reliably.
    RepairReferenceUnsupported,
    /// The file to repair isn't an MP4, MOV or AVI video with media data.
    RepairNotMovie,
    /// The chosen video was recorded with other settings or another camera.
    RepairMismatch,
    /// Nothing in the file is video Foundling can rebuild.
    RepairNothingFound,
    /// Part of the file to repair couldn't be read from the drive.
    RepairUnreadable,
    /// Repairing was stopped; nothing was left behind.
    RepairStopped,

    /// A message from a newer Foundling that this one doesn't know.
    #[serde(other)]
    Unknown,
}

/// The name of a fact a preview shows ("Length: 1:23").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactLabel {
    Title,
    Author,
    Artist,
    From,
    To,
    Subject,
    Date,
    Pages,
    Sheets,
    Slides,
    Length,
    Picture,
    Video,
    /// A fact from a newer Foundling that this one doesn't know.
    #[serde(other)]
    Other,
}

impl FactLabel {
    /// Every label but `Other`.
    pub const ALL: [FactLabel; 13] = [
        Self::Title,
        Self::Author,
        Self::Artist,
        Self::From,
        Self::To,
        Self::Subject,
        Self::Date,
        Self::Pages,
        Self::Sheets,
        Self::Slides,
        Self::Length,
        Self::Picture,
        Self::Video,
    ];

    pub fn english(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Author => "Author",
            Self::Artist => "Artist",
            Self::From => "From",
            Self::To => "To",
            Self::Subject => "Subject",
            Self::Date => "Date",
            Self::Pages => "Pages",
            Self::Sheets => "Sheets",
            Self::Slides => "Slides",
            Self::Length => "Length",
            Self::Picture => "Picture",
            Self::Video => "Video",
            Self::Other => "Other",
        }
    }

    /// The label for its English name (as the previews name their facts).
    pub fn from_english(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.english() == name)
    }
}

impl DriveKind {
    /// "memory card", "USB stick", "external SSD": the kind in an English
    /// sentence.
    pub fn english(self) -> &'static str {
        match self {
            Self::SdCard => "memory card",
            Self::UsbStick => "USB stick",
            Self::ExternalSsd => "external SSD",
            Self::ExternalHdd => "external hard drive",
            Self::InternalSsd => "internal SSD",
            Self::InternalHdd => "internal hard drive",
            Self::Image => "disk image",
            Self::Unknown => "drive",
        }
    }
}

/// What kind of file system a name from the drive list or the plan is,
/// for wording ("the Linux drive's own records").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsFamily {
    /// ext2, ext3, ext4, Btrfs, XFS.
    Linux,
    /// APFS, Mac OS Extended.
    Mac,
    /// BitLocker, LUKS, VeraCrypt, TrueCrypt, FileVault: encrypted, opened with its key.
    Encrypted,
    /// exFAT, FAT32, NTFS and anything else.
    Other,
}

impl FsFamily {
    /// The family of a file system as the session names it ("ext4",
    /// "APFS", "Mac OS Extended", "BitLocker", "LUKS2", "VeraCrypt", "exFAT").
    pub fn of(name: &str) -> Self {
        let n = name.to_ascii_lowercase();
        if n.starts_with("ext") || n == "btrfs" || n == "xfs" {
            Self::Linux
        } else if n == "apfs" || n.starts_with("mac os") || n.starts_with("hfs") {
            Self::Mac
        } else if n.starts_with("bitlocker")
            || n.starts_with("luks")
            || n.starts_with("veracrypt")
            || n.starts_with("truecrypt")
            || n == "filevault"
        {
            Self::Encrypted
        } else {
            Self::Other
        }
    }
}

/// "photos", "photos and videos", or "files", in English.
pub fn english_things(things: &[FileKind]) -> String {
    let mut words: Vec<&str> = Vec::new();
    for k in things {
        let w = match k {
            FileKind::Photo => "photos",
            FileKind::Video => "videos",
            FileKind::Audio => "music and recordings",
            FileKind::Document => "documents",
            FileKind::Archive => "archives",
            FileKind::Other => "files",
        };
        if !words.contains(&w) {
            words.push(w);
        }
    }
    match words.as_slice() {
        [] => "files".into(),
        [a] => (*a).into(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// "1 small area", "12 small areas".
fn areas(n: u64) -> String {
    if n == 1 { "1 small area".into() } else { format!("{n} small areas") }
}

/// "1 error", "3 errors".
fn errors(n: u64) -> String {
    if n == 1 { "1 error".into() } else { format!("{n} errors") }
}

impl Message {
    /// Several messages as one paragraph (just the message when there's one).
    pub fn sentences(mut parts: Vec<Message>) -> Self {
        if parts.len() == 1 { parts.remove(0) } else { Self::Sentences { parts } }
    }

    /// The English wording: for the command line, logs and the help summary.
    pub fn english(&self) -> String {
        use Message as M;
        let s: &str = match self {
            M::Sentences { parts } => {
                return parts.iter().map(Message::english).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
            }

            M::PlanDontSearch => "Better not to search this drive",
            M::PlanGoodChance { things } => {
                return format!("A good chance of getting your {} back", english_things(things));
            }
            M::PlanFairChance { things } => {
                return format!("A fair chance of getting your {} back", english_things(things));
            }
            M::PlanLowChance => "Chances are low, but it's worth a try",

            M::PhoneStorage => "A phone's built-in storage can't be scanned from a computer.",
            M::NoisesTurnOff => "Turn it off now: those noises usually mean a mechanical failure.",
            M::NotDetected => "Foundling can only work with a drive the computer can see.",
            M::Struggling => "The drive is struggling, so copy it once and recover from the copy.",
            M::DeletedUnused => "Good chances: deleted files usually stay intact until something new is saved.",
            M::DeletedUsedALittle => "Fair chances: some deleted files may have been overwritten by the new ones.",
            M::DeletedUsedALot => "Some files will have been overwritten, but many can usually still be found.",
            M::FullFormat => "A full format usually overwrites the whole drive, so chances are low.",
            M::QuickFormatUnused => "Good chances: a quick format leaves the files themselves in place.",
            M::FormatThenUsed => {
                "Using it after the format overwrote the old folder records, so most files will be found by content, \
                 without their names."
            }
            M::IndexDamaged => "The filesystem's index is damaged, but the files are usually still there.",
            M::LookEverywhere => "Foundling will look everywhere: the filesystem, lost folders and file contents.",
            M::SystemDrive => {
                "Your computer is running from this drive, so it keeps writing to it (and, on an SSD, erasing)."
            }
            M::NoFileSystem => {
                "Foundling couldn't find a file system it can read, so it will look for files by their content. \
                 They come back without their names."
            }

            M::PhoneEncrypted => {
                "Modern phones encrypt their storage and only expose files through a media connection (MTP), not as \
                 a disk."
            }
            M::PhoneCheckRecentlyDeleted => {
                "Check the phone's \"Recently deleted\" album and your cloud backup (Google Photos, iCloud, \
                 OneDrive) first."
            }
            M::PhoneTakeCardOut => "If the phone has a memory card, take the card out and scan that instead.",
            M::NoisesEveryMinute => "Every minute it runs can scratch the platters and destroy more data.",
            M::NoisesLab => {
                "Software can't fix this. A professional recovery lab can often save the data if you stop now."
            }
            M::NoisesBeepCable => {
                "For an external drive that beeps, first try a different cable and power supply. A weak USB port is \
                 a common cause."
            }
            M::NotDetectedTryPort => "Try another USB port, cable, card reader or computer.",
            M::NotDetectedLab => {
                "If it still doesn't appear, the electronics or controller have probably failed. That needs a \
                 recovery lab."
            }
            M::StrugglingImageFirst => {
                "Each read stresses a failing drive. Make an image first and do everything else on the image."
            }
            M::FullFormatZeros => {
                "Since Windows Vista, a full format writes zeros everywhere. Camera \"low-level\" formats often do \
                 the same. A deep scan will tell for sure."
            }
            M::QuickFormatNames => {
                "Folders below the top level usually come back with their names. Files that sat at the very top \
                 level lose their names and are found by content."
            }
            M::DontFormat => "Don't click \"Format\" or let a repair tool \"fix\" it. That can make things much worse.",
            M::SsdTrim => {
                "This is an SSD with TRIM. It usually erases deleted data by itself within minutes, so recovery is \
                 often impossible. Check backups and the Trash first."
            }
            M::ShutDownNow => {
                "Shut the computer down now, then scan this drive from another computer, or start this one from a \
                 Linux live USB stick and run Foundling from there."
            }
            M::SsdCopyFirst => {
                "Copy it first and recover from the copy: once it's copied, nothing can erase what's left. Blank \
                 areas don't take up space in the copy."
            }
            M::RecoverToOtherDriveInternal => {
                "Recover to a different drive (a USB stick or external disk), never to this computer's own disk."
            }
            M::RecoverToOtherDrive => "Stop using it until recovery is done, and recover to a different drive.",
            M::BitLockerNeedsKey => {
                "This drive is locked with BitLocker. When the search starts, Foundling asks for its 48-digit \
                 recovery key (or its password). Without it, nothing on the drive can be found."
            }
            M::LuksNeedsKey => {
                "This drive is encrypted (LUKS). When the search starts, Foundling asks for its password. Without \
                 it, nothing on the drive can be found."
            }
            M::HeadlineAndAdvice { headline, advice } => {
                let advice = advice.as_ref().map(|a| a.english()).unwrap_or_default();
                return format!("{}. {advice}", headline.english()).trim().to_string();
            }

            M::HealthNeedsPermission => "Foundling can check this drive's health once it has permission",
            M::HealthNoTool => "This drive's health can't be checked on this computer",
            M::HealthInstallSmartmontools => "Installing smartmontools lets Foundling ask drives how they are.",
            M::HealthNotReported { kind } => match kind {
                DriveKind::SdCard => "Memory cards can't report their health",
                DriveKind::UsbStick => "USB sticks can't report their health",
                _ => "This drive doesn't report its health",
            },
            M::HealthFailing => "This drive reports that it is failing",
            M::HealthFailingAdvice => {
                "Copy it first, so it only has to be read once, and don't use it for anything else. Replace it once \
                 your files are safe."
            }
            M::HealthWorn => "This drive is showing signs of wear",
            M::HealthWornAdvice => "Copying it first is the gentlest way to recover from it. Plan to replace it.",
            M::HealthGood => "The drive reports no problems",
            M::HealthGoodSlowAdvice => "If reading is slow, try another cable or port.",
            M::SmartCheckFailed => "The drive's own check says it is failing.",
            M::PendingAreas { n } => {
                let verb = if *n == 1 { "is" } else { "are" };
                return format!("{} couldn't be read and {verb} waiting to be replaced.", areas(*n));
            }
            M::UnreadableAreas { n } => return format!("The drive found {} it can't read.", areas(*n)),
            M::MemoryErrors { n } => {
                return format!("The drive has had {} reading or writing its memory.", errors(*n));
            }
            M::ReliabilityDegraded => "The drive reports that its reliability is degraded.",
            M::SwitchedToReadOnly => "The drive has switched itself to read-only to protect your data.",
            M::TooHot => "The drive is running too hot.",
            M::UncorrectedErrors { n } => return format!("The drive has reported {} it couldn't correct.", errors(*n)),
            M::ReplacedAreas { n } => {
                let a = areas(*n);
                let mut c = a.chars();
                let a: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
                return format!("{a} had to be replaced with spares.");
            }
            M::SpareAlmostGone => "The drive has almost run out of spare space for worn-out areas.",
            M::LifeUsed { percent } => return format!("The drive has used {percent}% of its rated life."),
            M::ConnectionErrors { n } => {
                return format!(
                    "There have been {} on the connection. A different cable or port may help; the drive itself may \
                     be fine.",
                    errors(*n)
                );
            }

            M::ReadStruggling => {
                "This drive is having real trouble: many parts can't be read, or reading them is very slow. Each \
                 extra read can make a failing drive worse. Stop now and copy it first, so it only has to be read \
                 once."
            }
            M::ReadSkippingWhileCopying => {
                "Some parts of this drive can't be read. Foundling copies everything it can and skips those parts, \
                 so the drive only has to be read once. Files that use them may come back damaged."
            }
            M::ReadSlow => {
                "This drive is reading very slowly in places, which can be a sign that it is wearing out. Foundling \
                 carries on."
            }
            M::ReadSkipping => {
                "Some small parts of this drive can't be read. Foundling skips them and carries on. Files that use \
                 those parts may come back damaged."
            }

            M::ProtectTrimBlocked => "Erasing (TRIM) blocked",
            M::ProtectNoAutomount => "Won't be opened by the computer on its own",
            M::ProtectUnmounted => "Closed in the computer (unmounted)",
            M::ProtectReadOnly => "Set to read-only",
            M::ProtectSystemTrimOff => "Erasing (TRIM) paused for the whole computer",
            M::ProtectUntilUnplugged => "Until you unplug it or restart the computer",
            M::ProtectAlready => "Already the case",
            M::ProtectNeedsAdmin => "Needs administrator rights",
            M::ProtectNotPossible => "Not possible on this system",
            M::ProtectFailed => "It didn't work",

            M::LockedBitLocker { recovery_key, password } => {
                let how = match (recovery_key, password) {
                    (true, true) => "its 48-digit recovery key or its password",
                    (false, true) => "its password",
                    _ => "its 48-digit recovery key",
                };
                return format!(
                    "This drive is locked with BitLocker, Windows' drive encryption. {NOISE} With {how}, Foundling can \
                     read it."
                );
            }
            M::LockedBitLockerPaused => {
                "This drive uses BitLocker, Windows' drive encryption, but its protection is paused, so Foundling \
                 can read it without a key."
            }
            M::LockedLuks => {
                return format!(
                    "This drive is encrypted with LUKS, Linux's disk encryption. {NOISE} With its password (the one \
                     asked for when the computer starts or the drive is plugged in), Foundling can read it."
                );
            }
            M::LockedVeraCrypt => {
                return format!(
                    "It's encrypted with VeraCrypt or TrueCrypt. {NOISE} With its password, Foundling can read it."
                );
            }
            M::LockedUnsupported { scheme } => {
                return format!(
                    "This drive is encrypted ({scheme}) in a way Foundling can't unlock yet, even with its key."
                );
            }
            M::StaysLocked => {
                "It stays locked. Without its key its contents look like random noise, so nothing on it can be \
                 found, not even by searching by content."
            }
            M::UnlockWrongKey => "That key doesn't unlock this drive. Check it and try again.",
            M::UnlockNeedsKey => "This drive is locked; it needs its key.",
            M::RecoveryKeyLength { digits } => {
                return format!("A BitLocker recovery key has 48 digits, in 8 groups of 6; this has {digits}.");
            }
            M::RecoveryKeyNotDigits => "A BitLocker recovery key has only digits (and dashes between the groups).",
            M::RecoveryKeyTypo { group } => {
                return format!("Group {group} of the recovery key has a typo: check those 6 digits.");
            }
            M::NoRecoveryKey => "This BitLocker drive has no recovery key, only other ways to unlock it.",
            M::NoPassword => "This BitLocker drive has no password. It needs its 48-digit recovery key.",
            M::UnlockUnsupported => "Foundling can't unlock this kind of encryption yet, even with the right key.",
            M::UnlockDamaged => "The drive's encryption information is damaged, so it can't be unlocked.",
            M::UnlockUnreadable => "Part of the drive's encryption information can't be read.",

            M::VersionMismatch => {
                "This window and Foundling's drive reader are different versions. Reinstall Foundling."
            }
            M::DriveNotInList => "That drive isn't in the list any more.",
            M::AlreadySearching => "A search is already running. Stop it before starting another.",
            M::AlreadySaving => "Foundling is already saving files. Wait until that's done.",
            M::NoSearchWaitingForKey => "There's no search waiting for a key. Start the search again.",
            M::DriveGone => "That drive isn't connected any more. Plug it back in and try again.",
            M::DriveDisconnected => "The drive isn't connected any more. Plug it back in and try again.",
            M::NotAnImage => "That's a drive, not a disk image. Pick it from the list instead.",
            M::ImageEmpty => "That file is empty, so there's nothing in it to search.",
            M::CantPutBack => {
                "Foundling couldn't put the drive fully back to normal. Unplugging it and plugging it back in, or \
                 restarting the computer, does that."
            }
            M::SystemRecordsUnavailable => {
                "Foundling couldn't read any file records. Try a deeper search to look for files by their contents."
            }
            M::SystemDriveRefused => {
                "Your computer is running from this drive, so it keeps writing to it. Shut the computer down, then \
                 search this drive from another computer."
            }
            M::DriveStillOpen => {
                "The drive is still open in another program. Close any windows that show its files, then try again."
            }
            M::NotSameDrive { kind } => {
                return format!(
                    "This doesn't look like the same {} as last time, or something on it has changed since. \
                     Foundling can't carry on that search. Start a new one instead.",
                    kind.english()
                );
            }
            M::NeedsAdminToRead => "Foundling needs administrator rights to read this drive.",
            M::CantOpenDrive => "Foundling couldn't open the drive.",
            M::CopyExists => {
                "There's already a file with that name where the copy should go. Choose another name or place."
            }
            M::CopyOfOtherDrive => {
                "The copy already there is of a different drive. Choose another name or place for this copy."
            }
            M::CopySourceGone => {
                "The drive went away during the copy. Plug it back in and start again: the copy carries on where it \
                 stopped."
            }
            M::CopyMapDamaged => {
                "The record of how far the copy got is damaged, so Foundling can't carry on with it. Choose a new \
                 name for the copy."
            }
            M::CopyNoSpace => {
                "There isn't enough free space for the copy. Choose a place with more room: the copy carries on \
                 where it stopped."
            }
            M::CopyCantWrite => "Foundling couldn't write the copy. Check that the place you chose is still connected.",
            M::CopyOnSameDrive => "The copy can't go on the drive you're recovering. Choose a place on another drive.",
            M::CopyUnreadable => "Foundling couldn't read the copy it just made.",
            M::SaveOntoSource => {
                "You can't save onto the drive you're recovering from: that could overwrite the very files you want \
                 back. Choose another place."
            }
            M::SaveNotAllowed => "Foundling isn't allowed to save there. Choose another place.",
            M::SaveCantMakeFolder => "Foundling couldn't make a folder there. Check that the place is still connected.",
            M::NotYoursToRead => {
                "Foundling can only search drives in its list, or image files that belong to you. Choose one of \
                 those."
            }
            M::NotYoursToWrite => {
                "Foundling can only save into your own folders or onto a drive in the list. Choose another place."
            }
            M::ImageUnsupported { file } => {
                return format!(
                    "Foundling can't open {file}: it's a kind of disk image, or uses a feature, that Foundling \
                     doesn't read yet."
                );
            }
            M::ImageDamaged { file } => return format!("{file} is damaged, so Foundling can't open it."),
            M::ImageMissingPart { file, missing } => {
                return format!(
                    "{file} needs {missing}, which isn't in the same folder. Put it next to {file} and try again."
                );
            }
            M::ImageUnreadable { file } => return format!("Foundling couldn't read {file}."),
            M::FolderNoDiskImages => "No multi-disk NAS or RAID disk images were found in that folder.",
            M::HelperStopped => {
                "The part of Foundling that reads the drive stopped unexpectedly. Nothing was written to your \
                 drive. Please try again."
            }
            M::LostContact => {
                "Foundling lost contact with the part that reads drives. Close Foundling and open it again. Nothing \
                 was written to your drive."
            }
            M::StorageTooFew { found, needed } => {
                return format!(
                    "Only {found} of the {needed} disks this storage needs are connected, so it can't be read yet. \
                     Connect the others too, all at the same time."
                );
            }
            M::StorageUnsupported => {
                "This storage is set up in a way Foundling can't read yet, such as thin volumes or a change of RAID \
                 layout that never finished. Nothing was written to its disks."
            }
            M::StorageDisagree => {
                "The disks of this storage don't agree with each other, so Foundling won't guess how to put them \
                 together. Check that the right disks are connected. Nothing was written to them."
            }

            M::SaveFailedNoRoom => "There's no room left where you're saving.",
            M::SaveFailedNotAllowed => "Foundling isn't allowed to save there.",
            M::SaveFailedReadOnly => "That place can't be written to.",
            M::SaveFailedUnreadable => "It couldn't be read from the drive.",
            M::SaveFailedOther => "It couldn't be saved.",
            M::SavedWithGaps => "Saved, but part of it couldn't be read. That part is left blank.",
            M::NotSavedEncrypted => {
                "Not saved: encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted \
                 it."
            }
            M::NotSavedCompressed => "Not saved: it's stored in a way Foundling can't read yet.",

            M::EjectNotRemovable => "This drive can't be ejected from here.",
            M::EjectFailed => {
                "Foundling couldn't eject the drive. Use your computer's own Eject option before unplugging it."
            }

            M::VideoNoPicture => {
                "Foundling can't show a picture from this kind of video yet, so here is what it says about itself."
            }

            M::RepairReferenceUnreadable => "Foundling couldn't open the video you chose. Choose another one.",
            M::RepairReferenceNotMovie => {
                "The video you chose doesn't play either, or isn't an MP4, MOV or AVI video. Choose one that plays."
            }
            M::RepairReferenceCodec => {
                "Foundling can't learn from the kind of video you chose. It repairs H.264, HEVC, AV1, ProRes and \
                 Motion JPEG videos, which most cameras and phones record."
            }
            M::RepairReferenceUnsupported => {
                "Foundling can't learn reliably from the way the video you chose is stored. Try another video from \
                 the same camera or phone."
            }
            M::RepairNotMovie => "This file isn't a video Foundling can repair.",
            M::RepairMismatch => {
                "The video you chose was recorded with other settings, or on another camera or phone. Choose one \
                 recorded on the same camera or phone with the same settings, such as the same resolution and frame \
                 rate."
            }
            M::RepairNothingFound => {
                "Foundling found nothing in this file it can rebuild a video from. It may have been overwritten."
            }
            M::RepairUnreadable => "Part of this file couldn't be read, so it can't be repaired.",
            M::RepairStopped => "Repairing was stopped. Nothing was saved.",

            M::Unknown => "Something happened that this version of Foundling can't describe.",
        };
        s.to_string()
    }
}

/// Part of what the encrypted drives' messages say.
const NOISE: &str = "Without its key, everything on it looks like random noise, so Foundling can't find anything on \
                     it, not even by searching by content.";

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.english())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn english_wording() {
        assert_eq!(
            Message::PendingAreas { n: 12 }.english(),
            "12 small areas couldn't be read and are waiting to be replaced."
        );
        assert_eq!(
            Message::PendingAreas { n: 1 }.english(),
            "1 small area couldn't be read and is waiting to be replaced."
        );
        assert_eq!(Message::ReplacedAreas { n: 8 }.english(), "8 small areas had to be replaced with spares.");
        assert_eq!(
            Message::PlanGoodChance { things: vec![FileKind::Photo, FileKind::Video, FileKind::Document] }.english(),
            "A good chance of getting your photos, videos and documents back"
        );
        assert_eq!(Message::PlanFairChance { things: vec![] }.to_string(), "A fair chance of getting your files back");
        let h = Message::HeadlineAndAdvice {
            headline: Box::new(Message::HealthFailing),
            advice: Some(Box::new(Message::HealthFailingAdvice)),
        };
        assert!(h.english().starts_with("This drive reports that it is failing. Copy it first,"));
        let s = Message::sentences(vec![Message::DeletedUnused, Message::NoFileSystem]);
        assert!(s.english().starts_with("Good chances: deleted") && s.english().ends_with("without their names."));
        assert_eq!(Message::sentences(vec![Message::TooHot]), Message::TooHot);
        assert!(Message::LockedLuks.english().contains("random noise"));
        assert!(Message::LockedVeraCrypt.english().contains("VeraCrypt or TrueCrypt"));
        assert_eq!(FactLabel::from_english("Pages"), Some(FactLabel::Pages));
        assert_eq!(FactLabel::from_english("Pagez"), None);
    }

    #[test]
    fn on_the_wire() {
        let m = Message::PendingAreas { n: 12 };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"msg":"pending_areas","n":12}"#);
        assert_eq!(serde_json::from_str::<Message>(&s).unwrap(), m);
        let nested =
            Message::Sentences { parts: vec![Message::TooHot, Message::NotSameDrive { kind: DriveKind::SdCard }] };
        let s = serde_json::to_string(&nested).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&s).unwrap(), nested);
        // From a newer helper: known as "something", not an error.
        let newer: Message = serde_json::from_str(r#"{"msg":"brand_new_thing","n":3}"#).unwrap();
        assert_eq!(newer, Message::Unknown);
        let label: FactLabel = serde_json::from_str(r#""lens""#).unwrap();
        assert_eq!(label, FactLabel::Other);
    }

    #[test]
    fn file_system_families() {
        assert_eq!(FsFamily::of("ext4"), FsFamily::Linux);
        assert_eq!(FsFamily::of("Btrfs"), FsFamily::Linux);
        assert_eq!(FsFamily::of("XFS"), FsFamily::Linux);
        assert_eq!(FsFamily::of("APFS"), FsFamily::Mac);
        assert_eq!(FsFamily::of("Mac OS Extended"), FsFamily::Mac);
        assert_eq!(FsFamily::of("LUKS2"), FsFamily::Encrypted);
        assert_eq!(FsFamily::of("BitLocker To Go"), FsFamily::Encrypted);
        assert_eq!(FsFamily::of("VeraCrypt"), FsFamily::Encrypted);
        assert_eq!(FsFamily::of("TrueCrypt"), FsFamily::Encrypted);
        assert_eq!(FsFamily::of("FileVault"), FsFamily::Encrypted);
        assert_eq!(FsFamily::of("exFAT"), FsFamily::Other);
    }
}
