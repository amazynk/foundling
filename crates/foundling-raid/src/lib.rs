//! Linux software RAID (md) and LVM, put together read-only from their
//! disks: how most home NAS boxes (Synology, QNAP, ReadyNAS, Netgear, many
//! DIY ones) and many Linux computers store files.
//!
//! [`assemble`] looks at a set of disks (or disk images), finds the md
//! members on them and on their partitions, groups them by array, orders
//! them by role, leaves out members whose superblock is out of date, and
//! reads each array as one disk ([`MdArray`]) — rebuilding a missing
//! member's chunks from parity on the fly. On those arrays and on the
//! plain disks and partitions it then finds LVM physical volumes, groups
//! them into volume groups and reads their logical volumes ([`lvm`]). A
//! Synology SHR volume (several md arrays in one volume group) comes out as
//! one set.
//!
//! Each [`Set`] is one thing to search: an md array, a firmware RAID
//! volume (Intel IMSM or SNIA DDF, [`fwraid`]), or a volume group
//! (its one volume, or all of them as partitions of one disk, see
//! [`gpt::VolumesDisk`]). Nothing is ever written: no resync, no
//! superblock update, no activation.
//!
//! This is a crate of its own rather than part of `foundling-container`:
//! containers are image *files* opened by path, while this combines any
//! block sources (drives, partitions, images) the caller already has.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use foundling_block::{BlockSource, SharedSource, Slice, read_vec};

pub mod array;
pub mod ddf;
pub mod fwraid;
pub mod gf;
pub mod gpt;
pub mod imsm;
pub mod lvm;
pub mod md;
pub mod meta;
pub mod parity;
pub mod reshape;
pub mod spanned;

pub use array::{ArrayError, Geometry, Level, MdArray};
pub use md::{Role, Superblock, Version};

/// One disk (or disk image) to look at.
#[derive(Debug, Clone)]
pub struct Disk {
    /// For the log only.
    pub name: String,
    pub source: SharedSource,
}

/// An md array (or firmware RAID volume) inside a set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidInfo {
    pub level: Level,
    /// Members found and used.
    pub found: usize,
    /// Members the array has.
    pub of: usize,
    /// Members left out because their superblock is out of date.
    pub stale: usize,
    /// "homehost:name" (1.x), a firmware RAID volume's own name, or empty.
    pub name: String,
    pub version: Version,
    pub uuid: String,
}

/// The volume group of a set built on LVM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LvmInfo {
    pub vg: String,
    /// The volumes read.
    pub volumes: Vec<String>,
    /// Volumes not read, and why (English, for the log and notes).
    pub skipped: Vec<(String, String)>,
    pub pvs: usize,
    pub missing_pvs: usize,
}

/// Why a set can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Too many disks are missing.
    TooFew { found: usize, needed: usize },
    /// Stored in a way Foundling doesn't read (English detail).
    Unsupported(String),
    /// The disks contradict each other: two claim the same place, or they
    /// disagree about the array's shape.
    Conflict(String),
    /// The metadata is damaged.
    Damaged(String),
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooFew { found, needed } => write!(f, "only {found} of the {needed} disks it needs are here"),
            Self::Unsupported(s) => write!(f, "not supported: {s}"),
            Self::Conflict(s) => write!(f, "the disks don't agree: {s}"),
            Self::Damaged(s) => write!(f, "damaged: {s}"),
        }
    }
}

/// A Btrfs file system spread over several devices (its own RAID), put
/// together by `foundling_btrfs::multi`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtrfsInfo {
    /// Devices found and used.
    pub found: usize,
    /// Devices the file system has.
    pub of: usize,
    /// Devices left out because their superblock is out of date.
    pub stale: usize,
    pub label: String,
    /// The data profile's RAID level, when it has one.
    pub level: Option<Level>,
}

/// Which firmware made a firmware RAID volume (rather than Linux md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Firmware {
    /// Intel Matrix Storage / Rapid Storage Technology (PC motherboards).
    Imsm,
    /// SNIA's Common RAID Disk Data Format (some Dell, LSI/Broadcom, Adaptec controllers).
    Ddf,
}

