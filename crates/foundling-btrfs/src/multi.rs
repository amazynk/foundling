//! A Btrfs file system spread over several devices (its own RAID0/1/10,
//! RAID1C3/4 or RAID5/6), put together read-only from the disks found.
//!
//! [`assemble`] reads the superblock on every disk and partition, groups
//! them by file system UUID, keeps one device per device id (those of the
//! newest generation; an out-of-date one is left out and counted) and puts
//! them one after another in a [`MultiDevice`]: the devices that are here
//! first, then a place for each missing one (sized as the chunk tree's
//! device item says). The volume finds them there again by their
//! superblocks (see `volume::layout`), so it reads any device's stripes.
//!
//! A missing device's place reads what it held where RAID5/6 parity can
//! rebuild it, and so does an unreadable area of a device that's here;
//! everything else there fails to read. Nothing is ever written.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, Slice, check_bounds};
use foundling_raid::{BtrfsInfo, Disk, Level, Set};

use crate::chunk::{Kind, Slot, bg};
use crate::sb::{self, Superblock};
use crate::volume::{layout, load_devices};

/// One full-stripe layout of a RAID5/6 chunk, by slot.
#[derive(Debug, Clone)]
struct ParityChunk {
    /// (slot index, offset on that device) of each stripe.
    stripes: Vec<(usize, u64)>,
    stripe_len: u64,
    /// Bytes each stripe holds.
    per_dev: u64,
    parity: u64,
}

/// A RAID5/6 chunk by device id: (stripes as (devid, offset), stripe
/// length, bytes per stripe, parity stripes).
type ParityByDevid = (Vec<(u64, u64)>, u64, u64, u64);

#[derive(Debug, Clone)]
struct Place {
    devid: u64,
    slot: Slot,
    source: Option<SharedSource>,
}

/// The devices of one Btrfs file system, one after another, read as one
/// source.
#[derive(Debug)]
pub struct MultiDevice {
    name: String,
    /// By base.
    places: Vec<Place>,
    parity: Vec<ParityChunk>,
    len: u64,
    sector: u32,
}

impl MultiDevice {
    /// The devices `here` (devid, size, source), placed in that order, and
    /// places for `missing` (devid, size) after them.
    fn new(name: String, here: &[(u64, u64, SharedSource)], missing: &[(u64, u64)]) -> Self {
        let sizes: Vec<(u64, u64)> = here.iter().map(|&(d, s, _)| (d, s)).collect();
        let slots = layout(&sizes, missing, u64::MAX);
        let mut places: Vec<Place> = slots
            .iter()
            .map(|(&devid, &slot)| Place {
                devid,
                slot,
                source: here.iter().find(|h| h.0 == devid).map(|h| h.2.clone()),
            })
            .collect();
        places.sort_by_key(|p| p.slot.base);
        let len = places.iter().map(|p| p.slot.base.saturating_add(p.slot.len)).max().unwrap_or(0);
        let sector = here.iter().map(|h| h.2.sector_size()).max().unwrap_or(512).max(512);
        Self { name, places, parity: Vec::new(), len, sector }
    }

    /// RAID5/6 chunks: (stripes as (devid, offset), stripe length, bytes
    /// per stripe, parity stripes).
    fn set_parity(&mut self, chunks: &[ParityByDevid]) {
        let slot_of: BTreeMap<u64, usize> = self.places.iter().enumerate().map(|(i, p)| (p.devid, i)).collect();
        self.parity = chunks
            .iter()
            .filter_map(|(stripes, stripe_len, per_dev, parity)| {
                let stripes: Option<Vec<(usize, u64)>> =
                    stripes.iter().map(|&(d, o)| slot_of.get(&d).map(|&i| (i, o))).collect();
                Some(ParityChunk { stripes: stripes?, stripe_len: *stripe_len, per_dev: *per_dev, parity: *parity })
            })
            .collect();
    }

