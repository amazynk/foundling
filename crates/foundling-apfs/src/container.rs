//! The container: superblock, checkpoints, object maps, space manager and
//! volume superblocks (Apple File System Reference, "Container",
//! "Object Maps", "Space Manager", "Volumes", "Snapshot Metadata").

use std::collections::{BTreeMap, HashMap};
use std::ops::{ControlFlow, Range};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use foundling_block::diag::{Reason, Rejection};
use foundling_block::{BlockSource, SharedSource, read_tolerant};
use zeroize::Zeroizing;

use crate::btree::Walker;
use crate::crypto::{ApfsViewSource, decrypt_xts_block, wrap_source};
use crate::keybag::ApfsUnlockError;
use crate::obj::{OBJ_PHYSICAL, ObjHeader, checksum_ok, ty};
use crate::records::{jty, key_header};
use crate::{le16, le32, le64, utf8_name};

/// Why a container couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("no APFS container superblock (NXSB) with a valid checksum")]
    NoSuperblock,
    #[error("no checkpoint of this APFS container could be read (its object map is damaged)")]
    NoCheckpoint,
}

impl OpenError {
    /// Why, for the log.
    pub fn rejection(&self) -> Rejection {
        match self {
            Self::NoSuperblock => Rejection::new(Reason::BadChecksum, "no container superblock copy checks out"),
            Self::NoCheckpoint => Rejection::new(Reason::Inconsistent, "no checkpoint's object map can be read"),
        }
    }
}

const NX_MAGIC: &[u8; 4] = b"NXSB";
const APSB_MAGIC: &[u8; 4] = b"APSB";
const NX_MAX_FILE_SYSTEMS: usize = 100;
const MIN_BLOCK: u32 = 4096;
const MAX_BLOCK: u32 = 65536;
/// Checkpoint areas larger than this are damage.
const MAX_XP_BLOCKS: u32 = 1 << 16;

const OMAP_VAL_DELETED: u32 = 0x1;
const OMAP_VAL_ENCRYPTED: u32 = 0x4;

const APFS_FS_UNENCRYPTED: u64 = 0x1;
pub(crate) const APFS_FS_ONEKEY: u64 = 0x8;

/// What a quick look at a container superblock says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeInfo {
    /// Bytes the container claims (block size × block count).
    pub size_bytes: u64,
    pub block_size: u32,
    pub volume_names: Vec<String>,
    /// Damage and limits, in plain words.
    pub notes: Vec<String>,
}

/// Whether an APFS container starts at `offset` of `src`: the `NXSB` magic
/// at byte 32 and a container superblock (block 0, or the newest copy in
/// its checkpoint area) whose checksum is right.
pub fn probe(src: &dyn BlockSource, offset: u64) -> Option<ProbeInfo> {
    probe_detailed(src, offset).ok()
}

/// [`probe`], saying why not.
pub fn probe_detailed(src: &dyn BlockSource, offset: u64) -> Result<ProbeInfo, Rejection> {
    let mut head = [0u8; 64];
    src.read_at(offset, &mut head).map_err(|e| Rejection::from(&e))?;
    if &head[32..36] != NX_MAGIC {
        return Err(Rejection::new(Reason::BadMagic, "no NXSB"));
    }
    let bs = le32(&head, 36).unwrap_or(0);
    if !(MIN_BLOCK..=MAX_BLOCK).contains(&bs) || !bs.is_power_of_two() {
        return Err(Rejection::new(Reason::BadField, "block size"));
    }
    let len = src.len().saturating_sub(offset);
    let c = ApfsContainer::open_with(&Borrowed { src, offset, len }).map_err(|e| e.rejection())?;
    Ok(ProbeInfo {
        size_bytes: c.block_size.saturating_mul(c.block_count),
        block_size: c.block_size as u32,
        volume_names: c.volumes.iter().map(|v| v.name.clone()).collect(),
        notes: c.notes.clone(),
    })
}

/// A source borrowed for a probe: `src` from `offset`, `len` bytes.
struct Borrowed<'a> {
    src: &'a dyn BlockSource,
    offset: u64,
    len: u64,
}

/// What the container reader needs from a source.
trait Blocks {
    fn len(&self) -> u64;
    fn read(&self, offset: u64, buf: &mut [u8]) -> u64;
}

impl Blocks for Borrowed<'_> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> u64 {
        if offset.saturating_add(buf.len() as u64) > self.len {
            buf.fill(0);
            return buf.len() as u64;
        }
        read_tolerant(self.src, self.offset + offset, buf).missing_bytes()
    }
}

impl Blocks for SharedSource {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> u64 {
        read_tolerant(&**self, offset, buf).missing_bytes()
    }
}

/// The fields of `nx_superblock_t` Foundling uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NxSuperblock {
    pub xid: u64,
    /// Where this copy is (0 for the copy in block 0).
    pub paddr: u64,
    pub nx_uuid: [u8; 16],
    pub block_size: u32,
    pub block_count: u64,
    pub xp_desc_blocks: u32,
    pub xp_data_blocks: u32,
    pub xp_desc_base: u64,
    pub xp_data_base: u64,
    pub xp_desc_index: u32,
    pub xp_desc_len: u32,
    pub spaceman_oid: u64,
    pub omap_oid: u64,
    pub fs_oids: Vec<u64>,
    pub keylocker: Option<(u64, u64)>,
}

