//! A Btrfs image writer, from the on-disk format documented with the Linux
//! kernel (btrfs.readthedocs.io, "On-disk format", and `btrfs_tree.h`),
//! independent of `foundling-btrfs`.
//!
//! It writes one device of a file system, copy-on-write style:
//!
//! - [`BtrfsImage::format`] lays out three chunks (system, metadata, data)
//!   with the profiles from [`Options`], every stripe and mirror written,
//!   and commits generation 1.
//! - Every [`BtrfsImage::commit`] writes every tree (root, extent, chunk,
//!   dev, csum and each subvolume's file tree) to freshly allocated tree
//!   blocks, then the superblock (at 64 KiB, and at 64 MiB when the image
//!   is large enough), filling the next slot of the four backup roots.
//!   Old tree blocks keep their old contents; they are simply no longer in
//!   the extent tree. Tree blocks are allocated next fit through the chunk
//!   (wrapping round, never touching the blocks of the generation before),
//!   or first fit after [`BtrfsImage::reuse_freed_metadata`].
//! - File data is written when the file is added. Data is allocated next fit
//!   too, or first fit after [`BtrfsImage::reuse_freed_data`]. Deleting a
//!   file frees its extents at once (unless a snapshot still holds them) but
//!   leaves the bytes; the csum items go with the extent.
//! - Files: inline, regular, fragmented (extents placed apart), compressed
//!   with zlib (real deflate), zstd (valid frames of raw and RLE blocks) or
//!   LZO (the btrfs segment layout around LZO1X streams with real matches).
//! - Subvolumes and snapshots, with root refs and backrefs. A snapshot is a
//!   full copy of the source tree in new blocks whose file extents point at
//!   the same data (the extent tree counts both references).
//! - The extent tree holds block groups, data extents with inline
//!   `EXTENT_DATA_REF`s (in the kernel's hash order) and skinny metadata
//!   items for every current tree block. The csum tree holds one checksum
//!   per sector of live data.
//!
//! Not written: free space tree or cache, UUID tree, data relocation tree,
//! log tree, xattrs, hard links, holes, `SHARED_*` backrefs, dev stats.
//!
//! Layout. The first MiB of each device is left alone. Stripes are placed
//! one after another from 1 MiB: system (2 MiB logical), then metadata (a
//! quarter of the image, at most 64 MiB of disk), then data (the rest).
//! Logical addresses never equal physical ones: system starts at
//! [`SYS_LOGICAL`], metadata at [`META_LOGICAL`], data at [`DATA_LOGICAL`].
//! As in the kernel, a chunk may cover the 64 MiB superblock mirror; the
//! 64 KiB stripe element holding it is simply never allocated.
//! With `num_devices > 1` only device 1 is in the image; the data chunk's
//! stripes go round the devices (stripe `i` on device `i % n + 1`, except
//! DUP), so a reader sees stripes it cannot read. System and metadata stay
//! on device 1.
//!
//! Compressed regular extents: `num_bytes` and `ram_bytes` are the
//! uncompressed length rounded up to the sector size (as the kernel does);
//! the stream itself holds exactly the file's bytes, so it may decompress to
//! less than `ram_bytes`. Inline extents: `ram_bytes` is the exact length.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use sha2::Digest;

/// The top-level subvolume's tree id.
pub const FS_TREE: u64 = 5;
/// The root directory inode of every subvolume.
pub const ROOT_DIR: u64 = 256;
/// The default clock (Unix seconds).
pub const T0: i64 = 1_700_000_000;

/// Logical start of the system chunk.
pub const SYS_LOGICAL: u64 = 0x4010_0000;
/// Logical start of the metadata chunk.
pub const META_LOGICAL: u64 = 0x4200_0000;
/// Logical start of the data chunk.
pub const DATA_LOGICAL: u64 = 0x8000_0000;

const SUPER_OFFSET: u64 = 0x1_0000;
const MIRROR_OFFSET: u64 = 64 << 20;
const SUPER_SIZE: usize = 4096;
const MAGIC: &[u8; 8] = b"_BHRfS_M";
const HEADER: usize = 101;
const ITEM: usize = 25;
const KEY_PTR: usize = 33;
const STRIPE_LEN: u64 = 64 << 10;
const MIB: u64 = 1 << 20;
const SYS_LEN: u64 = 2 * MIB;
const MAX_COMPRESSED: usize = 128 << 10;
const MAX_EXTENT: usize = 128 << 20;
const MAX_INLINE_AUTO: usize = 2048;
const FRAGMENT_GAP_SECTORS: u64 = 4;

// Tree ids and special object ids.
const ROOT_TREE: u64 = 1;
const EXTENT_TREE: u64 = 2;
const CHUNK_TREE: u64 = 3;
const DEV_TREE: u64 = 4;
const ROOT_TREE_DIR: u64 = 6;
const CSUM_TREE: u64 = 7;
const FIRST_FREE_OBJECTID: u64 = 256;
const DEV_ITEMS_OBJECTID: u64 = 1;
const FIRST_CHUNK_TREE_OBJECTID: u64 = 256;
const EXTENT_CSUM_OBJECTID: u64 = -10i64 as u64;

// Item types.
const INODE_ITEM: u8 = 1;
const INODE_REF: u8 = 12;
const DIR_ITEM: u8 = 84;
const DIR_INDEX: u8 = 96;
const EXTENT_DATA: u8 = 108;
const EXTENT_CSUM: u8 = 128;
const ROOT_ITEM: u8 = 132;
const ROOT_BACKREF: u8 = 144;
const ROOT_REF: u8 = 156;
const EXTENT_ITEM: u8 = 168;
const METADATA_ITEM: u8 = 169;
const TREE_BLOCK_REF: u8 = 176;
const EXTENT_DATA_REF: u8 = 178;
const BLOCK_GROUP_ITEM: u8 = 192;
const DEV_EXTENT: u8 = 204;
const DEV_ITEM: u8 = 216;
const CHUNK_ITEM: u8 = 228;

// Block group flags.
const BG_DATA: u64 = 1;
const BG_SYSTEM: u64 = 2;
const BG_METADATA: u64 = 4;

// Superblock incompat flags.
const INCOMPAT_MIXED_BACKREF: u64 = 0x1;
const INCOMPAT_COMPRESS_LZO: u64 = 0x8;
const INCOMPAT_COMPRESS_ZSTD: u64 = 0x10;
const INCOMPAT_BIG_METADATA: u64 = 0x20;
const INCOMPAT_EXTENDED_IREF: u64 = 0x40;
const INCOMPAT_SKINNY_METADATA: u64 = 0x100;

const HEADER_FLAG_WRITTEN: u64 = 1;
const MIXED_BACKREF_REV: u64 = 1;
const EXTENT_FLAG_DATA: u64 = 1;
const EXTENT_FLAG_TREE_BLOCK: u64 = 2;

const FT_REG_FILE: u8 = 1;
const FT_DIR: u8 = 2;
const MODE_FILE: u32 = 0o100_644;
const MODE_DIR: u32 = 0o40_755;

/// The file system's fsid (fixed, so images are deterministic).
pub const FSID: [u8; 16] = *b"Foundling-btrfs\x01";
const CHUNK_TREE_UUID: [u8; 16] = *b"Foundling-chunk\x02";

/// An on-disk key: (objectid, type, offset), sorted as unsigned numbers.
type Key = (u64, u8, u64);
/// A leaf item: key and data.
type Item = (Key, Vec<u8>);
/// A tree block of a commit: (logical, level, owner tree).
type Block = (u64, u8, u64);

/// Checksum algorithm (`csum_type` 0 to 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Csum {
    Crc32c,
    Xxhash64,
    Sha256,
    Blake2b,
}

impl Csum {
    fn code(self) -> u16 {
        match self {
            Csum::Crc32c => 0,
            Csum::Xxhash64 => 1,
            Csum::Sha256 => 2,
            Csum::Blake2b => 3,
        }
    }

    /// Bytes of checksum per sector or block.
    pub fn size(self) -> usize {
        match self {
            Csum::Crc32c => 4,
            Csum::Xxhash64 => 8,
            Csum::Sha256 | Csum::Blake2b => 32,
        }
    }

    /// The checksum of `data` as btrfs stores it (little-endian for the
    /// integer ones).
    pub fn compute(self, data: &[u8]) -> Vec<u8> {
        match self {
            Csum::Crc32c => crc32c(data).to_le_bytes().to_vec(),
            Csum::Xxhash64 => xxhash64(data).to_le_bytes().to_vec(),
            Csum::Sha256 => sha2::Sha256::digest(data).to_vec(),
            Csum::Blake2b => blake2::Blake2b256::digest(data).to_vec(),
        }
    }
}

/// Block group profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Single,
    Dup,
    Raid0,
    Raid1,
    Raid1c3,
    Raid1c4,
    Raid10,
    /// Two data stripes and a parity stripe per full stripe.
    Raid5,
    /// Two data stripes, P and Q per full stripe.
    Raid6,
}

impl Profile {
    fn bits(self) -> u64 {
        match self {
            Profile::Single => 0,
            Profile::Raid0 => 0x8,
            Profile::Raid1 => 0x10,
            Profile::Dup => 0x20,
            Profile::Raid10 => 0x40,
            Profile::Raid5 => 0x80,
            Profile::Raid6 => 0x100,
            Profile::Raid1c3 => 0x200,
            Profile::Raid1c4 => 0x400,
        }
    }

    fn num_stripes(self) -> usize {
        match self {
            Profile::Single => 1,
            Profile::Dup | Profile::Raid0 | Profile::Raid1 => 2,
            Profile::Raid1c3 | Profile::Raid5 => 3,
            Profile::Raid1c4 | Profile::Raid10 | Profile::Raid6 => 4,
        }
    }

    fn sub_stripes(self) -> u16 {
        if self == Profile::Raid10 { 2 } else { 1 }
    }

    /// How many stripes the chunk's bytes are spread over (each stripe is
    /// `length / data_stripes` long).
    fn data_stripes(self) -> u64 {
        match self {
            Profile::Raid0 | Profile::Raid10 | Profile::Raid5 | Profile::Raid6 => 2,
            _ => 1,
        }
    }
}

/// Compression of a file's extents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Zlib,
    Zstd,
    Lzo,
}

impl Compression {
    fn code(self) -> u8 {
        match self {
            Compression::None => 0,
            Compression::Zlib => 1,
            Compression::Lzo => 2,
            Compression::Zstd => 3,
        }
    }
}

/// How to format the image.
#[derive(Debug, Clone)]
pub struct Options {
    pub size: u64,
    pub nodesize: u32,
    pub sectorsize: u32,
    pub csum: Csum,
    pub data: Profile,
    pub metadata: Profile,
    pub label: String,
    pub num_devices: u64,
    /// With several devices: spread the system and metadata chunks over
    /// them too (else they stay on device 1).
    pub spread_metadata: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            size: 160 * MIB,
            nodesize: 16384,
            sectorsize: 4096,
            csum: Csum::Crc32c,
            data: Profile::Single,
            metadata: Profile::Dup,
            label: "LINUX".into(),
            num_devices: 1,
            spread_metadata: false,
        }
    }
}

