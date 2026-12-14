#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource};
use foundling_testkit::vss::{Descriptor, StoreSpec, write};

use super::*;

const MB: u64 = 1 << 20;
/// Where the test stores go.
const AREA: u64 = 4 * MB;
const AREA_LEN: u64 = 2 * MB;

/// A volume whose block `n` is filled with `n as u8 + 1`, except block 0.
fn volume() -> Vec<u8> {
    let mut v = vec![0u8; 8 * MB as usize];
    for (n, b) in v.chunks_mut(BLOCK as usize).enumerate().skip(1) {
        b.fill((n as u8).wrapping_add(1));
    }
    v[AREA as usize..(AREA + AREA_LEN) as usize].fill(0);
    v
}

fn filled(b: u8) -> Vec<u8> {
    vec![b; BLOCK as usize]
}

fn store(created: u64, descriptors: Vec<Descriptor>) -> StoreSpec {
    StoreSpec {
        created,
        store_id: [created as u8; 16],
        shadow_id: [(created as u8).wrapping_add(0x40); 16],
        descriptors,
        not_in_use: None,
    }
}

fn open(v: Vec<u8>, max: usize) -> Arc<Shadows> {
    let src: SharedSource = Arc::new(MemSource::new(v));
    Arc::new(Shadows::open(src, max).unwrap().unwrap())
}

fn read(s: &Arc<Shadows>, snap: usize, offset: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    s.view(snap).read_at(offset, &mut b).unwrap();
    b
}

#[test]
fn no_header_means_no_copies() {
    let src: SharedSource = Arc::new(MemSource::new(volume()));
    assert!(!has_header(&*src));
    assert!(matches!(Shadows::open(src, 8), Ok(None)));
}

#[test]
fn a_header_without_a_catalog_means_no_copies() {
    let mut v = volume();
    write(&mut v, AREA, AREA_LEN, &[]);
    v[0x1E00 + 48..0x1E00 + 56].fill(0);
    let src: SharedSource = Arc::new(MemSource::new(v));
    assert!(has_header(&*src));
    assert!(matches!(Shadows::open(src, 8), Ok(None)));
}

#[test]
fn a_saved_block_replaces_the_live_one() {
    let mut v = volume();
    write(&mut v, AREA, AREA_LEN, &[store(100, vec![Descriptor::Saved { orig: 3 * BLOCK, data: filled(0xEE) }])]);
    let s = open(v, 8);
    assert_eq!(s.snapshots().len(), 1);
    let i = &s.snapshots()[0];
    assert_eq!((i.created, i.shadow_copy_id), (100, Some([100 + 0x40; 16])));
    // Across the boundary: block 2 live, block 3 saved, block 4 live.
    let b = read(&s, 0, 3 * BLOCK - 10, BLOCK as usize + 20);
    assert!(b[..10].iter().all(|&x| x == 3));
    assert!(b[10..10 + BLOCK as usize].iter().all(|&x| x == 0xEE));
    assert!(b[10 + BLOCK as usize..].iter().all(|&x| x == 5));
    let p = s.pieces(0, 2 * BLOCK, 3 * BLOCK);
    assert_eq!(p.len(), 3, "{p:?}");
    assert!(matches!(p[0].target, Target::Unchanged(o) if o == 2 * BLOCK));
    assert!(matches!(p[1].target, Target::Copied(_)));
    assert!(matches!(p[2].target, Target::Unchanged(o) if o == 4 * BLOCK));
}

