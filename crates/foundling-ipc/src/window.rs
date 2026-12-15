//! The window's side: start the helper, connect, and bridge it to channels.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{self, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use foundling_api::{Command, Connection, Event, PROTOCOL_VERSION};

use crate::launch::{LaunchKind, Launcher};
use crate::token::{new_token, tokens_match};
use crate::wire::{MAX_EVENT_LINE, MAX_TOKEN_LINE, read_line, read_msg, write_msg};
use crate::{HELPER_ENV, HELPER_STOPPED_MESSAGE, IpcError};

/// How long to wait for a connect-back helper. The person may take a while
/// with the password prompt; a cancelled prompt is noticed sooner, because
/// the launcher exits.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a connect-back helper has to connect once its launcher has
/// exited successfully (Windows `Start-Process` returns straight away).
const EXIT_GRACE: Duration = Duration::from_secs(60);
/// How long a connecting helper has to send its token.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

/// How the window and an unelevated helper talk (see [`spawn_unelevated`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The helper's stdin and stdout (what `pkexec` uses).
    Stdio,
    /// The helper connects back to a Unix socket in a private folder
    /// (what macOS uses).
    #[cfg(unix)]
    UnixSocket,
    /// The helper connects back to 127.0.0.1 over TCP (what Windows uses).
    Tcp,
}

/// Where `foundling-helper` is: `$FOUNDLING_HELPER` if set (development),
/// otherwise the first of [`helper_candidates`] that exists.
///
/// The path is canonical (links resolved), which is what `pkexec` compares
/// with the polkit policy's `exec.path`.
pub fn helper_path() -> Result<PathBuf, IpcError> {
    let candidates = match std::env::var_os(HELPER_ENV) {
        Some(p) if !p.is_empty() => vec![PathBuf::from(p)],
        _ => {
            let exe = std::env::current_exe()
                .map_err(|e| IpcError::Spawn(format!("can't tell where Foundling is installed: {e}")))?;
            // `/usr/bin/foundling-gui` may be a link into `/usr/libexec/foundling/`.
            let exe = exe.canonicalize().unwrap_or(exe);
            helper_candidates(&exe)
        }
    };
    let Some(path) = candidates.iter().find_map(|p| p.canonicalize().ok()) else {
        let looked: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
        return Err(IpcError::Spawn(format!(
            "Foundling's helper program is missing (looked for {}). Please reinstall Foundling.",
            looked.join(", ")
        )));
    };
    if !path.is_file() {
        return Err(IpcError::Spawn(format!("{} is not a program", path.display())));
    }
    Ok(path)
}

/// Where to look for the helper, given the running program, in order:
///
/// 1. next to it (development builds, the macOS app bundle, the Windows
///    install folder, or `/usr/libexec/foundling/` when `/usr/bin/foundling-gui`
///    links there);
/// 2. `<prefix>/libexec/foundling/` for a program in `<prefix>/bin/`
///    (`packaging/linux/install.sh` with any `PREFIX`);
/// 3. `/usr/libexec/foundling/` (Linux and other Unix), where the polkit
///    policy expects it.
pub fn helper_candidates(exe: &Path) -> Vec<PathBuf> {
    let name = format!("foundling-helper{}", std::env::consts::EXE_SUFFIX);
    let mut out = Vec::new();
    if let Some(dir) = exe.parent() {
        out.push(dir.join(&name));
        if dir.file_name().is_some_and(|n| n == "bin")
            && let Some(prefix) = dir.parent()
        {
            out.push(prefix.join("libexec/foundling").join(&name));
        }
    }
    if cfg!(all(unix, not(target_os = "macos"))) {
        out.push(Path::new("/usr/libexec/foundling").join(&name));
    }
    out.dedup();
    out
}

/// Start `foundling-helper` with administrator rights (the system shows its
/// own password prompt) and connect to it.
///
/// Blocks until the person has answered the prompt and the helper has said
/// hello, so call it off the UI thread. Returns [`IpcError::Declined`] when
/// the person cancels the prompt.
pub fn spawn_elevated() -> Result<Connection, IpcError> {
    let t = Instant::now();
    let helper = helper_path().inspect_err(|e| log::error!("no helper to start: {e}"))?;
    log::info!("asking for administrator rights to start {} ({})", helper.display(), elevation_method());
    let r = elevated(&helper);
    match &r {
        Ok(c) => {
            log::info!("the helper is connected after {} ms, privileged: {}", t.elapsed().as_millis(), c.privileged)
        }
        Err(IpcError::Declined) => log::warn!("permission was not given ({} ms)", t.elapsed().as_millis()),
        Err(e) => log::error!("starting the helper failed after {} ms: {e} ({e:?})", t.elapsed().as_millis()),
    }
    r
}

