//! Foundling's desktop app.
//!
//! The window runs without admin rights. Before "Start" it talks to an
//! in-process session (drive list, plan); "Start" asks the system for
//! permission and switches to the privileged helper. `--demo` (or
//! `FOUNDLING_DEMO=1`) swaps both for a scripted pretend session, see
//! [`demo`]. `--cli …` runs the command line (`foundling`) instead, see
//! [`launch`].
//!
//! Other knobs, mainly for screenshots and recordings:
//! `FOUNDLING_THEME=light|dark` overrides the system's light/dark setting,
//! `FOUNDLING_WINDOW=1280x800` fixes the window size, and `FOUNDLING_TOUR`
//! runs a scripted walk-through (see `tour.rs`). `FOUNDLING_TIMING=1`
//! prints how long each startup step took.

// No console window next to the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

/// The Rust that Slint generates from `ui/*.slint`.
#[allow(missing_debug_implementations, rust_2018_idioms, clippy::all, clippy::unwrap_used, clippy::expect_used)]
mod ui {
    slint::include_modules!();
}
pub use ui::*;

mod app;
mod demo;
mod eventlog;
mod format;
mod help;
mod helplog;
mod instance;
mod launch;
mod location;
#[cfg(test)]
mod po;
#[cfg(test)]
mod real_session_test;
mod report;
mod results;
mod resume;
mod runlog;
mod settings;
mod startup;
mod state;
mod text;
mod thumbs;
mod tour;
mod tr;
mod unlock;
mod update;
mod view;
/// The Windows resource writer from `build.rs`, here for its tests.
#[cfg(test)]
#[path = "../build/winres.rs"]
mod winres;
mod zynk;

fn usage() -> &'static str {
    "Usage: foundling-gui [--demo] [IMAGE]\n       foundling-gui --cli <COMMAND> [ARGS]...\n\n  \
     --demo   Pretend drives and a scripted search, nothing touches a real drive.\n  \
     --cli    Run the command line (foundling) with the rest instead, and wait for it.\n  \
     --gui    Open the window (what happens anyway).\n"
}

#[derive(Debug, PartialEq, Eq)]
struct WindowArgs {
    demo: bool,
    help: bool,
    open_image: Option<std::path::PathBuf>,
}

fn parse_window_args(args: Vec<std::ffi::OsString>, demo_env: bool) -> Result<WindowArgs, String> {
    let mut demo = demo_env;
    let mut help = false;
    let mut open_image = None;
    let mut positional_only = false;
    for a in args {
        let s = a.to_string_lossy();
        if !positional_only {
            match s.as_ref() {
                "--" => {
                    positional_only = true;
                    continue;
                }
                "--demo" => {
                    demo = true;
                    continue;
                }
                "-h" | "--help" => {
                    help = true;
                    continue;
                }
                other if other.starts_with('-') => return Err(format!("Unknown option {other}")),
                _ => {}
            }
        }
        if open_image.is_some() {
            return Err(format!("Unexpected argument {s}"));
        }
        open_image = Some(std::path::PathBuf::from(a));
    }
    Ok(WindowArgs { demo, help, open_image })
}

/// Startup step timings on stderr, when `FOUNDLING_TIMING` is set.
fn timing() -> impl Fn(&str) {
    let on = std::env::var_os("FOUNDLING_TIMING").is_some();
    let t0 = std::time::Instant::now();
    move |step: &str| {
        if on {
            eprintln!("startup: {step} after {} ms", t0.elapsed().as_millis());
        }
    }
}

/// The id the desktop knows Foundling by (the `.desktop` file's name and
/// the Flatpak id), so the window gets the right icon and name in the dock.
pub const APP_ID: &str = "com.amazynk.Foundling";

/// Tell Wayland and X11 desktops which app the window belongs to. It must be
/// done before any window exists, and it needs Slint's platform, so pick
/// that first (the same one Slint would pick on its own, `SLINT_BACKEND`
/// included). Nothing to do on Windows and macOS.
fn set_app_id() {
    if cfg!(any(windows, target_vendor = "apple")) {
        return;
    }
    if let Err(e) = slint::BackendSelector::new().select() {
        // Window creation tries again with Slint's own fallbacks.
        log::info!("couldn't pick the window system early ({e}); the window gets no app id");
        return;
    }
    if let Err(e) = slint::set_xdg_app_id(APP_ID) {
        log::info!("couldn't set the app id {APP_ID}: {e}");
    }
}

