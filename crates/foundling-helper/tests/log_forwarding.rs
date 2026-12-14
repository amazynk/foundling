//! The helper's log reaches the window: the real `foundling-helper`
//! binary's `log` lines travel as `Event::Log` JSON lines, over every
//! transport, with values and reasons intact.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use foundling_api::{Answers, Command, DriveId, Event, LogLevel, WhatHappened, WhenHappened};
use foundling_ipc::{Transport, spawn_unelevated};

const WAIT: Duration = Duration::from_secs(60);

/// Talk to the helper, then collect everything it sent until it exits.
fn logs_over(transport: Transport) -> Vec<(LogLevel, String, String)> {
    let helper = Path::new(env!("CARGO_BIN_EXE_foundling-helper"));
    let conn = spawn_unelevated(helper, transport).unwrap_or_else(|e| panic!("{transport:?}: {e}"));
    let missing = DriveId("/nonexistent/foundling-test/card.img".into());
    let answers = Answers {
        what: WhatHappened::Deleted,
        when: WhenHappened::Today,
        used_since: Default::default(),
        matters: vec![],
    };
    conn.commands.send(Command::Plan { drive: missing, answers }).unwrap();
    conn.commands.send(Command::Shutdown).unwrap();
    let mut logs = Vec::new();
    loop {
        match conn.events.recv_timeout(WAIT) {
            Ok(Event::Log { level, component, message }) => logs.push((level, component, message)),
            Ok(_) => {}
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("{transport:?}: the helper didn't exit"),
        }
    }
    logs
}

fn check(transport: Transport) {
    let logs = logs_over(transport);
    let has = |component: &str, text: &str| logs.iter().any(|(_, c, m)| c == component && m.contains(text));
    // From the helper's own main, logged before the window connected.
    assert!(has("helper", "foundling-helper "), "{transport:?}: {logs:#?}");
    assert!(has("helper", "started: pid"), "{transport:?}: {logs:#?}");
    // From the transport, and from the session's handling of commands.
    assert!(has("ipc::helper", "serving the window"), "{transport:?}: {logs:#?}");
    assert!(has("session", "release: undoing the protection"), "{transport:?}: {logs:#?}");
    // A reason, with the value it's about.
    let refusal = logs
        .iter()
        .find(|(_, c, m)| c == "session" && m.contains("/nonexistent/foundling-test/card.img"))
        .unwrap_or_else(|| panic!("{transport:?}: no line about the missing drive: {logs:#?}"));
    assert!(refusal.0 <= LogLevel::Warn, "{refusal:?}");
    assert!(has("session", "telling the window: That drive isn't connected any more"), "{logs:#?}");
    // Never the connect-back token.
    assert!(logs.iter().all(|(_, _, m)| !m.contains("--token")), "{logs:#?}");
}

#[test]
fn over_stdio() {
    check(Transport::Stdio);
}

#[cfg(unix)]
#[test]
fn over_a_unix_socket() {
    check(Transport::UnixSocket);
}

#[test]
fn over_tcp() {
    check(Transport::Tcp);
}
