//! Starting the helper: directly, or through the system's password prompt.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::IpcError;

/// The text of the password prompt (macOS) and of the polkit action (Linux,
/// `packaging/linux/com.amazynk.Foundling.helper.policy`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const PROMPT: &str =
    "Foundling needs permission to protect the drive and read it. Nothing is written to it.";

/// What started the helper, which decides how its exit is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchKind {
    /// The helper itself (no elevation; tests and development).
    Direct,
    /// `pkexec helper --stdio`: exit 126 = dismissed, 127 = not authorised.
    #[cfg_attr(any(not(unix), target_os = "macos"), allow(dead_code))]
    Pkexec,
    /// `osascript -e 'do shell script … with administrator privileges'`.
    /// Lives as long as the helper. "User canceled" is error -128.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Osascript,
    /// `powershell Start-Process -Verb RunAs`: returns once the helper is
    /// started; our script exits with [`PS_DECLINED`] when UAC was cancelled.
    #[cfg_attr(not(windows), allow(dead_code))]
    PowerShell,
}

/// Exit code our PowerShell launcher uses for a cancelled UAC prompt.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const PS_DECLINED: i32 = 3;

/// The last few lines a launched process wrote to stderr.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tail(Arc<Mutex<String>>);

const TAIL_MAX: usize = 4096;

impl Tail {
    fn push(&self, line: &str) {
        if let Ok(mut s) = self.0.lock() {
            s.push_str(line);
            s.push('\n');
            if s.len() > TAIL_MAX {
                let mut cut = s.len() - TAIL_MAX;
                while !s.is_char_boundary(cut) {
                    cut += 1;
                }
                s.drain(..cut);
            }
        }
    }

    pub(crate) fn text(&self) -> String {
        self.0.lock().map(|s| s.trim().to_string()).unwrap_or_default()
    }
}

/// A started launcher process (or the helper itself).
#[derive(Debug)]
pub(crate) struct Launcher {
    pub(crate) child: Child,
    pub(crate) kind: LaunchKind,
    tail: Tail,
    drain: Option<JoinHandle<()>>,
}

impl Launcher {
    /// Take ownership of a spawned child. If its stderr is piped, a thread
    /// logs each line (`helper stderr: …`) and keeps the last lines for errors.
    pub(crate) fn new(mut child: Child, kind: LaunchKind) -> Self {
        let tail = Tail::default();
        let drain = child.stderr.take().map(|stderr| {
            let tail = tail.clone();
            std::thread::spawn(move || drain_stderr(stderr, &tail))
        });
        Launcher { child, kind, tail, drain }
    }

