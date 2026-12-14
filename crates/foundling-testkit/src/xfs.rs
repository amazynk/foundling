//! An XFS image writer for tests, written from the "XFS Algorithms & Data
//! Structures" book and the kernel's XFS documentation, independent of
//! `foundling-xfs`.
//!
//! It formats a volume the way `mkfs.xfs` lays one out and then adds
//! folders and files and deletes them the way Linux does. Everything is
//! written straight through to the image; there is no commit step.
//!
//! - Version 4 (no checksums) and version 5 (CRC-32C on every metadata
//!   structure, self-describing headers with UUID, owner and disk address)
//!   volumes, with or without the directory file-type byte. Block sizes from
//!   512 bytes (v4) or 1 KiB (v5) up; directory blocks of `2^dir_block_log`
//!   file-system blocks.
//! - Every allocation group has its superblock (secondaries are the primary
//!   as formatted and are not updated afterwards, as on a real volume), AGF,
//!   AGI and AGFL, and its free-space (by block and by size) and inode
//!   B-trees. They are rebuilt after every change; their roots stay in the
//!   blocks after the AG headers and further B-tree blocks come from the
//!   AGFL, which is topped up from free space like the kernel's freelist
//!   fixing. The internal log sits in AG 0 and is all zeros.
//! - Inodes come in chunks of 64, allocated on demand (aligned to their own
//!   size, a multiple of `sb_inoalignmt`) and initialised as free inodes.
//!   New folders go to the next AG in turn, files go to their parent's AG;
//!   data follows its inode. The root chunk also holds the realtime bitmap
//!   and summary inodes (`sb_rbmino`, `sb_rsumino`: root + 1 and root + 2)
//!   as `mkfs` makes them.
//! - File data forks are extent lists in the inode or, when they don't fit,
//!   a B-tree (root in the inode, one level of long-format leaf blocks).
//! - Directories switch form with their size like the kernel: short form in
//!   the inode, then a single block, then leaf form (data blocks plus a
//!   leaf block at 32 GiB with the best-free table), then node form (data
//!   blocks, a da-node root at 32 GiB with leaf blocks after it, and a
//!   free-index block at 64 GiB). New entries go into the first free region
//!   that fits (in short form, after the last entry).
//! - Deleting a file removes its entry (short form: the rest moved down, the
//!   old tail left in the inode; block forms: the entry turned into a free
//!   region merged with its neighbours, the name bytes left in place, the
//!   hash entry marked stale in a single-block directory or dropped from the
//!   rebuilt leaf blocks otherwise), frees the inode (link count, extent
//!   count and block count zeroed, mode, size and times kept, the extent
//!   records zeroed or optionally left), and returns its blocks to the
//!   free-space B-trees without clearing them.
//!
//! - Realtime groups (Linux 6.13 and later; [`Options::rt`]), version 5
//!   only: a separate realtime device split into groups of
//!   `sb_rgextents` realtime extents, its first block (the first extent of
//!   group 0) the realtime superblock ("Frog", CRC-32C over the block, the
//!   label, UUID and metadata UUID of the data device's superblock); the
//!   metadata directory tree (`sb_metadirino`) with `/rtgroups/<n>.bitmap`
//!   and `<n>.summary` per group, each block with the `BMPZ`/`SUMY` header
//!   (bitmap: one bit per realtime extent, set when free, low bit first);
//!   realtime files (`XFS_DIFLAG_REALTIME`) whose extent records hold
//!   segmented block numbers (group number above `sb_rgblklog` bits, block
//!   in the group below), whole realtime extents each, never crossing a
//!   group's end. The book doesn't give the value of the METADIR feature
//!   bit, so it isn't set; neither are the other realtime summary counts.
//!
//! Not written: classic realtime devices, extended attributes, quotas, the reverse
//! mapping and reference count B-trees, the free inode B-tree, sparse inode
//! chunks, big timestamps, symlinks, hard links, log records, and the
//! kernel's shrinking of directories back to smaller forms.

use std::collections::{BTreeMap, HashMap};

/// The default clock: every timestamp until [`XfsImage::set_clock`].
pub const T0: i64 = 1_700_000_000;

/// The on-disk format version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// No metadata checksums.
    V4,
    /// CRC-32C everywhere (the `mkfs.xfs` default since xfsprogs 3.2.3).
    V5,
}

/// How to format the volume.
#[derive(Debug, Clone)]
pub struct Options {
    pub version: Version,
    /// Volume size in bytes (rounded down to whole blocks).
    pub size: u64,
    pub block_size: u32,
    pub inode_size: u16,
    pub ag_count: u32,
    /// Directory blocks are `block_size << dir_block_log` bytes.
    pub dir_block_log: u8,
    /// The file-type byte in directory entries.
    pub ftype: bool,
    pub label: String,
    /// A realtime device split into realtime groups (version 5 only).
    pub rt: Option<RtOptions>,
}

/// The realtime device of a volume with realtime groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtOptions {
    /// Device size in file-system blocks (a whole number of extents).
    pub blocks: u64,
    /// Realtime extent size in blocks (`sb_rextsize`).
    pub extsize: u32,
    /// Realtime extents per group (`sb_rgextents`).
    pub rg_extents: u32,
}

impl Options {
    /// 64 MiB, 4 KiB blocks, 512-byte inodes, 4 AGs, file types: what
    /// `mkfs.xfs` makes today.
    pub fn v5() -> Self {
        Options {
            version: Version::V5,
            size: 64 << 20,
            block_size: 4096,
            inode_size: 512,
            ag_count: 4,
            dir_block_log: 0,
            ftype: true,
            label: "DATA".into(),
            rt: None,
        }
    }

    /// Version 5 with a 4 MiB realtime device in groups of 256 one-block
    /// extents (1 MiB each): `mkfs.xfs -r rtgroups=1,...` in small.
    pub fn v5_rt() -> Self {
        Options { rt: Some(RtOptions { blocks: 1024, extsize: 1, rg_extents: 256 }), ..Self::v5() }
    }

    /// The same as an older version 4 volume: 256-byte inodes, no file types.
    pub fn v4() -> Self {
        Options { version: Version::V4, inode_size: 256, ftype: false, ..Self::v5() }
    }
}

/// Where a file's blocks go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Contiguous,
    /// This many extents with a free block after each. More than fit in the
    /// inode make its data fork a B-tree.
    Fragmented(usize),
}

const NULLAGINO: u32 = u32::MAX;
const NULLAGBLOCK: u32 = u32::MAX;
const NULLFSBLOCK: u64 = u64::MAX;
const NULLFSINO: u64 = u64::MAX;
const SECT: usize = 512;
/// Blocks always kept on the AGFL.
const MIN_AGFL: usize = 4;
const S_IFREG: u16 = 0o100_000;
const S_IFDIR: u16 = 0o040_000;
const FT_REG: u8 = 1;
const FT_DIR: u8 = 2;
/// Directory byte offsets of the leaf and free-index sections.
const LEAF_OFFSET: u64 = 1 << 35;
const FREE_OFFSET: u64 = 1 << 36;
/// A fixed volume UUID, so images are reproducible.
const UUID: [u8; 16] = [0x6f, 0x75, 0x6e, 0x64, 0x6c, 0x69, 0x4e, 0x67, 0x9a, 0x7e, 0x58, 0x46, 0x53, 0x21, 0x0b, 0x5e];

// Magic numbers.
const XFSB: u32 = 0x5846_5342;
const XAGF: u32 = 0x5841_4746;
const XAGI: u32 = 0x5841_4749;
const XAFL: u32 = 0x5841_464c;
const ABTB: u32 = 0x4142_5442;
const AB3B: u32 = 0x4142_3342;
const ABTC: u32 = 0x4142_5443;
const AB3C: u32 = 0x4142_3343;
const IABT: u32 = 0x4941_4254;
const IAB3: u32 = 0x4941_4233;
const BMAP: u32 = 0x424d_4150;
const BMA3: u32 = 0x424d_4133;
const XD2B: u32 = 0x5844_3242;
const XDB3: u32 = 0x5844_4233;
const XD2D: u32 = 0x5844_3244;
const XDD3: u32 = 0x5844_4433;
const XD2F: u32 = 0x5844_3246;
const XDF3: u32 = 0x5844_4633;
const LEAF1_V4: u16 = 0xd2f1;
const LEAF1_V5: u16 = 0x3df1;
const LEAFN_V4: u16 = 0xd2ff;
const LEAFN_V5: u16 = 0x3dff;
const NODE_V4: u16 = 0xfebe;
const NODE_V5: u16 = 0x3ebe;

/// One extent of a data fork, in file-system blocks.
#[derive(Debug, Clone, Copy)]
struct Ext {
    off: u64,
    fsb: u64,
    len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Short,
    Block,
    Leaf,
    Node,
}

#[derive(Debug, Clone)]
struct DEnt {
    name: Vec<u8>,
    ino: u64,
    ftype: u8,
    /// Byte offset in the directory's data section (short form: the offset
    /// the entry would have in the first block).
    pos: u64,
}

#[derive(Debug, Clone)]
struct Dir {
    form: Form,
    ents: Vec<DEnt>,
    /// First fs block of each data block.
    data: Vec<u64>,
    /// Leaf section: the leaf block, or the node root followed by the leaves.
    leaf: Vec<u64>,
    free: Option<u64>,
}

impl Dir {
    fn new() -> Self {
        Dir { form: Form::Short, ents: Vec::new(), data: Vec::new(), leaf: Vec::new(), free: None }
    }
}

#[derive(Debug, Clone)]
struct Inode {
    mode: u16,
    nlink: u32,
    size: u64,
    crtime: i64,
    mtime: i64,
    ctime: i64,
    changes: u64,
    ext: Vec<Ext>,
    bmbt: Vec<u64>,
    parent: u64,
    dir: Option<Dir>,
    /// `XFS_DIFLAG_REALTIME`: the extents are on the realtime device.
    rt: bool,
    /// `XFS_DIFLAG2_METADATA`: part of the metadata directory tree.
    meta: bool,
}

impl Inode {
    fn new(mode: u16, nlink: u32, t: i64, parent: u64, dir: Option<Dir>) -> Self {
        Inode {
            mode,
            nlink,
            size: 0,
            crtime: t,
            mtime: t,
            ctime: t,
            changes: 1,
            ext: Vec::new(),
            bmbt: Vec::new(),
            parent,
            dir,
            rt: false,
            meta: false,
        }
    }
}

/// `XFS_DIFLAG2_METADATA`: the high bit (the book's metadata directory
/// example: `v3.flags2 = 0x8000000000000018`, with bigtime 0x8 and nrext64
/// 0x10).
const DIFLAG2_METADATA: u64 = 1 << 63;
const DIFLAG_REALTIME: u16 = 0x1;
const FROG: u32 = 0x4672_6f67;
const BMPZ: u32 = 0x424d_505a;
const SUMY: u32 = 0x5355_4d59;
/// `struct xfs_rtbuf_blkinfo`.
const RTBUF_HDR: usize = 48;

/// The realtime device being built.
#[derive(Debug, Clone)]
struct RtDev {
    o: RtOptions,
    img: Vec<u8>,
    rg_blocks: u64,
    rg_blklog: u32,
    rg_count: u32,
    extents: u64,
    /// Free realtime extents, by global extent number.
    free: Vec<bool>,
    cursor: u64,
    metadir: u64,
    bitmaps: Vec<u64>,
    summaries: Vec<u64>,
}

#[derive(Debug, Clone)]
struct Ag {
    len: u32,
    /// Free extents: start -> length.
    free: BTreeMap<u32, u32>,
    /// Blocks taken from free space for the free list. The first `extra`
    /// are in use as B-tree blocks beyond the roots; the rest are the AGFL.
    pool: Vec<u32>,
    extra: usize,
    /// Inode chunks: first AG inode -> free mask.
    chunks: BTreeMap<u32, u64>,
    newino: u32,
    cursor: u32,
}

/// An XFS volume being built in memory.
#[derive(Debug, Clone)]
pub struct XfsImage {
    o: Options,
    img: Vec<u8>,
    v5: bool,
    bs: usize,
    isz: usize,
    /// Inode core size, and the literal area after it.
    core: usize,
    lit: usize,
    agblocks: u32,
    agblklog: u32,
    inopblog: u32,
    dblocks: u64,
    dirblk: usize,
    dirfsb: u32,
    chunk_blocks: u32,
    ino_align: u32,
    /// Blocks holding the four AG header sectors.
    hdrb: u32,
    log_start: u64,
    log_blocks: u32,
    clock: i64,
    reuse: bool,
    rotor: u32,
    root: u64,
    ags: Vec<Ag>,
    /// Live inodes.
    inodes: BTreeMap<u64, Inode>,
    files: HashMap<u64, Vec<(u64, u64)>>,
    rt: Option<RtDev>,
}

