//! Is a newer Foundling out?
//!
//! One small HTTPS GET of a JSON file, compared with this build's version.
//! The rules, all enforced here so the window can't get them wrong:
//!
//! - **It can be turned off**: by the person (the `enabled` argument, from
//!   the app's settings), by the environment ([`OPT_OUT_ENV`]), and at build
//!   time (without the `https` feature there is no network code at all;
//!   distribution packages and the Flatpak leave it out because their package
//!   manager updates Foundling).
//! - **It sends nothing about the person**: no query string, no cookies, no
//!   identifiers, and a fixed `User-Agent: Foundling` (not even the version:
//!   the comparison happens here, not on the server). The server sees what any
//!   HTTPS request shows: an IP address and the time.
//! - **It never gets in the way**: [`check_in_background`] runs on its own
//!   thread, gives up after [`TIMEOUT`], reads at most [`MAX_MANIFEST_BYTES`],
//!   and never panics into the caller. Every failure is an
//!   [`Outcome::Failed`] the window may log and otherwise ignore.
//! - **HTTPS only**, redirects included.
//!
//! The file at [`UPDATE_URL`] looks like this (unknown fields are ignored, so
//! it can grow):
//!
//! ```json
//! { "version": "0.2.0",
//!   "url": "https://github.com/amazynk/foundling/releases/tag/v0.2.0",
//!   "notes": "Recovers videos from more cameras." }
//! ```
//!
//! Using it from the window:
//!
//! ```no_run
//! // Show the "Check for updates" setting only when it can do something.
//! if foundling_update::available() {
//!     let enabled = true; // the person's setting
//!     foundling_update::check_in_background(enabled, |outcome| {
//!         if let foundling_update::Outcome::Available(u) = outcome {
//!             // Hand `u` to the UI thread (e.g. slint::invoke_from_event_loop).
//!             println!("Foundling {} is out: {}", u.version, u.url);
//!         }
//!     });
//! }
//! ```

use std::cmp::Ordering;
use std::fmt;
use std::time::Duration;

use semver::Version;
use serde::Deserialize;

/// Update checks stay disabled until a published feed is configured.
/// See the release manifest format and rollout steps in docs/packaging.md.
pub const UPDATE_URL: Option<&str> = None;

/// This build's version, the one compared with the manifest. All Foundling
/// crates share the workspace version, so this is the app's version too.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Set this environment variable (to anything but `0` or nothing) to turn
/// the check off, whatever the app's settings say. For administrators and
/// people who script Foundling.
pub const OPT_OUT_ENV: &str = "FOUNDLING_NO_UPDATE_CHECK";

/// The whole request, connecting included, gives up after this long.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The manifest is a few hundred bytes; anything over this is refused.
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024;

/// Release notes longer than this (in characters) are cut.
const MAX_NOTES_CHARS: usize = 2000;

/// The longest download link accepted.
const MAX_URL_LEN: usize = 2048;

/// A newer Foundling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// Its version, e.g. `0.2.0` (no leading `v`).
    pub version: String,
    /// Where to get it (always `https://`). Open it in the browser; never
    /// download and run anything automatically.
    pub url: String,
    /// A short note on what's new. Plain text; may be empty.
    pub notes: String,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A newer version is out.
    Available(Update),
    /// This is the newest version (or newer than the manifest).
    UpToDate,
    /// Nothing was asked, and why.
    Skipped(Skipped),
    /// The check didn't work (offline, timeout, bad file). For the log
    /// only: don't bother the person with it.
    Failed(Error),
}

/// Why no check was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skipped {
    /// The person (or [`OPT_OUT_ENV`]) turned it off.
    TurnedOff,
    /// This build has no network code (built without the `https` feature).
    NotBuiltIn,
    /// There is no [`UPDATE_URL`] yet.
    NoUrl,
}

/// Why a check failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn err(msg: impl Into<String>) -> Error {
    Error(msg.into())
}

/// Whether a check can ever do anything in this build: it was built with
/// the `https` feature and [`UPDATE_URL`] is set. When this is `false`,
/// the window should not show an update setting at all.
pub fn available() -> bool {
    cfg!(feature = "https") && UPDATE_URL.is_some()
}