impl NxSuperblock {
    fn parse(b: &[u8], paddr: u64) -> Option<Self> {
        if b.get(32..36)? != NX_MAGIC || !checksum_ok(b) {
            return None;
        }
        let h = ObjHeader::parse(b)?;
        if h.kind != ty::NX_SUPERBLOCK {
            return None;
        }
        let mut nx_uuid = [0u8; 16];
        nx_uuid.copy_from_slice(b.get(72..88)?);
        let kl_paddr = le64(b, 1296).unwrap_or(0);
        let kl_blocks = le64(b, 1304).unwrap_or(0);
        let keylocker = (kl_paddr > 0 && kl_blocks > 0).then_some((kl_paddr, kl_blocks));
        let max_fs = (le32(b, 180)? as usize).clamp(1, NX_MAX_FILE_SYSTEMS);
        let fs_oids = (0..max_fs).filter_map(|i| le64(b, 184 + 8 * i)).filter(|&o| o != 0).collect();
        Some(Self {
            xid: h.xid,
            paddr,
            nx_uuid,
            block_size: le32(b, 36)?,
            block_count: le64(b, 40)?,
            xp_desc_blocks: le32(b, 104)?,
            xp_data_blocks: le32(b, 108)?,
            xp_desc_base: le64(b, 112)?,
            xp_data_base: le64(b, 120)?,
            xp_desc_index: le32(b, 136)?,
            xp_desc_len: le32(b, 140)?,
            spaceman_oid: le64(b, 152)?,
            omap_oid: le64(b, 160)?,
            fs_oids,
            keylocker,
        })
    }
}

/// An object-map value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OmapVal {
    pub flags: u32,
    pub paddr: u64,
}

/// An object map, read whole: (virtual id, transaction) → block.
#[derive(Debug, Clone, Default)]
pub(crate) struct Omap {
    pub map: BTreeMap<(u64, u64), OmapVal>,
    /// Snapshot transactions (`om_snapshot_tree`).
    pub snapshots: Vec<u64>,
}

impl Omap {
    /// The newest mapping of `oid` at or before `xid`.
    pub fn lookup(&self, oid: u64, xid: u64) -> Option<OmapVal> {
        let (&(o, _), v) = self.map.range((oid, 0)..=(oid, xid)).next_back()?;
        (o == oid && v.flags & OMAP_VAL_DELETED == 0).then_some(*v)
    }
}

/// A snapshot (`j_snap_metadata_val_t` plus its name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub xid: u64,
    pub name: String,
    pub sblock: u64,
    pub created: u64,
}

/// One volume of the container, as of the checkpoint in use.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    pub index: usize,
    pub name: String,
    pub vol_uuid: [u8; 16],
    pub role: u16,
    pub xid: u64,
    pub omap: Omap,
    pub omap_paddr: u64,
    pub root_tree_oid: u64,
    pub snap_tree_oid: u64,
    /// The root tree's object ids are physical (unusual).
    pub root_physical: bool,
    /// Encrypted and locked: nothing in its tree can be read.
    pub locked: bool,
    pub fs_flags: u64,
    pub snapshots: Vec<Snapshot>,
    pub file_count: u64,
}

/// A summary of one volume for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSummary {
    pub name: String,
    /// `apfs_role` (0 none, 1 System, 64 Data, …).
    pub role: u16,
    pub locked: bool,
    pub snapshots: usize,
    pub file_count: u64,
}

/// A summary of the container for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    /// The volumes' names, joined (`Macintosh HD, Data`).
    pub label: Option<String>,
    pub size_bytes: u64,
    pub block_size: u64,
    pub block_count: u64,
    pub unreadable_metadata_bytes: u64,
    /// Damage and limits, in plain words.
    pub notes: Vec<String>,
    pub volumes: Vec<VolumeSummary>,
    /// The transaction of the checkpoint in use.
    pub xid: u64,
    /// Older checkpoints still on the disk (read for deleted files).
    pub older_checkpoints: usize,
    pub bitmap_readable: bool,
}

/// An older checkpoint: its transaction and its volumes as they were.
#[derive(Debug, Clone)]
pub(crate) struct OldCheckpoint {
    pub xid: u64,
    /// `(volume index, omap_paddr, omap, root tree oid)` as of that checkpoint.
    pub volumes: Vec<(usize, u64, Omap, u64)>,
}

/// An opened APFS container. `src` must start at the container's first byte.
#[derive(Debug)]
pub struct ApfsContainer {
    raw_src: SharedSource,
    src: SharedSource,
    pub(crate) view: Option<Arc<ApfsViewSource>>,
    pub(crate) block_size: u64,
    pub(crate) block_count: u64,
    pub(crate) xid: u64,
    pub(crate) nx_uuid: [u8; 16],
    pub(crate) keylocker: Option<(u64, u64)>,
    pub(crate) volumes: Vec<Volume>,
    pub(crate) volume_veks: HashMap<usize, Zeroizing<[u8; 32]>>,
    pub(crate) older: Vec<OldCheckpoint>,
    /// One bit per block, set when allocated (free-queue blocks cleared).
    pub(crate) bitmap: Option<Vec<u8>>,
    notes: Vec<String>,
    unreadable: AtomicU64,
}

