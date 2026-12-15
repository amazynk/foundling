//! Runs a whole recovery as a job that answers [`Command`]s with [`Event`]s.
//! The window talks to it through a [`Connection`], in-process or through
//! the privileged helper.
//!
//! [`serve`] handles commands on the calling thread. Long work runs on
//! worker threads, so Pause, Resume, Stop and Thumbnail are answered while
//! a search or a save is going on:
//!
//! - **Start** runs on a job thread: protect, copy (optional), quick check,
//!   file system, search by content. Progress callbacks wait while paused
//!   and stop at the next safe point after Stop.
//! - **Save** runs on its own thread; **Thumbnail** requests are queued to
//!   another one.
//! - Every ~2 s the drive list is checked. Changes are sent as `Drives`
//!   (once the window has asked for them), and the job's drive going away
//!   and coming back is sent as `DriveGone` / `DriveBack`.
//!
//! When the drive is unplugged mid-job, reads wait for it instead of
//! failing (see `control::Resilient`): the job carries on by itself when the
//! same drive (by serial number and size) is plugged back in, and protects
//! it again, because the kernel forgets the TRIM block on unplug.
//!
//! If the quick check finds the free space of an SSD already blank, the
//! job ends after `BlankCheck` with `Finished { stopped_early: false }`
//! and nothing else: the window shows the "already erased" screen. A new
//! Start with `search_anyway` then searches anyway.
//!
//! Commands that make no sense in the current state (Pause, Resume or Stop
//! with nothing running, CancelSave or CancelRepair with nothing saving) are
//! ignored.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Command, Connection, DriveHealth, DriveId, DriveInfo, DriveKind, Event, FsFamily, ItemId, Message,
    PROTOCOL_VERSION, PhoneInfo, PlanSummary, STANDALONE_REPAIR_ITEM, StartScan,
};
use foundling_block::{BlockSource, SharedSource};
use foundling_engine::{DiscoverOptions, discover};

pub use foundling_container::EXTENSIONS as CONTAINER_EXTENSIONS;

mod assembled;
pub mod caller;
mod control;
pub mod drives;
pub mod health;
pub mod items;
mod job;
pub mod phones;
pub mod plan;
mod repair;
mod resume;
mod save;
#[cfg(test)]
mod testlog;
mod thumbs;
mod unlock;
mod watch;

pub use caller::Caller;
use control::{Events, lock};
use job::{JobParams, JobShared, Results};
pub use save::today;
pub use unlock::unlock_message;

/// How often the drive list is checked. Where the full listing is slow
/// (PowerShell, diskutil) a quick snapshot is compared first, and the full
/// listing runs only when that changed, or after [`FULL_REFRESH`].
const POLL: Duration = Duration::from_secs(2);
const FULL_REFRESH: Duration = Duration::from_secs(30);

/// Whether this process runs as root / administrator. Quick: it's asked
/// on the window's thread at startup.
pub fn is_privileged() -> bool {
    foundling_sys::can_read_drives()
}

/// Serve one session until `Shutdown` or until the command channel closes.
/// Runs on the calling thread. The caller is detected from how this
/// process was started (see [`Caller::detect`]).
pub fn serve(commands: Receiver<Command>, events: Sender<Event>) {
    serve_as(commands, events, Caller::detect());
}

/// [`serve`] for a known caller: when it's [`Caller::User`] or
/// [`Caller::Account`], the session only reads and writes what that user could choose.
pub fn serve_as(commands: Receiver<Command>, events: Sender<Event>, caller: Caller) {
    let mut s = Session::new(events, caller);
    let mut next_poll = Instant::now() + POLL;
    loop {
        match commands.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(Command::Shutdown) => {
                s.release();
                break;
            }
            Ok(c) => s.handle(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                s.release_quietly();
                break;
            }
        }
        if Instant::now() >= next_poll {
            s.poll();
            next_poll = Instant::now() + POLL;
        }
    }
}

/// A session on a background thread of this process.
pub fn in_process() -> Connection {
    let (ctx, crx) = std::sync::mpsc::channel();
    let (etx, erx) = std::sync::mpsc::channel();
    std::thread::spawn(move || serve(crx, etx));
    Connection { commands: ctx, events: erx, privileged: is_privileged() }
}

#[derive(Debug)]
struct Job {
    shared: Arc<JobShared>,
    handle: Option<JoinHandle<()>>,
}

impl Job {
    fn running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }
}

#[derive(Debug)]
struct Session {
    events: Sender<Event>,
    results: Arc<Mutex<Results>>,
    job: Option<Job>,
    saving: Option<JoinHandle<()>>,
    save_cancel: Arc<std::sync::atomic::AtomicBool>,
    save_active: Arc<std::sync::atomic::AtomicBool>,
    eject_active: Arc<std::sync::atomic::AtomicBool>,
    unprotect_active: Arc<std::sync::atomic::AtomicBool>,
    thumbs: Option<thumbs::Thumbnailer>,
    /// The window asked for the drive list, so changes are sent too.
    watch_drives: bool,
    last_drives: Option<Vec<DriveInfo>>,
    /// The last [`foundling_sys::drives_snapshot`] and when the drives were
    /// last fully listed.
    last_snapshot: Option<Vec<String>>,
    last_full_listing: Option<Instant>,
    caller: Caller,
    /// Health reports by drive, filled in the background.
    health: Arc<Mutex<HashMap<DriveId, DriveHealth>>>,
    /// The window stopped listening (logged once).
    window_gone: std::cell::Cell<bool>,
    /// The last reason the drive list couldn't be read (logged when it changes).
    last_list_error: Option<String>,
    /// Phones and cameras plugged in by USB, as last sent.
    last_phones: Option<Vec<PhoneInfo>>,
    last_phones_poll: Option<Instant>,
}

