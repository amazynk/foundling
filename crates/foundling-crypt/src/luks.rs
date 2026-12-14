//! LUKS1 and LUKS2 (Linux disk encryption, as made by `cryptsetup`).
//!
//! The header holds up to 8 (LUKS1) or 32 (LUKS2) keyslots. Each keyslot is
//! the master key, split into thousands of stripes (anti-forensic split)
//! and encrypted with a key derived from a passphrase (PBKDF2, or Argon2 in
//! LUKS2). A digest of the master key tells the right passphrase from a
//! wrong one. The data (the *payload*, or LUKS2's first *segment*) starts at
//! an offset the header names and is encrypted like dm-crypt does it.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, SharedSource, read_vec};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use zeroize::Zeroizing;

use crate::UnlockError;
use crate::cipher::{AesKey, Iv, SectorCipher};
use crate::source::{Decrypted, SegKind, Segment};

const MAGIC: &[u8; 6] = b"LUKS\xba\xbe";
const MAGIC2: &[u8; 6] = b"SKUL\xba\xbe";
/// Where cryptsetup puts the second LUKS2 header (its first header's size).
const LUKS2_SECONDARY: [u64; 9] = [0x4000, 0x8000, 0x10000, 0x20000, 0x40000, 0x80000, 0x100000, 0x200000, 0x400000];
/// A sanity limit on stripes (cryptsetup always writes 4000).
const MAX_STRIPES: u64 = 1 << 16;
/// Argon2 memory limit (KiB): cryptsetup never asks for more than 4 GiB.
const MAX_ARGON2_KIB: u32 = 4 * 1024 * 1024;
/// More rounds than this would take hours: a damaged header, not a key.
const MAX_PBKDF2_ROUNDS: u32 = 200_000_000;
const MAX_ARGON2_TIME: u32 = 10_000;

/// The hashes LUKS uses for PBKDF2, the AF split and digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hash {
    Sha1,
    Sha256,
    Sha512,
}

impl Hash {
    fn parse(s: &str) -> Option<Self> {
        match s.trim_end_matches('\0').to_ascii_lowercase().as_str() {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            "sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }

    fn digest(self, parts: &[&[u8]]) -> Zeroizing<Vec<u8>> {
        fn run<D: Digest>(parts: &[&[u8]]) -> Zeroizing<Vec<u8>> {
            let mut d = D::new();
            for p in parts {
                d.update(p);
            }
            Zeroizing::new(d.finalize().to_vec())
        }
        match self {
            Self::Sha1 => run::<Sha1>(parts),
            Self::Sha256 => run::<Sha256>(parts),
            Self::Sha512 => run::<Sha512>(parts),
        }
    }

    fn pbkdf2(self, password: &[u8], salt: &[u8], rounds: u32, out: &mut [u8]) {
        match self {
            Self::Sha1 => pbkdf2::pbkdf2_hmac::<Sha1>(password, salt, rounds, out),
            Self::Sha256 => pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, rounds, out),
            Self::Sha512 => pbkdf2::pbkdf2_hmac::<Sha512>(password, salt, rounds, out),
        }
    }
}

/// A dm-crypt cipher spec such as `aes-xts-plain64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spec(String);

impl Spec {
    pub(crate) fn of(cipher: &str, mode: &str) -> Self {
        Self(format!("{}-{}", cipher.trim_end_matches('\0'), mode.trim_end_matches('\0')).to_ascii_lowercase())
    }

    pub(crate) fn name(&self) -> &str {
        &self.0
    }

    /// The sector cipher for `key`. IVs count `unit`-byte sectors.
    pub(crate) fn cipher(&self, key: &[u8], unit: u64) -> Option<SectorCipher> {
        Some(match self.0.as_str() {
            "aes-xts-plain64" => SectorCipher::xts(key, Iv::Plain64, unit)?,
            "aes-xts-plain" => SectorCipher::xts(key, Iv::Plain, unit)?,
            "aes-cbc-plain64" => SectorCipher::CbcPlain { key: AesKey::new(key)?, iv: Iv::Plain64, unit },
            "aes-cbc-plain" => SectorCipher::CbcPlain { key: AesKey::new(key)?, iv: Iv::Plain, unit },
            "aes-cbc-essiv:sha256" => SectorCipher::essiv(key, unit)?,
            _ => return None,
        })
    }

