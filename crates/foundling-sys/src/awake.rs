//! Keep the computer from going to sleep during a long search, copy, save,
//! or video repair.
//!
//! Each platform uses its own system tool so no `unsafe` code is needed and
//! closing or crashing releases the hold automatically:
//! - macOS: `/usr/bin/caffeinate -i -s -w <pid>`
//! - Linux: `systemd-inhibit --what=idle --who=Foundling --why=… --mode=block -- cat`
//! - Windows: hidden PowerShell calling `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`

use std::process::{Child, ChildStdin, Stdio};
use std::sync::Mutex;

/// Maximum characters kept in a sleep-inhibition reason.
const MAX_REASON_CHARS: usize = 120;

/// Guard that keeps the computer awake until dropped.
#[derive(Debug)]
pub struct KeepAwake {
    stdin: Option<ChildStdin>,
    child: Mutex<Option<Child>>,
}

impl KeepAwake {
    /// Prevent idle sleep while the returned guard is alive.
    ///
    /// Returns `None` if `FOUNDLING_NO_AWAKE` disables it or if the platform's
    /// sleep inhibitor isn't available (for instance, on non-systemd Linux or
    /// in a restricted sandbox).
    pub fn hold(reason: &str) -> Option<Self> {
        hold(reason)
    }

    /// Whether this guard is holding an active OS inhibitor process.
    pub fn is_active(&self) -> bool {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let Some(child) = guard.as_mut() else { return false };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                *guard = None;
                false
            }
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // Close stdin first so stdin-bound inhibitors (`cat`, PowerShell) exit
        // cleanly, then ensure the process terminates and is reaped.
        drop(self.stdin.take());
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Prevent idle sleep while the returned guard is alive.
pub fn hold(reason: &str) -> Option<KeepAwake> {
    if std::env::var_os("FOUNDLING_NO_AWAKE").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let clean = sanitize_reason(reason);
    hold_platform(&clean)
}

/// Strip control characters, trim whitespace, cap length, and fall back to a
/// plain default if nothing remains.
pub fn sanitize_reason(reason: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for c in reason.chars() {
        let ch = if c.is_control() { ' ' } else { c };
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() >= MAX_REASON_CHARS {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() { "Foundling is working".to_string() } else { trimmed.to_string() }
}

#[cfg(target_os = "macos")]
fn hold_platform(_reason: &str) -> Option<KeepAwake> {
    let pid = std::process::id().to_string();
    match crate::command("caffeinate")
        .args(["-i", "-s", "-w", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => Some(KeepAwake { stdin: None, child: Mutex::new(Some(child)) }),
        Err(e) => {
            log::debug!("couldn't start caffeinate to keep the Mac awake: {e}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn in_flatpak() -> bool {
    std::env::var_os("FLATPAK_ID").is_some_and(|v| !v.is_empty()) || std::path::Path::new("/.flatpak-info").exists()
}

#[cfg(any(target_os = "linux", test))]
fn linux_inhibitor_specs(reason: &str, flatpak: bool) -> Vec<(String, Vec<String>)> {
    let mut specs = Vec::new();
    let cat = crate::system_tool("cat").to_string_lossy().into_owned();
    if flatpak {
        // Inside Flatpak, ask the host's logind / session inhibitor via
        // `flatpak-spawn --host` so stdin-EOF still auto-releases on crash.
        specs.push((
            "flatpak-spawn".to_string(),
            vec![
                "--host".to_string(),
                "systemd-inhibit".to_string(),
                "--what=idle:sleep".to_string(),
                "--who=Foundling".to_string(),
                format!("--why={reason}"),
                "--mode=block".to_string(),
                "--".to_string(),
                "cat".to_string(),
            ],
        ));
        specs.push((
            "flatpak-spawn".to_string(),
            vec![
                "--host".to_string(),
                "gnome-session-inhibit".to_string(),
                "--app-id".to_string(),
                "com.amazynk.Foundling".to_string(),
                format!("--reason={reason}"),
                "--inhibit=idle:suspend".to_string(),
                "cat".to_string(),
            ],
        ));
    } else {
        specs.push((
            "systemd-inhibit".to_string(),
            vec![
                "--what=idle:sleep".to_string(),
                "--who=Foundling".to_string(),
                format!("--why={reason}"),
                "--mode=block".to_string(),
                "--".to_string(),
                cat.clone(),
            ],
        ));
        // Note: `gnome-session-inhibit` rejects `--` before its command on
        // GNOME < 49; `cat` comes from `system_tool` (never starts with `-`).
        specs.push((
            "gnome-session-inhibit".to_string(),
            vec![
                "--app-id".to_string(),
                "com.amazynk.Foundling".to_string(),
                format!("--reason={reason}"),
                "--inhibit=idle:suspend".to_string(),
                cat,
            ],
        ));
    }
    specs
}

#[cfg(target_os = "linux")]
fn hold_platform(reason: &str) -> Option<KeepAwake> {
    for (prog, args) in linux_inhibitor_specs(reason, in_flatpak()) {
        let mut cmd = crate::command(&prog);
        cmd.args(&args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                let mut stdin = child.stdin.take();
                let mut exited = false;
                for _ in 0..5 {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            exited = true;
                            break;
                        }
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                    }
                }
                if exited {
                    drop(stdin.take());
                    let _ = child.wait();
                    continue;
                }
                return Some(KeepAwake { stdin, child: Mutex::new(Some(child)) });
            }
            Err(e) => {
                log::debug!("couldn't start {prog} to keep the computer awake: {e}");
            }
        }
    }
    None
}

#[cfg(windows)]
fn hold_platform(_reason: &str) -> Option<KeepAwake> {
    const SCRIPT: &str = r#"
$sig = '[DllImport("kernel32.dll")] public static extern uint SetThreadExecutionState(uint esFlags);'
try {
    $t = Add-Type -MemberDefinition $sig -Name 'FoundlingPower' -Namespace 'Win32' -PassThru
    $null = $t::SetThreadExecutionState([uint32]0x80000001)
    $null = [Console]::In.ReadLine()
    $null = $t::SetThreadExecutionState([uint32]0x80000000)
} catch {}
"#;
    let mut cmd = crate::command("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            let stdin = child.stdin.take();
            Some(KeepAwake { stdin, child: Mutex::new(Some(child)) })
        }
        Err(e) => {
            log::debug!("couldn't start PowerShell sleep inhibitor: {e}");
            None
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn hold_platform(_reason: &str) -> Option<KeepAwake> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_reason_cleans_and_caps_text() {
        assert_eq!(sanitize_reason(""), "Foundling is working");
        assert_eq!(sanitize_reason(" \n\t\r "), "Foundling is working");
        assert_eq!(sanitize_reason("Searching\n\x00a   drive\tfor files"), "Searching a drive for files");
        let long = "a".repeat(MAX_REASON_CHARS + 50);
        assert_eq!(sanitize_reason(&long).chars().count(), MAX_REASON_CHARS);
    }

    #[test]
    fn linux_inhibitor_specs_prefer_systemd_outside_flatpak_and_fallback_inside() {
        let host = linux_inhibitor_specs("Searching", false);
        assert_eq!(host.len(), 2);
        assert_eq!(host[0].0, "systemd-inhibit");
        assert!(host[0].1.contains(&"--what=idle:sleep".to_string()));
        assert!(host[0].1.contains(&"--why=Searching".to_string()));
        assert_eq!(host[1].0, "gnome-session-inhibit");
        assert!(host[1].1.contains(&"--reason=Searching".to_string()));
        assert!(host[1].1.contains(&"--inhibit=idle:suspend".to_string()));
        assert!(!host[1].1.contains(&"--".to_string()));

        let flatpak = linux_inhibitor_specs("Searching", true);
        assert_eq!(flatpak.len(), 2);
        assert_eq!(flatpak[0].0, "flatpak-spawn");
        assert!(flatpak[0].1.contains(&"systemd-inhibit".to_string()));
        assert!(flatpak[1].1.contains(&"gnome-session-inhibit".to_string()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_caffeinate_holds_and_drops_cleanly() {
        if std::env::var_os("FOUNDLING_NO_AWAKE").is_some_and(|v| !v.is_empty() && v != "0") {
            return;
        }
        let guard = KeepAwake::hold("Foundling unit test").expect("caffeinate should start on macOS");
        assert!(guard.is_active());
        drop(guard);
    }
}
