//! Batch 7 CLI integration tests: manifests, checkpoint resume, rich filters,
//! --dry-run, --json across all commands, info/health, completions/man, and logging.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use foundling_testkit::exfat::{ExfatImage, Layout};
use foundling_testkit::pattern;

const BIN: &str = env!("CARGO_BIN_EXE_foundling");

fn make_test_card(dir: &std::path::Path) -> (std::path::PathBuf, Vec<u8>, Vec<u8>) {
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "CARD7");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let cam = img.mkdir(dcim, "100CANON", 1);
    let thumbs = img.mkdir(dcim, "THUMBS", 1);
    let big_jpg = pattern::fake_jpeg(10, 260_000);
    let thumb_jpg = pattern::fake_jpeg(11, 20_000);
    let txt_doc = pattern::bytes(12, 4_096);
    img.add_file(cam, "IMG_0001.JPG", &big_jpg, Layout::Contiguous);
    img.add_file(thumbs, "IMG_0001_thumb.JPG", &thumb_jpg, Layout::Contiguous);
    img.add_file(dcim, "NOTES.TXT", &txt_doc, Layout::Contiguous);
    img.quick_format();

    let card = dir.join("card.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();
    (card, big_jpg, txt_doc)
}

#[test]
fn save_scan_and_recover_from_scan_with_dry_run_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let (card, big_jpg, _txt_doc) = make_test_card(dir.path());
    let manifest = dir.path().join("card.scan.json");

    let scan_out = Command::new(BIN)
        .args(["scan", "--what", "formatted", "--format-took", "quick", "--media", "card", "--no-carve", "--save-scan"])
        .arg(&manifest)
        .arg(&card)
        .args(["--match", "*100CANON/*", "--min-size", "100K", "--json"])
        .output()
        .unwrap();
    assert!(scan_out.status.success(), "{}", String::from_utf8_lossy(&scan_out.stderr));
    let scan_json: serde_json::Value = serde_json::from_slice(&scan_out.stdout).unwrap();
    let files = scan_json[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{scan_json}");
    assert!(files[0]["path"].as_str().unwrap().contains("IMG_0001.JPG"));

    // Dry-run recover from saved manifest: nothing written to dest.
    let dry_dest = dir.path().join("dry_out");
    let dry_out = Command::new(BIN)
        .args(["recover", "--from-scan"])
        .arg(&manifest)
        .arg("-o")
        .arg(&dry_dest)
        .args(["--dry-run", "--json", "--exclude", "txt", "--exclude-path", "*thumb*", "--only-intact"])
        .arg(&card)
        .output()
        .unwrap();
    assert!(dry_out.status.success(), "{}", String::from_utf8_lossy(&dry_out.stderr));
    assert!(!dry_dest.exists(), "dry-run must not create destination folder");
    let dry_json: serde_json::Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["total_files"], 1);

    // Real recover from manifest without rescanning.
    let outdir = dir.path().join("out");
    let rec_out = Command::new(BIN)
        .args(["recover", "--from-scan"])
        .arg(&manifest)
        .arg("-o")
        .arg(&outdir)
        .args(["--json", "--exclude", "txt", "--exclude-path", "*thumb*", "--max-size", "500K"])
        .arg(&card)
        .output()
        .unwrap();
    assert!(rec_out.status.success(), "{}", String::from_utf8_lossy(&rec_out.stderr));
    let rec_json: serde_json::Value = serde_json::from_slice(&rec_out.stdout).unwrap();
    assert_eq!(rec_json["total_files"], 1);
    let rel_path = files[0]["path"].as_str().unwrap();
    let saved = outdir.join(rel_path);
    assert_eq!(std::fs::read(&saved).unwrap(), big_jpg);

    // Fingerprint check refuses applying the manifest to a different image.
    let wrong = dir.path().join("other.img");
    std::fs::write(&wrong, vec![0u8; 8 << 20]).unwrap();
    let mismatch = Command::new(BIN)
        .args(["recover", "--from-scan"])
        .arg(&manifest)
        .arg("-o")
        .arg(dir.path().join("other_out"))
        .arg(&wrong)
        .output()
        .unwrap();
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("different source"));
}