/// How this system asks for administrator rights, for the log.
fn elevation_method() -> &'static str {
    if cfg!(target_os = "macos") {
        "osascript … with administrator privileges, connecting back over a Unix socket"
    } else if cfg!(windows) {
        "PowerShell Start-Process -Verb RunAs (UAC), connecting back over loopback TCP"
    } else if cfg!(unix) {
        "pkexec, over the helper's stdin/stdout"
    } else {
        "none on this system"
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn elevated(helper: &Path) -> Result<Connection, IpcError> {
    // pkexec keeps our stdin/stdout pipes, so no socket is needed. It wants
    // an absolute path, which `helper_path` gives. pkexec itself comes from
    // the system's folders, never from PATH.
    let mut cmd = process::Command::new(foundling_sys::system_tool("pkexec"));
    cmd.arg(helper).arg("--stdio");
    connect_stdio(cmd, LaunchKind::Pkexec).map_err(|e| match e {
        IpcError::Spawn(m) if m.contains("No such file") => {
            IpcError::Spawn("pkexec (polkit) is not installed, so Foundling can't ask for permission".into())
        }
        e => e,
    })
}

#[cfg(target_os = "macos")]
fn elevated(helper: &Path) -> Result<Connection, IpcError> {
    // `do shell script` can't pass stdio through, so the helper connects back.
    connect_back_unix(|args| {
        let script = crate::launch::osascript_script(helper, args);
        let child = process::Command::new(foundling_sys::system_tool("osascript"))
            .arg("-e")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| IpcError::Spawn(format!("osascript: {e}")))?;
        Ok(Launcher::new(child, LaunchKind::Osascript))
    })
}

/// This window's Windows account, so the elevated helper can work for it
/// (UAC doesn't tell the helper who asked). `None` if `whoami` fails; the
/// helper then works without the fence, as it did before.
#[cfg(windows)]
fn own_sid() -> Option<String> {
    // By full path (`System32\whoami.exe`), with no console window.
    let out =
        foundling_sys::command("whoami").args(["/user", "/fo", "csv", "/nh"]).stdin(Stdio::null()).output().ok()?;
    let sid = out.status.success().then(|| crate::launch::parse_whoami_sid(&String::from_utf8_lossy(&out.stdout)));
    if sid.as_ref().is_none_or(Option::is_none) {
        log::warn!(
            "couldn't tell which Windows account this is: whoami {} said {:?}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    sid.flatten()
}

#[cfg(windows)]
fn elevated(helper: &Path) -> Result<Connection, IpcError> {
    let sid = own_sid();
    connect_back_tcp(|args| {
        let mut args = args.to_vec();
        if let Some(sid) = sid {
            args.extend(["--for-sid".to_string(), sid]);
        }
        let script = crate::launch::powershell_script(helper, &args);
        // `System32\WindowsPowerShell\v1.0\powershell.exe`, never one
        // planted next to Foundling; no console window.
        let child = foundling_sys::command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| IpcError::Spawn(format!("PowerShell: {e}")))?;
        Ok(Launcher::new(child, LaunchKind::PowerShell))
    })
}

#[cfg(not(any(unix, windows)))]
fn elevated(_: &Path) -> Result<Connection, IpcError> {
    Err(IpcError::Spawn("asking for administrator rights isn't supported on this system".into()))
}

/// Start `helper` *without* elevation and connect to it over `transport`.
///
/// For tests and development, and for a window that already runs as
/// root/administrator. The helper reports in its `Hello` whether it is
/// privileged; [`Connection::privileged`] carries that.
pub fn spawn_unelevated(helper: &Path, transport: Transport) -> Result<Connection, IpcError> {
    let direct = |args: &[String]| -> Result<Launcher, IpcError> {
        let child = process::Command::new(helper)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| IpcError::Spawn(format!("{}: {e}", helper.display())))?;
        Ok(Launcher::new(child, LaunchKind::Direct))
    };
    match transport {
        Transport::Stdio => {
            let mut cmd = process::Command::new(helper);
            cmd.arg("--stdio");
            connect_stdio(cmd, LaunchKind::Direct)
        }
        #[cfg(unix)]
        Transport::UnixSocket => connect_back_unix(direct),
        Transport::Tcp => connect_back_tcp(direct),
    }
}