/// One thing to search, put together from several disks or partitions.
#[derive(Debug, Clone, Default)]
pub struct Set {
    /// Stable: `md-<array uuid>`, `lvm-<volume group uuid>`, `pv-<PV uuid>`
    /// (a PV whose volume group can't be read), `btrfs-<fsid>`, or a
    /// firmware RAID volume's key (see `firmware`).
    pub key: String,
    /// Other keys that name it: the arrays, firmware RAID containers and
    /// PVs it's built from (`md-…`, `imsm-<family>`, `ddf-<guid>`, `pv-…`),
    /// as the system may know them.
    pub aliases: Vec<String>,
    /// What to read; `None` when it can't be read (see `problem`).
    pub source: Option<SharedSource>,
    pub problem: Option<Problem>,
    /// The md arrays or firmware RAID volumes it's built on (one, several
    /// for Synology SHR, or none).
    pub raid: Vec<RaidInfo>,
    pub lvm: Option<LvmInfo>,
    /// Which of the input disks hold its members (out-of-date ones too).
    pub disks: Vec<usize>,
    /// It holds nothing but swap space.
    pub swap: bool,
    /// Things worth saying in the log (English).
    pub notes: Vec<String>,
    /// A multi-device Btrfs file system rather than md or LVM.
    pub btrfs: Option<BtrfsInfo>,
    /// A firmware RAID volume (keys `imsm-<family>-<n>`, `ddf-<vd guid>`),
    /// or an LVM volume group on one; `None` for md, Btrfs and plain LVM.
    pub firmware: Option<Firmware>,
}

impl Set {
    /// Whether `key` names this set or something it's built on.
    pub fn answers_to(&self, key: &str) -> bool {
        self.key == key || self.aliases.iter().any(|a| a == key)
    }

    /// The number shown for its RAID level: the largest array's.
    pub fn level(&self) -> Option<Level> {
        self.raid.iter().max_by_key(|r| r.of).map(|r| r.level)
    }

    /// (disks found, disks it has, out of date) over its arrays, counting
    /// each array's own members.
    pub fn disk_counts(&self) -> (usize, usize, usize) {
        let of = self.raid.iter().map(|r| r.of).max().unwrap_or(0);
        let missing = self.raid.iter().map(|r| r.of.saturating_sub(r.found)).max().unwrap_or(0);
        let stale = self.raid.iter().map(|r| r.stale).max().unwrap_or(0);
        (of.saturating_sub(missing), of, stale)
    }
}

/// A place on a disk that may be a member: the whole disk or a partition.
#[derive(Debug, Clone)]
struct Region {
    disk: usize,
    offset: u64,
    source: SharedSource,
}

fn regions_of(disk: usize, src: &SharedSource) -> Vec<Region> {
    let mut out = vec![Region { disk, offset: 0, source: src.clone() }];
    for p in foundling_part::read_tables(&**src).partitions {
        if p.len == 0 || p.offset == 0 || p.offset >= src.len() {
            continue;
        }
        out.push(Region { disk, offset: p.offset, source: Arc::new(Slice::new(src.clone(), p.offset, p.len)) });
    }
    out
}

struct Member {
    region: Region,
    sb: Superblock,
}

/// Find and put together every md array, firmware RAID volume and LVM
/// volume group on `disks`.
pub fn assemble(disks: &[Disk]) -> Vec<Set> {
    assemble_with_serials(disks, &[])
}

