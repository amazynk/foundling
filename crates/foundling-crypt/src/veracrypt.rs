//! VeraCrypt and TrueCrypt AES-256-XTS volume unlocking (read-only).
//!
//! Because VeraCrypt and TrueCrypt headers contain no plaintext magic (all 448
//! bytes after the 64-byte salt are encrypted), callers invoke
//! [`unlock_veracrypt`] explicitly (e.g. via `--veracrypt`). Primary headers
//! (`0` / hidden `65536`) and backup headers (`len - 131072` / hidden
//! `len - 65536`) are tried.
//!
//! Supports AES-256-XTS with PBKDF2-HMAC-SHA512 / PBKDF2-HMAC-SHA256 for
//! VeraCrypt and PBKDF2-HMAC-SHA512 for TrueCrypt. TrueCrypt RIPEMD-160 or
//! Whirlpool KDFs and cascaded ciphers (Serpent/Twofish/Camellia) are not yet
//! implemented; because headers have no plaintext magic, unrecognized KDFs or
//! cascaded ciphers cannot be told apart from a wrong password.

use std::sync::Arc;

use crc32fast::Hasher as Crc32;
use foundling_block::{BlockSource, SharedSource, read_vec};
use pbkdf2::pbkdf2_hmac;
use sha2::{Sha256, Sha512};
use zeroize::Zeroizing;

use crate::cipher::{Iv, SectorCipher};
use crate::source::{Decrypted, SegKind, Segment};
use crate::{Scheme, UnlockError};

const HEADER_LEN: usize = 512;
const SALT_LEN: usize = 64;
const BODY_LEN: usize = HEADER_LEN - SALT_LEN; // 448 bytes = 28 * 16 AES blocks
const BACKUP_TAIL_OFFSET: u64 = 131_072; // 128 KiB from end
const HIDDEN_HEADER_OFFSET: u64 = 65_536; // 64 KiB for hidden primary/backup headers
const DEFAULT_DATA_OFFSET: u64 = 131_072; // 256 * 512B sectors
const XTS_UNIT: u64 = 512;
const MAX_PIM: u32 = 10_000;

/// An unlocked VeraCrypt or TrueCrypt volume and its metadata.
#[derive(Debug, Clone)]
pub struct VeraCryptUnlocked {
    pub scheme: Scheme,
    pub sector_size: u32,
    pub data_offset: u64,
    pub volume_size: u64,
    pub used_backup: bool,
    pub source: Arc<Decrypted>,
}

#[derive(Debug, Clone, Copy)]
enum KdfKind {
    VeraSha512,
    VeraSha256,
    TrueSha512,
}

impl KdfKind {
    fn scheme(self) -> Scheme {
        match self {
            Self::VeraSha512 | Self::VeraSha256 => Scheme::VeraCrypt,
            Self::TrueSha512 => Scheme::TrueCrypt,
        }
    }

    fn expected_magic(self) -> &'static [u8; 4] {
        match self {
            Self::VeraSha512 | Self::VeraSha256 => b"VERA",
            Self::TrueSha512 => b"TRUE",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::VeraSha512 => "PBKDF2-HMAC-SHA512",
            Self::VeraSha256 => "PBKDF2-HMAC-SHA256",
            Self::TrueSha512 => "PBKDF2-HMAC-SHA512 (TrueCrypt)",
        }
    }

    fn derive(self, password: &[u8], salt: &[u8], iters: u32, out: &mut [u8; 64]) {
        match self {
            Self::VeraSha512 | Self::TrueSha512 => pbkdf2_hmac::<Sha512>(password, salt, iters, out),
            Self::VeraSha256 => pbkdf2_hmac::<Sha256>(password, salt, iters, out),
        }
    }
}

fn veracrypt_iterations(pim: Option<u32>) -> u32 {
    match pim {
        Some(p) if p > 0 => 15_000u32.saturating_add(p.saturating_mul(1_000)),
        _ => 500_000,
    }
}