// ---------------------------------------------------------------- helpers

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}
fn get16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
const CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32C (Castagnoli) with the usual initial value and final inversion.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c = CRC_TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Store the XFS checksum of `buf` (CRC-32C with the field zeroed) at `off`,
/// little-endian.
fn set_crc(buf: &mut [u8], off: usize) {
    buf[off..off + 4].fill(0);
    let c = crc32c(buf);
    buf[off..off + 4].copy_from_slice(&c.to_le_bytes());
}

/// Whether the XFS checksum stored at `off` in `buf` is right.
pub fn crc_ok(buf: &[u8], off: usize) -> bool {
    let mut b = buf.to_vec();
    set_crc(&mut b, off);
    b[off..off + 4] == buf[off..off + 4]
}

/// The directory name hash (`xfs_da_hashname`).
pub fn da_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    let mut n = name;
    while n.len() >= 4 {
        h = (u32::from(n[0]) << 21)
            ^ (u32::from(n[1]) << 14)
            ^ (u32::from(n[2]) << 7)
            ^ u32::from(n[3])
            ^ h.rotate_left(28);
        n = &n[4..];
    }
    match n.len() {
        3 => (u32::from(n[0]) << 14) ^ (u32::from(n[1]) << 7) ^ u32::from(n[2]) ^ h.rotate_left(21),
        2 => (u32::from(n[0]) << 7) ^ u32::from(n[1]) ^ h.rotate_left(14),
        1 => u32::from(n[0]) ^ h.rotate_left(7),
        _ => h,
    }
}

/// Pack an extent record: flag bit 127, startoff 54 bits, startblock 52
/// bits, blockcount 21 bits.
fn pack_ext(e: &Ext) -> [u8; 16] {
    let l0 = (e.off << 9) | (e.fsb >> 43);
    let l1 = ((e.fsb & ((1 << 43) - 1)) << 21) | e.len;
    let mut r = [0u8; 16];
    r[..8].copy_from_slice(&l0.to_be_bytes());
    r[8..].copy_from_slice(&l1.to_be_bytes());
    r
}

/// Block counts per level (leaves first) of a B-tree holding `n` records.
fn tree_shape(n: usize, leafmax: usize, nodemax: usize) -> Vec<usize> {
    let mut v = vec![n.div_ceil(leafmax).max(1)];
    while *v.last().unwrap() > 1 {
        let l = *v.last().unwrap();
        v.push(l.div_ceil(nodemax));
    }
    v
}

/// Split `items` into `parts` runs as evenly as possible.
fn split_even<T>(items: &[T], parts: usize) -> Vec<&[T]> {
    let n = items.len();
    (0..parts).map(|i| &items[i * n / parts..(i + 1) * n / parts]).collect()
}

fn log2(v: u64) -> u32 {
    63 - v.leading_zeros()
}

fn put_ts(b: &mut [u8], o: usize, t: i64) {
    put32(b, o, t as u32);
    put32(b, o + 4, 0);
}

fn gen_of(ino: u64) -> u32 {
    (ino as u32).wrapping_mul(0x9E37_79B1) ^ 0x5bd1_e995
}

impl XfsImage {
    /// Format a fresh volume: AG headers and empty B-trees in every AG, the
    /// root chunk and then the log in AG 0.
    pub fn format(opts: Options) -> Self {
        let v5 = opts.version == Version::V5;
        let bs = opts.block_size as usize;
        assert!(bs.is_power_of_two() && (512..=65536).contains(&bs), "block size");
        assert!(!v5 || bs >= 1024, "v5 needs 1 KiB blocks or more");
        let isz = usize::from(opts.inode_size);
        assert!(isz.is_power_of_two() && (256..=2048).contains(&isz) && isz <= bs, "inode size");
        assert!(!v5 || isz >= 512, "v5 needs 512-byte inodes or more");
        assert!(64 * isz >= bs, "an inode chunk must fill whole blocks");
        let dirblk = bs << opts.dir_block_log;
        assert!(dirblk <= 65536, "directory block size");
        assert!(opts.label.len() <= 12, "label");
        let agcount = opts.ag_count.max(1);
        let dblocks = opts.size / bs as u64;
        let agblocks = u32::try_from(dblocks.div_ceil(u64::from(agcount))).expect("AG too big");
        let chunk_blocks = (64 * isz / bs) as u32;
        let ino_align = ((8192 * if v5 { isz / 256 } else { 1 }) / bs).max(1) as u32;
        let hdrb = (4 * SECT).div_ceil(bs) as u32;
        let agblklog = if agblocks <= 1 { 0 } else { log2(u64::from(agblocks - 1)) + 1 };
        let log_blocks = ((dblocks / 32).max(64) as u32).min(agblocks / 2);
        let first = hdrb + 3 + MIN_AGFL as u32;
        let mut ags = Vec::new();
        for a in 0..agcount {
            let len = (dblocks - u64::from(a) * u64::from(agblocks)).min(u64::from(agblocks)) as u32;
            assert!(len > first + 2 * chunk_blocks, "AG {a} too small");
            ags.push(Ag {
                len,
                free: BTreeMap::from([(first, len - first)]),
                pool: (hdrb + 3..first).collect(),
                extra: 0,
                chunks: BTreeMap::new(),
                newino: NULLAGINO,
                cursor: first,
            });
        }
        let core = if v5 { 176 } else { 100 };
        let mut x = XfsImage {
            img: vec![0; dblocks as usize * bs],
            v5,
            bs,
            isz,
            core,
            lit: isz - core,
            agblocks,
            agblklog,
            inopblog: log2((bs / isz) as u64),
            dblocks,
            dirblk,
            dirfsb: 1 << opts.dir_block_log,
            chunk_blocks,
            ino_align,
            hdrb,
            log_start: 0,
            log_blocks,
            clock: T0,
            reuse: false,
            rotor: 1,
            root: 0,
            ags,
            inodes: BTreeMap::new(),
            files: HashMap::new(),
            rt: None,
            o: opts,
        };
        x.root = x.new_chunk(0).expect("no room for the root inodes");
        let lb = x.find_fit(0, log_blocks, 1, 0).expect("no room for the log");
        x.take(0, lb, log_blocks);
        x.log_start = x.fsb(0, lb);
        x.ags[0].cursor = lb + log_blocks;
        let root = x.root;
        x.inodes.insert(root, Inode::new(S_IFDIR | 0o755, 2, T0, root, Some(Dir::new())));
        // The realtime bitmap and summary inodes, empty.
        x.inodes.insert(root + 1, Inode::new(S_IFREG, 1, T0, root, None));
        x.inodes.insert(root + 2, Inode::new(S_IFREG, 1, T0, root, None));
        for i in 0..3 {
            x.mark_used(root + i);
            x.write_inode(root + i);
        }
        if let Some(r) = x.o.rt {
            x.format_rt(r);
        }
        x.sync();
        // Secondary superblocks: copies of the primary as formatted.
        let sb = x.img[..SECT].to_vec();
        for a in 1..x.ags.len() {
            let o = x.agb_off(a, 0);
            x.img[o..o + SECT].copy_from_slice(&sb);
        }
        x
    }

    // ------------------------------------------------------------ geometry

    fn agcount(&self) -> usize {
        self.ags.len()
    }

    fn fsb(&self, ag: usize, agbno: u32) -> u64 {
        ((ag as u64) << self.agblklog) | u64::from(agbno)
    }

    fn fsb_split(&self, fsb: u64) -> (usize, u32) {
        ((fsb >> self.agblklog) as usize, (fsb & ((1 << self.agblklog) - 1)) as u32)
    }

    fn agb_off(&self, ag: usize, agbno: u32) -> usize {
        (ag * self.agblocks as usize + agbno as usize) * self.bs
    }

    fn fsb_off(&self, fsb: u64) -> usize {
        let (a, b) = self.fsb_split(fsb);
        self.agb_off(a, b)
    }

    /// Disk address in 512-byte units, as self-describing headers store it.
    fn daddr(&self, fsb: u64) -> u64 {
        (self.fsb_off(fsb) / SECT) as u64
    }

    fn ino_shift(&self) -> u32 {
        self.agblklog + self.inopblog
    }

    fn ino_ag(&self, ino: u64) -> usize {
        (ino >> self.ino_shift()) as usize
    }

    fn agino(&self, ino: u64) -> u32 {
        (ino & ((1 << self.ino_shift()) - 1)) as u32
    }

    fn make_ino(&self, ag: usize, agino: u32) -> u64 {
        ((ag as u64) << self.ino_shift()) | u64::from(agino)
    }

    fn ino_off(&self, ino: u64) -> usize {
        let agino = self.agino(ino);
        let idx = agino as usize & ((1 << self.inopblog) - 1);
        self.agb_off(self.ino_ag(ino), agino >> self.inopblog) + idx * self.isz
    }

    fn ft(&self) -> usize {
        usize::from(self.o.ftype)
    }

    // ------------------------------------------------------------ public

