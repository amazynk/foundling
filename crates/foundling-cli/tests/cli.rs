//! Run the real binary against a quick-formatted SD card image.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::pattern;

#[test]
fn scan_and_recover_quick_formatted_card() {
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let photo = pattern::fake_jpeg(1, 300_000);
    img.add_file(cam, "IMG_0001.JPG", &photo, Layout::Contiguous);
    let gone = img.add_file(cam, "IMG_0002.JPG", &pattern::fake_jpeg(2, 100_000), Layout::Contiguous);
    img.delete(gone);
    img.quick_format();

    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");

    let out = Command::new(bin).arg("scan").arg(&card).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("exFAT \"EOS_DIGITAL\""), "{text}");
    assert!(text.contains("100CANON/IMG_0001.JPG"), "{text}");
    assert!(text.contains("100CANON/IMG_0002.JPG"), "{text}");

    let json = Command::new(bin).args(["scan", "--json"]).arg(&card).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v[0]["files"].as_array().unwrap().len(), 2);

    let outdir = dir.path().join("recovered");
    let out =
        Command::new(bin).arg("recover").arg(&card).arg("--to").arg(&outdir).args(["--only", "jpg"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let recovered = walk(&outdir);
    let img1 = recovered.iter().find(|p| p.ends_with("100CANON/IMG_0001.JPG")).expect("IMG_0001 restored");
    assert_eq!(std::fs::read(img1).unwrap(), photo);
}

#[test]
fn scan_and_recover_deleted_files_on_fat32_stick() {
    use foundling_testkit::fat::{FatImage, FatKind, Layout as FatLayout};
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 512, "USB STICK");
    let docs = img.mkdir(img.root(), "Documents");
    let trip = img.mkdir(img.root(), "Trip photos");
    let report = pattern::bytes(3, 40_000);
    let f = img.add_file(docs, "Quarterly report.pdf", &report, FatLayout::Contiguous);
    let photo = pattern::fake_jpeg(4, 70_000);
    img.add_file(trip, "IMG_0001.JPG", &photo, FatLayout::Contiguous);
    img.delete(f);
    img.delete(trip);

    let dir = tempfile::tempdir().unwrap();
    let stick = dir.path().join("stick.img");
    std::fs::write(&stick, img.into_mbr_disk(1 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");

    let out = Command::new(bin).arg("scan").arg(&stick).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("FAT32 \"USB STICK\""), "{text}");
    assert!(text.contains("Documents/Quarterly report.pdf"), "{text}");
    assert!(text.contains("Trip photos/_MG_0001.JPG"), "{text}");

    let json = Command::new(bin).args(["scan", "--json"]).arg(&stick).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v[0]["volume"]["fs"], "fat32");
    assert_eq!(v[0]["files"].as_array().unwrap().len(), 2);

    let outdir = dir.path().join("recovered");
    let out = Command::new(bin).arg("recover").arg(&stick).arg("--to").arg(&outdir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let recovered = walk(&outdir);
    let pdf = recovered.iter().find(|p| p.ends_with("Documents/Quarterly report.pdf")).expect("report restored");
    assert_eq!(std::fs::read(pdf).unwrap(), report);
    let jpg = recovered.iter().find(|p| p.ends_with("Trip photos/_MG_0001.JPG")).expect("photo restored");
    assert_eq!(std::fs::read(jpg).unwrap(), photo);
}

#[test]
fn scan_and_recover_deleted_files_on_ntfs_drive() {
    use foundling_testkit::ntfs::{FileOptions, Layout as NtfsLayout, NtfsImage};
    let mut img = NtfsImage::format(16 << 20, 4096, "My Passport");
    let docs = img.mkdir(img.root(), "Documents");
    let thesis = pattern::bytes(5, 90_000);
    let f = img.add_file(docs, "Thesis final.docx", &thesis, NtfsLayout::Contiguous);
    let note = b"a small note kept inside the MFT record".to_vec();
    let n = img.add_file(docs, "note.txt", &note, NtfsLayout::Resident);
    let comp = FileOptions { compressed: true, ..FileOptions::default() };
    let log = "12:00 backup finished without errors\n".repeat(3000).into_bytes();
    let c = img.add_file_with(docs, "packed.log", &log, NtfsLayout::Contiguous, comp);
    let enc = FileOptions { encrypted: true, ..FileOptions::default() };
    let s = img.add_file_with(docs, "secret.xlsx", &pattern::bytes(6, 8192), NtfsLayout::Contiguous, enc);
    for x in [f, n, c, s] {
        img.delete(x);
    }

    let dir = tempfile::tempdir().unwrap();
    let drive = dir.path().join("passport.img");
    std::fs::write(&drive, img.into_mbr_disk(1 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");

    let out = Command::new(bin).arg("scan").arg(&drive).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("NTFS \"My Passport\""), "{text}");
    assert!(text.contains("Documents/Thesis final.docx"), "{text}");

    let json = Command::new(bin).args(["scan", "--json"]).arg(&drive).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v[0]["volume"]["fs"], "ntfs");

    let outdir = dir.path().join("recovered");
    let out = Command::new(bin).arg("recover").arg(&drive).arg("--to").arg(&outdir).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("skipped:") && text.contains("encrypted by Windows (EFS)"), "{text}");
    let recovered = walk(&outdir);
    let doc = recovered.iter().find(|p| p.ends_with("Documents/Thesis final.docx")).expect("thesis restored");
    assert_eq!(std::fs::read(doc).unwrap(), thesis);
    let txt = recovered.iter().find(|p| p.ends_with("Documents/note.txt")).expect("note restored");
    assert_eq!(std::fs::read(txt).unwrap(), note);
    let packed = recovered.iter().find(|p| p.ends_with("Documents/packed.log")).expect("compressed log restored");
    assert_eq!(std::fs::read(packed).unwrap(), log);
    assert!(!recovered.iter().any(|p| p.ends_with("secret.xlsx")), "no stand-in full of ciphertext");
}

fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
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

#[test]
fn intake_flags_drive_carving_on_a_reused_card() {
    use foundling_testkit::samples::{Exif, jpeg};
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let photo = jpeg(7, 1024, 768, Some(&Exif::canon("2024:06:01 12:30:10")));
    img.add_file(cam, "IMG_0001.JPG", &photo, Layout::Contiguous);
    img.quick_format();
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    // The camera writes a small settings file into the old 100CANON folder's cluster.
    img.add_file(dcim, "SETTINGS.DAT", b"camera settings", Layout::Contiguous);

    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");
    let intake = ["--what", "formatted", "--format-took", "quick", "--used-since", "little", "--media", "card"];

    let out = Command::new(bin).arg("scan").arg(&card).args(intake).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(err.contains("search the free space for files by their content"), "{err}");
    assert!(text.contains("Found by content/Photos/2024-06-01 12-30-10 Canon EOS R6"), "{text}");

    // Telling Foundling not to carve leaves the photo unfound, and it says so.
    let out = Command::new(bin).arg("scan").arg(&card).args(intake).arg("--no-carve").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("searching by content was turned off"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("Found by content"));

    let outdir = dir.path().join("rec");
    let out = Command::new(bin).arg("recover").arg(&card).args(intake).arg("--to").arg(&outdir).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let files = walk(&outdir);
    assert!(files.iter().any(|f| std::fs::read(f).unwrap() == photo), "{files:?}");
}

