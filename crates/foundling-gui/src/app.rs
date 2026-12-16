//! The controller: owns the state, the current session and the Slint models.
//!
//! It lives on the UI thread. Events arrive from a pump thread through
//! `slint::invoke_from_event_loop`, are folded into [`AppState`], and the
//! window is updated from the result. Models are kept and patched in place
//! (not replaced) so keyboard focus and scroll positions survive updates.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use foundling_api::{Command, Connection, DriveKind, Event, FileKind, ItemId, PROTOCOL_VERSION, Preview, SaveTarget};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::results::{GroupBy, QualityFilter, SortBy, ViewMode};
use crate::state::{AppState, Effect, Overlay, Screen, StandaloneRepairStage, TargetStatus};
use crate::text::render;
use crate::tr::{tr, trf, trn};
use crate::{
    AppWindow, CardData, CountRow, DestRow, DriveRow, Fact, PlanStepRow, ProtRow, ResultRow, TabRow, Theme, Ui, demo,
    eventlog, help, helplog, results, resume, runlog, settings, thumbs, update, view,
};

/// The community Discord (a redirect to the current invite).
pub const DISCORD_INVITE: Option<&str> = Some("https://amazynk.com/discord/?source=foundling");

const THUMB_SIDE: u32 = 256;
const LIGHTBOX_SIDE: u32 = 1600;
const LIGHTBOX_ZOOMS: [f32; 4] = [0.0, 1.5, 2.0, 3.0];
/// Thumbnails kept in memory (up to 256 KB each). Older ones are dropped
/// and asked for again if their card comes back into view.
const THUMBS_KEPT: usize = 600;
/// Text previews and facts kept in memory (a little over a kilobyte each).
const PREVIEWS_KEPT: usize = 4000;
/// Zoom steps for Ctrl/Cmd + and -, like a web browser's.
const ZOOMS: [f32; 9] = [0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75];
const ZOOM_NORMAL: usize = 4;
/// How long a picked answer stays in view before the next question.
const AUTO_NEXT: Duration = Duration::from_millis(550);

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<Controller>>> = const { RefCell::new(None) };
    static SHIFT_HELD: Cell<bool> = const { Cell::new(false) };
}

fn with_controller(f: impl FnOnce(&Rc<Controller>)) {
    let c = CONTROLLER.with(|c| c.borrow().clone());
    if let Some(c) = c {
        f(&c);
    }
}

/// Copy `new` into `m`, touching only rows that changed.
fn sync<T: Clone + PartialEq + 'static>(m: &VecModel<T>, new: Vec<T>) {
    let n = m.row_count();
    for (i, v) in new.iter().enumerate() {
        if i < n {
            if m.row_data(i).as_ref() != Some(v) {
                m.set_row_data(i, v.clone());
            }
        } else {
            m.push(v.clone());
        }
    }
    for i in (new.len()..n).rev() {
        m.remove(i);
    }
}

#[derive(Default)]
struct Models {
    matters: Rc<VecModel<bool>>,
    drives: Rc<VecModel<DriveRow>>,
    advice: Rc<VecModel<SharedString>>,
    health_details: Rc<VecModel<SharedString>>,
    steps: Rc<VecModel<PlanStepRow>>,
    protect_more: Rc<VecModel<SharedString>>,
    prot: Rc<VecModel<ProtRow>>,
    counts: Rc<VecModel<CountRow>>,
    strip: Rc<VecModel<CardData>>,
    tabs: Rc<VecModel<TabRow>>,
    rows: Rc<VecModel<ResultRow>>,
    facts: Rc<VecModel<Fact>>,
    dests: Rc<VecModel<DestRow>>,
    phone_steps: Rc<VecModel<SharedString>>,
    repair_notes: Rc<VecModel<SharedString>>,
    standalone_repair_notes: Rc<VecModel<SharedString>>,
}

type WindowGeom = (u32, u32, Option<i32>, Option<i32>);

pub struct Controller {
    ui: slint::Weak<AppWindow>,
    state: RefCell<AppState>,
    commands: RefCell<Option<Sender<Command>>>,
    generation: Cell<u64>,
    demo: bool,
    models: Models,
    /// For each row of the grid that holds cards: its card model.
    row_cards: RefCell<Vec<Option<Rc<VecModel<CardData>>>>>,
    /// Where each item sits in the grid: (row, column).
    card_pos: RefCell<HashMap<ItemId, (usize, usize)>>,
    rows_stale: Cell<bool>,
    cols: Cell<usize>,
    thumbs: RefCell<HashMap<ItemId, Image>>,
    /// Oldest first, for dropping thumbnails past [`THUMBS_KEPT`].
    thumb_order: RefCell<VecDeque<ItemId>>,
    /// Index into [`ZOOMS`].
    zoom: Cell<usize>,
    requested: RefCell<HashSet<ItemId>>,
    /// Text and facts for files (documents, videos), oldest first in `preview_order`.
    previews: RefCell<HashMap<ItemId, Preview>>,
    preview_order: RefCell<VecDeque<ItemId>>,
    toast_timer: slint::Timer,
    /// Moves to the next question shortly after a click on an answer.
    next_timer: slint::Timer,
    closing: Cell<bool>,
    awake: RefCell<Option<foundling_sys::awake::KeepAwake>>,
    sound_on: Cell<bool>,
    theme_pref: Cell<settings::ThemePref>,
    contrast_pref: Cell<settings::ContrastPref>,
    lang_pref: RefCell<Option<String>>,
    lightbox_img: RefCell<Option<(ItemId, Image)>>,
    lightbox_pending: Cell<Option<ItemId>>,
    last_taskbar: Cell<Option<(bool, u8)>>,
    last_title: RefCell<String>,
    location_request: Cell<u64>,
    elevating: Cell<bool>,
    repair_gen: Cell<u64>,
    last_normal_geom: Cell<Option<WindowGeom>>,
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controller").field("demo", &self.demo).finish_non_exhaustive()
    }
}

impl Controller {
    pub fn install(app: &AppWindow, demo: bool, open_image: Option<PathBuf>) -> Rc<Controller> {
        let mut initial_state = AppState::new();
        initial_state.view_mode = settings::load_view_mode();
        let c = Rc::new(Controller {
            ui: app.as_weak(),
            state: RefCell::new(initial_state),
            commands: RefCell::new(None),
            generation: Cell::new(0),
            demo,
            models: Models::default(),
            row_cards: RefCell::new(vec![]),
            card_pos: RefCell::new(HashMap::new()),
            rows_stale: Cell::new(true),
            cols: Cell::new(4),
            thumbs: RefCell::new(HashMap::new()),
            thumb_order: RefCell::new(VecDeque::new()),
            zoom: Cell::new(ZOOM_NORMAL),
            requested: RefCell::new(HashSet::new()),
            previews: RefCell::new(HashMap::new()),
            preview_order: RefCell::new(VecDeque::new()),
            toast_timer: slint::Timer::default(),
            next_timer: slint::Timer::default(),
            closing: Cell::new(false),
            awake: RefCell::new(None),
            sound_on: Cell::new(settings::load_sound_enabled()),
            theme_pref: Cell::new(settings::load_theme()),
            contrast_pref: Cell::new(settings::load_contrast()),
            lang_pref: RefCell::new(settings::load_language()),
            lightbox_img: RefCell::new(None),
            lightbox_pending: Cell::new(None),
            last_taskbar: Cell::new(None),
            last_title: RefCell::new(String::from("Foundling")),
            location_request: Cell::new(0),
            elevating: Cell::new(false),
            repair_gen: Cell::new(0),
            last_normal_geom: Cell::new(None),
        });
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(c.clone()));

        let ui = app.global::<Ui<'_>>();
        let m = &c.models;
        ui.set_matters(ModelRc::from(m.matters.clone()));
        ui.set_drives(ModelRc::from(m.drives.clone()));
        ui.set_plan_advice(ModelRc::from(m.advice.clone()));
        ui.set_plan_health_details(ModelRc::from(m.health_details.clone()));
        ui.set_plan_steps(ModelRc::from(m.steps.clone()));
        ui.set_protect_more(ModelRc::from(m.protect_more.clone()));
        ui.set_s_prot(ModelRc::from(m.prot.clone()));
        ui.set_s_counts(ModelRc::from(m.counts.clone()));
        ui.set_s_strip(ModelRc::from(m.strip.clone()));
        ui.set_r_tabs(ModelRc::from(m.tabs.clone()));
        ui.set_r_rows(ModelRc::from(m.rows.clone()));
        ui.set_p_facts(ModelRc::from(m.facts.clone()));
        ui.set_v_dests(ModelRc::from(m.dests.clone()));
        ui.set_phone_steps(ModelRc::from(m.phone_steps.clone()));
        ui.set_rp_notes(ModelRc::from(m.repair_notes.clone()));
        ui.set_rf_notes(ModelRc::from(m.standalone_repair_notes.clone()));
        ui.set_has_discord(DISCORD_INVITE.is_some());
        ui.set_dozed_offered(crate::zynk::website("visit-dozed").is_some());
        ui.set_is_macos(cfg!(target_os = "macos"));
        // The offscreen backend would draw a second, synthetic menu inside the captured window.
        ui.set_native_menu(cfg!(all(target_os = "macos", not(test))));
        ui.set_is_windows(cfg!(windows));
        ui.set_sound_on(c.sound_on.get());

