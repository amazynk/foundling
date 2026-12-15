//! A scripted walk through the demo that saves a picture of each screen.
//!
//! `FOUNDLING_TOUR=<dir> foundling-gui --demo` clicks through both demo
//! stories and writes `<dir>/<name>.ppm` snapshots of the window, then
//! quits. `FOUNDLING_TOUR_ONLY=decline` (or `unplug`, `worn`, `locked`,
//! `real`, `video`, `phone`, `image`, `resume`, `nas`, `keys`) runs a short
//! variant instead. It is how the screenshots in `docs/screenshots` are
//! made, and doubles as a smoke test of the whole flow.

use std::cell::Cell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::app::Controller;
use crate::state::{AppState, Screen};
use crate::{AppWindow, Ui};

enum Step {
    Act(&'static str, i32),
    Ui(fn(&Ui<'_>)),
    Until(fn(&AppState) -> bool),
    Wait(u64),
    Shot(&'static str),
    /// Scroll the results grid to this offset, easing over this many ms.
    Scroll(f32, u64),
    /// Press Tab (or Shift+Tab when `true`) this many times, noting after
    /// each press where the focused control is ([`Focus`]), under this name.
    Tab(u32, bool, &'static str),
}

use Step::*;

fn downloads_tour(empty: bool) -> Vec<Step> {
    let mut steps = vec![
        Wait(400),
        Act("what", 0),
        Act("used", 0),
        Act("when", 0),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("choose-location", 0),
        Until(|s| s.folder.is_some()),
        Wait(350),
        Shot("20-downloads"),
        Act("to-plan", 0),
        Until(|s| s.live_plan()),
        Act("live-confirm", 0),
        Wait(350),
        Shot("21-quick-search"),
        Act("start", 0),
        Until(|s| s.search.phase == Some(foundling_api::Phase::FileSystem)),
        Wait(900),
        Shot("22-search-computer"),
        Until(|s| s.screen == crate::state::Screen::Results),
        Wait(900),
    ];
    if empty {
        steps.extend([
            Shot("24-downloads-empty"),
            Act("show-all-folders", 0),
            Until(|s| s.showing_all && !s.items.is_empty()),
            Act("return-to-folder", 0),
            Until(|s| !s.showing_all && s.items.is_empty()),
        ]);
    } else {
        steps.extend([
            Act("open", 1),
            Wait(500),
            Shot("23-downloads-results"),
            Act("search-deeper", 0),
            Until(|s| s.deep && s.live_plan() && !s.live_confirmed),
            Act("back-to-results", 0),
            Until(|s| !s.deep && s.screen == crate::state::Screen::Results && !s.items.is_empty()),
            Act("search-deeper", 0),
            Until(|s| s.deep && s.live_plan() && !s.live_confirmed),
            Act("live-confirm", 0),
            Act("start", 0),
            Until(|s| s.screen == crate::state::Screen::Results && s.items.iter().any(|i| i.folder.is_none())),
            Wait(400),
            Shot("25-downloads-deep"),
        ]);
    }
    steps
}

fn main_tour() -> Vec<Step> {
    vec![
        Wait(600),
        Shot("01-what-happened-1-empty"),
        // "It won't open" skips "saved to it since?": question 2 of 3.
        Act("what", 2),
        Act("next-question", 0),
        Wait(300),
        Shot("01-what-happened-2-of-3"),
        Act("prev-question", 0),
        // The story: deleted from a card, nothing saved since, this week.
        Act("what", 0),
        Wait(300),
        Shot("01-what-happened-1-what"),
        Act("next-question", 0),
        Act("used", 0),
        Wait(300),
        Shot("01-what-happened-2-saved-since"),
        Act("next-question", 0),
        Act("when", 1),
        Wait(300),
        Shot("01-what-happened-3-when"),
        Act("next-question", 0),
        Wait(300),
        Shot("01-what-happened-4-matters"),
        Act("next-question", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 0),
        Ui(|ui| ui.set_why_open(true)),
        Wait(300),
        Shot("02-drive"),
        Ui(|ui| ui.set_why_open(false)),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Ui(|ui| ui.set_protect_more_open(true)),
        Wait(300),
        Shot("03-plan"),
        Act("start", 0),
        Wait(250),
        Shot("04-permission"),
        Until(|s| s.search.phase == Some(foundling_api::Phase::Protecting) && s.search.protection.len() >= 2),
        Wait(100),
        Shot("05-search-protecting"),
        Until(|s| {
            s.search.progress.is_some_and(|p| p.phase == foundling_api::Phase::ContentSearch && p.fraction() > 0.55)
        }),
        Wait(600),
        Shot("05-search"),
        Act("ask-stop", 0),
        Wait(120),
        Shot("05-search-stop"),
        Act("keep", 0),
        Until(|s| s.search.finished.is_some()),
        Wait(500),
        Shot("05-search-finished"),
        Act("see-results", 0),
        Wait(1200),
        Act("open", 17),
        Wait(600),
        Shot("06-results"),
        Act("group-by", 1),
        Act("open", 60),
        Wait(900),
        Shot("06-results-by-date"),
        Act("group-by", 0),
        Act("tab", 1),
        Wait(900),
        Shot("06-results-videos"),
        // A 4K clip Foundling can't show a picture of: its length and size instead.
        Act("open", 70),
        Wait(600),
        Shot("06-results-video-no-picture"),
        // A video the camera never finished: repaired with one that plays.
        Act("open", crate::demo::REPAIRABLE_ITEM),
        Wait(600),
        Shot("06-results-video-repairable"),
        Act("repair-open", crate::demo::REPAIRABLE_ITEM),
        Wait(400),
        Shot("06-repair-explain"),
        Act("repair-choose", 0),
        Wait(450),
        Shot("06-repair-working"),
        Until(|s| matches!(s.repair.as_ref().map(|r| &r.stage), Some(crate::state::RepairStage::Done(_)))),
        Wait(300),
        Shot("06-repair-done"),
        Act("close-overlay", 0),
        // Documents: their first lines.
        Act("tab", 2),
        Act("open", 72),
        Wait(900),
        Shot("06-results-documents"),
        Act("tab", 0),
        Act("to-save", 0),
        Until(|s| !s.targets.is_empty()),
        Wait(300),
        Shot("07-save"),
        Act("save", 0),
        Wait(250),
        Shot("07-saving"),
        Until(|s| s.screen == Screen::Done),
        Wait(300),
        Shot("08-done"),
        Act("zynk", 0),
        Wait(300),
        Shot("08-zynk"),
        Act("close-overlay", 0),
        Act("help", 0),
        Wait(300),
        Shot("09-get-help"),
        Act("community", 0),
        Wait(300),
        Shot("09-community"),
        Act("apps", 0),
        Wait(300),
        Shot("09-amazynk"),
        Act("about", 0),
        Wait(300),
        Shot("09-about"),
        Act("close-overlay", 0),
        // The erased SSD.
        Act("start-over", 0),
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 1),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Wait(300),
        Shot("10-plan-ssd"),
        Act("start", 0),
        Until(|s| s.screen == Screen::Erased),
        Wait(400),
        Shot("11-erased"),
    ]
}

fn worn_tour() -> Vec<Step> {
    vec![
        Act("what", 0),
        Act("used", 0),
        Act("when", 2),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 3),
        Wait(300),
        Shot("14-drive-worn"),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Wait(300),
        Shot("14-plan-worn"),
        Act("start", 0),
        Until(|s| s.search.trouble.as_ref().is_some_and(|t| !t.struggling)),
        Wait(600),
        Shot("15-search-read-trouble"),
        Until(|s| s.search.trouble.as_ref().is_some_and(|t| t.struggling)),
        Wait(600),
        Shot("15-search-struggling"),
        Act("stop-copy", 0),
        Until(|s| s.plan.is_some()),
        Wait(400),
        Shot("16-plan-copy-first"),
    ]
}

/// Keyboard only, in a small window: Tab through the drive list, the plan,
/// the found files and the places to save, and check after every press
/// that the focused control is in view (`<dir>/keys.txt`).
fn keys_tour() -> Vec<Step> {
    vec![
        Wait(400),
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Wait(300),
        Tab(14, false, "drive"),
        Shot("keys-drive"),
        Tab(14, true, "drive-back"),
        Act("pick-drive", 0),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Ui(|ui| ui.set_protect_more_open(true)),
        Wait(300),
        Tab(12, false, "plan"),
        Shot("keys-plan"),
        Tab(12, true, "plan-back"),
        Act("start", 0),
        Until(|s| s.search.finished.is_some()),
        Act("see-results", 0),
        Wait(900),
        Tab(40, false, "results"),
        Shot("keys-results"),
        Tab(40, true, "results-back"),
        Act("to-save", 0),
        Until(|s| !s.targets.is_empty()),
        Wait(300),
        Tab(10, false, "save"),
        Shot("keys-save"),
        Tab(10, true, "save-back"),
    ]
}

/// Where the focused control is and the scrolling area it's in, after
/// one press of Tab (window coordinates, logical pixels).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Focus {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub view_x: f32,
    pub view_y: f32,
    pub view_width: f32,
    pub view_height: f32,
}

impl Focus {
    /// Where it is: `in` the scrolling area, `out` of it altogether (the
    /// controls around it: sidebar, preview, tabs, action bar), or
    /// `cut` off by its edge, i.e. not scrolled into view.
    pub fn place(&self) -> &'static str {
        const SLACK: f32 = 1.0;
        let (left, right) = (self.x, self.x + self.width);
        let (v_left, v_right) = (self.view_x, self.view_x + self.view_width);
        let (top, bottom) = (self.y, self.y + self.height);
        let (v_top, v_bottom) = (self.view_y, self.view_y + self.view_height);
        if right <= v_left + SLACK || left >= v_right - SLACK || bottom <= v_top + SLACK || top >= v_bottom - SLACK {
            "out"
        } else if left < v_left - SLACK || right > v_right + SLACK || top < v_top - SLACK || bottom > v_bottom + SLACK {
            "cut"
        } else {
            "in"
        }
    }
}

/// The real app (not the demo): get to the drive list and look at it.
fn real_tour() -> Vec<Step> {
    vec![
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Wait(3000),
        Shot("real-drive"),
        Act("help", 0),
        Wait(300),
        Shot("real-help"),
    ]
}

/// A human-paced walk through the card story, for the demo video
/// (`tools/record-demo.sh`). About 75 seconds at demo speed 1.
fn video_tour() -> Vec<Step> {
    vec![
        Wait(2200),
        // Each click moves on by itself a moment later ("auto-next").
        Act("what", 0),
        Act("auto-next", 0),
        Wait(2000),
        Act("used", 0),
        Act("auto-next", 0),
        Wait(1800),
        Act("when", 1),
        Act("auto-next", 0),
        Wait(2000),
        // "What matters" waits for Continue.
        Act("next-question", 0),
        Until(|s| !s.drives.is_empty()),
        Wait(1800),
        Act("pick-drive", 0),
        Wait(1200),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Wait(2600),
        Ui(|ui| ui.set_protect_more_open(true)),
        Wait(2800),
        Act("start", 0),
        Until(|s| s.search.finished.is_some()),
        Wait(1800),
        Act("see-results", 0),
        Wait(2500),
        Scroll(560.0, 1800),
        Wait(900),
        Scroll(0.0, 1200),
        Wait(600),
        Act("open", 4),
        Wait(2600),
        Act("open", 17),
        Wait(3600),
        Act("to-save", 0),
        Until(|s| !s.targets.is_empty()),
        Wait(2600),
        Act("save", 0),
        Until(|s| s.screen == Screen::Done),
        Wait(4500),
    ]
}

/// With `FOUNDLING_DEMO_PHONE=1`: the person says it was a phone, and an
/// iPhone is plugged in.
fn phone_tour() -> Vec<Step> {
    vec![
        Wait(600),
        Act("on-phone", 0),
        Wait(300),
        Shot("17-phone-advice"),
        Act("close-overlay", 0),
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty() && !s.phones.is_empty()),
        Wait(300),
        Shot("17-drive-phone"),
    ]
}