/// A file to add: its bytes and how to store them.
#[derive(Debug, Clone)]
pub struct FileSpec<'a> {
    pub bytes: &'a [u8],
    pub compression: Compression,
    /// Split the data into this many extents placed apart.
    pub fragments: usize,
    /// `None`: inline when at most 2048 bytes (the kernel's `max_inline`),
    /// in one fragment, and it fits in a leaf.
    pub inline: Option<bool>,
}

impl<'a> FileSpec<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        FileSpec { bytes, compression: Compression::None, fragments: 1, inline: None }
    }
}

#[derive(Debug, Clone)]
struct Chunk {
    logical: u64,
    length: u64,
    /// Block group type and profile bits.
    flags: u64,
    profile: Profile,
    /// (devid, physical offset) of each stripe.
    stripes: Vec<(u64, u64)>,
    /// Logical ranges never allocated (they hold a superblock mirror).
    excluded: Vec<(u64, u64)>,
}

impl Chunk {
    fn place(
        cursors: &mut [u64],
        nd: u64,
        profile: Profile,
        length: u64,
        logical: u64,
        kind: u64,
        spread_meta: bool,
    ) -> Chunk {
        let mut c =
            Chunk { logical, length, flags: kind | profile.bits(), profile, stripes: Vec::new(), excluded: Vec::new() };
        let spread = (kind == BG_DATA || spread_meta) && profile != Profile::Dup;
        let len = c.stripe_phys_len();
        for i in 0..profile.num_stripes() as u64 {
            let devid = if spread { i % nd + 1 } else { 1 };
            c.stripes.push((devid, cursors[devid as usize]));
            cursors[devid as usize] += len;
        }
        c
    }

    fn stripe_phys_len(&self) -> u64 {
        self.length / self.profile.data_stripes()
    }

    fn end(&self) -> u64 {
        self.logical + self.length
    }

    /// The copies (devid, physical) of `logical`, in mirror order, and how
    /// many bytes from there on are contiguous in every copy.
    fn map(&self, logical: u64) -> (Vec<(u64, u64)>, u64) {
        let o = logical - self.logical;
        let n = self.stripes.len() as u64;
        match self.profile {
            Profile::Raid0 => {
                let sn = o / STRIPE_LEN;
                let s = self.stripes[(sn % n) as usize];
                (vec![(s.0, s.1 + sn / n * STRIPE_LEN + o % STRIPE_LEN)], STRIPE_LEN - o % STRIPE_LEN)
            }
            Profile::Raid10 => {
                let factor = n / 2;
                let sn = o / STRIPE_LEN;
                let idx = (sn % factor * 2) as usize;
                let at = sn / factor * STRIPE_LEN + o % STRIPE_LEN;
                let v = self.stripes[idx..idx + 2].iter().map(|s| (s.0, s.1 + at)).collect();
                (v, STRIPE_LEN - o % STRIPE_LEN)
            }
            Profile::Raid5 | Profile::Raid6 => {
                // Data elements fill each full stripe in turn; the full
                // stripe's first element sits one stripe further on than
                // the last one's, parity after the data.
                let (piece, full) = self.parity_place(o / STRIPE_LEN);
                let s = self.stripes[(full + piece) % self.stripes.len()];
                (vec![(s.0, s.1 + full as u64 * STRIPE_LEN + o % STRIPE_LEN)], STRIPE_LEN - o % STRIPE_LEN)
            }
            _ => (self.stripes.iter().map(|s| (s.0, s.1 + o)).collect(), self.length - o),
        }
    }

    /// Data element `e` of a RAID5/6 chunk: (its place among the data
    /// elements of its full stripe, which full stripe).
    fn parity_place(&self, e: u64) -> (usize, usize) {
        let data = self.profile.data_stripes();
        ((e % data) as usize, (e / data) as usize)
    }

    /// The logical stripe element holding physical `phys` of stripe `i`
    /// (for RAID5/6: the whole full stripe, parity included).
    fn unmap(&self, i: usize, phys: u64) -> (u64, u64) {
        let p = phys - self.stripes[i].1;
        let n = self.stripes.len() as u64;
        if matches!(self.profile, Profile::Raid5 | Profile::Raid6) {
            let width = self.profile.data_stripes() * STRIPE_LEN;
            let start = self.logical + p / STRIPE_LEN * width;
            return (start, (start + width).min(self.end()));
        }
        let o = match self.profile {
            Profile::Raid0 => (p / STRIPE_LEN * n + i as u64) * STRIPE_LEN,
            Profile::Raid10 => (p / STRIPE_LEN * (n / 2) + i as u64 / 2) * STRIPE_LEN,
            _ => p / STRIPE_LEN * STRIPE_LEN,
        };
        (self.logical + o, (self.logical + o + STRIPE_LEN).min(self.end()))
    }

    fn chunk_item(&self, opts: &Options) -> Vec<u8> {
        let mut b = Vec::with_capacity(48 + 32 * self.stripes.len());
        b.extend(self.length.to_le_bytes());
        b.extend(EXTENT_TREE.to_le_bytes());
        b.extend(STRIPE_LEN.to_le_bytes());
        b.extend(self.flags.to_le_bytes());
        b.extend((STRIPE_LEN as u32).to_le_bytes());
        b.extend((STRIPE_LEN as u32).to_le_bytes());
        b.extend(opts.sectorsize.to_le_bytes());
        b.extend((self.stripes.len() as u16).to_le_bytes());
        b.extend(self.profile.sub_stripes().to_le_bytes());
        for &(devid, off) in &self.stripes {
            b.extend(devid.to_le_bytes());
            b.extend(off.to_le_bytes());
            b.extend(dev_uuid(devid));
        }
        b
    }
}

#[derive(Debug, Clone)]
struct FileExtent {
    offset: u64,
    generation: u64,
    comp: u8,
    /// Inline data (possibly compressed); `None` for a regular extent.
    inline: Option<Vec<u8>>,
    ram_bytes: u64,
    disk_bytenr: u64,
    disk_num_bytes: u64,
    num_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Inode number, is a directory.
    Inode(u64, bool),
    Subvol(u64),
}

#[derive(Debug, Clone)]
struct Dentry {
    name: String,
    target: Target,
    transid: u64,
}

#[derive(Debug, Clone)]
struct Inode {
    dir: bool,
    parent: u64,
    name: String,
    index: u64,
    generation: u64,
    transid: u64,
    size: u64,
    nbytes: u64,
    otime: i64,
    mtime: i64,
    extents: Vec<FileExtent>,
    entries: BTreeMap<u64, Dentry>,
    next_index: u64,
}

impl Inode {
    fn new(dir: bool, parent: u64, name: &str, index: u64, transid: u64, now: i64) -> Inode {
        Inode {
            dir,
            parent,
            name: name.into(),
            index,
            generation: transid,
            transid,
            size: 0,
            nbytes: 0,
            otime: now,
            mtime: now,
            extents: Vec::new(),
            entries: BTreeMap::new(),
            next_index: 2,
        }
    }
}

/// Where a subvolume is linked: parent tree, directory, dir index, name.
#[derive(Debug, Clone)]
struct Link {
    tree: u64,
    dir: u64,
    index: u64,
    name: String,
}

#[derive(Debug, Clone)]
struct Subvol {
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    uuid: [u8; 16],
    parent_uuid: [u8; 16],
    /// ROOT_ITEM key offset: 0, or the transaction a snapshot was taken in.
    key_offset: u64,
    otransid: u64,
    ctransid: u64,
    last_snapshot: u64,
    otime: i64,
    ctime: i64,
    link: Option<Link>,
}

#[derive(Debug, Clone)]
struct DataExtent {
    len: u64,
    generation: u64,
    /// (root, inode, file offset) -> count.
    refs: BTreeMap<(u64, u64, u64), u32>,
    csums: Vec<u8>,
}

/// Where a tree landed in a commit.
#[derive(Debug, Clone, Copy, Default)]
struct RootInfo {
    bytenr: u64,
    level: u8,
    blocks: u64,
}

/// The trees of one commit, for the superblock and its backup slot.
#[derive(Debug, Clone, Copy, Default)]
struct Roots {
    generation: u64,
    root: RootInfo,
    chunk: RootInfo,
    extent: RootInfo,
    fs: RootInfo,
    dev: RootInfo,
    csum: RootInfo,
    bytes_used: u64,
}

/// A tree laid out into nodes, before addresses are known.
struct Plan {
    leaves: Vec<Vec<Item>>,
    /// `inner[0]` holds the children (indexes into `leaves`) of each
    /// level-1 node, `inner[k]` indexes into `inner[k - 1]`.
    inner: Vec<Vec<Vec<usize>>>,
}

impl Plan {
    fn new(items: Vec<Item>, nodesize: usize) -> Plan {
        let room = nodesize - HEADER;
        let mut leaves: Vec<Vec<Item>> = vec![Vec::new()];
        let mut used = 0;
        for it in items {
            let need = ITEM + it.1.len();
            assert!(need <= room, "item {:?} of {} bytes doesn't fit in a leaf", it.0, it.1.len());
            if used + need > room {
                leaves.push(Vec::new());
                used = 0;
            }
            used += need;
            leaves.last_mut().unwrap().push(it);
        }
        let per = room / KEY_PTR;
        let mut inner: Vec<Vec<Vec<usize>>> = Vec::new();
        let mut count = leaves.len();
        while count > 1 {
            let level: Vec<Vec<usize>> = (0..count).collect::<Vec<_>>().chunks(per).map(<[usize]>::to_vec).collect();
            count = level.len();
            inner.push(level);
        }
        Plan { leaves, inner }
    }

    fn shape(&self) -> Vec<usize> {
        std::iter::once(self.leaves.len()).chain(self.inner.iter().map(Vec::len)).collect()
    }
}

/// A Btrfs file system image being built.
#[derive(Clone)]
pub struct BtrfsImage {
    opts: Options,
    image: Vec<u8>,
    /// Devices 2, 3, … (empty until first written).
    others: Vec<Vec<u8>>,
    generation: u64,
    clock: i64,
    sys: Chunk,
    meta: Chunk,
    data: Chunk,
    subvols: BTreeMap<u64, Subvol>,
    next_subvol: u64,
    extents: BTreeMap<u64, DataExtent>,
    data_cursor: u64,
    data_first_fit: bool,
    meta_cursor: u64,
    sys_cursor: u64,
    meta_first_fit: bool,
    /// Tree blocks of the last commit.
    cur_blocks: Vec<Block>,
    backups: [Option<Roots>; 4],
    records: HashMap<(u64, u64), Vec<(u64, u64)>>,
    incompat_extra: u64,
    dirty: bool,
    committed_view: OnceCell<Vec<u8>>,
}

impl std::fmt::Debug for BtrfsImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BtrfsImage")
            .field("size", &self.image.len())
            .field("generation", &self.generation)
            .field("subvolumes", &self.subvols.keys().collect::<Vec<_>>())
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

