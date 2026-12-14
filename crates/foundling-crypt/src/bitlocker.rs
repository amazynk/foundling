//! BitLocker (Windows 7 and later, including BitLocker To Go on FAT
//! drives).
//!
//! A BitLocker volume starts with a header that looks like a boot sector
//! (`-FVE-FS-`, or `MSWIN4.1` for To Go) and names three copies of the *FVE
//! metadata*. The metadata holds the full-volume encryption key (FVEK),
//! sealed with AES-CCM under the volume master key (VMK). The VMK is itself
//! sealed once per protector: the 48-digit recovery password, a user
//! password, a TPM, a startup key, or a *clear key* stored right next to it
//! (BitLocker "suspended", which needs no secret).
//!
//! The decrypted volume has the same size as the encrypted one. Its first
//! sectors (the real boot sector) are stored elsewhere, at the *volume
//! header* location; the three metadata areas and that location read as
//! zeros, as Windows and `cryptsetup` present them.

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, SharedSource, read_vec};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::cipher::{AesKey, Iv, SectorCipher};
use crate::recovery::{looks_like_recovery_key, parse_recovery_key};
use crate::source::{Decrypted, SegKind, Segment};
use crate::{Protectors, UnlockError};

/// Each metadata copy occupies this much, and reads as zeros once unlocked.
pub(crate) const METADATA_AREA: u64 = 64 * 1024;

const SIG: &[u8; 8] = b"-FVE-FS-";
const SIG_TOGO: &[u8; 8] = b"MSWIN4.1";
const GUID_AT: usize = 160;
const GUID_AT_TOGO: usize = 424;
const GUID_NORMAL: [u8; 16] =
    [0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0, 0x01];
/// Encrypt-on-write: the volume is still being converted by Windows.
const GUID_EOW: [u8; 16] =
    [0x3b, 0x4d, 0xa8, 0x92, 0x80, 0xdd, 0x0e, 0x4d, 0x9e, 0x4e, 0xb1, 0xe3, 0x28, 0x4e, 0xae, 0xd8];
/// `curr_state`/`next_state` of a fully encrypted volume.
const STATE_ENCRYPTED: u16 = 4;
/// Stretch rounds for passwords and recovery passwords.
const STRETCH_ROUNDS: u64 = 0x10_0000;

pub(crate) const PROT_CLEAR: u16 = 0x0000;
pub(crate) const PROT_TPM: u16 = 0x0100;
pub(crate) const PROT_STARTUP_KEY: u16 = 0x0200;
pub(crate) const PROT_TPM_PIN: u16 = 0x0500;
pub(crate) const PROT_RECOVERY: u16 = 0x0800;
pub(crate) const PROT_PASSWORD: u16 = 0x2000;

/// An AES-CCM sealed key: 12-byte nonce, 16-byte tag, then the data.
#[derive(Clone)]
pub(crate) struct Sealed {
    nonce: [u8; 12],
    tag: [u8; 16],
    data: Vec<u8>,
}

impl std::fmt::Debug for Sealed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sealed({} bytes)", self.data.len())
    }
}

impl Sealed {
    fn parse(d: &[u8]) -> Option<Self> {
        if d.len() < 28 + 12 {
            return None;
        }
        Some(Self { nonce: d[..12].try_into().ok()?, tag: d[12..28].try_into().ok()?, data: d[28..].to_vec() })
    }

    /// Open with a 256-bit key. The plaintext is a key entry: its size
    /// (which must match), type, value, version, the encryption method,
    /// then the key itself, which is returned with the method.
    fn open(&self, key: &[u8]) -> Option<(u16, Zeroizing<Vec<u8>>)> {
        use ccm::aead::{AeadInOut, KeyInit};
        use ccm::consts::{U12, U16};
        type Aes256Ccm = ccm::Ccm<aes::Aes256, U16, U12>;
        let c = Aes256Ccm::new_from_slice(key).ok()?;
        let mut buf = Zeroizing::new(self.data.clone());
        c.decrypt_inout_detached(&self.nonce.into(), &[], buf.as_mut_slice().into(), &self.tag.into()).ok()?;
        if buf.len() < 12 || usize::from(u16::from_le_bytes([buf[0], buf[1]])) != buf.len() {
            return None;
        }
        let method = u16::from_le_bytes([buf[8], buf[9]]);
        Some((method, Zeroizing::new(buf[12..].to_vec())))
    }
}

