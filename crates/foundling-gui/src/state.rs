//! The window's state and how events and clicks change it.
//!
//! Everything here is plain data. [`AppState::apply`] folds an [`Event`]
//! from the session into the state; the action methods do the same for
//! clicks. Both return [`Effect`]s (commands to send, a toast to show) and
//! never touch Slint, so the whole flow is tested without a display.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use foundling_api::{
    Answers, Command, DriveHealth, DriveId, DriveInfo, DriveKind, Event, FileKind, FoundItem, HealthLevel, ItemId,
    Message, Phase, PhoneInfo, PlanStep, PlanSummary, ProtectLine, ReadTrouble, RepairResult, STANDALONE_REPAIR_ITEM,
    SaveFailure, SaveTarget, StartScan, UsedSince, WhatHappened, WhenHappened,
};

use crate::resume::Saved;

use crate::format::{self, Date};
use crate::results::{self, Filter, GroupBy, QualityFilter, SortBy, ViewMode};
use crate::tr::{tr, trf, trn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Happened,
    Drive,
    Plan,
    Search,
    /// The SSD has already erased its free space.
    Erased,
    Results,
    Save,
    Done,
}

impl Screen {
    /// Position in the step indicator (0 = What happened … 5 = Save).
    pub fn step(self) -> usize {
        match self {
            Screen::Happened => 0,
            Screen::Drive => 1,
            Screen::Plan => 2,
            Screen::Search | Screen::Erased => 3,
            Screen::Results => 4,
            Screen::Save | Screen::Done => 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Apps,
    Zynk,
    Community,
    Help,
    /// Waiting for the system's password prompt.
    Asking,
    /// Permission wasn't given (or the helper couldn't start).
    NoAdmin {
        declined: bool,
    },
    /// "Carry on with the last search?" after a restart.
    Resume,
    /// What to do about files on a phone.
    Phone,
    /// The version, the licence and the update setting.
    About,
    /// Repairing a video that won't play (see [`RepairState`]).
    Repair,
    /// Confirm stopping an active save or video repair before closing.
    CloseConfirm,
    /// Full-size photo or full-text document reader.
    Lightbox,
    /// Standalone repair for any broken video file already on disk.
    RepairFile,
}

/// Where standalone repair of an on-disk video file has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneRepairStage {
    Setup,
    Working { done: u64, total: u64, cancelling: bool },
    Done(RepairResult),
    Failed(Message),
}

/// State for the standalone video repair tool (repairing a file already on disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneRepair {
    pub broken: Option<PathBuf>,
    pub reference: Option<PathBuf>,
    pub into: Option<PathBuf>,
    pub stage: StandaloneRepairStage,
}

impl StandaloneRepair {
    pub fn new(broken: Option<PathBuf>) -> Self {
        Self { broken, reference: None, into: None, stage: StandaloneRepairStage::Setup }
    }
}

/// Summary of copying a failing or SSD drive to a raw image file only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageCopyResult {
    pub image_path: PathBuf,
    pub drive_name: String,
    pub target_name: String,
    pub unreadable: u64,
}

/// Summary of repairing multiple broken videos in one batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairBatchSummary {
    pub total: usize,
    pub repaired: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub folder: Option<PathBuf>,
    pub last_file: Option<PathBuf>,
    pub last_error: Option<Message>,
}

/// Where repairing a video has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairStage {
    /// What repairing does, and "Choose a video…".
    Explain,
    /// The system's file window is open.
    Choosing,
    Working {
        done: u64,
        total: u64,
        cancelling: bool,
    },
    Done(RepairResult),
    BatchDone(RepairBatchSummary),
    Failed(Message),
    /// There's nowhere to save the repaired copy.
    NoPlace,
}

/// Repairing one or more videos, with a reference the person picks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairState {
    pub item: ItemId,
    pub all_items: Vec<ItemId>,
    pub queue: VecDeque<ItemId>,
    pub batch_total: usize,
    pub batch_done: usize,
    pub batch_repaired: usize,
    pub batch_failed: usize,
    pub batch_folder: Option<PathBuf>,
    pub batch_last_file: Option<PathBuf>,
    pub batch_last_error: Option<Message>,
    pub reference: Option<PathBuf>,
    pub into: Option<PathBuf>,
    pub stage: RepairStage,
}

impl RepairState {
    pub fn single(item: ItemId) -> Self {
        Self {
            item,
            all_items: vec![item],
            queue: VecDeque::new(),
            batch_total: 1,
            batch_done: 0,
            batch_repaired: 0,
            batch_failed: 0,
            batch_folder: None,
            batch_last_file: None,
            batch_last_error: None,
            reference: None,
            into: None,
            stage: RepairStage::Explain,
        }
    }

    pub fn batch(items: Vec<ItemId>) -> Option<Self> {
        let mut queue: VecDeque<ItemId> = items.iter().copied().collect();
        let first = queue.pop_front()?;
        let total = items.len();
        Some(Self {
            item: first,
            all_items: items,
            queue,
            batch_total: total,
            batch_done: 0,
            batch_repaired: 0,
            batch_failed: 0,
            batch_folder: None,
            batch_last_file: None,
            batch_last_error: None,
            reference: None,
            into: None,
            stage: RepairStage::Explain,
        })
    }
}

/// The "What happened" questions, asked one at a time in this order.
/// "Saved to it since?" is skipped unless the files were deleted or the
/// drive formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Question {
    #[default]
    What,
    UsedSince,
    When,
    Matters,
}

impl Question {
    /// The index the window uses for it (0 = what … 3 = what matters).
    pub fn index(self) -> usize {
        match self {
            Question::What => 0,
            Question::UsedSince => 1,
            Question::When => 2,
            Question::Matters => 3,
        }
    }
}

pub const WHAT: [WhatHappened; 4] =
    [WhatHappened::Deleted, WhatHappened::Formatted, WhatHappened::WontOpen, WhatHappened::NotSure];
pub const WHEN: [WhenHappened; 4] =
    [WhenHappened::Today, WhenHappened::ThisWeek, WhenHappened::ThisMonth, WhenHappened::LongerAgo];