// ---------------------------------------------------------------- links

/// A byte stream to the helper, split for the two bridge threads.
struct Link {
    reader: Box<dyn BufRead + Send>,
    writer: Box<dyn Write + Send>,
    /// Tells the helper we're done sending (end of stream).
    close: Box<dyn FnOnce() + Send>,
}

pub(crate) fn connect_stdio(mut cmd: process::Command, kind: LaunchKind) -> Result<Connection, IpcError> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    log::debug!("starting {:?} as {kind:?}", cmd.get_program());
    let child = cmd.spawn().map_err(|e| {
        log::warn!(
            "couldn't start {:?}: {e} (kind {:?}, os error {:?})",
            cmd.get_program(),
            e.kind(),
            e.raw_os_error()
        );
        IpcError::Spawn(e.to_string())
    })?;
    log::debug!("launcher pid {}", child.id());
    let mut launcher = Launcher::new(child, kind);
    let (Some(stdin), Some(stdout)) = (launcher.child.stdin.take(), launcher.child.stdout.take()) else {
        return Err(IpcError::Spawn("no pipes to the helper".into()));
    };
    let link = Link { reader: Box::new(BufReader::new(stdout)), writer: Box::new(stdin), close: Box::new(|| {}) };
    finish(link, launcher)
}

/// Sockets the helper can connect back on.
trait Socket: Read + Write + Send + Sized + 'static {
    fn try_clone_socket(&self) -> io::Result<Self>;
    fn set_blocking_with_timeout(&self, t: Option<Duration>) -> io::Result<()>;
    fn shutdown_write(&self);
}

