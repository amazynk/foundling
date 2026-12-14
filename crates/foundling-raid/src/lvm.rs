//! LVM2, read-only: the physical volume label (`LABELONE`, in one of the
//! first four sectors), its metadata areas (a header, then the text
//! metadata in a circular buffer), and the logical volumes the text
//! describes, read through their segments. Linear and striped segments are
//! read directly; mirror and raid0/1/4/5/6/10 volumes through their hidden
//! images (the parity ones with md's own arithmetic, [`MdArray`], as
//! dm-raid does, and RAID 6's rotating DDF layouts, LVM's default, with
//! [`rotating`]); thin volumes through their pool's metadata
//! ([`thin`]); old-style snapshots through their exception store
//! ([`snapshot`]); cached volumes through the cache's metadata
//! ([`cache`]), or as their origin with a note when it can't be read.
//! VDO volumes are named as not supported.
//!
//! Layouts as lvm2's own format notes and libyal's libvslvm documentation
//! describe them.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, Slice, check_bounds, read_vec};

use crate::array::{ArrayError, Geometry, Level, MdArray};
use crate::meta::{self, Section, Value};

pub mod cache;
pub mod pdata;
pub mod rotating;
pub mod snapshot;
pub mod thin;

/// lvm2's CRC: the reflected CRC-32 polynomial, started at this value,
/// with no final inversion.
pub const INITIAL_CRC: u32 = 0xf597_a6cf;

/// The metadata area header's signature.
pub const MDA_MAGIC: &[u8; 16] = b" LVM2 x[5A%r0N*>";

const MAX_METADATA: u64 = 16 << 20;

/// lvm2's `calc_crc`.
pub fn crc(initial: u32, data: &[u8]) -> u32 {
    // crc32fast keeps the register inverted between calls: hand it the
    // inverted start and invert its answer back.
    let mut h = crc32fast::Hasher::new_with_initial(!initial);
    h.update(data);
    !h.finalize()
}

/// What a physical volume's label says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PvLabel {
    /// 32 characters, without dashes.
    pub uuid: String,
    pub dev_size: u64,
    /// Metadata areas: (offset, size) in bytes from the PV's start.
    pub metadata_areas: Vec<(u64, u64)>,
    pub crc_ok: bool,
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

/// The PV label on `src`, if it has one.
pub fn probe_label(src: &dyn BlockSource) -> Option<PvLabel> {
    if src.len() < 4096 {
        return None;
    }
    let first = read_vec(src, 0, 2048).ok()?;
    for (i, s) in first.as_chunks::<512>().0.iter().enumerate() {
        if let Some(l) = parse_label(s, i as u64) {
            return Some(l);
        }
    }
    None
}

/// Parse one 512-byte sector as a label found at sector `sector`.
pub fn parse_label(s: &[u8; 512], sector: u64) -> Option<PvLabel> {
    if &s[..8] != b"LABELONE" || &s[24..32] != b"LVM2 001" || le64(s, 8) != sector {
        return None;
    }
    let crc_ok = crc(INITIAL_CRC, &s[20..]) == le32(s, 16);
    let h = le32(s, 20) as usize;
    if !(32..=512 - 40).contains(&h) {
        return None;
    }
    let uuid: String = s[h..h + 32].iter().map(|&c| c as char).collect();
    if !uuid.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let dev_size = le64(s, h + 32);
    // Data areas, a zero entry, metadata areas, a zero entry.
    let mut pos = h + 40;
    let mut lists: [Vec<(u64, u64)>; 2] = [Vec::new(), Vec::new()];
    for list in &mut lists {
        while pos + 16 <= 512 {
            let (o, n) = (le64(s, pos), le64(s, pos + 8));
            pos += 16;
            if o == 0 {
                break;
            }
            list.push((o, n));
        }
    }
    let [_, metadata_areas] = lists;
    Some(PvLabel { uuid, dev_size, metadata_areas, crc_ok })
}

/// The current metadata text in each of the PV's metadata areas.
pub fn read_metadata(src: &dyn BlockSource, label: &PvLabel) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for &(start, size) in &label.metadata_areas {
        match read_area(src, start, size) {
            Ok(t) => out.push(t),
            Err(e) => log::debug!("lvm: metadata area at {start}: {e}"),
        }
    }
    out
}