/// Like [`assemble`], with `serials[i]` the serial number of `disks[i]`
/// as the system reports it, when known. Intel firmware RAID (IMSM) tells
/// its disks apart only by serial number; without them, a disk is placed
/// by its size or as the only one left, and a RAID 0/5/10 volume whose
/// disks can't be told apart is refused (RAID 1 doesn't need it).
pub fn assemble_with_serials(disks: &[Disk], serials: &[Option<String>]) -> Vec<Set> {
    let firmware = fwraid::find(disks, serials);
    let mut regions: Vec<Region> = Vec::new();
    for (i, d) in disks.iter().enumerate() {
        // A firmware RAID member's partitions are the volume's, seen
        // through one disk: not md members or PVs of their own.
        if firmware.members.contains(&i) {
            continue;
        }
        regions.extend(regions_of(i, &d.source));
    }

    // md members, newest superblock per place.
    let mut members: Vec<Member> = Vec::new();
    for r in &regions {
        if let Some(sb) = md::probe(&*r.source).into_iter().next() {
            log::debug!(
                "md: {} at {}: {} superblock of array {} ({:?}), level {}, role {:?}, events {}",
                disks[r.disk].name,
                r.offset,
                sb.version.name(),
                sb.uuid_hex(),
                sb.name,
                sb.level,
                sb.role,
                sb.events
            );
            members.push(Member { region: r.clone(), sb });
        }
    }
    // The same superblock seen through the whole disk and its last
    // partition (0.90 and 1.0 live at the end): the partition is the member.
    let mut seen: BTreeMap<(usize, String, String), usize> = BTreeMap::new();
    let mut keep = vec![true; members.len()];
    for (i, m) in members.iter().enumerate() {
        let k = (m.region.disk, m.sb.uuid_hex(), format!("{:?}", m.sb.role));
        if let Some(&j) = seen.get(&k) {
            let drop = if members[j].region.offset < m.region.offset { j } else { i };
            keep[drop] = false;
            if drop == j {
                seen.insert(k, i);
            }
        } else {
            seen.insert(k, i);
        }
    }
    let members: Vec<Member> = members.into_iter().zip(keep).filter(|(_, k)| *k).map(|(m, _)| m).collect();
    let used: BTreeSet<(usize, u64)> = members.iter().map(|m| (m.region.disk, m.region.offset)).collect();

    let mut groups: BTreeMap<String, Vec<&Member>> = BTreeMap::new();
    for m in &members {
        groups.entry(m.sb.uuid_hex()).or_default().push(m);
    }
    let mut arrays: Vec<Set> = groups.into_iter().map(|(uuid, ms)| assemble_md(&uuid, &ms)).collect();
    arrays.extend(firmware.sets);

    // LVM, on plain disks and partitions and on the arrays.
    let mut pv_places: Vec<(SharedSource, Option<usize>, Vec<usize>)> = Vec::new();
    for r in &regions {
        if used.contains(&(r.disk, r.offset)) {
            continue;
        }
        // A disk whose partition is a member isn't a PV as a whole either.
        if r.offset == 0 && used.iter().any(|&(d, _)| d == r.disk) {
            continue;
        }
        pv_places.push((r.source.clone(), None, vec![r.disk]));
    }
    for (ai, a) in arrays.iter().enumerate() {
        if let Some(src) = &a.source {
            for r in regions_of(usize::MAX, src) {
                pv_places.push((r.source, Some(ai), a.disks.clone()));
            }
        }
    }
    let (vgs, used_arrays) = assemble_lvm(&pv_places, &arrays);
    let mut out: Vec<Set> = Vec::new();
    for (i, a) in arrays.drain(..).enumerate() {
        if !used_arrays.contains(&i) {
            out.push(a);
        }
    }
    out.extend(vgs);
    for s in &mut out {
        s.swap = s.source.as_ref().is_some_and(|src| is_swap(&**src));
        log::info!(
            "raid: {}: readable {}, problem {:?}, arrays {:?}, lvm {:?}, disks {:?}, swap {}, notes {:?}",
            s.key,
            s.source.is_some(),
            s.problem,
            s.raid,
            s.lvm,
            s.disks,
            s.swap,
            s.notes
        );
    }
    out
}

fn is_swap(src: &dyn BlockSource) -> bool {
    read_vec(src, 4086, 10).is_ok_and(|b| &b == b"SWAPSPACE2" || &b == b"SWAP-SPACE")
}

