//! The contract between Foundling's window and the part that reads drives.
//!
//! The window never touches a drive itself. It sends [`Command`]s and
//! receives [`Event`]s over a [`Connection`]. The other end is either a
//! thread in the same process (`foundling_session::in_process`) or a
//! privileged helper process (`foundling_ipc`), and the window can't tell
//! the difference. Every type here is serde-serializable so the helper can
//! carry them as JSON lines.
//!
//! One connection runs one recovery at a time. Replies carry no request ids:
//! each command has a matching event (or `Error`), except Pause, Resume,
//! Stop, CancelSave and CancelRepair when there is nothing to act on, which
//! are ignored.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};

use serde::{Deserialize, Serialize};

mod message;
pub use message::{FactLabel, FsFamily, Message, english_things};

/// Bumped on any incompatible change. The helper and the window must match.
/// 4: texts for the person are [`Message`]s, not English sentences.
/// 5: repairing videos ([`Command::RepairVideo`]) and [`FoundItem::repairable`].
/// 6: [`FoundItem::earlier_version`].
/// 7: storage put together from several disks ([`DriveInfo::group`]).
/// 8: [`Storage::Btrfs`] and [`Storage::Raid`].
/// 9: [`Storage::Xfs`].
/// 10: safe drive eject ([`Command::Eject`], [`Event::Ejected`], [`Event::EjectFailed`]).
/// 11: standalone video file repair ([`Command::RepairVideoFile`]), manual
/// cleanup ([`Command::Unprotect`], [`Event::Unprotected`]), scan toggles on
/// [`StartScan`] and [`FoundItem::name_only`].
/// 12 adds [`ItemState::Unverified`] to the results sent by the helper.
/// 13: a separate, opt-in command to read the running system drive.
pub const PROTOCOL_VERSION: u32 = 13;

/// Sentinel item id used in `RepairProgress`, `Repaired`, and `RepairFailed`
/// for [`Command::RepairVideoFile`].
pub const STANDALONE_REPAIR_ITEM: ItemId = ItemId(u32::MAX);

/// Both ends of a session, as seen from the window.
#[derive(Debug)]
pub struct Connection {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
    /// Whether the other end can protect drives (runs as root/administrator).
    pub privileged: bool,
}

// ---------------------------------------------------------------- drives

/// Opaque drive identity: the path to open (`/dev/sdb`,
/// `\\.\PhysicalDrive2`, `/dev/disk4`) or an image file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DriveId(pub PathBuf);

/// What a drive looks like to a person. Chooses the icon and the wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveKind {
    SdCard,
    UsbStick,
    ExternalSsd,
    ExternalHdd,
    InternalSsd,
    InternalHdd,
    /// An image file made earlier.
    Image,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    pub id: DriveId,
    /// Vendor and model, e.g. "SanDisk Extreme", or just the brand
    /// ("Samsung") when the model is a bare part number. Empty when nothing
    /// useful is known: the window names it by its size and kind. Never a
    /// device path.
    pub name: String,
    pub kind: DriveKind,
    pub size: u64,
    /// Volume names, e.g. ["EOS_DIGITAL"].
    pub labels: Vec<String>,
    /// File systems seen, by their own names: "exFAT", "NTFS", "ext4",
    /// "APFS", "Mac OS Extended", "BitLocker", "LUKS" (see [`FsFamily`]).
    pub file_systems: Vec<String>,
    /// The computer is running from this drive. Never unmount it or try to lock it.
    pub system: bool,
    /// Open (mounted) in the computer right now.
    pub in_use: bool,
    /// Storage made of several disks: this entry is one (Foundling puts
    /// it together), or this disk is part of one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<DriveGroup>,
}

/// How a NAS or a Linux computer spread its storage over disks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    /// Linux software RAID (md), with or without LVM on it: what NAS boxes
    /// (Synology, QNAP, ReadyNAS, …) use.
    Nas,
    /// LVM volumes on plain disks, as many Linux computers have.
    Lvm,
    /// One Btrfs file system spread over several disks (its own RAID).
    Btrfs,
    /// A PC's RAID set up in its firmware (Intel RST/Matrix, or SNIA DDF
    /// as some Dell and LSI controllers write it).
    Raid,
    /// An XFS file system with its realtime device on another disk.
    Xfs,
}

