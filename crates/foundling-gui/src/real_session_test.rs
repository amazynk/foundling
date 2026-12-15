//! The window's state machine against the REAL session (not the demo):
//! a card image made with the testkit, driven the way the window drives
//! it, from the first question to files saved in a folder.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use foundling_api::{
    Command, Connection, DriveId, DriveInfo, DriveKind, Event, FileKind, PROTOCOL_VERSION, SaveTarget, Thumbnail,
};
use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::samples::{Exif, jpeg};

use crate::state::{AppState, Effect, Screen};
use crate::{thumbs, view};

const WAIT: Duration = Duration::from_secs(120);

/// A card whose photos were deleted (found by name) after an earlier quick
/// format (found by content).
fn card(dir: &Path) -> PathBuf {
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let exif = Exif::canon("2024:06:01 12:30:10");
    // Bigger than the photos taken after the format, so those can't cover
    // them completely (the camera reuses the same space first).
    for i in 0..4 {
        img.add_file(cam, &format!("IMG_{:04}.JPG", i + 1), &jpeg(100 + i, 1024, 768, Some(&exif)), Layout::Contiguous);
    }
    img.quick_format();
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "101CANON", 1);
    img.add_file(cam, "IMG_0100.JPG", &jpeg(200, 640, 480, Some(&exif)), Layout::Contiguous);
    let gone = img.add_file(cam, "IMG_0101.JPG", &jpeg(201, 800, 600, Some(&exif)), Layout::Contiguous);
    img.delete(gone);
    let path = dir.join("card.img");
    std::fs::write(&path, img.into_mbr_disk(1 << 20)).unwrap();
    path
}

/// Feed events into the state until `done`, sending whatever it asks to
/// send, as the controller does. Thumbnails are collected on the side.
fn pump(
    s: &mut AppState,
    c: &Connection,
    thumbs: &mut Vec<Thumbnail>,
    what: &str,
    done: impl Fn(&AppState, &[Thumbnail]) -> bool,
) {
    let deadline = Instant::now() + WAIT;
    while !done(s, thumbs) {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = c.events.recv_timeout(left).unwrap_or_else(|_| panic!("no {what} within {WAIT:?}: {:?}", s.search.log));
        if let Event::Thumbnail(t) = e {
            thumbs.push(t);
            continue;
        }
        let fx = s.apply(e);
        run(c, fx);
    }
}

fn run(c: &Connection, fx: Vec<Effect>) {
    for e in fx {
        if let Effect::Send(cmd) = e {
            c.commands.send(cmd).unwrap();
        }
    }
}