/// One way to get at the volume master key.
#[derive(Clone)]
pub(crate) struct Vmk {
    pub protection: u16,
    salt: Option<[u8; 16]>,
    sealed: Option<Sealed>,
    /// For a clear key: the key that opens `sealed`, stored in the clear.
    clear: Option<Zeroizing<Vec<u8>>>,
}

impl std::fmt::Debug for Vmk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vmk")
            .field("protection", &format_args!("{:#06x}", self.protection))
            .field("salt", &self.salt.is_some())
            .field("sealed", &self.sealed)
            .finish_non_exhaustive()
    }
}

/// What the header and metadata say. Holds no secrets.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    pub togo: bool,
    pub sector_size: u32,
    /// The three metadata copies, from the header (then from the copy used).
    pub offsets: [u64; 3],
    /// Copies that couldn't be used (0, 1, 2).
    pub damaged_copies: Vec<usize>,
    pub state: (u16, u16),
    pub volume_size: u64,
    pub method: u16,
    /// Where the real first sectors are kept, and how many bytes.
    pub header_at: u64,
    pub header_len: u64,
    pub description: Option<String>,
    pub vmks: Vec<Vmk>,
    fvek: Option<Sealed>,
    pub eow: bool,
}

/// What `probe` found at a BitLocker signature.
#[derive(Debug, Clone)]
pub(crate) enum Probe {
    Ok(Box<Volume>),
    /// Recognised as BitLocker, but Foundling can't open it. Plain words.
    Unsupported {
        togo: bool,
        why: String,
    },
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

/// Whether the 512 bytes at the start of a volume are a BitLocker header.
pub(crate) fn is_header(s: &[u8]) -> bool {
    s.len() >= 512
        && (&s[3..11] == SIG
            || (&s[3..11] == SIG_TOGO
                && matches!(s[GUID_AT_TOGO..GUID_AT_TOGO + 16].try_into(), Ok(GUID_NORMAL | GUID_EOW))))
}

/// Read the header at `offset` and the first good metadata copy.
pub(crate) fn probe(src: &dyn BlockSource, offset: u64) -> Option<Probe> {
    let s = read_vec(src, offset, 512).ok()?;
    if !is_header(&s) {
        return None;
    }
    let togo = &s[3..11] == SIG_TOGO;
    if s[..3] == [0xEB, 0x52, 0x90] && !togo {
        return Some(Probe::Unsupported {
            togo,
            why: "It was encrypted by Windows Vista, whose kind of BitLocker Foundling can't unlock yet.".into(),
        });
    }
    let sector_size = match u16_at(&s, 11) {
        0 => 512,
        n @ (512 | 1024 | 2048 | 4096) => u32::from(n),
        _ => return Some(damaged(togo)),
    };
    let at = if togo { GUID_AT_TOGO } else { GUID_AT };
    let guid: [u8; 16] = s[at..at + 16].try_into().ok()?;
    let eow = guid == GUID_EOW;
    let header_offsets = [u64_at(&s, at + 16), u64_at(&s, at + 24), u64_at(&s, at + 32)];
    let avail = src.len().saturating_sub(offset);

    // The first copy whose CRC-32 checks out; failing that (Windows 7 wrote
    // CRCs that don't match, as on dfVFS's Windows-made To Go stick), the
    // first that makes sense. The AES-CCM tags on the keys still catch damage.
    let copies: Vec<Option<(Volume, bool)>> = header_offsets
        .iter()
        .enumerate()
        .map(|(i, &o)| {
            read_copy(src, offset, o, avail)
                .inspect(|(_, crc_ok)| {
                    if !crc_ok {
                        log::debug!("BitLocker at {offset}: metadata copy {} at {o}: checksum failed (CRC-32)", i + 1);
                    }
                })
                .inspect_err(|r| log::debug!("BitLocker at {offset}: metadata copy {} at {o} rejected: {r}", i + 1))
                .ok()
        })
        .collect();
    let any_crc = copies.iter().flatten().any(|(_, ok)| *ok);
    let damaged_copies: Vec<usize> =
        (0..3).filter(|&i| copies[i].as_ref().is_none_or(|(_, ok)| any_crc && !ok)).collect();
    let best = copies.into_iter().flatten().find(|(_, ok)| *ok || !any_crc);
    let Some((mut v, _)) = best else { return Some(damaged(togo)) };
    v.togo = togo;
    v.sector_size = sector_size;
    v.eow = eow;
    v.damaged_copies = damaged_copies;
    Some(Probe::Ok(Box::new(v)))
}

fn damaged(togo: bool) -> Probe {
    Probe::Unsupported {
        togo,
        why: "Its BitLocker information is damaged in all three places Windows keeps it, so it can't be unlocked."
            .into(),
    }
}

/// One metadata copy at `o` (volume-relative), if its signature and size
/// check out, and whether its CRC-32 matched.
fn read_copy(src: &dyn BlockSource, base: u64, o: u64, avail: u64) -> Result<(Volume, bool), Rejection> {
    if o == 0 || o.checked_add(METADATA_AREA).is_none_or(|end| end > avail) {
        return Err(Rejection::new(Reason::Inconsistent, "its offset is outside the volume"));
    }
    let b = read_vec(src, base + o, METADATA_AREA as usize).map_err(|e| Rejection::from(&e))?;
    if &b[..8] != SIG {
        return Err(Rejection::new(Reason::BadMagic, "no -FVE-FS- signature"));
    }
    if u16_at(&b, 10) != 2 {
        return Err(Rejection::new(Reason::Unsupported, format!("metadata version {}", u16_at(&b, 10))));
    }
    let size = usize::from(u16_at(&b, 8)) << 4;
    if size < 112 || size + 8 > b.len() {
        return Err(Rejection::new(Reason::SizeMismatch, "block size"));
    }
    // The validation block right after it carries a CRC-32 of the block.
    let (vsize, vver, crc) = (u16_at(&b, size), u16_at(&b, size + 2), u32_at(&b, size + 4));
    let crc_ok = vsize >= 8 && vver <= 2 && crc32fast::hash(&b[..size]) == crc;
    let offsets = [u64_at(&b, 32), u64_at(&b, 40), u64_at(&b, 48)];
    if !offsets.contains(&o) {
        return Err(Rejection::new(Reason::Inconsistent, "it doesn't list its own offset"));
    }
    let meta_size = u32_at(&b, 64) as usize;
    if meta_size < 48 || 64 + meta_size > size {
        return Err(Rejection::new(Reason::SizeMismatch, "metadata size"));
    }
    let mut v = Volume {
        togo: false,
        sector_size: 512,
        offsets,
        damaged_copies: Vec::new(),
        state: (u16_at(&b, 12), u16_at(&b, 14)),
        volume_size: u64_at(&b, 16),
        method: u16_at(&b, 100),
        header_at: u64_at(&b, 56),
        header_len: u64::from(u32_at(&b, 28)),
        description: None,
        vmks: Vec::new(),
        fvek: None,
        eow: false,
    };
    for (kind, value, data) in entries(&b[112..64 + meta_size]) {
        match (kind, value) {
            // VMK
            (0x0002, 0x0008) if data.len() >= 28 => {
                let mut vmk = Vmk { protection: u16_at(data, 26), salt: None, sealed: None, clear: None };
                for (_, value, d) in entries(&data[28..]) {
                    match value {
                        0x0003 if d.len() >= 20 => vmk.salt = d[4..20].try_into().ok(),
                        0x0005 => vmk.sealed = vmk.sealed.take().or_else(|| Sealed::parse(d)),
                        0x0001 if d.len() > 4 => vmk.clear = Some(Zeroizing::new(d[4..].to_vec())),
                        _ => {}
                    }
                }
                v.vmks.push(vmk);
            }
            // FVEK
            (0x0003, 0x0005) if v.fvek.is_none() => v.fvek = Sealed::parse(data),
            // Where the first sectors went.
            (0x000f, 0x000f) if data.len() >= 16 => {
                v.header_at = u64_at(data, 0);
                v.header_len = u64_at(data, 8);
            }
            (0x0007, 0x0002) if v.description.is_none() => {
                let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                let text = String::from_utf16_lossy(&units);
                let text = text.trim_end_matches('\0').trim();
                if !text.is_empty() {
                    v.description = Some(text.to_string());
                }
            }
            _ => {}
        }
    }
    Ok((v, crc_ok))
}

/// Metadata entries: (entry type, value type, data), stopping at a size
/// that doesn't fit.
fn entries(mut b: &[u8]) -> impl Iterator<Item = (u16, u16, &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 8 {
            return None;
        }
        let size = usize::from(u16_at(b, 0));
        if size < 8 || size > b.len() {
            return None;
        }
        let e = (u16_at(b, 2), u16_at(b, 4), &b[8..size]);
        b = &b[size..];
        Some(e)
    })
}

