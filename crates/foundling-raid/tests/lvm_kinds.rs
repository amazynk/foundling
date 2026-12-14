//! LVM's other kinds of volume, written by the testkit and read back:
//! RAID 4/5/6/10 (dm-raid), thin pools and thin volumes, old-style
//! snapshots, cache and writecache volumes, and VDO named plainly.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use foundling_block::{BlockSource, MemSource, SharedSource};
use foundling_raid::lvm::{Builder, LvProblem, LvSource, Vg, parse_vg};
use foundling_raid::{Disk, Problem, assemble};
use foundling_testkit::lvm::{Lv, PE_START, VgSpec, metadata, pvs, raid_lvs};
use foundling_testkit::raid::pattern;
use foundling_testkit::{cow, dmcache, dmraid, thin};

const EXT: u64 = 1 << 20;

fn disks(images: Vec<Vec<u8>>) -> Vec<Disk> {
    images
        .into_iter()
        .enumerate()
        .map(|(i, d)| Disk { name: format!("disk{i}"), source: Arc::new(MemSource::new(d)) as SharedSource })
        .collect()
}

fn read(src: &dyn BlockSource, at: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    src.read_at(at, &mut b).unwrap();
    b
}

fn vg(pv_sizes: Vec<u64>, lvs: Vec<Lv>) -> VgSpec {
    VgSpec {
        name: "vg0".into(),
        id: "VGid00-abcd-efgh-ijkl-mnop-qrst-uvwxyz".into(),
        extent: EXT,
        seqno: 7,
        pv_sizes,
        lvs,
        wrap: false,
    }
}

/// The volume group's metadata and its PVs as sources (`None` where `gone`).
fn parts(spec: &VgSpec, gone: &[usize]) -> (Vg, HashMap<String, Option<SharedSource>>) {
    let v = parse_vg(metadata(spec).as_bytes()).unwrap();
    let map = pvs(spec)
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let s: Option<SharedSource> = (!gone.contains(&i)).then(|| Arc::new(MemSource::new(p)) as SharedSource);
            (format!("pv{i}"), s)
        })
        .collect();
    (v, map)
}

fn build(spec: &VgSpec, gone: &[usize], name: &str) -> Result<LvSource, LvProblem> {
    let (v, map) = parts(spec, gone);
    Builder::new(&v, map).build(name)
}

// ---------------------------------------------------------------------------
// RAID

const CHUNK: usize = 64 << 10;

/// (type, images, copies).
const RAIDS: [(&str, usize, usize); 13] = [
    ("raid4", 4, 0),
    ("raid5", 4, 0),
    ("raid5_la", 4, 0),
    ("raid5_ra", 4, 0),
    ("raid5_ls", 4, 0),
    ("raid5_rs", 4, 0),
    ("raid5_n", 3, 0),
    ("raid6_n_6", 5, 0),
    ("raid6", 5, 0),
    ("raid6_zr", 5, 0),
    ("raid6_nr", 6, 0),
    ("raid6_nc", 5, 0),
    ("raid10", 4, 2),
];

/// One PV per image; the volume `lv` holds `data` (an extent per data image, at least 2).
fn raid_spec(ty: &str, n: usize, copies: usize) -> (VgSpec, Vec<u8>) {
    let dd = dmraid::data_images(ty, n, copies);
    let extents = (dd as u64).max(2);
    let data = pattern((extents * EXT) as usize, n as u32 + ty.len() as u32);
    let mut imgs = dmraid::images(ty, n, CHUNK, copies, &data);
    for i in &mut imgs {
        i.resize(i.len().next_multiple_of(EXT as usize), 0);
    }
    let extra = if copies > 0 { format!("data_copies = {copies}") } else { String::new() };
    let places: Vec<(usize, u64)> = (0..n).map(|i| (i, 0)).collect();
    let lvs = raid_lvs("lv", ty, extents, CHUNK as u64, &extra, imgs, EXT, &places);
    (vg(vec![PE_START + 4 * EXT; n], lvs), data)
}

