//! An APFS container writer, from Apple's "Apple File System Reference"
//! (2020-06-22), independent of `foundling-apfs`.
//!
//! It writes what a Mac leaves behind, copy-on-write style:
//!
//! - Every [`ApfsImage::commit`] writes a new checkpoint: a checkpoint map
//!   and a container superblock in the descriptor area (a ring of 16
//!   blocks, so the last 8 checkpoints stay), the space manager and reaper
//!   in the data area, and a copy of the superblock in block 0.
//! - File-system trees, object maps and volume superblocks are written to
//!   new blocks each time. The old copies are freed in the space manager's
//!   bitmap but left as they were, so a deleted file's records survive in
//!   older checkpoints and in free space until the blocks are reused.
//!   The allocator moves forward (next fit) unless told to reuse freed
//!   blocks first ([`ApfsImage::reuse_freed_blocks`]).
//! - Snapshots keep their tree, their object-map entries and their data
//!   allocated, as APFS does.
//!
//! Files: contiguous, fragmented, sparse, cloned (shared blocks), hard
//! links (sibling links and maps), resource forks, and decmpfs compression
//! (zlib and LZVN, in the attribute or in the resource fork). Directory
//! entries use hashed keys (CRC-32C of the name, case-folded on
//! case-insensitive volumes; names are taken as already normalized, which
//! holds for the ASCII names tests use). Encrypted volumes get ciphertext
//! nodes, enough to be recognised as locked.
//!
//! Not written: the extent reference tree, free queues, Fusion, sealed
//! volumes, keybags.

use std::collections::{BTreeMap, HashMap, HashSet};

/// A B-tree entry: key and value bytes.
type Kv = (Vec<u8>, Vec<u8>);
/// File-system records by their sort order.
type Recs = BTreeMap<(u64, u64, Vec<u8>), Kv>;

/// What a root node's `btree_info_t` says: fixed sizes, longest key and
/// value, key count, node count.
type RootInfo = (Option<(usize, usize)>, (usize, usize), u64, u64);

/// Block size of every image.
pub const BLOCK: usize = 4096;
const BS: u64 = BLOCK as u64;

// Object types and flags.
const OBJ_PHYSICAL: u32 = 0x4000_0000;
const OBJ_EPHEMERAL: u32 = 0x8000_0000;
const T_NX_SUPERBLOCK: u32 = 0x01;
const T_BTREE: u32 = 0x02;
const T_BTREE_NODE: u32 = 0x03;
const T_SPACEMAN: u32 = 0x05;
const T_SPACEMAN_CIB: u32 = 0x07;
const T_OMAP: u32 = 0x0b;
const T_CHECKPOINT_MAP: u32 = 0x0c;
const T_FS: u32 = 0x0d;
const T_FSTREE: u32 = 0x0e;
const T_SNAPMETATREE: u32 = 0x10;
const T_NX_REAPER: u32 = 0x11;
const T_OMAP_SNAPSHOT: u32 = 0x13;

const BTNODE_ROOT: u16 = 1;
const BTNODE_LEAF: u16 = 2;
const BTNODE_FIXED_KV_SIZE: u16 = 4;
const BTREE_PHYSICAL: u32 = 0x10;

// File-system record types.
const J_SNAP_METADATA: u64 = 1;
const J_INODE: u64 = 3;
const J_XATTR: u64 = 4;
const J_SIBLING_LINK: u64 = 5;
const J_DSTREAM_ID: u64 = 6;
const J_FILE_EXTENT: u64 = 8;
const J_DIR_REC: u64 = 9;
const J_SNAP_NAME: u64 = 11;
const J_SIBLING_MAP: u64 = 12;
const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;

const ROOT_DIR_PARENT: u64 = 1;
const ROOT_DIR: u64 = 2;
const PRIV_DIR: u64 = 3;
const FIRST_INO: u64 = 16;

const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const DT_DIR: u16 = 4;
const DT_REG: u16 = 8;

const INODE_WAS_CLONED: u64 = 0x10;
const INODE_IS_SPARSE: u64 = 0x200;
const INODE_WAS_EVER_CLONED: u64 = 0x400;
const INODE_HAS_RSRC_FORK: u64 = 0x4000;
const INODE_HAS_UNCOMPRESSED_SIZE: u64 = 0x40000;
const UF_COMPRESSED: u32 = 0x20;

const OMAP_VAL_ENCRYPTED: u32 = 4;

const APFS_FS_UNENCRYPTED: u64 = 1;
const APFS_INCOMPAT_CASE_INSENSITIVE: u64 = 1;
const APFS_INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 8;
const NX_INCOMPAT_VERSION2: u64 = 2;

// Fixed layout.
const DESC_BASE: u64 = 1;
const DESC_BLOCKS: u64 = 16;
const DATA_BASE: u64 = DESC_BASE + DESC_BLOCKS;
const DATA_BLOCKS: u64 = 16;
const IP_BM: u64 = DATA_BASE + DATA_BLOCKS;
const IP_BASE: u64 = IP_BM + 1;
const IP_BLOCKS: u64 = 2;
const FIRST_FREE: u64 = IP_BASE + IP_BLOCKS;

const SPACEMAN_OID: u64 = 1024;
const REAPER_OID: u64 = 1025;
const FIRST_VIRTUAL_OID: u64 = 1026;

/// 2024-06-01 12:00:00 UTC in nanoseconds: the default time of everything.
pub const BASE_TIME_NS: u64 = 1_717_243_200_000_000_000;

/// Fletcher-64 as APFS stores it (see the reference, "Checksums").
pub fn fletcher64(block: &[u8]) -> u64 {
    const M: u64 = 0xFFFF_FFFF;
    let (mut s1, mut s2) = (0u64, 0u64);
    for w in block[8..].as_chunks::<4>().0 {
        s1 = (s1 + u64::from(u32::from_le_bytes(*w))) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - ((s1 + s2) % M);
    let c2 = M - ((s1 + c1) % M);
    (c2 << 32) | c1
}

/// CRC-32C (Castagnoli), reflected, without the final inversion.
fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
        }
    }
    crc
}

/// The 22-bit name hash of a hashed directory entry key.
pub fn name_hash(name: &str, case_insensitive: bool) -> u32 {
    let mut b = Vec::new();
    for c in name.chars() {
        let c = if case_insensitive { c.to_lowercase().next().unwrap_or(c) } else { c };
        b.extend((c as u32).to_le_bytes());
    }
    crc32c(0xFFFF_FFFF, &b) & 0x3F_FFFF
}

/// How a file's data is laid out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    Contiguous,
    /// In this many pieces, a free block between each.
    Fragmented(usize),
    /// These byte ranges (block-aligned) are holes: no blocks, read as zeros.
    Sparse(Vec<std::ops::Range<u64>>),
    /// Compressed by macOS (decmpfs).
    Compressed(Compression),
}

/// decmpfs types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Type 3: zlib in the attribute.
    ZlibInline,
    /// Type 4: zlib in the resource fork.
    ZlibResourceFork,
    /// Type 7: LZVN in the attribute.
    LzvnInline,
    /// Type 8: LZVN in the resource fork.
    LzvnResourceFork,
    /// Type 12: LZFSE in the resource fork (the bytes are a stand-in;
    /// readers can't decode LZFSE anyway).
    LzfseResourceFork,
}

/// Options for a new volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeOptions {
    pub case_insensitive: bool,
    /// FileVault: the tree is ciphertext.
    pub encrypted: bool,
    /// `apfs_role` (0 none, 1 System, 64 Data).
    pub role: u16,
}

impl Default for VolumeOptions {
    fn default() -> Self {
        Self { case_insensitive: true, encrypted: false, role: 0 }
    }
}

