//! Encrypted volumes, read-only: BitLocker (Windows, including BitLocker
//! To Go) and LUKS1/LUKS2 (Linux).
//!
//! [`probe`] recognises an encrypted volume from its header and says what
//! it needs to be opened ([`Locked`]). [`Locked::unlock`] takes the secret
//! (a BitLocker recovery key or password, a LUKS passphrase; nothing for a
//! BitLocker volume whose protection is suspended) and gives a [`Decrypted`]
//! view: an ordinary [`foundling_block::BlockSource`] that every file
//! system reader can use, never writable.
//!
//! Secrets are only borrowed, never stored, logged or put in an error.
//! Everything derived from them (stretched keys, master keys, key
//! schedules) is wiped when dropped (`zeroize`).
//!
//! | | Supported |
//! |---|---|
//! | BitLocker (Windows 7 and later), BitLocker To Go | recovery key, password, clear key |
//! | BitLocker ciphers | AES-XTS 128/256, AES-CBC 128/256 with or without the Elephant diffuser |
//! | LUKS1, LUKS2 | passphrase; PBKDF2 (SHA-1/256/512), Argon2i/Argon2id keyslots |
//! | LUKS ciphers | `aes-xts-plain64`, `aes-xts-plain`, `aes-cbc-essiv:sha256`, `aes-cbc-plain64`, `aes-cbc-plain` |
//!
//! Not supported, said in plain words through [`Locked::unsupported`]:
//! BitLocker from Windows Vista, volumes Windows was part-way through
//! encrypting or decrypting, "encrypt on write" volumes, TPM-only and
//! startup-key (USB) protectors (the recovery key still works), LUKS2
//! integrity, unfinished re-encryption, and non-AES ciphers.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;

use foundling_block::{BlockSource, SharedSource, read_vec};
use serde::Serialize;

mod bitlocker;
mod cipher;
mod luks;
mod recovery;
mod source;
pub mod veracrypt;

pub use recovery::{RecoveryKeyError, looks_like_recovery_key, parse_recovery_key};
pub use source::Decrypted;
pub use veracrypt::{VeraCryptUnlocked, unlock_veracrypt};

/// The kind of encryption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    BitLocker,
    /// BitLocker on a FAT-formatted removable drive.
    BitLockerToGo,
    Luks1,
    Luks2,
    VeraCrypt,
    TrueCrypt,
}

impl Scheme {
    pub fn is_bitlocker(self) -> bool {
        matches!(self, Self::BitLocker | Self::BitLockerToGo)
    }
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BitLocker => "BitLocker",
            Self::BitLockerToGo => "BitLocker To Go",
            Self::Luks1 => "LUKS1",
            Self::Luks2 => "LUKS2",
            Self::VeraCrypt => "VeraCrypt",
            Self::TrueCrypt => "TrueCrypt",
        })
    }
}

/// The ways a BitLocker volume can be unlocked (for LUKS: none of these;
/// a passphrase).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Protectors {
    /// The 48-digit recovery key (recovery password).
    pub recovery_key: bool,
    pub password: bool,
    /// Protection is suspended: no secret needed.
    pub clear_key: bool,
    /// The computer's TPM chip (Foundling can't use it).
    pub tpm: bool,
    /// A key file on a USB stick (Foundling can't use it yet).
    pub startup_key: bool,
}

#[derive(Debug, Clone)]
enum Header {
    BitLocker(Box<bitlocker::Volume>),
    Luks(Box<luks::Header>),
    /// Recognised, but nothing more can be done with it.
    None,
}

/// An encrypted volume found by [`probe`]. Holds no secrets.
#[derive(Debug, Clone)]
pub struct Locked {
    pub scheme: Scheme,
    /// The volume's own length, if the header says (BitLocker).
    pub size: Option<u64>,
    /// A LUKS2 label, or BitLocker's description ("DESKTOP-1 C: 01/06/2026").
    pub label: Option<String>,
    pub protectors: Protectors,
    /// The cipher, for the log ("AES-XTS 128-bit", "aes-xts-plain64").
    pub cipher: String,
    /// Why Foundling can't decrypt it even with the right key.
    pub unsupported: Option<String>,
    /// Damage noticed while reading the header ("one copy is damaged").
    pub notes: Vec<String>,
    header: Header,
}

/// Why an unlock didn't work. The messages are written for the person
/// using the app and never contain the secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnlockError {
    #[error("That key doesn't unlock this drive. Check it and try again.")]
    WrongKey,
    /// A key is needed (nothing was given).
    #[error("This drive is locked; it needs its key.")]
    NeedsKey,
    /// What looks like a recovery key has a typo.
    #[error("{0}.")]
    RecoveryKey(RecoveryKeyError),
    /// A recovery key was given, but the drive has none.
    #[error("This BitLocker drive has no recovery key, only other ways to unlock it.")]
    NoRecoveryKey,
    /// A password was given, but the drive has none.
    #[error("This BitLocker drive has no password. It needs its 48-digit recovery key.")]
    NoPassword,
    #[error("{0}")]
    Unsupported(String),
    #[error("The drive's encryption information is damaged: {0}.")]
    Damaged(String),
    #[error("Part of the drive's encryption information can't be read.")]
    Unreadable,
}