    /// How many devices are here.
    pub fn present(&self) -> usize {
        self.places.iter().filter(|p| p.source.is_some()).count()
    }

    /// How many are missing.
    pub fn missing(&self) -> usize {
        self.places.len() - self.present()
    }

    fn unreadable(&self, offset: u64) -> ReadError {
        ReadError::Io {
            offset,
            source: io::Error::new(io::ErrorKind::InvalidData, "on a Btrfs device that isn't here"),
        }
    }

    /// Read `buf` from device `i` at `off`, directly.
    fn direct(&self, i: usize, off: u64, buf: &mut [u8]) -> bool {
        match self.places.get(i).and_then(|p| p.source.as_ref()) {
            Some(s) => s.read_at(off, buf).is_ok(),
            None => false,
        }
    }

    /// Rebuild what device `i` holds at `off` from RAID5/6 parity: fills
    /// up to the end of its stripe element; returns how many bytes.
    fn rebuild(&self, i: usize, off: u64, buf: &mut [u8]) -> Option<usize> {
        for c in &self.parity {
            let n = c.stripes.len() as u64;
            let Some(j) = c.stripes.iter().position(|&(slot, start)| {
                slot == i && start <= off && off.checked_sub(start).is_some_and(|r| r < c.per_dev)
            }) else {
                continue;
            };
            let rel = off - c.stripes[j].1;
            let (row, within) = (rel / c.stripe_len, rel % c.stripe_len);
            let len = buf.len().min(usize::try_from(c.stripe_len - within).ok()?);
            let data = n.checked_sub(c.parity)?;
            // Stripe `j` holds piece (j - row) mod n of this full stripe:
            // data pieces first, then P, then Q.
            let role = |j: usize| (j as u64 + n - row % n) % n;
            let mut blocks: Vec<Option<Vec<u8>>> = vec![None; n as usize];
            for (k, &(slot, start)) in c.stripes.iter().enumerate() {
                if k == j {
                    continue;
                }
                let at = start.checked_add(row.checked_mul(c.stripe_len)?)?.checked_add(within)?;
                let mut b = vec![0u8; len];
                if self.direct(slot, at, &mut b) {
                    blocks[role(k) as usize] = Some(b);
                }
            }
            if role(j) >= data {
                // The parity this device held: computed again from every
                // data block of the stripe, or not at all.
                let d: Option<Vec<&[u8]>> = blocks[..data as usize].iter().map(|b| b.as_deref()).collect();
                let d = d?;
                let out = &mut buf[..len];
                out.fill(0);
                let q = role(j) > data;
                for (k, b) in d.iter().enumerate() {
                    foundling_raid::gf::mul_acc(out, b, if q { foundling_raid::gf::pow2(k) } else { 1 });
                }
                return Some(len);
            }
            let views: Vec<Option<&[u8]>> = blocks[..data as usize].iter().map(|b| b.as_deref()).collect();
            let p = blocks.get(data as usize).and_then(|b| b.as_deref());
            let q = if c.parity > 1 { blocks.get(data as usize + 1).and_then(|b| b.as_deref()) } else { None };
            if foundling_raid::parity::rebuild(&views, p, q, role(j) as usize, &mut buf[..len]) {
                return Some(len);
            }
            return None;
        }
        None
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let i =
            self.places.partition_point(|p| p.slot.base <= off).checked_sub(1).ok_or_else(|| self.unreadable(off))?;
        let p = &self.places[i];
        let dev = off - p.slot.base;
        if dev >= p.slot.len {
            return Err(self.unreadable(off)); // between devices
        }
        let n = buf.len().min(usize::try_from(p.slot.len - dev).unwrap_or(usize::MAX));
        if self.direct(i, dev, &mut buf[..n]) {
            return Ok(n);
        }
        // Missing, or a bad area: rebuild piece by piece.
        let mut done = 0;
        while done < n {
            match self.rebuild(i, dev + done as u64, &mut buf[done..n]) {
                Some(k) if k > 0 => done += k,
                _ if done > 0 => return Ok(done),
                _ => {
                    return Err(match &p.source {
                        Some(s) => s.read_at(dev, &mut buf[..n]).err().unwrap_or_else(|| self.unreadable(off)),
                        None => self.unreadable(off),
                    });
                }
            }
        }
        Ok(n)
    }
}

