//! An HFS+ / HFSX writer for tests, written from Apple's TN1150 ("HFS Plus
//! Volume Format") and the journal layout in xnu's `vfs_journal.h`, sharing
//! no code with `foundling-hfs`.
//!
//! It starts from a volume formatted by the real `mkfs.hfsplus` (three blank
//! 8 MiB volumes made by it are kept, compressed, in `fixtures/`; see
//! [`HfsImage::mkfs`] to make a fresh one) and then adds folders, files
//! (contiguous or fragmented, with resource forks, extents-overflow records,
//! macOS compression and hard links) and deletes them the way macOS does:
//!
//! - B-tree records are inserted in key order, and a full node is split
//!   into a fresh (zeroed) node. Deleting a record moves the records after
//!   it down and leaves the bytes past the new end of the node as they
//!   were, so the tail of the old contents stays in the node's slack. A node
//!   left empty is freed by its map bit only. Index nodes are rebuilt after
//!   each change.
//! - On a journaled volume every change is a transaction: the changed
//!   B-tree nodes, bitmap blocks and volume header are logged to the
//!   journal (block list header plus blocks, little-endian like an Intel
//!   Mac), and the journal is then marked fully checkpointed (start = end).
//!   Older transactions stay in the circular buffer until they're
//!   overwritten, as on a real volume.
//!
//! `fsck.hfsplus` must accept every image ([`fsck`]).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::hfs_fold::compare_folded;

/// The blank volumes kept in `fixtures/`, all 8 MiB with 4 KiB blocks,
/// formatted by `mkfs.hfsplus` (hfsprogs 540.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blank {
    /// `mkfs.hfsplus -J -v Mac`: journaled, case-insensitive (the Mac default).
    Journaled,
    /// `mkfs.hfsplus -v Mac`: no journal.
    Plain,
    /// `mkfs.hfsplus -J -s -v Mac`: HFSX, case-sensitive.
    CaseSensitive,
}

/// Where a file's blocks go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Contiguous,
    /// This many pieces, each after a one-block gap left free.
    Fragmented(u32),
}

/// macOS compression (decmpfs), as `ditto --hfsCompression` or afsctool
/// would store a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Type 3: zlib inside the attribute.
    ZlibInline,
    /// Type 4: zlib blocks in the resource fork.
    ZlibResource,
    /// Type 7: LZVN inside the attribute.
    LzvnInline,
    /// Type 8: LZVN blocks in the resource fork.
    LzvnResource,
    /// Type 12: claims LZFSE in the resource fork (the stream is junk; it
    /// is only for checking that the reader refuses it).
    LzfseResource,
}

impl Compression {
    pub fn decmpfs_type(self) -> u32 {
        match self {
            Self::ZlibInline => 3,
            Self::ZlibResource => 4,
            Self::LzvnInline => 7,
            Self::LzvnResource => 8,
            Self::LzfseResource => 12,
        }
    }
}

/// Everything about a new file.
#[derive(Debug, Clone, Copy)]
pub struct FileSpec<'a> {
    pub data: &'a [u8],
    pub rsrc: Option<&'a [u8]>,
    pub layout: Layout,
    pub compression: Option<Compression>,
}

impl<'a> FileSpec<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, rsrc: None, layout: Layout::Contiguous, compression: None }
    }
}

/// Seconds between 1904-01-01 (HFS) and 1970-01-01 (Unix).
pub const HFS_EPOCH_OFFSET: i64 = 2_082_844_800;

const VH: usize = 1024;
const FORK_ALLOC: usize = 112;
const FORK_EXT: usize = 192;
const FORK_CAT: usize = 272;
const FORK_ATTR: usize = 352;
const LEAF: u8 = 0xFF;
const INDEX: u8 = 0x00;
const PRIVATE_DIR: &str = "\0\0\0\0HFS+ Private Data";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Catalog,
    Extents,
    Attributes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rec {
    /// The key, with its 2-byte length.
    key: Vec<u8>,
    data: Vec<u8>,
}

impl Rec {
    fn len(&self) -> usize {
        self.key.len() + self.data.len()
    }
}

#[derive(Debug, Clone)]
struct Leaf {
    node: u32,
    recs: Vec<Rec>,
}

#[derive(Debug, Clone)]
struct Tree {
    kind: Kind,
    fork: usize,
    node_size: usize,
    total_nodes: u32,
    map: Vec<u8>,
    leaves: Vec<Leaf>,
    index_nodes: Vec<u32>,
    root: u32,
    depth: u16,
    variable_index_keys: bool,
    case_sensitive: bool,
}

impl Tree {
    fn cmp(&self, a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        let a = &a[2..];
        let b = &b[2..];
        match self.kind {
            Kind::Catalog => {
                let (pa, pb) = (be32(a, 0), be32(b, 0));
                pa.cmp(&pb).then_with(|| {
                    let na = units(&a[4..]);
                    let nb = units(&b[4..]);
                    if self.case_sensitive { na.cmp(&nb) } else { compare_folded(&na, &nb) }
                })
            }
            Kind::Extents => {
                // fileID, then fork type, then start block.
                (be32(a, 2), a[0], be32(a, 6)).cmp(&(be32(b, 2), b[0], be32(b, 6)))
            }
            Kind::Attributes => {
                let (fa, fb) = (be32(a, 2), be32(b, 2));
                fa.cmp(&fb)
                    .then_with(|| units(&a[10..]).cmp(&units(&b[10..])))
                    .then_with(|| be32(a, 6).cmp(&be32(b, 6)))
            }
        }
    }

    fn capacity(&self) -> usize {
        self.node_size - 14
    }

    fn alloc_node(&mut self) -> Option<u32> {
        for n in 1..self.total_nodes {
            let (byte, bit) = ((n / 8) as usize, 7 - (n % 8));
            if self.map[byte] & (1 << bit) == 0 {
                self.map[byte] |= 1 << bit;
                return Some(n);
            }
        }
        None
    }

    fn free_node(&mut self, n: u32) {
        let (byte, bit) = ((n / 8) as usize, 7 - (n % 8));
        self.map[byte] &= !(1 << bit);
    }

    fn free_count(&self) -> u32 {
        (0..self.total_nodes).filter(|&n| self.map[(n / 8) as usize] & (1 << (7 - n % 8)) == 0).count() as u32
    }
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}
fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}
/// A length-prefixed UTF-16BE string's units.
fn units(b: &[u8]) -> Vec<u16> {
    let n = be16(b, 0) as usize;
    (0..n).map(|i| be16(b, 2 + 2 * i)).collect()
}

/// A catalog key: parent and name.
pub fn catalog_key(parent: u32, name: &str) -> Vec<u8> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let mut k = Vec::with_capacity(8 + 2 * u.len());
    k.extend(((6 + 2 * u.len()) as u16).to_be_bytes());
    k.extend(parent.to_be_bytes());
    k.extend((u.len() as u16).to_be_bytes());
    for c in u {
        k.extend(c.to_be_bytes());
    }
    k
}

fn extents_key(fork_type: u8, file_id: u32, start: u32) -> Vec<u8> {
    let mut k = vec![0, 10, fork_type, 0];
    k.extend(file_id.to_be_bytes());
    k.extend(start.to_be_bytes());
    k
}

fn attr_key(file_id: u32, name: &str) -> Vec<u8> {
    let u: Vec<u16> = name.encode_utf16().collect();
    let mut k = Vec::new();
    k.extend(((12 + 2 * u.len()) as u16).to_be_bytes());
    k.extend([0, 0]);
    k.extend(file_id.to_be_bytes());
    k.extend(0u32.to_be_bytes());
    k.extend((u.len() as u16).to_be_bytes());
    for c in u {
        k.extend(c.to_be_bytes());
    }
    k
}