    pub(crate) fn supported(&self) -> bool {
        matches!(
            self.0.as_str(),
            "aes-xts-plain64" | "aes-xts-plain" | "aes-cbc-plain64" | "aes-cbc-plain" | "aes-cbc-essiv:sha256"
        )
    }
}

/// How a keyslot turns a passphrase into its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kdf {
    Pbkdf2 { hash: Hash, rounds: u32 },
    Argon2 { id: bool, time: u32, memory_kib: u32, lanes: u32 },
}

#[derive(Debug, Clone)]
pub(crate) struct Keyslot {
    kdf: Kdf,
    salt: Vec<u8>,
    /// Where the split key lies (volume-relative bytes) and how it's encrypted.
    area: u64,
    area_spec: Spec,
    area_key_len: usize,
    stripes: u64,
    af_hash: Hash,
    /// The master key's length.
    key_len: usize,
    /// Digest that checks the master key this keyslot gives.
    digest: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct DigestCheck {
    hash: Hash,
    rounds: u32,
    salt: Vec<u8>,
    value: Vec<u8>,
}

/// A parsed LUKS header. Holds no secrets.
#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub version: u16,
    pub label: Option<String>,
    pub spec: Spec,
    /// Where the data starts and how long it is (`None`: to the end).
    pub data_offset: u64,
    pub data_len: Option<u64>,
    pub sector_size: u32,
    /// LUKS2 `iv_tweak` (in 512-byte sectors).
    pub iv_tweak: u64,
    keyslots: Vec<Keyslot>,
    digests: Vec<DigestCheck>,
    /// Why it can't be opened, in plain words, if so.
    pub unsupported: Option<String>,
    pub notes: Vec<String>,
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn be64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_be_bytes(a)
}
fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Whether a sector starts a LUKS header.
pub(crate) fn is_header(s: &[u8]) -> bool {
    s.len() >= 8 && &s[..6] == MAGIC && matches!(be16(s, 6), 1 | 2)
}

pub(crate) fn probe(src: &dyn BlockSource, offset: u64) -> Option<Header> {
    let s = read_vec(src, offset, 4096.min(src.len().saturating_sub(offset)) as usize).ok()?;
    if !is_header(&s) {
        return None;
    }
    match be16(&s, 6) {
        1 => parse_luks1(src, offset),
        _ => Some(parse_luks2(src, offset).unwrap_or_else(|why| Header {
            version: 2,
            label: None,
            spec: Spec(String::new()),
            data_offset: 0,
            data_len: None,
            sector_size: 512,
            iv_tweak: 0,
            keyslots: Vec::new(),
            digests: Vec::new(),
            unsupported: Some(why),
            notes: Vec::new(),
        })),
    }
}

fn parse_luks1(src: &dyn BlockSource, offset: u64) -> Option<Header> {
    let h = read_vec(src, offset, 592).ok()?;
    let spec = Spec::of(&cstr(&h[8..40]), &cstr(&h[40..72]));
    let hash = Hash::parse(&cstr(&h[72..104]));
    let key_len = be32(&h, 108) as usize;
    let mut unsupported = None;
    if !spec.supported() {
        unsupported = Some(format!("It uses {}, which Foundling can't decrypt yet.", spec.name()));
    }
    let Some(hash) = hash else {
        return Some(luks1_unsupported(
            spec,
            format!("It uses the {} hash, which Foundling can't use yet.", cstr(&h[72..104])),
        ));
    };
    let digest = DigestCheck { hash, rounds: be32(&h, 164), salt: h[132..164].to_vec(), value: h[112..132].to_vec() };
    let mut keyslots = Vec::new();
    for k in 0..8 {
        let b = &h[208 + k * 48..208 + (k + 1) * 48];
        if be32(b, 0) != 0x00AC_71F3 {
            continue;
        }
        keyslots.push(Keyslot {
            kdf: Kdf::Pbkdf2 { hash, rounds: be32(b, 4) },
            salt: b[8..40].to_vec(),
            area: u64::from(be32(b, 40)) * 512,
            area_spec: spec.clone(),
            area_key_len: key_len,
            stripes: u64::from(be32(b, 44)),
            af_hash: hash,
            key_len,
            digest: Some(0),
        });
    }
    if keyslots.is_empty() && unsupported.is_none() {
        unsupported = Some("Every key slot on it has been removed, so no passphrase can open it.".into());
    }
    Some(Header {
        version: 1,
        label: None,
        spec,
        data_offset: u64::from(be32(&h, 104)) * 512,
        data_len: None,
        sector_size: 512,
        iv_tweak: 0,
        keyslots,
        digests: vec![digest],
        unsupported,
        notes: Vec::new(),
    })
}