impl Volume {
    pub(crate) fn protectors(&self) -> Protectors {
        let has = |p: u16| self.vmks.iter().any(|v| v.protection == p);
        Protectors {
            recovery_key: has(PROT_RECOVERY),
            password: has(PROT_PASSWORD),
            clear_key: self.vmks.iter().any(|v| v.protection == PROT_CLEAR && v.clear.is_some()),
            tpm: has(PROT_TPM) || has(PROT_TPM_PIN) || self.vmks.iter().any(|v| v.protection & 0x0100 != 0),
            startup_key: has(PROT_STARTUP_KEY),
        }
    }

    /// The cipher in plain technical words, for the log.
    pub(crate) fn method_name(&self) -> &'static str {
        match self.method {
            0x8000 => "AES-CBC 128-bit with Elephant diffuser",
            0x8001 => "AES-CBC 256-bit with Elephant diffuser",
            0x8002 => "AES-CBC 128-bit",
            0x8003 => "AES-CBC 256-bit",
            0x8004 => "AES-XTS 128-bit",
            0x8005 => "AES-XTS 256-bit",
            _ => "an unknown cipher",
        }
    }

    /// Fully encrypted (not halfway through being encrypted or decrypted).
    pub(crate) fn fully_encrypted(&self) -> bool {
        self.state == (STATE_ENCRYPTED, STATE_ENCRYPTED)
    }

    /// Why Foundling can't decrypt this volume even with the right key.
    pub(crate) fn unsupported(&self) -> Option<String> {
        if self.eow {
            return Some(
                "Windows was still encrypting it when it was last used (\"encrypt on write\"), which Foundling can't \
                 read yet."
                    .into(),
            );
        }
        if !matches!(self.method, 0x8000..=0x8005) {
            return Some(format!(
                "It uses a kind of BitLocker encryption Foundling doesn't know (method {:#06x}).",
                self.method
            ));
        }
        if !self.fully_encrypted() {
            return Some(
                "Windows was part-way through encrypting or decrypting it, and Foundling can't yet tell which parts are \
                 encrypted. Let Windows finish (Manage BitLocker), or turn BitLocker off there, then try again."
                    .into(),
            );
        }
        if self.fvek.is_none() {
            return Some("Its BitLocker information has no volume key, so it can't be unlocked.".into());
        }
        None
    }
}