impl Socket for TcpStream {
    fn try_clone_socket(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn set_blocking_with_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        // Accepted sockets may inherit the listener's non-blocking mode.
        self.set_nonblocking(false)?;
        self.set_read_timeout(t)
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

#[cfg(unix)]
impl Socket for std::os::unix::net::UnixStream {
    fn try_clone_socket(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn set_blocking_with_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.set_nonblocking(false)?;
        self.set_read_timeout(t)
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

/// Check the first line a connecting helper sends against `token`.
fn authenticate<S: Socket>(s: S, token: &str) -> Option<(S, BufReader<S>)> {
    let fail = |what: &str, e: io::Error| log::warn!("a connecting helper: {what}: {e} (kind {:?})", e.kind());
    s.set_blocking_with_timeout(Some(TOKEN_TIMEOUT)).map_err(|e| fail("can't set a timeout", e)).ok()?;
    let mut reader = BufReader::new(s.try_clone_socket().map_err(|e| fail("can't use the socket", e)).ok()?);
    let line = match read_line(&mut reader, MAX_TOKEN_LINE) {
        Ok(Some(l)) => l,
        Ok(None) => {
            log::warn!("a connection closed before sending the token");
            return None;
        }
        Err(e) => {
            fail("reading the token", e);
            return None;
        }
    };
    if !tokens_match(token, &line) {
        log::warn!("refused a connection that didn't know the token ({} bytes sent)", line.len());
        return None;
    }
    s.set_blocking_with_timeout(None).ok()?;
    Some((s, reader))
}

/// Wait for the launched helper to connect with the right token. Wrong
/// tokens are dropped and waiting goes on; the first right one wins.
fn accept_helper<S: Socket>(
    mut try_accept: impl FnMut() -> io::Result<Option<S>>,
    token: &str,
    launcher: &mut Launcher,
) -> Result<(S, BufReader<S>), IpcError> {
    let start = Instant::now();
    let mut launcher_done: Option<Instant> = None;
    loop {
        match try_accept() {
            Ok(Some(s)) => {
                if let Some(ok) = authenticate(s, token) {
                    log::info!("the helper connected back after {} ms", start.elapsed().as_millis());
                    return Ok(ok);
                }
                continue;
            }
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(IpcError::Io(e)),
        }
        if launcher_done.is_none()
            && let Ok(Some(status)) = launcher.child.try_wait()
        {
            // Only Windows' Start-Process is expected to return before the
            // helper is done; anything else means it is gone.
            if !(launcher.kind == LaunchKind::PowerShell && status.success()) {
                return Err(launcher.failed(status));
            }
            log::info!("the launcher finished ({status}); waiting for the helper to connect");
            launcher_done = Some(Instant::now());
        }
        if launcher_done.is_some_and(|t| t.elapsed() > EXIT_GRACE) {
            return Err(IpcError::Spawn("the helper was started but never connected".into()));
        }
        if start.elapsed() > CONNECT_TIMEOUT {
            let _ = launcher.child.kill();
            return Err(IpcError::Spawn("timed out waiting for the helper".into()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A folder only we can enter, removed on drop.
#[cfg(unix)]
struct PrivateDir(PathBuf);

#[cfg(unix)]
impl PrivateDir {
    fn new() -> Result<Self, IpcError> {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir().join(format!("foundling-{}", crate::token::random_name()?));
        // `create` (not `create_all`) fails if anything already sits there,
        // so a planted folder or symlink is never used.
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(PrivateDir(path))
    }
}

#[cfg(unix)]
impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn connect_back_unix(launch: impl FnOnce(&[String]) -> Result<Launcher, IpcError>) -> Result<Connection, IpcError> {
    use std::os::unix::net::UnixListener;
    let dir = PrivateDir::new()?;
    let path = dir.0.join("s");
    let Some(path_str) = path.to_str() else {
        return Err(IpcError::Spawn(format!("the temporary folder's name is not usable: {}", dir.0.display())));
    };
    let listener = UnixListener::bind(&path)
        .map_err(|e| IpcError::Spawn(format!("can't listen for the helper at {}: {e}", path.display())))?;
    listener.set_nonblocking(true)?;
    let token = new_token()?;
    let args = ["--connect".to_string(), format!("unix:{path_str}"), "--token".to_string(), token.clone()];
    let mut launcher = launch(&args)?;
    let accepted = accept_helper(
        || match listener.accept() {
            Ok((s, _)) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        },
        &token,
        &mut launcher,
    );
    // One client only: nobody else can connect from here on.
    drop(listener);
    drop(dir);
    let (stream, reader) = accepted?;
    let writer = stream.try_clone()?;
    let link =
        Link { reader: Box::new(reader), writer: Box::new(writer), close: Box::new(move || stream.shutdown_write()) };
    finish(link, launcher)
}

fn connect_back_tcp(launch: impl FnOnce(&[String]) -> Result<Launcher, IpcError>) -> Result<Connection, IpcError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|e| IpcError::Spawn(format!("can't listen for the helper: {e}")))?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let token = new_token()?;
    let args = ["--connect".to_string(), format!("tcp:{addr}"), "--token".to_string(), token.clone()];
    let mut launcher = launch(&args)?;
    let accepted = accept_helper(
        || match listener.accept() {
            Ok((s, peer)) if peer.ip().is_loopback() => Ok(Some(s)),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        },
        &token,
        &mut launcher,
    );
    drop(listener);
    let (stream, reader) = accepted?;
    let writer = stream.try_clone()?;
    let link =
        Link { reader: Box::new(reader), writer: Box::new(writer), close: Box::new(move || stream.shutdown_write()) };
    finish(link, launcher)
}

// ---------------------------------------------------------------- handshake

enum Shake {
    Ok {
        privileged: bool,
    },
    /// The helper went away (or the pipe broke) before answering.
    Gone,
    Version,
}

fn handshake(link: &mut Link) -> Shake {
    if write_msg(&mut *link.writer, &Command::Hello { version: PROTOCOL_VERSION }).is_err() {
        return Shake::Gone;
    }
    match read_msg::<Event>(&mut *link.reader, MAX_EVENT_LINE) {
        Ok(Some(Event::Hello { version, privileged })) if version == PROTOCOL_VERSION => Shake::Ok { privileged },
        // Another version, or something that isn't our helper at all.
        Ok(Some(_)) => Shake::Version,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Shake::Version,
        Ok(None) | Err(_) => Shake::Gone,
    }
}

fn finish(mut link: Link, mut launcher: Launcher) -> Result<Connection, IpcError> {
    let shake = handshake(&mut link);
    match &shake {
        Shake::Ok { privileged } => log::info!("handshake done: protocol {PROTOCOL_VERSION}, privileged {privileged}"),
        Shake::Version => log::error!("the helper answered with another protocol version (ours is {PROTOCOL_VERSION})"),
        Shake::Gone => log::warn!("the helper went away before answering hello"),
    }
    match shake {
        Shake::Ok { privileged } => Ok(bridge(link, launcher, privileged)),
        Shake::Version => {
            (link.close)();
            drop(link.writer);
            reap_later(launcher);
            Err(IpcError::Version)
        }
        Shake::Gone => {
            (link.close)();
            drop(link.writer);
            match launcher.wait_for(Duration::from_secs(10)) {
                Some(status) => Err(launcher.failed(status)),
                None => {
                    reap_later(launcher);
                    Err(IpcError::Spawn("the helper stopped answering".into()))
                }
            }
        }
    }
}

/// Collect the launcher's exit status in the background (no zombies).
fn reap_later(mut launcher: Launcher) {
    std::thread::spawn(move || {
        let _ = launcher.child.wait();
    });
}

// ---------------------------------------------------------------- bridge

fn bridge(link: Link, launcher: Launcher, privileged: bool) -> Connection {
    let (ctx, crx) = mpsc::channel::<Command>();
    let (etx, erx) = mpsc::channel::<Event>();
    // Set once the end is expected: Shutdown was sent, or the window
    // dropped its command sender.
    let closing = Arc::new(AtomicBool::new(false));
    let Link { mut reader, mut writer, close } = link;

    let closing_w = Arc::clone(&closing);
    std::thread::spawn(move || {
        let mut broken = false;
        for c in crx {
            if matches!(c, Command::Shutdown) {
                closing_w.store(true, Ordering::SeqCst);
            }
            if write_msg(&mut *writer, &c).is_err() {
                broken = true;
                break;
            }
        }
        if !broken {
            closing_w.store(true, Ordering::SeqCst);
        }
        // End of our stream: the helper releases the drive and exits.
        drop(writer);
        close();
    });

    std::thread::spawn(move || {
        loop {
            match read_line(&mut *reader, MAX_EVENT_LINE) {
                Ok(Some(line)) => match serde_json::from_slice::<Event>(&line) {
                    // A window that stopped listening still lets us drain
                    // the stream, so the helper never blocks on writing.
                    Ok(ev) => {
                        let _ = etx.send(ev);
                    }
                    Err(e) => log::warn!(
                        "ignoring a message from the helper ({e}): {}",
                        String::from_utf8_lossy(&line[..line.len().min(200)])
                    ),
                },
                Ok(None) => {
                    log::info!("the helper closed its end of the connection");
                    break;
                }
                Err(e) => {
                    log::warn!(
                        "lost contact with the helper: {e} (kind {:?}, os error {:?})",
                        e.kind(),
                        e.raw_os_error()
                    );
                    break;
                }
            }
        }
        let expected = closing.load(Ordering::SeqCst);
        if !expected {
            let _ = etx.send(Event::Error { message: HELPER_STOPPED_MESSAGE });
        }
        drop(etx);
        let mut launcher = launcher;
        match launcher.child.wait() {
            Ok(status) if expected => log::info!("the helper ended: {status}"),
            Ok(status) => log::error!("the helper stopped unexpectedly: {status}"),
            Err(e) => log::warn!("couldn't collect the helper's exit status: {e}"),
        }
    });

    Connection { commands: ctx, events: erx, privileged }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn sh(script: &str, kind: LaunchKind) -> Result<Connection, IpcError> {
        let mut cmd = process::Command::new("sh");
        cmd.arg("-c").arg(script);
        connect_stdio(cmd, kind)
    }

    const HELLO: &str = r#"{"event":"hello","version":13,"privileged":false}"#;

    #[test]
    fn helper_is_looked_for_next_to_the_program_then_in_libexec() {
        assert_eq!(
            helper_candidates(Path::new("/usr/local/bin/foundling")),
            [
                PathBuf::from("/usr/local/bin/foundling-helper"),
                PathBuf::from("/usr/local/libexec/foundling/foundling-helper"),
                #[cfg(not(target_os = "macos"))]
                PathBuf::from("/usr/libexec/foundling/foundling-helper"),
            ]
        );
        assert_eq!(
            helper_candidates(Path::new("/usr/bin/foundling")),
            [PathBuf::from("/usr/bin/foundling-helper"), PathBuf::from("/usr/libexec/foundling/foundling-helper"),]
        );
        assert_eq!(
            helper_candidates(Path::new("/home/me/src/target/debug/foundling-gui"))[0],
            PathBuf::from("/home/me/src/target/debug/foundling-helper")
        );
    }

    #[test]
    fn handshake_and_crash_report() {
        assert_eq!(PROTOCOL_VERSION, 13, "update HELLO above");
        // Answers hello, sends one event, then dies.
        let script = format!(
            r#"read l; case "$l" in *'"cmd":"hello"'*) ;; *) exit 9;; esac; echo '{HELLO}'; read l; echo '{{"event":"paused"}}'; exit 1"#
        );
        let conn = sh(&script, LaunchKind::Direct).unwrap();
        assert!(!conn.privileged);
        conn.commands.send(Command::Pause).unwrap();
        let t = Duration::from_secs(10);
        assert_eq!(conn.events.recv_timeout(t).unwrap(), Event::Paused);
        assert_eq!(conn.events.recv_timeout(t).unwrap(), Event::Error { message: HELPER_STOPPED_MESSAGE });
        assert!(conn.events.recv_timeout(t).is_err());
    }

    #[test]
    fn clean_shutdown_is_not_an_error() {
        let script = format!(r#"read l; echo '{HELLO}'; read l; echo '{{"event":"released"}}'"#);
        let conn = sh(&script, LaunchKind::Direct).unwrap();
        conn.commands.send(Command::Shutdown).unwrap();
        let t = Duration::from_secs(10);
        assert_eq!(conn.events.recv_timeout(t).unwrap(), Event::Released);
        assert_eq!(conn.events.recv_timeout(t), Err(mpsc::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn version_mismatch() {
        let r = sh(r#"read l; echo '{"event":"hello","version":999,"privileged":true}'"#, LaunchKind::Direct);
        assert!(matches!(r, Err(IpcError::Version)), "{r:?}");
        let r = sh(r#"read l; echo 'Welcome to bash'"#, LaunchKind::Direct);
        assert!(matches!(r, Err(IpcError::Version)), "{r:?}");
    }

    #[test]
    fn pkexec_dismissed_is_declined() {
        assert!(matches!(sh("echo 'Request dismissed' >&2; exit 126", LaunchKind::Pkexec), Err(IpcError::Declined)));
        assert!(matches!(sh("exit 127", LaunchKind::Pkexec), Err(IpcError::Declined)));
        let r = sh("echo boom >&2; exit 1", LaunchKind::Pkexec);
        assert!(matches!(&r, Err(IpcError::Spawn(m)) if m.contains("boom")), "{r:?}");
    }

    #[test]
    fn wrong_token_is_refused_and_waiting_continues() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = PrivateDir::new().unwrap();
        let path = dir.0.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let token = new_token().unwrap();
        let p2 = path.clone();
        let t2 = token.clone();
        // A stand-in launcher that stays alive while we wait.
        let child = process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut launcher = Launcher::new(child, LaunchKind::Direct);
        let client = std::thread::spawn(move || {
            let mut bad = UnixStream::connect(&p2).unwrap();
            bad.write_all(format!("{}\n", "0".repeat(64)).as_bytes()).unwrap();
            let mut buf = [0u8; 1];
            // The window hangs up on a wrong token.
            assert_eq!(bad.read(&mut buf).unwrap_or(0), 0);
            let mut good = UnixStream::connect(&p2).unwrap();
            good.write_all(format!("{t2}\n").as_bytes()).unwrap();
            good
        });
        let accepted = accept_helper(
            || match listener.accept() {
                Ok((s, _)) => Ok(Some(s)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                Err(e) => Err(e),
            },
            &token,
            &mut launcher,
        );
        assert!(accepted.is_ok());
        let _good = client.join().unwrap();
        let _ = launcher.child.kill();
        let _ = launcher.child.wait();
    }

    #[test]
    fn private_dir_is_0700_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let d = PrivateDir::new().unwrap();
        let p = d.0.clone();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
        drop(d);
        assert!(!p.exists());
    }

    #[test]
    fn launcher_dying_before_connecting_is_reported() {
        let r = connect_back_tcp(|_| {
            let child = process::Command::new("sh")
                .args(["-c", "echo nope >&2; exit 4"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            Ok(Launcher::new(child, LaunchKind::Direct))
        });
        assert!(matches!(&r, Err(IpcError::Spawn(m)) if m.contains("nope")), "{r:?}");
    }
}
