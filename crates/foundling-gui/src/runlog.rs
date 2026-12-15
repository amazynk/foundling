//! The log of this run: an optional file in the person's own log folder,
//! and the latest lines in memory for the "Get help" sheet.
//!
//! Only the window writes it, because it runs as the person: the helper
//! (root) sends its lines here as `Event::Log`, and an in-process session
//! logs straight into the same logger. Startup searches stay in memory.
//!
//! | System | Logs | Config | State |
//! |---|---|---|---|
//! | Linux | `$XDG_STATE_HOME/foundling/logs` | `$XDG_CONFIG_HOME/foundling` | `$XDG_STATE_HOME/foundling` |
//! | macOS | `~/Library/Logs/Foundling` | `~/Library/Application Support/Foundling` | `~/Library/Application Support/Foundling` |
//! | Windows | `%LOCALAPPDATA%\Foundling\logs` | `%LOCALAPPDATA%\Foundling` | `%LOCALAPPDATA%\Foundling` |
//!
//! `FOUNDLING_LOG_DIR` points logs somewhere else (and, unless
//! `FOUNDLING_CONFIG_DIR` / `FOUNDLING_STATE_DIR` are set, isolates
//! settings, resume checkpoints, and the instance lock there too). The
//! newest [`KEEP_RUNS`] files are kept. Each line is
//! `[+elapsed wall-clock-UTC] LEVEL component: message`.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use foundling_api::LogLevel;

/// Log files kept, one per run.
pub const KEEP_RUNS: usize = 20;
/// Lines kept in memory for the dialog.
pub const MEMORY_LINES: usize = 5000;

/// Where this person's logs go.
pub fn log_dir() -> Option<PathBuf> {
    if let Some(d) = env_dir("FOUNDLING_LOG_DIR") {
        return Some(d);
    }
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("Foundling").join("logs"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library/Logs/Foundling"))
    } else {
        linux_state_dir().map(|d| d.join("logs"))
    }
}

/// Where this person's settings live (`settings.txt`).
///
/// Honors `FOUNDLING_CONFIG_DIR`, or inherits `FOUNDLING_LOG_DIR` so tests
/// and demo runs that isolate logs stay completely isolated.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(d) = env_dir("FOUNDLING_CONFIG_DIR").or_else(|| env_dir("FOUNDLING_LOG_DIR")) {
        return Some(d);
    }
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("Foundling"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library/Application Support/Foundling"))
    } else {
        env_dir("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| env_dir("HOME").map(|h| h.join(".config")))
            .map(|d| d.join("foundling"))
    }
}