#[derive(Debug, Clone)]
struct Inode {
    parent: u64,
    private_id: u64,
    created: u64,
    modified: u64,
    internal_flags: u64,
    bsd_flags: u32,
    mode: u16,
    name: String,
    nlink: u32,
    /// Data stream: size and extents (logical, len, phys block; phys 0 = hole).
    size: u64,
    extents: Vec<(u64, u64, u64)>,
    xattrs: BTreeMap<String, Xattr>,
    /// Other links: (sibling id, parent, name).
    siblings: Vec<(u64, u64, String)>,
    uncompressed_size: u64,
}

#[derive(Debug, Clone)]
enum Xattr {
    Embedded(Vec<u8>),
    /// A data stream: its id, size and extents.
    Stream {
        id: u64,
        size: u64,
        extents: Vec<(u64, u64, u64)>,
    },
}

#[derive(Debug, Clone)]
struct Snapshot {
    xid: u64,
    name: String,
    sblock: u64,
    created: u64,
}

#[derive(Debug, Clone)]
struct Volume {
    oid: u64,
    name: String,
    opts: VolumeOptions,
    inodes: BTreeMap<u64, Inode>,
    /// (parent, name) → inode.
    drecs: BTreeMap<(u64, String), u64>,
    next_obj_id: u64,
    /// Virtual oids of the tree's nodes, by position (the root first).
    node_oids: Vec<u64>,
    /// (oid, xid) → (flags, paddr).
    omap: BTreeMap<(u64, u64), (u32, u64)>,
    snapshots: Vec<Snapshot>,
    /// Blocks of the current version: freed at the next commit.
    meta: Vec<u64>,
    /// Volume superblock of the last commit.
    sb_paddr: u64,
    root_oid: u64,
}

/// An APFS container being built.
#[derive(Debug, Clone)]
pub struct ApfsImage {
    data: Vec<u8>,
    blocks: u64,
    alloc: Vec<bool>,
    /// Data block reference counts (clones share blocks).
    refs: HashMap<u64, u32>,
    /// Blocks snapshots keep.
    held: HashSet<u64>,
    cursor: u64,
    first_fit: bool,
    xid: u64,
    next_oid: u64,
    vols: Vec<Volume>,
    nx_omap: BTreeMap<(u64, u64), (u32, u64)>,
    meta: Vec<u64>,
    desc_next: u64,
    data_next: u64,
    clock: u64,
    uuid: [u8; 16],
}

impl ApfsImage {
    /// An empty container of `size` bytes (a multiple of 4096).
    pub fn format(size: u64) -> Self {
        let blocks = size / BS;
        assert!(blocks > FIRST_FREE + 64 && blocks <= 32768, "1–128 MiB containers only");
        let mut alloc = vec![false; blocks as usize];
        for b in alloc.iter_mut().take(FIRST_FREE as usize) {
            *b = true;
        }
        let mut img = Self {
            data: vec![0u8; (blocks * BS) as usize],
            blocks,
            alloc,
            refs: HashMap::new(),
            held: HashSet::new(),
            cursor: FIRST_FREE,
            first_fit: false,
            xid: 1,
            next_oid: FIRST_VIRTUAL_OID,
            vols: Vec::new(),
            nx_omap: BTreeMap::new(),
            meta: Vec::new(),
            desc_next: 0,
            data_next: 0,
            clock: BASE_TIME_NS,
            uuid: *b"foundling-apfs!!",
        };
        img.commit();
        img
    }

    /// Add a volume; returns its index.
    pub fn add_volume(&mut self, name: &str, opts: VolumeOptions) -> usize {
        let oid = self.new_oid();
        let t = self.tick();
        let dir = |parent: u64, name: &str| Inode {
            parent,
            private_id: 0,
            created: t,
            modified: t,
            internal_flags: 0,
            bsd_flags: 0,
            mode: S_IFDIR | 0o755,
            name: name.into(),
            nlink: 0,
            size: 0,
            extents: Vec::new(),
            xattrs: BTreeMap::new(),
            siblings: Vec::new(),
            uncompressed_size: 0,
        };
        let mut inodes = BTreeMap::new();
        let mut root = dir(ROOT_DIR_PARENT, "root");
        root.private_id = ROOT_DIR;
        let mut private = dir(ROOT_DIR_PARENT, "private-dir");
        private.private_id = PRIV_DIR;
        inodes.insert(ROOT_DIR, root);
        inodes.insert(PRIV_DIR, private);
        self.vols.push(Volume {
            oid,
            name: name.into(),
            opts,
            inodes,
            drecs: BTreeMap::new(),
            next_obj_id: FIRST_INO,
            node_oids: Vec::new(),
            omap: BTreeMap::new(),
            snapshots: Vec::new(),
            meta: Vec::new(),
            sb_paddr: 0,
            root_oid: 0,
        });
        self.vols.len() - 1
    }

    pub fn root(&self) -> u64 {
        ROOT_DIR
    }

    /// From now on, allocate freed blocks first (as a busy disk would),
    /// so deleted data and old tree nodes get overwritten.
    pub fn reuse_freed_blocks(&mut self) {
        self.first_fit = true;
        self.cursor = FIRST_FREE;
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1_000_000_000;
        self.clock
    }

    fn new_oid(&mut self) -> u64 {
        self.next_oid += 1;
        self.next_oid - 1
    }

    fn alloc_block(&mut self) -> u64 {
        let n = self.blocks;
        for i in 0..n {
            let b = if self.first_fit { FIRST_FREE + i } else { self.cursor + i };
            let b = FIRST_FREE + (b - FIRST_FREE) % (n - FIRST_FREE);
            if !self.alloc[b as usize] {
                self.alloc[b as usize] = true;
                self.cursor = b + 1;
                return b;
            }
        }
        panic!("APFS image full");
    }

    /// `n` contiguous free blocks.
    fn alloc_run(&mut self, n: u64) -> u64 {
        let total = self.blocks;
        let start_at = if self.first_fit { FIRST_FREE } else { self.cursor };
        let mut tries = 0;
        let mut b = start_at;
        while tries < total {
            if b + n > total {
                b = FIRST_FREE;
            }
            if (b..b + n).all(|x| !self.alloc[x as usize]) {
                for x in b..b + n {
                    self.alloc[x as usize] = true;
                }
                self.cursor = b + n;
                return b;
            }
            b += 1;
            tries += 1;
        }
        panic!("no run of {n} free blocks");
    }

    fn free_block(&mut self, b: u64) {
        if !self.held.contains(&b) && self.refs.get(&b).copied().unwrap_or(0) == 0 {
            self.alloc[b as usize] = false;
        }
    }

    fn write_at(&mut self, block: u64, bytes: &[u8]) {
        let o = (block * BS) as usize;
        self.data[o..o + bytes.len()].copy_from_slice(bytes);
    }

    /// Write `bytes` to new data blocks; extents (logical, len, phys).
    fn write_data(&mut self, bytes: &[u8], layout: &Layout) -> Vec<(u64, u64, u64)> {
        let nblocks = (bytes.len() as u64).div_ceil(BS);
        let mut out = Vec::new();
        if nblocks == 0 {
            return out;
        }
        let pieces: Vec<(u64, u64)> = match layout {
            Layout::Fragmented(n) => {
                let n = (*n as u64).clamp(1, nblocks);
                let per = nblocks / n;
                (0..n).map(|i| (i * per, if i == n - 1 { nblocks - i * per } else { per })).collect()
            }
            Layout::Sparse(holes) => {
                let mut v = Vec::new();
                let mut b = 0;
                while b < nblocks {
                    let in_hole = |x: u64| holes.iter().any(|h| h.start <= x * BS && (x + 1) * BS <= h.end);
                    if in_hole(b) {
                        b += 1;
                        continue;
                    }
                    let s = b;
                    while b < nblocks && !in_hole(b) {
                        b += 1;
                    }
                    v.push((s, b - s));
                }
                v
            }
            _ => vec![(0, nblocks)],
        };
        let fragmented = matches!(layout, Layout::Fragmented(_));
        for (first, n) in pieces {
            let phys = self.alloc_run(n);
            if fragmented {
                // Leave a gap after each piece.
                self.cursor = phys + n + 1;
            }
            for i in 0..n {
                *self.refs.entry(phys + i).or_default() += 1;
                let lo = ((first + i) * BS) as usize;
                let hi = (lo + BLOCK).min(bytes.len());
                let mut blk = vec![0u8; BLOCK];
                blk[..hi - lo].copy_from_slice(&bytes[lo..hi]);
                self.write_at(phys + i, &blk);
            }
            out.push((first * BS, n * BS, phys));
        }
        out
    }

