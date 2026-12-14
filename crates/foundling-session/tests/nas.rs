//! Disks pulled out of a NAS, as image files in one folder: opening one of
//! them puts the storage together (RAID 5 with a disk missing, LVM on it),
//! and a search of it finds a deleted file.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Command, DriveGroup, DriveKind, Event, Message, PROTOCOL_VERSION, StartScan, Storage, WhatHappened,
    WhenHappened,
};
use foundling_testkit::fat::{FatImage, FatKind, Layout};
use foundling_testkit::lvm::{Lv, Seg, VgSpec, pvs};
use foundling_testkit::raid::{MdSpec, Sb, mbr_disk, members, pattern};

const WAIT: Duration = Duration::from_secs(120);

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

/// Three NAS disks: FAT32 (with a deleted file) on an LVM volume on a
/// RAID 5 over the disks' partitions. Returns their images.
fn nas_disks() -> Vec<Vec<u8>> {
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 4096, "VOLUME1");
    let f = img.add_file(img.root(), "Wedding video.mp4", &pattern(200_000, 1), Layout::Contiguous);
    img.delete(f);
    let fat = img.into_bytes();
    let ext = 1u64 << 20;
    let extents = (fat.len() as u64).div_ceil(ext);
    let mut lv = fat;
    lv.resize((extents * ext) as usize, 0);
    let spec = VgSpec {
        name: "vg1000".into(),
        id: "VGid00-abcd-efgh-ijkl-mnop-qrst-uvwxyz".into(),
        extent: ext,
        seqno: 3,
        pv_sizes: vec![(extents + 2) * ext],
        lvs: vec![Lv::new("lv", vec![Seg::Linear { pv: 0, pe: 0, extents }], lv)],
        wrap: false,
    };
    let mut pv = pvs(&spec).swap_remove(0);
    pv.resize(pv.len().next_multiple_of(2 * (64 << 10)), 0);
    members(&MdSpec::new(5, 3, 64 << 10, Sb::V12), &pv).iter().map(|m| mbr_disk(m, 0xfd)).collect()
}

fn write_disks(dir: &Path, which: &[usize]) {
    let disks = nas_disks();
    for &i in which {
        std::fs::write(dir.join(format!("disk{}.img", i + 1)), &disks[i]).unwrap();
    }
}

#[test]
fn nas_disk_images_are_put_together_and_searched() {
    let dir = tempfile::tempdir().unwrap();
    write_disks(dir.path(), &[0, 2]); // disk 2 is missing
    let (ctx, crx) = channel();
    let (etx, erx) = channel();
    std::thread::spawn(move || foundling_session::serve(crx, etx));
    ctx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    ctx.send(Command::OpenImage { path: dir.path().join("disk1.img") }).unwrap();
    let ev = until(&erx, "the storage", |e| {
        matches!(e, Event::ImageOpened { drive } if drive.group.is_some()) || matches!(e, Event::Error { .. })
    });
    let Some(Event::ImageOpened { drive }) = ev.last() else { panic!("{ev:#?}") };
    assert_eq!(drive.kind, DriveKind::Image);
    assert_eq!(drive.labels, ["VOLUME1"]);
    assert_eq!(drive.file_systems, ["FAT32"]);
    assert_eq!(
        drive.group,
        Some(DriveGroup::Assembled { storage: Storage::Nas, level: Some(5), found: 2, of: 3, stale: 0 })
    );
    let id = drive.id.clone();

    ctx.send(Command::Start(StartScan {
        drive: id,
        answers: Answers {
            what: WhatHappened::Deleted,
            when: WhenHappened::Today,
            used_since: foundling_api::UsedSince::No,
            matters: vec![],
        },
        protect: false,
        image_to: None,
        search_anyway: false,
        resume: None,
        include_live: false,
        include_overwritten: false,
        image_only: false,
    }))
    .unwrap();
    let ev = until(&erx, "Finished", |e| matches!(e, Event::Finished { .. } | Event::Error { .. }));
    assert!(matches!(ev.last(), Some(Event::Finished { .. })), "{:?}", ev.last());
    let found = ev
        .iter()
        .filter_map(|e| if let Event::Found { items } = e { Some(items) } else { None })
        .flatten()
        .any(|i| i.name == "Wedding video.mp4");
    assert!(found, "the deleted video is found");
    ctx.send(Command::Shutdown).unwrap();
}

#[test]
fn too_few_nas_disk_images_say_so() {
    let dir = tempfile::tempdir().unwrap();
    write_disks(dir.path(), &[1]);
    let (ctx, crx) = channel();
    let (etx, erx) = channel();
    std::thread::spawn(move || foundling_session::serve(crx, etx));
    ctx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    ctx.send(Command::OpenImage { path: dir.path().join("disk2.img") }).unwrap();
    let ev = until(&erx, "an error", |e| matches!(e, Event::Error { .. }));
    // The image itself still opens; then why the storage can't be read.
    assert!(ev.iter().any(|e| matches!(e, Event::ImageOpened { drive } if drive.group.is_none())));
    assert!(matches!(ev.last(), Some(Event::Error { message: Message::StorageTooFew { found: 1, needed: 2 } })));
    ctx.send(Command::Shutdown).unwrap();
}
