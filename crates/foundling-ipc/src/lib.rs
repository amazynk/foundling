//! Carries session messages between the window and the privileged helper.
//!
//! The window runs as a normal user. When a recovery starts it calls
//! [`spawn_elevated`], which starts `foundling-helper` through the system's
//! own password prompt and returns a [`Connection`] that behaves exactly like
//! `foundling_session::in_process()`.
//!
//! # Wire format
//!
//! JSON lines: one `serde_json` message per line, `Command`s from the window
//! and `Event`s from the helper. The window speaks first with
//! `Command::Hello { version }`; the helper answers `Event::Hello` with its
//! own [`PROTOCOL_VERSION`] and whether it runs as root/administrator. A
//! version mismatch on either side ends the connection ([`IpcError::Version`]).
//!
//! # Transports
//!
//! | System | Elevation | Transport |
//! |---|---|---|
//! | Linux (and other Unix) | `pkexec` | the helper's stdin/stdout |
//! | macOS | `osascript … with administrator privileges` | the helper connects back to a Unix socket in a private 0700 folder |
//! | Windows | `Start-Process -Verb RunAs` | the helper connects back to `127.0.0.1` over TCP |
//!
//! On Windows the window also passes `--for-sid <its account's SID>`
//! (from `whoami /user`), because UAC doesn't tell the elevated helper who
//! asked; the helper's session then only reads and writes what that
//! account could (`foundling_session::Caller::Account`).
//!
//! A connect-back helper must send a random one-time token as its first
//! line; it is compared in constant time. The window accepts exactly one
//! authenticated client and then closes the listener.
//!
//! The helper side lives here too ([`run_helper`]), so the whole transport is
//! in one crate.

mod forward;
mod helper;
mod launch;
mod token;
mod window;
mod wire;

pub use forward::install_forwarding_logger;
pub use helper::{HelperMode, parse_helper_args, run_helper, serve_connect_back, serve_stdio};
pub use window::{Transport, helper_candidates, helper_path, spawn_elevated, spawn_unelevated};

pub use foundling_api::PROTOCOL_VERSION;

/// Sent as `Event::Error` when the helper goes away without being asked to.
pub const HELPER_STOPPED_MESSAGE: foundling_api::Message = foundling_api::Message::HelperStopped;

/// Environment variable that points the window at a different helper binary
/// (for development).
pub const HELPER_ENV: &str = "FOUNDLING_HELPER";

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    /// The person said no to the system's password prompt.
    #[error("permission was not given")]
    Declined,
    #[error("the helper could not be started: {0}")]
    Spawn(String),
    #[error("the helper is a different version")]
    Version,
    /// The connection broke while setting it up.
    #[error("lost contact with the helper: {0}")]
    Io(#[from] std::io::Error),
    /// The helper was started with arguments it doesn't understand.
    #[error("{0}")]
    Usage(String),
}