    /// Timestamps of everything created or changed from now on.
    pub fn set_clock(&mut self, secs: i64) {
        self.clock = secs;
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    pub fn mkdir(&mut self, parent: u64, name: &str) -> u64 {
        assert!(self.inodes.get(&parent).is_some_and(|i| i.dir.is_some()), "no such folder");
        let ag = self.rotor as usize % self.agcount();
        self.rotor += 1;
        let ino = self.alloc_ino(ag);
        self.inodes.insert(ino, Inode::new(S_IFDIR | 0o755, 2, self.clock, parent, Some(Dir::new())));
        self.write_inode(ino);
        self.inodes.get_mut(&parent).unwrap().nlink += 1;
        self.dir_add(parent, name.as_bytes(), ino, FT_DIR);
        self.sync();
        ino
    }

    pub fn add_file(&mut self, parent: u64, name: &str, bytes: &[u8], layout: Layout) -> u64 {
        assert!(self.inodes.get(&parent).is_some_and(|i| i.dir.is_some()), "no such folder");
        let ino = self.alloc_ino(self.ino_ag(parent));
        let ag = self.ino_ag(ino);
        let nb = bytes.len().div_ceil(self.bs) as u64;
        let pieces = match layout {
            Layout::Contiguous => 1,
            Layout::Fragmented(n) => (n as u64).clamp(1, nb.max(1)),
        };
        let runs = if nb == 0 { Vec::new() } else { self.alloc_file(ag, nb, pieces) };
        let mut ext: Vec<Ext> = Vec::new();
        let mut off = 0u64;
        for (a, s, l) in runs {
            let fsb = self.fsb(a, s);
            // The data, with the last block's tail zeroed.
            let o = self.agb_off(a, s);
            let lb = l as usize * self.bs;
            let src = &bytes[(off as usize * self.bs).min(bytes.len())..];
            let n = src.len().min(lb);
            self.img[o..o + n].copy_from_slice(&src[..n]);
            self.img[o + n..o + lb].fill(0);
            match ext.last_mut() {
                Some(p) if p.fsb + p.len == fsb && p.len + u64::from(l) < 1 << 21 => p.len += u64::from(l),
                _ => ext.push(Ext { off, fsb, len: u64::from(l) }),
            }
            off += u64::from(l);
        }
        let mut map = Vec::new();
        let mut left = bytes.len() as u64;
        for e in &ext {
            let n = (e.len * self.bs as u64).min(left);
            map.push((self.fsb_off(e.fsb) as u64, n));
            left -= n;
        }
        self.files.insert(ino, map);
        let mut i = Inode::new(S_IFREG | 0o644, 1, self.clock, parent, None);
        i.size = bytes.len() as u64;
        i.ext = ext;
        self.inodes.insert(ino, i);
        self.write_inode(ino);
        self.dir_add(parent, name.as_bytes(), ino, FT_REG);
        self.sync();
        ino
    }

    /// Unlink and free a file, or a folder and everything in it.
    pub fn delete(&mut self, ino: u64) {
        self.remove(ino, false);
        self.sync();
    }

    /// Like [`delete`](Self::delete), but the freed inodes keep their data
    /// fork bytes (only the extent count is zeroed).
    pub fn delete_keeping_extents(&mut self, ino: u64) {
        self.remove(ino, true);
        self.sync();
    }

    /// From now on, allocate blocks first-fit from the start of each AG, so
    /// freed space is reused.
    pub fn reuse_freed(&mut self) {
        self.reuse = true;
    }

    /// Byte offset and length of each data extent, in file order; the last
    /// one is cut at the end of the file. Kept after the file is deleted.
    pub fn file_blocks(&self, ino: u64) -> Vec<(u64, u64)> {
        self.files.get(&ino).cloned().unwrap_or_default()
    }

    pub fn inode_offset(&self, ino: u64) -> u64 {
        self.ino_off(ino) as u64
    }

    /// Byte offsets of a directory's blocks: data blocks, then the leaf
    /// section (leaf block, or node root and leaves), then the free index.
    pub fn dir_blocks(&self, ino: u64) -> Vec<u64> {
        let Some(d) = self.inodes.get(&ino).and_then(|i| i.dir.as_ref()) else { return Vec::new() };
        d.data.iter().chain(&d.leaf).chain(&d.free).map(|&f| self.fsb_off(f) as u64).collect()
    }

    /// Byte ranges holding metadata: AG headers, B-tree blocks (free space,
    /// inodes, data forks), inode chunks and directory blocks.
    pub fn metadata_ranges(&self) -> Vec<(u64, u64)> {
        let bs = self.bs as u64;
        let mut v = Vec::new();
        for (a, ag) in self.ags.iter().enumerate() {
            v.push((self.agb_off(a, 0) as u64, (4 * SECT) as u64));
            for b in (self.hdrb..self.hdrb + 3).chain(ag.pool[..ag.extra].iter().copied()) {
                v.push((self.agb_off(a, b) as u64, bs));
            }
            for &c in ag.chunks.keys() {
                v.push((self.agb_off(a, c >> self.inopblog) as u64, u64::from(self.chunk_blocks) * bs));
            }
        }
        for (&ino, i) in &self.inodes {
            for &b in &i.bmbt {
                v.push((self.fsb_off(b) as u64, bs));
            }
            for o in self.dir_blocks(ino) {
                v.push((o, self.dirblk as u64));
            }
        }
        v.sort_unstable();
        v
    }

    pub fn poke(&mut self, offset: u64, bytes: &[u8]) {
        let o = offset as usize;
        self.img[o..o + bytes.len()].copy_from_slice(bytes);
    }

    pub fn bytes(&self) -> &[u8] {
        &self.img
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.img
    }

    // ------------------------------------------------------------ free space

    fn find_fit(&self, ag: usize, len: u32, align: u32, from: u32) -> Option<u32> {
        for (&s, &l) in &self.ags[ag].free {
            let e = s + l;
            if e <= from {
                continue;
            }
            let st = s.max(from).next_multiple_of(align);
            if st + len <= e {
                return Some(st);
            }
        }
        None
    }

    fn is_free(&self, ag: usize, b: u32) -> bool {
        self.ags[ag].free.range(..=b).next_back().is_some_and(|(&s, &l)| b < s + l)
    }

    fn take(&mut self, ag: usize, start: u32, len: u32) {
        let free = &mut self.ags[ag].free;
        let (&s, &l) = free.range(..=start).next_back().expect("taking used blocks");
        assert!(start + len <= s + l, "taking used blocks");
        free.remove(&s);
        if start > s {
            free.insert(s, start - s);
        }
        if s + l > start + len {
            free.insert(start + len, s + l - start - len);
        }
    }

    fn give(&mut self, ag: usize, start: u32, len: u32) {
        let free = &mut self.ags[ag].free;
        let (mut s, mut l) = (start, len);
        if let Some((&ps, &pl)) = free.range(..start).next_back() {
            assert!(ps + pl <= start, "freeing free blocks");
            if ps + pl == start {
                free.remove(&ps);
                s = ps;
                l += pl;
            }
        }
        if let Some((&ns, &nl)) = free.range(start..).next() {
            assert!(start + len <= ns, "freeing free blocks");
            if start + len == ns {
                free.remove(&ns);
                l += nl;
            }
        }
        free.insert(s, l);
    }

    fn give_fsb(&mut self, fsb: u64, len: u64) {
        let (a, b) = self.fsb_split(fsb);
        self.give(a, b, len as u32);
    }

    /// A contiguous run, preferring AG `pref`: next fit from the AG's
    /// cursor, or first fit once freed space is to be reused.
    fn alloc_run(&mut self, pref: usize, len: u32) -> Option<(usize, u32)> {
        for i in 0..self.agcount() {
            let a = (pref + i) % self.agcount();
            let hit = if self.reuse {
                self.find_fit(a, len, 1, 0)
            } else {
                self.find_fit(a, len, 1, self.ags[a].cursor).or_else(|| self.find_fit(a, len, 1, 0))
            };
            if let Some(s) = hit {
                self.take(a, s, len);
                self.ags[a].cursor = s + len;
                return Some((a, s));
            }
        }
        None
    }

    fn alloc_fsb(&mut self, pref: usize, len: u32) -> u64 {
        let (a, s) = self.alloc_run(pref, len).expect("volume full");
        self.fsb(a, s)
    }

    /// Up to `max` blocks from the first free extent there is.
    fn alloc_some(&mut self, pref: usize, max: u32) -> (usize, u32, u32) {
        for i in 0..self.agcount() {
            let a = (pref + i) % self.agcount();
            if let Some((&s, &l)) = self.ags[a].free.iter().next() {
                let n = l.min(max);
                self.take(a, s, n);
                return (a, s, n);
            }
        }
        panic!("volume full");
    }

    /// `nb` blocks in `pieces` runs, a free block left after each run.
    fn alloc_file(&mut self, ag: usize, nb: u64, pieces: u64) -> Vec<(usize, u32, u32)> {
        let mut out = Vec::new();
        let mut gaps = Vec::new();
        for i in 0..pieces {
            let mut rem = (nb * (i + 1) / pieces - nb * i / pieces) as u32;
            while rem > 0 {
                let want = rem.min((1 << 21) - 1);
                let (a, s, l) = match self.alloc_run(ag, want) {
                    Some((a, s)) => (a, s, want),
                    None => self.alloc_some(ag, want),
                };
                out.push((a, s, l));
                rem -= l;
                if pieces > 1 && s + l < self.ags[a].len && self.is_free(a, s + l) {
                    self.take(a, s + l, 1);
                    gaps.push((a, s + l));
                }
            }
        }
        for (a, b) in gaps {
            self.give(a, b, 1);
        }
        out
    }

    // ------------------------------------------------------------ inodes

    /// Allocate a chunk of 64 inodes in `ag`, written as free inodes;
    /// returns the first inode number.
    fn new_chunk(&mut self, ag: usize) -> Option<u64> {
        // Aligned to the chunk size (a multiple of `sb_inoalignmt`), so chunks
        // start at an AG inode number that is a multiple of 64.
        let b = self.find_fit(ag, self.chunk_blocks, self.chunk_blocks, 0)?;
        self.take(ag, b, self.chunk_blocks);
        let agino = b << self.inopblog;
        self.ags[ag].chunks.insert(agino, u64::MAX);
        self.ags[ag].newino = agino;
        let first = self.make_ino(ag, agino);
        for i in 0..64 {
            self.write_free_inode(first + i);
        }
        Some(first)
    }

    fn mark_used(&mut self, ino: u64) {
        let (a, agino) = (self.ino_ag(ino), self.agino(ino));
        let m = self.ags[a].chunks.get_mut(&(agino & !63)).expect("inode not in a chunk");
        *m &= !(1 << (agino & 63));
    }

    fn mark_free(&mut self, ino: u64) {
        let (a, agino) = (self.ino_ag(ino), self.agino(ino));
        let m = self.ags[a].chunks.get_mut(&(agino & !63)).expect("inode not in a chunk");
        *m |= 1 << (agino & 63);
    }

    /// The lowest free inode in AG `pref` (a new chunk if none), else in the
    /// AGs after it.
    fn alloc_ino(&mut self, pref: usize) -> u64 {
        for i in 0..self.agcount() {
            let a = (pref + i) % self.agcount();
            let hit = self.ags[a].chunks.iter().find(|(_, m)| **m != 0).map(|(&s, &m)| s + m.trailing_zeros());
            let ino = match hit {
                Some(agino) => Some(self.make_ino(a, agino)),
                None => self.new_chunk(a),
            };
            if let Some(ino) = ino {
                self.mark_used(ino);
                return ino;
            }
        }
        panic!("no room for inodes");
    }

    fn write_free_inode(&mut self, ino: u64) {
        let off = self.ino_off(ino);
        let mut b = vec![0u8; self.isz];
        put16(&mut b, 0, 0x494e);
        b[4] = if self.v5 { 3 } else { 2 };
        b[5] = 2;
        b[83] = 2;
        put32(&mut b, 92, gen_of(ino));
        put32(&mut b, 96, NULLAGINO);
        if self.v5 {
            put64(&mut b, 152, ino);
            b[160..176].copy_from_slice(&UUID);
            set_crc(&mut b, 100);
        }
        self.img[off..off + self.isz].copy_from_slice(&b);
    }

    /// Write a live inode from the model. The fork past what it uses is left
    /// as it was, as the kernel only copies the bytes in use.
    fn write_inode(&mut self, ino: u64) {
        let dir = self.inodes[&ino].dir.clone();
        let parent = self.inodes[&ino].parent;
        let (format, fork) = match &dir {
            Some(d) if d.form == Form::Short => {
                let sf = self.sf_bytes(d, parent);
                self.inodes.get_mut(&ino).unwrap().size = sf.len() as u64;
                (1, sf)
            }
            Some(d) => {
                let ext = self.dir_ext(d);
                let size = (d.data.len() * self.dirblk) as u64;
                let i = self.inodes.get_mut(&ino).unwrap();
                i.ext = ext;
                i.size = size;
                self.store_fork(ino)
            }
            None => self.store_fork(ino),
        };
        let i = &self.inodes[&ino];
        let nblocks = i.ext.iter().map(|e| e.len).sum::<u64>() + i.bmbt.len() as u64;
        let off = self.ino_off(ino);
        let mut b = self.img[off..off + self.isz].to_vec();
        b[..self.core].fill(0);
        put16(&mut b, 0, 0x494e);
        put16(&mut b, 2, i.mode);
        b[4] = if self.v5 { 3 } else { 2 };
        b[5] = format;
        put32(&mut b, 16, i.nlink);
        put_ts(&mut b, 32, i.mtime);
        put_ts(&mut b, 40, i.mtime);
        put_ts(&mut b, 48, i.ctime);
        put64(&mut b, 56, i.size);
        put64(&mut b, 64, nblocks);
        put32(&mut b, 76, if format == 1 { 0 } else { i.ext.len() as u32 });
        b[83] = 2;
        if i.rt {
            put16(&mut b, 90, DIFLAG_REALTIME);
        }
        put32(&mut b, 92, gen_of(ino));
        put32(&mut b, 96, NULLAGINO);
        if self.v5 {
            put64(&mut b, 104, i.changes);
            if i.meta {
                put64(&mut b, 120, DIFLAG2_METADATA);
            }
            put_ts(&mut b, 144, i.crtime);
            put64(&mut b, 152, ino);
            b[160..176].copy_from_slice(&UUID);
        }
        b[self.core..self.core + fork.len()].copy_from_slice(&fork);
        if self.v5 {
            set_crc(&mut b, 100);
        }
        self.img[off..off + self.isz].copy_from_slice(&b);
    }

    /// Lay out the data fork from the inode's extents: records in the inode
    /// or, when they don't fit, a B-tree with its root in the inode. Returns
    /// the format and the fork bytes.
    fn store_fork(&mut self, ino: u64) -> (u8, Vec<u8>) {
        let ext = self.inodes[&ino].ext.clone();
        if ext.len() <= self.lit / 16 {
            for b in std::mem::take(&mut self.inodes.get_mut(&ino).unwrap().bmbt) {
                self.give_fsb(b, 1);
            }
            return (2, ext.iter().flat_map(pack_ext).collect());
        }
        let hdr = if self.v5 { 72 } else { 24 };
        let leaves: Vec<&[Ext]> = ext.chunks((self.bs - hdr) / 16).collect();
        let rootmax = (self.lit - 4) / 16;
        assert!(leaves.len() <= rootmax, "too many extents");
        let ag = self.ino_ag(ino);
        let mut bm = std::mem::take(&mut self.inodes.get_mut(&ino).unwrap().bmbt);
        while bm.len() < leaves.len() {
            bm.push(self.alloc_fsb(ag, 1));
        }
        while bm.len() > leaves.len() {
            let b = bm.pop().unwrap();
            self.give_fsb(b, 1);
        }
        let mut root = vec![0u8; 4 + rootmax * 16];
        put16(&mut root, 0, 1);
        put16(&mut root, 2, leaves.len() as u16);
        for (i, l) in leaves.iter().enumerate() {
            let mut b = vec![0u8; self.bs];
            put32(&mut b, 0, if self.v5 { BMA3 } else { BMAP });
            put16(&mut b, 6, l.len() as u16);
            put64(&mut b, 8, if i > 0 { bm[i - 1] } else { NULLFSBLOCK });
            put64(&mut b, 16, bm.get(i + 1).copied().unwrap_or(NULLFSBLOCK));
            if self.v5 {
                put64(&mut b, 24, self.daddr(bm[i]));
                b[40..56].copy_from_slice(&UUID);
                put64(&mut b, 56, ino);
            }
            for (k, e) in l.iter().enumerate() {
                b[hdr + k * 16..hdr + k * 16 + 16].copy_from_slice(&pack_ext(e));
            }
            if self.v5 {
                set_crc(&mut b, 64);
            }
            let o = self.fsb_off(bm[i]);
            self.img[o..o + self.bs].copy_from_slice(&b);
            put64(&mut root, 4 + i * 8, l[0].off);
            put64(&mut root, 4 + rootmax * 8 + i * 8, bm[i]);
        }
        self.inodes.get_mut(&ino).unwrap().bmbt = bm;
        (3, root)
    }

    /// Unlink and free `ino` (children first), leaving its blocks as they are.
    fn remove(&mut self, ino: u64, keep: bool) {
        assert!(ino != self.root, "can't delete the root folder");
        let i = self.inodes.get(&ino).expect("no such inode").clone();
        if let Some(d) = &i.dir {
            for e in &d.ents {
                self.remove(e.ino, keep);
            }
        }
        let p = i.parent;
        if i.dir.is_some() {
            self.inodes.get_mut(&p).unwrap().nlink -= 1;
        }
        self.dir_remove(p, ino);
        let i = self.inodes.remove(&ino).unwrap();
        let ext = match &i.dir {
            Some(d) if d.form != Form::Short => self.dir_ext(d),
            Some(_) => Vec::new(),
            None => i.ext.clone(),
        };
        for e in ext {
            if i.rt {
                self.rt_give(e.fsb, e.len);
            } else {
                self.give_fsb(e.fsb, e.len);
            }
        }
        for &b in &i.bmbt {
            self.give_fsb(b, 1);
        }
        // The inode itself, in place: mode, size and times stay.
        let off = self.ino_off(ino);
        let mut b = self.img[off..off + self.isz].to_vec();
        put32(&mut b, 16, 0);
        put64(&mut b, 64, 0);
        put32(&mut b, 76, 0);
        b[5] = 2;
        put_ts(&mut b, 48, self.clock);
        if !keep {
            b[self.core..].fill(0);
        }
        if self.v5 {
            put64(&mut b, 104, i.changes + 1);
            set_crc(&mut b, 100);
        }
        self.img[off..off + self.isz].copy_from_slice(&b);
        self.mark_free(ino);
    }

    // ------------------------------------------------------------ directories

    fn entsize(&self, namelen: usize) -> usize {
        (8 + 1 + namelen + self.ft() + 2).next_multiple_of(8)
    }

    /// Data block header size.
    fn dhdr(&self) -> usize {
        if self.v5 { 64 } else { 16 }
    }

    /// Offset of the best-free table in a data block header.
    fn bf(&self) -> usize {
        if self.v5 { 48 } else { 4 }
    }

    /// Leaf and node header size.
    fn lhdr(&self) -> usize {
        if self.v5 { 64 } else { 16 }
    }

    /// Offset of the count field in leaf and node headers.
    fn lcount(&self) -> usize {
        if self.v5 { 56 } else { 12 }
    }

    fn first_off(&self) -> usize {
        self.dhdr() + self.entsize(1) + self.entsize(2)
    }

    fn sf_size(&self, d: &Dir) -> usize {
        6 + d.ents.iter().map(|e| 3 + e.name.len() + self.ft() + 4).sum::<usize>()
    }

    fn sf_bytes(&self, d: &Dir, parent: u64) -> Vec<u8> {
        let mut v = vec![d.ents.len() as u8, 0];
        v.extend((parent as u32).to_be_bytes());
        for e in &d.ents {
            v.push(e.name.len() as u8);
            v.extend((e.pos as u16).to_be_bytes());
            v.extend(&e.name);
            if self.o.ftype {
                v.push(e.ftype);
            }
            v.extend((e.ino as u32).to_be_bytes());
        }
        v
    }

    fn dir_ext(&self, d: &Dir) -> Vec<Ext> {
        let k = u64::from(self.dirfsb);
        let bs = self.bs as u64;
        let mut all: Vec<Ext> = Vec::new();
        for (i, &f) in d.data.iter().enumerate() {
            all.push(Ext { off: i as u64 * k, fsb: f, len: k });
        }
        for (j, &f) in d.leaf.iter().enumerate() {
            all.push(Ext { off: LEAF_OFFSET / bs + j as u64 * k, fsb: f, len: k });
        }
        if let Some(f) = d.free {
            all.push(Ext { off: FREE_OFFSET / bs, fsb: f, len: k });
        }
        let mut out: Vec<Ext> = Vec::new();
        for e in all {
            match out.last_mut() {
                Some(p) if p.off + p.len == e.off && p.fsb + p.len == e.fsb && p.len + e.len < 1 << 21 => {
                    p.len += e.len
                }
                _ => out.push(e),
            }
        }
        out
    }

    fn read_dblock(&self, fsb: u64) -> Vec<u8> {
        let o = self.fsb_off(fsb);
        self.img[o..o + self.dirblk].to_vec()
    }

    fn write_dblock(&mut self, fsb: u64, mut b: Vec<u8>, crc_off: usize) {
        if self.v5 {
            set_crc(&mut b, crc_off);
        }
        let o = self.fsb_off(fsb);
        self.img[o..o + self.dirblk].copy_from_slice(&b);
    }

    /// A data block header (`block`: the single-block form's).
    fn init_data_hdr(&self, b: &mut [u8], block: bool, fsb: u64, owner: u64) {
        let magic = match (block, self.v5) {
            (true, false) => XD2B,
            (true, true) => XDB3,
            (false, false) => XD2D,
            (false, true) => XDD3,
        };
        put32(b, 0, magic);
        if self.v5 {
            put64(b, 8, self.daddr(fsb));
            b[24..40].copy_from_slice(&UUID);
            put64(b, 40, owner);
        }
    }

    /// Regions (offset, length, in use) of a data area up to `end`.
    fn regions(&self, b: &[u8], end: usize) -> Vec<(usize, usize, bool)> {
        let mut v = Vec::new();
        let mut p = self.dhdr();
        while p < end {
            let (l, used) = if get16(b, p) == 0xffff {
                (usize::from(get16(b, p + 2)), false)
            } else {
                (self.entsize(usize::from(b[p + 8])), true)
            };
            assert!(l >= 8, "corrupt directory block");
            v.push((p, l, used));
            p += l;
        }
        v
    }

    fn write_unused(b: &mut [u8], s: usize, l: usize) {
        put16(b, s, 0xffff);
        put16(b, s + 2, l as u16);
        put16(b, s + l - 2, s as u16);
    }

    fn write_entry(&self, b: &mut [u8], p: usize, ino: u64, name: &[u8], ftype: u8) {
        put64(b, p, ino);
        b[p + 8] = name.len() as u8;
        b[p + 9..p + 9 + name.len()].copy_from_slice(name);
        if self.o.ftype {
            b[p + 9 + name.len()] = ftype;
        }
        put16(b, p + self.entsize(name.len()) - 2, p as u16);
    }

    /// Turn `[off, off + len)` into free space merged with free neighbours:
    /// a header at the start of the merged region and a tag at its end, the
    /// bytes between left as they were.
    fn make_free(&self, b: &mut [u8], end: usize, off: usize, len: usize) {
        let mut s = off;
        if let Some(&(ps, _, false)) = self.regions(b, off).last() {
            s = ps;
        }
        let mut e = off + len;
        if e < end && get16(b, e) == 0xffff {
            e += usize::from(get16(b, e + 2));
        }
        Self::write_unused(b, s, e - s);
    }

    /// Recompute the best-free table of a data area ending at `end`.
    fn freescan(&self, b: &mut [u8], end: usize) {
        let mut fr: Vec<(usize, usize)> =
            self.regions(b, end).into_iter().filter(|r| !r.2).map(|r| (r.0, r.1)).collect();
        fr.sort_by_key(|r| std::cmp::Reverse(r.1));
        fr.resize(3, (0, 0));
        let bf = self.bf();
        for (i, (o, l)) in fr.into_iter().take(3).enumerate() {
            put16(b, bf + 4 * i, o as u16);
            put16(b, bf + 4 * i + 2, l as u16);
        }
    }

    /// Put an entry at the start of the first free region big enough.
    fn place(&self, b: &mut [u8], end: usize, name: &[u8], ino: u64, ftype: u8) -> Option<usize> {
        let need = self.entsize(name.len());
        let (s, l, _) = self.regions(b, end).into_iter().find(|r| !r.2 && r.1 >= need)?;
        self.write_entry(b, s, ino, name, ftype);
        if l > need {
            Self::write_unused(b, s + need, l - need);
        }
        Some(s)
    }

    /// Hash entries (hash, address) of a directory, "." and ".." included.
    fn hash_ents(&self, d: &Dir) -> Vec<(u32, u32)> {
        let mut v = vec![
            (da_hash(b"."), (self.dhdr() / 8) as u32),
            (da_hash(b".."), ((self.dhdr() + self.entsize(1)) / 8) as u32),
        ];
        v.extend(d.ents.iter().map(|e| (da_hash(&e.name), (e.pos / 8) as u32)));
        v.sort_unstable();
        v
    }

    fn dir_add(&mut self, dino: u64, name: &[u8], ino: u64, ftype: u8) {
        assert!(!name.is_empty() && name.len() <= 255, "bad name");
        let mut d = self.inodes.get_mut(&dino).expect("no such folder").dir.take().expect("not a folder");
        assert!(!d.ents.iter().any(|e| e.name == name), "name exists");
        let ag = self.ino_ag(dino);
        let mut placed = false;
        if d.form == Form::Short {
            if self.sf_size(&d) + 3 + name.len() + self.ft() + 4 <= self.lit {
                let pos = d.ents.iter().map(|e| e.pos + self.entsize(e.name.len()) as u64).max();
                let pos = pos.unwrap_or(self.first_off() as u64);
                d.ents.push(DEnt { name: name.to_vec(), ino, ftype, pos });
                placed = true;
            } else {
                self.sf_to_block(dino, &mut d, ag);
            }
        }
        if !placed && d.form == Form::Block {
            placed = self.block_add(&mut d, name, ino, ftype);
            if !placed {
                self.block_to_leaf(&mut d, ag);
            }
        }
        if !placed {
            self.data_add(dino, &mut d, ag, name, ino, ftype);
            self.rebuild_index(dino, &mut d, ag);
        }
        let i = self.inodes.get_mut(&dino).unwrap();
        i.dir = Some(d);
        i.mtime = self.clock;
        i.ctime = self.clock;
        i.changes += 1;
        self.write_inode(dino);
    }

    /// Short form to a single block, the entries at their short-form offsets.
    fn sf_to_block(&mut self, dino: u64, d: &mut Dir, ag: usize) {
        let fsb = self.alloc_fsb(ag, self.dirfsb);
        let mut b = vec![0u8; self.dirblk];
        self.init_data_hdr(&mut b, true, fsb, dino);
        let parent = self.inodes[&dino].parent;
        let h = self.dhdr();
        self.write_entry(&mut b, h, dino, b".", FT_DIR);
        self.write_entry(&mut b, h + self.entsize(1), parent, b"..", FT_DIR);
        let mut p = self.first_off();
        let mut ents = d.ents.clone();
        ents.sort_by_key(|e| e.pos);
        for e in &ents {
            let at = e.pos as usize;
            if at > p {
                Self::write_unused(&mut b, p, at - p);
            }
            self.write_entry(&mut b, at, e.ino, &e.name, e.ftype);
            p = at + self.entsize(e.name.len());
        }
        let hs = self.hash_ents(d);
        let end = self.dirblk - 8 - 8 * hs.len();
        assert!(p <= end, "short-form directory doesn't fit a block");
        if end > p {
            Self::write_unused(&mut b, p, end - p);
        }
        self.write_block_leaf(&mut b, &hs);
        self.freescan(&mut b, end);
        self.write_dblock(fsb, b, 4);
        d.form = Form::Block;
        d.data = vec![fsb];
    }

    /// The leaf array and tail (count, stale) of a single-block directory.
    fn write_block_leaf(&self, b: &mut [u8], hs: &[(u32, u32)]) {
        let n = self.dirblk;
        let start = n - 8 - 8 * hs.len();
        for (i, &(h, a)) in hs.iter().enumerate() {
            put32(b, start + 8 * i, h);
            put32(b, start + 8 * i + 4, a);
        }
        put32(b, n - 8, hs.len() as u32);
        put32(b, n - 4, 0);
    }

    /// Add an entry to a single-block directory, compacting stale hash
    /// entries; false (nothing written) when it doesn't fit.
    fn block_add(&mut self, d: &mut Dir, name: &[u8], ino: u64, ftype: u8) -> bool {
        let n = self.dirblk;
        let mut b = self.read_dblock(d.data[0]);
        let count = get32(&b, n - 8) as usize;
        let old_end = n - 8 - 8 * count;
        let new_end = n - 8 - 8 * (d.ents.len() + 3);
        if new_end > old_end {
            self.make_free(&mut b, new_end, old_end, new_end - old_end);
        } else if new_end < old_end {
            match self.regions(&b, old_end).last() {
                Some(&(s, _, false)) if s <= new_end => {
                    if s < new_end {
                        Self::write_unused(&mut b, s, new_end - s);
                    }
                }
                _ => return false,
            }
        }
        let Some(pos) = self.place(&mut b, new_end, name, ino, ftype) else { return false };
        d.ents.push(DEnt { name: name.to_vec(), ino, ftype, pos: pos as u64 });
        let hs = self.hash_ents(d);
        self.write_block_leaf(&mut b, &hs);
        self.freescan(&mut b, new_end);
        self.write_dblock(d.data[0], b, 4);
        true
    }

    /// The single block becomes data block 0 (its leaf area free space) and
    /// a leaf block is added.
    fn block_to_leaf(&mut self, d: &mut Dir, ag: usize) {
        let n = self.dirblk;
        let fsb = d.data[0];
        let mut b = self.read_dblock(fsb);
        let end = n - 8 - 8 * get32(&b, n - 8) as usize;
        put32(&mut b, 0, if self.v5 { XDD3 } else { XD2D });
        self.make_free(&mut b, n, end, n - end);
        self.freescan(&mut b, n);
        self.write_dblock(fsb, b, 4);
        d.form = Form::Leaf;
        d.leaf = vec![self.alloc_fsb(ag, self.dirfsb)];
    }

    /// Add an entry to the first data block with room, or a new one.
    fn data_add(&mut self, dino: u64, d: &mut Dir, ag: usize, name: &[u8], ino: u64, ftype: u8) {
        let need = self.entsize(name.len());
        let n = self.dirblk;
        for (i, &fsb) in d.data.iter().enumerate() {
            let mut b = self.read_dblock(fsb);
            if usize::from(get16(&b, self.bf() + 2)) < need {
                continue;
            }
            let pos = self.place(&mut b, n, name, ino, ftype).expect("best-free table wrong");
            self.freescan(&mut b, n);
            self.write_dblock(fsb, b, 4);
            d.ents.push(DEnt { name: name.to_vec(), ino, ftype, pos: (i * n + pos) as u64 });
            return;
        }
        let fsb = self.alloc_fsb(ag, self.dirfsb);
        let mut b = vec![0u8; n];
        self.init_data_hdr(&mut b, false, fsb, dino);
        let h = self.dhdr();
        Self::write_unused(&mut b, h, n - h);
        let pos = self.place(&mut b, n, name, ino, ftype).expect("name too long");
        self.freescan(&mut b, n);
        self.write_dblock(fsb, b, 4);
        d.ents.push(DEnt { name: name.to_vec(), ino, ftype, pos: (d.data.len() * n + pos) as u64 });
        d.data.push(fsb);
    }

    /// A da block header (leaf, leafn or node).
    fn da_hdr(&self, b: &mut [u8], magic: u16, forw: u32, back: u32, fsb: u64, owner: u64) {
        put32(b, 0, forw);
        put32(b, 4, back);
        put16(b, 8, magic);
        if self.v5 {
            put64(b, 16, self.daddr(fsb));
            b[32..48].copy_from_slice(&UUID);
            put64(b, 48, owner);
        }
    }

    fn write_hash_ents(&self, b: &mut [u8], hs: &[(u32, u32)]) {
        let lh = self.lhdr();
        put16(b, self.lcount(), hs.len() as u16);
        for (i, &(h, a)) in hs.iter().enumerate() {
            put32(b, lh + 8 * i, h);
            put32(b, lh + 8 * i + 4, a);
        }
    }

    /// Rewrite the leaf section (and free index) of a leaf or node form
    /// directory from its entries, going from leaf to node form when the
    /// leaf block is full.
    fn rebuild_index(&mut self, dino: u64, d: &mut Dir, ag: usize) {
        let n = self.dirblk;
        let k = self.dirfsb;
        let hs = self.hash_ents(d);
        let bests: Vec<u16> = d.data.iter().map(|&f| get16(&self.img, self.fsb_off(f) + self.bf() + 2)).collect();
        let lh = self.lhdr();
        if d.form == Form::Leaf {
            if lh + 8 * hs.len() + 2 * bests.len() + 4 <= n {
                let mut b = vec![0u8; n];
                let fsb = d.leaf[0];
                self.da_hdr(&mut b, if self.v5 { LEAF1_V5 } else { LEAF1_V4 }, 0, 0, fsb, dino);
                self.write_hash_ents(&mut b, &hs);
                let bo = n - 4 - 2 * bests.len();
                for (i, &v) in bests.iter().enumerate() {
                    put16(&mut b, bo + 2 * i, v);
                }
                put32(&mut b, n - 4, bests.len() as u32);
                self.write_dblock(fsb, b, 12);
                return;
            }
            d.form = Form::Node;
            d.free = Some(self.alloc_fsb(ag, k));
        }
        let cap = (n - lh) / 8;
        let need = hs.len().div_ceil(cap).max(1);
        assert!(need <= cap, "directory too big for one node level");
        while d.leaf.len() - 1 < need {
            d.leaf.push(self.alloc_fsb(ag, k));
        }
        while d.leaf.len() - 1 > need {
            let f = d.leaf.pop().unwrap();
            self.give_fsb(f, u64::from(k));
        }
        let base = (LEAF_OFFSET / self.bs as u64) as u32;
        let dablk = |j: usize| base + j as u32 * k;
        let mut node = Vec::new();
        for (j, part) in split_even(&hs, need).into_iter().enumerate() {
            let fsb = d.leaf[j + 1];
            let mut b = vec![0u8; n];
            let forw = if j + 1 < need { dablk(j + 2) } else { 0 };
            let back = if j > 0 { dablk(j) } else { 0 };
            self.da_hdr(&mut b, if self.v5 { LEAFN_V5 } else { LEAFN_V4 }, forw, back, fsb, dino);
            self.write_hash_ents(&mut b, part);
            self.write_dblock(fsb, b, 12);
            node.push((part.last().unwrap().0, dablk(j + 1)));
        }
        let mut b = vec![0u8; n];
        self.da_hdr(&mut b, if self.v5 { NODE_V5 } else { NODE_V4 }, 0, 0, d.leaf[0], dino);
        self.write_hash_ents(&mut b, &node);
        put16(&mut b, self.lcount() + 2, 1);
        self.write_dblock(d.leaf[0], b, 12);
        // The free index.
        let fsb = d.free.unwrap();
        let mut b = vec![0u8; n];
        let fh = if self.v5 { 64 } else { 16 };
        assert!(fh + 2 * bests.len() <= n, "too many data blocks");
        let f0 = if self.v5 { 48 } else { 4 };
        if self.v5 {
            put32(&mut b, 0, XDF3);
            put64(&mut b, 8, self.daddr(fsb));
            b[24..40].copy_from_slice(&UUID);
            put64(&mut b, 40, dino);
        } else {
            put32(&mut b, 0, XD2F);
        }
        // firstdb 0, nvalid, nused.
        put32(&mut b, f0 + 4, bests.len() as u32);
        put32(&mut b, f0 + 8, bests.len() as u32);
        for (i, &v) in bests.iter().enumerate() {
            put16(&mut b, fh + 2 * i, v);
        }
        self.write_dblock(fsb, b, 4);
    }

    fn dir_remove(&mut self, dino: u64, ino: u64) {
        let mut d = self.inodes.get_mut(&dino).unwrap().dir.take().unwrap();
        let idx = d.ents.iter().position(|e| e.ino == ino).expect("not in its folder");
        let e = d.ents.remove(idx);
        let n = self.dirblk;
        let size = self.entsize(e.name.len());
        match d.form {
            Form::Short => {}
            Form::Block => {
                let mut b = self.read_dblock(d.data[0]);
                let count = get32(&b, n - 8) as usize;
                let end = n - 8 - 8 * count;
                self.make_free(&mut b, end, e.pos as usize, size);
                let addr = (e.pos / 8) as u32;
                for i in 0..count {
                    if get32(&b, end + 8 * i + 4) == addr {
                        put32(&mut b, end + 8 * i + 4, 0);
                    }
                }
                let stale = get32(&b, n - 4) + 1;
                put32(&mut b, n - 4, stale);
                self.freescan(&mut b, end);
                self.write_dblock(d.data[0], b, 4);
            }
            Form::Leaf | Form::Node => {
                let (bi, off) = (e.pos as usize / n, e.pos as usize % n);
                let mut b = self.read_dblock(d.data[bi]);
                self.make_free(&mut b, n, off, size);
                self.freescan(&mut b, n);
                self.write_dblock(d.data[bi], b, 4);
                let ag = self.ino_ag(dino);
                self.rebuild_index(dino, &mut d, ag);
            }
        }
        let i = self.inodes.get_mut(&dino).unwrap();
        i.dir = Some(d);
        i.mtime = self.clock;
        i.ctime = self.clock;
        i.changes += 1;
        self.write_inode(dino);
    }

    // ------------------------------------------------------------ AG headers

    /// Short-form B-tree block header size.
    fn shdr(&self) -> usize {
        if self.v5 { 56 } else { 16 }
    }

    /// Extra B-tree blocks (beyond the root) for `n` records of `reclen`
    /// bytes with `keylen`-byte keys.
    fn sbtree_extra(&self, n: usize, reclen: usize, keylen: usize) -> usize {
        let h = self.shdr();
        tree_shape(n, (self.bs - h) / reclen, (self.bs - h) / (keylen + 4)).iter().sum::<usize>() - 1
    }

    /// Write a short-form B-tree over `recs` with its root in `root` and its
    /// other blocks from `extra`. Returns the number of levels.
    #[allow(clippy::too_many_arguments)]
    fn write_sbtree(
        &mut self,
        ag: usize,
        magic: u32,
        root: u32,
        extra: &[u32],
        recs: &[Vec<u8>],
        reclen: usize,
        keylen: usize,
    ) -> u32 {
        let h = self.shdr();
        let leafmax = (self.bs - h) / reclen;
        let nodemax = (self.bs - h) / (keylen + 4);
        let shape = tree_shape(recs.len(), leafmax, nodemax);
        let mut it = extra.iter().copied();
        let rows: Vec<Vec<u32>> = shape
            .iter()
            .enumerate()
            .map(
                |(lv, &c)| {
                    if lv + 1 == shape.len() { vec![root] } else { (0..c).map(|_| it.next().unwrap()).collect() }
                },
            )
            .collect();
        let mut keys: Vec<(Vec<u8>, u32)> = Vec::new();
        for (i, g) in split_even(recs, shape[0]).iter().enumerate() {
            let mut b = vec![0u8; self.bs];
            for (k, r) in g.iter().enumerate() {
                b[h + k * reclen..h + (k + 1) * reclen].copy_from_slice(r);
            }
            self.finish_sblock(&mut b, ag, magic, 0, g.len(), &rows[0], i);
            keys.push((g.first().map(|r| r[..keylen].to_vec()).unwrap_or_default(), rows[0][i]));
        }
        for (lv, row) in rows.iter().enumerate().skip(1) {
            let mut next = Vec::new();
            for (i, g) in split_even(&keys, row.len()).iter().enumerate() {
                let mut b = vec![0u8; self.bs];
                for (k, (key, ptr)) in g.iter().enumerate() {
                    b[h + k * keylen..h + (k + 1) * keylen].copy_from_slice(key);
                    put32(&mut b, h + nodemax * keylen + k * 4, *ptr);
                }
                self.finish_sblock(&mut b, ag, magic, lv as u16, g.len(), row, i);
                next.push((g[0].0.clone(), row[i]));
            }
            keys = next;
        }
        shape.len() as u32
    }

    /// Fill in a short-form block header (block `row[i]`, siblings from
    /// `row`) and write the block.
    #[allow(clippy::too_many_arguments)]
    fn finish_sblock(&mut self, b: &mut [u8], ag: usize, magic: u32, level: u16, n: usize, row: &[u32], i: usize) {
        put32(b, 0, magic);
        put16(b, 4, level);
        put16(b, 6, n as u16);
        put32(b, 8, if i > 0 { row[i - 1] } else { NULLAGBLOCK });
        put32(b, 12, row.get(i + 1).copied().unwrap_or(NULLAGBLOCK));
        let blk = row[i];
        if self.v5 {
            put64(b, 16, self.daddr(self.fsb(ag, blk)));
            b[32..48].copy_from_slice(&UUID);
            put32(b, 48, ag as u32);
            set_crc(b, 52);
        }
        let o = self.agb_off(ag, blk);
        self.img[o..o + self.bs].copy_from_slice(b);
    }

    /// Rebuild every AG's B-trees and headers, and the primary superblock.
    fn sync(&mut self) {
        for a in 0..self.agcount() {
            self.sync_ag(a);
        }
        self.sync_rt();
        self.write_sb();
    }

    fn sync_ag(&mut self, a: usize) {
        // Top up the free list until it holds the B-tree blocks beyond the
        // roots plus a few spare (taking blocks can change the record count).
        let (ea, ei) = loop {
            let ag = &self.ags[a];
            let ea = self.sbtree_extra(ag.free.len(), 8, 8);
            let ei = self.sbtree_extra(ag.chunks.len(), 16, 4);
            if ag.pool.len() >= 2 * ea + ei + MIN_AGFL {
                break (ea, ei);
            }
            let (&s, &l) = ag.free.iter().next_back().expect("AG full");
            self.take(a, s + l - 1, 1);
            self.ags[a].pool.push(s + l - 1);
        };
        let ag = self.ags[a].clone();
        let agfl_size = if self.v5 { (SECT - 36) / 4 } else { SECT / 4 };
        let flcount = ag.pool.len() - 2 * ea - ei;
        assert!(flcount <= agfl_size, "AGFL overflow");
        self.ags[a].extra = 2 * ea + ei;
        let bno: Vec<Vec<u8>> = ag.free.iter().map(|(&s, &l)| [s.to_be_bytes(), l.to_be_bytes()].concat()).collect();
        let mut by_size: Vec<(u32, u32)> = ag.free.iter().map(|(&s, &l)| (l, s)).collect();
        by_size.sort_unstable();
        let cnt: Vec<Vec<u8>> = by_size.iter().map(|&(l, s)| [s.to_be_bytes(), l.to_be_bytes()].concat()).collect();
        let ino: Vec<Vec<u8>> = ag
            .chunks
            .iter()
            .map(|(&s, &m)| [&s.to_be_bytes()[..], &m.count_ones().to_be_bytes()[..], &m.to_be_bytes()[..]].concat())
            .collect();
        let r = self.hdrb;
        let v5 = self.v5;
        let lb = self.write_sbtree(a, if v5 { AB3B } else { ABTB }, r, &ag.pool[..ea], &bno, 8, 8);
        let lc = self.write_sbtree(a, if v5 { AB3C } else { ABTC }, r + 1, &ag.pool[ea..2 * ea], &cnt, 8, 8);
        let li = self.write_sbtree(a, if v5 { IAB3 } else { IABT }, r + 2, &ag.pool[2 * ea..2 * ea + ei], &ino, 16, 4);
        let base = self.agb_off(a, 0);
        // AGF.
        let mut b = vec![0u8; SECT];
        put32(&mut b, 0, XAGF);
        put32(&mut b, 4, 1);
        put32(&mut b, 8, a as u32);
        put32(&mut b, 12, ag.len);
        put32(&mut b, 16, r);
        put32(&mut b, 20, r + 1);
        put32(&mut b, 28, lb);
        put32(&mut b, 32, lc);
        put32(&mut b, 40, 0);
        put32(&mut b, 44, (flcount as u32).wrapping_sub(1));
        put32(&mut b, 48, flcount as u32);
        put32(&mut b, 52, ag.free.values().sum());
        put32(&mut b, 56, ag.free.values().copied().max().unwrap_or(0));
        put32(&mut b, 60, 2 * ea as u32);
        if v5 {
            b[64..80].copy_from_slice(&UUID);
            set_crc(&mut b, 216);
        }
        self.img[base + SECT..base + 2 * SECT].copy_from_slice(&b);
        // AGI.
        let mut b = vec![0u8; SECT];
        put32(&mut b, 0, XAGI);
        put32(&mut b, 4, 1);
        put32(&mut b, 8, a as u32);
        put32(&mut b, 12, ag.len);
        put32(&mut b, 16, 64 * ag.chunks.len() as u32);
        put32(&mut b, 20, r + 2);
        put32(&mut b, 24, li);
        put32(&mut b, 28, ag.chunks.values().map(|m| m.count_ones()).sum());
        put32(&mut b, 32, ag.newino);
        put32(&mut b, 36, NULLAGINO);
        for i in 0..64 {
            put32(&mut b, 40 + 4 * i, NULLAGINO);
        }
        if v5 {
            b[296..312].copy_from_slice(&UUID);
            set_crc(&mut b, 312);
        }
        self.img[base + 2 * SECT..base + 3 * SECT].copy_from_slice(&b);
        // AGFL: the free list from slot 0, the other slots NULLAGBLOCK.
        let mut b = vec![0xffu8; SECT];
        let lo = if v5 { 36 } else { 0 };
        if v5 {
            b[..36].fill(0);
            put32(&mut b, 0, XAFL);
            put32(&mut b, 4, a as u32);
            b[8..24].copy_from_slice(&UUID);
        }
        for (i, &blk) in ag.pool[2 * ea + ei..].iter().enumerate() {
            put32(&mut b, lo + 4 * i, blk);
        }
        if v5 {
            set_crc(&mut b, 32);
        }
        self.img[base + 3 * SECT..base + 4 * SECT].copy_from_slice(&b);
    }

    fn write_sb(&mut self) {
        let mut b = vec![0u8; SECT];
        let v5 = self.v5;
        let (mut icount, mut ifree, mut fd) = (0u64, 0u64, 0u64);
        for ag in &self.ags {
            icount += 64 * ag.chunks.len() as u64;
            ifree += ag.chunks.values().map(|m| u64::from(m.count_ones())).sum::<u64>();
            // Free extents, the free list and the free-space B-tree blocks
            // beyond the roots (agf_btreeblks); inode B-tree blocks are used.
            let ino_extra = self.sbtree_extra(ag.chunks.len(), 16, 4);
            fd += u64::from(ag.free.values().sum::<u32>()) + (ag.pool.len() - ino_extra) as u64;
        }
        put32(&mut b, 0, XFSB);
        put32(&mut b, 4, self.bs as u32);
        put64(&mut b, 8, self.dblocks);
        b[32..48].copy_from_slice(&UUID);
        put64(&mut b, 48, self.log_start);
        put64(&mut b, 56, self.root);
        put64(&mut b, 64, self.root + 1);
        put64(&mut b, 72, self.root + 2);
        put32(&mut b, 80, 1);
        put32(&mut b, 84, self.agblocks);
        put32(&mut b, 88, self.agcount() as u32);
        put32(&mut b, 96, self.log_blocks);
        // NLINK, ALIGN, LOGV2, EXTFLG, DIRV2, MOREBITS.
        put16(&mut b, 100, if v5 { 0xb4a5 } else { 0xb4a4 });
        put16(&mut b, 102, SECT as u16);
        put16(&mut b, 104, self.isz as u16);
        put16(&mut b, 106, (self.bs / self.isz) as u16);
        let label = self.o.label.as_bytes();
        b[108..108 + label.len()].copy_from_slice(label);
        b[120] = log2(self.bs as u64) as u8;
        b[121] = 9;
        b[122] = log2(self.isz as u64) as u8;
        b[123] = self.inopblog as u8;
        b[124] = self.agblklog as u8;
        b[127] = 25;
        put64(&mut b, 128, icount);
        put64(&mut b, 136, ifree);
        put64(&mut b, 144, fd);
        let noquota = if v5 { NULLFSINO } else { 0 };
        put64(&mut b, 160, noquota);
        put64(&mut b, 168, noquota);
        put32(&mut b, 180, self.ino_align);
        b[192] = self.o.dir_block_log;
        put32(&mut b, 196, 1);
        // LAZYSBCOUNT, ATTR2, PROJID32BIT, plus CRC on v5 or FTYPE on v4.
        let mut f2 = 0x8a;
        if v5 {
            f2 |= 0x100;
        } else if self.o.ftype {
            f2 |= 0x200;
        }
        put32(&mut b, 200, f2);
        put32(&mut b, 204, f2);
        if v5 {
            put32(&mut b, 216, u32::from(self.o.ftype));
            put64(&mut b, 232, NULLFSINO);
            b[248..264].copy_from_slice(&UUID);
            if let Some(r) = &self.rt {
                put64(&mut b, 16, r.o.blocks);
                put64(&mut b, 24, r.extents);
                put64(&mut b, 64, NULLFSINO);
                put64(&mut b, 72, NULLFSINO);
                put32(&mut b, 80, r.o.extsize);
                put32(&mut b, 92, (0..r.rg_count).map(|g| self.rt_bitmap_blocks(g) as u32).sum());
                b[125] = log2(r.extents) as u8;
                put64(&mut b, 152, r.free.iter().filter(|f| **f).count() as u64);
                put64(&mut b, 264, r.metadir);
                put32(&mut b, 272, r.rg_count);
                put32(&mut b, 276, r.o.rg_extents);
                b[280] = r.rg_blklog as u8;
            }
            set_crc(&mut b, 224);
        }
        self.img[..SECT].copy_from_slice(&b);
    }
}

// ---------------------------------------------------------------- realtime

impl XfsImage {
    fn format_rt(&mut self, r: RtOptions) {
        assert!(self.v5, "realtime groups need version 5");
        assert!(r.extsize >= 1 && r.rg_extents >= 1 && r.blocks.is_multiple_of(u64::from(r.extsize)), "realtime");
        let rg_blocks = u64::from(r.rg_extents) * u64::from(r.extsize);
        assert!(rg_blocks < 1 << 31, "realtime group too big");
        // log2 of the group size in blocks, rounded up.
        let rg_blklog = if rg_blocks <= 1 { 0 } else { log2(rg_blocks - 1) + 1 };
        let extents = r.blocks / u64::from(r.extsize);
        let rg_count = extents.div_ceil(u64::from(r.rg_extents)) as u32;
        let mut free = vec![true; extents as usize];
        // The first extent of group 0 holds the realtime superblock.
        free[0] = false;
        // The metadata directory: its root and /rtgroups take the two
        // inodes after the root folder (a classic volume's bitmap and
        // summary inodes).
        let root = self.root;
        let (metadir, groups_dir) = (root + 1, root + 2);
        let mut md = Inode::new(S_IFDIR, 2, T0, metadir, Some(Dir::new()));
        md.meta = true;
        let mut gd = Inode::new(S_IFDIR, 2, T0, metadir, Some(Dir::new()));
        gd.meta = true;
        self.inodes.insert(metadir, md);
        self.inodes.insert(groups_dir, gd);
        self.rt = Some(RtDev {
            o: r,
            img: vec![0; (r.blocks as usize) * self.bs],
            rg_blocks,
            rg_blklog,
            rg_count,
            extents,
            free,
            cursor: 0,
            metadir,
            bitmaps: Vec::new(),
            summaries: Vec::new(),
        });
        self.inodes.get_mut(&metadir).unwrap().nlink += 1;
        self.dir_add(metadir, b"rtgroups", groups_dir, FT_DIR);
        for g in 0..rg_count {
            let nb = self.rt_bitmap_blocks(g);
            for (kind, nblocks) in [("bitmap", nb), ("summary", 1)] {
                let ino = self.alloc_ino(0);
                let mut i = Inode::new(S_IFREG, 1, T0, groups_dir, None);
                i.meta = true;
                i.size = nblocks * self.bs as u64;
                let fsb = self.alloc_fsb(0, nblocks as u32);
                i.ext = vec![Ext { off: 0, fsb, len: nblocks }];
                self.inodes.insert(ino, i);
                self.write_inode(ino);
                self.dir_add(groups_dir, format!("{g}.{kind}").as_bytes(), ino, FT_REG);
                let rt = self.rt.as_mut().unwrap();
                if kind == "bitmap" { rt.bitmaps.push(ino) } else { rt.summaries.push(ino) }
            }
        }
        for ino in [metadir, groups_dir] {
            self.write_inode(ino);
        }
        // The realtime superblock.
        let mut b = vec![0u8; self.bs];
        put32(&mut b, 0, FROG);
        let label = self.o.label.as_bytes();
        b[12..12 + label.len()].copy_from_slice(label);
        b[24..40].copy_from_slice(&UUID);
        b[40..56].copy_from_slice(&UUID);
        set_crc(&mut b, 4);
        self.rt.as_mut().unwrap().img[..self.bs].copy_from_slice(&b);
    }