impl Session {
    fn new(events: Sender<Event>, caller: Caller) -> Self {
        Self {
            events,
            results: Arc::new(Mutex::new(Results::default())),
            job: None,
            saving: None,
            save_cancel: Arc::default(),
            save_active: Arc::default(),
            eject_active: Arc::default(),
            unprotect_active: Arc::default(),
            thumbs: None,
            watch_drives: false,
            last_drives: None,
            last_snapshot: None,
            last_full_listing: None,
            caller,
            health: Arc::new(Mutex::new(HashMap::new())),
            window_gone: std::cell::Cell::new(false),
            last_list_error: None,
            last_phones: None,
            last_phones_poll: None,
        }
    }

    fn send(&self, e: Event) {
        if self.events.send(e).is_err() && !self.window_gone.replace(true) {
            log::warn!("the window isn't listening any more; events from now on are dropped");
        }
    }

    fn error(&self, message: Message) {
        log::warn!("telling the window: {message}");
        self.send(Event::Error { message });
    }

    /// The devices, with the reason logged when they can't be listed.
    fn devices(&mut self) -> Option<Vec<foundling_sys::Device>> {
        match foundling_sys::list_devices() {
            Ok(d) => {
                if let Some(e) = self.last_list_error.take() {
                    log::info!("drives can be listed again (before: {e})");
                }
                Some(d)
            }
            Err(e) => {
                let text = format!("{e:#} ({e:?})");
                if self.last_list_error.as_ref() != Some(&text) {
                    log::warn!("couldn't list the drives: {text}");
                    self.last_list_error = Some(text);
                }
                None
            }
        }
    }