/// "Open a disk image…" on the drive screen (a made-up virtual machine disk).
fn image_tour() -> Vec<Step> {
    vec![
        Act("what", 1),
        Act("used", 0),
        Act("when", 3),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("open-image", 0),
        Until(|s| !s.images.is_empty()),
        Ui(|ui| ui.set_image_typing(true)),
        Wait(300),
        Shot("18-drive-disk-image"),
        Ui(|ui| ui.set_image_typing(false)),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Wait(300),
        Shot("18-plan-disk-image"),
    ]
}

/// The NAS storage put together from two of its three disks, and what a
/// search of it finds.
fn nas_tour() -> Vec<Step> {
    vec![
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| s.drives.len() >= 8),
        Act("pick-drive", 7),
        Wait(300),
        Shot("20-drive-nas"),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Wait(300),
        Shot("20-plan-nas"),
        Act("start", 0),
        Until(|s| s.search.finished.is_some()),
        Wait(500),
        Shot("20-search-nas-finished"),
        Act("see-results", 0),
        Wait(1200),
        Shot("20-results-nas"),
    ]
}

/// With `FOUNDLING_DEMO_RESUME=1`: the last search didn't finish.
fn resume_tour() -> Vec<Step> {
    vec![
        Wait(600),
        Shot("19-carry-on"),
        Act("carry-on", 0),
        Until(|s| s.screen == Screen::Search && s.search.resumed),
        Until(|s| {
            s.search.progress.is_some_and(|p| p.phase == foundling_api::Phase::ContentSearch && p.fraction() > 0.5)
        }),
        Wait(600),
        Shot("19-search-carried-on"),
    ]
}