fn luks1_unsupported(spec: Spec, why: String) -> Header {
    Header {
        version: 1,
        label: None,
        spec,
        data_offset: 0,
        data_len: None,
        sector_size: 512,
        iv_tweak: 0,
        keyslots: Vec::new(),
        digests: Vec::new(),
        unsupported: Some(why),
        notes: Vec::new(),
    }
}

/// A LUKS2 header copy at `at` (volume-relative), checked: magic, size,
/// SHA-256 checksum. Returns (sequence id, label, JSON).
fn luks2_copy(src: &dyn BlockSource, offset: u64, at: u64, magic: &[u8; 6]) -> Option<(u64, String, Value)> {
    luks2_copy_checked(src, offset, at, magic)
        .inspect_err(|r| {
            // The secondary is looked for at several offsets; only one holds it.
            if at == 0 || r.reason != Reason::BadMagic {
                log::debug!("LUKS2 at {offset}: header copy at {at} rejected: {r}");
            }
        })
        .ok()
}

fn luks2_copy_checked(
    src: &dyn BlockSource,
    offset: u64,
    at: u64,
    magic: &[u8; 6],
) -> Result<(u64, String, Value), Rejection> {
    let b = read_vec(src, offset + at, 4096).map_err(|e| Rejection::from(&e))?;
    if &b[..6] != magic {
        return Err(Rejection::new(Reason::BadMagic, "no LUKS magic"));
    }
    if be16(&b, 6) != 2 {
        return Err(Rejection::new(Reason::Unsupported, format!("header version {}", be16(&b, 6))));
    }
    if be64(&b, 256) != at {
        return Err(Rejection::new(Reason::Inconsistent, "header offset field doesn't match where it is"));
    }
    let size = be64(&b, 8);
    if !(8192..=4 << 20).contains(&size) || size % 4096 != 0 {
        return Err(Rejection::new(Reason::SizeMismatch, "header size"));
    }
    let mut all = read_vec(src, offset + at, size as usize).map_err(|e| Rejection::from(&e))?;
    if cstr(&all[72..104]) == "sha256" {
        let want = all[448..480].to_vec();
        all[448..512].fill(0);
        if Sha256::digest(&all)[..] != want[..] {
            return Err(Rejection::new(Reason::BadChecksum, "header SHA-256"));
        }
    }
    let json = &all[4096..];
    let end = json.iter().position(|&c| c == 0).unwrap_or(json.len());
    let v: Value = serde_json::from_slice(&json[..end])
        .map_err(|_| Rejection::new(Reason::BadField, "the JSON area doesn't parse"))?;
    Ok((be64(&b, 16), cstr(&b[24..72]), v))
}

