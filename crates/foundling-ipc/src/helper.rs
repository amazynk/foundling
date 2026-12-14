//! The helper's side: connect to the window and run a session over it.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use foundling_api::{Command, Event, PROTOCOL_VERSION};

use crate::IpcError;
use crate::token::looks_like_token;
use crate::wire::{MAX_COMMAND_LINE, read_line, read_msg, write_msg};

/// How the helper was asked to reach the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperMode {
    /// `--stdio`: commands on stdin, events on stdout.
    Stdio,
    /// `--connect unix:<path> --token <hex>` or
    /// `--connect tcp:127.0.0.1:<port> --token <hex> [--for-sid <SID>]`.
    ///
    /// `for_sid` is the Windows account the window runs as (UAC doesn't
    /// tell the helper who asked), so the session only reads and writes
    /// what that account could choose.
    ConnectBack { addr: String, token: String, for_sid: Option<String> },
}

const USAGE: &str = "usage: foundling-helper --stdio\n       \
                     foundling-helper --connect (unix:PATH | tcp:127.0.0.1:PORT) --token HEX [--for-sid SID]";

/// Whether `s` is shaped like a Windows SID (`S-1-5-21-…`). Which SIDs are
/// acceptable callers is the session's decision.
pub(crate) fn looks_like_sid(s: &str) -> bool {
    s.len() <= 184
        && s.strip_prefix("S-1-")
            .is_some_and(|r| r.split('-').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
}

/// Parse the helper's arguments (without the program name).
pub fn parse_helper_args(args: impl IntoIterator<Item = OsString>) -> Result<HelperMode, IpcError> {
    let usage = |why: &str| IpcError::Usage(format!("{why}\n{USAGE}"));
    let mut stdio = false;
    let mut addr = None;
    let mut token = None;
    let mut for_sid = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let a = a.into_string().map_err(|_| usage("arguments must be text"))?;
        match a.as_str() {
            "--stdio" => stdio = true,
            "--connect" | "--token" | "--for-sid" => {
                let v =
                    it.next().and_then(|v| v.into_string().ok()).ok_or_else(|| usage(&format!("{a} needs a value")))?;
                let slot = match a.as_str() {
                    "--connect" => &mut addr,
                    "--token" => &mut token,
                    _ => &mut for_sid,
                };
                if slot.replace(v).is_some() {
                    return Err(usage(&format!("{a} given twice")));
                }
            }
            other => return Err(usage(&format!("unknown argument {other:?}"))),
        }
    }
    if for_sid.as_deref().is_some_and(|s| !looks_like_sid(s)) {
        return Err(usage("--for-sid needs a Windows account SID such as S-1-5-21-…"));
    }
    match (stdio, addr, token, for_sid) {
        (true, None, None, None) => Ok(HelperMode::Stdio),
        (false, Some(addr), Some(token), for_sid) => {
            check_addr(&addr)?;
            if !looks_like_token(&token) {
                return Err(usage("the token must be 64 hex digits"));
            }
            Ok(HelperMode::ConnectBack { addr, token, for_sid })
        }
        _ => Err(usage("give either --stdio, or --connect with --token")),
    }
}

/// Only local addresses: a Unix socket path, or TCP on the loopback.
fn check_addr(addr: &str) -> Result<(), IpcError> {
    if let Some(p) = addr.strip_prefix("unix:") {
        if cfg!(unix) && p.starts_with('/') {
            return Ok(());
        }
        return Err(IpcError::Usage(format!("not a usable socket path: {p}")));
    }
    if let Some(a) = addr.strip_prefix("tcp:") {
        let sa: SocketAddr = a.parse().map_err(|_| IpcError::Usage(format!("not an address: {a}")))?;
        if !sa.ip().is_loopback() {
            return Err(IpcError::Usage(format!("only 127.0.0.1 is allowed, not {a}")));
        }
        return Ok(());
    }
    Err(IpcError::Usage(format!("unknown address {addr:?}; expected unix:… or tcp:…")))
}

/// Run `serve` for the window, reached as `mode` says. Returns when the
/// session ends (Shutdown, or the window went away).
pub fn run_helper(
    mode: &HelperMode,
    privileged: bool,
    serve: impl FnOnce(Receiver<Command>, Sender<Event>),
) -> Result<(), IpcError> {
    match mode {
        HelperMode::Stdio => serve_stdio(privileged, serve),
        HelperMode::ConnectBack { addr, token, .. } => serve_connect_back(addr, token, privileged, serve),
    }
}

/// Serve the window over stdin/stdout (under `pkexec`).
///
/// Nothing else in the helper may print to stdout: it is the channel. (The
/// window skips lines it can't read, but a stray line could still be taken
/// for a message.)
pub fn serve_stdio(privileged: bool, serve: impl FnOnce(Receiver<Command>, Sender<Event>)) -> Result<(), IpcError> {
    serve_link(Box::new(BufReader::new(std::io::stdin())), Box::new(std::io::stdout()), || {}, privileged, serve)
}

