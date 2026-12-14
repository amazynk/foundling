//! Keys and certificates: PEM text (`-----BEGIN …-----`: certificates,
//! private and public keys, OpenSSH keys, OpenPGP armour), PuTTY keys
//! (`.ppk`), and binary DER certificates (`.cer`) and PKCS #12 bundles
//! (`.pfx`).
//!
//! - **PEM** runs as text does, block after block (a certificate chain),
//!   each to its `-----END` line. Each block's Base64 must decode, and what
//!   it holds must be whole: a DER structure whose outer length is exactly
//!   what was decoded, an OpenSSH key's own magic, or (OpenPGP armour) the
//!   CRC-24 on its last line, which verifies it.
//! - **PuTTY keys** record how many lines of public and private key follow;
//!   the file ends with the `Private-MAC` line.
//! - **DER** certificates and PKCS #12 bundles record their length in their
//!   outer header; the parts inside must add up to it exactly.
//!
//! Certificates are named from their subject's common name. System drives
//! hold many certificates, so at most [`MAX_PER_RUN`] of each kind are
//! reported per search. A key in the middle of a text belongs to that
//! text. Checks follow binal's `security/certificate_content.rs`,
//! `openssh_private_key.rs`, `putty_ppk.rs` and `openpgp_packets.rs` (MIT
//! OR Apache-2.0, see `docs/THIRD-PARTY.md`), RFC 7468 and RFC 4880.

use super::email::base64;
use super::text::{self, is_text};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Pem;

#[derive(Debug)]
pub struct Ppk;

#[derive(Debug)]
pub struct Der;

/// At most this many key or certificate files of each kind per search.
pub const MAX_PER_RUN: u64 = 2000;
const MAX_LEN: u64 = 16 << 20;

/// A DER element at `pos`: tag, header length, content length.
pub(crate) fn der(b: &[u8], pos: usize) -> Option<(u8, usize, usize)> {
    let tag = *b.get(pos)?;
    let first = *b.get(pos + 1)?;
    if first < 0x80 {
        return Some((tag, 2, usize::from(first)));
    }
    let n = usize::from(first & 0x7F);
    if n == 0 || n > 4 {
        return None;
    }
    let mut len = 0usize;
    for i in 0..n {
        len = (len << 8) | usize::from(*b.get(pos + 2 + i)?);
    }
    // The shortest form, as DER requires.
    if len < 0x80 || (n > 1 && len >> (8 * (n - 1)) == 0) {
        return None;
    }
    Some((tag, 2 + n, len))
}

/// The children of the constructed element whose content is `b[from..to]`:
/// they must tile it exactly.
fn children(b: &[u8], from: usize, to: usize) -> Option<Vec<(u8, usize, usize)>> {
    let mut out = Vec::new();
    let mut pos = from;
    while pos < to {
        let (tag, h, len) = der(b, pos)?;
        out.push((tag, pos + h, len));
        pos += h + len;
        if out.len() > 64 {
            break;
        }
    }
    (pos == to || out.len() > 64).then_some(out)
}

/// Whether `b` is exactly one DER SEQUENCE whose first level holds together.
fn whole_der(b: &[u8]) -> bool {
    der(b, 0).is_some_and(|(tag, h, len)| tag == 0x30 && h + len == b.len() && children(b, h, h + len).is_some())
}