/// What a drive entry has to do with storage made of several disks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "group", rename_all = "snake_case")]
pub enum DriveGroup {
    /// Put together by Foundling, read-only, from its disks.
    Assembled {
        storage: Storage,
        /// The RAID level (0, 1, 4, 5, 6, 10) when known.
        level: Option<u8>,
        /// Disks found, and disks it has (0 when not known yet: it is
        /// known once Foundling may read the disks).
        found: u32,
        of: u32,
        /// Disks left out because they're out of date.
        stale: u32,
    },
    /// One of the disks of such storage. `complete`: the storage itself
    /// is in the list.
    Member { storage: Storage, complete: bool },
}

/// What a connected phone or camera is, as far as the computer can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneKind {
    /// An iPhone or iPad (Apple's USB vendor id).
    Iphone,
    /// A phone or tablet sharing its files over USB (MTP), usually Android.
    Android,
    /// A camera (or a phone set to "PTP") sharing its photos over USB.
    Camera,
}

/// A phone, tablet or camera plugged in by USB that shares its files in a
/// way no program can search (MTP, PTP, Apple's own protocol). It isn't a
/// drive: the window explains what to do instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneInfo {
    /// What the device calls itself, e.g. "Pixel 8" or "iPhone". May be
    /// empty: the window then names it by its kind.
    pub name: String,
    pub kind: PhoneKind,
}

/// A place recovered files can be saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveTarget {
    /// Folder the new "Foundling/Recovered <date>" folder goes into.
    pub path: PathBuf,
    /// Name to show: the volume's name ("Backup"). Empty for the home folder.
    pub name: String,
    pub kind: DriveKind,
    pub free: u64,
    /// The drive this folder lives on, if known.
    pub drive: Option<DriveId>,
    /// The person's home folder: the window names it.
    #[serde(default)]
    pub home: bool,
}

// ---------------------------------------------------------------- intake

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhatHappened {
    Deleted,
    Formatted,
    WontOpen,
    NotSure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhenHappened {
    Today,
    ThisWeek,
    ThisMonth,
    LongerAgo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Photo,
    Video,
    Audio,
    Document,
    Archive,
    Other,
}

/// "Has anything been saved to it since?" The best single predictor of
/// what's still there: new files can land exactly where the lost ones were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsedSince {
    No,
    #[default]
    NotSure,
    ALittle,
    ALot,
}

/// The answers from the "What happened?" screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    pub what: WhatHappened,
    pub when: WhenHappened,
    /// Only asked for deleted and formatted. `NotSure` otherwise.
    #[serde(default)]
    pub used_since: UsedSince,
    /// Empty means everything.
    pub matters: Vec<FileKind>,
}

// ---------------------------------------------------------------- plan

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outlook {
    Good,
    Fair,
    Poor,
}

/// One line of the plan, in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStep {
    Protect,
    /// Copy to an image first (offered; on by default when recommended).
    CopyFirst {
        recommended: bool,
    },
    QuickCheck,
    /// Read the file system for deleted files ([`PlanSummary::file_system`]
    /// names it, like "exFAT").
    FileSystem,
    /// Search free space by content.
    ContentSearch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub drive: DriveId,
    pub outlook: Outlook,
    /// One sentence: "A good chance of getting your photos back".
    pub headline: Message,
    /// Why, in plain words (often [`Message::Sentences`]).
    pub explanation: Message,
    /// Extra advice lines, most important first.
    pub advice: Vec<Message>,
    pub steps: Vec<PlanStep>,
    /// File system that will be read, e.g. "exFAT", if one was found.
    pub file_system: Option<String>,
    /// False when Foundling recommends not scanning (e.g. the startup drive).
    pub proceed: bool,
    /// Rough duration of the whole job, in seconds.
    pub estimate_secs: u64,
}

// ---------------------------------------------------------------- running

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartScan {
    pub drive: DriveId,
    pub answers: Answers,
    /// Protect the drive (TRIM block, no automount, unmount, read-only).
    pub protect: bool,
    /// Copy the drive to this image file first, then scan the copy.
    pub image_to: Option<PathBuf>,
    /// Search by content even when the quick check finds the free space of
    /// a self-erasing (TRIM) drive already blank. Without it, such a job
    /// ends right after `BlankCheck` (see [`Command::Start`]).
    #[serde(default)]
    pub search_anyway: bool,
    /// Carry on a search that was cut short (the app closed or crashed),
    /// from a [`Checkpoint`] the window kept.
    #[serde(default)]
    pub resume: Option<ResumeFrom>,
    /// Also list files that weren't deleted.
    #[serde(default)]
    pub include_live: bool,
    /// Also list overwritten files whose data space was reused (names only).
    #[serde(default)]
    pub include_overwritten: bool,
    /// Copy the drive into `image_to` only, then finish without scanning.
    #[serde(default)]
    pub image_only: bool,
}