/// SHA-256 stretched [`STRETCH_ROUNDS`] times with the salt.
fn stretch(initial: &[u8; 32], salt: &[u8; 16]) -> Zeroizing<[u8; 32]> {
    // last_sha256 (32) | initial_sha256 (32) | salt (16) | count (8, LE)
    let mut st = Zeroizing::new([0u8; 88]);
    st[32..64].copy_from_slice(initial);
    st[64..80].copy_from_slice(salt);
    for count in 0..STRETCH_ROUNDS {
        st[80..88].copy_from_slice(&count.to_le_bytes());
        let h = Sha256::digest(&st[..]);
        st[..32].copy_from_slice(&h);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&st[..32]);
    out
}

fn password_hash(password: &str) -> Zeroizing<[u8; 32]> {
    let utf16: Zeroizing<Vec<u8>> = Zeroizing::new(password.encode_utf16().flat_map(u16::to_le_bytes).collect());
    let once: Zeroizing<[u8; 32]> = Zeroizing::new(Sha256::digest(&utf16[..]).into());
    Zeroizing::new(Sha256::digest(&once[..]).into())
}

/// The volume master key, from whatever `secret` opens (or a clear key).
fn open_vmk(v: &Volume, secret: Option<&str>) -> Result<Zeroizing<Vec<u8>>, UnlockError> {
    // A clear key needs nothing.
    for vmk in v.vmks.iter().filter(|m| m.protection == PROT_CLEAR) {
        if let (Some(k), Some(s)) = (&vmk.clear, &vmk.sealed)
            && let Some((_, key)) = s.open(k)
        {
            return Ok(key);
        }
    }
    let Some(secret) = secret else { return Err(UnlockError::NeedsKey) };
    let secret = secret.trim_matches(|c: char| c == '\n' || c == '\r');
    let recovery = parse_recovery_key(secret);
    // Never the secret, nor anything made from it: only which kind it is.
    log::debug!(
        "BitLocker: {} key protectors ({:?}); the key given {}",
        v.vmks.len(),
        v.vmks.iter().map(|m| m.protection).collect::<Vec<_>>(),
        match &recovery {
            Ok(_) => "is shaped like a recovery key".to_string(),
            Err(e) => format!("isn't a recovery key ({e}); trying it as a password"),
        }
    );
    if let Ok(rk) = &recovery {
        let initial: Zeroizing<[u8; 32]> = Zeroizing::new(Sha256::digest(&rk[..]).into());
        for vmk in v.vmks.iter().filter(|m| m.protection == PROT_RECOVERY) {
            if let (Some(salt), Some(s)) = (&vmk.salt, &vmk.sealed)
                && let Some((_, key)) = s.open(&*stretch(&initial, salt))
            {
                return Ok(key);
            }
        }
    }
    let mut tried_password = false;
    if !secret.is_empty() {
        let initial = password_hash(secret);
        for vmk in v.vmks.iter().filter(|m| m.protection == PROT_PASSWORD) {
            tried_password = true;
            if let (Some(salt), Some(s)) = (&vmk.salt, &vmk.sealed)
                && let Some((_, key)) = s.open(&*stretch(&initial, salt))
            {
                return Ok(key);
            }
        }
    }
    log::debug!("BitLocker: no key protector opened with the key given (password protectors tried: {tried_password})");
    let p = v.protectors();
    match recovery {
        // A recovery key with a typo, on a volume that has one.
        Err(e) if looks_like_recovery_key(secret) && p.recovery_key => Err(UnlockError::RecoveryKey(e)),
        Ok(_) if !p.recovery_key && !tried_password => Err(UnlockError::NoRecoveryKey),
        Err(_) if !p.password && p.recovery_key => Err(UnlockError::NoPassword),
        _ => Err(UnlockError::WrongKey),
    }
}