/// The subject common name of a DER certificate.
pub(crate) fn subject_cn(b: &[u8]) -> Option<String> {
    let (_, h, len) = der(b, 0)?;
    let top = children(b, h, h + len)?;
    let &(tag, tbs, tbs_len) = top.first()?;
    if tag != 0x30 {
        return None;
    }
    let fields = children(b, tbs, tbs + tbs_len)?;
    // [0] version, serial, signature, issuer, validity, subject.
    let skip = usize::from(fields.first()?.0 == 0xA0);
    let &(tag, subj, subj_len) = fields.get(skip + 4)?;
    if tag != 0x30 {
        return None;
    }
    for &(_, set, set_len) in &children(b, subj, subj + subj_len)? {
        for &(_, atv, atv_len) in &children(b, set, set + set_len)? {
            let parts = children(b, atv, atv + atv_len)?;
            let (&(otag, oid, olen), &(stag, s, slen)) = (parts.first()?, parts.get(1)?);
            if otag == 6 && b.get(oid..oid + olen) == Some(&[0x55, 4, 3][..]) {
                let raw = b.get(s..s + slen)?;
                let text = if stag == 0x1E {
                    let u: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                    String::from_utf16_lossy(&u)
                } else {
                    String::from_utf8_lossy(raw).into_owned()
                };
                let t: String = text.chars().filter(|c| !c.is_control()).take(100).collect();
                let t = t.trim();
                return (!t.is_empty()).then(|| t.to_string());
            }
        }
    }
    None
}

/// OpenPGP's CRC-24.
fn crc24(data: &[u8]) -> u32 {
    let mut crc: u32 = 0x00B7_04CE;
    for &b in data {
        crc ^= u32::from(b) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}

/// The label of a `-----BEGIN LABEL-----` line.
fn begin_label(line: &str) -> Option<&str> {
    let label = line.trim_end().strip_prefix("-----BEGIN ")?.strip_suffix("-----")?;
    (!label.is_empty() && label.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b' '))
        .then_some(label)
}

/// How one PEM block checked out.
enum Block {
    /// Ends at this byte offset; verified (a checksum matched) or not.
    Good { end: usize, verified: bool },
    /// Broken from this offset.
    Bad(usize),
}

/// One PEM block starting at `at` in `s`.
fn block(s: &str, at: usize) -> Block {
    let mut pos = at;
    let mut lines = s[at..].split_inclusive('\n');
    let Some(first) = lines.next() else { return Block::Bad(at) };
    let Some(label) = begin_label(first) else { return Block::Bad(at) };
    pos += first.len();
    let pgp = label.starts_with("PGP ");
    let mut body = String::new();
    let mut crc: Option<u32> = None;
    let mut headers = pgp || s[pos..].lines().next().is_some_and(|l| l.contains(':'));
    for line in lines {
        let l = line.trim_end_matches(['\r', '\n']);
        if headers {
            pos += line.len();
            if l.trim().is_empty() {
                headers = false;
            } else if !l.contains(':') {
                return Block::Bad(pos - line.len());
            }
            continue;
        }
        if let Some(end) = l.strip_prefix("-----END ") {
            if end.strip_suffix("-----") != Some(label) {
                return Block::Bad(pos);
            }
            pos += line.len();
            let Some(data) = base64(&body).filter(|d| !d.is_empty()) else { return Block::Bad(at) };
            let verified = match crc {
                Some(c) => {
                    if crc24(&data) != c {
                        return Block::Bad(at);
                    }
                    true
                }
                None if pgp => false,
                None => {
                    let ok = if label == "OPENSSH PRIVATE KEY" {
                        data.starts_with(b"openssh-key-v1\0")
                    } else if s[at..pos].contains("Proc-Type:") {
                        // An encrypted traditional key: no structure to see.
                        true
                    } else {
                        whole_der(&data)
                    };
                    if !ok {
                        return Block::Bad(at);
                    }
                    false
                }
            };
            return Block::Good { end: pos, verified };
        }
        if pgp && l.len() == 5 && l.starts_with('=') {
            let c = base64(&l[1..]).filter(|c| c.len() == 3);
            crc = c.map(|c| (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]));
            pos += line.len();
            continue;
        }
        if crc.is_some()
            || l.len() > 80
            || !l.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
        {
            return Block::Bad(pos);
        }
        body.push_str(l);
        pos += line.len();
    }
    Block::Bad(pos)
}