/// Returns true when `(x, y)` sits inside at least one connected monitor's
/// work rectangle (with enough margin that the title bar remains reachable).
fn position_on_monitors(x: i32, y: i32, monitors: &[(i32, i32, u32, u32)]) -> bool {
    monitors.iter().any(|&(mx, my, mw, mh)| {
        let min_x = mx.saturating_sub(16);
        let min_y = my.saturating_sub(16);
        let max_x = mx.saturating_add(mw.saturating_sub(100) as i32);
        let max_y = my.saturating_add(mh.saturating_sub(80) as i32);
        x >= min_x && y >= min_y && x <= max_x && y <= max_y
    })
}

fn restore_window_position(window: &AppWindow, x: i32, y: i32) {
    let fits = window.window().with_winit_window(|ww| {
        let rects: Vec<(i32, i32, u32, u32)> = ww
            .available_monitors()
            .map(|m| (m.position().x, m.position().y, m.size().width, m.size().height))
            .collect();
        rects.is_empty() || position_on_monitors(x, y, &rects)
    });
    if fits == Some(true) {
        window.window().set_position(slint::PhysicalPosition::new(x, y));
    }
}

fn main() -> Result<(), slint::PlatformError> {
    // `--cli` runs the command line instead, without a window or a log.
    let args = match launch::switch(std::env::args_os().skip(1).collect()) {
        Ok(launch::Switch::Window(args)) => args,
        Ok(launch::Switch::Cli(args)) => std::process::exit(launch::run_cli(&args)),
        Err(e) => {
            eprint!("{e}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    let demo_env = std::env::var_os("FOUNDLING_DEMO").is_some_and(|v| v != "0" && !v.is_empty());
    let parsed = match parse_window_args(args, demo_env) {
        Ok(p) => p,
        Err(e) => {
            eprint!("{e}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    if parsed.help {
        print!("{}", usage());
        return Ok(());
    }
    run_window(parsed)
}

fn run_window(parsed: WindowArgs) -> Result<(), slint::PlatformError> {
    let demo = parsed.demo;

    // The language first: everything shown from here on is in it.
    let language = tr::init();
    let allow_multiple =
        demo || std::env::var_os("FOUNDLING_ALLOW_MULTIPLE").is_some_and(|v| !v.is_empty() && v != "0");
    let (lock_note, _instance_guard) = if allow_multiple {
        ("skipped", None)
    } else {
        match instance::acquire() {
            instance::LockOutcome::Acquired(guard) => ("acquired", Some(guard)),
            instance::LockOutcome::AlreadyRunning => {
                let title = tr::tr("Foundling is already open");
                let body = tr::tr("Switch to the open Foundling window to carry on.");
                eprintln!("{title}: {body}");
                foundling_sys::notify::send_blocking(title, body);
                return Ok(());
            }
            instance::LockOutcome::Unavailable => ("unavailable", None),
        }
    };

    // Everything after this is in the run's log, panics included.
    runlog::init();
    log::info!("language: {language}; single-instance lock: {lock_note}");
    let mark = std::rc::Rc::new(timing());
    set_app_id();
    mark("platform ready");
    let window = AppWindow::new().inspect_err(|e| log::error!("the window couldn't be made: {e} ({e:?})"))?;
    mark("window created");
    // The .slint texts in the same language as the Rust ones (Slint picks one
    // by itself too, but only knows the system's choice).
    if let Err(e) = slint::select_bundled_translation(if language == "en" { "" } else { language }) {
        log::warn!("the window's texts can't be shown in {language}: {e}");
    }
    let theme_force = match std::env::var("FOUNDLING_THEME").as_deref() {
        Ok("light") => settings::ThemePref::Light.index(),
        Ok("dark") => settings::ThemePref::Dark.index(),
        _ => settings::load_theme().index(),
    };
    let a11y = foundling_sys::a11y::preferences();
    let high_contrast = if std::env::var_os("FOUNDLING_CONTRAST").is_some_and(|v| !v.is_empty()) {
        a11y.high_contrast
    } else {
        match settings::load_contrast() {
            settings::ContrastPref::Standard => false,
            settings::ContrastPref::High => true,
            settings::ContrastPref::System => a11y.high_contrast,
        }
    };
    {
        let theme = window.global::<Theme<'_>>();
        theme.set_force(theme_force);
        theme.set_high_contrast(high_contrast);
        theme.set_reduced_motion(a11y.reduced_motion);
    }
    let mut restore_pos = None;
    let mut restore_max = false;
    // A fixed window size, e.g. "1280x800", for recordings.
    if let Ok(size) = std::env::var("FOUNDLING_WINDOW")
        && let Some((w, h)) = size.split_once('x')
        && let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>())
    {
        window.window().set_size(slint::LogicalSize::new(w, h));
    } else if !demo
        && std::env::var_os("FOUNDLING_TOUR").is_none()
        && let Some(geom) = settings::load_window_geometry()
    {
        window.window().set_size(slint::LogicalSize::new(geom.width as f32, geom.height as f32));
        restore_pos = geom.x.zip(geom.y);
        restore_max = geom.maximized;
    }
    startup::log_facts(&window, demo);
    let controller = app::Controller::install(&window, demo, parsed.open_image);
    mark("controller installed");
    let m = mark.clone();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || m("event loop running"));
    let m = mark.clone();
    let mut first = true;
    let (weak, c) = (window.as_weak(), controller.clone());
    let notifier = window.window().set_rendering_notifier(move |state, api| match state {
        slint::RenderingState::RenderingSetup => log::info!("renderer: {api:?}"),
        slint::RenderingState::AfterRendering => {
            m("frame drawn");
            if std::mem::take(&mut first) {
                if let Some(w) = weak.upgrade() {
                    startup::log_first_frame(&w);
                    if let Some((x, y)) = restore_pos.take() {
                        restore_window_position(&w, x, y);
                    }
                    if restore_max {
                        w.window().set_maximized(true);
                    }
                }
                // The system has set the window's scale by now.
                let c = c.clone();
                slint::Timer::single_shot(std::time::Duration::ZERO, move || c.restore_zoom());
            }
        }
        _ => {}
    });
    if let Err(e) = notifier {
        // Only the software renderer can't say. Without a notifier, wait a
        // moment for the window to be shown instead.
        log::info!("renderer: probably the software renderer (no rendering notifier: {e:?})");
        let (weak, c) = (window.as_weak(), controller.clone());
        let sw_pos = restore_pos.take();
        slint::Timer::single_shot(std::time::Duration::from_millis(300), move || {
            if let Some(w) = weak.upgrade() {
                startup::log_first_frame(&w);
                if let Some((x, y)) = sw_pos {
                    restore_window_position(&w, x, y);
                }
                if restore_max {
                    w.window().set_maximized(true);
                }
            }
            c.restore_zoom();
        });
    }
    if let Some(dir) = std::env::var_os("FOUNDLING_TOUR") {
        tour::start(&window, controller.clone(), dir.into());
    }
    let result = window.run();
    log::info!("the window closed: {result:?}");
    controller.shutdown();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;

    /// Run in its own test process. The renderer never creates a native
    /// window, even if setting up the backend fails.
    #[test]
    #[ignore = "run by tools/screenshots.sh in a dedicated process"]
    fn offscreen_tour() -> Result<(), slint::PlatformError> {
        use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
        assert!(std::env::var_os("FOUNDLING_TOUR").is_some());
        let backend = TestingBackend::new(TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("software".into()),
        });
        assert!(slint::platform::set_platform(Box::new(backend)).is_ok());
        run_window(WindowArgs { demo: true, help: false, open_image: None })
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_window_args_and_image_path() {
        assert_eq!(
            parse_window_args(os(&["--demo", "card.img"]), false),
            Ok(WindowArgs { demo: true, help: false, open_image: Some(PathBuf::from("card.img")) })
        );
        assert_eq!(
            parse_window_args(os(&["--", "-weird.img"]), false),
            Ok(WindowArgs { demo: false, help: false, open_image: Some(PathBuf::from("-weird.img")) })
        );
        assert!(parse_window_args(os(&["--unknown"]), false).is_err());
        assert!(parse_window_args(os(&["a.img", "b.img"]), false).is_err());
    }

    #[test]
    fn saved_position_requires_a_connected_monitor() {
        let monitors = [(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        assert!(position_on_monitors(100, 120, &monitors));
        assert!(position_on_monitors(2000, 200, &monitors));
        assert!(!position_on_monitors(-50, 100, &monitors));
        assert!(!position_on_monitors(5000, 100, &monitors));
    }
}