/// Try to unlock a VeraCrypt or TrueCrypt volume (from byte `0` of `volume`).
pub fn unlock_veracrypt(
    volume: SharedSource,
    password: &str,
    pim: Option<u32>,
) -> Result<VeraCryptUnlocked, UnlockError> {
    if volume.len() < HEADER_LEN as u64 {
        return Err(UnlockError::Damaged("volume is smaller than a 512-byte header".into()));
    }
    if let Some(p) = pim
        && p > MAX_PIM
    {
        return Err(UnlockError::Unsupported(format!("VeraCrypt PIM {p} exceeds supported maximum ({MAX_PIM})")));
    }

    let mut offsets = vec![(0u64, false)];
    if volume.len() >= HIDDEN_HEADER_OFFSET * 2 {
        offsets.push((HIDDEN_HEADER_OFFSET, false));
    }
    if volume.len() >= BACKUP_TAIL_OFFSET * 2 {
        offsets.push((volume.len() - BACKUP_TAIL_OFFSET, true));
        offsets.push((volume.len() - HIDDEN_HEADER_OFFSET, true));
    }

    let vc_iters = veracrypt_iterations(pim);
    let mut kdfs = vec![(KdfKind::VeraSha512, vc_iters), (KdfKind::VeraSha256, vc_iters)];
    if pim.is_none() {
        kdfs.push((KdfKind::TrueSha512, 1_000));
    }

    let pw = password.as_bytes();
    let mut had_unreadable = false;
    let mut unsupported: Option<String> = None;

    for (hdr_off, used_backup) in offsets {
        let Ok(raw) = read_vec(&*volume, hdr_off, HEADER_LEN) else {
            had_unreadable = true;
            continue;
        };
        if raw.len() < HEADER_LEN {
            continue;
        }
        let salt = &raw[..SALT_LEN];
        let enc_body = &raw[SALT_LEN..HEADER_LEN];

        for &(kdf, iters) in &kdfs {
            let parsed = match try_decrypt_header(enc_body, salt, pw, kdf, iters, volume.len()) {
                HeaderTry::Unlocked(p) => p,
                HeaderTry::WrongKey => continue,
                HeaderTry::Unsupported(reason) => {
                    if unsupported.is_none() {
                        unsupported = Some(reason);
                    }
                    continue;
                }
            };
            let Some(vol_cipher) = SectorCipher::xts(&parsed.master_key[..], Iv::Plain64, XTS_UNIT) else {
                continue;
            };
            let segs = vec![Segment {
                range: 0..parsed.area_len,
                kind: SegKind::Crypt { phys: parsed.area_start, iv: parsed.area_start },
            }];
            let desc = format!(
                "{} ({}, AES-256-XTS{})",
                kdf.scheme(),
                kdf.label(),
                if used_backup { ", backup header" } else { "" }
            );
            let decrypted = Arc::new(Decrypted::new(volume, XTS_UNIT as u32, segs, vol_cipher, desc));
            log::info!(
                "unlocked {} volume{}: {}, {} bytes decrypted",
                kdf.scheme(),
                if used_backup { " using backup header" } else { "" },
                decrypted.cipher_name(),
                decrypted.len()
            );
            return Ok(VeraCryptUnlocked {
                scheme: kdf.scheme(),
                sector_size: parsed.sector_size,
                data_offset: parsed.area_start,
                volume_size: parsed.volume_size,
                used_backup,
                source: decrypted,
            });
        }
    }

    if let Some(reason) = unsupported {
        Err(UnlockError::Unsupported(reason))
    } else if had_unreadable {
        Err(UnlockError::Unreadable)
    } else {
        Err(UnlockError::WrongKey)
    }
}

enum HeaderTry {
    Unlocked(ParsedHeader),
    WrongKey,
    Unsupported(String),
}

struct ParsedHeader {
    sector_size: u32,
    area_start: u64,
    area_len: u64,
    volume_size: u64,
    master_key: Zeroizing<[u8; 64]>,
}