    /// Bitmap blocks of group `g`: one bit per realtime extent after the
    /// header.
    fn rt_bitmap_blocks(&self, g: u32) -> u64 {
        let r = self.rt.as_ref().unwrap();
        let n = (r.extents - u64::from(g) * u64::from(r.o.rg_extents)).min(u64::from(r.o.rg_extents));
        n.div_ceil(((self.bs - RTBUF_HDR) * 8) as u64)
    }

    /// Rewrite every group's bitmap and summary blocks.
    fn sync_rt(&mut self) {
        let Some(r) = self.rt.clone() else { return };
        let per = (self.bs - RTBUF_HDR) * 8;
        for g in 0..r.rg_count as usize {
            let first = g * r.o.rg_extents as usize;
            let n = (r.extents as usize - first).min(r.o.rg_extents as usize);
            for (ino, magic) in [(r.bitmaps[g], BMPZ), (r.summaries[g], SUMY)] {
                let ext = self.inodes[&ino].ext[0];
                for k in 0..ext.len {
                    let fsb = ext.fsb + k;
                    let mut b = vec![0u8; self.bs];
                    put32(&mut b, 0, magic);
                    put64(&mut b, 8, ino);
                    put64(&mut b, 16, self.daddr(fsb));
                    b[32..48].copy_from_slice(&UUID);
                    if magic == BMPZ {
                        for bit in 0..per {
                            let e = k as usize * per + bit;
                            if e < n && r.free[first + e] {
                                let w = RTBUF_HDR + bit / 32 * 4;
                                let v = get32(&b, w) | 1 << (bit % 32);
                                put32(&mut b, w, v);
                            }
                        }
                    }
                    set_crc(&mut b, 4);
                    let o = self.fsb_off(fsb);
                    self.img[o..o + self.bs].copy_from_slice(&b);
                }
            }
        }
    }