impl BlockSource for MultiDevice {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            let n = self.piece(offset + pos as u64, &mut buf[pos..])?;
            if n == 0 {
                return Err(self.unreadable(offset + pos as u64));
            }
            pos += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("Btrfs file system {} ({} devices, {} missing)", self.name, self.places.len(), self.missing())
    }
}

/// A Btrfs device found on a disk or partition.
struct Found {
    disk: usize,
    source: SharedSource,
    sb: Superblock,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Whether `disk` (or one of its partitions) holds one device of a Btrfs
/// file system that spans several.
pub fn is_member(disk: &Disk) -> bool {
    let mut regions: Vec<SharedSource> = vec![disk.source.clone()];
    for p in foundling_part::read_tables(&*disk.source).partitions {
        if p.len > 0 && p.offset > 0 && p.offset < disk.source.len() {
            regions.push(Arc::new(Slice::new(disk.source.clone(), p.offset, p.len)));
        }
    }
    regions.iter().any(|r| {
        let (sbs, _) = sb::read_all(&**r, 0, r.len());
        sbs.iter().any(|s| s.at == sb::COPIES[0] && s.num_devices > 1)
    })
}

/// Every Btrfs file system on `disks` that spans several devices, put
/// together, when at least two of its devices are here. (A file system
/// with one device here is read from that device as it is.)
pub fn assemble(disks: &[Disk]) -> Vec<Set> {
    let mut found: Vec<Found> = Vec::new();
    for (i, d) in disks.iter().enumerate() {
        let mut regions: Vec<SharedSource> = vec![d.source.clone()];
        for p in foundling_part::read_tables(&*d.source).partitions {
            if p.len > 0 && p.offset > 0 && p.offset < d.source.len() {
                regions.push(Arc::new(Slice::new(d.source.clone(), p.offset, p.len)));
            }
        }
        for r in regions {
            let (sbs, _) = sb::read_all(&*r, 0, r.len());
            let Some(s) = sbs.into_iter().find(|s| s.at == sb::COPIES[0]) else { continue };
            if s.num_devices > 1 && s.dev_total_bytes > 0 {
                log::debug!(
                    "btrfs: {}: device {} of file system {} (generation {}, {} devices)",
                    d.name,
                    s.devid,
                    hex(&s.fsid),
                    s.generation,
                    s.num_devices
                );
                found.push(Found { disk: i, source: r, sb: s });
            }
        }
    }
    let mut groups: BTreeMap<[u8; 16], Vec<Found>> = BTreeMap::new();
    for f in found {
        groups.entry(f.sb.fsid).or_default().push(f);
    }
    let mut out = Vec::new();
    for (fsid, devs) in groups {
        if let Some(s) = assemble_one(&fsid, devs) {
            out.push(s);
        }
    }
    out
}

fn assemble_one(fsid: &[u8; 16], devs: Vec<Found>) -> Option<Set> {
    let newest = devs.iter().map(|f| f.sb.generation).max()?;
    let mut by_id: BTreeMap<u64, &Found> = BTreeMap::new();
    for f in devs.iter().filter(|f| f.sb.generation == newest) {
        by_id.entry(f.sb.devid).or_insert(f);
    }
    let stale = devs
        .iter()
        .filter(|f| f.sb.generation < newest && !by_id.contains_key(&f.sb.devid))
        .map(|f| f.sb.devid)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if by_id.len() < 2 {
        return None;
    }
    let first = by_id.values().next()?;
    let sb0 = first.sb.clone();
    let name = if sb0.label.is_empty() { hex(fsid) } else { sb0.label.clone() };
    let here: Vec<(u64, u64, SharedSource)> =
        by_id.values().map(|f| (f.sb.devid, f.sb.dev_total_bytes, f.source.clone())).collect();
    let mut disks: Vec<usize> = devs.iter().map(|f| f.disk).collect();
    disks.sort_unstable();
    disks.dedup();
    let mut notes = Vec::new();
    if stale > 0 {
        notes.push(format!("{stale} Btrfs device(s) out of date (older generation than {newest}): left out"));
    }
    // The devices that are here alone first, to read the chunk tree and
    // learn about the missing ones; then again with places for those (whose
    // RAID5/6 data the chunk tree itself may need), until it settles.
    let mut missing: Vec<(u64, u64)> = Vec::new();
    let mut parity: Vec<ParityByDevid> = Vec::new();
    let mut settled = None;
    for _ in 0..4 {
        let mut md = MultiDevice::new(name.clone(), &here, &missing);
        md.set_parity(&parity);
        let Some((map, _, notes)) = load_devices(&md, &sb0) else { break };
        let now: Vec<(u64, u64)> = map.slots().iter().filter(|(_, s)| !s.present).map(|(&id, s)| (id, s.len)).collect();
        parity = map
            .chunks()
            .filter_map(|c| match c.kind {
                Kind::Parity { parity } => Some((
                    c.stripes.iter().map(|s| (s.devid, s.offset)).collect(),
                    c.stripe_len,
                    c.stripe_bytes(),
                    parity,
                )),
                _ => None,
            })
            .collect();
        let level = map.chunks().find(|c| c.flags & bg::DATA != 0).map(|c| profile_level(c.flags));
        let done = now == missing;
        missing = now;
        settled = Some((notes, level));
        if done {
            break;
        }
    }
    let Some((mut more, level)) = settled else {
        log::info!("btrfs: file system {}: chunk tree unreadable from the devices here", hex(fsid));
        return Some(Set {
            key: format!("btrfs-{}", hex(fsid)),
            problem: Some(foundling_raid::Problem::Damaged("the Btrfs chunk tree can't be read".into())),
            disks,
            notes,
            btrfs: Some(BtrfsInfo {
                found: by_id.len(),
                of: sb0.num_devices as usize,
                stale,
                label: sb0.label.clone(),
                level: None,
            }),
            ..Set::default()
        });
    };
    notes.append(&mut more);
    let mut md = MultiDevice::new(name, &here, &missing);
    md.set_parity(&parity);
    let of = (sb0.num_devices as usize).max(md.places.len());
    if md.missing() > 0 {
        notes.push(format!(
            "{} of {of} Btrfs devices missing: RAID5/6 data on them is rebuilt from parity, other data on them is \
             unreadable",
            md.missing()
        ));
    }
    log::info!(
        "btrfs: file system {}: {} of {of} devices here, {} missing, {stale} out of date",
        hex(fsid),
        md.present(),
        md.missing()
    );
    Some(Set {
        key: format!("btrfs-{}", hex(fsid)),
        source: Some(Arc::new(md)),
        disks,
        notes,
        btrfs: Some(BtrfsInfo { found: by_id.len(), of, stale, label: sb0.label.clone(), level }),
        ..Set::default()
    })
}

/// The RAID level a block group profile amounts to.
fn profile_level(flags: u64) -> Level {
    if flags & bg::RAID6 != 0 {
        Level::Raid6
    } else if flags & bg::RAID5 != 0 {
        Level::Raid5
    } else if flags & bg::RAID10 != 0 {
        Level::Raid10
    } else if flags & (bg::RAID1 | bg::RAID1C3 | bg::RAID1C4) != 0 {
        Level::Raid1
    } else if flags & bg::RAID0 != 0 {
        Level::Raid0
    } else {
        Level::Linear
    }
}