#[test]
fn noisy_drive_is_never_read() {
    let bin = env!("CARGO_BIN_EXE_foundling");
    let out = Command::new(bin)
        .args([
            "scan",
            "/nonexistent/device",
            "--what",
            "not-working",
            "--symptom",
            "noises",
            "--media",
            "external-hdd",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Turn it off now"), "{err}");
    assert!(err.contains("Nothing was read"), "{err}");
}

#[test]
fn image_then_scan_the_copy() {
    use foundling_testkit::samples::{Exif, jpeg};
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "EOS_DIGITAL");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let photo = jpeg(9, 640, 480, Some(&Exif::canon("2024:06:01 12:30:10")));
    let f = img.add_file(cam, "IMG_0001.JPG", &photo, Layout::Contiguous);
    img.delete(f);
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");
    let intake = ["--what", "deleted", "--used-since", "no", "--media", "card"];

    // `image`: an exact copy plus a ddrescue map, and the next step is shown.
    let copy = dir.path().join("copy.img");
    let out = Command::new(bin).arg("image").arg(&card).arg(&copy).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("Copied all"), "{err}");
    assert!(err.contains("foundling scan"), "{err}");
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&card).unwrap());
    let map = std::fs::read_to_string(dir.path().join("copy.img.map")).unwrap();
    assert!(map.lines().filter(|l| !l.starts_with('#')).any(|l| l.ends_with('+')), "{map}");

    // `scan --image-to`: copy first, then scan the copy.
    let copy2 = dir.path().join("copy2.img");
    let out = Command::new(bin).arg("scan").arg(&card).args(intake).arg("--image-to").arg(&copy2).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(&format!("Source: {}", copy2.display())), "{text}");
    assert!(text.contains("100CANON/IMG_0001.JPG"), "{text}");

    // Re-running on an existing copy resumes instead of overwriting.
    let out = Command::new(bin).arg("image").arg(&card).arg(&copy).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("Resuming"));
}

#[test]
fn blank_free_space_is_reported_before_carving() {
    // A card whose free space reads as zeros: what TRIM or a full format leaves.
    let img = ExfatImage::format(32 << 20, 32 * 1024, "BLANK");
    let dir = tempfile::tempdir().unwrap();
    let card = dir.path().join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    let bin = env!("CARGO_BIN_EXE_foundling");
    let out = Command::new(bin)
        .arg("scan")
        .arg(&card)
        .args(["--what", "formatted", "--format-took", "full", "--media", "card"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("of the free space reads as blank"), "{err}");
}

#[test]
fn unprotect_with_nothing_to_undo() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_foundling"))
        .arg("unprotect")
        .env("FOUNDLING_STATE_DIR", dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Nothing to undo"));
}

#[test]
fn repair_a_video_whose_index_was_never_written() {
    use foundling_testkit::camera::{self, Camera};
    let dir = tempfile::tempdir().unwrap();
    let cam = Camera::phone();
    let reference = dir.path().join("plays.mp4");
    std::fs::write(&reference, camera::movie(1, cam, 60).file).unwrap();
    let lost = camera::movie(2, cam, 90);
    let broken = dir.path().join("VID_0001.mp4");
    // Cut short in the middle of picture 70.
    std::fs::write(&broken, lost.without_index(lost.pictures[70].at.offset - lost.mdat.start + 100)).unwrap();
    let out = dir.path().join("fixed.mp4");
    let bin = env!("CARGO_BIN_EXE_foundling");
    let run = |extra: &[&str]| {
        Command::new(bin)
            .arg("repair-video")
            .arg("--reference")
            .arg(&reference)
            .arg(&broken)
            .arg(&out)
            .args(extra)
            .output()
            .unwrap()
    };
    // The temp folder is on the same drive as the broken video (where that
    // can be told): refused unless asked for.
    let first = run(&[]);
    let refused = String::from_utf8_lossy(&first.stderr).contains("refusing to write onto");
    if refused {
        assert!(!first.status.success());
        assert!(!out.exists());
    }
    let r = if refused { run(&["--allow-same-drive"]) } else { first };
    let text = String::from_utf8_lossy(&r.stdout);
    assert!(r.status.success(), "{text}\n{}", String::from_utf8_lossy(&r.stderr));
    assert!(text.starts_with("Repaired: 2 s kept (HEVC, AAC sound)."), "{text}");
    assert!(text.contains("The recording was cut short there"), "{text}");
    assert!(out.exists());
    // Never over an existing file.
    let again = run(&["--allow-same-drive"]);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));
}