    /// A run of up to `want` free extents inside one group, next fit from
    /// the cursor (first fit once freed space is to be reused): (global
    /// extent number, count).
    fn rt_alloc_run(&mut self, want: u64) -> (u64, u64) {
        let reuse = self.reuse;
        let r = self.rt.as_mut().expect("no realtime device");
        let per = u64::from(r.o.rg_extents);
        let starts = if reuse { vec![0] } else { vec![r.cursor, 0] };
        for from in starts {
            let Some(s) = (from..r.extents).find(|&e| r.free[e as usize]) else { continue };
            let group_end = (s / per + 1) * per;
            let mut n = 0;
            while n < want && s + n < r.extents.min(group_end) && r.free[(s + n) as usize] {
                n += 1;
            }
            for e in s..s + n {
                r.free[e as usize] = false;
            }
            r.cursor = s + n;
            return (s, n);
        }
        panic!("realtime device full");
    }

    /// Segmented block number of global realtime extent `e`.
    fn rt_segmented(&self, e: u64) -> u64 {
        let r = self.rt.as_ref().unwrap();
        let g = e / u64::from(r.o.rg_extents);
        let within = (e % u64::from(r.o.rg_extents)) * u64::from(r.o.extsize);
        (g << r.rg_blklog) | within
    }