    fn saving(&self) -> bool {
        self.save_active.load(std::sync::atomic::Ordering::SeqCst)
            || self.eject_active.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn handle(&mut self, c: Command) {
        match c {
            Command::Hello { version } => {
                let privileged = is_privileged();
                log::info!(
                    "session {} for {:?}: window protocol {version}, ours {PROTOCOL_VERSION}, privileged {privileged}",
                    env!("CARGO_PKG_VERSION"),
                    self.caller
                );
                self.send(Event::Hello { version: PROTOCOL_VERSION, privileged });
                if version != PROTOCOL_VERSION {
                    self.error(Message::VersionMismatch);
                }
            }
            Command::ListDrives => {
                self.watch_drives = true;
                self.last_snapshot = foundling_sys::drives_snapshot();
                self.last_full_listing = Some(Instant::now());
                let t = Instant::now();
                let devs = self.devices().unwrap_or_default();
                let drives = drives::list_drives_from(&devs);
                log::info!("listed {} drives in {} ms", drives.len(), t.elapsed().as_millis());
                drives::log_listing(&devs, &drives);
                self.last_drives = Some(drives.clone());
                self.check_health(&drives, false);
                self.send(Event::Drives { drives });
                self.last_phones = None;
                self.last_phones_poll = None;
                self.send_phones();
            }
            Command::OpenImage { path } => self.open_image(&path),
            Command::CheckHealth { drive } => {
                let known: Vec<DriveInfo> =
                    self.last_drives.iter().flatten().filter(|d| d.id == drive).cloned().collect();
                if known.is_empty() {
                    self.error(Message::DriveNotInList);
                } else {
                    self.check_health(&known, true);
                }
            }
            Command::ListTargets { recovering } => {
                let targets = self.targets(recovering.as_ref());
                log::info!("{} places to save (recovering {:?}):", targets.len(), recovering.as_ref().map(|d| &d.0));
                for t in &targets {
                    log::info!(
                        "  save target {:?} {:?}: {:?}, {} bytes free, on {:?}",
                        t.name,
                        t.path,
                        t.kind,
                        t.free,
                        t.drive.as_ref().map(|d| &d.0)
                    );
                }
                self.send(Event::Targets { targets });
            }
            Command::Plan { drive, answers } => {
                let checked = if assembled::is_assembled(&drive.0) {
                    match assembled::parse(&drive.0).and_then(|id| id.folder) {
                        Some(folder) => self.caller.may_read_dir(&folder),
                        None => Ok(()),
                    }
                } else {
                    self.caller.may_read(&drive.0)
                };
                if let Err(e) = &checked {
                    log::warn!("plan for {:?} refused for {:?}: {e}", drive.0, self.caller);
                }
                match checked.and_then(|()| plan_for(&drive, &answers, self.health_now(&drive).as_ref(), &self.caller))
                {
                    Ok(p) => self.send(Event::Plan(p)),
                    Err(m) => self.error(m),
                }
            }
            Command::Start(s) => self.start(s, None),
            Command::StartSystem { drive, answers, deep } => {
                if !matches!(answers.what, foundling_api::WhatHappened::Deleted | foundling_api::WhatHappened::NotSure)
                    || assembled::is_assembled(&drive.0)
                    || !foundling_sys::is_device(&drive.0)
                {
                    self.error(Message::SystemDriveRefused);
                    return;
                }
                self.start(
                    StartScan::system(drive, answers),
                    Some(if deep { job::SystemSearch::Deep } else { job::SystemSearch::Quick }),
                );
            }
            Command::Pause => {
                if let Some(j) = self.job.as_ref().filter(|j| j.running()) {
                    log::info!("pausing the search");
                    j.shared.ctl.pause();
                    j.shared.events.send(Event::Paused);
                } else {
                    log::debug!("pause ignored: nothing is running");
                }
            }
            Command::Resume => {
                if let Some(j) = self.job.as_ref().filter(|j| j.running()) {
                    log::info!("resuming the search");
                    j.shared.ctl.resume();
                    j.shared.events.send(Event::Resumed);
                } else {
                    log::debug!("resume ignored: nothing is running");
                }
            }
            Command::Stop => {
                if let Some(j) = &self.job {
                    log::info!("stop asked (job running: {})", j.running());
                    j.shared.ctl.stop();
                } else {
                    log::debug!("stop ignored: no job");
                }
            }
            Command::Thumbnail { item, max_side } => self.thumbnail(item, max_side),
            Command::Save { items, into } => {
                if self.saving() {
                    self.error(Message::AlreadySaving);
                    return;
                }
                if let Err(m) = self.caller.may_write_in(&into, &self.target_paths()) {
                    log::warn!("saving into {into:?} refused for {:?}", self.caller);
                    self.error(m);
                    return;
                }
                let results = self.results.clone();
                let ev = Events::new(self.events.clone());
                let caller = self.caller.clone();
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.save_cancel = cancel.clone();
                let active = self.save_active.clone();
                active.store(true, std::sync::atomic::Ordering::SeqCst);
                self.saving = Some(std::thread::spawn(move || {
                    let last = save::save(&items, &into, &results, &ev, &caller, &cancel);
                    // Not saving any more before saying so, so a Save sent
                    // right after `Saved` is accepted.
                    active.store(false, std::sync::atomic::Ordering::SeqCst);
                    ev.send(last);
                }));
            }
            Command::RepairVideo { item, reference, into } => {
                if self.saving() {
                    log::info!("repair of item {} refused: already saving or repairing", item.0);
                    self.send(Event::RepairFailed { item, message: Message::AlreadySaving });
                    return;
                }
                let allowed = self
                    .caller
                    .may_read(&reference)
                    .and_then(|()| self.caller.may_write_in(&into, &self.target_paths()));
                if let Err(message) = allowed {
                    log::warn!("repair of item {} refused for {:?}: {message}", item.0, self.caller);
                    self.send(Event::RepairFailed { item, message });
                    return;
                }
                let results = self.results.clone();
                let ev = Events::new(self.events.clone());
                let caller = self.caller.clone();
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.save_cancel = cancel.clone();
                let active = self.save_active.clone();
                active.store(true, std::sync::atomic::Ordering::SeqCst);
                self.saving = Some(std::thread::spawn(move || {
                    let last = repair::repair(item, &reference, &into, &results, &ev, &caller, &cancel);
                    active.store(false, std::sync::atomic::Ordering::SeqCst);
                    ev.send(last);
                }));
            }
            Command::CancelSave | Command::CancelRepair => {
                if self.saving() {
                    log::info!("cancelling the save after the current file");
                    self.save_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    log::debug!("cancel ignored: not saving");
                }
            }
            Command::Release => self.release(),
            Command::Shutdown => {}
            Command::Unlock { volume, key } => self.key_for(volume, Some(key)),
            Command::SkipUnlock { volume } => self.key_for(volume, None),
            Command::Eject { drive } => self.eject(drive),
            Command::RepairVideoFile { broken, reference, into } => {
                if self.saving() {
                    log::info!("standalone video repair refused: already saving or repairing");
                    self.send(Event::RepairFailed { item: STANDALONE_REPAIR_ITEM, message: Message::AlreadySaving });
                    return;
                }
                let allowed = self
                    .caller
                    .may_read(&broken)
                    .and_then(|()| self.caller.may_read(&reference))
                    .and_then(|()| self.caller.may_write_in(&into, &self.target_paths()));
                if let Err(message) = allowed {
                    log::warn!("standalone repair of {broken:?} refused for {:?}: {message}", self.caller);
                    self.send(Event::RepairFailed { item: STANDALONE_REPAIR_ITEM, message });
                    return;
                }
                let ev = Events::new(self.events.clone());
                let caller = self.caller.clone();
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.save_cancel = cancel.clone();
                let active = self.save_active.clone();
                active.store(true, std::sync::atomic::Ordering::SeqCst);
                self.saving = Some(std::thread::spawn(move || {
                    let last = repair::repair_standalone(&broken, &reference, &into, &ev, &caller, &cancel);
                    active.store(false, std::sync::atomic::Ordering::SeqCst);
                    ev.send(last);
                }));
            }
            Command::Unprotect => {
                if self.job.as_ref().is_some_and(Job::running) {
                    self.error(Message::AlreadySearching);
                    return;
                }
                if self.saving() {
                    self.error(Message::AlreadySaving);
                    return;
                }
                if self
                    .unprotect_active
                    .compare_exchange(
                        false,
                        true,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                    )
                    .is_err()
                {
                    return;
                }
                let active = self.unprotect_active.clone();
                let events = self.events.clone();
                std::thread::spawn(move || {
                    let rep = foundling_sys::protect::restore_leftovers_report();
                    for msg in &rep.messages {
                        log::info!("unprotect: {msg}");
                    }
                    active.store(false, std::sync::atomic::Ordering::SeqCst);
                    let _ = events.send(Event::Unprotected { restored: rep.restored, failed: rep.failed });
                });
            }
        }
    }

    fn eject(&mut self, drive: DriveId) {
        if self.saving() {
            self.send(Event::EjectFailed { drive, message: Message::AlreadySaving });
            return;
        }
        if self.job.as_ref().is_some_and(Job::running) {
            self.send(Event::EjectFailed { drive, message: Message::AlreadySearching });
            return;
        }
        if let Err(message) = self.caller.may_read(&drive.0) {
            log::warn!("eject of {:?} refused for {:?}: {message}", drive.0, self.caller);
            self.send(Event::EjectFailed { drive, message });
            return;
        }
        let dev = drives::find_device(&drive.0);
        let usage_ok = dev.as_ref().is_some_and(|d| {
            let u = foundling_sys::protect::usage(&d.path);
            u.checked && !u.system
        });
        let removable = foundling_sys::is_device(&drive.0)
            && usage_ok
            && dev.is_some_and(|d| {
                matches!(
                    drives::drive_kind(&d),
                    DriveKind::SdCard | DriveKind::UsbStick | DriveKind::ExternalHdd | DriveKind::ExternalSsd
                )
            });
        if !removable {
            self.send(Event::EjectFailed { drive, message: Message::EjectNotRemovable });
            return;
        }
        if self
            .eject_active
            .compare_exchange(false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst)
            .is_err()
        {
            self.send(Event::EjectFailed { drive, message: Message::AlreadySaving });
            return;
        }
        if let Some(m) = self.release_quietly() {
            log::warn!("release before ejecting {:?}: {m}", drive.0);
        }
        self.send(Event::Released);
        let active = self.eject_active.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            log::info!("ejecting {:?}", drive.0);
            let ev = match foundling_sys::eject::eject(&drive.0) {
                Ok(()) => Event::Ejected { drive },
                Err(e) => {
                    log::warn!("couldn't eject {:?}: {e}", drive.0);
                    Event::EjectFailed { drive, message: Message::EjectFailed }
                }
            };
            active.store(false, std::sync::atomic::Ordering::SeqCst);
            let _ = events.send(ev);
        });
    }

    /// Hand a key (or a skip) to the job waiting for it. Never logs the key.
    fn key_for(&mut self, volume: u32, key: Option<foundling_api::Secret>) {
        match self.job.as_ref().filter(|j| j.running()) {
            Some(j) => j.shared.keys.push(volume, key),
            None => {
                log::warn!("a key for encrypted volume {volume} came with no search running");
                self.error(Message::NoSearchWaitingForKey);
            }
        }
    }

    fn start(&mut self, start: StartScan, system: Option<job::SystemSearch>) {
        log::info!(
            "start: drive {:?}, answers {:?}, protect {}, copy first to {:?}, search anyway {}",
            start.drive.0,
            start.answers,
            start.protect,
            start.image_to,
            start.search_anyway
        );
        if self.job.as_ref().is_some_and(Job::running) {
            self.error(Message::AlreadySearching);
            return;
        }
        if start.image_only && start.image_to.is_none() {
            log::warn!("image_only requested without an image_to destination");
            self.error(Message::CopyCantWrite);
            return;
        }
        // Storage made of several disks is checked disk by disk when the
        // job puts it together.
        let assembled = assembled::is_assembled(&start.drive.0);
        if !assembled && !source_exists(&start.drive.0) {
            log::warn!("{:?} doesn't exist (any more)", start.drive.0);
            self.error(Message::DriveGone);
            return;
        }
        if let Err(m) = if assembled { Ok(()) } else { self.caller.may_read(&start.drive.0) } {
            log::warn!("reading {:?} refused for {:?}", start.drive.0, self.caller);
            self.error(m);
            return;
        }
        if system.is_some()
            && self.health_now(&start.drive).is_some_and(|h| h.level == foundling_api::HealthLevel::Failing)
        {
            self.error(Message::HealthFailingAdvice);
            return;
        }
        if let Some(dest) = &start.image_to
            && let Err(m) = self.caller.may_write_file(dest, &self.target_paths())
        {
            log::warn!("writing the copy to {dest:?} refused for {:?}", self.caller);
            self.error(m);
            return;
        }
        // "Search anyway" after the quick check said it's already erased.
        let force = start.search_anyway;
        if let Some(old) = self.job.take() {
            old.shared.events.close();
            if let Some(m) = old.shared.restore() {
                self.error(m);
            }
        }
        lock(&self.results).reset();

        let identity = drives::find_device(&start.drive.0).map(|d| drives::DriveIdentity::of(&d));
        let shared = Arc::new(JobShared::new(Events::new(self.events.clone()), identity));
        let params = JobParams {
            start: start.clone(),
            system,
            caller: self.caller.clone(),
            force,
            results: self.results.clone(),
        };
        let sh = shared.clone();
        let caller = self.caller.clone();
        let health_cache = self.health.clone();
        let health_kind = drives::find_device(&start.drive.0).map(|d| drives::drive_kind(&d));
        let handle = std::thread::spawn(move || {
            job::run(&params, &sh);
            // A long search is hard work for a weak drive: ask again, and
            // say so if it got worse.
            if let Some(kind) = health_kind {
                let drive = &params.start.drive;
                let before = lock(&health_cache).get(drive).map(|h| h.level);
                let now = health::check(drive, kind);
                log::info!("health after the search: {:?} (before: {before:?})", now.level);
                if before.is_none_or(|b| now.level > b) {
                    sh.events.send(Event::Health(now.clone()));
                }
                lock(&health_cache).insert(drive.clone(), now);
            }
            // An image copy made as root belongs to the person it was made for.
            if let Some(dest) = &params.start.image_to {
                caller.hand_over(dest);
                caller.hand_over(&foundling_image::default_map_path(dest));
            }
        });
        self.job = Some(Job { shared, handle: Some(handle) });
    }

    /// Send the phones plugged in, if that changed since last time.
    fn send_phones(&mut self) {
        self.last_phones_poll = Some(Instant::now());
        let phones = phones::list_phones();
        if self.last_phones.as_ref() == Some(&phones) {
            return;
        }
        if !phones.is_empty() || self.last_phones.as_ref().is_some_and(|p| !p.is_empty()) {
            log::info!("phones and cameras plugged in by USB (can't be searched): {phones:?}");
        }
        self.last_phones = Some(phones.clone());
        self.send(Event::Phones { phones });
    }

    /// A disk image the person picked: check they may read it, open it (as
    /// the disk inside, for containers), and describe it like a drive.
    fn open_image(&mut self, path: &std::path::Path) {
        log::info!("open image {path:?}");
        if foundling_sys::is_device(path) {
            self.error(Message::NotAnImage);
            return;
        }
        let is_bundle = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("sparsebundle"));
        if path.is_dir() && !is_bundle {
            match assembled::for_folder(path, &self.caller) {
                Ok(sets) => {
                    for drive in sets {
                        self.send(Event::ImageOpened { drive });
                    }
                }
                Err(m) => self.error(m),
            }
            return;
        }
        if let Err(m) = self.caller.may_read(path) {
            log::warn!("opening {path:?} refused for {:?}", self.caller);
            self.error(m);
            return;
        }
        match image_info(path, &self.caller) {
            Ok((drive, src)) => {
                log::info!(
                    "image {path:?}: {} bytes, file systems {:?}, labels {:?}",
                    drive.size,
                    drive.file_systems,
                    drive.labels
                );
                self.send(Event::ImageOpened { drive });
                // One disk of a NAS or of LVM: the storage it belongs to,
                // put together with the other images beside it, comes last
                // and so is the one picked.
                match assembled::for_image(path, &src, &self.caller) {
                    Ok(sets) => {
                        for drive in sets {
                            self.send(Event::ImageOpened { drive });
                        }
                    }
                    Err(m) => self.error(m),
                }
            }
            Err(m) => self.error(m),
        }
    }

    /// Ask drives for their health in the background and send `Health` for
    /// each. Known answers are re-sent unless `fresh`.
    fn check_health(&self, drives: &[DriveInfo], fresh: bool) {
        let todo: Vec<(DriveId, DriveKind)> = drives
            .iter()
            .filter(|d| d.kind != DriveKind::Image && foundling_sys::is_device(&d.id.0))
            .map(|d| (d.id.clone(), d.kind))
            .collect();
        if todo.is_empty() {
            return;
        }
        let cache = self.health.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            for (id, kind) in todo {
                let known = lock(&cache).get(&id).cloned();
                let h = match known {
                    Some(h) if !fresh => h,
                    _ => {
                        let h = health::check(&id, kind);
                        lock(&cache).insert(id, h.clone());
                        h
                    }
                };
                let _ = events.send(Event::Health(h));
            }
        });
    }

    /// The drive's health for a plan: known, or asked now (and sent).
    fn health_now(&self, drive: &DriveId) -> Option<DriveHealth> {
        if !foundling_sys::is_device(&drive.0) {
            return None;
        }
        if let Some(h) = lock(&self.health).get(drive) {
            return Some(h.clone());
        }
        let kind = drives::find_device(&drive.0).map_or(DriveKind::Unknown, |d| drives::drive_kind(&d));
        let h = health::check(drive, kind);
        lock(&self.health).insert(drive.clone(), h.clone());
        self.send(Event::Health(h.clone()));
        Some(h)
    }

    fn targets(&self, recovering: Option<&DriveId>) -> Vec<foundling_api::SaveTarget> {
        drives::list_targets(recovering, self.caller.home())
    }

    /// Folders the session itself offers for saving.
    fn target_paths(&self) -> Vec<std::path::PathBuf> {
        self.targets(None).into_iter().map(|t| t.path).collect()
    }

    fn thumbnail(&mut self, item: ItemId, max_side: u32) {
        let (results, events) = (&self.results, &self.events);
        self.thumbs
            .get_or_insert_with(|| thumbs::Thumbnailer::start(results.clone(), events.clone()))
            .request(item, max_side);
    }

    /// Stop the job or save/repair, undo the protection, forget the results.
    fn release_quietly(&mut self) -> Option<Message> {
        if self.saving() {
            self.save_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(handle) = self.saving.take() {
            let _ = handle.join();
        }
        let job = self.job.take()?;
        job.shared.ctl.stop();
        // A job still winding down (it stops at its next safe point) must
        // not talk over whatever comes next.
        job.shared.events.close();
        lock(&self.results).reset();
        job.shared.restore()
    }

    fn release(&mut self) {
        log::info!("release: undoing the protection and forgetting the job");
        if let Some(m) = self.release_quietly() {
            self.error(m);
        }
        self.send(Event::Released);
    }

    fn poll(&mut self) {
        let snapshot = foundling_sys::drives_snapshot();
        let unchanged = snapshot.is_some() && snapshot == self.last_snapshot;
        if self.watch_drives {
            let cheap = cfg!(target_os = "linux");
            let due = self.last_phones_poll.is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
            if cheap || !unchanged || self.last_phones.is_none() || due {
                self.send_phones();
            }
        }
        if unchanged && self.last_full_listing.is_some_and(|t| t.elapsed() < FULL_REFRESH) {
            return;
        }
        let Some(devs) = self.devices() else { return };
        self.last_snapshot = snapshot;
        self.last_full_listing = Some(Instant::now());
        if self.watch_drives {
            let drives = drives::list_drives_from(&devs);
            if self.last_drives.as_ref() != Some(&drives) {
                let new: Vec<DriveInfo> = drives
                    .iter()
                    .filter(|d| !self.last_drives.iter().flatten().any(|o| o.id == d.id))
                    .cloned()
                    .collect();
                let gone: Vec<&DriveId> = self
                    .last_drives
                    .iter()
                    .flatten()
                    .filter(|o| !drives.iter().any(|d| d.id == o.id))
                    .map(|d| &d.id)
                    .collect();
                log::info!("the drive list changed: {} new, gone: {gone:?}", new.len());
                drives::log_listing(&devs, &new);
                self.check_health(&new, true);
                self.last_drives = Some(drives.clone());
                self.send(Event::Drives { drives });
            }
        }
        let saving = self.saving();
        let Some(job) = &self.job else { return };
        if !(job.running() || saving) {
            return;
        }
        let identities = lock(&job.shared.identities).clone();
        if identities.is_empty() {
            return;
        }
        let ctl = &job.shared.ctl;
        if let Some(identity) = identities.iter().find(|i| i.find_in(&devs).is_none()) {
            if !ctl.is_gone() {
                log::warn!("the job's drive {identity:?} isn't in the list any more: waiting for it");
            }
            ctl.set_gone();
        } else if ctl.is_gone() {
            let sources = lock(&job.shared.sources).clone();
            if sources.is_empty() {
                ctl.set_back();
            } else if sources.len() == 1 {
                let back = sources[0].try_reopen();
                log::info!("the job's drive is in the list again; reopened: {back}");
            } else {
                // Each disk of the storage: the one that went away is
                // opened again, the others carry on as they are.
                let back = sources.iter().all(|r| r.reconnect());
                log::info!("the job's disks are all in the list again; reconnected: {back}");
                if back {
                    ctl.set_back();
                }
            }
        }
    }
}