impl StartScan {
    /// Only deleted files. No protection, imaging, or saved search on a live disk.
    pub fn system(drive: DriveId, answers: Answers) -> Self {
        Self {
            drive,
            answers,
            protect: false,
            image_to: None,
            image_only: false,
            search_anyway: false,
            resume: None,
            include_live: false,
            include_overwritten: false,
        }
    }
}

/// Enough about a drive to tell, later, whether it's the same one and
/// unchanged: its size, serial number and model as the system reports
/// them, and a hash of its first 64 KiB (partition table and boot sectors).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFingerprint {
    pub size: u64,
    pub serial: Option<String>,
    pub model: Option<String>,
    /// FNV-1a (64-bit) of the first 64 KiB, as 16 hex digits.
    pub head: String,
}

/// Where a file found by content lies: which area of the search by content
/// (in the order the job searches them) and its pieces on that area's
/// source, as (offset, length) pairs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundSpot {
    pub area: u32,
    pub extents: Vec<(u64, u64)>,
}

/// How far a search has got, for carrying it on after a restart. The
/// session sends one when the job starts (with `done: 0`, or the earlier
/// job's `done` when carrying it on), then every few seconds while
/// searching by content. `spots` lists only the files found
/// by content since the previous checkpoint of the same job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub fingerprint: DriveFingerprint,
    pub phase: Phase,
    /// Bytes of the search by content done, of `total`.
    pub done: u64,
    pub total: u64,
    pub spots: Vec<FoundSpot>,
}

/// What a new job needs to carry on from where an earlier one stopped.
/// The file system is read again (it's quick and gives back the deleted
/// files with their names); files already found by content are checked
/// again where they lie; the search by content continues from `done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeFrom {
    /// The drive must still match it, or the job refuses to carry on.
    pub fingerprint: DriveFingerprint,
    pub done: u64,
    pub spots: Vec<FoundSpot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Protecting,
    Copying,
    QuickCheck,
    FileSystem,
    ContentSearch,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepOutcome {
    Done,
    NotNeeded,
    NeedsAdmin,
    Unsupported,
    Failed,
}

/// One line of the protection checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectLine {
    /// "Erasing (TRIM) blocked".
    pub text: Message,
    pub outcome: StepOutcome,
    /// "Until you unplug it or restart the computer", or why it didn't work.
    pub note: Option<Message>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// Name, folder and contents intact as far as Foundling can tell.
    Complete,
    /// Found by content: original name and folder are lost.
    NameLost,
    /// Saveable, but there is insufficient evidence for a complete file.
    Unverified,
    /// Part of it was overwritten or couldn't be read.
    MayBeDamaged,
}

/// A recoverable file, as the results screen shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundItem {
    /// Start of the file system on its source, when known.
    #[serde(default)]
    pub volume_offset: Option<u64>,
    pub id: ItemId,
    pub kind: FileKind,
    pub name: String,
    /// Original folder ("DCIM/100CANON"), or `None` when found by content.
    pub folder: Option<String>,
    pub size: u64,
    pub state: ItemState,
    /// When it was taken or last changed, ISO 8601 local time without zone
    /// ("2026-06-14T15:02:11"), if known.
    pub date: Option<String>,
    pub camera: Option<String>,
    /// A small preview image (thumbnail cache, app icon), hidden by default.
    pub tiny: bool,
    /// Stored in pieces that Foundling found and put back together.
    #[serde(default)]
    pub reassembled: bool,
    /// How many pieces, when `reassembled` (2 or more; 0 from older
    /// sessions, which knew only two).
    #[serde(default)]
    pub pieces: u32,
    /// Its name was matched to it by where it was stored, not read from a
    /// record that links the two: likely, but a guess.
    #[serde(default)]
    pub name_guessed: bool,
    /// A movie (MP4/MOV or AVI) that won't play as it is: its index is lost or
    /// damaged. It can be repaired with a video that plays, recorded on the
    /// same camera or phone with the same settings ([`Command::RepairVideo`]).
    #[serde(default)]
    pub repairable: bool,
    /// An earlier version of the file, from a copy of the drive Windows
    /// kept (a shadow copy): when that copy was made, ISO 8601 like
    /// [`Self::date`] (empty when unknown). The file may also be on the
    /// drive as it is now, as an item of its own.
    #[serde(default)]
    pub earlier_version: Option<String>,
    /// Its original data space was reused, so only its name and metadata
    /// remain (`Recoverability::NameOnly`).
    #[serde(default)]
    pub name_only: bool,
}