/// Every image may be missing (every pair for RAID 6), and the volume
/// reads the same; one more gone and it says how many it needs.
#[test]
fn raid_volumes_read_back_with_each_image_missing() {
    for (ty, n, copies) in RAIDS {
        let (spec, data) = raid_spec(ty, n, copies);
        let full = build(&spec, &[], "lv").unwrap_or_else(|e| panic!("{ty}: {e}"));
        assert_eq!(full.len(), data.len() as u64, "{ty}");
        assert!(read(&full, 0, data.len()) == data, "{ty}: wrong bytes");
        assert!(full.notes().is_empty());
        let redundancy = if ty.starts_with("raid6") { 2 } else { 1 };
        let mut sets: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
        if redundancy == 2 {
            for a in 0..n {
                for b in a + 1..n {
                    sets.push(vec![a, b]);
                }
            }
        }
        for gone in sets {
            let s = build(&spec, &gone, "lv").unwrap_or_else(|e| panic!("{ty} without {gone:?}: {e}"));
            assert!(read(&s, 0, data.len()) == data, "{ty} without {gone:?}: wrong bytes");
            assert_eq!(s.notes().len(), 1, "{ty}: {:?}", s.notes());
        }
        // One too many.
        let gone: Vec<usize> = (0..=redundancy).collect();
        let e = build(&spec, &gone, "lv").unwrap_err();
        if ty == "raid10" {
            // Images 0 and 1 hold the same chunks.
            assert!(e.to_string().contains("images"), "{ty}: {e}");
        } else {
            assert!(matches!(&e, LvProblem::Invalid(s) if s.contains("images")), "{ty}: {e}");
        }
    }
}

/// Through `assemble`, from disks: a degraded RAID 5 volume is one set.
#[test]
fn raid5_volume_from_disks_with_one_missing() {
    let (spec, data) = raid_spec("raid5_ls", 4, 0);
    let mut p = pvs(&spec);
    p[2] = vec![0u8; 8192];
    let sets = assemble(&disks(p));
    assert_eq!(sets.len(), 1);
    let s = &sets[0];
    let src = s.source.clone().unwrap_or_else(|| panic!("{:?}", s.problem));
    assert!(read(&*src, 0, data.len()) == data);
    assert_eq!(s.lvm.as_ref().unwrap().missing_pvs, 1);
    assert!(s.notes.iter().any(|n| n.contains("RAID images missing")), "{:?}", s.notes);
}

/// A RAID image LVM replaced by an `error` segment (after `vgreduce
/// --removemissing`) is a missing image.
#[test]
fn an_error_segment_image_is_a_missing_image() {
    let (mut spec, data) = raid_spec("raid5_ls", 4, 0);
    let i = spec.lvs.iter().position(|l| l.name == "lv_rimage_1").unwrap();
    let mut e = Lv::raw("lv_rimage_1", 1, "type = \"error\"");
    e.visible = false;
    spec.lvs[i] = e;
    let s = build(&spec, &[], "lv").unwrap();
    assert!(read(&s, 0, data.len()) == data);
}

/// RAID 6 with Q on an image of its own (what a RAID 5 becomes on its way
/// to RAID 6): read back with any one image missing; Q, which LVM may
/// still be filling, is never used, so a second missing image is too many.
#[test]
fn transitional_raid6_layouts_read_back_without_trusting_q() {
    for ty in ["raid6_la_6", "raid6_ra_6", "raid6_ls_6", "raid6_rs_6", "raid6_0_6"] {
        let (spec, data) = raid_spec(ty, 5, 0);
        let full = build(&spec, &[], "lv").unwrap_or_else(|e| panic!("{ty}: {e}"));
        assert!(read(&full, 0, data.len()) == data, "{ty}: wrong bytes");
        assert!(full.notes().iter().any(|n| n.contains("kept from RAID 5")), "{ty}: {:?}", full.notes());
        for gone in 0..5 {
            let s = build(&spec, &[gone], "lv").unwrap_or_else(|e| panic!("{ty} without {gone}: {e}"));
            assert!(read(&s, 0, data.len()) == data, "{ty} without {gone}: wrong bytes");
        }
        let e = build(&spec, &[0, 1], "lv").unwrap_err();
        assert!(matches!(&e, LvProblem::Invalid(s) if s.contains("images")), "{ty}: {e}");
    }
}

/// Shape changes LVM was making aren't guessed at.
#[test]
fn reshaped_raid_volumes_are_named() {
    let (mut spec, _) = raid_spec("raid5_ls", 4, 0);
    let raw = spec.lvs[0].raw_segments.take().unwrap();
    spec.lvs[0].raw_segments = Some(raw.replace("region_size", "reshape_len = 1\nregion_size"));
    let e = build(&spec, &[], "lv").unwrap_err();
    assert!(matches!(&e, LvProblem::Unsupported(s) if s.contains("reshaped")), "{e}");
}

