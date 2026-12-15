//! Drive a whole session through its channels, the way the window does,
//! against card images built with the testkit.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Command, DriveId, Event, FileKind, ItemState, PROTOCOL_VERSION, Phase, PlanStep, StartScan, WhatHappened,
    WhenHappened,
};
use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, jpeg};

const WAIT: Duration = Duration::from_secs(120);

fn session() -> (Sender<Command>, Receiver<Event>) {
    let (ctx, crx) = channel();
    let (etx, erx) = channel();
    std::thread::spawn(move || foundling_session::serve(crx, etx));
    (ctx, erx)
}

/// Collect events up to and including the first one that matches.
fn until(rx: &Receiver<Event>, what: &str, done: impl Fn(&Event) -> bool) -> Vec<Event> {
    let deadline = Instant::now() + WAIT;
    let mut out = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = rx.recv_timeout(left).unwrap_or_else(|_| panic!("no {what} within {WAIT:?}; got {out:#?}"));
        let stop = done(&e);
        out.push(e);
        if stop {
            return out;
        }
    }
}

fn no_errors(events: &[Event]) {
    for e in events {
        assert!(!matches!(e, Event::Error { .. }), "unexpected {e:?}");
    }
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(p).unwrap().flatten() {
        if e.path().is_dir() {
            v.extend(walk(&e.path()));
        } else {
            v.push(e.path());
        }
    }
    v
}

/// A card that was quick-formatted and used again: the old photos are only
/// found by content. One new photo was then deleted, which the file system
/// still knows by name.
fn reused_card(dir: &Path) -> (PathBuf, Vec<Vec<u8>>, Vec<u8>) {
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let exif = Exif::canon("2024:06:01 12:30:10");
    let old: Vec<Vec<u8>> = (0..4).map(|i| jpeg(100 + i, 1024, 768, Some(&exif))).collect();
    for (i, p) in old.iter().enumerate() {
        img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), p, Layout::Contiguous);
    }
    img.quick_format();
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "101CANON", 1);
    img.add_file(cam, "IMG_0100.JPG", &jpeg(200, 640, 480, Some(&exif)), Layout::Contiguous);
    let deleted = jpeg(201, 800, 600, Some(&exif));
    let gone = img.add_file(cam, "IMG_0101.JPG", &deleted, Layout::Contiguous);
    img.delete(gone);
    let path = dir.join("card.img");
    std::fs::write(&path, img.into_mbr_disk(4 << 20)).unwrap();
    (path, old, deleted)
}

#[test]
fn a_system_search_never_accepts_a_disk_image() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("card.img");
    std::fs::write(&image, [0u8; 512]).unwrap();
    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    until(&rx, "Hello", |e| matches!(e, Event::Hello { .. }));
    for deep in [false, true] {
        let answers = Answers { what: WhatHappened::Deleted, ..everything() };
        tx.send(Command::StartSystem { drive: DriveId(image.clone()), answers, deep }).unwrap();
        let events = until(&rx, "refusal", |e| matches!(e, Event::Error { .. } | Event::Phase { .. }));
        assert!(matches!(events.last(), Some(Event::Error { message: foundling_api::Message::SystemDriveRefused })));
    }
    tx.send(Command::Shutdown).unwrap();
}

#[test]
fn hello_drives_and_targets() {
    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    let ev = until(&rx, "Hello", |e| matches!(e, Event::Hello { .. }));
    assert!(matches!(ev[0], Event::Hello { version: PROTOCOL_VERSION, .. }));

    tx.send(Command::ListDrives).unwrap();
    let ev = until(&rx, "Drives", |e| matches!(e, Event::Drives { .. }));
    let Some(Event::Drives { drives }) = ev.last() else { unreachable!() };
    for d in drives {
        assert!(!d.name.starts_with("/dev/"), "names are for people: {d:?}");
    }

    tx.send(Command::ListTargets { recovering: None }).unwrap();
    let ev = until(&rx, "Targets", |e| matches!(e, Event::Targets { .. }));
    let Some(Event::Targets { targets }) = ev.last() else { unreachable!() };
    if std::env::var_os("HOME").is_some_and(|h| Path::new(&h).is_dir()) {
        let home = targets.iter().find(|t| t.home).expect("home folder offered");
        assert!(home.free > 0, "{home:?}");
    }
    tx.send(Command::Shutdown).unwrap();
    until(&rx, "Released", |e| matches!(e, Event::Released));
}