/// What repairing a video kept, for the person. A repaired video is a new
/// file whose index Foundling rebuilt: it is never called whole or checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairResult {
    /// The repaired copy: a new file in `folder`.
    pub file: PathBuf,
    pub folder: PathBuf,
    /// How long the video kept lasts, in milliseconds (timed like the
    /// video the person chose).
    pub kept_ms: u64,
    /// About how long the whole recording was, judged by how much of its
    /// data was kept.
    pub total_ms: u64,
    /// All of the recording's data was kept (up to where the camera stopped
    /// writing). Otherwise part of it didn't check out and was left out.
    pub whole: bool,
    /// The sound couldn't be rebuilt: the copy has no sound.
    pub silent: bool,
    /// Other parts the camera records beside picture and sound (timecode,
    /// sensor data) that were left out.
    pub left_out: u32,
}

/// Raw thumbnail pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    pub item: ItemId,
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, `width * height * 4` bytes. Base64 on the wire.
    #[serde(with = "base64")]
    pub rgba: Vec<u8>,
    /// First pixel row that is missing (drawn grey) in a damaged image.
    pub damaged_from_row: Option<u32>,
}

/// Where a preview's picture comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureSource {
    /// The picture itself (a photo).
    Image,
    /// A frame of the video.
    VideoFrame,
    /// A picture stored inside the file for this purpose: cover art, a
    /// camera's thumbnail, a document's thumbnail.
    Embedded,
    /// The first page of a scanned document.
    Page,
}

/// What can be shown of a file besides its picture: the first lines of a
/// document, and facts read from inside it. Sent after (or instead of) its
/// `Thumbnail`, in reply to `Command::Thumbnail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub item: ItemId,
    /// Where the `Thumbnail` sent for this item comes from, if one was.
    pub picture: Option<PictureSource>,
    /// The first lines of text, tidied, at most about 1200 characters.
    pub text: Option<String>,
    /// Part of what the preview read couldn't be read: the text stops early.
    pub damaged: bool,
    /// (Length, "1:23"), (Pages, "12"), in display order. The values are
    /// read from the file (names, numbers, sizes) and aren't translated.
    pub facts: Vec<(FactLabel, String)>,
    /// One plain sentence, e.g. why there's no picture.
    pub note: Option<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveFailure {
    pub name: String,
    pub reason: Message,
}

// ---------------------------------------------------------------- health

/// How the drive itself is doing, from its own health report (S.M.A.R.T.)
/// and from how reading it has gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    /// The drive reports no problems.
    Good,
    /// The drive can't be asked (most memory cards and USB sticks can't),
    /// or the check isn't available on this computer.
    Unknown,
    /// Signs of wear: it works, but treat it gently.
    Worn,
    /// The drive reports damage or is failing. Copy it first, read it once.
    Failing,
}

/// The health of one drive, written for the person using the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveHealth {
    pub drive: DriveId,
    pub level: HealthLevel,
    /// "This drive reports that it is failing".
    pub headline: Message,
    /// The facts behind it, in plain words: "12 small areas couldn't be read
    /// and are waiting to be replaced". Empty when `Good`/`Unknown`.
    pub details: Vec<Message>,
    /// What to do about it, if anything.
    pub advice: Option<Message>,
}

/// How reading the drive is going in the current job. Sent whole when it
/// changes (at most about once a second, and again when the job ends);
/// never sent while all reads succeed. Retries can make the numbers smaller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadTrouble {
    /// Bytes that couldn't be read (after retrying smaller pieces).
    pub unreadable_bytes: u64,
    /// Separate unreadable areas.
    pub unreadable_areas: u32,
    /// Reads that took far longer than they should (a struggling drive).
    pub slow_reads: u32,
    /// The drive is struggling badly enough that Foundling recommends
    /// stopping and copying it first.
    pub struggling: bool,
    /// One or two sentences for the person: what happened and what it means.
    pub message: Message,
}