impl BtrfsImage {
    /// Write an empty file system and commit generation 1.
    pub fn format(opts: Options) -> Self {
        assert!(opts.nodesize.is_power_of_two() && (4096..=65536).contains(&opts.nodesize), "bad nodesize");
        assert!(opts.sectorsize.is_power_of_two() && opts.sectorsize >= 4096 && opts.sectorsize <= opts.nodesize);
        assert!(opts.num_devices >= 1);
        let nd = opts.num_devices;
        let mut cursors: Vec<u64> = vec![MIB; nd as usize + 1];
        let meta_factor = opts.metadata.num_stripes() as u64 / opts.metadata.data_stripes();
        let budget = (opts.size / 4).clamp(8 * MIB, 64 * MIB);
        let meta_len = (budget / meta_factor / (2 * MIB) * (2 * MIB)).max(2 * MIB);
        let sm = opts.spread_metadata;
        let sys = Chunk::place(&mut cursors, nd, opts.metadata, SYS_LEN, SYS_LOGICAL, BG_SYSTEM, sm);
        let meta = Chunk::place(&mut cursors, nd, opts.metadata, meta_len, META_LOGICAL, BG_METADATA, sm);
        let here =
            (0..opts.data.num_stripes() as u64).filter(|i| opts.data == Profile::Dup || i % nd + 1 == 1).count() as u64;
        let avail = opts.size.saturating_sub(cursors[1]);
        let stripe = avail / here / MIB * MIB;
        assert!(stripe >= MIB, "image of {} bytes too small for these profiles", opts.size);
        let data =
            Chunk::place(&mut cursors, nd, opts.data, stripe * opts.data.data_stripes(), DATA_LOGICAL, BG_DATA, false);
        assert!(cursors.iter().all(|&c| c <= opts.size));

        let mut root = Subvol {
            inodes: BTreeMap::new(),
            next_ino: FIRST_FREE_OBJECTID + 1,
            uuid: tree_uuid(FS_TREE),
            parent_uuid: [0; 16],
            key_offset: 0,
            otransid: 0,
            ctransid: 1,
            last_snapshot: 0,
            otime: T0,
            ctime: T0,
            link: None,
        };
        root.inodes.insert(ROOT_DIR, Inode::new(true, ROOT_DIR, "..", 0, 1, T0));
        let mut img = BtrfsImage {
            image: vec![0; opts.size as usize],
            others: vec![Vec::new(); opts.num_devices as usize - 1],
            generation: 0,
            clock: T0,
            sys,
            meta,
            data,
            subvols: BTreeMap::from([(FS_TREE, root)]),
            next_subvol: FIRST_FREE_OBJECTID,
            extents: BTreeMap::new(),
            data_cursor: DATA_LOGICAL,
            data_first_fit: false,
            meta_cursor: 0,
            sys_cursor: 0,
            meta_first_fit: false,
            cur_blocks: Vec::new(),
            backups: [None; 4],
            records: HashMap::new(),
            incompat_extra: 0,
            dirty: true,
            committed_view: OnceCell::new(),
            opts,
        };
        let mirrors: Vec<u64> = img.superblock_offsets().into_iter().filter(|&m| m != SUPER_OFFSET).collect();
        for c in [&mut img.sys, &mut img.meta, &mut img.data] {
            let len = c.stripe_phys_len();
            let hits: Vec<(u64, u64)> = c
                .stripes
                .iter()
                .enumerate()
                .flat_map(|(i, &(_, start))| {
                    mirrors.iter().filter(move |&&m| start <= m && m < start + len).map(move |&m| (i, m))
                })
                .map(|(i, m)| c.unmap(i, m))
                .collect();
            c.excluded.extend(hits);
        }
        img.commit();
        img
    }

    /// Time stamped on inodes created or changed from now on.
    pub fn set_clock(&mut self, secs: i64) {
        self.clock = secs;
    }

    /// The last committed generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// From now on, data goes first fit into freed space, so a deleted
    /// file's blocks get overwritten.
    pub fn reuse_freed_data(&mut self) {
        self.data_first_fit = true;
    }

    /// From now on, tree blocks go first fit into freed space, so old
    /// generations' tree blocks get overwritten.
    pub fn reuse_freed_metadata(&mut self) {
        self.meta_first_fit = true;
    }

    fn transid(&self) -> u64 {
        self.generation + 1
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.committed_view = OnceCell::new();
    }

    fn sv(&mut self, tree: u64) -> &mut Subvol {
        self.subvols.get_mut(&tree).unwrap_or_else(|| panic!("no subvolume {tree}"))
    }

    /// Add an entry to directory `dir` of `tree`; returns its dir index.
    fn link(&mut self, tree: u64, dir: u64, name: &str, target: Target) -> u64 {
        assert!(!name.is_empty() && name.len() <= 255 && !name.contains('/'), "bad name {name:?}");
        let (t, now) = (self.transid(), self.clock);
        let sv = self.sv(tree);
        sv.ctransid = t;
        let d = sv.inodes.get_mut(&dir).unwrap_or_else(|| panic!("no directory {dir} in tree {tree}"));
        assert!(d.dir, "inode {dir} is not a directory");
        assert!(!d.entries.values().any(|e| e.name == name), "{name:?} already exists");
        let index = d.next_index;
        d.next_index += 1;
        d.entries.insert(index, Dentry { name: name.into(), target, transid: t });
        d.size += 2 * name.len() as u64;
        d.transid = t;
        d.mtime = now;
        index
    }

    /// Remove dir index `index` from `dir` of `tree`, if both still exist.
    fn unlink(&mut self, tree: u64, dir: u64, index: u64) {
        let (t, now) = (self.transid(), self.clock);
        let Some(sv) = self.subvols.get_mut(&tree) else { return };
        sv.ctransid = t;
        let Some(d) = sv.inodes.get_mut(&dir) else { return };
        if let Some(e) = d.entries.remove(&index) {
            d.size -= 2 * e.name.len() as u64;
            d.transid = t;
            d.mtime = now;
        }
    }

    fn new_inode(&mut self, tree: u64, parent: u64, name: &str, dir: bool) -> u64 {
        let ino = self.sv(tree).next_ino;
        let index = self.link(tree, parent, name, Target::Inode(ino, dir));
        let (t, now) = (self.transid(), self.clock);
        let sv = self.sv(tree);
        sv.next_ino += 1;
        sv.inodes.insert(ino, Inode::new(dir, parent, name, index, t, now));
        ino
    }

    /// Make a folder; returns its inode number.
    pub fn mkdir(&mut self, tree: u64, parent: u64, name: &str) -> u64 {
        self.touch();
        self.new_inode(tree, parent, name, true)
    }

    /// Add an uncompressed file (inline when small); returns its inode number.
    pub fn add_file(&mut self, tree: u64, parent: u64, name: &str, bytes: &[u8]) -> u64 {
        self.add_file_with(tree, parent, name, FileSpec::new(bytes))
    }

    /// Add a file stored as `spec` says; returns its inode number.
    pub fn add_file_with(&mut self, tree: u64, parent: u64, name: &str, spec: FileSpec<'_>) -> u64 {
        self.touch();
        let ino = self.new_inode(tree, parent, name, false);
        let t = self.transid();
        let ss = u64::from(self.opts.sectorsize);
        let bytes = spec.bytes;
        let comp = spec.compression;
        match comp {
            Compression::Lzo => self.incompat_extra |= INCOMPAT_COMPRESS_LZO,
            Compression::Zstd => self.incompat_extra |= INCOMPAT_COMPRESS_ZSTD,
            _ => {}
        }
        let max_inline = self.opts.nodesize as usize - HEADER - ITEM - 21;
        let sector = self.opts.sectorsize as usize;
        let packed = |b: &[u8]| compress(comp, b, sector);
        let inline = !bytes.is_empty()
            && spec.inline.unwrap_or_else(|| {
                bytes.len() <= MAX_INLINE_AUTO
                    && bytes.len() < sector
                    && spec.fragments <= 1
                    && packed(bytes).len() <= max_inline
            });
        let mut extents = Vec::new();
        let mut runs = Vec::new();
        if inline {
            let stored = packed(bytes);
            assert!(stored.len() <= max_inline, "{} bytes don't fit inline", stored.len());
            extents.push(FileExtent {
                offset: 0,
                generation: t,
                comp: comp.code(),
                inline: Some(stored),
                ram_bytes: bytes.len() as u64,
                disk_bytenr: 0,
                disk_num_bytes: 0,
                num_bytes: 0,
            });
        } else if !bytes.is_empty() {
            let sectors = (bytes.len() as u64).div_ceil(ss);
            let n = (spec.fragments as u64).clamp(1, sectors);
            let piece = |k: u64| ((sectors * k / n * ss) as usize).min(bytes.len());
            let step = if comp == Compression::None { MAX_EXTENT } else { MAX_COMPRESSED };
            let mut prev_end: Option<u64> = None;
            for k in 0..n {
                let (lo, hi) = (piece(k), piece(k + 1));
                for start in (lo..hi).step_by(step) {
                    let part = &bytes[start..(start + step).min(hi)];
                    let mut disk = packed(part);
                    let disk_len = (disk.len() as u64).div_ceil(ss) * ss;
                    // A new fragment starts a little way past the last one.
                    let from = prev_end.filter(|_| start == lo).map(|e| e + FRAGMENT_GAP_SECTORS * ss);
                    let at = self.alloc_data(disk_len, from);
                    prev_end = Some(at + disk_len);
                    disk.resize(disk_len as usize, 0);
                    self.write_logical(at, &disk);
                    let csums: Vec<u8> = disk.chunks(sector).flat_map(|s| self.opts.csum.compute(s)).collect();
                    let refs = BTreeMap::from([((tree, ino, start as u64), 1)]);
                    self.extents.insert(at, DataExtent { len: disk_len, generation: t, refs, csums });
                    runs.extend(self.first_copy_runs(at, disk_len));
                    let num_bytes = (part.len() as u64).div_ceil(ss) * ss;
                    extents.push(FileExtent {
                        offset: start as u64,
                        generation: t,
                        comp: comp.code(),
                        inline: None,
                        ram_bytes: num_bytes,
                        disk_bytenr: at,
                        disk_num_bytes: disk_len,
                        num_bytes,
                    });
                }
            }
        }
        let nbytes = extents.iter().map(|e| if e.inline.is_some() { e.ram_bytes } else { e.num_bytes }).sum();
        let node = self.sv(tree).inodes.get_mut(&ino).unwrap();
        node.size = bytes.len() as u64;
        node.nbytes = nbytes;
        node.extents = extents;
        self.records.insert((tree, ino), merge_runs(runs));
        ino
    }

    /// Unlink an inode like the kernel (folders recursively). Deleting the
    /// root folder of a subvolume other than [`FS_TREE`] deletes the
    /// subvolume (its root item, refs and tree go at the next commit).
    pub fn delete(&mut self, tree: u64, ino: u64) {
        self.touch();
        if ino == ROOT_DIR {
            assert!(tree != FS_TREE, "can't delete the top-level subvolume");
            self.delete_subvol(tree);
            return;
        }
        let node = self.sv(tree).inodes.get(&ino).unwrap_or_else(|| panic!("no inode {ino} in tree {tree}"));
        let (parent, index) = (node.parent, node.index);
        self.unlink(tree, parent, index);
        self.remove_inode(tree, ino);
    }