impl UnlockError {
    /// Whether trying another key could help.
    pub fn can_retry(&self) -> bool {
        matches!(self, Self::WrongKey | Self::NeedsKey | Self::RecoveryKey(_) | Self::NoRecoveryKey | Self::NoPassword)
    }
}

/// Whether the first sector of a volume is an encryption header: cheap,
/// for searches.
pub fn looks_encrypted(sector: &[u8]) -> bool {
    bitlocker::is_header(sector) || luks::is_header(sector)
}

/// Look for an encrypted volume starting at `offset`.
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<Locked> {
    let l = probe_inner(src, offset)?;
    if let Some(why) = &l.unsupported {
        log::debug!("{} volume at {offset} can't be unlocked: {why}", l.scheme);
    }
    Some(l)
}

fn probe_inner(src: &dyn BlockSource, offset: u64) -> Option<Locked> {
    let first = read_vec(src, offset, 512.min(src.len().saturating_sub(offset)) as usize).ok()?;
    if bitlocker::is_header(&first) {
        return Some(match bitlocker::probe(src, offset)? {
            bitlocker::Probe::Ok(v) => {
                let mut notes = Vec::new();
                if !v.damaged_copies.is_empty() {
                    notes.push(format!(
                        "{} of the 3 copies of the BitLocker information {} damaged; using another",
                        v.damaged_copies.len(),
                        if v.damaged_copies.len() == 1 { "is" } else { "are" }
                    ));
                }
                Locked {
                    scheme: if v.togo { Scheme::BitLockerToGo } else { Scheme::BitLocker },
                    size: Some(v.volume_size),
                    label: v.description.clone(),
                    protectors: v.protectors(),
                    cipher: v.method_name().into(),
                    unsupported: v.unsupported(),
                    notes,
                    header: Header::BitLocker(v),
                }
            }
            bitlocker::Probe::Unsupported { togo, why } => Locked {
                scheme: if togo { Scheme::BitLockerToGo } else { Scheme::BitLocker },
                size: None,
                label: None,
                protectors: Protectors::default(),
                cipher: String::new(),
                unsupported: Some(why),
                notes: Vec::new(),
                header: Header::None,
            },
        });
    }
    if luks::is_header(&first) {
        let h = luks::probe(src, offset)?;
        return Some(Locked {
            scheme: if h.version == 1 { Scheme::Luks1 } else { Scheme::Luks2 },
            size: None,
            label: h.label.clone(),
            protectors: Protectors::default(),
            cipher: h.spec.name().into(),
            unsupported: h.unsupported.clone(),
            notes: h.notes.clone(),
            header: Header::Luks(Box::new(h)),
        });
    }
    None
}

impl Locked {
    /// No secret is needed: BitLocker's protection is suspended.
    pub fn opens_without_key(&self) -> bool {
        self.protectors.clear_key && self.unsupported.is_none()
    }

    /// Where the decrypted data starts within the encrypted volume (LUKS's
    /// payload offset; 0 for BitLocker, which decrypts in place).
    pub fn data_offset(&self) -> u64 {
        match &self.header {
            Header::Luks(h) => h.data_offset,
            _ => 0,
        }
    }

    /// Unlock the volume. `volume` is the encrypted volume, starting at its
    /// first byte (the header). `secret` is `None` to try a clear key.
    pub fn unlock(&self, volume: SharedSource, secret: Option<&str>) -> Result<Arc<Decrypted>, UnlockError> {
        if let Some(why) = &self.unsupported {
            return Err(UnlockError::Unsupported(why.clone()));
        }
        let d = match &self.header {
            Header::BitLocker(v) => bitlocker::unlock(v, volume, secret)?,
            Header::Luks(h) => h.unlock(volume, secret.ok_or(UnlockError::NeedsKey)?)?,
            Header::None => return Err(UnlockError::Unsupported("Foundling can't unlock this drive.".into())),
        };
        log::info!("unlocked {} volume: {}, {} bytes decrypted", self.scheme, d.cipher_name(), d.len());
        Ok(Arc::new(d))
    }
}

#[doc(hidden)]
pub mod testing {
    //! Building encrypted test images. Not for real use.

    /// Put `plain` (the decrypted contents) into `image`, a whole BitLocker
    /// volume `locked` was probed from, encrypted with its own keys.
    pub fn bitlocker_fill(locked: &crate::Locked, image: &mut [u8], plain: &[u8], secret: Option<&str>) -> bool {
        match &locked.header {
            crate::Header::BitLocker(v) => crate::bitlocker::fill(v, image, plain, secret).is_ok(),
            _ => false,
        }
    }

    /// Build a VeraCrypt or TrueCrypt test image holding `plain`.
    pub fn veracrypt_create(
        plain: &[u8],
        password: &str,
        pim: Option<u32>,
        truecrypt: bool,
        wipe_primary: bool,
    ) -> Vec<u8> {
        crate::veracrypt::make_test_image(plain, password, pim, truecrypt, wipe_primary)
    }
}