impl ApfsContainer {
    pub fn open(src: SharedSource) -> Result<Self, OpenError> {
        let mut c = Self::open_with(&src)?;
        let (view, shared) = wrap_source(src.clone());
        c.raw_src = src;
        c.view = Some(view);
        c.src = shared;
        Ok(c)
    }

    pub fn source(&self) -> &SharedSource {
        &self.src
    }

    /// Indices of locked FileVault volumes in this container.
    pub fn locked_volumes(&self) -> Vec<usize> {
        self.volumes.iter().filter(|v| v.locked).map(|v| v.index).collect()
    }

    /// Whether any volume in this container is encrypted and still locked.
    pub fn has_locked_volumes(&self) -> bool {
        self.volumes.iter().any(|v| v.locked)
    }

    /// Try unlocking volume `vol_index` using a password or 24-character Personal Recovery Key.
    pub fn unlock_volume(&mut self, vol_index: usize, secret: &str) -> Result<(), ApfsUnlockError> {
        let Some(vol) = self.volumes.get(vol_index).cloned() else {
            return Err(ApfsUnlockError::Damaged("volume index out of range".into()));
        };
        if !vol.locked {
            return Ok(());
        }
        let vek = crate::keybag::unwrap_volume_vek(
            &|p| self.read_block(p),
            self.block_size,
            &self.nx_uuid,
            self.keylocker,
            &vol.vol_uuid,
            secret,
        )?;
        self.volume_veks.insert(vol_index, vek);

        let (new_omap, new_snaps, older_updates) = {
            let vread = |p: u64| self.read_volume_block(vol_index, p);
            let omap = read_omap_with(&vread, vol.omap_paddr, self.block_count, true);
            let snaps = if vol.snap_tree_oid != 0 {
                Some(read_snapshots_with(&vread, vol.snap_tree_oid, self.block_count, true))
            } else {
                None
            };
            let mut older_updates = Vec::new();
            for (ci, cp) in self.older.iter().enumerate() {
                for (vi_idx, &(v_idx, omap_paddr, ref existing_omap, _)) in cp.volumes.iter().enumerate() {
                    if v_idx == vol_index
                        && existing_omap.map.is_empty()
                        && let Some(fresh_omap) = read_omap_with(&vread, omap_paddr, self.block_count, true)
                    {
                        older_updates.push((ci, vi_idx, fresh_omap));
                    }
                }
            }
            (omap, snaps, older_updates)
        };
        if let Some(omap) = new_omap {
            self.volumes[vol_index].omap = omap;
        }
        if let Some(snaps) = new_snaps {
            self.volumes[vol_index].snapshots = snaps;
        }
        for (ci, vi_idx, fresh_omap) in older_updates {
            if let Some(slot) = self.older.get_mut(ci).and_then(|cp| cp.volumes.get_mut(vi_idx)) {
                slot.2 = fresh_omap;
            }
        }
        self.volumes[vol_index].locked = false;

        let tag_num = format!("volume {} is encrypted (FileVault)", vol.index + 1);
        let tag_named =
            if vol.name.is_empty() { None } else { Some(format!("volume \"{}\" is encrypted (FileVault)", vol.name)) };
        self.notes.retain(|n| !n.starts_with(&tag_num) && tag_named.as_ref().is_none_or(|t| !n.starts_with(t)));
        Ok(())
    }

    /// Unlock every locked FileVault volume in this container that matches `secret`.
    /// Returns the number of newly unlocked volumes.
    pub fn unlock_matching(&mut self, secret: &str) -> usize {
        let locked = self.locked_volumes();
        let mut unlocked = 0usize;
        for idx in locked {
            if self.unlock_volume(idx, secret).is_ok() {
                unlocked += 1;
            }
        }
        unlocked
    }

    pub(crate) fn volume_vek(&self, vol_index: usize) -> Option<Zeroizing<[u8; 32]>> {
        self.volume_veks.get(&vol_index).cloned()
    }

    pub fn info(&self) -> VolumeInfo {
        let names: Vec<&str> = self.volumes.iter().map(|v| v.name.as_str()).filter(|n| !n.is_empty()).collect();
        VolumeInfo {
            label: (!names.is_empty()).then(|| names.join(", ")),
            size_bytes: self.block_size.saturating_mul(self.block_count),
            block_size: self.block_size,
            block_count: self.block_count,
            unreadable_metadata_bytes: self.unreadable.load(Ordering::Relaxed),
            notes: self.notes.clone(),
            volumes: self
                .volumes
                .iter()
                .map(|v| VolumeSummary {
                    name: v.name.clone(),
                    role: v.role,
                    locked: v.locked,
                    snapshots: v.snapshots.len(),
                    file_count: v.file_count,
                })
                .collect(),
            xid: self.xid,
            older_checkpoints: self.older.len(),
            bitmap_readable: self.bitmap.is_some(),
        }
    }