/// The sector cipher for the FVEK's key data and method.
fn sector_cipher(method: u16, key: &[u8], unit: u32) -> Option<SectorCipher> {
    let k = |r: std::ops::Range<usize>| key.get(r).and_then(AesKey::new);
    Some(match method {
        // Key data: CBC key, (padding,) Elephant tweak key.
        0x8000 => SectorCipher::CbcElephant { key: k(0..16)?, tweak: k(32..48)? },
        0x8001 => SectorCipher::CbcElephant { key: k(0..32)?, tweak: k(32..64)? },
        0x8002 => SectorCipher::CbcEboiv { key: k(0..16)? },
        0x8003 => SectorCipher::CbcEboiv { key: k(0..32)? },
        0x8004 => SectorCipher::xts(key.get(..32)?, Iv::Plain64, u64::from(unit))?,
        0x8005 => SectorCipher::xts(key.get(..64)?, Iv::Plain64, u64::from(unit))?,
        _ => return None,
    })
}

/// The decrypted view's layout over `len` bytes: the first sectors come
/// from the volume header location; the metadata areas and that location
/// read as zeros; everything else decrypts in place.
pub(crate) fn segments(v: &Volume, len: u64) -> Result<Vec<Segment>, UnlockError> {
    let unit = u64::from(v.sector_size);
    let bad = || UnlockError::Damaged("the BitLocker layout doesn't fit the drive".into());
    let hl = v.header_len;
    let mut special: Vec<Segment> = Vec::new();
    if hl > 0 {
        if v.header_at.checked_add(hl).is_none_or(|e| e > len) || hl > len {
            return Err(bad());
        }
        special.push(Segment { range: 0..hl, kind: SegKind::Crypt { phys: v.header_at, iv: v.header_at } });
        special.push(Segment { range: v.header_at..v.header_at + hl, kind: SegKind::Zero });
    }
    for &o in &v.offsets {
        let end = o.checked_add(METADATA_AREA).ok_or_else(bad)?;
        if end > len {
            return Err(bad());
        }
        special.push(Segment { range: o..end, kind: SegKind::Zero });
    }
    special.sort_by_key(|s| s.range.start);
    let mut out: Vec<Segment> = Vec::new();
    let mut pos = 0;
    for s in special {
        if s.range.start % unit != 0 || s.range.end % unit != 0 {
            return Err(bad());
        }
        if s.range.start < pos {
            // Overlapping zero areas merge; anything else is nonsense.
            match (out.last_mut(), s.kind) {
                (Some(last), SegKind::Zero) if last.kind == SegKind::Zero => {
                    last.range.end = last.range.end.max(s.range.end);
                    pos = last.range.end;
                    continue;
                }
                _ => return Err(bad()),
            }
        }
        if s.range.start > pos {
            out.push(Segment { range: pos..s.range.start, kind: SegKind::Crypt { phys: pos, iv: pos } });
        }
        pos = s.range.end;
        out.push(s);
    }
    let end = len / unit * unit;
    if pos < end {
        out.push(Segment { range: pos..end, kind: SegKind::Crypt { phys: pos, iv: pos } });
    }
    Ok(out)
}