#[test]
fn scan_checkpoint_and_resume_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let img = ExfatImage::format(16 << 20, 32 * 1024, "CKPT");
    let card = dir.path().join("ckpt_card.img");
    std::fs::write(&card, img.into_mbr_disk(1 << 20)).unwrap();
    let ckpt = dir.path().join("scan.ckpt.json");

    let first = Command::new(BIN)
        .args(["scan", "--what", "formatted", "--format-took", "full", "--media", "card", "--carve", "--checkpoint"])
        .arg(&ckpt)
        .args(["--json"])
        .arg(&card)
        .output()
        .unwrap();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    assert!(ckpt.exists());

    let resumed = Command::new(BIN)
        .args(["scan", "--what", "formatted", "--format-took", "full", "--media", "card", "--carve", "--resume"])
        .arg(&ckpt)
        .args(["--json"])
        .arg(&card)
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{}", String::from_utf8_lossy(&resumed.stderr));
    let v: serde_json::Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert!(v.is_array());
}

#[test]
fn json_outputs_for_image_repair_video_unprotect_info_and_health() {
    use foundling_testkit::camera::{self, Camera};
    let dir = tempfile::tempdir().unwrap();
    let (card, _, _) = make_test_card(dir.path());

    // info --json
    let info = Command::new(BIN).args(["info", "--json"]).arg(&card).output().unwrap();
    assert!(info.status.success(), "{}", String::from_utf8_lossy(&info.stderr));
    let info_json: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info_json["kind"], "raw_image");
    assert_eq!(info_json["targets"][0]["volumes"][0]["fs"], "exfat");

    // health --json on a non-device file reports valid JSON status cleanly
    let health = Command::new(BIN).args(["health", "--json"]).arg(&card).output().unwrap();
    assert!(health.status.success(), "{}", String::from_utf8_lossy(&health.stderr));
    let health_json: serde_json::Value = serde_json::from_slice(&health.stdout).unwrap();
    assert!(health_json["status"].is_string());

    // unprotect --json
    let unprot =
        Command::new(BIN).args(["unprotect", "--json"]).env("FOUNDLING_STATE_DIR", dir.path()).output().unwrap();
    assert!(unprot.status.success());
    let unprot_json: serde_json::Value = serde_json::from_slice(&unprot.stdout).unwrap();
    assert_eq!(unprot_json["restored"], 0);

    // image --json
    let dest_dir = dir.path().join("img_dest");
    std::fs::create_dir_all(&dest_dir).unwrap();
    let img_out = dest_dir.join("copy.img");
    let img = Command::new(BIN).args(["image", "--json"]).arg(&card).arg(&img_out).output().unwrap();
    assert!(img.status.success(), "{}", String::from_utf8_lossy(&img.stderr));
    let img_json: serde_json::Value = serde_json::from_slice(&img.stdout).unwrap();
    assert_eq!(img_json["complete"], true);

    // repair-video --json
    let cam = Camera::phone();
    let reference = dir.path().join("good.mp4");
    std::fs::write(&reference, camera::movie(1, cam, 60).file).unwrap();
    let lost = camera::movie(2, cam, 90);
    let broken = dir.path().join("broken.mp4");
    std::fs::write(&broken, lost.without_index(lost.pictures[70].at.offset - lost.mdat.start + 100)).unwrap();
    let repaired = dir.path().join("fixed.mp4");
    let rep = Command::new(BIN)
        .args(["repair-video", "--json", "--allow-same-drive", "-r"])
        .arg(&reference)
        .arg(&broken)
        .arg(&repaired)
        .output()
        .unwrap();
    assert!(rep.status.success(), "{}", String::from_utf8_lossy(&rep.stderr));
    let rep_json: serde_json::Value = serde_json::from_slice(&rep.stdout).unwrap();
    assert_eq!(rep_json["codec"], "HEVC");
    assert_eq!(rep_json["stop"], "cut");
}