    fn vol(&mut self, v: usize) -> &mut Volume {
        &mut self.vols[v]
    }

    /// Make a folder in `parent`.
    pub fn mkdir(&mut self, v: usize, parent: u64, name: &str) -> u64 {
        let t = self.tick();
        let vol = self.vol(v);
        let id = vol.next_obj_id;
        vol.next_obj_id += 1;
        vol.inodes.insert(
            id,
            Inode {
                parent,
                private_id: id,
                created: t,
                modified: t,
                internal_flags: 0,
                bsd_flags: 0,
                mode: S_IFDIR | 0o755,
                name: name.into(),
                nlink: 1,
                size: 0,
                extents: Vec::new(),
                xattrs: BTreeMap::new(),
                siblings: Vec::new(),
                uncompressed_size: 0,
            },
        );
        vol.drecs.insert((parent, name.into()), id);
        id
    }

    /// Add a file holding `bytes` to `parent`.
    pub fn add_file(&mut self, v: usize, parent: u64, name: &str, bytes: &[u8], layout: Layout) -> u64 {
        let t = self.tick();
        let mut ino = Inode {
            parent,
            private_id: 0,
            created: t,
            modified: t,
            internal_flags: 0,
            bsd_flags: 0,
            mode: S_IFREG | 0o644,
            name: name.into(),
            nlink: 1,
            size: bytes.len() as u64,
            extents: Vec::new(),
            xattrs: BTreeMap::new(),
            siblings: Vec::new(),
            uncompressed_size: 0,
        };
        match &layout {
            Layout::Compressed(c) => {
                let (ctype, inline, payload) = compress(*c, bytes);
                let mut hdr = b"fpmc".to_vec();
                hdr.extend(ctype.to_le_bytes());
                hdr.extend((bytes.len() as u64).to_le_bytes());
                ino.size = 0;
                ino.bsd_flags |= UF_COMPRESSED;
                ino.internal_flags |= INODE_HAS_UNCOMPRESSED_SIZE;
                ino.uncompressed_size = bytes.len() as u64;
                if inline {
                    hdr.extend(&payload);
                    assert!(hdr.len() <= 3804, "too big to keep in the attribute");
                } else {
                    let exts = self.write_data(&payload, &Layout::Contiguous);
                    let id = self.vol(v).next_obj_id;
                    self.vol(v).next_obj_id += 1;
                    ino.xattrs.insert(
                        "com.apple.ResourceFork".into(),
                        Xattr::Stream { id, size: payload.len() as u64, extents: exts },
                    );
                    ino.internal_flags |= INODE_HAS_RSRC_FORK;
                }
                ino.xattrs.insert("com.apple.decmpfs".into(), Xattr::Embedded(hdr));
            }
            _ => {
                ino.extents = self.write_data(bytes, &layout);
                if let Layout::Sparse(_) = layout {
                    ino.internal_flags |= INODE_IS_SPARSE;
                }
            }
        }
        let vol = self.vol(v);
        let id = vol.next_obj_id;
        vol.next_obj_id += 1;
        ino.private_id = id;
        vol.inodes.insert(id, ino);
        vol.drecs.insert((parent, name.into()), id);
        id
    }

    /// Give `ino` a resource fork.
    pub fn set_resource_fork(&mut self, v: usize, ino: u64, bytes: &[u8]) {
        let exts = self.write_data(bytes, &Layout::Contiguous);
        let vol = self.vol(v);
        let id = vol.next_obj_id;
        vol.next_obj_id += 1;
        let i = vol.inodes.get_mut(&ino).expect("inode");
        i.xattrs.insert("com.apple.ResourceFork".into(), Xattr::Stream { id, size: bytes.len() as u64, extents: exts });
        i.internal_flags |= INODE_HAS_RSRC_FORK;
    }

    /// Give `ino` a small extended attribute.
    pub fn set_xattr(&mut self, v: usize, ino: u64, name: &str, bytes: &[u8]) {
        let i = self.vol(v).inodes.get_mut(&ino).expect("inode");
        i.xattrs.insert(name.into(), Xattr::Embedded(bytes.to_vec()));
    }

    /// Set a file's creation and modification times (ns since 1970 UTC).
    pub fn set_times(&mut self, v: usize, ino: u64, created: u64, modified: u64) {
        let i = self.vol(v).inodes.get_mut(&ino).expect("inode");
        i.created = created;
        i.modified = modified;
    }

    /// A clone of `src` (sharing its blocks) as `name` in `parent`.
    pub fn clone_file(&mut self, v: usize, src: u64, parent: u64, name: &str) -> u64 {
        let t = self.tick();
        let vol = self.vol(v);
        let mut ino = vol.inodes.get(&src).expect("inode").clone();
        let id = vol.next_obj_id;
        vol.next_obj_id += 1;
        ino.parent = parent;
        ino.name = name.into();
        ino.private_id = id;
        ino.created = t;
        ino.nlink = 1;
        ino.siblings.clear();
        ino.internal_flags |= INODE_WAS_CLONED | INODE_WAS_EVER_CLONED;
        let exts = ino.extents.clone();
        vol.inodes.get_mut(&src).expect("inode").internal_flags |= INODE_WAS_CLONED | INODE_WAS_EVER_CLONED;
        vol.inodes.insert(id, ino);
        vol.drecs.insert((parent, name.into()), id);
        for (_, len, phys) in exts {
            for b in phys..phys + len / BS {
                if phys != 0 {
                    *self.refs.entry(b).or_default() += 1;
                }
            }
        }
        id
    }

    /// Another name for file `ino`, in `parent`.
    pub fn hard_link(&mut self, v: usize, ino: u64, parent: u64, name: &str) {
        let vol = self.vol(v);
        let sib = vol.next_obj_id;
        vol.next_obj_id += 1;
        let i = vol.inodes.get_mut(&ino).expect("inode");
        if i.siblings.is_empty() {
            // The first name becomes a sibling link too.
            let first = sib + 1_000_000;
            i.siblings.push((first, i.parent, i.name.clone()));
        }
        i.siblings.push((sib, parent, name.into()));
        i.nlink += 1;
        vol.drecs.insert((parent, name.into()), ino);
    }

    /// Delete the file or (empty, or with everything in it) folder `ino`
    /// and every name it has.
    pub fn delete(&mut self, v: usize, ino: u64) {
        let kids: Vec<u64> = self.vols[v].drecs.iter().filter(|((p, _), _)| *p == ino).map(|(_, &c)| c).collect();
        for k in kids {
            self.delete(v, k);
        }
        let vol = self.vol(v);
        vol.drecs.retain(|_, &mut c| c != ino);
        let Some(i) = vol.inodes.remove(&ino) else { return };
        let mut blocks: Vec<u64> = Vec::new();
        let mut take = |exts: &[(u64, u64, u64)]| {
            for &(_, len, phys) in exts {
                if phys != 0 {
                    blocks.extend(phys..phys + len / BS);
                }
            }
        };
        take(&i.extents);
        for x in i.xattrs.values() {
            if let Xattr::Stream { extents, .. } = x {
                take(extents);
            }
        }
        for b in blocks {
            if let Some(r) = self.refs.get_mut(&b) {
                *r = r.saturating_sub(1);
            }
            self.free_block(b);
        }
    }

