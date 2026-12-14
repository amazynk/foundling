//! Foundling's privileged helper. Started by the window with administrator
//! rights; protects and reads drives on its behalf.
//!
//! ```text
//! foundling-helper --stdio                                   (Linux, under pkexec)
//! foundling-helper --connect unix:PATH --token HEX           (macOS)
//! foundling-helper --connect tcp:127.0.0.1:PORT --token HEX --for-sid SID  (Windows)
//! ```
//!
//! It serves exactly one window and exits when that window says `Shutdown`
//! or goes away; the session undoes the drive protection on the way out.
//!
//! Exit codes avoid 126 and 127, which `pkexec` uses for "dismissed" and
//! "not authorised".

use std::process::ExitCode;

fn main() -> ExitCode {
    // Everything logged from here on goes to the window's log of this run
    // (the helper runs as root, so it never writes a log file itself).
    foundling_ipc::install_forwarding_logger();
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let at = info.location().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        log::error!("PANIC in the helper, thread {thread}{at}: {}\n{bt}", panic_message(info));
    }));
    let mode = match foundling_ipc::parse_helper_args(std::env::args_os().skip(1)) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("foundling-helper: {e}");
            return ExitCode::from(2);
        }
    };
    let privileged = privileged();
    log::info!(
        "foundling-helper {} started: pid {}, privileged {privileged}, mode {}, {} {}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        // Never the token.
        match &mode {
            foundling_ipc::HelperMode::Stdio => "stdio".to_string(),
            foundling_ipc::HelperMode::ConnectBack { addr, for_sid, .. } =>
                format!("connect back to {addr}, for account {for_sid:?}"),
        },
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    // A previous helper that crashed or was killed may have left a drive
    // read-only or offline. Put it back before anything else.
    for line in foundling_sys::protect::restore_leftovers() {
        log::warn!("left over from an earlier run: {line}");
    }
    let caller = match caller(&mode) {
        Ok(c) => c,
        Err(e) => {
            log::error!("won't work for this caller: {e}");
            eprintln!("foundling-helper: {e}");
            return ExitCode::from(2);
        }
    };
    log::info!("working for {caller:?}");
    match foundling_ipc::run_helper(&mode, privileged, move |c, e| foundling_session::serve_as(c, e, caller)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(foundling_ipc::IpcError::Version) => {
            eprintln!("foundling-helper: the window is a different version of Foundling");
            ExitCode::from(3)
        }
        Err(e) => {
            log::error!("the helper stopped: {e} ({e:?})");
            eprintln!("foundling-helper: {e}");
            ExitCode::from(1)
        }
    }
}

/// The text a panic was raised with.
fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    let p = info.payload();
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into())
}

/// Who this helper works for, so the session only reads and writes what
/// that person could choose. `pkexec` and `sudo` say so in the environment.
/// The macOS prompt doesn't, but the window made the socket's folder (0700,
/// its own), so the folder's owner is the person. On Windows the window
/// names its account with `--for-sid` (see `foundling_session::caller`).
fn caller(mode: &foundling_ipc::HelperMode) -> Result<foundling_session::Caller, String> {
    #[cfg(unix)]
    if let foundling_ipc::HelperMode::ConnectBack { addr, .. } = mode
        && let Some(path) = addr.strip_prefix("unix:")
        && let Some(dir) = std::path::Path::new(path).parent()
        && let Ok(m) = std::fs::symlink_metadata(dir)
        && m.is_dir()
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid() != 0 && privileged() {
            return Ok(foundling_session::Caller::for_uid(m.uid()));
        }
    }
    #[cfg(windows)]
    if let foundling_ipc::HelperMode::ConnectBack { for_sid: Some(sid), .. } = mode
        && privileged()
    {
        // The window asked for the fence: never run without it.
        return foundling_session::Caller::for_sid(sid)
            .ok_or_else(|| format!("{sid} is not an ordinary user account, so Foundling won't work on its behalf"));
    }
    let _ = mode;
    Ok(foundling_session::Caller::detect())
}

/// Whether we run as root / administrator.
#[cfg(target_os = "linux")]
fn privileged() -> bool {
    // The effective UID is the second field of `Uid:`.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(2) == Some("0")))
        .unwrap_or(false)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn privileged() -> bool {
    // Output is captured, never inherited: stdout may be the channel.
    // `/usr/bin/id`, never one from PATH.
    foundling_sys::command("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0")
}

#[cfg(windows)]
fn privileged() -> bool {
    // `net session` needs administrator rights. `System32\net.exe`, never
    // a `net.exe` planted next to the helper; no console window.
    foundling_sys::command("net").arg("session").output().is_ok_and(|o| o.status.success())
}

#[cfg(not(any(unix, windows)))]
fn privileged() -> bool {
    false
}