/// The extension for a PEM block's label.
fn pem_ext(label: &str) -> &'static str {
    match label {
        "CERTIFICATE" | "TRUSTED CERTIFICATE" | "X509 CERTIFICATE" => "crt",
        "X509 CRL" => "crl",
        "CERTIFICATE REQUEST" | "NEW CERTIFICATE REQUEST" => "csr",
        l if l.starts_with("PGP ") => "asc",
        l if l.ends_with("PRIVATE KEY") => "key",
        _ => "pem",
    }
}

/// Not the middle of a longer text.
fn starts_text(r: &Reader<'_>, start: u64) -> bool {
    !(start >= 64 && r.bytes(start - 64, 64).is_some_and(|b| is_text(&b, false) && !b.contains(&0)))
}

impl Format for Pem {
    fn name(&self) -> &'static str {
        "pem"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"-")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"-----BEGIN ")
            && h[11..]
                .iter()
                .take_while(|&&c| c != b'-')
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b' ')
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        if !starts_text(r, start) {
            return why::not("inside a longer text");
        }
        let run = text::run(r, start, false);
        let body = r.bytes(start, run.len.min(MAX_LEN) as usize)?;
        let s = String::from_utf8_lossy(&body);
        let label = begin_label(s.lines().next()?)?.to_string();
        let ext = pem_ext(&label);
        let mut pos = 0usize;
        let mut verified = true;
        let mut first_end = None;
        loop {
            match block(&s, pos) {
                Block::Good { end, verified: v } => {
                    verified &= v;
                    first_end.get_or_insert(end);
                    pos = end;
                }
                Block::Bad(at) if pos == 0 => {
                    if at < 64 {
                        return why::not(why::FAILED_VALIDATION);
                    }
                    let intact = if run.cut { run.intact.min(at as u64) } else { at as u64 };
                    return Some(Carved::new(run.len, ext, Category::Other, Check::DamagedFrom { intact }));
                }
                Block::Bad(at) => {
                    // Another block was started: the file goes on, broken.
                    let rest = &s[pos..];
                    let skip = rest.len() - rest.trim_start_matches(['\r', '\n']).len();
                    if rest[skip..].starts_with("-----BEGIN ") {
                        let intact = if run.cut { run.intact.min(at as u64) } else { (pos + skip) as u64 };
                        return Some(Carved::new(run.len, ext, Category::Other, Check::DamagedFrom { intact }));
                    }
                    break;
                }
            }
            // Another block may follow (a chain), after blank lines.
            let rest = &s[pos..];
            let skip = rest.len() - rest.trim_start_matches(['\r', '\n']).len();
            if !rest[skip..].starts_with("-----BEGIN ") {
                break;
            }
            pos += skip;
        }
        let mut c =
            Carved::new(pos as u64, ext, Category::Other, if verified { Check::Verified } else { Check::StructureOk });
        if ext == "crt" {
            let first = &s[..first_end.unwrap_or(pos)];
            let b64: String = first.lines().filter(|l| !l.starts_with("-----")).collect();
            c.title = base64(&b64).as_deref().and_then(subject_cn);
        }
        Some(c)
    }
}

