//! Watching how reading the drive goes, so the person hears about it.
//!
//! Every read of the job's drive (or of its copy) goes through [`Watched`].
//! Failed reads are remembered as unreadable areas; a later successful
//! read of part of an area (the engine retries failed chunks in smaller
//! pieces) takes that part back out, so what's left is what really
//! couldn't be read. Reads that take far too long count as slow: a drive
//! that struggles like that is often failing.
//!
//! Whenever it changes, a [`ReadTrouble`] goes to the window, at most
//! about once a second, and once more when the job ends.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use foundling_api::{Event, Message, ReadTrouble};
use foundling_block::{BlockSource, ReadError, SharedSource};

use crate::control::{Control, Events, lock};

/// A single read slower than this counts as slow (time spent paused or
/// waiting for an unplugged drive doesn't count).
const SLOW: Duration = Duration::from_secs(3);
/// When to recommend stopping and copying first.
const STRUGGLING_AREAS: u32 = 100;
const STRUGGLING_SLOW: u32 = 20;
const STRUGGLING_BYTES: u64 = 64 << 20;
const RESEND: Duration = Duration::from_secs(1);
/// Failed and slow reads logged one by one; after that, every
/// [`LOG_EVERY`]th, so a dying drive doesn't fill the log.
const LOG_EACH: u64 = 200;
const LOG_EVERY: u64 = 1000;

/// Whether to log the `n`th (1-based) of something.
fn log_this(n: u64) -> bool {
    n <= LOG_EACH || n.is_multiple_of(LOG_EVERY)
}

/// A failed read, with the OS's own words, for the log.
fn read_error_detail(e: &ReadError) -> String {
    match e {
        ReadError::Io { source, .. } => {
            format!("{e} (kind {:?}, os error {:?})", source.kind(), source.raw_os_error())
        }
        e => e.to_string(),
    }
}

#[derive(Debug, Default)]
struct State {
    /// Unreadable areas, start → end.
    bad: BTreeMap<u64, u64>,
    slow_reads: u32,
    sent: Option<ReadTrouble>,
    last_send: Option<Instant>,
    /// Reading from a copy, or copying: stopping to copy first is moot.
    copying: bool,
    /// For the log: reads that failed, and bytes later read fine on retry.
    failed_reads: u64,
    retried_ok: u64,
    recovered_bytes: u64,
}

impl State {
    fn add(&mut self, start: u64, end: u64) {
        let (mut s, mut e) = (start, end);
        // Merge with anything touching [s, e).
        let touching: Vec<(u64, u64)> =
            self.bad.range(..=e).rev().take_while(|(_, be)| **be >= s).map(|(a, b)| (*a, *b)).collect();
        for (a, b) in touching {
            self.bad.remove(&a);
            s = s.min(a);
            e = e.max(b);
        }
        self.bad.insert(s, e);
    }

    /// Take `start..end` out of the unreadable areas. Returns the bytes
    /// that were in them.
    fn remove(&mut self, start: u64, end: u64) -> u64 {
        let hit: Vec<(u64, u64)> =
            self.bad.range(..end).rev().take_while(|(_, be)| **be > start).map(|(a, b)| (*a, *b)).collect();
        let mut removed = 0;
        for (a, b) in hit {
            removed += b.min(end) - a.max(start);
            self.bad.remove(&a);
            if a < start {
                self.bad.insert(a, start);
            }
            if b > end {
                self.bad.insert(end, b);
            }
        }
        removed
    }

    fn touches(&self, start: u64, end: u64) -> bool {
        self.bad.range(..end).next_back().is_some_and(|(_, &be)| be > start)
    }

    fn trouble(&self) -> Option<ReadTrouble> {
        let unreadable_bytes: u64 = self.bad.iter().map(|(a, b)| b - a).sum();
        let unreadable_areas = self.bad.len() as u32;
        if unreadable_areas == 0 && self.slow_reads == 0 {
            return None;
        }
        let struggling = !self.copying
            && (unreadable_areas >= STRUGGLING_AREAS
                || self.slow_reads >= STRUGGLING_SLOW
                || unreadable_bytes >= STRUGGLING_BYTES);
        let message = if struggling {
            Message::ReadStruggling
        } else if self.copying {
            Message::ReadSkippingWhileCopying
        } else if unreadable_areas == 0 {
            Message::ReadSlow
        } else {
            Message::ReadSkipping
        };
        Some(ReadTrouble { unreadable_bytes, unreadable_areas, slow_reads: self.slow_reads, struggling, message })
    }
}

/// The record of one job's reads, shared by the drive and its copy (both
/// are addressed the same way).
#[derive(Debug)]
pub struct ReadLog {
    st: Mutex<State>,
    events: Events,
}