/// Where this person's runtime state lives (resume checkpoints and the
/// single-instance lock).
///
/// Honors `FOUNDLING_STATE_DIR`, or inherits `FOUNDLING_LOG_DIR` for
/// isolated test and demo runs.
pub fn state_dir() -> Option<PathBuf> {
    if let Some(d) = env_dir("FOUNDLING_STATE_DIR").or_else(|| env_dir("FOUNDLING_LOG_DIR")) {
        return Some(d);
    }
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|d| d.join("Foundling"))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library/Application Support/Foundling"))
    } else {
        linux_state_dir()
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn linux_state_dir() -> Option<PathBuf> {
    env_dir("XDG_STATE_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| env_dir("HOME").map(|h| h.join(".local/state")))
        .map(|d| d.join("foundling"))
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Date and time (UTC) parts of a moment.
fn parts(t: SystemTime) -> (i64, u32, u32, u64, u64, u64, u32) {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (y, mo, da) = civil_from_days((secs / 86_400) as i64);
    let s = secs % 86_400;
    (y, mo, da, s / 3600, s / 60 % 60, s % 60, d.subsec_millis())
}

/// `2026-11-11 14:02:11.123Z`.
pub fn wall_clock(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, ms) = parts(t);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// `foundling-2026-11-11_14-02-11.log`: sorts oldest first.
pub fn file_name(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = parts(t);
    format!("foundling-{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}.log")
}

/// One line of the log. Lines after the first of a multi-line message
/// are indented, so every entry starts with `[`.
pub fn format_line(elapsed: Duration, wall: SystemTime, level: LogLevel, component: &str, message: &str) -> String {
    let mut out =
        format!("[+{:>9.3}s {}] {:<5} {component}: ", elapsed.as_secs_f64(), wall_clock(wall), level.as_str());
    for (i, l) in message.trim_end().lines().enumerate() {
        if i > 0 {
            out.push_str("\n    ");
        }
        out.push_str(l);
    }
    out
}

/// The log files in `dir`, oldest first.
pub fn runs_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("foundling-") && n.ends_with(".log"))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Remove old runs so that `keep` remain. Returns what couldn't be removed.
pub fn prune(dir: &Path, keep: usize) -> Vec<String> {
    let runs = runs_in(dir);
    let extra = runs.len().saturating_sub(keep);
    runs[..extra]
        .iter()
        .filter_map(|p| std::fs::remove_file(p).err().map(|e| format!("couldn't remove old log {}: {e}", p.display())))
        .collect()
}

/// Make the folder (private to this person) and a new file for this run,
/// keeping the newest [`KEEP_RUNS`] - 1 earlier ones.
pub fn create_run_file(dir: &Path, now: SystemTime) -> std::io::Result<(PathBuf, File, Vec<String>)> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    let problems = prune(dir, KEEP_RUNS - 1);
    let base = file_name(now);
    let stem = base.trim_end_matches(".log").to_string();
    for n in 1..100 {
        let path = if n == 1 { dir.join(&base) } else { dir.join(format!("{stem}-{n}.log")) };
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        match o.open(&path) {
            Ok(f) => return Ok((path, f, problems)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many log files with the same start time"))
}

#[derive(Debug, Default)]
struct Inner {
    memory_only: bool,
    deferred: Option<PathBuf>,
    file: Option<File>,
    path: Option<PathBuf>,
    /// Why there is no file, if there isn't one.
    file_error: Option<String>,
    lines: VecDeque<String>,
    total: usize,
    /// Errors logged by the save dialog's library (it couldn't show one).
    dialog_errors: u64,
}

/// The run's log.
#[derive(Debug)]
pub struct RunLog {
    start: Instant,
    inner: Mutex<Inner>,
    /// Also say warnings and errors on stderr.
    echo: bool,
}

impl RunLog {
    /// A log writing into a new file in `dir` (or only into memory, when
    /// `dir` is `None` or the file can't be made).
    pub fn new(dir: Option<&Path>, echo: bool) -> Self {
        let mut inner = Inner::default();
        let mut problems = Vec::new();
        match dir {
            Some(d) => match create_run_file(d, SystemTime::now()) {
                Ok((path, file, p)) => {
                    inner.file = Some(file);
                    inner.path = Some(path);
                    problems = p;
                }
                Err(e) => inner.file_error = Some(format!("couldn't create a log file in {}: {e}", d.display())),
            },
            None => inner.file_error = Some("no folder for logs (HOME / LOCALAPPDATA isn't set)".into()),
        }
        let log = Self { start: Instant::now(), inner: Mutex::new(inner), echo };
        for p in problems {
            log.add(LogLevel::Warn, "gui::runlog", &p);
        }
        log
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add one entry.
    pub fn add(&self, level: LogLevel, component: &str, message: &str) {
        let line = format_line(self.start.elapsed(), SystemTime::now(), level, component, message);
        if self.echo && level <= LogLevel::Warn {
            eprintln!("{line}");
        }
        let mut g = self.inner();
        if component.starts_with("rfd") && level == LogLevel::Error {
            g.dialog_errors += 1;
        }
        if !g.memory_only
            && let Some(f) = &mut g.file
        {
            // One write per line, unbuffered: a crash loses nothing.
            let mut buf = line.clone().into_bytes();
            buf.push(b'\n');
            if let Err(e) = f.write_all(&buf) {
                let path = g.path.clone();
                g.file = None;
                g.file_error = Some(format!("writing the log file {path:?} failed: {e}"));
            }
        }
        g.total += 1;
        g.lines.push_back(line);
        while g.lines.len() > MEMORY_LINES {
            g.lines.pop_front();
        }
    }

    /// The file, if there is one.
    pub fn path(&self) -> Option<PathBuf> {
        let g = self.inner();
        if g.memory_only { None } else { g.path.clone() }
    }

    /// Wait until the source is known before creating or pruning log files.
    /// A system search must never be flushed to a later run's disk log.
    pub fn set_source(&self, system: Option<bool>) {
        let mut g = self.inner();
        g.memory_only = system == Some(true);
        if system.is_none() {
            return;
        }
        let Some(dir) = g.deferred.take() else {
            return;
        };
        if g.memory_only {
            return;
        }
        match create_run_file(&dir, SystemTime::now()) {
            Ok((path, mut file, problems)) => {
                for line in g.lines.iter().chain(&problems) {
                    if let Err(e) = writeln!(file, "{line}") {
                        g.file_error = Some(e.to_string());
                        return;
                    }
                }
                g.file = Some(file);
                g.path = Some(path);
            }
            Err(e) => g.file_error = Some(e.to_string()),
        }
    }

    pub fn memory_only(&self) -> bool {
        self.inner().memory_only
    }

    /// Why there is no file.
    pub fn file_error(&self) -> Option<String> {
        self.inner().file_error.clone()
    }

    /// The last `max` entries, and how many there are in all.
    pub fn tail(&self, max: usize) -> (String, usize) {
        let g = self.inner();
        let skip = g.lines.len().saturating_sub(max);
        let text: Vec<&str> = g.lines.iter().skip(skip).map(String::as_str).collect();
        (text.join("\n"), g.total)
    }

    /// The whole log: the file if there is one, else what's in memory.
    pub fn full_text(&self) -> String {
        if let Some(p) = self.path()
            && let Ok(t) = std::fs::read_to_string(&p)
        {
            return t;
        }
        self.tail(MEMORY_LINES).0
    }

    pub fn dialog_errors(&self) -> u64 {
        self.inner().dialog_errors
    }
}

static LOG: OnceLock<RunLog> = OnceLock::new();

/// The run's log (in memory only until [`init`] made the file).
pub fn get() -> &'static RunLog {
    LOG.get_or_init(|| RunLog::new(None, true))
}

/// `foundling_gui::app` → `gui::app`.
fn component(target: &str) -> &str {
    target.strip_prefix("foundling_").unwrap_or(target)
}

fn level(l: log::Level) -> LogLevel {
    match l {
        log::Level::Error => LogLevel::Error,
        log::Level::Warn => LogLevel::Warn,
        log::Level::Info => LogLevel::Info,
        log::Level::Debug => LogLevel::Debug,
        log::Level::Trace => LogLevel::Trace,
    }
}

#[derive(Debug)]
struct Logger;

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        // Foundling's own crates down to debug; libraries (Slint, winit,
        // the dialog) only warnings and errors.
        if m.target().starts_with("foundling") { m.level() <= log::Level::Debug } else { m.level() <= log::Level::Warn }
    }

    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            get().add(level(r.level()), component(r.target()), &r.args().to_string());
        }
    }

    fn flush(&self) {}
}