/// A fork's extents, in volume blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Fork {
    size: u64,
    extents: Vec<(u32, u32)>,
}

impl Fork {
    fn blocks(&self) -> u32 {
        self.extents.iter().map(|e| e.1).sum()
    }
    /// The 80-byte HFSPlusForkData with the first eight extents.
    fn encode(&self) -> [u8; 80] {
        let mut b = [0u8; 80];
        put64(&mut b, 0, self.size);
        put32(&mut b, 12, self.blocks());
        for (i, (s, n)) in self.extents.iter().take(8).enumerate() {
            put32(&mut b, 16 + 8 * i, *s);
            put32(&mut b, 20 + 8 * i, *n);
        }
        b
    }
}

#[derive(Debug, Clone)]
struct Node {
    parent: u32,
    name: String,
    is_dir: bool,
    data: Fork,
    rsrc: Fork,
    /// The private inode a hard link points to.
    link_to: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct Journal {
    /// Byte offset of the journal buffer in the volume.
    at: u64,
    size: u64,
    jhdr: u64,
    blhdr: u64,
    start: u64,
    end: u64,
    seq: u32,
    initialized: bool,
    jib_block: u32,
}

/// An HFS+ volume being written.
#[derive(Debug, Clone)]
pub struct HfsImage {
    img: Vec<u8>,
    bs: u64,
    total_blocks: u32,
    case_sensitive: bool,
    cat: Tree,
    ext: Tree,
    attr: Tree,
    nodes: HashMap<u32, Node>,
    journal: Option<Journal>,
    now: u32,
    private_dir: Option<u32>,
    /// Logged transactions, for tests that want to know.
    pub transactions: u32,
    /// Set by [`HfsImage::unplug`]: the metadata as it was then, and where
    /// the journal's pending transactions start.
    unplugged: Option<(BTreeMap<u64, Vec<u8>>, u64)>,
}

/// HFS+ seconds for a Unix time.
pub fn hfs_time(unix: i64) -> u32 {
    (unix + HFS_EPOCH_OFFSET) as u32
}

impl HfsImage {
    /// One of the blank volumes in `fixtures/`.
    pub fn blank(kind: Blank) -> Self {
        let z: &[u8] = match kind {
            Blank::Journaled => include_bytes!("../fixtures/hfsplus-journaled-8m.img.zz"),
            Blank::Plain => include_bytes!("../fixtures/hfsplus-plain-8m.img.zz"),
            Blank::CaseSensitive => include_bytes!("../fixtures/hfsx-journaled-8m.img.zz"),
        };
        Self::from_bytes(miniz_oxide::inflate::decompress_to_vec_zlib(z).unwrap())
    }