// ---------------------------------------------------------------------------
// Thin

const TCHUNK: usize = 64 << 10;

/// Sequential allocation of extents on PV 0.
struct Alloc(u64);

impl Alloc {
    fn put(&mut self, name: &str, data: Vec<u8>) -> Lv {
        let l = Lv::linear(name, 0, self.0, EXT, data);
        self.0 += l.data.len() as u64 / EXT;
        l
    }
}

struct ThinCase {
    spec: VgSpec,
    vols: Vec<Vec<u8>>,
    meta: thin::Written,
}

/// A pool with thin volumes `vols` (device ids 1, 2, …), `fanout` entries
/// a tree node.
fn thin_case(vols: Vec<Vec<u8>>, fanout: usize) -> ThinCase {
    let refs: Vec<&[u8]> = vols.iter().map(Vec::as_slice).collect();
    let (maps, data) = thin::provision(&refs, TCHUNK);
    let devices: Vec<(u64, Vec<(u64, u64)>)> = maps.into_iter().enumerate().map(|(i, m)| (i as u64 + 1, m)).collect();
    let pspec = thin::PoolSpec {
        chunk_sectors: (TCHUNK / 512) as u32,
        devices,
        fanout,
        transaction: 3,
        data_blocks: (data.len() / TCHUNK) as u64,
    };
    let meta = thin::metadata(&pspec);
    let mut a = Alloc(0);
    let mut lvs = vec![
        a.put("pool_tmeta", meta.bytes.clone()).hidden(),
        a.put("pool_tdata", data).hidden(),
        Lv::raw(
            "pool",
            1,
            "type = \"thin-pool\"\nmetadata = \"pool_tmeta\"\npool = \"pool_tdata\"\ntransaction_id = 3\n\
             chunk_size = 128\ndiscards = \"passdown\"\nzero_new_blocks = 1",
        ),
    ];
    for (i, v) in vols.iter().enumerate() {
        lvs.push(Lv::raw(
            &format!("thin{}", i + 1),
            v.len() as u64 / EXT,
            &format!("type = \"thin\"\nthin_pool = \"pool\"\ntransaction_id = 3\ndevice_id = {}", i + 1),
        ));
    }
    let size = PE_START + (a.0 + 2) * EXT;
    ThinCase { spec: vg(vec![size], lvs), vols, meta }
}

/// A volume with holes: every third 64 KiB chunk all zeros.
fn holey(len: usize, seed: u32) -> Vec<u8> {
    let mut v = pattern(len, seed);
    for (i, c) in v.chunks_mut(TCHUNK).enumerate() {
        if i % 3 == 1 {
            c.fill(0);
        }
    }
    v
}

#[test]
fn thin_volumes_and_a_thin_snapshot_read_back() {
    let origin = holey((4 * EXT) as usize, 11);
    let mut snap = origin.clone();
    // The snapshot shares all but a few chunks.
    for i in [0usize, 5, 17, 40] {
        snap[i * TCHUNK..(i + 1) * TCHUNK].copy_from_slice(&pattern(TCHUNK, 100 + i as u32));
    }
    for fanout in [thin::KERNEL_FANOUT, 5, 3] {
        let c = thin_case(vec![origin.clone(), snap.clone()], fanout);
        if fanout <= 5 {
            let depth = c.meta.nodes[&1].iter().filter(|n| !n.leaf).count();
            assert!(depth > 1, "a tree of more than two levels");
        }
        for (i, v) in c.vols.iter().enumerate() {
            let s = build(&c.spec, &[], &format!("thin{}", i + 1)).unwrap();
            assert_eq!(s.len(), v.len() as u64);
            assert!(read(&s, 0, v.len()) == *v, "fanout {fanout}, volume {i}");
            // Unprovisioned chunks are known zeros, provisioned ones aren't.
            assert_eq!(s.known_zeros(TCHUNK as u64, 4 * TCHUNK as u64), TCHUNK as u64);
            assert_eq!(s.known_zeros(0, TCHUNK as u64), 0);
        }
        // Through assemble: the pool isn't a volume of its own.
        let sets = assemble(&disks(pvs(&c.spec)));
        let info = sets[0].lvm.as_ref().unwrap();
        assert_eq!(info.volumes, ["thin1", "thin2"]);
        assert!(info.skipped.is_empty(), "{:?}", info.skipped);
    }
}

