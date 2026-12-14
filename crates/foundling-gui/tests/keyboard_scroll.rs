//! Tab scrolls the focused control into view: the drive list, the plan, the
//! found files (a virtualised `ListView`, where only rows on screen exist)
//! and the places to save.
//!
//! Runs the demo's keyboard tour (`FOUNDLING_TOUR_ONLY=keys`, see
//! `src/tour.rs`) in a small window on a virtual X server (`xvfb-run`),
//! never on the desktop. It notes after every press of Tab where the
//! focused control is and the scrolling area around it. Skipped when
//! `xvfb-run` isn't installed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;

fn have_xvfb() -> bool {
    Command::new("sh").args(["-c", "command -v xvfb-run"]).output().is_ok_and(|o| o.status.success())
}

/// (tour step, place, top, height) for each press.
fn run_tour(dir: &Path) -> Vec<(String, String, f32, f32)> {
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let out = Command::new("timeout")
        .arg("300")
        .arg("xvfb-run")
        .args(["-a", "-s", "-screen 0 1280x900x24"])
        .arg(env!("CARGO_BIN_EXE_foundling-gui"))
        .arg("--demo")
        // Keep the window off the real desktop: winit prefers Wayland.
        .env_remove("WAYLAND_DISPLAY")
        .env("SLINT_SCALE_FACTOR", "1")
        .env("SLINT_BACKEND", "winit-software")
        .env("FOUNDLING_LOG_DIR", &logs)
        .env("FOUNDLING_LANG", "en")
        .env("FOUNDLING_DEMO_SPEED", "6")
        .env("FOUNDLING_WINDOW", "1000x600")
        .env("FOUNDLING_TOUR", dir)
        .env("FOUNDLING_TOUR_ONLY", "keys")
        .output()
        .expect("running the keyboard tour");
    let report = std::fs::read_to_string(dir.join("keys.txt"))
        .unwrap_or_else(|e| panic!("no keys.txt ({e}); the tour said:\n{}", String::from_utf8_lossy(&out.stderr)));
    report
        .lines()
        .map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f[0].to_string(), f[1].to_string(), f[2].parse().unwrap(), f[3].parse().unwrap())
        })
        .collect()
}

#[test]
fn tab_scrolls_the_focused_control_into_view() {
    if !have_xvfb() {
        eprintln!("xvfb-run isn't installed; skipping");
        return;
    }
    let tmp = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
    let dir = tempfile::Builder::new().prefix("keys").tempdir_in(tmp).unwrap();
    let presses = run_tour(dir.path());
    let table = || presses.iter().map(|p| format!("{p:?}")).collect::<Vec<_>>().join("\n");

    // Never cut off by the edge of the scrolling area.
    assert!(presses.iter().all(|p| p.1 != "cut"), "a control was left partly out of view:\n{}", table());
    for step in ["drive", "plan", "results", "save", "results-back"] {
        assert!(presses.iter().any(|p| p.0 == step), "the tour never got to {step}:\n{}", table());
    }
    // In the found files, once Tab is in the grid it stays there for the rest of the 40
    // presses (there are far more cards than that): it doesn't skip the
    // rows not yet on screen and jump to the buttons below.
    let results: Vec<_> = presses.iter().filter(|p| p.0 == "results").collect();
    let first = results.iter().position(|p| p.1 == "in").expect("Tab never reached a card");
    assert!(results[first..].iter().all(|p| p.1 == "in"), "Tab left the grid:\n{}", table());
    // That's past the first screen: about 8 cards fit in this window.
    assert!(results.len() - first >= 20, "{}", table());
}