    fn remove_inode(&mut self, tree: u64, ino: u64) {
        let node = self.sv(tree).inodes.remove(&ino).unwrap();
        for d in node.entries.values() {
            match d.target {
                Target::Inode(child, _) => self.remove_inode(tree, child),
                Target::Subvol(id) => {
                    let linked_here = self
                        .subvols
                        .get(&id)
                        .and_then(|s| s.link.as_ref())
                        .is_some_and(|l| l.tree == tree && l.dir == ino);
                    if linked_here {
                        self.delete_subvol(id);
                    }
                }
            }
        }
        for e in &node.extents {
            if e.inline.is_none() {
                self.drop_ref(e.disk_bytenr, (tree, ino, e.offset));
            }
        }
    }

    fn delete_subvol(&mut self, id: u64) {
        let Some(sv) = self.subvols.get(&id) else { return };
        if let Some(l) = sv.link.clone() {
            self.unlink(l.tree, l.dir, l.index);
        }
        let sv = self.subvols.remove(&id).unwrap();
        for (&ino, node) in &sv.inodes {
            for e in &node.extents {
                if e.inline.is_none() {
                    self.drop_ref(e.disk_bytenr, (id, ino, e.offset));
                }
            }
        }
        let nested: Vec<u64> = self
            .subvols
            .iter()
            .filter(|(_, s)| s.link.as_ref().is_some_and(|l| l.tree == id))
            .map(|(&k, _)| k)
            .collect();
        for n in nested {
            self.delete_subvol(n);
        }
    }

    fn drop_ref(&mut self, bytenr: u64, r: (u64, u64, u64)) {
        let Some(x) = self.extents.get_mut(&bytenr) else { return };
        if let Some(c) = x.refs.get_mut(&r) {
            *c -= 1;
            if *c == 0 {
                x.refs.remove(&r);
            }
        }
        if x.refs.is_empty() {
            self.extents.remove(&bytenr);
        }
    }

    /// Create an empty subvolume in `parent_dir` of `parent_tree`; returns
    /// its tree id.
    pub fn create_subvolume(&mut self, parent_tree: u64, parent_dir: u64, name: &str) -> u64 {
        self.touch();
        let (t, now) = (self.transid(), self.clock);
        let id = self.next_subvol;
        let index = self.link(parent_tree, parent_dir, name, Target::Subvol(id));
        self.next_subvol += 1;
        let mut sv = Subvol {
            inodes: BTreeMap::new(),
            next_ino: FIRST_FREE_OBJECTID + 1,
            uuid: tree_uuid(id),
            parent_uuid: [0; 16],
            key_offset: 0,
            otransid: t,
            ctransid: t,
            last_snapshot: 0,
            otime: now,
            ctime: now,
            link: Some(Link { tree: parent_tree, dir: parent_dir, index, name: name.into() }),
        };
        sv.inodes.insert(ROOT_DIR, Inode::new(true, ROOT_DIR, "..", 0, t, now));
        self.subvols.insert(id, sv);
        id
    }

    /// Snapshot `src_tree` into `parent_dir` of `parent_tree`; returns the
    /// snapshot's tree id. The snapshot doesn't contain its own entry.
    pub fn snapshot(&mut self, src_tree: u64, parent_tree: u64, parent_dir: u64, name: &str) -> u64 {
        self.touch();
        let (t, now) = (self.transid(), self.clock);
        let id = self.next_subvol;
        let src = self.subvols.get(&src_tree).unwrap_or_else(|| panic!("no subvolume {src_tree}")).clone();
        for (&ino, node) in &src.inodes {
            for e in &node.extents {
                if e.inline.is_none() {
                    let x = self.extents.get_mut(&e.disk_bytenr).unwrap();
                    *x.refs.entry((id, ino, e.offset)).or_default() += 1;
                }
            }
            if let Some(r) = self.records.get(&(src_tree, ino)).cloned() {
                self.records.insert((id, ino), r);
            }
        }
        self.sv(src_tree).last_snapshot = t;
        let index = self.link(parent_tree, parent_dir, name, Target::Subvol(id));
        self.next_subvol += 1;
        let sv = Subvol {
            inodes: src.inodes,
            next_ino: src.next_ino,
            uuid: tree_uuid(id),
            parent_uuid: src.uuid,
            key_offset: t,
            otransid: t,
            ctransid: src.ctransid,
            last_snapshot: 0,
            otime: now,
            ctime: now,
            link: Some(Link { tree: parent_tree, dir: parent_dir, index, name: name.into() }),
        };
        self.subvols.insert(id, sv);
        id
    }

    /// (physical offset, length) of each regular extent's on-disk bytes
    /// (sector-rounded; the compressed bytes for compressed extents), first
    /// copy on this device, in file order. Remembered for deleted files.
    /// An extent crossing RAID0/RAID10 stripe elements shows as several
    /// runs; pieces on other devices are left out.
    pub fn file_extents(&self, tree: u64, ino: u64) -> Vec<(u64, u64)> {
        self.records.get(&(tree, ino)).cloned().unwrap_or_default()
    }

    /// Physical (offset, length) of every copy on this device of every tree
    /// block of the current generation.
    pub fn tree_block_ranges(&self) -> Vec<(u64, u64)> {
        let ns = u64::from(self.opts.nodesize);
        let mut v = Vec::new();
        for &(addr, _, _) in &self.cur_blocks {
            let (copies, _) = self.chunk_of(addr).map(addr);
            v.extend(copies.into_iter().filter(|c| c.0 == 1).map(|c| (c.1, ns)));
        }
        v.sort_unstable();
        v
    }

    /// Where superblock copies are written.
    pub fn superblock_offsets(&self) -> Vec<u64> {
        let mut v = vec![SUPER_OFFSET];
        if MIRROR_OFFSET + SUPER_SIZE as u64 <= self.opts.size {
            v.push(MIRROR_OFFSET);
        }
        v
    }

    /// Overwrite raw bytes (commits pending changes first).
    pub fn poke(&mut self, offset: u64, bytes: &[u8]) {
        if self.dirty {
            self.commit();
        }
        self.committed_view = OnceCell::new();
        let o = offset as usize;
        self.image[o..o + bytes.len()].copy_from_slice(bytes);
    }

    /// The image, with pending changes committed (in a copy: `generation`
    /// doesn't move, and a later `commit` writes the same bytes).
    pub fn bytes(&self) -> &[u8] {
        if !self.dirty {
            return &self.image;
        }
        self.committed_view.get_or_init(|| {
            let mut c = self.clone();
            c.commit();
            c.image
        })
    }

    /// Device `devid`'s bytes, for writing.
    fn device_mut(&mut self, devid: u64) -> &mut Vec<u8> {
        if devid == 1 {
            return &mut self.image;
        }
        let size = self.opts.size as usize;
        let d = &mut self.others[devid as usize - 2];
        if d.is_empty() {
            d.resize(size, 0);
        }
        d
    }

    /// Every device of the file system (device 1 first), with pending
    /// changes committed and RAID5/6 parity written.
    pub fn into_devices(mut self) -> Vec<Vec<u8>> {
        if self.dirty {
            self.commit();
        }
        for c in [self.sys.clone(), self.meta.clone(), self.data.clone()] {
            if matches!(c.profile, Profile::Raid5 | Profile::Raid6) {
                self.write_parity(&c);
            }
        }
        let size = self.opts.size as usize;
        let mut out = vec![std::mem::take(&mut self.image)];
        for mut d in std::mem::take(&mut self.others) {
            d.resize(size, 0);
            out.push(d);
        }
        out
    }

    /// P (XOR of the data elements) and, for RAID6, Q (each data element
    /// times 2^k, k its place) of every full stripe of `c`.
    fn write_parity(&mut self, c: &Chunk) {
        let n = c.stripes.len();
        let data = c.profile.data_stripes() as usize;
        let el = STRIPE_LEN as usize;
        let rows = (c.stripe_phys_len() / STRIPE_LEN) as usize;
        let sbs = self.superblock_offsets();
        for full in 0..rows {
            let at = |k: usize| {
                let s = c.stripes[(full + k) % n];
                (s.0, s.1 as usize + full * el)
            };
            let mut p = vec![0u8; el];
            let mut q = vec![0u8; el];
            for k in 0..data {
                let (dev, off) = at(k);
                let src = self.device_mut(dev)[off..off + el].to_vec();
                let g = (0..k).fold(1u8, |x, _| gmul2(x));
                for (i, &b) in src.iter().enumerate() {
                    p[i] ^= b;
                    q[i] ^= gmul(b, g);
                }
            }
            let put = |k: usize, v: &[u8], me: &mut Self| {
                let (dev, off) = at(k);
                // Never over a superblock copy (the kernel keeps data out
                // of those full stripes; their parity isn't needed).
                if sbs.iter().any(|&s| (s as usize) < off + el && off < s as usize + SUPER_SIZE) {
                    return;
                }
                me.device_mut(dev)[off..off + el].copy_from_slice(v);
            };
            put(data, &p, self);
            if c.profile == Profile::Raid6 {
                put(data + 1, &q, self);
            }
        }
    }

    /// The image, with pending changes committed.
    pub fn into_bytes(mut self) -> Vec<u8> {
        if self.dirty {
            self.commit();
        }
        self.image
    }

    fn chunk_of(&self, logical: u64) -> &Chunk {
        [&self.sys, &self.meta, &self.data]
            .into_iter()
            .find(|c| c.logical <= logical && logical < c.end())
            .unwrap_or_else(|| panic!("logical {logical:#x} is in no chunk"))
    }

    /// Write `bytes` at `logical`, to every copy on this device.
    fn write_logical(&mut self, logical: u64, bytes: &[u8]) {
        let mut done = 0;
        while done < bytes.len() {
            let at = logical + done as u64;
            let (copies, run) = self.chunk_of(at).map(at);
            let n = (run as usize).min(bytes.len() - done);
            for (devid, phys) in copies {
                let p = phys as usize;
                self.device_mut(devid)[p..p + n].copy_from_slice(&bytes[done..done + n]);
            }
            done += n;
        }
    }

    /// Physical runs of the first copy on this device of a logical range.
    fn first_copy_runs(&self, logical: u64, len: u64) -> Vec<(u64, u64)> {
        let mut v = Vec::new();
        let mut done = 0;
        while done < len {
            let (copies, run) = self.chunk_of(logical + done).map(logical + done);
            let n = run.min(len - done);
            if let Some(&(_, p)) = copies.iter().find(|c| c.0 == 1) {
                v.push((p, n));
            }
            done += n;
        }
        merge_runs(v)
    }

    /// Find `len` free bytes in the data chunk, searching from `from` (or
    /// the next-fit cursor, or the start in first-fit mode).
    fn alloc_data(&mut self, len: u64, from: Option<u64>) -> u64 {
        let ss = u64::from(self.opts.sectorsize);
        let (lo, hi) = (self.data.logical, self.data.end());
        let start = from.unwrap_or(if self.data_first_fit { lo } else { self.data_cursor }).clamp(lo, hi);
        let mut c = start.div_ceil(ss) * ss;
        let mut wrapped = false;
        loop {
            if c + len > hi {
                assert!(!wrapped, "data chunk full ({len} bytes wanted)");
                wrapped = true;
                c = lo;
            }
            assert!(!(wrapped && c >= start), "data chunk full ({len} bytes wanted)");
            if let Some(&(_, e)) = self.data.excluded.iter().find(|&&(s, e)| s < c + len && c < e) {
                c = e.div_ceil(ss) * ss;
                continue;
            }
            if let Some((&s, x)) = self.extents.range(..c + len).next_back()
                && s + x.len > c
            {
                c = s + x.len;
                continue;
            }
            self.data_cursor = c + len;
            return c;
        }
    }