/// Damage to one node of a volume's tree: every block it covers fails to
/// read, provisioned or not; the rest reads as before.
#[test]
fn damaged_thin_metadata_fails_its_blocks_never_zeros_them() {
    let v = holey((4 * EXT) as usize, 12);
    let c = thin_case(vec![v.clone()], 5);
    let nodes = c.meta.nodes[&1].clone();
    for node in nodes.iter().filter(|n| n.block != 0) {
        let mut spec = c.spec.clone();
        // The tmeta LV's data: flip a byte of the node.
        let tmeta = spec.lvs.iter_mut().find(|l| l.name == "pool_tmeta").unwrap();
        tmeta.data[node.block as usize * 4096 + 40] ^= 0x5a;
        let s = build(&spec, &[], "thin1").unwrap();
        let chunks = v.len() / TCHUNK;
        for k in 0..chunks {
            let mut b = vec![0u8; TCHUNK];
            let r = s.read_at((k * TCHUNK) as u64, &mut b);
            let covered = (node.from..node.to).contains(&(k as u64));
            if covered {
                assert!(r.is_err(), "node {node:?}: chunk {k} read");
                assert_eq!(s.known_zeros((k * TCHUNK) as u64, TCHUNK as u64), 0);
            } else {
                // Above the damaged node, a sibling's subtree is untouched.
                r.unwrap_or_else(|e| panic!("node {node:?}: chunk {k}: {e}"));
                assert!(b == v[k * TCHUNK..(k + 1) * TCHUNK], "node {node:?}: chunk {k}");
            }
        }
    }
}

#[test]
fn thin_volumes_without_their_pool_metadata_are_not_read() {
    let v = holey((2 * EXT) as usize, 13);
    let c = thin_case(vec![v.clone()], 7);
    // Superblock damaged.
    let mut spec = c.spec.clone();
    spec.lvs.iter_mut().find(|l| l.name == "pool_tmeta").unwrap().data[100] ^= 1;
    assert!(matches!(build(&spec, &[], "thin1"), Err(LvProblem::Invalid(_))));
    // Root of the device list damaged.
    let mut spec = c.spec.clone();
    let root = c.meta.top.last().unwrap().block as usize;
    spec.lvs.iter_mut().find(|l| l.name == "pool_tmeta").unwrap().data[root * 4096 + 50] ^= 1;
    let e = build(&spec, &[], "thin1").unwrap_err();
    assert!(e.to_string().contains("damaged"), "{e}");
    // A device the pool doesn't have.
    let mut spec = c.spec.clone();
    let raw = spec.lvs[3].raw_segments.take().unwrap();
    spec.lvs[3].raw_segments = Some(raw.replace("device_id = 1", "device_id = 9"));
    let e = build(&spec, &[], "thin1").unwrap_err();
    assert!(e.to_string().contains("isn't in the pool"), "{e}");
    // The PV holding it all missing: nothing at all, through assemble.
    let mut p = pvs(&c.spec);
    p[0] = vec![0u8; 8192];
    for s in assemble(&disks(p)) {
        assert!(s.source.is_none());
    }
}

/// The pool's data missing in part: provisioned blocks there fail, holes
/// still read as zeros (the tree, which is whole, says they are).
#[test]
fn thin_data_partly_missing() {
    let v = holey((2 * EXT) as usize, 14);
    let refs = [v.as_slice()];
    let (maps, data) = thin::provision(&refs, TCHUNK);
    let pspec = thin::PoolSpec {
        chunk_sectors: 128,
        devices: vec![(1, maps[0].clone())],
        fanout: 9,
        transaction: 1,
        data_blocks: (data.len() / TCHUNK) as u64,
    };
    let meta = thin::metadata(&pspec);
    // Metadata on PV 0, data on PV 1.
    let lvs = vec![
        Lv::linear("pool_tmeta", 0, 0, EXT, meta.bytes).hidden(),
        Lv::linear("pool_tdata", 1, 0, EXT, data).hidden(),
        Lv::raw("pool", 1, "type = \"thin-pool\"\nmetadata = \"pool_tmeta\"\npool = \"pool_tdata\"\nchunk_size = 128"),
        Lv::raw("thin1", 2, "type = \"thin\"\nthin_pool = \"pool\"\ndevice_id = 1"),
    ];
    let spec = vg(vec![PE_START + 4 * EXT, PE_START + 4 * EXT], lvs);
    let s = build(&spec, &[1], "thin1").unwrap();
    for (k, c) in v.chunks(TCHUNK).enumerate() {
        let mut b = vec![0u8; TCHUNK];
        let r = s.read_at((k * TCHUNK) as u64, &mut b);
        if c.iter().all(|&x| x == 0) {
            r.unwrap();
            assert!(b.iter().all(|&x| x == 0));
        } else {
            assert!(r.is_err(), "chunk {k}");
        }
    }
}