impl ReadLog {
    pub fn new(events: Events) -> Arc<Self> {
        Arc::new(Self { st: Mutex::new(State::default()), events })
    }

    /// Reading from a copy (or making one) from now on.
    pub fn set_copying(&self, copying: bool) {
        lock(&self.st).copying = copying;
    }

    /// Whether `start..end` (drive offsets) touches an unreadable area.
    pub fn touches(&self, start: u64, end: u64) -> bool {
        lock(&self.st).touches(start, end)
    }

    /// Log how reading went, with the unreadable areas (end of a job).
    pub fn log_summary(&self) {
        let st = lock(&self.st);
        if st.failed_reads == 0 && st.slow_reads == 0 {
            log::info!("reading: every read worked, none was slow");
            return;
        }
        let areas: Vec<String> = st.bad.iter().take(50).map(|(a, b)| format!("{a}..{b} ({} bytes)", b - a)).collect();
        log::warn!(
            "reading: {} reads failed, {} retries read fine again ({} bytes), {} slow reads; {:?}; unreadable areas \
             (first 50 of {}): [{}]",
            st.failed_reads,
            st.retried_ok,
            st.recovered_bytes,
            st.slow_reads,
            st.trouble().map(|t| (t.unreadable_bytes, t.unreadable_areas, t.struggling)),
            st.bad.len(),
            areas.join(", ")
        );
    }

    /// Send the current state if it changed since it was last sent.
    /// `force` ignores the once-a-second limit (end of job).
    pub fn report(&self, force: bool) {
        let mut st = lock(&self.st);
        let Some(t) = st.trouble() else { return };
        // Retries can shrink the unreadable areas, so any change is news.
        let changed = st.sent.as_ref() != Some(&t);
        let due = force || st.last_send.is_none_or(|l| l.elapsed() >= RESEND);
        if changed && due {
            st.sent = Some(t.clone());
            st.last_send = Some(Instant::now());
            drop(st);
            self.events.send(Event::ReadTrouble(t));
        }
    }
}

/// A source whose reads are logged.
#[derive(Debug)]
pub struct Watched {
    inner: SharedSource,
    log: Arc<ReadLog>,
    ctl: Arc<Control>,
}

impl Watched {
    pub fn wrap(inner: SharedSource, log: Arc<ReadLog>, ctl: Arc<Control>) -> SharedSource {
        Arc::new(Self { inner, log, ctl })
    }
}

