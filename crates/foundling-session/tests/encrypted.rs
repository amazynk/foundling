//! A search over a real BitLocker volume (Windows-made, from cryptsetup's
//! test suite, with a testkit NTFS written into it with its own keys):
//! the job finds it locked, waits for the key, says a wrong key is wrong,
//! retries, unlocks and finds the deleted file. The key never reaches the
//! log.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Command, DriveId, Event, KeyKind, PROTOCOL_VERSION, Secret, StartScan, UsedSince, WhatHappened,
    WhenHappened,
};

const RK: &str = "235818-357951-253979-013365-241120-245575-342914-591910";
const WAIT: Duration = Duration::from_secs(300);

/// Every log line, to check the key is never in it.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;
static CAPTURE: Capture = Capture;
impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, r: &log::Record<'_>) {
        LINES.lock().unwrap().push(format!("{}", r.args()));
    }
    fn flush(&self) {}
}

fn until(rx: &Receiver<Event>, what: &str, done: impl Fn(&Event) -> bool) -> Vec<Event> {
    let deadline = Instant::now() + WAIT;
    let mut out = Vec::new();
    loop {
        let e = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("no {what}; got {out:#?}"));
        let stop = done(&e);
        out.push(e);
        if stop {
            return out;
        }
    }
}

fn bitlocker_image(path: &std::path::Path) {
    use foundling_testkit::ntfs::{Layout, NtfsImage};
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../foundling-crypt/tests/data/bitlk");
    let mut gz = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(format!("{dir}/bitlk-aes-xts-128.sparse.gz")).unwrap())
        .read_to_end(&mut gz)
        .unwrap();
    let len = u64::from_le_bytes(gz[8..16].try_into().unwrap()) as usize;
    let mut image = vec![0u8; len];
    let mut p = 16;
    while p < gz.len() {
        let off = u64::from_le_bytes(gz[p..p + 8].try_into().unwrap()) as usize;
        let n = u32::from_le_bytes(gz[p + 8..p + 12].try_into().unwrap()) as usize;
        image[off..off + n].copy_from_slice(&gz[p + 12..p + 12 + n]);
        p += 12 + n;
    }
    let locked = foundling_crypt::probe(&foundling_block::MemSource::new(image.clone()), 0).unwrap();
    let mut ntfs = NtfsImage::format(len as u64, 4096, "Windows");
    let docs = ntfs.mkdir(ntfs.root(), "Documents");
    let f = ntfs.add_file(docs, "Report.pdf", &foundling_testkit::pattern::bytes(9, 120_000), Layout::Contiguous);
    ntfs.delete(f);
    assert!(foundling_crypt::testing::bitlocker_fill(&locked, &mut image, ntfs.bytes(), Some(RK)));
    std::fs::write(path, &image).unwrap();
}

#[test]
fn a_locked_bitlocker_drive_asks_for_its_key_and_is_searched() {
    let _ = log::set_logger(&CAPTURE).map(|()| log::set_max_level(log::LevelFilter::Trace));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("laptop.img");
    bitlocker_image(&path);

    let (tx, crx) = channel();
    let (etx, rx) = channel();
    std::thread::spawn(move || foundling_session::serve(crx, etx));
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    until(&rx, "Hello", |e| matches!(e, Event::Hello { .. }));

    let answers =
        Answers { what: WhatHappened::Deleted, when: WhenHappened::Today, used_since: UsedSince::No, matters: vec![] };
    let drive = DriveId(path.clone());
    tx.send(Command::Plan { drive: drive.clone(), answers: answers.clone() }).unwrap();
    let ev = until(&rx, "Plan", |e| matches!(e, Event::Plan(_) | Event::Error { .. }));
    let Some(Event::Plan(plan)) = ev.last() else { panic!("{ev:?}") };
    assert_eq!(plan.file_system.as_deref(), Some("BitLocker"));
    assert!(plan.advice.iter().any(|a| a.to_string().contains("recovery key")), "{:?}", plan.advice);

    tx.send(Command::Start(StartScan {
        drive,
        answers,
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    }))
    .unwrap();
    let ev = until(&rx, "Locked", |e| matches!(e, Event::Locked(_) | Event::Finished { .. } | Event::Error { .. }));
    let Some(Event::Locked(l)) = ev.last() else { panic!("{ev:#?}") };
    assert_eq!((l.scheme.as_str(), l.key), ("BitLocker", KeyKind::RecoveryKey));
    assert!(l.reason.to_string().contains("noise"), "{}", l.reason);
    let v = l.volume;

    tx.send(Command::Unlock { volume: v, key: Secret::new("not the password") }).unwrap();
    let ev = until(&rx, "UnlockFailed", |e| matches!(e, Event::UnlockFailed { .. } | Event::Unlocked { .. }));
    assert!(matches!(ev.last(), Some(Event::UnlockFailed { retry: true, .. })), "{ev:#?}");

    tx.send(Command::Unlock { volume: v, key: Secret::new(RK) }).unwrap();
    let ev = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    assert!(
        ev.iter().any(|e| matches!(e, Event::Unlocked { file_systems, .. } if file_systems == &["NTFS"])),
        "{ev:#?}"
    );
    assert!(
        ev.iter().any(|e| matches!(e, Event::Found { items } if items.iter().any(|i| i.name == "Report.pdf"))),
        "{ev:#?}"
    );
    assert!(matches!(ev.last(), Some(Event::Finished { stopped_early: false })), "{ev:#?}");
    tx.send(Command::Shutdown).unwrap();

    let lines = LINES.lock().unwrap();
    assert!(lines.iter().any(|l| l.contains("a key was given")), "the log says a key was tried");
    for l in lines.iter() {
        assert!(!l.contains("235818") && !l.contains("not the password"), "the key reached the log: {l}");
    }
}