fn decline_tour() -> Vec<Step> {
    vec![
        Act("what", 1),
        Act("used", 0),
        Act("when", 0),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 0),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Act("start", 0),
        Until(|s| s.overlay.is_some_and(|o| matches!(o, crate::state::Overlay::NoAdmin { .. }))),
        Wait(300),
        Shot("12-no-permission"),
        Act("search-unprotected", 0),
        Until(|s| {
            s.search.progress.is_some_and(|p| p.phase == foundling_api::Phase::ContentSearch && p.fraction() > 0.4)
        }),
        Wait(1200),
        Shot("12-search-unprotected"),
    ]
}

/// With `FOUNDLING_DEMO_LOCKED=1`: the unlock dialog for an encrypted card.
fn locked_tour() -> Vec<Step> {
    vec![
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 0),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Act("start", 0),
        Until(|s| s.screen == Screen::Search),
        Wait(1500),
        Shot("15-unlock"),
    ]
}

fn unplug_tour() -> Vec<Step> {
    vec![
        Act("what", 0),
        Act("used", 0),
        Act("when", 1),
        Act("to-drive", 0),
        Until(|s| !s.drives.is_empty()),
        Act("pick-drive", 0),
        Act("to-plan", 0),
        Until(|s| s.plan.is_some()),
        Act("start", 0),
        Until(|s| s.search.gone),
        Wait(600),
        Shot("13-card-removed"),
        Until(|s| !s.search.gone),
        Wait(300),
        Shot("13-card-back"),
    ]
}