/// A disk image described like a drive: its file name, the size of the
/// disk inside it, and the volumes a quick look finds.
fn image_info(path: &std::path::Path, caller: &Caller) -> Result<(DriveInfo, SharedSource), Message> {
    let src = drives::open_any(path, caller)?;
    if src.is_empty() {
        return Err(Message::ImageEmpty);
    }
    let d = discover(&src, DiscoverOptions { deep: false });
    job::log_discovery("image", &d);
    let mut file_systems: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    for v in &d.volumes {
        let n = drives::fs_name(&v.fs.to_string()).unwrap_or_else(|| v.fs.to_string());
        if !file_systems.contains(&n) {
            file_systems.push(n);
        }
        if let Some(l) = v.label.as_ref().filter(|l| !l.trim().is_empty())
            && !labels.contains(l)
        {
            labels.push(l.clone());
        }
    }
    for l in &d.locked {
        let n = l.scheme.to_string();
        if !file_systems.contains(&n) {
            file_systems.push(n);
        }
    }
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    Ok((
        DriveInfo {
            id: DriveId(path.to_path_buf()),
            name,
            kind: DriveKind::Image,
            size: src.len(),
            labels,
            file_systems,
            system: false,
            in_use: false,
            group: None,
        },
        src,
    ))
}

// Windows device namespace paths need not support file attribute queries.
// Device identity and read permission are checked separately.
fn source_exists(path: &std::path::Path) -> bool {
    (cfg!(windows) && foundling_sys::is_device(path)) || path.exists()
}