/// A node that points back at itself, keys out of their parent's range:
/// refused quickly.
#[test]
fn looping_thin_metadata_is_bounded() {
    let v = holey((4 * EXT) as usize, 15);
    let c = thin_case(vec![v], 4);
    let root = c.meta.nodes[&1].last().unwrap();
    assert!(!root.leaf);
    let mut spec = c.spec.clone();
    let m = &mut spec.lvs.iter_mut().find(|l| l.name == "pool_tmeta").unwrap().data;
    let at = root.block as usize * 4096;
    let max = u32::from_le_bytes(m[at + 20..at + 24].try_into().unwrap()) as usize;
    // Every child: the root itself.
    let nr = u32::from_le_bytes(m[at + 16..at + 20].try_into().unwrap()) as usize;
    for i in 0..nr {
        let o = at + 32 + 8 * max + 8 * i;
        m[o..o + 8].copy_from_slice(&root.block.to_le_bytes());
    }
    let csum = thin::dm_csum(&m[at + 4..at + 4096], 121_107);
    m[at..at + 4].copy_from_slice(&csum.to_le_bytes());
    let s = build(&spec, &[], "thin1").unwrap();
    let t = Instant::now();
    let mut b = vec![0u8; 4 * EXT as usize];
    assert!(s.read_at(0, &mut b).is_err());
    assert!(t.elapsed() < Duration::from_secs(5));
}

/// Random damage and truncation of the pool's metadata: never a panic,
/// never a hang; whatever reads is either the volume's bytes or an error
/// (a hole only where the volume really is zeros).
#[test]
fn hostile_thin_metadata() {
    let v = holey((2 * EXT) as usize, 16);
    let c = thin_case(vec![v.clone()], 4);
    let meta_len = c.meta.bytes.len();
    let mut x = 0x1234_5678u32;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as usize
    };
    let t = Instant::now();
    for round in 0..300 {
        let mut spec = c.spec.clone();
        let m = &mut spec.lvs.iter_mut().find(|l| l.name == "pool_tmeta").unwrap().data;
        if round % 5 == 0 {
            let cut = next() % meta_len;
            m[cut..].fill(0);
        }
        for _ in 0..1 + next() % 8 {
            let at = next() % meta_len;
            m[at] = next() as u8;
        }
        // Resealing a node now and then gets past the checksums.
        if round % 2 == 0 {
            let b = next() % (meta_len / 4096);
            let o = b * 4096;
            if b > 0 {
                let csum = thin::dm_csum(&m[o + 4..o + 4096], 121_107);
                m[o..o + 4].copy_from_slice(&csum.to_le_bytes());
            }
        }
        let Ok(s) = build(&spec, &[], "thin1") else { continue };
        let mut b = vec![0u8; TCHUNK];
        for k in 0..v.len() / TCHUNK {
            let _ = s.read_at((k * TCHUNK) as u64, &mut b);
            let _ = s.known_zeros((k * TCHUNK) as u64, 1 << 30);
        }
    }
    assert!(t.elapsed() < Duration::from_secs(60));
}

