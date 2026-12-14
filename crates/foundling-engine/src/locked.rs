//! Encrypted volumes (BitLocker, LUKS) found during discovery.
//!
//! An encrypted volume is found like any other (partition table, offset 0,
//! or a search hit on its header) but listed apart, as a [`LockedVolume`]:
//! without its key its contents are noise, which no file system reader and
//! no search by content can use. [`unlock`] takes the key, and the volumes
//! inside the decrypted view open through [`open_unlocked`] like any other.
//! The secret is only borrowed and never logged (see `foundling-crypt`).

use std::ops::Range;
use std::sync::Arc;

use foundling_api::Message;
use foundling_block::{BlockSource, SharedSource, Slice};
use foundling_crypt::{Locked, Protectors, Scheme, UnlockError};
use serde::Serialize;

use crate::{DiscoverOptions, FoundBy, OpenError, OpenedVolume, VolumeCandidate, discover, open};

/// An encrypted volume: found, but locked until its key is given.
#[derive(Debug, Clone, Serialize)]
pub struct LockedVolume {
    pub offset: u64,
    pub len: u64,
    pub scheme: Scheme,
    pub found_by: FoundBy,
    /// BitLocker's description or a LUKS2 label.
    pub label: Option<String>,
    pub protectors: Protectors,
    /// The cipher, for the log.
    pub cipher: String,
    /// What this is and what it needs, in plain words.
    pub reason: Message,
    /// Why Foundling can't open it even with the key, if so.
    pub unsupported: Option<String>,
    pub notes: Vec<String>,
    #[serde(skip)]
    data_offset: u64,
    #[serde(skip)]
    header: Option<Locked>,
}

impl LockedVolume {
    /// No key needed (BitLocker with its protection suspended).
    pub fn opens_without_key(&self) -> bool {
        self.header.as_ref().is_some_and(Locked::opens_without_key)
    }

    /// Asks for a BitLocker recovery key / password, rather than a passphrase.
    pub fn is_bitlocker(&self) -> bool {
        self.scheme.is_bitlocker()
    }
}

/// What everyone is told about an encrypted volume.
fn reason(l: &Locked) -> Message {
    if l.unsupported.is_some() {
        // The details (which feature, which version) are in the log.
        return Message::LockedUnsupported { scheme: l.scheme.to_string() };
    }
    match l.scheme {
        Scheme::BitLocker | Scheme::BitLockerToGo if l.opens_without_key() => Message::LockedBitLockerPaused,
        Scheme::BitLocker | Scheme::BitLockerToGo => {
            Message::LockedBitLocker { recovery_key: l.protectors.recovery_key, password: l.protectors.password }
        }
        Scheme::Luks1 | Scheme::Luks2 => Message::LockedLuks,
        Scheme::VeraCrypt | Scheme::TrueCrypt => Message::LockedVeraCrypt,
    }
}

/// An encrypted volume starting at `offset`, if there is one.
pub(crate) fn probe(src: &SharedSource, offset: u64, found_by: FoundBy) -> Option<LockedVolume> {
    let l = foundling_crypt::probe(&**src, offset)?;
    let avail = src.len().saturating_sub(offset);
    Some(LockedVolume {
        offset,
        len: l.size.filter(|&s| s > 0).unwrap_or(avail).min(avail),
        scheme: l.scheme,
        found_by,
        label: l.label.clone(),
        protectors: l.protectors,
        cipher: l.cipher.clone(),
        reason: reason(&l),
        unsupported: l.unsupported.clone(),
        notes: l.notes.clone(),
        data_offset: l.data_offset(),
        header: Some(l),
    })
}

/// Partitions bound their volumes; otherwise a volume without a known size
/// ends where the next volume starts.
pub(crate) fn fix_lengths(locked: &mut [LockedVolume], starts: &[u64], partitions: &[(u64, u64)], end: u64) {
    for v in locked {
        if let Some(&(_, len)) = partitions.iter().find(|(o, _)| *o == v.offset) {
            v.len = len.min(end.saturating_sub(v.offset));
        } else if v.scheme.is_bitlocker() {
            continue;
        } else if let Some(&next) = starts.iter().filter(|&&s| s > v.offset).min() {
            v.len = v.len.min(next - v.offset);
        }
    }
}

/// `ranges` with the locked volumes taken out: their contents are noise.
pub(crate) fn without(ranges: Vec<Range<u64>>, locked: &[LockedVolume]) -> Vec<Range<u64>> {
    let mut out = ranges;
    for l in locked {
        let (a, b) = (l.offset, l.offset.saturating_add(l.len));
        out = out
            .into_iter()
            .flat_map(|r| {
                if r.end <= a || r.start >= b {
                    vec![r]
                } else {
                    [r.start..a.max(r.start), (b.next_multiple_of(512)).min(r.end)..r.end]
                        .into_iter()
                        .filter(|x| !x.is_empty())
                        .collect()
                }
            })
            .collect();
    }
    out
}

/// A locked volume, unlocked: the decrypted view and the volumes in it
/// (with offsets in the decrypted view).
#[derive(Debug, Clone)]
pub struct UnlockedVolume {
    pub locked: LockedVolume,
    pub source: SharedSource,
    pub volumes: Vec<VolumeCandidate>,
}