    /// Wait (briefly) for the stderr thread so the tail is complete.
    fn settle(&mut self) {
        if let Some(h) = self.drain.take() {
            let until = Instant::now() + Duration::from_millis(500);
            while !h.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }

    /// The launcher (or helper) ended before the connection was ready:
    /// say why, in the terms of [`IpcError`].
    pub(crate) fn failed(&mut self, status: ExitStatus) -> IpcError {
        self.settle();
        let tail = self.tail.text();
        log::warn!("{:?} launcher ended before the helper was ready: {status}; its last words: {tail:?}", self.kind);
        if declined(self.kind, status, &tail) {
            return IpcError::Declined;
        }
        let what = match self.kind {
            LaunchKind::Direct => "the helper",
            LaunchKind::Pkexec => "pkexec",
            LaunchKind::Osascript => "osascript",
            LaunchKind::PowerShell => "PowerShell",
        };
        if tail.is_empty() {
            IpcError::Spawn(format!("{what} stopped before the helper was ready ({status})"))
        } else {
            IpcError::Spawn(format!("{what} stopped before the helper was ready ({status}): {tail}"))
        }
    }

    /// Wait for the process to end, or give up after `limit`.
    pub(crate) fn wait_for(&mut self, limit: Duration) -> Option<ExitStatus> {
        let until = Instant::now() + limit;
        loop {
            match self.child.try_wait() {
                Ok(Some(s)) => return Some(s),
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
                _ => return None,
            }
        }
    }
}

fn drain_stderr(stderr: impl Read, tail: &Tail) {
    for line in BufReader::new(stderr).lines() {
        let Ok(line) = line else { break };
        log::info!("helper stderr: {line}");
        tail.push(&line);
    }
}

/// Whether an early exit means the person said no to the password prompt.
pub(crate) fn declined(kind: LaunchKind, status: ExitStatus, stderr: &str) -> bool {
    match kind {
        LaunchKind::Direct => false,
        // pkexec(1): 126 = the dialog was dismissed, 127 = not authorised
        // (or authentication failed).
        LaunchKind::Pkexec => matches!(status.code(), Some(126 | 127)),
        // AppleScript error -128 is "User canceled."
        LaunchKind::Osascript => !status.success() && stderr.contains("-128"),
        LaunchKind::PowerShell => status.code() == Some(PS_DECLINED),
    }
}

// ---------------------------------------------------------------- quoting

/// Quote one word for a POSIX shell.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Quote a string literal for AppleScript.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn applescript_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

/// Quote a string literal for PowerShell (single quotes: no expansion).
/// PowerShell also ends a literal at the typographic quotes `‘ ’ ‚ ‛`, so
/// they are doubled too (same as `foundling_sys::ps_quote`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// The AppleScript that runs `helper args…` as root behind the system's
/// password prompt.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn osascript_script(helper: &Path, args: &[String]) -> String {
    let mut cmd = sh_quote(&helper.to_string_lossy());
    for a in args {
        cmd.push(' ');
        cmd.push_str(&sh_quote(a));
    }
    // The helper's own output is not used; keep it out of osascript's
    // result, which is held in memory until the helper exits.
    cmd.push_str(" >/dev/null 2>&1");
    format!(
        "do shell script {} with prompt {} with administrator privileges",
        applescript_quote(&cmd),
        applescript_quote(PROMPT)
    )
}

/// The PowerShell command that starts `helper args…` elevated (UAC) and
/// hidden, and exits with [`PS_DECLINED`] if the prompt was cancelled.
///
/// `Start-Process` joins `-ArgumentList` with spaces without quoting, so the
/// arguments must not contain spaces (ours are flags, `tcp:127.0.0.1:N`, a
/// hex token and the account's SID).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn powershell_script(helper: &Path, args: &[String]) -> String {
    let helper = shell_path(&helper.to_string_lossy());
    let list: Vec<String> = args.iter().map(|a| ps_quote(a)).collect();
    format!(
        "$ErrorActionPreference = 'Stop'; \
         try {{ Start-Process -Verb RunAs -WindowStyle Hidden -FilePath {} -ArgumentList {}; exit 0 }} \
         catch {{ \
           $e = $_.Exception; \
           while ($e) {{ if ($e.NativeErrorCode -eq 1223) {{ exit {PS_DECLINED} }}; $e = $e.InnerException }}; \
           [Console]::Error.WriteLine($_.ToString()); exit 1 \
         }}",
        ps_quote(&helper),
        list.join(",")
    )
}

/// `helper_path` is canonical, which on Windows means `\\?\C:\…` or, on a
/// network share, `\\?\UNC\server\share\…`. The shell (`ShellExecuteEx`,
/// behind `-Verb RunAs`) takes neither; `C:\…` and `\\server\share\…` name
/// the same files. Anything else (`\\?\Volume{…}\…`) is left as it is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn shell_path(p: &str) -> String {
    let Some(rest) = p.strip_prefix(r"\\?\") else { return p.to_string() };
    if rest.as_bytes().get(1) == Some(&b':') && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return rest.to_string();
    }
    match rest.get(..4) {
        Some(unc) if unc.eq_ignore_ascii_case(r"UNC\") => format!(r"\\{}", &rest[4..]),
        _ => p.to_string(),
    }
}