    /// Remove one name of a file (deleting it when it was the last).
    pub fn unlink(&mut self, v: usize, parent: u64, name: &str) {
        let vol = self.vol(v);
        let Some(ino) = vol.drecs.remove(&(parent, name.to_string())) else { return };
        let i = vol.inodes.get_mut(&ino).expect("inode");
        if i.nlink <= 1 {
            vol.drecs.insert((parent, name.into()), ino);
            self.delete(v, ino);
            return;
        }
        i.nlink -= 1;
        i.siblings.retain(|(_, p, n)| !(*p == parent && n == name));
        if i.parent == parent
            && i.name == name
            && let Some((_, p, n)) = i.siblings.first().cloned()
        {
            i.parent = p;
            i.name = n;
        }
        if i.nlink == 1 {
            i.siblings.clear();
        }
    }

    /// Take a snapshot of volume `v` as it is now (commits first).
    pub fn snapshot(&mut self, v: usize, name: &str) {
        self.commit();
        let xid = self.xid - 1;
        // A physical copy of the volume superblock, with no object map of
        // its own (the volume's map keeps the snapshot's entries).
        let sb_src = self.vols[v].sb_paddr;
        let mut sb = self.block(sb_src).to_vec();
        sb[128..136].fill(0);
        let p = self.alloc_block();
        put_obj(&mut sb, p, xid, OBJ_PHYSICAL | T_FS, 0);
        self.write_at(p, &sb);
        let t = self.tick();
        // Everything the volume uses now stays.
        let mut keep: Vec<u64> = self.vols[v].meta.clone();
        keep.push(p);
        for i in self.vols[v].inodes.values() {
            for &(_, len, phys) in &i.extents {
                if phys != 0 {
                    keep.extend(phys..phys + len / BS);
                }
            }
            for x in i.xattrs.values() {
                if let Xattr::Stream { extents, .. } = x {
                    for &(_, len, phys) in extents {
                        keep.extend(phys..phys + len / BS);
                    }
                }
            }
        }
        self.held.extend(keep);
        self.vols[v].snapshots.push(Snapshot { xid, name: name.into(), sblock: p, created: t });
    }

    fn block(&self, b: u64) -> &[u8] {
        &self.data[(b * BS) as usize..((b + 1) * BS) as usize]
    }

    /// The container's bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }

    /// Overwrite bytes (for damage).
    pub fn poke(&mut self, offset: usize, bytes: &[u8]) {
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// The transaction of the last commit.
    pub fn xid(&self) -> u64 {
        self.xid - 1
    }

    /// Where the newest checkpoint's superblock copy is (a block number).
    pub fn newest_checkpoint_block(&self) -> u64 {
        DESC_BASE + (self.desc_next + DESC_BLOCKS - 1) % DESC_BLOCKS
    }

    /// The data blocks of file `ino` (phys, count), for tests.
    pub fn file_blocks(&self, v: usize, ino: u64) -> Vec<(u64, u64)> {
        let i = &self.vols[v].inodes[&ino];
        i.extents.iter().filter(|e| e.2 != 0).map(|&(_, len, phys)| (phys, len / BS)).collect()
    }

    /// Write a new checkpoint holding every change so far.
    pub fn commit(&mut self) {
        let xid = self.xid;
        let mut old_meta = std::mem::take(&mut self.meta);
        for v in 0..self.vols.len() {
            old_meta.extend(std::mem::take(&mut self.vols[v].meta));
            self.write_volume(v, xid);
        }
        // Container object map.
        for v in 0..self.vols.len() {
            let (oid, p) = (self.vols[v].oid, self.vols[v].sb_paddr);
            self.nx_omap.retain(|&(o, _), _| o != oid);
            self.nx_omap.insert((oid, xid), (0, p));
        }
        let entries: Vec<Kv> = self.nx_omap.iter().map(|(&k, &v)| omap_kv(k, v)).collect();
        let (tree, mut meta) = self.write_tree(&entries, OBJ_PHYSICAL, T_OMAP, Some((16, 16)), xid, None);
        let omap = self.alloc_block();
        meta.push(omap);
        let mut b = vec![0u8; BLOCK];
        put32(&mut b, 32, 1); // OMAP_MANUALLY_MANAGED
        put32(&mut b, 40, OBJ_PHYSICAL | T_BTREE);
        put32(&mut b, 44, OBJ_PHYSICAL | T_BTREE);
        put64(&mut b, 48, tree);
        put_obj(&mut b, omap, xid, OBJ_PHYSICAL | T_OMAP, 0);
        self.write_at(omap, &b);
        self.meta = meta;
        for b in old_meta {
            self.free_block(b);
        }
        self.write_checkpoint(xid, omap);
        self.xid += 1;
    }

    /// Write volume `v`'s tree, object map and superblock.
    fn write_volume(&mut self, v: usize, xid: u64) {
        let encrypted = self.vols[v].opts.encrypted;
        let mut meta = Vec::new();
        if self.vols[v].root_oid == 0 {
            let r = self.new_oid();
            self.vols[v].root_oid = r;
        }
        let root_oid = self.vols[v].root_oid;
        if encrypted {
            // Ciphertext: a block no checksum fits.
            let p = self.alloc_block();
            meta.push(p);
            let mut s = 0x1234_5678u32 ^ xid as u32;
            let blk: Vec<u8> = (0..BLOCK)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    s as u8
                })
                .collect();
            self.write_at(p, &blk);
            self.vols[v].omap.insert((root_oid, xid), (OMAP_VAL_ENCRYPTED, p));
            self.vols[v].node_oids = vec![root_oid];
        } else {
            let records = fs_records(&self.vols[v]);
            let nodes = self.write_fs_tree(v, &records, xid, &mut meta);
            for (oid, p) in nodes {
                self.vols[v].omap.insert((oid, xid), (0, p));
            }
        }
        // Keep each oid's newest entry, plus what each snapshot needs.
        let snaps: Vec<u64> = self.vols[v].snapshots.iter().map(|s| s.xid).collect();
        let live: HashSet<u64> = self.vols[v].node_oids.iter().copied().collect();
        let mut by_oid: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for &(o, x) in self.vols[v].omap.keys() {
            by_oid.entry(o).or_default().push(x);
        }
        let mut drop = Vec::new();
        for (o, xs) in by_oid {
            for (i, &x) in xs.iter().enumerate() {
                let next = xs.get(i + 1).copied();
                let newest = next.is_none() && live.contains(&o);
                let for_snap = snaps.iter().any(|&s| x <= s && next.is_none_or(|n| n > s));
                if !newest && !for_snap {
                    drop.push((o, x));
                }
            }
        }
        for k in drop {
            self.vols[v].omap.remove(&k);
        }
        let entries: Vec<Kv> = self.vols[v].omap.iter().map(|(&k, &v)| omap_kv(k, v)).collect();
        let (tree, m) = self.write_tree(&entries, OBJ_PHYSICAL, T_OMAP, Some((16, 16)), xid, None);
        meta.extend(m);
        let snap_entries: Vec<Kv> = snaps
            .iter()
            .map(|&s| {
                let mut v = vec![0u8; 16];
                put64(&mut v, 8, 0);
                (s.to_le_bytes().to_vec(), v)
            })
            .collect();
        let snap_tree = if snap_entries.is_empty() {
            0
        } else {
            let (t, m) = self.write_tree(&snap_entries, OBJ_PHYSICAL, T_OMAP_SNAPSHOT, Some((8, 16)), xid, None);
            meta.extend(m);
            t
        };
        let omap = self.alloc_block();
        meta.push(omap);
        let mut b = vec![0u8; BLOCK];
        put32(&mut b, 32, 0);
        put32(&mut b, 36, snaps.len() as u32);
        put32(&mut b, 40, OBJ_PHYSICAL | T_BTREE);
        put32(&mut b, 44, OBJ_PHYSICAL | T_BTREE);
        put64(&mut b, 48, tree);
        put64(&mut b, 56, snap_tree);
        put64(&mut b, 64, snaps.last().copied().unwrap_or(0));
        put_obj(&mut b, omap, xid, OBJ_PHYSICAL | T_OMAP, 0);
        self.write_at(omap, &b);