#[test]
fn a_card_image_from_first_question_to_saved_files() {
    let dir = tempfile::tempdir().unwrap();
    let image = card(dir.path());
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();

    // The run's log, as the app keeps it (the in-process session logs
    // straight into it).
    let log = crate::runlog::init_in(Some(dir.path().join("logs")));
    let c = foundling_session::in_process();
    let mut s = AppState::new();
    let mut thumbs = vec![];
    s.privileged = c.privileged;
    c.commands.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    pump(&mut s, &c, &mut thumbs, "Hello", |_, _| true);

    // What happened → Drive. The real drive list may hold anything (or
    // nothing, without permission); the image is added the way a
    // "choose an image file" button would.
    s.choose_what(0);
    // "A lot": the plan adds the search by content, so both passes run.
    // ("No" would rightly read the file system only.)
    s.choose_used_since(2);
    s.choose_when(1);
    let fx = s.continue_to_drive();
    run(&c, fx);
    let listed = std::cell::Cell::new(false);
    let deadline = Instant::now() + WAIT;
    while !listed.get() {
        let e = c.events.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("Drives");
        listed.set(matches!(e, Event::Drives { .. }));
        let fx = s.apply(e);
        run(&c, fx);
    }
    let size = std::fs::metadata(&image).unwrap().len();
    s.drives.push(DriveInfo {
        id: DriveId(image.clone()),
        name: "Card image".into(),
        kind: DriveKind::Image,
        size,
        labels: vec![],
        file_systems: vec![],
        system: false,
        in_use: false,
        group: None,
    });
    s.pick_drive(s.drives.len() - 1);
    assert_eq!(s.drive, Some(DriveId(image.clone())));

    // Plan.
    let fx = s.continue_to_plan();
    run(&c, fx);
    pump(&mut s, &c, &mut thumbs, "Plan", |s, _| s.plan.is_some() || s.plan_error.is_some());
    assert_eq!(s.plan_error, None);
    let plan = s.plan.clone().unwrap();
    assert!(plan.proceed, "{plan:?}");
    assert!(!view::plan_steps(&s).is_empty());

    // Search. Without admin rights, as an unprivileged window would.
    let fx = s.begin_search(false);
    run(&c, fx);
    pump(&mut s, &c, &mut thumbs, "Finished", |s, _| s.search.finished.is_some() || s.search.error.is_some());
    assert_eq!(s.search.error, None, "log: {:?}", s.search.log);
    assert_eq!(s.screen, Screen::Search);
    assert!(s.found_count() >= 2, "found {:?}\nplan {:?}\nlog {:?}", s.items, plan.steps, s.search.log);
    assert!(s.items.iter().any(|i| i.folder.is_some()), "a deleted file keeps its folder: {:?}", s.items);
    assert!(s.items.iter().any(|i| i.folder.is_none()), "photos from before the format, by content: {:?}", s.items);
    let v = view::search_view(&s);
    assert!(v.finished && !v.running);

    // Results and a thumbnail.
    s.see_results();
    assert_eq!(s.tab, Some(FileKind::Photo));
    assert!(!s.groups().is_empty());
    let photo = s.items.iter().find(|i| i.kind == FileKind::Photo).unwrap().id;
    c.commands.send(Command::Thumbnail { item: photo, max_side: 128 }).unwrap();
    pump(&mut s, &c, &mut thumbs, "Thumbnail", |_, t| !t.is_empty());
    let t = thumbs.pop().unwrap();
    assert_eq!(t.item, photo);
    assert!(t.width.max(t.height) <= 128 && thumbs::valid(&t), "{}x{}", t.width, t.height);
    assert!(thumbs::to_image(t).is_some());

    // Save into a folder of our own.
    assert!(!s.selection.is_empty(), "photos matter, so they're pre-selected");
    let fx = s.go_to_save();
    run(&c, fx);
    pump(&mut s, &c, &mut thumbs, "Targets", |s, _| !s.targets.is_empty());
    s.targets = vec![SaveTarget {
        path: out.clone(),
        name: "Test".into(),
        kind: DriveKind::ExternalHdd,
        free: 1 << 40,
        drive: None,
        home: false,
    }];
    s.pick_target(0);
    let asked = s.selection.len();
    let fx = s.start_save();
    run(&c, fx);
    pump(&mut s, &c, &mut thumbs, "Saved", |s, _| s.screen == Screen::Done || s.error.is_some());
    assert_eq!(s.error, None);
    let r = s.save.result.clone().unwrap();
    assert!(!r.cancelled);
    assert_eq!(r.saved as usize, asked, "{r:?}");
    // The macOS temp folder can be named through /var or /private/var.
    assert!(r.folder.canonicalize().unwrap().starts_with(out.canonicalize().unwrap()), "{r:?}");
    let files: Vec<_> = std::fs::read_dir(&r.folder).unwrap().flatten().collect();
    assert!(!files.is_empty());
    assert!(view::done_view(&s).title.contains("safe"));

    // Pause and Stop with nothing running are ignored: no reply comes.
    c.commands.send(Command::Pause).unwrap();
    c.commands.send(Command::Release).unwrap();
    let e = c.events.recv_timeout(WAIT).unwrap();
    assert_eq!(e, Event::Released);
    c.commands.send(Command::Shutdown).unwrap();

    // The log tells the story with its values.
    let text = log.full_text();
    for needle in [
        "INFO  session::job: job on",
        "volume Exfat at offset 1048576",
        "label Some(\"EOS_DIGITAL\")",
        "folder walk of the volume at 1048576",
        "the orphan scan added",
        "quick check: BlankSample",
        "search by content done; ",
        "files found by content",
        "reading: every read worked",
        "INFO  session::save: saving ",
        "save finished in",
        "INFO  session: release: undoing the protection",
    ] {
        assert!(text.contains(needle), "the log lacks {needle:?}:\n{text}");
    }
    if let Some(keep) = std::env::var_os("FOUNDLING_KEEP_TEST_LOG") {
        std::fs::write(keep, &text).unwrap();
    }
}