    /// Device block of a segmented block number.
    fn rt_device_block(&self, rtbno: u64) -> u64 {
        let r = self.rt.as_ref().unwrap();
        (rtbno >> r.rg_blklog) * r.rg_blocks + (rtbno & ((1 << r.rg_blklog) - 1))
    }

    fn rt_give(&mut self, rtbno: u64, len: u64) {
        let dev = self.rt_device_block(rtbno);
        let r = self.rt.as_mut().unwrap();
        let x = u64::from(r.o.extsize);
        for e in dev / x..(dev + len).div_ceil(x) {
            assert!(!r.free[e as usize], "freeing free realtime extents");
            r.free[e as usize] = true;
        }
    }

    /// A file on the realtime device, in whole realtime extents.
    pub fn add_rt_file(&mut self, parent: u64, name: &str, bytes: &[u8], layout: Layout) -> u64 {
        assert!(self.inodes.get(&parent).is_some_and(|i| i.dir.is_some()), "no such folder");
        let x = u64::from(self.rt.as_ref().expect("no realtime device").o.extsize);
        let ino = self.alloc_ino(self.ino_ag(parent));
        let nx = (bytes.len() as u64).div_ceil(self.bs as u64).div_ceil(x);
        let pieces = match layout {
            Layout::Contiguous => 1,
            Layout::Fragmented(n) => (n as u64).clamp(1, nx.max(1)),
        };
        let mut ext: Vec<Ext> = Vec::new();
        let mut map = Vec::new();
        let mut gaps = Vec::new();
        let mut off = 0u64; // file blocks
        for i in 0..pieces {
            let mut rem = nx * (i + 1) / pieces - nx * i / pieces;
            while rem > 0 {
                let (e, n) = self.rt_alloc_run(rem.min(((1 << 21) - 1) / x));
                rem -= n;
                let rtbno = self.rt_segmented(e);
                let blocks = n * x;
                let dev = (self.rt_device_block(rtbno) as usize) * self.bs;
                let lb = blocks as usize * self.bs;
                let src = &bytes[(off as usize * self.bs).min(bytes.len())..];
                let k = src.len().min(lb);
                let img = &mut self.rt.as_mut().unwrap().img;
                img[dev..dev + k].copy_from_slice(&src[..k]);
                img[dev + k..dev + lb].fill(0);
                if k > 0 {
                    map.push((dev as u64, k as u64));
                }
                ext.push(Ext { off, fsb: rtbno, len: blocks });
                off += blocks;
                // A free extent after each piece, when there is one.
                let r = self.rt.as_mut().unwrap();
                let next = e + n;
                if pieces > 1 && next < r.extents && r.free[next as usize] {
                    r.free[next as usize] = false;
                    gaps.push(next);
                }
            }
        }
        for g in gaps {
            self.rt.as_mut().unwrap().free[g as usize] = true;
        }
        self.files.insert(ino, map);
        let mut i = Inode::new(S_IFREG | 0o644, 1, self.clock, parent, None);
        i.size = bytes.len() as u64;
        i.ext = ext;
        i.rt = true;
        self.inodes.insert(ino, i);
        self.write_inode(ino);
        self.dir_add(parent, name.as_bytes(), ino, FT_REG);
        self.sync();
        ino
    }