    /// Allocate a tree block not in `taken`.
    fn alloc_block(&mut self, system: bool, taken: &mut HashSet<u64>) -> u64 {
        let ns = u64::from(self.opts.nodesize);
        let chunk = if system { &self.sys } else { &self.meta };
        let slots = chunk.length / ns;
        let cursor = if system { self.sys_cursor } else { self.meta_cursor };
        let first = if self.meta_first_fit { 0 } else { cursor };
        for k in 0..slots {
            let slot = (first + k) % slots;
            let addr = chunk.logical + slot * ns;
            if taken.contains(&addr) || chunk.excluded.iter().any(|&(s, e)| s < addr + ns && addr < e) {
                continue;
            }
            taken.insert(addr);
            if system {
                self.sys_cursor = slot + 1;
            } else {
                self.meta_cursor = slot + 1;
            }
            return addr;
        }
        panic!("{} chunk full", if system { "system" } else { "metadata" });
    }

    /// Addresses for each node of a plan with this shape, leaves first.
    fn alloc_plan(&mut self, shape: &[usize], system: bool, taken: &mut HashSet<u64>) -> Vec<Vec<u64>> {
        shape.iter().map(|&n| (0..n).map(|_| self.alloc_block(system, taken)).collect()).collect()
    }

    /// Serialize and write a planned tree; returns where its root is and
    /// records its blocks.
    fn write_plan(
        &mut self,
        plan: &Plan,
        addrs: &[Vec<u64>],
        owner: u64,
        generation: u64,
        blocks: &mut Vec<Block>,
    ) -> RootInfo {
        let ns = self.opts.nodesize as usize;
        let mut first_keys: Vec<Key> = Vec::new();
        for (i, leaf) in plan.leaves.iter().enumerate() {
            let mut b = vec![0u8; ns];
            let mut end = ns - HEADER;
            for (k, (key, data)) in leaf.iter().enumerate() {
                end -= data.len();
                let at = HEADER + k * ITEM;
                put_key(&mut b[at..], *key);
                b[at + 17..at + 21].copy_from_slice(&(end as u32).to_le_bytes());
                b[at + 21..at + 25].copy_from_slice(&(data.len() as u32).to_le_bytes());
                b[HEADER + end..HEADER + end + data.len()].copy_from_slice(data);
            }
            self.finish_block(&mut b, addrs[0][i], owner, generation, leaf.len() as u32, 0);
            self.write_logical(addrs[0][i], &b);
            blocks.push((addrs[0][i], 0, owner));
            first_keys.push(leaf.first().map_or((0, 0, 0), |it| it.0));
        }
        for (l, level) in plan.inner.iter().enumerate() {
            let lv = l as u8 + 1;
            let mut keys = Vec::new();
            for (i, kids) in level.iter().enumerate() {
                let mut b = vec![0u8; ns];
                for (k, &child) in kids.iter().enumerate() {
                    let at = HEADER + k * KEY_PTR;
                    put_key(&mut b[at..], first_keys[child]);
                    b[at + 17..at + 25].copy_from_slice(&addrs[l][child].to_le_bytes());
                    b[at + 25..at + 33].copy_from_slice(&generation.to_le_bytes());
                }
                self.finish_block(&mut b, addrs[l + 1][i], owner, generation, kids.len() as u32, lv);
                self.write_logical(addrs[l + 1][i], &b);
                blocks.push((addrs[l + 1][i], lv, owner));
                keys.push(first_keys[kids[0]]);
            }
            first_keys = keys;
        }
        let top = addrs.last().unwrap()[0];
        RootInfo {
            bytenr: top,
            level: plan.inner.len() as u8,
            blocks: addrs.iter().map(Vec::len).sum::<usize>() as u64,
        }
    }

    fn finish_block(&self, b: &mut [u8], bytenr: u64, owner: u64, generation: u64, nritems: u32, level: u8) {
        b[0x20..0x30].copy_from_slice(&FSID);
        b[0x30..0x38].copy_from_slice(&bytenr.to_le_bytes());
        b[0x38..0x40].copy_from_slice(&(HEADER_FLAG_WRITTEN | MIXED_BACKREF_REV << 56).to_le_bytes());
        b[0x40..0x50].copy_from_slice(&CHUNK_TREE_UUID);
        b[0x50..0x58].copy_from_slice(&generation.to_le_bytes());
        b[0x58..0x60].copy_from_slice(&owner.to_le_bytes());
        b[0x60..0x64].copy_from_slice(&nritems.to_le_bytes());
        b[0x64] = level;
        let c = self.opts.csum.compute(&b[0x20..]);
        b[..c.len()].copy_from_slice(&c);
    }

    fn fs_items(&self, sv: &Subvol) -> Vec<Item> {
        let mut m: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        for (&ino, n) in &sv.inodes {
            m.insert((ino, INODE_ITEM, 0), inode_item(n));
            let mut r = n.index.to_le_bytes().to_vec();
            r.extend((n.name.len() as u16).to_le_bytes());
            r.extend(n.name.as_bytes());
            m.insert((ino, INODE_REF, n.parent), r);
            for (&index, d) in &n.entries {
                let (loc, ft) = match d.target {
                    Target::Inode(c, dir) => ((c, INODE_ITEM, 0), if dir { FT_DIR } else { FT_REG_FILE }),
                    Target::Subvol(id) => ((id, ROOT_ITEM, u64::MAX), FT_DIR),
                };
                let di = dir_item(loc, d.transid, ft, &d.name);
                // Names with the same hash share one DIR_ITEM.
                m.entry((ino, DIR_ITEM, u64::from(name_hash(d.name.as_bytes())))).or_default().extend(&di);
                m.insert((ino, DIR_INDEX, index), di);
            }
            for e in &n.extents {
                let mut b = Vec::with_capacity(53);
                b.extend(e.generation.to_le_bytes());
                b.extend(e.ram_bytes.to_le_bytes());
                b.extend([e.comp, 0, 0, 0]);
                match &e.inline {
                    Some(data) => {
                        b.push(0);
                        b.extend(data);
                    }
                    None => {
                        b.push(1);
                        for v in [e.disk_bytenr, e.disk_num_bytes, 0, e.num_bytes] {
                            b.extend(v.to_le_bytes());
                        }
                    }
                }
                m.insert((ino, EXTENT_DATA, e.offset), b);
            }
        }
        m.into_iter().collect()
    }

    fn csum_items(&self) -> Vec<Item> {
        let ss = u64::from(self.opts.sectorsize);
        let cs = self.opts.csum.size();
        let per = (((self.opts.nodesize as usize - HEADER) / 2 - ITEM) / cs).max(1);
        let mut v = Vec::new();
        for (&at, x) in &self.extents {
            for (i, c) in x.csums.chunks(per * cs).enumerate() {
                v.push(((EXTENT_CSUM_OBJECTID, EXTENT_CSUM, at + (i * per) as u64 * ss), c.to_vec()));
            }
        }
        v
    }

    fn chunk_items(&self) -> Vec<Item> {
        let mut v = Vec::new();
        for devid in 1..=self.opts.num_devices {
            v.push(((DEV_ITEMS_OBJECTID, DEV_ITEM, devid), self.dev_item(devid)));
        }
        for c in [&self.sys, &self.meta, &self.data] {
            v.push(((FIRST_CHUNK_TREE_OBJECTID, CHUNK_ITEM, c.logical), c.chunk_item(&self.opts)));
        }
        v.sort_by_key(|it| it.0);
        v
    }

    fn dev_items(&self) -> Vec<Item> {
        let mut v = Vec::new();
        for c in [&self.sys, &self.meta, &self.data] {
            for &(devid, off) in &c.stripes {
                let mut b = Vec::with_capacity(48);
                for x in [CHUNK_TREE, FIRST_CHUNK_TREE_OBJECTID, c.logical, c.stripe_phys_len()] {
                    b.extend(x.to_le_bytes());
                }
                b.extend(CHUNK_TREE_UUID);
                v.push(((devid, DEV_EXTENT, off), b));
            }
        }
        v.sort_by_key(|it| it.0);
        v
    }

    fn dev_item(&self, devid: u64) -> Vec<u8> {
        let used: u64 = [&self.sys, &self.meta, &self.data]
            .iter()
            .map(|c| c.stripes.iter().filter(|s| s.0 == devid).count() as u64 * c.stripe_phys_len())
            .sum();
        let mut b = Vec::with_capacity(98);
        b.extend(devid.to_le_bytes());
        b.extend(self.opts.size.to_le_bytes());
        b.extend(used.to_le_bytes());
        for _ in 0..3 {
            b.extend(self.opts.sectorsize.to_le_bytes()); // io_align, io_width, sector_size
        }
        b.extend([0u8; 8 + 8 + 8 + 4 + 1 + 1]); // type, generation, start_offset, dev_group, seek, bandwidth
        b.extend(dev_uuid(devid));
        b.extend(FSID);
        b
    }

    fn extent_items(&self, generation: u64, blocks: &[Block]) -> Vec<Item> {
        let ns = u64::from(self.opts.nodesize);
        let mut v = Vec::new();
        let sys_used = blocks.iter().filter(|b| b.2 == CHUNK_TREE).count() as u64 * ns;
        let meta_used = blocks.len() as u64 * ns - sys_used;
        let data_used: u64 = self.extents.values().map(|x| x.len).sum();
        for (c, used) in [(&self.sys, sys_used), (&self.meta, meta_used), (&self.data, data_used)] {
            let mut b = used.to_le_bytes().to_vec();
            b.extend(FIRST_CHUNK_TREE_OBJECTID.to_le_bytes());
            b.extend(c.flags.to_le_bytes());
            v.push(((c.logical, BLOCK_GROUP_ITEM, c.length), b));
        }
        for (&at, x) in &self.extents {
            let total: u64 = x.refs.values().map(|&c| u64::from(c)).sum();
            let mut b = total.to_le_bytes().to_vec();
            b.extend(x.generation.to_le_bytes());
            b.extend(EXTENT_FLAG_DATA.to_le_bytes());
            let mut refs: Vec<_> = x.refs.iter().collect();
            refs.sort_by_key(|(r, _)| std::cmp::Reverse(extent_data_ref_hash(r.0, r.1, r.2)));
            for (&(root, ino, off), &count) in refs {
                b.push(EXTENT_DATA_REF);
                b.extend(root.to_le_bytes());
                b.extend(ino.to_le_bytes());
                b.extend(off.to_le_bytes());
                b.extend(count.to_le_bytes());
            }
            v.push(((at, EXTENT_ITEM, x.len), b));
        }
        for &(addr, level, owner) in blocks {
            let mut b = 1u64.to_le_bytes().to_vec();
            b.extend(generation.to_le_bytes());
            b.extend(EXTENT_FLAG_TREE_BLOCK.to_le_bytes());
            b.push(TREE_BLOCK_REF);
            b.extend(owner.to_le_bytes());
            v.push(((addr, METADATA_ITEM, u64::from(level)), b));
        }
        v.sort_by_key(|it| it.0);
        v
    }