#[test]
fn plan_search_preview_and_save_a_reused_card() {
    let dir = tempfile::tempdir().unwrap();
    let (card, old, deleted) = reused_card(dir.path());
    let drive = DriveId(card.clone());
    let answers = Answers {
        what: WhatHappened::Formatted,
        when: WhenHappened::ThisWeek,
        matters: vec![FileKind::Photo],
        used_since: foundling_api::UsedSince::NotSure,
    };
    let (tx, rx) = session();

    // Plan
    tx.send(Command::Plan { drive: drive.clone(), answers: answers.clone() }).unwrap();
    let ev = until(&rx, "Plan", |e| matches!(e, Event::Plan(_) | Event::Error { .. }));
    let Some(Event::Plan(plan)) = ev.last() else { panic!("{ev:?}") };
    assert_eq!(plan.file_system.as_deref(), Some("exFAT"));
    assert!(plan.proceed);
    assert!(plan.headline.to_string().contains("photos"), "{}", plan.headline);
    assert!(plan.steps.contains(&PlanStep::FileSystem) && plan.steps.contains(&PlanStep::ContentSearch));
    assert!(!plan.steps.contains(&PlanStep::Protect), "an image file needs no protection");

    // Start and collect everything up to Finished.
    tx.send(Command::Start(StartScan {
        drive: drive.clone(),
        answers,
        protect: true,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    }))
    .unwrap();
    let ev = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    no_errors(&ev);
    assert!(matches!(ev.last(), Some(Event::Finished { stopped_early: false })));
    let phases: Vec<Phase> =
        ev.iter().filter_map(|e| if let Event::Phase { phase } = e { Some(*phase) } else { None }).collect();
    assert_eq!(phases, [Phase::QuickCheck, Phase::FileSystem, Phase::ContentSearch, Phase::Done]);
    assert!(ev.iter().any(|e| matches!(e, Event::BlankCheck { .. })));
    let items: Vec<_> = ev
        .iter()
        .filter_map(|e| if let Event::Found { items } = e { Some(items.clone()) } else { None })
        .flatten()
        .collect();

    let named = items.iter().find(|i| i.name == "IMG_0101.JPG").expect("deleted photo found by name");
    assert_eq!(named.folder.as_deref(), Some("DCIM/101CANON"));
    assert_eq!(named.state, ItemState::Complete);
    assert_eq!(named.kind, FileKind::Photo);
    assert_eq!(named.size, deleted.len() as u64);
    assert!(!items.iter().any(|i| i.name == "IMG_0100.JPG"), "live files aren't lost");
    // The folder walk and the orphan scan are shown in two goes; nothing
    // may come twice, and only the photos asked for come by content.
    let mut seen = std::collections::HashSet::new();
    for i in &items {
        assert!(seen.insert((i.name.clone(), i.folder.clone(), i.size)), "{} listed twice", i.name);
        if i.state == ItemState::NameLost {
            assert_eq!(i.kind, FileKind::Photo, "{} wasn't asked for", i.name);
        }
    }

    let carved: Vec<_> = items.iter().filter(|i| i.state == ItemState::NameLost).collect();
    assert!(carved.len() >= 2, "found {} of {} by content: {items:#?}", carved.len(), old.len());
    for c in &carved {
        assert_eq!(c.folder, None);
        assert_eq!(c.kind, FileKind::Photo);
        assert_eq!(c.date.as_deref(), Some("2024-06-01T12:30:10"));
        assert_eq!(c.camera.as_deref(), Some("Canon EOS R6"));
        assert!(!c.tiny);
    }
    let mut ids: Vec<_> = items.iter().map(|i| i.id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), items.len(), "ids are unique");

    // Thumbnail: answered with a picture, or not at all; the session keeps going.
    tx.send(Command::Thumbnail { item: carved[0].id, max_side: 64 }).unwrap();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    let ev = until(&rx, "Hello", |e| matches!(e, Event::Hello { .. }));
    no_errors(&ev);
    for e in &ev {
        if let Event::Thumbnail(t) = e {
            assert_eq!(t.item, carved[0].id);
            assert!(t.width <= 64 && t.height <= 64);
            assert_eq!(t.rgba.len(), (t.width * t.height * 4) as usize);
        }
    }

    // Save everything.
    let out = dir.path().join("backup");
    std::fs::create_dir(&out).unwrap();
    tx.send(Command::Save { items: ids.clone(), into: out.clone() }).unwrap();
    let ev = until(&rx, "Saved", |e| matches!(e, Event::Saved { .. } | Event::Error { .. }));
    no_errors(&ev);
    assert!(ev.iter().any(|e| matches!(e, Event::SaveProgress { .. })));
    let Some(Event::Saved { folder, saved, failed, cancelled }) = ev.last() else { unreachable!() };
    assert!(!cancelled);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(*saved as usize, ids.len());
    // The session returns canonical paths, including the extended prefix on Windows.
    assert_eq!(folder.parent().unwrap(), out.canonicalize().unwrap().join("Foundling"));
    assert!(folder.file_name().unwrap().to_string_lossy().starts_with("Recovered "));
    let files = walk(folder);
    let restored = files.iter().find(|p| p.ends_with("DCIM/101CANON/IMG_0101.JPG")).expect("saved in its folder");
    assert_eq!(std::fs::read(restored).unwrap(), deleted);
    let by_content: Vec<_> = files.iter().filter(|p| p.to_string_lossy().contains("Found by content")).collect();
    assert_eq!(by_content.len(), carved.len());
    for p in by_content {
        assert!(old.contains(&std::fs::read(p).unwrap()), "{} isn't one of the old photos", p.display());
    }

    tx.send(Command::Release).unwrap();
    until(&rx, "Released", |e| matches!(e, Event::Released));
    // After Release the items are gone.
    tx.send(Command::Save { items: ids, into: out.clone() }).unwrap();
    let ev = until(&rx, "Saved", |e| matches!(e, Event::Saved { .. } | Event::Error { .. }));
    assert!(matches!(ev.last(), Some(Event::Saved { saved: 0, .. })), "{ev:?}");
    tx.send(Command::Shutdown).unwrap();
}

