//! One recovery job: protect, copy, quick check, file system, content
//! search. Runs on its own thread and reports through [`Events`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use foundling_api::{
    Event, FileKind, FoundItem, ItemId, ItemState, Message, Phase, ProtectLine, StartScan, StepOutcome,
};
use foundling_block::{BlockSource, FileSource, MappedImage, SectorMap, SharedSource};
use foundling_carve::{BlankSample, CarveOptions, CarvedFile, Category, SearchSpace, append_to_listing, carve_each};
use foundling_core::{Entry, EntryId, Listing, NewEntry};
use foundling_engine::carving;
use foundling_engine::triage::MediaFacts;
use foundling_engine::{DiscoverOptions, OpenedVolume, ScanOptions, ScanProgress, discover_with, open, scan};
use foundling_image::{ImageError, ImageOptions, default_map_path, image};
use foundling_sys::SameDevice;
use foundling_sys::protect::{self, Guard, Outcome, ProtectOptions, Step, StepReport};

use foundling_api::DriveKind;

use crate::control::{Control, Events, Reconnect, Resilient, lock};
use crate::drives::{self, DriveIdentity};
use crate::items;
use crate::plan;
use crate::resume;
use crate::watch::{ReadLog, Watched};

/// Identifies an entry across two scans of the same volume.
type EntryKey = (u64, u64, String);

fn entry_key_of(e: &Entry) -> EntryKey {
    (e.extents.first().map_or(u64::MAX, |x| x.offset), e.size, e.name.clone())
}

/// The results-screen kind for a carved file's category.
fn kind_of_category(c: Category) -> FileKind {
    match c {
        Category::Photo | Category::RawPhoto => FileKind::Photo,
        Category::Video => FileKind::Video,
        Category::Audio => FileKind::Audio,
        // E-mail is something people write and read, like a document.
        Category::Document | Category::Email => FileKind::Document,
        Category::Archive => FileKind::Archive,
        // App data (message stores, browser history): useful, but not
        // what most people mean by "documents".
        Category::Database | Category::Other => FileKind::Other,
    }
}

/// Add a scanned volume's listing as a section and send its wanted entries
/// that pass `show`. Returns the section's index.
fn report_section(
    p: &JobParams,
    sh: &JobShared,
    batch: &RefCell<Batch<'_>>,
    v: &OpenedVolume,
    listing: Listing,
    include_live: bool,
    show: &dyn Fn(&Entry) -> bool,
) -> usize {
    let mut r = lock(&p.results);
    r.sections.push(Section::new(v.source().clone(), listing, v.candidate.offset));
    let sec = r.sections.len() - 1;
    let include_overwritten = p.start.include_overwritten;
    let ids: Vec<EntryId> = r.sections[sec]
        .listing
        .entries
        .iter()
        .filter(|e| items::wanted_with(e, include_live, include_overwritten) && show(e))
        .map(|e| e.id)
        .collect();
    for eid in ids {
        let id = r.add_item(sec, eid);
        let listing = &r.sections[sec].listing;
        if let Some(e) = listing.get(eid) {
            let mut item = items::found_item(id, listing, e, None);
            item.volume_offset = Some(r.sections[sec].base);
            mark_unreadable(&mut item, e, r.sections[sec].base, &sh.reads);
            // A movie whose camera never wrote its index: it won't play as is.
            if item.kind == FileKind::Video && !item.repairable && items::lacks_index(&**v.source(), e) {
                item.state = ItemState::MayBeDamaged;
                item.repairable = true;
            }
            batch.borrow_mut().push(item);
        }
    }
    sec
}

/// Mark an item whose data touches an area that couldn't be read. Only
/// what's known by now: areas found later don't change items already sent.
fn mark_unreadable(item: &mut FoundItem, e: &Entry, base: u64, reads: &ReadLog) {
    if item.state != ItemState::MayBeDamaged
        && e.extents.iter().any(|x| reads.touches(base.saturating_add(x.offset), base.saturating_add(x.end())))
    {
        item.state = ItemState::MayBeDamaged;
    }
}

/// One set of results with the source its extents refer to.
#[derive(Debug)]
pub struct Section {
    pub source: SharedSource,
    pub listing: Listing,
    /// Where `source` starts on the drive, to match extents against
    /// unreadable areas.
    pub base: u64,
    top: Option<EntryId>,
    folders: Vec<(Category, EntryId)>,
}

impl Section {
    fn new(source: SharedSource, listing: Listing, base: u64) -> Self {
        Self { source, listing, base, top: None, folders: Vec::new() }
    }

    /// Add a carved file under "Found by content/<category>", the same way
    /// `append_to_listing` does for a finished search.
    fn push_carved(&mut self, f: &CarvedFile) -> Option<EntryId> {
        let mut one = Listing::default();
        append_to_listing(&mut one, std::slice::from_ref(f));
        let e = one.entries.pop()?;
        let listing = &mut self.listing;
        let top = *self.top.get_or_insert_with(|| listing.push(NewEntry::synthetic_dir(None, "Found by content")));
        let cat = f.carved.category;
        let folder = match self.folders.iter().find(|(c, _)| *c == cat) {
            Some(&(_, id)) => id,
            None => {
                let id = listing.push(NewEntry::synthetic_dir(Some(top), cat.folder()));
                self.folders.push((cat, id));
                id
            }
        };
        Some(listing.push(NewEntry {
            parent: Some(folder),
            name: e.name,
            kind: e.kind,
            origin: e.origin,
            size: e.size,
            extents: e.extents,
            created: e.created,
            modified: e.modified,
            accessed: e.accessed,
            recoverability: e.recoverability,
            evidence: e.evidence,
            record_offset: e.record_offset,
        }))
    }
}

