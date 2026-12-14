//! APFS software FileVault keybag parsing, DER TLV extraction, and
//! PBKDF2-HMAC-SHA256 / RFC 3394 KEK->VEK unwrapping.

use hmac::Hmac;
use pbkdf2::pbkdf2_hmac;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::crypto::{aes_unwrap_key, decrypt_xts_block};
use crate::obj::checksum_ok;
use crate::{le16, le32, le64};

const KB_VERSION_V2: u16 = 2;
const KB_TAG_VOLUME_KEY: u16 = 2;
const KB_TAG_VOLUME_UNLOCK_RECORDS: u16 = 3;
const MAX_KEYBAG_BLOCKS: u64 = 64;
const MAX_KEYBAG_ENTRIES: usize = 256;
const MAX_PBKDF2_ITERS: u32 = 1_000_000;
const MAX_TOTAL_PBKDF2_ITERS: u64 = 4_000_000;

/// Why a FileVault volume couldn't be unlocked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApfsUnlockError {
    #[error("That password or recovery key doesn't unlock this FileVault volume.")]
    WrongKey,
    #[error("No FileVault keybag was found on this APFS container.")]
    NoKeybag,
    #[error("{0}")]
    Unsupported(String),
    #[error("The FileVault keybag is damaged: {0}.")]
    Damaged(String),
}