/// An NTFS external drive with deleted files: one ordinary, one Windows
/// compressed (decompressed when saved), and one encrypted with EFS (which
/// must be refused with a plain reason, never saved as ciphertext).
#[test]
fn ntfs_drive_deleted_files_found_and_saved() {
    use foundling_testkit::ntfs::{FileOptions, Layout as NtfsLayout, NtfsImage};
    let dir = tempfile::tempdir().unwrap();
    let mut img = NtfsImage::format(16 << 20, 4096, "Backup Plus");
    let docs = img.mkdir(img.root(), "Documents");
    let report = foundling_testkit::pattern::bytes(7, 60_000);
    let r = img.add_file(docs, "Report.pdf", &report, NtfsLayout::Contiguous);
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let packed = "page after page of a compressed report ".repeat(2000).into_bytes();
    let c = img.add_file_with(docs, "Packed.pdf", &packed, NtfsLayout::Contiguous, comp);
    let enc = FileOptions { encrypted: true, ..FileOptions::default() };
    let s = img.add_file_with(
        docs,
        "Private.pdf",
        &foundling_testkit::pattern::bytes(8, 8192),
        NtfsLayout::Contiguous,
        enc,
    );
    img.delete(r);
    img.delete(c);
    img.delete(s);
    let path = dir.path().join("drive.img");
    std::fs::write(&path, img.into_mbr_disk(1 << 20)).unwrap();
    let drive = DriveId(path);
    let answers = Answers {
        what: WhatHappened::Deleted,
        when: WhenHappened::Today,
        matters: vec![FileKind::Document],
        used_since: foundling_api::UsedSince::No,
    };
    let (tx, rx) = session();

    tx.send(Command::Plan { drive: drive.clone(), answers: answers.clone() }).unwrap();
    let ev = until(&rx, "Plan", |e| matches!(e, Event::Plan(_) | Event::Error { .. }));
    let Some(Event::Plan(plan)) = ev.last() else { panic!("{ev:?}") };
    assert_eq!(plan.file_system.as_deref(), Some("NTFS"));
    assert!(plan.proceed && plan.steps.contains(&PlanStep::FileSystem), "{plan:?}");

    tx.send(Command::Start(StartScan {
        drive,
        answers,
        protect: true,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    }))
    .unwrap();
    let ev = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    no_errors(&ev);
    let items: Vec<_> = ev
        .iter()
        .filter_map(|e| if let Event::Found { items } = e { Some(items.clone()) } else { None })
        .flatten()
        .collect();
    let found = items.iter().find(|i| i.name == "Report.pdf").expect("deleted report found by name");
    assert_eq!(found.folder.as_deref(), Some("Documents"));
    assert_eq!(found.state, ItemState::Complete);
    let packed_item = items.iter().find(|i| i.name == "Packed.pdf").expect("compressed file listed");
    assert_eq!(packed_item.state, ItemState::Complete);
    let private = items.iter().find(|i| i.name == "Private.pdf").expect("encrypted file listed");

    let out = dir.path().join("saved");
    std::fs::create_dir(&out).unwrap();
    tx.send(Command::Save { items: vec![found.id, packed_item.id, private.id], into: out.clone() }).unwrap();
    let ev = until(&rx, "Saved", |e| matches!(e, Event::Saved { .. } | Event::Error { .. }));
    no_errors(&ev);
    let Some(Event::Saved { folder, saved, failed, .. }) = ev.last() else { unreachable!() };
    assert_eq!(*saved, 2);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].name, "Private.pdf");
    assert_eq!(
        failed[0].reason.to_string(),
        "Not saved: encrypted by Windows (EFS); it can only be opened on the Windows account that encrypted it."
    );
    let files = walk(folder);
    let saved_report = files.iter().find(|p| p.ends_with("Documents/Report.pdf")).expect("saved in its folder");
    assert_eq!(std::fs::read(saved_report).unwrap(), report);
    let saved_packed = files.iter().find(|p| p.ends_with("Documents/Packed.pdf")).expect("decompressed and saved");
    assert_eq!(std::fs::read(saved_packed).unwrap(), packed);
    assert!(!files.iter().any(|p| p.ends_with("Private.pdf")), "no stand-in full of ciphertext");
    tx.send(Command::Shutdown).unwrap();
}