// ---------------------------------------------------------------- log

/// How much a [`Event::Log`] line matters, like the `log` crate's levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    /// `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

// ---------------------------------------------------------------- encrypted drives

/// A key, recovery key, password or passphrase the person typed. Its
/// `Debug` never shows it, so it can't end up in a log, and it's wiped from
/// memory when dropped. On the wire it's plain JSON text: the connection to
/// the helper is local and authenticated.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The secret itself, to hand to the code that unlocks with it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// What unlocks an encrypted volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// BitLocker: the 48-digit recovery key, or the drive's password.
    RecoveryKey,
    /// LUKS: the passphrase.
    Passphrase,
}

/// An encrypted volume on the drive being searched. The job waits for
/// [`Command::Unlock`] or [`Command::SkipUnlock`] with its `volume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedVolume {
    /// Names this volume in `Unlock`, `SkipUnlock` and the replies.
    pub volume: u32,
    /// "BitLocker", "BitLocker To Go", "LUKS2".
    pub scheme: String,
    pub key: KeyKind,
    /// The volume's description or label, if any.
    pub label: Option<String>,
    pub size: u64,
    /// What it is and why the key is needed, in plain words.
    pub reason: Message,
}

// ---------------------------------------------------------------- messages

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// Reply: `Hello`.
    Hello { version: u32 },
    /// Reply: `Drives`. The other end also sends `Drives` by itself when a
    /// drive is plugged in or removed.
    ListDrives,
    /// Reply: `Targets`.
    ListTargets { recovering: Option<DriveId> },
    /// Reply: `Plan`. Reads only a few sectors (to find the file system).
    Plan { drive: DriveId, answers: Answers },
    /// Reply: a stream of `Phase`, `Protection`, `Progress`, `Found`,
    /// `BlankCheck`, `ReadTrouble`, `Health`, ending in `Finished` or `Error`.
    ///
    /// When the drive erases deleted data by itself (TRIM) and the quick
    /// check finds its free space mostly blank, the job ends right after
    /// `BlankCheck { mostly_blank: true, conclusive: true }` with `Phase
    /// Done` and `Finished { stopped_early: false }`: the window shows the
    /// "already erased" screen. "Search anyway" is a new `Start` with
    /// `search_anyway: true`. A second `Start` while one runs is refused
    /// with `Error`.
    Start(StartScan),
    /// A separate choice after reviewing the risk of ongoing writes. Never
    /// implied by declining elevation, disabling protection or resuming.
    StartSystem { drive: DriveId, answers: Answers, deep: bool },
    /// Reply: `Paused`. Ignored when nothing is running.
    Pause,
    /// Reply: `Resumed`. Ignored when nothing is running.
    Resume,
    /// Stop at the next safe point. Items found so far stay available.
    /// Reply: `Finished { stopped_early: true }`. Ignored when nothing is
    /// running.
    Stop,
    /// Reply: `Health`. Asks the drive for its health report. The session
    /// also sends `Health` by itself after `ListDrives`, `Plan` and `Start`.
    CheckHealth { drive: DriveId },
    /// Reply: `Thumbnail` when there's a picture, then `Preview` when there
    /// is text or facts to show (or nothing for files without a preview).
    Thumbnail { item: ItemId, max_side: u32 },
    /// Open a disk image or virtual machine disk the person picked (raw,
    /// VHD, VHDX, VMDK, QCOW2, VDI, E01, AFF, DMG, split `.001`, …).
    /// Reply: `ImageOpened`, or `Error` saying why it can't be read. Its
    /// path is then a drive id like any other.
    OpenImage { path: PathBuf },
    /// Reply: `SaveProgress`…, then `Saved`.
    Save { items: Vec<ItemId>, into: PathBuf },
    /// Stop saving after the current file. Reply: `Saved { cancelled: true
    /// }` listing what was saved so far. Ignored when not saving.
    CancelSave,
    /// Undo the drive protection and forget the current job.
    Release,
    /// Release and end the session.
    Shutdown,
    /// The key for a volume `Locked` named. Reply: `Unlocked`, or
    /// `UnlockFailed` (with `retry`, the job keeps waiting for another key).
    Unlock { volume: u32, key: Secret },
    /// Go on without unlocking it. Reply: `LeftLocked`.
    SkipUnlock { volume: u32 },
    /// Repair a video that won't play ([`FoundItem::repairable`]) with
    /// `reference`, a file the person picked: a video that plays, recorded
    /// on the same camera or phone with the same settings. The repaired
    /// copy goes into the save folder under `into`, as `Save` does, and
    /// never onto the drive being recovered. Reply: `RepairProgress`…, then
    /// `Repaired` or `RepairFailed`. Refused (`RepairFailed`) while saving
    /// or repairing.
    RepairVideo { item: ItemId, reference: PathBuf, into: PathBuf },
    /// Stop repairing. Reply: `RepairFailed` with
    /// [`Message::RepairStopped`]; the unfinished copy is removed. Ignored
    /// when not repairing.
    CancelRepair,
    /// Unmount, undo protection, and safely eject/power off a removable drive.
    /// Reply: `Ejected` or `EjectFailed`.
    Eject { drive: DriveId },
    /// Repair a standalone video file on disk (`broken`) using `reference`,
    /// writing a new repaired copy under `into`. Reply: `RepairProgress`…,
    /// then `Repaired` or `RepairFailed` with [`STANDALONE_REPAIR_ITEM`].
    RepairVideoFile { broken: PathBuf, reference: PathBuf, into: PathBuf },
    /// Undo drive protections left behind by an earlier run that crashed or was
    /// killed. Reply: `Unprotected`.
    Unprotect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Hello {
        version: u32,
        privileged: bool,
    },
    Drives {
        drives: Vec<DriveInfo>,
    },
    /// Phones, tablets and cameras plugged in by USB that can't be searched
    /// (see [`PhoneInfo`]). Sent after `Drives` when it changes; empty when
    /// none (or when this system can't tell).
    Phones {
        phones: Vec<PhoneInfo>,
    },
    /// The disk image from `OpenImage`, ready to pick.
    ImageOpened {
        drive: DriveInfo,
    },
    Targets {
        targets: Vec<SaveTarget>,
    },
    Plan(PlanSummary),
    Phase {
        phase: Phase,
    },
    /// The protection checklist, sent whole each time a line changes.
    Protection {
        lines: Vec<ProtectLine>,
    },
    Progress {
        phase: Phase,
        done: u64,
        total: u64,
        /// Seconds left for the whole job, once it can be estimated.
        eta_secs: Option<u64>,
    },
    /// New items, in the order found.
    Found {
        items: Vec<FoundItem>,
    },
    BlankCheck {
        blank_percent: u32,
        conclusive: bool,
        mostly_blank: bool,
    },
    /// A drive's health report. For drives in the list, and again for the
    /// drive being recovered when it changes.
    Health(DriveHealth),
    /// Some of the drive can't be read, or reads are very slow. Items
    /// already known to touch unreadable areas come as `MayBeDamaged`.
    ReadTrouble(ReadTrouble),
    /// The drive disappeared. The job waits; it carries on by itself when
    /// the same drive comes back (`DriveBack`).
    DriveGone,
    DriveBack,
    Paused,
    Resumed,
    Finished {
        stopped_early: bool,
    },
    Thumbnail(Thumbnail),
    Preview(Preview),
    /// How far the search has got, to carry it on after a restart.
    Checkpoint(Checkpoint),
    SaveProgress {
        files_done: u32,
        files_total: u32,
        bytes_done: u64,
        bytes_total: u64,
    },
    Saved {
        folder: PathBuf,
        saved: u32,
        failed: Vec<SaveFailure>,
        /// Stopped early by `CancelSave`.
        #[serde(default)]
        cancelled: bool,
    },
    Released,
    /// An encrypted volume was found during the search. The job waits for
    /// `Unlock` or `SkipUnlock` (Stop still works).
    Locked(LockedVolume),
    /// The volume is open; its file systems ("NTFS") are searched next.
    Unlocked {
        volume: u32,
        file_systems: Vec<String>,
    },
    /// That key didn't work. `message` says why in plain words, never the
    /// key. With `retry`, the job waits for another key.
    UnlockFailed {
        volume: u32,
        message: Message,
        retry: bool,
    },
    /// The volume stays locked (skipped, or Foundling can't open it), and
    /// why its contents can't be searched.
    LeftLocked {
        volume: u32,
        message: Message,
    },
    /// Something went wrong. `message` is for the person using the app;
    /// the details for developers are in the log.
    Error {
        message: Message,
    },
    /// How far repairing a video has got.
    RepairProgress {
        item: ItemId,
        done: u64,
        total: u64,
    },
    /// The repaired copy is written.
    Repaired {
        item: ItemId,
        result: RepairResult,
    },
    /// The video couldn't be repaired, and why. Nothing was left behind.
    RepairFailed {
        item: ItemId,
        message: Message,
    },
    /// The removable drive was safely ejected.
    Ejected {
        drive: DriveId,
    },
    /// Ejecting the drive failed (or wasn't allowed).
    EjectFailed {
        drive: DriveId,
        message: Message,
    },
    /// Leftover drive protections were checked and restored.
    Unprotected {
        restored: u32,
        failed: u32,
    },
    /// A line for the run's log (the privileged helper's own log, which it
    /// can't write itself: it runs as root, and the log belongs to the
    /// person). Written for developers, with values and reasons. The window
    /// adds it to its log file and never shows it otherwise. Every field
    /// but `message` may be left out by an older or newer helper.
    Log {
        #[serde(default)]
        level: LogLevel,
        /// Where it comes from, e.g. `session::job`.
        #[serde(default)]
        component: String,
        message: String,
    },
}