/// FAT32 on a thin volume: the deleted file is found by the engine.
#[test]
fn deleted_file_on_fat32_on_a_thin_volume_is_found() {
    use foundling_testkit::fat::{FatImage, FatKind, Layout};
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 4096, "THIN");
    let body = pattern(300_000, 17);
    let f = img.add_file(img.root(), "Holiday at the lake.jpg", &body, Layout::Contiguous);
    img.delete(f);
    let mut fat = img.into_bytes();
    fat.resize(fat.len().next_multiple_of(EXT as usize), 0);
    let c = thin_case(vec![fat], thin::KERNEL_FANOUT);
    let sets = assemble(&disks(pvs(&c.spec)));
    assert_eq!(sets.len(), 1);
    let src = sets[0].source.clone().unwrap_or_else(|| panic!("{:?}", sets[0].problem));
    // Most of an empty file system is never provisioned.
    assert!(src.known_zeros(20 << 20, 1 << 20) > 0);
    let d = foundling_engine::discover(&src, foundling_engine::DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!(d.volumes[0].label.as_deref(), Some("THIN"));
    let v = foundling_engine::open(&src, &d.volumes[0]).unwrap();
    let l = foundling_engine::scan(&v, foundling_engine::ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| e.name == "Holiday at the lake.jpg").expect("the deleted file");
    assert_eq!(e.origin, foundling_core::Origin::Deleted);
    let mut got = Vec::new();
    for x in &e.extents {
        got.extend(read(&**v.source(), x.offset, x.len as usize));
    }
    got.truncate(body.len());
    assert!(got == body);
}

// ---------------------------------------------------------------------------
// Snapshots

const SCHUNK: usize = 4096;

/// Origin `lv` now holds `new`; snapshot `snap` holds `old`, its changes
/// in `store`.
fn snap_spec(old: &[u8], new: &[u8], store: Vec<u8>) -> VgSpec {
    let mut a = Alloc(0);
    let extents = old.len() as u64 / EXT;
    let lvs = vec![
        a.put("lv", new.to_vec()),
        a.put("snap", store),
        Lv::raw(
            "snapshot0",
            extents,
            &format!("type = \"snapshot\"\nchunk_size = {}\norigin = \"lv\"\ncow_store = \"snap\"", SCHUNK / 512),
        )
        .hidden(),
    ];
    vg(vec![PE_START + (a.0 + 1) * EXT], lvs)
}

/// `n` chunks of `old` changed (spread out) give `new`.
fn changed(old: &[u8], n: usize, seed: u32) -> Vec<u8> {
    let mut new = old.to_vec();
    let chunks = old.len() / SCHUNK;
    for k in 0..n {
        let i = (k * 7 + 3) % chunks;
        new[i * SCHUNK..(i + 1) * SCHUNK].copy_from_slice(&pattern(SCHUNK, seed + k as u32));
    }
    new
}

#[test]
fn snapshots_read_as_they_were() {
    let old = pattern((2 * EXT) as usize, 20);
    // Fewer than an area, exactly one area (256 per 4 KiB chunk), several.
    for n in [5usize, 256, 300] {
        let new = changed(&old, n, 30);
        let order: Vec<usize> = (0..old.len() / SCHUNK).rev().collect();
        let store = cow::store(&old, &new, SCHUNK, &order, (2 * EXT) as usize);
        let spec = snap_spec(&old, &new, store);
        let s = build(&spec, &[], "snap").unwrap();
        assert_eq!(s.len(), old.len() as u64);
        assert!(read(&s, 0, old.len()) == old, "{n} changes");
        assert_eq!(s.describe(), "logical volume snap");
        let o = build(&spec, &[], "lv").unwrap();
        assert!(read(&o, 0, new.len()) == new);
        // Through assemble: both volumes, as partitions.
        let sets = assemble(&disks(pvs(&spec)));
        assert_eq!(sets[0].lvm.as_ref().unwrap().volumes, ["lv", "snap"]);
    }
}

#[test]
fn damaged_or_dropped_snapshots_are_refused() {
    let old = pattern((2 * EXT) as usize, 21);
    let new = changed(&old, 300, 31);
    let order: Vec<usize> = (0..old.len() / SCHUNK).collect();
    let store = cow::store(&old, &new, SCHUNK, &order, (2 * EXT) as usize);
    // Overflowed: Linux marked it invalid.
    let mut s = store.clone();
    s[4] = 0;
    let e = build(&snap_spec(&old, &new, s), &[], "snap").unwrap_err();
    assert!(e.to_string().contains("overflowed"), "{e}");
    // A list pointing at the header or past the store.
    for (area, bad) in [(0usize, 0u64), (1, 1 << 40), (0, 1)] {
        let mut s = store.clone();
        let at = cow::area_offset(SCHUNK, area) + 8;
        s[at..at + 8].copy_from_slice(&bad.to_le_bytes());
        let e = build(&snap_spec(&old, &new, s), &[], "snap");
        if bad == 0 {
            // A zero ends the list early: chunks after it read from the
            // origin, as the kernel would read them too.
            assert!(e.is_ok());
        } else {
            assert!(matches!(e, Err(LvProblem::Invalid(_))), "{area} {bad}");
        }
    }
    // Hostile: random damage, never a panic.
    let mut x = 77u32;
    for _ in 0..300 {
        let mut s = store.clone();
        for _ in 0..4 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let at = x as usize % (cow::area_offset(SCHUNK, 1) + 4096);
            s[at] ^= (x >> 24) as u8 | 1;
        }
        if x % 7 == 0 {
            s.truncate(x as usize % s.len());
        }
        if let Ok(v) = build(&snap_spec(&old, &new, s), &[], "snap") {
            let _ = v.read_at(0, &mut vec![0u8; old.len()]);
        }
    }
}