#[test]
fn pause_resume_and_stop() {
    let dir = tempfile::tempdir().unwrap();
    // A large blank "drive" with no file system: the whole thing is searched by content.
    let path = dir.path().join("blank.img");
    std::fs::File::create(&path).unwrap().set_len(128 << 20).unwrap();
    let drive = DriveId(path);
    let answers = Answers {
        what: WhatHappened::Deleted,
        when: WhenHappened::Today,
        matters: vec![],
        used_since: foundling_api::UsedSince::NotSure,
    };
    let (tx, rx) = session();

    tx.send(Command::Plan { drive: drive.clone(), answers: answers.clone() }).unwrap();
    let ev = until(&rx, "Plan", |e| matches!(e, Event::Plan(_) | Event::Error { .. }));
    let Some(Event::Plan(plan)) = ev.last() else { panic!("{ev:?}") };
    assert_eq!(plan.file_system, None);
    assert_eq!(plan.steps, [PlanStep::QuickCheck, PlanStep::ContentSearch]);

    let start = StartScan {
        drive: drive.clone(),
        answers,
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    };
    tx.send(Command::Start(start.clone())).unwrap();
    tx.send(Command::Pause).unwrap();
    until(&rx, "Paused", |e| matches!(e, Event::Paused));
    // Only one job at a time.
    tx.send(Command::Start(start)).unwrap();
    let ev = until(&rx, "Error", |e| matches!(e, Event::Error { .. }));
    let Some(Event::Error { message }) = ev.last() else { unreachable!() };
    assert_eq!(*message, foundling_api::Message::AlreadySearching, "{message}");
    // While paused, nothing moves (one update may already have been on its way).
    let t = Instant::now();
    let mut progress = 0;
    while t.elapsed() < Duration::from_millis(600) {
        if let Ok(e) = rx.recv_timeout(Duration::from_millis(50)) {
            assert!(!matches!(e, Event::Finished { .. }), "finished while paused");
            progress += usize::from(matches!(e, Event::Progress { .. }));
        }
    }
    assert!(progress <= 1, "{progress} progress updates while paused");

    tx.send(Command::Resume).unwrap();
    tx.send(Command::Stop).unwrap();
    let ev = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    no_errors(&ev);
    assert!(ev.iter().any(|e| matches!(e, Event::Resumed)));
    assert!(matches!(ev.last(), Some(Event::Finished { stopped_early: true })), "{ev:?}");
    tx.send(Command::Shutdown).unwrap();
    until(&rx, "Released", |e| matches!(e, Event::Released));
}