/// Save the window as a binary PPM.
fn save_ppm(app: &AppWindow, path: &PathBuf) -> std::io::Result<()> {
    let snap = app.window().take_snapshot().map_err(|e| std::io::Error::other(e.to_string()))?;
    let (w, h) = (snap.width(), snap.height());
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(f, "P6\n{w} {h}\n255\n")?;
    for px in snap.as_slice() {
        f.write_all(&[px.r, px.g, px.b])?;
    }
    f.flush()
}

pub fn start(app: &AppWindow, controller: Rc<Controller>, dir: PathBuf) {
    let steps = match std::env::var("FOUNDLING_TOUR_ONLY").as_deref() {
        Ok("downloads") => downloads_tour(false),
        Ok("empty") => downloads_tour(true),
        Ok("decline") => decline_tour(),
        Ok("unplug") => unplug_tour(),
        Ok("locked") => locked_tour(),
        Ok("worn") => worn_tour(),
        Ok("real") => real_tour(),
        Ok("video") => video_tour(),
        Ok("phone") => phone_tour(),
        Ok("image") => image_tour(),
        Ok("resume") => resume_tour(),
        Ok("nas") => nas_tour(),
        Ok("keys") => keys_tour(),
        _ => main_tour(),
    };
    let _ = std::fs::create_dir_all(&dir);
    let weak = app.as_weak();
    let i = Rc::new(Cell::new(0usize));
    let waiting_since = Rc::new(Cell::new(None::<Instant>));
    let scroll_from = Rc::new(Cell::new(0.0f32));
    let ticks = Rc::new(Cell::new(0u32));
    let mut report = String::new();
    let timer = Rc::new(slint::Timer::default());
    let t2 = timer.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(step) = steps.get(i.get()) else {
            t2.stop();
            if !report.is_empty() {
                let path = dir.join("keys.txt");
                if let Err(e) = std::fs::write(&path, &report) {
                    eprintln!("tour: {}: {e}", path.display());
                }
            }
            let _ = slint::quit_event_loop();
            return;
        };
        let next = match step {
            Act(name, arg) => {
                controller.tour_act(name, *arg);
                true
            }
            Ui(f) => {
                f(&app.global::<crate::Ui<'_>>());
                true
            }
            Until(pred) => {
                let started = waiting_since.get().unwrap_or_else(Instant::now);
                waiting_since.set(Some(started));
                let done = controller.check(*pred);
                if !done && started.elapsed() > Duration::from_secs(60) {
                    eprintln!("tour: gave up waiting at step {}", i.get());
                    let _ = slint::quit_event_loop();
                }
                done
            }
            Wait(ms) => {
                let started = waiting_since.get().unwrap_or_else(Instant::now);
                waiting_since.set(Some(started));
                started.elapsed() >= Duration::from_millis(*ms)
            }
            Scroll(to, ms) => {
                let ui = app.global::<crate::Ui<'_>>();
                if waiting_since.get().is_none() {
                    scroll_from.set(-ui.get_r_scroll());
                }
                let started = waiting_since.get().unwrap_or_else(Instant::now);
                waiting_since.set(Some(started));
                let t = (started.elapsed().as_secs_f32() * 1000.0 / *ms as f32).min(1.0);
                // Ease in and out.
                let e = t * t * (3.0 - 2.0 * t);
                let from = scroll_from.get();
                ui.set_r_scroll(-(from + (to - from) * e));
                t >= 1.0
            }
            Tab(n, back, name) => {
                // One press every few ticks, so the window lays out and
                // scrolls in between, as it does for a person.
                const TICKS: u32 = 4;
                let tick = ticks.get();
                ticks.set(tick + 1);
                if !tick.is_multiple_of(TICKS) {
                    false
                } else {
                    let pressed = tick / TICKS;
                    if pressed > 0 {
                        let probe = app.global::<crate::FocusProbe<'_>>();
                        let f = Focus {
                            x: probe.get_x(),
                            y: probe.get_y(),
                            width: probe.get_width(),
                            height: probe.get_height(),
                            view_x: probe.get_view_x(),
                            view_y: probe.get_view_y(),
                            view_width: probe.get_view_width(),
                            view_height: probe.get_view_height(),
                        };
                        report.push_str(&format!(
                            "{name} {} {} {} {} {}\n",
                            f.place(),
                            f.y,
                            f.height,
                            f.view_y,
                            f.view_height
                        ));
                    }
                    if pressed == *n {
                        ticks.set(0);
                        true
                    } else {
                        let key: slint::SharedString =
                            if *back { slint::platform::Key::Backtab.into() } else { slint::platform::Key::Tab.into() };
                        let w = app.window();
                        w.dispatch_event(slint::platform::WindowEvent::KeyPressed { text: key.clone() });
                        w.dispatch_event(slint::platform::WindowEvent::KeyReleased { text: key });
                        false
                    }
                }
            }
            Shot(name) => {
                let path = dir.join(format!("{name}.ppm"));
                if let Err(e) = save_ppm(&app, &path) {
                    eprintln!("tour: {}: {e}", path.display());
                }
                true
            }
        };
        if next {
            waiting_since.set(None);
            i.set(i.get() + 1);
        }
    });
    // The closure holds the timer, so it lives until the tour ends.
}