    /// Byte ranges of blocks no one holds: where deleted data may survive.
    /// Without a readable space manager, every block but the first.
    pub fn free_byte_ranges(&self) -> Vec<Range<u64>> {
        let bs = self.block_size;
        let mut out: Vec<Range<u64>> = Vec::new();
        for b in 1..self.block_count {
            if self.is_allocated(b) == Some(true) {
                continue;
            }
            let off = b * bs;
            match out.last_mut() {
                Some(r) if r.end == off => r.end = off + bs,
                _ => out.push(off..off + bs),
            }
        }
        out
    }

    /// Whether block `b` is allocated, if the space manager could be read.
    pub(crate) fn is_allocated(&self, b: u64) -> Option<bool> {
        let bm = self.bitmap.as_ref()?;
        let byte = bm.get((b / 8) as usize)?;
        Some(byte & (1 << (b % 8)) != 0)
    }

    /// Read block `paddr` directly from the backing container source (raw sectors).
    pub(crate) fn read_block(&self, paddr: u64) -> Option<Vec<u8>> {
        if paddr == 0 || paddr >= self.block_count {
            return None;
        }
        let mut b = vec![0u8; self.block_size as usize];
        let rep = read_tolerant(&*self.raw_src, paddr * self.block_size, &mut b);
        if !rep.is_complete() {
            self.unreadable.fetch_add(rep.missing_bytes(), Ordering::Relaxed);
            return None;
        }
        Some(b)
    }

    /// Read block `paddr`, decrypting with the volume's unlocked FileVault VEK
    /// when the raw block does not pass checksum validation on its own.
    pub(crate) fn read_volume_block(&self, vol_index: usize, paddr: u64) -> Option<Vec<u8>> {
        let mut b = self.read_block(paddr)?;
        if checksum_ok(&b) {
            return Some(b);
        }
        if let Some(vek) = self.volume_veks.get(&vol_index) {
            let tweak = paddr.saturating_mul(self.block_size / 512);
            decrypt_xts_block(vek, &mut b, tweak);
            if checksum_ok(&b) {
                return Some(b);
            }
        }
        None
    }

    fn open_with(src: &dyn Blocks) -> Result<Self, OpenError> {
        let mut notes = Vec::new();
        let mut unreadable = 0u64;
        let mut head = vec![0u8; MIN_BLOCK as usize];
        unreadable += src.read(0, &mut head);
        // Block 0's own block size, if it claims a sensible one.
        let claimed = le32(&head, 36).filter(|b| (MIN_BLOCK..=MAX_BLOCK).contains(b) && b.is_power_of_two());
        let bs = u64::from(claimed.unwrap_or(MIN_BLOCK));
        let read = |paddr: u64, unreadable: &mut u64| -> Vec<u8> {
            let mut b = vec![0u8; bs as usize];
            *unreadable += src.read(paddr.saturating_mul(bs), &mut b);
            b
        };
        let b0 = read(0, &mut unreadable);
        let block0 = NxSuperblock::parse(&b0, 0);

        // The checkpoint descriptor area: from block 0, else from the first
        // valid superblock copy found near the start.
        let area = match &block0 {
            Some(sb) => Some((sb.xp_desc_base, sb.xp_desc_blocks)),
            None => (1..1024u64.min(src.len() / bs)).find_map(|p| {
                let b = read(p, &mut unreadable);
                NxSuperblock::parse(&b, p).map(|sb| (sb.xp_desc_base, sb.xp_desc_blocks))
            }),
        };
        let mut candidates: Vec<NxSuperblock> = block0.iter().cloned().collect();
        // xid of a superblock-looking block whose checksum fails.
        let mut damaged_newest = 0u64;
        if b0.get(32..36) == Some(NX_MAGIC.as_slice()) && block0.is_none() {
            damaged_newest = le64(&b0, 16).unwrap_or(0);
            log::debug!(
                "APFS: the container superblock in block 0 is damaged (checksum or fields); looking for copies"
            );
        }
        let mut maps: HashMap<u64, Vec<u8>> = HashMap::new();
        if let Some((base, blocks)) = area
            && blocks & 0x8000_0000 == 0
            && blocks <= MAX_XP_BLOCKS
        {
            for i in 0..u64::from(blocks) {
                let p = base.saturating_add(i);
                let b = read(p, &mut unreadable);
                if let Some(sb) = NxSuperblock::parse(&b, p) {
                    candidates.push(sb);
                } else if b.get(32..36) == Some(NX_MAGIC.as_slice()) {
                    damaged_newest = damaged_newest.max(le64(&b, 16).unwrap_or(0));
                } else if checksum_ok(&b) && ObjHeader::parse(&b).is_some_and(|h| h.kind == ty::CHECKPOINT_MAP) {
                    maps.insert(p, b);
                }
            }
        }
        if candidates.is_empty() {
            return Err(OpenError::NoSuperblock);
        }
        candidates.sort_by(|a, b| b.xid.cmp(&a.xid).then(b.paddr.cmp(&a.paddr)));
        candidates.dedup_by_key(|s| s.xid);

        let empty: SharedSource = std::sync::Arc::new(foundling_block::MemSource::new(Vec::new()));
        let mut c = Self {
            raw_src: empty.clone(),
            src: empty,
            view: None,
            block_size: bs,
            block_count: 0,
            xid: 0,
            nx_uuid: [0u8; 16],
            keylocker: None,
            volumes: Vec::new(),
            volume_veks: HashMap::new(),
            older: Vec::new(),
            bitmap: None,
            notes: Vec::new(),
            unreadable: AtomicU64::new(0),
        };
        let mut chosen: Option<NxSuperblock> = None;
        let mut skipped = 0usize;
        for sb in &candidates {
            if u64::from(sb.block_size) != bs || sb.block_count == 0 {
                log::debug!(
                    "APFS: checkpoint {} skipped: size mismatch (block size {}, {} blocks)",
                    sb.xid,
                    sb.block_size,
                    sb.block_count
                );
                skipped += 1;
                continue;
            }
            c.block_count = sb.block_count.min(src.len() / bs);
            let reader = |p: u64| reader_block(src, bs, c.block_count, p);
            if chosen.is_none() {
                let Some(omap) = read_omap(&reader, sb.omap_oid, c.block_count) else {
                    log::debug!("APFS: checkpoint {} skipped: its object map can't be read", sb.xid);
                    skipped += 1;
                    continue;
                };
                c.xid = sb.xid;
                c.nx_uuid = sb.nx_uuid;
                c.keylocker = sb.keylocker;
                c.volumes = read_volumes(&reader, sb, &omap, c.block_count);
                chosen = Some(sb.clone());
            } else if let Some(omap) = read_omap(&reader, sb.omap_oid, c.block_count) {
                // An older checkpoint, for files deleted since.
                let vols = read_volumes(&reader, sb, &omap, c.block_count)
                    .into_iter()
                    .map(|v| (v.index, v.omap_paddr, v.omap, v.root_tree_oid))
                    .collect();
                c.older.push(OldCheckpoint { xid: sb.xid, volumes: vols });
            }
        }
        let Some(sb) = chosen else { return Err(OpenError::NoCheckpoint) };
        if skipped > 0 || damaged_newest > sb.xid {
            notes.push("the newest checkpoint is damaged; using an older one".to_string());
        }
        // The space manager is an ephemeral object: the checkpoint's maps
        // say where it is.
        let reader = |p: u64| reader_block(src, bs, c.block_count, p);
        let ephemeral = ephemeral_objects(&sb, &maps);
        c.bitmap = read_spaceman(&reader, &sb, &ephemeral, c.block_count);
        if c.bitmap.is_none() {
            notes.push("the space manager couldn't be read; free space is unknown".to_string());
        }
        for v in &c.volumes {
            if v.locked {
                let name = if v.name.is_empty() {
                    format!("volume {}", v.index + 1)
                } else {
                    format!("volume \"{}\"", v.name)
                };
                notes.push(format!(
                    "{name} is encrypted (FileVault) and locked; its files can't be listed without the password"
                ));
            }
        }
        c.notes = notes;
        c.unreadable = AtomicU64::new(unreadable);
        Ok(c)
    }
}