/// Unlock: the VMK from `secret` (or a clear key), then the FVEK, then the
/// decrypted view of `vol` (the encrypted volume, from its first byte).
pub(crate) fn unlock(v: &Volume, vol: SharedSource, secret: Option<&str>) -> Result<Decrypted, UnlockError> {
    if let Some(why) = v.unsupported() {
        return Err(UnlockError::Unsupported(why));
    }
    let vmk = open_vmk(v, secret)?;
    let fvek = v.fvek.as_ref().ok_or_else(|| UnlockError::Damaged("no volume key".into()))?;
    let (method, key) = fvek
        .open(&vmk)
        .ok_or_else(|| UnlockError::Damaged("the volume key doesn't open with the master key".into()))?;
    let method = if matches!(method, 0x8000..=0x8005) { method } else { v.method };
    let cipher = sector_cipher(method, &key, v.sector_size)
        .ok_or_else(|| UnlockError::Damaged("the volume key has the wrong length".into()))?;
    let segs = segments(v, vol.len())?;
    let what = if v.togo { "BitLocker To Go" } else { "BitLocker" };
    Ok(Decrypted::new(vol, v.sector_size, segs, cipher, what.into()))
}

/// For tests: encrypt `plain` (the decrypted view) into `image` (the
/// whole encrypted volume) with the volume's own keys, as Windows would.
/// The metadata areas are left alone.
pub(crate) fn fill(v: &Volume, image: &mut [u8], plain: &[u8], secret: Option<&str>) -> Result<(), UnlockError> {
    let vmk = open_vmk(v, secret)?;
    let fvek = v.fvek.as_ref().ok_or(UnlockError::Unreadable)?;
    let (method, key) = fvek.open(&vmk).ok_or(UnlockError::Unreadable)?;
    let method = if matches!(method, 0x8000..=0x8005) { method } else { v.method };
    let cipher = sector_cipher(method, &key, v.sector_size).ok_or(UnlockError::Unreadable)?;
    let unit = v.sector_size as usize;
    for seg in segments(v, image.len() as u64)? {
        let SegKind::Crypt { phys, iv } = seg.kind else { continue };
        let mut rel = 0usize;
        while (seg.range.start as usize + rel) < seg.range.end as usize {
            let from = seg.range.start as usize + rel;
            let mut buf = plain.get(from..from + unit).map_or_else(|| vec![0u8; unit], <[u8]>::to_vec);
            cipher.encrypt(&mut buf, iv + rel as u64);
            let to = phys as usize + rel;
            image[to..to + unit].copy_from_slice(&buf);
            rel += unit;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// Seal `key` (with its method) under `with`, as Windows does.
    fn seal(with: &[u8], method: u16, key: &[u8], nonce: [u8; 12]) -> Vec<u8> {
        use ccm::aead::{AeadInOut, KeyInit};
        use ccm::consts::{U12, U16};
        type Aes256Ccm = ccm::Ccm<aes::Aes256, U16, U12>;
        let mut plain = Vec::new();
        plain.extend_from_slice(&((12 + key.len()) as u16).to_le_bytes());
        plain.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
        plain.extend_from_slice(&u32::from(method).to_le_bytes());
        plain.extend_from_slice(key);
        let c = Aes256Ccm::new_from_slice(with).unwrap();
        let tag = c.encrypt_inout_detached(&nonce.into(), &[], plain.as_mut_slice().into()).unwrap();
        let mut out = nonce.to_vec();
        out.extend_from_slice(&tag);
        out.extend_from_slice(&plain);
        out
    }

    #[test]
    fn sealed_keys_open_only_with_their_key() {
        let k = [7u8; 32];
        let sealed = Sealed::parse(&seal(&k, 0x8004, &[9u8; 32], [1; 12])).unwrap();
        let (m, key) = sealed.open(&k).unwrap();
        assert_eq!((m, key.as_slice()), (0x8004, &[9u8; 32][..]));
        assert!(sealed.open(&[8u8; 32]).is_none());
    }

    #[test]
    fn layout_redirects_the_first_sectors_and_hides_metadata() {
        let v = Volume {
            togo: false,
            sector_size: 512,
            offsets: [0x10000, 0x30000, 0x50000],
            damaged_copies: vec![],
            state: (4, 4),
            volume_size: 0x80000,
            method: 0x8004,
            header_at: 0x20000,
            header_len: 0x2000,
            description: None,
            vmks: vec![],
            fvek: None,
            eow: false,
        };
        let s = segments(&v, 0x80000).unwrap();
        let r: Vec<_> = s.iter().map(|s| (s.range.clone(), s.kind)).collect();
        assert_eq!(r[0], (0..0x2000, SegKind::Crypt { phys: 0x20000, iv: 0x20000 }));
        assert_eq!(r[1], (0x2000..0x10000, SegKind::Crypt { phys: 0x2000, iv: 0x2000 }));
        assert_eq!(r[2], (0x10000..0x20000, SegKind::Zero));
        assert_eq!(r[3], (0x20000..0x22000, SegKind::Zero));
        assert_eq!(r.last().unwrap().0.end, 0x80000);
        // Metadata past the end of the drive.
        assert!(segments(&v, 0x40000).is_err());
    }
}