/// Connect back to the window at `addr`, prove who we are with `token`,
/// then serve it.
pub fn serve_connect_back(
    addr: &str,
    token: &str,
    privileged: bool,
    serve: impl FnOnce(Receiver<Command>, Sender<Event>),
) -> Result<(), IpcError> {
    check_addr(addr)?;
    if !looks_like_token(token) {
        return Err(IpcError::Usage("the token must be 64 hex digits".into()));
    }
    let hello = format!("{token}\n");
    #[cfg(unix)]
    if let Some(path) = addr.strip_prefix("unix:") {
        let mut s = std::os::unix::net::UnixStream::connect(path)?;
        s.write_all(hello.as_bytes())?;
        let reader = BufReader::new(s.try_clone()?);
        let writer = s.try_clone()?;
        return serve_link(
            Box::new(reader),
            Box::new(writer),
            move || {
                let _ = s.shutdown(std::net::Shutdown::Both);
            },
            privileged,
            serve,
        );
    }
    let Some(a) = addr.strip_prefix("tcp:") else {
        return Err(IpcError::Usage(format!("unknown address {addr:?}")));
    };
    let sa: SocketAddr = a.parse().map_err(|_| IpcError::Usage(format!("not an address: {a}")))?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(10))?;
    let _ = s.set_nodelay(true);
    s.write_all(hello.as_bytes())?;
    let reader = BufReader::new(s.try_clone()?);
    let writer = s.try_clone()?;
    serve_link(
        Box::new(reader),
        Box::new(writer),
        move || {
            let _ = s.shutdown(std::net::Shutdown::Both);
        },
        privileged,
        serve,
    )
}

/// How long to let queued events reach the window after the session ends.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