/// The plan for a drive. Reads only the start of it, to find the file system.
fn plan_for(
    drive: &DriveId,
    answers: &Answers,
    health: Option<&DriveHealth>,
    caller: &Caller,
) -> Result<PlanSummary, Message> {
    let path = &drive.0;
    if assembled::is_assembled(path) {
        return plan_for_assembled(drive, answers, health, caller);
    }
    if !source_exists(path) {
        log::warn!("plan: {path:?} doesn't exist (any more): {:?}", std::fs::symlink_metadata(path).map(|_| ()));
        return Err(Message::DriveGone);
    }
    let is_device = foundling_sys::is_device(path);
    let device = drives::find_device(path);
    let kind = match &device {
        Some(d) => drives::drive_kind(d),
        None if is_device => DriveKind::Unknown,
        None => DriveKind::Image,
    };
    let facts = device.as_ref().map(drives::media_facts).unwrap_or_default();
    // The startup-drive review needs only the operating system's inventory.
    let opened =
        if facts.system_disk == Some(true) { Err(Message::NeedsAdminToRead) } else { drives::open_any(path, caller) };
    let size_hint = device.as_ref().map(|d| d.size_bytes);
    plan_with(drive, answers, health, Planned { kind, facts, is_device, size_hint, opened })
}

/// What [`plan_with`] needs to know about the drive.
struct Planned {
    kind: DriveKind,
    facts: foundling_engine::triage::MediaFacts,
    is_device: bool,
    /// The size the system listed, for when it can't be opened.
    size_hint: Option<u64>,
    opened: Result<SharedSource, Message>,
}