    fn root_items(&self, generation: u64, infos: &BTreeMap<u64, RootInfo>) -> Vec<Item> {
        let ns = self.opts.nodesize;
        let mut m: BTreeMap<Key, Vec<u8>> = BTreeMap::new();
        for id in [EXTENT_TREE, DEV_TREE, CSUM_TREE] {
            m.insert((id, ROOT_ITEM, 0), root_item(generation, infos[&id], ns, None));
        }
        m.insert((ROOT_TREE_DIR, INODE_ITEM, 0), inode_item(&Inode::new(true, ROOT_TREE_DIR, "..", 0, 1, T0)));
        let mut r = 0u64.to_le_bytes().to_vec();
        r.extend(2u16.to_le_bytes());
        r.extend(b"..");
        m.insert((ROOT_TREE_DIR, INODE_REF, ROOT_TREE_DIR), r);
        m.insert(
            (ROOT_TREE_DIR, DIR_ITEM, u64::from(name_hash(b"default"))),
            dir_item((FS_TREE, ROOT_ITEM, u64::MAX), 1, FT_DIR, "default"),
        );
        for (&id, sv) in &self.subvols {
            m.insert((id, ROOT_ITEM, sv.key_offset), root_item(generation, infos[&id], ns, Some(sv)));
            if let Some(l) = &sv.link {
                let mut b = l.dir.to_le_bytes().to_vec();
                b.extend(l.index.to_le_bytes());
                b.extend((l.name.len() as u16).to_le_bytes());
                b.extend(l.name.as_bytes());
                m.insert((l.tree, ROOT_REF, id), b.clone());
                m.insert((id, ROOT_BACKREF, l.tree), b);
            }
        }
        m.into_iter().collect()
    }

    /// End a transaction: write every tree to new blocks, then the
    /// superblocks.
    pub fn commit(&mut self) {
        let generation = self.generation + 1;
        let ns = self.opts.nodesize as usize;
        // The last generation's blocks stay untouched until this one is on disk.
        let mut taken: HashSet<u64> = self.cur_blocks.iter().map(|b| b.0).collect();
        let mut blocks = Vec::new();
        let mut infos: BTreeMap<u64, RootInfo> = BTreeMap::new();

        let ids: Vec<u64> = self.subvols.keys().copied().collect();
        for id in ids {
            let plan = Plan::new(self.fs_items(&self.subvols[&id]), ns);
            let addrs = self.alloc_plan(&plan.shape(), false, &mut taken);
            infos.insert(id, self.write_plan(&plan, &addrs, id, generation, &mut blocks));
        }
        for (id, items) in [(CSUM_TREE, self.csum_items()), (DEV_TREE, self.dev_items())] {
            let plan = Plan::new(items, ns);
            let addrs = self.alloc_plan(&plan.shape(), false, &mut taken);
            infos.insert(id, self.write_plan(&plan, &addrs, id, generation, &mut blocks));
        }
        let plan = Plan::new(self.chunk_items(), ns);
        let addrs = self.alloc_plan(&plan.shape(), true, &mut taken);
        let chunk = self.write_plan(&plan, &addrs, CHUNK_TREE, generation, &mut blocks);

        // The root tree's shape doesn't depend on the addresses it holds.
        infos.insert(EXTENT_TREE, RootInfo::default());
        let root_shape = Plan::new(self.root_items(generation, &infos), ns).shape();
        let root_addrs = self.alloc_plan(&root_shape, false, &mut taken);
        for (l, level) in root_addrs.iter().enumerate() {
            blocks.extend(level.iter().map(|&a| (a, l as u8, ROOT_TREE)));
        }

        // The extent tree lists its own blocks: find a fixed point.
        let saved = (taken.clone(), self.meta_cursor);
        let mut shape = vec![1];
        let mut tries = 0;
        let (plan, addrs) = loop {
            let addrs = self.alloc_plan(&shape, false, &mut taken);
            let mut all = blocks.clone();
            for (l, level) in addrs.iter().enumerate() {
                all.extend(level.iter().map(|&a| (a, l as u8, EXTENT_TREE)));
            }
            let plan = Plan::new(self.extent_items(generation, &all), ns);
            if plan.shape() == shape {
                break (plan, addrs);
            }
            tries += 1;
            assert!(tries < 50, "extent tree layout doesn't settle");
            shape = plan.shape();
            (taken, self.meta_cursor) = saved.clone();
        };
        let mut extent_blocks = Vec::new();
        infos.insert(EXTENT_TREE, self.write_plan(&plan, &addrs, EXTENT_TREE, generation, &mut extent_blocks));
        let root_plan = Plan::new(self.root_items(generation, &infos), ns);
        assert_eq!(root_plan.shape(), root_shape);
        let root = self.write_plan(&root_plan, &root_addrs, ROOT_TREE, generation, &mut Vec::new());
        blocks.extend(extent_blocks);

        let data_used: u64 = self.extents.values().map(|x| x.len).sum();
        let roots = Roots {
            generation,
            root,
            chunk,
            extent: infos[&EXTENT_TREE],
            fs: infos[&FS_TREE],
            dev: infos[&DEV_TREE],
            csum: infos[&CSUM_TREE],
            bytes_used: data_used + blocks.len() as u64 * ns as u64,
        };
        self.backups[(generation % 4) as usize] = Some(roots);
        self.cur_blocks = blocks;
        self.generation = generation;
        for devid in 1..=self.opts.num_devices {
            if devid > 1 && self.others[devid as usize - 2].is_empty() {
                let _ = self.device_mut(devid);
            }
            for at in self.superblock_offsets() {
                let sb = self.superblock(at, &roots, devid);
                self.device_mut(devid)[at as usize..at as usize + SUPER_SIZE].copy_from_slice(&sb);
            }
        }
        self.dirty = false;
        self.committed_view = OnceCell::new();
    }

    fn superblock(&self, at: u64, r: &Roots, devid: u64) -> Vec<u8> {
        let o = &self.opts;
        let mut b = vec![0u8; SUPER_SIZE];
        let put = |b: &mut [u8], off: usize, v: &[u8]| b[off..off + v.len()].copy_from_slice(v);
        put(&mut b, 0x20, &FSID);
        put(&mut b, 0x30, &at.to_le_bytes());
        put(&mut b, 0x40, MAGIC);
        put(&mut b, 0x48, &r.generation.to_le_bytes());
        put(&mut b, 0x50, &r.root.bytenr.to_le_bytes());
        put(&mut b, 0x58, &r.chunk.bytenr.to_le_bytes());
        put(&mut b, 0x70, &(o.size * o.num_devices).to_le_bytes());
        put(&mut b, 0x78, &r.bytes_used.to_le_bytes());
        put(&mut b, 0x80, &ROOT_TREE_DIR.to_le_bytes());
        put(&mut b, 0x88, &o.num_devices.to_le_bytes());
        put(&mut b, 0x90, &o.sectorsize.to_le_bytes());
        put(&mut b, 0x94, &o.nodesize.to_le_bytes());
        put(&mut b, 0x98, &o.nodesize.to_le_bytes());
        put(&mut b, 0x9c, &o.sectorsize.to_le_bytes());
        let mut sys = vec![0u8; 17];
        put_key(&mut sys, (FIRST_CHUNK_TREE_OBJECTID, CHUNK_ITEM, self.sys.logical));
        sys.extend(self.sys.chunk_item(o));
        put(&mut b, 0xa0, &(sys.len() as u32).to_le_bytes());
        put(&mut b, 0xa4, &r.generation.to_le_bytes());
        let incompat = INCOMPAT_MIXED_BACKREF
            | INCOMPAT_BIG_METADATA
            | INCOMPAT_EXTENDED_IREF
            | INCOMPAT_SKINNY_METADATA
            | self.incompat_extra;
        put(&mut b, 0xbc, &incompat.to_le_bytes());
        put(&mut b, 0xc4, &o.csum.code().to_le_bytes());
        b[0xc6] = r.root.level;
        b[0xc7] = r.chunk.level;
        put(&mut b, 0xc9, &self.dev_item(devid));
        let label = o.label.as_bytes();
        put(&mut b, 0x12b, &label[..label.len().min(255)]);
        put(&mut b, 0x32b, &sys);
        for (i, slot) in self.backups.iter().enumerate() {
            let Some(k) = slot else { continue };
            let base = 0xb2b + i * 168;
            let trees = [k.root, k.chunk, k.extent, k.fs, k.dev, k.csum];
            for (j, t) in trees.iter().enumerate() {
                put(&mut b, base + j * 16, &t.bytenr.to_le_bytes());
                put(&mut b, base + j * 16 + 8, &k.generation.to_le_bytes());
                b[base + 152 + j] = t.level;
            }
            put(&mut b, base + 96, &(o.size * o.num_devices).to_le_bytes());
            put(&mut b, base + 104, &k.bytes_used.to_le_bytes());
            put(&mut b, base + 112, &o.num_devices.to_le_bytes());
        }
        let c = o.csum.compute(&b[0x20..]);
        b[..c.len()].copy_from_slice(&c);
        b
    }
}

fn put_key(b: &mut [u8], k: Key) {
    b[..8].copy_from_slice(&k.0.to_le_bytes());
    b[8] = k.1;
    b[9..17].copy_from_slice(&k.2.to_le_bytes());
}

fn merge_runs(runs: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = Vec::new();
    for (p, n) in runs {
        match v.last_mut() {
            Some(last) if last.0 + last.1 == p => last.1 += n,
            _ => v.push((p, n)),
        }
    }
    v
}

fn tree_uuid(id: u64) -> [u8; 16] {
    let mut u = *b"subvol-uuid-\0\0\0\0";
    u[12..].copy_from_slice(&(id as u32).to_be_bytes());
    u
}

fn dev_uuid(devid: u64) -> [u8; 16] {
    let mut u = *b"device-uuid-\0\0\0\0";
    u[12..].copy_from_slice(&(devid as u32).to_be_bytes());
    u
}

fn time(b: &mut Vec<u8>, secs: i64) {
    b.extend(secs.to_le_bytes());
    b.extend(0u32.to_le_bytes());
}

fn inode_item(n: &Inode) -> Vec<u8> {
    let mut b = Vec::with_capacity(160);
    for v in [n.generation, n.transid, n.size, n.nbytes, 0] {
        b.extend(v.to_le_bytes());
    }
    b.extend(1u32.to_le_bytes()); // nlink
    b.extend(0u32.to_le_bytes()); // uid
    b.extend(0u32.to_le_bytes()); // gid
    b.extend((if n.dir { MODE_DIR } else { MODE_FILE }).to_le_bytes());
    b.extend([0u8; 8 * 3]); // rdev, flags, sequence
    b.extend([0u8; 32]); // reserved
    for t in [n.mtime, n.mtime, n.mtime, n.otime] {
        time(&mut b, t); // atime, ctime, mtime, otime
    }
    b
}

fn dir_item(loc: Key, transid: u64, ft: u8, name: &str) -> Vec<u8> {
    let mut b = vec![0u8; 17];
    put_key(&mut b, loc);
    b.extend(transid.to_le_bytes());
    b.extend(0u16.to_le_bytes());
    b.extend((name.len() as u16).to_le_bytes());
    b.push(ft);
    b.extend(name.as_bytes());
    b
}