static LOGGER: Logger = Logger;

/// A line the helper sent (`Event::Log`).
pub fn from_helper(level: LogLevel, component: &str, message: &str) {
    let c = if component.is_empty() { "helper".to_string() } else { format!("helper/{component}") };
    get().add(level, &c, message);
}

/// Start in memory, take over the `log` macros, and log panics.
/// Call once, first thing.
pub fn init() -> &'static RunLog {
    let log = init_in(None);
    let mut g = log.inner();
    g.deferred = log_dir();
    if g.deferred.is_some() {
        g.file_error = None;
    }
    log
}

/// [`init`] with the log in `dir`.
pub fn init_in(dir: Option<PathBuf>) -> &'static RunLog {
    let log = LOG.get_or_init(|| RunLog::new(dir.as_deref(), true));
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let at = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
        let p = info.payload();
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        get().add(LogLevel::Error, "panic", &format!("PANIC in thread {thread}{at}: {msg}\n{bt}"));
        previous(info);
    }));
    log
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn lines_have_time_level_component_and_values() {
        let wall = SystemTime::UNIX_EPOCH + Duration::from_millis(1_794_405_731_123);
        let l =
            format_line(Duration::from_millis(12_345), wall, LogLevel::Warn, "session::job", "read failed\nat 4096");
        assert_eq!(l, "[+   12.345s 2026-11-11 14:02:11.123Z] WARN  session::job: read failed\n    at 4096");
        assert_eq!(file_name(wall), "foundling-2026-11-11_14-02-11.log");
    }

    #[test]
    fn a_file_per_run_and_only_the_newest_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("deep/logs");
        for i in 0..25u64 {
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i * 60);
            create_run_file(&logs, t).unwrap();
        }
        let runs = runs_in(&logs);
        assert_eq!(runs.len(), KEEP_RUNS);
        // The oldest went first.
        assert!(runs[0].ends_with(file_name(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + 5 * 60))));
        // Same second twice: a second name, not an overwrite.
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let (a, _, _) = create_run_file(&logs, t).unwrap();
        let (b, _, _) = create_run_file(&logs, t).unwrap();
        assert_ne!(a, b);
        assert!(b.to_string_lossy().ends_with("-2.log"), "{b:?}");
        assert_eq!(runs_in(&logs).len(), KEEP_RUNS);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&logs).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&b).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Other files are left alone.
        std::fs::write(logs.join("notes.txt"), "x").unwrap();
        prune(&logs, 1);
        assert!(logs.join("notes.txt").exists());
    }

    #[test]
    fn deciding_or_using_the_startup_drive_never_creates_a_log() {
        let dir = tempfile::tempdir().unwrap();
        for system in [true, false] {
            let log = RunLog::new(None, false);
            log.inner().deferred = Some(dir.path().to_owned());
            log.add(LogLevel::Info, "test", "before choosing");
            log.set_source(None);
            assert!(log.path().is_none());
            log.set_source(Some(system));
            log.add(LogLevel::Info, "test", "after choosing");
            if system {
                log.set_source(Some(false));
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
            } else {
                let text = std::fs::read_to_string(log.path().unwrap()).unwrap();
                assert!(text.contains("before choosing") && text.contains("after choosing"));
            }
        }
    }

    #[test]
    fn the_log_goes_to_the_file_and_to_memory() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(Some(dir.path()), false);
        log.add(LogLevel::Info, "gui::app", "started");
        log.add(LogLevel::Warn, "helper/session::job", "read failed at 4096: Input/output error (os error 5)");
        let text = std::fs::read_to_string(log.path().unwrap()).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("] INFO  gui::app: started\n"), "{text}");
        assert!(text.contains("WARN  helper/session::job: read failed at 4096"), "{text}");
        let (tail, total) = log.tail(1);
        assert_eq!(total, 2);
        assert!(tail.contains("read failed") && !tail.contains("started"));
        assert_eq!(log.full_text(), text);
        for i in 0..MEMORY_LINES + 10 {
            log.add(LogLevel::Debug, "x", &i.to_string());
        }
        let (tail, total) = log.tail(usize::MAX);
        assert_eq!(total, MEMORY_LINES + 12);
        assert_eq!(tail.lines().count(), MEMORY_LINES);
    }

    #[test]
    fn without_a_folder_it_still_keeps_lines() {
        let log = RunLog::new(None, false);
        log.add(LogLevel::Error, "rfd", "no portal");
        assert!(log.path().is_none());
        assert!(log.file_error().is_some());
        assert_eq!(log.dialog_errors(), 1);
        assert!(log.full_text().contains("ERROR rfd: no portal"));
    }
}