/// The plan for storage made of several disks: put together if this
/// process may read its disks, else going by the drive list.
fn plan_for_assembled(
    drive: &DriveId,
    answers: &Answers,
    health: Option<&DriveHealth>,
    caller: &Caller,
) -> Result<PlanSummary, Message> {
    let resolved = assembled::resolve(&drive.0, caller);
    let listed = || drives::list_drives().into_iter().find(|d| d.id == *drive);
    let (kind, facts, is_device, size_hint, opened) = match resolved {
        Ok(r) => {
            let facts = r.devices.first().map(drives::media_facts).unwrap_or_default();
            (r.kind, facts, !r.devices.is_empty(), None, Ok(r.source))
        }
        Err(m) => match listed() {
            // No rights to read the disks yet: the helper will.
            Some(d) if m == Message::NeedsAdminToRead => (d.kind, Default::default(), true, Some(d.size), Err(m)),
            _ => return Err(m),
        },
    };
    log::info!("plan for storage {:?}: kind {kind:?}, facts {facts:?}, opened {}", drive.0, opened.is_ok());
    plan_with(drive, answers, health, Planned { kind, facts, is_device, size_hint, opened })
}

fn plan_with(
    drive: &DriveId,
    answers: &Answers,
    health: Option<&DriveHealth>,
    planned: Planned,
) -> Result<PlanSummary, Message> {
    let Planned { kind, facts, is_device, size_hint, opened } = planned;
    let path = &drive.0;
    log::info!(
        "plan for {path:?}: answers {answers:?}; device {is_device}, kind {kind:?}, facts {facts:?}, health {:?}",
        health.map(|h| h.level)
    );
    let size = match (&opened, size_hint) {
        (Ok(f), _) => f.len(),
        (Err(e), Some(listed)) => {
            log::warn!("plan: can't open {path:?} ({e}); going by the listed size {listed}");
            listed
        }
        (Err(e), None) => return Err(e.clone()),
    };
    let file_system = match opened {
        Ok(src) => {
            let d = discover(&src, DiscoverOptions { deep: false });
            job::log_discovery("plan", &d);
            match (d.volumes.first(), d.locked.first()) {
                // Linux and Mac drives by the name the drive list uses: "ext4", "Btrfs", "XFS", "APFS",
                // "Mac OS Extended".
                (Some(v), _) => Some(
                    drives::fs_name(&v.fs.to_string())
                        .filter(|n| matches!(FsFamily::of(n), FsFamily::Linux | FsFamily::Mac))
                        .unwrap_or_else(|| v.fs.to_string()),
                ),
                (None, Some(l)) => Some(l.scheme.to_string()),
                (None, None) => None,
            }
        }
        // Without the rights to read it, go by what the system saw on it
        // (the names `drives::fs_name` gives the file systems Foundling reads).
        Err(_) if facts.system_disk == Some(true) => None,
        Err(_) => {
            let fs = drives::list_drives().into_iter().find(|d| d.id == *drive).and_then(|d| {
                d.file_systems.into_iter().find(|f| {
                    matches!(
                        f.as_str(),
                        "exFAT"
                            | "FAT32"
                            | "FAT"
                            | "NTFS"
                            | "BitLocker"
                            | "LUKS"
                            | "ext2"
                            | "ext3"
                            | "ext4"
                            | "Btrfs"
                            | "XFS"
                            | "Mac OS Extended"
                            | "APFS"
                    )
                })
            });
            log::info!("plan: file system as the system reports it: {fs:?}");
            fs
        }
    };
    let p = plan::engine_plan(answers, kind, &facts);
    log::info!(
        "plan: triage says outlook {:?}, proceed {}, image first {}, carving {:?}, deep search {}, orphan scan {}",
        p.outlook,
        p.proceed,
        p.image_first,
        p.carving,
        p.discover.deep,
        p.scan.orphan_scan
    );
    log::info!("plan: triage summary {:?}; advice {:?}", p.summary.english(), english(&p.advice));
    let input = plan::PlanInput { drive, answers, kind, size, is_device, file_system, health };
    let mut summary = plan::summarize(&input, &p);
    if let Some(note) = summary.file_system.as_deref().and_then(locked_note) {
        summary.advice.insert(0, note);
    }
    log::info!(
        "plan: shown as outlook {:?}, proceed {}, steps {:?}, file system {:?}, size {size}, estimate {} s; \
         headline {:?}; explanation {:?}; advice {:?}",
        summary.outlook,
        summary.proceed,
        summary.steps,
        summary.file_system,
        summary.estimate_secs,
        summary.headline.english(),
        summary.explanation.english(),
        english(&summary.advice)
    );
    Ok(summary)
}

