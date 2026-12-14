//! Saved scan manifests (`--save-scan` / `--from-scan`) and resumable
//! carving checkpoints (`--checkpoint` / `--resume`), checked against a fast
//! fingerprint of the source so a manifest or checkpoint is never applied to
//! the wrong drive or image.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use foundling_block::{BlockSource, SharedSource, read_tolerant};
use foundling_core::{Entry, EntryId, EntryKind, Listing, NewEntry, Origin};
use foundling_engine::VolumeCandidate;
use serde::{Deserialize, Serialize};

const TOP_CARVED_FOLDER: &str = "Found by content";

const MANIFEST_VERSION: u32 = 1;
const CHECKPOINT_VERSION: u32 = 1;
const FINGERPRINT_SAMPLE: usize = 64 * 1024;

/// Compact source identity: total byte length plus a fast hash of head,
/// middle, and tail samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFingerprint {
    pub len: u64,
    pub hash: u64,
}

/// Compute a fast fingerprint over up to 64 KiB each at start, middle, and end.
pub fn fingerprint(src: &dyn BlockSource) -> SourceFingerprint {
    let len = src.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&mut h, &len.to_le_bytes());

    let mut offsets = Vec::new();
    if len > 0 {
        offsets.push(0);
        if len > FINGERPRINT_SAMPLE as u64 {
            offsets.push(len / 2);
            offsets.push(len - FINGERPRINT_SAMPLE as u64);
        }
    }
    let mut buf = vec![0u8; FINGERPRINT_SAMPLE];
    for off in offsets {
        let want = FINGERPRINT_SAMPLE.min((len - off) as usize);
        let chunk = &mut buf[..want];
        let rep = read_tolerant(src, off, chunk);
        mix(&mut h, &rep.missing_bytes().to_le_bytes());
        mix(&mut h, chunk);
    }
    SourceFingerprint { len, hash: h }
}

/// Fingerprint all targets of a session; identical to [`fingerprint`] when
/// there is only one target, and mixes length + hash of every target for multi-target sets.
pub fn fingerprint_targets(targets: &[(Option<String>, SharedSource)]) -> SourceFingerprint {
    if targets.len() == 1 {
        return fingerprint(&*targets[0].1);
    }
    let mut total_len = 0u64;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&mut h, &(targets.len() as u64).to_le_bytes());
    for (_, src) in targets {
        let fp = fingerprint(&**src);
        total_len = total_len.saturating_add(fp.len);
        mix(&mut h, &fp.len.to_le_bytes());
        mix(&mut h, &fp.hash.to_le_bytes());
    }
    SourceFingerprint { len: total_len, hash: h }
}

/// How an encrypted section in a [`ScanManifest`] must be unlocked on `--from-scan`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionEncryption {
    #[default]
    None,
    Locked,
    VeraCrypt,
    ApfsFileVault,
}

/// One scanned volume (or raw source) stored inside a [`ScanManifest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSection {
    pub number: usize,
    pub title: String,
    pub volume_offset: u64,
    pub volume_len: u64,
    pub encrypted: bool,
    #[serde(default)]
    pub encryption: SectionEncryption,
    #[serde(default)]
    pub target_index: usize,
    #[serde(default)]
    pub deep_discovered: bool,
    pub volume: Option<VolumeCandidate>,
    pub listing: Listing,
}

/// Complete serializable output of a `scan` run for later `recover --from-scan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanManifest {
    pub version: u32,
    pub source_fingerprint: SourceFingerprint,
    pub source: String,
    pub sections: Vec<ManifestSection>,
}

impl ScanManifest {
    pub fn new(source: &Path, fp: SourceFingerprint, sections: Vec<ManifestSection>) -> Self {
        Self { version: MANIFEST_VERSION, source_fingerprint: fp, source: source.display().to_string(), sections }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_json_atomic(path, self).with_context(|| format!("writing scan manifest {}", path.display()))
    }

    pub fn load_verified(path: &Path, actual: SourceFingerprint) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading scan manifest {}", path.display()))?;
        let manifest: Self =
            serde_json::from_str(&raw).with_context(|| format!("parsing scan manifest {}", path.display()))?;
        if manifest.version != MANIFEST_VERSION {
            bail!("unsupported scan manifest version {} in {}", manifest.version, path.display());
        }
        if manifest.source_fingerprint != actual {
            bail!(
                "scan manifest {} was made for a different source ({} bytes vs current {} bytes)",
                path.display(),
                manifest.source_fingerprint.len,
                actual.len
            );
        }
        Ok(manifest)
    }
}