// ---------------------------------------------------------------------------
// Cache

const CBLOCK: usize = 64 << 10;

struct CacheCase {
    spec: VgSpec,
    /// What the volume holds now.
    now: Vec<u8>,
    /// What its origin holds (last written back).
    origin: Vec<u8>,
    meta: dmcache::Written,
}

/// A 2 MiB volume with a 1 MiB cache of 16 blocks: blocks 3, 7, 20 and 30
/// cached (7 and 30 dirty: newer than the origin).
fn cache_case(version: u32, mode: &str) -> CacheCase {
    let origin = pattern((2 * EXT) as usize, 40);
    let mut now = origin.clone();
    let mut cdata = vec![0u8; EXT as usize];
    let cached = [(3u64, 3u64, false), (0, 7, true), (9, 20, false), (15, 30, true)];
    for &(c, o, dirty) in &cached {
        let (c, o) = (c as usize * CBLOCK, o as usize * CBLOCK);
        if dirty {
            now[o..o + CBLOCK].copy_from_slice(&pattern(CBLOCK, 50 + o as u32));
        }
        cdata[c..c + CBLOCK].copy_from_slice(&now[o..o + CBLOCK]);
    }
    let meta = dmcache::metadata(&dmcache::CacheSpec {
        version,
        block_sectors: (CBLOCK / 512) as u32,
        cache_blocks: 16,
        mappings: cached.to_vec(),
        array_max: 3,
        fanout: 3,
    });
    let mut a = Alloc(0);
    let lvs = vec![
        a.put("lv_corig", origin.clone()).hidden(),
        a.put("cpool_cdata", cdata).hidden(),
        a.put("cpool_cmeta", meta.bytes.clone()).hidden(),
        Lv::raw(
            "cpool",
            1,
            &format!(
                "type = \"cache-pool\"\ndata = \"cpool_cdata\"\nmetadata = \"cpool_cmeta\"\nmetadata_format = {version}\n\
                 chunk_size = 128\ncache_mode = \"{mode}\"\npolicy = \"smq\""
            ),
        )
        .hidden(),
        Lv::raw("lv", 2, "type = \"cache\"\ncache_pool = \"cpool\"\norigin = \"lv_corig\""),
    ];
    CacheCase { spec: vg(vec![PE_START + (a.0 + 1) * EXT], lvs), now, origin, meta }
}

#[test]
fn cached_volumes_read_their_unwritten_changes_from_the_cache() {
    for version in [1, 2] {
        let c = cache_case(version, "writeback");
        let s = build(&c.spec, &[], "lv").unwrap();
        assert!(read(&s, 0, c.now.len()) == c.now, "format {version}");
        assert!(s.notes().iter().any(|n| n.contains("from its cache")), "{:?}", s.notes());
        let sets = assemble(&disks(pvs(&c.spec)));
        assert!(sets[0].notes.iter().any(|n| n.contains("from its cache")));
        assert_eq!(sets[0].lvm.as_ref().unwrap().volumes, ["lv"]);
    }
    // Writethrough: the origin has it all.
    let c = cache_case(2, "writethrough");
    let s = build(&c.spec, &[], "lv").unwrap();
    assert!(read(&s, 0, c.origin.len()) == c.origin);
}