fn root_item(generation: u64, info: RootInfo, nodesize: u32, sv: Option<&Subvol>) -> Vec<u8> {
    let mut b = Vec::with_capacity(439);
    // The embedded inode, as mkfs writes it.
    for v in [1, 0, 3, u64::from(nodesize), 0] {
        b.extend(v.to_le_bytes());
    }
    b.extend(1u32.to_le_bytes());
    b.extend([0u8; 8]);
    b.extend(MODE_DIR.to_le_bytes());
    b.extend([0u8; 160 - 56]);
    let dirid = if sv.is_some() { ROOT_DIR } else { 0 };
    let last_snapshot = sv.map_or(0, |s| s.last_snapshot);
    for v in [generation, dirid, info.bytenr, 0, info.blocks * u64::from(nodesize), last_snapshot, 0] {
        b.extend(v.to_le_bytes()); // generation .. flags
    }
    b.extend(1u32.to_le_bytes()); // refs
    b.extend([0u8; 17 + 1]); // drop_progress, drop_level
    b.push(info.level);
    b.extend(generation.to_le_bytes()); // generation_v2
    b.extend(sv.map_or([0; 16], |s| s.uuid));
    b.extend(sv.map_or([0; 16], |s| s.parent_uuid));
    b.extend([0u8; 16]); // received_uuid
    b.extend(sv.map_or(0, |s| s.ctransid).to_le_bytes());
    b.extend(sv.map_or(0, |s| s.otransid).to_le_bytes());
    b.extend([0u8; 16]); // stransid, rtransid
    time(&mut b, sv.map_or(0, |s| s.ctime));
    time(&mut b, sv.map_or(0, |s| s.otime));
    b.extend([0u8; 24 + 64]); // stime, rtime, reserved
    debug_assert_eq!(b.len(), 439);
    b
}

// ---------------------------------------------------------------------------
// Checksums and hashes.

const CRC32C_TABLE: [u32; 256] = {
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
};

/// CRC-32C without the initial and final inversions (the kernel's
/// `crc32c(seed, ...)`).
pub fn crc32c_raw(seed: u32, data: &[u8]) -> u32 {
    data.iter().fold(seed, |c, &b| CRC32C_TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8))
}

/// Standard CRC-32C (Castagnoli).
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_raw(!0, data)
}

/// `btrfs_name_hash`: the DIR_ITEM key offset of a name.
pub fn name_hash(name: &[u8]) -> u32 {
    crc32c_raw(!1, name)
}

fn extent_data_ref_hash(root: u64, ino: u64, offset: u64) -> u64 {
    let high = crc32c_raw(!0, &root.to_le_bytes());
    let low = crc32c_raw(crc32c_raw(!0, &ino.to_le_bytes()), &offset.to_le_bytes());
    (u64::from(high) << 31) ^ u64::from(low)
}