/// The account SID from `whoami /user /fo csv /nh`, which prints
/// `"desktop-7k2\ana","S-1-5-21-…-1001"`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_whoami_sid(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let sid = line.rsplit(',').next()?.trim().trim_matches('"');
    crate::helper::looks_like_sid(sid).then(|| sid.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(applescript_quote(r#"say "hi" \o/"#), r#""say \"hi\" \\o/""#);
        assert_eq!(ps_quote("C:\\Bob's\\x.exe"), "'C:\\Bob''s\\x.exe'");
        assert_eq!(ps_quote("C:\\Bob\u{2019}s"), "'C:\\Bob\u{2019}\u{2019}s'");
    }

    #[test]
    fn whoami_output() {
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        assert_eq!(parse_whoami_sid(&format!("\r\n\"desktop-7k2\\ana\",\"{sid}\"\r\n")).as_deref(), Some(sid));
        // A domain account whose name has a comma in it.
        assert_eq!(parse_whoami_sid(&format!("\"corp\\Lopez, Ana\",\"{sid}\"")).as_deref(), Some(sid));
        assert_eq!(parse_whoami_sid("ERROR: Access is denied."), None);
        assert_eq!(parse_whoami_sid(""), None);
    }

    #[test]
    fn osascript_script_escapes_twice() {
        let s =
            osascript_script(Path::new("/Applications/My \"App\"/helper"), &["--connect".into(), "unix:/x'y".into()]);
        assert!(
            s.starts_with(r#"do shell script "'/Applications/My \"App\"/helper' '--connect' 'unix:/x'\\''y'"#),
            "{s}"
        );
        assert!(s.contains("with administrator privileges"));
        assert!(s.contains(PROMPT));
    }

    #[test]
    fn powershell_script_shape() {
        let s = powershell_script(
            Path::new(r"C:\Program Files\Foundling\foundling-helper.exe"),
            &["--token".into(), "ab".into()],
        );
        assert!(s.contains(r"-FilePath 'C:\Program Files\Foundling\foundling-helper.exe'"), "{s}");
        assert!(s.contains("-ArgumentList '--token','ab'"), "{s}");
        assert!(s.contains("-Verb RunAs"));
        assert!(s.contains("1223"));
        let s = powershell_script(Path::new(r"\\?\C:\Foundling\foundling-helper.exe"), &[]);
        assert!(s.contains(r"-FilePath 'C:\Foundling\foundling-helper.exe'"), "{s}");
        let s = powershell_script(Path::new(r"\\?\UNC\nas\tools\Foundling\foundling-helper.exe"), &[]);
        assert!(s.contains(r"-FilePath '\\nas\tools\Foundling\foundling-helper.exe'"), "{s}");
    }

    #[test]
    fn shell_paths() {
        assert_eq!(shell_path(r"\\?\C:\Foundling\helper.exe"), r"C:\Foundling\helper.exe");
        assert_eq!(shell_path(r"\\?\d:\x.exe"), r"d:\x.exe");
        assert_eq!(shell_path(r"\\?\UNC\server\share\dir\helper.exe"), r"\\server\share\dir\helper.exe");
        assert_eq!(shell_path(r"\\?\unc\server\share\helper.exe"), r"\\server\share\helper.exe");
        // Already plain, or a form the shell can't be given another way.
        assert_eq!(shell_path(r"C:\Foundling\helper.exe"), r"C:\Foundling\helper.exe");
        assert_eq!(shell_path(r"\\server\share\helper.exe"), r"\\server\share\helper.exe");
        let vol = r"\\?\Volume{0b1c2d3e-0000-0000-0000-100000000000}\helper.exe";
        assert_eq!(shell_path(vol), vol);
        assert_eq!(shell_path(r"\\?\UNCserver\x"), r"\\?\UNCserver\x");
    }

    #[cfg(unix)]
    #[test]
    fn declined_classification() {
        use std::os::unix::process::ExitStatusExt;
        let code = |c: i32| ExitStatus::from_raw(c << 8);
        assert!(declined(LaunchKind::Pkexec, code(126), ""));
        assert!(declined(LaunchKind::Pkexec, code(127), ""));
        assert!(!declined(LaunchKind::Pkexec, code(1), ""));
        assert!(declined(LaunchKind::Osascript, code(1), "execution error: User canceled. (-128)"));
        assert!(!declined(LaunchKind::Osascript, code(1), "execution error: something else (-60005)"));
        assert!(declined(LaunchKind::PowerShell, code(PS_DECLINED), ""));
        assert!(!declined(LaunchKind::Direct, code(126), ""));
    }
}