/// Elevated for someone else, the session refuses what that person couldn't
/// open themselves: another user's image, and saving into a folder that
/// isn't theirs.
#[cfg(unix)]
#[test]
fn elevated_session_stays_inside_the_callers_rights() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("card.img");
    std::fs::write(&img, vec![0u8; 1 << 20]).unwrap();
    let mine = std::fs::metadata(&img).unwrap().uid();
    let someone_else = foundling_session::Caller::User { uid: mine + 1, gid: 0, home: None };

    let (ctx, crx) = channel();
    let (etx, rx) = channel();
    std::thread::spawn(move || foundling_session::serve_as(crx, etx, someone_else));
    let answers = Answers {
        what: WhatHappened::Deleted,
        when: WhenHappened::Today,
        matters: vec![],
        used_since: foundling_api::UsedSince::NotSure,
    };
    let drive = DriveId(img.clone());

    ctx.send(Command::Plan { drive: drive.clone(), answers: answers.clone() }).unwrap();
    let ev = until(&rx, "refusal", |e| matches!(e, Event::Error { .. } | Event::Plan(_)));
    assert!(
        matches!(ev.last(), Some(Event::Error { message }) if *message == foundling_session::caller::NOT_YOURS_TO_READ)
    );

    ctx.send(Command::Start(StartScan {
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
    let ev = until(&rx, "refusal", |e| matches!(e, Event::Error { .. } | Event::Finished { .. }));
    assert!(
        matches!(ev.last(), Some(Event::Error { message }) if *message == foundling_session::caller::NOT_YOURS_TO_READ)
    );

    ctx.send(Command::Save { items: vec![], into: dir.path().to_path_buf() }).unwrap();
    let ev = until(&rx, "refusal", |e| matches!(e, Event::Error { .. } | Event::Saved { .. }));
    assert!(
        matches!(ev.last(), Some(Event::Error { message }) if *message == foundling_session::caller::NOT_YOURS_TO_WRITE)
    );
    ctx.send(Command::Shutdown).unwrap();
}

/// A blank 96 MB "drive" with no file system and six photos spread over it:
/// everything is found by content.
fn photos_on_blank(dir: &Path) -> PathBuf {
    let path = dir.join("loose.img");
    let mut f = std::fs::File::create(&path).unwrap();
    f.set_len(96 << 20).unwrap();
    for i in 0..6u64 {
        let p = jpeg(300 + i, 320, 240, None);
        f.seek(SeekFrom::Start((1 << 20) + i * (15 << 20))).unwrap();
        f.write_all(&p).unwrap();
    }
    path
}

fn everything() -> Answers {
    Answers {
        what: WhatHappened::Formatted,
        when: WhenHappened::Today,
        matters: vec![],
        used_since: foundling_api::UsedSince::NotSure,
    }
}

/// Run a job to the end; returns the names found and the checkpoints sent.
fn run_job(start: StartScan, stop_early: bool) -> (Vec<String>, Vec<foundling_api::Checkpoint>, Vec<Event>) {
    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    tx.send(Command::Start(start)).unwrap();
    let stopped = std::cell::Cell::new(false);
    let ev = until(&rx, "Finished", |e| {
        if stop_early && !stopped.get() && matches!(e, Event::Progress { phase: Phase::ContentSearch, .. }) {
            stopped.set(true);
            tx.send(Command::Stop).unwrap();
        }
        matches!(e, Event::Finished { .. } | Event::Error { .. })
    });
    tx.send(Command::Shutdown).unwrap();
    let mut names: Vec<String> = ev
        .iter()
        .filter_map(|e| if let Event::Found { items } = e { Some(items) } else { None })
        .flatten()
        .map(|i| i.name.clone())
        .collect();
    names.sort();
    let cps = ev.iter().filter_map(|e| if let Event::Checkpoint(c) = e { Some(c.clone()) } else { None }).collect();
    (names, cps, ev)
}

fn resume_from(cps: &[foundling_api::Checkpoint]) -> foundling_api::ResumeFrom {
    let last = cps.last().expect("a checkpoint");
    foundling_api::ResumeFrom {
        fingerprint: last.fingerprint.clone(),
        done: last.done,
        spots: cps.iter().flat_map(|c| c.spots.clone()).collect(),
    }
}

/// A search cut short (stopped, as if the app closed) carries on from its
/// checkpoints and ends up with the same files as one that ran through.
#[test]
fn an_interrupted_search_carries_on_from_its_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let drive = DriveId(photos_on_blank(dir.path()));
    let start = |resume| StartScan {
        drive: drive.clone(),
        answers: everything(),
        protect: false,
        image_to: None,
        search_anyway: false,
        resume,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    };
    let (all, full_cps, ev) = run_job(start(None), false);
    no_errors(&ev);
    assert_eq!(all.len(), 6, "{all:?}");
    // The first checkpoint comes before any searching, with the drive's fingerprint.
    assert_eq!(full_cps[0].done, 0);
    assert_eq!(full_cps[0].fingerprint.size, 96 << 20);
    let spots: usize = full_cps.iter().map(|c| c.spots.len()).sum();
    assert_eq!(spots, 6);
    let last = full_cps.last().unwrap();
    assert_eq!(last.done, last.total);

    // Carry on from halfway, as the window would after a crash there:
    // the files before it are looked at again, the rest is searched.
    let half = 48u64 << 20;
    let mut r = resume_from(&full_cps);
    r.done = half;
    r.spots.retain(|s| s.extents[0].0 < half);
    assert_eq!(r.spots.len(), 4);
    let (again, cps, ev) = run_job(start(Some(r.clone())), false);
    no_errors(&ev);
    assert_eq!(again, all);
    let first = ev.iter().find_map(|e| match e {
        Event::Progress { phase: Phase::ContentSearch, done, .. } => Some(*done),
        _ => None,
    });
    assert!(first.is_some_and(|d| d >= half), "progress starts where it stopped: {first:?}");
    // Only the new finds are new spots.
    assert_eq!(cps.iter().map(|c| c.spots.len()).sum::<usize>(), 2);

    // Stopped for real partway: whatever it got to, carrying on finds the rest.
    let (_, cps, ev) = run_job(start(None), true);
    no_errors(&ev);
    let (rest, _, ev) = run_job(start(Some(resume_from(&cps))), false);
    no_errors(&ev);
    assert_eq!(rest, all);

    // A different (or changed) drive is refused.
    r.fingerprint.head = "0000000000000000".into();
    let (_, _, ev) = run_job(start(Some(r)), false);
    assert!(
        matches!(ev.last(), Some(Event::Error { message }) if message.to_string().contains("same")),
        "{:?}",
        ev.last()
    );
}

#[test]
fn a_disk_image_is_described_like_a_drive() {
    let dir = tempfile::tempdir().unwrap();
    let (card, _, _) = reused_card(dir.path());
    let (tx, rx) = session();
    tx.send(Command::OpenImage { path: card.clone() }).unwrap();
    let ev = until(&rx, "ImageOpened", |e| matches!(e, Event::ImageOpened { .. } | Event::Error { .. }));
    let Some(Event::ImageOpened { drive }) = ev.last() else { panic!("{ev:?}") };
    assert_eq!(drive.id, DriveId(card));
    assert_eq!(drive.kind, foundling_api::DriveKind::Image);
    assert_eq!(drive.name, "card.img");
    assert_eq!(drive.file_systems, ["exFAT"]);
    assert_eq!(drive.labels, ["EOS_DIGITAL"]);
    let empty = dir.path().join("empty.vhd");
    std::fs::write(&empty, b"").unwrap();
    tx.send(Command::OpenImage { path: empty }).unwrap();
    let ev = until(&rx, "Error", |e| matches!(e, Event::ImageOpened { .. } | Event::Error { .. }));
    assert!(matches!(ev.last(), Some(Event::Error { .. })), "{ev:?}");
    tx.send(Command::Shutdown).unwrap();
}

/// A document found by content previews as its text and facts.
#[test]
fn documents_preview_as_text_and_facts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docs.img");
    let mut f = std::fs::File::create(&path).unwrap();
    f.set_len(8 << 20).unwrap();
    f.seek(SeekFrom::Start(1 << 20)).unwrap();
    f.write_all(&foundling_testkit::samples::pdf(5, 2000)).unwrap();
    drop(f);
    let start = StartScan {
        drive: DriveId(path),
        answers: everything(),
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    };
    let (tx, rx) = session();
    tx.send(Command::Start(start)).unwrap();
    let ev = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    no_errors(&ev);
    let pdf = ev
        .iter()
        .filter_map(|e| if let Event::Found { items } = e { Some(items) } else { None })
        .flatten()
        .find(|i| i.name.ends_with(".pdf"))
        .expect("the PDF is found")
        .id;
    tx.send(Command::Thumbnail { item: pdf, max_side: 256 }).unwrap();
    let ev = until(&rx, "Preview", |e| matches!(e, Event::Preview(_)));
    let Some(Event::Preview(p)) = ev.last() else { unreachable!() };
    assert_eq!(p.item, pdf);
    assert!(p.facts.iter().any(|(k, v)| *k == foundling_api::FactLabel::Title && v == "Holiday"), "{p:?}");
    tx.send(Command::Shutdown).unwrap();
}