#[test]
fn older_copies_read_through_newer_stores() {
    let mut v = volume();
    let older = store(100, vec![Descriptor::Saved { orig: 3 * BLOCK, data: filled(0xA1) }]);
    let newer = store(
        200,
        vec![
            Descriptor::Saved { orig: 3 * BLOCK, data: filled(0xB2) },
            Descriptor::Saved { orig: 5 * BLOCK, data: filled(0xB5) },
        ],
    );
    // Catalog order shouldn't matter: newest first here.
    write(&mut v, AREA, AREA_LEN, &[newer, older]);
    let s = open(v, 8);
    assert_eq!(s.snapshots().iter().map(|i| i.created).collect::<Vec<_>>(), [100, 200]);
    // The older copy: its own block 3, the newer store's block 5.
    assert_eq!(read(&s, 0, 3 * BLOCK, 1), [0xA1]);
    assert_eq!(read(&s, 0, 5 * BLOCK, 1), [0xB5]);
    assert_eq!(read(&s, 0, 6 * BLOCK, 1), [7]);
    // The newer copy.
    assert_eq!(read(&s, 1, 3 * BLOCK, 1), [0xB2]);
    assert_eq!(read(&s, 1, 5 * BLOCK, 1), [0xB5]);
}

#[test]
fn the_newest_copies_only_when_asked_for_fewer() {
    let mut v = volume();
    let stores: Vec<StoreSpec> =
        (1..=3).map(|i| store(i * 100, vec![Descriptor::Saved { orig: BLOCK, data: filled(i as u8) }])).collect();
    write(&mut v, AREA, AREA_LEN, &stores);
    let s = open(v, 2);
    assert_eq!(s.snapshots().iter().map(|i| i.created).collect::<Vec<_>>(), [200, 300]);
    assert_eq!(s.skipped(), 1);
    assert_eq!(read(&s, 0, BLOCK, 1), [2]);
    assert_eq!(read(&s, 1, BLOCK, 1), [3]);
}

#[test]
fn overlays_replace_single_sectors() {
    let mut v = volume();
    let mut data = filled(0);
    for (k, s) in data.chunks_mut(512).enumerate() {
        s.fill(0xC0 + k as u8);
    }
    write(&mut v, AREA, AREA_LEN, &[store(1, vec![Descriptor::Overlay { orig: 2 * BLOCK, sectors: 0b101, data }])]);
    let s = open(v, 8);
    let b = read(&s, 0, 2 * BLOCK, 2048);
    assert!(b[..512].iter().all(|&x| x == 0xC0));
    assert!(b[512..1024].iter().all(|&x| x == 3), "sector 1 isn't in the overlay");
    assert!(b[1024..1536].iter().all(|&x| x == 0xC2));
    assert!(b[1536..].iter().all(|&x| x == 3));
}

#[test]
fn forwarders_read_on_in_the_next_store() {
    let mut v = volume();
    let older = store(1, vec![Descriptor::Forward { orig: 2 * BLOCK, to: 7 * BLOCK }]);
    let newer = store(2, vec![Descriptor::Saved { orig: 7 * BLOCK, data: filled(0xF7) }]);
    write(&mut v, AREA, AREA_LEN, &[older, newer]);
    let s = open(v, 8);
    assert_eq!(read(&s, 0, 2 * BLOCK, 1), [0xF7]);
    assert_eq!(read(&s, 1, 2 * BLOCK, 1), [3]);
}

#[test]
fn not_used_descriptors_are_ignored_and_the_first_copy_wins() {
    let mut v = volume();
    let st = store(
        1,
        vec![
            Descriptor::Raw { orig: 2 * BLOCK, rel: 0, data_offset: 3 * BLOCK, flags: 4, sectors: 0 },
            Descriptor::Saved { orig: 5 * BLOCK, data: filled(0x51) },
            Descriptor::Saved { orig: 5 * BLOCK, data: filled(0x52) },
        ],
    );
    write(&mut v, AREA, AREA_LEN, &[st]);
    let s = open(v, 8);
    assert_eq!(read(&s, 0, 2 * BLOCK, 1), [3]);
    assert_eq!(read(&s, 0, 5 * BLOCK, 1), [0x51]);
}