#[test]
fn deleted_downloads_are_distinguished_from_files_elsewhere_on_the_same_volume() {
    use foundling_testkit::samples::{bmff_movie, pdf};
    let dir = tempfile::tempdir().unwrap();
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "LAPTOP");
    let users = img.mkdir(img.root(), "Users", 1);
    let home = img.mkdir(users, "Alex", 1);
    let downloads = img.mkdir(home, "Downloads", 1);
    let travel = img.mkdir(downloads, "Travel", 1);
    let docs = img.mkdir(home, "Documents", 1);
    let files = [
        img.add_file(downloads, "Photo.jpg", &jpeg(1, 800, 600, None), Layout::Contiguous),
        img.add_file(downloads, "Ticket.pdf", &pdf(2, 65536), Layout::Contiguous),
        img.add_file(travel, "Trip.mp4", &bmff_movie(3, b"isom", 524288), Layout::Contiguous),
        img.add_file(docs, "Letter.pdf", &pdf(4, 65536), Layout::Contiguous),
    ];
    for file in files {
        img.delete(file);
    }
    let image = dir.path().join("downloads.img");
    let original = img.into_mbr_disk(1 << 20);
    std::fs::write(&image, &original).unwrap();
    let c = foundling_session::in_process();
    let mut s = AppState::new();
    let mut thumbs = Vec::new();
    c.commands.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    s.choose_what(0);
    s.choose_used_since(0);
    s.choose_when(0);
    s.continue_to_drive();
    let id = DriveId(image.clone());
    s.drives.push(DriveInfo {
        id: id.clone(),
        name: "Laptop image".into(),
        kind: DriveKind::Image,
        size: original.len() as u64,
        labels: vec![],
        file_systems: vec![],
        system: false,
        in_use: false,
        group: None,
    });
    assert!(s.pick_folder(&id, crate::location::Folder::new("Downloads".into(), 0, "Users/Alex/Downloads")));
    run(&c, s.continue_to_plan());
    pump(&mut s, &c, &mut thumbs, "Plan", |s, _| s.plan.is_some() || s.plan_error.is_some());
    assert_eq!(s.plan_error, None);
    run(&c, s.begin_search(false));
    pump(&mut s, &c, &mut thumbs, "Finished", |s, _| s.search.finished.is_some() || s.search.error.is_some());
    assert_eq!(s.search.error, None);
    assert_eq!(s.items.len(), 3, "{:?}", s.items);
    for (kind, name) in
        [(FileKind::Photo, "Photo.jpg"), (FileKind::Document, "Ticket.pdf"), (FileKind::Video, "Trip.mp4")]
    {
        assert!(s.items.iter().any(|i| i.kind == kind && i.name == name));
    }
    assert!(s.selection.is_empty());
    s.see_results();
    let photo = s.items.iter().find(|i| i.kind == FileKind::Photo).unwrap().id;
    c.commands.send(Command::Thumbnail { item: photo, max_side: 128 }).unwrap();
    pump(&mut s, &c, &mut thumbs, "Downloads preview", |_, t| t.iter().any(|t| t.item == photo));
    assert!(thumbs.iter().any(|t| t.item == photo && thumbs::valid(t)));
    s.show_all_folders();
    assert!(s.items.iter().any(|i| i.name == "Letter.pdf"));
    s.return_to_folder();
    assert_eq!(s.items.len(), 3);
    for id in s.items.iter().map(|i| i.id).collect::<Vec<_>>() {
        s.toggle_item(id);
    }
    let out = dir.path().join("recovered");
    std::fs::create_dir(&out).unwrap();
    run(&c, s.go_to_save());
    pump(&mut s, &c, &mut thumbs, "Targets", |s, _| !s.targets.is_empty());
    s.targets = vec![SaveTarget {
        path: out,
        name: "Test".into(),
        kind: DriveKind::ExternalHdd,
        free: 1 << 40,
        drive: None,
        home: false,
    }];
    s.pick_target(0);
    run(&c, s.start_save());
    pump(&mut s, &c, &mut thumbs, "Saved", |s, _| s.screen == Screen::Done || s.error.is_some());
    assert_eq!(s.error, None);
    let saved = s.save.result.as_ref().unwrap();
    assert_eq!(saved.saved, 3);
    assert!(saved.failed.is_empty());
    let downloads = saved.folder.join("Users/Alex/Downloads");
    for (path, expected) in [
        ("Photo.jpg", jpeg(1, 800, 600, None)),
        ("Ticket.pdf", pdf(2, 65536)),
        ("Travel/Trip.mp4", bmff_movie(3, b"isom", 524288)),
    ] {
        assert!(std::fs::read(downloads.join(path)).unwrap() == expected, "{path} bytes changed");
    }
    assert!(!saved.folder.join("Users/Alex/Documents/Letter.pdf").exists());
    assert_eq!(std::fs::read(image).unwrap().as_slice(), original.as_slice());
}
