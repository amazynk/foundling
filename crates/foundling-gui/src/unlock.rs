//! The unlock dialog (`ui/unlock.slint`): an encrypted drive was found and
//! the search waits for its key.
//!
//! The dialog's state lives here, apart from `AppState`: it opens on
//! `Locked`, shows `UnlockFailed` and retries, and closes on `Unlocked`,
//! `LeftLocked` or the end of the search. A BitLocker recovery key is
//! checked for typos (8 groups of 6 digits, each a multiple of 11) before
//! anything is sent. The key goes out as a [`Secret`] at once and the text
//! field is emptied; it's never logged.

use std::cell::RefCell;

use foundling_api::{Command, Event, KeyKind, LockedVolume, Secret};
use slint::{ComponentHandle, SharedString};

use crate::text::render;
use crate::tr::trf;
use crate::{AppWindow, Unlock};

thread_local! {
    /// The volume the dialog is asking about.
    static ASKING: RefCell<Option<LockedVolume>> = const { RefCell::new(None) };
}

/// A typo in what was typed, found before trying it (BitLocker recovery
/// keys only: anything else may be a password).
pub fn typo(text: &str, bitlocker: bool) -> Option<String> {
    if !bitlocker || !foundling_crypt::looks_like_recovery_key(text) {
        return None;
    }
    let e = foundling_crypt::parse_recovery_key(text).err()?;
    Some(render(&foundling_session::unlock_message(&foundling_crypt::UnlockError::RecoveryKey(e))))
}

fn title(l: &LockedVolume) -> String {
    let what = match &l.label {
        Some(label) => trf("“{name}”", &[("name", label)]),
        None => trf("A {size} part of this drive", &[("size", &crate::format::size(l.size))]),
    };
    match l.key {
        KeyKind::RecoveryKey => trf("{what} is locked with BitLocker", &[("what", &what)]),
        KeyKind::Passphrase => trf("{what} is encrypted", &[("what", &what)]),
    }
}

/// Wire up the dialog. `send` hands commands to the session.
pub fn install(app: &AppWindow, send: impl Fn(Command) + Clone + 'static) {
    let u = app.global::<Unlock<'_>>();
    let weak = app.as_weak();
    let send2 = send.clone();
    u.on_submit(move |text: SharedString| {
        let Some(app) = weak.upgrade() else { return };
        let Some(l) = ASKING.with(|a| a.borrow().clone()) else { return };
        let u = app.global::<Unlock<'_>>();
        if let Some(problem) = typo(&text, l.key == KeyKind::RecoveryKey) {
            u.set_problem(problem.into());
            return;
        }
        u.set_problem(SharedString::new());
        u.set_trying(true);
        log::info!("unlock: a key for encrypted volume {} was entered", l.volume);
        send(Command::Unlock { volume: l.volume, key: Secret::new(text.as_str()) });
    });
    let weak = app.as_weak();
    u.on_skip(move || {
        let Some(l) = ASKING.with(|a| a.borrow_mut().take()) else { return };
        if let Some(app) = weak.upgrade() {
            app.global::<Unlock<'_>>().set_open(false);
        }
        log::info!("unlock: encrypted volume {} skipped", l.volume);
        send2(Command::SkipUnlock { volume: l.volume });
    });
}

fn close(app: &AppWindow) {
    ASKING.with(|a| a.borrow_mut().take());
    let u = app.global::<Unlock<'_>>();
    u.set_open(false);
    u.set_trying(false);
    u.set_problem(SharedString::new());
}

/// Follow the session's events. Returns a line for the search's log, if any.
pub fn on_event(app: &AppWindow, e: &Event) -> Option<String> {
    let u = app.global::<Unlock<'_>>();
    match e {
        Event::Locked(l) => {
            u.set_bitlocker(l.key == KeyKind::RecoveryKey);
            // Recovery keys are shown so they can be checked; passwords hidden.
            u.set_hidden(l.key == KeyKind::Passphrase);
            u.set_title(title(l).into());
            u.set_reason(render(&l.reason).into());
            u.set_problem(SharedString::new());
            u.set_trying(false);
            u.set_open(true);
            ASKING.with(|a| *a.borrow_mut() = Some(l.clone()));
            Some(format!("encrypted: {} ({}), waiting for its key", l.scheme, crate::format::size(l.size)))
        }
        Event::UnlockFailed { message, retry, .. } => {
            u.set_trying(false);
            u.set_problem(render(message).into());
            if !retry {
                close(app);
            }
            Some(format!("unlock: {message}"))
        }
        Event::Unlocked { file_systems, .. } => {
            close(app);
            Some(if file_systems.is_empty() {
                "unlocked, but no file system Foundling can read was found inside".into()
            } else {
                format!("unlocked; searching {}", file_systems.join(", "))
            })
        }
        Event::LeftLocked { message, .. } => {
            close(app);
            Some(format!("left locked: {message}"))
        }
        Event::Finished { .. } | Event::Error { .. } | Event::Released => {
            close(app);
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_key_typos_are_caught_before_trying() {
        let good = "235818-357951-253979-013365-241120-245575-342914-591910";
        assert_eq!(typo(good, true), None);
        assert_eq!(typo(&good.replace('-', ""), true), None);
        let t = typo(&good.replacen("357951", "357915", 1), true).unwrap_or_default();
        assert!(t.starts_with("Group 2"), "{t}");
        assert!(typo(&good[..50], true).unwrap_or_default().contains("48 digits"));
        // Passwords and LUKS passphrases are never judged.
        assert_eq!(typo("hunter2", true), None);
        assert_eq!(typo(&good.replacen("357951", "357915", 1), false), None);
    }
}