        let drop_weak = app.as_weak();
        app.window().on_winit_window_event(move |_, event| {
            match event {
                winit::event::WindowEvent::Focused(false) => {
                    SHIFT_HELD.with(|s| s.set(false));
                }
                winit::event::WindowEvent::ModifiersChanged(mods) => {
                    SHIFT_HELD.with(|s| s.set(mods.state().shift_key()));
                }
                winit::event::WindowEvent::Resized(_) | winit::event::WindowEvent::Moved(_) => {
                    with_controller(|c| c.record_normal_geometry());
                }
                winit::event::WindowEvent::HoveredFile(path) => {
                    let is_video = is_video_ext(path);
                    let allow = CONTROLLER
                        .with(|slot| slot.borrow().as_ref().is_none_or(|c| c.can_drop(is_video, path.is_file())));
                    if allow && let Some(app) = drop_weak.upgrade() {
                        app.global::<Ui<'_>>().set_drop_hover(true);
                    }
                }
                winit::event::WindowEvent::HoveredFileCancelled => {
                    if let Some(app) = drop_weak.upgrade() {
                        app.global::<Ui<'_>>().set_drop_hover(false);
                    }
                }
                winit::event::WindowEvent::DroppedFile(path) => {
                    if let Some(app) = drop_weak.upgrade() {
                        app.global::<Ui<'_>>().set_drop_hover(false);
                    }
                    let path = path.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        with_controller(|c| c.handle_dropped_file(path));
                    });
                }
                _ => {}
            }
            EventResult::Propagate
        });

        ui.on_act(|name, arg| with_controller(|c| c.act(name.as_str(), arg)));
        ui.on_request_thumb(|id| with_controller(|c| c.request_thumb(ItemId(id as u32))));
        ui.on_reveal_y(view::reveal_y);
        ui.on_search_changed(|q| with_controller(|c| c.set_query(q.to_string())));
        ui.on_cols_changed(|n| {
            with_controller(|c| {
                let n = n.max(1) as usize;
                if c.cols.replace(n) != n {
                    c.rows_stale.set(true);
                    c.render_rows();
                }
            })
        });
        app.window().on_close_requested(|| {
            let confirm = CONTROLLER.with(|c| {
                let Some(c) = c.borrow().clone() else { return false };
                if c.closing.get() {
                    return false;
                }
                if c.state.borrow_mut().request_close_confirm() {
                    c.render();
                    true
                } else {
                    c.shutdown();
                    false
                }
            });
            if confirm { slint::CloseRequestResponse::KeepWindowShown } else { slint::CloseRequestResponse::HideWindow }
        });

        crate::unlock::install(app, |cmd| with_controller(|c| c.send(cmd)));
        // Only reads a small settings file now; any network check starts
        // later, on its own thread.
        update::start(app, demo);

        let conn = if demo { demo::connect(false) } else { foundling_session::in_process() };
        c.attach(conn);
        if let Some(path) = open_image {
            log::info!("opening disk image from command line: {}", path.display());
            c.state.borrow_mut().opening_image();
            c.send(Command::OpenImage { path });
        }
        // A search that didn't finish last time (the demo makes one up when asked).
        let offer = if demo { demo::unfinished() } else { resume::load() };
        if let Some(r) = offer {
            log::info!(
                "an unfinished search from {} on {:?} ({}): {} of {} bytes searched by content, {} files found by \
                 content",
                r.day,
                r.drive.0,
                r.drive_name,
                r.done,
                r.total,
                r.spots.len()
            );
            c.state.borrow_mut().offer_resume(r);
        }
        c.render();
        c
    }

    /// Ends the session (it undoes drive protection on the way out).
    pub fn shutdown(&self) {
        if self.closing.replace(true) {
            return;
        }
        self.save_geometry();
        if !self.demo {
            foundling_sys::taskbar::clear_blocking(crate::APP_ID);
        }
        self.awake.borrow_mut().take();
        if let Some(tx) = self.commands.borrow_mut().take() {
            let s = self.state.borrow();
            if s.save.saving {
                let _ = tx.send(Command::CancelSave);
            }
            if s.repair_working() || s.standalone_repair_working() {
                let _ = tx.send(Command::CancelRepair);
            }
            drop(s);
            let _ = tx.send(Command::Shutdown);
        }
    }

    fn record_normal_geometry(&self) {
        if self.demo || std::env::var_os("FOUNDLING_WINDOW").is_some() || std::env::var_os("FOUNDLING_TOUR").is_some() {
            return;
        }
        let Some(app) = self.ui.upgrade() else { return };
        let w = app.window();
        if w.is_maximized() || w.with_winit_window(|ww| ww.is_minimized() == Some(true)).unwrap_or(false) {
            return;
        }
        let size = w.size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let zoom = ZOOMS[self.zoom.get()];
        let system = if zoom > 0.0 { w.scale_factor() / zoom } else { w.scale_factor() };
        let logical = size.to_logical(system.max(0.5));
        let pos = w.with_winit_window(|ww| ww.outer_position().ok()).flatten();
        self.last_normal_geom.set(Some((
            logical.width.round().max(1.0) as u32,
            logical.height.round().max(1.0) as u32,
            pos.map(|p| p.x),
            pos.map(|p| p.y),
        )));
    }

    fn save_geometry(&self) {
        if self.demo || std::env::var_os("FOUNDLING_WINDOW").is_some() || std::env::var_os("FOUNDLING_TOUR").is_some() {
            return;
        }
        let Some(app) = self.ui.upgrade() else { return };
        let w = app.window();
        if w.with_winit_window(|ww| ww.is_minimized() == Some(true)).unwrap_or(false) {
            return;
        }
        let size = w.size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let maximized = w.is_maximized();
        let (width, height, x, y) = if maximized {
            if let Some(prev) = self.last_normal_geom.get() {
                prev
            } else {
                let zoom = ZOOMS[self.zoom.get()];
                let system = if zoom > 0.0 { w.scale_factor() / zoom } else { w.scale_factor() };
                let logical = size.to_logical(system.max(0.5));
                let pos = w.with_winit_window(|ww| ww.outer_position().ok()).flatten();
                (
                    logical.width.round().max(1.0) as u32,
                    logical.height.round().max(1.0) as u32,
                    pos.map(|p| p.x),
                    pos.map(|p| p.y),
                )
            }
        } else {
            let zoom = ZOOMS[self.zoom.get()];
            let system = if zoom > 0.0 { w.scale_factor() / zoom } else { w.scale_factor() };
            let logical = size.to_logical(system.max(0.5));
            let pos = w.with_winit_window(|ww| ww.outer_position().ok()).flatten();
            (
                logical.width.round().max(1.0) as u32,
                logical.height.round().max(1.0) as u32,
                pos.map(|p| p.x),
                pos.map(|p| p.y),
            )
        };
        settings::save_window_geometry(settings::WindowGeometry { width, height, x, y, maximized });
    }

    fn can_drop(&self, is_video: bool, is_file: bool) -> bool {
        let locked = self.ui.upgrade().is_some_and(|a| a.global::<crate::Unlock<'_>>().get_open());
        let s = self.state.borrow();
        if s.overlay == Some(Overlay::RepairFile) {
            return !s.standalone_repair_working() && is_file && is_video;
        }
        if locked
            || s.overlay.is_some()
            || s.opening_image
            || s.save.saving
            || s.save.ejecting
            || s.running()
            || matches!(s.screen, Screen::Plan | Screen::Results | Screen::Save | Screen::Done)
        {
            return false;
        }
        true
    }

    fn handle_dropped_file(&self, path: PathBuf) {
        let is_video = is_video_ext(&path);
        let locked = self.ui.upgrade().is_some_and(|a| a.global::<crate::Unlock<'_>>().get_open());
        let mut s = self.state.borrow_mut();
        if s.overlay == Some(Overlay::RepairFile) && !s.standalone_repair_working() && path.is_file() && is_video {
            let replace_ref = s.standalone_repair.as_ref().is_some_and(|r| r.broken.is_some() && r.reference.is_none());
            if replace_ref {
                s.set_standalone_reference(path);
            } else {
                s.set_standalone_broken(path);
            }
            drop(s);
            self.render();
            return;
        }
        let busy = locked
            || s.overlay.is_some()
            || s.opening_image
            || s.save.saving
            || s.save.ejecting
            || (s.screen == Screen::Search && s.search.finished.is_none())
            || matches!(s.screen, Screen::Plan | Screen::Results | Screen::Save | Screen::Done);
        if busy {
            drop(s);
            self.toast(tr("Finish or stop the current step before opening something else.").into());
            return;
        }
        if path.is_dir() {
            log::info!("opening dropped folder or bundle: {}", path.display());
            s.opening_image();
            drop(s);
            self.render();
            self.send(Command::OpenImage { path });
        } else if path.is_file() && is_video {
            log::info!("opening dropped video file for repair: {}", path.display());
            let fx = s.open_standalone_repair(Some(path));
            drop(s);
            self.run(fx);
        } else if path.is_file() {
            log::info!("opening dropped disk image: {}", path.display());
            s.opening_image();
            drop(s);
            self.render();
            self.send(Command::OpenImage { path });
        } else {
            drop(s);
            self.toast(tr("Drop a disk image, NAS folder, or video file.").into());
        }
    }

    fn sync_awake(&self, s: &AppState) {
        let reason = if self.demo || self.closing.get() {
            None
        } else if s.save.saving {
            Some("Saving recovered files")
        } else if s.repair_working() || s.standalone_repair_working() {
            Some("Repairing a video")
        } else if s.running() {
            Some("Searching a drive for lost files")
        } else {
            None
        };
        let mut guard = self.awake.borrow_mut();
        match reason {
            Some(why) if guard.is_none() => {
                *guard = foundling_sys::awake::KeepAwake::hold(why);
                if guard.as_ref().is_some_and(foundling_sys::awake::KeepAwake::is_active) {
                    log::debug!("sleep inhibition active: {why}");
                }
            }
            None if guard.is_some() => {
                guard.take();
                log::debug!("sleep inhibition released");
            }
            _ => {}
        }
    }

    fn sync_progress_chrome(&self, app: &AppWindow, ui: &Ui<'_>, s: &AppState) {
        let active = if self.closing.get() { None } else { s.active_progress() };
        let title = match active {
            Some((frac, _)) => {
                trf("{percent} — Foundling", &[("percent", &crate::view::percent((frac * 100.0).round()))])
            }
            None => String::from("Foundling"),
        };
        if *self.last_title.borrow() != title {
            *self.last_title.borrow_mut() = title.clone();
            ui.set_window_title(title.into());
        }

        if self.demo {
            let _ = app;
            return;
        }
        match active {
            None => {
                if self.last_taskbar.replace(None).is_some() {
                    foundling_sys::taskbar::set_progress(crate::APP_ID, foundling_sys::taskbar::Progress::None);
                }
            }
            Some((frac, paused)) => {
                let pct = (frac * 100.0).round().clamp(0.0, 100.0) as u8;
                let changed = match self.last_taskbar.get() {
                    None => true,
                    Some((prev_paused, prev_pct)) => prev_paused != paused || prev_pct.abs_diff(pct) >= 2,
                };
                if changed {
                    self.last_taskbar.set(Some((paused, pct)));
                    let prog = if paused {
                        foundling_sys::taskbar::Progress::Paused(frac)
                    } else {
                        foundling_sys::taskbar::Progress::Active(frac)
                    };
                    foundling_sys::taskbar::set_progress(crate::APP_ID, prog);
                }
            }
        }
    }

    /// Click something, as the tour does.
    pub fn tour_act(self: &Rc<Self>, name: &str, arg: i32) {
        self.act(name, arg);
    }

    pub fn check(&self, pred: fn(&AppState) -> bool) -> bool {
        pred(&self.state.borrow())
    }

    // ------------------------------------------------------------ session

    fn attach(&self, conn: Connection) {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let Connection { commands, events, privileged } = conn;
        if let Some(old) = self.commands.replace(Some(commands)) {
            let _ = old.send(Command::Shutdown);
        }
        self.state.borrow_mut().privileged = privileged;
        log::info!("talking to session #{generation} (privileged {privileged}, demo {})", self.demo);
        // Thumbnails belong to a session's job; a new session starts afresh.
        self.requested.borrow_mut().clear();
        spawn_pump(generation, events);
        self.send(Command::Hello { version: PROTOCOL_VERSION });
        self.send(Command::ListDrives);
    }

    fn send(&self, c: Command) {
        if let Some(line) = eventlog::command_line(&c) {
            log::info!(target: "foundling_gui::commands", "{line}");
        }
        let ok = self.commands.borrow().as_ref().is_some_and(|tx| tx.send(c).is_ok());
        if !ok && !self.closing.get() {
            log::warn!("couldn't send that: the session's end of the connection is gone");
            self.lost_contact();
        }
    }

    fn lost_contact(&self) {
        log::error!("lost contact with the session");
        let mut s = self.state.borrow_mut();
        let msg = foundling_api::Message::LostContact;
        if s.screen == Screen::Search && s.search.finished.is_none() {
            s.search.error = Some(msg);
        } else {
            s.error = Some(msg);
        }
    }

    fn on_events(&self, generation: u64, events: Vec<Event>) {
        if generation != self.generation.get() {
            return;
        }
        let mut effects = vec![];
        let mut thumbs_changed = false;
        for e in events {
            if let Event::Thumbnail(t) = e {
                let id = t.item;
                let (w, h, len) = (t.width, t.height, t.rgba.len());
                let hi_res = w.max(h) > THUMB_SIDE;
                let waiting_lb = self.lightbox_pending.get() == Some(id);
                if let Some(img) = thumbs::to_image(t) {
                    if waiting_lb || (hi_res && self.state.borrow().lightbox == Some(id)) {
                        if self.state.borrow().lightbox == Some(id) {
                            *self.lightbox_img.borrow_mut() = Some((id, img.clone()));
                        }
                        if waiting_lb {
                            self.lightbox_pending.set(None);
                        }
                    }
                    if !hi_res {
                        self.keep_thumb(id, img.clone());
                        self.patch_thumb(id, &img);
                        thumbs_changed = true;
                    }
                } else {
                    if waiting_lb {
                        self.lightbox_pending.set(None);
                    }
                    log::warn!("thumbnail for item {} is unusable: {w}x{h} with {len} bytes of pixels", id.0);
                }
                continue;
            }
            if let Event::Preview(p) = e {
                let id = p.item;
                let has_pic = p.picture.is_some();
                self.keep_preview(p);
                self.patch_card(id);
                if !has_pic && self.state.borrow().lightbox == Some(id) && self.lightbox_pending.get() == Some(id) {
                    self.lightbox_pending.set(None);
                }
                continue;
            }
            if let Some(app) = self.ui.upgrade()
                && let Some(line) = crate::unlock::on_event(&app, &e)
            {
                self.state.borrow_mut().search.log.push(line);
            }
            let fx = self.state.borrow_mut().apply(e);
            effects.extend(fx);
        }
        let _ = thumbs_changed;
        self.run(effects);
    }

    fn on_disconnected(&self, generation: u64) {
        if generation == self.generation.get() && !self.closing.get() {
            self.lost_contact();
            self.render();
        }
    }

    // ------------------------------------------------------------ actions

    fn act(self: &Rc<Self>, name: &str, arg: i32) {
        log::debug!("clicked {name} {arg}");
        if name == "zoom" {
            self.zoom(arg);
            return;
        }
        if let Some(url) = crate::zynk::website(name) {
            let overlay = self.state.borrow().overlay;
            if overlay == Some(Overlay::Apps) || (name == "visit-zynk" && overlay == Some(Overlay::Zynk)) {
                open_external(url);
            }
            return;
        }
        if matches!(name, "zynk-send" | "zynk-share") {
            self.pick_copies(if name == "zynk-send" { crate::zynk::Mode::Send } else { crate::zynk::Mode::Link });
            return;
        }
        if let Some(app) = self.ui.upgrade() {
            match name {
                // The log as it is now, once, rather than on every update.
                "help" => helplog::fill(&app),
                "open-update" => {
                    update::open(&app);
                    return;
                }
                "hide-update" => {
                    update::hide(&app);
                    return;
                }
                "update-check" => {
                    update::set_wanted(&app, arg != 0);
                    return;
                }
                "save-log" if !runlog::get().memory_only() => {
                    helplog::save(self.ui.clone(), |t| with_controller(|c| c.toast(t)));
                    return;
                }
                _ => {
                    if let Some(toast) = helplog::act(&app, name) {
                        if let Some(t) = toast {
                            self.toast(t);
                        }
                        return;
                    }
                }
            }
        }
        let a = arg.max(0) as usize;
        let mut fx = vec![];
        {
            let mut s = self.state.borrow_mut();
            match name {
                "what" => s.choose_what(a),
                "when" => s.choose_when(a),
                "used" => s.choose_used_since(a),
                "cancel-save" => fx = s.cancel_save(),
                "matters" => s.toggle_matter(a),
                "to-drive" => fx = s.continue_to_drive(),
                "next-question" => {
                    self.next_timer.stop();
                    fx = s.next_question();
                }
                "prev-question" => {
                    self.next_timer.stop();
                    s.previous_question();
                }
                // A click (not a key) on an answer: move on in a moment, so
                // the choice is seen to register first.
                "auto-next" => {
                    let from = s.question;
                    self.next_timer.start(slint::TimerMode::SingleShot, AUTO_NEXT, move || {
                        with_controller(|c| {
                            let fx = c.state.borrow_mut().auto_next(from);
                            c.run(fx);
                        })
                    });
                }
                "choose-location" => {
                    drop(s);
                    self.locate(a, None);
                    return;
                }
                "choose-folder" => {
                    drop(s);
                    if self.demo {
                        self.locate(0, None);
                    } else {
                        self.pick_folder(
                            tr("Where were the files?"),
                            |app| app.global::<Ui<'_>>().set_folder_typing(true),
                            |c, path| c.locate(4, Some(path)),
                        );
                    }
                    return;
                }
                "typed-folder" => {
                    drop(s);
                    if let Some(app) = self.ui.upgrade() {
                        let path = app.global::<Ui<'_>>().get_folder_path();
                        self.locate(4, Some(PathBuf::from(path.trim())));
                    }
                    return;
                }
                "open-trash" => {
                    if !self.demo {
                        if cfg!(target_os = "macos") {
                            std::thread::spawn(|| {
                                let _ = foundling_sys::command("osascript")
                                    .args(["-e", r#"tell application "Finder" to open trash"#])
                                    .status();
                            });
                        } else {
                            open_external(if cfg!(windows) { "shell:RecycleBinFolder" } else { "trash:///" });
                        }
                    }
                }
                "live-confirm" if s.live_plan() => s.live_confirmed = !s.live_confirmed,
                "show-all-folders" => fx = s.show_all_folders(),
                "return-to-folder" => fx = s.return_to_folder(),
                "back-to-results" => {
                    s.deep = false;
                    if s.search.error.is_some() {
                        s.screen = Screen::Search;
                    } else {
                        fx = s.see_results();
                    }
                }
                "search-deeper" if s.can_search_deeper() => {
                    s.deep = true;
                    fx = s.continue_to_plan();
                }
                "pick-drive" => s.pick_drive(a),
                "to-plan" => fx = s.continue_to_plan(),
                "goto" => {
                    let screen = match a {
                        0 => Screen::Happened,
                        1 => Screen::Drive,
                        _ => Screen::Plan,
                    };
                    fx = s.goto(screen);
                }
                "copy-first" => s.copy_first = !s.copy_first,
                "choose-copy-folder" => {
                    drop(s);
                    self.choose_copy_folder();
                    return;
                }
                "choose-typed-copy-folder" => {
                    drop(s);
                    let typed = self.ui.upgrade().map(|a| a.global::<Ui<'_>>().get_copy_typed().trim().to_string());
                    if let Some(path) = typed.filter(|p| !p.is_empty()) {
                        self.apply_custom_copy_target(PathBuf::from(path));
                    }
                    return;
                }
                "start" => {
                    drop(s);
                    self.start();
                    return;
                }
                "search-unprotected" if !s.live_plan() => {
                    let privileged = s.privileged;
                    fx = s.begin_search(privileged);
                    self.reset_thumbs();
                }
                "close-overlay" => {
                    if s.overlay == Some(Overlay::Lightbox) {
                        *self.lightbox_img.borrow_mut() = None;
                        self.lightbox_pending.set(None);
                    }
                    if matches!(s.overlay, Some(Overlay::Repair | Overlay::RepairFile)) {
                        self.repair_gen.set(self.repair_gen.get().wrapping_add(1));
                        self.clear_typed_inputs();
                    }
                    s.close_overlay();
                }
                "confirm-close" => {
                    drop(s);
                    self.shutdown();
                    if let Some(app) = self.ui.upgrade() {
                        let _ = app.hide();
                    }
                    return;
                }
                "repair-open" => {
                    self.repair_gen.set(self.repair_gen.get().wrapping_add(1));
                    self.clear_typed_inputs();
                    fx = s.open_repair(ItemId(a as u32));
                }
                "repair-all-open" => {
                    self.repair_gen.set(self.repair_gen.get().wrapping_add(1));
                    self.clear_typed_inputs();
                    fx = s.open_repair_all();
                }
                "repair-choose" => {
                    drop(s);
                    self.pick_reference();
                    return;
                }
                "repair-typed" => {
                    let typed = self.ui.upgrade().map(|a| a.global::<Ui<'_>>().get_rp_typed().trim().to_string());
                    if let Some(path) = typed.filter(|p| !p.is_empty()) {
                        s.choosing_reference();
                        fx = s.reference_chosen(path.into());
                    }
                }
                "repair-stop" => fx = s.stop_repair(),
                "repair-again" => s.repair_again(),
                "repair-open-folder" => match s.repair.as_ref().map(|r| &r.stage) {
                    Some(crate::state::RepairStage::Done(r)) => {
                        if self.demo {
                            fx.push(Effect::Toast(tr("In the demo there is no real folder to open.").into()));
                        } else {
                            helplog::reveal_external(&r.file);
                        }
                    }
                    Some(crate::state::RepairStage::BatchDone(sum)) => {
                        if self.demo {
                            fx.push(Effect::Toast(tr("In the demo there is no real folder to open.").into()));
                        } else if let Some(file) = &sum.last_file {
                            helplog::reveal_external(file);
                        } else if let Some(folder) = &sum.folder {
                            open_external(&folder.display().to_string());
                        }
                    }
                    _ => {}
                },
                "carry-on" => fx = s.carry_on(),
                "start-fresh" => fx = s.start_fresh(),
                "on-phone" => s.said_phone(),
                "open-image" => {
                    drop(s);
                    self.pick_image();
                    return;
                }
                "open-image-folder" => {
                    drop(s);
                    self.pick_image_folder();
                    return;
                }
                "open-typed-image" => {
                    let typed = self.ui.upgrade().map(|a| a.global::<Ui<'_>>().get_image_path().trim().to_string());
                    if let Some(path) = typed.filter(|p| !p.is_empty()) {
                        s.opening_image();
                        fx.push(Effect::Send(Command::OpenImage { path: path.into() }));
                    }
                }
                "image-only-start" => fx = s.start_image_only_mode(),
                "image-only-exit" => s.exit_image_only_mode(),
                "toggle-include-live" => s.set_include_live(arg != 0),
                "toggle-include-overwritten" => s.set_include_overwritten(arg != 0),
                "unprotect" => {
                    drop(s);
                    self.unprotect();
                    return;
                }
                "repair-file-open" => {
                    self.repair_gen.set(self.repair_gen.get().wrapping_add(1));
                    self.clear_typed_inputs();
                    fx = s.open_standalone_repair(None);
                }
                "repair-file-pick-broken" => {
                    drop(s);
                    self.pick_standalone_broken();
                    return;
                }
                "repair-file-pick-reference" => {
                    drop(s);
                    self.pick_standalone_reference();
                    return;
                }
                "repair-file-pick-target" => {
                    drop(s);
                    self.pick_standalone_target();
                    return;
                }
                "repair-file-apply-typed" => {
                    if let Some(app) = self.ui.upgrade() {
                        let ui = app.global::<Ui<'_>>();
                        let broken = ui.get_rf_typed_broken().trim().to_string();
                        let reference = ui.get_rf_typed_reference().trim().to_string();
                        let target = ui.get_rf_typed_target().trim().to_string();
                        if !broken.is_empty() {
                            s.set_standalone_broken(broken.into());
                        }
                        if !reference.is_empty() {
                            s.set_standalone_reference(reference.into());
                        }
                        if !target.is_empty() {
                            s.set_standalone_target(target.into());
                        }
                        ui.set_rf_typing(false);
                    }
                }
                "repair-file-start" => fx = s.start_standalone_repair(),
                "repair-file-stop" => fx = s.stop_standalone_repair(),
                "repair-file-again" => s.reset_standalone_repair(),
                "repair-file-open-folder" => {
                    if let Some(r) = &s.standalone_repair
                        && let StandaloneRepairStage::Done(res) = &r.stage
                    {
                        if self.demo {
                            fx.push(Effect::Toast(tr("In the demo there is no real folder to open.").into()));
                        } else {
                            helplog::reveal_external(&res.file);
                        }
                    }
                }
                "community" | "help" | "about" | "apps" => {
                    let locked = self.ui.upgrade().is_some_and(|a| a.global::<crate::Unlock<'_>>().get_open());
                    if !locked
                        && matches!(
                            s.overlay,
                            None | Some(Overlay::Help | Overlay::About | Overlay::Community | Overlay::Apps)
                        )
                    {
                        s.overlay = Some(match name {
                            "community" => Overlay::Community,
                            "help" => Overlay::Help,
                            "apps" => Overlay::Apps,
                            _ => Overlay::About,
                        });
                    }
                }
                "zynk" => {
                    if s.overlay.is_none()
                        && !s.save.ejecting
                        && s.share_folder().is_some()
                        && let Some(app) = self.ui.upgrade()
                        && !app.global::<Ui<'_>>().get_zynk_busy()
                    {
                        app.global::<Ui<'_>>().set_zynk_note(SharedString::new());
                        s.overlay = Some(Overlay::Zynk);
                    }
                }
                "sound-toggle" => {
                    let on = a != 0;
                    self.sound_on.set(on);
                    settings::save_sound_enabled(on);
                    if let Some(app) = self.ui.upgrade() {
                        app.global::<Ui<'_>>().set_sound_on(on);
                    }
                }
                "set-theme" => {
                    let pref = settings::ThemePref::from_index(arg);
                    self.theme_pref.set(pref);
                    settings::save_theme(pref);
                    if let Some(app) = self.ui.upgrade() {
                        app.global::<Theme<'_>>().set_force(pref.index());
                    }
                }
                "set-contrast" => {
                    let pref = settings::ContrastPref::from_index(arg);
                    self.contrast_pref.set(pref);
                    settings::save_contrast(pref);
                    let high = match pref {
                        settings::ContrastPref::Standard => false,
                        settings::ContrastPref::High => true,
                        settings::ContrastPref::System => foundling_sys::a11y::preferences().high_contrast,
                    };
                    if let Some(app) = self.ui.upgrade() {
                        app.global::<Theme<'_>>().set_high_contrast(high);
                    }
                }
                "set-lang" => {
                    let code: Option<&str> = match arg {
                        1 => Some("en"),
                        2 => Some("de"),
                        3 => Some("es"),
                        4 => Some("fr"),
                        5 => Some("nl"),
                        _ => None,
                    };
                    *self.lang_pref.borrow_mut() = code.map(String::from);
                    settings::save_language(code);
                    let active = crate::tr::set_language(code);
                    if let Err(e) = slint::select_bundled_translation(if active == "en" { "" } else { active }) {
                        log::warn!("couldn't switch window translations to {active}: {e}");
                    }
                    self.rows_stale.set(true);
                }
                "copied" => fx.push(Effect::Toast(tr("Copied. Paste it into the community chat.").into())),
                "open-discord" if matches!(s.overlay, None | Some(Overlay::Community)) => {
                    if let Some(url) = DISCORD_INVITE {
                        open_external(url);
                    }
                    s.overlay = None;
                }
                "dismiss-error" => s.error = None,
                "open-privacy-settings" => {
                    if self.demo {
                        fx.push(Effect::Toast(tr("In the demo, system settings aren't opened.").into()));
                    } else {
                        open_external("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles");
                    }
                }
                "error-action" => {
                    if self.demo {
                        fx.push(Effect::Toast(tr("In the demo, system settings aren't opened.").into()));
                    } else if cfg!(target_os = "macos") {
                        open_external("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles");
                    } else if cfg!(windows) {
                        open_external("windowsdefender://ransomwareprotection");
                    }
                }
                "pause" => fx = s.toggle_pause(),
                "ask-stop" => s.ask_stop(true),
                "keep" => s.ask_stop(false),
                "stop-now" => fx = s.stop_now(),
                "see-results" => fx = s.see_results(),
                "stop-copy" => {
                    fx = s.stop_and_copy();
                    self.reset_thumbs();
                }
                "keep-going" => s.keep_going(),
                "anyway" => fx = s.search_anyway(),
                "start-over" => {
                    self.clear_typed_inputs();
                    fx = s.start_over();
                    self.reset_thumbs();
                }
                "tab" => fx = s.set_tab(a),
                "group-by" => {
                    let g = match a {
                        0 => GroupBy::Folder,
                        1 => GroupBy::Date,
                        _ => GroupBy::All,
                    };
                    fx = s.set_group_by(g);
                }
                "quality" => {
                    let q = match a {
                        1 => QualityFilter::Complete,
                        2 => QualityFilter::Earlier,
                        3 => QualityFilter::Repairable,
                        _ => QualityFilter::All,
                    };
                    fx = s.set_quality(q);
                }
                "sort-by" => {
                    let by = match a {
                        1 => SortBy::DateOldest,
                        2 => SortBy::SizeLargest,
                        3 => SortBy::NameAsc,
                        _ => SortBy::DateNewest,
                    };
                    fx = s.set_sort_by(by);
                }
                "view-mode" => {
                    let mode = if a == 1 { ViewMode::List } else { ViewMode::Grid };
                    settings::save_view_mode(mode);
                    fx = s.set_view_mode(mode);
                }
                "collapse-group" => fx = s.toggle_group_collapsed(a),
                "reset-filter" => fx = s.reset_results_filter(),
                "hide-tiny" => {
                    let h = !s.hide_tiny;
                    fx = s.set_hide_tiny(h);
                }
                "toggle" => {
                    if SHIFT_HELD.with(Cell::get) {
                        fx = s.select_range(ItemId(a as u32));
                    } else {
                        fx = s.toggle_item(ItemId(a as u32));
                    }
                }
                "toggle-single" => fx = s.toggle_item(ItemId(a as u32)),
                "toggle-group" => fx = s.toggle_group(a),
                "select-all" => fx = s.select_all_visible(),
                "select-intact" => fx = s.select_all_intact(),
                "clear" => fx = s.clear_selection(),
                "open" => {
                    if SHIFT_HELD.with(Cell::get) {
                        fx = s.select_range(ItemId(a as u32));
                    } else {
                        fx = s.open_item(ItemId(a as u32));
                    }
                }
                "lightbox-open" => fx = s.open_lightbox(ItemId(a as u32)),
                "lightbox-step" => fx = s.step_lightbox(arg),
                "lightbox-zoom" => s.set_lightbox_zoom(arg),
                "lightbox-toggle" => {
                    if let Some(id) = s.lightbox {
                        fx = s.toggle_item(id);
                    }
                }
                "to-save" => fx = s.go_to_save(),
                "pick-target" => s.pick_target(a),
                "choose-target" => {
                    drop(s);
                    self.choose_target();
                    return;
                }
                "choose-typed-target" => {
                    drop(s);
                    let typed = self.ui.upgrade().map(|a| a.global::<Ui<'_>>().get_v_typed().trim().to_string());
                    if let Some(path) = typed.filter(|p| !p.is_empty()) {
                        self.apply_custom_target(PathBuf::from(path));
                    }
                    return;
                }
                "export-report" => {
                    drop(s);
                    self.export_report();
                    return;
                }
                "save" => fx = s.start_save(),
                "goto-results" => {
                    if !s.save.saving && !s.save.ejected && !s.save.ejecting && !s.save.released {
                        fx = s.goto(Screen::Results);
                        fx.push(Effect::Reselect);
                    }
                }
                "eject-drive" => fx = s.eject_drive(),
                "open-copied-image" => {
                    let path = if self.demo {
                        Some(PathBuf::from(demo::IMAGE))
                    } else {
                        s.image_copy_result.as_ref().map(|r| r.image_path.clone())
                    };
                    if let Some(path) = path {
                        fx = s.start_over();
                        s.opening_image();
                        fx.push(Effect::Send(Command::OpenImage { path }));
                        self.reset_thumbs();
                    }
                }
                "open-folder" => {
                    if let Some(r) = &s.image_copy_result {
                        if self.demo {
                            fx.push(Effect::Toast(tr("In the demo there is no real folder to open.").into()));
                        } else {
                            helplog::reveal_external(&r.image_path);
                        }
                    } else if let Some(r) = &s.save.result {
                        if self.demo {
                            fx.push(Effect::Toast(tr("In the demo there is no real folder to open.").into()));
                        } else {
                            open_external(&r.folder.display().to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        self.run(fx);
    }

    fn clear_typed_inputs(&self) {
        if let Some(app) = self.ui.upgrade() {
            let ui = app.global::<Ui<'_>>();
            ui.set_rf_typing(false);
            ui.set_rf_typed_broken(SharedString::new());
            ui.set_rf_typed_reference(SharedString::new());
            ui.set_rf_typed_target(SharedString::new());
            ui.set_rp_typing(false);
            ui.set_rp_typed(SharedString::new());
            ui.set_v_typing(false);
            ui.set_v_typed(SharedString::new());
            ui.set_copy_typing(false);
            ui.set_copy_typed(SharedString::new());
        }
    }

    /// "Start": get admin rights when needed, then start the search.
    fn locate(&self, index: usize, path: Option<PathBuf>) {
        let request = self.location_request.get().wrapping_add(1);
        self.location_request.set(request);
        {
            let mut s = self.state.borrow_mut();
            if !s.can_search_computer() || s.screen != Screen::Drive {
                return;
            }
            s.locating = true;
            s.folder = None;
            s.drive = None;
        }
        self.render();
        let demo = self.demo;
        std::thread::spawn(move || {
            let resolved = if demo {
                demo::drives().into_iter().find(|d| d.system).and_then(|d| {
                    let name = *crate::location::NAMES.get(index)?;
                    Some((d.id, crate::location::Folder::new(name.into(), index, &format!("Users/Alex/{name}"))))
                })
            } else {
                crate::location::resolve(index, path)
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|c| {
                    let mut s = c.state.borrow_mut();
                    if request != c.location_request.get() || !s.locating {
                        return;
                    }
                    s.locating = false;
                    let failed =
                        s.screen == Screen::Drive && !resolved.is_some_and(|(id, folder)| s.pick_folder(&id, folder));
                    drop(s);
                    if failed {
                        c.toast(tr("Couldn't find the drive for this folder. Choose a local folder or select a drive below.").into());
                    } else if let Some(app) = c.ui.upgrade() {
                        app.global::<Ui<'_>>().set_folder_typing(false);
                    }
                    c.render();
                })
            });
        });
    }

    fn start(self: &Rc<Self>) {
        {
            let s = self.state.borrow();
            if s.drive_info().is_some_and(|d| d.system) && !(s.live_plan() && s.live_confirmed) {
                return;
            }
        }
        if !self.state.borrow().needs_elevation() {
            let privileged = self.state.borrow().privileged;
            self.reset_thumbs();
            let fx = self.state.borrow_mut().begin_search(privileged);
            self.run(fx);
            return;
        }
        if self.elevating.replace(true) {
            return;
        }
        self.state.borrow_mut().overlay = Some(Overlay::Asking);
        self.render();
        if self.demo {
            let decline = std::env::var_os("FOUNDLING_DEMO_DECLINE").is_some_and(|v| v != "0");
            let delay = std::env::var("FOUNDLING_DEMO_ASK_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(900);
            slint::Timer::single_shot(Duration::from_millis(delay), move || {
                with_controller(|c| {
                    let r = if decline { Err(foundling_ipc::IpcError::Declined) } else { Ok(demo::connect(true)) };
                    c.elevated(r);
                })
            });
            return;
        }
        std::thread::spawn(|| {
            let r = foundling_ipc::spawn_elevated();
            if let Err(e) = slint::invoke_from_event_loop(move || with_controller(|c| c.elevated(r))) {
                log::error!("couldn't hand the helper's connection to the window: {e}");
                with_controller(|c| c.elevating.set(false));
            }
        });
    }

    fn elevated(&self, r: Result<Connection, foundling_ipc::IpcError>) {
        self.elevating.set(false);
        let fx = match r {
            Ok(conn) => {
                self.attach(conn);
                self.reset_thumbs();
                self.state.borrow_mut().begin_search(true)
            }
            Err(e) => {
                log::warn!("no privileged helper: {e} ({e:?}); offering to search without full protection");
                let declined = matches!(e, foundling_ipc::IpcError::Declined);
                let mut s = self.state.borrow_mut();
                s.search.log.push(format!("permission: {e}"));
                s.overlay = Some(Overlay::NoAdmin { declined });
                vec![]
            }
        };
        self.run(fx);
    }

    fn run(&self, effects: Vec<Effect>) {
        let mut regroup = false;
        let mut reselect = false;
        for e in effects {
            match e {
                Effect::Send(c) => self.send(c),
                Effect::Toast(t) => self.toast(t),
                Effect::Notify { title, body, urgent } => {
                    if !self.demo {
                        let focused = self
                            .ui
                            .upgrade()
                            .and_then(|app| app.window().with_winit_window(|w| w.has_focus()))
                            .unwrap_or(false);
                        if !focused {
                            foundling_sys::notify::send(&title, &body);
                            if let Some(app) = self.ui.upgrade() {
                                let kind = if urgent {
                                    winit::window::UserAttentionType::Critical
                                } else {
                                    winit::window::UserAttentionType::Informational
                                };
                                app.window().with_winit_window(|w| w.request_user_attention(Some(kind)));
                            }
                            if self.sound_on.get() {
                                foundling_sys::sound::play(if urgent {
                                    foundling_sys::sound::Cue::Attention
                                } else {
                                    foundling_sys::sound::Cue::Finished
                                });
                            }
                        }
                    }
                }
                Effect::Regroup => regroup = true,
                Effect::Reselect => reselect = true,
                Effect::Start => {
                    if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                        c.start();
                    }
                }
                Effect::StoreResume(saved) => {
                    if !self.demo {
                        resume::store(&saved);
                    }
                }
                Effect::ForgetResume => {
                    if !self.demo {
                        resume::forget();
                    }
                }
                Effect::LoadLightbox(id) => self.request_lightbox(id),
            }
        }
        if regroup {
            self.rows_stale.set(true);
        }
        self.render();
        if self.rows_stale.get() {
            self.render_rows();
        } else if reselect {
            self.patch_rows();
        }
    }

    fn toast(&self, text: String) {
        let Some(app) = self.ui.upgrade() else { return };
        app.global::<Ui<'_>>().set_toast(text.into());
        let weak = self.ui.clone();
        self.toast_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(2800), move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Ui<'_>>().set_toast(SharedString::new());
            }
        });
    }

    /// The native picker runs on the UI thread. Path checks, starting Zynk
    /// and waiting for a desktop service run off it. Never log the selection.
    fn pick_copies(&self, mode: crate::zynk::Mode) {
        let Some(app) = self.ui.upgrade() else { return };
        let ui = app.global::<Ui<'_>>();
        let folder = {
            let s = self.state.borrow();
            if s.overlay != Some(Overlay::Zynk) || s.save.ejecting || ui.get_zynk_busy() {
                return;
            }
            let Some(folder) = s.share_folder() else { return };
            folder.to_owned()
        };
        if self.demo {
            ui.set_zynk_note(tr("The demo has no saved files to share.").into());
            return;
        }
        let no_dialog = tr("The file picker is unavailable. Open the saved folder and choose your files in Zynk.");
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            ui.set_zynk_note(no_dialog.into());
            return;
        }
        ui.set_zynk_busy(true);
        ui.set_zynk_note(SharedString::new());
        let before = runlog::get().dialog_errors();
        let pending = rfd::AsyncFileDialog::new()
            .set_title(tr("Choose saved copies for Zynk"))
            .set_directory(&folder)
            .pick_files();
        if slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| {
                let Some(app) = c.ui.upgrade() else { return };
                let ui = app.global::<Ui<'_>>();
                let Some(files) = picked.filter(|p| !p.is_empty()) else {
                    ui.set_zynk_busy(false);
                    if runlog::get().dialog_errors() > before {
                        ui.set_zynk_note(no_dialog.into());
                    }
                    return;
                };
                {
                    let s = c.state.borrow();
                    if s.overlay != Some(Overlay::Zynk) || s.save.ejecting || s.share_folder() != Some(&folder) {
                        ui.set_zynk_busy(false);
                        return;
                    }
                }
                let files: Vec<_> = files.iter().map(|f| f.path().to_owned()).collect();
                ui.set_zynk_note(tr("Opening Zynk…").into());
                if std::thread::Builder::new()
                    .name("zynk-handoff".into())
                    .spawn(move || {
                        let result = crate::zynk::open(mode, &folder, &files);
                        let _ = slint::invoke_from_event_loop(move || with_controller(|c| c.zynk_finished(result)));
                    })
                    .is_err()
                {
                    c.zynk_finished(Err(crate::zynk::Failure::Launch));
                }
            });
        })
        .is_err()
        {
            ui.set_zynk_busy(false);
            ui.set_zynk_note(no_dialog.into());
        }
    }

    fn zynk_finished(&self, result: Result<(), crate::zynk::Failure>) {
        use crate::zynk::Failure;
        let Some(app) = self.ui.upgrade() else { return };
        let ui = app.global::<Ui<'_>>();
        ui.set_zynk_busy(false);
        if self.state.borrow().overlay != Some(Overlay::Zynk) {
            return;
        }
        match result {
            Ok(()) => {
                self.state.borrow_mut().close_overlay();
                self.render();
            }
            Err(reason) => ui.set_zynk_note(
                match reason {
                    Failure::Selection => tr("Choose files inside the saved folder. Nothing was passed to Zynk."),
                    Failure::Unavailable => {
                        tr("Zynk was not found. Install the desktop app and open it once, then try again.")
                    }
                    Failure::Launch => tr("Couldn’t open those files in Zynk. Open Zynk and try again."),
                }
                .into(),
            ),
        }
    }

    /// "Open a disk image…": the system's file window, then `OpenImage`.
    /// Without a file window, the person types the path instead.
    fn pick_image(self: &Rc<Self>) {
        if self.demo {
            // Nothing real to pick: a made-up virtual machine disk.
            let path = std::path::PathBuf::from(demo::IMAGE);
            self.state.borrow_mut().opening_image();
            self.send(Command::OpenImage { path });
            self.render();
            return;
        }
        let type_it = move |c: &Controller, why: &str| {
            log::info!("no file window for the disk image ({why}); asking for the path instead");
            if let Some(app) = c.ui.upgrade() {
                app.global::<Ui<'_>>().set_image_typing(true);
            }
            c.toast(tr("No file window could be shown here. Type the disk image's path instead.").into());
        };
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            type_it(self, "FOUNDLING_NO_DIALOG");
            return;
        }
        let log = runlog::get();
        let before = log.dialog_errors();
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(tr("Open a disk image"))
            .add_filter(tr("Disk images"), foundling_session::CONTAINER_EXTENSIONS)
            .add_filter(tr("All files"), &["*"]);
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            dialog = dialog.set_directory(home);
        }
        log::info!("asking which disk image to open (file window)");
        let pending = dialog.pick_file();
        let r = slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| match picked {
                Some(h) => {
                    let path = h.path().to_path_buf();
                    log::info!("disk image picked: {}", path.display());
                    c.state.borrow_mut().opening_image();
                    c.send(Command::OpenImage { path });
                    c.render();
                }
                None if log.dialog_errors() > before => type_it(c, "the dialog library couldn't show one"),
                None => log::info!("opening a disk image was cancelled"),
            });
        });
        if let Err(e) = r {
            log::warn!("couldn't wait for the file window: {e}");
            type_it(self, "no async runtime");
        }
    }

    fn pick_image_folder(self: &Rc<Self>) {
        if self.demo {
            let path = PathBuf::from(demo::IMAGE);
            self.state.borrow_mut().opening_image();
            self.send(Command::OpenImage { path });
            self.render();
            return;
        }
        self.pick_folder(
            tr("Open a NAS image folder"),
            |app| app.global::<Ui<'_>>().set_image_typing(true),
            |c, path| {
                log::info!("NAS image folder picked: {}", path.display());
                c.state.borrow_mut().opening_image();
                c.send(Command::OpenImage { path });
                c.render();
            },
        );
    }

    fn unprotect(self: &Rc<Self>) {
        {
            let mut s = self.state.borrow_mut();
            if s.unprotecting {
                return;
            }
            if self.demo || s.privileged {
                s.unprotecting = true;
                drop(s);
                self.render();
                self.send(Command::Unprotect);
                return;
            }
            if self.elevating.replace(true) {
                return;
            }
            s.unprotecting = true;
            s.overlay = Some(Overlay::Asking);
        }
        self.render();
        std::thread::spawn(|| {
            let r = foundling_ipc::spawn_elevated();
            if let Err(e) = slint::invoke_from_event_loop(move || {
                with_controller(|c| {
                    c.elevating.set(false);
                    {
                        let mut s = c.state.borrow_mut();
                        if s.overlay == Some(Overlay::Asking) {
                            s.overlay = None;
                        }
                    }
                    match r {
                        Ok(conn) => {
                            c.attach(conn);
                            c.send(Command::Unprotect);
                        }
                        Err(err) => {
                            log::warn!("couldn't elevate for Unprotect: {err}");
                            c.state.borrow_mut().unprotecting = false;
                            c.toast(tr("Administrator permission is needed to undo drive protections.").into());
                            c.render();
                        }
                    }
                });
            }) {
                log::error!("couldn't handle Unprotect after elevation: {e}");
                with_controller(|c| {
                    c.elevating.set(false);
                    let mut s = c.state.borrow_mut();
                    s.unprotecting = false;
                    if s.overlay == Some(Overlay::Asking) {
                        s.overlay = None;
                    }
                });
            }
        });
    }

    fn pick_standalone_broken(self: &Rc<Self>) {
        if self.demo {
            self.state.borrow_mut().set_standalone_broken(PathBuf::from("BROKEN.MP4"));
            self.render();
            return;
        }
        self.pick_video_file(
            tr("Choose the broken video"),
            |app| app.global::<Ui<'_>>().set_rf_typing(true),
            |c, path| {
                c.state.borrow_mut().set_standalone_broken(path);
                c.render();
            },
        );
    }

    fn pick_standalone_reference(self: &Rc<Self>) {
        if self.demo {
            self.state.borrow_mut().set_standalone_reference(demo::REFERENCE.into());
            self.render();
            return;
        }
        self.pick_video_file(
            tr("Choose a working video from the same camera"),
            |app| app.global::<Ui<'_>>().set_rf_typing(true),
            |c, path| {
                c.state.borrow_mut().set_standalone_reference(path);
                c.render();
            },
        );
    }

    fn pick_standalone_target(self: &Rc<Self>) {
        if self.demo {
            self.state.borrow_mut().set_standalone_target(PathBuf::from("/media/you/Backup"));
            self.render();
            return;
        }
        self.pick_folder(
            tr("Choose where to save the repaired video"),
            |app| app.global::<Ui<'_>>().set_rf_typing(true),
            |c, path| {
                if !path.is_dir() {
                    c.toast(tr("That folder does not exist.").into());
                    return;
                }
                c.state.borrow_mut().set_standalone_target(path);
                c.render();
            },
        );
    }

    fn pick_video_file(
        self: &Rc<Self>,
        title: &'static str,
        enable_typing: fn(&AppWindow),
        apply: fn(&Controller, PathBuf),
    ) {
        let type_it = move |c: &Controller, why: &str| {
            log::info!("no file window for video ({why}); asking for the path instead");
            if let Some(app) = c.ui.upgrade() {
                enable_typing(&app);
            }
            c.toast(tr("No file window could be shown here. Type the video's path instead.").into());
            c.render();
        };
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            type_it(self, "FOUNDLING_NO_DIALOG");
            return;
        }
        let log = runlog::get();
        let before = log.dialog_errors();
        let exts = ["mp4", "MP4", "mov", "MOV", "m4v", "M4V", "3gp", "3GP", "lrv", "LRV", "avi", "AVI"];
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(title)
            .add_filter(tr("Videos"), &exts)
            .add_filter(tr("All files"), &["*"]);
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            dialog = dialog.set_directory(home);
        }
        let pending = dialog.pick_file();
        let r = slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| match picked {
                Some(h) => apply(c, h.path().to_path_buf()),
                None if log.dialog_errors() > before => type_it(c, "the dialog library couldn't show one"),
                None => log::info!("choosing a video file was cancelled"),
            });
        });
        if let Err(e) = r {
            log::warn!("couldn't wait for the video window: {e}");
            type_it(self, "no async runtime");
        }
    }

    /// "Choose a video…": the system's file window for the video that
    /// plays, then `RepairVideo`. Without a file window, the person types
    /// the path instead.
    fn pick_reference(self: &Rc<Self>) {
        self.state.borrow_mut().choosing_reference();
        if self.demo {
            // Nothing real to pick: a made-up video from the same camera.
            let fx = self.state.borrow_mut().reference_chosen(demo::REFERENCE.into());
            self.run(fx);
            return;
        }
        let type_it = move |c: &Controller, why: &str| {
            log::info!("no file window for the reference video ({why}); asking for the path instead");
            c.state.borrow_mut().reference_cancelled();
            if let Some(app) = c.ui.upgrade() {
                app.global::<Ui<'_>>().set_rp_typing(true);
            }
            c.toast(tr("No file window could be shown here. Type the video's path instead.").into());
            c.render();
        };
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            type_it(self, "FOUNDLING_NO_DIALOG");
            return;
        }
        self.render();
        let log = runlog::get();
        let before = log.dialog_errors();
        let exts = ["mp4", "MP4", "mov", "MOV", "m4v", "M4V", "3gp", "3GP", "lrv", "LRV", "avi", "AVI"];
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(tr("Choose a video that plays"))
            .add_filter(tr("Videos"), &exts)
            .add_filter(tr("All files"), &["*"]);
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            dialog = dialog.set_directory(home);
        }
        log::info!("asking for a reference video (file window)");
        let epoch = self.repair_gen.get();
        let pending = dialog.pick_file();
        let r = slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| {
                if c.repair_gen.get() != epoch {
                    return;
                }
                match picked {
                    Some(h) => {
                        let path = h.path().to_path_buf();
                        log::info!("reference video picked");
                        log::debug!("reference video: {}", path.display());
                        let fx = c.state.borrow_mut().reference_chosen(path);
                        c.run(fx);
                    }
                    None if log.dialog_errors() > before => type_it(c, "the dialog library couldn't show one"),
                    None => {
                        log::info!("choosing a reference video was cancelled");
                        c.state.borrow_mut().reference_cancelled();
                        c.render();
                    }
                }
            });
        });
        if let Err(e) = r {
            log::warn!("couldn't wait for the file window: {e}");
            type_it(self, "no async runtime");
        }
    }

    fn set_query(&self, q: String) {
        let fx = self.state.borrow_mut().set_query(q);
        self.run(fx);
    }

    /// "Choose another folder…" on Save screen: pick an arbitrary destination
    /// directory and check it isn't on the drive being recovered.
    fn choose_target(self: &Rc<Self>) {
        if self.demo {
            self.toast(tr("In the demo there are only the pretend save targets.").into());
            return;
        }
        self.pick_folder(
            tr("Choose where to save recovered files"),
            |app| app.global::<Ui<'_>>().set_v_typing(true),
            |c, path| c.apply_custom_target(path),
        );
    }

    /// "Choose another folder…" on Plan screen for Copy first.
    fn choose_copy_folder(self: &Rc<Self>) {
        if self.demo {
            self.toast(tr("In the demo there are only the pretend save targets.").into());
            return;
        }
        self.pick_folder(
            tr("Choose where to save the drive copy"),
            |app| app.global::<Ui<'_>>().set_copy_typing(true),
            |c, path| c.apply_custom_copy_target(path),
        );
    }

    fn pick_folder(
        self: &Rc<Self>,
        title: &'static str,
        enable_typing: fn(&AppWindow),
        apply: fn(&Controller, PathBuf),
    ) {
        let type_it = move |c: &Controller, why: &str| {
            log::info!("no file window for folder ({why}); asking for the path instead");
            if let Some(app) = c.ui.upgrade() {
                enable_typing(&app);
            }
            c.toast(tr("No file window could be shown here. Type the folder's path instead.").into());
        };
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            type_it(self, "FOUNDLING_NO_DIALOG");
            return;
        }
        let log = runlog::get();
        let before = log.dialog_errors();
        let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            dialog = dialog.set_directory(home);
        }
        let pending = dialog.pick_folder();
        let r = slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| match picked {
                Some(h) => apply(c, h.path().to_path_buf()),
                None if log.dialog_errors() > before => type_it(c, "the dialog library couldn't show one"),
                None => log::info!("choosing a folder was cancelled"),
            });
        });
        if let Err(e) = r {
            log::warn!("couldn't wait for the folder window: {e}");
            type_it(self, "no async runtime");
        }
    }

    fn build_custom_target(&self, path: PathBuf) -> SaveTarget {
        let s = self.state.borrow();
        let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let mut unknown = false;
        let mut on_source_drive = s.drive.as_ref().is_some_and(|d| match foundling_sys::same_device(&d.0, &canon) {
            foundling_sys::SameDevice::Yes { .. } => true,
            foundling_sys::SameDevice::Unknown => {
                unknown = true;
                false
            }
            foundling_sys::SameDevice::No => false,
        });
        if !on_source_drive && let Some(group) = s.drive_info().and_then(|d| d.group.as_ref()) {
            let target_storage = match group {
                foundling_api::DriveGroup::Assembled { storage, .. }
                | foundling_api::DriveGroup::Member { storage, .. } => storage,
            };
            for d in &s.drives {
                let same_group = matches!(
                    d.group.as_ref(),
                    Some(
                        foundling_api::DriveGroup::Assembled { storage, .. }
                            | foundling_api::DriveGroup::Member { storage, .. }
                    ) if storage == target_storage
                );
                if same_group {
                    match foundling_sys::same_device(&d.id.0, &canon) {
                        foundling_sys::SameDevice::Yes { .. } => {
                            on_source_drive = true;
                            break;
                        }
                        foundling_sys::SameDevice::Unknown => unknown = true,
                        foundling_sys::SameDevice::No => {}
                    }
                }
            }
        }
        let same_host =
            s.targets.iter().filter(|t| !t.home && canon.starts_with(&t.path)).max_by_key(|t| t.path.as_os_str().len());
        if !on_source_drive
            && unknown
            && same_host.is_none()
            && s.drive_info().is_some_and(|d| d.kind != DriveKind::Image && !d.id.0.to_string_lossy().contains('@'))
        {
            on_source_drive = true;
        }
        let drive = if on_source_drive { s.drive.clone() } else { same_host.and_then(|t| t.drive.clone()) };
        let kind = same_host.map_or(DriveKind::ExternalHdd, |t| t.kind);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| path.display().to_string());
        let free = foundling_sys::free_space(&path).unwrap_or(0);
        SaveTarget { path, name, kind, free, drive, home: false }
    }

    fn apply_custom_target(&self, path: PathBuf) {
        if !path.is_dir() {
            self.toast(tr("That folder does not exist.").into());
            return;
        }
        let target = self.build_custom_target(path);
        let status = self.state.borrow_mut().add_custom_target(target);
        match status {
            TargetStatus::Source => {
                self.toast(
                    tr("That folder is on the drive being recovered, so saving there could overwrite your files.")
                        .into(),
                );
            }
            TargetStatus::TooSmall => {
                self.render();
                self.toast(tr("That folder does not have enough free space for the selected files.").into());
            }
            TargetStatus::Ok => {
                if let Some(app) = self.ui.upgrade() {
                    let ui = app.global::<Ui<'_>>();
                    ui.set_v_typing(false);
                    ui.set_v_typed(SharedString::new());
                }
                self.render();
            }
        }
    }

    fn apply_custom_copy_target(&self, path: PathBuf) {
        if !path.is_dir() {
            self.toast(tr("That folder does not exist.").into());
            return;
        }
        let target = self.build_custom_target(path);
        let status = self.state.borrow_mut().set_custom_copy_target(target);
        match status {
            TargetStatus::Source => {
                self.toast(
                    tr("That folder is on the drive being recovered, so saving there could overwrite your files.")
                        .into(),
                );
            }
            TargetStatus::TooSmall => {
                self.toast(tr("That folder does not have enough free space for a copy of this drive.").into());
            }
            TargetStatus::Ok => {
                if let Some(app) = self.ui.upgrade() {
                    let ui = app.global::<Ui<'_>>();
                    ui.set_copy_typing(false);
                    ui.set_copy_typed(SharedString::new());
                }
                self.render();
            }
        }
    }

    /// "Export list…" / "Export report…": save CSV or JSON file list.
    fn export_report(self: &Rc<Self>) {
        let save_fallback = |c: &Controller| {
            let Some(dir) = helplog::fallback_folder() else {
                c.toast(tr("Could not find a folder to save the report.").into());
                return;
            };
            let dest = dir.join("foundling-report.csv");
            c.write_report_to(&dest);
        };
        if std::env::var_os("FOUNDLING_NO_DIALOG").is_some_and(|v| !v.is_empty() && v != "0") {
            save_fallback(self);
            return;
        }
        let log = runlog::get();
        let before = log.dialog_errors();
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_title(tr("Export list of found files"))
            .set_file_name("foundling-report.csv")
            .add_filter(tr("CSV spreadsheet"), &["csv"])
            .add_filter(tr("JSON report"), &["json"]);
        if let Some(dir) = helplog::fallback_folder() {
            dialog = dialog.set_directory(dir);
        }
        let pending = dialog.save_file();
        let r = slint::spawn_local(async move {
            let picked = pending.await;
            with_controller(|c| match picked {
                Some(h) => c.write_report_to(h.path()),
                None if log.dialog_errors() > before => save_fallback(c),
                None => log::info!("exporting report was cancelled"),
            });
        });
        if let Err(e) = r {
            log::warn!("couldn't wait for the save dialog: {e}");
            save_fallback(self);
        }
    }

    fn write_report_to(&self, dest: &std::path::Path) {
        let s = self.state.borrow();
        let resolved;
        let dest = if s.search.system {
            let parent = dest.parent().and_then(|p| p.canonicalize().ok());
            let Some((parent, name)) = parent.zip(dest.file_name()).filter(|(path, _)| {
                s.drive
                    .as_ref()
                    .is_some_and(|d| foundling_sys::same_device(&d.0, path) == foundling_sys::SameDevice::No)
            }) else {
                drop(s);
                self.toast(tr("Save to another drive").into());
                return;
            };
            resolved = parent.join(name);
            resolved.as_path()
        } else {
            dest
        };
        drop(s);
        let fmt = crate::report::Format::from_path(dest);
        let built = crate::report::build(&self.state.borrow(), fmt);
        match built {
            Ok(content) => match crate::report::write_file(dest, &content) {
                Ok(()) => {
                    log::info!("exported recovery report to {}", dest.display());
                    helplog::reveal_external(dest);
                    self.toast(tr("Report saved.").into());
                }
                Err(e) => {
                    log::warn!("couldn't write report {}: {e}", dest.display());
                    self.toast(tr("Couldn't write the report there.").into());
                }
            },
            Err(e) => {
                log::warn!("couldn't build report: {e}");
                self.toast(tr("Couldn't build the report.").into());
            }
        }
    }

    fn keep_preview(&self, p: Preview) {
        let id = p.item;
        if self.previews.borrow_mut().insert(id, p).is_none() {
            self.preview_order.borrow_mut().push_back(id);
        }
        while self.preview_order.borrow().len() > PREVIEWS_KEPT {
            let Some(old) = self.preview_order.borrow_mut().pop_front() else { break };
            self.previews.borrow_mut().remove(&old);
            self.requested.borrow_mut().remove(&old);
        }
    }

    /// Refresh one card (its preview text or caption came in).
    fn patch_card(&self, id: ItemId) {
        let s = self.state.borrow();
        if let Some(&(r, c)) = self.card_pos.borrow().get(&id)
            && let Some(Some(m)) = self.row_cards.borrow().get(r)
            && let Some(card) = self.card_for(&s, id)
        {
            m.set_row_data(c, card);
        }
        // The strip on the search screen and the preview panel follow when
        // the batch of events is rendered.
    }

    // ------------------------------------------------------------ thumbnails

    fn request_thumb(&self, id: ItemId) {
        if self.thumbs.borrow().contains_key(&id) || !self.requested.borrow_mut().insert(id) {
            return;
        }
        self.send(Command::Thumbnail { item: id, max_side: THUMB_SIDE });
    }

    fn request_lightbox(&self, id: ItemId) {
        if self.lightbox_img.borrow().as_ref().is_some_and(|(cid, _)| *cid == id) {
            self.lightbox_pending.set(None);
            return;
        }
        *self.lightbox_img.borrow_mut() = None;
        let want_image = {
            let s = self.state.borrow();
            let it_can = s.item(id).is_some_and(|it| !it.name_only && it.kind == FileKind::Photo);
            let has_thumb = self.thumbs.borrow().contains_key(&id);
            let has_pic = self.previews.borrow().get(&id).is_some_and(|p| p.picture.is_some());
            s.item(id).is_some_and(|it| !it.name_only) && (it_can || has_thumb || has_pic)
        };
        if want_image {
            self.lightbox_pending.set(Some(id));
            self.send(Command::Thumbnail { item: id, max_side: LIGHTBOX_SIDE });
        } else {
            self.lightbox_pending.set(None);
        }
    }

    /// One step bigger (`1`), smaller (`-1`), or back to normal (`0`).
    /// The window's own scale (from the system) times the zoom is handed to
    /// Slint as the window's scale factor, so everything grows together.
    fn zoom(&self, step: i32) {
        let Some(app) = self.ui.upgrade() else { return };
        let window = app.window();
        let now = self.zoom.get();
        // Whatever the system set, divided by the zoom we applied.
        let system = window.scale_factor() / ZOOMS[now];
        let next = match step {
            0 => ZOOM_NORMAL,
            s if s > 0 => (now + 1).min(ZOOMS.len() - 1),
            _ => now.saturating_sub(1),
        };
        if next == now && step != 0 {
            return;
        }
        self.zoom.set(next);
        // The window's minimum size is in logical pixels; shrink it as the
        // zoom grows so zooming never forces the window past the screen.
        app.global::<Ui<'_>>().set_zoom(ZOOMS[next]);
        rescale_in_place(window, system * ZOOMS[next]);
        let percent = (ZOOMS[next] * 100.0).round();
        log::info!("zoom {percent}% (system scale {system}, now {})", window.scale_factor());
        settings::save_zoom(ZOOMS[next]);
        self.toast(trf("Zoom {percent}", &[("percent", &view::percent(percent))]));
    }

    /// Zoom to where the person left it last time. Call once the window
    /// is shown (the system sets its own scale first).
    pub fn restore_zoom(&self) {
        let Some(z) = settings::load_zoom() else { return };
        let Some(i) = ZOOMS.iter().position(|&x| (x - z).abs() < 0.001) else {
            log::warn!("ignoring the saved zoom {z}: not one of {ZOOMS:?}");
            return;
        };
        if i == self.zoom.get() {
            return;
        }
        let Some(app) = self.ui.upgrade() else { return };
        let window = app.window();
        let system = window.scale_factor() / ZOOMS[self.zoom.get()];
        self.zoom.set(i);
        app.global::<Ui<'_>>().set_zoom(ZOOMS[i]);
        rescale_in_place(window, system * ZOOMS[i]);
        log::info!("zoom {}% as last time (system scale {system})", (ZOOMS[i] * 100.0).round());
    }

    fn keep_thumb(&self, id: ItemId, img: Image) {
        if self.thumbs.borrow_mut().insert(id, img).is_none() {
            self.thumb_order.borrow_mut().push_back(id);
        }
        while let Some(old) = self.oldest_thumb_past_limit() {
            self.thumbs.borrow_mut().remove(&old);
            self.requested.borrow_mut().remove(&old);
            self.patch_thumb_away(old);
        }
    }

    fn oldest_thumb_past_limit(&self) -> Option<ItemId> {
        let mut order = self.thumb_order.borrow_mut();
        if order.len() > THUMBS_KEPT { order.pop_front() } else { None }
    }

    /// Take a dropped thumbnail off its card, so the card asks again when
    /// it next comes into view.
    fn patch_thumb_away(&self, id: ItemId) {
        if let Some(&(r, c)) = self.card_pos.borrow().get(&id)
            && let Some(Some(m)) = self.row_cards.borrow().get(r)
            && let Some(mut card) = m.row_data(c)
            && card.id as u32 == id.0
        {
            card.thumb = Image::default();
            card.has_thumb = false;
            m.set_row_data(c, card);
        }
    }

    fn reset_thumbs(&self) {
        self.thumbs.borrow_mut().clear();
        self.previews.borrow_mut().clear();
        self.preview_order.borrow_mut().clear();
        self.thumb_order.borrow_mut().clear();
        self.requested.borrow_mut().clear();
        *self.lightbox_img.borrow_mut() = None;
        self.lightbox_pending.set(None);
        self.rows_stale.set(true);
    }

    fn patch_thumb(&self, id: ItemId, img: &Image) {
        if let Some(&(r, c)) = self.card_pos.borrow().get(&id)
            && let Some(Some(m)) = self.row_cards.borrow().get(r)
            && let Some(mut card) = m.row_data(c)
        {
            card.thumb = img.clone();
            card.has_thumb = true;
            m.set_row_data(c, card);
        }
    }

    // ------------------------------------------------------------ rendering

    fn card_for(&self, s: &AppState, id: ItemId) -> Option<CardData> {
        let it = s.item(id)?;
        let thumbs = self.thumbs.borrow();
        let previews = self.previews.borrow();
        Some(view::card(it, thumbs.get(&id), previews.get(&id), s.selection.contains(&id), s.active == Some(id)))
    }

    /// Rebuild the results grid or list (items, filter, grouping or width changed).
    fn render_rows(&self) {
        let s = self.state.borrow();
        if s.screen != Screen::Results {
            return;
        }
        self.rows_stale.set(false);
        let per_row = match s.view_mode {
            ViewMode::Grid => self.cols.get().max(1),
            ViewMode::List => 1,
        };
        let groups = s.groups();
        let mut rows = vec![];
        let mut row_cards = vec![];
        let mut pos = HashMap::new();
        for (gi, g) in groups.iter().enumerate() {
            let (count, all) = view::group_header(g, &s.selection);
            let collapsed = s.group_by != GroupBy::All && s.collapsed_groups.contains(&g.key);
            rows.push(ResultRow {
                header: true,
                title: g.title.as_str().into(),
                count: count.into(),
                note: SharedString::new(),
                group: gi as i32,
                all_selected: all,
                collapsed,
                cards: ModelRc::default(),
            });
            row_cards.push(None);
            if collapsed {
                continue;
            }
            for chunk in g.items.chunks(per_row) {
                let cards: Vec<CardData> = chunk.iter().filter_map(|id| self.card_for(&s, *id)).collect();
                for (ci, id) in chunk.iter().enumerate() {
                    pos.insert(*id, (rows.len(), ci));
                }
                let m = Rc::new(VecModel::from(cards));
                rows.push(ResultRow {
                    header: false,
                    title: SharedString::new(),
                    count: SharedString::new(),
                    note: SharedString::new(),
                    group: gi as i32,
                    all_selected: false,
                    collapsed: false,
                    cards: ModelRc::from(m.clone()),
                });
                row_cards.push(Some(m));
            }
        }
        *self.row_cards.borrow_mut() = row_cards;
        *self.card_pos.borrow_mut() = pos;
        self.models.rows.set_vec(rows);
    }

    /// Selection or the previewed item changed: update cards in place.
    fn patch_rows(&self) {
        let s = self.state.borrow();
        if s.screen != Screen::Results {
            return;
        }
        let groups = s.groups();
        let row_cards = self.row_cards.borrow();
        for (ri, row) in self.models.rows.iter().enumerate() {
            if row.header {
                if let Some(g) = groups.get(row.group as usize) {
                    let (_, all) = view::group_header(g, &s.selection);
                    if all != row.all_selected {
                        self.models.rows.set_row_data(ri, ResultRow { all_selected: all, ..row });
                    }
                }
                continue;
            }
            let Some(Some(m)) = row_cards.get(ri) else { continue };
            for ci in 0..m.row_count() {
                let Some(mut card) = m.row_data(ci) else { continue };
                let id = ItemId(card.id as u32);
                let (sel, act) = (s.selection.contains(&id), s.active == Some(id));
                if card.selected != sel || card.active != act {
                    card.selected = sel;
                    card.active = act;
                    m.set_row_data(ci, card);
                }
            }
        }
    }

    fn render(&self) {
        let Some(app) = self.ui.upgrade() else { return };
        let ui = app.global::<Ui<'_>>();
        let s = self.state.borrow();
        let m = &self.models;
        let system = s.search.system || s.drive_info().is_some_and(|d| d.system);
        runlog::get().set_source(if system {
            Some(true)
        } else if s.screen.step() >= Screen::Plan.step() && s.drive_info().is_some() {
            Some(false)
        } else {
            None
        });
        ui.set_system_selected(system);
        self.sync_awake(&s);
        self.sync_progress_chrome(&app, &ui, &s);

        let screen = match s.screen {
            Screen::Happened => crate::Screen::Happened,
            Screen::Drive => crate::Screen::Drive,
            Screen::Plan => crate::Screen::Plan,
            Screen::Search => crate::Screen::Search,
            Screen::Erased => crate::Screen::Erased,
            Screen::Results => crate::Screen::Results,
            Screen::Save => crate::Screen::Save,
            Screen::Done => crate::Screen::Done,
        };
        ui.set_screen(screen);
        ui.set_need_admin(cfg!(windows) && s.needs_elevation());
        ui.set_step(s.screen.step() as i32);
        let back_limit = (0..3).filter(|&i| {
            let target = [Screen::Happened, Screen::Drive, Screen::Plan][i];
            s.can_go_back_to(target)
        });
        ui.set_back_limit(back_limit.max().map_or(0, |i| i as i32 + 1));
        ui.set_error(s.error.as_ref().map(render).unwrap_or_default().into());
        let (error_hint, error_action) =
            view::error_guidance(s.error.as_ref(), cfg!(target_os = "macos"), cfg!(windows));
        ui.set_error_hint(error_hint.into());
        ui.set_error_action(error_action.into());

        // What happened
        ui.set_what(s.what.and_then(|w| crate::state::WHAT.iter().position(|x| *x == w)).map_or(-1, |i| i as i32));
        ui.set_question(s.question.index() as i32);
        let (n, total) = s.question_number();
        ui.set_q_number(n as i32);
        ui.set_q_count(total as i32);
        ui.set_q_answered(s.question_answered());
        ui.set_used(
            s.used_since.and_then(|u| crate::state::USED.iter().position(|x| *x == u)).map_or(-1, |i| i as i32),
        );
        ui.set_when(s.when.and_then(|w| crate::state::WHEN.iter().position(|x| *x == w)).map_or(-1, |i| i as i32));
        let mut matters: Vec<bool> =
            crate::state::MATTERS.iter().map(|k| s.matters.contains(k) && !s.everything).collect();
        matters.push(s.everything);
        sync(&m.matters, matters);

        // Drive
        sync(&m.drives, view::drive_rows(&s));
        let computer = s.can_search_computer();
        ui.set_can_search_computer(computer);
        ui.set_locating(s.locating);
        ui.set_folder_label(s.folder.as_ref().map_or("", |f| &f.label).into());
        ui.set_folder_index(s.folder.as_ref().map_or(-1, |f| f.shortcut as i32));
        ui.set_other_files(!s.other_items.is_empty());
        ui.set_showing_all(s.showing_all);
        ui.set_live_plan(s.live_plan());
        ui.set_live_confirmed(s.live_confirmed);
        ui.set_search_system(s.search.system);
        ui.set_deep(s.deep);
        ui.set_no_pickable(s.drives.iter().all(|d| d.system && !computer));
        ui.set_drive_picked(!s.locating && s.drive_info().is_some_and(|d| !d.system || computer));
        ui.set_system_why(view::system_why(&s).into());
        let pv = view::phone_view(&s);
        let nothing_to_pick = !computer && !s.drives.is_empty() && s.drives.iter().all(|d| d.system);
        ui.set_phone_title(pv.title.into());
        sync(&m.phone_steps, pv.steps.iter().map(SharedString::from).collect());
        ui.set_phone_likely(pv.open || nothing_to_pick);
        ui.set_phone_detected(pv.detected);
        ui.set_opening_image(s.opening_image);
        ui.set_image_only_mode(s.image_only_mode);
        ui.set_unprotecting(s.unprotecting);

        // Plan
        ui.set_plan_ready(s.plan.is_some());
        ui.set_opt_include_live(s.include_live);
        ui.set_opt_include_overwritten(s.include_overwritten);
        ui.set_plan_error(s.plan_error.as_ref().map(render).unwrap_or_default().into());
        ui.set_plan_eyebrow(view::eyebrow(&s).into());
        if let Some(p) = &s.plan {
            ui.set_plan_headline(render(&p.headline).into());
            ui.set_plan_explanation(render(&p.explanation).into());
            ui.set_plan_outlook(view::outlook_index(p.outlook));
            ui.set_gauge_path(view::gauge_path(p.outlook).into());
            ui.set_plan_proceed(p.proceed);
            sync(&m.advice, p.advice.iter().map(|a| render(a).into()).collect());
        }
        ui.set_plan_blocked(
            tr("Foundling won't search this drive from here. The plan above says what to do instead.").into(),
        );
        let hc = view::health_callout(s.drive_health());
        ui.set_plan_health_show(hc.show);
        ui.set_plan_health_kind(hc.kind);
        ui.set_plan_health_title(hc.title.into());
        ui.set_plan_health_advice(hc.advice.into());
        sync(&m.health_details, hc.details);
        sync(&m.steps, view::plan_steps(&s));
        sync(&m.protect_more, view::protect_more(&s));
        ui.set_copy_first(s.copy_first);
        ui.set_copy_possible(s.copy_target().is_some());
        ui.set_copy_image_path(s.image_path().map(|p| p.display().to_string()).unwrap_or_default().into());
        ui.set_plan_estimate(view::plan_estimate(&s).into());

        // Search
        let v = view::search_view(&s);
        ui.set_s_eyebrow(view::eyebrow(&s).into());
        ui.set_s_head(v.head.into());
        ui.set_s_sub(v.sub.into());
        ui.set_s_prot_title(v.prot_title.into());
        sync(&m.prot, v.prot);
        ui.set_s_prot_done(v.prot_done);
        ui.set_s_prot_summary(v.prot_summary.into());
        ui.set_s_show_progress(v.show_progress);
        ui.set_s_prog_title(v.prog_title.into());
        ui.set_s_prog_right(v.prog_right.into());
        ui.set_s_prog_hint(v.prog_hint.into());
        ui.set_s_progress(v.progress);
        sync(&m.counts, view::counts(&s));
        // The strip's rows are reused as items come in, so ask for its
        // pictures from here rather than from the cards.
        for id in &s.search.recent {
            self.request_thumb(*id);
        }
        let strip: Vec<CardData> = s.search.recent.iter().filter_map(|id| self.card_for(&s, *id)).collect();
        sync(&m.strip, strip);
        ui.set_s_running(v.running);
        ui.set_s_paused(s.search.paused);
        ui.set_s_confirm(s.search.confirm_stop);
        ui.set_s_confirm_text(v.confirm_text.into());
        ui.set_s_gone(s.search.gone);
        ui.set_s_gone_title(v.gone_title.into());
        ui.set_s_gone_text(v.gone_text.into());
        ui.set_s_finished(v.finished);
        ui.set_s_needs_access(matches!(s.search.error, Some(foundling_api::Message::NeedsAdminToRead)));
        ui.set_s_error(s.search.error.as_ref().map(render).unwrap_or_default().into());
        ui.set_s_offer_deep(s.can_search_deeper());
        let tb = view::trouble_banner(&s);
        ui.set_s_trouble_show(tb.show);
        ui.set_s_trouble_bad(tb.bad);
        ui.set_s_trouble_title(tb.title.into());
        ui.set_s_trouble_text(tb.text.into());
        ui.set_s_trouble_size(tb.size.into());
        ui.set_s_trouble_ask(tb.ask);
        ui.set_s_log(s.search.log.join("\n").into());

        // Erased
        ui.set_e_eyebrow(view::eyebrow(&s).into());
        ui.set_e_percent(view::percent(s.search.blank.map_or(0, |b| b.blank_percent)).into());
        ui.set_e_hint(view::erased_hint(&s).into());

        // Results
        let matters = if s.folder.is_some() || s.search.system { vec![] } else { s.matters_kinds() };
        let (title, mut sub) = if s.folder.is_some() && s.items.is_empty() {
            (
                tr("No matches in this folder").into(),
                if !s.other_items.is_empty() {
                    tr("Foundling found files in other folders. You can check those too.").into()
                } else {
                    tr("Check the trash and any backups. Some drives erase deleted files automatically.").into()
                },
            )
        } else {
            crate::results::summary(&s.items, &matters, s.hide_tiny)
        };
        if let Some(note) = view::folder_note(&s) {
            sub = note;
        }
        ui.set_r_title(title.into());
        ui.set_r_sub(sub.into());
        sync(&m.tabs, view::tabs(&s));
        ui.set_r_group_by(match s.group_by {
            GroupBy::Folder => 0,
            GroupBy::Date => 1,
            GroupBy::All => 2,
        });
        ui.set_r_quality(match s.quality {
            QualityFilter::All => 0,
            QualityFilter::Complete => 1,
            QualityFilter::Earlier => 2,
            QualityFilter::Repairable => 3,
        });
        ui.set_r_sort(match s.sort_by {
            SortBy::DateNewest => 0,
            SortBy::DateOldest => 1,
            SortBy::SizeLargest => 2,
            SortBy::NameAsc => 3,
        });
        ui.set_r_view_mode(match s.view_mode {
            ViewMode::Grid => 0,
            ViewMode::List => 1,
        });
        if ui.get_r_query().as_str() != s.query {
            ui.set_r_query(s.query.as_str().into());
        }
        ui.set_r_has_earlier(s.has_earlier_in_tab());
        ui.set_r_has_repairable(s.has_repairable_in_tab());
        ui.set_r_repairable_count(s.repairable_count() as i32);
        ui.set_r_has_intact(s.has_intact_in_tab());
        ui.set_r_has_any(!s.items.is_empty());
        ui.set_r_tiny_text(view::tiny_text(&s).into());
        ui.set_r_hide_tiny(s.hide_tiny);
        ui.set_r_empty(s.groups().is_empty());
        let active = s.active.and_then(|id| s.item(id));
        ui.set_p_has(active.is_some());
        if let Some(it) = active {
            if let Some(card) = self.card_for(&s, it.id) {
                ui.set_p_card(card);
            }
            ui.set_p_name(it.name.as_str().into());
            let previews = self.previews.borrow();
            let pv = previews.get(&it.id);
            sync(&m.facts, view::facts(it, pv));
            ui.set_p_note(view::preview_note(it, pv).into());
            ui.set_p_say(crate::results::explain(it, s.drive_noun()).into());
            ui.set_p_select(if s.selection.contains(&it.id) { tr("Deselect") } else { tr("Select") }.into());
            ui.set_p_repairable(it.repairable);
            let can_lb = !it.name_only
                && (it.kind == FileKind::Photo
                    || self.thumbs.borrow().contains_key(&it.id)
                    || pv.is_some_and(|p| p.picture.is_some() || p.text.is_some()));
            ui.set_p_can_lightbox(can_lb);
        } else {
            ui.set_p_can_lightbox(false);
        }
        let n = s.selection.len();
        ui.set_r_sel_count(trn("{n} file", "{n} files", n, &[]).into());
        ui.set_r_sel_size(
            trn("selected · {size}", "selected · {size}", n, &[("size", &crate::format::size(s.selected_bytes()))])
                .into(),
        );
        ui.set_r_can_save(n > 0);

        // Save
        let (vt, vs) = view::save_title(&s);
        ui.set_v_title(vt.into());
        ui.set_v_sub(vs.into());
        sync(&m.dests, view::dests(&s));
        ui.set_v_path(view::save_path(&s).into());
        ui.set_v_can_save(s.save.target.is_some() && !s.save.saving);
        ui.set_v_saving(s.save.saving);
        ui.set_v_cancelling(s.save.cancelling);
        let (frac, left, right) = view::save_progress(&s);
        ui.set_v_progress(frac);
        ui.set_v_prog_left(left.into());
        ui.set_v_prog_right(right.into());

        // Done
        let d = view::done_view(&s);
        ui.set_d_title(d.title.into());
        ui.set_d_sub(d.sub.into());
        ui.set_d_path(d.path.into());
        ui.set_d_failed(d.failed.into());
        ui.set_d_unreadable(d.unreadable.into());
        ui.set_d_drive_title(d.drive_title.into());
        ui.set_d_drive_text(d.drive_text.into());
        ui.set_d_can_eject(d.can_eject);
        ui.set_d_ejecting(d.ejecting);
        ui.set_d_ejected(d.ejected);
        ui.set_d_can_save_more(d.can_save_more);
        ui.set_d_image_copy(d.image_copy);
        ui.set_d_can_share(s.share_folder().is_some());
        ui.set_d_eject_error(d.eject_error.into());

        // Preferences in About
        ui.set_theme_pref(self.theme_pref.get().index());
        ui.set_contrast_pref(self.contrast_pref.get().index());
        let lang_idx = match self.lang_pref.borrow().as_deref() {
            Some("en") => 1,
            Some("de") => 2,
            Some("es") => 3,
            Some("fr") => 4,
            Some("nl") => 5,
            _ => 0,
        };
        ui.set_lang_pref(lang_idx);

        // Sheets
        ui.set_overlay(match s.overlay {
            None => 0,
            Some(Overlay::Community) => 1,
            Some(Overlay::Help) => 2,
            Some(Overlay::Asking) => 3,
            Some(Overlay::NoAdmin { .. }) => 4,
            Some(Overlay::Resume) => 5,
            Some(Overlay::Phone) => 6,
            Some(Overlay::About) => 7,
            Some(Overlay::Repair) => 8,
            Some(Overlay::CloseConfirm) => 9,
            Some(Overlay::Lightbox) => 10,
            Some(Overlay::RepairFile) => 11,
            Some(Overlay::Apps) => 12,
            Some(Overlay::Zynk) => 13,
        });
        if s.overlay == Some(Overlay::Lightbox)
            && let Some(id) = s.lightbox
            && let Some(it) = s.item(id)
        {
            let (tag, tone) = results::badge(it);
            let (pos, total, prev, next) = s.lightbox_neighbors();
            let pos_str = if pos > 0 && total > 0 {
                trf(
                    "{current} of {total}",
                    &[
                        ("current", &crate::format::thousands(pos as u64)),
                        ("total", &crate::format::thousands(total as u64)),
                    ],
                )
            } else {
                String::new()
            };
            let previews = self.previews.borrow();
            let pv = previews.get(&id);
            let lb_img = self.lightbox_img.borrow();
            let img = lb_img
                .as_ref()
                .filter(|(cid, _)| *cid == id)
                .map(|(_, im)| im.clone())
                .or_else(|| self.thumbs.borrow().get(&id).cloned());
            ui.set_lb_name(it.name.as_str().into());
            ui.set_lb_tag(tag.into());
            ui.set_lb_tone(tone);
            ui.set_lb_pos(pos_str.into());
            ui.set_lb_note(view::preview_note(it, pv).into());
            ui.set_lb_has_image(img.is_some());
            ui.set_lb_image(img.unwrap_or_default());
            ui.set_lb_text(pv.and_then(|p| p.text.as_deref()).unwrap_or("").into());
            ui.set_lb_loading(self.lightbox_pending.get() == Some(id));
            let zoom = LIGHTBOX_ZOOMS[s.lightbox_zoom.min(LIGHTBOX_ZOOMS.len() - 1)];
            ui.set_lb_zoom(zoom);
            let zoom_lbl = if zoom <= 0.01 { tr("Fit").to_string() } else { view::percent((zoom * 100.0).round()) };
            ui.set_lb_zoom_label(zoom_lbl.into());
            ui.set_lb_has_prev(prev.is_some());
            ui.set_lb_has_next(next.is_some());
            ui.set_lb_select(if s.selection.contains(&id) { tr("Deselect") } else { tr("Select") }.into());
        }
        if s.overlay == Some(Overlay::CloseConfirm) {
            let (t, x) = view::close_confirm(&s);
            ui.set_close_confirm_title(t.into());
            ui.set_close_confirm_text(x.into());
        }
        if s.overlay == Some(Overlay::Repair) {
            let r = view::repair_view(&s);
            ui.set_rp_stage(r.stage);
            ui.set_rp_title(r.title.into());
            ui.set_rp_text(r.text.into());
            ui.set_rp_hint(r.hint.into());
            sync(&m.repair_notes, r.notes.iter().map(SharedString::from).collect());
            ui.set_rp_progress(r.progress);
            ui.set_rp_progress_text(r.progress_text.into());
            ui.set_rp_cancelling(r.cancelling);
            ui.set_rp_path(r.path.into());
        }
        if s.overlay == Some(Overlay::RepairFile) {
            let rf = view::standalone_repair_view(&s);
            ui.set_rf_stage(rf.stage);
            ui.set_rf_title(rf.title.into());
            ui.set_rf_text(rf.text.into());
            ui.set_rf_broken(rf.broken_path.into());
            ui.set_rf_reference(rf.reference_path.into());
            ui.set_rf_target(rf.target_path.into());
            ui.set_rf_can_start(rf.can_start);
            ui.set_rf_progress(rf.progress);
            ui.set_rf_progress_text(rf.progress_text.into());
            ui.set_rf_cancelling(rf.cancelling);
            ui.set_rf_result_path(rf.result_path.into());
            sync(&m.standalone_repair_notes, rf.notes.iter().map(SharedString::from).collect());
        }
        if s.overlay == Some(Overlay::Resume) {
            let (t, x, waiting) = view::resume_view(&s);
            ui.set_resume_title(t.into());
            ui.set_resume_text(x.into());
            ui.set_resume_waiting(waiting);
        }
        if s.overlay == Some(Overlay::Help) {
            ui.set_help_text(help::summary(&s).into());
        }
        if let Some(Overlay::NoAdmin { declined }) = s.overlay {
            let (t, x) = view::no_admin(declined);
            ui.set_noadmin_title(t.into());
            ui.set_noadmin_text(x.into());
        }
    }
}

