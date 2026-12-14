//! A NAS's disks with Btrfs (as Synology sets them up: Btrfs on LVM on
//! RAID 5), and a plain XFS data drive, through the session end to end:
//! the drive list names the file system, and a search finds the deleted
//! file with its name.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use foundling_api::{
    Answers, Command, DriveGroup, Event, PROTOCOL_VERSION, StartScan, Storage, WhatHappened, WhenHappened,
};
use foundling_testkit::btrfs::{BtrfsImage, FS_TREE, Options, ROOT_DIR};
use foundling_testkit::lvm::{Lv, Seg, VgSpec, pvs};
use foundling_testkit::raid::{MdSpec, Sb, mbr_disk, members, pattern};
use foundling_testkit::xfs::{Layout, Options as XfsOptions, XfsImage};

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

/// Three NAS disks: Btrfs (with a deleted file) on an LVM volume on a
/// RAID 5 over the disks' partitions.
fn nas_disks() -> Vec<Vec<u8>> {
    let mut img = BtrfsImage::format(Options { size: 64 << 20, label: "volume1".into(), ..Options::default() });
    let photos = img.mkdir(FS_TREE, ROOT_DIR, "Photos");
    let f = img.add_file(FS_TREE, photos, "Wedding video.mp4", &pattern(200_000, 1));
    img.add_file(FS_TREE, photos, "Keep.jpg", &pattern(20_000, 2));
    img.commit();
    img.delete(FS_TREE, f);
    img.commit();
    let lv = img.into_bytes();
    let ext = 1u64 << 20;
    let extents = (lv.len() as u64).div_ceil(ext);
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

fn search(path: &Path, fs: &str, label: &str, group: Option<DriveGroup>, want: &str) {
    let assembled = group.is_some();
    let (ctx, crx) = channel();
    let (etx, erx) = channel();
    std::thread::spawn(move || foundling_session::serve(crx, etx));
    ctx.send(Command::Hello { version: PROTOCOL_VERSION }).unwrap();
    ctx.send(Command::OpenImage { path: path.to_path_buf() }).unwrap();
    let ev = until(&erx, "the drive", |e| {
        matches!(e, Event::ImageOpened { drive } if drive.group.is_some() || !assembled)
            || matches!(e, Event::Error { .. })
    });
    let Some(Event::ImageOpened { drive }) = ev.last() else { panic!("{ev:#?}") };
    assert_eq!(drive.file_systems, [fs]);
    assert_eq!(drive.labels, [label]);
    if assembled {
        assert_eq!(drive.group, group);
    }
    ctx.send(Command::Start(StartScan {
        drive: drive.id.clone(),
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
    let found: Vec<_> =
        ev.iter().filter_map(|e| if let Event::Found { items } = e { Some(items) } else { None }).flatten().collect();
    let item = found.iter().find(|i| i.name == want).unwrap_or_else(|| panic!("{want} not in {found:#?}"));
    assert_eq!(item.state, foundling_api::ItemState::Complete, "{found:#?}");
    ctx.send(Command::Shutdown).unwrap();
}

#[test]
fn btrfs_on_lvm_on_raid5_nas_disks() {
    let dir = tempfile::tempdir().unwrap();
    for (i, d) in nas_disks().iter().enumerate() {
        std::fs::write(dir.path().join(format!("disk{}.img", i + 1)), d).unwrap();
    }
    let nas = DriveGroup::Assembled { storage: Storage::Nas, level: Some(5), found: 3, of: 3, stale: 0 };
    search(&dir.path().join("disk1.img"), "Btrfs", "volume1", Some(nas), "Wedding video.mp4");
}

#[test]
fn xfs_data_drive_with_a_deleted_file_whose_extents_survived() {
    let mut img = XfsImage::format(XfsOptions::v5());
    let root = img.root();
    let d = img.mkdir(root, "Projects");
    img.add_file(d, "keep.txt", b"keep", Layout::Contiguous);
    // The last name of a short-form folder: it stays past the folder's end.
    let f = img.add_file(d, "budget.ods", &pattern(90_000, 3), Layout::Contiguous);
    img.delete_keeping_extents(f);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.img");
    std::fs::write(&path, img.into_bytes()).unwrap();
    search(&path, "XFS", "DATA", None, "budget.ods");
}

/// Btrfs's own RAID 5 over three disks, one of them gone: the other two
/// images are put together and the missing disk's share rebuilt from
/// parity.
#[test]
fn btrfs_raid5_over_disks_with_one_missing() {
    use foundling_testkit::btrfs::Profile;
    let mut img = BtrfsImage::format(Options {
        size: 48 << 20,
        label: "pool".into(),
        data: Profile::Raid5,
        metadata: Profile::Raid1c3,
        num_devices: 3,
        spread_metadata: true,
        ..Options::default()
    });
    let photos = img.mkdir(FS_TREE, ROOT_DIR, "Photos");
    let f = img.add_file(FS_TREE, photos, "Accounts 2025.ods", &pattern(400_000, 4));
    img.add_file(FS_TREE, photos, "Keep.jpg", &pattern(20_000, 5));
    img.commit();
    img.delete(FS_TREE, f);
    img.commit();
    let dir = tempfile::tempdir().unwrap();
    for (i, d) in img.into_devices().iter().enumerate() {
        if i != 1 {
            std::fs::write(dir.path().join(format!("disk{}.img", i + 1)), d).unwrap();
        }
    }
    let group = DriveGroup::Assembled { storage: Storage::Btrfs, level: Some(5), found: 2, of: 3, stale: 0 };
    search(&dir.path().join("disk3.img"), "Btrfs", "pool", Some(group), "Accounts 2025.ods");
}