fn serve_link(
    mut reader: Box<dyn BufRead + Send>,
    mut writer: Box<dyn Write + Send>,
    close: impl FnOnce(),
    privileged: bool,
    serve: impl FnOnce(Receiver<Command>, Sender<Event>),
) -> Result<(), IpcError> {
    // Handshake: the window says hello first; we answer with our version
    // either way, so the window can tell the person what's wrong.
    let version = match read_msg::<Command>(&mut *reader, MAX_COMMAND_LINE) {
        Ok(Some(Command::Hello { version })) => version,
        Ok(Some(_)) => return Err(IpcError::Version),
        Ok(None) => return Ok(()), // the window went away before saying anything
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(IpcError::Version),
        Err(e) => return Err(e.into()),
    };
    write_msg(&mut *writer, &Event::Hello { version: PROTOCOL_VERSION, privileged })?;
    if version != PROTOCOL_VERSION {
        log::error!("the window speaks protocol {version}, this helper {PROTOCOL_VERSION}: stopping");
        close();
        return Err(IpcError::Version);
    }

    let (ctx, crx) = mpsc::channel::<Command>();
    let (etx, erx) = mpsc::channel::<Event>();

    // Commands in. End of stream (the window closed or died) drops `ctx`,
    // which ends the session.
    std::thread::spawn(move || {
        loop {
            match read_line(&mut *reader, MAX_COMMAND_LINE) {
                Ok(Some(line)) => match serde_json::from_slice::<Command>(&line) {
                    Ok(c) => {
                        if ctx.send(c).is_err() {
                            break;
                        }
                    }
                    // A line that may carry a key is never logged, not even
                    // the parser's message (it can quote the value).
                    Err(_) if line.windows(6).any(|w| w == b"unlock") => {
                        log::warn!("ignoring an unlock command it doesn't understand ({} bytes, not shown)", line.len())
                    }
                    Err(e) => log::warn!(
                        "ignoring a command it doesn't understand ({e}): {}",
                        String::from_utf8_lossy(&line[..line.len().min(200)])
                    ),
                },
                Ok(None) => {
                    log::info!("the window closed its end of the connection");
                    break;
                }
                Err(e) => {
                    log::warn!(
                        "lost contact with the window: {e} (kind {:?}, os error {:?})",
                        e.kind(),
                        e.raw_os_error()
                    );
                    break;
                }
            }
        }
    });

    // Events out.
    let out = std::thread::spawn(move || {
        for ev in erx {
            if let Err(e) = write_msg(&mut *writer, &ev) {
                // Not logged: the log goes this way too.
                eprintln!("foundling-helper: can't write to the window any more: {e}");
                break;
            }
        }
    });

    // The helper's log lines go to the window with the other events.
    crate::forward::attach(etx.clone());
    log::info!("serving the window: protocol {PROTOCOL_VERSION}, privileged {privileged}, pid {}", std::process::id());
    serve(crx, etx);
    log::info!("session ended");
    crate::forward::detach();

    // Let the last events (e.g. `Released`) go out, unless something in the
    // session still holds a sender and never lets go.
    let until = Instant::now() + FLUSH_TIMEOUT;
    while !out.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    close();
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_modes() {
        assert_eq!(parse_helper_args(args(&["--stdio"])).unwrap(), HelperMode::Stdio);
        let t = "a".repeat(64);
        let m = parse_helper_args(args(&["--token", &t, "--connect", "tcp:127.0.0.1:4000"])).unwrap();
        assert_eq!(m, HelperMode::ConnectBack { addr: "tcp:127.0.0.1:4000".into(), token: t.clone(), for_sid: None });
        let sid = "S-1-5-21-1004336348-1177238915-682003330-1001";
        let m = parse_helper_args(args(&["--connect", "tcp:127.0.0.1:4000", "--token", &t, "--for-sid", sid])).unwrap();
        assert_eq!(
            m,
            HelperMode::ConnectBack { addr: "tcp:127.0.0.1:4000".into(), token: t.clone(), for_sid: Some(sid.into()) }
        );
        #[cfg(unix)]
        assert!(parse_helper_args(args(&["--connect", "unix:/tmp/x/s", "--token", &t])).is_ok());
    }

    #[test]
    fn refuses_bad_args() {
        let t = "a".repeat(64);
        for bad in [
            vec![],
            vec!["--stdio", "--connect", "tcp:127.0.0.1:1", "--token", &t],
            vec!["--connect", "tcp:127.0.0.1:1"],
            vec!["--connect", "tcp:10.0.0.1:80", "--token", &t],
            vec!["--connect", "tcp:localhost:80", "--token", &t],
            vec!["--connect", "unix:relative", "--token", &t],
            vec!["--connect", "http://x", "--token", &t],
            vec!["--connect", "tcp:127.0.0.1:1", "--token", "short"],
            vec!["--token", &t, "--token", &t, "--connect", "tcp:127.0.0.1:1"],
            vec!["--frobnicate"],
            vec!["--token"],
            vec!["--stdio", "--for-sid", "S-1-5-21-1-2-3"],
            vec!["--connect", "tcp:127.0.0.1:1", "--token", &t, "--for-sid", "ana"],
            vec!["--connect", "tcp:127.0.0.1:1", "--token", &t, "--for-sid", "S-1-5-21-1 -2"],
            vec!["--connect", "tcp:127.0.0.1:1", "--token", &t, "--for-sid"],
        ] {
            assert!(matches!(parse_helper_args(args(&bad)), Err(IpcError::Usage(_))), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn helper_side_handshake() {
        use std::io::BufReader;
        use std::os::unix::net::UnixStream;

        // A matching hello: the session runs and its events come out.
        let (window, helper) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let r = BufReader::new(helper.try_clone().unwrap());
            serve_link(
                Box::new(r),
                Box::new(helper),
                || {},
                true,
                |crx, etx| {
                    for c in crx {
                        if c == Command::Shutdown {
                            let _ = etx.send(Event::Released);
                            break;
                        }
                    }
                },
            )
        });
        let mut w = window.try_clone().unwrap();
        let mut r = BufReader::new(window);
        write_msg(&mut w, &Command::Hello { version: PROTOCOL_VERSION }).unwrap();
        let hello: Event = read_msg(&mut r, 1 << 20).unwrap().unwrap();
        assert_eq!(hello, Event::Hello { version: PROTOCOL_VERSION, privileged: true });
        w.write_all(b"not json\n").unwrap(); // ignored
        write_msg(&mut w, &Command::Shutdown).unwrap();
        assert_eq!(read_msg::<Event>(&mut r, 1 << 20).unwrap().unwrap(), Event::Released);
        h.join().unwrap().unwrap();

        // A mismatched hello: we still say ours, then stop.
        let (window, helper) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let r = BufReader::new(helper.try_clone().unwrap());
            serve_link(Box::new(r), Box::new(helper), || {}, false, |_, _| panic!("must not run"))
        });
        let mut w = window.try_clone().unwrap();
        let mut r = BufReader::new(window);
        write_msg(&mut w, &Command::Hello { version: PROTOCOL_VERSION + 1 }).unwrap();
        let hello: Event = read_msg(&mut r, 1 << 20).unwrap().unwrap();
        assert_eq!(hello, Event::Hello { version: PROTOCOL_VERSION, privileged: false });
        assert!(matches!(h.join().unwrap(), Err(IpcError::Version)));

        // Anything but hello first is refused.
        let (window, helper) = UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let r = BufReader::new(helper.try_clone().unwrap());
            serve_link(Box::new(r), Box::new(helper), || {}, false, |_, _| panic!("must not run"))
        });
        let mut w = window;
        write_msg(&mut w, &Command::ListDrives).unwrap();
        assert!(matches!(h.join().unwrap(), Err(IpcError::Version)));
    }
}