/// xxHash64 with seed 0.
pub fn xxhash64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;
    let r64 = |b: &[u8]| u64::from_le_bytes(b[..8].try_into().unwrap());
    let round = |acc: u64, v: u64| acc.wrapping_add(v.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
    let mut p = data;
    let mut h: u64;
    if p.len() >= 32 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)];
        while p.len() >= 32 {
            for (i, x) in v.iter_mut().enumerate() {
                *x = round(*x, r64(&p[i * 8..]));
            }
            p = &p[32..];
        }
        h = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for x in v {
            h = (h ^ round(0, x)).wrapping_mul(P1).wrapping_add(P4);
        }
    } else {
        h = P5;
    }
    h = h.wrapping_add(data.len() as u64);
    while p.len() >= 8 {
        h = (h ^ round(0, r64(p))).rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        p = &p[8..];
    }
    if p.len() >= 4 {
        let k = u64::from(u32::from_le_bytes(p[..4].try_into().unwrap()));
        h = (h ^ k.wrapping_mul(P1)).rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        p = &p[4..];
    }
    for &b in p {
        h = (h ^ u64::from(b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}

// ---------------------------------------------------------------------------
// Compression.

fn compress(c: Compression, data: &[u8], sectorsize: usize) -> Vec<u8> {
    match c {
        Compression::None => data.to_vec(),
        Compression::Zlib => miniz_oxide::deflate::compress_to_vec_zlib(data, 6),
        Compression::Zstd => zstd_frame(data),
        Compression::Lzo => lzo_btrfs(data, sectorsize),
    }
}

/// A zstd frame of raw and RLE blocks (at most 128 KiB each) with a
/// four-byte content size, single segment, no checksum.
pub fn zstd_frame(data: &[u8]) -> Vec<u8> {
    let mut out = 0xFD2F_B528u32.to_le_bytes().to_vec();
    out.push(0xA0); // Frame_Content_Size flag 2 (four bytes), Single_Segment
    out.extend((data.len() as u32).to_le_bytes());
    if data.is_empty() {
        out.extend([1, 0, 0]);
        return out;
    }
    let n = data.len().div_ceil(MAX_COMPRESSED);
    for (i, block) in data.chunks(MAX_COMPRESSED).enumerate() {
        let last = u32::from(i + 1 == n);
        let rle = block.len() > 1 && block.iter().all(|&b| b == block[0]);
        let header = last | (u32::from(rle) << 1) | ((block.len() as u32) << 3);
        out.extend(&header.to_le_bytes()[..3]);
        if rle {
            out.push(block[0]);
        } else {
            out.extend(block);
        }
    }
    out
}

/// The btrfs LZO layout: total length, then a length-prefixed LZO1X
/// stream per sector of input ([`crate::compress::lzo1x`], with real
/// matches), segment headers never straddling a sector.
pub fn lzo_btrfs(data: &[u8], sectorsize: usize) -> Vec<u8> {
    let segs: Vec<Vec<u8>> = data.chunks(sectorsize).map(crate::compress::lzo1x).collect();
    lzo_btrfs_frame(&segs, sectorsize)
}

/// The btrfs LZO layout around ready-made LZO1X streams, one per sector
/// of data: a 4-byte total length, then each stream after its 4-byte
/// length; when fewer than 4 bytes are left in a sector, the rest of it
/// is zeros and the next length starts the next sector.
pub fn lzo_btrfs_frame(segments: &[Vec<u8>], sectorsize: usize) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    for s in segments {
        let left = sectorsize - out.len() % sectorsize;
        if left < 4 {
            out.resize(out.len() + left, 0);
        }
        out.extend((s.len() as u32).to_le_bytes());
        out.extend(s);
    }
    let total = out.len() as u32;
    out[..4].copy_from_slice(&total.to_le_bytes());
    out
}

/// GF(2⁸) multiply by 2 (polynomial 0x11d), as RAID6's Q uses.
fn gmul2(x: u8) -> u8 {
    (x << 1) ^ if x & 0x80 != 0 { 0x1d } else { 0 }
}

/// GF(2⁸) multiply, bit by bit.
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = gmul2(a);
        b >>= 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rd64(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
    }
    fn rd32(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }
    fn rd16(b: &[u8], o: usize) -> u16 {
        u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
    }

    type ChunkMap = (u64, u64, u64, Vec<(u64, u64)>);

    /// A small reader of its own: the chunk map from the superblock's
    /// system array and the chunk tree, then tree walks.
    struct Reader<'a> {
        img: &'a [u8],
        csum: Csum,
        nodesize: usize,
        /// (logical, length, type and profile bits, stripes (devid, phys)).
        chunks: Vec<ChunkMap>,
    }

    impl<'a> Reader<'a> {
        fn new(img: &'a [u8]) -> Self {
            let sb = &img[0x10000..0x11000];
            assert_eq!(&sb[0x40..0x48], MAGIC);
            let csum = [Csum::Crc32c, Csum::Xxhash64, Csum::Sha256, Csum::Blake2b][rd16(sb, 0xc4) as usize];
            let c = csum.compute(&sb[0x20..]);
            assert_eq!(&sb[..c.len()], &c[..], "superblock checksum");
            let mut r = Reader { img, csum, nodesize: rd32(sb, 0x94) as usize, chunks: Vec::new() };
            let n = rd32(sb, 0xa0) as usize;
            let arr = &sb[0x32b..0x32b + n];
            let mut o = 0;
            while o < n {
                let len = r.add_chunk(rd64(arr, o + 9), &arr[o + 17..]);
                o += 17 + len;
            }
            let mut items = Vec::new();
            r.walk(rd64(sb, 0x58), &mut items);
            for (k, d) in items {
                if k.1 == CHUNK_ITEM {
                    r.add_chunk(k.2, &d);
                }
            }
            r
        }

        fn add_chunk(&mut self, logical: u64, c: &[u8]) -> usize {
            let n = rd16(c, 44) as usize;
            let stripes = (0..n).map(|i| (rd64(c, 48 + 32 * i), rd64(c, 56 + 32 * i))).collect();
            if !self.chunks.iter().any(|x| x.0 == logical) {
                self.chunks.push((logical, rd64(c, 0), rd64(c, 24), stripes));
            }
            48 + 32 * n
        }

        /// The first copy on device 1 of `len` bytes at `logical` (within
        /// one stripe element for striped profiles).
        fn read(&self, logical: u64, len: usize) -> Vec<u8> {
            let (start, _, flags, stripes) =
                self.chunks.iter().find(|c| c.0 <= logical && logical < c.0 + c.1).expect("unmapped");
            let o = logical - start;
            let n = stripes.len() as u64;
            let sl = STRIPE_LEN;
            let cands: Vec<(u64, u64)> = if flags & 0x8 != 0 {
                let sn = o / sl;
                let s = stripes[(sn % n) as usize];
                vec![(s.0, s.1 + sn / n * sl + o % sl)]
            } else if flags & 0x40 != 0 {
                let f = n / 2;
                let sn = o / sl;
                let i = (sn % f * 2) as usize;
                stripes[i..i + 2].iter().map(|s| (s.0, s.1 + sn / f * sl + o % sl)).collect()
            } else {
                stripes.iter().map(|s| (s.0, s.1 + o)).collect()
            };
            let p = cands.iter().find(|c| c.0 == 1).expect("no copy on device 1").1 as usize;
            self.img[p..p + len].to_vec()
        }

        /// Collect the leaf items under `bytenr`, checking checksums, child
        /// keys and order; returns the node's level.
        fn walk(&self, bytenr: u64, out: &mut Vec<Item>) -> u8 {
            let b = self.read(bytenr, self.nodesize);
            let c = self.csum.compute(&b[0x20..]);
            assert_eq!(&b[..c.len()], &c[..], "tree block {bytenr:#x} checksum");
            assert_eq!(rd64(&b, 0x30), bytenr);
            assert_eq!(&b[0x20..0x30], &FSID);
            let n = rd32(&b, 0x60) as usize;
            let level = b[0x64];
            let key = |o: usize| (rd64(&b, o), b[o + 8], rd64(&b, o + 9));
            if level == 0 {
                for i in 0..n {
                    let o = HEADER + i * ITEM;
                    let (off, size) = (rd32(&b, o + 17) as usize, rd32(&b, o + 21) as usize);
                    out.push((key(o), b[HEADER + off..HEADER + off + size].to_vec()));
                }
            } else {
                for i in 0..n {
                    let o = HEADER + i * KEY_PTR;
                    let before = out.len();
                    assert_eq!(self.walk(rd64(&b, o + 17), out), level - 1);
                    assert_eq!(out[before].0, key(o));
                }
            }
            assert!(out.windows(2).all(|w| w[0].0 < w[1].0), "keys out of order");
            level
        }

        fn root_tree(&self) -> Vec<Item> {
            let mut v = Vec::new();
            self.walk(rd64(&self.img[0x10000..], 0x50), &mut v);
            v
        }

        fn tree(&self, id: u64) -> (u8, Vec<Item>) {
            let r = self.root_tree();
            let (_, ri) = r.iter().find(|(k, _)| k.0 == id && k.1 == ROOT_ITEM).expect("root item");
            let mut v = Vec::new();
            let level = self.walk(rd64(ri, 176), &mut v);
            assert_eq!(level, ri[238]);
            (level, v)
        }
    }

    #[test]
    fn known_hashes() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(xxhash64(b""), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxhash64(b"abc"), 0x44BC_2CF5_AD77_0999);
    }

    #[test]
    fn checksums_verify_for_every_type() {
        for csum in [Csum::Crc32c, Csum::Xxhash64, Csum::Sha256, Csum::Blake2b] {
            let mut img = BtrfsImage::format(Options { csum, size: 80 * MIB, ..Options::default() });
            let d = img.mkdir(FS_TREE, ROOT_DIR, "docs");
            img.add_file(FS_TREE, d, "a.txt", &[7u8; 50_000]);
            img.commit();
            assert_eq!(img.superblock_offsets(), vec![SUPER_OFFSET, MIRROR_OFFSET]);
            let bytes = img.bytes();
            for &at in &img.superblock_offsets() {
                let sb = &bytes[at as usize..at as usize + 4096];
                let c = csum.compute(&sb[0x20..]);
                assert_eq!(&sb[..c.len()], &c[..]);
                assert_eq!(rd64(sb, 0x30), at);
            }
            for (p, n) in img.tree_block_ranges() {
                let b = &bytes[p as usize..(p + n) as usize];
                let c = csum.compute(&b[0x20..]);
                assert_eq!(&b[..c.len()], &c[..]);
            }
            let r = Reader::new(bytes);
            // Data checksums in the csum tree match the data.
            let (_, items) = r.tree(CSUM_TREE);
            assert!(!items.is_empty());
            for (k, v) in items {
                for (i, c) in v.chunks(csum.size()).enumerate() {
                    let sector = r.read(k.2 + i as u64 * 4096, 4096);
                    assert_eq!(csum.compute(&sector), c);
                }
            }
        }
    }

    #[test]
    fn many_files_make_a_multi_level_tree() {
        let mut img = BtrfsImage::format(Options::default());
        for i in 0..400 {
            img.add_file(FS_TREE, ROOT_DIR, &format!("file-{i:04}.txt"), format!("hello {i}").as_bytes());
        }
        let bytes = img.into_bytes();
        let r = Reader::new(&bytes);
        let (level, items) = r.tree(FS_TREE);
        assert!(level >= 1);
        assert_eq!(items.iter().filter(|(k, _)| k.1 == INODE_ITEM).count(), 401);
        let (_, ext) = r.tree(EXTENT_TREE);
        assert!(ext.iter().filter(|(k, _)| k.1 == METADATA_ITEM).count() > 10);
    }

    #[test]
    fn file_bytes_in_every_profile() {
        let profiles = [
            Profile::Single,
            Profile::Dup,
            Profile::Raid0,
            Profile::Raid1,
            Profile::Raid1c3,
            Profile::Raid1c4,
            Profile::Raid10,
        ];
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + i / 4096) as u8).collect();
        for p in profiles {
            for nd in [1, 2] {
                let mut img =
                    BtrfsImage::format(Options { data: p, metadata: p, num_devices: nd, ..Options::default() });
                let ino = img.add_file_with(FS_TREE, ROOT_DIR, "f", FileSpec { fragments: 3, ..FileSpec::new(&data) });
                img.commit();
                let bytes = img.bytes();
                let got: Vec<u8> = img
                    .file_extents(FS_TREE, ino)
                    .iter()
                    .flat_map(|&(o, n)| bytes[o as usize..(o + n) as usize].to_vec())
                    .collect();
                if nd == 1 || p != Profile::Raid0 {
                    assert_eq!(&got[..data.len()], &data[..], "{p:?} on {nd} devices");
                }
                // The trees can be read on every profile.
                let r = Reader::new(bytes);
                let (_, items) = r.tree(FS_TREE);
                let exts = items.iter().filter(|(k, _)| k.0 == ino && k.1 == EXTENT_DATA).count();
                assert_eq!(exts, 3);
            }
        }
    }

    #[test]
    fn compressed_extents_decode() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut img = BtrfsImage::format(Options::default());
        let spec = |c| FileSpec { compression: c, ..FileSpec::new(&data) };
        let z = img.add_file_with(FS_TREE, ROOT_DIR, "z", spec(Compression::Zlib));
        let s = img.add_file_with(FS_TREE, ROOT_DIR, "s", spec(Compression::Zstd));
        let l = img.add_file_with(
            FS_TREE,
            ROOT_DIR,
            "l",
            FileSpec { compression: Compression::Lzo, ..FileSpec::new(b"tiny") },
        );
        let bytes = img.into_bytes();
        let r = Reader::new(&bytes);
        let (_, items) = r.tree(FS_TREE);
        let extents = |ino| -> Vec<&Vec<u8>> {
            items.iter().filter(|(k, _)| k.0 == ino && k.1 == EXTENT_DATA).map(|(_, v)| v).collect()
        };
        let mut out = Vec::new();
        for e in extents(z) {
            assert_eq!(e[16], 1);
            let raw = r.read(rd64(e, 21), rd64(e, 29) as usize);
            out.extend(miniz_oxide::inflate::decompress_to_vec_zlib(&raw).unwrap());
        }
        assert_eq!(out, data);
        // zstd: decode the raw and RLE blocks.
        let mut out = Vec::new();
        for e in extents(s) {
            assert_eq!(e[16], 3);
            let raw = r.read(rd64(e, 21), rd64(e, 29) as usize);
            assert_eq!(rd32(&raw, 0), 0xFD2F_B528);
            let mut o = 9;
            loop {
                let h = rd32(&raw, o) & 0xff_ffff;
                let size = (h >> 3) as usize;
                o += 3;
                if (h >> 1) & 3 == 1 {
                    out.extend(std::iter::repeat_n(raw[o], size));
                    o += 1;
                } else {
                    out.extend(&raw[o..o + size]);
                    o += size;
                }
                if h & 1 == 1 {
                    break;
                }
            }
        }
        assert_eq!(out, data);
        // LZO, inline.
        let e = extents(l)[0];
        assert_eq!((e[16], e[20], rd64(e, 8)), (2, 0, 4));
        assert_eq!(&e[21 + 8..21 + 8 + 5], &[21, b't', b'i', b'n', b'y']);
        assert_ne!(rd64(&bytes[0x10000..], 0xbc) & INCOMPAT_COMPRESS_LZO, 0);
    }

    #[test]
    fn delete_and_snapshot_keep_shared_data() {
        let mut img = BtrfsImage::format(Options::default());
        let a = img.add_file(FS_TREE, ROOT_DIR, "a", &[1u8; 20_000]);
        let b = img.add_file(FS_TREE, ROOT_DIR, "b", &[2u8; 20_000]);
        let sub = img.create_subvolume(FS_TREE, ROOT_DIR, "sub");
        img.add_file(sub, ROOT_DIR, "c", &[3u8; 9000]);
        img.commit();
        let snap = img.snapshot(FS_TREE, FS_TREE, ROOT_DIR, "snap");
        assert_eq!((sub, snap), (256, 257));
        img.delete(FS_TREE, a);
        img.commit();
        img.delete(FS_TREE, b);
        img.delete(snap, b);
        img.commit();
        img.reuse_freed_data();
        let n = img.add_file(FS_TREE, ROOT_DIR, "n", &[9u8; 20_000]);
        img.commit();
        // b's blocks were freed everywhere and reused; a's are held by the snapshot.
        assert_eq!(img.file_extents(FS_TREE, n), img.file_extents(FS_TREE, b));
        let bytes = img.bytes();
        let r = Reader::new(bytes);
        let (_, ext) = r.tree(EXTENT_TREE);
        assert_eq!(ext.iter().filter(|(k, _)| k.1 == EXTENT_ITEM).count(), 3); // a, c, n
        let roots = r.root_tree();
        assert!(roots.iter().any(|(k, _)| *k == (FS_TREE, ROOT_REF, 256)));
        assert!(roots.iter().any(|(k, _)| *k == (257, ROOT_ITEM, 3)));
        let (_, s) = r.tree(snap);
        assert!(s.iter().any(|(k, _)| k.0 == a && k.1 == INODE_ITEM));
        // The backup roots list the last four generations.
        let sb = &bytes[0x10000..];
        let mut gens: Vec<u64> = (0..4).map(|i| rd64(sb, 0xb2b + i * 168 + 8)).collect();
        gens.sort_unstable();
        assert_eq!(gens, vec![2, 3, 4, 5]);
        assert_eq!(img.generation(), 5);
    }

    #[test]
    fn many_commits_wrap_and_spare_the_mirror() {
        for p in [Profile::Single, Profile::Dup, Profile::Raid0, Profile::Raid1c4, Profile::Raid10] {
            let mut img = BtrfsImage::format(Options { size: 72 * MIB, data: p, metadata: p, ..Options::default() });
            let big: Vec<u8> = (0..1_500_000u32).map(|i| (i ^ (i >> 9)) as u8).collect();
            let mut files = Vec::new();
            for round in 0..120u32 {
                if round % 10 == 0 && round < 60 {
                    files.push(img.add_file(FS_TREE, ROOT_DIR, &format!("big{round}"), &big));
                }
                img.add_file(FS_TREE, ROOT_DIR, &format!("small{round}"), &round.to_le_bytes());
                if round == 80 {
                    img.reuse_freed_metadata();
                }
                img.commit();
            }
            let bytes = img.bytes();
            let sb = &bytes[MIRROR_OFFSET as usize..MIRROR_OFFSET as usize + 4096];
            assert_eq!(&sb[0x40..0x48], MAGIC, "{p:?}");
            assert_eq!(&sb[..4], &crc32c(&sb[0x20..]).to_le_bytes());
            let r = Reader::new(bytes);
            let (_, items) = r.tree(FS_TREE);
            assert_eq!(items.iter().filter(|(k, _)| k.1 == INODE_ITEM).count(), 1 + 120 + files.len());
            for &f in &files {
                let got: Vec<u8> = img
                    .file_extents(FS_TREE, f)
                    .iter()
                    .flat_map(|&(o, n)| bytes[o as usize..(o + n) as usize].to_vec())
                    .collect();
                assert_eq!(&got[..big.len()], &big[..], "{p:?}");
            }
            let (_, ext) = r.tree(EXTENT_TREE);
            let meta = ext.iter().filter(|(k, _)| k.1 == METADATA_ITEM).count();
            let copies = p.num_stripes() / p.data_stripes() as usize;
            assert_eq!(meta * copies, img.tree_block_ranges().len(), "{p:?}");
        }
    }
}
