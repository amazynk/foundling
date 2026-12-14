//! Protection against a real (loop) block device. Needs root, so it only
//! runs with `FOUNDLING_ROOT_TESTS=1` and `FOUNDLING_STATE_DIR` set:
//!
//! ```sh
//! cargo test -p foundling-sys --test protect_root --no-run   # note the binary path
//! sudo FOUNDLING_ROOT_TESTS=1 FOUNDLING_STATE_DIR=/run/foundling-test <binary> --test-threads=1
//! ```
//!
//! The state folder must be root's, and so must every folder above it: undo
//! records anywhere a normal user could write are ignored.
//!
//! Each run leaves one loop device with discard blocked until reboot (see
//! `protect` docs: the kernel can't re-enable it).
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use foundling_sys::protect::{self, Outcome, ProtectOptions, Step};

fn enabled() -> bool {
    std::env::var_os("FOUNDLING_ROOT_TESTS").is_some() && std::env::var_os("FOUNDLING_STATE_DIR").is_some()
}

fn sh(prog: &str, args: &[&str]) -> (bool, String) {
    let o = Command::new(prog).args(args).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    (o.status.success(), text.trim().to_string())
}

struct Loop {
    dev: PathBuf,
    mnt: tempfile::TempDir,
    _dir: tempfile::TempDir,
}

impl Loop {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("disk.img");
        std::fs::File::create(&img).unwrap().set_len(64 << 20).unwrap();
        let (ok, dev) = sh("losetup", &["-f", "--show", img.to_str().unwrap()]);
        assert!(ok, "{dev}");
        let (ok, e) = sh("mkfs.ext4", &["-q", "-E", "nodiscard", &dev]);
        assert!(ok, "{e}");
        Self { dev: dev.into(), mnt: tempfile::tempdir().unwrap(), _dir: dir }
    }

    fn mount(&self) -> (bool, String) {
        sh("mount", &[self.dev.to_str().unwrap(), self.mnt.path().to_str().unwrap()])
    }

    fn name(&self) -> String {
        self.dev.file_name().unwrap().to_string_lossy().into_owned()
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = sh("umount", &[self.mnt.path().to_str().unwrap()]);
        let _ = sh("blockdev", &["--setrw", self.dev.to_str().unwrap()]);
        let _ = sh("losetup", &["-d", self.dev.to_str().unwrap()]);
    }
}

fn outcome(p: &protect::Protection, s: Step) -> Outcome {
    p.reports.iter().find(|r| r.step == s).map(|r| r.outcome.clone()).unwrap()
}

fn udisks_ignored(dev: &Path) -> bool {
    sh("udevadm", &["info", "--query=property", "--name", dev.to_str().unwrap()]).1.contains("UDISKS_IGNORE=1")
}

#[test]
fn protects_a_mounted_drive_and_restores_it() {
    if !enabled() {
        eprintln!("skipped: needs root (see file docs)");
        return;
    }
    let lp = Loop::new();
    assert!(lp.mount().0);
    let u = protect::usage(&lp.dev);
    assert_eq!(u.mounts.len(), 1, "{u:?}");
    assert!(!u.system);

    let p = protect::protect(&lp.dev, ProtectOptions::default());
    for r in &p.reports {
        eprintln!("{:?}: {:?} {}", r.step, r.outcome, r.note.as_deref().unwrap_or(""));
    }
    assert!(matches!(outcome(&p, Step::BlockDiscard), Outcome::Done | Outcome::NotNeeded));
    assert_eq!(outcome(&p, Step::BlockAutomount), Outcome::Done);
    assert_eq!(outcome(&p, Step::Unmount), Outcome::Done);
    assert_eq!(outcome(&p, Step::ReadOnly), Outcome::Done);
    assert!(!p.usage.in_use(), "{:?}", p.usage);

    let q = format!("/sys/block/{}/queue/discard_max_bytes", lp.name());
    assert_eq!(std::fs::read_to_string(&q).unwrap().trim(), "0");
    assert_eq!(sh("blockdev", &["--getro", lp.dev.to_str().unwrap()]).1, "1");
    assert!(udisks_ignored(&lp.dev));

    // Even if someone mounts it now, it's read-only, and TRIM is refused.
    let (ok, msg) = lp.mount();
    assert!(ok, "{msg}");
    let (trimmed, msg) = sh("fstrim", &[lp.mnt.path().to_str().unwrap()]);
    assert!(!trimmed, "fstrim must fail: {msg}");
    let (discarded, msg) = sh("blkdiscard", &["-f", lp.dev.to_str().unwrap()]);
    assert!(!discarded, "blkdiscard must fail: {msg}");
    let _ = sh("umount", &[lp.mnt.path().to_str().unwrap()]);

    let state = PathBuf::from(std::env::var_os("FOUNDLING_STATE_DIR").unwrap())
        .join(format!("protect-{}.json", std::process::id()));
    assert!(state.exists(), "undo records are written before changes");

    let problems = p.guard.restore();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(sh("blockdev", &["--getro", lp.dev.to_str().unwrap()]).1, "0");
    assert!(!udisks_ignored(&lp.dev));
    assert!(!state.exists());
}

#[test]
fn leftovers_from_a_crash_are_restored() {
    if !enabled() {
        return;
    }
    let lp = Loop::new();
    let p = protect::protect(&lp.dev, ProtectOptions { block_discard: false, ..ProtectOptions::default() });
    assert_eq!(outcome(&p, Step::ReadOnly), Outcome::Done);
    // Simulate a crash: the guard never runs, and the process is "gone".
    std::mem::forget(p.guard);
    let dir = PathBuf::from(std::env::var_os("FOUNDLING_STATE_DIR").unwrap());
    let ours = dir.join(format!("protect-{}.json", std::process::id()));
    let text = std::fs::read_to_string(&ours).unwrap();
    let dead = text.replacen(&format!("\"pid\": {}", std::process::id()), "\"pid\": 999999999", 1);
    std::fs::remove_file(&ours).unwrap();
    std::fs::write(dir.join("protect-999999999.json"), dead).unwrap();

    let msgs = protect::restore_leftovers();
    assert!(msgs.iter().any(|m| m.contains("writable again")), "{msgs:?}");
    assert_eq!(sh("blockdev", &["--getro", lp.dev.to_str().unwrap()]).1, "0");
    assert!(!udisks_ignored(&lp.dev));
    assert!(!dir.join("protect-999999999.json").exists());
}
