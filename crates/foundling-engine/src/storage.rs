//! Storage made of several disks, put together read-only from the disks
//! (or disk images) given: Linux software RAID and LVM (and a PC's
//! firmware RAID) by `foundling_raid`, Btrfs file systems spread over
//! several devices by `foundling_btrfs::multi`, and XFS volumes whose
//! realtime groups are on a device of their own by `foundling_xfs::multi`.
//! The app's session and the command line both go through here, so they
//! put together the same sets.

use std::sync::Arc;

use foundling_block::{SharedSource, Slice};
use foundling_xfs::multi::Device;

pub use foundling_raid::{Disk, Set};

/// Every set the disks make: md arrays, volume groups and firmware RAID
/// first, then multi-device Btrfs file systems, then XFS volumes with their
/// realtime device.
pub fn assemble(disks: &[Disk]) -> Vec<Set> {
    assemble_with_serials(disks, &[])
}

/// [`assemble`], with `serials[i]` the serial number the system reports
/// for `disks[i]` when known (Intel firmware RAID tells its disks apart by
/// serial number).
pub fn assemble_with_serials(disks: &[Disk], serials: &[Option<String>]) -> Vec<Set> {
    let mut sets = foundling_raid::assemble_with_serials(disks, serials);
    sets.extend(foundling_btrfs::multi::assemble(disks));
    sets.extend(xfs_with_realtime(disks));
    sets
}

/// Whether `disk` is one disk of storage made of several (an md member,
/// an LVM physical volume, a firmware RAID member, one device of a Btrfs
/// file system over several, an XFS data device whose realtime groups are
/// elsewhere or such a realtime device), so its companions are worth
/// looking for.
pub fn is_member(disk: &Disk) -> bool {
    !foundling_raid::assemble(std::slice::from_ref(disk)).is_empty()
        || foundling_btrfs::multi::is_member(disk)
        || regions(disk).iter().any(|r| {
            matches!(
                foundling_xfs::multi::identify(&**r),
                Some(Device::Data { wants_rt: true, .. } | Device::Realtime { .. })
            )
        })
}

/// A disk and each partition on it.
fn regions(disk: &Disk) -> Vec<SharedSource> {
    let mut out: Vec<SharedSource> = vec![disk.source.clone()];
    for p in foundling_part::read_tables(&*disk.source).partitions {
        if p.len > 0 && p.offset > 0 && p.offset < disk.source.len() {
            out.push(Arc::new(Slice::new(disk.source.clone(), p.offset, p.len)));
        }
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// XFS volumes with realtime groups, each with the realtime device whose
/// realtime superblock is the volume's (see `foundling_xfs::multi`). A
/// data device without its realtime device is read alone, as any volume.
fn xfs_with_realtime(disks: &[Disk]) -> Vec<Set> {
    let mut data: Vec<(usize, [u8; 16], SharedSource)> = Vec::new();
    let mut rt: Vec<(usize, [u8; 16], SharedSource)> = Vec::new();
    for (i, d) in disks.iter().enumerate() {
        for r in regions(d) {
            match foundling_xfs::multi::identify(&*r) {
                Some(Device::Data { uuid, wants_rt: true, .. }) => data.push((i, uuid, r)),
                Some(Device::Realtime { uuid }) => rt.push((i, uuid, r)),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for (i, uuid, d) in &data {
        let joined = rt
            .iter()
            .filter(|(_, u, _)| u == uuid)
            .find_map(|(j, _, r)| foundling_xfs::multi::try_join(d, r).map(|s| (*j, s)));
        let Some((j, joined)) = joined else {
            log::info!("xfs: file system {}: its realtime device isn't among the disks", hex(uuid));
            continue;
        };
        log::info!("xfs: file system {}: data device and realtime device put together", hex(uuid));
        let mut disks = vec![*i, j];
        disks.sort_unstable();
        disks.dedup();
        out.push(Set {
            key: format!("xfs-{}", hex(uuid)),
            source: Some(Arc::new(joined)),
            disks,
            notes: vec!["an XFS volume and its separate realtime device".into()],
            ..Set::default()
        });
    }
    out
}
