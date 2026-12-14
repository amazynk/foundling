//! Catching what Foundling logs, for tests that check the log explains
//! itself (and never holds a secret).
//!
//! The `log` crate has one logger per process, so each test binary shares
//! these lines across its tests: look for something only your test logs.

use std::sync::{Mutex, Once};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("foundling")
    }

    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let line = format!("{} {}: {}", r.level(), r.target(), r.args());
            LINES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(line);
        }
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Start catching every level, `trace` included (once per test binary).
/// Does nothing if another logger is already installed.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&CAPTURE).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
    });
}

/// Every line caught so far, as `LEVEL target: message`.
pub fn lines() -> Vec<String> {
    LINES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// The lines that contain every one of `needles`.
pub fn matching(needles: &[&str]) -> Vec<String> {
    lines().into_iter().filter(|l| needles.iter().all(|n| l.contains(n))).collect()
}