/// Everything found so far, and how to read it back.
#[derive(Debug, Default)]
pub struct Results {
    pub sections: Vec<Section>,
    items: Vec<(usize, EntryId)>,
    /// Item ids keep counting across jobs, so a stale id never names a
    /// different file.
    base: u32,
    /// The drives being recovered (not image files; several for storage
    /// made of several disks): nothing is saved onto them.
    pub source_drives: Vec<PathBuf>,
    pub reading_system: bool,
}

impl Results {
    /// Forget everything; new ids carry on from the old ones.
    pub fn reset(&mut self) {
        let base = self.base.saturating_add(self.items.len() as u32);
        *self = Self { base, ..Self::default() };
    }

    fn add_item(&mut self, section: usize, entry: EntryId) -> ItemId {
        let id = ItemId(self.base.saturating_add(self.items.len() as u32));
        self.items.push((section, entry));
        id
    }

    pub fn get(&self, id: ItemId) -> Option<(usize, EntryId)> {
        let i = id.0.checked_sub(self.base)?;
        self.items.get(i as usize).copied()
    }

    /// The entry and the source to read it from.
    pub fn lookup(&self, id: ItemId) -> Option<(SharedSource, Entry)> {
        let (s, e) = self.get(id)?;
        let sec = self.sections.get(s)?;
        Some((sec.source.clone(), sec.listing.get(e)?.clone()))
    }
}

/// What the session and a job share.
#[derive(Debug)]
pub struct JobShared {
    pub ctl: Arc<Control>,
    pub events: Events,
    /// The drives read (one, or each disk of storage made of several), to
    /// notice one going and coming back. Empty for image files.
    pub identities: Mutex<Vec<DriveIdentity>>,
    /// Each drive as the job reads it, once opened.
    pub sources: Mutex<Vec<Arc<Resilient>>>,
    /// Undo the drive protection. Kept until Release.
    pub guards: Arc<Mutex<Vec<Guard>>>,
    /// How reading the drive has gone.
    pub reads: Arc<ReadLog>,
    /// Keys for encrypted volumes, from the window.
    pub keys: crate::unlock::Keys,
}

impl JobShared {
    pub fn new(events: Events, identity: Option<DriveIdentity>) -> Self {
        Self {
            ctl: Arc::new(Control::new(events.clone())),
            events: events.clone(),
            identities: Mutex::new(identity.into_iter().collect()),
            sources: Mutex::new(Vec::new()),
            guards: Arc::new(Mutex::new(Vec::new())),
            reads: ReadLog::new(events.clone()),
            keys: crate::unlock::Keys::default(),
        }
    }

    /// Undo the drive protection. Returns problems in plain words.
    pub fn restore(&self) -> Option<Message> {
        let guards: Vec<Guard> = std::mem::take(&mut *lock(&self.guards));
        let mut problems = Vec::new();
        let n = guards.len();
        for g in guards.into_iter().rev() {
            problems.extend(g.restore());
        }
        if n > 0 {
            log::info!("undid the protection ({n} sets of steps); problems: {problems:?}");
        }
        for p in &problems {
            log::warn!("putting the drive back to normal: {p}");
        }
        (!problems.is_empty()).then_some(Message::CantPutBack)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemSearch {
    Quick,
    Deep,
}

#[derive(Debug)]
pub struct JobParams {
    pub system: Option<SystemSearch>,
    pub start: StartScan,
    /// Who the job reads for: files a disk image refers to must be theirs too.
    pub caller: crate::Caller,
    /// Search by content even if the quick check says it's already erased.
    pub force: bool,
    pub results: Arc<Mutex<Results>>,
}

// ------------------------------------------------------------ reporting

/// Progress with an estimate of the time left.
struct Meter<'a> {
    events: &'a Events,
    ctl: &'a Control,
    phase: Phase,
    start: Instant,
    blocked0: Duration,
    last: Option<Instant>,
    /// Work left in later phases, in this phase's units.
    later: u64,
    /// Work already done before this run (a search carried on after a
    /// restart): it doesn't count towards the speed.
    base: u64,
}

impl<'a> Meter<'a> {
    fn new(events: &'a Events, ctl: &'a Control, phase: Phase, later: u64) -> Self {
        Self { events, ctl, phase, start: Instant::now(), blocked0: ctl.blocked(), last: None, later, base: 0 }
    }

    fn update(&mut self, done: u64, total: u64) {
        let now = Instant::now();
        if self.last.is_some_and(|l| now - l < Duration::from_millis(200)) && done < total {
            return;
        }
        self.last = Some(now);
        let waited = self.ctl.blocked().saturating_sub(self.blocked0);
        let active = (now - self.start).saturating_sub(waited).as_secs_f64();
        let worked = done.saturating_sub(self.base);
        let eta = (worked > 0 && active >= 1.0).then(|| {
            let rate = worked as f64 / active;
            ((total.saturating_sub(done) + self.later) as f64 / rate).ceil() as u64
        });
        self.events.send(Event::Progress { phase: self.phase, done, total, eta_secs: eta });
    }
}

/// Found items, sent in batches at most every 200 ms.
struct Batch<'a> {
    events: &'a Events,
    items: Vec<FoundItem>,
    last: Instant,
}

impl<'a> Batch<'a> {
    fn new(events: &'a Events) -> Self {
        Self { events, items: Vec::new(), last: Instant::now() }
    }

    fn push(&mut self, it: FoundItem) {
        self.items.push(it);
        self.tick();
    }

    fn tick(&mut self) {
        if self.last.elapsed() >= Duration::from_millis(200) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.items.is_empty() {
            self.events.send(Event::Found { items: std::mem::take(&mut self.items) });
        }
        self.last = Instant::now();
    }
}

// ------------------------------------------------------------ protection