fn read_area(src: &dyn BlockSource, start: u64, size: u64) -> Result<Vec<u8>, String> {
    let h = read_vec(src, start, 512).map_err(|e| e.to_string())?;
    if &h[4..20] != MDA_MAGIC {
        return Err("no metadata area header".into());
    }
    if crc(INITIAL_CRC, &h[4..]) != le32(&h, 0) {
        log::debug!("lvm: metadata area header at {start} fails its checksum; reading it anyway");
    }
    let mut pos = 40;
    while pos + 24 <= 512 {
        let (off, len, sum, flags) = (le64(&h, pos), le64(&h, pos + 8), le32(&h, pos + 16), le32(&h, pos + 20));
        pos += 24;
        if off == 0 {
            break;
        }
        if flags & 1 != 0 {
            continue; // "ignored"
        }
        if len == 0 || len > MAX_METADATA || off >= size || size <= 512 {
            return Err(format!("metadata of {len} bytes at {off} doesn't fit the area"));
        }
        // A circular buffer after the 512-byte header: text running past
        // the area's end goes on right after the header.
        let first = len.min(size - off);
        let mut text = read_vec(src, start + off, first as usize).map_err(|e| e.to_string())?;
        if first < len {
            let rest = len - first;
            if rest > size - 512 {
                return Err("metadata wraps past its area".into());
            }
            text.extend(read_vec(src, start + 512, rest as usize).map_err(|e| e.to_string())?);
        }
        if crc(INITIAL_CRC, &text) != sum {
            log::debug!("lvm: metadata text at {start}+{off} fails its checksum; reading it anyway");
        }
        while text.last() == Some(&0) {
            text.pop();
        }
        return Ok(text);
    }
    Err("no current metadata".into())
}

/// A PV as the volume group's metadata lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PvRef {
    pub name: String,
    /// Without dashes.
    pub id: String,
    pub pe_start: u64,
    pub pe_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegKind {
    /// Linear is striped over one PV.
    Striped {
        stripe_bytes: u64,
        stripes: Vec<(String, u64)>,
    },
    /// Old-style mirror: each leg an LV and a starting extent.
    Mirror {
        legs: Vec<(String, u64)>,
    },
    /// raid1: whole image LVs.
    Raid1 {
        images: Vec<String>,
    },
    Raid0 {
        stripe_bytes: u64,
        images: Vec<String>,
    },
    /// dm-raid with parity or striped copies (raid4/5/6/10): md's level
    /// and layout number over whole image LVs.
    Raid {
        /// LVM's name for it (`raid5_ls`…), for messages.
        ty: String,
        level: Level,
        layout: u32,
        stripe_bytes: u64,
        images: Vec<String>,
        /// LVM changed or was changing its shape (`reshape_len`).
        reshaped: bool,
    },
    /// A thin pool: its metadata and data LVs.
    ThinPool {
        metadata: String,
        data: String,
        transaction: u64,
    },
    /// A thin volume: device `device_id` of the pool LV `pool`.
    Thin {
        pool: String,
        device_id: u64,
        external_origin: Option<String>,
    },
    /// An old-style snapshot of `origin`, its changes in `cow`.
    Snapshot {
        origin: String,
        cow: String,
    },
    /// A cached volume: `origin` with the cache `pool` in front.
    Cache {
        pool: String,
        origin: String,
        mode: Option<String>,
        /// A cache volume rather than a cache pool: (metadata, data) as
        /// (start, length) in bytes inside `pool`.
        cachevol: Option<[(u64, u64); 2]>,
    },
    CachePool {
        data: String,
        metadata: String,
        mode: Option<String>,
    },
    /// dm-writecache in front of `origin`.
    Writecache {
        origin: String,
    },
    /// Reads fail (LVM puts it where a lost image was).
    Error,
    /// Reads as zeros.
    Zero,
    Other(String),
}