impl BlockSource for Watched {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let t = Instant::now();
        let blocked = self.ctl.blocked();
        let r = self.inner.read_at(offset, buf);
        let took = t.elapsed().saturating_sub(self.ctl.blocked().saturating_sub(blocked));
        let end = offset.saturating_add(buf.len() as u64);
        {
            let mut st = lock(&self.log.st);
            match &r {
                Ok(()) => {
                    if !st.bad.is_empty() {
                        let back = st.remove(offset, end);
                        if back > 0 {
                            st.retried_ok += 1;
                            st.recovered_bytes += back;
                            let n = st.retried_ok;
                            drop(st);
                            if log_this(n) {
                                log::info!("read {offset}..{end}: retry #{n} worked, {back} bytes readable after all");
                            }
                            st = lock(&self.log.st);
                        }
                    }
                }
                // Past the end, not copied yet, or a stop: not the drive's fault.
                Err(ReadError::OutOfBounds { .. } | ReadError::NotImaged { .. }) => {}
                Err(e) if self.ctl.stopped() => {
                    log::debug!("read {offset}..{end} failed after stop (ignored): {}", read_error_detail(e));
                }
                Err(e) => {
                    st.add(offset, end);
                    st.failed_reads += 1;
                    let n = st.failed_reads;
                    drop(st);
                    if log_this(n) {
                        log::warn!(
                            "read failed #{n}: {offset}..{end} ({} bytes) of {}: {}",
                            buf.len(),
                            self.inner.describe(),
                            read_error_detail(e)
                        );
                    }
                    st = lock(&self.log.st);
                }
            }
            if took >= SLOW {
                st.slow_reads += 1;
                let n = u64::from(st.slow_reads);
                drop(st);
                if log_this(n) {
                    log::warn!("slow read #{n}: {offset}..{end} took {:.1} s", took.as_secs_f64());
                }
            }
        }
        if r.is_err() || took >= SLOW {
            self.log.report(false);
        }
        r
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        self.inner.known_zeros(offset, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_merge_and_shrink_when_retried() {
        let mut s = State::default();
        s.add(0, 1 << 20);
        s.add(1 << 20, 2 << 20); // touching: one area
        assert_eq!(s.bad.len(), 1);
        // Retried sector by sector: all but one sector reads fine.
        s.remove(0, 4096);
        s.remove(4608, 2 << 20);
        assert_eq!(s.bad.iter().collect::<Vec<_>>(), [(&4096, &4608)]);
        let t = s.trouble().unwrap_or_else(|| panic!("trouble"));
        assert_eq!((t.unreadable_bytes, t.unreadable_areas, t.struggling), (512, 1, false));
        assert!(s.touches(4000, 4100));
        assert!(!s.touches(4608, 9000));
    }

    #[test]
    fn nothing_to_say_when_all_reads_work() {
        assert!(State::default().trouble().is_none());
    }

    #[test]
    fn many_areas_mean_struggling_unless_copying() {
        let mut s = State::default();
        for i in 0..u64::from(STRUGGLING_AREAS) {
            s.add(i * 10_000, i * 10_000 + 512);
        }
        let t = s.trouble().unwrap_or_else(|| panic!("trouble"));
        assert!(t.struggling);
        assert!(t.message.to_string().contains("copy it first"));
        s.copying = true;
        let t = s.trouble().unwrap_or_else(|| panic!("trouble"));
        assert!(!t.struggling);
        assert!(t.message.to_string().contains("only has to be read once"));
    }

    #[test]
    fn slow_reads_alone() {
        let s = State { slow_reads: 2, ..State::default() };
        let t = s.trouble().unwrap_or_else(|| panic!("trouble"));
        assert_eq!(t.unreadable_areas, 0);
        assert!(t.message.to_string().contains("slowly"));
    }

    #[test]
    fn bad_sectors_on_a_drive_reach_the_window() {
        use foundling_block::MemSource;
        use foundling_block::sim::FaultySource;
        let (tx, rx) = std::sync::mpsc::channel();
        let events = Events::new(tx);
        let log = ReadLog::new(events.clone());
        let ctl = Arc::new(Control::new(events));
        let disk = FaultySource::new(MemSource::new(vec![7u8; 1 << 20]), vec![8192..8704]);
        let src = Watched::wrap(Arc::new(disk), log.clone(), ctl);
        let mut buf = vec![0u8; 64 * 1024];
        assert!(src.read_at(0, &mut buf).is_err());
        // Retried sector by sector, as the engine does: only one sector fails.
        let mut sector = [0u8; 512];
        for off in (0..65_536u64).step_by(512) {
            let _ = src.read_at(off, &mut sector);
        }
        log.report(true);
        let sent: Vec<ReadTrouble> = rx
            .try_iter()
            .filter_map(|e| match e {
                Event::ReadTrouble(t) => Some(t),
                _ => None,
            })
            .collect();
        let last = sent.last().unwrap_or_else(|| panic!("no ReadTrouble sent"));
        assert_eq!((last.unreadable_bytes, last.unreadable_areas), (512, 1));
        assert!(!last.struggling);
        assert!(log.touches(8192, 8300));
    }

    #[test]
    fn failed_reads_are_logged_with_where_and_why() {
        use foundling_block::MemSource;
        use foundling_block::sim::FaultySource;
        crate::testlog::install();
        let (tx, _rx) = std::sync::mpsc::channel();
        let events = Events::new(tx);
        let log = ReadLog::new(events.clone());
        let ctl = Arc::new(Control::new(events));
        // An odd place, so these lines can be told from other tests'.
        let bad = 3_145_728 + 4096;
        let disk = FaultySource::new(MemSource::new(vec![7u8; 4 << 20]), vec![bad..bad + 512]);
        let src = Watched::wrap(Arc::new(disk), log.clone(), ctl);
        let start = 3_145_728u64;
        let mut buf = vec![0u8; 64 * 1024];
        assert!(src.read_at(start, &mut buf).is_err());
        let mut sector = [0u8; 512];
        for off in (start..start + 65_536).step_by(512) {
            let _ = src.read_at(off, &mut sector);
        }
        log.log_summary();
        let failed = crate::testlog::matching(&format!("{start}..{}", start + 65_536));
        assert!(
            failed
                .iter()
                .any(|l| l.starts_with("WARN") && l.contains("read failed #1") && l.contains(&format!("offset {bad}"))),
            "{failed:#?}"
        );
        let retried = crate::testlog::matching("worked");
        assert!(retried.iter().any(|l| l.contains(&format!("{start}..{}", start + 512))), "{retried:#?}");
        let summary = crate::testlog::matching(&format!("{bad}..{} (512 bytes)", bad + 512));
        assert!(
            summary.iter().any(|l| l.contains("reads failed") && l.contains("retries read fine again")),
            "{summary:#?}"
        );
    }
}