pub fn protect_line(r: &StepReport) -> ProtectLine {
    let text = match r.step {
        Step::BlockDiscard => Message::ProtectTrimBlocked,
        Step::BlockAutomount => Message::ProtectNoAutomount,
        Step::Unmount => Message::ProtectUnmounted,
        Step::ReadOnly => Message::ProtectReadOnly,
        Step::SystemTrimOff => Message::ProtectSystemTrimOff,
    };
    // Why a step failed is for the log (`protect_now` writes it there).
    let (outcome, note) = match &r.outcome {
        Outcome::Done => (StepOutcome::Done, (r.step == Step::BlockDiscard).then_some(Message::ProtectUntilUnplugged)),
        Outcome::NotNeeded => (StepOutcome::NotNeeded, Some(Message::ProtectAlready)),
        Outcome::NeedsAdmin => (StepOutcome::NeedsAdmin, Some(Message::ProtectNeedsAdmin)),
        Outcome::Unsupported => (StepOutcome::Unsupported, Some(Message::ProtectNotPossible)),
        Outcome::Failed { .. } => (StepOutcome::Failed, Some(Message::ProtectFailed)),
    };
    ProtectLine { text, outcome, note }
}

fn protect_now(path: &Path, guards: &Mutex<Vec<Guard>>, events: &Events) -> protect::Usage {
    let t = Instant::now();
    let p = protect::protect(path, ProtectOptions::default());
    log::info!("protected {path:?} in {} ms; in use: {:?}", t.elapsed().as_millis(), p.usage);
    for r in &p.reports {
        let level = if matches!(r.outcome, Outcome::Failed { .. }) { log::Level::Warn } else { log::Level::Info };
        log::log!(level, "  protect step {:?} ({}): {:?}, note {:?}", r.step, r.step.describe(), r.outcome, r.note);
    }
    events.send(Event::Protection { lines: p.reports.iter().map(protect_line).collect() });
    lock(guards).push(p.guard);
    p.usage
}

/// Finds an unplugged drive again by its serial number and size, and
/// protects it again (the kernel forgets the TRIM block on unplug).
#[derive(Debug)]
struct DeviceReconnect {
    identity: DriveIdentity,
    path: Mutex<PathBuf>,
    system: Option<SystemSearch>,
    protect: bool,
    guards: Arc<Mutex<Vec<Guard>>>,
    events: Events,
}

impl Reconnect for DeviceReconnect {
    fn present(&self) -> bool {
        foundling_sys::is_device(&lock(&self.path))
    }

    fn reopen(&self) -> Option<SharedSource> {
        let devs = foundling_sys::list_devices()
            .inspect_err(|e| log::warn!("reconnect: couldn't list the drives: {e:#}"))
            .ok()?;
        let Some(d) = self.identity.find_in(&devs) else {
            log::debug!("reconnect: {:?} isn't back yet", self.identity);
            return None;
        };
        if !source_allowed(&protect::usage(&d.path), self.system) {
            return None;
        }
        let f = drives::open_source(&d.path)
            .inspect_err(|e| log::warn!("reconnect: {:?} is back but won't open: {}", d.path, io_detail(e)))
            .ok()?;
        log::info!("reconnect: the drive is back as {:?}", d.path);
        if self.protect {
            protect_now(&d.path, &self.guards, &self.events);
        }
        *lock(&self.path) = d.path.clone();
        Some(Arc::new(f))
    }
}

// ------------------------------------------------------------ messages

/// An I/O error with its kind and OS error number, for the log.
pub fn io_detail(e: &std::io::Error) -> String {
    format!("{e} (kind {:?}, os error {:?})", e.kind(), e.raw_os_error())
}

/// The partition table and every volume found, for the log.
pub fn log_discovery(context: &str, d: &foundling_engine::Discovery) {
    log::info!("{context}: partition table {:?}; {} volumes found", d.table, d.volumes.len());
    for v in &d.volumes {
        log::info!(
            "{context}:   volume {:?} at offset {} length {} label {:?}, found by {:?}, notes {:?}",
            v.fs,
            v.offset,
            v.len,
            v.label,
            v.found_by,
            v.notes
        );
    }
}

pub fn open_error(e: &std::io::Error) -> Message {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => Message::NeedsAdminToRead,
        std::io::ErrorKind::NotFound => Message::DriveDisconnected,
        _ => Message::CantOpenDrive,
    }
}

fn image_error(e: &ImageError) -> Message {
    match e {
        ImageError::ExistsWithoutMap { .. } => Message::CopyExists,
        ImageError::SizeMismatch { .. } => Message::CopyOfOtherDrive,
        ImageError::SourceGone { .. } => Message::CopySourceGone,
        ImageError::Map(_) => Message::CopyMapDamaged,
        ImageError::Io { source, .. } if source.raw_os_error() == Some(28) => Message::CopyNoSpace,
        ImageError::Io { .. } => Message::CopyCantWrite,
    }
}

/// Whether this is an SSD that erases deleted data by itself (TRIM).
pub fn trims(kind: DriveKind, facts: &MediaFacts) -> bool {
    match kind {
        DriveKind::InternalSsd | DriveKind::ExternalSsd => facts.supports_discard != Some(false),
        DriveKind::SdCard | DriveKind::UsbStick | DriveKind::Image => false,
        _ => facts.rotational == Some(false) && facts.supports_discard == Some(true),
    }
}

/// Whether to stop after the quick check: the free space is already blank
/// on a drive that erases by itself.
pub fn stop_for_blank(b: &BlankSample, kind: DriveKind, facts: &MediaFacts, force: bool) -> bool {
    !force && b.mostly_blank() && trims(kind, facts)
}

// ------------------------------------------------------------ the job

