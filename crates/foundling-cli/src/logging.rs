//! CLI verbosity (`-v` / `-q`) and optional log-file output (`--log-file`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use clap::ArgAction;
use log::{Level, LevelFilter, Log, Metadata, Record};

static QUIET: AtomicBool = AtomicBool::new(false);

/// Global verbosity and logging flags accepted by every subcommand.
#[derive(clap::Args, Debug, Default, Clone)]
pub struct LogArgs {
    /// Show diagnostic log messages on stderr (repeat for more detail: -v, -vv, -vvv).
    #[arg(long, short = 'v', action = ArgAction::Count, global = true)]
    pub verbose: u8,
    /// Suppress progress spinners and informational notes on stderr.
    #[arg(long, short = 'q', global = true, conflicts_with = "verbose")]
    pub quiet: bool,
    /// Write diagnostic logs to a file.
    #[arg(long, value_name = "PATH", global = true)]
    pub log_file: Option<PathBuf>,
}

/// Whether `--quiet` (or `--json`, when enabled) should keep stderr quiet.
pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Set the process-wide quiet flag.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Count successful logical source reads only when diagnostics are enabled.
/// Forward the exact errors and sparse ranges that an ordinary scan sees.
#[derive(Debug)]
struct MeteredSource {
    source: foundling_block::SharedSource,
    bytes: std::sync::atomic::AtomicU64,
}

pub fn measure(source: foundling_block::SharedSource) -> foundling_block::SharedSource {
    if log::log_enabled!(log::Level::Info) {
        std::sync::Arc::new(MeteredSource { source, bytes: Default::default() })
    } else {
        source
    }
}

impl foundling_block::BlockSource for MeteredSource {
    fn len(&self) -> u64 {
        self.source.len()
    }
    fn sector_size(&self) -> u32 {
        self.source.sector_size()
    }
    fn describe(&self) -> String {
        self.source.describe()
    }
    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        self.source.known_zeros(offset, len)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), foundling_block::ReadError> {
        self.source.read_at(offset, buf)?;
        self.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for MeteredSource {
    fn drop(&mut self) {
        log::info!("source_bytes_read={}", self.bytes.load(Ordering::Relaxed));
    }
}

struct CliLogger {
    stderr_level: Option<LevelFilter>,
    file: Option<Mutex<File>>,
}

impl Log for CliLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let to_stderr = self.stderr_level.is_some_and(|l| metadata.level() <= l);
        let to_file = self.file.is_some() && metadata.level() <= Level::Debug;
        to_stderr || to_file
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = record.level();
        let target = record.target();
        let line = format!("[{level:<5} {target}] {}\n", record.args());
        if self.stderr_level.is_some_and(|l| level <= l) && !is_quiet() {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Some(lock) = &self.file
            && let Ok(mut f) = lock.lock()
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Some(lock) = &self.file
            && let Ok(mut f) = lock.lock()
        {
            let _ = f.flush();
        }
    }
}

fn open_log_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening log file {}", path.display()))
}

static LOGGER: OnceLock<CliLogger> = OnceLock::new();

/// Configure quiet mode and install the CLI logger when requested.
pub fn init(args: &LogArgs, json_mode: bool) -> Result<()> {
    set_quiet(args.quiet || (json_mode && args.verbose == 0));
    let stderr_level = match args.verbose {
        0 => None,
        1 => Some(LevelFilter::Info),
        2 => Some(LevelFilter::Debug),
        _ => Some(LevelFilter::Trace),
    };
    let file = args.log_file.as_deref().map(open_log_file).transpose()?.map(Mutex::new);
    if stderr_level.is_some() || file.is_some() {
        let max = if file.is_some() {
            stderr_level.map_or(LevelFilter::Debug, |l| l.max(LevelFilter::Debug))
        } else {
            stderr_level.unwrap_or(LevelFilter::Warn)
        };
        let logger = LOGGER.get_or_init(|| CliLogger { stderr_level, file });
        if log::set_logger(logger).is_ok() {
            log::set_max_level(max);
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn source_meter_counts_only_successful_reads() {
    use foundling_block::BlockSource;
    let source = std::sync::Arc::new(foundling_block::MemSource::new(vec![3, 5]));
    let meter = MeteredSource { source, bytes: Default::default() };
    let mut buf = [0; 2];
    assert!(meter.read_at(0, &mut buf).is_ok());
    assert_eq!(buf, [3, 5]);
    assert!(matches!(meter.read_at(1, &mut buf), Err(foundling_block::ReadError::OutOfBounds { .. })));
    assert_eq!(meter.bytes.load(Ordering::Relaxed), 2);
}
