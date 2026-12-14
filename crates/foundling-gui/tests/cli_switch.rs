//! `foundling-gui --cli …` runs the command line with a stand-in for it
//! (`$FOUNDLING_CLI_PATH`), waits, and ends with its exit code.
//!
//! No window is made on this path. To be sure one could never reach the real
//! desktop, the program runs with no display at all (no `DISPLAY`, no
//! `WAYLAND_DISPLAY`) and its logs go to a temporary folder.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn stub(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("foundling");
    let script = "#!/bin/sh\n\
                  for a in \"$@\"; do printf '%s\\n' \"$a\"; done >\"$0.args\"\n\
                  echo 'stand-in command line'\n\
                  exit 7\n";
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn run(dir: &Path, cli: &Path, args: &[&str]) -> Output {
    let logs = dir.join("logs");
    Command::new(env!("CARGO_BIN_EXE_foundling-gui"))
        .args(args)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("SLINT_SCALE_FACTOR", "1")
        .env("FOUNDLING_LOG_DIR", &logs)
        .env("FOUNDLING_LANG", "en")
        .env("FOUNDLING_CLI_PATH", cli)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn cli_runs_the_command_line_and_passes_its_exit_code_on() {
    let dir = tempfile::tempdir().unwrap();
    let cli = stub(dir.path());
    let out = run(dir.path(), &cli, &["--cli", "scan", "card image.img", "--deep-search"]);
    assert_eq!(out.status.code(), Some(7), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "stand-in command line\n");
    let seen = std::fs::read_to_string(cli.with_extension("args")).unwrap();
    assert_eq!(seen, "scan\ncard image.img\n--deep-search\n");
    assert!(!dir.path().join("logs").exists(), "no window, no log");
}

#[test]
fn cli_and_gui_together_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cli = stub(dir.path());
    let out = run(dir.path(), &cli, &["--gui", "--cli", "devices"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("can't be used together"));
    assert!(!cli.with_extension("args").exists());
}

#[test]
fn missing_command_line_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("not-here");
    let out = run(dir.path(), &missing, &["--cli", "devices"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("isn't installed next to this one") && err.contains("not-here"), "{err}");
}

#[test]
fn help_mentions_cli() {
    let dir = tempfile::tempdir().unwrap();
    let cli = stub(dir.path());
    let out = run(dir.path(), &cli, &["--gui", "--help"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--cli") && text.contains("--demo"), "{text}");
    assert!(!cli.with_extension("args").exists());
}