/// Run the job and send its last event (`Finished` or `Error`).
pub fn run(p: &JobParams, sh: &JobShared) {
    let t = Instant::now();
    let batch = RefCell::new(Batch::new(&sh.events));
    let r = work(p, sh, &batch);
    batch.borrow_mut().flush();
    sh.reads.report(true);
    sh.reads.log_summary();
    let items = lock(&p.results).items.len();
    match &r {
        Ok(stopped_early) => log::info!(
            "job finished after {:.1} s: {items} items, stopped early {stopped_early}, waited {:.1} s (paused or \
             drive gone)",
            t.elapsed().as_secs_f64(),
            sh.ctl.blocked().as_secs_f64()
        ),
        Err(m) => log::warn!("job ended with an error after {:.1} s ({items} items): {m}", t.elapsed().as_secs_f64()),
    }
    match r {
        Ok(stopped_early) => {
            sh.events.send(Event::Phase { phase: Phase::Done });
            sh.events.send(Event::Finished { stopped_early });
        }
        Err(message) => sh.events.send(Event::Error { message }),
    }
}

fn source_allowed(usage: &protect::Usage, system: Option<SystemSearch>) -> bool {
    match system {
        None => !usage.system,
        Some(_) => usage.checked && usage.system,
    }
}

/// Returns whether it stopped early.
fn work(p: &JobParams, sh: &JobShared, batch: &RefCell<Batch<'_>>) -> Result<bool, Message> {
    let start = &p.start;
    let path = &start.drive.0;
    let ev = &sh.events;
    let ctl = &*sh.ctl;
    // Storage made of several disks: put together first, to know its disks.
    // Each disk is read through its own `Resilient`: if one is unplugged,
    // the search waits for it and carries on once it's back.
    let wrap = |d: &foundling_sys::Device, f: SharedSource| -> SharedSource {
        let identity = DriveIdentity::of(d);
        let rc = DeviceReconnect {
            identity: identity.clone(),
            path: Mutex::new(d.path.clone()),
            system: p.system,
            protect: start.protect,
            guards: sh.guards.clone(),
            events: ev.clone(),
        };
        let r = Arc::new(Resilient::new(f, sh.ctl.clone(), Box::new(rc)));
        lock(&sh.identities).push(identity);
        lock(&sh.sources).push(r.clone());
        r
    };
    let assembled = if crate::assembled::is_assembled(path) {
        Some(crate::assembled::resolve_with(path, &p.caller, Some(&wrap))?)
    } else {
        None
    };
    let is_device = foundling_sys::is_device(path);
    let device = drives::find_device(path);
    let kind = match (&device, &assembled) {
        (_, Some(a)) => a.kind,
        (Some(d), _) => drives::drive_kind(d),
        (None, _) if is_device => DriveKind::Unknown,
        (None, _) => DriveKind::Image,
    };
    let facts = match &assembled {
        Some(a) => a.devices.first().map(drives::media_facts).unwrap_or_default(),
        None => device.as_ref().map(drives::media_facts).unwrap_or_default(),
    };
    // The drives to protect and to keep saves off.
    let drives_read: Vec<PathBuf> = match &assembled {
        Some(a) => a.devices.iter().map(|d| d.path.clone()).collect(),
        None if is_device => vec![path.clone()],
        None => Vec::new(),
    };
    let plan = plan::engine_plan(&start.answers, kind, &facts);
    if p.system.is_some() {
        // Never turn a regular search, a multi-disk set, an image or an
        // unverified device into an unprotected search.
        if !is_device
            || device.as_ref().is_none_or(|d| d.path != *path)
            || plan.summary != Message::SystemDrive
            || start.protect
        {
            return Err(Message::SystemDriveRefused);
        }
    }
    log::info!(
        "job on {path:?}: device {is_device}, kind {kind:?}, facts {facts:?}; plan: outlook {:?}, image first {}, \
         carving {:?}, deep {}, orphan scan {}",
        plan.outlook,
        plan.image_first,
        plan.carving,
        plan.discover.deep,
        plan.scan.orphan_scan
    );
    if let Some(d) = &device {
        log::info!("job drive {}", drives::describe_device(d));
    }

    for drive in &drives_read {
        let usage = protect::usage(drive);
        if !source_allowed(&usage, p.system) {
            log::warn!("refusing: {drive:?} usage incompatible with requested search: {usage:?}");
            return Err(Message::SystemDriveRefused);
        }
    }
    for drive in &drives_read {
        if start.protect {
            ev.send(Event::Phase { phase: Phase::Protecting });
            if protect_now(drive, &sh.guards, ev).in_use() {
                log::warn!("refusing: {drive:?} is still in use after protecting it");
                return Err(Message::DriveStillOpen);
            }
        }
    }
    {
        let mut results = lock(&p.results);
        results.source_drives = drives_read.clone();
        results.reading_system = p.system.is_some();
    }
    if ctl.checkpoint().is_break() {
        return Ok(true);
    }

    let file = match assembled {
        Some(a) => a.source,
        None => drives::open_any(path, &p.caller)?,
    };
    log::info!("opened {path:?}: {} bytes, {}-byte sectors", file.len(), file.sector_size());
    let fp = resume::fingerprint(&*file, device.as_ref());
    if let Some(r) = &start.resume {
        let same = resume::same_drive(&r.fingerprint, &fp);
        log::info!(
            "carrying on an earlier search: {} bytes of the search by content done, {} files found by content \
             before; drive then {:?}, now {fp:?}: same {same}",
            r.done,
            r.spots.len(),
            r.fingerprint
        );
        if !same {
            return Err(Message::NotSameDrive { kind });
        }
    }
    let mut ckpt = resume::Checkpointer::new(ev.clone(), fp);
    let resumed_done = start.resume.as_ref().map_or(0, |r| r.done);
    if !start.image_only {
        ckpt.tick(Phase::FileSystem, resumed_done, 0, true);
    }
    let identity = lock(&sh.identities).first().cloned();
    let src: SharedSource = match &identity {
        Some(identity) if is_device => {
            let rc = DeviceReconnect {
                identity: identity.clone(),
                path: Mutex::new(path.clone()),
                system: p.system,
                protect: start.protect,
                guards: sh.guards.clone(),
                events: ev.clone(),
            };
            let r = Arc::new(Resilient::new(file, sh.ctl.clone(), Box::new(rc)));
            lock(&sh.sources).push(r.clone());
            r
        }
        _ => file,
    };
    // Every read is logged, so trouble reading the drive reaches the window.
    let src = Watched::wrap(src, sh.reads.clone(), sh.ctl.clone());

    let carve_guess = plan.carving >= foundling_engine::triage::Carving::Recommended;
    let copy_drives = if drives_read.is_empty() { vec![path.clone()] } else { drives_read };
    let src = match &start.image_to {
        Some(dest) => match copy(&src, &copy_drives, dest, sh, carve_guess)? {
            Some(s) => s,
            None => return Ok(true),
        },
        None => src,
    };
    if start.image_only {
        log::info!("image-only copy finished; skipping recovery scan");
        return Ok(false);
    }

    search_source(p, sh, batch, SearchSource { src, kind, facts, plan, ckpt })
}