    /// Format a fresh `size`-byte volume with the real `mkfs.hfsplus` and
    /// these extra arguments (e.g. `["-J"]`), in `dir`. `None` without the tool.
    pub fn mkfs(dir: &Path, size: u64, args: &[&str]) -> Option<Self> {
        let tool = crate::find_tool("mkfs.hfsplus")?;
        let path = dir.join("mkfs-hfsplus.img");
        let f = std::fs::File::create(&path).ok()?;
        f.set_len(size).ok()?;
        drop(f);
        let out = std::process::Command::new(tool).args(args).args(["-v", "Mac"]).arg(&path).output().ok()?;
        assert!(out.status.success(), "mkfs.hfsplus: {}", String::from_utf8_lossy(&out.stderr));
        let bytes = std::fs::read(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        Some(Self::from_bytes(bytes))
    }

    /// Load a formatted volume (no files beyond what `mkfs.hfsplus` makes).
    pub fn from_bytes(img: Vec<u8>) -> Self {
        let vh = &img[VH..VH + 512];
        assert!(&vh[0..2] == b"H+" || &vh[0..2] == b"HX", "not HFS+");
        let bs = u64::from(be32(vh, 40));
        let total_blocks = be32(vh, 44);
        let jib = be32(vh, 12);
        let journaled = be32(vh, 4) & 0x2000 != 0;
        let now = be32(vh, 16);
        let mut s = Self {
            case_sensitive: false,
            bs,
            total_blocks,
            cat: Self::empty_tree(Kind::Catalog, FORK_CAT),
            ext: Self::empty_tree(Kind::Extents, FORK_EXT),
            attr: Self::empty_tree(Kind::Attributes, FORK_ATTR),
            img,
            nodes: HashMap::new(),
            journal: None,
            now,
            private_dir: None,
            transactions: 0,
            unplugged: None,
        };
        s.cat = s.load_tree(Kind::Catalog, FORK_CAT);
        s.ext = s.load_tree(Kind::Extents, FORK_EXT);
        s.attr = s.load_tree(Kind::Attributes, FORK_ATTR);
        s.case_sensitive = s.cat.case_sensitive;
        if journaled {
            let jo = u64::from(jib) * bs;
            let j = &s.img[jo as usize..];
            let at = be64(j, 36);
            let size = be64(j, 44);
            s.journal = Some(Journal {
                at,
                size,
                jhdr: 512,
                blhdr: 4096,
                start: 512,
                end: 512,
                seq: 1,
                initialized: false,
                jib_block: jib,
            });
        }
        // What mkfs made: the root and the journal's files.
        let mut found = Vec::new();
        for l in &s.cat.leaves {
            for r in &l.recs {
                let t = be16(&r.data, 0);
                if t == 1 || t == 2 {
                    let parent = be32(&r.key, 2);
                    let name = String::from_utf16(&units(&r.key[6..])).unwrap();
                    let id = be32(&r.data, 8);
                    found.push((
                        id,
                        Node {
                            parent,
                            name,
                            is_dir: t == 1,
                            data: Fork::default(),
                            rsrc: Fork::default(),
                            link_to: None,
                        },
                    ));
                }
            }
        }
        s.nodes.extend(found);
        s
    }

    fn empty_tree(kind: Kind, fork: usize) -> Tree {
        Tree {
            kind,
            fork,
            node_size: 4096,
            total_nodes: 0,
            map: Vec::new(),
            leaves: Vec::new(),
            index_nodes: Vec::new(),
            root: 0,
            depth: 0,
            variable_index_keys: false,
            case_sensitive: false,
        }
    }

    fn fork_of(&self, off: usize) -> Fork {
        let vh = &self.img[VH..VH + 512];
        let f = &vh[off..off + 80];
        let mut extents = Vec::new();
        for i in 0..8 {
            let (s, n) = (be32(f, 16 + 8 * i), be32(f, 20 + 8 * i));
            if n > 0 {
                extents.push((s, n));
            }
        }
        Fork { size: be64(f, 0), extents }
    }

    /// Volume byte offset of byte `pos` of a special file.
    fn file_offset(&self, fork: &Fork, pos: u64) -> u64 {
        let mut base = 0u64;
        for &(s, n) in &fork.extents {
            let len = u64::from(n) * self.bs;
            if pos < base + len {
                return u64::from(s) * self.bs + (pos - base);
            }
            base += len;
        }
        panic!("offset {pos} past the end of a special file");
    }

    fn node_bytes(&self, t: &Tree, n: u32) -> Vec<u8> {
        let fork = self.fork_of(t.fork);
        let mut out = vec![0u8; t.node_size];
        let mut done = 0usize;
        while done < t.node_size {
            let at = self.file_offset(&fork, u64::from(n) * t.node_size as u64 + done as u64) as usize;
            let k = (self.bs as usize - at % self.bs as usize).min(t.node_size - done);
            out[done..done + k].copy_from_slice(&self.img[at..at + k]);
            done += k;
        }
        out
    }

    fn put_node(&mut self, fork_off: usize, node_size: usize, n: u32, bytes: &[u8]) {
        let fork = self.fork_of(fork_off);
        let mut done = 0usize;
        while done < node_size {
            let at = self.file_offset(&fork, u64::from(n) * node_size as u64 + done as u64) as usize;
            let k = (self.bs as usize - at % self.bs as usize).min(node_size - done);
            self.img[at..at + k].copy_from_slice(&bytes[done..done + k]);
            done += k;
        }
    }

    fn load_tree(&self, kind: Kind, fork: usize) -> Tree {
        let mut t = Self::empty_tree(kind, fork);
        let f = self.fork_of(fork);
        if f.size == 0 {
            return t;
        }
        let first = self.file_offset(&f, 0) as usize;
        let h = &self.img[first + 14..first + 14 + 106];
        t.node_size = be16(h, 18) as usize;
        let hdr = self.node_bytes(&t, 0);
        let h = &hdr[14..14 + 106];
        t.depth = be16(h, 0);
        t.root = be32(h, 2);
        let first_leaf = be32(h, 10);
        t.total_nodes = be32(h, 22);
        t.case_sensitive = h[37] == 0xBC;
        t.variable_index_keys = be32(h, 38) & 4 != 0;
        // The map record: record 2.
        let map_off = be16(&hdr, t.node_size - 6) as usize;
        let map_end = be16(&hdr, t.node_size - 8) as usize;
        t.map = hdr[map_off..map_end].to_vec();
        let mut n = first_leaf;
        while n != 0 {
            let b = self.node_bytes(&t, n);
            let count = be16(&b, 10) as usize;
            let off = |i: usize| be16(&b, t.node_size - 2 * (i + 1)) as usize;
            let mut recs = Vec::new();
            for i in 0..count {
                let (a, e) = (off(i), off(i + 1));
                let kl = be16(&b, a) as usize + 2;
                recs.push(Rec { key: b[a..a + kl].to_vec(), data: b[a + kl..e].to_vec() });
            }
            t.leaves.push(Leaf { node: n, recs });
            n = be32(&b, 0);
        }
        // Index nodes: everything in use that isn't a leaf or the header.
        let leaves: Vec<u32> = t.leaves.iter().map(|l| l.node).collect();
        for n in 1..t.total_nodes {
            if t.map[(n / 8) as usize] & (1 << (7 - n % 8)) != 0 && !leaves.contains(&n) {
                t.index_nodes.push(n);
            }
        }
        t
    }

    pub fn root(&self) -> u32 {
        2
    }

    pub fn block_size(&self) -> u64 {
        self.bs
    }

    pub fn bytes(&self) -> &[u8] {
        &self.img
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.img
    }

    /// The clock for everything written from now on (Unix seconds, UTC).
    pub fn set_clock(&mut self, unix: i64) {
        self.now = hfs_time(unix);
    }

    /// Overwrite bytes directly (damage).
    pub fn poke(&mut self, at: usize, bytes: &[u8]) {
        self.img[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// The volume byte ranges of a file's data fork (or a link's inode's).
    pub fn data_ranges(&self, id: u32) -> Vec<(u64, u64)> {
        let n = &self.nodes[&id];
        let n = n.link_to.map_or(n, |i| &self.nodes[&i]);
        n.data.extents.iter().map(|&(s, c)| (u64::from(s) * self.bs, u64::from(c) * self.bs)).collect()
    }

    /// The volume byte ranges of a file's resource fork.
    pub fn rsrc_ranges(&self, id: u32) -> Vec<(u64, u64)> {
        let n = &self.nodes[&id];
        n.rsrc.extents.iter().map(|&(s, c)| (u64::from(s) * self.bs, u64::from(c) * self.bs)).collect()
    }

    /// Where the journal buffer is, if there is one: (offset, size).
    pub fn journal_buffer(&self) -> Option<(u64, u64)> {
        self.journal.map(|j| (j.at, j.size))
    }

    /// The catalog file's byte ranges on the volume.
    pub fn catalog_ranges(&self) -> Vec<(u64, u64)> {
        let f = self.fork_of(FORK_CAT);
        f.extents.iter().map(|&(s, c)| (u64::from(s) * self.bs, u64::from(c) * self.bs)).collect()
    }

    // ---- allocation ----

    fn bitmap_bit(&self, b: u32) -> (usize, u8) {
        let f = self.fork_of(FORK_ALLOC);
        let at = self.file_offset(&f, u64::from(b / 8)) as usize;
        (at, 1 << (7 - b % 8))
    }

    fn is_free(&self, b: u32) -> bool {
        let (at, m) = self.bitmap_bit(b);
        self.img[at] & m == 0
    }

    fn set_alloc(&mut self, b: u32, used: bool) {
        let (at, m) = self.bitmap_bit(b);
        if used {
            self.img[at] |= m;
        } else {
            self.img[at] &= !m;
        }
    }

    fn free_blocks(&self) -> u32 {
        (0..self.total_blocks).filter(|&b| self.is_free(b)).count() as u32
    }

    /// First run of up to `want` free blocks at or after `from`.
    fn find_run(&self, from: u32, want: u32, exact: bool) -> Option<(u32, u32)> {
        let mut b = from;
        while b < self.total_blocks {
            if !self.is_free(b) {
                b += 1;
                continue;
            }
            let mut n = 0;
            while b + n < self.total_blocks && n < want && self.is_free(b + n) {
                n += 1;
            }
            if !exact || n == want {
                return Some((b, n));
            }
            b += n;
        }
        None
    }

    fn allocate(&mut self, blocks: u32, layout: Layout) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        if blocks == 0 {
            return out;
        }
        let pieces = match layout {
            Layout::Contiguous => 1,
            Layout::Fragmented(k) => k.clamp(1, blocks),
        };
        let mut left = blocks;
        let mut from = 0;
        for p in 0..pieces {
            let want = if p + 1 == pieces { left } else { (blocks / pieces).max(1) };
            let mut got = 0;
            while got < want {
                let exact = layout == Layout::Contiguous && got == 0;
                let (s, n) = self
                    .find_run(from, want - got, exact)
                    .or_else(|| self.find_run(0, want - got, false))
                    .expect("volume full");
                for b in s..s + n {
                    self.set_alloc(b, true);
                }
                match out.last_mut() {
                    Some(l) if l.0 + l.1 == s => l.1 += n,
                    _ => out.push((s, n)),
                }
                got += n;
                from = s + n;
            }
            left -= want;
            // Leave a free block before the next piece.
            from += 1;
        }
        out
    }

    fn write_fork(&mut self, extents: &[(u32, u32)], data: &[u8]) {
        let mut pos = 0usize;
        for &(s, n) in extents {
            let at = (u64::from(s) * self.bs) as usize;
            let len = (u64::from(n) * self.bs) as usize;
            let k = len.min(data.len().saturating_sub(pos));
            self.img[at..at + k].copy_from_slice(&data[pos..pos + k]);
            // The rest of the last block is zeroed, as a fresh write would be.
            self.img[at + k..at + len].fill(0);
            pos += k;
        }
    }

    fn new_fork(&mut self, data: &[u8], layout: Layout) -> Fork {
        let blocks = (data.len() as u64).div_ceil(self.bs) as u32;
        let extents = self.allocate(blocks, layout);
        self.write_fork(&extents, data);
        Fork { size: data.len() as u64, extents }
    }

    // ---- B-tree editing ----

    fn tree_mut(&mut self, k: Kind) -> &mut Tree {
        match k {
            Kind::Catalog => &mut self.cat,
            Kind::Extents => &mut self.ext,
            Kind::Attributes => &mut self.attr,
        }
    }

    fn insert(&mut self, k: Kind, rec: Rec) {
        let t = self.tree_mut(k).clone();
        let mut t = t;
        if t.leaves.is_empty() {
            let n = self.alloc_tree_node(&mut t);
            self.put_node(t.fork, t.node_size, n, &vec![0u8; t.node_size]);
            t.leaves.push(Leaf { node: n, recs: Vec::new() });
        }
        // The last leaf whose first key isn't greater.
        let mut li = 0;
        for (i, l) in t.leaves.iter().enumerate() {
            if l.recs.first().is_some_and(|r| t.cmp(&r.key, &rec.key).is_le()) {
                li = i;
            }
        }
        let pos = t.leaves[li].recs.partition_point(|r| t.cmp(&r.key, &rec.key).is_lt());
        assert!(
            t.leaves[li].recs.get(pos).is_none_or(|r| t.cmp(&r.key, &rec.key).is_ne()),
            "duplicate key in {:?}",
            t.kind
        );
        t.leaves[li].recs.insert(pos, rec);
        let used = |l: &Leaf| l.recs.iter().map(|r| r.len() + 2).sum::<usize>() + 2;
        if used(&t.leaves[li]) > t.capacity() {
            // Split: the upper half goes to a fresh node.
            let n = self.alloc_tree_node(&mut t);
            self.put_node(t.fork, t.node_size, n, &vec![0u8; t.node_size]);
            let half = t.leaves[li].recs.len() / 2;
            let upper = t.leaves[li].recs.split_off(half);
            t.leaves.insert(li + 1, Leaf { node: n, recs: upper });
        }
        *self.tree_mut(k) = t;
        self.flush_tree(k);
    }

    fn find(&self, k: Kind, key: &[u8]) -> Option<(usize, usize)> {
        let t = match k {
            Kind::Catalog => &self.cat,
            Kind::Extents => &self.ext,
            Kind::Attributes => &self.attr,
        };
        for (li, l) in t.leaves.iter().enumerate() {
            if let Some(ri) = l.recs.iter().position(|r| t.cmp(&r.key, key).is_eq()) {
                return Some((li, ri));
            }
        }
        None
    }

    fn update(&mut self, k: Kind, key: &[u8], f: impl FnOnce(&mut Vec<u8>)) {
        let (li, ri) = self.find(k, key).unwrap_or_else(|| panic!("no record {key:?} in {k:?}"));
        f(&mut self.tree_mut(k).leaves[li].recs[ri].data);
        self.flush_tree(k);
    }

    fn remove(&mut self, k: Kind, key: &[u8]) {
        let (li, ri) = self.find(k, key).unwrap_or_else(|| panic!("no record {key:?} in {k:?}"));
        let t = self.tree_mut(k);
        t.leaves[li].recs.remove(ri);
        if t.leaves[li].recs.is_empty() {
            let n = t.leaves.remove(li).node;
            t.free_node(n);
        }
        self.flush_tree(k);
    }

    fn remove_where(&mut self, k: Kind, pred: impl Fn(&Rec) -> bool) {
        let t = self.tree_mut(k);
        let mut freed = Vec::new();
        for l in &mut t.leaves {
            l.recs.retain(|r| !pred(r));
            if l.recs.is_empty() {
                freed.push(l.node);
            }
        }
        t.leaves.retain(|l| !l.recs.is_empty());
        for n in freed {
            t.free_node(n);
        }
        self.flush_tree(k);
    }

    fn alloc_tree_node(&mut self, t: &mut Tree) -> u32 {
        if let Some(n) = t.alloc_node() {
            return n;
        }
        // Grow the tree file by its clump (or at least 8 nodes).
        let f = self.fork_of(t.fork);
        let add_bytes = (8 * t.node_size as u64).max(64 << 10);
        let add_blocks = (add_bytes / self.bs) as u32;
        let last = f.extents.last().copied().unwrap_or((0, 0));
        let mut ext = f.extents.clone();
        if (last.0 + last.1..last.0 + last.1 + add_blocks).all(|b| b < self.total_blocks && self.is_free(b)) {
            for b in last.0 + last.1..last.0 + last.1 + add_blocks {
                self.set_alloc(b, true);
            }
            ext.last_mut().unwrap().1 += add_blocks;
        } else {
            let more = self.allocate(add_blocks, Layout::Contiguous);
            ext.extend(more);
        }
        assert!(ext.len() <= 8, "special file too fragmented for this writer");
        let nf = Fork { size: f.size + u64::from(add_blocks) * self.bs, extents: ext };
        // Zero the new space.
        let old_blocks = f.blocks();
        let mut b = 0;
        for &(s, n) in &nf.extents {
            for k in 0..n {
                if b >= old_blocks {
                    let at = (u64::from(s + k) * self.bs) as usize;
                    self.img[at..at + self.bs as usize].fill(0);
                }
                b += 1;
            }
        }
        let enc = nf.encode();
        let clump = be32(&self.img, VH + t.fork + 8);
        self.img[VH + t.fork..VH + t.fork + 80].copy_from_slice(&enc);
        put32(&mut self.img, VH + t.fork + 8, clump);
        t.total_nodes = (nf.size / t.node_size as u64) as u32;
        t.map.resize(t.map.len().max(t.total_nodes.div_ceil(8) as usize), 0);
        t.alloc_node().expect("node after growing")
    }

    /// Write a tree's leaves, rebuild its index and header.
    fn flush_tree(&mut self, k: Kind) {
        let mut t = self.tree_mut(k).clone();
        let ns = t.node_size;
        // Leaves: descriptor, records, offsets. Bytes between the end of the
        // records and the offset table are left as they were.
        for i in 0..t.leaves.len() {
            let n = t.leaves[i].node;
            let mut b = self.node_bytes(&t, n);
            let next = t.leaves.get(i + 1).map_or(0, |l| l.node);
            let prev = if i == 0 { 0 } else { t.leaves[i - 1].node };
            put32(&mut b, 0, next);
            put32(&mut b, 4, prev);
            b[8] = LEAF;
            b[9] = 1;
            put16(&mut b, 10, t.leaves[i].recs.len() as u16);
            put16(&mut b, 12, 0);
            let mut at = 14usize;
            let count = t.leaves[i].recs.len();
            for (ri, r) in t.leaves[i].recs.iter().enumerate() {
                put16(&mut b, ns - 2 * (ri + 1), at as u16);
                b[at..at + r.key.len()].copy_from_slice(&r.key);
                b[at + r.key.len()..at + r.len()].copy_from_slice(&r.data);
                at += r.len();
            }
            put16(&mut b, ns - 2 * (count + 1), at as u16);
            self.put_node(t.fork, ns, n, &b);
        }
        // Index: free the old nodes, then build levels bottom up.
        for n in std::mem::take(&mut t.index_nodes) {
            t.free_node(n);
        }
        let mut level: Vec<(Vec<u8>, u32)> = t.leaves.iter().map(|l| (l.recs[0].key.clone(), l.node)).collect();
        let mut height = 1u8;
        while level.len() > 1 {
            height += 1;
            let mut groups: Vec<Vec<(Vec<u8>, u32)>> = vec![Vec::new()];
            let mut used = 2usize;
            for e in level {
                let key = if t.variable_index_keys {
                    e.0.clone()
                } else {
                    // Fixed-size index keys: padded to the maximum key length.
                    let mut kk = e.0.clone();
                    kk.resize(12, 0);
                    put16(&mut kk, 0, 10);
                    kk
                };
                let sz = key.len() + 4 + 2;
                if used + sz > t.capacity() && !groups.last().unwrap().is_empty() {
                    groups.push(Vec::new());
                    used = 2;
                }
                used += sz;
                groups.last_mut().unwrap().push((key, e.1));
            }
            let mut next = Vec::new();
            let mut nodes = Vec::new();
            for g in &groups {
                let n = self.alloc_tree_node(&mut t);
                nodes.push(n);
                next.push((g[0].0.clone(), n));
            }
            for (gi, g) in groups.iter().enumerate() {
                let mut b = vec![0u8; ns];
                put32(&mut b, 0, nodes.get(gi + 1).copied().unwrap_or(0));
                put32(&mut b, 4, if gi == 0 { 0 } else { nodes[gi - 1] });
                b[8] = INDEX;
                b[9] = height;
                put16(&mut b, 10, g.len() as u16);
                let mut at = 14;
                for (ri, (key, child)) in g.iter().enumerate() {
                    put16(&mut b, ns - 2 * (ri + 1), at as u16);
                    b[at..at + key.len()].copy_from_slice(key);
                    put32(&mut b, at + key.len(), *child);
                    at += key.len() + 4;
                }
                put16(&mut b, ns - 2 * (g.len() + 1), at as u16);
                self.put_node(t.fork, ns, nodes[gi], &b);
            }
            t.index_nodes.extend(&nodes);
            level = next;
        }
        t.root = level.first().map_or(0, |e| e.1);
        t.depth = if t.leaves.is_empty() { 0 } else { u16::from(height) };
        // Header node.
        let mut h = self.node_bytes(&t, 0);
        let leaf_records: usize = t.leaves.iter().map(|l| l.recs.len()).sum();
        put16(&mut h, 14, t.depth);
        put32(&mut h, 16, t.root);
        put32(&mut h, 20, leaf_records as u32);
        put32(&mut h, 24, t.leaves.first().map_or(0, |l| l.node));
        put32(&mut h, 28, t.leaves.last().map_or(0, |l| l.node));
        put32(&mut h, 36, t.total_nodes);
        put32(&mut h, 40, t.free_count());
        let map_off = be16(&h, ns - 6) as usize;
        let map_end = be16(&h, ns - 8) as usize;
        assert!(t.map.len() <= map_end - map_off, "node map too big for the header node");
        h[map_off..map_off + t.map.len()].copy_from_slice(&t.map);
        self.put_node(t.fork, ns, 0, &h);
        // macOS erases nodes it frees (the volume's "unused node fix"
        // attribute promises it, and fsck_hfs checks it).
        let zero = vec![0u8; ns];
        for n in 1..t.total_nodes {
            if t.map[(n / 8) as usize] & (1 << (7 - n % 8)) == 0 && self.node_bytes(&t, n) != zero {
                self.put_node(t.fork, ns, n, &zero);
            }
        }
        *self.tree_mut(k) = t;
    }

    /// Whether the catalog record of `parent`/`name` is the last record of
    /// its leaf node (deleting it then leaves it whole in the node's slack).
    pub fn is_last_in_node(&self, parent: u32, name: &str) -> bool {
        let key = catalog_key(parent, name);
        self.find(Kind::Catalog, &key).is_some_and(|(li, ri)| ri + 1 == self.cat.leaves[li].recs.len())
    }

    /// The id of the file or folder `name` in `parent`.
    pub fn lookup(&self, parent: u32, name: &str) -> Option<u32> {
        self.nodes.iter().find(|(_, n)| n.parent == parent && n.name == name).map(|(k, _)| *k)
    }

    // ---- volume header ----

    fn vh_add(&mut self, off: usize, delta: i64) {
        let v = i64::from(be32(&self.img, VH + off)) + delta;
        put32(&mut self.img, VH + off, v as u32);
    }

    fn next_id(&mut self) -> u32 {
        let id = be32(&self.img, VH + 64);
        put32(&mut self.img, VH + 64, id + 1);
        id
    }

    fn finish_header(&mut self) {
        let free = self.free_blocks();
        put32(&mut self.img, VH + 48, free);
        put32(&mut self.img, VH + 20, self.now);
        self.vh_add(68, 1);
        // The alternate header, 1024 bytes before the end of the volume.
        let alt = (u64::from(self.total_blocks) * self.bs - 1024) as usize;
        let vh = self.img[VH..VH + 512].to_vec();
        self.img[alt..alt + 512].copy_from_slice(&vh);
    }

    // ---- catalog records ----

    fn bsd(owner_flags: u8, mode: u16, special: u32) -> [u8; 16] {
        let mut b = [0u8; 16];
        put32(&mut b, 0, 501);
        put32(&mut b, 4, 20);
        b[9] = owner_flags;
        put16(&mut b, 10, mode);
        put32(&mut b, 12, special);
        b
    }

    fn folder_record(&self, id: u32) -> Vec<u8> {
        let mut d = vec![0u8; 88];
        put16(&mut d, 0, 1);
        put16(&mut d, 2, 0);
        put32(&mut d, 8, id);
        for o in [12, 16, 20, 24] {
            put32(&mut d, o, self.now);
        }
        d[32..48].copy_from_slice(&Self::bsd(0, 0o040755, 0));
        if self.case_sensitive {
            put16(&mut d, 2, 0x10);
        }
        d
    }

    /// HFSX folders count their subfolders.
    fn count_subfolder(&mut self, id: u32, delta: i64) {
        if !self.case_sensitive {
            return;
        }
        let n = self.nodes[&id].clone();
        self.update(Kind::Catalog, &catalog_key(n.parent, &n.name), |d| {
            let v = i64::from(be32(d, 84)) + delta;
            put32(d, 84, v as u32);
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn file_record(
        &self,
        id: u32,
        flags: u16,
        data: &Fork,
        rsrc: &Fork,
        owner_flags: u8,
        type_creator: Option<(&[u8; 4], &[u8; 4])>,
        special: u32,
    ) -> Vec<u8> {
        let mut d = vec![0u8; 248];
        put16(&mut d, 0, 2);
        put16(&mut d, 2, flags | 0x2);
        put32(&mut d, 8, id);
        for o in [12, 16, 20, 24] {
            put32(&mut d, o, self.now);
        }
        d[32..48].copy_from_slice(&Self::bsd(owner_flags, 0o100644, special));
        if let Some((t, c)) = type_creator {
            d[48..52].copy_from_slice(t);
            d[52..56].copy_from_slice(c);
        }
        d[88..168].copy_from_slice(&data.encode());
        d[168..248].copy_from_slice(&rsrc.encode());
        d
    }

    fn thread(kind: u16, parent: u32, name: &str) -> Vec<u8> {
        let mut d = vec![0u8; 4];
        put16(&mut d, 0, kind);
        d.extend(parent.to_be_bytes());
        let k = catalog_key(0, name);
        d.extend(&k[6..]);
        d
    }

    /// Change a folder's child count and content date.
    fn touch_folder(&mut self, id: u32, delta: i64) {
        let n = self.nodes[&id].clone();
        let key = catalog_key(n.parent, &n.name);
        let now = self.now;
        self.update(Kind::Catalog, &key, |d| {
            let v = i64::from(be32(d, 4)) + delta;
            put32(d, 4, v as u32);
            put32(d, 16, now);
            put32(d, 20, now);
        });
    }

    fn overflow(&mut self, fork_type: u8, id: u32, fork: &Fork) {
        let mut start: u32 = fork.extents.iter().take(8).map(|e| e.1).sum();
        for chunk in fork.extents[8.min(fork.extents.len())..].chunks(8) {
            let mut d = vec![0u8; 64];
            for (i, (s, n)) in chunk.iter().enumerate() {
                put32(&mut d, 8 * i, *s);
                put32(&mut d, 8 * i + 4, *n);
            }
            self.insert(Kind::Extents, Rec { key: extents_key(fork_type, id, start), data: d });
            start += chunk.iter().map(|e| e.1).sum::<u32>();
        }
    }

    // ---- operations ----

    /// Run `f` as one transaction (journaled volumes log what it changed).
    fn transaction<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.metadata_units();
        let r = f(self);
        self.finish_header();
        if self.journal.is_some() {
            let after = self.metadata_units();
            let changed: Vec<(u64, Vec<u8>)> =
                after.into_iter().filter(|(at, bytes)| before.get(at) != Some(bytes)).collect();
            self.log(changed);
        }
        r
    }

    /// From now on, act as if the drive is pulled out before macOS writes
    /// the journal's transactions home: [`Self::unplugged_bytes`] has them
    /// only in the journal (file data still goes straight home).
    pub fn unplug(&mut self) {
        let start = self.journal.expect("unplug needs a journaled volume").end;
        self.unplugged = Some((self.metadata_units(), start));
    }

    /// The volume as a drive pulled out after [`Self::unplug`] would hold
    /// it: metadata blocks as they were at the unplug, the changes since
    /// only in the journal, which says they're still to be replayed.
    pub fn unplugged_bytes(&self) -> Vec<u8> {
        let (units, start) = self.unplugged.as_ref().expect("unplug first");
        let mut img = self.img.clone();
        for (at, b) in units {
            img[*at as usize..*at as usize + b.len()].copy_from_slice(b);
        }
        let j = self.journal.unwrap();
        let h = j.at as usize;
        img[h + 8..h + 16].copy_from_slice(&start.to_le_bytes());
        img[h + 36..h + 40].fill(0);
        let ck = journal_checksum(&img[h..h + 44]);
        img[h + 36..h + 40].copy_from_slice(&ck.to_le_bytes());
        img
    }

    /// Every metadata unit by volume offset: tree nodes, bitmap blocks and
    /// the volume header's block.
    fn metadata_units(&self) -> BTreeMap<u64, Vec<u8>> {
        let mut m = BTreeMap::new();
        for t in [&self.cat, &self.ext, &self.attr] {
            let f = self.fork_of(t.fork);
            if f.size == 0 {
                continue;
            }
            for n in 0..(f.size / t.node_size as u64) as u32 {
                let at = self.file_offset(&f, u64::from(n) * t.node_size as u64);
                m.insert(at, self.node_bytes(t, n));
            }
        }
        let f = self.fork_of(FORK_ALLOC);
        for &(s, c) in &f.extents {
            for b in s..s + c {
                let at = u64::from(b) * self.bs;
                m.insert(at, self.img[at as usize..(at + self.bs) as usize].to_vec());
            }
        }
        m.insert(0, self.img[0..self.bs as usize].to_vec());
        m
    }

    fn log(&mut self, blocks: Vec<(u64, Vec<u8>)>) {
        let Some(mut j) = self.journal else { return };
        if !j.initialized {
            j.initialized = true;
            // The journal is set up now: clear "needs init" in the info block.
            let at = (u64::from(j.jib_block) * self.bs) as usize;
            let flags = be32(&self.img, at) & !4;
            put32(&mut self.img, at, flags);
        }
        let data: u64 = blocks.iter().map(|b| b.1.len() as u64).sum();
        let total = j.blhdr + data;
        if total > j.size - j.jhdr {
            return;
        }
        if j.end + total > j.size {
            j.end = j.jhdr;
        }
        let mut hdr = vec![0u8; j.blhdr as usize];
        let le16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
        let le32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let le64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        le16(&mut hdr, 0, (j.blhdr / 16 - 1) as u16);
        le16(&mut hdr, 2, blocks.len() as u16 + 1);
        le32(&mut hdr, 4, total as u32);
        le32(&mut hdr, 12, 2); // first block list header of the transaction
        le64(&mut hdr, 16, 0xdead_c0de);
        le32(&mut hdr, 28, j.seq);
        for (i, (at, b)) in blocks.iter().enumerate() {
            let o = 16 + 16 * (i + 1);
            le64(&mut hdr, o, at / 512);
            le32(&mut hdr, o + 8, b.len() as u32);
        }
        let ck = journal_checksum(&hdr[..32]);
        le32(&mut hdr, 8, ck);
        let mut pos = (j.at + j.end) as usize;
        self.img[pos..pos + hdr.len()].copy_from_slice(&hdr);
        pos += hdr.len();
        for (_, b) in &blocks {
            self.img[pos..pos + b.len()].copy_from_slice(b);
            pos += b.len();
        }
        j.end += total;
        j.start = j.end;
        j.seq += 1;
        // The journal header: everything checkpointed.
        let mut h = vec![0u8; 48];
        le32(&mut h, 0, 0x4a4e_4c78);
        le32(&mut h, 4, 0x1234_5678);
        le64(&mut h, 8, j.start);
        le64(&mut h, 16, j.end);
        le64(&mut h, 24, j.size);
        le32(&mut h, 32, j.blhdr as u32);
        le32(&mut h, 40, j.jhdr as u32);
        le32(&mut h, 44, j.seq);
        let ck = journal_checksum(&h[..44]);
        le32(&mut h, 36, ck);
        let at = j.at as usize;
        self.img[at..at + 48].copy_from_slice(&h);
        self.journal = Some(j);
        self.transactions += 1;
    }

    /// Make a folder.
    pub fn mkdir(&mut self, parent: u32, name: &str) -> u32 {
        self.transaction(|s| {
            let id = s.next_id();
            let rec = s.folder_record(id);
            s.insert(Kind::Catalog, Rec { key: catalog_key(parent, name), data: rec });
            s.insert(Kind::Catalog, Rec { key: catalog_key(id, ""), data: Self::thread(3, parent, name) });
            s.nodes.insert(
                id,
                Node {
                    parent,
                    name: name.into(),
                    is_dir: true,
                    data: Fork::default(),
                    rsrc: Fork::default(),
                    link_to: None,
                },
            );
            s.touch_folder(parent, 1);
            s.count_subfolder(parent, 1);
            s.vh_add(36, 1);
            id
        })
    }

    pub fn add_file(&mut self, parent: u32, name: &str, data: &[u8], layout: Layout) -> u32 {
        self.add_file_with(parent, name, FileSpec { layout, ..FileSpec::new(data) })
    }

    pub fn add_file_with(&mut self, parent: u32, name: &str, spec: FileSpec<'_>) -> u32 {
        self.transaction(|s| {
            let id = s.next_id();
            let (data, rsrc, xattr) = match spec.compression {
                None => (spec.data.to_vec(), spec.rsrc.map(<[u8]>::to_vec), None),
                Some(c) => {
                    let (inline, rsrc) = compress(c, spec.data);
                    let mut x = b"fpmc".to_vec();
                    x.extend(c.decmpfs_type().to_le_bytes());
                    x.extend((spec.data.len() as u64).to_le_bytes());
                    x.extend(inline);
                    (Vec::new(), rsrc, Some(x))
                }
            };
            let dfork = s.new_fork(&data, spec.layout);
            let rfork = match &rsrc {
                Some(r) => s.new_fork(r, spec.layout),
                None => Fork::default(),
            };
            let flags = if xattr.is_some() { 0x4 } else { 0 };
            let owner = if xattr.is_some() { 0x20 } else { 0 };
            let rec = s.file_record(id, flags, &dfork, &rfork, owner, None, 0);
            s.insert(Kind::Catalog, Rec { key: catalog_key(parent, name), data: rec });
            s.insert(Kind::Catalog, Rec { key: catalog_key(id, ""), data: Self::thread(4, parent, name) });
            s.overflow(0x00, id, &dfork);
            s.overflow(0xFF, id, &rfork);
            if let Some(x) = xattr {
                s.set_xattr(id, "com.apple.decmpfs", &x);
            }
            s.nodes
                .insert(id, Node { parent, name: name.into(), is_dir: false, data: dfork, rsrc: rfork, link_to: None });
            s.touch_folder(parent, 1);
            s.vh_add(32, 1);
            id
        })
    }

    /// An inline extended attribute.
    fn set_xattr(&mut self, id: u32, name: &str, value: &[u8]) {
        assert!(value.len() <= 3802, "inline attributes are at most 3802 bytes");
        let mut d = vec![0u8; 16];
        put32(&mut d, 0, 0x10);
        put32(&mut d, 12, value.len() as u32);
        d.extend(value);
        if d.len() % 2 == 1 {
            d.push(0);
        }
        self.insert(Kind::Attributes, Rec { key: attr_key(id, name), data: d });
    }

    /// Give `file` another name `name` in `parent` (a hard link). The first
    /// link moves the file into the private metadata folder as `iNode<id>`.
    pub fn hard_link(&mut self, file: u32, parent: u32, name: &str) -> u32 {
        self.transaction(|s| {
            let pd = match s.private_dir {
                Some(p) => p,
                None => {
                    let id = s.next_id();
                    let mut rec = s.folder_record(id);
                    // No permissions, like xnu makes it.
                    put16(&mut rec, 42, 0o040000);
                    s.insert(Kind::Catalog, Rec { key: catalog_key(2, PRIVATE_DIR), data: rec });
                    s.insert(Kind::Catalog, Rec { key: catalog_key(id, ""), data: Self::thread(3, 2, PRIVATE_DIR) });
                    s.nodes.insert(
                        id,
                        Node {
                            parent: 2,
                            name: PRIVATE_DIR.into(),
                            is_dir: true,
                            data: Fork::default(),
                            rsrc: Fork::default(),
                            link_to: None,
                        },
                    );
                    s.touch_folder(2, 1);
                    s.count_subfolder(2, 1);
                    s.vh_add(36, 1);
                    s.private_dir = Some(id);
                    id
                }
            };
            let target = s.nodes[&file].clone();
            let inode = match target.link_to {
                Some(i) => i,
                // Already an inode.
                None if target.parent == pd => file,
                None => {
                    // Move the file to iNode<id>, then put a link where it was.
                    let iname = format!("iNode{file}");
                    let key = catalog_key(target.parent, &target.name);
                    let (li, ri) = s.find(Kind::Catalog, &key).unwrap();
                    let mut rec = s.cat.leaves[li].recs[ri].data.clone();
                    s.remove(Kind::Catalog, &key);
                    s.remove(Kind::Catalog, &catalog_key(file, ""));
                    put32(&mut rec, 44, 0); // link count, counted up by each link
                    s.insert(Kind::Catalog, Rec { key: catalog_key(pd, &iname), data: rec });
                    s.insert(Kind::Catalog, Rec { key: catalog_key(file, ""), data: Self::thread(4, pd, &iname) });
                    s.touch_folder(pd, 1);
                    s.touch_folder(target.parent, -1);
                    let mut inode = target.clone();
                    inode.parent = pd;
                    inode.name = iname;
                    s.nodes.insert(file, inode);
                    // The original name becomes a link too.
                    s.add_link(file, target.parent, &target.name);
                    file
                }
            };
            let id = s.add_link(inode, parent, name);
            s.relink(inode);
            id
        })
    }

    /// Hard links form a chain (macOS 10.5 and later): each link's record
    /// keeps the previous and next link's id where a file's owner and group
    /// would be, and the inode keeps the first link's id (in `reserved1`).
    fn relink(&mut self, inode: u32) {
        let links = self.links(inode);
        for (i, &l) in links.iter().enumerate() {
            let prev = if i == 0 { 0 } else { links[i - 1] };
            let next = links.get(i + 1).copied().unwrap_or(0);
            let n = self.nodes[&l].clone();
            self.update(Kind::Catalog, &catalog_key(n.parent, &n.name), |d| {
                let f = be16(d, 2) | 0x20;
                put16(d, 2, f);
                put32(d, 32, prev);
                put32(d, 36, next);
            });
        }
        let i = self.nodes[&inode].clone();
        let first = links.first().copied().unwrap_or(0);
        self.update(Kind::Catalog, &catalog_key(i.parent, &i.name), |d| {
            let f = be16(d, 2) | 0x20;
            put16(d, 2, f);
            put32(d, 4, first);
        });
    }

    /// The links to an inode made by [`Self::hard_link`] (after the first
    /// link, the id the file had names its inode, and its original name is
    /// one of these links).
    pub fn links(&self, inode: u32) -> Vec<u32> {
        let mut v: Vec<u32> = self.nodes.iter().filter(|(_, n)| n.link_to == Some(inode)).map(|(k, _)| *k).collect();
        v.sort_unstable();
        v
    }

    fn add_link(&mut self, inode: u32, parent: u32, name: &str) -> u32 {
        let id = self.next_id();
        let rec = self.file_record(id, 0, &Fork::default(), &Fork::default(), 0, Some((b"hlnk", b"hfs+")), inode);
        self.insert(Kind::Catalog, Rec { key: catalog_key(parent, name), data: rec });
        self.insert(Kind::Catalog, Rec { key: catalog_key(id, ""), data: Self::thread(4, parent, name) });
        self.nodes.insert(
            id,
            Node {
                parent,
                name: name.into(),
                is_dir: false,
                data: Fork::default(),
                rsrc: Fork::default(),
                link_to: Some(inode),
            },
        );
        self.touch_folder(parent, 1);
        self.vh_add(32, 1);
        // One more link to the inode.
        let i = self.nodes[&inode].clone();
        self.update(Kind::Catalog, &catalog_key(i.parent, &i.name), |d| {
            let v = be32(d, 44) + 1;
            put32(d, 44, v);
        });
        id
    }

    /// Delete a file or a folder with everything in it, as emptying the
    /// Trash does.
    pub fn delete(&mut self, id: u32) {
        self.transaction(|s| s.delete_inner(id));
    }

    fn delete_inner(&mut self, id: u32) {
        let n = self.nodes[&id].clone();
        if n.is_dir {
            let kids: Vec<u32> = self.nodes.iter().filter(|(_, c)| c.parent == id).map(|(k, _)| *k).collect();
            let mut kids = kids;
            kids.sort_unstable();
            for k in kids {
                self.delete_inner(k);
            }
        }
        self.remove(Kind::Catalog, &catalog_key(n.parent, &n.name));
        self.remove(Kind::Catalog, &catalog_key(id, ""));
        self.remove_where(Kind::Attributes, |r| be32(&r.key, 4) == id);
        self.remove_where(Kind::Extents, |r| be32(&r.key, 4) == id);
        if let Some(inode) = n.link_to {
            // One link fewer; the last one takes the inode with it.
            let i = self.nodes[&inode].clone();
            let key = catalog_key(i.parent, &i.name);
            let (li, ri) = self.find(Kind::Catalog, &key).unwrap();
            let count = be32(&self.cat.leaves[li].recs[ri].data, 44);
            if count <= 1 {
                self.nodes.remove(&id);
                self.delete_inner(inode);
                self.nodes.insert(id, n.clone());
            } else {
                self.update(Kind::Catalog, &key, |d| put32(d, 44, count - 1));
                self.nodes.remove(&id);
                self.relink(inode);
                self.nodes.insert(id, n.clone());
            }
        }
        for f in [&n.data, &n.rsrc] {
            for &(s, c) in &f.extents {
                for b in s..s + c {
                    self.set_alloc(b, false);
                }
            }
        }
        self.nodes.remove(&id);
        if self.nodes.contains_key(&n.parent) {
            self.touch_folder(n.parent, -1);
            if n.is_dir {
                self.count_subfolder(n.parent, -1);
            }
        }
        self.vh_add(if n.is_dir { 36 } else { 32 }, -1);
    }
}

/// xnu's journal checksum.
pub fn journal_checksum(b: &[u8]) -> u32 {
    let mut ck: i32 = 0;
    for &x in b {
        ck = (ck << 8) ^ ck.wrapping_add(i32::from(x));
    }
    !(ck as u32)
}

/// A minimal LZVN encoder: literals only (`1110LLLL` / `11100000 L8`), and
/// a run of a repeated byte as one literal plus small-distance matches.
pub fn lzvn_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut lits: Vec<u8> = Vec::new();
    let flush = |out: &mut Vec<u8>, lits: &mut Vec<u8>| {
        for part in lits.chunks(271) {
            if part.len() < 16 {
                out.push(0xE0 | part.len() as u8);
            } else {
                out.push(0xE0);
                out.push((part.len() - 16) as u8);
            }
            out.extend(part);
        }
        lits.clear();
    };
    while i < data.len() {
        // A run of the same byte: one literal, then matches at distance 1.
        let mut run = 1;
        while i + run < data.len() && data[i + run] == data[i] && run < 4096 {
            run += 1;
        }
        if run >= 12 {
            lits.push(data[i]);
            flush(&mut out, &mut lits);
            let mut left = run - 1;
            // First match: small distance form with distance 1, length 3..10.
            let m = left.min(10);
            out.push(((m - 3) as u8) << 3);
            out.push(1);
            left -= m;
            // Then match-only ops at the previous distance.
            while left > 0 {
                if left >= 16 {
                    let m = left.min(271);
                    out.push(0xF0);
                    out.push((m - 16) as u8);
                    left -= m;
                } else {
                    out.push(0xF0 | left as u8);
                    left = 0;
                }
            }
            i += run;
        } else {
            lits.push(data[i]);
            i += 1;
        }
    }
    flush(&mut out, &mut lits);
    out.extend([0x06, 0, 0, 0, 0, 0, 0, 0]);
    out
}

/// Compress `data` the way decmpfs stores it: the bytes kept in the
/// attribute after its header, and the resource fork, if any.
fn compress(c: Compression, data: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    const BLOCK: usize = 64 << 10;
    match c {
        Compression::ZlibInline => (miniz_oxide::deflate::compress_to_vec_zlib(data, 6), None),
        Compression::LzvnInline => (lzvn_encode(data), None),
        Compression::ZlibResource => {
            let blocks: Vec<Vec<u8>> =
                data.chunks(BLOCK).map(|b| miniz_oxide::deflate::compress_to_vec_zlib(b, 6)).collect();
            // A resource fork: header (data at 0x100), then the data: its
            // length, the block count and table, the blocks; then a map.
            let table = 4 + 8 * blocks.len();
            let mut body = Vec::new();
            body.extend((blocks.len() as u32).to_le_bytes());
            let mut at = table;
            for b in &blocks {
                body.extend((at as u32).to_le_bytes());
                body.extend((b.len() as u32).to_le_bytes());
                at += b.len();
            }
            for b in &blocks {
                body.extend(b);
            }
            let mut r = vec![0u8; 0x100];
            let data_len = body.len() as u32 + 4;
            put32(&mut r, 0, 0x100);
            put32(&mut r, 4, 0x100 + data_len);
            put32(&mut r, 8, data_len);
            put32(&mut r, 12, 50);
            r.extend((body.len() as u32).to_be_bytes());
            r.extend(body);
            // A minimal resource map ('cmpf' type, one resource).
            let mut map = vec![0u8; 50];
            map[0..16].copy_from_slice(&r[0..16]);
            put16(&mut map, 24, 28);
            put16(&mut map, 26, 50);
            r.extend(map);
            (Vec::new(), Some(r))
        }
        Compression::LzvnResource => {
            let blocks: Vec<Vec<u8>> = data.chunks(BLOCK).map(lzvn_encode).collect();
            let mut r = Vec::new();
            let mut at = 4 * (blocks.len() + 1);
            r.extend((at as u32).to_le_bytes());
            for b in &blocks {
                at += b.len();
                r.extend((at as u32).to_le_bytes());
            }
            for b in &blocks {
                r.extend(b);
            }
            (Vec::new(), Some(r))
        }
        Compression::LzfseResource => (Vec::new(), Some(b"bvx2 not really lzfse".to_vec())),
    }
}

/// Check an image with the real `fsck.hfsplus`: `None` without the tool.
///
/// A journaled volume is checked with `-f -y` on a copy, which must come
/// out unchanged: in `-n` mode `fsck.hfsplus` 540.1 reports every journaled
/// volume (even one fresh from `mkfs.hfsplus`) as needing a minor volume
/// header repair, since it can't open the journal for writing.
pub fn fsck(dir: &Path, img: &[u8]) -> Option<Result<(), String>> {
    let tool = crate::find_tool("fsck.hfsplus")?;
    let path = dir.join("fsck-hfsplus.img");
    std::fs::write(&path, img).ok()?;
    let journaled = be32(img, VH + 4) & 0x2000 != 0;
    let flag = if journaled { "-y" } else { "-n" };
    let out = std::process::Command::new(tool).args(["-f", flag]).arg(&path).output().ok()?;
    let after = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() || !text.contains("appears to be OK") {
        return Some(Err(text));
    }
    if after != img {
        return Some(Err(format!("fsck changed the image:\n{text}")));
    }
    Some(Ok(()))
}

/// GPT partition type of HFS+ volumes.
pub const GPT_HFS: &str = "48465300-0000-11AA-AA11-00306543ECAC";
/// GPT partition type of APFS containers.
pub const GPT_APFS: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";

/// `vol` as the one partition (of GPT type `type_guid`) of a disk with a
/// GUID partition table, starting at 1 MiB, the way macOS's Disk Utility
/// lays out an external drive (minus the EFI partition).
pub fn gpt_disk(vol: &[u8], type_guid: &str) -> Vec<u8> {
    let start = 2048u64;
    let sectors = start + (vol.len() as u64).div_ceil(512) + 34;
    let mut d = vec![0u8; (sectors * 512) as usize];
    d[(start * 512) as usize..(start * 512) as usize + vol.len()].copy_from_slice(vol);
    // Protective MBR.
    d[446 + 4] = 0xEE;
    d[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    d[446 + 12..446 + 16].copy_from_slice(&((sectors - 1).min(u64::from(u32::MAX)) as u32).to_le_bytes());
    d[510] = 0x55;
    d[511] = 0xAA;
    let guid = |s: &str| -> [u8; 16] {
        let h: String = s.chars().filter(|c| *c != '-').collect();
        let b: Vec<u8> = (0..16).map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap()).collect();
        let mut g = [0u8; 16];
        g[0..4].copy_from_slice(&[b[3], b[2], b[1], b[0]]);
        g[4..6].copy_from_slice(&[b[5], b[4]]);
        g[6..8].copy_from_slice(&[b[7], b[6]]);
        g[8..16].copy_from_slice(&b[8..16]);
        g
    };
    let mut entries = vec![0u8; 128 * 128];
    entries[0..16].copy_from_slice(&guid(type_guid));
    entries[16..32].copy_from_slice(&guid("5A2B6C1D-0E3F-4A5B-8C7D-9E0F1A2B3C4D"));
    entries[32..40].copy_from_slice(&start.to_le_bytes());
    entries[40..48].copy_from_slice(&(start + (vol.len() as u64).div_ceil(512) - 1).to_le_bytes());
    for (i, c) in "Untitled".encode_utf16().enumerate() {
        entries[56 + 2 * i..58 + 2 * i].copy_from_slice(&c.to_le_bytes());
    }
    let last = sectors - 1;
    let header = |at_lba: u64, other: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&at_lba.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(last - 33).to_le_bytes());
        h[56..72].copy_from_slice(&guid("0F1E2D3C-4B5A-6978-8796-A5B4C3D2E1F0"));
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32fast::hash(&entries).to_le_bytes());
        let c = crc32fast::hash(&h);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        h
    };
    let primary = header(1, last, 2);
    let backup = header(last, 1, last - 32);
    d[512..512 + 92].copy_from_slice(&primary);
    d[1024..1024 + entries.len()].copy_from_slice(&entries);
    let b = ((last - 32) * 512) as usize;
    d[b..b + entries.len()].copy_from_slice(&entries);
    d[(last * 512) as usize..(last * 512) as usize + 92].copy_from_slice(&backup);
    d
}