/// A carved entry saved inside a checkpoint along with its category folder name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedCarvedEntry {
    pub folder: Option<String>,
    pub entry: Entry,
}

/// Saved carving progress for one section/volume (`--checkpoint` / `--resume`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AreaCheckpoint {
    pub section_number: usize,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub carved: Vec<SavedCarvedEntry>,
}

/// Resumable carving state across all volumes of a scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanCheckpoint {
    pub version: u32,
    pub source_fingerprint: SourceFingerprint,
    pub areas: Vec<AreaCheckpoint>,
}

impl ScanCheckpoint {
    pub fn new(fp: SourceFingerprint) -> Self {
        Self { version: CHECKPOINT_VERSION, source_fingerprint: fp, areas: Vec::new() }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_json_atomic(path, self).with_context(|| format!("writing checkpoint {}", path.display()))
    }

    pub fn load_verified(path: &Path, actual: SourceFingerprint) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading checkpoint {}", path.display()))?;
        let ckpt: Self =
            serde_json::from_str(&raw).with_context(|| format!("parsing checkpoint {}", path.display()))?;
        if ckpt.version != CHECKPOINT_VERSION {
            bail!("unsupported checkpoint version {} in {}", ckpt.version, path.display());
        }
        if ckpt.source_fingerprint != actual {
            bail!(
                "checkpoint {} belongs to a different source ({} bytes vs current {} bytes)",
                path.display(),
                ckpt.source_fingerprint.len,
                actual.len
            );
        }
        Ok(ckpt)
    }

    pub fn area(&self, section_number: usize) -> Option<&AreaCheckpoint> {
        self.areas.iter().find(|a| a.section_number == section_number)
    }

    pub fn upsert_area(&mut self, area: AreaCheckpoint) {
        if let Some(slot) = self.areas.iter_mut().find(|a| a.section_number == area.section_number) {
            *slot = area;
        } else {
            self.areas.push(area);
        }
    }
}

fn ensure_carved_folder(listing: &mut Listing, category: &str) -> EntryId {
    let top = listing
        .entries
        .iter()
        .find(|e| e.origin == Origin::Synthetic && e.parent.is_none() && e.name == TOP_CARVED_FOLDER)
        .map(|e| e.id)
        .unwrap_or_else(|| listing.push(NewEntry::synthetic_dir(None, TOP_CARVED_FOLDER)));
    listing
        .entries
        .iter()
        .find(|e| e.origin == Origin::Synthetic && e.parent == Some(top) && e.name == category)
        .map(|e| e.id)
        .unwrap_or_else(|| listing.push(NewEntry::synthetic_dir(Some(top), category)))
}

/// Re-insert carved entries from a checkpoint into `listing`, recreating
/// `"Found by content/<category>"` folder headers and skipping duplicates by
/// `record_offset`.
pub fn restore_carved_entries(listing: &mut Listing, saved: &[SavedCarvedEntry]) -> HashSet<u64> {
    let mut seen_offsets = HashSet::new();
    let mut folders: Vec<(String, EntryId)> = Vec::new();
    for item in saved {
        if let Some(off) = item.entry.record_offset
            && !seen_offsets.insert(off)
        {
            continue;
        }
        let parent = item.folder.as_deref().map(|name| {
            if let Some((_, id)) = folders.iter().find(|(n, _)| n == name) {
                *id
            } else {
                let id = ensure_carved_folder(listing, name);
                folders.push((name.to_string(), id));
                id
            }
        });
        let mut saved = item.entry.clone();
        saved.refine_recoverability();
        listing.push(NewEntry {
            parent,
            name: saved.name,
            kind: EntryKind::File,
            origin: item.entry.origin,
            size: item.entry.size,
            extents: saved.extents,
            created: item.entry.created,
            modified: item.entry.modified,
            accessed: item.entry.accessed,
            recoverability: saved.recoverability,
            evidence: saved.evidence,
            record_offset: item.entry.record_offset,
        });
    }
    seen_offsets
}

/// Snapshot all `Origin::Carved` entries currently in `listing`.
pub fn collect_carved_entries(listing: &Listing) -> Vec<SavedCarvedEntry> {
    listing
        .entries
        .iter()
        .filter(|e| e.origin == Origin::Carved)
        .map(|e| SavedCarvedEntry {
            folder: e.parent.and_then(|pid| listing.get(pid)).map(|p| p.name.clone()),
            entry: e.clone(),
        })
        .collect()
}

