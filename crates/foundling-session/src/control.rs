//! Pausing, stopping, and riding out a drive that's unplugged mid-job.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use foundling_api::Event;
use foundling_block::{BlockSource, ReadError, SharedSource};

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The job's way to the window. Closed when the job is released, so a
/// job that is still winding down can't talk over the next one.
#[derive(Debug, Clone)]
pub struct Events {
    tx: Sender<Event>,
    open: Arc<AtomicBool>,
}

impl Events {
    pub fn new(tx: Sender<Event>) -> Self {
        Self { tx, open: Arc::new(AtomicBool::new(true)) }
    }

    pub fn send(&self, e: Event) {
        if self.open.load(Ordering::SeqCst) {
            let _ = self.tx.send(e);
        }
    }

    pub fn close(&self) {
        self.open.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Default)]
struct State {
    paused: bool,
    stop: bool,
    gone: bool,
    /// Time spent waiting (paused or drive gone), for honest ETAs.
    blocked: Duration,
}

/// Shared between the session and a running job.
#[derive(Debug)]
pub struct Control {
    st: Mutex<State>,
    cv: Condvar,
    events: Events,
}

impl Control {
    pub fn new(events: Events) -> Self {
        Self { st: Mutex::new(State::default()), cv: Condvar::new(), events }
    }