/// Read a block through `src`, `None` past the end or if unreadable.
fn reader_block(src: &dyn Blocks, bs: u64, count: u64, p: u64) -> Option<Vec<u8>> {
    if p == 0 || p >= count {
        return None;
    }
    let mut b = vec![0u8; bs as usize];
    (src.read(p * bs, &mut b) == 0).then_some(b)
}

/// The checkpoint's ephemeral objects: oid → block.
fn ephemeral_objects(sb: &NxSuperblock, maps: &HashMap<u64, Vec<u8>>) -> HashMap<u64, u64> {
    let mut out = HashMap::new();
    let blocks = u64::from(sb.xp_desc_blocks.max(1));
    for i in 0..u64::from(sb.xp_desc_len.min(sb.xp_desc_blocks)) {
        let p = sb.xp_desc_base + (u64::from(sb.xp_desc_index) + i) % blocks;
        let Some(b) = maps.get(&p) else { continue };
        if ObjHeader::parse(b).map(|h| h.xid) != Some(sb.xid) {
            continue;
        }
        let count = le32(b, 36).unwrap_or(0).min(((b.len() - 40) / 40) as u32);
        for k in 0..count as usize {
            let e = 40 + 40 * k;
            if let (Some(oid), Some(paddr)) = (le64(b, e + 24), le64(b, e + 32)) {
                out.insert(oid, paddr);
            }
        }
    }
    out
}

/// Read an object map (`omap_phys_t` at `paddr`) whole.
pub(crate) fn read_omap(read: &dyn Fn(u64) -> Option<Vec<u8>>, paddr: u64, count: u64) -> Option<Omap> {
    read_omap_with(read, paddr, count, false)
}