        // Snapshot metadata tree.
        let snap_meta = if self.vols[v].snapshots.is_empty() {
            0
        } else {
            let mut recs: Vec<Kv> = Vec::new();
            for s in &self.vols[v].snapshots {
                let key = ((J_SNAP_METADATA << 60) | s.xid).to_le_bytes().to_vec();
                let mut val = vec![0u8; 50];
                put64(&mut val, 8, s.sblock);
                put64(&mut val, 16, s.created);
                put64(&mut val, 24, s.created);
                put32(&mut val, 40, OBJ_PHYSICAL | T_BTREE);
                let mut name = s.name.as_bytes().to_vec();
                name.push(0);
                put16(&mut val, 48, name.len() as u16);
                val.extend(&name);
                recs.push((key, val));
                let mut nk = ((J_SNAP_NAME << 60) | OBJ_ID_MASK).to_le_bytes().to_vec();
                nk.extend((name.len() as u16).to_le_bytes());
                nk.extend(&name);
                recs.push((nk, s.xid.to_le_bytes().to_vec()));
            }
            let (t, m) = self.write_tree(&recs, OBJ_PHYSICAL, T_SNAPMETATREE, None, xid, None);
            meta.extend(m);
            t
        };

        // The volume superblock (virtual, found through the container's map).
        let p = self.alloc_block();
        meta.push(p);
        let vol = &self.vols[v];
        let mut b = vec![0u8; BLOCK];
        b[32..36].copy_from_slice(b"APSB");
        put32(&mut b, 36, v as u32);
        let mut incompat = APFS_INCOMPAT_NORMALIZATION_INSENSITIVE;
        if vol.opts.case_insensitive {
            incompat |= APFS_INCOMPAT_CASE_INSENSITIVE;
        }
        put64(&mut b, 56, incompat);
        put64(&mut b, 64, self.clock);
        put32(&mut b, 116, T_BTREE);
        put32(&mut b, 120, OBJ_PHYSICAL | T_BTREE);
        put32(&mut b, 124, OBJ_PHYSICAL | T_BTREE);
        put64(&mut b, 128, omap);
        put64(&mut b, 136, root_oid);
        put64(&mut b, 152, snap_meta);
        put64(&mut b, 176, vol.next_obj_id);
        let files = vol.inodes.values().filter(|i| i.mode & 0o170000 == S_IFREG).count() as u64;
        let dirs = vol.inodes.keys().filter(|&&k| k >= FIRST_INO).count() as u64 - files;
        put64(&mut b, 184, files);
        put64(&mut b, 192, dirs);
        put64(&mut b, 216, vol.snapshots.len() as u64);
        b[240..256].copy_from_slice(&[v as u8 + 1; 16]);
        put64(&mut b, 256, self.clock);
        put64(&mut b, 264, if vol.opts.encrypted { 0 } else { APFS_FS_UNENCRYPTED });
        let by = b"foundling-testkit";
        b[272..272 + by.len()].copy_from_slice(by);
        put64(&mut b, 304, BASE_TIME_NS);
        put64(&mut b, 312, 1);
        let name = vol.name.as_bytes();
        b[704..704 + name.len().min(255)].copy_from_slice(&name[..name.len().min(255)]);
        put16(&mut b, 964, vol.opts.role);
        put_obj(&mut b, vol.oid, xid, T_FS, 0);
        self.write_at(p, &b);
        self.vols[v].sb_paddr = p;
        self.vols[v].meta = meta;
    }

    /// Write the file-system tree; returns (virtual oid, block) per node.
    fn write_fs_tree(&mut self, v: usize, records: &[Kv], xid: u64, meta: &mut Vec<u64>) -> Vec<(u64, u64)> {
        let levels = pack(records, None);
        let count: usize = levels.iter().map(Vec::len).sum();
        while self.vols[v].node_oids.len() < count {
            let o = self.new_oid();
            self.vols[v].node_oids.push(o);
        }
        self.vols[v].node_oids.truncate(count);
        // The root keeps the volume's root oid.
        let root_oid = self.vols[v].root_oid;
        self.vols[v].node_oids[0] = root_oid;
        let oids = self.vols[v].node_oids.clone();
        let (_, nodes) = self.write_levels(levels, 0, T_FSTREE, None, xid, Some(&oids), meta);
        nodes
    }

    /// Write a physical tree of `entries`; returns its root block and the
    /// blocks used.
    fn write_tree(
        &mut self,
        entries: &[Kv],
        storage: u32,
        subtype: u32,
        fixed: Option<(usize, usize)>,
        xid: u64,
        _unused: Option<()>,
    ) -> (u64, Vec<u64>) {
        let levels = pack(entries, fixed);
        let mut meta = Vec::new();
        let (root, _) = self.write_levels(levels, storage, subtype, fixed, xid, None, &mut meta);
        (root, meta)
    }

    /// Write packed levels (leaves first). With `oids` the tree is virtual:
    /// children are named by oid (the root by `oids[0]`, then level by level
    /// from the top). Returns the root pointer and (oid, block) per node.
    #[allow(clippy::too_many_arguments)]
    fn write_levels(
        &mut self,
        levels: Vec<Vec<Vec<Kv>>>,
        storage: u32,
        subtype: u32,
        fixed: Option<(usize, usize)>,
        xid: u64,
        oids: Option<&[u64]>,
        meta: &mut Vec<u64>,
    ) -> (u64, Vec<(u64, u64)>) {
        // Number nodes from the root down, so the root is index 0.
        let height = levels.len();
        let mut index_of: Vec<Vec<usize>> = vec![Vec::new(); height];
        let mut n = 0;
        for l in (0..height).rev() {
            for _ in 0..levels[l].len() {
                index_of[l].push(n);
                n += 1;
            }
        }
        let total_keys: usize = levels[0].iter().map(Vec::len).sum();
        let longest = levels[0].iter().flatten().fold((0, 0), |(k, v), e| (k.max(e.0.len()), v.max(e.1.len())));
        let mut out = Vec::new();
        // Pointers of the level below, in order.
        let mut below: Vec<u64> = Vec::new();
        for (l, nodes) in levels.into_iter().enumerate() {
            let mut ptrs = Vec::new();
            let mut child = 0usize;
            for (i, mut entries) in nodes.into_iter().enumerate() {
                if l > 0 {
                    for e in entries.iter_mut() {
                        e.1 = below[child].to_le_bytes().to_vec();
                        child += 1;
                    }
                }
                let p = self.alloc_block();
                meta.push(p);
                let is_root = l == height - 1;
                let oid = match oids {
                    Some(o) => o[index_of[l][i]],
                    None => p,
                };
                let info = is_root.then_some((fixed, longest, total_keys as u64, n as u64));
                let blk = node_block(oid, xid, storage, subtype, l as u16, &entries, fixed, info);
                self.write_at(p, &blk);
                out.push((oid, p));
                ptrs.push(oid);
            }
            below = ptrs;
        }
        (below[0], out)
    }

    /// The checkpoint: space manager and reaper (data area), checkpoint
    /// map and superblock (descriptor area), and block 0.
    fn write_checkpoint(&mut self, xid: u64, omap: u64) {
        let data_index = self.data_next;
        let sm_p = DATA_BASE + self.data_next;
        let reaper_p = DATA_BASE + (self.data_next + 1) % DATA_BLOCKS;
        self.data_next = (self.data_next + 2) % DATA_BLOCKS;
        let free = self.alloc.iter().filter(|a| !**a).count() as u64;

        // Chunk bitmap and its chunk-info block, in the internal pool.
        let mut bm = vec![0u8; BLOCK];
        for (i, &a) in self.alloc.iter().enumerate() {
            if a {
                bm[i / 8] |= 1 << (i % 8);
            }
        }
        self.write_at(IP_BASE + 1, &bm);
        let mut cib = vec![0u8; BLOCK];
        put32(&mut cib, 32, 0);
        put32(&mut cib, 36, 1);
        put64(&mut cib, 40, xid);
        put64(&mut cib, 48, 0);
        put32(&mut cib, 56, self.blocks as u32);
        put32(&mut cib, 60, free as u32);
        put64(&mut cib, 64, IP_BASE + 1);
        put_obj(&mut cib, IP_BASE, xid, OBJ_PHYSICAL | T_SPACEMAN_CIB, 0);
        self.write_at(IP_BASE, &cib);
        let mut ipbm = vec![0u8; BLOCK];
        ipbm[0] = 0b11;
        self.write_at(IP_BM, &ipbm);

        let mut sm = vec![0u8; BLOCK];
        put32(&mut sm, 32, BLOCK as u32);
        put32(&mut sm, 36, (BLOCK * 8) as u32);
        put32(&mut sm, 40, ((BLOCK - 40) / 32) as u32);
        put32(&mut sm, 44, ((BLOCK - 40) / 8) as u32);
        put64(&mut sm, 48, self.blocks);
        put64(&mut sm, 56, 1);
        put32(&mut sm, 64, 1);
        put32(&mut sm, 68, 0);
        put64(&mut sm, 72, free);
        const ADDR_OFF: usize = 0xA08;
        put32(&mut sm, 80, ADDR_OFF as u32);
        put64(&mut sm, 152, IP_BLOCKS);
        put32(&mut sm, 160, 1);
        put32(&mut sm, 164, 1);
        put64(&mut sm, 168, IP_BM);
        put64(&mut sm, 176, IP_BASE);
        put64(&mut sm, ADDR_OFF, IP_BASE);
        put_obj(&mut sm, SPACEMAN_OID, xid, OBJ_EPHEMERAL | T_SPACEMAN, 0);
        self.write_at(sm_p, &sm);
        let mut rp = vec![0u8; BLOCK];
        put64(&mut rp, 32, 1);
        put32(&mut rp, 64, 1); // NR_BHM_FLAG
        put_obj(&mut rp, REAPER_OID, xid, OBJ_EPHEMERAL | T_NX_REAPER, 0);
        self.write_at(reaper_p, &rp);

        let map_i = self.desc_next;
        let map_p = DESC_BASE + map_i;
        let sb_p = DESC_BASE + (map_i + 1) % DESC_BLOCKS;
        self.desc_next = (map_i + 2) % DESC_BLOCKS;
        let mut cm = vec![0u8; BLOCK];
        put32(&mut cm, 32, 1); // CHECKPOINT_MAP_LAST
        put32(&mut cm, 36, 2);
        for (k, (t, oid, p)) in
            [(T_SPACEMAN, SPACEMAN_OID, sm_p), (T_NX_REAPER, REAPER_OID, reaper_p)].iter().enumerate()
        {
            let e = 40 + 40 * k;
            put32(&mut cm, e, OBJ_EPHEMERAL | t);
            put32(&mut cm, e + 8, BLOCK as u32);
            put64(&mut cm, e + 24, *oid);
            put64(&mut cm, e + 32, *p);
        }
        put_obj(&mut cm, map_p, xid, OBJ_PHYSICAL | T_CHECKPOINT_MAP, 0);
        self.write_at(map_p, &cm);

        let mut sb = vec![0u8; BLOCK];
        sb[32..36].copy_from_slice(b"NXSB");
        put32(&mut sb, 36, BLOCK as u32);
        put64(&mut sb, 40, self.blocks);
        put64(&mut sb, 64, NX_INCOMPAT_VERSION2);
        sb[72..88].copy_from_slice(&self.uuid);
        put64(&mut sb, 88, self.next_oid);
        put64(&mut sb, 96, xid + 1);
        put32(&mut sb, 104, DESC_BLOCKS as u32);
        put32(&mut sb, 108, DATA_BLOCKS as u32);
        put64(&mut sb, 112, DESC_BASE);
        put64(&mut sb, 120, DATA_BASE);
        put32(&mut sb, 128, self.desc_next as u32);
        put32(&mut sb, 132, self.data_next as u32);
        put32(&mut sb, 136, map_i as u32);
        put32(&mut sb, 140, 2);
        put32(&mut sb, 144, data_index as u32);
        put32(&mut sb, 148, 2);
        put64(&mut sb, 152, SPACEMAN_OID);
        put64(&mut sb, 160, omap);
        put64(&mut sb, 168, REAPER_OID);
        put32(&mut sb, 180, 100);
        for (i, v) in self.vols.iter().enumerate() {
            put64(&mut sb, 184 + 8 * i, v.oid);
        }
        if self.vols.iter().any(|v| v.opts.encrypted) {
            put64(&mut sb, 1264, 0x4); // NX_CRYPTO_SW
        }
        let mut copy = sb.clone();
        put_obj(&mut sb, 1, xid, OBJ_EPHEMERAL | T_NX_SUPERBLOCK, 0);
        self.write_at(sb_p, &sb);
        put_obj(&mut copy, 1, xid, OBJ_EPHEMERAL | T_NX_SUPERBLOCK, 0);
        self.write_at(0, &copy);
    }
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// Fill in an object header and checksum.
fn put_obj(b: &mut [u8], oid: u64, xid: u64, otype: u32, subtype: u32) {
    put64(b, 8, oid);
    put64(b, 16, xid);
    put32(b, 24, otype);
    put32(b, 28, subtype);
    let c = fletcher64(b);
    put64(b, 0, c);
}

