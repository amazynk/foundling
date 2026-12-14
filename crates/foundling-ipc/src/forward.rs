//! The helper's log goes to the window.
//!
//! The helper runs as root, and the run's log belongs to the person, so the
//! helper never writes a log file. Instead every `log` record (the
//! session's, this crate's, the helper's own) becomes an
//! [`Event::Log`] on the same stream as every other event, and the window
//! writes it into its log. Lines logged before the window is connected
//! wait in a small buffer (warnings and errors go to stderr too, in case it
//! never is).

use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, PoisonError};

use foundling_api::{Event, LogLevel};

/// Lines kept while no window is connected.
const EARLY_LINES: usize = 500;

#[derive(Debug, Default)]
struct Sink {
    tx: Option<Sender<Event>>,
    early: Vec<Event>,
    dropped: usize,
}

#[derive(Debug)]
struct Forward {
    sink: Mutex<Sink>,
}

static FORWARD: Forward = Forward { sink: Mutex::new(Sink { tx: None, early: Vec::new(), dropped: 0 }) };

fn sink() -> MutexGuard<'static, Sink> {
    FORWARD.sink.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `foundling_session::job` → `session::job`.
pub fn component(target: &str) -> String {
    target.strip_prefix("foundling_").unwrap_or(target).to_string()
}

pub fn level(l: log::Level) -> LogLevel {
    match l {
        log::Level::Error => LogLevel::Error,
        log::Level::Warn => LogLevel::Warn,
        log::Level::Info => LogLevel::Info,
        log::Level::Debug => LogLevel::Debug,
        log::Level::Trace => LogLevel::Trace,
    }
}

/// Foundling's own crates log down to debug; everything else (libraries)
/// only warnings and errors.
pub fn wanted(target: &str, l: log::Level) -> bool {
    if target.starts_with("foundling") { l <= log::Level::Debug } else { l <= log::Level::Warn }
}

impl log::Log for Forward {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        wanted(m.target(), m.level())
    }

    fn log(&self, r: &log::Record<'_>) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let e = Event::Log { level: level(r.level()), component: component(r.target()), message: r.args().to_string() };
        let mut s = sink();
        if let Some(tx) = &s.tx
            && tx.send(e.clone()).is_ok()
        {
            return;
        }
        // No window (yet, or any more): keep it, and say warnings on
        // stderr, which the window logs if the helper never gets as far as
        // connecting. Never stdout: under pkexec that is the channel.
        if let Event::Log { level, component, message } = &e
            && *level <= LogLevel::Warn
        {
            eprintln!("foundling-helper: {} {component}: {message}", level.as_str());
        }
        if s.early.len() < EARLY_LINES {
            s.early.push(e);
        } else {
            s.dropped += 1;
        }
    }

    fn flush(&self) {}
}

/// Send every `log` record of this process to the window, once one is
/// connected. Call once, first thing in `main`. False if another logger
/// was installed already.
pub fn install_forwarding_logger() -> bool {
    if log::set_logger(&FORWARD).is_err() {
        return false;
    }
    log::set_max_level(log::LevelFilter::Debug);
    true
}

/// From now on, log lines go to `tx` (lines kept so far go first).
pub(crate) fn attach(tx: Sender<Event>) {
    let mut s = sink();
    let early = std::mem::take(&mut s.early);
    let dropped = std::mem::take(&mut s.dropped);
    for e in early {
        let _ = tx.send(e);
    }
    if dropped > 0 {
        let _ = tx.send(Event::Log {
            level: LogLevel::Warn,
            component: "ipc::forward".into(),
            message: format!(
                "{dropped} early log lines were dropped (more than {EARLY_LINES} before the window connected)"
            ),
        });
    }
    s.tx = Some(tx);
}

/// Stop sending to the window (its stream is about to close). Warnings and
/// errors after this go to stderr.
pub(crate) fn detach() {
    sink().tx = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_levels() {
        assert_eq!(component("foundling_session::job"), "session::job");
        assert_eq!(component("rfd"), "rfd");
        assert!(wanted("foundling_session::job", log::Level::Debug));
        assert!(!wanted("foundling_session::job", log::Level::Trace));
        assert!(!wanted("zbus::conn", log::Level::Info));
        assert!(wanted("zbus::conn", log::Level::Warn));
        assert_eq!(level(log::Level::Warn), LogLevel::Warn);
    }
}
