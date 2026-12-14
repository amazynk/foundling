//! Taskbar / dock progress reporting via safe platform signals.
//!
//! On Linux desktops supporting `com.canonical.Unity.LauncherEntry` (GNOME Dash
//! extensions, KDE Plasma taskbar, Cinnamon, MATE), emits launcher progress
//! updates via `gdbus`. On macOS and Windows, keeps the crate 100% `unsafe`-free
//! while `foundling-gui` pairs this with dynamic title percentages and
//! `winit` attention requests.

/// Progress state displayed on the launcher icon when supported.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Progress {
    /// Hide any launcher progress bar or urgent indicator.
    None,
    /// Show active progress in `0.0..=1.0`.
    Active(f32),
    /// Show paused/waiting progress in `0.0..=1.0` with urgent attention.
    Paused(f32),
}

/// Sanitize an application id and build the `(object_path, desktop_uri,
/// GVariant dict)` tuple for `com.canonical.Unity.LauncherEntry.Update`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn launcher_entry_args(app_id: &str, progress: Progress) -> (String, String, String) {
    let raw: String = app_id.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    let segments: Vec<&str> = raw.split('.').filter(|s| !s.is_empty()).collect();
    let id = if segments.is_empty() { "com.amazynk.Foundling".to_string() } else { segments.join(".") };

    let mut path = String::from("/");
    for part in id.split(['.', '-']).filter(|p| !p.is_empty()) {
        if path.len() > 1 {
            path.push('/');
        }
        path.push_str(part);
    }
    if path == "/" {
        path = "/com/amazynk/Foundling".to_string();
    }

    let uri = format!("'application://{id}.desktop'");
    let dict = match progress {
        Progress::None => "{'progress-visible': <false>, 'urgent': <false>}".to_string(),
        Progress::Active(frac) => {
            let p = clamp_fraction(frac);
            format!("{{'progress-visible': <true>, 'progress': <{p:.3}>, 'urgent': <false>}}")
        }
        Progress::Paused(frac) => {
            let p = clamp_fraction(frac);
            format!("{{'progress-visible': <true>, 'progress': <{p:.3}>, 'urgent': <true>}}")
        }
    };
    (path, uri, dict)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn clamp_fraction(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

#[cfg(target_os = "linux")]
fn emit_sync(app_id: &str, progress: Progress) {
    let (path, uri, dict) = launcher_entry_args(app_id, progress);
    let _ = crate::command("gdbus")
        .args([
            "emit",
            "--session",
            "--object-path",
            &path,
            "--signal",
            "com.canonical.Unity.LauncherEntry.Update",
            &uri,
            &dict,
        ])
        .output();
}

#[cfg(target_os = "linux")]
type ProgressQueue = std::sync::Arc<(std::sync::Mutex<Option<(String, Progress)>>, std::sync::Condvar)>;

#[cfg(target_os = "linux")]
fn worker_queue() -> &'static ProgressQueue {
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    static QUEUE: OnceLock<ProgressQueue> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let q: ProgressQueue = Arc::new((Mutex::new(None), Condvar::new()));
        let q2 = Arc::clone(&q);
        let _ = std::thread::Builder::new().name("foundling-taskbar".into()).spawn(move || {
            let (lock, cvar) = &*q2;
            loop {
                let next = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.is_none() {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    guard.take()
                };
                if let Some((app_id, progress)) = next {
                    emit_sync(&app_id, progress);
                }
            }
        });
        q
    })
}

/// Publish launcher progress to the desktop environment (Linux) without
/// blocking the caller. Updates are coalesced and emitted in order by a
/// single worker so stale ticks never overwrite completion.
pub fn set_progress(app_id: &str, progress: Progress) {
    #[cfg(target_os = "linux")]
    {
        let (lock, cvar) = &**worker_queue();
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((app_id.to_string(), progress));
        cvar.notify_one();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app_id, progress);
    }
}

/// Synchronously clear any launcher progress indicator before exiting.
pub fn clear_blocking(app_id: &str) {
    #[cfg(target_os = "linux")]
    {
        let (lock, _) = &**worker_queue();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
        emit_sync(app_id, Progress::None);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unity_launcher_entry_args() {
        let (path, uri, dict) = launcher_entry_args("com.amazynk.Foundling", Progress::Active(0.4256));
        assert_eq!(path, "/com/amazynk/Foundling");
        assert_eq!(uri, "'application://com.amazynk.Foundling.desktop'");
        assert_eq!(dict, "{'progress-visible': <true>, 'progress': <0.426>, 'urgent': <false>}");

        let (_, _, paused) = launcher_entry_args("com.amazynk.Foundling", Progress::Paused(f32::NAN));
        assert_eq!(paused, "{'progress-visible': <true>, 'progress': <0.000>, 'urgent': <true>}");

        let (_, _, clamped) = launcher_entry_args("com.amazynk.Foundling", Progress::Active(2.5));
        assert_eq!(clamped, "{'progress-visible': <true>, 'progress': <1.000>, 'urgent': <false>}");

        let (_, _, hidden) = launcher_entry_args("com.amazynk.Foundling", Progress::None);
        assert_eq!(hidden, "{'progress-visible': <false>, 'urgent': <false>}");
    }

    #[test]
    fn sanitizes_app_id() {
        let (path, uri, _) = launcher_entry_args("../bad app", Progress::None);
        assert_eq!(path, "/badapp");
        assert_eq!(uri, "'application://badapp.desktop'");
    }
}
