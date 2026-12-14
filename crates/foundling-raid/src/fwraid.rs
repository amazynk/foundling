//! Firmware ("fake") RAID: volumes that a motherboard's or controller's
//! firmware made, described by metadata at the end of each member disk —
//! Intel's IMSM ([`imsm`]) and SNIA's DDF ([`ddf`]). Disks are grouped by
//! their container (IMSM family, DDF header GUID), the newest copy of the
//! metadata wins (disks with an older one are left out and counted, as
//! for md), members are placed by their position in the volume's map, and
//! each RAID 0/1/5/10 volume is read through [`MdArray`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use foundling_block::{BlockSource, SharedSource, Slice};

use crate::array::{ArrayError, Geometry, Level, MdArray};
use crate::lvm::rotating::{N_RESTART, Rotating, ZERO_RESTART};
use crate::spanned::{self, Spanned};
use crate::{Disk, Firmware, Problem, RaidInfo, Set, Version, ddf, imsm};

/// What the firmware metadata on a set of disks describes.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub sets: Vec<Set>,
    /// Disks that hold firmware RAID metadata: none of their regions is
    /// also an md member or LVM PV of its own.
    pub members: BTreeSet<usize>,
}

/// Look for IMSM and DDF members among `disks`; `serials[i]` is disk
/// `i`'s serial number, when known (IMSM needs it to tell disks apart).
pub(crate) fn find(disks: &[Disk], serials: &[Option<String>]) -> Found {
    let mut out = Found::default();
    let mut imsm_groups: BTreeMap<u32, Vec<(usize, imsm::Mpb)>> = BTreeMap::new();
    let mut ddf_groups: BTreeMap<[u8; 24], Vec<(usize, ddf::DdfDisk)>> = BTreeMap::new();
    for (i, d) in disks.iter().enumerate() {
        if let Some(m) = imsm::probe(&*d.source) {
            log::debug!(
                "imsm: {}: MPB {} of family {:08x}, generation {}, checksum ok {}, {} disks, {} volumes",
                d.name,
                m.version,
                m.family,
                m.generation,
                m.checksum_ok,
                m.disks.len(),
                m.volumes.len()
            );
            if m.checksum_ok {
                out.members.insert(i);
                imsm_groups.entry(m.family).or_default().push((i, m));
                continue;
            }
            log::info!("imsm: {}: Intel RAID metadata that fails its checksum: ignored", d.name);
        }
        if let Some(x) = ddf::probe(&*d.source) {
            log::debug!(
                "ddf: {}: configuration {}, sequence {}, disk reference {:08x}, {} virtual disks",
                d.name,
                ddf::guid_hex(&x.header.guid),
                x.header.seq,
                x.pd_ref,
                x.vds.len()
            );
            out.members.insert(i);
            ddf_groups.entry(x.header.guid).or_default().push((i, x));
        }
    }
    for (family, group) in &imsm_groups {
        out.sets.extend(imsm_family(*family, group, disks, serials));
    }
    for (guid, group) in &ddf_groups {
        out.sets.extend(ddf_container(guid, group, disks));
    }
    out
}

fn too_few_or(e: ArrayError) -> Problem {
    match e {
        ArrayError::TooFew { found, needed } => Problem::TooFew { found, needed },
        ArrayError::Unsupported(s) => Problem::Unsupported(s),
        ArrayError::Invalid(s) => Problem::Damaged(s),
    }
}

fn failed_set(
    key: String,
    aliases: Vec<String>,
    disks: Vec<usize>,
    problem: Problem,
    notes: Vec<String>,
    raid: Option<RaidInfo>,
    fw: Firmware,
) -> Set {
    Set {
        key,
        aliases,
        problem: Some(problem),
        raid: raid.into_iter().collect(),
        disks,
        notes,
        firmware: Some(fw),
        ..Set::default()
    }
}

// ---------------------------------------------------------------------------
// IMSM

