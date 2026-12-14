//! Runs the real `foundling-helper` binary, unelevated, over every transport
//! and exchanges Hello, ListDrives and Shutdown with it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use foundling_api::{Command, Event};
use foundling_ipc::{HELPER_STOPPED_MESSAGE, Transport, spawn_unelevated};

const WAIT: Duration = Duration::from_secs(60);

fn exchange(transport: Transport) {
    let helper = Path::new(env!("CARGO_BIN_EXE_foundling-helper"));
    // Hello happens inside spawn_unelevated.
    let conn = spawn_unelevated(helper, transport).unwrap_or_else(|e| panic!("{transport:?}: {e}"));
    assert_eq!(conn.privileged, running_as_admin());

    conn.commands.send(Command::ListDrives).unwrap();
    // The session answers with `Drives` (an `Error` other than the helper
    // stopping passes too); either way the reply came over the wire from the helper.
    // The helper's log lines come along on the same stream.
    let reply = std::iter::from_fn(|| conn.events.recv_timeout(WAIT).ok())
        .find(|e| !matches!(e, Event::Log { .. }))
        .expect("a reply to ListDrives");
    match &reply {
        Event::Drives { .. } => {}
        Event::Error { message } => assert_ne!(*message, HELPER_STOPPED_MESSAGE),
        other => panic!("unexpected reply {other:?}"),
    }

    conn.commands.send(Command::Shutdown).unwrap();
    // The helper exits and the stream ends, without a "stopped unexpectedly".
    loop {
        match conn.events.recv_timeout(WAIT) {
            Ok(Event::Error { message }) => assert_ne!(message, HELPER_STOPPED_MESSAGE),
            Ok(_) => {}
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("{transport:?}: helper didn't exit after Shutdown"),
        }
    }
}

/// Whether the test (and so the helper it starts) runs as root or
/// administrator. Wine runs every program as an administrator, so there
/// this is true.
fn running_as_admin() -> bool {
    if cfg!(windows) {
        // What the helper itself asks: `net session` needs administrator rights.
        return foundling_sys::command("net").arg("session").output().is_ok_and(|o| o.status.success());
    }
    std::fs::read_to_string("/proc/self/status")
        .map(|s| s.lines().any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(2) == Some("0")))
        .unwrap_or(false)
}

#[test]
fn stdio() {
    exchange(Transport::Stdio);
}

#[cfg(unix)]
#[test]
fn unix_socket_connect_back() {
    exchange(Transport::UnixSocket);
}

#[test]
fn tcp_connect_back() {
    exchange(Transport::Tcp);
}

#[test]
fn closing_the_window_ends_the_helper() {
    let helper = Path::new(env!("CARGO_BIN_EXE_foundling-helper"));
    let conn = spawn_unelevated(helper, Transport::Tcp).unwrap();
    let foundling_api::Connection { commands, events, .. } = conn;
    drop(commands);
    // Dropping the sender is a clean goodbye: the stream just ends.
    loop {
        match events.recv_timeout(WAIT) {
            Ok(Event::Error { message }) => assert_ne!(message, HELPER_STOPPED_MESSAGE),
            Ok(_) => {}
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("helper didn't exit"),
        }
    }
}

#[test]
fn bad_arguments_are_refused() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_foundling-helper"))
        .arg("--connect")
        .arg("tcp:192.0.2.1:80")
        .arg("--token")
        .arg("0".repeat(64))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}
