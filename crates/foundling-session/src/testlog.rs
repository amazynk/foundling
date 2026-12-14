//! For tests: catch what the session logs.

use std::sync::{Mutex, Once};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("foundling")
    }

    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            crate::control::lock(&LINES).push(format!("{} {}: {}", r.level(), r.target(), r.args()));
        }
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Start catching log lines (once per test binary).
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&CAPTURE).is_ok() {
            log::set_max_level(log::LevelFilter::Debug);
        }
    });
}

/// Every line caught so far (from every test running in this binary).
pub fn lines() -> Vec<String> {
    crate::control::lock(&LINES).clone()
}

/// The lines that contain `needle`.
pub fn matching(needle: &str) -> Vec<String> {
    lines().into_iter().filter(|l| l.contains(needle)).collect()
}