fn omap_kv((oid, xid): (u64, u64), (flags, paddr): (u32, u64)) -> Kv {
    let mut k = oid.to_le_bytes().to_vec();
    k.extend(xid.to_le_bytes());
    let mut v = flags.to_le_bytes().to_vec();
    v.extend((BLOCK as u32).to_le_bytes());
    v.extend(paddr.to_le_bytes());
    (k, v)
}

/// Split sorted entries into levels of nodes (leaves first). Index entries
/// carry the child's first key and an 8-byte placeholder value.
fn pack(entries: &[Kv], fixed: Option<(usize, usize)>) -> Vec<Vec<Vec<Kv>>> {
    let toc = if fixed.is_some() { 4 } else { 8 };
    let cost = |e: &Kv| toc + e.0.len() + e.1.len().div_ceil(8) * 8;
    let fits_root = |es: &[Kv]| es.iter().map(cost).sum::<usize>() <= BLOCK - 56 - 40;
    let mut levels: Vec<Vec<Vec<Kv>>> = Vec::new();
    let mut cur: Vec<Kv> = entries.to_vec();
    loop {
        if fits_root(&cur) {
            levels.push(vec![cur]);
            return levels;
        }
        let mut nodes = Vec::new();
        let mut node = Vec::new();
        let mut used = 0;
        for e in cur {
            let c = cost(&e);
            if used + c > BLOCK - 56 - 64 && !node.is_empty() {
                nodes.push(std::mem::take(&mut node));
                used = 0;
            }
            used += c;
            node.push(e);
        }
        if !node.is_empty() {
            nodes.push(node);
        }
        cur = nodes.iter().map(|n| (n[0].0.clone(), vec![0u8; 8])).collect();
        levels.push(nodes);
    }
}