fn try_decrypt_header(
    enc_body: &[u8],
    salt: &[u8],
    password: &[u8],
    kdf: KdfKind,
    iters: u32,
    vol_len: u64,
) -> HeaderTry {
    let mut hdr_key = Zeroizing::new([0u8; 64]);
    kdf.derive(password, salt, iters, &mut hdr_key);
    let Some(hdr_cipher) = SectorCipher::xts(&hdr_key[..], Iv::Plain64, XTS_UNIT) else {
        return HeaderTry::WrongKey;
    };

    let mut plain = Zeroizing::new([0u8; BODY_LEN]);
    plain.copy_from_slice(enc_body);
    hdr_cipher.decrypt(&mut plain[..], 0);

    if &plain[0..4] != kdf.expected_magic() {
        return HeaderTry::WrongKey;
    }
    let version = u16::from_be_bytes([plain[4], plain[5]]);
    let keys_crc_stored = u32::from_be_bytes([plain[8], plain[9], plain[10], plain[11]]);
    let hdr_crc_stored = u32::from_be_bytes([plain[188], plain[189], plain[190], plain[191]]);

    if crc32(&plain[192..448]) != keys_crc_stored || crc32(&plain[0..188]) != hdr_crc_stored {
        return HeaderTry::WrongKey;
    }

    if !(4..=5).contains(&version) {
        return HeaderTry::Unsupported(format!("unsupported {} header version ({version})", kdf.scheme()));
    }
    let flags = u32::from_be_bytes([plain[60], plain[61], plain[62], plain[63]]);
    if flags & !0x3 != 0 {
        return HeaderTry::Unsupported(format!("unsupported {} header flags (0x{flags:x})", kdf.scheme()));
    }
    let raw_sector = u32::from_be_bytes([plain[64], plain[65], plain[66], plain[67]]);
    let sector_size = if raw_sector == 0 && matches!(kdf, KdfKind::TrueSha512) { 512 } else { raw_sector };
    if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
        return HeaderTry::Unsupported(format!("unsupported {} sector size ({raw_sector} bytes)", kdf.scheme()));
    }

    let volume_size =
        u64::from_be_bytes([plain[36], plain[37], plain[38], plain[39], plain[40], plain[41], plain[42], plain[43]]);
    let area_start =
        u64::from_be_bytes([plain[44], plain[45], plain[46], plain[47], plain[48], plain[49], plain[50], plain[51]]);
    let area_len =
        u64::from_be_bytes([plain[52], plain[53], plain[54], plain[55], plain[56], plain[57], plain[58], plain[59]]);
    if area_start < HEADER_LEN as u64
        || area_len == 0
        || !area_start.is_multiple_of(XTS_UNIT)
        || !area_len.is_multiple_of(XTS_UNIT)
        || (volume_size > 0 && volume_size < XTS_UNIT)
        || area_start.checked_add(area_len).is_none_or(|e| e > vol_len)
    {
        return HeaderTry::Unsupported(format!("{} volume layout extends outside the image or drive", kdf.scheme()));
    }
    let effective_len = if volume_size > 0 { area_len.min(volume_size) } else { area_len };
    let mut master_key = Zeroizing::new([0u8; 64]);
    master_key.copy_from_slice(&plain[192..256]);
    HeaderTry::Unlocked(ParsedHeader { sector_size, area_start, area_len: effective_len, volume_size, master_key })
}

fn crc32(data: &[u8]) -> u32 {
    let mut h = Crc32::new();
    h.update(data);
    h.finalize()
}

/// Build an AES-256-XTS VeraCrypt or TrueCrypt test image around `plain`. Not for real use.
#[doc(hidden)]
pub fn make_test_image(plain: &[u8], password: &str, pim: Option<u32>, truecrypt: bool, wipe_primary: bool) -> Vec<u8> {
    let area_len = (plain.len() as u64).next_multiple_of(XTS_UNIT);
    let total_len = DEFAULT_DATA_OFFSET + area_len + BACKUP_TAIL_OFFSET;
    let mut img = vec![0x3Cu8; total_len as usize];

    let mut master_key = [0u8; 64];
    for (i, b) in master_key.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(17).wrapping_add(5);
    }

    // Encrypt payload sectors using XTS 512B tweak `area_start / 512 + sector`.
    let Some(vol_cipher) = SectorCipher::xts(&master_key, Iv::Plain64, XTS_UNIT) else {
        return Vec::new();
    };
    let mut data = plain.to_vec();
    data.resize(area_len as usize, 0);
    for (k, sec) in data.as_chunks_mut::<{ XTS_UNIT as usize }>().0.iter_mut().enumerate() {
        vol_cipher.encrypt(sec, DEFAULT_DATA_OFFSET + (k as u64) * XTS_UNIT);
    }
    img[DEFAULT_DATA_OFFSET as usize..DEFAULT_DATA_OFFSET as usize + data.len()].copy_from_slice(&data);

    let (kdf, iters, magic) = if truecrypt {
        (KdfKind::TrueSha512, 1_000, *b"TRUE")
    } else {
        (KdfKind::VeraSha512, veracrypt_iterations(pim), *b"VERA")
    };

    let mut body = [0u8; BODY_LEN];
    body[0..4].copy_from_slice(&magic);
    body[4..6].copy_from_slice(&5u16.to_be_bytes());
    body[6..8].copy_from_slice(&0x010bu16.to_be_bytes());
    body[36..44].copy_from_slice(&area_len.to_be_bytes());
    body[44..52].copy_from_slice(&DEFAULT_DATA_OFFSET.to_be_bytes());
    body[52..60].copy_from_slice(&area_len.to_be_bytes());
    body[64..68].copy_from_slice(&512u32.to_be_bytes());
    body[192..256].copy_from_slice(&master_key);
    let keys_crc = crc32(&body[192..448]);
    body[8..12].copy_from_slice(&keys_crc.to_be_bytes());
    let hdr_crc = crc32(&body[0..188]);
    body[188..192].copy_from_slice(&hdr_crc.to_be_bytes());

    let salt = [0xA7u8; SALT_LEN];
    let mut hdr_key = [0u8; 64];
    kdf.derive(password.as_bytes(), &salt, iters, &mut hdr_key);
    let Some(hdr_cipher) = SectorCipher::xts(&hdr_key, Iv::Plain64, XTS_UNIT) else {
        return Vec::new();
    };
    let mut enc = body;
    hdr_cipher.encrypt(&mut enc, 0);

    let backup_off = (total_len - BACKUP_TAIL_OFFSET) as usize;
    img[backup_off..backup_off + SALT_LEN].copy_from_slice(&salt);
    img[backup_off + SALT_LEN..backup_off + HEADER_LEN].copy_from_slice(&enc);

    if !wipe_primary {
        img[..SALT_LEN].copy_from_slice(&salt);
        img[SALT_LEN..HEADER_LEN].copy_from_slice(&enc);
    }

    img
}