/// md's level and layout number for dm-raid's segment type (dm-raid's
/// table of RAID types; raid10's layout gets its copies later).
fn raid_type(ty: &str) -> Option<(Level, u32)> {
    // md's layout numbers: 0 left-asymmetric, 1 right-asymmetric,
    // 2 left-symmetric, 3 right-symmetric, 4 parity first, 5 parity last;
    // RAID 6 also 8/9/10 (rotating, zero restart / N restart / N continue,
    // the DDF layouts) and 16–20 (a RAID 5 layout plus Q on the last disk).
    Some(match ty {
        // dm-raid's raid4 is md's RAID 5 with the parity on the first image.
        "raid4" => (Level::Raid5, 4),
        "raid5" | "raid5_ls" => (Level::Raid5, 2),
        "raid5_la" => (Level::Raid5, 0),
        "raid5_ra" => (Level::Raid5, 1),
        "raid5_rs" => (Level::Raid5, 3),
        "raid5_n" => (Level::Raid5, 5),
        "raid6" | "raid6_zr" => (Level::Raid6, 8),
        "raid6_nr" => (Level::Raid6, 9),
        "raid6_nc" => (Level::Raid6, 10),
        "raid6_n_6" => (Level::Raid6, 5),
        "raid6_la_6" => (Level::Raid6, 16),
        "raid6_ra_6" => (Level::Raid6, 17),
        "raid6_ls_6" => (Level::Raid6, 18),
        "raid6_rs_6" => (Level::Raid6, 19),
        "raid6_0_6" => (Level::Raid6, 20),
        "raid10" | "raid10_near" => (Level::Raid10, 1 << 8),
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegDef {
    pub start_extent: u64,
    pub extent_count: u64,
    pub kind: SegKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LvDef {
    pub name: String,
    pub visible: bool,
    pub segments: Vec<SegDef>,
}

/// A volume group, from its metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vg {
    pub name: String,
    /// Without dashes.
    pub id: String,
    pub seqno: u64,
    pub extent_bytes: u64,
    pub pvs: Vec<PvRef>,
    pub lvs: Vec<LvDef>,
}

fn undash(s: &str) -> String {
    s.chars().filter(|&c| c != '-').collect()
}

fn pairs(list: &[Value]) -> Vec<(String, u64)> {
    list.chunks(2)
        .filter_map(|p| match p {
            [Value::Str(s), Value::Int(i)] => Some((s.clone(), u64::try_from(*i).ok()?)),
            _ => None,
        })
        .collect()
}

fn names(list: &[Value]) -> Vec<String> {
    list.iter()
        .filter_map(|v| match v {
            Value::Str(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// Parse the metadata text of a volume group.
pub fn parse_vg(text: &[u8]) -> Result<Vg, String> {
    let top = meta::parse(text)?;
    let (name, vg) = top.sections().next().ok_or("no volume group in the metadata")?;
    vg_from(name, vg)
}

fn vg_from(name: &str, vg: &Section) -> Result<Vg, String> {
    let id = undash(vg.str("id").ok_or("the volume group has no id")?);
    let extent_bytes = vg.uint("extent_size").filter(|&e| e > 0 && e <= 1 << 32).ok_or("bad extent size")? * 512;
    let mut pvs = Vec::new();
    for (pname, pv) in vg.section("physical_volumes").map(|s| s.sections().collect::<Vec<_>>()).unwrap_or_default() {
        pvs.push(PvRef {
            name: pname.to_string(),
            id: undash(pv.str("id").unwrap_or("")),
            pe_start: pv.uint("pe_start").unwrap_or(0).saturating_mul(512),
            pe_count: pv.uint("pe_count").unwrap_or(0),
        });
    }
    let mut lvs = Vec::new();
    for (lname, lv) in vg.section("logical_volumes").map(|s| s.sections().collect::<Vec<_>>()).unwrap_or_default() {
        let mut segments = Vec::new();
        for (_, seg) in lv.sections() {
            let ty = seg.str("type").unwrap_or("striped");
            let stripe_bytes = seg.uint("stripe_size").unwrap_or(0).saturating_mul(512);
            let kind = match ty {
                "striped" | "linear" => {
                    SegKind::Striped { stripe_bytes, stripes: pairs(seg.list("stripes").unwrap_or_default()) }
                }
                "mirror" => SegKind::Mirror { legs: pairs(seg.list("mirrors").unwrap_or_default()) },
                // raids = [meta0, image0, meta1, image1, …]
                "raid1" => SegKind::Raid1 {
                    images: names(seg.list("raids").unwrap_or_default()).into_iter().skip(1).step_by(2).collect(),
                },
                "raid0" => SegKind::Raid0 { stripe_bytes, images: names(seg.list("raids").unwrap_or_default()) },
                "raid0_meta" => SegKind::Raid0 {
                    stripe_bytes,
                    images: names(seg.list("raids").unwrap_or_default()).into_iter().skip(1).step_by(2).collect(),
                },
                "thin-pool" => SegKind::ThinPool {
                    metadata: seg.str("metadata").unwrap_or("").to_string(),
                    data: seg.str("pool").unwrap_or("").to_string(),
                    transaction: seg.uint("transaction_id").unwrap_or(0),
                },
                "thin" => SegKind::Thin {
                    pool: seg.str("thin_pool").unwrap_or("").to_string(),
                    device_id: seg.uint("device_id").unwrap_or(u64::MAX),
                    external_origin: seg.str("external_origin").map(str::to_string),
                },
                "snapshot" => SegKind::Snapshot {
                    origin: seg.str("origin").unwrap_or("").to_string(),
                    cow: seg.str("cow_store").unwrap_or("").to_string(),
                },
                "cache" => {
                    let sectors = |k: &str| seg.uint(k).and_then(|v| v.checked_mul(512));
                    let cachevol = match (
                        sectors("metadata_start"),
                        sectors("metadata_len"),
                        sectors("data_start"),
                        sectors("data_len"),
                    ) {
                        (Some(ms), Some(ml), Some(ds), Some(dl)) => Some([(ms, ml), (ds, dl)]),
                        _ => None,
                    };
                    SegKind::Cache {
                        pool: seg.str("cache_pool").unwrap_or("").to_string(),
                        origin: seg.str("origin").unwrap_or("").to_string(),
                        mode: seg.str("cache_mode").map(str::to_string),
                        cachevol,
                    }
                }
                "cache-pool" => SegKind::CachePool {
                    data: seg.str("data").unwrap_or("").to_string(),
                    metadata: seg.str("metadata").unwrap_or("").to_string(),
                    mode: seg.str("cache_mode").map(str::to_string),
                },
                "writecache" => SegKind::Writecache { origin: seg.str("origin").unwrap_or("").to_string() },
                "error" => SegKind::Error,
                "zero" => SegKind::Zero,
                other => match raid_type(other) {
                    Some((level, mut layout)) => {
                        if level == Level::Raid10 {
                            layout |= seg.uint("data_copies").unwrap_or(2).min(255) as u32;
                        }
                        let all = names(seg.list("raids").unwrap_or_default());
                        SegKind::Raid {
                            ty: other.to_string(),
                            level,
                            layout,
                            stripe_bytes,
                            images: all.into_iter().skip(1).step_by(2).collect(),
                            reshaped: seg.uint("reshape_len").is_some_and(|r| r > 0)
                                || seg.uint("data_offset").is_some_and(|r| r > 0),
                        }
                    }
                    None => SegKind::Other(other.to_string()),
                },
            };
            segments.push(SegDef {
                start_extent: seg.uint("start_extent").unwrap_or(0),
                extent_count: seg.uint("extent_count").unwrap_or(0),
                kind,
            });
        }
        segments.sort_by_key(|s| s.start_extent);
        lvs.push(LvDef { name: lname.to_string(), visible: lv.strings("status").contains(&"VISIBLE"), segments });
    }
    Ok(Vg { name: name.to_string(), id, seqno: vg.uint("seqno").unwrap_or(0), extent_bytes, pvs, lvs })
}

#[derive(Debug)]
enum Area {
    /// Stripes over PVs (or LV images): each (source, byte offset).
    Stripes { stripe_bytes: u64, legs: Vec<(Option<SharedSource>, u64)> },
    /// Copies: the first readable one wins.
    Copies(Vec<(SharedSource, u64)>),
    /// A device of its own (an md array over RAID images, a thin volume,
    /// a snapshot, a cached volume), read from `base` plus the offset
    /// into the segment.
    Dev { src: SharedSource, base: u64 },
    /// LVM's `error` segment: reads fail.
    Error,
    /// LVM's `zero` segment.
    Zero,
}

#[derive(Debug)]
struct Seg {
    start: u64,
    len: u64,
    area: Area,
}

/// A logical volume read through its segments.
#[derive(Debug)]
pub struct LvSource {
    name: String,
    len: u64,
    segs: Vec<Seg>,
    sector: u32,
    notes: Vec<String>,
}

/// `e`, for a read at `off` of the volume built on what failed.
pub(crate) fn relocate(e: ReadError, off: u64) -> ReadError {
    match e {
        ReadError::BadSector { .. } => ReadError::BadSector { offset: off },
        ReadError::NotImaged { .. } => ReadError::NotImaged { offset: off },
        ReadError::Io { source, .. } => ReadError::Io { offset: off, source },
        e => ReadError::Io {
            offset: off,
            source: io::Error::new(io::ErrorKind::InvalidData, format!("past the end of what it's built on: {e}")),
        },
    }
}

impl LvSource {
    /// Things worth saying in the log about how it's read (English, no
    /// names): e.g. a cached volume read without its cache.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    fn seg_at(&self, off: u64) -> Option<(&Seg, u64)> {
        let i = self.segs.partition_point(|s| s.start <= off).checked_sub(1)?;
        let s = &self.segs[i];
        let so = off - s.start;
        (so < s.len).then_some((s, so))
    }

    fn piece(&self, off: u64, buf: &mut [u8]) -> Result<usize, ReadError> {
        let fail = || ReadError::Io {
            offset: off,
            source: io::Error::new(io::ErrorKind::InvalidData, "on a disk that isn't here"),
        };
        let (s, so) = self.seg_at(off).ok_or_else(fail)?;
        let n = buf.len().min((s.len - so) as usize);
        match &s.area {
            Area::Stripes { stripe_bytes, legs } => {
                let (leg, at, n) = if legs.len() == 1 {
                    (&legs[0], so, n)
                } else {
                    let sb = *stripe_bytes;
                    let chunk = so / sb;
                    let k = (chunk % legs.len() as u64) as usize;
                    let row = chunk / legs.len() as u64;
                    let inn = so % sb;
                    (&legs[k], row * sb + inn, n.min((sb - inn) as usize))
                };
                match &leg.0 {
                    Some(src) => src.read_at(leg.1.saturating_add(at), &mut buf[..n]).map_err(|e| match e {
                        ReadError::BadSector { .. } => ReadError::BadSector { offset: off },
                        _ => fail(),
                    })?,
                    None => return Err(fail()),
                }
                Ok(n)
            }
            Area::Copies(legs) => {
                for (src, base) in legs {
                    if src.read_at(base.saturating_add(so), &mut buf[..n]).is_ok() {
                        return Ok(n);
                    }
                }
                Err(fail())
            }
            Area::Dev { src, base } => {
                let at = base.checked_add(so).ok_or_else(fail)?;
                src.read_at(at, &mut buf[..n]).map_err(|e| relocate(e, off))?;
                Ok(n)
            }
            Area::Error => Err(fail()),
            Area::Zero => {
                buf[..n].fill(0);
                Ok(n)
            }
        }
    }
}

impl BlockSource for LvSource {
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
            pos += self.piece(offset + pos as u64, &mut buf[pos..])?;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("logical volume {}", self.name)
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        let Some((s, so)) = self.seg_at(offset) else { return 0 };
        let len = len.min(s.len - so);
        match &s.area {
            Area::Zero => len,
            Area::Dev { src, base } => base.checked_add(so).map_or(0, |at| src.known_zeros(at, len).min(len)),
            _ => 0,
        }
    }
}

/// Why an LV isn't read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LvProblem {
    /// Stored in a way Foundling doesn't read (an English sentence:
    /// "VDO volumes … aren't supported").
    Unsupported(String),
    Invalid(String),
    /// Not a volume to search but one that holds others (a thin pool, a
    /// cache pool): they're read instead.
    Holder(String),
}

impl LvProblem {
    fn unsupported_type(t: &str) -> Self {
        Self::Unsupported(match t {
            "vdo" | "vdo-pool" => "VDO volumes (deduplicated and compressed by Linux) aren't supported".into(),
            t => format!("{t} volumes aren't supported"),
        })
    }
}

impl std::fmt::Display for LvProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(s) | Self::Invalid(s) | Self::Holder(s) => f.write_str(s),
        }
    }
}

/// How deep volumes may be built on volumes (a thin pool's data on a
/// cached volume on RAID images…).
const MAX_NESTING: u32 = 8;
/// How many volumes one build may put together, nested ones included.
const MAX_BUILDS: u32 = 4096;

/// Builds the volume group's LVs from its PVs (`pvs`: PV name in the
/// metadata → the PV's source, `None` when missing).
#[derive(Debug)]
pub struct Builder<'a> {
    vg: &'a Vg,
    pvs: HashMap<String, Option<SharedSource>>,
    builds: Cell<u32>,
    pools: RefCell<HashMap<String, Arc<thin::Pool>>>,
}