/// One B-tree node block.
#[allow(clippy::too_many_arguments)]
fn node_block(
    oid: u64,
    xid: u64,
    storage: u32,
    subtype: u32,
    level: u16,
    entries: &[Kv],
    fixed: Option<(usize, usize)>,
    info: Option<RootInfo>,
) -> Vec<u8> {
    let mut b = vec![0u8; BLOCK];
    let mut flags = 0u16;
    if info.is_some() {
        flags |= BTNODE_ROOT;
    }
    if level == 0 {
        flags |= BTNODE_LEAF;
    }
    if fixed.is_some() {
        flags |= BTNODE_FIXED_KV_SIZE;
    }
    put16(&mut b, 32, flags);
    put16(&mut b, 34, level);
    put32(&mut b, 36, entries.len() as u32);
    let toc_entry = if fixed.is_some() { 4 } else { 8 };
    let toc_len = (entries.len() * toc_entry).next_multiple_of(8).max(8);
    put16(&mut b, 40, 0);
    put16(&mut b, 42, toc_len as u16);
    let keys = 56 + toc_len;
    let vals_end = if info.is_some() { BLOCK - 40 } else { BLOCK };
    let (mut k_off, mut v_off) = (0usize, 0usize);
    for (i, (k, v)) in entries.iter().enumerate() {
        b[keys + k_off..keys + k_off + k.len()].copy_from_slice(k);
        let vlen8 = v.len().div_ceil(8) * 8;
        v_off += vlen8.max(if v.is_empty() { 0 } else { 8 });
        let vs = vals_end - v_off;
        b[vs..vs + v.len()].copy_from_slice(v);
        let t = 56 + i * toc_entry;
        match fixed {
            Some(_) => {
                put16(&mut b, t, k_off as u16);
                put16(&mut b, t + 2, v_off as u16);
            }
            None => {
                put16(&mut b, t, k_off as u16);
                put16(&mut b, t + 2, k.len() as u16);
                put16(&mut b, t + 4, v_off as u16);
                put16(&mut b, t + 6, v.len() as u16);
            }
        }
        k_off += if fixed.is_some() { k.len() } else { k.len().div_ceil(8) * 8 };
    }
    assert!(keys + k_off <= vals_end - v_off, "node overflow");
    put16(&mut b, 44, k_off as u16);
    put16(&mut b, 46, (vals_end - v_off - keys - k_off) as u16);
    put16(&mut b, 48, 0xFFFF);
    put16(&mut b, 52, 0xFFFF);
    if let Some((fx, (lk, lv), keys_n, nodes_n)) = info {
        let o = BLOCK - 40;
        let physical = storage & OBJ_PHYSICAL != 0;
        put32(&mut b, o, if physical { BTREE_PHYSICAL } else { 0 });
        put32(&mut b, o + 4, BLOCK as u32);
        let (ks, vs) = fx.unwrap_or((0, 0));
        put32(&mut b, o + 8, ks as u32);
        put32(&mut b, o + 12, vs as u32);
        put32(&mut b, o + 16, lk as u32);
        put32(&mut b, o + 20, lv as u32);
        put64(&mut b, o + 24, keys_n);
        put64(&mut b, o + 32, nodes_n);
    }
    let t = if info.is_some() { T_BTREE } else { T_BTREE_NODE };
    put_obj(&mut b, oid, xid, storage | t, subtype);
    b
}

/// A file-system record's key with its sort order.
fn jkey(obj: u64, t: u64) -> Vec<u8> {
    ((t << 60) | (obj & OBJ_ID_MASK)).to_le_bytes().to_vec()
}

fn xfields(fields: &[(u8, u8, Vec<u8>)]) -> Vec<u8> {
    let mut hdr = (fields.len() as u16).to_le_bytes().to_vec();
    let mut data = Vec::new();
    let mut descs = Vec::new();
    for (t, f, d) in fields {
        descs.push(*t);
        descs.push(*f);
        descs.extend((d.len() as u16).to_le_bytes());
        data.extend(d);
        data.resize(data.len().next_multiple_of(8), 0);
    }
    hdr.extend((data.len() as u16).to_le_bytes());
    hdr.extend(descs);
    hdr.extend(data);
    hdr
}

fn dstream(size: u64, alloced: u64) -> Vec<u8> {
    let mut d = size.to_le_bytes().to_vec();
    d.extend(alloced.to_le_bytes());
    d.extend([0u8; 24]);
    d
}

/// Every record of a volume's tree, sorted as APFS sorts them: by object
/// id, then type, then the type's own order (name hash and name for
/// directory entries, offset for extents, name for attributes).
fn fs_records(vol: &Volume) -> Vec<Kv> {
    let ci = vol.opts.case_insensitive;
    let mut recs: Recs = BTreeMap::new();
    let mut nchildren: HashMap<u64, u32> = HashMap::new();
    for &(p, _) in vol.drecs.keys() {
        *nchildren.entry(p).or_default() += 1;
    }
    for (&id, i) in &vol.inodes {
        let is_dir = i.mode & 0o170000 == S_IFDIR;
        let mut v = Vec::new();
        v.extend(i.parent.to_le_bytes());
        v.extend(i.private_id.to_le_bytes());
        v.extend(i.created.to_le_bytes());
        v.extend(i.modified.to_le_bytes());
        v.extend(i.modified.to_le_bytes());
        v.extend(i.modified.to_le_bytes());
        v.extend(i.internal_flags.to_le_bytes());
        let n = if is_dir { nchildren.get(&id).copied().unwrap_or(0) } else { i.nlink };
        v.extend(n.to_le_bytes());
        v.extend(0u32.to_le_bytes()); // protection class
        v.extend(1u32.to_le_bytes()); // write generation
        v.extend(i.bsd_flags.to_le_bytes());
        v.extend(501u32.to_le_bytes());
        v.extend(20u32.to_le_bytes());
        v.extend(i.mode.to_le_bytes());
        v.extend(0u16.to_le_bytes());
        v.extend(i.uncompressed_size.to_le_bytes());
        let mut name = i.name.as_bytes().to_vec();
        name.push(0);
        let mut fields = vec![(4u8, 0x02u8, name)];
        if !is_dir && i.bsd_flags & UF_COMPRESSED == 0 {
            let alloced: u64 = i.extents.iter().filter(|e| e.2 != 0).map(|e| e.1).sum();
            fields.push((8, 0x20, dstream(i.size, alloced)));
            if i.internal_flags & INODE_IS_SPARSE != 0 {
                let sparse = i.size.next_multiple_of(BS) - alloced;
                fields.push((13, 0x20, sparse.to_le_bytes().to_vec()));
            }
        }
        v.extend(xfields(&fields));
        recs.insert((id, J_INODE, Vec::new()), (jkey(id, J_INODE), v));
        if !is_dir && id >= FIRST_INO {
            // Data stream id, with its reference count.
            let refs = 1u32;
            if i.bsd_flags & UF_COMPRESSED == 0 {
                recs.insert(
                    (i.private_id, J_DSTREAM_ID, Vec::new()),
                    (jkey(i.private_id, J_DSTREAM_ID), refs.to_le_bytes().to_vec()),
                );
            }
            for &(logical, len, phys) in &i.extents {
                extent_rec(&mut recs, i.private_id, logical, len, phys);
            }
        }
        for (xn, x) in &i.xattrs {
            let mut name = xn.as_bytes().to_vec();
            name.push(0);
            let mut k = jkey(id, J_XATTR);
            k.extend((name.len() as u16).to_le_bytes());
            k.extend(&name);
            let val = match x {
                Xattr::Embedded(d) => {
                    let mut v = 2u16.to_le_bytes().to_vec(); // XATTR_DATA_EMBEDDED
                    v.extend((d.len() as u16).to_le_bytes());
                    v.extend(d);
                    v
                }
                Xattr::Stream { id: sid, size, extents } => {
                    let mut v = 1u16.to_le_bytes().to_vec(); // XATTR_DATA_STREAM
                    v.extend(48u16.to_le_bytes());
                    v.extend(sid.to_le_bytes());
                    let alloced: u64 = extents.iter().map(|e| e.1).sum();
                    v.extend(dstream(*size, alloced));
                    recs.insert(
                        (*sid, J_DSTREAM_ID, Vec::new()),
                        (jkey(*sid, J_DSTREAM_ID), 1u32.to_le_bytes().to_vec()),
                    );
                    for &(logical, len, phys) in extents {
                        extent_rec(&mut recs, *sid, logical, len, phys);
                    }
                    v
                }
            };
            recs.insert((id, J_XATTR, name), (k, val));
        }
        for (sib, parent, sname) in &i.siblings {
            let mut name = sname.as_bytes().to_vec();
            name.push(0);
            let mut k = jkey(id, J_SIBLING_LINK);
            k.extend(sib.to_le_bytes());
            let mut v = parent.to_le_bytes().to_vec();
            v.extend((name.len() as u16).to_le_bytes());
            v.extend(&name);
            recs.insert((id, J_SIBLING_LINK, sib.to_be_bytes().to_vec()), (k, v));
            recs.insert((*sib, J_SIBLING_MAP, Vec::new()), (jkey(*sib, J_SIBLING_MAP), id.to_le_bytes().to_vec()));
        }
    }
    for ((parent, name), &file) in &vol.drecs {
        let i = &vol.inodes[&file];
        let mut nb = name.as_bytes().to_vec();
        nb.push(0);
        let hash = name_hash(name, ci);
        let mut k = jkey(*parent, J_DIR_REC);
        k.extend(((hash << 10) | nb.len() as u32).to_le_bytes());
        k.extend(&nb);
        let mut v = file.to_le_bytes().to_vec();
        v.extend(i.created.to_le_bytes());
        v.extend((if i.mode & 0o170000 == S_IFDIR { DT_DIR } else { DT_REG }).to_le_bytes());
        let mut sub = hash.to_be_bytes().to_vec();
        sub.extend(&nb);
        recs.insert((*parent, J_DIR_REC, sub), (k, v));
    }
    recs.into_values().collect()
}

