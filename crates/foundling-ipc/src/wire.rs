//! JSON-lines framing: one `serde_json` message per `\n`-terminated line.

use std::io::{self, BufRead, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Longest event line the window accepts. Thumbnails are the big ones.
pub(crate) const MAX_EVENT_LINE: usize = 64 << 20;
/// Longest command line the helper accepts.
pub(crate) const MAX_COMMAND_LINE: usize = 16 << 20;
/// Longest token line accepted from a connecting helper.
pub(crate) const MAX_TOKEN_LINE: usize = 256;

/// Write one message as a line and flush it.
pub(crate) fn write_msg<T: Serialize>(w: &mut dyn Write, msg: &T) -> io::Result<()> {
    let mut buf = serde_json::to_vec(msg).map_err(io::Error::other)?;
    // Compact JSON escapes newlines inside strings, so this is the only one.
    buf.push(b'\n');
    w.write_all(&buf)?;
    w.flush()
}

/// Read one line without its terminator. `Ok(None)` at end of stream.
/// A line longer than `max` bytes is an error, so a broken peer can't make
/// the other side allocate without bound.
pub(crate) fn read_line(r: &mut dyn BufRead, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let n = r.take(limit).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        return Ok(Some(buf));
    }
    if buf.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too long"));
    }
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed in the middle of a message"))
}

/// Read and decode one message. `Ok(None)` at end of stream.
pub(crate) fn read_msg<T: DeserializeOwned>(r: &mut dyn BufRead, max: usize) -> io::Result<Option<T>> {
    match read_line(r, max)? {
        None => Ok(None),
        Some(line) => {
            serde_json::from_slice(&line).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_api::{Command, Event, Message, Phase};
    use std::io::Cursor;

    #[test]
    fn messages_are_one_line_each() {
        let mut out = Vec::new();
        write_msg(&mut out, &Event::Error { message: Message::ImageDamaged { file: "two\nlines".into() } }).unwrap();
        write_msg(&mut out, &Command::ListDrives).unwrap();
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 2);
        let mut r = Cursor::new(out);
        let e: Event = read_msg(&mut r, 1024).unwrap().unwrap();
        assert_eq!(e, Event::Error { message: Message::ImageDamaged { file: "two\nlines".into() } });
        let c: Command = read_msg(&mut r, 1024).unwrap().unwrap();
        assert_eq!(c, Command::ListDrives);
        assert!(read_msg::<Command>(&mut r, 1024).unwrap().is_none());
    }

    #[test]
    fn crlf_is_tolerated() {
        let mut r = Cursor::new(b"{\"cmd\":\"pause\"}\r\n".to_vec());
        assert_eq!(read_msg::<Command>(&mut r, 1024).unwrap(), Some(Command::Pause));
    }

    #[test]
    fn long_lines_are_refused() {
        let mut r = Cursor::new(vec![b'x'; 100]);
        let e = read_line(&mut r, 10).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // Exactly at the limit is fine.
        let mut r = Cursor::new(b"0123456789\n".to_vec());
        assert_eq!(read_line(&mut r, 10).unwrap().unwrap(), b"0123456789");
    }

    #[test]
    fn truncated_line_is_an_error() {
        let mut r = Cursor::new(b"{\"cmd\":".to_vec());
        assert_eq!(read_line(&mut r, 100).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn garbage_is_invalid_data() {
        let mut r = Cursor::new(b"hello\n".to_vec());
        assert_eq!(read_msg::<Event>(&mut r, 100).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut out = Vec::new();
        write_msg(&mut out, &Event::Phase { phase: Phase::Done }).unwrap();
        assert_eq!(out, b"{\"event\":\"phase\",\"phase\":\"done\"}\n");
    }
}