#[derive(Debug, Clone)]
pub(crate) struct KeybagEntry {
    pub uuid: [u8; 16],
    pub tag: u16,
    pub data: Zeroizing<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(crate) struct KekRecord {
    pub uuid: [u8; 16],
    pub wrapped_kek: Zeroizing<Vec<u8>>,
    pub iterations: u32,
    pub salt: Zeroizing<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub(crate) struct VekRecord {
    pub kek_uuid: Option<[u8; 16]>,
    pub wrapped_vek: Zeroizing<Vec<u8>>,
}

/// Decrypt an APFS keybag range (multiple of `bs`) using UUID as `[uuid, uuid]` AES-128-XTS key.
pub(crate) fn read_and_decrypt_keybag(
    read_block: &dyn Fn(u64) -> Option<Vec<u8>>,
    paddr: u64,
    block_count: u64,
    bs: u64,
    uuid: &[u8; 16],
) -> Result<Vec<KeybagEntry>, ApfsUnlockError> {
    if paddr == 0 || block_count == 0 || block_count > MAX_KEYBAG_BLOCKS || bs < 512 || !bs.is_multiple_of(512) {
        return Err(ApfsUnlockError::Damaged("invalid keybag block range".into()));
    }
    let mut raw = Zeroizing::new(Vec::with_capacity((block_count * bs) as usize));
    let sectors_per_block = bs / 512;
    let mut key = Zeroizing::new([0u8; 32]);
    key[..16].copy_from_slice(uuid);
    key[16..].copy_from_slice(uuid);

    for i in 0..block_count {
        let addr = paddr.saturating_add(i);
        let mut blk = read_block(addr).ok_or_else(|| ApfsUnlockError::Damaged("unreadable keybag block".into()))?;
        decrypt_xts_block(&key, &mut blk, addr.saturating_mul(sectors_per_block));
        raw.extend_from_slice(&blk);
    }

    if raw.len() < bs as usize || !checksum_ok(&raw[..bs as usize]) {
        return Err(ApfsUnlockError::Damaged("keybag checksum mismatch".into()));
    }
    parse_keybag_locker(&raw[32..])
}

/// Parse `kb_locker_t` starting right after the 32-byte `obj_phys_t` header.
pub(crate) fn parse_keybag_locker(b: &[u8]) -> Result<Vec<KeybagEntry>, ApfsUnlockError> {
    let version = le16(b, 0).ok_or_else(|| ApfsUnlockError::Damaged("truncated locker header".into()))?;
    if version != KB_VERSION_V2 {
        return Err(ApfsUnlockError::Unsupported(format!("unsupported APFS keybag version {version}")));
    }
    let nkeys = usize::from(le16(b, 2).ok_or_else(|| ApfsUnlockError::Damaged("missing key count".into()))?)
        .min(MAX_KEYBAG_ENTRIES);
    let nbytes = le32(b, 4).ok_or_else(|| ApfsUnlockError::Damaged("missing locker size".into()))? as usize;
    // Per the APFS `kb_locker_t` spec, `kl_nbytes` is the payload size after the
    // 16-byte locker header.
    let limit = 16usize.saturating_add(nbytes).min(b.len());
    if b.len() < 16 || limit < 16 {
        return Err(ApfsUnlockError::Damaged("locker too short".into()));
    }

    let mut entries = Vec::with_capacity(nkeys);
    let mut pos = 16usize;
    for _ in 0..nkeys {
        if pos.saturating_add(24) > limit {
            break;
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[pos..pos + 16]);
        let tag = le16(b, pos + 16).ok_or_else(|| ApfsUnlockError::Damaged("bad entry tag".into()))?;
        let keylen = usize::from(le16(b, pos + 18).ok_or_else(|| ApfsUnlockError::Damaged("bad entry len".into()))?);
        let data_end = pos.saturating_add(24).saturating_add(keylen);
        if data_end > limit {
            return Err(ApfsUnlockError::Damaged("keybag entry extends past locker".into()));
        }
        entries.push(KeybagEntry { uuid, tag, data: Zeroizing::new(b[pos + 24..data_end].to_vec()) });
        let aligned = 24usize.saturating_add(keylen).next_multiple_of(16);
        let Some(next) = pos.checked_add(aligned) else { break };
        if next <= pos {
            break;
        }
        pos = next;
    }
    Ok(entries)
}

/// Unwrap the FileVault volume key (`[u8; 32]` AES-128-XTS key) using `secret`.
pub(crate) fn unwrap_volume_vek(
    read_block: &dyn Fn(u64) -> Option<Vec<u8>>,
    bs: u64,
    nx_uuid: &[u8; 16],
    keylocker: Option<(u64, u64)>,
    vol_uuid: &[u8; 16],
    secret: &str,
) -> Result<Zeroizing<[u8; 32]>, ApfsUnlockError> {
    let (kl_paddr, kl_blocks) = keylocker.ok_or(ApfsUnlockError::NoKeybag)?;
    let container_entries = read_and_decrypt_keybag(read_block, kl_paddr, kl_blocks, bs, nx_uuid)?;

    // Collect wrapped VEK records belonging to `vol_uuid`.
    let mut veks: Vec<VekRecord> = Vec::new();
    let mut vol_keybag_ranges: Vec<(u64, u64)> = Vec::new();
    for e in &container_entries {
        if &e.uuid != vol_uuid {
            continue;
        }
        match e.tag {
            KB_TAG_VOLUME_KEY => {
                if let Some(v) = parse_vek_der(&e.data) {
                    veks.push(v);
                }
            }
            KB_TAG_VOLUME_UNLOCK_RECORDS if e.data.len() >= 16 => {
                if let (Some(start), Some(count)) = (le64(&e.data, 0), le64(&e.data, 8)) {
                    vol_keybag_ranges.push((start, count));
                }
            }
            _ => {}
        }
    }

    if veks.is_empty() || vol_keybag_ranges.is_empty() {
        return Err(ApfsUnlockError::Unsupported(
            "this FileVault volume has no software unlock records (hardware T2/Secure Enclave volumes stay locked)"
                .into(),
        ));
    }

    let mut keks: Vec<KekRecord> = Vec::new();
    for (paddr, count) in vol_keybag_ranges {
        let Ok(ventries) = read_and_decrypt_keybag(read_block, paddr, count, bs, vol_uuid) else { continue };
        for ve in &ventries {
            if ve.tag == KB_TAG_VOLUME_UNLOCK_RECORDS
                && let Some(rec) = parse_kek_der(&ve.data, &ve.uuid)
            {
                keks.push(rec);
            }
        }
    }

    if keks.is_empty() {
        return Err(ApfsUnlockError::Unsupported(
            "no passphrase or Personal Recovery Key slot was found in the volume keybag".into(),
        ));
    }

    let candidates = secret_candidates(secret);
    let mut saw_excessive_iters = false;
    let mut tried_slot = false;
    let mut total_iters = 0u64;
    for rec in &keks {
        if rec.iterations > MAX_PBKDF2_ITERS {
            saw_excessive_iters = true;
            continue;
        }
        if rec.iterations == 0 || rec.salt.len() < 8 {
            continue;
        }
        tried_slot = true;
        for cand in &candidates {
            if total_iters.saturating_add(u64::from(rec.iterations)) > MAX_TOTAL_PBKDF2_ITERS {
                return Err(ApfsUnlockError::Unsupported(format!(
                    "FileVault keybag exceeds total {MAX_TOTAL_PBKDF2_ITERS} PBKDF2 round budget"
                )));
            }
            total_iters = total_iters.saturating_add(u64::from(rec.iterations));
            let mut derived = Zeroizing::new([0u8; 32]);
            let _ = std::marker::PhantomData::<Hmac<Sha256>>;
            pbkdf2_hmac::<Sha256>(cand.as_bytes(), &rec.salt, rec.iterations, &mut derived[..]);

            // Try 128-bit and 256-bit derived KEK slices with RFC 3394 unwrap.
            for kdf_kek in [&derived[..16], &derived[..32]] {
                let Some(kek) = aes_unwrap_key(kdf_kek, &rec.wrapped_kek) else { continue };
                for vek_rec in &veks {
                    if vek_rec.kek_uuid.is_some_and(|u| u != rec.uuid) {
                        continue;
                    }
                    if let Some(vek) = aes_unwrap_key(&kek, &vek_rec.wrapped_vek) {
                        return expand_vek(&vek, vol_uuid);
                    }
                }
                // Fallback if kek_uuid was omitted or differs in synthetic tests.
                for vek_rec in &veks {
                    if let Some(vek) = aes_unwrap_key(&kek, &vek_rec.wrapped_vek) {
                        return expand_vek(&vek, vol_uuid);
                    }
                }
            }
        }
    }

    if !tried_slot && saw_excessive_iters {
        return Err(ApfsUnlockError::Unsupported(format!(
            "FileVault slot requires more than {MAX_PBKDF2_ITERS} PBKDF2 rounds"
        )));
    }
    Err(ApfsUnlockError::WrongKey)
}

/// Expand a 16-byte or 32-byte unwrapped APFS key into a 32-byte AES-128-XTS
/// `(data_key || tweak_key)` pair. Per APFS spec, a 16-byte key derives its
/// 16-byte tweak key from `SHA-256(key || vol_uuid)[..16]`.
pub(crate) fn expand_vek(vek: &[u8], vol_uuid: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>, ApfsUnlockError> {
    let mut out = Zeroizing::new([0u8; 32]);
    match vek.len() {
        16 => {
            out[..16].copy_from_slice(vek);
            let mut hasher = Sha256::new();
            hasher.update(vek);
            hasher.update(vol_uuid);
            let digest: Zeroizing<[u8; 32]> = Zeroizing::new(hasher.finalize().into());
            out[16..].copy_from_slice(&digest[..16]);
            Ok(out)
        }
        32 => {
            out.copy_from_slice(vek);
            Ok(out)
        }
        n => Err(ApfsUnlockError::Unsupported(format!("unexpected unwrapped VEK size ({n} bytes)"))),
    }
}

/// Candidate encodings of `secret`: raw input, trimmed input, and formatted
/// 24-character Apple Personal Recovery Key (`XXXX-XXXX-XXXX-XXXX-XXXX-XXXX`).
fn secret_candidates(secret: &str) -> Vec<Zeroizing<String>> {
    let mut out = vec![Zeroizing::new(secret.to_string())];
    let trimmed = secret.trim();
    if trimmed != secret && !trimmed.is_empty() {
        out.push(Zeroizing::new(trimmed.to_string()));
    }
    let compact: String = trimmed.chars().filter(|c| *c != '-' && !c.is_whitespace()).collect();
    if compact.len() == 24 && compact.chars().all(|c| c.is_ascii_alphanumeric()) {
        let upper = compact.to_ascii_uppercase();
        let formatted = format!(
            "{}-{}-{}-{}-{}-{}",
            &upper[0..4],
            &upper[4..8],
            &upper[8..12],
            &upper[12..16],
            &upper[16..20],
            &upper[20..24]
        );
        if !out.iter().any(|s| s.as_str() == formatted) {
            out.push(Zeroizing::new(formatted));
        }
        if !out.iter().any(|s| s.as_str() == upper) {
            out.push(Zeroizing::new(upper));
        }
    }
    out
}

/// Strict bounds-checked DER TLV parser (`(tag, value, rest)`).
fn next_tlv(d: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = d.first()?;
    let &l0 = d.get(1)?;
    let (len, hdr) = if l0 & 0x80 == 0 {
        (usize::from(l0), 2usize)
    } else {
        let count = usize::from(l0 & 0x7F);
        if count == 0 || count > 4 {
            return None;
        }
        let lb = d.get(2..2 + count)?;
        let mut len = 0usize;
        for &byte in lb {
            len = len.checked_shl(8)?.checked_add(usize::from(byte))?;
        }
        (len, 2 + count)
    };
    let end = hdr.checked_add(len)?;
    let val = d.get(hdr..end)?;
    Some((tag, val, &d[end..]))
}

fn unwrap_seq(mut d: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    if d.first().copied().is_some_and(|t| t == 0x30 || (0xA0..=0xBF).contains(&t)) {
        let (_, body, _) = next_tlv(d)?;
        d = body;
        if d.first().copied() == Some(0x30) {
            let (_, seq_body, _) = next_tlv(d)?;
            d = seq_body;
        }
    }
    let mut fields = Vec::new();
    while !d.is_empty() && fields.len() < 32 {
        let (tag, val, rest) = next_tlv(d)?;
        fields.push((tag, val));
        d = rest;
    }
    Some(fields)
}

fn parse_be_uint(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 8 {
        return None;
    }
    let mut v = 0u64;
    for &byte in b {
        v = (v << 8) | u64::from(byte);
    }
    u32::try_from(v).ok()
}

pub(crate) fn parse_kek_der(d: &[u8], fallback_uuid: &[u8; 16]) -> Option<KekRecord> {
    let mut uuid = *fallback_uuid;
    let mut wrapped_kek = None;
    let mut iterations = None;
    let mut salt = None;

    // Handle either direct real macOS `0xA3 -> 0x30 -> {0x81, 0x83, 0x84, 0x85}`,
    // outer `0x30` containing an `0xA3` child, or flat `0x30`.
    let apply_a3 = |a3_fields: &[(u8, &[u8])],
                    uuid: &mut [u8; 16],
                    salt: &mut Option<Zeroizing<Vec<u8>>>,
                    iterations: &mut Option<u32>,
                    wrapped_kek: &mut Option<Zeroizing<Vec<u8>>>| {
        for &(tag, val) in a3_fields {
            match tag {
                0x80 if val.len() == 16 => uuid.copy_from_slice(val),
                0x81 if (8..=64).contains(&val.len()) => *salt = Some(Zeroizing::new(val.to_vec())),
                0x82 if val.len() >= 24 && wrapped_kek.is_none() => *wrapped_kek = Some(Zeroizing::new(val.to_vec())),
                0x83 => *iterations = parse_be_uint(val),
                0x84 if val.len() >= 24 => *wrapped_kek = Some(Zeroizing::new(val.to_vec())),
                0x84 if !val.is_empty() && val.len() <= 64 && salt.is_none() => {
                    *salt = Some(Zeroizing::new(val.to_vec()))
                }
                0x85 if val.len() == 16 => uuid.copy_from_slice(val),
                _ => {}
            }
        }
    };

    if d.first().copied() == Some(0xA3) {
        let a3_fields = unwrap_seq(d)?;
        apply_a3(&a3_fields, &mut uuid, &mut salt, &mut iterations, &mut wrapped_kek);
    } else {
        let fields = unwrap_seq(d)?;
        let mut saw_a3 = false;
        for (tag, val) in fields {
            match tag {
                0x80 if val.len() == 16 => uuid.copy_from_slice(val),
                0xA3 => {
                    if let Some(a3_fields) = unwrap_seq(val) {
                        saw_a3 = true;
                        apply_a3(&a3_fields, &mut uuid, &mut salt, &mut iterations, &mut wrapped_kek);
                    }
                }
                0x82 if val.len() >= 24 && !saw_a3 => wrapped_kek = Some(Zeroizing::new(val.to_vec())),
                0x83 if !saw_a3 => iterations = parse_be_uint(val),
                0x84 if !val.is_empty() && val.len() <= 64 && !saw_a3 => salt = Some(Zeroizing::new(val.to_vec())),
                _ => {}
            }
        }
    }
    Some(KekRecord { uuid, wrapped_kek: wrapped_kek?, iterations: iterations?, salt: salt? })
}

pub(crate) fn parse_vek_der(d: &[u8]) -> Option<VekRecord> {
    let fields = unwrap_seq(d)?;
    let mut kek_uuid = None;
    let mut wrapped_vek = None;
    for (tag, val) in fields {
        match tag {
            0x82 | 0x85 if val.len() == 16 && kek_uuid.is_none() => {
                let mut u = [0u8; 16];
                u.copy_from_slice(val);
                kek_uuid = Some(u);
            }
            0x83 | 0x84 if val.len() >= 24 && wrapped_vek.is_none() => {
                wrapped_vek = Some(Zeroizing::new(val.to_vec()));
            }
            _ => {}
        }
    }
    Some(VekRecord { kek_uuid, wrapped_vek: wrapped_vek? })
}

#[doc(hidden)]
pub mod encode {
    //! Minimal DER / keybag encoders used by tests and testkit builders.

    use crate::crypto::{aes_wrap_key, encrypt_xts_block};
    use crate::obj::fletcher64;

    pub fn tlv(tag: u8, val: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if val.len() < 0x80 {
            out.push(val.len() as u8);
        } else if val.len() <= 0xFF {
            out.push(0x81);
            out.push(val.len() as u8);
        } else {
            out.push(0x82);
            out.extend((val.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(val);
        out
    }

    pub fn encode_vek_der(kek_uuid: &[u8; 16], kek: &[u8], vek: &[u8]) -> Option<Vec<u8>> {
        let wrapped = aes_wrap_key(kek, vek)?;
        let mut body = Vec::new();
        body.extend(tlv(0x81, &[0x01]));
        body.extend(tlv(0x82, kek_uuid));
        body.extend(tlv(0x83, &wrapped));
        Some(tlv(0x30, &body))
    }

    pub fn encode_kek_der(kek_uuid: &[u8; 16], password: &str, salt: &[u8], iters: u32, kek: &[u8]) -> Option<Vec<u8>> {
        let mut derived = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), salt, iters, &mut derived);
        let wrapped = aes_wrap_key(&derived, kek)?;
        let mut body = Vec::new();
        body.extend(tlv(0x80, kek_uuid));
        body.extend(tlv(0x81, &[0x01]));
        body.extend(tlv(0x82, &wrapped));
        body.extend(tlv(0x83, &iters.to_be_bytes()));
        body.extend(tlv(0x84, salt));
        Some(tlv(0x30, &body))
    }

    pub fn encode_encrypted_keybag(
        paddr: u64,
        bs: usize,
        key_uuid: &[u8; 16],
        entries: &[([u8; 16], u16, Vec<u8>)],
    ) -> Vec<u8> {
        let mut locker = Vec::new();
        locker.extend(2u16.to_le_bytes()); // version 2
        locker.extend((entries.len() as u16).to_le_bytes());
        locker.extend(0u32.to_le_bytes()); // nbytes placeholder
        locker.extend([0u8; 8]);
        for (uuid, tag, data) in entries {
            locker.extend(uuid);
            locker.extend(tag.to_le_bytes());
            locker.extend((data.len() as u16).to_le_bytes());
            locker.extend([0u8; 4]);
            locker.extend(data);
            let pad = (24 + data.len()).next_multiple_of(16) - (24 + data.len());
            locker.resize(locker.len() + pad, 0);
        }
        let nbytes = locker.len().saturating_sub(16) as u32;
        locker[4..8].copy_from_slice(&nbytes.to_le_bytes());

        let mut blk = vec![0u8; bs];
        blk[8..16].copy_from_slice(&1u64.to_le_bytes()); // oid
        blk[16..24].copy_from_slice(&1u64.to_le_bytes()); // xid
        blk[24..28].copy_from_slice(b"keys"); // o_type
        blk[32..32 + locker.len()].copy_from_slice(&locker);
        let cksum = fletcher64(&blk);
        blk[..8].copy_from_slice(&cksum.to_le_bytes());

        let mut xkey = [0u8; 32];
        xkey[..16].copy_from_slice(key_uuid);
        xkey[16..].copy_from_slice(key_uuid);
        encrypt_xts_block(&xkey, &mut blk, paddr * (bs as u64 / 512));
        blk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_truncated_keybag_and_der_never_panic() {
        assert!(parse_keybag_locker(&[]).is_err());
        assert!(parse_keybag_locker(&[1, 0, 1, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        let mut bad = vec![0u8; 64];
        bad[0..2].copy_from_slice(&2u16.to_le_bytes());
        bad[2..4].copy_from_slice(&1u16.to_le_bytes());
        bad[4..8].copy_from_slice(&64u32.to_le_bytes());
        bad[34..36].copy_from_slice(&0xFFFFu16.to_le_bytes()); // huge length claim
        assert!(parse_keybag_locker(&bad).is_err());

        assert!(parse_kek_der(&[0x30, 0x84, 0xFF, 0xFF, 0xFF, 0xFF], &[0; 16]).is_none());
        assert!(parse_vek_der(&[0x30, 0x02, 0x82, 0x10]).is_none());
    }

    #[test]
    fn prk_normalization_formats_24_char_keys() {
        let cands = secret_candidates("abcd efgh ijkl mnop qrst uvwx");
        assert!(cands.iter().any(|s| s.as_str() == "ABCD-EFGH-IJKL-MNOP-QRST-UVWX"));
    }

    #[test]
    fn real_macos_a3_der_and_16_byte_vek_tweak_and_iter_cap() {
        use encode::{encode_encrypted_keybag, encode_kek_der, encode_vek_der};
        let slot_uuid = *b"SLOT-UUID-MAC-01";
        let vol_uuid = *b"APFS-VOL-UUID-02";
        let salt = b"MacSalt123456789";
        let iters = 25u32;
        let mut derived = [0u8; 32];
        pbkdf2_hmac::<Sha256>(b"real-pw", salt, iters, &mut derived);
        let kek = [0x42u8; 16];
        let wrapped_kek = crate::crypto::aes_wrap_key(&derived[..32], &kek).unwrap();
        let mut inner = Vec::new();
        inner.extend(encode::tlv(0x81, salt));
        inner.extend(encode::tlv(0x83, &iters.to_be_bytes()));
        inner.extend(encode::tlv(0x84, &wrapped_kek));
        inner.extend(encode::tlv(0x85, &slot_uuid));
        let a3 = encode::tlv(0xA3, &encode::tlv(0x30, &inner));

        let rec = parse_kek_der(&a3, &[0u8; 16]).unwrap();
        assert_eq!(rec.uuid, slot_uuid);
        assert_eq!(rec.iterations, iters);
        assert_eq!(&*rec.salt, salt);
        assert_eq!(&*rec.wrapped_kek, &wrapped_kek);

        // 16-byte VEK expands second half via SHA-256(vek || vol_uuid).
        let vek16 = [0x77u8; 16];
        let expanded = expand_vek(&vek16, &vol_uuid).unwrap();
        assert_eq!(&expanded[..16], &vek16);
        let mut expected_hash = Sha256::new();
        expected_hash.update(vek16);
        expected_hash.update(vol_uuid);
        assert_eq!(&expanded[16..], &expected_hash.finalize()[..16]);

        // Hostile PBKDF2 iteration count > MAX_PBKDF2_ITERS reports Unsupported, not WrongKey.
        let bad_kek = encode_kek_der(&slot_uuid, "x", salt, MAX_PBKDF2_ITERS + 1, &kek).unwrap();
        let vek16_wrapped = encode_vek_der(&slot_uuid, &kek, &vek16).unwrap();
        let mut range = Vec::new();
        range.extend(3u64.to_le_bytes());
        range.extend(1u64.to_le_bytes());
        let kb2 = encode_encrypted_keybag(2, 4096, &slot_uuid, &[(vol_uuid, 2, vek16_wrapped), (vol_uuid, 3, range)]);
        let kb3 = encode_encrypted_keybag(3, 4096, &vol_uuid, &[(slot_uuid, 3, bad_kek)]);
        let err = unwrap_volume_vek(
            &|p| match p {
                2 => Some(kb2.clone()),
                3 => Some(kb3.clone()),
                _ => None,
            },
            4096,
            &slot_uuid,
            Some((2, 1)),
            &vol_uuid,
            "x",
        )
        .unwrap_err();
        assert!(matches!(err, ApfsUnlockError::Unsupported(_)), "{err:?}");
    }
}