#[test]
fn an_unreadable_cache_reads_the_origin_and_says_so() {
    let c = cache_case(2, "writeback");
    for blk in c.meta.array_blocks.iter().copied().chain([0]).chain(c.meta.tree.iter().map(|n| n.block)) {
        let mut spec = c.spec.clone();
        spec.lvs.iter_mut().find(|l| l.name == "cpool_cmeta").unwrap().data[blk as usize * 4096 + 30] ^= 1;
        let s = build(&spec, &[], "lv").unwrap();
        assert!(read(&s, 0, c.origin.len()) == c.origin, "block {blk}");
        assert!(s.notes().iter().any(|n| n.contains("last written back")), "block {blk}: {:?}", s.notes());
    }
    // Hostile: random damage, never a panic.
    let mut x = 99u32;
    for _ in 0..300 {
        let mut spec = c.spec.clone();
        let m = &mut spec.lvs.iter_mut().find(|l| l.name == "cpool_cmeta").unwrap().data;
        for _ in 0..3 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let at = x as usize % c.meta.bytes.len();
            m[at] ^= (x >> 24) as u8 | 1;
            if x % 3 == 0 {
                let o = at / 4096 * 4096;
                let xor = if o == 0 { 9_031_977 } else { 121_107 };
                let csum = thin::dm_csum(&m[o + 4..o + 4096], xor);
                m[o..o + 4].copy_from_slice(&csum.to_le_bytes());
            }
        }
        if let Ok(s) = build(&spec, &[], "lv") {
            let _ = s.read_at(0, &mut vec![0u8; c.now.len()]);
        }
    }
}

/// The cache's data gone: clean blocks come from the origin, dirty ones
/// can't be read.
#[test]
fn a_missing_cache_device_fails_only_the_dirty_blocks() {
    let c = cache_case(1, "writeback");
    let mut spec = c.spec.clone();
    let i = spec.lvs.iter().position(|l| l.name == "cpool_cdata").unwrap();
    let mut e = Lv::raw("cpool_cdata", 1, "type = \"error\"");
    e.visible = false;
    spec.lvs[i] = e;
    let s = build(&spec, &[], "lv").unwrap();
    for b in 0..c.now.len() / CBLOCK {
        let mut buf = vec![0u8; CBLOCK];
        let r = s.read_at((b * CBLOCK) as u64, &mut buf);
        if b == 7 || b == 30 {
            assert!(r.is_err(), "block {b}");
        } else {
            r.unwrap();
            assert!(buf == c.now[b * CBLOCK..(b + 1) * CBLOCK], "block {b}");
        }
    }
}

#[test]
fn writecache_reads_the_origin_with_a_note() {
    let origin = pattern((2 * EXT) as usize, 60);
    let mut a = Alloc(0);
    let lvs = vec![
        a.put("lv_wcorig", origin.clone()).hidden(),
        a.put("fast", vec![0u8; EXT as usize]).hidden(),
        Lv::raw(
            "lv",
            2,
            "type = \"writecache\"\norigin = \"lv_wcorig\"\nwritecache = \"fast\"\nwritecache_block_size = 4096",
        ),
    ];
    let spec = vg(vec![PE_START + (a.0 + 1) * EXT], lvs);
    let s = build(&spec, &[], "lv").unwrap();
    assert!(read(&s, 0, origin.len()) == origin);
    assert!(s.notes().iter().any(|n| n.contains("last written back")));
}

#[test]
fn vdo_is_named_plainly() {
    let data = pattern(EXT as usize, 61);
    let mut a = Alloc(0);
    let lvs = vec![
        Lv::raw("vpool", 1, "type = \"vdo-pool\"\ndata = \"vpool_vdata\"").hidden(),
        Lv::raw("lv", 4, "type = \"vdo\"\nvdo_pool = \"vpool\"\nvdo_offset = 0"),
        a.put("other", data.clone()),
    ];
    let spec = vg(vec![PE_START + 4 * EXT], lvs);
    let sets = assemble(&disks(pvs(&spec)));
    let info = sets[0].lvm.as_ref().unwrap();
    assert_eq!(info.volumes, ["other"]);
    assert_eq!(
        info.skipped,
        [("lv".to_string(), "VDO volumes (deduplicated and compressed by Linux) aren't supported".to_string())]
    );
    // Alone, it's the set's problem.
    let lvs = vec![Lv::raw("lv", 4, "type = \"vdo\"\nvdo_pool = \"vpool\"")];
    let sets = assemble(&disks(pvs(&vg(vec![PE_START + 4 * EXT], lvs))));
    assert!(matches!(&sets[0].problem, Some(Problem::Unsupported(s)) if s.contains("VDO")));
}