/// Pixels as base64 text: a third bigger than raw, instead of four times
/// as a JSON array of numbers.
mod base64 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(data: &[u8]) -> String {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for c in data.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(c.get(1).copied().unwrap_or(0)) << 8)
                | u32::from(c.get(2).copied().unwrap_or(0));
            for i in 0..4 {
                if i <= c.len() {
                    out.push(char::from(ABC[(n >> (18 - 6 * i) & 63) as usize]));
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let t = text.as_bytes();
        if t.len() % 4 != 0 {
            return None;
        }
        let val = |b: u8| -> Option<u32> {
            Some(match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            } as u32)
        };
        let mut out = Vec::with_capacity(t.len() / 4 * 3);
        for (k, q) in t.chunks(4).enumerate() {
            let last = k + 1 == t.len() / 4;
            let pad = q.iter().rev().take_while(|&&b| b == b'=').count();
            if pad > 2 || (pad > 0 && !last) {
                return None;
            }
            let mut n = 0u32;
            for &b in &q[..4 - pad] {
                n = (n << 6) | val(b)?;
            }
            n <<= 6 * pad as u32;
            let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
            out.extend_from_slice(&bytes[..3 - pad]);
        }
        Some(out)
    }

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        // Owned, so it also works with readers that can't lend their input.
        let text = String::deserialize(d)?;
        decode(&text).ok_or_else(|| D::Error::custom("bad base64"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn messages_round_trip_as_tagged_json() {
        let c = Command::Thumbnail { item: ItemId(7), max_side: 256 };
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(s, r#"{"cmd":"thumbnail","item":7,"max_side":256}"#);
        assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c);
        let t = Event::Thumbnail(Thumbnail {
            item: ItemId(1),
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
            damaged_from_row: None,
        });
        let s = serde_json::to_string(&t).unwrap();
        assert!(s.contains(r#""rgba":"AQID/w==""#), "{s}");
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), t);
        let e = Event::Progress { phase: Phase::ContentSearch, done: 1, total: 2, eta_secs: None };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
    }

    #[test]
    fn log_lines_round_trip_and_tolerate_missing_fields() {
        let e = Event::Log { level: LogLevel::Warn, component: "session::job".into(), message: "read failed".into() };
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(s, r#"{"event":"log","level":"warn","component":"session::job","message":"read failed"}"#);
        assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e);
        let bare: Event = serde_json::from_str(r#"{"event":"log","message":"hi"}"#).unwrap();
        assert_eq!(bare, Event::Log { level: LogLevel::Info, component: String::new(), message: "hi".into() });
        assert_eq!(LogLevel::Warn.as_str(), "WARN");
        assert!(LogLevel::Error < LogLevel::Debug);
    }

    #[test]
    fn secrets_never_show_in_debug_output() {
        let c = Command::Unlock { volume: 3, key: Secret::new("123456-654321") };
        let shown = format!("{c:?}");
        assert!(!shown.contains("123456"), "{shown}");
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(s, r#"{"cmd":"unlock","volume":3,"key":"123456-654321"}"#);
        assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c);
        let e = Event::UnlockFailed { volume: 3, message: Message::UnlockWrongKey, retry: true };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&e).unwrap()).unwrap(), e);
    }

    #[test]
    fn new_messages_round_trip() {
        let fp = DriveFingerprint { size: 64, serial: Some("S1".into()), model: None, head: "00ff".into() };
        let spot = FoundSpot { area: 1, extents: vec![(4096, 100), (8192, 20)] };
        let events = [
            Event::Phones { phones: vec![PhoneInfo { name: "iPhone".into(), kind: PhoneKind::Iphone }] },
            Event::Preview(Preview {
                item: ItemId(3),
                picture: Some(PictureSource::Embedded),
                text: Some("Hello".into()),
                damaged: true,
                facts: vec![(FactLabel::Length, "1:23".into())],
                note: Some(Message::VideoNoPicture),
            }),
            Event::Error { message: Message::Sentences { parts: vec![Message::HelperStopped, Message::Unknown] } },
            Event::Checkpoint(Checkpoint {
                fingerprint: fp.clone(),
                phase: Phase::ContentSearch,
                done: 1,
                total: 2,
                spots: vec![spot.clone()],
            }),
        ];
        for e in events {
            let s = serde_json::to_string(&e).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e, "{s}");
        }
        let repair = [
            Event::RepairProgress { item: ItemId(4), done: 10, total: 20 },
            Event::Repaired {
                item: ItemId(4),
                result: RepairResult {
                    file: "/home/me/Foundling/Recovered 1 Nov 2026/VID (repaired).mp4".into(),
                    folder: "/home/me/Foundling/Recovered 1 Nov 2026".into(),
                    kept_ms: 192_000,
                    total_ms: 220_000,
                    whole: false,
                    silent: false,
                    left_out: 1,
                },
            },
            Event::RepairFailed { item: ItemId(4), message: Message::RepairMismatch },
        ];
        for e in repair {
            let s = serde_json::to_string(&e).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&s).unwrap(), e, "{s}");
        }
        let c = Command::RepairVideo { item: ItemId(4), reference: "/home/me/ok.mp4".into(), into: "/media/b".into() };
        assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&c).unwrap()).unwrap(), c);
        // An item from an older helper isn't repairable.
        let old = r#"{"id":1,"kind":"video","name":"a.mp4","folder":null,"size":9,"state":"may_be_damaged","date":null,"camera":null,"tiny":false}"#;
        assert!(!serde_json::from_str::<FoundItem>(old).unwrap().repairable);
        let c = Command::OpenImage { path: "/home/me/disk.vhdx".into() };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"cmd":"open_image","path":"/home/me/disk.vhdx"}"#);
        // A start from an older window has no `resume`.
        let old = r#"{"cmd":"start","drive":"/dev/sdb","answers":{"what":"deleted","when":"today","matters":[]},"protect":true,"image_to":null}"#;
        let Command::Start(st) = serde_json::from_str::<Command>(old).unwrap() else { panic!() };
        assert_eq!(st.resume, None);
        let st = StartScan {
            resume: Some(ResumeFrom { fingerprint: fp, done: 7, spots: vec![spot] }),
            include_live: true,
            include_overwritten: true,
            image_only: true,
            ..st
        };
        let c = Command::Start(st);
        assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&c).unwrap()).unwrap(), c);

        let v6_cmds = [
            Command::RepairVideoFile {
                broken: "/home/me/broken.mp4".into(),
                reference: "/home/me/good.mp4".into(),
                into: "/media/backup".into(),
            },
            Command::Unprotect,
        ];
        for c in v6_cmds {
            let s = serde_json::to_string(&c).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), c, "{s}");
        }
        let u = Event::Unprotected { restored: 2, failed: 1 };
        assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&u).unwrap()).unwrap(), u);
    }

    #[test]
    fn base64_round_trips_every_length() {
        for n in 0..40u8 {
            let data: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(base64::decode(&base64::encode(&data)).unwrap(), data);
        }
        assert_eq!(base64::encode(b"Man"), "TWFu");
        assert_eq!(base64::decode("TWE="), Some(b"Ma".to_vec()));
        assert_eq!(base64::decode("TW=u"), None);
        assert_eq!(base64::decode("TWF"), None);
        assert_eq!(base64::decode("T!Fu"), None);
    }
}
