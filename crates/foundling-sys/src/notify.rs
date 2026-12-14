//! Native desktop notifications when a long job finishes or needs help.
//!
//! Each platform uses its own safe system tool (never shell-interpolating
//! untrusted text) and no `unsafe` code:
//! - macOS: `/usr/bin/osascript` passing title & body via `on run argv`
//! - Linux: XDG Notification portal (`gdbus`) inside Flatpak, else
//!   `notify-send` with `gdbus` `org.freedesktop.Notifications.Notify` fallback
//! - Windows: hidden PowerShell WinRT Toast reading `FOUNDLING_NOTIFY_*` env vars

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 400;

fn disabled() -> bool {
    std::env::var_os("FOUNDLING_NO_NOTIFY").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Send a desktop notification on a background thread so callers on a UI
/// thread never wait for the notification daemon or PowerShell.
pub fn send(title: &str, body: &str) {
    if disabled() {
        return;
    }
    let title = sanitize_text(title, MAX_TITLE_CHARS);
    let body = sanitize_text(body, MAX_BODY_CHARS);
    if title.is_empty() && body.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("foundling-notify".into()).spawn(move || send_clean(&title, &body));
}

/// Send a desktop notification and wait until the OS call finishes (for
/// short-lived callers that exit right afterwards).
pub fn send_blocking(title: &str, body: &str) {
    if disabled() {
        return;
    }
    let title = sanitize_text(title, MAX_TITLE_CHARS);
    let body = sanitize_text(body, MAX_BODY_CHARS);
    if title.is_empty() && body.is_empty() {
        return;
    }
    send_clean(&title, &body);
}

/// Strip control characters, collapse whitespace runs, trim, and cap length.
pub fn sanitize_text(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut prev_space = true;
    for c in s.chars() {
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
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_string()
}

/// Format a literal GVariant string (`'…'`) with single quotes and backslashes
/// escaped, and control characters stripped.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn gvariant_string(s: &str) -> String {
    let clean = sanitize_text(s, MAX_BODY_CHARS);
    let mut out = String::with_capacity(clean.len() + 2);
    out.push('\'');
    for c in clean.chars() {
        if matches!(c, '\\' | '\'') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Format the GVariant dictionary passed to
/// `org.freedesktop.portal.Notification.AddNotification`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn portal_notification_dict(title: &str, body: &str) -> String {
    format!("{{'title': <{}>, 'body': <{}>}}", gvariant_string(title), gvariant_string(body))
}

/// Escape Pango/HTML markup characters in desktop notification bodies so
/// characters like `&` or `<` aren't parsed as markup by notification daemons.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn escape_pango_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn send_clean(title: &str, body: &str) {
    let res = crate::command("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            "--",
            title,
            body,
        ])
        .output();
    if let Err(e) = res {
        log::debug!("couldn't run osascript to send notification: {e}");
    } else if let Ok(o) = res
        && !o.status.success()
    {
        log::debug!("osascript notification exited with {}", o.status);
    }
}

#[cfg(target_os = "linux")]
fn send_clean(title: &str, body: &str) {
    if std::path::Path::new("/.flatpak-info").exists() {
        let dict = portal_notification_dict(title, body);
        let ok = crate::command("gdbus")
            .args([
                "call",
                "--session",
                "--timeout",
                "5",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
                "--method",
                "org.freedesktop.portal.Notification.AddNotification",
                "foundling-status",
                &dict,
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        if ok {
            return;
        }
    }
    let summary = if title.is_empty() { "Foundling" } else { title };
    let escaped_body = escape_pango_markup(body);
    let notify_send_ok = crate::command("notify-send")
        .args(["--app-name=Foundling", "--icon=com.amazynk.Foundling", "--", summary, &escaped_body])
        .output()
        .is_ok_and(|o| o.status.success());
    if notify_send_ok {
        return;
    }
    let g_title = gvariant_string(summary);
    let g_body = gvariant_string(&escaped_body);
    let gdbus_res = crate::command("gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "5",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "'Foundling'",
            "uint32 0",
            "'com.amazynk.Foundling'",
            &g_title,
            &g_body,
            "@as []",
            "@a{sv} {}",
            "int32 5000",
        ])
        .output();
    match gdbus_res {
        Err(e) => log::debug!("couldn't send desktop notification: {e}"),
        Ok(o) if !o.status.success() => {
            log::debug!("gdbus notification exited with {}", o.status);
        }
        Ok(_) => {}
    }
}

#[cfg(windows)]
fn send_clean(title: &str, body: &str) {
    const SCRIPT: &str = r#"
try {
    [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
    [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
    $t = [System.Security.SecurityElement]::Escape($env:FOUNDLING_NOTIFY_TITLE)
    $b = [System.Security.SecurityElement]::Escape($env:FOUNDLING_NOTIFY_BODY)
    $xml = New-Object Windows.Data.Xml.Dom.XmlDocument
    $xml.LoadXml("<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>")
    $toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
    try {
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('com.amazynk.Foundling').Show($toast)
    } catch {
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Foundling').Show($toast)
    }
} catch {}
"#;
    if let Err(e) = crate::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", SCRIPT])
        .env("FOUNDLING_NOTIFY_TITLE", title)
        .env("FOUNDLING_NOTIFY_BODY", body)
        .output()
    {
        log::debug!("couldn't send Windows toast notification: {e}");
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn send_clean(_title: &str, _body: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_text_strips_controls_and_caps_length() {
        assert_eq!(sanitize_text("  \n\r\t ", 120), "");
        assert_eq!(sanitize_text("abc", 0), "");
        assert_eq!(sanitize_text("Search\n\tfinished\x07!", 120), "Search finished !");
        assert_eq!(escape_pango_markup("Photos & <Videos>"), "Photos &amp; &lt;Videos&gt;");
        let long = "x".repeat(50);
        assert_eq!(sanitize_text(&long, 20).chars().count(), 20);
    }

    #[test]
    fn gvariant_and_portal_formatting_escapes_quotes_and_backslashes() {
        assert_eq!(gvariant_string(""), "''");
        assert_eq!(gvariant_string(r"It's \ here"), r"'It\'s \\ here'");
        assert_eq!(
            portal_notification_dict("It's done", "Saved \\all"),
            "{'title': <'It\\'s done'>, 'body': <'Saved \\\\all'>}"
        );
    }
}
