//! tar archives (POSIX ustar, GNU and pax).
//!
//! A tar archive is a chain of 512-byte headers, each followed by its
//! member's data rounded up to 512 bytes, and ends with two blocks of
//! zeros (usually padded with more zeros to a 10 KiB record). Each header
//! carries a checksum of itself; every one must match, and the chain must
//! reach the two zero blocks, for the archive to be whole.
//!
//! A tar header begins with the member's name, so the header test (which
//! sees 32 bytes) is loose: the `ustar` magic and the checksum, 257 and 148
//! bytes in, are checked when carving. Old pre-POSIX archives without the
//! magic aren't found. Member data can be any bytes (often other files, at
//! 512-byte boundaries), so only a header that doesn't check out shows
//! where an archive was overwritten. Named from the folder all members are
//! in, if they share one.
//!
//! Header checks follow binal's `archive/tar_content.rs` (MIT OR
//! Apache-2.0, see `docs/THIRD-PARTY.md`).

use foundling_core::Timestamp;

use super::timestamp_from_secs;
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Tar;

const MAX_LEN: u64 = 64 << 30;
/// GNU tar's default record: 20 blocks.
const RECORD: u64 = 10_240;
/// The most members followed.
const MAX_MEMBERS: u64 = 1 << 20;

/// What a header says.
#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub name: String,
    /// Bytes of data after the header (before rounding to 512).
    pub data: u64,
    pub mtime: u64,
    /// GNU long name/link or pax header: describes the next member.
    pub meta: bool,
}

fn octal(f: &[u8]) -> Option<u64> {
    if f.first().is_some_and(|b| b & 0x80 != 0) {
        // GNU base-256 for large values.
        let mut v = u64::from(f[0] & 0x7F);
        for &b in &f[1..] {
            v = v.checked_mul(256)?.checked_add(u64::from(b))?;
        }
        return Some(v);
    }
    let s = f.iter().skip_while(|&&b| b == b' ').take_while(|&&b| b != 0 && b != b' ');
    let mut v = 0u64;
    let mut any = false;
    for &b in s {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        v = v.checked_mul(8)?.checked_add(u64::from(b - b'0'))?;
        any = true;
    }
    // An empty field is 0, but only if it's blank.
    (any || f.iter().all(|&b| b == 0 || b == b' ')).then_some(v)
}

/// Parse one header block; `None` unless its magic and checksum hold.
pub(crate) fn header(b: &[u8]) -> Option<Header> {
    let b = b.get(..512)?;
    if &b[257..262] != b"ustar" || !(b[262] == 0 || b[262] == b' ') {
        return None;
    }
    let stored = octal(&b[148..156])?;
    let unsigned: u64 =
        b.iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { u64::from(x) }).sum();
    let signed: i64 =
        b.iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { i64::from(x as i8) }).sum();
    if stored != unsigned && i64::try_from(stored).ok() != Some(signed) {
        return None;
    }
    let ty = b[156];
    if !matches!(ty, 0 | b'0'..=b'7' | b'x' | b'g' | b'L' | b'K' | b'D' | b'M' | b'S' | b'V' | b'N') {
        return None;
    }
    let size = octal(&b[124..136])?;
    let data = if matches!(ty, b'1'..=b'6') { 0 } else { size };
    let field =
        |f: &[u8]| String::from_utf8_lossy(&f[..f.iter().position(|&c| c == 0).unwrap_or(f.len())]).into_owned();
    let mut name = field(&b[..100]);
    let prefix = if &b[257..263] == b"ustar\0" { field(&b[345..500]) } else { String::new() };
    if !prefix.is_empty() {
        name = format!("{prefix}/{name}");
    }
    if name.is_empty() || name.chars().any(char::is_control) {
        return None;
    }
    Some(Header { name, data, mtime: octal(&b[136..148]).unwrap_or(0), meta: matches!(ty, b'x' | b'g' | b'L' | b'K') })
}

/// A walk through an archive: where it ends, and what it holds.
#[derive(Debug)]
pub(crate) struct Walk {
    pub len: u64,
    /// Where the chain broke, or `None` when it reached its end blocks.
    pub broken: Option<u64>,
    pub folder: Option<String>,
    pub newest: Option<Timestamp>,
}