/// A deleted video whose camera never wrote its index: found, marked as
/// repairable, and repaired into the save folder with a reference video
/// from the same camera; a video from another camera is refused.
#[test]
fn a_video_that_wont_play_is_repaired_with_a_reference() {
    use foundling_testkit::camera::{self, Camera};
    let dir = tempfile::tempdir().unwrap();
    let cam = Camera::action();
    let lost = camera::movie(31, cam, 60);
    let broken = lost.without_index(usize::MAX);
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "GOPRO");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let f = img.add_file(dcim, "GX010042.MP4", &broken, Layout::Contiguous);
    img.delete(f);
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let reference = dir.path().join("plays.mp4");
    std::fs::write(&reference, camera::movie(32, cam, 30).file).unwrap();
    let other = dir.path().join("phone.mp4");
    std::fs::write(&other, camera::movie(33, Camera::phone(), 30).file).unwrap();
    let into = dir.path().join("save");
    std::fs::create_dir(&into).unwrap();

    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    let start = StartScan {
        drive: DriveId(card.clone()),
        answers: everything(),
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    };
    tx.send(Command::Start(start)).unwrap();
    let seen = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. }));
    no_errors(&seen);
    let item = seen
        .iter()
        .flat_map(|e| match e {
            Event::Found { items } => items.clone(),
            _ => vec![],
        })
        .find(|i| i.name == "GX010042.MP4")
        .unwrap_or_else(|| panic!("{seen:#?}"));
    assert_eq!(item.state, ItemState::MayBeDamaged);
    assert!(item.repairable);

    // Another camera's video: refused, nothing written.
    tx.send(Command::RepairVideo { item: item.id, reference: other, into: into.clone() }).unwrap();
    let seen = until(&rx, "RepairFailed", |e| matches!(e, Event::RepairFailed { .. } | Event::Repaired { .. }));
    assert!(
        matches!(seen.last(), Some(Event::RepairFailed { message: foundling_api::Message::RepairMismatch, .. })),
        "{seen:?}"
    );
    assert!(walk(&into).is_empty());

    tx.send(Command::RepairVideo { item: item.id, reference, into: into.clone() }).unwrap();
    let seen = until(&rx, "Repaired", |e| matches!(e, Event::Repaired { .. } | Event::RepairFailed { .. }));
    let Some(Event::Repaired { item: id, result }) = seen.last() else { panic!("{seen:?}") };
    assert_eq!(*id, item.id);
    assert!(seen.iter().any(|e| matches!(e, Event::RepairProgress { .. })));
    assert!(result.whole && !result.silent);
    assert_eq!(result.left_out, 1);
    assert_eq!(result.kept_ms, 2000);
    assert_eq!(result.file.file_name().unwrap(), "GX010042 (repaired).MP4");
    let into = into.canonicalize().unwrap();
    assert!(result.folder.starts_with(into.join("Foundling")));
    assert_eq!(result.folder, result.file.parent().unwrap());
    let bytes = std::fs::read(&result.file).unwrap();
    assert!(bytes.len() > broken.len() - 100_000);
    assert_eq!(walk(&into), vec![result.file.clone()]);
    tx.send(Command::Shutdown).unwrap();
}