#[cfg(test)]
mod tests {
    use foundling_block::{MemSource, read_vec};

    use super::*;

    #[test]
    fn veracrypt_custom_pim_and_wrong_key() {
        let mut payload = vec![0u8; 4096];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31);
        }
        let raw = make_test_image(&payload, "correct-horse", Some(1), false, false);
        let src: SharedSource = Arc::new(MemSource::new(raw));

        assert!(matches!(unlock_veracrypt(src.clone(), "wrong-pass", Some(1)), Err(UnlockError::WrongKey)));

        let unlocked = unlock_veracrypt(src, "correct-horse", Some(1)).unwrap();
        assert_eq!(unlocked.scheme, Scheme::VeraCrypt);
        assert!(!unlocked.used_backup);
        let got = read_vec(&*unlocked.source, 0, payload.len()).unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn veracrypt_falls_back_to_backup_header_and_truecrypt_works() {
        let payload = b"secret backup sector data".repeat(64);
        let raw_backup = make_test_image(&payload, "backup-pw", Some(1), false, true);
        let u = unlock_veracrypt(Arc::new(MemSource::new(raw_backup)), "backup-pw", Some(1)).unwrap();
        assert!(u.used_backup);
        assert_eq!(read_vec(&*u.source, 0, payload.len()).unwrap(), payload);

        let raw_tc = make_test_image(&payload, "tc-pass", None, true, false);
        let tc = unlock_veracrypt(Arc::new(MemSource::new(raw_tc)), "tc-pass", None).unwrap();
        assert_eq!(tc.scheme, Scheme::TrueCrypt);
        assert_eq!(read_vec(&*tc.source, 0, payload.len()).unwrap(), payload);
    }

    #[test]
    fn pim_cap_and_unsupported_sector_or_flags_report_unsupported() {
        let payload = vec![0x5Au8; 4096];
        let src: SharedSource = Arc::new(MemSource::new(make_test_image(&payload, "pw", Some(1), false, false)));
        assert!(matches!(unlock_veracrypt(src, "pw", Some(MAX_PIM + 1)), Err(UnlockError::Unsupported(_))));

        // Craft a header with valid VERA magic + CRCs, but unsupported flags (0x80)
        // so it reports Unsupported instead of WrongKey.
        let mut raw = make_test_image(&payload, "pw", Some(1), false, false);
        let salt = raw[..SALT_LEN].to_vec();
        let mut hdr_key = [0u8; 64];
        KdfKind::VeraSha512.derive(b"pw", &salt, veracrypt_iterations(Some(1)), &mut hdr_key);
        let hdr_cipher = SectorCipher::xts(&hdr_key, Iv::Plain64, XTS_UNIT).unwrap();
        let mut plain = [0u8; BODY_LEN];
        plain.copy_from_slice(&raw[SALT_LEN..HEADER_LEN]);
        hdr_cipher.decrypt(&mut plain, 0);
        plain[60..64].copy_from_slice(&0x80u32.to_be_bytes());
        let hcrc = crc32(&plain[0..188]);
        plain[188..192].copy_from_slice(&hcrc.to_be_bytes());
        hdr_cipher.encrypt(&mut plain, 0);
        raw[SALT_LEN..HEADER_LEN].copy_from_slice(&plain);
        let bak = raw.len() - BACKUP_TAIL_OFFSET as usize;
        raw[bak..bak + HEADER_LEN].fill(0);
        let bad_src: SharedSource = Arc::new(MemSource::new(raw));
        assert!(matches!(unlock_veracrypt(bad_src, "pw", Some(1)), Err(UnlockError::Unsupported(_))));
    }
}