impl Format for Ppk {
    fn name(&self) -> &'static str {
        "ppk"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"P")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h.starts_with(b"PuTTY-User-Key-File-") && matches!(h[20], b'1'..=b'3') && h[21] == b':'
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let run = text::run(r, start, false);
        let body = r.bytes(start, run.len.min(1 << 20) as usize)?;
        let s = String::from_utf8_lossy(&body);
        let mut pos = 0usize;
        let mut lines = s.split_inclusive('\n');
        let mut title = None;
        let mut want: Option<usize> = None;
        let damaged =
            |at: usize| Some(Carved::new(run.len, "ppk", Category::Other, Check::DamagedFrom { intact: at as u64 }));
        while let Some(line) = lines.next() {
            pos += line.len();
            let l = line.trim_end_matches(['\r', '\n']);
            if let Some(n) = want.take() {
                // n lines of Base64 were announced; this was the first.
                let mut ok = is_b64(l);
                for _ in 1..n {
                    let Some(next) = lines.next() else { return damaged(pos) };
                    pos += next.len();
                    ok &= is_b64(next.trim_end_matches(['\r', '\n']));
                }
                if !ok {
                    return damaged(pos);
                }
                continue;
            }
            let Some((key, value)) = l.split_once(": ") else { return damaged(pos - line.len()) };
            match key {
                "Comment" => title = Some(value.trim().chars().take(100).collect::<String>()),
                "Public-Lines" | "Private-Lines" => want = value.trim().parse().ok().filter(|&n| n > 0 && n < 1000),
                "Private-MAC" | "Private-Hash" => {
                    if !value.trim().bytes().all(|c| c.is_ascii_hexdigit()) || value.trim().len() < 40 {
                        return damaged(pos - line.len());
                    }
                    let mut c = Carved::new(pos as u64, "ppk", Category::Other, Check::StructureOk);
                    c.title = title.filter(|t| !t.is_empty());
                    return Some(c);
                }
                _ => {}
            }
        }
        if pos < 64 {
            return why::not(why::FAILED_VALIDATION);
        }
        damaged(pos)
    }
}

fn is_b64(l: &str) -> bool {
    !l.is_empty() && l.len() <= 80 && l.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
}

impl Format for Der {
    fn name(&self) -> &'static str {
        "der"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x30])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // An X.509 v1–v3 certificate: SEQUENCE { SEQUENCE { [0] { INTEGER
        // version }, INTEGER serial …
        let cert = h[..2] == [0x30, 0x82]
            && h[4..6] == [0x30, 0x82]
            && h[8..12] == [0xA0, 3, 2, 1]
            && h[12] <= 2
            && h[13] == 2;
        // PKCS #12: SEQUENCE { INTEGER 3, SEQUENCE { OID pkcs7-data …
        let p12 = matches!(h[1], 0x82 | 0x83) && h[0] == 0x30 && {
            let o = 2 + usize::from(h[1] - 0x80);
            h[o..o + 3] == [2, 1, 3] && h[o + 3] == 0x30 && matches!(h[o + 4], 0x80..=0x83)
        };
        cert || p12
    }

    fn max_per_run(&self) -> Option<u64> {
        Some(MAX_PER_RUN)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 6)?;
        let (_, hl, len) = why::or(der(&h, 0), why::FAILED_VALIDATION)?;
        let total = (hl + len) as u64;
        let p12 = h[hl] == 2;
        let ext = if p12 { "pfx" } else { "cer" };
        if total > MAX_LEN {
            return why::not(why::FAILED_VALIDATION);
        }
        if total > avail {
            return Some(Carved::new(avail, ext, Category::Other, Check::DamagedFrom { intact: avail }));
        }
        let b = r.bytes(start, total as usize)?;
        let Some(parts) = children(&b, hl, hl + len) else {
            return Some(Carved::new(total, ext, Category::Other, Check::DamagedFrom { intact: hl as u64 }));
        };
        let tags: Vec<u8> = parts.iter().map(|p| p.0).collect();
        let shape = if p12 {
            // version, authSafe, and an optional MAC.
            tags == [2, 0x30] || tags == [2, 0x30, 0x30]
        } else {
            // tbsCertificate, signatureAlgorithm, signature.
            tags == [0x30, 0x30, 3] && children(&b, parts[0].1, parts[0].1 + parts[0].2).is_some()
        };
        if !shape {
            return Some(Carved::new(total, ext, Category::Other, Check::DamagedFrom { intact: hl as u64 }));
        }
        let mut c = Carved::new(total, ext, Category::Other, Check::StructureOk);
        if !p12 {
            c.title = subject_cn(&b);
        }
        Some(c)
    }
}