/// The same for a Motion JPEG AVI whose camera never wrote `idx1`: marked
/// repairable from its missing index, and rebuilt from a reference AVI.
#[test]
fn an_avi_that_wont_play_is_repaired_with_a_reference() {
    use foundling_testkit::avi::{AviCamera, avi};
    let dir = tempfile::tempdir().unwrap();
    let cam = AviCamera::compact();
    let lost = avi(41, cam, 45);
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "CAMERA");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let f = img.add_file(dcim, "MVI_0042.AVI", &lost.broken, Layout::Contiguous);
    let g = img.add_file(dcim, "MVI_0043.AVI", &avi(43, cam, 10).file, Layout::Contiguous);
    img.delete(f);
    img.delete(g);
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let reference = dir.path().join("plays.avi");
    std::fs::write(&reference, avi(42, cam, 20).file).unwrap();
    let into = dir.path().join("save");
    std::fs::create_dir(&into).unwrap();

    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    let start = StartScan {
        drive: DriveId(card.clone()),
        answers: everything(),
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    };
    tx.send(Command::Start(start)).unwrap();
    let seen = until(&rx, "Finished", |e| matches!(e, Event::Finished { .. }));
    no_errors(&seen);
    let items: Vec<_> = seen
        .iter()
        .flat_map(|e| match e {
            Event::Found { items } => items.clone(),
            _ => vec![],
        })
        .collect();
    let item = items.iter().find(|i| i.name == "MVI_0042.AVI").unwrap_or_else(|| panic!("{seen:#?}"));
    assert!(item.repairable);
    // An AVI with its index plays: not offered for repair.
    let fine = items.iter().find(|i| i.name == "MVI_0043.AVI").unwrap();
    assert!(!fine.repairable, "{fine:?}");

    tx.send(Command::RepairVideo { item: item.id, reference, into: into.clone() }).unwrap();
    let seen = until(&rx, "Repaired", |e| matches!(e, Event::Repaired { .. } | Event::RepairFailed { .. }));
    let Some(Event::Repaired { result, .. }) = seen.last() else { panic!("{seen:?}") };
    assert!(result.whole && !result.silent);
    assert_eq!(result.kept_ms, 1500);
    assert_eq!(result.file.file_name().unwrap(), "MVI_0042 (repaired).AVI");
    assert_eq!(std::fs::read(&result.file).unwrap(), lost.file);
    tx.send(Command::Shutdown).unwrap();
}