pub(crate) fn read_omap_with(
    read: &dyn Fn(u64) -> Option<Vec<u8>>,
    paddr: u64,
    count: u64,
    allow_encrypted: bool,
) -> Option<Omap> {
    let b = read(paddr)?;
    if !checksum_ok(&b) || ObjHeader::parse(&b)?.kind != ty::OMAP {
        return None;
    }
    let tree = le64(&b, 48)?;
    let snap_tree = le64(&b, 56)?;
    let mut omap = Omap::default();
    let ident = |p: u64| Some(p);
    let w = Walker { read, resolve: &ident, subtype: Some(ty::OMAP), allow_encrypted, max_nodes: count };
    let stats = w.walk(tree, &mut |l| {
        if let (Some(oid), Some(xid), Some(flags), Some(paddr)) =
            (le64(l.key, 0), le64(l.key, 8), le32(l.val, 0), le64(l.val, 8))
        {
            omap.map.insert((oid, xid), OmapVal { flags, paddr });
        }
        ControlFlow::Continue(())
    });
    if stats.nodes == stats.bad_nodes {
        return None;
    }
    if snap_tree != 0 {
        let w = Walker {
            read,
            resolve: &ident,
            subtype: Some(ty::OMAP_SNAPSHOT_TREE_SUBTYPE),
            allow_encrypted,
            max_nodes: count,
        };
        w.walk(snap_tree, &mut |l| {
            if let Some(x) = le64(l.key, 0) {
                omap.snapshots.push(x);
            }
            ControlFlow::Continue(())
        });
    }
    Some(omap)
}

/// The volumes a checkpoint's superblock names.
fn read_volumes(read: &dyn Fn(u64) -> Option<Vec<u8>>, sb: &NxSuperblock, omap: &Omap, count: u64) -> Vec<Volume> {
    let mut out = Vec::new();
    for (index, &oid) in sb.fs_oids.iter().enumerate() {
        let Some(v) = omap.lookup(oid, sb.xid) else { continue };
        let Some(b) = read(v.paddr) else { continue };
        if let Some(vol) = parse_volume(read, &b, index, count) {
            out.push(vol);
        }
    }
    out
}

/// `apfs_superblock_t`, with its object map and snapshots.
pub(crate) fn parse_volume(
    read: &dyn Fn(u64) -> Option<Vec<u8>>,
    b: &[u8],
    index: usize,
    count: u64,
) -> Option<Volume> {
    if b.get(32..36)? != APSB_MAGIC || !checksum_ok(b) {
        return None;
    }
    let h = ObjHeader::parse(b)?;
    if h.kind != ty::FS {
        return None;
    }
    let fs_flags = le64(b, 264)?;
    let root_tree_type = le32(b, 116)?;
    let omap_paddr = le64(b, 128)?;
    let omap = read_omap(read, omap_paddr, count).unwrap_or_default();
    let root_tree_oid = le64(b, 136)?;
    let snap_tree_oid = le64(b, 152)?;
    let mut vol_uuid = [0u8; 16];
    vol_uuid.copy_from_slice(b.get(240..256)?);
    let root_physical = root_tree_type & OBJ_PHYSICAL != 0;
    // FileVault: the tree's nodes are encrypted. Hardware-encrypted
    // volumes (Macs with a T2 or Apple silicon) read in the clear.
    let root_val = if root_physical { None } else { omap.lookup(root_tree_oid, h.xid) };
    let locked = fs_flags & APFS_FS_UNENCRYPTED == 0
        && root_val.is_none_or(|v| v.flags & OMAP_VAL_ENCRYPTED != 0 || read(v.paddr).is_none_or(|n| !checksum_ok(&n)));
    let mut vol = Volume {
        index,
        name: utf8_name(b.get(704..960)?),
        vol_uuid,
        role: le16(b, 964)?,
        xid: h.xid,
        omap,
        omap_paddr,
        root_tree_oid,
        snap_tree_oid,
        root_physical,
        locked,
        fs_flags,
        snapshots: Vec::new(),
        file_count: le64(b, 184)?,
    };
    if snap_tree_oid != 0 && !locked {
        vol.snapshots = read_snapshots(read, snap_tree_oid, count);
    }
    Some(vol)
}

/// The snapshot metadata tree: each snapshot's transaction, name and
/// superblock copy.
fn read_snapshots(read: &dyn Fn(u64) -> Option<Vec<u8>>, tree: u64, count: u64) -> Vec<Snapshot> {
    read_snapshots_with(read, tree, count, false)
}

fn read_snapshots_with(
    read: &dyn Fn(u64) -> Option<Vec<u8>>,
    tree: u64,
    count: u64,
    allow_encrypted: bool,
) -> Vec<Snapshot> {
    let mut out = Vec::new();
    let ident = |p: u64| Some(p);
    let w = Walker { read, resolve: &ident, subtype: Some(ty::SNAPMETATREE), allow_encrypted, max_nodes: count };
    w.walk(tree, &mut |l| {
        if let Some((xid, t)) = key_header(l.key)
            && t == jty::SNAP_METADATA
            && let (Some(sblock), Some(created), Some(nlen)) = (le64(l.val, 8), le64(l.val, 16), le16(l.val, 48))
            && let Some(name) = l.val.get(50..50 + usize::from(nlen))
        {
            out.push(Snapshot { xid, name: utf8_name(name), sblock, created });
        }
        ControlFlow::Continue(())
    });
    out.sort_by_key(|s| s.xid);
    out
}