/// Follow the chain of headers in `block(i)` (the 512-byte block at
/// offset `i`, or `None` past the end), at most `limit` bytes.
pub(crate) fn walk(mut block: impl FnMut(u64) -> Option<Vec<u8>>, limit: u64) -> Option<Walk> {
    let mut pos = 0u64;
    let mut members = 0u64;
    let mut folder: Option<Option<String>> = None;
    let mut newest = 0u64;
    loop {
        let Some(b) = block(pos).filter(|_| pos + 512 <= limit) else {
            let at = pos.min(limit);
            return if members == 0 {
                None
            } else {
                Some(Walk { len: at, broken: Some(at), folder: None, newest: None })
            };
        };
        if b.iter().all(|&x| x == 0) {
            let second = block(pos + 512).filter(|_| pos + 1024 <= limit);
            if !second.is_some_and(|s| s.iter().all(|&x| x == 0)) {
                return Some(Walk { len: pos, broken: Some(pos), folder: None, newest: None });
            }
            if members == 0 {
                return None;
            }
            // The rest of the record, if it's zeros too.
            let mut end = pos + 1024;
            let record_end = end.next_multiple_of(RECORD).min(limit);
            while end < record_end && block(end).is_some_and(|z| z.iter().all(|&x| x == 0)) {
                end += 512;
            }
            let newest = timestamp_from_secs(newest as i64, 0);
            return Some(Walk { len: end, broken: None, folder: folder.flatten(), newest });
        }
        let Some(h) = header(&b) else {
            return if members == 0 {
                None
            } else {
                Some(Walk { len: pos, broken: Some(pos), folder: None, newest: None })
            };
        };
        members += 1;
        if members > MAX_MEMBERS {
            return None;
        }
        if !h.meta {
            let top = h.name.trim_start_matches("./").split('/').next().unwrap_or("").to_string();
            let is_dir_or_nested = h.name.trim_start_matches("./").contains('/');
            let top = (is_dir_or_nested && !top.is_empty()).then_some(top);
            folder = Some(match folder {
                None => top,
                Some(f) if f == top => f,
                Some(_) => None,
            });
            newest = newest.max(h.mtime);
        }
        pos = pos.checked_add(512 + h.data.next_multiple_of(512))?;
    }
}

/// Whether 32 bytes start like a name field (tar, Palm databases):
/// printable, then (if it ends within 32 bytes) all zeros.
pub(crate) fn name_head(h: &[u8; 32]) -> bool {
    let n = h.iter().position(|&b| b == 0).unwrap_or(32);
    (0x21..=0x7E).contains(&h[0]) && h[..n].iter().all(|&b| b >= 0x20 && b != 0x7F) && h[n..].iter().all(|&b| b == 0)
}

/// Every first byte [`name_head`] accepts.
pub(crate) static NAME_FIRST: [u8; 94] = {
    let mut b = [0u8; 94];
    let mut i = 0;
    while i < 94 {
        b[i] = 0x21 + i as u8;
        i += 1;
    }
    b
};

impl Format for Tar {
    fn name(&self) -> &'static str {
        "tar"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&NAME_FIRST)
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        name_head(h)
    }

    fn weak_header(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        // The magic and checksum first: most blocks that start with a name
        // aren't tar headers.
        header(&r.bytes(start, 512)?)?;
        let limit = (r.len() - start).min(MAX_LEN);
        let w = why::or(walk(|at| r.bytes(start + at, 512), limit), why::FAILED_VALIDATION)?;
        let check = match w.broken {
            None => Check::StructureOk,
            Some(at) => Check::DamagedFrom { intact: at },
        };
        let mut c = Carved::new(w.len, "tar", Category::Archive, check);
        c.title = w.folder;
        c.taken = w.newest;
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octal_fields() {
        assert_eq!(octal(b"0000644\0"), Some(0o644));
        assert_eq!(octal(b"     12 "), Some(0o12));
        assert_eq!(octal(b"\0\0\0\0"), Some(0));
        assert_eq!(octal(b"0009\0"), None);
        assert_eq!(octal(&[0x80, 0, 0, 1, 0]), Some(256));
    }
}