/// What the plan says about an encrypted drive.
fn locked_note(fs: &str) -> Option<Message> {
    if fs.contains("BitLocker") {
        Some(Message::BitLockerNeedsKey)
    } else if fs.contains("LUKS") {
        Some(Message::LuksNeedsKey)
    } else {
        None
    }
}

/// Messages in English, for the log.
fn english(m: &[Message]) -> Vec<String> {
    m.iter().map(Message::english).collect()
}

#[cfg(test)]
mod log_tests {
    //! The log says what went wrong, with the values and the reasons.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    use foundling_api::{Answers, Command, Event, ItemId, PROTOCOL_VERSION, StartScan, WhatHappened, WhenHappened};
    use foundling_testkit::exfat::{ExfatImage, Layout};

    use super::*;
    use crate::testlog;

    const WAIT: Duration = Duration::from_secs(120);

    fn session() -> (Sender<Command>, Receiver<Event>) {
        let (ctx, crx) = channel();
        let (etx, erx) = channel();
        std::thread::spawn(move || serve_as(crx, etx, Caller::Unrestricted));
        ctx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
        (ctx, erx)
    }

    /// Events until one matches.
    fn until(rx: &Receiver<Event>, what: &str, f: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut seen = Vec::new();
        loop {
            let e = rx.recv_timeout(WAIT).unwrap_or_else(|_| panic!("no {what}: {seen:?}"));
            let done = f(&e);
            seen.push(e);
            if done {
                return seen;
            }
        }
    }