/// The "saved to it since?" pills, in the order shown.
pub const USED: [UsedSince; 4] = [UsedSince::No, UsedSince::ALittle, UsedSince::ALot, UsedSince::NotSure];
/// The "what matters" pills, except "Everything".
pub const MATTERS: [FileKind; 3] = [FileKind::Photo, FileKind::Video, FileKind::Document];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub eta_secs: Option<u64>,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 { 0.0 } else { (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlankCheck {
    pub blank_percent: u32,
    pub conclusive: bool,
    pub mostly_blank: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchState {
    pub system: bool,
    pub phase: Option<Phase>,
    pub protection: Vec<ProtectLine>,
    pub progress: Option<Progress>,
    pub paused: bool,
    pub confirm_stop: bool,
    /// "Stop and show files" was clicked; waiting for `Finished`.
    pub stopping: bool,
    pub gone: bool,
    /// `Some(stopped_early)` once the search has ended.
    pub finished: Option<bool>,
    pub blank: Option<BlankCheck>,
    /// `Start` was sent for this job.
    pub started: bool,
    /// "Search anyway" after the blank check.
    pub anyway: bool,
    /// The job got as far as reading the file system or searching by
    /// content. A job that ends before that, right after a mostly-blank
    /// check, is the session saying "this SSD already erased it".
    pub searched: bool,
    pub details: bool,
    pub error: Option<Message>,
    /// The most recently found items (not tiny), newest first.
    pub recent: VecDeque<ItemId>,
    pub log: Vec<String>,
    /// Whether the session doing the search runs with admin rights.
    pub privileged: bool,
    pub copying: bool,
    /// How reading is going, as last reported (numbers can go down as
    /// retries succeed; never a maximum).
    pub trouble: Option<ReadTrouble>,
    /// "Keep going" was clicked on a struggling drive.
    pub trouble_dismissed: bool,
    /// The drive's health got worse during this job.
    pub health_worse: Option<DriveHealth>,
    /// This job carries on a search from before a restart.
    pub resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveResult {
    pub folder: PathBuf,
    pub saved: u32,
    pub failed: Vec<SaveFailure>,
    pub damaged: usize,
    pub target_name: String,
    /// "Stop saving" ended it early.
    pub cancelled: bool,
    /// How many files the save was asked to copy.
    pub asked: usize,
    /// Bytes of the drive that couldn't be read during the search.
    pub unreadable: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SaveState {
    pub target: Option<usize>,
    /// (files done, files total, bytes done, bytes total)
    pub progress: Option<(u32, u32, u64, u64)>,
    pub saving: bool,
    /// "Stop saving" was clicked; waiting for `Saved { cancelled: true }`.
    pub cancelling: bool,
    /// How many files this save was asked to copy.
    pub asked: usize,
    pub result: Option<SaveResult>,
    pub ejecting: bool,
    pub ejected: bool,
    pub released: bool,
    pub eject_error: Option<Message>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetStatus {
    Ok,
    /// The folder is on the drive being recovered.
    Source,
    TooSmall,
}

/// Something the controller must do after a state change.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Send(Command),
    Toast(String),
    Notify {
        title: String,
        body: String,
        urgent: bool,
    },
    /// The set of items, the filter or the grouping changed: rebuild the grid.
    Regroup,
    /// Only selection or the active item changed: patch the grid in place.
    Reselect,
    /// Ask for permission and start the search (carrying on a search).
    Start,
    /// Write down the unfinished search (see `resume.rs`).
    StoreResume(Box<Saved>),
    /// The search finished or was given up: nothing to carry on.
    ForgetResume,
    /// Load a high-resolution preview for the lightbox.
    LoadLightbox(ItemId),
}

#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub screen: Screen,
    pub overlay: Option<Overlay>,
    /// The intake question on screen.
    pub question: Question,
    pub what: Option<WhatHappened>,
    pub when: Option<WhenHappened>,
    /// Only asked after "deleted" or "formatted".
    pub used_since: Option<UsedSince>,
    /// Empty with `everything` false means nothing picked (treated as everything).
    pub matters: Vec<FileKind>,
    pub everything: bool,

    pub drives: Vec<DriveInfo>,
    pub drive: Option<DriveId>,

    pub folder: Option<crate::location::Folder>,
    pub showing_all: bool,
    pub locating: bool,
    pub other_items: Vec<FoundItem>,
    pub live_confirmed: bool,
    pub deep: bool,
    pub plan: Option<PlanSummary>,
    pub plan_error: Option<Message>,
    pub protect_more: bool,
    pub copy_first: bool,
    pub custom_copy_target: Option<SaveTarget>,

    pub targets: Vec<SaveTarget>,
    pub custom_targets: Vec<SaveTarget>,
    pub privileged: bool,
    /// Each drive's own health report, as the session last sent it.
    pub health: HashMap<DriveId, DriveHealth>,
    /// "Stop and copy it first": switch copy-first on when the plan comes.
    pub want_copy_first: bool,

    pub search: SearchState,
    pub items: Vec<FoundItem>,
    pub index: HashMap<ItemId, usize>,
    pub selection: HashSet<ItemId>,
    pub tab: Option<FileKind>,
    pub group_by: GroupBy,
    pub quality: QualityFilter,
    pub sort_by: SortBy,
    pub view_mode: ViewMode,
    pub collapsed_groups: HashSet<results::GroupKey>,
    pub hide_tiny: bool,
    pub query: String,
    pub active: Option<ItemId>,
    pub selection_anchor: Option<ItemId>,
    pub lightbox: Option<ItemId>,
    pub lightbox_zoom: usize,

    pub save: SaveState,
    /// A problem to show at the top of the current screen.
    pub error: Option<Message>,

    /// Phones and cameras plugged in by USB (they can't be searched).
    pub phones: Vec<PhoneInfo>,
    /// The person said the files were on a phone.
    pub on_phone: bool,
    /// Disk images the person opened, listed with the drives.
    pub images: Vec<DriveInfo>,
    /// "Open a disk image…" was sent and hasn't been answered yet.
    pub opening_image: bool,
    /// The search running now, written down so it can be carried on.
    pub saved: Option<Saved>,
    /// An unfinished search from last time, offered at startup.
    pub offer: Option<Saved>,
    /// "Carry on": the next search continues this one.
    pub resuming: Option<Saved>,
    /// "Carry on" is waiting for its drive to be plugged in.
    pub resume_waiting: bool,
    /// Repairing a video that won't play.
    pub repair: Option<RepairState>,
    /// Standalone repair for an existing video file on disk.
    pub standalone_repair: Option<StandaloneRepair>,
    /// Also list undeleted live files found on the drive.
    pub include_live: bool,
    /// Also show overwritten directory entries whose data is gone (names only).
    pub include_overwritten: bool,
    /// Copy a failing or SSD drive straight to a disk image without searching yet.
    pub image_only_mode: bool,
    /// Friendly name of the destination chosen when the image copy started.
    pub image_target_name: String,
    /// Result of an image-only copy job.
    pub image_copy_result: Option<ImageCopyResult>,
    /// An `Unprotect` command is in flight.
    pub unprotecting: bool,
}

impl AppState {
    pub fn new() -> AppState {
        AppState { matters: vec![FileKind::Photo], hide_tiny: true, ..AppState::default() }
    }

    /// Whether starting the current search needs an elevated privileged helper.
    pub fn needs_elevation(&self) -> bool {
        !self.privileged
            && self.drive_info().is_some_and(|d| d.kind != DriveKind::Image && !d.id.0.to_string_lossy().contains('@'))
    }

    // ------------------------------------------------------------ queries

    /// The kinds that matter; empty means everything.
    pub fn matters_kinds(&self) -> Vec<FileKind> {
        if self.everything { vec![] } else { self.matters.clone() }
    }

    /// Whether "Has anything been saved to it since?" is asked.
    pub fn asks_used_since(&self) -> bool {
        matches!(self.what, Some(WhatHappened::Deleted | WhatHappened::Formatted))
    }

    /// The questions that apply, in order. Until the first is answered,
    /// "saved to it since?" counts, so the total only ever goes down.
    pub fn questions(&self) -> Vec<Question> {
        let mut q = vec![Question::What];
        if self.what.is_none() || self.asks_used_since() {
            q.push(Question::UsedSince);
        }
        q.extend([Question::When, Question::Matters]);
        q
    }

    /// "Question `n` of `total`", counting from 1.
    pub fn question_number(&self) -> (usize, usize) {
        let qs = self.questions();
        let n = qs.iter().position(|q| *q == self.question).unwrap_or(0);
        (n + 1, qs.len())
    }

    /// Whether the question on screen has an answer, so Continue works.
    /// "What matters" can be left empty: that means everything.
    pub fn question_answered(&self) -> bool {
        match self.question {
            Question::What => self.what.is_some(),
            Question::UsedSince => self.used_since.is_some(),
            Question::When => self.when.is_some(),
            Question::Matters => true,
        }
    }

    pub fn answers(&self) -> Option<Answers> {
        let used_since = if self.asks_used_since() { self.used_since? } else { UsedSince::NotSure };
        // For a folder the preference picks a tab. All content matches
        // must be available even if the original directory was erased.
        let matters = if self.folder.is_some() { vec![] } else { self.matters_kinds() };
        Some(Answers { what: self.what?, when: self.when?, used_since, matters })
    }

    pub fn drive_info(&self) -> Option<&DriveInfo> {
        let id = self.drive.as_ref()?;
        self.drives.iter().find(|d| &d.id == id)
    }

    /// The chosen drive's health, when it's worth mentioning (worn or failing).
    pub fn drive_health(&self) -> Option<&DriveHealth> {
        let h = self.health.get(self.drive.as_ref()?)?;
        (h.level >= HealthLevel::Worn).then_some(h)
    }

    /// The phone advice is worth showing open: the person said it was a
    /// phone, one is plugged in, or no drive that can be searched shows up.
    pub fn phone_likely(&self) -> bool {
        self.on_phone || !self.phones.is_empty()
    }

    /// The drive to carry the offered (or resumed) search on: the same
    /// one, else one with the same name and size (it may have come back
    /// under another name). A disk image is found where it was.
    pub fn saved_drive(&self, r: &Saved) -> Option<DriveId> {
        let ok = |d: &&DriveInfo| !d.system;
        self.drives
            .iter()
            .filter(ok)
            .find(|d| d.id == r.drive)
            .or_else(|| self.drives.iter().filter(ok).find(|d| d.name == r.drive_name && d.size == r.drive_size))
            .map(|d| d.id.clone())
    }

    /// What sentences call the chosen drive.
    pub fn drive_noun(&self) -> format::Noun {
        self.drive_info().map_or(format::Noun::Drive, |d| format::Noun::of(d.kind))
    }

    pub fn item(&self, id: ItemId) -> Option<&FoundItem> {
        self.index.get(&id).and_then(|&i| self.items.get(i))
    }

    pub fn filter(&self) -> Option<Filter> {
        Some(Filter {
            kind: self.tab?,
            group_by: self.group_by,
            quality: self.quality,
            sort_by: self.sort_by,
            hide_tiny: self.hide_tiny,
            query: self.query.clone(),
        })
    }

    pub fn groups(&self) -> Vec<results::Group> {
        self.filter().map(|f| results::groups(&self.items, &f)).unwrap_or_default()
    }

    pub fn selected_items(&self) -> Vec<&FoundItem> {
        self.items.iter().filter(|i| self.selection.contains(&i.id)).collect()
    }

    pub fn selected_bytes(&self) -> u64 {
        self.selected_items().iter().fold(0u64, |a, i| a.saturating_add(i.size))
    }

    /// Whether the step indicator lets you go back to `screen`.
    pub fn can_go_back_to(&self, screen: Screen) -> bool {
        let running = self.screen == Screen::Search && self.search.finished.is_none();
        let locked = running || self.screen == Screen::Done || self.save.saving;
        !locked && screen.step() < self.screen.step() && screen.step() < 3
    }

    pub fn target_status(&self, t: &SaveTarget, needed: u64) -> TargetStatus {
        if t.drive.is_some() && t.drive == self.drive {
            TargetStatus::Source
        } else if t.free < needed {
            TargetStatus::TooSmall
        } else {
            TargetStatus::Ok
        }
    }

    /// The best place to save `needed` bytes: an external drive with room
    /// if there is one, else whatever has the most room.
    pub fn best_target(&self, needed: u64) -> Option<usize> {
        let external = |k: DriveKind| {
            matches!(k, DriveKind::ExternalHdd | DriveKind::ExternalSsd | DriveKind::UsbStick | DriveKind::SdCard)
        };
        self.targets
            .iter()
            .enumerate()
            .filter(|(_, t)| self.target_status(t, needed) == TargetStatus::Ok)
            .max_by_key(|(_, t)| (external(t.kind), t.free))
            .map(|(i, _)| i)
    }

    /// Where "Copy first" would put the image, if anywhere has room.
    pub fn copy_target(&self) -> Option<&SaveTarget> {
        let size = self.drive_info()?.size;
        if let Some(custom) = &self.custom_copy_target
            && self.target_status(custom, size) == TargetStatus::Ok
        {
            return Some(custom);
        }
        self.best_target(size).and_then(|i| self.targets.get(i))
    }

    pub fn set_custom_copy_target(&mut self, target: SaveTarget) -> TargetStatus {
        let needed = self.drive_info().map_or(0, |d| d.size);
        let status = self.target_status(&target, needed);
        if status == TargetStatus::Ok {
            self.custom_copy_target = Some(target);
            self.copy_first = true;
        }
        status
    }

    pub fn image_path(&self) -> Option<PathBuf> {
        let t = self.copy_target()?;
        let d = self.drive_info()?;
        let label = d.labels.first().cloned().unwrap_or_else(|| "Drive".into());
        let label: String =
            label.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
        Some(t.path.join("Foundling").join(format!("{label} copy {}.img", Date::today().short())))
    }

    pub fn recovered_folder(&self, t: &SaveTarget) -> PathBuf {
        t.path.join("Foundling").join(format!("Recovered {}", Date::today().short()))
    }

    pub fn copy_offered(&self) -> Option<bool> {
        self.plan.as_ref()?.steps.iter().find_map(|s| match s {
            PlanStep::CopyFirst { recommended } => Some(*recommended),
            _ => None,
        })
    }

    pub fn found_count(&self) -> usize {
        self.items.iter().filter(|i| !self.hide_tiny || !i.tiny).count()
    }

    // ------------------------------------------------------------ intake

    pub fn choose_what(&mut self, i: usize) {
        self.what = WHAT.get(i).copied();
        // An answer kept for a question that no longer applies is ignored
        // (see `answers`), and asked again with it if it applies again.
        if self.question == Question::UsedSince && !self.asks_used_since() {
            self.question = Question::When;
        }
    }

    /// Continue: the next question that applies, or the drive list after
    /// the last one. Does nothing while the question has no answer.
    pub fn next_question(&mut self) -> Vec<Effect> {
        if self.screen != Screen::Happened || !self.question_answered() {
            return vec![];
        }
        let qs = self.questions();
        let n = qs.iter().position(|q| *q == self.question).unwrap_or(0);
        match qs.get(n + 1) {
            Some(q) => {
                self.question = *q;
                vec![]
            }
            None => self.continue_to_drive(),
        }
    }

    /// Moving on by itself a moment after a click on a one-answer question.
    /// Only if it's still showing `from` (the person may have gone back or
    /// on in the meantime).
    pub fn auto_next(&mut self, from: Question) -> Vec<Effect> {
        if self.question != from || from == Question::Matters {
            return vec![];
        }
        self.next_question()
    }

    /// Back to the previous question that applies, its answer kept.
    /// Returns false on the first question.
    pub fn previous_question(&mut self) -> bool {
        if self.screen != Screen::Happened {
            return false;
        }
        let qs = self.questions();
        let n = qs.iter().position(|q| *q == self.question).unwrap_or(0);
        match n.checked_sub(1) {
            Some(p) => {
                self.question = qs[p];
                true
            }
            None => false,
        }
    }

    pub fn choose_used_since(&mut self, i: usize) {
        self.used_since = USED.get(i).copied();
    }

    pub fn choose_when(&mut self, i: usize) {
        self.when = WHEN.get(i).copied();
    }

    /// `i` indexes [`MATTERS`]; `3` is "Everything".
    pub fn toggle_matter(&mut self, i: usize) {
        if i >= MATTERS.len() {
            self.everything = !self.everything;
            if self.everything {
                self.matters.clear();
            }
            return;
        }
        self.everything = false;
        let k = MATTERS[i];
        if let Some(pos) = self.matters.iter().position(|m| *m == k) {
            self.matters.remove(pos);
        } else {
            self.matters.push(k);
            self.matters.sort_by_key(|m| MATTERS.iter().position(|x| x == m));
        }
    }

    pub fn goto(&mut self, screen: Screen) -> Vec<Effect> {
        if !self.can_go_back_to(screen) && screen != Screen::Results {
            return vec![];
        }
        self.error = None;
        if self.screen == Screen::Drive {
            self.locating = false;
        }
        if matches!(screen, Screen::Happened | Screen::Drive) {
            self.deep = false;
        }
        self.screen = screen;
        if screen == Screen::Drive {
            return vec![Effect::Send(Command::ListDrives)];
        }
        vec![]
    }

    pub fn continue_to_drive(&mut self) -> Vec<Effect> {
        if self.answers().is_none() {
            return vec![];
        }
        // Coming back from the drive list lands on the last question.
        self.question = Question::Matters;
        if !self.can_search_computer() {
            self.folder = None;
            if self.drive_info().is_some_and(|d| d.system) {
                self.drive = None;
            }
        }
        self.screen = Screen::Drive;
        self.error = None;
        vec![Effect::Send(Command::ListDrives)]
    }

    pub fn can_search_computer(&self) -> bool {
        !self.image_only_mode && matches!(self.what, Some(WhatHappened::Deleted | WhatHappened::NotSure))
    }

    pub fn live_plan(&self) -> bool {
        self.can_search_computer()
            && self.drive_info().is_some_and(|d| d.system)
            && self.drive_health().is_none_or(|h| h.level != HealthLevel::Failing)
            && self.plan.as_ref().is_some_and(|p| {
                Some(&p.drive) == self.drive.as_ref() && !p.proceed && p.explanation == Message::SystemDrive
            })
    }

    pub fn pick_folder(&mut self, id: &DriveId, folder: crate::location::Folder) -> bool {
        if !self.can_search_computer() || self.screen != Screen::Drive {
            return false;
        }
        let Some(i) = self.drives.iter().position(|d| &d.id == id) else { return false };
        self.pick_drive(i);
        self.folder = Some(folder);
        true
    }

    pub fn show_all_folders(&mut self) -> Vec<Effect> {
        if self.folder.is_none() || self.showing_all {
            return vec![];
        }
        self.showing_all = true;
        for item in self.other_items.drain(..) {
            if !self.index.contains_key(&item.id) {
                self.index.insert(item.id, self.items.len());
                self.items.push(item);
            }
        }
        self.query.clear();
        self.collapsed_groups.clear();
        self.quality = QualityFilter::default();
        self.ensure_tab();
        vec![Effect::Regroup]
    }

    pub fn return_to_folder(&mut self) -> Vec<Effect> {
        let Some(folder) = self.folder.as_ref().filter(|_| self.showing_all) else { return vec![] };
        if self.selection.iter().filter_map(|&id| self.item(id)).any(|it| !folder.includes(it)) {
            return vec![Effect::Toast(tr("Deselect files from other folders first.").into())];
        }
        self.showing_all = false;
        self.index.clear();
        let mut kept = Vec::new();
        for item in self.items.drain(..) {
            if folder.includes(&item) {
                self.index.insert(item.id, kept.len());
                kept.push(item);
            } else {
                self.other_items.push(item);
            }
        }
        self.items = kept;
        self.active = self.active.filter(|id| self.index.contains_key(id));
        self.selection_anchor = None;
        self.query.clear();
        self.collapsed_groups.clear();
        self.quality = QualityFilter::default();
        self.ensure_tab();
        vec![Effect::Regroup]
    }

    pub fn pick_drive(&mut self, i: usize) {
        if let Some(d) = self.drives.get(i)
            && (!d.system || self.can_search_computer())
        {
            self.locating = false;
            self.folder = None;
            self.deep = false;
            self.live_confirmed = false;
            if self.drive.as_ref() != Some(&d.id) {
                self.custom_copy_target = None;
                self.custom_targets.clear();
            }
            self.drive = Some(d.id.clone());
        }
    }

    pub fn continue_to_plan(&mut self) -> Vec<Effect> {
        let (Some(drive), Some(answers)) = (self.drive.clone(), self.answers()) else { return vec![] };
        if self.locating || (!self.can_search_computer() && self.drive_info().is_some_and(|d| d.system)) {
            return vec![];
        }
        self.live_confirmed = false;
        self.screen = Screen::Plan;
        self.plan = None;
        self.plan_error = None;
        self.error = None;
        self.protect_more = false;
        if self.image_only_mode {
            self.want_copy_first = true;
        }
        vec![
            Effect::Send(Command::Plan { drive: drive.clone(), answers }),
            Effect::Send(Command::ListTargets { recovering: Some(drive) }),
        ]
    }

    // ------------------------------------------------------------ search

    /// Start the search on the session that is now current.
    pub fn begin_search(&mut self, privileged: bool) -> Vec<Effect> {
        self.start_job(privileged, false)
    }

    fn start_job(&mut self, privileged: bool, search_anyway: bool) -> Vec<Effect> {
        let (Some(drive), Some(answers)) = (self.drive.clone(), self.answers()) else { return vec![] };
        let system = self.drive_info().is_some_and(|d| d.system);
        if system || self.plan.as_ref().is_some_and(|p| p.explanation == Message::SystemDrive) {
            if !self.live_plan()
                || self.screen != Screen::Plan
                || !self.live_confirmed
                || !privileged
                || self.resuming.is_some()
                || search_anyway
                || self.copy_first
            {
                return vec![];
            }
            self.live_confirmed = false;
        }
        self.overlay = None;
        self.error = None;
        let image_only = self.image_only_mode;
        let mut image_to =
            if image_only || (self.copy_first && self.copy_offered().is_some()) { self.image_path() } else { None };
        let image_target_name = self.copy_target().map(crate::format::target_name).unwrap_or_default();
        let mut search_anyway = search_anyway;
        let mut resume = None;
        // Carrying on: the same copy, the same choices, from the checkpoint.
        let saved = match self.resuming.take() {
            Some(r) if r.drive == drive || self.saved_drive(&r).as_ref() == Some(&drive) => {
                image_to = r.image_to.clone();
                search_anyway |= r.search_anyway;
                resume = r.resume_from();
                Saved { drive: drive.clone(), found: 0, ..r }
            }
            _ => {
                let d = self.drive_info();
                Saved {
                    version: crate::resume::VERSION,
                    day: Date::today().short(),
                    drive: drive.clone(),
                    drive_name: d.map(|d| d.name.clone()).unwrap_or_default(),
                    drive_kind: d.map_or(DriveKind::Unknown, |d| d.kind),
                    drive_size: d.map_or(0, |d| d.size),
                    answers: answers.clone(),
                    image_to: image_to.clone(),
                    search_anyway,
                    fingerprint: None,
                    done: 0,
                    total: 0,
                    spots: vec![],
                    found: 0,
                }
            }
        };
        let resumed = resume.is_some();
        self.saved = (!system).then(|| saved.clone());
        self.image_target_name = image_target_name;
        self.image_copy_result = None;
        self.search = SearchState {
            system,
            privileged,
            copying: image_to.is_some(),
            anyway: search_anyway,
            started: true,
            resumed,
            ..SearchState::default()
        };
        self.items.clear();
        // Small downloads can be the very picture the person is looking for.
        if self.folder.is_some() {
            self.hide_tiny = false;
            self.group_by = GroupBy::Folder;
        }
        self.showing_all = false;
        self.other_items.clear();
        self.index.clear();
        self.selection.clear();
        self.active = None;
        self.selection_anchor = None;
        self.lightbox = None;
        self.lightbox_zoom = 0;
        self.tab = None;
        self.quality = QualityFilter::default();
        self.sort_by = SortBy::default();
        self.collapsed_groups.clear();
        self.query.clear();
        self.save = SaveState::default();
        self.screen = Screen::Search;
        let command = if system {
            Command::StartSystem { drive, answers, deep: self.deep }
        } else {
            Command::Start(StartScan {
                drive,
                answers,
                protect: true,
                image_to,
                search_anyway,
                resume,
                include_live: self.include_live,
                include_overwritten: self.include_overwritten,
                image_only,
            })
        };
        let mut fx = vec![Effect::Send(command), Effect::Regroup];
        if !image_only && !system {
            fx.insert(1, Effect::StoreResume(Box::new(saved)));
        }
        fx
    }

    pub fn can_search_deeper(&self) -> bool {
        self.search.system
            && !self.deep
            && !self.running()
            && (self.screen == Screen::Results
                || (self.screen == Screen::Search && self.search.error == Some(Message::SystemRecordsUnavailable)))
    }

    /// Whether a search is under way (Pause, Resume and Stop are ignored
    /// by the session otherwise, with no reply).
    pub fn running(&self) -> bool {
        self.search.started && self.search.finished.is_none() && self.search.error.is_none()
    }

    pub fn toggle_pause(&mut self) -> Vec<Effect> {
        if !self.running() {
            return vec![];
        }
        vec![Effect::Send(if self.search.paused { Command::Resume } else { Command::Pause })]
    }

    pub fn ask_stop(&mut self, ask: bool) {
        self.search.confirm_stop = ask;
    }

    pub fn stop_now(&mut self) -> Vec<Effect> {
        self.search.confirm_stop = false;
        if !self.running() {
            // Nothing to stop, and no reply would come: show what there is.
            self.screen = Screen::Results;
            self.ensure_tab();
            return vec![Effect::Regroup];
        }
        self.search.stopping = true;
        vec![Effect::Send(Command::Stop)]
    }

    /// "Stop and copy it first" on a struggling drive: end this job and go
    /// back to the plan with copying switched on.
    pub fn stop_and_copy(&mut self) -> Vec<Effect> {
        if self.search.system {
            return vec![];
        }
        let mut fx = vec![];
        if self.running() {
            fx.push(Effect::Send(Command::Stop));
        }
        fx.push(Effect::Send(Command::Release));
        fx.push(Effect::ForgetResume);
        self.saved = None;
        self.want_copy_first = true;
        self.search = SearchState::default();
        self.items.clear();
        self.index.clear();
        self.selection.clear();
        self.active = None;
        self.tab = None;
        fx.extend(self.continue_to_plan());
        fx.push(Effect::Regroup);
        fx
    }

    /// "Keep going" on a struggling drive.
    pub fn keep_going(&mut self) {
        self.search.trouble_dismissed = true;
    }

    pub fn see_results(&mut self) -> Vec<Effect> {
        self.screen = Screen::Results;
        vec![Effect::Regroup]
    }

    /// "Search anyway" on the erased-SSD screen.
    /// "Search anyway" on the erased-SSD screen: the session ended the job
    /// after the quick check, so start a new one that searches regardless.
    pub fn search_anyway(&mut self) -> Vec<Effect> {
        let privileged = self.search.privileged;
        self.start_job(privileged, true)
    }

    /// Forget everything about this job and go back to the first question.
    pub fn start_over(&mut self) -> Vec<Effect> {
        let mut fx = vec![];
        if self.running() {
            fx.push(Effect::Send(Command::Stop));
        }
        if self.search.phase.is_some() || self.screen.step() >= 3 {
            fx.push(Effect::Send(Command::Release));
        }
        if self.saved.is_some() {
            fx.push(Effect::ForgetResume);
        }
        let drives = std::mem::take(&mut self.drives);
        let health = std::mem::take(&mut self.health);
        let phones = std::mem::take(&mut self.phones);
        let images = std::mem::take(&mut self.images);
        let privileged = self.privileged;
        let view_mode = self.view_mode;
        *self = AppState::new();
        self.drives = drives;
        self.health = health;
        self.phones = phones;
        self.images = images;
        self.privileged = privileged;
        self.view_mode = view_mode;
        fx.push(Effect::Regroup);
        fx
    }

    // ------------------------------------------------------------ resume

    /// At startup: an unfinished search was found.
    pub fn offer_resume(&mut self, saved: Saved) {
        self.offer = Some(saved);
        self.overlay = Some(Overlay::Resume);
    }

    /// "Carry on": the same answers and drive, straight to the search
    /// (which asks for permission and protects the drive again first). If
    /// the drive isn't plugged in, wait for it.
    pub fn carry_on(&mut self) -> Vec<Effect> {
        let Some(r) = self.offer.take() else { return vec![] };
        let a = &r.answers;
        self.what = Some(a.what);
        self.when = Some(a.when);
        self.used_since = Some(a.used_since);
        self.everything = a.matters.is_empty();
        self.matters = a.matters.clone();
        self.question = Question::Matters;
        self.copy_first = r.image_to.is_some();
        self.screen = Screen::Drive;
        if r.drive_kind == DriveKind::Image && !self.drives.iter().any(|d| d.id == r.drive) && r.drive.0.is_file() {
            let image = DriveInfo {
                id: r.drive.clone(),
                name: r.drive_name.clone(),
                kind: DriveKind::Image,
                size: r.drive_size,
                labels: vec![],
                file_systems: vec![],
                system: false,
                in_use: false,
                group: None,
            };
            self.images.push(image.clone());
            self.drives.push(image);
        }
        self.resuming = Some(r);
        self.try_resume()
    }

    /// Start the carried-on search if its drive is here.
    fn try_resume(&mut self) -> Vec<Effect> {
        let Some(r) = &self.resuming else { return vec![] };
        match self.saved_drive(r) {
            Some(id) => {
                self.drive = Some(id);
                self.resume_waiting = false;
                self.overlay = None;
                vec![Effect::Start]
            }
            None => {
                // The session sends the list again by itself when a drive is plugged in.
                let ask = !self.resume_waiting;
                self.resume_waiting = true;
                self.overlay = Some(Overlay::Resume);
                if ask { vec![Effect::Send(Command::ListDrives)] } else { vec![] }
            }
        }
    }

    /// The unfinished search on offer, or being carried on.
    pub fn resume_shown(&self) -> Option<&Saved> {
        self.resuming.as_ref().or(self.offer.as_ref())
    }

    /// "Start a new search" (or "Forget it"): nothing to carry on.
    pub fn start_fresh(&mut self) -> Vec<Effect> {
        self.offer = None;
        self.resuming = None;
        self.resume_waiting = false;
        self.overlay = None;
        vec![Effect::ForgetResume]
    }

    // ------------------------------------------------------------ phones and images

    /// "The files were on a phone": show what to do instead.
    pub fn said_phone(&mut self) {
        self.on_phone = true;
        self.overlay = Some(Overlay::Phone);
    }

    /// A disk image is being opened.
    pub fn opening_image(&mut self) {
        self.opening_image = true;
        self.error = None;
    }

    // ------------------------------------------------------------ results

    pub fn set_tab(&mut self, i: usize) -> Vec<Effect> {
        let tabs = results::tabs_matching(&self.items, self.hide_tiny, self.quality, &self.query);
        if let Some((k, _)) = tabs.get(i) {
            self.tab = Some(*k);
            self.active = None;
            self.selection_anchor = None;
            self.collapsed_groups.clear();
            if (self.quality == QualityFilter::Earlier && !self.has_earlier_in_tab())
                || (self.quality == QualityFilter::Repairable && !self.has_repairable_in_tab())
            {
                self.quality = QualityFilter::All;
            }
        }
        vec![Effect::Regroup]
    }

    pub fn set_group_by(&mut self, g: GroupBy) -> Vec<Effect> {
        self.group_by = g;
        self.collapsed_groups.clear();
        vec![Effect::Regroup]
    }

    pub fn set_view_mode(&mut self, mode: ViewMode) -> Vec<Effect> {
        self.view_mode = mode;
        vec![Effect::Regroup]
    }

    pub fn toggle_group_collapsed(&mut self, gi: usize) -> Vec<Effect> {
        if let Some(g) = self.groups().get(gi)
            && !self.collapsed_groups.remove(&g.key)
        {
            self.collapsed_groups.insert(g.key.clone());
        }
        vec![Effect::Regroup]
    }

    /// Visible item IDs in display order, omitting items inside collapsed groups.
    pub fn expanded_visible_ids(&self) -> Vec<ItemId> {
        let mut out = Vec::new();
        for g in self.groups() {
            if self.group_by != GroupBy::All && self.collapsed_groups.contains(&g.key) {
                continue;
            }
            out.extend(g.items);
        }
        out
    }

    pub fn set_quality(&mut self, q: QualityFilter) -> Vec<Effect> {
        self.quality = q;
        self.active = None;
        self.selection_anchor = None;
        vec![Effect::Regroup]
    }

    pub fn set_sort_by(&mut self, by: SortBy) -> Vec<Effect> {
        self.sort_by = by;
        vec![Effect::Regroup]
    }

    pub fn set_query(&mut self, q: String) -> Vec<Effect> {
        if self.query == q {
            return vec![];
        }
        self.query = q;
        self.active = None;
        self.selection_anchor = None;
        vec![Effect::Regroup]
    }

    pub fn reset_results_filter(&mut self) -> Vec<Effect> {
        self.quality = QualityFilter::All;
        self.query.clear();
        self.active = None;
        self.selection_anchor = None;
        vec![Effect::Regroup]
    }

    pub fn set_hide_tiny(&mut self, hide: bool) -> Vec<Effect> {
        self.hide_tiny = hide;
        if hide {
            let tiny: Vec<ItemId> = self.items.iter().filter(|i| i.tiny).map(|i| i.id).collect();
            for id in tiny {
                self.selection.remove(&id);
            }
            if self.active.is_some_and(|id| self.item(id).is_some_and(|i| i.tiny)) {
                self.active = None;
            }
            if self.selection_anchor.is_some_and(|id| self.item(id).is_some_and(|i| i.tiny)) {
                self.selection_anchor = None;
            }
        }
        vec![Effect::Regroup]
    }

    pub fn toggle_item(&mut self, id: ItemId) -> Vec<Effect> {
        if !self.selection.remove(&id) && self.index.contains_key(&id) {
            self.selection.insert(id);
        }
        self.selection_anchor = Some(id);
        vec![Effect::Reselect]
    }

    pub fn toggle_group(&mut self, gi: usize) -> Vec<Effect> {
        if let Some(g) = self.groups().get(gi) {
            results::toggle_group(&mut self.selection, &g.items);
        }
        vec![Effect::Reselect]
    }

    pub fn select_all_visible(&mut self) -> Vec<Effect> {
        let ids = results::visible_ids(&self.groups());
        if ids.is_empty() {
            return vec![];
        }
        self.selection.extend(ids);
        vec![Effect::Reselect]
    }

    pub fn select_all_intact(&mut self) -> Vec<Effect> {
        let Some(f) = self.filter() else { return vec![] };
        let ids = results::intact_ids(&self.items, &f);
        if ids.is_empty() {
            return vec![];
        }
        self.selection.extend(ids);
        vec![Effect::Reselect]
    }

    pub fn select_range(&mut self, target: ItemId) -> Vec<Effect> {
        let visible = self.expanded_visible_ids();
        let Some(anchor) = self.selection_anchor else {
            return self.toggle_item(target);
        };
        let Some(a_idx) = visible.iter().position(|&id| id == anchor) else {
            return self.toggle_item(target);
        };
        let Some(t_idx) = visible.iter().position(|&id| id == target) else {
            return self.toggle_item(target);
        };
        let (lo, hi) = if a_idx <= t_idx { (a_idx, t_idx) } else { (t_idx, a_idx) };
        self.selection.extend(visible[lo..=hi].iter().copied());
        self.active = Some(target);
        vec![Effect::Reselect]
    }

    pub fn clear_selection(&mut self) -> Vec<Effect> {
        self.selection.clear();
        vec![Effect::Reselect]
    }

    pub fn open_item(&mut self, id: ItemId) -> Vec<Effect> {
        self.active = Some(id);
        self.selection_anchor = Some(id);
        vec![Effect::Reselect]
    }

    pub fn open_lightbox(&mut self, id: ItemId) -> Vec<Effect> {
        if self.item(id).is_none() {
            return vec![];
        }
        self.active = Some(id);
        self.selection_anchor = Some(id);
        self.lightbox = Some(id);
        self.lightbox_zoom = 0;
        self.overlay = Some(Overlay::Lightbox);
        vec![Effect::Reselect, Effect::LoadLightbox(id)]
    }

    /// `(1-based index, total, previous item, next item)` within expanded visible results.
    pub fn lightbox_neighbors(&self) -> (usize, usize, Option<ItemId>, Option<ItemId>) {
        let Some(cur) = self.lightbox else {
            return (0, 0, None, None);
        };
        let visible = self.expanded_visible_ids();
        let Some(pos) = visible.iter().position(|&id| id == cur) else {
            return (0, visible.len(), None, None);
        };
        let prev = pos.checked_sub(1).and_then(|i| visible.get(i).copied());
        let next = visible.get(pos + 1).copied();
        (pos + 1, visible.len(), prev, next)
    }

    pub fn step_lightbox(&mut self, delta: i32) -> Vec<Effect> {
        let (_, _, prev, next) = self.lightbox_neighbors();
        let target = if delta < 0 {
            prev
        } else if delta > 0 {
            next
        } else {
            None
        };
        let Some(id) = target else { return vec![] };
        self.active = Some(id);
        self.selection_anchor = Some(id);
        self.lightbox = Some(id);
        self.lightbox_zoom = 0;
        vec![Effect::Reselect, Effect::LoadLightbox(id)]
    }

    pub fn set_lightbox_zoom(&mut self, step: i32) {
        self.lightbox_zoom = match step {
            0 => 0,
            s if s > 0 => (self.lightbox_zoom + 1).min(3),
            _ => self.lightbox_zoom.saturating_sub(1),
        };
    }

    pub fn repairable_count(&self) -> usize {
        self.items.iter().filter(|i| i.repairable).count()
    }

    pub fn has_earlier_in_tab(&self) -> bool {
        self.tab.is_some_and(|k| self.items.iter().any(|i| i.kind == k && i.earlier_version.is_some()))
    }

    pub fn has_repairable_in_tab(&self) -> bool {
        self.tab.is_some_and(|k| self.items.iter().any(|i| i.kind == k && i.repairable))
    }

    pub fn has_intact_in_tab(&self) -> bool {
        self.filter().is_some_and(|f| !results::intact_ids(&self.items, &f).is_empty())
    }

    /// Add a user-picked custom destination folder, returning whether it is
    /// allowed (`Ok`), too full (`TooSmall`), or on the source drive (`Source`).
    pub fn add_custom_target(&mut self, target: SaveTarget) -> TargetStatus {
        let needed = self.selected_bytes();
        let status = self.target_status(&target, needed);
        if status == TargetStatus::Source {
            return status;
        }
        if let Some(pos) = self.targets.iter().position(|t| t.path == target.path) {
            self.targets[pos] = target.clone();
            if status == TargetStatus::Ok {
                self.save.target = Some(pos);
            }
        } else {
            self.custom_targets.retain(|t| t.path != target.path);
            self.custom_targets.push(target.clone());
            self.targets.push(target);
            if status == TargetStatus::Ok {
                self.save.target = Some(self.targets.len() - 1);
            }
        }
        status
    }

    // ------------------------------------------------------------ save

    pub fn go_to_save(&mut self) -> Vec<Effect> {
        if self.selection.is_empty() {
            return vec![];
        }
        self.screen = Screen::Save;
        self.save.result = None;
        self.save.progress = None;
        let needed = self.selected_bytes();
        if self
            .save
            .target
            .is_none_or(|i| self.targets.get(i).is_none_or(|t| self.target_status(t, needed) != TargetStatus::Ok))
        {
            self.save.target = self.best_target(needed);
        }
        vec![Effect::Send(Command::ListTargets { recovering: self.drive.clone() })]
    }

    pub fn pick_target(&mut self, i: usize) {
        let needed = self.selected_bytes();
        if let Some(t) = self.targets.get(i)
            && self.target_status(t, needed) == TargetStatus::Ok
        {
            self.save.target = Some(i);
        }
    }

    pub fn start_save(&mut self) -> Vec<Effect> {
        let Some(t) = self.save.target.and_then(|i| self.targets.get(i)) else { return vec![] };
        let mut items: Vec<ItemId> = self.selection.iter().copied().collect();
        items.sort();
        let into = t.path.clone();
        self.save.saving = true;
        self.save.cancelling = false;
        self.save.asked = items.len();
        self.save.progress = Some((0, items.len() as u32, 0, self.selected_bytes()));
        self.error = None;
        vec![Effect::Send(Command::Save { items, into })]
    }

    /// "Stop saving": the session finishes the current file and replies
    /// with `Saved { cancelled: true }`.
    pub fn cancel_save(&mut self) -> Vec<Effect> {
        if !self.save.saving || self.save.cancelling {
            return vec![];
        }
        self.save.cancelling = true;
        vec![Effect::Send(Command::CancelSave)]
    }

    /// Only finished, nonempty file saves have a folder of copies to share.
    /// An image copy has its own Done screen and can contain an entire disk.
    pub fn share_folder(&self) -> Option<&std::path::Path> {
        let result = self.save.result.as_ref()?;
        (self.screen == Screen::Done
            && self.image_copy_result.is_none()
            && !self.save.saving
            && !result.cancelled
            && result.saved > 0)
            .then_some(result.folder.as_path())
    }

    /// Whether the source drive is a removable/external physical drive that can
    /// be safely ejected from the Done screen.
    pub fn can_eject(&self) -> bool {
        self.screen == Screen::Done
            && !self.save.saving
            && !self.save.ejecting
            && !self.save.ejected
            && self.drive_info().is_some_and(|d| {
                !d.system
                    && matches!(
                        d.kind,
                        DriveKind::SdCard | DriveKind::UsbStick | DriveKind::ExternalHdd | DriveKind::ExternalSsd
                    )
            })
    }

    pub fn eject_drive(&mut self) -> Vec<Effect> {
        if !self.can_eject() {
            return vec![];
        }
        let Some(drive) = self.drive.clone() else { return vec![] };
        self.save.ejecting = true;
        self.save.eject_error = None;
        vec![Effect::Send(Command::Eject { drive })]
    }

    // ------------------------------------------------------------ repair

    /// "Repair…" on a video that won't play.
    pub fn open_repair(&mut self, id: ItemId) -> Vec<Effect> {
        if !self.item(id).is_some_and(|i| i.repairable) || self.repair_working() {
            return vec![];
        }
        self.repair = Some(RepairState::single(id));
        self.overlay = Some(Overlay::Repair);
        // Fresh places to save, for the repaired copy.
        vec![Effect::Send(Command::ListTargets { recovering: self.drive.clone() })]
    }

    /// "Repair all videos…" for all selected repairable videos (or all
    /// repairable videos if fewer than 2 are selected).
    pub fn open_repair_all(&mut self) -> Vec<Effect> {
        if self.repair_working() {
            return vec![];
        }
        let selected: Vec<ItemId> =
            self.items.iter().filter(|i| i.repairable && self.selection.contains(&i.id)).map(|i| i.id).collect();
        let ids: Vec<ItemId> = if selected.len() >= 2 {
            selected
        } else {
            self.items.iter().filter(|i| i.repairable).map(|i| i.id).collect()
        };
        if ids.len() <= 1 {
            return ids.first().map_or_else(Vec::new, |&id| self.open_repair(id));
        }
        let Some(state) = RepairState::batch(ids) else { return vec![] };
        self.repair = Some(state);
        self.overlay = Some(Overlay::Repair);
        vec![Effect::Send(Command::ListTargets { recovering: self.drive.clone() })]
    }

    pub fn repair_working(&self) -> bool {
        self.repair.as_ref().is_some_and(|r| matches!(r.stage, RepairStage::Working { .. }))
    }

    pub fn standalone_repair_working(&self) -> bool {
        self.standalone_repair.as_ref().is_some_and(|r| matches!(r.stage, StandaloneRepairStage::Working { .. }))
    }

    /// Enter standalone "Copy a drive to a disk image" mode.
    pub fn start_image_only_mode(&mut self) -> Vec<Effect> {
        self.image_only_mode = true;
        self.image_copy_result = None;
        if self.answers().is_none() {
            self.what = Some(WhatHappened::NotSure);
            self.used_since = Some(UsedSince::NotSure);
            self.when = Some(WhenHappened::ThisWeek);
            self.everything = true;
        }
        self.drive = None;
        self.plan = None;
        self.plan_error = None;
        self.error = None;
        self.screen = Screen::Drive;
        vec![Effect::Send(Command::ListDrives)]
    }

    /// Leave image-only mode and return to normal intake.
    pub fn exit_image_only_mode(&mut self) {
        self.image_only_mode = false;
        self.want_copy_first = false;
        self.copy_first = false;
        self.screen = Screen::Happened;
        self.question = Question::What;
        self.error = None;
    }

    pub fn set_include_live(&mut self, on: bool) {
        self.include_live = on;
    }

    pub fn set_include_overwritten(&mut self, on: bool) {
        self.include_overwritten = on;
    }

    /// Open the standalone "Repair a video file…" sheet.
    pub fn open_standalone_repair(&mut self, broken: Option<PathBuf>) -> Vec<Effect> {
        if self.standalone_repair_working() {
            return vec![];
        }
        self.standalone_repair = Some(StandaloneRepair::new(broken));
        self.overlay = Some(Overlay::RepairFile);
        vec![Effect::Send(Command::ListTargets { recovering: self.drive.clone() })]
    }

    pub fn set_standalone_broken(&mut self, path: PathBuf) {
        if let Some(r) = &mut self.standalone_repair
            && !matches!(r.stage, StandaloneRepairStage::Working { .. })
        {
            r.broken = Some(path);
            r.stage = StandaloneRepairStage::Setup;
        }
    }

    pub fn set_standalone_reference(&mut self, path: PathBuf) {
        if let Some(r) = &mut self.standalone_repair
            && !matches!(r.stage, StandaloneRepairStage::Working { .. })
        {
            r.reference = Some(path);
            r.stage = StandaloneRepairStage::Setup;
        }
    }

    pub fn set_standalone_target(&mut self, path: PathBuf) {
        if let Some(r) = &mut self.standalone_repair
            && !matches!(r.stage, StandaloneRepairStage::Working { .. })
        {
            r.into = Some(path);
            r.stage = StandaloneRepairStage::Setup;
        }
    }

    /// Default or user-chosen destination folder for the standalone repair output.
    pub fn standalone_repair_target(&self) -> Option<PathBuf> {
        let r = self.standalone_repair.as_ref()?;
        if let Some(into) = &r.into {
            return Some(into.clone());
        }
        let needed = 16 << 20;
        let broken = r.broken.as_deref();
        let safe_for_broken = |t: &SaveTarget| {
            t.free >= needed
                && broken.is_none_or(|b| {
                    !matches!(foundling_sys::same_physical_disk(b, &t.path), foundling_sys::SameDevice::Yes { .. })
                })
        };
        self.targets
            .iter()
            .filter(|t| safe_for_broken(t) && !matches!(t.kind, DriveKind::SdCard | DriveKind::UsbStick))
            .max_by_key(|t| (t.home, t.free))
            .or_else(|| self.targets.iter().filter(|t| safe_for_broken(t)).max_by_key(|t| t.free))
            .map(|t| t.path.clone())
    }

    pub fn start_standalone_repair(&mut self) -> Vec<Effect> {
        let into = self.standalone_repair_target();
        let Some(r) = &mut self.standalone_repair else { return vec![] };
        if matches!(r.stage, StandaloneRepairStage::Working { .. }) {
            return vec![];
        }
        let (Some(broken), Some(reference), Some(into)) = (r.broken.clone(), r.reference.clone(), into) else {
            return vec![];
        };
        r.stage = StandaloneRepairStage::Working { done: 0, total: 0, cancelling: false };
        vec![Effect::Send(Command::RepairVideoFile { broken, reference, into })]
    }

    pub fn stop_standalone_repair(&mut self) -> Vec<Effect> {
        if let Some(r) = &mut self.standalone_repair
            && let StandaloneRepairStage::Working { cancelling, .. } = &mut r.stage
            && !*cancelling
        {
            *cancelling = true;
            return vec![Effect::Send(Command::CancelRepair)];
        }
        vec![]
    }

    pub fn reset_standalone_repair(&mut self) {
        if let Some(r) = &mut self.standalone_repair
            && !matches!(r.stage, StandaloneRepairStage::Working { .. })
        {
            r.stage = StandaloneRepairStage::Setup;
        }
    }

    pub fn close_standalone_repair(&mut self) {
        if !self.standalone_repair_working() {
            self.standalone_repair = None;
            if self.overlay == Some(Overlay::RepairFile) {
                self.overlay = None;
            }
        }
    }

    /// Active progress `(0.0..=1.0, paused)` across saving, repairing, or
    /// searching/copying, for window title and taskbar/dock indicators.
    pub fn active_progress(&self) -> Option<(f32, bool)> {
        if self.save.saving {
            let (fd, ft, bd, bt) = self.save.progress.unwrap_or((0, 0, 0, 0));
            let frac = if bt > 0 {
                (bd as f64 / bt as f64).clamp(0.0, 1.0) as f32
            } else if ft > 0 {
                (fd as f64 / ft as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            return Some((frac, false));
        }
        if let Some(r) = &self.standalone_repair
            && let StandaloneRepairStage::Working { done, total, .. } = r.stage
        {
            let frac = if total > 0 { (done as f64 / total as f64).clamp(0.0, 1.0) as f32 } else { 0.0 };
            return Some((frac, false));
        }
        if let Some(r) = &self.repair
            && let RepairStage::Working { done, total, .. } = r.stage
        {
            let clip_frac = if total > 0 { (done as f64 / total as f64).clamp(0.0, 1.0) } else { 0.0 };
            let frac = if r.batch_total > 1 {
                ((r.batch_done as f64 + clip_frac) / r.batch_total as f64).clamp(0.0, 1.0) as f32
            } else {
                clip_frac as f32
            };
            return Some((frac, false));
        }
        if self.screen == Screen::Search && self.search.finished.is_none() {
            if self.search.system
                && self.search.progress.as_ref().is_none_or(|p| p.total == 0 || Some(p.phase) != self.search.phase)
            {
                return None;
            }
            let frac = self.search.progress.as_ref().map_or(0.0, Progress::fraction);
            let paused = self.search.paused || self.search.gone;
            return Some((frac, paused));
        }
        None
    }

    /// Whether closing the window now would silently stop a save, copy, eject, or repair.
    pub fn needs_close_confirm(&self) -> bool {
        self.save.saving
            || self.save.ejecting
            || self.repair_working()
            || self.standalone_repair_working()
            || (self.image_only_mode && self.running())
    }

    /// Ask before closing while saving or repairing. Returns `true` if a
    /// confirmation sheet was opened.
    pub fn request_close_confirm(&mut self) -> bool {
        if self.needs_close_confirm() {
            self.overlay = Some(Overlay::CloseConfirm);
            true
        } else {
            false
        }
    }

    /// Close the current overlay (keeping a running repair sheet visible, or
    /// returning to it if dismissing close confirmation mid-repair).
    pub fn close_overlay(&mut self) {
        if self.overlay == Some(Overlay::Resume) {
            self.resuming = None;
            self.resume_waiting = false;
        }
        match self.overlay {
            Some(Overlay::Repair) => self.close_repair(),
            Some(Overlay::RepairFile) => self.close_standalone_repair(),
            Some(Overlay::CloseConfirm) => {
                self.overlay = if self.repair_working() {
                    Some(Overlay::Repair)
                } else if self.standalone_repair_working() {
                    Some(Overlay::RepairFile)
                } else {
                    None
                };
            }
            Some(Overlay::Lightbox) => {
                self.lightbox = None;
                self.lightbox_zoom = 0;
                self.overlay = None;
            }
            _ => self.overlay = None,
        }
    }

    /// The file window for the reference is open.
    pub fn choosing_reference(&mut self) {
        if let Some(r) = &mut self.repair
            && !matches!(r.stage, RepairStage::Working { .. })
        {
            r.stage = RepairStage::Choosing;
        }
    }

    /// The file window was closed without a choice.
    pub fn reference_cancelled(&mut self) {
        if let Some(r) = &mut self.repair
            && r.stage == RepairStage::Choosing
        {
            r.stage = RepairStage::Explain;
        }
    }

    /// Where the repaired copy goes: the place picked for saving, if it
    /// still has room, else the best place.
    pub fn repair_target(&self) -> Option<&SaveTarget> {
        let r = self.repair.as_ref()?;
        let sum_sizes: u64 = r
            .all_items
            .iter()
            .copied()
            .filter_map(|id| self.item(id).map(|it| it.size))
            .fold(0u64, u64::saturating_add);
        if sum_sizes == 0 && self.item(r.item).is_none() {
            return None;
        }
        let needed = sum_sizes.saturating_add(16 << 20);
        let picked = self
            .save
            .target
            .filter(|&i| self.targets.get(i).is_some_and(|t| self.target_status(t, needed) == TargetStatus::Ok));
        picked.or_else(|| self.best_target(needed)).and_then(|i| self.targets.get(i))
    }

    /// The person picked the video that plays: start repairing.
    pub fn reference_chosen(&mut self, reference: PathBuf) -> Vec<Effect> {
        let Some(r) = self.repair.as_ref().filter(|r| !matches!(r.stage, RepairStage::Working { .. })) else {
            return vec![];
        };
        let items = r.all_items.clone();
        let Some(first) = items.first().copied() else {
            return vec![];
        };
        let into = self.repair_target().map(|t| t.path.clone());
        let Some(r) = &mut self.repair else { return vec![] };
        match into {
            Some(into) => {
                r.item = first;
                r.queue = items.iter().copied().skip(1).collect();
                r.batch_total = items.len();
                r.batch_done = 0;
                r.batch_repaired = 0;
                r.batch_failed = 0;
                r.batch_folder = None;
                r.batch_last_file = None;
                r.batch_last_error = None;
                r.reference = Some(reference.clone());
                r.into = Some(into.clone());
                r.stage = RepairStage::Working { done: 0, total: 0, cancelling: false };
                vec![Effect::Send(Command::RepairVideo { item: first, reference, into })]
            }
            None => {
                r.stage = RepairStage::NoPlace;
                vec![]
            }
        }
    }

    fn advance_or_finish_batch(&mut self, cancelled: bool, last_err: Option<Message>) -> Vec<Effect> {
        let Some(r) = &mut self.repair else { return vec![] };
        if self.overlay == Some(Overlay::CloseConfirm) {
            self.overlay = Some(Overlay::Repair);
        }
        if !cancelled
            && let (Some(next), Some(reference), Some(into)) =
                (r.queue.pop_front(), r.reference.clone(), r.into.clone())
        {
            r.item = next;
            r.stage = RepairStage::Working { done: 0, total: 0, cancelling: false };
            return vec![Effect::Send(Command::RepairVideo { item: next, reference, into })];
        }
        r.queue.clear();
        if r.batch_repaired == 0
            && let Some(msg) = last_err
        {
            r.stage = RepairStage::Failed(msg.clone());
            return if cancelled {
                vec![]
            } else {
                vec![Effect::Notify {
                    title: tr("Videos couldn't be repaired").into(),
                    body: crate::text::render(&msg),
                    urgent: true,
                }]
            };
        }
        let summary = RepairBatchSummary {
            total: r.batch_total,
            repaired: r.batch_repaired,
            failed: r.batch_failed,
            cancelled,
            folder: r.batch_folder.clone(),
            last_file: r.batch_last_file.clone(),
            last_error: r.batch_last_error.clone(),
        };
        let urgent = summary.failed > 0 && !cancelled;
        let body = if summary.failed > 0 {
            let main = trn(
                "Repaired {n} of {total} video",
                "Repaired {n} of {total} videos",
                summary.repaired,
                &[("total", &format::thousands(summary.total as u64))],
            );
            let failed = trn("{n} couldn't be repaired", "{n} couldn't be repaired", summary.failed, &[]);
            trf("{done} ({failed}).", &[("done", &main), ("failed", &failed)])
        } else {
            trn(
                "Repaired {n} video. Ready in the save folder.",
                "Repaired {n} videos. Ready in the save folder.",
                summary.repaired,
                &[],
            )
        };
        r.stage = RepairStage::BatchDone(summary);
        if cancelled { vec![] } else { vec![Effect::Notify { title: tr("Videos repaired").into(), body, urgent }] }
    }

    /// "Stop" while repairing.
    pub fn stop_repair(&mut self) -> Vec<Effect> {
        match &mut self.repair {
            Some(RepairState { stage: RepairStage::Working { cancelling, .. }, .. }) if !*cancelling => {
                *cancelling = true;
                vec![Effect::Send(Command::CancelRepair)]
            }
            _ => vec![],
        }
    }

    /// Close the repair sheet, unless a repair is running or choosing a file.
    pub fn close_repair(&mut self) {
        if self.repair.as_ref().is_some_and(|r| matches!(r.stage, RepairStage::Working { .. } | RepairStage::Choosing))
        {
            return;
        }
        self.repair = None;
        if self.overlay == Some(Overlay::Repair) {
            self.overlay = None;
        }
    }

    /// "Choose another video…" after a repair didn't work.
    pub fn repair_again(&mut self) {
        if let Some(r) = &mut self.repair
            && !matches!(r.stage, RepairStage::Working { .. })
        {
            r.stage = RepairStage::Explain;
        }
    }

    // ------------------------------------------------------------ events

    pub fn apply(&mut self, ev: Event) -> Vec<Effect> {
        match ev {
            Event::Hello { privileged, .. } => {
                self.privileged = privileged;
                vec![]
            }
            Event::Drives { drives } => {
                self.drives = drives;
                // Opened disk images stay in the list (a new session doesn't know them).
                for img in &self.images {
                    if !self.drives.iter().any(|d| d.id == img.id) {
                        self.drives.push(img.clone());
                    }
                }
                if let Some(id) = &self.drive
                    && self.screen == Screen::Drive
                    && !self.drives.iter().any(|d| &d.id == id)
                {
                    self.drive = None;
                    self.folder = None;
                }
                if self.resume_waiting {
                    return self.try_resume();
                }
                vec![]
            }
            Event::Phones { phones } => {
                self.phones = phones;
                vec![]
            }
            Event::ImageOpened { drive } => {
                self.opening_image = false;
                let name = drive.name.clone();
                self.images.retain(|d| d.id != drive.id);
                self.images.push(drive.clone());
                self.drives.retain(|d| d.id != drive.id);
                self.drives.push(drive.clone());
                if self.screen == Screen::Drive || self.screen == Screen::Happened || self.drive.is_none() {
                    if self.drive.as_ref() != Some(&drive.id) {
                        self.custom_copy_target = None;
                        self.custom_targets.clear();
                    }
                    self.folder = None;
                    self.locating = false;
                    self.deep = false;
                    self.drive = Some(drive.id);
                }
                if self.screen == Screen::Happened {
                    vec![Effect::Toast(trf("Opened disk image “{name}”", &[("name", &name)]))]
                } else {
                    vec![]
                }
            }
            Event::Checkpoint(c) => {
                let found = self.found_count();
                match &mut self.saved {
                    Some(s) if self.search.started && self.search.finished.is_none() => {
                        s.apply(c);
                        s.found = found;
                        vec![Effect::StoreResume(Box::new(s.clone()))]
                    }
                    _ => vec![],
                }
            }
            Event::Preview(_) => vec![],
            Event::Targets { targets } => {
                let old = self.save.target.and_then(|i| self.targets.get(i)).map(|t| t.path.clone());
                let prev = std::mem::take(&mut self.custom_targets);
                self.custom_targets = prev
                    .into_iter()
                    .filter(|c| self.target_status(c, 0) != TargetStatus::Source)
                    .map(|mut c| {
                        if let Some(free) = foundling_sys::free_space(&c.path) {
                            c.free = free;
                        }
                        c
                    })
                    .collect();
                let mut merged = targets;
                for c in &self.custom_targets {
                    if !merged.iter().any(|t| t.path == c.path) {
                        merged.push(c.clone());
                    }
                }
                self.targets = merged;
                let needed = self.selected_bytes();
                self.save.target = old
                    .and_then(|p| self.targets.iter().position(|t| t.path == p))
                    .filter(|&i| self.target_status(&self.targets[i], needed) == TargetStatus::Ok)
                    .or_else(|| self.best_target(needed));
                vec![]
            }
            Event::Plan(mut p) => {
                if Some(&p.drive) == self.drive.as_ref() {
                    if self.want_copy_first {
                        self.want_copy_first = false;
                        if !p.steps.iter().any(|s| matches!(s, PlanStep::CopyFirst { .. })) {
                            let at = p.steps.iter().position(|s| *s == PlanStep::Protect).map_or(0, |i| i + 1);
                            p.steps.insert(at, PlanStep::CopyFirst { recommended: true });
                        }
                        p.steps.iter_mut().for_each(|s| {
                            if let PlanStep::CopyFirst { recommended } = s {
                                *recommended = true;
                            }
                        });
                    }
                    self.copy_first = p.steps.iter().any(|s| matches!(s, PlanStep::CopyFirst { recommended: true }));
                    self.plan = Some(p);
                    self.plan_error = None;
                }
                vec![]
            }
            Event::Phase { phase } => {
                self.search.phase = Some(phase);
                if matches!(phase, Phase::FileSystem | Phase::ContentSearch) {
                    self.search.searched = true;
                }
                self.search.log.push(format!("phase: {phase:?}"));
                vec![]
            }
            Event::Protection { lines } => {
                for l in &lines {
                    if !self.search.protection.contains(l) {
                        self.search.log.push(format!("protect: {} → {:?}", l.text, l.outcome));
                    }
                }
                self.search.protection = lines;
                vec![]
            }
            Event::Progress { phase, done, total, eta_secs } => {
                self.search.progress = Some(Progress { phase, done, total, eta_secs });
                if self.search.phase.is_none() {
                    self.search.phase = Some(phase);
                }
                vec![]
            }
            Event::Found { items } => {
                let matters = self.matters_kinds();
                for it in items {
                    if self.index.contains_key(&it.id) {
                        continue;
                    }
                    if !self.showing_all && self.folder.as_ref().is_some_and(|f| !f.includes(&it)) {
                        self.other_items.push(it);
                        continue;
                    }
                    if !self.search.system && self.folder.is_none() && results::preselect(&it, &matters) {
                        self.selection.insert(it.id);
                    }
                    if !self.hide_tiny || !it.tiny {
                        self.search.recent.push_front(it.id);
                        self.search.recent.truncate(12);
                    }
                    self.index.insert(it.id, self.items.len());
                    self.items.push(it);
                }
                self.ensure_tab();
                vec![Effect::Regroup]
            }
            Event::BlankCheck { blank_percent, conclusive, mostly_blank } => {
                self.search.blank = Some(BlankCheck { blank_percent, conclusive, mostly_blank });
                self.search.log.push(format!("blank check: {blank_percent}% blank"));
                vec![]
            }
            Event::Health(h) => {
                let mut fx = vec![];
                let running = self.screen == Screen::Search && self.search.phase.is_some();
                if running && Some(&h.drive) == self.drive.as_ref() {
                    let before = self.health.get(&h.drive).map_or(HealthLevel::Good, |o| o.level);
                    if h.level > before && h.level >= HealthLevel::Worn {
                        self.search.log.push(format!("health: {:?}", h.level));
                        self.search.health_worse = Some(h.clone());
                        if h.level == HealthLevel::Failing {
                            fx.push(Effect::Notify {
                                title: self
                                    .drive_noun()
                                    .pick(
                                        tr("Trouble reading this card"),
                                        tr("Trouble reading this stick"),
                                        tr("Trouble reading this drive"),
                                    )
                                    .into(),
                                body: self
                                    .drive_noun()
                                    .pick(
                                        tr("Foundling recommends stopping and copying this card first."),
                                        tr("Foundling recommends stopping and copying this stick first."),
                                        tr("Foundling recommends stopping and copying this drive first."),
                                    )
                                    .into(),
                                urgent: true,
                            });
                        }
                    }
                }
                self.health.insert(h.drive.clone(), h);
                fx
            }
            Event::ReadTrouble(t) => {
                let mut fx = vec![];
                let was_struggling = self.search.trouble.as_ref().is_some_and(|o| o.struggling);
                if t.struggling && !was_struggling {
                    self.search.trouble_dismissed = false;
                    fx.push(Effect::Notify {
                        title: self
                            .drive_noun()
                            .pick(
                                tr("Trouble reading this card"),
                                tr("Trouble reading this stick"),
                                tr("Trouble reading this drive"),
                            )
                            .into(),
                        body: self
                            .drive_noun()
                            .pick(
                                tr("Foundling recommends stopping and copying this card first."),
                                tr("Foundling recommends stopping and copying this stick first."),
                                tr("Foundling recommends stopping and copying this drive first."),
                            )
                            .into(),
                        urgent: true,
                    });
                }
                self.search.log.push(format!(
                    "read trouble: {} bytes in {} areas, {} slow reads{}",
                    t.unreadable_bytes,
                    t.unreadable_areas,
                    t.slow_reads,
                    if t.struggling { ", struggling" } else { "" }
                ));
                self.search.trouble = Some(t);
                fx
            }
            Event::DriveGone => {
                self.search.gone = true;
                self.search.log.push("drive removed".into());
                vec![Effect::Notify {
                    title: self
                        .drive_noun()
                        .pick(tr("Card disconnected"), tr("Stick disconnected"), tr("Drive disconnected"))
                        .into(),
                    body: self
                        .drive_noun()
                        .pick(
                            tr("Plug the card back in to carry on."),
                            tr("Plug the stick back in to carry on."),
                            tr("Plug the drive back in to carry on."),
                        )
                        .into(),
                    urgent: true,
                }]
            }
            Event::DriveBack => {
                self.search.gone = false;
                self.search.log.push("drive back".into());
                let back = self.drive_noun().pick(
                    tr("The card is back. Carrying on from where it stopped."),
                    tr("The stick is back. Carrying on from where it stopped."),
                    tr("The drive is back. Carrying on from where it stopped."),
                );
                vec![Effect::Toast(back.into())]
            }
            Event::Paused => {
                self.search.paused = true;
                vec![]
            }
            Event::Resumed => {
                self.search.paused = false;
                vec![]
            }
            Event::Finished { stopped_early } => {
                self.search.finished = Some(stopped_early);
                self.search.paused = false;
                self.search.confirm_stop = false;
                self.search.phase = Some(Phase::Done);
                self.search.log.push(format!("finished (stopped early: {stopped_early})"));
                if self.screen == Screen::Search && self.search.system {
                    // The first result may have arrived before the preferred kind.
                    self.tab = None;
                }
                self.ensure_tab();
                let mut fx = vec![Effect::Regroup];
                let saved = self.saved.take();
                if saved.is_some() {
                    fx.push(Effect::ForgetResume);
                }
                if self.image_only_mode && self.screen == Screen::Search {
                    self.search.stopping = false;
                    if !stopped_early {
                        if let Some(path) =
                            saved.as_ref().and_then(|s| s.image_to.clone()).or_else(|| self.image_path())
                        {
                            let drive_name = self.drive_info().map_or_else(String::new, |d| d.name.clone());
                            let target_name = if !self.image_target_name.is_empty() {
                                self.image_target_name.clone()
                            } else {
                                self.copy_target().map(crate::format::target_name).unwrap_or_default()
                            };
                            let unreadable = self.search.trouble.as_ref().map_or(0, |t| t.unreadable_bytes);
                            self.image_copy_result =
                                Some(ImageCopyResult { image_path: path, drive_name, target_name, unreadable });
                        }
                        self.screen = Screen::Done;
                        fx.push(Effect::Notify {
                            title: tr("Drive copy finished").into(),
                            body: tr("Your drive copy is ready.").into(),
                            urgent: false,
                        });
                    } else {
                        self.screen = Screen::Plan;
                        fx.push(Effect::Toast(
                            tr("Drive copy stopped. Start again whenever you're ready to carry on.").into(),
                        ));
                    }
                    return fx;
                }
                let erased = !self.search.system
                    && self.search.blank.is_some_and(|b| b.conclusive && b.mostly_blank)
                    && !self.search.anyway
                    && !self.search.searched
                    && !stopped_early;
                if erased && self.screen == Screen::Search {
                    // The session ended the job: this SSD already erased its free space.
                    self.screen = Screen::Erased;
                } else if self.search.stopping || (self.search.system && self.screen == Screen::Search) {
                    self.search.stopping = false;
                    self.screen = Screen::Results;
                }
                if !stopped_early {
                    let found = self.found_count();
                    let body = if erased {
                        tr("This SSD's free space is already blank.").into()
                    } else if found == 0 && self.folder.is_some() {
                        tr("No matches in this folder").into()
                    } else if found == 0 {
                        tr("No lost files were found.").into()
                    } else {
                        trn(
                            "Found {n} file ready to look through.",
                            "Found {n} files ready to look through.",
                            found,
                            &[],
                        )
                    };
                    fx.push(Effect::Notify { title: tr("Search finished").into(), body, urgent: false });
                }
                fx
            }
            Event::Thumbnail(_) => vec![],
            Event::SaveProgress { files_done, files_total, bytes_done, bytes_total } => {
                self.save.progress = Some((files_done, files_total, bytes_done, bytes_total));
                vec![]
            }
            Event::Saved { folder, saved, failed, cancelled } => {
                let damaged =
                    self.selected_items().iter().filter(|i| i.state == foundling_api::ItemState::MayBeDamaged).count();
                let target_name = self
                    .save
                    .target
                    .and_then(|i| self.targets.get(i))
                    .map(crate::format::target_name)
                    .unwrap_or_default();
                self.save.saving = false;
                self.save.cancelling = false;
                let unreadable = self.search.trouble.as_ref().map_or(0, |t| t.unreadable_bytes);
                let asked = self.save.asked;
                let any_failed = !failed.is_empty();
                self.save.result =
                    Some(SaveResult { folder, saved, failed, damaged, target_name, cancelled, asked, unreadable });
                self.screen = Screen::Done;
                if self.overlay == Some(Overlay::CloseConfirm) && !self.needs_close_confirm() {
                    self.overlay = None;
                }
                if cancelled {
                    vec![]
                } else {
                    let body = if any_failed {
                        trn(
                            "Saved {n} file. Some files couldn't be saved.",
                            "Saved {n} files. Some files couldn't be saved.",
                            saved as usize,
                            &[],
                        )
                    } else {
                        trn("Saved {n} file.", "Saved {n} files.", saved as usize, &[])
                    };
                    vec![Effect::Notify { title: tr("Saving finished").into(), body, urgent: any_failed }]
                }
            }
            Event::Released => {
                if self.screen == Screen::Done {
                    self.save.released = true;
                    self.search.privileged = false;
                }
                vec![]
            }
            Event::RepairProgress { item, done, total } => {
                if item == STANDALONE_REPAIR_ITEM {
                    if let Some(StandaloneRepair {
                        stage: StandaloneRepairStage::Working { done: d, total: t, .. },
                        ..
                    }) = &mut self.standalone_repair
                    {
                        (*d, *t) = (done, total);
                    }
                    return vec![];
                }
                if let Some(RepairState { item: i, stage: RepairStage::Working { done: d, total: t, .. }, .. }) =
                    &mut self.repair
                    && *i == item
                {
                    (*d, *t) = (done, total);
                }
                vec![]
            }
            Event::Repaired { item, result } => {
                if item == STANDALONE_REPAIR_ITEM {
                    if let Some(r) = &mut self.standalone_repair {
                        r.stage = StandaloneRepairStage::Done(result);
                        if self.overlay == Some(Overlay::CloseConfirm) {
                            self.overlay = Some(Overlay::RepairFile);
                        }
                        return vec![Effect::Notify {
                            title: tr("Video repaired").into(),
                            body: tr("Your repaired copy is ready.").into(),
                            urgent: false,
                        }];
                    }
                    return vec![];
                }
                let batch = self.repair.as_ref().is_some_and(|r| r.item == item && r.batch_total > 1);
                if batch {
                    let cancelled = self
                        .repair
                        .as_ref()
                        .is_some_and(|r| matches!(r.stage, RepairStage::Working { cancelling: true, .. }));
                    if let Some(r) = &mut self.repair {
                        r.batch_done += 1;
                        r.batch_repaired += 1;
                        r.batch_folder = Some(result.folder.clone());
                        r.batch_last_file = Some(result.file.clone());
                    }
                    return self.advance_or_finish_batch(cancelled, None);
                }
                if let Some(r) = self.repair.as_mut().filter(|r| r.item == item) {
                    r.stage = RepairStage::Done(result);
                    if self.overlay == Some(Overlay::CloseConfirm) {
                        self.overlay = Some(Overlay::Repair);
                    }
                    return vec![Effect::Notify {
                        title: tr("Video repaired").into(),
                        body: tr("Your repaired copy is ready in the save folder.").into(),
                        urgent: false,
                    }];
                }
                vec![]
            }
            Event::RepairFailed { item, message } => {
                self.search.log.push(format!("repair failed: {message}"));
                if item == STANDALONE_REPAIR_ITEM {
                    if let Some(r) = &mut self.standalone_repair {
                        let cancelled = matches!(r.stage, StandaloneRepairStage::Working { cancelling: true, .. });
                        let body = crate::text::render(&message);
                        r.stage = StandaloneRepairStage::Failed(message);
                        if self.overlay == Some(Overlay::CloseConfirm) {
                            self.overlay = Some(Overlay::RepairFile);
                        }
                        if !cancelled {
                            return vec![Effect::Notify {
                                title: tr("Video couldn't be repaired").into(),
                                body,
                                urgent: true,
                            }];
                        }
                    }
                    return vec![];
                }
                let batch = self.repair.as_ref().is_some_and(|r| r.item == item && r.batch_total > 1);
                if batch {
                    let cancelled = self
                        .repair
                        .as_ref()
                        .is_some_and(|r| matches!(r.stage, RepairStage::Working { cancelling: true, .. }));
                    if let Some(r) = &mut self.repair
                        && !cancelled
                    {
                        r.batch_done += 1;
                        r.batch_failed += 1;
                        r.batch_last_error = Some(message.clone());
                    }
                    return self.advance_or_finish_batch(cancelled, Some(message));
                }
                if let Some(r) = self.repair.as_mut().filter(|r| r.item == item) {
                    let cancelled = matches!(r.stage, RepairStage::Working { cancelling: true, .. });
                    let body = crate::text::render(&message);
                    r.stage = RepairStage::Failed(message);
                    if self.overlay == Some(Overlay::CloseConfirm) {
                        self.overlay = Some(Overlay::Repair);
                    }
                    if !cancelled {
                        return vec![Effect::Notify {
                            title: tr("Video couldn't be repaired").into(),
                            body,
                            urgent: true,
                        }];
                    }
                }
                vec![]
            }
            Event::Ejected { .. } => {
                self.save.ejecting = false;
                self.save.ejected = true;
                self.save.released = true;
                self.search.privileged = false;
                self.save.eject_error = None;
                let msg = self.drive_noun().pick(
                    tr("Card ejected safely."),
                    tr("Stick ejected safely."),
                    tr("Drive ejected safely."),
                );
                vec![Effect::Toast(msg.into())]
            }
            Event::EjectFailed { message, .. } => {
                self.search.log.push(format!("eject failed: {message}"));
                self.save.ejecting = false;
                self.save.eject_error = Some(message);
                vec![]
            }
            Event::Unprotected { restored, failed } => {
                self.unprotecting = false;
                let msg = if failed > 0 {
                    let main =
                        trn("Undid {n} leftover protection", "Undid {n} leftover protections", restored as usize, &[]);
                    let failed = trn("{n} couldn't be undone", "{n} couldn't be undone", failed as usize, &[]);
                    trf("{done} ({failed}).", &[("done", &main), ("failed", &failed)])
                } else if restored > 0 {
                    trn("Undid {n} leftover protection.", "Undid {n} leftover protections.", restored as usize, &[])
                } else {
                    tr("No leftover drive protections were found.").to_string()
                };
                vec![Effect::Toast(msg)]
            }
            // Only for the run's log file (the controller writes it).
            Event::Log { .. } => vec![],
            // The unlock dialog keeps its own state (`unlock.rs`).
            Event::Locked(_) => {
                if matches!(self.overlay, Some(Overlay::Help | Overlay::About | Overlay::Community | Overlay::Apps)) {
                    self.overlay = None;
                }
                vec![Effect::Notify {
                    title: tr("Unlock key needed").into(),
                    body: tr("Foundling paused the search until you enter the key or skip it.").into(),
                    urgent: true,
                }]
            }
            Event::Unlocked { .. } | Event::UnlockFailed { .. } | Event::LeftLocked { .. } => vec![],
            Event::Error { message } => self.on_error(message),
        }
    }

    fn on_error(&mut self, message: Message) -> Vec<Effect> {
        self.search.log.push(format!("error: {message}"));
        if let Some(r) = &mut self.standalone_repair
            && let StandaloneRepairStage::Working { cancelling, .. } = r.stage
        {
            let body = crate::text::render(&message);
            r.stage = StandaloneRepairStage::Failed(message);
            if self.overlay == Some(Overlay::CloseConfirm) {
                self.overlay = Some(Overlay::RepairFile);
            }
            return if cancelling {
                vec![]
            } else {
                vec![Effect::Notify { title: tr("Foundling stopped").into(), body, urgent: true }]
            };
        }
        if let Some(r) = &mut self.repair
            && let RepairStage::Working { cancelling, .. } = r.stage
        {
            if r.batch_total > 1 {
                if !cancelling {
                    r.batch_done += 1;
                    r.batch_failed += 1;
                    r.batch_last_error = Some(message.clone());
                }
                return self.advance_or_finish_batch(cancelling, Some(message));
            }
            let body = crate::text::render(&message);
            r.stage = RepairStage::Failed(message);
            if self.overlay == Some(Overlay::CloseConfirm) {
                self.overlay = Some(Overlay::Repair);
            }
            return if cancelling {
                vec![]
            } else {
                vec![Effect::Notify { title: tr("Foundling stopped").into(), body, urgent: true }]
            };
        }
        if std::mem::take(&mut self.opening_image) {
            self.error = Some(message);
            return vec![];
        }
        match self.screen {
            Screen::Plan if self.plan.is_none() => {
                self.plan_error = Some(message);
                vec![]
            }
            Screen::Search if self.search.finished.is_none() => {
                let body = crate::text::render(&message);
                self.search.error = Some(message);
                self.search.stopping = false;
                vec![Effect::Notify { title: tr("Foundling stopped").into(), body, urgent: true }]
            }
            Screen::Save if self.save.saving => {
                let body = crate::text::render(&message);
                self.save.saving = false;
                self.save.progress = None;
                self.error = Some(message);
                if self.overlay == Some(Overlay::CloseConfirm) && !self.needs_close_confirm() {
                    self.overlay = None;
                }
                vec![Effect::Notify { title: tr("Foundling stopped").into(), body, urgent: true }]
            }
            _ => {
                self.error = Some(message);
                vec![]
            }
        }
    }

    fn ensure_tab(&mut self) {
        let tabs = results::tabs_matching(&self.items, self.hide_tiny, self.quality, &self.query);
        if self.tab.is_none_or(|t| !tabs.iter().any(|(k, _)| *k == t)) {
            // Prefer the first kind the person said matters.
            let m = self.matters_kinds();
            self.tab = tabs.iter().find(|(k, _)| m.contains(k)).or(tabs.first()).map(|(k, _)| *k);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_api::{ItemState, Outlook, StepOutcome};

    fn drive(id: &str, kind: DriveKind, system: bool) -> DriveInfo {
        DriveInfo {
            id: DriveId(id.into()),
            name: id.into(),
            kind,
            size: 64_000_000_000,
            labels: vec!["EOS_DIGITAL".into()],
            file_systems: vec!["exFAT".into()],
            system,
            in_use: false,
            group: None,
        }
    }

    fn found(id: u32, kind: FileKind, tiny: bool) -> FoundItem {
        FoundItem {
            volume_offset: None,
            id: ItemId(id),
            kind,
            name: format!("IMG_{id}.JPG"),
            folder: Some("DCIM".into()),
            size: 5_000_000,
            state: ItemState::Complete,
            date: None,
            camera: None,
            tiny,
            reassembled: false,
            pieces: 0,
            name_guessed: false,
            repairable: false,
            earlier_version: None,
            name_only: false,
        }
    }

    fn sends(fx: &[Effect]) -> Vec<&Command> {
        fx.iter().filter_map(|e| if let Effect::Send(c) = e { Some(c) } else { None }).collect()
    }

    fn ready_to_start() -> AppState {
        let mut s = AppState::new();
        s.choose_what(0);
        s.choose_when(1);
        s.choose_used_since(0);
        assert_eq!(sends(&s.continue_to_drive()), [&Command::ListDrives]);
        s.apply(Event::Drives {
            drives: vec![
                drive("/dev/sdb", DriveKind::SdCard, false),
                drive("/dev/nvme0", DriveKind::InternalSsd, true),
            ],
        });
        s.pick_drive(1);
        assert_eq!(s.drive, Some(s.drives[1].id.clone()));
        assert!(s.begin_search(true).is_empty());
        s.pick_drive(0);
        let fx = s.continue_to_plan();
        assert!(matches!(sends(&fx)[0], Command::Plan { .. }));
        assert_eq!(s.screen, Screen::Plan);
        s
    }

    #[test]
    fn intake_needs_what_and_when() {
        let mut s = AppState::new();
        assert!(s.continue_to_drive().is_empty());
        s.choose_what(1);
        assert!(s.continue_to_drive().is_empty());
        s.choose_when(0);
        assert!(s.continue_to_drive().is_empty(), "formatted also asks whether it was used since");
        s.choose_used_since(3);
        assert!(!s.continue_to_drive().is_empty());
        assert_eq!(s.answers().unwrap().matters, [FileKind::Photo]);
        s.toggle_matter(1);
        assert_eq!(s.matters_kinds(), [FileKind::Photo, FileKind::Video]);
        s.toggle_matter(3);
        assert!(s.everything);
        assert!(s.matters_kinds().is_empty());
        s.toggle_matter(2);
        assert_eq!(s.matters_kinds(), [FileKind::Document]);
    }

    #[test]
    fn downloads_requires_consent_and_keeps_other_paths_available() {
        let mut s = ready_to_start();
        s.goto(Screen::Drive);
        s.drives = crate::demo::drives().into_iter().filter(|d| d.system).collect();
        let d = s.drives.iter().find(|d| d.system).unwrap().id.clone();
        assert!(s.pick_folder(&d, crate::location::Folder::new("Downloads".into(), 0, "Users/Alex/Downloads")));
        s.continue_to_plan();
        let plan = crate::demo::plan(&d, &s.answers().unwrap()).unwrap();
        s.apply(Event::Plan(plan.clone()));
        assert!(s.live_plan(), "{plan:?}");
        assert!(s.begin_search(true).is_empty());
        s.live_confirmed = true;
        assert!(s.begin_search(false).is_empty());
        let fx = s.begin_search(true);
        assert!(matches!(sends(&fx).as_slice(), [Command::StartSystem { deep: false, .. }]));
        assert!(!fx.iter().any(|f| matches!(f, Effect::StoreResume(_))));
        assert!(s.saved.is_none());
        assert!(!s.live_confirmed);
        let mut file = found(1, FileKind::Document, false);
        file.folder = Some("Users/Alex/Downloads/Trip".into());
        let mut other = found(2, FileKind::Photo, false);
        other.folder = Some("Backup/Users/Alex/Downloads".into());
        s.apply(Event::Found { items: vec![other, file] });
        assert_eq!(s.found_count(), 1);
        assert_eq!(s.tab, Some(FileKind::Document));
        assert!(s.selection.is_empty());
        s.apply(Event::BlankCheck { blank_percent: 100, mostly_blank: true, conclusive: true });
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.screen, Screen::Results);
        s.show_all_folders();
        assert_eq!(s.found_count(), 2);
        assert_eq!(s.index.get(&ItemId(2)), Some(&1));
        s.selection.insert(ItemId(2));
        assert!(matches!(&s.return_to_folder()[..], [Effect::Toast(_)]));
        assert!(s.showing_all);
        s.selection.clear();
        s.return_to_folder();
        assert!(!s.showing_all);
        assert_eq!(s.found_count(), 1);
        assert_eq!(s.item(ItemId(1)).unwrap().kind, FileKind::Document);
        s.deep = true;
        s.continue_to_plan();
        s.apply(Event::Plan(plan));
        assert!(s.begin_search(true).is_empty());
        s.live_confirmed = true;
        assert!(matches!(sends(&s.begin_search(true)).as_slice(), [Command::StartSystem { deep: true, .. }]));
        let mut pdf = found(3, FileKind::Document, false);
        pdf.folder = None;
        s.apply(Event::Found { items: vec![pdf] });
        assert_eq!(s.found_count(), 1);
        assert_eq!(s.search.recent.front(), Some(&ItemId(3)));
        assert!(crate::view::search_view(&s).sub.contains("original folder is unknown"));
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.groups()[0].key, results::GroupKey::ByContent);
        assert!(s.selection.is_empty());
        assert!(!s.can_search_deeper());
    }

    #[test]
    fn unavailable_records_offer_a_new_search_but_locked_data_does_not() {
        for message in [Message::SystemRecordsUnavailable, Message::StaysLocked] {
            let mut s = AppState::new();
            s.screen = Screen::Search;
            s.search.system = true;
            s.search.started = true;
            s.apply(Event::Error { message: message.clone() });
            assert_eq!(s.screen, Screen::Search);
            assert_eq!(s.can_search_deeper(), message == Message::SystemRecordsUnavailable);
            assert_eq!(crate::view::search_view(&s).head, "Search stopped");
            assert!(s.search.finished.is_none());
        }
    }

    #[test]
    fn a_drive_copy_or_format_never_offers_a_running_disk() {
        let mut s = ready_to_start();
        s.image_only_mode = true;
        s.pick_drive(1);
        assert_eq!(s.drive, Some(s.drives[0].id.clone()));
        s.image_only_mode = false;
        s.what = Some(WhatHappened::Formatted);
        s.pick_drive(1);
        assert_eq!(s.drive, Some(s.drives[0].id.clone()));
    }

    #[test]
    fn a_whole_search_from_start_to_saved() {
        let mut s = ready_to_start();
        s.apply(Event::Plan(PlanSummary {
            drive: DriveId("/dev/sdb".into()),
            outlook: Outlook::Good,
            headline: Message::PlanGoodChance { things: vec![] },
            explanation: Message::DeletedUnused,
            advice: vec![],
            steps: vec![PlanStep::Protect, PlanStep::QuickCheck, PlanStep::FileSystem, PlanStep::ContentSearch],
            file_system: Some("exFAT".into()),
            proceed: true,
            estimate_secs: 1500,
        }));
        assert!(s.plan.is_some());
        assert!(!s.copy_first);
        let fx = s.begin_search(true);
        match sends(&fx)[0] {
            Command::Start(st) => {
                assert!(st.protect);
                assert_eq!(st.image_to, None);
            }
            c => panic!("{c:?}"),
        }
        assert_eq!(s.screen, Screen::Search);
        assert!(!s.can_go_back_to(Screen::Happened));

        s.apply(Event::Phase { phase: Phase::Protecting });
        s.apply(Event::Protection {
            lines: vec![ProtectLine { text: Message::ProtectTrimBlocked, outcome: StepOutcome::Done, note: None }],
        });
        s.apply(Event::Found {
            items: vec![
                found(1, FileKind::Photo, false),
                found(2, FileKind::Video, false),
                found(3, FileKind::Photo, true),
            ],
        });
        assert_eq!(s.items.len(), 3);
        // Photos matter: only the photo is pre-selected; tiny ones never are.
        assert_eq!(s.selection, HashSet::from([ItemId(1)]));
        assert_eq!(s.search.recent, [ItemId(2), ItemId(1)]);
        assert_eq!(s.tab, Some(FileKind::Photo));
        // A duplicate is ignored.
        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false)] });
        assert_eq!(s.items.len(), 3);

        s.apply(Event::DriveGone);
        assert!(s.search.gone);
        let fx = s.apply(Event::DriveBack);
        assert!(matches!(&fx[0], Effect::Toast(t) if t.contains("card is back")));

        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.screen, Screen::Search);
        s.see_results();
        assert_eq!(s.screen, Screen::Results);
        s.toggle_item(ItemId(2));
        assert_eq!(s.selection.len(), 2);

        s.apply(Event::Targets {
            targets: vec![
                SaveTarget {
                    path: "/media/card".into(),
                    name: "Card".into(),
                    kind: DriveKind::SdCard,
                    free: u64::MAX,
                    drive: Some(DriveId("/dev/sdb".into())),
                    home: false,
                },
                SaveTarget {
                    path: "/home/you".into(),
                    name: "Home".into(),
                    kind: DriveKind::InternalSsd,
                    free: 50_000_000_000,
                    drive: None,
                    home: false,
                },
                SaveTarget {
                    path: "/media/backup".into(),
                    name: "Backup".into(),
                    kind: DriveKind::ExternalHdd,
                    free: 1_000,
                    drive: None,
                    home: false,
                },
            ],
        });
        s.go_to_save();
        assert_eq!(s.screen, Screen::Save);
        // The card itself is not allowed, the backup is too small.
        assert_eq!(s.save.target, Some(1));
        s.pick_target(0);
        assert_eq!(s.save.target, Some(1));
        let fx = s.start_save();
        match sends(&fx)[0] {
            Command::Save { items, into } => {
                assert_eq!(items, &[ItemId(1), ItemId(2)]);
                assert_eq!(into, &PathBuf::from("/home/you"));
            }
            c => panic!("{c:?}"),
        }
        s.apply(Event::Saved {
            folder: "/home/you/Foundling/Recovered".into(),
            saved: 2,
            failed: vec![],
            cancelled: false,
        });
        assert_eq!(s.screen, Screen::Done);
        assert_eq!(s.save.result.as_ref().unwrap().target_name, "Home");
    }

    #[test]
    fn sharing_is_only_available_for_completed_nonempty_file_saves() {
        let mut state = AppState::new();
        assert!(state.share_folder().is_none());
        for (saved, cancelled, allowed) in [(0, false, false), (1, true, false), (2, false, true)] {
            state.apply(Event::Saved { folder: "copies".into(), saved, failed: vec![], cancelled });
            assert_eq!(state.share_folder().is_some(), allowed);
        }
        state.save.saving = true;
        assert!(state.share_folder().is_none());
        state.save.saving = false;
        state.screen = Screen::Results;
        assert!(state.share_folder().is_none());
    }

    #[test]
    fn stopping_early_goes_to_results_when_finished() {
        let mut s = ready_to_start();
        s.begin_search(false);
        s.ask_stop(true);
        assert_eq!(sends(&s.stop_now()), [&Command::Stop]);
        assert_eq!(s.screen, Screen::Search);
        s.apply(Event::Finished { stopped_early: true });
        assert_eq!(s.screen, Screen::Results);
    }

    #[test]
    fn a_blank_ssd_ends_the_job_and_search_anyway_starts_again() {
        let mut s = ready_to_start();
        s.begin_search(true);
        let fx = s.apply(Event::BlankCheck { blank_percent: 99, conclusive: true, mostly_blank: true });
        assert!(sends(&fx).is_empty());
        assert_eq!(s.screen, Screen::Search);
        s.apply(Event::Phase { phase: Phase::Done });
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.screen, Screen::Erased);
        // Nothing is running, so the next click starts afresh.
        assert!(s.toggle_pause().is_empty());
        let fx = s.search_anyway();
        match sends(&fx)[0] {
            Command::Start(st) => assert!(st.search_anyway),
            c => panic!("{c:?}"),
        }
        assert_eq!(s.screen, Screen::Search);
        // The anyway job also sees the blank check, then searches and finishes.
        s.apply(Event::BlankCheck { blank_percent: 99, conclusive: true, mostly_blank: true });
        s.apply(Event::Phase { phase: Phase::ContentSearch });
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.screen, Screen::Search);
    }

    #[test]
    fn a_blank_card_that_was_searched_is_not_called_erased() {
        let mut s = ready_to_start();
        s.begin_search(true);
        s.apply(Event::BlankCheck { blank_percent: 95, conclusive: true, mostly_blank: true });
        s.apply(Event::Phase { phase: Phase::FileSystem });
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.screen, Screen::Search);
    }

    #[test]
    fn used_since_is_asked_only_for_deleted_or_formatted() {
        let mut s = AppState::new();
        s.choose_what(0);
        s.choose_when(0);
        assert!(s.asks_used_since());
        assert!(s.answers().is_none());
        s.choose_used_since(2);
        assert_eq!(s.answers().unwrap().used_since, UsedSince::ALot);
        s.choose_what(2);
        assert!(!s.asks_used_since());
        assert_eq!(s.answers().unwrap().used_since, UsedSince::NotSure);
    }

    #[test]
    fn questions_come_one_at_a_time_in_order() {
        let mut s = AppState::new();
        assert_eq!(s.question, Question::What);
        // Before the first answer, the count includes "saved to it since?".
        assert_eq!(s.question_number(), (1, 4));
        assert!(!s.question_answered());
        assert!(s.next_question().is_empty());
        assert_eq!(s.question, Question::What, "Continue waits for an answer");
        assert!(!s.previous_question(), "nothing before the first question");

        s.choose_what(1); // formatted
        assert!(s.next_question().is_empty());
        assert_eq!(s.question, Question::UsedSince);
        assert_eq!(s.question_number(), (2, 4));
        s.next_question();
        assert_eq!(s.question, Question::UsedSince);
        s.choose_used_since(0);
        s.next_question();
        assert_eq!((s.question, s.question_number()), (Question::When, (3, 4)));
        s.choose_when(2);
        s.next_question();
        assert_eq!((s.question, s.question_number()), (Question::Matters, (4, 4)));
        assert!(s.question_answered(), "what matters can be left as it is");
        assert_eq!(s.screen, Screen::Happened);
        assert_eq!(sends(&s.next_question()), [&Command::ListDrives]);
        assert_eq!(s.screen, Screen::Drive);
        // Questions don't move once the drive list is up.
        assert!(!s.previous_question());
        assert!(s.next_question().is_empty());
    }

    #[test]
    fn used_since_is_skipped_for_wont_open_and_not_sure() {
        let mut s = AppState::new();
        s.choose_what(2); // won't open
        assert_eq!(s.question_number(), (1, 3));
        s.next_question();
        assert_eq!((s.question, s.question_number()), (Question::When, (2, 3)));
        assert!(s.previous_question());
        assert_eq!(s.question, Question::What);
        s.choose_what(3); // not sure
        s.next_question();
        s.choose_when(0);
        s.next_question();
        assert_eq!((s.question, s.question_number()), (Question::Matters, (3, 3)));
        assert_eq!(s.answers().unwrap().used_since, UsedSince::NotSure);
    }

    #[test]
    fn back_keeps_answers() {
        let mut s = AppState::new();
        s.choose_what(0);
        s.next_question();
        s.choose_used_since(2);
        s.next_question();
        s.choose_when(1);
        s.next_question();
        s.toggle_matter(1);
        assert!(s.previous_question());
        assert_eq!(s.question, Question::When);
        assert!(s.previous_question());
        assert_eq!(s.question, Question::UsedSince);
        assert!(s.previous_question());
        assert_eq!(s.question, Question::What);
        assert_eq!(s.what, Some(WhatHappened::Deleted));
        assert_eq!(s.used_since, Some(UsedSince::ALot));
        assert_eq!(s.when, Some(WhenHappened::ThisWeek));
        assert_eq!(s.matters_kinds(), [FileKind::Photo, FileKind::Video]);
        // Forward again without changing anything.
        s.next_question();
        s.next_question();
        s.next_question();
        assert_eq!(s.question, Question::Matters);
        // Back from the drive list lands on the last question.
        s.next_question();
        assert_eq!(s.screen, Screen::Drive);
        s.goto(Screen::Happened);
        assert_eq!((s.screen, s.question), (Screen::Happened, Question::Matters));
    }

    #[test]
    fn changing_what_happened_changes_the_questions() {
        let mut s = AppState::new();
        s.choose_what(0); // deleted
        s.next_question();
        s.choose_used_since(2);
        s.next_question();
        s.choose_when(3);
        assert_eq!(s.question_number(), (3, 4));
        // Back to the start and switch to "won't open".
        s.previous_question();
        s.previous_question();
        s.choose_what(2);
        assert_eq!(s.question_number(), (1, 3));
        s.next_question();
        assert_eq!(s.question, Question::When, "saved-since is skipped");
        assert_eq!(s.answers().unwrap().used_since, UsedSince::NotSure, "the old answer is ignored");
        s.previous_question();
        assert_eq!(s.question, Question::What);
        // Back to "formatted": asked again, with the earlier answer kept.
        s.choose_what(1);
        s.next_question();
        assert_eq!(s.question, Question::UsedSince);
        assert_eq!(s.answers().unwrap().used_since, UsedSince::ALot);
        // If "what" changes while that question shows (only the tour does
        // this), it moves on to one that applies.
        s.choose_what(3);
        assert_eq!(s.question, Question::When);
    }

    #[test]
    fn moving_on_by_itself_only_from_the_same_question() {
        let mut s = AppState::new();
        assert!(s.auto_next(Question::What).is_empty());
        assert_eq!(s.question, Question::What, "no answer yet");
        s.choose_what(0);
        s.auto_next(Question::What);
        assert_eq!(s.question, Question::UsedSince);
        // A stale timer from the first question does nothing here.
        s.choose_used_since(0);
        s.auto_next(Question::What);
        assert_eq!(s.question, Question::UsedSince);
        // Went back before the timer fired: stays put.
        s.previous_question();
        s.auto_next(Question::UsedSince);
        assert_eq!(s.question, Question::What);
        s.next_question();
        s.auto_next(Question::UsedSince);
        s.choose_when(0);
        s.auto_next(Question::When);
        assert_eq!(s.question, Question::Matters);
        // The pick-any question waits for Continue.
        s.toggle_matter(2);
        assert!(s.auto_next(Question::Matters).is_empty());
        assert_eq!(s.screen, Screen::Happened);
    }

    #[test]
    fn cancelling_a_save() {
        let mut s = ready_to_start();
        s.begin_search(true);
        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false), found(2, FileKind::Photo, false)] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/t".into(),
                name: "T".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: None,
                home: false,
            }],
        });
        s.go_to_save();
        assert!(s.cancel_save().is_empty(), "not saving yet");
        s.start_save();
        assert_eq!(sends(&s.cancel_save()), [&Command::CancelSave]);
        assert!(s.cancel_save().is_empty(), "only once");
        s.apply(Event::Saved { folder: "/t/F".into(), saved: 1, failed: vec![], cancelled: true });
        let r = s.save.result.as_ref().unwrap();
        assert!(r.cancelled);
        assert_eq!((r.saved, r.asked), (1, 2));
        assert_eq!(s.screen, Screen::Done);
    }

    #[test]
    fn stop_with_nothing_running_does_not_wait() {
        let mut s = ready_to_start();
        s.begin_search(true);
        s.apply(Event::Error { message: Message::DriveGone });
        assert!(sends(&s.stop_now()).is_empty());
        assert_eq!(s.screen, Screen::Results);
    }

    #[test]
    fn errors_land_where_they_belong() {
        let mut s = ready_to_start();
        s.apply(Event::Error { message: Message::CantOpenDrive });
        assert_eq!(s.plan_error, Some(Message::CantOpenDrive));
        s.begin_search(true);
        s.apply(Event::Error { message: Message::DriveGone });
        assert_eq!(s.search.error, Some(Message::DriveGone));
    }

    #[test]
    fn start_over_releases_and_keeps_drives() {
        let mut s = ready_to_start();
        s.begin_search(true);
        let fx = s.start_over();
        assert_eq!(sends(&fx), [&Command::Stop, &Command::Release]);
        assert_eq!(s.screen, Screen::Happened);
        assert_eq!(s.drives.len(), 2);
        assert_eq!(s.what, None);
        assert_eq!(s.question, Question::What);
    }

    #[test]
    fn hiding_tiny_deselects_them() {
        let mut s = ready_to_start();
        s.begin_search(true);
        s.hide_tiny = false;
        s.apply(Event::Found { items: vec![found(3, FileKind::Photo, true)] });
        s.toggle_item(ItemId(3));
        assert!(s.selection.contains(&ItemId(3)));
        s.set_hide_tiny(true);
        assert!(s.selection.is_empty());
    }

    fn trouble(bytes: u64, struggling: bool) -> ReadTrouble {
        ReadTrouble {
            unreadable_bytes: bytes,
            unreadable_areas: 2,
            slow_reads: 0,
            struggling,
            message: Message::ReadSkipping,
        }
    }

    #[test]
    fn health_and_read_trouble() {
        let mut s = ready_to_start();
        let worn = DriveHealth {
            drive: DriveId("/dev/sdb".into()),
            level: HealthLevel::Worn,
            headline: Message::HealthWorn,
            details: vec![],
            advice: None,
        };
        s.apply(Event::Health(DriveHealth { level: HealthLevel::Good, ..worn.clone() }));
        assert!(s.drive_health().is_none());
        s.begin_search(true);
        s.apply(Event::Phase { phase: Phase::FileSystem });
        s.apply(Event::Health(worn.clone()));
        assert_eq!(s.drive_health().map(|h| h.level), Some(HealthLevel::Worn));
        assert!(s.search.health_worse.is_some());

        s.apply(Event::ReadTrouble(trouble(1024, false)));
        s.apply(Event::ReadTrouble(trouble(4096, true)));
        s.keep_going();
        assert!(s.search.trouble_dismissed);
        // Getting worse again doesn't re-open the question; a new struggle would.
        s.apply(Event::ReadTrouble(trouble(8192, true)));
        assert!(s.search.trouble_dismissed);
        // Retries can shrink the unreadable part: always the latest numbers.
        s.apply(Event::ReadTrouble(trouble(512, true)));
        assert_eq!(s.search.trouble.as_ref().map(|t| t.unreadable_bytes), Some(512));

        let fx = s.stop_and_copy();
        assert_eq!(sends(&fx)[..2], [&Command::Stop, &Command::Release]);
        assert!(matches!(sends(&fx)[2], Command::Plan { .. }));
        assert_eq!(s.screen, Screen::Plan);
        s.apply(Event::Plan(PlanSummary {
            drive: DriveId("/dev/sdb".into()),
            outlook: Outlook::Fair,
            headline: Message::PlanLowChance,
            explanation: Message::LookEverywhere,
            advice: vec![],
            steps: vec![PlanStep::Protect, PlanStep::FileSystem],
            file_system: None,
            proceed: true,
            estimate_secs: 1,
        }));
        assert!(s.copy_first);
        assert_eq!(s.copy_offered(), Some(true));
        assert_eq!(s.plan.as_ref().unwrap().steps[1], PlanStep::CopyFirst { recommended: true });
    }

    #[test]
    fn steps_map_to_the_indicator() {
        assert_eq!(Screen::Erased.step(), 3);
        assert_eq!(Screen::Done.step(), 5);
        let mut s = AppState::new();
        s.screen = Screen::Plan;
        assert!(s.can_go_back_to(Screen::Drive));
        assert!(!s.can_go_back_to(Screen::Search));
    }

    fn saved_card() -> Saved {
        Saved {
            version: crate::resume::VERSION,
            day: "12 Nov 2026".into(),
            drive: DriveId("/dev/sdb".into()),
            drive_name: "/dev/sdb".into(),
            drive_kind: DriveKind::SdCard,
            drive_size: 64_000_000_000,
            answers: Answers {
                what: WhatHappened::Formatted,
                when: WhenHappened::Today,
                used_since: UsedSince::ALittle,
                matters: vec![],
            },
            image_to: Some("/media/backup/card copy.img".into()),
            search_anyway: false,
            fingerprint: Some(foundling_api::DriveFingerprint {
                size: 64_000_000_000,
                serial: None,
                model: None,
                head: "ab".into(),
            }),
            done: 400,
            total: 1000,
            spots: vec![foundling_api::FoundSpot { area: 0, extents: vec![(4096, 100)] }],
            found: 12,
        }
    }

    fn has(fx: &[Effect], f: fn(&Effect) -> bool) -> bool {
        fx.iter().any(f)
    }

    #[test]
    fn carrying_on_waits_for_the_drive_then_starts_from_the_checkpoint() {
        let mut s = AppState::new();
        s.offer_resume(saved_card());
        assert_eq!(s.overlay, Some(Overlay::Resume));
        // The card isn't plugged in yet: wait for it.
        let fx = s.carry_on();
        assert_eq!(sends(&fx), [&Command::ListDrives]);
        assert!(s.resume_waiting);
        assert_eq!(s.overlay, Some(Overlay::Resume));
        assert!(s.apply(Event::Drives { drives: vec![drive("/dev/sdc", DriveKind::SdCard, false)] }).is_empty());
        // Back under another name, same name and size: it's the one.
        let mut back = drive("/dev/sdd", DriveKind::SdCard, false);
        back.name = "/dev/sdb".into();
        let fx = s.apply(Event::Drives { drives: vec![back] });
        assert!(has(&fx, |e| matches!(e, Effect::Start)));
        assert_eq!(s.drive, Some(DriveId("/dev/sdd".into())));
        assert_eq!(s.overlay, None);
        assert_eq!(s.answers().unwrap().what, WhatHappened::Formatted);
        assert!(s.answers().unwrap().matters.is_empty(), "everything, as before");

        // Permission given: the search carries on.
        let fx = s.begin_search(true);
        let Some(Command::Start(st)) = sends(&fx).first().copied() else { panic!("{fx:?}") };
        let r = st.resume.as_ref().unwrap();
        assert_eq!((r.done, r.spots.len()), (400, 1));
        assert_eq!(st.image_to, Some("/media/backup/card copy.img".into()), "the copy carries on too");
        assert!(s.search.resumed);
        assert!(has(&fx, |e| matches!(e, Effect::StoreResume(_))));

        // Checkpoints add to it and are written down; the end forgets it.
        let cp = foundling_api::Checkpoint {
            fingerprint: r.fingerprint.clone(),
            phase: Phase::ContentSearch,
            done: 600,
            total: 1000,
            spots: vec![foundling_api::FoundSpot { area: 0, extents: vec![(9000, 10)] }],
        };
        let fx = s.apply(Event::Checkpoint(cp));
        let Some(Effect::StoreResume(saved)) = fx.first() else { panic!("{fx:?}") };
        assert_eq!((saved.done, saved.spots.len()), (600, 2));
        let fx = s.apply(Event::Finished { stopped_early: true });
        assert!(has(&fx, |e| matches!(e, Effect::ForgetResume)));
        assert!(s.saved.is_none());
    }

    #[test]
    fn a_new_search_is_written_down_and_starting_fresh_forgets_the_old_one() {
        let mut s = AppState::new();
        s.offer_resume(saved_card());
        let fx = s.start_fresh();
        assert!(has(&fx, |e| matches!(e, Effect::ForgetResume)));
        assert_eq!(s.overlay, None);
        let mut s = ready_to_start();
        let fx = s.begin_search(false);
        let Some(Command::Start(st)) = sends(&fx).first().copied() else { panic!("{fx:?}") };
        assert!(st.resume.is_none());
        let Some(Effect::StoreResume(saved)) = fx.iter().find(|e| matches!(e, Effect::StoreResume(_))) else {
            panic!()
        };
        assert_eq!(saved.drive, DriveId("/dev/sdb".into()));
        assert!(saved.resume_from().is_none(), "nothing to carry on until the drive was opened");
        assert!(has(&s.start_over(), |e| matches!(e, Effect::ForgetResume)));
    }

    #[test]
    fn opened_disk_images_are_picked_and_stay_listed() {
        let mut s = AppState::new();
        s.choose_what(2);
        s.choose_when(3);
        s.continue_to_drive();
        s.apply(Event::Drives { drives: vec![drive("/dev/sdb", DriveKind::SdCard, false)] });
        s.opening_image();
        let mut img = drive("/home/me/disk.vhdx", DriveKind::Image, false);
        img.name = "disk.vhdx".into();
        s.apply(Event::ImageOpened { drive: img.clone() });
        assert!(!s.opening_image);
        assert_eq!(s.drive, Some(img.id.clone()));
        // A new session's drive list doesn't know it; it stays.
        s.apply(Event::Drives { drives: vec![drive("/dev/sdb", DriveKind::SdCard, false)] });
        assert_eq!(s.drives.len(), 2);
        assert_eq!(s.drive, Some(img.id));
        // A file that isn't an image: the reason shows, nothing breaks.
        s.opening_image();
        s.apply(Event::Error { message: Message::ImageUnsupported { file: "notes.txt".into() } });
        assert_eq!(s.error, Some(Message::ImageUnsupported { file: "notes.txt".into() }));
        assert!(!s.opening_image);
    }

    #[test]
    fn phones_bring_up_the_advice() {
        let mut s = AppState::new();
        assert!(!s.phone_likely());
        s.apply(Event::Phones {
            phones: vec![foundling_api::PhoneInfo { name: "Pixel 8".into(), kind: foundling_api::PhoneKind::Android }],
        });
        assert!(s.phone_likely());
        let mut s = AppState::new();
        s.said_phone();
        assert!(s.phone_likely());
        assert_eq!(s.overlay, Some(Overlay::Phone));
    }

    #[test]
    fn repairing_a_video_that_wont_play() {
        let mut s = AppState::new();
        s.screen = Screen::Results;
        let mut video = found(1, FileKind::Video, false);
        video.name = "MVI_0001.MP4".into();
        video.state = ItemState::MayBeDamaged;
        video.repairable = true;
        s.apply(Event::Found { items: vec![video, found(2, FileKind::Photo, false)] });
        // Only a video that won't play can be repaired.
        assert!(s.open_repair(ItemId(2)).is_empty());
        assert_eq!(s.overlay, None);
        let fx = s.open_repair(ItemId(1));
        assert!(matches!(sends(&fx)[..], [Command::ListTargets { .. }]));
        assert_eq!(s.overlay, Some(Overlay::Repair));
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Explain);
        // The file window, closed without a choice.
        s.choosing_reference();
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Choosing);
        s.reference_cancelled();
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Explain);
        // Nowhere to save yet.
        assert!(s.reference_chosen("/home/you/ok.mp4".into()).is_empty());
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::NoPlace);
        s.repair_again();
        // Somewhere to save, but not on the drive being recovered.
        s.drive = Some(DriveId("/dev/sdb".into()));
        s.apply(Event::Targets {
            targets: vec![
                SaveTarget {
                    path: "/media/card".into(),
                    name: "Card".into(),
                    kind: DriveKind::SdCard,
                    free: u64::MAX,
                    drive: Some(DriveId("/dev/sdb".into())),
                    home: false,
                },
                SaveTarget {
                    path: "/media/backup".into(),
                    name: "Backup".into(),
                    kind: DriveKind::ExternalHdd,
                    free: 1 << 40,
                    drive: None,
                    home: false,
                },
            ],
        });
        let fx = s.reference_chosen("/home/you/ok.mp4".into());
        assert_eq!(
            sends(&fx),
            [&Command::RepairVideo {
                item: ItemId(1),
                reference: "/home/you/ok.mp4".into(),
                into: "/media/backup".into()
            }]
        );
        assert!(s.repair_working());
        // A running repair keeps its sheet; Stop asks once.
        s.close_repair();
        assert_eq!(s.overlay, Some(Overlay::Repair));
        s.apply(Event::RepairProgress { item: ItemId(1), done: 5, total: 10 });
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Working { done: 5, total: 10, cancelling: false });
        assert_eq!(sends(&s.stop_repair()), [&Command::CancelRepair]);
        assert!(s.stop_repair().is_empty());
        s.apply(Event::RepairFailed { item: ItemId(1), message: Message::RepairStopped });
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Failed(Message::RepairStopped));
        let v = crate::view::repair_view(&s);
        assert_eq!((v.stage, v.text.as_str()), (4, "Repairing was stopped. Nothing was saved."));
        // Again, to the end.
        s.repair_again();
        assert_eq!(sends(&s.reference_chosen("/home/you/ok.mp4".into())).len(), 1);
        let result = RepairResult {
            file: "/media/backup/Foundling/Recovered 1 Nov 2026/MVI_0001 (repaired).MP4".into(),
            folder: "/media/backup/Foundling/Recovered 1 Nov 2026".into(),
            kept_ms: 192_000,
            total_ms: 220_000,
            whole: false,
            silent: true,
            left_out: 1,
        };
        s.apply(Event::Repaired { item: ItemId(1), result: result.clone() });
        assert_eq!(s.repair.as_ref().unwrap().stage, RepairStage::Done(result));
        let v = crate::view::repair_view(&s);
        assert_eq!(v.stage, 3);
        assert_eq!(
            v.text,
            "Repaired: 3 min 12 s of about 3 min 40 s kept. The rest didn't fit together and was left out."
        );
        assert_eq!(v.notes.len(), 3);
        assert!(v.hint.contains("“MVI_0001 (repaired).MP4”"), "{}", v.hint);
        s.close_repair();
        assert_eq!((s.overlay, s.repair.is_none()), (None, true));
    }

    #[test]
    fn desktop_notifications_fire_for_key_transitions_only() {
        let mut s = ready_to_start();
        s.begin_search(true);

        // Unplug notifies with the right drive noun.
        let fx = s.apply(Event::DriveGone);
        assert!(has(&fx, |e| matches!(e, Effect::Notify { title, urgent: true, .. } if title == "Card disconnected")));

        // Struggling drive notifies once.
        let fx = s.apply(Event::ReadTrouble(trouble(4096, true)));
        assert!(has(
            &fx,
            |e| matches!(e, Effect::Notify { title, urgent: true, .. } if title == "Trouble reading this card")
        ));
        let fx = s.apply(Event::ReadTrouble(trouble(8192, true)));
        assert!(!has(&fx, |e| matches!(e, Effect::Notify { .. })));

        // Encrypted partition pause notifies.
        let fx = s.apply(Event::Locked(foundling_api::LockedVolume {
            volume: 1,
            scheme: "BitLocker".into(),
            key: foundling_api::KeyKind::RecoveryKey,
            label: None,
            size: 1024,
            reason: Message::LockedBitLocker { recovery_key: true, password: true },
        }));
        assert!(has(&fx, |e| matches!(e, Effect::Notify { title, urgent: true, .. } if title == "Unlock key needed")));

        // Stopping early never notifies; finishing naturally does.
        let mut s_early = ready_to_start();
        s_early.begin_search(true);
        s_early.ask_stop(true);
        s_early.stop_now();
        let fx = s_early.apply(Event::Finished { stopped_early: true });
        assert!(!has(&fx, |e| matches!(e, Effect::Notify { .. })));

        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false)] });
        let fx = s.apply(Event::Finished { stopped_early: false });
        assert!(has(
            &fx,
            |e| matches!(e, Effect::Notify { title, body, urgent: false } if title == "Search finished" && body.contains('1'))
        ));

        // Saving: natural completion notifies, cancellation doesn't.
        s.see_results();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/t".into(),
                name: "T".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: None,
                home: false,
            }],
        });
        s.go_to_save();
        s.start_save();
        let fx = s.apply(Event::Saved { folder: "/t/F".into(), saved: 1, failed: vec![], cancelled: false });
        assert!(has(&fx, |e| matches!(e, Effect::Notify { title, urgent: false, .. } if title == "Saving finished")));

        s.go_to_save();
        s.start_save();
        s.cancel_save();
        let fx = s.apply(Event::Saved { folder: "/t/F".into(), saved: 0, failed: vec![], cancelled: true });
        assert!(!has(&fx, |e| matches!(e, Effect::Notify { .. })));

        // Video repair: finished notifies, cancelled failure doesn't.
        s.screen = Screen::Results;
        let mut video = found(2, FileKind::Video, false);
        video.repairable = true;
        s.apply(Event::Found { items: vec![video] });
        s.open_repair(ItemId(2));
        s.reference_chosen("/home/you/ok.mp4".into());
        let fx = s.apply(Event::Repaired {
            item: ItemId(2),
            result: RepairResult {
                file: "/t/F/v.mp4".into(),
                folder: "/t/F".into(),
                kept_ms: 1000,
                total_ms: 1000,
                whole: true,
                silent: false,
                left_out: 0,
            },
        });
        assert!(has(&fx, |e| matches!(e, Effect::Notify { title, urgent: false, .. } if title == "Video repaired")));

        s.repair_again();
        s.reference_chosen("/home/you/ok.mp4".into());
        s.stop_repair();
        let fx = s.apply(Event::RepairFailed { item: ItemId(2), message: Message::RepairStopped });
        assert!(!has(&fx, |e| matches!(e, Effect::Notify { .. })));
    }

    #[test]
    fn close_confirm_only_asks_mid_save_or_mid_repair() {
        let mut s = ready_to_start();
        assert!(!s.needs_close_confirm());
        assert!(!s.request_close_confirm());
        assert_eq!(s.overlay, None);

        // Saving asks and clears cleanly on cancel or completion.
        s.begin_search(true);
        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false)] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/t".into(),
                name: "T".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: None,
                home: false,
            }],
        });
        s.go_to_save();
        s.start_save();
        assert!(s.needs_close_confirm());
        assert!(s.request_close_confirm());
        assert_eq!(s.overlay, Some(Overlay::CloseConfirm));
        s.close_overlay();
        assert_eq!(s.overlay, None);

        assert!(s.request_close_confirm());
        s.apply(Event::Saved { folder: "/t/F".into(), saved: 1, failed: vec![], cancelled: false });
        assert!(!s.needs_close_confirm());
        assert_eq!(s.overlay, None);

        // Repairing asks and restores Overlay::Repair on Keep going or finish.
        s.screen = Screen::Results;
        let mut video = found(2, FileKind::Video, false);
        video.repairable = true;
        s.apply(Event::Found { items: vec![video] });
        s.open_repair(ItemId(2));
        s.reference_chosen("/home/you/ok.mp4".into());
        assert!(s.request_close_confirm());
        assert_eq!(s.overlay, Some(Overlay::CloseConfirm));
        s.close_overlay();
        assert_eq!(s.overlay, Some(Overlay::Repair));

        assert!(s.request_close_confirm());
        s.apply(Event::Repaired {
            item: ItemId(2),
            result: RepairResult {
                file: "/t/F/v.mp4".into(),
                folder: "/t/F".into(),
                kept_ms: 1000,
                total_ms: 1000,
                whole: true,
                silent: false,
                left_out: 0,
            },
        });
        assert!(!s.needs_close_confirm());
        assert_eq!(s.overlay, Some(Overlay::Repair));
    }

    #[test]
    fn startup_image_opened_on_intake_preselects_and_toasts() {
        let mut s = AppState::new();
        assert_eq!(s.screen, Screen::Happened);
        s.opening_image();
        let mut img = drive("/home/me/card.img", DriveKind::Image, false);
        img.name = "card.img".into();
        let fx = s.apply(Event::ImageOpened { drive: img.clone() });
        assert_eq!(s.drive, Some(img.id));
        assert!(matches!(&fx[..], [Effect::Toast(t)] if t.contains("card.img")));
    }

    #[test]
    fn eject_is_only_offered_for_removable_or_external_drives_on_done() {
        let mut s = ready_to_start();
        assert!(!s.can_eject(), "not on Done screen yet");
        s.begin_search(true);
        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false)] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/t".into(),
                name: "T".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: None,
                home: false,
            }],
        });
        s.search.privileged = true;
        s.go_to_save();
        s.start_save();
        s.apply(Event::Saved { folder: "/t/F".into(), saved: 1, failed: vec![], cancelled: false });
        assert!(s.can_eject());
        assert!(crate::view::done_view(&s).can_save_more);

        let fx = s.eject_drive();
        assert_eq!(sends(&fx), [&Command::Eject { drive: DriveId("/dev/sdb".into()) }]);
        assert!(!s.can_eject(), "already ejecting");

        s.apply(Event::Released);
        s.apply(Event::EjectFailed { drive: DriveId("/dev/sdb".into()), message: Message::EjectFailed });
        assert!(s.can_eject(), "can retry eject after EjectFailed");
        assert!(s.save.released);
        assert!(!s.search.privileged, "protection was already released before eject failed");
        assert!(!crate::view::done_view(&s).can_save_more);
        assert_eq!(s.save.eject_error, Some(Message::EjectFailed));

        let fx = s.apply(Event::Ejected { drive: DriveId("/dev/sdb".into()) });
        assert!(s.save.ejected);
        assert!(s.save.released);
        assert!(!s.search.privileged);
        assert!(!crate::view::done_view(&s).can_save_more);
        assert!(!s.can_eject());
        assert!(matches!(&fx[..], [Effect::Toast(t)] if t.contains("ejected safely")));

        // Disk images and internal drives are never ejectable.
        s.save.ejected = false;
        s.drives.push(drive("/home/me/disk.img", DriveKind::Image, false));
        s.drive = Some(DriveId("/home/me/disk.img".into()));
        assert!(!s.can_eject());

        s.drives.push(drive("/dev/sda", DriveKind::InternalHdd, false));
        s.drive = Some(DriveId("/dev/sda".into()));
        assert!(!s.can_eject());
    }

    #[test]
    fn active_progress_tracks_search_save_and_repair() {
        let mut s = ready_to_start();
        assert_eq!(s.active_progress(), None);

        s.begin_search(true);
        assert_eq!(s.active_progress(), Some((0.0, false)));
        s.apply(Event::Progress { phase: Phase::ContentSearch, done: 50, total: 100, eta_secs: None });
        assert_eq!(s.active_progress(), Some((0.5, false)));
        s.apply(Event::Paused);
        assert_eq!(s.active_progress(), Some((0.5, true)));
        s.apply(Event::Resumed);
        assert_eq!(s.active_progress(), Some((0.5, false)));
        s.apply(Event::DriveGone);
        assert_eq!(s.active_progress(), Some((0.5, true)));
        s.apply(Event::DriveBack);
        s.apply(Event::Finished { stopped_early: false });
        assert_eq!(s.active_progress(), None);

        s.see_results();
        s.items.push(found(1, FileKind::Photo, false));
        s.toggle_item(ItemId(1));
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/t".into(),
                name: "T".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: None,
                home: false,
            }],
        });
        s.go_to_save();
        s.start_save();
        s.apply(Event::SaveProgress { files_done: 1, files_total: 2, bytes_done: 25, bytes_total: 100 });
        assert_eq!(s.active_progress(), Some((0.25, false)));
        s.apply(Event::Saved { folder: "/t/F".into(), saved: 1, failed: vec![], cancelled: false });
        assert_eq!(s.active_progress(), None);
    }

    #[test]
    fn results_search_filter_sort_and_bulk_selection() {
        let mut s = ready_to_start();
        s.matters = vec![];
        s.everything = true;
        s.begin_search(true);
        let mut a = found(1, FileKind::Photo, false);
        a.name = "alpha.jpg".into();
        a.size = 100;
        a.date = Some("2026-06-01T10:00:00".into());
        let mut b = found(2, FileKind::Photo, false);
        b.name = "beta.jpg".into();
        b.size = 500;
        b.name_guessed = true;
        b.date = Some("2026-06-03T10:00:00".into());
        let mut c = found(3, FileKind::Photo, false);
        c.name = "gamma.jpg".into();
        c.size = 300;
        c.date = Some("2026-06-02T10:00:00".into());
        c.earlier_version = Some("2026-06-02T09:00:00".into());
        s.apply(Event::Found { items: vec![a, b, c] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();
        s.clear_selection();

        // Default DateNewest puts b(2), c(3), a(1)
        assert_eq!(results::visible_ids(&s.groups()), [ItemId(2), ItemId(3), ItemId(1)]);

        // Shift+Click range select from 1 to 3 works backward and skips selecting guessed? Wait: range selects visible range!
        s.open_item(ItemId(1));
        s.select_range(ItemId(3));
        assert!(s.selection.contains(&ItemId(1)));
        assert!(s.selection.contains(&ItemId(3)));
        assert!(!s.selection.contains(&ItemId(2)));

        // Ctrl+A adds all visible items
        s.select_all_visible();
        assert_eq!(s.selection.len(), 3);

        // Select complete selects only non-guessed complete items (1 & 3)
        s.clear_selection();
        s.select_all_intact();
        assert_eq!(s.selection, [ItemId(1), ItemId(3)].into_iter().collect());

        // Filter query & quality
        s.set_query("gam".into());
        assert_eq!(results::visible_ids(&s.groups()), [ItemId(3)]);
        assert!(s.has_earlier_in_tab());
        s.reset_results_filter();
        s.set_quality(QualityFilter::Earlier);
        assert_eq!(results::visible_ids(&s.groups()), [ItemId(3)]);
        s.set_quality(QualityFilter::All);
        s.set_sort_by(SortBy::SizeLargest);
        assert_eq!(results::visible_ids(&s.groups()), [ItemId(2), ItemId(3), ItemId(1)]);
    }

    #[test]
    fn custom_save_target_checks_source_and_survives_target_refresh() {
        let mut s = ready_to_start();
        s.begin_search(true);
        s.apply(Event::Found { items: vec![found(1, FileKind::Photo, false)] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/home/me".into(),
                name: String::new(),
                kind: DriveKind::InternalSsd,
                free: 100_000_000,
                drive: Some(DriveId("/dev/sda".into())),
                home: true,
            }],
        });
        s.go_to_save();

        // Source drive target is rejected.
        let src = SaveTarget {
            path: "/media/card".into(),
            name: "Card".into(),
            kind: DriveKind::SdCard,
            free: 100_000_000,
            drive: Some(DriveId("/dev/sdb".into())),
            home: false,
        };
        assert_eq!(s.add_custom_target(src), TargetStatus::Source);
        assert_eq!(s.save.target, Some(0));

        // Valid custom folder is added, selected, and kept after Event::Targets refreshes.
        let ok = SaveTarget {
            path: "/mnt/archive/recovered".into(),
            name: "recovered".into(),
            kind: DriveKind::ExternalHdd,
            free: 100_000_000,
            drive: Some(DriveId("/dev/sdc".into())),
            home: false,
        };
        assert_eq!(s.add_custom_target(ok), TargetStatus::Ok);
        assert_eq!(s.save.target, Some(1));

        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/home/me".into(),
                name: String::new(),
                kind: DriveKind::InternalSsd,
                free: 100_000_000,
                drive: Some(DriveId("/dev/sda".into())),
                home: true,
            }],
        });
        assert_eq!(s.targets.len(), 2);
        assert_eq!(s.save.target, Some(1));
    }

    #[test]
    fn view_mode_collapsed_groups_and_lightbox_navigation() {
        let mut s = ready_to_start();
        s.matters = vec![];
        s.everything = true;
        s.begin_search(true);
        let mut a = found(1, FileKind::Photo, false);
        a.folder = Some("Trip".into());
        a.date = Some("2026-06-01T10:00:00".into());
        let mut b = found(2, FileKind::Photo, false);
        b.folder = Some("Trip".into());
        b.date = Some("2026-06-02T10:00:00".into());
        s.apply(Event::Found { items: vec![a, b] });
        s.apply(Event::Finished { stopped_early: false });
        s.see_results();

        // View mode + collapsible groups.
        assert_eq!(s.view_mode, ViewMode::Grid);
        s.set_view_mode(ViewMode::List);
        assert_eq!(s.view_mode, ViewMode::List);
        s.toggle_group_collapsed(0);
        assert!(s.collapsed_groups.contains(&results::GroupKey::Folder("Trip".into())));
        s.toggle_group_collapsed(0);
        assert!(!s.collapsed_groups.contains(&results::GroupKey::Folder("Trip".into())));
        s.toggle_group_collapsed(0);
        s.set_group_by(GroupBy::Date);
        assert!(s.collapsed_groups.is_empty());

        // Lightbox opens, requests hi-res, steps through visible order (b then a), zooms, closes.
        let fx = s.open_lightbox(ItemId(2));
        assert_eq!(s.overlay, Some(Overlay::Lightbox));
        assert!(fx.contains(&Effect::LoadLightbox(ItemId(2))));
        assert_eq!(s.lightbox_neighbors(), (1, 2, None, Some(ItemId(1))));
        s.set_lightbox_zoom(1);
        s.set_lightbox_zoom(1);
        assert_eq!(s.lightbox_zoom, 2);
        let fx = s.step_lightbox(1);
        assert_eq!(s.lightbox, Some(ItemId(1)));
        assert_eq!(s.lightbox_zoom, 0);
        assert!(fx.contains(&Effect::LoadLightbox(ItemId(1))));
        assert_eq!(s.lightbox_neighbors(), (2, 2, Some(ItemId(2)), None));
        assert!(s.step_lightbox(1).is_empty());

        s.close_overlay();
        assert_eq!(s.overlay, None);
        assert_eq!(s.lightbox, None);
    }

    #[test]
    fn batch_video_repair_queues_handles_partial_failure_retry_and_cancel() {
        let mut s = ready_to_start();
        s.screen = Screen::Results;
        let mut v1 = found(10, FileKind::Video, false);
        v1.repairable = true;
        v1.name = "CLIP_1.MP4".into();
        let mut v2 = found(11, FileKind::Video, false);
        v2.repairable = true;
        v2.name = "CLIP_2.MP4".into();
        let mut v3 = found(12, FileKind::Video, false);
        v3.repairable = true;
        v3.name = "CLIP_3.MP4".into();
        s.apply(Event::Found { items: vec![v1, v2, v3] });
        assert_eq!(s.repairable_count(), 3);
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/media/backup".into(),
                name: "Backup".into(),
                kind: DriveKind::ExternalHdd,
                free: 1 << 40,
                drive: None,
                home: false,
            }],
        });

        let fx = s.open_repair_all();
        assert!(matches!(sends(&fx)[..], [Command::ListTargets { .. }]));
        assert_eq!(s.overlay, Some(Overlay::Repair));
        assert_eq!(s.repair.as_ref().unwrap().batch_total, 3);

        // Start batch -> clip 10 sent.
        let fx = s.reference_chosen("/home/me/ref.mp4".into());
        assert_eq!(
            sends(&fx),
            [&Command::RepairVideo {
                item: ItemId(10),
                reference: "/home/me/ref.mp4".into(),
                into: "/media/backup".into(),
            }]
        );
        s.apply(Event::RepairProgress { item: ItemId(10), done: 1, total: 2 });
        let (frac, _) = s.active_progress().unwrap();
        assert!((frac - (0.5 / 3.0)).abs() < 0.01);

        // Clip 10 succeeds -> clip 11 automatically dispatched.
        let fx = s.apply(Event::Repaired {
            item: ItemId(10),
            result: RepairResult {
                file: "/media/backup/Foundling/CLIP_1 (repaired).MP4".into(),
                folder: "/media/backup/Foundling".into(),
                kept_ms: 10_000,
                total_ms: 10_000,
                whole: true,
                silent: false,
                left_out: 0,
            },
        });
        assert_eq!(
            sends(&fx),
            [&Command::RepairVideo {
                item: ItemId(11),
                reference: "/home/me/ref.mp4".into(),
                into: "/media/backup".into(),
            }]
        );

        // Clip 11 fails -> clip 12 still attempted.
        let fx = s.apply(Event::RepairFailed { item: ItemId(11), message: Message::RepairMismatch });
        assert_eq!(
            sends(&fx),
            [&Command::RepairVideo {
                item: ItemId(12),
                reference: "/home/me/ref.mp4".into(),
                into: "/media/backup".into(),
            }]
        );

        // Clip 12 succeeds -> BatchDone summary & notification.
        let fx = s.apply(Event::Repaired {
            item: ItemId(12),
            result: RepairResult {
                file: "/media/backup/Foundling/CLIP_3 (repaired).MP4".into(),
                folder: "/media/backup/Foundling".into(),
                kept_ms: 12_000,
                total_ms: 12_000,
                whole: true,
                silent: false,
                left_out: 0,
            },
        });
        assert!(has(&fx, |e| matches!(e, Effect::Notify { title, urgent: true, .. } if title == "Videos repaired")));
        let Some(RepairStage::BatchDone(sum)) = s.repair.as_ref().map(|r| &r.stage) else {
            panic!("expected BatchDone");
        };
        assert_eq!((sum.total, sum.repaired, sum.failed, sum.cancelled), (3, 2, 1, false));
        s.close_repair();

        // If all fail, falls back to Failed so user can pick another reference and retry all 3.
        s.open_repair_all();
        s.reference_chosen("/home/me/bad.mp4".into());
        s.apply(Event::RepairFailed { item: ItemId(10), message: Message::RepairMismatch });
        s.apply(Event::RepairFailed { item: ItemId(11), message: Message::RepairMismatch });
        let fx = s.apply(Event::RepairFailed { item: ItemId(12), message: Message::RepairMismatch });
        assert!(matches!(s.repair.as_ref().unwrap().stage, RepairStage::Failed(Message::RepairMismatch)));
        assert!(has(&fx, |e| matches!(e, Effect::Notify { urgent: true, .. })));
        s.repair_again();
        let fx = s.reference_chosen("/home/me/good.mp4".into());
        assert_eq!(s.repair.as_ref().unwrap().queue.len(), 2);
        assert_eq!(sends(&fx).len(), 1);
    }

    #[test]
    fn custom_copy_folder_overrides_image_path_and_blocks_source_drive() {
        let mut s = ready_to_start();
        s.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/media/usb".into(),
                name: "USB".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: Some(DriveId("/dev/sdc".into())),
                home: false,
            }],
        });
        let source = SaveTarget {
            path: "/media/card".into(),
            name: "Card".into(),
            kind: DriveKind::SdCard,
            free: u64::MAX,
            drive: Some(DriveId("/dev/sdb".into())),
            home: false,
        };
        assert_eq!(s.set_custom_copy_target(source), TargetStatus::Source);
        assert!(s.custom_copy_target.is_none());

        let too_small = SaveTarget {
            path: "/media/tiny".into(),
            name: "Tiny".into(),
            kind: DriveKind::UsbStick,
            free: 100,
            drive: Some(DriveId("/dev/sdd".into())),
            home: false,
        };
        assert_eq!(s.set_custom_copy_target(too_small), TargetStatus::TooSmall);

        let custom = SaveTarget {
            path: "/mnt/vault".into(),
            name: "vault".into(),
            kind: DriveKind::ExternalHdd,
            free: u64::MAX,
            drive: Some(DriveId("/dev/sde".into())),
            home: false,
        };
        assert_eq!(s.set_custom_copy_target(custom), TargetStatus::Ok);
        assert!(s.copy_first);
        assert!(s.image_path().unwrap().starts_with("/mnt/vault/Foundling/"));

        // Picking another non-system drive clears custom_copy_target.
        s.drives.push(drive("/dev/sdf", DriveKind::UsbStick, false));
        s.pick_drive(s.drives.len() - 1);
        assert!(s.custom_copy_target.is_none());
    }

    #[test]
    fn standalone_repair_progress_and_completion() {
        let mut s = AppState::new();
        let fx = s.open_standalone_repair(Some("/tmp/broken.mp4".into()));
        assert_eq!(s.overlay, Some(Overlay::RepairFile));
        assert!(matches!(sends(&fx)[0], Command::ListTargets { recovering: None }));

        s.set_standalone_reference("/tmp/good.mp4".into());
        s.set_standalone_target("/mnt/safe".into());
        let fx = s.start_standalone_repair();
        assert!(s.standalone_repair_working());
        assert!(s.needs_close_confirm());
        assert!(matches!(sends(&fx)[0], Command::RepairVideoFile { .. }));

        assert!(s.request_close_confirm());
        assert_eq!(s.overlay, Some(Overlay::CloseConfirm));
        s.close_overlay();
        assert_eq!(s.overlay, Some(Overlay::RepairFile));

        s.apply(Event::RepairProgress { item: STANDALONE_REPAIR_ITEM, done: 300, total: 600 });
        assert_eq!(s.active_progress(), Some((0.5, false)));

        s.apply(Event::Repaired {
            item: STANDALONE_REPAIR_ITEM,
            result: RepairResult {
                file: "/mnt/safe/broken (repaired).mp4".into(),
                folder: "/mnt/safe".into(),
                kept_ms: 1000,
                total_ms: 1000,
                whole: true,
                silent: false,
                left_out: 0,
            },
        });
        assert!(!s.standalone_repair_working());
        assert!(!s.needs_close_confirm());
        assert!(matches!(s.standalone_repair.as_ref().map(|r| &r.stage), Some(StandaloneRepairStage::Done(_))));
    }

    #[test]
    fn image_only_mode_finishes_with_copy_result_and_scan_toggles_apply() {
        let mut s = ready_to_start();
        s.set_include_live(true);
        s.set_include_overwritten(true);
        let fx = s.begin_search(true);
        assert!(matches!(
            sends(&fx)[0],
            Command::Start(StartScan { include_live: true, include_overwritten: true, image_only: false, .. })
        ));

        let mut s2 = ready_to_start();
        let fx = s2.start_image_only_mode();
        assert!(s2.image_only_mode);
        assert_eq!(s2.screen, Screen::Drive);
        assert!(matches!(sends(&fx)[0], Command::ListDrives));
        s2.pick_drive(0);
        s2.continue_to_plan();
        s2.apply(Event::Targets {
            targets: vec![SaveTarget {
                path: "/mnt/backup".into(),
                name: "Backup".into(),
                kind: DriveKind::ExternalHdd,
                free: u64::MAX,
                drive: Some(DriveId("/dev/sdc".into())),
                home: false,
            }],
        });
        s2.apply(Event::Plan(PlanSummary {
            drive: DriveId("/dev/sdb".into()),
            outlook: Outlook::Good,
            headline: Message::PlanGoodChance { things: vec![] },
            explanation: Message::DeletedUnused,
            advice: vec![],
            steps: vec![PlanStep::Protect, PlanStep::QuickCheck, PlanStep::FileSystem],
            file_system: Some("exFAT".into()),
            proceed: true,
            estimate_secs: 60,
        }));
        assert!(s2.copy_first);
        let fx = s2.begin_search(true);
        assert!(matches!(sends(&fx)[0], Command::Start(StartScan { image_only: true, image_to: Some(_), .. })));
        s2.apply(Event::Phase { phase: Phase::Copying });
        s2.apply(Event::Finished { stopped_early: false });
        assert_eq!(s2.screen, Screen::Done);
        assert!(s2.image_copy_result.is_some());
    }

    #[test]
    fn unprotected_event_clears_flag_and_toasts() {
        let mut s = AppState::new();
        s.unprotecting = true;
        let fx = s.apply(Event::Unprotected { restored: 2, failed: 0 });
        assert!(!s.unprotecting);
        assert!(fx.iter().any(|e| matches!(e, Effect::Toast(_))));
    }
}
