//! LVM volume groups written by the testkit, on plain disks and on md
//! arrays (Synology SHR: several arrays in one volume group), read back.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::Arc;

use foundling_block::{BlockSource, MemSource, SharedSource};
use foundling_raid::{Disk, Level, Problem, assemble};
use foundling_testkit::lvm::{Lv, Seg, VgSpec, pvs};
use foundling_testkit::raid::{MdSpec, Sb, mbr_disk, members, pattern};

const MIB: u64 = 1 << 20;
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
        name: "vg1000".into(),
        id: "VGid00-abcd-efgh-ijkl-mnop-qrst-uvwxyz".into(),
        extent: EXT,
        seqno: 4,
        pv_sizes,
        lvs,
        wrap: false,
    }
}

#[test]
fn one_linear_volume_on_one_disk() {
    for wrap in [false, true] {
        let data = pattern((6 * EXT) as usize, 1);
        let mut spec =
            vg(vec![16 * MIB], vec![Lv::new("lv", vec![Seg::Linear { pv: 0, pe: 2, extents: 6 }], data.clone())]);
        spec.wrap = wrap;
        let sets = assemble(&disks(pvs(&spec)));
        assert_eq!(sets.len(), 1);
        let s = &sets[0];
        assert_eq!(s.key, "lvm-vgid00abcdefghijklmnopqrstuvwxyz");
        assert!(s.raid.is_empty());
        let src = s.source.as_ref().unwrap();
        assert_eq!(read(&**src, 0, data.len()), data, "wrap {wrap}");
        assert_eq!(s.lvm.as_ref().unwrap().volumes, ["lv"]);
        assert!(s.answers_to("pv-pvid00abcdefghijklmnopqrstuvwxyz"));
    }
}

#[test]
fn striped_and_split_volumes_over_three_disks_become_partitions() {
    let a = pattern((6 * EXT) as usize, 2);
    let b = pattern((5 * EXT) as usize, 3);
    let spec = vg(
        vec![16 * MIB, 16 * MIB, 16 * MIB],
        vec![
            Lv::new(
                "home",
                vec![Seg::Striped { stripe_size: 64 << 10, stripes: vec![(0, 0), (1, 0), (2, 0)], extents: 6 }],
                a.clone(),
            ),
            Lv::new(
                "root",
                vec![Seg::Linear { pv: 2, pe: 5, extents: 2 }, Seg::Linear { pv: 0, pe: 7, extents: 3 }],
                b.clone(),
            ),
        ],
    );
    let sets = assemble(&disks(pvs(&spec)));
    assert_eq!(sets.len(), 1);
    let src = sets[0].source.clone().unwrap();
    let t = foundling_part::read_tables(&*src);
    assert!(t.notes.is_empty(), "{:?}", t.notes);
    let names: Vec<_> = t.partitions.iter().map(|p| p.name.clone().unwrap()).collect();
    assert_eq!(names, ["home", "root"]);
    assert_eq!(read(&*src, t.partitions[0].offset, a.len()), a);
    assert_eq!(read(&*src, t.partitions[1].offset, b.len()), b);
    assert_eq!(t.partitions[1].len, b.len() as u64);
    // The gaps read as zeros, and say so.
    let gap = t.partitions[1].offset + b.len() as u64;
    assert!(read(&*src, gap, 512).iter().all(|&x| x == 0));
    assert!(src.known_zeros(gap, MIB) > 0);
    assert_eq!(sets[0].disks, [0, 1, 2]);
}

#[test]
fn a_missing_disk_leaves_what_the_others_hold() {
    let a = pattern((4 * EXT) as usize, 4);
    let b = pattern((3 * EXT) as usize, 5);
    let spec = vg(
        vec![16 * MIB, 16 * MIB],
        vec![
            Lv::new("on0", vec![Seg::Linear { pv: 0, pe: 0, extents: 4 }], a.clone()),
            Lv::new("on1", vec![Seg::Linear { pv: 1, pe: 0, extents: 3 }], b),
        ],
    );
    let mut p = pvs(&spec);
    p.pop();
    let sets = assemble(&disks(p));
    let s = &sets[0];
    assert_eq!(s.lvm.as_ref().unwrap().missing_pvs, 1);
    let src = s.source.clone().unwrap();
    let t = foundling_part::read_tables(&*src);
    assert_eq!(read(&*src, t.partitions[0].offset, a.len()), a);
    let mut buf = vec![0u8; 4096];
    assert!(src.read_at(t.partitions[1].offset, &mut buf).is_err());
}