    fn answers() -> Answers {
        Answers {
            what: WhatHappened::Deleted,
            when: WhenHappened::Today,
            used_since: foundling_api::UsedSince::No,
            matters: vec![],
        }
    }

    #[test]
    fn a_missing_drive_is_logged_with_its_path_and_why() {
        testlog::install();
        let (tx, rx) = session();
        let gone = std::path::PathBuf::from("/nonexistent/log-test/missing-card.img");
        tx.send(Command::Plan { drive: DriveId(gone.clone()), answers: answers() }).unwrap();
        until(&rx, "Error", |e| matches!(e, Event::Error { .. }));
        let start = StartScan {
            drive: DriveId(gone),
            answers: answers(),
            protect: true,
            image_to: None,
            search_anyway: false,
            resume: None,
            include_live: false,
            include_overwritten: false,
            image_only: false,
        };
        tx.send(Command::Start(start)).unwrap();
        until(&rx, "Error", |e| matches!(e, Event::Error { .. }));
        tx.send(Command::Shutdown).unwrap();
        let lines = testlog::matching("missing-card.img");
        assert!(
            lines.iter().any(|l| l.starts_with("WARN") && l.contains("plan:") && l.contains("doesn't exist")),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("INFO") && l.contains("start: drive") && l.contains("protect true")),
            "{lines:#?}"
        );
        assert!(lines.iter().any(|l| l.starts_with("WARN") && l.contains("doesn't exist (any more)")), "{lines:#?}");
        assert!(!testlog::matching("telling the window: That drive isn't connected any more").is_empty());
    }

    #[test]
    fn a_save_into_somewhere_unwritable_is_logged_with_the_os_error() {
        testlog::install();
        let dir = tempfile::tempdir().unwrap();
        let mut img = ExfatImage::format(16 << 20, 4096, "LOGTEST");
        let f = img.add_file(img.root(), "gone-logtest.txt", &[b'x'; 10_000], Layout::Contiguous);
        img.delete(f);
        let image = dir.path().join("logtest-card.img");
        std::fs::write(&image, img.into_mbr_disk(1 << 20)).unwrap();

        let (tx, rx) = session();
        let start = StartScan {
            drive: DriveId(image.clone()),
            answers: answers(),
            protect: false,
            image_to: None,
            search_anyway: false,
            resume: None,
            include_live: false,
            include_overwritten: false,
            image_only: false,
        };
        tx.send(Command::Start(start)).unwrap();
        let seen = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
        let items: Vec<ItemId> = seen
            .iter()
            .flat_map(|e| match e {
                Event::Found { items } => items.iter().map(|i| i.id).collect(),
                _ => vec![],
            })
            .collect();
        assert!(!items.is_empty(), "{seen:?}");

        // A "folder" that is a file: no one, not even root, can save there.
        let not_a_folder = dir.path().join("plain-file-logtest");
        std::fs::write(&not_a_folder, b"x").unwrap();
        tx.send(Command::Save { items, into: not_a_folder.clone() }).unwrap();
        until(&rx, "Error", |e| matches!(e, Event::Error { .. } | Event::Saved { .. }));
        tx.send(Command::Shutdown).unwrap();

        // The job: the volume found, what the scan found, how reading went.
        let job = testlog::matching("LOGTEST");
        assert!(job.iter().any(|l| l.contains("volume Exfat at offset 1048576")), "{job:#?}");
        assert!(!testlog::matching("deleted OriginStats { files: 1").is_empty(), "{:#?}", testlog::lines());
        // The save: where, and the system's own reason with its number.
        let save = testlog::matching("plain-file-logtest");
        assert!(save.iter().any(|l| l.contains("items into")), "{save:#?}");
        let failed = save.iter().find(|l| l.contains("can't make")).unwrap_or_else(|| panic!("{save:#?}"));
        // A file in place of a parent directory yields ENOTDIR on Unix
        // and ERROR_PATH_NOT_FOUND on Windows. Check the host's actual error.
        let err = std::fs::create_dir(not_a_folder.canonicalize().unwrap().join("Foundling")).unwrap_err();
        let code = err.raw_os_error().unwrap();
        assert!(failed.starts_with("WARN") && failed.contains(&format!("os error Some({code})")), "{failed}");
    }
}