/// Whether [`OPT_OUT_ENV`] turns the check off.
pub fn turned_off_by_env() -> bool {
    std::env::var_os(OPT_OUT_ENV).is_some_and(|v| !v.is_empty() && v != "0")
}

/// Check now, blocking for at most about [`TIMEOUT`]. `enabled` is the
/// person's setting. Prefer [`check_in_background`] from the window.
pub fn check(enabled: bool) -> Outcome {
    if !enabled || turned_off_by_env() {
        return Outcome::Skipped(Skipped::TurnedOff);
    }
    if !cfg!(feature = "https") {
        return Outcome::Skipped(Skipped::NotBuiltIn);
    }
    let Some(url) = UPDATE_URL else {
        return Outcome::Skipped(Skipped::NoUrl);
    };
    check_with(url, CURRENT_VERSION, fetch)
}

/// Check on a thread of its own and call `done` with the outcome there
/// (not on the caller's thread: forward it to the UI thread yourself).
/// Returns at once. A check that is skipped still calls `done`, right away
/// on that thread. If no thread can be started, `done` is not called.
pub fn check_in_background<F>(enabled: bool, done: F)
where
    F: FnOnce(Outcome) + Send + 'static,
{
    let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
        // A panic in the HTTP or TLS stack must not take anything else down.
        let outcome = std::panic::catch_unwind(|| check(enabled))
            .unwrap_or_else(|_| Outcome::Failed(err("the update check stopped unexpectedly")));
        match &outcome {
            Outcome::Available(u) => log::info!("Foundling {} is available ({})", u.version, u.url),
            Outcome::UpToDate => log::info!("Foundling {CURRENT_VERSION} is up to date"),
            Outcome::Skipped(why) => log::debug!("update check skipped: {why:?}"),
            Outcome::Failed(e) => log::info!("update check failed (ignored): {e}"),
        }
        done(outcome);
    });
    if let Err(e) = spawned {
        log::warn!("can't start the update check: {e}");
    }
}

/// The whole check with the network step passed in (tests use a fake).
fn check_with(url: &str, current: &str, fetch: impl FnOnce(&str) -> Result<Vec<u8>, Error>) -> Outcome {
    let result = fetch(url).and_then(|body| parse_manifest(&body)).and_then(|m| newer(current, &m));
    match result {
        Ok(Some(u)) => Outcome::Available(u),
        Ok(None) => Outcome::UpToDate,
        Err(e) => Outcome::Failed(e),
    }
}

/// The release manifest, as published.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Manifest {
    /// The newest release's version (`0.2.0`, or `v0.2.0`).
    pub version: String,
    /// Where to get it.
    pub url: String,
    /// What's new, plain text.
    #[serde(default)]
    pub notes: String,
}

/// Read a manifest. Refuses anything that isn't the expected JSON object
/// (unknown fields are fine).
pub fn parse_manifest(json: &[u8]) -> Result<Manifest, Error> {
    if json.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(err(format!("the update file is too large ({} bytes)", json.len())));
    }
    serde_json::from_slice(json).map_err(|e| err(format!("the update file isn't valid: {e}")))
}

/// Parse a version as people write it: surrounding spaces and a leading
/// `v` are allowed.
fn parse_version(s: &str) -> Result<Version, Error> {
    let t = s.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    Version::parse(t).map_err(|e| err(format!("{s:?} is not a version: {e}")))
}

/// The update `manifest` offers over `current`, if it is newer.
///
/// Versions compare by semver precedence (build metadata ignored). A
/// pre-release (`0.3.0-beta.1`) is only offered to someone already running
/// a pre-release. The link must be `https://`, and the notes are cut to a
/// sensible length with control characters removed, since the file comes
/// from the network.
pub fn newer(current: &str, manifest: &Manifest) -> Result<Option<Update>, Error> {
    let current = parse_version(current)?;
    let offered = parse_version(&manifest.version)?;
    if !offered.pre.is_empty() && current.pre.is_empty() {
        return Ok(None);
    }
    if offered.cmp_precedence(&current) != Ordering::Greater {
        return Ok(None);
    }
    let url = manifest.url.trim();
    if !url.starts_with("https://")
        || url.len() <= "https://".len()
        || url.len() > MAX_URL_LEN
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(err(format!("the update link {url:?} is not a plain https:// link")));
    }
    let notes: String =
        manifest.notes.trim().chars().filter(|&c| c == '\n' || !c.is_control()).take(MAX_NOTES_CHARS).collect();
    Ok(Some(Update { version: offered.to_string(), url: url.to_string(), notes }))
}