    /// The realtime device's bytes.
    pub fn rt_bytes(&self) -> &[u8] {
        &self.rt.as_ref().expect("no realtime device").img
    }

    /// Change bytes on the realtime device.
    pub fn poke_rt(&mut self, offset: u64, bytes: &[u8]) {
        let o = offset as usize;
        self.rt.as_mut().expect("no realtime device").img[o..o + bytes.len()].copy_from_slice(bytes);
    }

    /// The data device and the realtime device.
    pub fn into_devices(self) -> (Vec<u8>, Vec<u8>) {
        let rt = self.rt.expect("no realtime device").img;
        (self.img, rt)
    }

    /// Byte offsets (on the data device) of every block of group `g`'s
    /// bitmap file.
    pub fn rt_bitmap_offsets(&self, g: u32) -> Vec<u64> {
        let r = self.rt.as_ref().expect("no realtime device");
        let e = self.inodes[&r.bitmaps[g as usize]].ext[0];
        (0..e.len).map(|k| self.fsb_off(e.fsb + k) as u64).collect()
    }

    /// The metadata directory's root inode.
    pub fn metadir(&self) -> u64 {
        self.rt.as_ref().expect("no realtime device").metadir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g64(b: &[u8], o: usize) -> u64 {
        u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
    }

    #[test]
    fn crc32c_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn hash_by_hand() {
        assert_eq!(da_hash(b"a"), 0x61);
        assert_eq!(da_hash(b"ab"), (0x61 << 7) ^ 0x62);
        assert_eq!(da_hash(b"abcd"), (0x61 << 21) ^ (0x62 << 14) ^ (0x63 << 7) ^ 0x64);
        let h4 = da_hash(b"abcd");
        assert_eq!(da_hash(b"abcde"), 0x65 ^ h4.rotate_left(7));
    }

    /// Decode a data fork (extents or B-tree) as (startoff, fsblock, count).
    fn fork_extents(x: &XfsImage, ino: u64) -> Vec<(u64, u64, u64)> {
        let o = x.inode_offset(ino) as usize;
        let b = &x.bytes()[o..o + x.isz];
        let n = get32(b, 76) as usize;
        let dec = |r: &[u8]| {
            let (l0, l1) = (g64(r, 0), g64(r, 8));
            ((l0 >> 9) & ((1 << 54) - 1), ((l0 & 0x1ff) << 43) | (l1 >> 21), l1 & 0x1f_ffff)
        };
        match b[5] {
            1 => Vec::new(),
            2 => (0..n).map(|i| dec(&b[x.core + 16 * i..])).collect(),
            3 => {
                let f = &b[x.core..];
                assert_eq!(get16(f, 0), 1);
                let rootmax = (x.lit - 4) / 16;
                let mut v = Vec::new();
                for i in 0..usize::from(get16(f, 2)) {
                    let p = g64(f, 4 + rootmax * 8 + 8 * i);
                    let lo = x.fsb_off(p);
                    let leaf = &x.bytes()[lo..lo + x.bs];
                    let hdr = if x.v5 { 72 } else { 24 };
                    assert_eq!(get32(leaf, 0), if x.v5 { BMA3 } else { BMAP });
                    if x.v5 {
                        assert!(crc_ok(leaf, 64));
                        assert_eq!(g64(leaf, 56), ino);
                    }
                    for k in 0..usize::from(get16(leaf, 6)) {
                        v.push(dec(&leaf[hdr + 16 * k..]));
                    }
                }
                assert_eq!(v.len(), n);
                v
            }
            f => panic!("format {f}"),
        }
    }

    /// Check every checksum, the counters, and that every block is accounted
    /// for exactly once.
    fn check(x: &XfsImage) {
        let img = x.bytes();
        assert_eq!(get32(img, 0), XFSB);
        if x.v5 {
            assert!(crc_ok(&img[..SECT], 224), "sb crc");
        }
        let mut owner: Vec<Vec<u8>> = x.ags.iter().map(|ag| vec![0u8; ag.len as usize]).collect();
        let mut mark = |a: usize, s: u32, l: u32| {
            for b in s..s + l {
                assert_eq!(owner[a][b as usize], 0, "block {a}/{b} used twice");
                owner[a][b as usize] = 1;
            }
        };
        let (la, lb) = x.fsb_split(x.log_start);
        mark(la, lb, x.log_blocks);
        let (mut fd, mut icount) = (0u64, 0u64);
        for (a, ag) in x.ags.iter().enumerate() {
            let base = x.agb_off(a, 0);
            let s = |i: usize| &img[base + i * SECT..base + (i + 1) * SECT];
            assert_eq!(get32(s(1), 0), XAGF);
            assert_eq!(get32(s(2), 0), XAGI);
            if x.v5 {
                assert!(crc_ok(s(1), 216) && crc_ok(s(2), 312) && crc_ok(s(3), 32), "AG header crc");
            }
            fd += u64::from(get32(s(1), 52) + get32(s(1), 48) + get32(s(1), 60));
            icount += u64::from(get32(s(2), 16));
            mark(a, 0, x.hdrb + 3);
            let root = get32(s(1), 16) as usize;
            let leaf = &img[base + root * x.bs..base + (root + 1) * x.bs];
            assert_eq!(get32(leaf, 0), if x.v5 { AB3B } else { ABTB });
            if x.v5 {
                assert!(crc_ok(leaf, 52));
            }
            if get32(s(1), 28) == 1 {
                let mut sum = 0;
                for i in 0..usize::from(get16(leaf, 6)) {
                    let (st, l) = (get32(leaf, x.shdr() + 8 * i), get32(leaf, x.shdr() + 8 * i + 4));
                    mark(a, st, l);
                    sum += l;
                }
                assert_eq!(sum, get32(s(1), 52));
            } else {
                for (&st, &l) in &ag.free {
                    mark(a, st, l);
                }
            }
            for &p in &ag.pool {
                mark(a, p, 1);
            }
            for &c in ag.chunks.keys() {
                mark(a, c >> x.inopblog, x.chunk_blocks);
                for i in 0..64 {
                    let o = x.ino_off(x.make_ino(a, c + i));
                    assert_eq!(get16(img, o), 0x494e);
                    if x.v5 {
                        assert!(crc_ok(&img[o..o + x.isz], 100), "inode crc");
                    }
                }
            }
        }
        assert_eq!(g64(img, 144), fd);
        assert_eq!(g64(img, 128), icount);
        for &ino in x.inodes.keys() {
            for (_, f, l) in fork_extents(x, ino) {
                let (a, b) = x.fsb_split(f);
                mark(a, b, l as u32);
            }
            for &b in &x.inodes[&ino].bmbt {
                let (a, b) = x.fsb_split(b);
                mark(a, b, 1);
            }
            for o in x.dir_blocks(ino) {
                let b = &img[o as usize..o as usize + x.dirblk];
                if x.v5 {
                    let m = get32(b, 0);
                    let off = if [XDB3, XDD3, XDF3].contains(&m) { 4 } else { 12 };
                    assert!(crc_ok(b, off), "dir block crc");
                }
            }
        }
        assert!(owner.iter().flatten().all(|&o| o == 1), "blocks unaccounted for");
    }

    /// The directory block holding fs-block offset `off` of a fork.
    fn dblk<'a>(x: &'a XfsImage, ext: &[(u64, u64, u64)], off: u64) -> &'a [u8] {
        let (s, f, _) = ext.iter().find(|(s, _, l)| off >= *s && off < s + l).unwrap();
        let o = x.fsb_off(f + off - s);
        &x.bytes()[o..o + x.dirblk]
    }