/// Put one md array together from the members that share its UUID.
fn assemble_md(uuid: &str, ms: &[&Member]) -> Set {
    let key = format!("md-{uuid}");
    let mut disks: Vec<usize> = ms.iter().map(|m| m.region.disk).collect();
    disks.sort_unstable();
    disks.dedup();
    let mut notes = Vec::new();
    let newest = ms.iter().map(|m| m.sb.events).max().unwrap_or(0);
    let fresh: Vec<&&Member> = ms.iter().filter(|m| m.sb.events == newest).collect();
    let stale = ms.iter().filter(|m| m.sb.events < newest && matches!(m.sb.role, Role::Active(_))).count();
    if stale > 0 {
        notes.push(format!("{stale} member(s) out of date (older event count than {newest}): left out"));
    }
    let Some(r) = fresh.first().map(|m| &m.sb) else {
        return failed(key, disks, Problem::Damaged("no members".into()), notes, None);
    };
    let level = Level::from_md(r.level);
    // While an array shrinks, `raid_disks` is already the new count; the
    // disks leaving it still hold data (places up to raid_disks −
    // delta_disks).
    let shrinking_by = r.reshape.filter(|_| r.reshaping).map_or(0, |x| x.delta_disks.min(0).unsigned_abs() as usize);
    let places = (r.raid_disks as usize).saturating_add(shrinking_by);
    let info = |found: usize| {
        level.map(|level| RaidInfo {
            level,
            found,
            of: places,
            stale,
            name: r.name.clone(),
            version: r.version,
            uuid: uuid.to_string(),
        })
    };
    let Some(level) = level else {
        return failed(key, disks, Problem::Unsupported(format!("md level {}", r.level)), notes, None);
    };
    let shape = |s: &Superblock| {
        let rs = s.reshape.map(|x| (x.position, x.new_level, x.delta_disks, x.new_layout, x.new_chunk, x.backwards));
        (s.level, s.layout, s.chunk, s.raid_disks, s.reshaping, rs)
    };
    for m in &fresh {
        let s = &m.sb;
        if shape(s) != shape(r) {
            return failed(
                key,
                disks,
                Problem::Conflict("members describe the array differently".into()),
                notes,
                info(0),
            );
        }
        if !s.checksum_ok {
            notes.push(format!(
                "a {} superblock fails its checksum; its fields agree with the others",
                s.version.name()
            ));
        }
    }
    let reshape = match (r.reshaping, r.reshape) {
        (false, _) => None,
        (true, Some(rs)) => Some(rs),
        (true, None) => {
            return failed(
                key,
                disks,
                Problem::Unsupported("the array was being reshaped (changing its disks or layout)".into()),
                notes,
                info(0),
            );
        }
    };
    let n = places;
    if r.raid_disks == 0 || n > 256 {
        return failed(key, disks, Problem::Damaged(format!("{n} disks")), notes, None);
    }
    let mut placed: Vec<Option<&Member>> = vec![None; n];
    let mut slots: Vec<Option<SharedSource>> = vec![None; n];
    let mut limits = vec![u64::MAX; n];
    let mut sizes = vec![0u64; n];
    for m in &fresh {
        let Role::Active(role) = m.sb.role else { continue };
        let role = role as usize;
        if role >= n {
            return failed(
                key,
                disks,
                Problem::Conflict(format!("a member claims place {role} of {n}")),
                notes,
                info(0),
            );
        }
        if placed[role].is_some() {
            return failed(key, disks, Problem::Conflict(format!("two members claim place {role}")), notes, info(0));
        }
        placed[role] = Some(m);
        if m.sb.recovering {
            let upto = m.sb.recovery_offset.unwrap_or(0).min(m.sb.data_bytes);
            if reshape.is_some() {
                return failed(
                    key,
                    disks,
                    Problem::Unsupported(
                        "the array was being reshaped while one of its disks was being rebuilt".into(),
                    ),
                    notes,
                    info(0),
                );
            }
            if upto == 0 {
                notes.push(format!("the member in place {role} was being rebuilt from the start; read as missing"));
                continue;
            }
            notes.push(format!(
                "the member in place {role} was being rebuilt; its first {upto} bytes are used, the rest is \
                 rebuilt from the others"
            ));
            limits[role] = upto;
        }
        let data: SharedSource = Arc::new(Slice::new(m.region.source.clone(), m.sb.data_offset, m.sb.data_bytes));
        if data.len() < m.sb.data_bytes {
            notes.push(format!("the member in place {role} is shorter than its superblock says"));
        }
        sizes[role] = m.sb.data_bytes;
        slots[role] = Some(data);
    }
    let found = slots.iter().filter(|s| s.is_some()).count();
    let name = if r.name.is_empty() { uuid.to_string() } else { r.name.clone() };
    let built = match reshape {
        None => {
            let geo = Geometry {
                level,
                layout: r.layout,
                chunk: r.chunk,
                raid_disks: n,
                dev_bytes: r.dev_bytes,
                member_bytes: sizes,
                raid0_layout_known: r.raid0_layout,
            };
            let partial = limits.iter().filter(|&&l| l != u64::MAX).count();
            let whole = found - partial;
            if partial > 0 && n - whole > level.redundancy(n) {
                notes.push(format!(
                    "past where the disk(s) being rebuilt are current, {} of {n} members are missing, more than \
                     the array can spare: that part can't be read",
                    n - whole
                ));
            }
            MdArray::with_limits(geo, slots, limits, name).map(|a| Arc::new(a) as SharedSource)
        }
        Some(rs) => reshaping(r, rs, level, &placed, &mut notes, name),
    };
    match built {
        Ok(a) => {
            if found < n {
                notes.push(format!("{} of {n} members missing; read through the others", n - found));
            }
            Set { key, source: Some(a), raid: info(found).into_iter().collect(), disks, notes, ..Set::default() }
        }
        Err(e) => {
            let p = match e {
                ArrayError::TooFew { found, needed } => Problem::TooFew { found, needed },
                ArrayError::Unsupported(s) => Problem::Unsupported(s),
                ArrayError::Invalid(s) => Problem::Damaged(s),
            };
            failed(key, disks, p, notes, info(found))
        }
    }
}