fn extent_rec(recs: &mut Recs, stream: u64, logical: u64, len: u64, phys: u64) {
    let mut k = jkey(stream, J_FILE_EXTENT);
    k.extend(logical.to_le_bytes());
    let mut v = len.to_le_bytes().to_vec();
    v.extend(phys.to_le_bytes());
    v.extend(0u64.to_le_bytes());
    recs.insert((stream, J_FILE_EXTENT, logical.to_be_bytes().to_vec()), (k, v));
}

/// decmpfs type, whether it's kept in the attribute, and the bytes
/// (attribute payload or whole resource fork).
fn compress(c: Compression, data: &[u8]) -> (u32, bool, Vec<u8>) {
    const CHUNK: usize = 64 << 10;
    match c {
        Compression::ZlibInline => (3, true, miniz_oxide::deflate::compress_to_vec_zlib(data, 6)),
        Compression::LzvnInline => (7, true, lzvn_encode(data)),
        Compression::ZlibResourceFork => {
            let blocks: Vec<Vec<u8>> =
                data.chunks(CHUNK).map(|c| miniz_oxide::deflate::compress_to_vec_zlib(c, 6)).collect();
            // A classic resource fork: header, data (length, block table,
            // blocks), and a small map.
            let table_len = 4 + 8 * blocks.len();
            let mut table = (blocks.len() as u32).to_le_bytes().to_vec();
            let mut off = table_len;
            for b in &blocks {
                table.extend((off as u32).to_le_bytes());
                table.extend((b.len() as u32).to_le_bytes());
                off += b.len();
            }
            let mut body = table;
            for b in &blocks {
                body.extend(b);
            }
            let data_len = 4 + body.len();
            let map_off = 0x100 + data_len;
            let mut r = vec![0u8; 0x100];
            r[0..4].copy_from_slice(&0x100u32.to_be_bytes());
            r[4..8].copy_from_slice(&(map_off as u32).to_be_bytes());
            r[8..12].copy_from_slice(&(data_len as u32).to_be_bytes());
            r[12..16].copy_from_slice(&0x32u32.to_be_bytes());
            r.extend((body.len() as u32).to_be_bytes());
            r.extend(body);
            let mut map = vec![0u8; 0x32];
            map[24..26].copy_from_slice(&0x1Cu16.to_be_bytes());
            map[26..28].copy_from_slice(&0x32u16.to_be_bytes());
            map[30..34].copy_from_slice(b"cmpf");
            r.extend(map);
            (4, false, r)
        }
        Compression::LzvnResourceFork | Compression::LzfseResourceFork => {
            let lzfse = c == Compression::LzfseResourceFork;
            let blocks: Vec<Vec<u8>> = data
                .chunks(CHUNK)
                .map(|c| if lzfse { [b"bvx2".as_slice(), c].concat() } else { lzvn_encode(c) })
                .collect();
            let mut offs = vec![(4 * (blocks.len() + 1)) as u32];
            for b in &blocks {
                offs.push(offs[offs.len() - 1] + b.len() as u32);
            }
            let mut r: Vec<u8> = offs.iter().flat_map(|o| o.to_le_bytes()).collect();
            for b in &blocks {
                r.extend(b);
            }
            (if lzfse { 12 } else { 8 }, false, r)
        }
    }
}

/// A simple LZVN encoder: greedy matches found through a hash of 3 bytes,
/// using the small-, medium- and large-distance, match-only and
/// literal-only opcodes, ending with the end-of-stream opcode.
pub fn lzvn_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut table: HashMap<[u8; 3], usize> = HashMap::new();
    let mut lit_start = 0usize;
    let mut i = 0usize;
    let flush_lits = |out: &mut Vec<u8>, lits: &[u8]| {
        let mut l = lits;
        while !l.is_empty() {
            let n = l.len().min(16 + 255);
            if n >= 16 {
                out.push(0xE0);
                out.push((n - 16) as u8);
            } else {
                out.push(0xE0 | n as u8);
            }
            out.extend(&l[..n]);
            l = &l[n..];
        }
    };
    while i + 3 <= data.len() {
        let key = [data[i], data[i + 1], data[i + 2]];
        let cand = table.insert(key, i);
        if let Some(j) = cand {
            let dist = i - j;
            if dist > 0 && dist < 0xFFFF {
                let mut len = 0;
                while i + len < data.len() && data[j + len] == data[i + len] && len < 1000 {
                    len += 1;
                }
                if len >= 3 {
                    flush_lits(&mut out, &data[lit_start..i]);
                    // The first part of the match carries the distance.
                    let first;
                    if dist < 1536 {
                        first = len.min(10);
                        out.push((((first - 3) << 3) | (dist >> 8)) as u8);
                        out.push(dist as u8);
                    } else if dist < 16384 {
                        first = len.min(34);
                        let m = first - 3;
                        out.push(0xA0 | (m >> 2) as u8);
                        out.push((((dist & 0x3F) << 2) | (m & 3)) as u8);
                        out.push((dist >> 6) as u8);
                    } else {
                        first = len.min(10);
                        out.push((((first - 3) << 3) | 7) as u8);
                        out.extend((dist as u16).to_le_bytes());
                    }
                    // The rest at the same distance.
                    let mut rest = len - first;
                    while rest > 0 {
                        let n = rest.min(16 + 255);
                        if n >= 16 {
                            out.push(0xF0);
                            out.push((n - 16) as u8);
                        } else {
                            out.push(0xF0 | n as u8);
                        }
                        rest -= n;
                    }
                    for k in i + 1..(i + len).min(data.len().saturating_sub(2)) {
                        table.insert([data[k], data[k + 1], data[k + 2]], k);
                    }
                    i += len;
                    lit_start = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    flush_lits(&mut out, &data[lit_start..]);
    out.push(0x06);
    out.extend([0u8; 7]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_value() {
        // The standard check value: CRC-32C("123456789") = 0xE3069283.
        assert_eq!(!crc32c(0xFFFF_FFFF, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn format_and_commit() {
        let mut img = ApfsImage::format(4 << 20);
        let v = img.add_volume("Untitled", VolumeOptions::default());
        let d = img.mkdir(v, ROOT_DIR, "Photos");
        img.add_file(v, d, "a.txt", b"hello", Layout::Contiguous);
        img.commit();
        assert_eq!(&img.bytes()[32..36], b"NXSB");
        assert_eq!(fletcher64(&img.bytes()[..BLOCK]), u64::from_le_bytes(img.bytes()[..8].try_into().unwrap()));
    }
}
