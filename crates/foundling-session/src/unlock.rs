//! Encrypted volumes during a job: ask the window for each key, try it,
//! and add what's inside to the volumes searched.
//!
//! The job thread waits for `Unlock` or `SkipUnlock` (Stop ends the wait).
//! A key goes straight from the command to `foundling_engine::unlock` and
//! is wiped when dropped; it's never logged, not even its length.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use foundling_api::{Event, KeyKind, LockedVolume as ApiLocked, Message, Secret};
use foundling_block::SharedSource;
use foundling_crypt::{RecoveryKeyError, UnlockError};
use foundling_engine::{LockedVolume, OpenedVolume, open_unlocked, unlock};

use crate::control::{Control, Events, lock};

/// Keys (or skips) sent by the window, waiting for the job.
#[derive(Debug, Default)]
pub struct Keys {
    queue: Mutex<VecDeque<(u32, Option<Secret>)>>,
    cv: Condvar,
}

impl Keys {
    /// From `Unlock` (`Some`) or `SkipUnlock` (`None`).
    pub fn push(&self, volume: u32, key: Option<Secret>) {
        lock(&self.queue).push_back((volume, key));
        self.cv.notify_all();
    }

    /// The next answer for `volume`, or `None` once the job is stopped.
    /// Answers for other volumes are dropped (the window moved on).
    fn wait(&self, volume: u32, ctl: &Control) -> Option<Option<Secret>> {
        let mut q = lock(&self.queue);
        loop {
            if ctl.stopped() {
                return None;
            }
            while let Some((v, key)) = q.pop_front() {
                if v == volume {
                    return Some(key);
                }
                log::info!("ignoring an answer for encrypted volume {v} while waiting for {volume}");
            }
            q = self.cv.wait_timeout(q, Duration::from_millis(200)).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// Why a key didn't work, for the person. Never mentions the key; the
/// details (what is damaged, which feature) are in the log.
pub fn unlock_message(e: &UnlockError) -> Message {
    match e {
        UnlockError::WrongKey => Message::UnlockWrongKey,
        UnlockError::NeedsKey => Message::UnlockNeedsKey,
        UnlockError::RecoveryKey(RecoveryKeyError::Length { digits }) => {
            Message::RecoveryKeyLength { digits: *digits as u64 }
        }
        UnlockError::RecoveryKey(RecoveryKeyError::NotDigits) => Message::RecoveryKeyNotDigits,
        UnlockError::RecoveryKey(RecoveryKeyError::Group { group }) => {
            Message::RecoveryKeyTypo { group: *group as u64 }
        }
        UnlockError::NoRecoveryKey => Message::NoRecoveryKey,
        UnlockError::NoPassword => Message::NoPassword,
        UnlockError::Unsupported(_) => Message::UnlockUnsupported,
        UnlockError::Damaged(_) => Message::UnlockDamaged,
        UnlockError::Unreadable => Message::UnlockUnreadable,
    }
}

fn api_locked(i: u32, l: &LockedVolume) -> ApiLocked {
    ApiLocked {
        volume: i,
        scheme: l.scheme.to_string(),
        key: if l.is_bitlocker() { KeyKind::RecoveryKey } else { KeyKind::Passphrase },
        label: l.label.clone(),
        size: l.len,
        reason: l.reason.clone(),
    }
}

/// Unlock what can be unlocked. Returns the volumes inside, opened, and
/// whether the job was stopped while waiting.
pub fn unlock_all(
    src: &SharedSource,
    locked: &[LockedVolume],
    keys: &Keys,
    ctl: &Control,
    ev: &Events,
) -> (Vec<OpenedVolume>, bool) {
    let mut out = Vec::new();
    for (i, l) in locked.iter().enumerate() {
        let i = i as u32;
        log::info!(
            "encrypted volume {i}: {} at {} ({} bytes), cipher {}, protectors {:?}, unsupported {:?}, notes {:?}",
            l.scheme,
            l.offset,
            l.len,
            l.cipher,
            l.protectors,
            l.unsupported,
            l.notes
        );
        if l.unsupported.is_some() {
            let message = Message::sentences(vec![l.reason.clone(), Message::StaysLocked]);
            ev.send(Event::LeftLocked { volume: i, message });
            continue;
        }
        let mut attempt = if l.opens_without_key() {
            log::info!("encrypted volume {i}: protection is suspended (clear key); opening without asking");
            Some(None)
        } else {
            None
        };
        let mut asked = false;
        loop {
            let key: Option<Secret> = match attempt.take() {
                Some(k) => k,
                None => {
                    if !asked {
                        ev.send(Event::Locked(api_locked(i, l)));
                        asked = true;
                    }
                    match keys.wait(i, ctl) {
                        None => return (out, true),
                        Some(None) => {
                            log::info!("encrypted volume {i}: skipped by the person");
                            ev.send(Event::LeftLocked { volume: i, message: Message::StaysLocked });
                            break;
                        }
                        Some(Some(k)) => {
                            log::info!("encrypted volume {i}: a key was given; trying it");
                            Some(k)
                        }
                    }
                }
            };
            let t = std::time::Instant::now();
            let r = unlock(src, l, key.as_ref().map(Secret::expose));
            drop(key);
            match r {
                Ok(u) => {
                    let mut names = Vec::new();
                    for c in &u.volumes {
                        match open_unlocked(&u, c) {
                            Ok(v) => {
                                log::info!("opened {:?} inside encrypted volume {i}: {:?}", c.fs, v.info());
                                names.push(c.fs.to_string());
                                out.push(v);
                            }
                            Err(e) => log::warn!("can't open the {:?} inside encrypted volume {i}: {e} ({e:?})", c.fs),
                        }
                    }
                    log::info!(
                        "encrypted volume {i} unlocked in {} ms; file systems inside: {names:?}",
                        t.elapsed().as_millis()
                    );
                    ev.send(Event::Unlocked { volume: i, file_systems: names });
                    break;
                }
                Err(e) => {
                    let retry = e.can_retry();
                    log::info!(
                        "encrypted volume {i}: unlock failed after {} ms: {e:?} (retry {retry})",
                        t.elapsed().as_millis()
                    );
                    if !asked && retry {
                        // The clear key didn't work after all: ask.
                        continue;
                    }
                    ev.send(Event::UnlockFailed { volume: i, message: unlock_message(&e), retry });
                    if !retry {
                        ev.send(Event::LeftLocked { volume: i, message: Message::StaysLocked });
                        break;
                    }
                }
            }
        }
    }
    (out, false)
}