/// An already opened, read-only source. All device and permission checks
/// stay in work(), before the first read.
struct SearchSource {
    src: SharedSource,
    kind: DriveKind,
    facts: MediaFacts,
    plan: foundling_engine::triage::Plan,
    ckpt: resume::Checkpointer,
}

fn search_source(
    p: &JobParams,
    sh: &JobShared,
    batch: &RefCell<Batch<'_>>,
    input: SearchSource,
) -> Result<bool, Message> {
    let SearchSource { src, kind, facts, mut plan, ckpt } = input;
    let start = &p.start;
    let ev = &sh.events;
    let ctl = &*sh.ctl;
    let resumed_done = start.resume.as_ref().map_or(0, |r| r.done);
    if let Some(mode) = p.system {
        plan.discover.deep = false;
        plan.scan.orphan_scan = mode == SystemSearch::Deep;
    }
    // A deep search reads the whole drive looking for lost volumes: show it
    // as reading the file system, and let Stop end it.
    let deep = plan.discover.deep;
    if deep {
        ev.send(Event::Phase { phase: Phase::FileSystem });
    }
    let mut meter = Meter::new(ev, ctl, Phase::FileSystem, src.len());
    let t = Instant::now();
    let d = discover_with(&src, DiscoverOptions { deep }, &mut |done, total| {
        if deep {
            meter.update(done, total);
        }
        ctl.checkpoint()
    });
    log::info!("looked for volumes (deep {deep}) in {} ms", t.elapsed().as_millis());
    log_discovery("job", &d);
    let mut vols: Vec<OpenedVolume> = d
        .volumes
        .iter()
        .filter_map(|c| match open(&src, c) {
            Ok(v) => {
                log::info!("opened {:?} at {}: {:?}", c.fs, c.offset, v.info());
                Some(v)
            }
            Err(e) => {
                log::warn!(
                    "can't open the {:?} volume at offset {} (found by {:?}): {e} ({e:?})",
                    c.fs,
                    c.offset,
                    c.found_by
                );
                None
            }
        })
        .collect();
    // Encrypted volumes: ask for their keys, then search what's inside.
    let (inside, stopped) = crate::unlock::unlock_all(&src, &d.locked, &sh.keys, ctl, ev);
    vols.extend(inside);
    if stopped || ctl.checkpoint().is_break() {
        return Ok(true);
    }
    // Searching a drive that's all still locked by content finds only noise.
    let all_locked = vols.is_empty() && !d.locked.is_empty();
    let carve = match p.system {
        Some(_) if all_locked => return Err(Message::StaysLocked),
        Some(SystemSearch::Quick) if vols.is_empty() => return Err(Message::SystemRecordsUnavailable),
        Some(SystemSearch::Quick) => false,
        Some(SystemSearch::Deep) => true,
        None => plan::carving(&plan, !vols.is_empty()) && !all_locked,
    };
    log::info!(
        "{} volumes opened; search by content: {carve} (plan says {:?}, file system found {})",
        vols.len(),
        plan.carving,
        !vols.is_empty()
    );
    if ctl.checkpoint().is_break() {
        return Ok(true);
    }

    // Quick check: is anything left in the free space?
    ev.send(Event::Phase { phase: Phase::QuickCheck });
    let blank = if vols.is_empty() {
        carving::blank_check_source(&src)
    } else {
        vols.iter().map(carving::blank_check_volume).fold(BlankSample::default(), BlankSample::merge)
    };
    ev.send(Event::BlankCheck {
        blank_percent: blank.blank_percent(),
        conclusive: blank.conclusive(),
        mostly_blank: blank.mostly_blank(),
    });
    // A blank sample says nothing about snapshots and resident files.
    let stop = p.system.is_none() && stop_for_blank(&blank, kind, &facts, p.force);
    log::info!(
        "quick check: {blank:?}: {}% blank, conclusive {}, mostly blank {}; drive erases by itself (TRIM): {}; \
         search anyway {}; stopping here: {stop}",
        blank.blank_percent(),
        blank.conclusive(),
        blank.mostly_blank(),
        trims(kind, &facts),
        p.force
    );
    if ctl.checkpoint().is_break() {
        return Ok(true);
    }
    if stop {
        return Ok(false);
    }

    // The file system: deleted files and folders lost in a format.
    let include_live = start.include_live || plan::include_live(&start.answers);
    let mut sections = Vec::new();
    if !vols.is_empty() {
        ev.send(Event::Phase { phase: Phase::FileSystem });
    }
    for v in &vols {
        let later = if carve { v.candidate.len } else { 0 };
        let mut meter = Meter::new(ev, ctl, Phase::FileSystem, later);
        let mut on_progress = |pr: ScanProgress| {
            if let ScanProgress::OrphanScan { done, total } = pr {
                meter.update(done, total);
            }
            batch.borrow_mut().tick();
            ctl.checkpoint()
        };
        // Walking the folders takes seconds; looking for orphaned entries
        // reads the whole volume. Show the first while the second runs.
        let at = v.candidate.offset;
        let before = lock(&p.results).items.len();
        let quick = if plan.scan.orphan_scan {
            let t = Instant::now();
            let listing = scan(v, ScanOptions { orphan_scan: false }, &mut on_progress);
            log_listing(&format!("folder walk of the volume at {at}"), &listing, t);
            let keys: HashSet<EntryKey> = listing.entries.iter().map(entry_key_of).collect();
            report_section(p, sh, batch, v, listing, include_live, &|_| true);
            if ctl.stopped() {
                log::info!("stopped after the folder walk");
                return Ok(true);
            }
            Some(keys)
        } else {
            None
        };
        let t = Instant::now();
        let listing = scan(v, ScanOptions { orphan_scan: plan.scan.orphan_scan }, &mut on_progress);
        let what = if plan.scan.orphan_scan { "full scan (with the orphan scan)" } else { "folder walk" };
        log_listing(&format!("{what} of the volume at {at}"), &listing, t);
        if let Some(k) = &quick {
            let added = listing.entries.iter().filter(|e| !k.contains(&entry_key_of(e))).count();
            log::info!("the orphan scan added {added} entries the folder walk didn't have");
        }
        // Only what the first pass didn't already show.
        let new = |e: &Entry| quick.as_ref().is_none_or(|k| !k.contains(&entry_key_of(e)));
        let sec = report_section(p, sh, batch, v, listing, include_live, &new);
        log::info!(
            "{} items shown from the volume at {at} (live files included: {include_live})",
            lock(&p.results).items.len() - before
        );
        sections.push(sec);
        if ctl.stopped() {
            log::info!("stopped during the file system scan");
            return Ok(true);
        }
    }

    if !carve {
        return Ok(false);
    }

    // Search the free space by content.
    ev.send(Event::Phase { phase: Phase::ContentSearch });
    // On this computer the intake choice only prioritizes the results tab.
    // Without file records the content pass can be the sole copy of a file.
    let matters: &[_] = if p.system.is_some() { &[] } else { &start.answers.matters };
    let mut jobs: Vec<(usize, SharedSource, SearchSpace)> = Vec::new();
    {
        let mut r = lock(&p.results);
        if vols.is_empty() {
            r.sections.push(Section::new(src.clone(), Listing::default(), 0));
            jobs.push((r.sections.len() - 1, src.clone(), SearchSpace::whole(src.len())));
        } else {
            for (v, &sec) in vols.iter().zip(&sections) {
                let space = carving::volume_search_space(v, &r.sections[sec].listing);
                jobs.push((sec, v.source().clone(), space));
            }
        }
    }
    let total: u64 = jobs.iter().map(|(_, _, s)| s.len()).sum();
    log::info!("search by content: {} areas, {total} bytes to search, kinds wanted {matters:?}", jobs.len());
    let mut done_before = 0;
    let mut meter = Meter::new(ev, ctl, Phase::ContentSearch, 0);
    meter.base = resumed_done.min(total);
    let stats = RefCell::new(CarveStats::default());
    let ckpt = RefCell::new(ckpt);
    ckpt.borrow_mut().tick(Phase::ContentSearch, resumed_done.min(total), total, true);
    // A file found by content: show it (if it's a kind that's wanted), and
    // note where it is for carrying on after a restart (`note`).
    let on_found = |sec: usize, area: usize, f: &CarvedFile, note: bool| {
        stats.borrow_mut().add(f);
        if note {
            ckpt.borrow_mut().found(area, f.extents.iter().map(|x| (x.offset, x.len)));
        }
        // Found by content, nameless: only the kinds the person asked for.
        if !matters.is_empty() && !matters.contains(&kind_of_category(f.carved.category)) {
            stats.borrow_mut().not_wanted += 1;
            return;
        }
        let mut r = lock(&p.results);
        let Some(eid) = r.sections.get_mut(sec).and_then(|s| s.push_carved(f)) else { return };
        let id = r.add_item(sec, eid);
        let listing = &r.sections[sec].listing;
        if let Some(e) = listing.get(eid)
            && items::wanted(e, false)
        {
            let mut item = items::found_item(id, listing, e, f.carved.camera.as_deref());
            item.volume_offset = (!vols.is_empty()).then_some(r.sections[sec].base);
            mark_unreadable(&mut item, e, r.sections[sec].base, &sh.reads);
            drop(r);
            batch.borrow_mut().push(item);
        }
    };
    for (area, (sec, source, space)) in jobs.into_iter().enumerate() {
        let t = Instant::now();
        let len = space.len();
        // Replay these small, separate areas on resume. Never concatenate
        // them to a free-space job, or persist duplicate checkpoint spots.
        if !vols.is_empty() && (matters.is_empty() || matters.contains(&kind_of_category(Category::Video))) {
            let slots = carving::recordings(&lock(&p.results).sections[sec].listing);
            for clip in carving::video_slack(&*source, &slots, || ctl.checkpoint()) {
                on_found(sec, area, &clip, false);
            }
            if ctl.stopped() {
                return Ok(true);
            }
        }
        let named = carving::NamedFiles::new(&lock(&p.results).sections[sec].listing);
        let mut rest = space.clone();
        if let Some(r) = &start.resume {
            // Files found here before the restart: look at each again where it lies.
            let spots: Vec<&foundling_api::FoundSpot> = r.spots.iter().filter(|s| s.area as usize == area).collect();
            for spot in &spots {
                carve_each(
                    &*source,
                    &resume::spot_space(spot),
                    CarveOptions::default(),
                    foundling_carve::formats::all(),
                    &mut |f| {
                        if !named.contains(f) {
                            on_found(sec, area, f, false)
                        }
                    },
                    &mut |_| {
                        batch.borrow_mut().tick();
                        ctl.checkpoint()
                    },
                );
                if ctl.stopped() {
                    log::info!("stopped while looking again at files found before the restart");
                    return Ok(true);
                }
            }
            let skip = r.done.saturating_sub(done_before).min(len);
            rest = resume::remaining(&space, skip, &spots);
            log::info!(
                "area {area}: {} files found before looked at again; {skip} of {len} bytes searched before, {} left",
                spots.len(),
                rest.len()
            );
        }
        let already = len - rest.len().min(len);
        let mut searched = 0;
        carve_each(
            &*source,
            &rest,
            CarveOptions::default(),
            foundling_carve::formats::all(),
            &mut |f| {
                if !named.contains(f) {
                    on_found(sec, area, f, true)
                }
            },
            &mut |cp| {
                // Waits while paused. After Stop, the search reports one last
                // time with everything "done": that isn't searched, and
                // mustn't go into a checkpoint.
                let flow = ctl.checkpoint();
                if flow.is_continue() {
                    searched = cp.done_bytes;
                    let done = done_before + already + cp.done_bytes;
                    meter.update(done, total);
                    ckpt.borrow_mut().tick(Phase::ContentSearch, done, total, false);
                    batch.borrow_mut().tick();
                }
                flow
            },
        );
        log::info!(
            "searched {searched} of {} bytes of section {sec} by content in {:.1} s",
            rest.len(),
            t.elapsed().as_secs_f64()
        );
        if ctl.stopped() {
            // Only what was searched for sure: the chunk under way when Stop came is searched again.
            ckpt.borrow_mut().tick(Phase::ContentSearch, done_before + already + searched, total, true);
            log::info!("stopped during the search by content; {}", stats.borrow().text());
            return Ok(true);
        }
        done_before += len;
        ckpt.borrow_mut().tick(Phase::ContentSearch, done_before, total, true);
    }
    log::info!("search by content done; {}", stats.borrow().text());
    Ok(false)
}