fn num(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn b64(v: &Value) -> Option<Vec<u8>> {
    use base64ct::{Base64, Encoding};
    Base64::decode_vec(v.as_str()?).ok()
}

fn parse_luks2(src: &dyn BlockSource, offset: u64) -> Result<Header, String> {
    let damaged = || "Its LUKS2 header is damaged in both copies, so it can't be unlocked.".to_string();
    let mut best: Option<(u64, String, Value)> = None;
    let mut notes = Vec::new();
    let primary = luks2_copy(src, offset, 0, MAGIC);
    if primary.is_none() {
        notes.push("the first LUKS2 header is damaged; using the second copy".to_string());
    }
    for c in primary.into_iter().chain(LUKS2_SECONDARY.iter().filter_map(|&a| luks2_copy(src, offset, a, MAGIC2))) {
        if best.as_ref().is_none_or(|b| c.0 > b.0) {
            best = Some(c);
        }
    }
    let (_, label, j) = best.ok_or_else(damaged)?;
    let unsupported = |s: &str| Err(s.to_string());

    // The data segment. More than one, or a `reencrypt` keyslot, means a
    // re-encryption was under way.
    let segs = j.get("segments").and_then(Value::as_object).ok_or_else(damaged)?;
    if segs.len() != 1
        || j.get("keyslots").and_then(Value::as_object).is_some_and(|k| k.values().any(|s| s["type"] == "reencrypt"))
    {
        return unsupported(
            "It was being re-encrypted (cryptsetup reencrypt) and that didn't finish. Finish it on Linux first.",
        );
    }
    let (seg_id, seg) = segs.iter().next().ok_or_else(damaged)?;
    if seg["type"] != "crypt" {
        return unsupported("Its data isn't stored in a way Foundling can read yet.");
    }
    if seg.get("integrity").is_some_and(|i| !i.is_null()) {
        return unsupported("It uses LUKS2 integrity protection, which Foundling can't read yet.");
    }
    let spec = Spec(seg["encryption"].as_str().unwrap_or_default().to_ascii_lowercase());
    let data_offset = num(&seg["offset"]).ok_or_else(damaged)?;
    let data_len = match seg["size"].as_str() {
        Some("dynamic") => None,
        _ => Some(num(&seg["size"]).ok_or_else(damaged)?),
    };
    let sector_size = seg["sector_size"].as_u64().unwrap_or(512);
    if !matches!(sector_size, 512 | 1024 | 2048 | 4096) {
        return Err(damaged());
    }
    let iv_tweak = num(&seg["iv_tweak"]).unwrap_or(0);

    let mut digests = Vec::new();
    let mut digest_of: Vec<(String, usize)> = Vec::new();
    for d in j.get("digests").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        if d["type"] != "pbkdf2" || !d["segments"].as_array().is_some_and(|s| s.iter().any(|x| x == seg_id.as_str())) {
            continue;
        }
        let (Some(hash), Some(rounds), Some(salt), Some(value)) = (
            d["hash"].as_str().and_then(Hash::parse),
            d["iterations"].as_u64().and_then(|n| u32::try_from(n).ok()),
            b64(&d["salt"]),
            b64(&d["digest"]),
        ) else {
            continue;
        };
        for k in d["keyslots"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            digest_of.push((k.to_string(), digests.len()));
        }
        digests.push(DigestCheck { hash, rounds, salt, value });
    }

    let mut keyslots = Vec::new();
    let mut slots: Vec<(&String, &Value)> =
        j.get("keyslots").and_then(Value::as_object).into_iter().flatten().collect();
    // Higher priority first (2 = prefer, 1 = normal, 0 = ignore).
    slots.sort_by_key(|(_, k)| std::cmp::Reverse(k["priority"].as_u64().unwrap_or(1)));
    for (id, k) in slots {
        if k["type"] != "luks2" || k["priority"].as_u64() == Some(0) {
            continue;
        }
        let kdf = &k["kdf"];
        let kdf_parsed = match kdf["type"].as_str() {
            Some("pbkdf2") => kdf["hash"]
                .as_str()
                .and_then(Hash::parse)
                .zip(kdf["iterations"].as_u64())
                .map(|(hash, r)| Kdf::Pbkdf2 { hash, rounds: u32::try_from(r).unwrap_or(u32::MAX) }),
            Some(t @ ("argon2id" | "argon2i")) => Some(Kdf::Argon2 {
                id: t == "argon2id",
                time: kdf["time"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(u32::MAX),
                memory_kib: kdf["memory"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(u32::MAX),
                lanes: kdf["cpus"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(1),
            }),
            _ => None,
        };
        let area = &k["area"];
        let (Some(kdf_parsed), Some(salt), Some(area_off), Some(akl), Some(kl), Some(stripes), Some(af_hash)) = (
            kdf_parsed,
            b64(&kdf["salt"]),
            num(&area["offset"]),
            area["key_size"].as_u64(),
            k["key_size"].as_u64(),
            k["af"]["stripes"].as_u64(),
            k["af"]["hash"].as_str().and_then(Hash::parse),
        ) else {
            continue;
        };
        if area["type"] != "raw" || k["af"]["type"] != "luks1" {
            continue;
        }
        keyslots.push(Keyslot {
            kdf: kdf_parsed,
            salt,
            area: area_off,
            area_spec: Spec(area["encryption"].as_str().unwrap_or_default().to_ascii_lowercase()),
            area_key_len: akl as usize,
            stripes,
            af_hash,
            key_len: kl as usize,
            digest: digest_of.iter().find(|(s, _)| s == id).map(|&(_, d)| d),
        });
    }
    let mut unsupported = None;
    if !spec.supported() {
        unsupported = Some(format!("It uses {}, which Foundling can't decrypt yet.", spec.name()));
    } else if keyslots.is_empty() {
        unsupported = Some("It has no passphrase key slots Foundling can use (for example only a token).".into());
    }
    Ok(Header {
        version: 2,
        label: Some(label).filter(|l| !l.is_empty()),
        spec,
        data_offset,
        data_len,
        sector_size: sector_size as u32,
        iv_tweak,
        keyslots,
        digests,
        unsupported,
        notes,
    })
}

/// Undo the anti-forensic split: `stripes` blocks of `key_len` bytes.
fn af_merge(material: &[u8], key_len: usize, stripes: usize, hash: Hash) -> Zeroizing<Vec<u8>> {
    let mut d = Zeroizing::new(vec![0u8; key_len]);
    for (i, s) in material.chunks_exact(key_len).take(stripes).enumerate() {
        for (x, y) in d.iter_mut().zip(s) {
            *x ^= y;
        }
        if i + 1 < stripes {
            diffuse(&mut d, hash);
        }
    }
    d
}

fn diffuse(d: &mut [u8], hash: Hash) {
    let n = hash.len();
    for (i, block) in d.chunks_mut(n).enumerate() {
        let h = hash.digest(&[&(i as u32).to_be_bytes(), block]);
        let len = block.len();
        block.copy_from_slice(&h[..len]);
    }
}

fn derive(kdf: &Kdf, pass: &[u8], salt: &[u8], out: &mut [u8]) -> Result<(), UnlockError> {
    let damaged = |what: &str| UnlockError::Damaged(format!("a key slot asks for {what}"));
    match *kdf {
        Kdf::Pbkdf2 { hash, rounds } => {
            if rounds == 0 || rounds > MAX_PBKDF2_ROUNDS {
                return Err(damaged("an impossible number of rounds"));
            }
            hash.pbkdf2(pass, salt, rounds, out);
        }
        Kdf::Argon2 { id, time, memory_kib, lanes } => {
            if memory_kib > MAX_ARGON2_KIB || time > MAX_ARGON2_TIME || lanes == 0 || lanes > 64 {
                return Err(damaged("more memory or time than any computer has"));
            }
            let alg = if id { argon2::Algorithm::Argon2id } else { argon2::Algorithm::Argon2i };
            let params = argon2::Params::new(memory_kib, time, lanes, Some(out.len()))
                .map_err(|_| damaged("settings Argon2 refuses"))?;
            argon2::Argon2::new(alg, argon2::Version::V0x13, params)
                .hash_password_into(pass, salt, out)
                .map_err(|_| damaged("settings Argon2 refuses"))?;
        }
    }
    Ok(())
}

impl Header {
    /// Try each keyslot with `pass`; the master key of the first that fits.
    fn master_key(&self, src: &dyn BlockSource, offset: u64, pass: &[u8]) -> Result<Zeroizing<Vec<u8>>, UnlockError> {
        let mut last = UnlockError::WrongKey;
        // Never the passphrase, nor anything derived from it: only what was
        // tried and why it didn't work.
        for (i, ks) in self.keyslots.iter().enumerate() {
            let Some(check) = ks.digest.and_then(|d| self.digests.get(d)) else {
                log::debug!("LUKS: key slot {i} skipped: it has no digest to check a key against");
                continue;
            };
            if ks.stripes == 0 || ks.stripes > MAX_STRIPES || !(16..=128).contains(&ks.key_len) {
                log::debug!(
                    "LUKS: key slot {i} skipped: implausible field (stripes {}, key length {})",
                    ks.stripes,
                    ks.key_len
                );
                continue;
            }
            let Some(len) = (ks.key_len as u64).checked_mul(ks.stripes).map(|l| l.next_multiple_of(512)) else {
                log::debug!("LUKS: key slot {i} skipped: size mismatch (key material too large)");
                continue;
            };
            let kdf = if !log::log_enabled!(log::Level::Debug) {
                String::new()
            } else {
                match &ks.kdf {
                    Kdf::Pbkdf2 { hash, rounds } => format!("PBKDF2-{hash:?}, {rounds} rounds"),
                    Kdf::Argon2 { id, time, memory_kib, lanes } => {
                        format!("Argon2{}, time {time}, {memory_kib} KiB, {lanes} lanes", if *id { "id" } else { "i" })
                    }
                }
            };
            let mut key = Zeroizing::new(vec![0u8; ks.area_key_len.clamp(1, 128)]);
            if let Err(e) = derive(&ks.kdf, pass, &ks.salt, &mut key) {
                log::debug!("LUKS: key slot {i} ({kdf}): deriving the key failed: {e}");
                last = e;
                continue;
            }
            let Some(cipher) = ks.area_spec.cipher(&key, 512) else {
                log::debug!("LUKS: key slot {i}: unsupported key area cipher {}", ks.area_spec.name());
                continue;
            };
            let Ok(mut material) = read_vec(src, offset + ks.area, len as usize).map(Zeroizing::new) else {
                log::debug!("LUKS: key slot {i}: key material at {} unreadable", ks.area);
                last = UnlockError::Unreadable;
                continue;
            };
            for (i, s) in material.chunks_mut(512).enumerate() {
                cipher.decrypt(s, i as u64 * 512);
            }
            let mk = af_merge(&material, ks.key_len, ks.stripes as usize, ks.af_hash);
            let mut d = Zeroizing::new(vec![0u8; check.value.len()]);
            check.hash.pbkdf2(&mk, &check.salt, check.rounds.max(1), &mut d);
            if d[..] == check.value[..] {
                log::debug!("LUKS: key slot {i} ({kdf}) opened");
                return Ok(mk);
            }
            log::debug!("LUKS: key slot {i} ({kdf}): the key doesn't match its digest");
        }
        Err(last)
    }

    /// The decrypted data area.
    pub(crate) fn unlock(&self, vol: SharedSource, pass: &str) -> Result<Decrypted, UnlockError> {
        if let Some(why) = &self.unsupported {
            return Err(UnlockError::Unsupported(why.clone()));
        }
        // A passphrase typed or piped in may end in a newline; cryptsetup
        // strips it when asking interactively.
        let pass = pass.strip_suffix('\n').map(|p| p.strip_suffix('\r').unwrap_or(p)).unwrap_or(pass);
        let mk = self.master_key(&*vol, 0, pass.as_bytes())?;
        let unit = u64::from(self.sector_size);
        // dm-crypt counts IVs in 512-byte sectors even when the data unit
        // is 4096 bytes (cryptsetup sets `iv_large_sectors` only for
        // BitLocker); checked against cryptsetup's own 4K encryption.
        let cipher = self
            .spec
            .cipher(&mk, 512)
            .ok_or_else(|| UnlockError::Damaged("the master key has the wrong length".into()))?;
        let avail = vol.len().saturating_sub(self.data_offset);
        let len = self.data_len.unwrap_or(avail).min(avail) / unit * unit;
        if len == 0 {
            return Err(UnlockError::Damaged("there's no room for data after the header".into()));
        }
        let seg = Segment {
            range: 0..len,
            kind: SegKind::Crypt { phys: self.data_offset, iv: self.iv_tweak.saturating_mul(512) },
        };
        let what = format!("LUKS{}", self.version);
        Ok(Decrypted::new(vol, self.sector_size, vec![seg], cipher, what))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn af_merge_undoes_a_split() {
        // Split by hand: random stripes s0..s2, last = mk ^ diffuse(...).
        let mk: Vec<u8> = (0..32).collect();
        let s: Vec<Vec<u8>> = (0..2).map(|i| (0..32).map(|j| (i * 31 + j * 7) as u8).collect()).collect();
        let mut d = vec![0u8; 32];
        for x in &s {
            for (a, b) in d.iter_mut().zip(x) {
                *a ^= b;
            }
            diffuse(&mut d, Hash::Sha256);
        }
        let last: Vec<u8> = d.iter().zip(&mk).map(|(a, b)| a ^ b).collect();
        let material = [s[0].clone(), s[1].clone(), last].concat();
        assert_eq!(*af_merge(&material, 32, 3, Hash::Sha256), mk);
    }

    /// A LUKS1 volume built here by hand: one PBKDF2 key slot over an
    /// AES-XTS master key.
    fn luks1(pass: &str, mk: &[u8]) -> Vec<u8> {
        const STRIPES: usize = 16;
        let mut v = vec![0u8; 64 << 10];
        v[..6].copy_from_slice(MAGIC);
        v[6..8].copy_from_slice(&1u16.to_be_bytes());
        v[8..11].copy_from_slice(b"aes");
        v[40..51].copy_from_slice(b"xts-plain64");
        v[72..78].copy_from_slice(b"sha256");
        v[104..108].copy_from_slice(&16u32.to_be_bytes()); // payload at sector 16
        v[108..112].copy_from_slice(&(mk.len() as u32).to_be_bytes());
        let (mk_salt, mk_rounds) = ([7u8; 32], 1000u32);
        let mut digest = [0u8; 20];
        Hash::Sha256.pbkdf2(mk, &mk_salt, mk_rounds, &mut digest);
        v[112..132].copy_from_slice(&digest);
        v[132..164].copy_from_slice(&mk_salt);
        v[164..168].copy_from_slice(&mk_rounds.to_be_bytes());
        let (salt, rounds) = ([9u8; 32], 1000u32);
        let ks = &mut v[208..256];
        ks[0..4].copy_from_slice(&0x00AC_71F3u32.to_be_bytes());
        ks[4..8].copy_from_slice(&rounds.to_be_bytes());
        ks[8..40].copy_from_slice(&salt);
        ks[40..44].copy_from_slice(&8u32.to_be_bytes()); // key material at sector 8
        ks[44..48].copy_from_slice(&(STRIPES as u32).to_be_bytes());
        // The anti-forensic split, then encrypted with the slot's key.
        let stripes: Vec<Vec<u8>> =
            (0..STRIPES - 1).map(|i| (0..mk.len()).map(|j| (i * 37 + j * 11) as u8).collect()).collect();
        let mut d = vec![0u8; mk.len()];
        for x in &stripes {
            d.iter_mut().zip(x).for_each(|(a, b)| *a ^= b);
            diffuse(&mut d, Hash::Sha256);
        }
        let last: Vec<u8> = d.iter().zip(mk).map(|(a, b)| a ^ b).collect();
        let mut material = [stripes.concat(), last].concat();
        material.resize(material.len().next_multiple_of(512), 0);
        let mut key = vec![0u8; mk.len()];
        Hash::Sha256.pbkdf2(pass.as_bytes(), &salt, rounds, &mut key);
        let c = Spec::of("aes", "xts-plain64").cipher(&key, 512).unwrap();
        for (i, s) in material.chunks_mut(512).enumerate() {
            c.encrypt(s, i as u64 * 512);
        }
        v[4096..4096 + material.len()].copy_from_slice(&material);
        v
    }

    /// Unlocking logs what it tried and why it failed, but never the
    /// passphrase, the master key or the key derived from the passphrase.
    #[test]
    fn unlocking_never_logs_the_secret() {
        foundling_testkit::logcap::install();
        let pass = "Zebra-Quokka-7731";
        let mk: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(73).wrapping_add(5)).collect();
        let vol: SharedSource = std::sync::Arc::new(foundling_block::MemSource::new(luks1(pass, &mk)));
        let l = crate::probe(&*vol, 0).unwrap();
        assert_eq!(l.unsupported, None);
        assert_eq!(l.unlock(vol.clone(), Some("Wrong-Quokka-0000")).unwrap_err(), UnlockError::WrongKey);
        l.unlock(vol.clone(), Some(pass)).unwrap();

        let lines = foundling_testkit::logcap::lines();
        assert!(lines.iter().any(|l| l.contains("key slot 0") && l.contains("doesn't match")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("key slot 0") && l.contains("opened")), "{lines:#?}");
        let mut slot_key = vec![0u8; 32];
        Hash::Sha256.pbkdf2(pass.as_bytes(), &[9u8; 32], 1000, &mut slot_key);
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let secrets = [
            pass.to_string(),
            "Wrong-Quokka".to_string(),
            "Quokka".to_string(),
            hex(&mk[..8]),
            hex(&mk[..8]).to_uppercase(),
            format!("{:?}", &mk[..4]).trim_end_matches(']').to_string(),
            hex(&slot_key[..8]),
            format!("{:?}", &slot_key[..4]).trim_end_matches(']').to_string(),
        ];
        for l in &lines {
            for s in &secrets {
                assert!(!l.contains(s.as_str()), "a secret reached the log: {l}");
            }
        }
    }

    #[test]
    fn specs() {
        assert!(Spec::of("aes", "xts-plain64").supported());
        assert!(!Spec::of("serpent", "xts-plain64").supported());
        assert_eq!(Spec::of("aes\0\0", "cbc-essiv:sha256\0").name(), "aes-cbc-essiv:sha256");
    }
}