/// A thin volume whose pool isn't in the metadata is left out, saying why.
#[test]
fn a_thin_volume_without_its_pool_is_left_out() {
    let data = pattern((2 * EXT) as usize, 6);
    let mut thin = Lv::new("thin1", Vec::new(), Vec::new());
    thin.raw_segments = Some(
        "segment_count = 1\nsegment1 {\nstart_extent = 0\nextent_count = 10\ntype = \"thin\"\nthin_pool = \"pool\"\ntransaction_id = 1\ndevice_id = 1\n}\n"
            .into(),
    );
    let spec = vg(vec![16 * MIB], vec![thin.clone()]);
    let sets = assemble(&disks(pvs(&spec)));
    assert!(sets[0].source.is_none());
    assert!(
        matches!(&sets[0].problem, Some(Problem::Unsupported(s)) if s.contains("thin pool")),
        "{:?}",
        sets[0].problem
    );
    // Next to a normal volume, only the thin one is left out.
    let spec =
        vg(vec![16 * MIB], vec![thin, Lv::new("data", vec![Seg::Linear { pv: 0, pe: 1, extents: 2 }], data.clone())]);
    let sets = assemble(&disks(pvs(&spec)));
    let s = &sets[0];
    assert_eq!(read(&**s.source.as_ref().unwrap(), 0, data.len()), data);
    assert_eq!(s.lvm.as_ref().unwrap().skipped.len(), 1);
}

#[test]
fn raid1_volumes_read_through_either_image() {
    let data = pattern((3 * EXT) as usize, 7);
    let mut img0 = Lv::new("lv_rimage_0", vec![Seg::Linear { pv: 0, pe: 1, extents: 3 }], data.clone());
    let mut img1 = Lv::new("lv_rimage_1", vec![Seg::Linear { pv: 1, pe: 1, extents: 3 }], data.clone());
    img0.visible = false;
    img1.visible = false;
    let mut meta0 = Lv::new("lv_rmeta_0", vec![Seg::Linear { pv: 0, pe: 0, extents: 1 }], vec![0; EXT as usize]);
    let mut meta1 = Lv::new("lv_rmeta_1", vec![Seg::Linear { pv: 1, pe: 0, extents: 1 }], vec![0; EXT as usize]);
    meta0.visible = false;
    meta1.visible = false;
    let mut lv = Lv::new("lv", Vec::new(), Vec::new());
    lv.raw_segments = Some(
        "segment_count = 1\nsegment1 {\nstart_extent = 0\nextent_count = 3\ntype = \"raid1\"\ndevice_count = 2\n\
         region_size = 4096\nraids = [\n\"lv_rmeta_0\", \"lv_rimage_0\",\n\"lv_rmeta_1\", \"lv_rimage_1\"\n]\n}\n"
            .into(),
    );
    let spec = vg(vec![16 * MIB, 16 * MIB], vec![lv, img0, img1, meta0, meta1]);
    let p = pvs(&spec);
    for keep in [0usize, 1] {
        let sets = assemble(&disks(vec![p[keep].clone()]));
        let src = sets[0].source.clone().unwrap_or_else(|| panic!("{:?}", sets[0].problem));
        assert_eq!(src.len(), data.len() as u64);
        assert_eq!(read(&*src, 0, data.len()), data);
    }
}

/// Synology SHR with three disks: a RAID 5 over the first partitions and
/// a RAID 1 over the second partitions of two of them, both PVs of one
/// volume group with one volume across them.
fn shr(lv_data: &[u8]) -> (Vec<Vec<u8>>, u64) {
    let pv0 = 12 * MIB; // RAID 5 data: 2 data disks × 6 MiB
    let pv1 = 6 * MIB;
    let spec = vg(
        vec![pv0, pv1],
        vec![Lv::new(
            "lv",
            vec![Seg::Linear { pv: 0, pe: 0, extents: 11 }, Seg::Linear { pv: 1, pe: 0, extents: 5 }],
            lv_data.to_vec(),
        )],
    );
    let p = pvs(&spec);
    let mut r5 = MdSpec::new(5, 3, 64 << 10, Sb::V12);
    r5.name = "DiskStation:2".into();
    let mut r1 = MdSpec::new(1, 2, 0, Sb::V12);
    r1.uuid[0] ^= 0x55;
    r1.name = "DiskStation:3".into();
    let m5 = members(&r5, &p[0]);
    let m1 = members(&r1, &p[1]);
    let disks: Vec<Vec<u8>> = (0..3)
        .map(|i| {
            let mut d = mbr_disk(&m5[i], 0xfd);
            if i < 2 {
                // A second partition right after the first.
                let at = d.len();
                d.extend_from_slice(&m1[i]);
                d[462 + 4] = 0xfd;
                d[462 + 8..462 + 12].copy_from_slice(&((at / 512) as u32).to_le_bytes());
                d[462 + 12..462 + 16].copy_from_slice(&((m1[i].len() / 512) as u32).to_le_bytes());
            }
            d
        })
        .collect();
    (disks, lv_data.len() as u64)
}