/// Log what a scan found: counts by origin and recoverability.
fn log_listing(what: &str, listing: &Listing, t: Instant) {
    let s = listing.stats();
    let dirs = listing.entries.iter().filter(|e| e.is_dir()).count();
    log::info!(
        "{what}: {} entries ({dirs} folders) in {:.2} s; live {:?}; deleted {:?}; orphaned {:?}; carved {:?}",
        listing.entries.len(),
        t.elapsed().as_secs_f64(),
        s.live,
        s.deleted,
        s.orphaned,
        s.carved
    );
}

/// Files found by content, by format and by how well they checked out.
#[derive(Debug, Default)]
struct CarveStats {
    by_format: std::collections::BTreeMap<&'static str, (u64, u64)>,
    by_check: std::collections::BTreeMap<String, u64>,
    not_wanted: u64,
}

impl CarveStats {
    fn add(&mut self, f: &CarvedFile) {
        let e = self.by_format.entry(f.format).or_default();
        e.0 += 1;
        e.1 += f.carved.len;
        let check = match &f.carved.check {
            foundling_carve::Check::DamagedFrom { .. } => "damaged".to_string(),
            c => format!("{c:?}"),
        };
        *self.by_check.entry(check).or_default() += 1;
    }

    fn text(&self) -> String {
        let n: u64 = self.by_format.values().map(|v| v.0).sum();
        let formats: Vec<String> = self.by_format.iter().map(|(f, (c, b))| format!("{f}: {c} ({b} bytes)")).collect();
        format!(
            "{n} files found by content, {} not of the kinds wanted; by format [{}]; by check {:?}",
            self.not_wanted,
            formats.join(", "),
            self.by_check
        )
    }
}