/// GET `url` over HTTPS: short timeout, small body, no identifying headers.
#[cfg(feature = "https")]
fn fetch(url: &str) -> Result<Vec<u8>, Error> {
    if !url.starts_with("https://") {
        return Err(err(format!("refusing to check for updates over plain HTTP ({url})")));
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(TIMEOUT))
        .max_redirects(3)
        .user_agent("Foundling")
        .accept("application/json")
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(|e| err(format!("can't reach {url}: {e}")))?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_MANIFEST_BYTES)
        .read_to_vec()
        .map_err(|e| err(format!("can't read the update file: {e}")))
}

#[cfg(not(feature = "https"))]
fn fetch(_: &str) -> Result<Vec<u8>, Error> {
    Err(err("this build can't check for updates"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn manifest(version: &str) -> Manifest {
        Manifest { version: version.into(), url: "https://example.org/download".into(), notes: String::new() }
    }

    fn offered(current: &str, version: &str) -> Option<String> {
        newer(current, &manifest(version)).unwrap().map(|u| u.version)
    }

    #[test]
    fn newer_versions_are_offered() {
        assert_eq!(offered("0.1.0", "0.2.0").as_deref(), Some("0.2.0"));
        assert_eq!(offered("0.1.0", "0.1.1").as_deref(), Some("0.1.1"));
        assert_eq!(offered("0.9.9", "1.0.0").as_deref(), Some("1.0.0"));
        // Numeric, not text, comparison.
        assert_eq!(offered("0.9.0", "0.10.0").as_deref(), Some("0.10.0"));
        assert_eq!(offered("0.1.0", "v0.2.0").as_deref(), Some("0.2.0"));
        assert_eq!(offered("0.1.0", " V0.2.0 ").as_deref(), Some("0.2.0"));
    }

    #[test]
    fn same_or_older_versions_are_not() {
        assert_eq!(offered("0.2.0", "0.2.0"), None);
        assert_eq!(offered("0.2.0", "0.1.9"), None);
        assert_eq!(offered("0.10.0", "0.9.0"), None);
        // Build metadata doesn't make a version newer.
        assert_eq!(offered("0.2.0", "0.2.0+build.7"), None);
    }

    #[test]
    fn pre_releases_only_for_pre_release_users() {
        assert_eq!(offered("0.2.0", "0.3.0-beta.1"), None);
        assert_eq!(offered("0.3.0-beta.1", "0.3.0-beta.2").as_deref(), Some("0.3.0-beta.2"));
        assert_eq!(offered("0.3.0-beta.2", "0.3.0").as_deref(), Some("0.3.0"));
        assert_eq!(offered("0.3.0-beta.2", "0.3.0-alpha.9"), None);
        assert_eq!(offered("0.3.0-rc.1", "0.4.0-beta.1").as_deref(), Some("0.4.0-beta.1"));
    }

    #[test]
    fn bad_versions_are_errors() {
        assert!(newer("0.1.0", &manifest("two")).is_err());
        assert!(newer("0.1.0", &manifest("1.2")).is_err());
        assert!(newer("0.1.0", &manifest("")).is_err());
        assert!(newer("nonsense", &manifest("0.2.0")).is_err());
    }

    #[test]
    fn the_running_version_parses() {
        assert!(parse_version(CURRENT_VERSION).is_ok());
        assert_eq!(newer(CURRENT_VERSION, &manifest(CURRENT_VERSION)).unwrap(), None);
    }

    #[test]
    fn links_must_be_https() {
        for url in [
            "http://example.org/x",
            "https://",
            "ftp://example.org/x",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://example.org/a b",
            "https://example.org/\u{0}",
        ] {
            let m = Manifest { url: url.into(), ..manifest("9.0.0") };
            assert!(newer("0.1.0", &m).is_err(), "{url:?} was accepted");
        }
        let m = Manifest { url: "  https://example.org/get  ".into(), ..manifest("9.0.0") };
        assert_eq!(newer("0.1.0", &m).unwrap().unwrap().url, "https://example.org/get");
        // An older release with a bad link is simply not offered.
        let m = Manifest { url: "http://x".into(), ..manifest("0.0.1") };
        assert_eq!(newer("0.1.0", &m).unwrap(), None);
    }

    #[test]
    fn notes_are_cleaned_and_cut() {
        let m = Manifest { notes: "  Faster.\n\u{1b}[31mRed\u{7}\r\n".into(), ..manifest("9.0.0") };
        assert_eq!(newer("0.1.0", &m).unwrap().unwrap().notes, "Faster.\n[31mRed");
        let m = Manifest { notes: "é".repeat(5000), ..manifest("9.0.0") };
        assert_eq!(newer("0.1.0", &m).unwrap().unwrap().notes.chars().count(), MAX_NOTES_CHARS);
    }

    #[test]
    fn manifest_parsing() {
        let m = parse_manifest(
            br#"{"version":"0.2.0","url":"https://example.org/v0.2.0","notes":"New.","published":"2027-01-01","extra":{"a":1}}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            Manifest { version: "0.2.0".into(), url: "https://example.org/v0.2.0".into(), notes: "New.".into() }
        );
        // Notes are optional.
        let m = parse_manifest(br#"{"version":"0.2.0","url":"https://example.org/"}"#).unwrap();
        assert_eq!(m.notes, "");
    }

    #[test]
    fn bad_manifests_are_errors() {
        for json in [
            &b""[..],
            b"null",
            b"[]",
            b"<html>Not found</html>",
            br#"{"url":"https://example.org/"}"#,
            br#"{"version":"0.2.0"}"#,
            br#"{"version":2,"url":"https://example.org/"}"#,
            br#"{"version":"0.2.0","url":"https://example.org/""#,
        ] {
            assert!(parse_manifest(json).is_err(), "{:?} was accepted", String::from_utf8_lossy(json));
        }
        let mut big = br#"{"version":"0.2.0","url":"https://example.org/","notes":""#.to_vec();
        big.resize(MAX_MANIFEST_BYTES as usize + 10, b'a');
        big.extend_from_slice(br#""}"#);
        assert!(parse_manifest(&big).unwrap_err().to_string().contains("too large"));
    }

    #[test]
    fn whole_check_with_a_fake_server() {
        let body = |json: &'static str| move |_: &str| Ok(json.as_bytes().to_vec());
        let url = "https://updates.example.org/foundling.json";
        assert_eq!(
            check_with(url, "0.1.0", body(r#"{"version":"0.2.0","url":"https://example.org/get","notes":"Hi"}"#)),
            Outcome::Available(Update {
                version: "0.2.0".into(),
                url: "https://example.org/get".into(),
                notes: "Hi".into()
            })
        );
        assert_eq!(
            check_with(url, "0.2.0", body(r#"{"version":"0.2.0","url":"https://example.org/"}"#)),
            Outcome::UpToDate
        );
        assert!(matches!(check_with(url, "0.1.0", body("oops")), Outcome::Failed(_)));
        assert!(matches!(check_with(url, "0.1.0", |_: &str| Err(err("offline"))), Outcome::Failed(_)));
    }

    #[test]
    fn turned_off_never_reaches_the_network() {
        assert_eq!(check(false), Outcome::Skipped(Skipped::TurnedOff));
    }

    #[test]
    fn nothing_happens_without_a_url_or_network_code() {
        // UPDATE_URL is None for now, so this can't touch the network.
        let expected = if !cfg!(feature = "https") {
            Skipped::NotBuiltIn
        } else if UPDATE_URL.is_none() {
            Skipped::NoUrl
        } else {
            return;
        };
        if !turned_off_by_env() {
            assert_eq!(check(true), Outcome::Skipped(expected));
        }
        assert!(!available() || UPDATE_URL.is_some());
    }

    #[test]
    fn background_check_reports_back() {
        let (tx, rx) = std::sync::mpsc::channel();
        check_in_background(false, move |o| {
            let _ = tx.send(o);
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), Outcome::Skipped(Skipped::TurnedOff));
    }

    #[cfg(feature = "https")]
    #[test]
    fn plain_http_is_refused_before_connecting() {
        assert!(fetch("http://127.0.0.1:9/x").unwrap_err().to_string().contains("plain HTTP"));
    }
}