#[test]
fn standalone_video_repair_folder_open_and_unprotect_commands() {
    use foundling_testkit::camera::{self, Camera};
    let dir = tempfile::tempdir().unwrap();
    let cam = Camera::action();
    let lost = camera::movie(51, cam, 30);
    let broken_path = dir.path().join("cut_clip.mp4");
    std::fs::write(&broken_path, lost.without_index(usize::MAX)).unwrap();
    let ref_path = dir.path().join("good_clip.mp4");
    std::fs::write(&ref_path, camera::movie(52, cam, 20).file).unwrap();
    let into = dir.path().join("repaired_out");
    std::fs::create_dir(&into).unwrap();
    let empty_dir = dir.path().join("empty_nas");
    std::fs::create_dir(&empty_dir).unwrap();

    let (tx, rx) = session();
    tx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();

    // Unprotect emits Event::Unprotected cleanly.
    tx.send(Command::Unprotect).unwrap();
    until(&rx, "Unprotected", |e| matches!(e, Event::Unprotected { .. }));

    // Opening an empty folder reports Message::FolderNoDiskImages.
    tx.send(Command::OpenImage { path: empty_dir }).unwrap();
    let ev = until(&rx, "FolderNoDiskImages", |e| matches!(e, Event::Error { .. }));
    assert!(matches!(ev.last(), Some(Event::Error { message: foundling_api::Message::FolderNoDiskImages })));

    // Standalone video file repair refuses same-disk output cleanly when enforced,
    // or produces Repaired with STANDALONE_REPAIR_ITEM across separate drives.
    let same_disk =
        matches!(foundling_sys::same_physical_disk(&broken_path, &into), foundling_sys::SameDevice::Yes { .. });
    tx.send(Command::RepairVideoFile { broken: broken_path, reference: ref_path, into: into.clone() }).unwrap();
    let ev = until(&rx, "Repaired", |e| matches!(e, Event::Repaired { .. } | Event::RepairFailed { .. }));
    if same_disk {
        assert!(matches!(
            ev.last(),
            Some(Event::RepairFailed {
                item,
                message: foundling_api::Message::SaveOntoSource
            }) if *item == foundling_api::STANDALONE_REPAIR_ITEM
        ));
    } else {
        assert!(matches!(
            ev.last(),
            Some(Event::Repaired { item, .. }) if *item == foundling_api::STANDALONE_REPAIR_ITEM
        ));
    }
    tx.send(Command::Shutdown).unwrap();
}