    /// Called from progress callbacks: waits while paused or while the
    /// drive is gone, and says to stop when asked to.
    pub fn checkpoint(&self) -> ControlFlow<()> {
        let mut st = lock(&self.st);
        let mut since = None;
        while (st.paused || st.gone) && !st.stop {
            since.get_or_insert_with(Instant::now);
            st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        if let Some(t) = since {
            st.blocked += t.elapsed();
        }
        if st.stop { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    }

    pub fn blocked(&self) -> Duration {
        lock(&self.st).blocked
    }

    /// Returns whether anything changed.
    pub fn pause(&self) -> bool {
        let mut st = lock(&self.st);
        let changed = !st.paused && !st.stop;
        st.paused = true;
        changed
    }

    pub fn resume(&self) -> bool {
        let mut st = lock(&self.st);
        let changed = st.paused;
        st.paused = false;
        self.cv.notify_all();
        changed
    }

    pub fn stop(&self) {
        lock(&self.st).stop = true;
        self.cv.notify_all();
    }

    pub fn stopped(&self) -> bool {
        lock(&self.st).stop
    }

    pub fn is_gone(&self) -> bool {
        lock(&self.st).gone
    }

    /// The drive disappeared. Tells the window once.
    pub fn set_gone(&self) {
        let newly = {
            let mut st = lock(&self.st);
            !std::mem::replace(&mut st.gone, true)
        };
        if newly {
            self.events.send(Event::DriveGone);
        }
    }

    /// The drive is back. Tells the window and wakes the job.
    pub fn set_back(&self) {
        let was = {
            let mut st = lock(&self.st);
            std::mem::replace(&mut st.gone, false)
        };
        self.cv.notify_all();
        if was {
            self.events.send(Event::DriveBack);
        }
    }

    /// Sleep up to `d`, waking early on any change.
    pub fn wait(&self, d: Duration) {
        let st = lock(&self.st);
        let _ = self.cv.wait_timeout(st, d);
    }
}

/// Finds the drive again after it went away.
pub trait Reconnect: Send + Sync + std::fmt::Debug {
    /// Whether the drive still seems to be attached.
    fn present(&self) -> bool;
    /// Open the drive again, wherever it is now.
    fn reopen(&self) -> Option<SharedSource>;
}

/// Whether an I/O error means the drive went away (unplugged, card
/// pulled), as opposed to a bad spot on it. Same rule as the imager's.
pub fn source_gone(e: &std::io::Error) -> bool {
    // ENXIO, ENODEV, ENOMEDIUM.
    matches!(e.raw_os_error(), Some(6 | 19 | 123)) || e.kind() == std::io::ErrorKind::NotFound
}

/// A drive that may be unplugged and plugged back in while it's read.
///
/// A read that fails because the drive went away doesn't fail: the job is
/// told the drive is gone, waits, and the read is retried on the drive
/// once it's back. Only a stop gives up, and then the read fails as it
/// would have.
#[derive(Debug)]
pub struct Resilient {
    inner: RwLock<SharedSource>,
    len: u64,
    sector: u32,
    ctl: Arc<Control>,
    rc: Box<dyn Reconnect>,
    reopen: Mutex<()>,
    generation: AtomicU64,
}

impl Resilient {
    pub fn new(src: SharedSource, ctl: Arc<Control>, rc: Box<dyn Reconnect>) -> Self {
        Self {
            len: src.len(),
            sector: src.sector_size(),
            inner: RwLock::new(src),
            ctl,
            rc,
            reopen: Mutex::new(()),
            generation: AtomicU64::new(0),
        }
    }

    fn current(&self) -> SharedSource {
        self.inner.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// If the drive is gone and can be found again, switch to it.
    pub fn try_reopen(&self) -> bool {
        let _g = lock(&self.reopen);
        if !self.ctl.is_gone() {
            return true;
        }
        match self.rc.reopen() {
            Some(s) if s.len() == self.len => {
                *self.inner.write().unwrap_or_else(PoisonError::into_inner) = s;
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.ctl.set_back();
                log::info!("the drive is back; carrying on");
                true
            }
            Some(s) => {
                log::warn!("a drive came back but is {} bytes, not {}: not the same drive", s.len(), self.len);
                false
            }
            None => false,
        }
    }

    /// Make sure this drive can be read: if what it was opened as no longer
    /// reads (it was unplugged), find it again and switch to it. Unlike
    /// [`Resilient::try_reopen`] this leaves the job's gone/back state
    /// alone: for storage made of several drives, the caller says it's back
    /// once every drive is.
    pub fn reconnect(&self) -> bool {
        let _g = lock(&self.reopen);
        let mut probe = vec![0u8; self.sector.max(512) as usize];
        if self.len >= probe.len() as u64 && self.current().read_at(0, &mut probe).is_ok() {
            return true;
        }
        match self.rc.reopen() {
            Some(s) if s.len() == self.len => {
                *self.inner.write().unwrap_or_else(PoisonError::into_inner) = s;
                self.generation.fetch_add(1, Ordering::SeqCst);
                log::info!("a drive of the storage is back");
                true
            }
            Some(s) => {
                log::warn!("a drive came back but is {} bytes, not {}: not the same drive", s.len(), self.len);
                false
            }
            None => false,
        }
    }

    /// Wait for the drive to come back. False if the job was stopped first.
    fn wait_for_drive(&self) -> bool {
        loop {
            if self.try_reopen() {
                return true;
            }
            if self.ctl.stopped() {
                return false;
            }
            self.ctl.wait(Duration::from_millis(500));
        }
    }
}

impl BlockSource for Resilient {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        loop {
            let generation = self.generation.load(Ordering::SeqCst);
            let err = match self.current().read_at(offset, buf) {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            let gone = match &err {
                ReadError::Io { source, .. } => source_gone(source) || !self.rc.present(),
                ReadError::BadSector { .. } => !self.rc.present(),
                _ => false,
            };
            if !gone {
                return Err(err);
            }
            if self.generation.load(Ordering::SeqCst) != generation {
                continue; // someone already reconnected; try again
            }
            if !self.ctl.is_gone() {
                log::warn!("reading at {offset} failed because the drive went away ({err}); waiting for it");
            }
            self.ctl.set_gone();
            if !self.wait_for_drive() {
                return Err(err);
            }
        }
    }

    fn describe(&self) -> String {
        self.current().describe()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_block::MemSource;

    /// A drive that's "unplugged" until `back` is set.
    #[derive(Debug)]
    struct Unplugged {
        len: u64,
    }

    impl BlockSource for Unplugged {
        fn len(&self) -> u64 {
            self.len
        }
        fn read_at(&self, offset: u64, _: &mut [u8]) -> Result<(), ReadError> {
            Err(ReadError::Io { offset, source: std::io::Error::from_raw_os_error(19) })
        }
        fn describe(&self) -> String {
            "unplugged".into()
        }
    }

    #[derive(Debug)]
    struct Plug {
        data: Vec<u8>,
        back: Arc<AtomicBool>,
    }

    impl Reconnect for Plug {
        fn present(&self) -> bool {
            self.back.load(Ordering::SeqCst)
        }
        fn reopen(&self) -> Option<SharedSource> {
            self.present().then(|| Arc::new(MemSource::new(self.data.clone())) as SharedSource)
        }
    }

    #[test]
    fn waits_for_the_drive_and_carries_on() {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctl = Arc::new(Control::new(Events::new(tx)));
        let data: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
        let back = Arc::new(AtomicBool::new(false));
        let src = Arc::new(Unplugged { len: data.len() as u64 });
        let r = Arc::new(Resilient::new(src, ctl.clone(), Box::new(Plug { data: data.clone(), back: back.clone() })));
        let reader = {
            let r = r.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 16];
                r.read_at(100, &mut buf).map(|()| buf.to_vec())
            })
        };
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Event::DriveGone);
        assert!(ctl.is_gone());
        // A job's checkpoint blocks meanwhile.
        let blocked = {
            let ctl = ctl.clone();
            std::thread::spawn(move || ctl.checkpoint())
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!blocked.is_finished());
        back.store(true, Ordering::SeqCst);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Event::DriveBack);
        assert_eq!(reader.join().unwrap().unwrap(), data[100..116]);
        assert_eq!(blocked.join().unwrap(), ControlFlow::Continue(()));
    }

    /// One disk of a RAID 0 is unplugged mid-search: the read waits, the
    /// disk comes back, each disk is reconnected and the read carries on.
    #[test]
    fn a_member_disk_unplugged_and_back_carries_on() {
        use foundling_raid::{Geometry, Level, MdArray};
        let (tx, rx) = std::sync::mpsc::channel();
        let ctl = Arc::new(Control::new(Events::new(tx)));
        let chunk = 4096usize;
        let disk = |seed: u8| -> Vec<u8> { (0..8 * chunk).map(|i| (i as u8).wrapping_mul(7) ^ seed).collect() };
        let (a, b) = (disk(1), disk(2));
        let back = Arc::new(AtomicBool::new(false));
        let first = Arc::new(Resilient::new(
            Arc::new(MemSource::new(a.clone())),
            ctl.clone(),
            Box::new(Plug { data: a.clone(), back: Arc::new(AtomicBool::new(true)) }),
        ));
        let second = Arc::new(Resilient::new(
            Arc::new(Unplugged { len: b.len() as u64 }),
            ctl.clone(),
            Box::new(Plug { data: b.clone(), back: back.clone() }),
        ));
        let geo = Geometry {
            level: Level::Raid0,
            layout: 0,
            chunk: chunk as u64,
            raid_disks: 2,
            dev_bytes: b.len() as u64,
            member_bytes: vec![a.len() as u64, b.len() as u64],
            raid0_layout_known: false,
        };
        let members: Vec<Option<SharedSource>> = vec![Some(first.clone()), Some(second.clone())];
        let array = Arc::new(MdArray::new(geo, members, "test".into()).unwrap());
        let reader = {
            let array = array.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 2 * chunk];
                array.read_at(0, &mut buf).map(|()| buf)
            })
        };
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Event::DriveGone);
        assert!(!second.reconnect(), "not back yet");
        back.store(true, Ordering::SeqCst);
        // What the session does when every disk is in the list again.
        assert!(first.reconnect() && second.reconnect());
        ctl.set_back();
        let got = reader.join().unwrap().unwrap();
        assert_eq!(&got[..chunk], &a[..chunk]);
        assert_eq!(&got[chunk..], &b[..chunk]);
    }

    #[test]
    fn stop_gives_up_waiting() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctl = Arc::new(Control::new(Events::new(tx)));
        let back = Arc::new(AtomicBool::new(false));
        let src = Arc::new(Unplugged { len: 512 });
        let r = Arc::new(Resilient::new(src, ctl.clone(), Box::new(Plug { data: vec![0; 512], back })));
        let reader = {
            let r = r.clone();
            std::thread::spawn(move || r.read_at(0, &mut [0u8; 8]).is_err())
        };
        std::thread::sleep(Duration::from_millis(100));
        ctl.stop();
        assert!(reader.join().unwrap());
        assert_eq!(ctl.checkpoint(), ControlFlow::Break(()));
    }

    #[test]
    fn pause_blocks_until_resumed() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctl = Arc::new(Control::new(Events::new(tx)));
        assert!(ctl.pause());
        assert!(!ctl.pause());
        let t = {
            let ctl = ctl.clone();
            std::thread::spawn(move || ctl.checkpoint())
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!t.is_finished());
        assert!(ctl.resume());
        assert_eq!(t.join().unwrap(), ControlFlow::Continue(()));
        assert!(ctl.blocked() >= Duration::from_millis(50));
    }
}