fn atomic_tmp_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".tmp");
    PathBuf::from(os)
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(m) = std::fs::symlink_metadata(path)
        && m.file_type().is_symlink()
    {
        bail!("refusing to follow symlink at {}", path.display());
    }
    let tmp = atomic_tmp_path(path);
    match std::fs::symlink_metadata(&tmp) {
        Ok(m) if m.file_type().is_symlink() => bail!("refusing to follow symlink at {}", tmp.display()),
        Ok(_) => std::fs::remove_file(&tmp)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;
    use foundling_core::Recoverability;
    use foundling_core::{Evidence, Extent};
    use tempfile::tempdir;

    #[test]
    fn manifest_round_trip_and_mismatch_check() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("scan.json");
        let src1 = MemSource::new(vec![1u8; 256 * 1024]);
        let mut src2_bytes = vec![1u8; 256 * 1024];
        src2_bytes[100] = 9;
        let src2 = MemSource::new(src2_bytes);

        let mut listing = Listing::default();
        let dir_id = listing.push(NewEntry::synthetic_dir(None, "Photos"));
        listing.push(NewEntry {
            parent: Some(dir_id),
            name: "photo.jpg".into(),
            kind: EntryKind::File,
            origin: Origin::Carved,
            size: 1024,
            extents: vec![Extent { offset: 4096, len: 1024 }],
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence: vec![Evidence::CarvedAs { format: "jpeg".into() }],
            record_offset: Some(4096),
        });

        let fp1 = fingerprint(&src1);
        let manifest = ScanManifest::new(
            Path::new("card.img"),
            fp1,
            vec![ManifestSection {
                number: 1,
                title: "Whole device".into(),
                volume_offset: 0,
                volume_len: src1.len(),
                encrypted: false,
                encryption: SectionEncryption::None,
                target_index: 0,
                deep_discovered: false,
                volume: None,
                listing,
            }],
        );
        manifest.save(&path).unwrap();

        let loaded = ScanManifest::load_verified(&path, fp1).unwrap();
        assert_eq!(loaded.sections.len(), 1);
        assert_eq!(loaded.sections[0].listing.entries.len(), 2);

        let fp2 = fingerprint(&src2);
        assert!(ScanManifest::load_verified(&path, fp2).is_err());
    }

    #[test]
    fn checkpoint_round_trip_and_dedup() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ckpt.json");
        let src = MemSource::new(vec![7u8; 128 * 1024]);
        let fp = fingerprint(&src);

        let mut listing = Listing::default();
        let dir_id = listing.push(NewEntry::synthetic_dir(None, "Photos"));
        listing.push(NewEntry {
            parent: Some(dir_id),
            name: "one.jpg".into(),
            kind: EntryKind::File,
            origin: Origin::Carved,
            size: 512,
            extents: vec![Extent { offset: 512, len: 512 }],
            created: None,
            modified: None,
            accessed: None,
            recoverability: Recoverability::Full,
            evidence: vec![],
            record_offset: Some(512),
        });

        let mut ckpt = ScanCheckpoint::new(fp);
        ckpt.upsert_area(AreaCheckpoint {
            section_number: 1,
            done_bytes: 8192,
            total_bytes: 128 * 1024,
            carved: collect_carved_entries(&listing),
        });
        ckpt.save(&path).unwrap();

        let loaded = ScanCheckpoint::load_verified(&path, fp).unwrap();
        let mut restored = Listing::default();
        let seen = restore_carved_entries(&mut restored, &loaded.area(1).unwrap().carved);
        assert!(seen.contains(&512));
        let file = restored.entries.iter().find(|e| !e.is_dir()).unwrap();
        assert_eq!(restored.path(file.id).join("/"), "Found by content/Photos/one.jpg");
        assert_eq!(
            restored.entries.iter().filter(|e| e.origin == Origin::Synthetic && e.name == "Found by content").count(),
            1
        );
    }

    #[test]
    fn write_json_atomic_avoids_tmp_collision_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("scan.json");
        let ckpt_path = dir.path().join("scan.ckpt");
        assert_ne!(atomic_tmp_path(&json_path), atomic_tmp_path(&ckpt_path));

        #[cfg(unix)]
        {
            let victim = dir.path().join("victim.txt");
            std::fs::write(&victim, b"untouched").unwrap();
            std::os::unix::fs::symlink(&victim, atomic_tmp_path(&json_path)).unwrap();
            assert!(write_json_atomic(&json_path, &serde_json::json!({"ok": 1})).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        }
    }
}