    fn hash_list(b: &[u8], start: usize, n: usize) -> Vec<(u32, u32)> {
        (0..n).map(|i| (get32(b, start + 8 * i), get32(b, start + 8 * i + 4))).collect()
    }

    /// Look a name up through the directory's on-disk hash index.
    fn lookup(x: &XfsImage, dir: u64, name: &[u8]) -> Option<u64> {
        let ext = fork_extents(x, dir);
        let h = da_hash(name);
        let (lh, cnt) = (x.lhdr(), x.lcount());
        let leafb = LEAF_OFFSET / x.bs as u64;
        let ents = if ext.is_empty() {
            // Short form.
            let o = x.inode_offset(dir) as usize + x.core;
            let f = &x.bytes()[o..];
            let mut p = 6;
            for _ in 0..f[0] {
                let l = usize::from(f[p]);
                if &f[p + 3..p + 3 + l] == name {
                    return Some(u64::from(get32(f, p + 3 + l + x.ft())));
                }
                p += 3 + l + x.ft() + 4;
            }
            return None;
        } else if ext.iter().any(|e| e.0 >= leafb) {
            let b = dblk(x, &ext, leafb);
            let m = get16(b, 8);
            if m == LEAF1_V4 || m == LEAF1_V5 {
                hash_list(b, lh, usize::from(get16(b, cnt)))
            } else {
                assert!(m == NODE_V4 || m == NODE_V5);
                let node = hash_list(b, lh, usize::from(get16(b, cnt)));
                let (_, before) = node.iter().find(|(hh, _)| *hh >= h)?;
                let b = dblk(x, &ext, u64::from(*before));
                assert!([LEAFN_V4, LEAFN_V5].contains(&get16(b, 8)));
                hash_list(b, lh, usize::from(get16(b, cnt)))
            }
        } else {
            let b = dblk(x, &ext, 0);
            let n = get32(b, x.dirblk - 8) as usize;
            hash_list(b, x.dirblk - 8 - 8 * n, n)
        };
        for (hh, addr) in ents {
            if hh != h || addr == 0 {
                continue;
            }
            let byte = u64::from(addr) * 8;
            let b = dblk(x, &ext, byte / x.dirblk as u64 * u64::from(x.dirfsb));
            let p = (byte % x.dirblk as u64) as usize;
            let l = usize::from(b[p + 8]);
            if &b[p + 9..p + 9 + l] == name {
                return Some(g64(b, p));
            }
        }
        None
    }

    fn read_file(x: &XfsImage, ino: u64) -> Vec<u8> {
        x.file_blocks(ino).iter().flat_map(|&(o, l)| x.bytes()[o as usize..(o + l) as usize].to_vec()).collect()
    }

    #[test]
    fn v5_volume_checks_out() {
        let mut x = XfsImage::format(Options::v5());
        check(&x);
        let r = x.root();
        let photos = x.mkdir(r, "Photos");
        assert_ne!(x.ino_ag(photos), 0);
        let data: Vec<u8> = (0..50_000u32).map(|i| (i * 7 + i / 300) as u8).collect();
        let a = x.add_file(photos, "a.bin", &data, Layout::Contiguous);
        let b = x.add_file(photos, "b.bin", &data, Layout::Fragmented(5));
        let c = x.add_file(photos, "c.bin", &data[..1000], Layout::Contiguous);
        let e = x.add_file(photos, "empty", b"", Layout::Contiguous);
        assert_eq!(read_file(&x, a), data);
        assert_eq!(read_file(&x, b), data);
        assert_eq!(read_file(&x, c), &data[..1000]);
        assert!(x.file_blocks(e).is_empty());
        assert_eq!(x.file_blocks(b).len(), 5);
        assert_eq!(lookup(&x, r, b"Photos"), Some(photos));
        assert_eq!(lookup(&x, photos, b"b.bin"), Some(b));
        check(&x);
        x.delete(b);
        assert_eq!(lookup(&x, photos, b"b.bin"), None);
        assert_eq!(lookup(&x, photos, b"c.bin"), Some(c));
        check(&x);
        let o = x.inode_offset(b) as usize;
        assert_eq!(get32(x.bytes(), o + 16), 0);
        assert_eq!(g64(x.bytes(), o + 56), 50_000);
        assert_eq!(read_file(&x, b), data);
        x.delete(photos);
        check(&x);
        assert_eq!(lookup(&x, r, b"Photos"), None);
    }

    #[test]
    fn many_extents_make_a_btree_fork() {
        for opts in [Options::v5(), Options::v4()] {
            let mut x = XfsImage::format(opts);
            let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
            let f = x.add_file(x.root(), "frag", &data, Layout::Fragmented(40));
            let o = x.inode_offset(f) as usize;
            assert_eq!(x.bytes()[o + 5], 3);
            let fe = fork_extents(&x, f);
            assert_eq!(fe.len(), 40);
            let fb = x.file_blocks(f);
            for (e, &(off, _)) in fe.iter().zip(&fb) {
                assert_eq!(x.fsb_off(e.1) as u64, off);
            }
            assert_eq!(read_file(&x, f), data);
            check(&x);
            x.delete_keeping_extents(f);
            check(&x);
            assert_eq!(x.bytes()[o + 5], 2);
            assert_eq!(get32(x.bytes(), o + 76), 0);
        }
    }

    #[test]
    fn directories_go_through_every_form() {
        for (opts, bsz, dbl) in [(Options::v5(), 1024, 0), (Options::v4(), 512, 1), (Options::v4(), 1024, 0)] {
            let mut x = XfsImage::format(Options { block_size: bsz, dir_block_log: dbl, ..opts });
            let d = x.mkdir(x.root(), "big");
            let mut inos = Vec::new();
            let mut forms = Vec::new();
            for i in 0..250 {
                let name = format!("file_{i:04}.dat");
                inos.push(x.add_file(d, &name, name.as_bytes(), Layout::Contiguous));
                forms.push(x.inodes[&d].dir.as_ref().unwrap().form);
                if i % 37 == 0 {
                    check(&x);
                }
            }
            for f in [Form::Short, Form::Block, Form::Leaf, Form::Node] {
                assert!(forms.contains(&f), "{f:?}");
            }
            let blocks = x.dir_blocks(d);
            let node = if x.v5 { NODE_V5 } else { NODE_V4 };
            let free = if x.v5 { XDF3 } else { XD2F };
            assert!(blocks.iter().any(|&o| get16(x.bytes(), o as usize + 8) == node));
            assert!(blocks.iter().any(|&o| get32(x.bytes(), o as usize) == free));
            for (i, &ino) in inos.iter().enumerate() {
                assert_eq!(lookup(&x, d, format!("file_{i:04}.dat").as_bytes()), Some(ino));
                assert_eq!(read_file(&x, ino), format!("file_{i:04}.dat").as_bytes());
            }
            check(&x);
            for &ino in inos.iter().step_by(3) {
                x.delete(ino);
            }
            for (i, &ino) in inos.iter().enumerate() {
                let want = (i % 3 != 0).then_some(ino);
                assert_eq!(lookup(&x, d, format!("file_{i:04}.dat").as_bytes()), want);
            }
            check(&x);
            x.reuse_freed();
            for i in 0..40 {
                x.add_file(d, &format!("new_{i}"), &[1u8; 3000], Layout::Contiguous);
            }
            check(&x);
            x.delete(d);
            check(&x);
        }
    }

    #[test]
    fn block_form_delete_leaves_the_name() {
        let mut x = XfsImage::format(Options::v5());
        let r = x.root();
        let mut inos = Vec::new();
        for i in 0..30 {
            inos.push(x.add_file(r, &format!("holiday_{i:02}.jpg"), b"x", Layout::Contiguous));
        }
        let blk = x.dir_blocks(r);
        assert_eq!(blk.len(), 1);
        assert_eq!(get32(x.bytes(), blk[0] as usize), XDB3);
        x.delete(inos[10]);
        let b = &x.bytes()[blk[0] as usize..blk[0] as usize + x.dirblk];
        assert!(b.windows(14).any(|w| w == b"holiday_10.jpg"));
        assert_eq!(get32(b, x.dirblk - 4), 1);
        assert_eq!(lookup(&x, r, b"holiday_10.jpg"), None);
        assert_eq!(lookup(&x, r, b"holiday_11.jpg"), Some(inos[11]));
        check(&x);
        let old = x.file_blocks(inos[10])[0].0;
        x.reuse_freed();
        let n = x.add_file(r, "new.jpg", b"y", Layout::Contiguous);
        assert_eq!(x.file_blocks(n)[0].0, old);
        check(&x);
    }

    #[test]
    fn short_form_delete_moves_entries_down() {
        let mut x = XfsImage::format(Options::v4());
        let r = x.root();
        let a = x.add_file(r, "a", b"1", Layout::Contiguous);
        let b = x.add_file(r, "b", b"2", Layout::Contiguous);
        x.delete(a);
        assert_eq!(lookup(&x, r, b"a"), None);
        assert_eq!(lookup(&x, r, b"b"), Some(b));
        let o = x.inode_offset(r) as usize + x.core;
        assert_eq!(x.bytes()[o], 1);
        check(&x);
    }

    #[test]
    fn deterministic() {
        let build = || {
            let mut x = XfsImage::format(Options { size: 16 << 20, ..Options::v4() });
            let d = x.mkdir(x.root(), "d");
            x.add_file(d, "f", b"hello", Layout::Contiguous);
            x.into_bytes()
        };
        assert!(build() == build());
    }
}
