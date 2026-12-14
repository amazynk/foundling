//! Carrying a search on after a restart.
//!
//! The window keeps the job's [`Checkpoint`]s (it runs as the person, so
//! the file is theirs; the helper may run as root and keeps nothing). A
//! new job given a [`ResumeFrom`] checks that the drive is the same and
//! unchanged ([`DriveFingerprint`]), reads the file system again, looks
//! again at each file found by content before, and searches by content
//! from where it had got to.

use std::ops::Range;
use std::time::{Duration, Instant};

use foundling_api::{Checkpoint, DriveFingerprint, Event, FoundSpot, Phase};
use foundling_block::BlockSource;
use foundling_carve::SearchSpace;

use crate::control::Events;

/// How much of the start of the drive the fingerprint hashes.
const HEAD: u64 = 64 << 10;
/// How often a checkpoint is sent while searching by content.
const EVERY: Duration = Duration::from_secs(5);

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The drive's fingerprint: size, serial and model (from the system's
/// device list, for a drive) and a hash of its first 64 KiB. Unreadable
/// sectors there hash as zeros, the same each time.
pub fn fingerprint(src: &dyn BlockSource, device: Option<&foundling_sys::Device>) -> DriveFingerprint {
    let n = HEAD.min(src.len()) as usize;
    let mut buf = vec![0u8; n];
    if src.read_at(0, &mut buf).is_err() {
        // Sector by sector, so one bad sector doesn't blank the rest.
        let ss = (src.sector_size().max(512)) as usize;
        for (i, c) in buf.chunks_mut(ss).enumerate() {
            if src.read_at((i * ss) as u64, c).is_err() {
                c.fill(0);
            }
        }
    }
    DriveFingerprint {
        size: src.len(),
        serial: device.and_then(|d| d.serial.clone()),
        model: device.and_then(|d| d.model.clone()),
        head: format!("{:016x}", fnv1a(&buf)),
    }
}

/// Whether `now` is the drive `then` was taken of, unchanged at its start.
/// A serial number or model only counts when both sides know it (the
/// system may not report one the second time).
pub fn same_drive(then: &DriveFingerprint, now: &DriveFingerprint) -> bool {
    let agree = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    };
    then.size == now.size && then.head == now.head && agree(&then.serial, &now.serial) && agree(&then.model, &now.model)
}

/// The search space left to search by content in one area: `space` without
/// its first `skip` bytes (as the search reads it) and without the files
/// already found (they're looked at again on their own, and their insides
/// aren't separate files). Every piece starts on a 512-byte boundary,
/// where the search looks for files.
pub fn remaining(space: &SearchSpace, skip: u64, spots: &[&FoundSpot]) -> SearchSpace {
    let down = |x: u64| x / 512 * 512;
    let up = |x: u64| x.div_ceil(512).saturating_mul(512);
    let mut holes: Vec<Range<u64>> = Vec::new();
    if skip > 0 {
        match space.to_physical(skip) {
            Some(cut) => holes.push(0..up(cut)),
            None => return SearchSpace::new(Vec::new()),
        }
    }
    for s in spots {
        holes.extend(s.extents.iter().map(|&(o, l)| down(o)..up(o.saturating_add(l))));
    }
    if holes.is_empty() { space.clone() } else { space.subtract(&holes) }
}

/// A found file's place, as a search space of its own.
pub fn spot_space(spot: &FoundSpot) -> SearchSpace {
    let ranges: Vec<Range<u64>> = spot.extents.iter().map(|&(o, l)| o..o.saturating_add(l)).collect();
    SearchSpace::new(ranges)
}

/// Sends [`Checkpoint`]s: right away when asked, else at most every few
/// seconds, each with the files found since the previous one.
#[derive(Debug)]
pub struct Checkpointer {
    events: Events,
    fingerprint: DriveFingerprint,
    pending: Vec<FoundSpot>,
    last: Instant,
}

impl Checkpointer {
    pub fn new(events: Events, fingerprint: DriveFingerprint) -> Self {
        Self { events, fingerprint, pending: Vec::new(), last: Instant::now() }
    }

    pub fn found(&mut self, area: usize, extents: impl IntoIterator<Item = (u64, u64)>) {
        self.pending.push(FoundSpot { area: area as u32, extents: extents.into_iter().collect() });
    }

    /// Send one if it's time (or `now`).
    pub fn tick(&mut self, phase: Phase, done: u64, total: u64, now: bool) {
        if !now && self.last.elapsed() < EVERY {
            return;
        }
        self.last = Instant::now();
        let spots = std::mem::take(&mut self.pending);
        self.events.send(Event::Checkpoint(Checkpoint {
            fingerprint: self.fingerprint.clone(),
            phase,
            done,
            total,
            spots,
        }));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundling_block::MemSource;

    #[test]
    fn fingerprints_tell_drives_apart() {
        let a = MemSource::new(vec![7u8; 200_000]);
        let mut changed = vec![7u8; 200_000];
        changed[1000] = 8;
        let fa = fingerprint(&a, None);
        assert_eq!(fa.head.len(), 16);
        assert!(same_drive(&fa, &fingerprint(&a, None)));
        assert!(!same_drive(&fa, &fingerprint(&MemSource::new(changed), None)));
        // Past the first 64 KiB doesn't count (the search doesn't change it either way).
        let mut later = vec![7u8; 200_000];
        later[100_000] = 1;
        assert!(same_drive(&fa, &fingerprint(&MemSource::new(later), None)));
        assert!(!same_drive(&fa, &fingerprint(&MemSource::new(vec![7u8; 200_512]), None)));
        let with_serial = DriveFingerprint { serial: Some("A1".into()), ..fa.clone() };
        assert!(same_drive(&with_serial, &fa));
        assert!(!same_drive(&with_serial, &DriveFingerprint { serial: Some("B2".into()), ..fa }));
    }

    #[test]
    fn the_rest_of_the_space_skips_what_was_searched_and_files_running_past() {
        let space = SearchSpace::new(vec![0..10 << 20, 20 << 20..30 << 20]);
        assert_eq!(remaining(&space, 0, &[]).len(), space.len());
        let r = remaining(&space, 4 << 20, &[]);
        assert_eq!(r.ranges()[0].start, 4 << 20);
        assert_eq!(r.len(), space.len() - (4 << 20));
        // A file from 4 MB - 1024 to 4 MB + 5000: its insides are skipped,
        // and the rest starts on a 512-byte boundary.
        let spot = FoundSpot { area: 0, extents: vec![((4 << 20) - 1024, 6024)] };
        let r = remaining(&space, 4 << 20, &[&spot]);
        assert_eq!(r.ranges()[0].start, ((4u64 << 20) + 5000).div_ceil(512) * 512);
        // Files found after the point it got to (a stop mid-chunk) are left out too.
        let later = FoundSpot { area: 0, extents: vec![(5 << 20, 1000)] };
        let r = remaining(&space, 4 << 20, &[&later]);
        assert_eq!(r.ranges()[0], (4 << 20)..(5 << 20));
        assert_eq!(r.ranges()[1].start, (5 << 20) + 1024);
        // Into the second range.
        let r = remaining(&space, 12 << 20, &[]);
        assert_eq!(r.ranges(), &[(22 << 20)..(30 << 20)]);
        assert!(remaining(&space, space.len(), &[]).is_empty());
        assert_eq!(spot_space(&spot).len(), 6024);
    }
}