/// Forward events from a session to the UI thread, in batches. Each is
/// summarised in the run's log on the way; the helper's own log lines go
/// straight into it.
fn spawn_pump(generation: u64, events: Receiver<Event>) {
    std::thread::spawn(move || {
        let mut summary = eventlog::Summary::default();
        let keep = |e: Event, summary: &mut eventlog::Summary| -> Option<Event> {
            if let Event::Log { level, component, message } = e {
                runlog::from_helper(level, &component, &message);
                return None;
            }
            for (level, line) in summary.event(&e) {
                log::log!(target: "foundling_gui::events", level, "{line}");
            }
            Some(e)
        };
        while let Ok(first) = events.recv() {
            let mut batch: Vec<Event> = keep(first, &mut summary).into_iter().collect();
            while batch.len() < 1000 {
                match events.try_recv() {
                    Ok(e) => batch.extend(keep(e, &mut summary)),
                    Err(_) => break,
                }
            }
            if batch.is_empty() {
                continue;
            }
            if slint::invoke_from_event_loop(move || with_controller(|c| c.on_events(generation, batch))).is_err() {
                return;
            }
            // Let a burst of events gather instead of redrawing for each one.
            std::thread::sleep(Duration::from_millis(16));
        }
        for (level, line) in summary.flush() {
            log::log!(target: "foundling_gui::events", level, "{line}");
        }
        log::info!("session #{generation} closed its event stream");
        let _ = slint::invoke_from_event_loop(move || with_controller(|c| c.on_disconnected(generation)));
    });
}

use helplog::open_external;

fn is_video_ext(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "mov" | "m4v" | "3gp" | "lrv" | "avi"))
}

/// Change the window's scale without changing its size on screen. On its own,
/// a scale change keeps the logical size, so Slint believes the window grew
/// while the real surface didn't: the window outgrows the screen with each
/// step, and the software renderer panics on the mismatch. So also tell it the
/// logical size that fits the unchanged physical one.
fn rescale_in_place(window: &slint::Window, scale_factor: f32) {
    let size = window.size();
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor });
    let logical = size.to_logical(scale_factor);
    window.dispatch_event(slint::platform::WindowEvent::Resized { size: logical });
}
