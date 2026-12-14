//! "Is a newer Foundling out?" in the window: a calm notice in the title
//! bar, never a dialog.
//!
//! The asking itself is `foundling-update` (its own thread, short timeout,
//! nothing personal sent). This module adds the window's rules:
//!
//! - the person can turn it off in **About** (`update-check=off` in the
//!   settings file), and [`foundling_update::OPT_OUT_ENV`] turns it off too;
//! - at most one check a day (`update-checked=<unix seconds>`), started a
//!   few seconds after the window is up so it never delays startup;
//! - what the last check found is remembered (`update-version`,
//!   `update-url`), so the notice is shown again on the next start without
//!   asking again, until this Foundling is that new.
//!
//! Builds without the `update-check` feature, or while
//! [`foundling_update::UPDATE_URL`] is unset, never touch the network and
//! show no setting.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use foundling_update::{Manifest, Outcome, Update};
use slint::ComponentHandle;

use crate::{AppWindow, Ui, settings};

const KEY_ON: &str = "update-check";
const KEY_LAST: &str = "update-checked";
const KEY_VERSION: &str = "update-version";
const KEY_URL: &str = "update-url";
/// The version whose notice the person closed: not shown again.
const KEY_HIDDEN: &str = "update-hidden";

/// At most one check in this long.
pub const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long after startup the check begins.
const DELAY: Duration = Duration::from_secs(3);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether the person wants the check (on unless they turned it off).
pub fn wanted(saved: Option<&str>) -> bool {
    saved.is_none_or(|v| v.trim() != "off")
}

/// Whether a check is due: none yet, none in the last [`INTERVAL`], or the
/// clock went back since.
pub fn due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|t| now < t || now - t >= INTERVAL.as_secs())
}

/// A remembered update, if it is still newer than this build (and still a
/// plain `https://` link).
pub fn remembered(version: Option<&str>, url: Option<&str>) -> Option<Update> {
    let m = Manifest { version: version?.to_string(), url: url?.to_string(), notes: String::new() };
    foundling_update::newer(foundling_update::CURRENT_VERSION, &m).ok().flatten()
}

fn show(app: &AppWindow, u: &Update) {
    if settings::load(KEY_HIDDEN).is_some_and(|v| v == u.version) {
        log::info!("update check: the notice for {} was closed before", u.version);
        return;
    }
    let ui = app.global::<Ui<'_>>();
    ui.set_update_version(u.version.as_str().into());
    ui.set_update_url(u.url.as_str().into());
}

/// Set up the About sheet's setting and the notice, and start the check
/// when one is due. Returns at once.
pub fn start(app: &AppWindow, demo: bool) {
    let ui = app.global::<Ui<'_>>();
    ui.set_version(foundling_update::CURRENT_VERSION.into());
    if demo {
        // Nothing real happens in the demo (the tour shows a pretend notice).
        return;
    }
    if !foundling_update::available() {
        log::debug!("update check: not in this build");
        return;
    }
    let on = wanted(settings::load(KEY_ON).as_deref());
    ui.set_update_setting(true);
    ui.set_update_on(on);
    if !on || foundling_update::turned_off_by_env() {
        log::info!("update check: turned off");
        return;
    }
    if let Some(u) = remembered(settings::load(KEY_VERSION).as_deref(), settings::load(KEY_URL).as_deref()) {
        log::info!("update check: Foundling {} is out (found earlier)", u.version);
        show(app, &u);
    }
    let last = settings::load(KEY_LAST).and_then(|v| v.parse::<u64>().ok());
    if !due(last, now()) {
        log::info!("update check: already checked in the last day");
        return;
    }
    let weak = app.as_weak();
    slint::Timer::single_shot(DELAY, move || {
        foundling_update::check_in_background(true, move |outcome| {
            // Back on the UI thread, which also keeps the settings file's
            // writes in one place.
            let _ = weak.upgrade_in_event_loop(move |app| finished(&app, outcome));
        });
    });
}

fn finished(app: &AppWindow, outcome: Outcome) {
    let checked = now().to_string();
    match outcome {
        Outcome::Available(u) => {
            settings::store(&[(KEY_LAST, &checked), (KEY_VERSION, &u.version), (KEY_URL, &u.url)]);
            // The person may have turned it off while the check ran.
            if app.global::<Ui<'_>>().get_update_on() {
                show(app, &u);
            }
        }
        Outcome::UpToDate => settings::store(&[(KEY_LAST, &checked), (KEY_VERSION, ""), (KEY_URL, "")]),
        // Offline and the like: try again tomorrow, quietly.
        Outcome::Failed(_) => settings::store(&[(KEY_LAST, &checked)]),
        Outcome::Skipped(_) => {}
    }
}

/// The person ticked or unticked "Check for a newer Foundling" in About.
pub fn set_wanted(app: &AppWindow, on: bool) {
    log::info!("update check turned {}", if on { "on" } else { "off" });
    settings::store(&[(KEY_ON, if on { "on" } else { "off" })]);
    let ui = app.global::<Ui<'_>>();
    ui.set_update_on(on);
    if !on {
        ui.set_update_version("".into());
    }
}

/// The person closed the notice: not again for this version.
pub fn hide(app: &AppWindow) {
    let ui = app.global::<Ui<'_>>();
    let version = ui.get_update_version();
    if !version.is_empty() {
        settings::store(&[(KEY_HIDDEN, version.as_str())]);
    }
    ui.set_update_version("".into());
}

/// Open the release page in the browser.
pub fn open(app: &AppWindow) {
    let url = app.global::<Ui<'_>>().get_update_url();
    if url.starts_with("https://") {
        crate::helplog::open_external(&url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_unless_turned_off() {
        assert!(wanted(None));
        assert!(wanted(Some("on")));
        assert!(!wanted(Some("off")));
        assert!(!wanted(Some(" off ")));
    }

    #[test]
    fn at_most_once_a_day() {
        let day = INTERVAL.as_secs();
        assert!(due(None, 1_000_000));
        assert!(!due(Some(1_000_000), 1_000_000));
        assert!(!due(Some(1_000_000), 1_000_000 + day - 1));
        assert!(due(Some(1_000_000), 1_000_000 + day));
        // The clock went back: check rather than wait for days.
        assert!(due(Some(1_000_000), 999_000));
    }

    #[test]
    fn remembered_only_while_newer() {
        let url = Some("https://example.org/get");
        assert!(remembered(Some("999.0.0"), url).is_some());
        assert!(remembered(Some(foundling_update::CURRENT_VERSION), url).is_none());
        assert!(remembered(Some("0.0.1"), url).is_none());
        assert!(remembered(Some("999.0.0"), Some("http://example.org/")).is_none());
        assert!(remembered(None, url).is_none());
        assert!(remembered(Some("999.0.0"), None).is_none());
    }
}