/// The space manager's allocation bitmap, with blocks waiting in its free
/// queues counted as free (they've been freed; only their reuse waits).
fn read_spaceman(
    read: &dyn Fn(u64) -> Option<Vec<u8>>,
    sb: &NxSuperblock,
    ephemeral: &HashMap<u64, u64>,
    count: u64,
) -> Option<Vec<u8>> {
    if count == 0 {
        return None;
    }
    let sm = read(*ephemeral.get(&sb.spaceman_oid)?)?;
    if !checksum_ok(&sm) || ObjHeader::parse(&sm)?.kind != ty::SPACEMAN {
        return None;
    }
    let bs = u64::from(le32(&sm, 32)?);
    let per_chunk = u64::from(le32(&sm, 36)?);
    if bs != u64::from(sb.block_size) || per_chunk == 0 || per_chunk > bs * 8 {
        return None;
    }
    // Device 0 (Fusion's second device is out of scope).
    let chunk_count = le64(&sm, 56)?;
    let cib_count = le32(&sm, 64)?;
    let cab_count = le32(&sm, 68)?;
    let addr_off = le32(&sm, 80)? as usize;
    if chunk_count > count.div_ceil(per_chunk) + 1 {
        return None;
    }
    let mut cibs: Vec<u64> = Vec::new();
    if cab_count == 0 {
        for i in 0..cib_count.min(4096) as usize {
            cibs.push(le64(&sm, addr_off + 8 * i)?);
        }
    } else {
        for i in 0..cab_count.min(4096) as usize {
            let cab = read(le64(&sm, addr_off + 8 * i)?)?;
            if !checksum_ok(&cab) || ObjHeader::parse(&cab)?.kind != ty::SPACEMAN_CAB {
                return None;
            }
            let n = le32(&cab, 36)?.min(((cab.len() - 40) / 8) as u32);
            for k in 0..n as usize {
                cibs.push(le64(&cab, 40 + 8 * k)?);
            }
        }
    }
    let mut bitmap = vec![0u8; count.div_ceil(8) as usize];
    let mut chunks_seen = 0u64;
    for cib_addr in cibs {
        let cib = read(cib_addr)?;
        if !checksum_ok(&cib) || ObjHeader::parse(&cib)?.kind != ty::SPACEMAN_CIB {
            return None;
        }
        let n = le32(&cib, 36)?.min(((cib.len() - 40) / 32) as u32);
        for k in 0..n as usize {
            let e = 40 + 32 * k;
            let addr = le64(&cib, e + 8)?;
            let blocks = u64::from(le32(&cib, e + 16)?).min(per_chunk);
            let bm_addr = le64(&cib, e + 24)?;
            chunks_seen += 1;
            if bm_addr == 0 {
                continue; // all free
            }
            let bm = read(bm_addr)?;
            for i in 0..blocks {
                let b = addr + i;
                if b >= count {
                    break;
                }
                if bm.get((i / 8) as usize).is_some_and(|x| x & (1 << (i % 8)) != 0) {
                    bitmap[(b / 8) as usize] |= 1 << (b % 8);
                }
            }
        }
    }
    if chunks_seen == 0 {
        return None;
    }
    // Free queues: (xid, first block) → block count (1 when no value).
    for q in 0..3usize {
        let tree_oid = le64(&sm, 200 + 40 * q + 8)?;
        let Some(&p) = ephemeral.get(&tree_oid) else { continue };
        let ident = |x: u64| Some(x);
        let w = Walker {
            read,
            resolve: &ident,
            subtype: Some(ty::SPACEMAN_FREE_QUEUE),
            allow_encrypted: false,
            max_nodes: count,
        };
        w.walk(p, &mut |l| {
            if let Some(start) = le64(l.key, 8) {
                let n = if l.val.is_empty() { 1 } else { le64(l.val, 0).unwrap_or(1) };
                for b in start..start.saturating_add(n).min(count) {
                    bitmap[(b / 8) as usize] &= !(1 << (b % 8));
                }
            }
            ControlFlow::Continue(())
        });
    }
    // Block 0 and contiguous checkpoint areas always count as in use.
    bitmap[0] |= 1;
    for (base, blocks) in [(sb.xp_desc_base, sb.xp_desc_blocks), (sb.xp_data_base, sb.xp_data_blocks)] {
        if blocks & 0x8000_0000 == 0 && blocks <= MAX_XP_BLOCKS {
            let end = base.saturating_add(u64::from(blocks)).min(count);
            for b in base.min(count)..end {
                bitmap[(b / 8) as usize] |= 1 << (b % 8);
            }
        }
    }
    Some(bitmap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obj::fletcher64;

    fn stamp(b: &mut [u8], oid: u64, xid: u64, kind: u32) {
        b[8..16].copy_from_slice(&oid.to_le_bytes());
        b[16..24].copy_from_slice(&xid.to_le_bytes());
        b[24..28].copy_from_slice(&kind.to_le_bytes());
        let c = fletcher64(b);
        b[..8].copy_from_slice(&c.to_le_bytes());
    }

    #[test]
    fn spaceman_always_marks_contiguous_checkpoint_areas_in_use() {
        let mut sm = vec![0u8; 4096];
        sm[32..36].copy_from_slice(&4096u32.to_le_bytes()); // bs
        sm[36..40].copy_from_slice(&4096u32.to_le_bytes()); // per_chunk
        sm[56..64].copy_from_slice(&1u64.to_le_bytes()); // chunk_count
        sm[64..68].copy_from_slice(&1u32.to_le_bytes()); // cib_count
        sm[68..72].copy_from_slice(&0u32.to_le_bytes()); // cab_count
        sm[80..84].copy_from_slice(&400u32.to_le_bytes()); // addr_off
        sm[400..408].copy_from_slice(&100u64.to_le_bytes()); // cib[0] paddr
        stamp(&mut sm, 1, 1, ty::SPACEMAN);

        let mut cib = vec![0u8; 4096];
        cib[36..40].copy_from_slice(&1u32.to_le_bytes()); // chunk count = 1
        cib[40 + 8..40 + 16].copy_from_slice(&0u64.to_le_bytes()); // start block 0
        cib[40 + 16..40 + 20].copy_from_slice(&128u32.to_le_bytes()); // 128 blocks
        cib[40 + 24..40 + 32].copy_from_slice(&101u64.to_le_bytes()); // bitmap block
        stamp(&mut cib, 2, 1, ty::SPACEMAN_CIB);

        // Bitmap is all-zero (claiming even block 0 and checkpoint blocks are free).
        let empty_bm = vec![0u8; 4096];
        let read = |paddr: u64| match paddr {
            99 => Some(sm.clone()),
            100 => Some(cib.clone()),
            101 => Some(empty_bm.clone()),
            _ => None,
        };
        let mut ephemeral = HashMap::new();
        ephemeral.insert(1, 99);

        let mut sb = NxSuperblock {
            xid: 1,
            paddr: 0,
            nx_uuid: [0u8; 16],
            block_size: 4096,
            block_count: 128,
            xp_desc_blocks: 3,
            xp_data_blocks: 4,
            xp_desc_base: 4,
            xp_data_base: 10,
            xp_desc_index: 0,
            xp_desc_len: 1,
            spaceman_oid: 1,
            omap_oid: 2,
            fs_oids: Vec::new(),
            keylocker: None,
        };
        let bm = read_spaceman(&read, &sb, &ephemeral, 128).expect("spaceman");
        let used = |b: u64| bm[(b / 8) as usize] & (1 << (b % 8)) != 0;
        assert!(used(0));
        for b in [4, 5, 6, 10, 11, 12, 13] {
            assert!(used(b), "checkpoint block {b} should be in use");
        }
        assert!(!used(20));

        // Non-contiguous checkpoint data (bit 31 set): base is an OID, not a block range.
        sb.xp_data_blocks |= 0x8000_0000;
        let bm = read_spaceman(&read, &sb, &ephemeral, 128).expect("spaceman");
        let used = |b: u64| bm[(b / 8) as usize] & (1 << (b % 8)) != 0;
        assert!(used(4) && used(5) && used(6));
        assert!(!used(10) && !used(11));
    }

    #[test]
    fn filevault_unlocks_with_password_and_recovery_key_and_restores_file() {
        use std::ops::ControlFlow;

        use foundling_block::MemSource;
        use foundling_core::Recoverability;

        let secret_data = b"Confidential APFS FileVault file payload \xF0\x9F\x94\x90 ".repeat(90);
        let rk = "ABCD-EFGH-IJKL-MNOP-QRST-UVWX";
        let raw = crate::testing::build_filevault_container("Secret.txt", &secret_data, "mac-pass", rk);
        let src: SharedSource = Arc::new(MemSource::new(raw));

        // 1. Locked before unlock: wrong passphrase fails with WrongKey.
        let mut c = ApfsContainer::open(src.clone()).unwrap();
        assert!(c.has_locked_volumes());
        assert_eq!(c.unlock_volume(0, "wrong-pass"), Err(ApfsUnlockError::WrongKey));
        let locked_listing = c.scan(crate::ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
        assert!(locked_listing.entries.iter().any(|e| e.unsupported().is_some()));

        // 2. Unlock with user password and restore file bytes verbatim.
        c.unlock_volume(0, "mac-pass").unwrap();
        assert!(!c.has_locked_volumes());
        let listing = c.scan(crate::ScanOptions { orphan_scan: false }, &mut |_| ControlFlow::Continue(()));
        let entry = listing.entries.iter().find(|e| e.name == "Secret.txt").expect("Secret.txt after unlock");
        assert_eq!(entry.origin, foundling_core::Origin::Live);
        assert_eq!(entry.recoverability, Recoverability::Full);
        let mut restored = Vec::new();
        let rep = foundling_core::restore_to(&**c.source(), entry, &mut restored).unwrap();
        assert!(rep.unreadable.is_empty());
        assert_eq!(restored, secret_data);

        // 3. Personal Recovery Key (also accepted lowercase without dashes).
        let mut c2 = ApfsContainer::open(src).unwrap();
        assert_eq!(c2.unlock_matching("abcdefghijklmnopqrstuvwx"), 1);
        assert!(!c2.has_locked_volumes());

        // 4. Encrypted orphan scan runs without error and finds live + orphaned entries.
        let orphan_listing = c2.scan(crate::ScanOptions { orphan_scan: true }, &mut |_| ControlFlow::Continue(()));
        assert!(orphan_listing.entries.iter().any(|e| e.name == "Secret.txt"));
    }
}