/// Copy the drive to `dest` and return the copy to scan, or `None` if the
/// job was stopped (the copy resumes next time).
fn copy(
    src: &SharedSource,
    drives: &[PathBuf],
    dest: &Path,
    sh: &JobShared,
    carve: bool,
) -> Result<Option<SharedSource>, Message> {
    for device in drives {
        let same = foundling_sys::same_device(device, dest);
        log::info!(
            "copying {device:?} ({} bytes) to {dest:?}; free there: {:?}; same drive check: {same:?}",
            src.len(),
            dest.parent().and_then(drives::free_space)
        );
        if let SameDevice::Yes { .. } = same {
            return Err(Message::CopyOnSameDrive);
        }
    }
    sh.events.send(Event::Phase { phase: Phase::Copying });
    let t = Instant::now();
    sh.reads.set_copying(true);
    let map = default_map_path(dest);
    let later = if carve { src.len() } else { src.len() / 4 };
    let mut meter = Meter::new(&sh.events, &sh.ctl, Phase::Copying, later);
    let report = image(&**src, dest, &map, ImageOptions::default(), &mut |ip| {
        meter.update(ip.finished + ip.bad, ip.total);
        sh.ctl.checkpoint()
    })
    .map_err(|e| {
        log::warn!("the copy failed after {:.1} s: {e} ({e:?})", t.elapsed().as_secs_f64());
        image_error(&e)
    })?;
    log::info!("copy finished in {:.1} s: {report:?}", t.elapsed().as_secs_f64());
    if report.cancelled {
        return Ok(None);
    }
    let unreadable = Message::CopyUnreadable;
    let file: SharedSource = Arc::new(FileSource::open(dest).map_err(|e| {
        log::warn!("can't open the copy {dest:?}: {}", io_detail(&e));
        unreadable.clone()
    })?);
    let text = std::fs::read_to_string(&map).map_err(|e| {
        log::warn!("can't read the copy's map {map:?}: {}", io_detail(&e));
        unreadable.clone()
    })?;
    let smap = SectorMap::parse(&text, file.len()).map_err(|e| {
        log::warn!("the copy's map {map:?} doesn't parse: {e:?}");
        unreadable
    })?;
    // The copy is addressed like the drive, so its gaps land in the same log.
    Ok(Some(Watched::wrap(Arc::new(MappedImage::new(file, smap)), sh.reads.clone(), sh.ctl.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Enter directly below the device/permission boundary. This never makes
    // a disk image a valid input to the StartSystem command.
    fn system_fixture(data: Vec<u8>, mode: SystemSearch) -> Result<(Vec<FoundItem>, Results), Message> {
        use foundling_api::{Answers, DriveId, UsedSince, WhatHappened, WhenHappened};
        let answers = Answers {
            what: WhatHappened::Deleted,
            when: WhenHappened::Today,
            used_since: UsedSince::No,
            matters: vec![FileKind::Photo],
        };
        let kind = DriveKind::InternalSsd;
        let facts = MediaFacts::default();
        let plan = plan::engine_plan(&answers, kind, &facts);
        let src: SharedSource = Arc::new(foundling_block::MemSource::new(data));
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = JobShared::new(Events::new(tx), None);
        let p = JobParams {
            start: StartScan::system(DriveId("fixture".into()), answers),
            system: Some(mode),
            caller: crate::Caller::Unrestricted,
            force: false,
            results: Arc::default(),
        };
        let ckpt = resume::Checkpointer::new(sh.events.clone(), resume::fingerprint(&*src, None));
        let batch = RefCell::new(Batch::new(&sh.events));
        let stopped = search_source(&p, &sh, &batch, SearchSource { src, kind, facts, plan, ckpt })?;
        assert!(!stopped);
        batch.borrow_mut().flush();
        let items = rx
            .try_iter()
            .filter_map(|e| match e {
                Event::Found { items } => Some(items),
                _ => None,
            })
            .flatten()
            .collect();
        let results = std::mem::take(&mut *lock(&p.results));
        Ok((items, results))
    }

    #[test]
    fn system_quick_search_distinguishes_unreadable_records_from_empty_results() {
        use foundling_testkit::exfat::ExfatImage;
        assert!(matches!(
            system_fixture(vec![0; 4 << 20], SystemSearch::Quick),
            Err(Message::SystemRecordsUnavailable)
        ));
        let disk = ExfatImage::format(16 << 20, 4096, "EMPTY").into_mbr_disk(1 << 20);
        assert!(matches!(system_fixture(disk, SystemSearch::Quick), Ok((items, _)) if items.is_empty()));
    }

    #[test]
    fn system_deep_search_keeps_content_only_photos_pdfs_and_movies() -> Result<(), Box<dyn std::error::Error>> {
        use foundling_testkit::samples::{bmff_movie, jpeg, pdf};
        let expected = [
            (FileKind::Photo, jpeg(1, 800, 600, None)),
            (FileKind::Document, pdf(2, 65536)),
            (FileKind::Video, bmff_movie(3, b"isom", 524288)),
        ];
        let mut raw = vec![0; 5 << 20];
        for (i, (_, file)) in expected.iter().enumerate() {
            let start = (i + 1) << 20;
            raw[start..start + file.len()].copy_from_slice(file);
        }
        let (items, results) = system_fixture(raw, SystemSearch::Deep).map_err(|e| e.english())?;
        for (kind, bytes) in expected {
            let item = items
                .iter()
                .find(|i| i.kind == kind && i.folder.is_none())
                .ok_or_else(|| format!("{kind:?} missing from {items:?}"))?;
            let (source, entry) = results.lookup(item.id).ok_or("missing entry")?;
            let mut actual = vec![0; entry.size as usize];
            assert!(foundling_core::read_at(&*source, &entry, 0, &mut actual).is_empty());
            assert_eq!(actual.len(), bytes.len(), "{kind:?}");
            assert!(actual == bytes, "{kind:?} bytes changed");
        }
        Ok(())
    }

    #[test]
    fn only_explicit_system_searches_accept_a_verified_running_disk() {
        let mut usage = protect::Usage::default();
        for mode in [SystemSearch::Quick, SystemSearch::Deep] {
            assert!(!source_allowed(&usage, Some(mode)));
            usage.checked = true;
            assert!(!source_allowed(&usage, Some(mode)));
            assert!(source_allowed(&usage, None));
            usage.system = true;
            assert!(!source_allowed(&usage, None));
            assert!(source_allowed(&usage, Some(mode)));
            usage = protect::Usage::default();
        }
    }

    #[test]
    fn blank_ssd_stops_early_unless_forced() {
        let blank = BlankSample { sampled: 512 * 4096, blank: 512 * 4096, unreadable: 0, space: 1 << 30 };
        let ssd = MediaFacts { supports_discard: Some(true), rotational: Some(false), ..MediaFacts::default() };
        assert!(stop_for_blank(&blank, DriveKind::InternalSsd, &ssd, false));
        assert!(!stop_for_blank(&blank, DriveKind::InternalSsd, &ssd, true));
        assert!(!stop_for_blank(&blank, DriveKind::SdCard, &ssd, false));
        assert!(!stop_for_blank(&blank, DriveKind::Image, &MediaFacts::default(), false));
        let some = BlankSample { sampled: 512 * 4096, blank: 100 * 4096, unreadable: 0, space: 1 << 30 };
        assert!(!stop_for_blank(&some, DriveKind::InternalSsd, &ssd, false));
    }

    #[test]
    fn protection_lines_are_plain() {
        let l = protect_line(&StepReport { step: Step::BlockDiscard, outcome: Outcome::Done, note: None });
        assert_eq!(l.text.to_string(), "Erasing (TRIM) blocked");
        assert_eq!(l.outcome, StepOutcome::Done);
        assert!(l.note.is_some_and(|n| n.to_string().contains("unplug")));
        let l = protect_line(&StepReport { step: Step::Unmount, outcome: Outcome::NeedsAdmin, note: None });
        assert_eq!(l.outcome, StepOutcome::NeedsAdmin);
    }
}