fn invalid(s: impl Into<String>) -> LvProblem {
    LvProblem::Invalid(s.into())
}

impl<'a> Builder<'a> {
    pub fn new(vg: &'a Vg, pvs: HashMap<String, Option<SharedSource>>) -> Self {
        Self { vg, pvs, builds: Cell::new(0), pools: RefCell::new(HashMap::new()) }
    }

    fn lv(&self, name: &str) -> Result<&'a LvDef, LvProblem> {
        self.vg.lvs.iter().find(|l| l.name == name).ok_or_else(|| invalid(format!("no volume {name}")))
    }

    /// The LV named `name`. An old-style snapshot's visible volume (the
    /// store of its changes) reads as the snapshot.
    pub fn build(&self, name: &str) -> Result<LvSource, LvProblem> {
        self.builds.set(0);
        let snap = self
            .vg
            .lvs
            .iter()
            .find(|l| l.segments.iter().any(|s| matches!(&s.kind, SegKind::Snapshot { cow, .. } if cow == name)));
        match snap {
            Some(l) if l.name != name => {
                let mut s = self.build_at(&l.name, 0)?;
                s.name = name.to_string();
                Ok(s)
            }
            _ => self.build_at(name, 0),
        }
    }

    /// LV `name` as a source, its notes added to `notes`.
    fn sub(&self, name: &str, depth: u32, notes: &mut Vec<String>) -> Result<SharedSource, LvProblem> {
        let s = self.build_at(name, depth + 1)?;
        for n in &s.notes {
            if !notes.contains(n) {
                notes.push(n.clone());
            }
        }
        Ok(Arc::new(s))
    }

    /// Whether nothing of LV `name` is here: every part of it on missing
    /// PVs or `error` segments (a RAID image whose disk is gone).
    fn gone(&self, name: &str, depth: u32) -> bool {
        let Ok(lv) = self.lv(name) else { return true };
        depth < MAX_NESTING
            && !lv.segments.is_empty()
            && lv.segments.iter().all(|s| match &s.kind {
                SegKind::Striped { stripes, .. } => {
                    stripes.iter().all(|(pv, _)| self.pvs.get(pv).is_none_or(Option::is_none))
                }
                SegKind::Error => true,
                SegKind::Mirror { legs } => legs.iter().all(|(l, _)| self.gone(l, depth + 1)),
                SegKind::Raid1 { images } => images.iter().all(|l| self.gone(l, depth + 1)),
                _ => false,
            })
    }

    fn thin_pool(&self, name: &str, depth: u32, notes: &mut Vec<String>) -> Result<Arc<thin::Pool>, LvProblem> {
        if let Some(p) = self.pools.borrow().get(name) {
            return Ok(p.clone());
        }
        let lv = self.lv(name).map_err(|_| invalid(format!("its thin pool {name} isn't in the volume group")))?;
        let Some(SegKind::ThinPool { metadata, data, transaction }) = lv.segments.first().map(|s| &s.kind) else {
            return Err(invalid(format!("{name} isn't a thin pool")));
        };
        let meta = self.sub(metadata, depth, notes)?;
        let data = self.sub(data, depth, notes)?;
        let p = thin::Pool::open(meta, data).map_err(LvProblem::Invalid)?;
        if p.transaction != *transaction {
            log::debug!(
                "lvm: thin pool {name}: its metadata is at transaction {}, LVM's at {transaction}",
                p.transaction
            );
        }
        let p = Arc::new(p);
        self.pools.borrow_mut().insert(name.to_string(), p.clone());
        Ok(p)
    }

    /// A cached volume: the origin with the cache's blocks, or the origin
    /// alone (with a note) when the cache can't be read.
    #[allow(clippy::too_many_arguments)]
    fn cached(
        &self,
        name: &str,
        pool: &str,
        origin: &str,
        mode: Option<&str>,
        cachevol: Option<[(u64, u64); 2]>,
        len: u64,
        depth: u32,
        notes: &mut Vec<String>,
    ) -> Result<SharedSource, LvProblem> {
        let origin = self.sub(origin, depth, notes)?;
        let pool_lv = self.lv(pool)?;
        let pool_seg = pool_lv.segments.first().map(|s| &s.kind);
        let mode = mode.or(match pool_seg {
            Some(SegKind::CachePool { mode, .. }) => mode.as_deref(),
            _ => None,
        });
        // Writethrough: every write reached the origin too. Passthrough:
        // the cache isn't used.
        if matches!(mode, Some("writethrough" | "passthrough")) {
            log::debug!("lvm: {name}: a {} cache; the origin holds everything", mode.unwrap_or_default());
            return Ok(origin);
        }
        let parts = match (pool_seg, cachevol) {
            (Some(SegKind::CachePool { data, metadata, .. }), _) => {
                Some((self.sub(metadata, depth, notes)?, self.sub(data, depth, notes)?))
            }
            (_, Some([(ms, ml), (ds, dl)])) => {
                let vol = self.sub(pool, depth, notes)?;
                let fits = |s: u64, l: u64| s.checked_add(l).is_some_and(|e| e <= vol.len());
                if !fits(ms, ml) || !fits(ds, dl) {
                    return Err(invalid(format!("{name}: the cache doesn't fit its volume")));
                }
                let m: SharedSource = Arc::new(Slice::new(vol.clone(), ms, ml));
                let d: SharedSource = Arc::new(Slice::new(vol, ds, dl));
                Some((m, d))
            }
            _ => None,
        };
        let map = match parts {
            Some((m, d)) => cache::read_map(m, d.len()).map(|map| (map, d)),
            None => Err("no cache pool".into()),
        };
        match map {
            Ok((map, data)) => {
                if map.dirty > 0 {
                    let n = "a cached volume's changes not yet written back are read from its cache".to_string();
                    if !notes.contains(&n) {
                        notes.push(n);
                    }
                }
                Ok(Arc::new(cache::CacheDev::new(origin, data, map, len, name.to_string())))
            }
            Err(e) => {
                log::debug!("lvm: {name}: the cache can't be read: {e}");
                notes.push(
                    "a cached volume's cache can't be read: its unwritten changes aren't read; the volume reads \
                     as it was last written back"
                        .into(),
                );
                Ok(origin)
            }
        }
    }

    fn build_at(&self, name: &str, depth: u32) -> Result<LvSource, LvProblem> {
        if depth > MAX_NESTING {
            return Err(invalid("volumes nested too deep"));
        }
        self.builds.set(self.builds.get().saturating_add(1));
        if self.builds.get() > MAX_BUILDS {
            return Err(invalid("volumes built on too many others"));
        }
        let lv = self.lv(name)?;
        let eb = self.vg.extent_bytes;
        let mut segs = Vec::new();
        let mut sector = 512;
        let mut notes = Vec::new();
        for sd in &lv.segments {
            let start = sd.start_extent.checked_mul(eb).ok_or_else(|| invalid("segment too big"))?;
            let len = sd.extent_count.checked_mul(eb).ok_or_else(|| invalid("segment too big"))?;
            if len > 1 << 60 {
                return Err(invalid(format!("{name} is impossibly big")));
            }
            let mut image = |n: &str, at: u64| -> Result<(SharedSource, u64), LvProblem> {
                Ok((self.sub(n, depth, &mut notes)?, at))
            };
            let area = match &sd.kind {
                SegKind::Striped { stripe_bytes, stripes } => {
                    if stripes.is_empty() || (stripes.len() > 1 && *stripe_bytes == 0) {
                        return Err(invalid(format!("{name}: a striped segment without stripes")));
                    }
                    let mut legs = Vec::new();
                    for (pv, pe) in stripes {
                        let r = self.vg.pvs.iter().find(|p| &p.name == pv);
                        let src = self.pvs.get(pv).cloned().flatten();
                        if let Some(s) = &src {
                            sector = sector.max(s.sector_size());
                        }
                        let base = r.map_or(0, |r| r.pe_start).saturating_add(pe.saturating_mul(eb));
                        legs.push((src, base));
                    }
                    Area::Stripes { stripe_bytes: *stripe_bytes, legs }
                }
                SegKind::Mirror { legs } => {
                    let l: Result<Vec<_>, _> = legs.iter().map(|(n, e)| image(n, e.saturating_mul(eb))).collect();
                    Area::Copies(l?)
                }
                SegKind::Raid1 { images } => {
                    let l: Result<Vec<_>, _> = images.iter().map(|n| image(n, 0)).collect();
                    Area::Copies(l?)
                }
                SegKind::Raid0 { stripe_bytes, images } => {
                    if images.is_empty() || *stripe_bytes == 0 {
                        return Err(invalid(format!("{name}: raid0 without images")));
                    }
                    // Each image holds its share of this segment from its start.
                    let l: Result<Vec<_>, _> = images.iter().map(|n| image(n, 0).map(|(s, o)| (Some(s), o))).collect();
                    Area::Stripes { stripe_bytes: *stripe_bytes, legs: l? }
                }
                SegKind::Raid { ty, level, layout, stripe_bytes, images, reshaped } => {
                    if *reshaped {
                        // Where each image's data starts after a reshape, and how far
                        // a reshape got, are kept only in dm-raid's own superblock
                        // (the rmeta image), whose format isn't documented.
                        return Err(LvProblem::Unsupported(format!(
                            "{ty} volumes LVM has reshaped (changed their disks or layout) aren't supported: where \
                             their data now starts is kept in a record whose format isn't published"
                        )));
                    }
                    let n = images.len();
                    if !(2..=64).contains(&n) {
                        return Err(invalid(format!("{name}: {ty} with {n} images")));
                    }
                    let mut members = Vec::with_capacity(n);
                    for img in images {
                        members.push(if self.gone(img, depth + 1) { None } else { Some(image(img, 0)?.0) });
                    }
                    let found = members.iter().flatten().count();
                    let dev_bytes = members.iter().flatten().map(|m| m.len()).min().unwrap_or(0);
                    let geo = Geometry {
                        level: *level,
                        layout: *layout,
                        chunk: *stripe_bytes,
                        raid_disks: n,
                        dev_bytes,
                        member_bytes: vec![dev_bytes; n],
                        raid0_layout_known: false,
                    };
                    let a: Result<SharedSource, ArrayError> =
                        if *level == Level::Raid6 && (rotating::ZERO_RESTART..=rotating::N_CONTINUE).contains(layout) {
                            rotating::Rotating::new(*layout, *stripe_bytes, dev_bytes, members, name.to_string())
                                .map(|a| Arc::new(a) as SharedSource)
                        } else if *level == Level::Raid6 && crate::array::RAID5_PLUS_Q.contains(layout) {
                            // A RAID 5 taken over as RAID 6 (lvmraid(7): "Same as
                            // raid5_ls for N-1 devices with fixed Q-Syndrome N"):
                            // LVM fills the new Q image in the background and the
                            // text doesn't say how far it got, so Q isn't used.
                            let n = "a RAID 6 volume in a layout kept from RAID 5 (its Q image may still be being \
                                     filled): one missing image is rebuilt from P, a second can't be"
                                .to_string();
                            if !notes.contains(&n) {
                                notes.push(n);
                            }
                            MdArray::new(geo, members, name.to_string())
                                .and_then(MdArray::without_q)
                                .map(|a| Arc::new(a) as SharedSource)
                        } else {
                            MdArray::new(geo, members, name.to_string()).map(|a| Arc::new(a) as SharedSource)
                        };
                    let a = a.map_err(|e| match e {
                        ArrayError::TooFew { found, needed } => {
                            invalid(format!("only {found} of the {needed} images it needs are here"))
                        }
                        ArrayError::Unsupported(s) => {
                            LvProblem::Unsupported(format!("{ty} volumes aren't supported ({s})"))
                        }
                        ArrayError::Invalid(s) => invalid(format!("{name}: {s}")),
                    })?;
                    if a.len() < len {
                        return Err(invalid(format!("{name}: its images are smaller than the volume")));
                    }
                    if found < n {
                        notes.push(format!("{} of {n} RAID images missing; read through the others", n - found));
                    }
                    sector = sector.max(a.sector_size());
                    Area::Dev { src: a, base: 0 }
                }
                SegKind::ThinPool { .. } => {
                    return Err(LvProblem::Holder("a thin pool: its thin volumes are read instead".into()));
                }
                SegKind::CachePool { .. } => {
                    return Err(LvProblem::Holder("a cache pool: the volume it caches is read instead".into()));
                }
                SegKind::Thin { pool, device_id, external_origin } => {
                    let p = self.thin_pool(pool, depth, &mut notes)?;
                    let origin = match external_origin {
                        Some(o) => Some(self.sub(o, depth, &mut notes)?),
                        None => None,
                    };
                    let total = start.checked_add(len).ok_or_else(|| invalid("segment too big"))?;
                    let dev = thin::ThinDev::new(p, *device_id, total, origin, name.to_string())
                        .map_err(LvProblem::Invalid)?;
                    Area::Dev { src: Arc::new(dev), base: start }
                }
                SegKind::Snapshot { origin, cow } => {
                    let o = self.sub(origin, depth, &mut notes)?;
                    let c = self.sub(cow, depth, &mut notes)?;
                    let store = snapshot::read_store(&*c, len).map_err(LvProblem::Invalid)?;
                    Area::Dev {
                        src: Arc::new(snapshot::SnapshotDev::new(o, c, Arc::new(store), len, name.into())),
                        base: 0,
                    }
                }
                SegKind::Cache { pool, origin, mode, cachevol } => {
                    let src = self.cached(name, pool, origin, mode.as_deref(), *cachevol, len, depth, &mut notes)?;
                    Area::Dev { src, base: 0 }
                }
                SegKind::Writecache { origin } => {
                    let n = "a volume with a write cache reads as it was last written back: changes still only in \
                             its cache aren't read"
                        .to_string();
                    if !notes.contains(&n) {
                        notes.push(n);
                    }
                    Area::Dev { src: self.sub(origin, depth, &mut notes)?, base: 0 }
                }
                SegKind::Error => Area::Error,
                SegKind::Zero => Area::Zero,
                SegKind::Other(t) => return Err(LvProblem::unsupported_type(t)),
            };
            if matches!(&area, Area::Copies(c) if c.is_empty()) {
                return Err(invalid(format!("{name}: a mirror without legs")));
            }
            segs.push(Seg { start, len, area });
        }
        let len = segs.iter().map(|s| s.start.saturating_add(s.len)).max().unwrap_or(0);
        if len == 0 || len > 1 << 60 {
            return Err(invalid(format!("{name} is empty or impossibly big ({len} bytes)")));
        }
        Ok(LvSource { name: name.to_string(), len, segs, sector, notes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_near_the_limit_are_refused_not_overflowed() {
        let text = br#"vg {
id = "a"
extent_size = 8192
physical_volumes { pv0 { id = "p" pe_start = 2048 pe_count = 10 } }
logical_volumes {
huge { status = ["VISIBLE"] segment1 { start_extent = 0 extent_count = 4398046511103 type = "striped" stripe_count = 1 stripes = ["pv0", 0] } }
far { status = ["VISIBLE"] segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv0", 4398046511103] } }
}
}"#;
        let vg = parse_vg(text).unwrap();
        let src: SharedSource = std::sync::Arc::new(foundling_block::MemSource::new(vec![0u8; 1 << 20]));
        let b = Builder::new(&vg, HashMap::from([("pv0".to_string(), Some(src))]));
        assert!(matches!(b.build("huge"), Err(LvProblem::Invalid(_))));
        // An extent far past any disk: reading it fails, never overflows.
        let far = b.build("far").unwrap();
        assert!(far.read_at(0, &mut [0u8; 512]).is_err());
    }

    #[test]
    fn crc_matches_the_reference_loop() {
        // lvm2's calc_crc, nibble by nibble.
        const TAB: [u32; 16] = [
            0x00000000, 0x1db71064, 0x3b6e20c8, 0x26d930ac, 0x76dc4190, 0x6b6b51f4, 0x4db26158, 0x5005713c, 0xedb88320,
            0xf00f9344, 0xd6d6a3e8, 0xcb61b38c, 0x9b64c2b0, 0x86d3d2d4, 0xa00ae278, 0xbdbdf21c,
        ];
        let data: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
        let mut c = INITIAL_CRC;
        for &b in &data {
            c ^= u32::from(b);
            c = (c >> 4) ^ TAB[(c & 0xf) as usize];
            c = (c >> 4) ^ TAB[(c & 0xf) as usize];
        }
        assert_eq!(crc(INITIAL_CRC, &data), c);
    }
}