#[test]
fn blocks_not_in_use_read_as_zeros() {
    let mut v = volume();
    let mut st = store(1, Vec::new());
    st.not_in_use = Some(vec![6]);
    write(&mut v, AREA, AREA_LEN, &[st]);
    let s = open(v, 8);
    assert!(read(&s, 0, 6 * BLOCK, 100).iter().all(|&x| x == 0));
    assert_eq!(s.pieces(0, 6 * BLOCK, 10), [Piece { target: Target::NotInUse(6 * BLOCK), len: 10 }]);
    assert_eq!(read(&s, 0, 7 * BLOCK, 1), [8]);
}

#[test]
fn a_catalog_that_loops_is_refused() {
    let mut v = volume();
    let w = write(&mut v, AREA, AREA_LEN, &[store(1, Vec::new())]);
    let c = w.catalog as usize;
    v[c + 40..c + 48].copy_from_slice(&w.catalog.to_le_bytes());
    let src: SharedSource = Arc::new(MemSource::new(v));
    assert!(matches!(Shadows::open(src, 8), Err(VssError::Catalog(_))));
}

#[test]
fn a_damaged_newest_store_is_refused() {
    let mut v = volume();
    let w = write(&mut v, AREA, AREA_LEN, &[store(1, vec![Descriptor::Saved { orig: BLOCK, data: filled(1) }])]);
    let b = w.stores[0].block_list as usize;
    v[b..b + 16].fill(0xFF);
    let src: SharedSource = Arc::new(MemSource::new(v));
    assert!(matches!(Shadows::open(src, 8), Err(VssError::Store(_))));
}

#[test]
fn a_damaged_older_store_leaves_only_newer_copies() {
    let mut v = volume();
    let older = store(1, vec![Descriptor::Saved { orig: BLOCK, data: filled(1) }]);
    let newer = store(2, vec![Descriptor::Saved { orig: BLOCK, data: filled(2) }]);
    let w = write(&mut v, AREA, AREA_LEN, &[older, newer]);
    // The older store's saved block points far past the volume.
    let b = w.stores[0].block_list as usize + 128;
    v[b + 16..b + 24].copy_from_slice(&u64::MAX.to_le_bytes());
    let s = open(v, 8);
    assert_eq!(s.snapshots().iter().map(|i| i.created).collect::<Vec<_>>(), [2]);
    assert_eq!(s.skipped(), 1);
    assert_eq!(read(&s, 0, BLOCK, 1), [2]);
}

#[test]
fn reads_past_the_end_fail() {
    let mut v = volume();
    write(&mut v, AREA, AREA_LEN, &[store(1, Vec::new())]);
    let s = open(v, 8);
    let view = s.view(0);
    let mut b = [0u8; 16];
    assert!(view.read_at(view.len() - 8, &mut b).is_err());
    assert!(s.locate(1, 0).is_none());
}

#[test]
fn garbage_never_panics() {
    let mut v = volume();
    write(
        &mut v,
        AREA,
        AREA_LEN,
        &[
            store(1, vec![Descriptor::Forward { orig: BLOCK, to: 2 * BLOCK }]),
            store(2, vec![Descriptor::Overlay { orig: BLOCK, sectors: u32::MAX, data: filled(9) }]),
        ],
    );
    // Flip bytes all over the structures and read every copy.
    let mut x = 0x1234_5678u64;
    for round in 0..200 {
        let mut w = v.clone();
        for _ in 0..8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let at = if round % 2 == 0 { AREA + x % (8 * BLOCK) } else { 0x1E00 + x % 512 };
            w[at as usize] = (x >> 32) as u8;
        }
        let src: SharedSource = Arc::new(MemSource::new(w));
        if let Ok(Some(s)) = Shadows::open(src, 8) {
            let s = Arc::new(s);
            for i in 0..s.snapshots().len() {
                let mut b = vec![0u8; 4 * BLOCK as usize];
                let _ = s.view(i).read_at(0, &mut b);
            }
        }
    }
}
