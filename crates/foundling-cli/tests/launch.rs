//! `foundling` alone, `--gui` and `--cli`, with a stand-in for the window
//! (`$FOUNDLING_GUI_PATH`), so no window is ever opened.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_foundling");

/// A stand-in window program: writes its arguments, one per line, to
/// `<stub>.args` (complete or not at all), answers `--help`, and then runs
/// `then` (shell).
fn stub(dir: &Path, then: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("foundling-gui");
    let script = format!(
        "#!/bin/sh\n\
         for a in \"$@\"; do printf '%s\\n' \"$a\"; done >\"$0.args.part\"\n\
         mv \"$0.args.part\" \"$0.args\"\n\
         if [ \"$1\" = --help ]; then echo 'stand-in window help'; exit 3; fi\n\
         {then}\n"
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The arguments the stand-in got, once it has run (it isn't waited for).
fn args_seen(stub: &Path) -> Option<Vec<String>> {
    let file = stub.with_extension("args");
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if let Ok(text) = std::fs::read_to_string(&file) {
            return Some(text.lines().map(String::from).collect());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// Run `foundling` with no terminal (stdin is empty, stdout and stderr are
/// captured).
fn run(gui: &Path, args: &[&str]) -> Output {
    Command::new(BIN).args(args).env("FOUNDLING_GUI_PATH", gui).stdin(Stdio::null()).output().unwrap()
}

#[test]
fn alone_without_a_terminal_opens_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let gui = stub(dir.path(), "");
    let out = run(&gui, &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "no help without a terminal: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(args_seen(&gui), Some(vec![]));
}

#[test]
fn gui_passes_the_other_arguments_on() {
    let dir = tempfile::tempdir().unwrap();
    let gui = stub(dir.path(), "");
    let out = run(&gui, &["--gui", "--demo", "two words"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(args_seen(&gui), Some(vec!["--demo".to_string(), "two words".to_string()]));
}

#[test]
fn gui_gives_the_terminal_back_at_once() {
    let dir = tempfile::tempdir().unwrap();
    // A window that stays open for a minute, and says its process id.
    let gui = stub(dir.path(), "echo $$ >\"$0.pid\"; exec sleep 60 >/dev/null 2>&1 </dev/null");
    let t = Instant::now();
    let status = Command::new(BIN)
        .arg("--gui")
        .env("FOUNDLING_GUI_PATH", &gui)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(t.elapsed() < Duration::from_secs(30), "foundling waited for the window");
    assert!(args_seen(&gui).is_some());
    let pid = gui.with_extension("pid");
    let t = Instant::now();
    while !pid.exists() && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Ok(pid) = std::fs::read_to_string(&pid) {
        let _ = Command::new("kill").arg(pid.trim()).status();
    }
}

#[test]
fn gui_help_is_waited_for_and_shown() {
    let dir = tempfile::tempdir().unwrap();
    let gui = stub(dir.path(), "");
    let out = run(&gui, &["--gui", "--help"]);
    assert_eq!(out.status.code(), Some(3), "the window's exit code is passed on");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "stand-in window help\n");
}

#[test]
fn missing_window_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let gui = dir.path().join("not-here");
    let out = run(&gui, &["--gui"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("Foundling's window isn't installed here"), "{err}");
    assert!(err.contains(&gui.display().to_string()), "says where it looked: {err}");
    assert!(err.contains("To get it") || err.contains("reinstall"), "says how to get it: {err}");
    assert!(err.contains("foundling --help"), "{err}");
    // The same without a terminal and without arguments.
    assert_eq!(run(&gui, &[]).status.code(), Some(1));
}

#[test]
fn gui_and_cli_together_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let gui = stub(dir.path(), "");
    for args in [&["--gui", "--cli"][..], &["--cli", "--gui", "--demo"], &["--cli", "devices", "--gui"]] {
        let out = run(&gui, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("--gui and --cli can't be used together"), "{err}");
    }
    assert!(!gui.with_extension("args").exists(), "the window wasn't started");
}

#[test]
fn cli_keeps_to_the_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let gui = stub(dir.path(), "");
    // No command: the usual usage error, not the window.
    let out = run(&gui, &["--cli"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Usage: foundling"));
    // With a command, `--cli` is simply removed.
    let out = run(&gui, &["--cli", "--version"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("foundling "));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!gui.with_extension("args").exists(), "the window wasn't started");
}