/// An array in the middle of a reshape of a RAID 4/5/6 within its level,
/// read through both layouts: adding disks, removing them, or keeping
/// them while changing the layout or chunk size (RAID 5 turned into RAID 6
/// is one of these: md first takes the RAID 5 over as a RAID 6 with Q on
/// one more disk, layouts 16–20, then may reshape that into a usual RAID 6
/// layout). `placed[i]` is the member in place `i`; while shrinking, the
/// places past the new count are the disks leaving.
///
/// As `md_p.h` and the kernel's `raid5.c` describe it: `raid_disks` is
/// the new count and `delta_disks` the change, so the old count is
/// `raid_disks − delta_disks`; a reshape to fewer disks always runs
/// backwards (the backwards feature bit is for reshapes that don't change
/// the count, "but going backwards anyway"); the array is as big as the
/// smaller of the two layouts (`raid5_size`: each member's size rounded
/// down to both chunk sizes, times the fewer data disks).
fn reshaping(
    r: &Superblock,
    rs: md::Reshape,
    level: Level,
    placed: &[Option<&Member>],
    notes: &mut Vec<String>,
    name: String,
) -> Result<SharedSource, ArrayError> {
    let unsupported = |s: String| Err(ArrayError::Unsupported(s));
    if rs.new_level != r.level {
        // md changes a level by taking the array over at once (RAID 5 to
        // RAID 6 adds a Q disk, layouts 16–20); a reshape recording a level
        // change as well isn't one its documentation describes.
        return unsupported(format!("the array was being changed from md level {} to {}", r.level, rs.new_level));
    }
    if !matches!(level, Level::Raid4 | Level::Raid5 | Level::Raid6) {
        return unsupported(format!("the {level} array was being reshaped (only RAID 4/5/6 reshapes are read)"));
    }
    let n_new = r.raid_disks as usize;
    let n_old = i64::try_from(n_new).ok().and_then(|n| n.checked_sub(i64::from(rs.delta_disks)));
    let n_old = n_old.and_then(|k| usize::try_from(k).ok()).filter(|&k| k >= 2 && k <= placed.len());
    let Some(n_old) = n_old else {
        return Err(ArrayError::Invalid(format!("a reshape changing {n_new} disks by {}", rs.delta_disks)));
    };
    if n_new < 2 || n_new.max(n_old) != placed.len() {
        return Err(ArrayError::Invalid(format!("a reshape from {n_old} to {n_new} disks")));
    }
    let backwards = rs.backwards || rs.delta_disks < 0;
    let mut old: Vec<Option<SharedSource>> = vec![None; n_old];
    let mut new: Vec<Option<SharedSource>> = vec![None; n_new];
    for (i, m) in placed.iter().enumerate() {
        let Some(m) = m else { continue };
        let sb = &m.sb;
        let src = &m.region.source;
        if i < n_old {
            old[i] = Some(Arc::new(Slice::new(src.clone(), sb.data_offset, sb.data_bytes)));
        }
        if i >= n_new {
            continue;
        }
        let start = i128::from(sb.data_offset) + i128::from(sb.reshape.map_or(0, |x| x.new_offset));
        let start = u64::try_from(start).ok().filter(|&s| s < src.len());
        let Some(start) = start else {
            return Err(ArrayError::Invalid(format!("the member in place {i} has its new data offset outside it")));
        };
        new[i] = Some(Arc::new(Slice::new(src.clone(), start, src.len() - start)));
    }
    let geo = |n: usize, layout: u32, chunk: u64| Geometry {
        level,
        layout,
        chunk,
        raid_disks: n,
        dev_bytes: r.dev_bytes,
        member_bytes: vec![r.dev_bytes; n],
        raid0_layout_known: false,
    };
    let old = MdArray::new(geo(n_old, r.layout, r.chunk), old, format!("{name} (before the reshape)"))?;
    let new = MdArray::new(geo(n_new, rs.new_layout, rs.new_chunk), new, format!("{name} (after the reshape)"))?;
    let parity = if level == Level::Raid6 { 2 } else { 1 };
    let fewer = n_old.min(n_new).saturating_sub(parity) as u64;
    let mut per = r.dev_bytes;
    for c in [r.chunk, rs.new_chunk] {
        per = per.checked_div(c).map_or(0, |k| k * c);
    }
    let len = per.checked_mul(fewer).ok_or_else(|| ArrayError::Invalid("size".into()))?;
    let done = if backwards { len.saturating_sub(rs.position) } else { rs.position };
    let Some(a) = reshape::Reshaping::new(old, new, rs.position, backwards, len) else {
        return Err(ArrayError::Invalid(format!("reshape position {} in an array of {len} bytes", rs.position)));
    };
    let what = if n_old == n_new {
        format!("a reshape of its {n_new} disks to a new layout or chunk size")
    } else {
        format!("a reshape from {n_old} to {n_new} disks")
    };
    notes.push(format!(
        "{what} was under way ({}% done{}); each part is read from the layout it was in",
        done.saturating_mul(100).checked_div(len).unwrap_or(0),
        if backwards { ", from the end" } else { "" }
    ));
    if rs.new_offset == 0 {
        notes.push(
            "the reshape moved data in place: stripes being moved at the moment it stopped may only be in \
             mdadm's backup file, which Foundling doesn't read"
                .into(),
        );
    }
    Ok(Arc::new(a))
}