#[test]
fn completions_man_and_logging_flags_work() {
    let dir = tempfile::tempdir().unwrap();
    for sh in ["bash", "zsh", "fish", "powershell"] {
        let out = Command::new(BIN).args(["completions", sh]).output().unwrap();
        assert!(out.status.success(), "{sh}");
        assert!(!out.stdout.is_empty(), "{sh} stdout empty");
    }

    let man = Command::new(BIN).arg("man").output().unwrap();
    assert!(man.status.success());
    let man_text = String::from_utf8_lossy(&man.stdout);
    assert!(man_text.contains(".TH FOUNDLING 1"));
    assert!(man_text.contains(".SS info"));

    let log_file = dir.path().join("logs/cli.log");
    let res =
        Command::new(BIN).arg("-q").arg("--log-file").arg(&log_file).args(["devices", "--json"]).output().unwrap();
    assert!(res.status.success());
    assert!(res.stderr.is_empty(), "-q must keep stderr empty: {}", String::from_utf8_lossy(&res.stderr));
    let _: serde_json::Value = serde_json::from_slice(&res.stdout).unwrap();
    assert!(log_file.exists());
}

#[test]
fn recover_dedup_skips_identical_content_across_dry_run_and_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut img = ExfatImage::format(32 << 20, 32 * 1024, "DEDUP");
    let dcim = img.mkdir(img.root(), "DCIM", 1);
    let sub = img.mkdir(dcim, "COPY", 1);
    let same = pattern::fake_jpeg(42, 64_000);
    let distinct = pattern::bytes(43, 12_000);
    img.add_file(dcim, "ORIG.JPG", &same, Layout::Contiguous);
    img.add_file(sub, "DUPE.JPG", &same, Layout::Contiguous);
    img.add_file(dcim, "OTHER.BIN", &distinct, Layout::Contiguous);
    img.quick_format();

    let card = dir.path().join("dedup.img");
    std::fs::write(&card, img.into_mbr_disk(4 << 20)).unwrap();

    let dry_out = dir.path().join("dry");
    let dry = Command::new(BIN)
        .args([
            "recover",
            "--what",
            "formatted",
            "--format-took",
            "quick",
            "--media",
            "card",
            "--no-carve",
            "--dedup",
            "--dry-run",
            "--json",
            "-o",
        ])
        .arg(&dry_out)
        .arg(&card)
        .output()
        .unwrap();
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["skipped_duplicates"], 1, "{dry_json}");
    assert_eq!(dry_json["total_files"], 2, "{dry_json}");

    let real_out = dir.path().join("out");
    let rec = Command::new(BIN)
        .args([
            "recover",
            "--what",
            "formatted",
            "--format-took",
            "quick",
            "--media",
            "card",
            "--no-carve",
            "--dedup",
            "--json",
            "-o",
        ])
        .arg(&real_out)
        .arg(&card)
        .output()
        .unwrap();
    assert!(rec.status.success(), "{}", String::from_utf8_lossy(&rec.stderr));
    let rec_json: serde_json::Value = serde_json::from_slice(&rec.stdout).unwrap();
    assert_eq!(rec_json["skipped_duplicates"], 1, "{rec_json}");
    assert_eq!(rec_json["total_files"], 2, "{rec_json}");
    let kept_paths: Vec<&str> =
        rec_json["sections"][0]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(kept_paths.len(), 2, "{kept_paths:?}");
    assert!(kept_paths.iter().any(|p| p.ends_with("ORIG.JPG")), "{kept_paths:?}");
    assert!(kept_paths.iter().any(|p| p.ends_with("OTHER.BIN")), "{kept_paths:?}");
    assert!(!kept_paths.iter().any(|p| p.ends_with("DUPE.JPG")), "{kept_paths:?}");
    for p in kept_paths {
        assert!(real_out.join(p).exists(), "missing written file: {p}");
    }
}