/// Unlock with `secret` (`None` for a volume that needs no key), then
/// look for file systems inside.
pub fn unlock(src: &SharedSource, v: &LockedVolume, secret: Option<&str>) -> Result<UnlockedVolume, UnlockError> {
    let Some(header) = &v.header else {
        return Err(UnlockError::Unsupported("Foundling can't unlock this volume.".into()));
    };
    let slice: SharedSource = Arc::new(Slice::new(src.clone(), v.offset, v.len));
    let decrypted = header.unlock(slice, secret)?;
    let source: SharedSource = decrypted;
    let inner = discover(&source, DiscoverOptions { deep: false });
    log::info!(
        "unlocked the {} volume at {}: {} bytes; {} volumes inside: {:?}",
        v.scheme,
        v.offset,
        source.len(),
        inner.volumes.len(),
        inner.volumes.iter().map(|c| (c.fs, c.offset, c.len)).collect::<Vec<_>>()
    );
    Ok(UnlockedVolume { locked: v.clone(), source, volumes: inner.volumes })
}

/// Explicitly attempt VeraCrypt / TrueCrypt AES-256-XTS decryption at `offset..offset+len`.
pub fn unlock_veracrypt_volume(
    src: &SharedSource,
    offset: u64,
    len: u64,
    found_by: FoundBy,
    password: &str,
    pim: Option<u32>,
) -> Result<UnlockedVolume, UnlockError> {
    let slice: SharedSource = Arc::new(Slice::new(src.clone(), offset, len));
    let vc = foundling_crypt::unlock_veracrypt(slice, password, pim)?;
    let source: SharedSource = vc.source;
    let inner = discover(&source, DiscoverOptions { deep: false });
    let mut notes = Vec::new();
    if vc.used_backup {
        notes.push("primary header unreadable or missing; used the backup header".into());
    }
    let locked = LockedVolume {
        offset,
        len: vc.volume_size.max(len.min(source.len())),
        scheme: vc.scheme,
        found_by,
        label: None,
        protectors: Protectors::default(),
        cipher: format!("AES-256-XTS ({}-byte sectors)", vc.sector_size),
        reason: Message::LockedVeraCrypt,
        unsupported: None,
        notes,
        data_offset: vc.data_offset,
        header: None,
    };
    Ok(UnlockedVolume { locked, source, volumes: inner.volumes })
}

/// Open a volume found inside an unlocked one. Its candidate's offset is
/// moved to where it lies on the drive (roughly, for BitLocker, which
/// keeps its first sectors elsewhere), so logs and unreadable-area checks
/// line up; its file system reads the decrypted view.
pub fn open_unlocked(u: &UnlockedVolume, c: &VolumeCandidate) -> Result<OpenedVolume, OpenError> {
    let mut v = open(&u.source, c)?;
    let base_off = u.locked.header.as_ref().map_or(u.locked.data_offset, Locked::data_offset);
    v.candidate.offset = u.locked.offset.saturating_add(base_off).saturating_add(c.offset);
    v.candidate.notes.push(format!("inside an encrypted {} volume, unlocked", u.locked.scheme));
    Ok(v)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::io::Read;

    use foundling_block::MemSource;

    use super::*;
    use crate::FsKind;

    /// cryptsetup's `bitlk-togo-aes-xts-128` (a USB stick Windows encrypted)
    /// rebuilt from its non-zero runs.
    fn togo() -> Vec<u8> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../foundling-crypt/tests/data/bitlk/bitlk-togo-aes-xts-128.sparse.gz"
        );
        let mut gz = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_end(&mut gz).unwrap();
        let mut img = vec![0u8; u64::from_le_bytes(gz[8..16].try_into().unwrap()) as usize];
        let mut p = 16;
        while p < gz.len() {
            let off = u64::from_le_bytes(gz[p..p + 8].try_into().unwrap()) as usize;
            let n = u32::from_le_bytes(gz[p + 8..p + 12].try_into().unwrap()) as usize;
            img[off..off + n].copy_from_slice(&gz[p + 12..p + 12 + n]);
            p += 12 + n;
        }
        img
    }

    #[test]
    fn bitlocker_to_go_is_found_locked_not_as_fat_and_unlocks_to_fat() {
        let src: SharedSource = Arc::new(MemSource::new(togo()));
        let d = discover(&src, DiscoverOptions { deep: false });
        assert!(d.volumes.is_empty(), "{:?}", d.volumes);
        assert_eq!(d.locked.len(), 1);
        let l = &d.locked[0];
        assert_eq!((l.scheme, l.offset, l.found_by.clone()), (Scheme::BitLockerToGo, 0, FoundBy::WholeDevice));
        let reason = l.reason.to_string();
        assert!(reason.contains("BitLocker") && reason.contains("noise"), "{reason}");
        assert!(l.protectors.recovery_key && l.protectors.password);
        assert_eq!(unlock(&src, l, Some("wrong")).unwrap_err(), UnlockError::WrongKey);
        let u = unlock(&src, l, Some("anaconda")).unwrap();
        assert_eq!(u.volumes.len(), 1);
        assert!(matches!(u.volumes[0].fs, FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32), "{:?}", u.volumes[0].fs);
        let v = open_unlocked(&u, &u.volumes[0]).unwrap();
        assert!(v.candidate.notes.iter().any(|n| n.contains("BitLocker To Go")));
    }

    #[test]
    fn locked_ranges_are_left_out_of_searches() {
        let l = probe(&(Arc::new(MemSource::new(togo())) as SharedSource), 0, FoundBy::WholeDevice).unwrap();
        let mut l2 = l.clone();
        l2.offset = 1 << 20;
        l2.len = 4 << 20;
        assert_eq!(without(vec![0..(8 << 20)], &[l2]), vec![0..(1 << 20), (5 << 20)..(8 << 20)]);
    }
}