fn failed(key: String, disks: Vec<usize>, problem: Problem, notes: Vec<String>, raid: Option<RaidInfo>) -> Set {
    Set {
        key,
        aliases: Vec::new(),
        source: None,
        problem: Some(problem),
        raid: raid.into_iter().collect(),
        lvm: None,
        disks,
        swap: false,
        notes,
        btrfs: None,
        firmware: None,
    }
}

struct Pv {
    label: lvm::PvLabel,
    source: SharedSource,
    array: Option<usize>,
    disks: Vec<usize>,
    vg: Option<lvm::Vg>,
}

/// Volume groups from the PVs found at `places` (source, the array it's
/// on, its disks). Returns the sets and which arrays they consumed.
fn assemble_lvm(places: &[(SharedSource, Option<usize>, Vec<usize>)], arrays: &[Set]) -> (Vec<Set>, BTreeSet<usize>) {
    let mut pvs: Vec<Pv> = Vec::new();
    for (src, array, disks) in places {
        let Some(label) = lvm::probe_label(&**src) else { continue };
        if pvs.iter().any(|p| p.label.uuid == label.uuid) {
            log::info!("lvm: physical volume {} seen twice; using the first", label.uuid);
            continue;
        }
        let mut vg: Option<lvm::Vg> = None;
        for text in lvm::read_metadata(&**src, &label) {
            match lvm::parse_vg(&text) {
                Ok(v) if vg.as_ref().is_none_or(|o| v.seqno > o.seqno) => vg = Some(v),
                Ok(_) => {}
                Err(e) => log::info!("lvm: physical volume {}: metadata unreadable: {e}", label.uuid),
            }
        }
        log::debug!(
            "lvm: physical volume {} (crc ok {}), volume group {:?}",
            label.uuid,
            label.crc_ok,
            vg.as_ref().map(|v| (&v.name, v.seqno))
        );
        pvs.push(Pv { label, source: src.clone(), array: *array, disks: disks.clone(), vg });
    }
    // Volume groups by id, with their newest metadata.
    let mut vgs: BTreeMap<String, lvm::Vg> = BTreeMap::new();
    for p in &pvs {
        if let Some(v) = &p.vg
            && vgs.get(&v.id).is_none_or(|o| v.seqno > o.seqno)
        {
            vgs.insert(v.id.clone(), v.clone());
        }
    }
    let mut used_arrays = BTreeSet::new();
    let mut out = Vec::new();
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    for vg in vgs.values() {
        let mut map: HashMap<String, Option<SharedSource>> = HashMap::new();
        let mut aliases = Vec::new();
        let mut disks = Vec::new();
        let mut raid = Vec::new();
        let mut missing = 0;
        let mut firmware: Option<Firmware> = None;
        let mut notes = Vec::new();
        for r in &vg.pvs {
            match pvs.iter().find(|p| p.label.uuid == r.id) {
                Some(p) => {
                    claimed.insert(p.label.uuid.clone());
                    map.insert(r.name.clone(), Some(p.source.clone()));
                    aliases.push(format!("pv-{}", p.label.uuid.to_ascii_lowercase()));
                    disks.extend(p.disks.iter().copied());
                    if let Some(a) = p.array
                        && used_arrays.insert(a)
                    {
                        aliases.push(arrays[a].key.clone());
                        aliases.extend(arrays[a].aliases.iter().cloned());
                        raid.extend(arrays[a].raid.iter().cloned());
                        notes.extend(arrays[a].notes.iter().cloned());
                        firmware = firmware.or(arrays[a].firmware);
                    }
                }
                None => {
                    missing += 1;
                    map.insert(r.name.clone(), None);
                }
            }
        }
        if missing > 0 {
            notes.push(format!("{missing} of {} physical volumes missing: what they held is unreadable", vg.pvs.len()));
        }
        disks.sort_unstable();
        disks.dedup();
        let b = lvm::Builder::new(vg, map);
        let mut info = LvmInfo { vg: vg.name.clone(), pvs: vg.pvs.len(), missing_pvs: missing, ..LvmInfo::default() };
        let mut vols: Vec<(String, SharedSource)> = Vec::new();
        for lv in vg.lvs.iter().filter(|l| l.visible) {
            match b.build(&lv.name) {
                Ok(s) => {
                    for n in s.notes() {
                        if !notes.contains(n) {
                            notes.push(n.clone());
                        }
                    }
                    info.volumes.push(lv.name.clone());
                    vols.push((lv.name.clone(), Arc::new(s)));
                }
                // A thin or cache pool: what it holds is read instead.
                Err(lvm::LvProblem::Holder(why)) => {
                    log::debug!("lvm: volume group {}: volume {}: {why}", vg.name, lv.name);
                }
                Err(e) => {
                    log::info!("lvm: volume group {}: volume {} not read: {e}", vg.name, lv.name);
                    info.skipped.push((lv.name.clone(), e.to_string()));
                }
            }
        }
        let (source, problem): (Option<SharedSource>, _) = match vols.len() {
            0 => (
                None,
                Some(match info.skipped.first() {
                    Some((_, why)) => Problem::Unsupported(why.clone()),
                    None => Problem::Damaged("the volume group has no volumes".into()),
                }),
            ),
            1 => (vols.pop().map(|(_, s)| s), None),
            _ => (Some(Arc::new(gpt::VolumesDisk::new(vg.name.clone(), vols)) as SharedSource), None),
        };
        out.push(Set {
            key: format!("lvm-{}", vg.id.to_ascii_lowercase()),
            aliases,
            source,
            problem,
            raid,
            lvm: Some(info),
            disks,
            swap: false,
            notes,
            btrfs: None,
            firmware,
        });
    }
    // A PV whose volume group's metadata is nowhere to be read.
    for p in pvs.iter().filter(|p| !claimed.contains(&p.label.uuid)) {
        let mut aliases = Vec::new();
        let mut raid = Vec::new();
        if let Some(a) = p.array
            && used_arrays.insert(a)
        {
            aliases.push(arrays[a].key.clone());
            raid.extend(arrays[a].raid.iter().cloned());
        }
        let firmware = p.array.and_then(|a| arrays[a].firmware);
        out.push(Set {
            key: format!("pv-{}", p.label.uuid.to_ascii_lowercase()),
            aliases,
            source: None,
            problem: Some(Problem::Damaged("the LVM metadata can't be read".into())),
            raid,
            lvm: Some(LvmInfo { pvs: 1, ..LvmInfo::default() }),
            disks: p.disks.clone(),
            swap: false,
            notes: Vec::new(),
            btrfs: None,
            firmware,
        });
    }
    (out, used_arrays)
}