/// Every volume of one IMSM family.
fn imsm_family(family: u32, group: &[(usize, imsm::Mpb)], disks: &[Disk], serials: &[Option<String>]) -> Vec<Set> {
    let newest = group.iter().map(|(_, m)| m.generation).max().unwrap_or(0);
    let fresh: Vec<&(usize, imsm::Mpb)> = group.iter().filter(|(_, m)| m.generation == newest).collect();
    let stale = group.len() - fresh.len();
    let mut all_disks: Vec<usize> = group.iter().map(|(i, _)| *i).collect();
    all_disks.sort_unstable();
    let Some((_, mpb)) = fresh.first().copied() else { return Vec::new() };
    let mut notes = Vec::new();
    if stale > 0 {
        notes.push(format!("{stale} disk(s) with older metadata (generation below {newest}): left out"));
    }
    if fresh.iter().any(|(_, m)| m != mpb) {
        notes.push("disks with the same generation carry different metadata; the first one's is used".into());
    }

    // Which disk is which: by serial number, then by size, then the one left.
    let t = mpb.disks.len();
    let mut place: Vec<Option<usize>> = vec![None; t];
    let mut unplaced: Vec<usize> = Vec::new();
    for &&(d, _) in &fresh {
        let serial = serials.get(d).and_then(Option::as_deref);
        let hits: Vec<usize> = match serial {
            Some(s) => (0..t).filter(|&k| imsm::serial_matches(s, &mpb.disks[k].serial)).collect(),
            None => Vec::new(),
        };
        match hits.as_slice() {
            [k] if place[*k].is_none() => place[*k] = Some(d),
            _ => unplaced.push(d),
        }
    }
    let mut by_size = Vec::new();
    for &d in &unplaced {
        let sectors = disks[d].source.len() / 512;
        let same: Vec<&usize> = unplaced.iter().filter(|&&e| disks[e].source.len() / 512 == sectors).collect();
        let cands: Vec<usize> =
            (0..t).filter(|&k| place[k].is_none() && mpb.disks[k].total_blocks == sectors).collect();
        if same.len() == 1 && cands.len() == 1 {
            by_size.push((cands[0], d));
        }
    }
    for (k, d) in by_size {
        place[k] = Some(d);
        unplaced.retain(|&e| e != d);
        notes.push(format!("a disk was placed by its size ({} sectors)", mpb.disks[k].total_blocks));
    }
    let open: Vec<usize> = (0..t).filter(|&k| place[k].is_none()).collect();
    if let ([d], [k]) = (unplaced.as_slice(), open.as_slice()) {
        place[*k] = Some(*d);
        notes.push("a disk was placed as the only one left over".into());
        unplaced.clear();
    }
    if !unplaced.is_empty() {
        notes.push(format!("{} disk(s) couldn't be matched to the metadata by serial number", unplaced.len()));
    }

    let mut out = Vec::new();
    for (vi, vol) in mpb.volumes.iter().enumerate() {
        let key = format!("imsm-{family:08x}-{vi}");
        let aliases = vec![format!("imsm-{family:08x}")];
        let mut notes = notes.clone();
        let fail = |p: Problem, notes: Vec<String>, raid: Option<RaidInfo>| {
            failed_set(key.clone(), aliases.clone(), all_disks.clone(), p, notes, raid, Firmware::Imsm)
        };
        let Some(map) = vol.maps.first() else {
            out.push(fail(Problem::Damaged("a volume without a map".into()), notes, None));
            continue;
        };
        let n = usize::from(map.num_members);
        let level = match (map.raid_level, n) {
            (0, 1..) => Level::Raid0,
            (1, 2) => Level::Raid1,
            (1, 4) | (10, 4) => Level::Raid10,
            (5, 3..) => Level::Raid5,
            (l, n) => {
                let p = Problem::Unsupported(format!("IMSM RAID level {l} with {n} disks"));
                out.push(fail(p, notes, None));
                continue;
            }
        };
        let info = |found: usize| RaidInfo {
            level,
            found,
            of: n,
            stale,
            name: vol.name.clone(),
            version: Version::Imsm,
            uuid: format!("{family:08x}"),
        };
        // A migration: a rebuild, repair or verify keeps the layout; an
        // initialisation leaves parity and copies unfinished; anything
        // else (level, size, disk or strip changes) moves data around.
        let mut init = map.map_state == imsm::MAP_UNINITIALIZED;
        if vol.migr_state != 0 {
            let same = vol.maps.get(1).is_some_and(|m| m.shape() == map.shape());
            match vol.migr_type {
                imsm::MIGR_REBUILD | imsm::MIGR_REPAIR | imsm::MIGR_VERIFY if same => {
                    notes.push(
                        "the volume was being rebuilt or checked; the disk being rebuilt is read as missing".into(),
                    );
                }
                imsm::MIGR_INIT if same => init = true,
                t => {
                    let p = Problem::Unsupported(format!(
                        "the volume was in the middle of a migration (type {t}: changing its RAID level, size, \
                         disks or strip size); Foundling doesn't read a volume mid-migration"
                    ));
                    out.push(fail(p, notes, Some(info(0))));
                    continue;
                }
            }
        }
        if map.ord.len() != n || n > 64 {
            out.push(fail(Problem::Damaged(format!("a map of {n} members")), notes, Some(info(0))));
            continue;
        }
        let strip = u64::from(map.blocks_per_strip) * 512;
        let data_disks = match level {
            Level::Raid0 => n,
            Level::Raid1 => 1,
            Level::Raid10 => n / 2,
            _ => n - 1,
        } as u64;
        let size = vol.size.checked_mul(512);
        let dev = size.map(|s| {
            let per = s.div_ceil(data_disks);
            if level == Level::Raid1 || strip == 0 { per } else { per.div_ceil(strip).saturating_mul(strip) }
        });
        let start = map.pba_of_lba0.checked_mul(512);
        let (Some(size), Some(dev), Some(start)) = (size, dev, start) else {
            out.push(fail(Problem::Damaged("sizes out of range".into()), notes, Some(info(0))));
            continue;
        };
        if level != Level::Raid1 && strip == 0 {
            out.push(fail(Problem::Damaged("a strip size of 0".into()), notes, Some(info(0))));
            continue;
        }
        if dev > map.blocks_per_member.saturating_mul(512) {
            out.push(fail(
                Problem::Damaged("the volume is bigger than the space it has on its disks".into()),
                notes,
                Some(info(0)),
            ));
            continue;
        }
        let mut members: Vec<Option<SharedSource>> = vec![None; n];
        let mut unknown: Vec<usize> = Vec::new();
        let mut damaged = false;
        for (slot, &ord) in map.ord.iter().enumerate() {
            let k = (ord & 0x00ff_ffff) as usize;
            let Some(entry) = mpb.disks.get(k) else {
                damaged = true;
                break;
            };
            if entry.status & imsm::DISK_FAILED != 0 {
                notes.push(format!("member {slot} is marked failed: read as missing"));
                continue;
            }
            if ord & imsm::ORD_REBUILD != 0 {
                notes.push(format!("member {slot} was being rebuilt: read as missing"));
                continue;
            }
            match place[k] {
                Some(d) => {
                    let src = &disks[d].source;
                    let m: SharedSource = Arc::new(Slice::new(src.clone(), start, dev));
                    if m.len() < dev {
                        notes.push(format!("member {slot} is shorter than the volume needs"));
                    }
                    members[slot] = Some(m);
                }
                None if !unplaced.is_empty() => unknown.push(slot),
                None => {}
            }
        }
        if damaged {
            out.push(fail(Problem::Damaged("a map names a disk the table doesn't have".into()), notes, Some(info(0))));
            continue;
        }
        if !unknown.is_empty() {
            if level == Level::Raid1 {
                // Mirrors: any copy will do.
                let mut spare = unplaced.iter();
                // Only places of disks not known to be failed or rebuilding.
                for &slot in &unknown {
                    if let Some(&d) = spare.next() {
                        members[slot] = Some(Arc::new(Slice::new(disks[d].source.clone(), start, dev)));
                    }
                }
            } else {
                let found = members.iter().filter(|m| m.is_some()).count();
                let p = Problem::Unsupported(
                    "can't tell which disk is which: Intel RAID records the disks by serial number, and those \
                     of some disks here aren't known or don't match"
                        .into(),
                );
                out.push(fail(p, notes, Some(info(found))));
                continue;
            }
        }
        let found = members.iter().filter(|m| m.is_some()).count();
        if init && found < n && level != Level::Raid0 {
            let p = Problem::Unsupported(
                "the volume was still being initialised, so a missing disk can't be rebuilt from the others".into(),
            );
            out.push(fail(p, notes, Some(info(found))));
            continue;
        }
        let geo = Geometry {
            level,
            layout: match level {
                Level::Raid10 => 0x102,
                // Intel's RAID 5: parity rotating from the last disk to the
                // first, data restarting on the first disk each stripe
                // (md's left-asymmetric).
                _ => 0,
            },
            chunk: if level == Level::Raid1 { 0 } else { strip },
            raid_disks: n,
            dev_bytes: dev,
            member_bytes: vec![dev; n],
            raid0_layout_known: false,
        };
        let name = if vol.name.is_empty() { key.clone() } else { vol.name.clone() };
        match MdArray::new(geo, members, name) {
            Ok(a) => {
                if found < n {
                    notes.push(format!("{} of {n} disks missing; read through the others", n - found));
                }
                let len = a.len().min(size);
                if a.len() < size {
                    notes.push(format!("the volume says {size} bytes; {len} are laid out on its disks"));
                }
                let src: SharedSource = Arc::new(Slice::new(Arc::new(a), 0, len));
                out.push(Set {
                    key: key.clone(),
                    aliases: aliases.clone(),
                    source: Some(src),
                    raid: vec![info(found)],
                    disks: all_disks.clone(),
                    notes,
                    firmware: Some(Firmware::Imsm),
                    ..Set::default()
                });
            }
            Err(e) => out.push(fail(too_few_or(e), notes, Some(info(found)))),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DDF

/// How a basic VD's data is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DdfKind {
    /// md's own arithmetic: this level and layout.
    Md(Level, u32),
    /// RAID 6 in a rotating layout (md's layout 8 or 9).
    Raid6(u32),
    /// RAID 5E: RAID 5 in md layout `.0`, hot space at the end of each
    /// extent (DDF 1.2 section 4.2.11–13).
    Raid5e(u32),
    /// RAID 5EE with this qualifier: a hot spare strip in every stripe.
    Raid5ee(u8),
}

impl DdfKind {
    /// The level shown.
    fn level(self) -> Level {
        match self {
            Self::Md(l, _) => l,
            Self::Raid6(_) => Level::Raid6,
            Self::Raid5e(_) | Self::Raid5ee(_) => Level::Raid5,
        }
    }

    /// Hot space a controller rebuilds into, re-striping the data, once
    /// a disk fails.
    fn hot_space(self) -> bool {
        matches!(self, Self::Raid5e(_) | Self::Raid5ee(_))
    }
}

/// RAID 5's qualifiers as md layouts: rotating parity 0 / N with data
/// restart, N with data continuation.
fn raid5_layout(rlq: u8) -> Option<u32> {
    match rlq {
        0 => Some(1),
        2 => Some(0),
        3 => Some(2),
        _ => None,
    }
}

/// How a basic VD's primary RAID level and qualifier map onto a reader.
fn ddf_level(prl: u8, rlq: u8, n: usize) -> Result<DdfKind, String> {
    Ok(match (prl, rlq) {
        (ddf::PRL_RAID0, 0) => DdfKind::Md(Level::Raid0, 0),
        (ddf::PRL_RAID1, 0 | 1) => DdfKind::Md(Level::Raid1, 0),
        // Parity on the first extent: md's RAID 5 "parity first".
        (ddf::PRL_RAID4, 0) => DdfKind::Md(Level::Raid5, 4),
        (ddf::PRL_RAID4, 1) => DdfKind::Md(Level::Raid4, 0),
        (ddf::PRL_RAID5, q) if raid5_layout(q).is_some() => DdfKind::Md(Level::Raid5, raid5_layout(q).unwrap_or(0)),
        // Integrated adjacent / offset stripe mirroring.
        (ddf::PRL_RAID1E, 0) => DdfKind::Md(Level::Raid10, 0x102),
        (ddf::PRL_RAID1E, 1) => DdfKind::Md(Level::Raid10, 0x1_0201),
        (ddf::PRL_CONCAT, _) | (ddf::PRL_SINGLE, _) => DdfKind::Md(Level::Linear, 0),
        // Rotating parity 0 / N with data restart (DDF 1.2 section
        // 4.2.19–20): P and Q where md's DDF layouts put them, Q counting
        // each extent by its place.
        (ddf::PRL_RAID6, 1) => DdfKind::Raid6(ZERO_RESTART),
        (ddf::PRL_RAID6, 2) => DdfKind::Raid6(N_RESTART),
        (ddf::PRL_RAID6, q) => {
            // RLQ 3 is "vendor specific" since the 1.2 errata (2.0's draft
            // defines it in a way that puts data on Q); RLQ 0 isn't defined.
            return Err(format!(
                "DDF RAID 6 with qualifier {q}: the specification leaves that layout to each controller's maker, \
                 so it isn't read"
            ));
        }
        (ddf::PRL_RAID5E, q) if raid5_layout(q).is_some() => DdfKind::Raid5e(raid5_layout(q).unwrap_or(0)),
        (ddf::PRL_RAID5EE, 0 | 2 | 3) => DdfKind::Raid5ee(rlq),
        (ddf::PRL_RAID5E | ddf::PRL_RAID5EE, q) => return Err(format!("DDF RAID 5E/5EE with qualifier {q}")),
        (ddf::PRL_RAID3, _) => return Err("DDF RAID 3".into()),
        (p, q) => return Err(format!("DDF RAID level {p:#04x}, qualifier {q} on {n} disks")),
    })
}

struct Bvd {
    source: Result<SharedSource, Problem>,
    found: usize,
    of: usize,
    strip: u64,
}

/// Every virtual disk of one DDF configuration.
fn ddf_container(guid: &[u8; 24], group: &[(usize, ddf::DdfDisk)], disks: &[Disk]) -> Vec<Set> {
    let newest = group.iter().map(|(_, x)| x.header.seq).max().unwrap_or(0);
    let fresh: Vec<&(usize, ddf::DdfDisk)> = group.iter().filter(|(_, x)| x.header.seq == newest).collect();
    let stale = group.len() - fresh.len();
    let mut all_disks: Vec<usize> = group.iter().map(|(i, _)| *i).collect();
    all_disks.sort_unstable();
    let Some((_, reference)) = fresh.first().copied() else { return Vec::new() };
    let mut notes = Vec::new();
    if stale > 0 {
        notes.push(format!("{stale} disk(s) with older metadata (sequence below {newest}): left out"));
    }
    // Each fresh disk by its reference number.
    let mut by_ref: BTreeMap<u32, &(usize, ddf::DdfDisk)> = BTreeMap::new();
    for f in &fresh {
        if by_ref.insert(f.1.pd_ref, f).is_some() {
            notes.push(format!("two disks claim reference {:08x}; the last one is used", f.1.pd_ref));
        }
    }
    let state_of = |r: u32| reference.pds.iter().find(|p| p.reference == r).map(|p| p.state);
    let container = format!("ddf-{}", ddf::guid_hex(guid));
    let mut out = Vec::new();
    for vd in &reference.vds {
        if vd.state & 7 == 2 {
            continue; // deleted
        }
        let key = format!("ddf-{}", ddf::guid_hex(&vd.guid));
        let aliases = vec![container.clone()];
        let mut notes = notes.clone();
        // Its configuration records: the newest of each basic VD, from any disk.
        let mut bvds: BTreeMap<u8, &ddf::VdConfig> = BTreeMap::new();
        for f in &fresh {
            for c in f.1.configs.iter().filter(|c| c.vd_guid == vd.guid) {
                if bvds.get(&c.sec_seq).is_none_or(|o| c.seq > o.seq) {
                    bvds.insert(c.sec_seq, c);
                }
            }
        }
        let fail = |p: Problem, notes: Vec<String>, raid: Option<RaidInfo>| {
            failed_set(key.clone(), aliases.clone(), all_disks.clone(), p, notes, raid, Firmware::Ddf)
        };
        let Some(first) = bvds.values().next().copied() else {
            log::debug!("ddf: virtual disk {key}: none of its disks is here");
            continue;
        };
        let level_of = ddf_level(first.prl, first.rlq, usize::from(first.prim_count));
        let shown = match (&level_of, first.sec_count > 1, first.srl) {
            (Ok(DdfKind::Md(Level::Raid1, _)), true, ddf::SRL_STRIPED) => Level::Raid10,
            (Ok(k), ..) => k.level(),
            (Err(_), ..) if first.prl == ddf::PRL_RAID6 => Level::Raid6,
            (Err(_), ..) => Level::Raid5,
        };
        let info = |found: usize, of: usize| RaidInfo {
            level: shown,
            found,
            of,
            stale,
            name: vd.name.clone(),
            version: Version::Ddf,
            uuid: ddf::guid_hex(&vd.guid),
        };
        if vd.state & 8 != 0 {
            let p = Problem::Unsupported(
                "the virtual disk was being changed (RAID level migration, expansion or a strip size change); \
                 Foundling doesn't read one mid-change"
                    .into(),
            );
            out.push(fail(p, notes, Some(info(0, 0))));
            continue;
        }
        if vd.state & 0x10 != 0 {
            notes.push("the controller marked the virtual disk not consistent (writes may have been cut short)".into());
        }
        let initialised = vd.init & 3 == 2;
        let sec_count = usize::from(first.sec_count.max(1));
        let mut parts: Vec<Option<Bvd>> = Vec::new();
        for s in 0..sec_count {
            parts.push(bvds.get(&(s as u8)).map(|c| {
                ddf_bvd(c, &by_ref, &state_of, disks, initialised, sec_count > 1, reference.block, &mut notes)
            }));
        }
        let found: usize = parts.iter().flatten().map(|b| b.found).sum();
        let of: usize = parts.iter().flatten().map(|b| b.of).sum::<usize>().max(found);
        let vd_bytes = first.vd_size.checked_mul(reference.block);
        let combined: Result<SharedSource, Problem> = if sec_count == 1 {
            match parts.pop().flatten() {
                Some(b) => b.source,
                None => Err(Problem::Damaged("no configuration record".into())),
            }
        } else {
            ddf_secondary(first.srl, parts, &key)
        };
        match (combined, vd_bytes) {
            (Ok(src), Some(vd_bytes)) => {
                if found < of {
                    notes.push(format!("{} of {of} disks missing; read through the others", of - found));
                }
                let len = src.len().min(vd_bytes);
                if src.len() < vd_bytes {
                    notes.push(format!("the virtual disk says {vd_bytes} bytes; {len} are laid out on its disks"));
                }
                out.push(Set {
                    key: key.clone(),
                    aliases: aliases.clone(),
                    source: Some(Arc::new(Slice::new(src, 0, len))),
                    raid: vec![info(found, of)],
                    disks: all_disks.clone(),
                    notes,
                    firmware: Some(Firmware::Ddf),
                    ..Set::default()
                });
            }
            (Ok(_), None) => out.push(fail(Problem::Damaged("size out of range".into()), notes, Some(info(found, of)))),
            (Err(p), _) => out.push(fail(p, notes, Some(info(found, of)))),
        }
    }
    out
}

/// One basic VD, read through [`MdArray`] (or the rotating reader for
/// RAID 6 and RAID 5EE).
#[allow(clippy::too_many_arguments)]
fn ddf_bvd(
    c: &ddf::VdConfig,
    by_ref: &BTreeMap<u32, &(usize, ddf::DdfDisk)>,
    state_of: &dyn Fn(u32) -> Option<u16>,
    disks: &[Disk],
    initialised: bool,
    part_of_more: bool,
    block: u64,
    notes: &mut Vec<String>,
) -> Bvd {
    let n = usize::from(c.prim_count);
    let fail = |p: Problem| Bvd { source: Err(p), found: 0, of: n, strip: 0 };
    if n == 0 || n > c.refs.len() || n > 256 {
        return fail(Problem::Damaged(format!("a basic virtual disk of {n} disks")));
    }
    let kind = match ddf_level(c.prl, c.rlq, n) {
        Ok(k) => k,
        Err(s) => return fail(Problem::Unsupported(s)),
    };
    let level = kind.level();
    if kind.hot_space() && part_of_more {
        // Each part's share of the VD would take in its hot space.
        return fail(Problem::Unsupported("DDF RAID 5E/5EE as one part of a bigger virtual disk".into()));
    }
    if c.strip_shift > 20 {
        return fail(Problem::Damaged(format!("strip size 2^{} blocks", c.strip_shift)));
    }
    let strip = 512u64 << c.strip_shift;
    let mut members: Vec<Option<SharedSource>> = vec![None; n];
    let mut sizes = vec![0u64; n];
    for i in 0..n {
        let r = c.refs[i];
        if r == u32::MAX || r == 0 {
            continue;
        }
        let state = state_of(r).unwrap_or(0);
        if kind.hot_space() && state & (ddf::PD_FAILED | ddf::PD_MISSING | ddf::PD_REBUILDING) != 0 {
            // DDF 1.2 section 4.2.11–16: once a disk fails, the controller
            // re-stripes the data into the hot space as a RAID 5 on the
            // disks left; how far it got isn't recorded.
            return fail(Problem::Unsupported(
                "a DDF RAID 5E/5EE whose controller saw a disk fail: it then moves the data into the hot space, and \
                 how far it got isn't recorded"
                    .into(),
            ));
        }
        if state & (ddf::PD_FAILED | ddf::PD_MISSING) != 0 {
            notes.push(format!("member {i} is marked failed or missing: read as missing"));
            continue;
        }
        if state & ddf::PD_REBUILDING != 0 {
            notes.push(format!("member {i} was being rebuilt: read as missing"));
            continue;
        }
        let Some(&&(d, ref x)) = by_ref.get(&r) else { continue };
        // Its own record says how much of it the BVD uses (concatenations
        // differ per disk).
        let own = x.configs.iter().filter(|o| o.vd_guid == c.vd_guid && o.sec_seq == c.sec_seq).max_by_key(|o| o.seq);
        let blocks = if level == Level::Linear { own.map_or(c.block_count, |o| o.block_count) } else { c.block_count };
        let (Some(start), Some(len)) =
            (c.starts.get(i).and_then(|s| s.checked_mul(x.block)), blocks.checked_mul(x.block))
        else {
            return fail(Problem::Damaged("extent out of range".into()));
        };
        let m: SharedSource = Arc::new(Slice::new(disks[d].source.clone(), start, len));
        if m.len() < len {
            notes.push(format!("member {i} is shorter than its extent"));
        }
        sizes[i] = len;
        members[i] = Some(m);
    }
    let found = members.iter().filter(|m| m.is_some()).count();
    if !initialised && found < n && !matches!(level, Level::Raid0 | Level::Linear) {
        return Bvd {
            source: Err(Problem::Unsupported(
                "the virtual disk was never fully initialised, so a missing disk can't be rebuilt from the others"
                    .into(),
            )),
            found,
            of: n,
            strip,
        };
    }
    let dev = c.block_count.saturating_mul(block);
    let name = ddf::guid_hex(&c.vd_guid);
    let built: Result<SharedSource, ArrayError> = match kind {
        DdfKind::Raid6(layout) => Rotating::new(layout, strip, dev, members, name).map(|a| Arc::new(a) as SharedSource),
        DdfKind::Raid5ee(rlq) => Rotating::raid5ee(rlq, strip, dev, members, name).map(|a| Arc::new(a) as SharedSource),
        DdfKind::Md(_, layout) | DdfKind::Raid5e(layout) => {
            // RAID 5E's data is a RAID 5 at the start of each extent; its
            // hot space lies past the VD's size, which the caller keeps to.
            let geo = Geometry {
                level,
                layout,
                chunk: if matches!(level, Level::Raid1 | Level::Linear) { 0 } else { strip },
                raid_disks: n,
                dev_bytes: dev,
                member_bytes: sizes,
                raid0_layout_known: false,
            };
            MdArray::new(geo, members, name).map(|a| Arc::new(a) as SharedSource)
        }
    };
    match built {
        Ok(a) => Bvd { source: Ok(a), found, of: n, strip },
        Err(e) => Bvd { source: Err(too_few_or(e)), found, of: n, strip },
    }
}

/// Basic VDs combined by the secondary RAID level.
fn ddf_secondary(srl: u8, parts: Vec<Option<Bvd>>, key: &str) -> Result<SharedSource, Problem> {
    let k = parts.len();
    let (level, layout) = match srl {
        ddf::SRL_STRIPED => (Level::Raid0, 0),
        ddf::SRL_CONCAT => (Level::Linear, 0),
        ddf::SRL_MIRRORED => (Level::Raid1, 0),
        ddf::SRL_SPANNED => (Level::Raid0, 0),
        s => return Err(Problem::Unsupported(format!("DDF secondary RAID level {s}"))),
    };
    let strips: BTreeSet<u64> = parts.iter().flatten().map(|b| b.strip).collect();
    let strip = strips.iter().copied().next().unwrap_or(0);
    let mut members: Vec<Option<SharedSource>> = Vec::with_capacity(k);
    let mut part_strips = Vec::with_capacity(k);
    let mut first_problem = None;
    for p in parts {
        part_strips.push(p.as_ref().map_or(0, |b| b.strip));
        match p.map(|b| b.source) {
            Some(Ok(s)) => members.push(Some(s)),
            Some(Err(e)) => {
                first_problem.get_or_insert(e);
                members.push(None);
            }
            None => members.push(None),
        }
    }
    // Spanning, and striping with strips of different sizes: each part's
    // strips in turn (DDF 1.2 section 4.3.1 and 4.3.4). Every part must be
    // here: how many strips a missing one has isn't known.
    if srl == ddf::SRL_SPANNED || (srl == ddf::SRL_STRIPED && strips.len() > 1) {
        let mut ps = Vec::with_capacity(k);
        for (m, strip) in members.into_iter().zip(part_strips) {
            let Some(source) = m else {
                return Err(first_problem.unwrap_or(Problem::TooFew { found: ps.len(), needed: k }));
            };
            ps.push(spanned::Part { source, strip });
        }
        return Spanned::new(ps, srl == ddf::SRL_STRIPED, key.to_string())
            .map(|a| Arc::new(a) as SharedSource)
            .map_err(too_few_or);
    }
    let sizes: Vec<u64> = members.iter().map(|m| m.as_ref().map_or(0, |s| s.len())).collect();
    let dev = sizes.iter().copied().filter(|&s| s > 0).min().unwrap_or(0);
    let geo = Geometry {
        level,
        layout,
        chunk: strip,
        raid_disks: k,
        dev_bytes: dev,
        member_bytes: sizes,
        raid0_layout_known: false,
    };
    MdArray::new(geo, members, key.to_string())
        .map(|a| Arc::new(a) as SharedSource)
        .map_err(|e| first_problem.unwrap_or_else(|| too_few_or(e)))
}