#[test]
fn synology_shr_is_one_set_and_survives_a_missing_disk() {
    let data = pattern((16 * EXT) as usize, 8);
    let (ds, len) = shr(&data);
    for gone in [None, Some(0), Some(1), Some(2)] {
        let left: Vec<Vec<u8>> =
            ds.iter().enumerate().map(|(i, d)| if Some(i) == gone { vec![0u8; 8192] } else { d.clone() }).collect();
        let sets = assemble(&disks(left));
        assert_eq!(sets.len(), 1, "without {gone:?}: {sets:#?}");
        let s = &sets[0];
        let src = s.source.clone().unwrap_or_else(|| panic!("without {gone:?}: {:?}", s.problem));
        assert_eq!(src.len(), len);
        assert!(read(&*src, 0, data.len()) == data, "without {gone:?}");
        assert_eq!(s.level(), Some(Level::Raid5));
        let (found, of, _) = s.disk_counts();
        assert_eq!((found, of), (if gone.is_some() { 2 } else { 3 }, 3), "without {gone:?}");
        assert!(s.aliases.iter().any(|a| a.starts_with("md-")));
    }
}

#[test]
fn deleted_file_on_fat32_in_lvm_on_degraded_raid5_is_found() {
    use foundling_testkit::fat::{FatImage, FatKind, Layout};
    let mut img = FatImage::format(FatKind::Fat32, 34 << 20, 4096, "NAS");
    let body = pattern(300_000, 9);
    let f = img.add_file(img.root(), "Holiday at the beach.jpg", &body, Layout::Contiguous);
    img.delete(f);
    let fat = img.into_bytes();
    let extents = (fat.len() as u64).div_ceil(EXT);
    let mut lv = fat.clone();
    lv.resize((extents * EXT) as usize, 0);
    let spec = vg(
        vec![(extents + 2) * EXT + 2 * MIB],
        vec![Lv::new("volume_1", vec![Seg::Linear { pv: 0, pe: 0, extents }], lv)],
    );
    let mut pv = pvs(&spec).swap_remove(0);
    let r5 = MdSpec::new(5, 3, 64 << 10, Sb::V12);
    pv.resize(pv.len().next_multiple_of(2 * (64 << 10)), 0);
    let mut m = members(&r5, &pv);
    m.remove(1); // one disk missing
    let sets = assemble(&disks(m.into_iter().map(|d| mbr_disk(&d, 0xfd)).collect()));
    assert_eq!(sets.len(), 1);
    let src = sets[0].source.clone().unwrap();
    let d = foundling_engine::discover(&src, foundling_engine::DiscoverOptions { deep: false });
    assert_eq!(d.volumes.len(), 1, "{:?}", d.volumes);
    assert_eq!(d.volumes[0].label.as_deref(), Some("NAS"));
    let v = foundling_engine::open(&src, &d.volumes[0]).unwrap();
    let l = foundling_engine::scan(&v, foundling_engine::ScanOptions::default(), &mut |_| ControlFlow::Continue(()));
    let e = l.entries.iter().find(|e| e.name == "Holiday at the beach.jpg").expect("the deleted file");
    assert_eq!(e.origin, foundling_core::Origin::Deleted);
    let mut got = Vec::new();
    for x in &e.extents {
        got.extend(read(&**v.source(), x.offset, x.len as usize));
    }
    got.truncate(body.len());
    assert!(got == body);
}

#[test]
fn damaged_metadata_is_said_never_a_crash() {
    let data = pattern((2 * EXT) as usize, 10);
    let spec = vg(vec![8 * MIB], vec![Lv::new("lv", vec![Seg::Linear { pv: 0, pe: 0, extents: 2 }], data)]);
    let good = pvs(&spec).swap_remove(0);
    // Scribble over the metadata text in many places.
    for at in (4096 + 512..4096 + 1400).step_by(37) {
        let mut d = good.clone();
        d[at] = b'{';
        d[at + 1] = 0xff;
        for s in assemble(&disks(vec![d])) {
            if let Some(src) = &s.source {
                let _ = src.read_at(0, &mut [0u8; 512]);
            }
        }
    }
    // Text gone entirely: the PV is named, nothing to read.
    let mut d = good.clone();
    d[4096 + 512..4096 + 4096].fill(0);
    let sets = assemble(&disks(vec![d]));
    assert_eq!(sets.len(), 1);
    assert!(matches!(sets[0].problem, Some(Problem::Damaged(_))));
    // Absurd sizes in the header.
    let mut d = good;
    d[4096 + 48..4096 + 56].copy_from_slice(&u64::MAX.to_le_bytes());
    let _ = assemble(&disks(vec![d]));
}
