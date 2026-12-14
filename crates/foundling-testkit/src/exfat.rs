//! An exFAT image builder that can delete, overwrite and quick-format.
//!
//! ```
//! use foundling_testkit::exfat::{ExfatImage, Layout};
//! let mut img = ExfatImage::format(8 << 20, 4096, "CARD");
//! let dcim = img.mkdir(img.root(), "DCIM", 1);
//! let photo = img.add_file(dcim, "IMG_0001.JPG", &[1, 2, 3], Layout::Contiguous);
//! img.delete(photo);
//! img.quick_format();
//! let bytes = img.into_bytes();
//! assert_eq!(&bytes[3..11], b"EXFAT   ");
//! ```

const BPS: u64 = 512;
const ENTRY: usize = 32;

/// A file or folder handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node(usize);

/// Where a file's data goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// First-fit contiguous run, flagged `NoFatChain` (no FAT entries written).
    Contiguous,
    /// Contiguous at a specific cluster, flagged `NoFatChain`.
    ContiguousAt(u32),
    /// Exactly these clusters, linked through the FAT (fragmented files).
    Chain(Vec<u32>),
}

/// What `delete` does to a FAT chain. Implementations differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletePolicy {
    /// Only the bitmap is freed; FAT entries stay (Windows-like).
    KeepFat,
    /// FAT entries are zeroed too.
    ZeroFat,
}

#[derive(Debug, Clone)]
struct Item {
    parent: Option<Node>,
    /// Byte offset of the File entry in the image.
    entry_offset: u64,
    secondary_count: u8,
    clusters: Vec<u32>,
    fat_chained: bool,
    deleted: bool,
}

/// An exFAT image being built in memory, with 512-byte sectors.
#[derive(Debug, Clone)]
pub struct ExfatImage {
    bytes: Vec<u8>,
    spc_shift: u8,
    cluster_size: u64,
    fat_offset: u32,
    fat_length: u32,
    heap_offset: u32,
    cluster_count: u32,
    root_cluster: u32,
    serial: u32,
    label: String,
    alloc: Vec<bool>,
    items: Vec<Item>,
    pub delete_policy: DeletePolicy,
    /// Let new entries reuse the slots of deleted ones, as real drivers do.
    pub reuse_deleted_slots: bool,
}

/// The fixed timestamp new entries get: 2024-06-01 12:30:10.
pub const TIMESTAMP: u32 = (44 << 25) | (6 << 21) | (1 << 16) | (12 << 11) | (30 << 5) | 5;

impl ExfatImage {
    /// Format a fresh volume of `size` bytes.
    pub fn format(size: u64, cluster_size: u64, label: &str) -> Self {
        assert!(cluster_size.is_power_of_two() && cluster_size >= BPS);
        let mut img = Self {
            bytes: vec![0; size as usize],
            spc_shift: (cluster_size / BPS).trailing_zeros() as u8,
            cluster_size,
            fat_offset: 128,
            fat_length: 0,
            heap_offset: 0,
            cluster_count: 0,
            root_cluster: 0,
            serial: 0x1234_5678,
            label: label.to_string(),
            alloc: Vec::new(),
            items: Vec::new(),
            delete_policy: DeletePolicy::KeepFat,
            reuse_deleted_slots: false,
        };
        img.layout();
        img.write_fresh_metadata();
        img
    }

    fn layout(&mut self) {
        let vol_sectors = self.bytes.len() as u64 / BPS;
        let spc = 1u64 << self.spc_shift;
        let guess = (vol_sectors - u64::from(self.fat_offset)) / spc;
        self.fat_length = ((guess + 2) * 4).div_ceil(BPS) as u32;
        let heap = (u64::from(self.fat_offset) + u64::from(self.fat_length)).div_ceil(spc) * spc;
        self.heap_offset = heap as u32;
        self.cluster_count = ((vol_sectors - heap) / spc) as u32;
        self.alloc = vec![false; self.cluster_count as usize];
    }

    /// Boot regions, FAT, bitmap, up-case table and an empty root directory.
    /// Writes them over whatever is there, as a quick format does.
    fn write_fresh_metadata(&mut self) {
        let fat_start = u64::from(self.fat_offset) * BPS;
        let fat_end = fat_start + u64::from(self.fat_length) * BPS;
        self.bytes[fat_start as usize..fat_end as usize].fill(0);
        self.alloc.fill(false);
        self.items.clear();
        self.set_fat(0, 0xFFFF_FFF8);
        self.set_fat(1, 0xFFFF_FFFF);

        let cs = self.cluster_size;
        let bitmap_len = u64::from(self.cluster_count).div_ceil(8);
        let bitmap_clusters = bitmap_len.div_ceil(cs) as u32;
        let upcase = upcase_table();
        let upcase_clusters = (upcase.len() as u64).div_ceil(cs) as u32;

        let bitmap_first = 2;
        let upcase_first = bitmap_first + bitmap_clusters;
        self.root_cluster = upcase_first + upcase_clusters;
        for (first, n) in [(bitmap_first, bitmap_clusters), (upcase_first, upcase_clusters), (self.root_cluster, 1)] {
            let clusters: Vec<u32> = (first..first + n).collect();
            self.link_chain(&clusters);
            for &c in &clusters {
                self.alloc[(c - 2) as usize] = true;
                let off = self.cluster_off(c) as usize;
                self.bytes[off..off + cs as usize].fill(0);
            }
        }
        let off = self.cluster_off(upcase_first) as usize;
        self.bytes[off..off + upcase.len()].copy_from_slice(&upcase);

        // Root directory: label, bitmap, up-case.
        let root = self.cluster_off(self.root_cluster) as usize;
        let mut e = [0u8; ENTRY];
        let label: Vec<u16> = self.label.encode_utf16().take(11).collect();
        e[0] = if label.is_empty() { 0x03 } else { 0x83 };
        e[1] = label.len() as u8;
        for (i, u) in label.iter().enumerate() {
            e[2 + i * 2..4 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        self.bytes[root..root + ENTRY].copy_from_slice(&e);

        let mut e = [0u8; ENTRY];
        e[0] = 0x81;
        e[20..24].copy_from_slice(&bitmap_first.to_le_bytes());
        e[24..32].copy_from_slice(&bitmap_len.to_le_bytes());
        self.bytes[root + ENTRY..root + 2 * ENTRY].copy_from_slice(&e);

        let mut e = [0u8; ENTRY];
        e[0] = 0x82;
        e[4..8].copy_from_slice(&rotating32(&upcase).to_le_bytes());
        e[20..24].copy_from_slice(&upcase_first.to_le_bytes());
        e[24..32].copy_from_slice(&(upcase.len() as u64).to_le_bytes());
        self.bytes[root + 2 * ENTRY..root + 3 * ENTRY].copy_from_slice(&e);

        self.items.push(Item {
            parent: None,
            entry_offset: 0,
            secondary_count: 0,
            clusters: vec![self.root_cluster],
            fat_chained: true,
            deleted: false,
        });
        self.write_bitmap();
        self.write_boot_regions();
    }

    fn write_boot_regions(&mut self) {
        let mut region = vec![0u8; 12 * BPS as usize];
        let s = &mut region[..512];
        s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        s[3..11].copy_from_slice(b"EXFAT   ");
        s[72..80].copy_from_slice(&(self.bytes.len() as u64 / BPS).to_le_bytes());
        s[80..84].copy_from_slice(&self.fat_offset.to_le_bytes());
        s[84..88].copy_from_slice(&self.fat_length.to_le_bytes());
        s[88..92].copy_from_slice(&self.heap_offset.to_le_bytes());
        s[92..96].copy_from_slice(&self.cluster_count.to_le_bytes());
        s[96..100].copy_from_slice(&self.root_cluster.to_le_bytes());
        s[100..104].copy_from_slice(&self.serial.to_le_bytes());
        s[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        s[108] = 9;
        s[109] = self.spc_shift;
        s[110] = 1;
        s[111] = 0x80;
        s[510] = 0x55;
        s[511] = 0xAA;
        // Extended boot sectors 1-8 end with the extended boot signature.
        for i in 1..=8 {
            let o = i * 512;
            region[o + 508..o + 512].copy_from_slice(&[0, 0, 0x55, 0xAA]);
        }
        let mut sum = 0u32;
        for (i, &b) in region[..11 * 512].iter().enumerate() {
            if !matches!(i, 106 | 107 | 112) {
                sum = sum.rotate_right(1).wrapping_add(u32::from(b));
            }
        }
        for k in 0..128 {
            let o = 11 * 512 + k * 4;
            region[o..o + 4].copy_from_slice(&sum.to_le_bytes());
        }
        self.bytes[..region.len()].copy_from_slice(&region);
        self.bytes[region.len()..2 * region.len()].copy_from_slice(&region);
    }

    fn write_bitmap(&mut self) {
        let off = self.cluster_off(2) as usize;
        let len = u64::from(self.cluster_count).div_ceil(8) as usize;
        let bm = &mut self.bytes[off..off + len];
        bm.fill(0);
        for (i, &a) in self.alloc.iter().enumerate() {
            if a {
                bm[i / 8] |= 1 << (i % 8);
            }
        }
    }

    fn set_fat(&mut self, c: u32, v: u32) {
        let o = (u64::from(self.fat_offset) * BPS + u64::from(c) * 4) as usize;
        self.bytes[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn link_chain(&mut self, clusters: &[u32]) {
        for (i, &c) in clusters.iter().enumerate() {
            let next = clusters.get(i + 1).copied().unwrap_or(0xFFFF_FFFF);
            self.set_fat(c, next);
        }
    }

    pub fn cluster_off(&self, c: u32) -> u64 {
        u64::from(self.heap_offset) * BPS + u64::from(c - 2) * self.cluster_size
    }

    pub fn cluster_size(&self) -> u64 {
        self.cluster_size
    }

    pub fn cluster_count(&self) -> u32 {
        self.cluster_count
    }

    pub fn root(&self) -> Node {
        Node(0)
    }

    /// The clusters a file or folder occupies.
    pub fn clusters(&self, n: Node) -> &[u32] {
        &self.items[n.0].clusters
    }

    fn alloc_contiguous(&mut self, n: u32) -> u32 {
        let n = n as usize;
        let mut run = 0usize;
        for (i, &used) in self.alloc.iter().enumerate() {
            run = if used { 0 } else { run + 1 };
            if run == n {
                return (i + 1 - n) as u32 + 2;
            }
        }
        panic!("volume full: no run of {n} free clusters");
    }

    fn claim(&mut self, clusters: &[u32]) {
        for &c in clusters {
            let slot = &mut self.alloc[(c - 2) as usize];
            assert!(!*slot, "cluster {c} already allocated");
            *slot = true;
        }
        self.write_bitmap();
    }

    /// Find room for `needed` contiguous entries in a directory.
    fn find_slots(&self, dir: Node, needed: usize) -> u64 {
        let clusters = &self.items[dir.0].clusters;
        let start = self.cluster_off(clusters[0]);
        let total = clusters.len() as u64 * self.cluster_size / ENTRY as u64;
        let mut run = 0u64;
        for i in 0..total {
            let t = self.bytes[(start + i * ENTRY as u64) as usize];
            let free = t == 0 || (self.reuse_deleted_slots && t & 0x80 == 0);
            run = if free { run + 1 } else { 0 };
            if run == needed as u64 {
                return start + (i + 1 - run) * ENTRY as u64;
            }
        }
        panic!("directory full");
    }

    fn write_entry_set(
        &mut self,
        dir: Node,
        name: &str,
        is_dir: bool,
        first: u32,
        len: u64,
        no_fat_chain: bool,
    ) -> (u64, u8) {
        let units: Vec<u16> = name.encode_utf16().collect();
        assert!(!units.is_empty() && units.len() <= 255);
        let name_entries = units.len().div_ceil(15);
        let sc = 1 + name_entries;
        let mut set = vec![0u8; (sc + 1) * ENTRY];
        set[0] = 0x85;
        set[1] = sc as u8;
        let attr: u16 = if is_dir { 0x10 } else { 0x20 };
        set[4..6].copy_from_slice(&attr.to_le_bytes());
        for o in [8, 12, 16] {
            set[o..o + 4].copy_from_slice(&TIMESTAMP.to_le_bytes());
        }
        let s = &mut set[ENTRY..2 * ENTRY];
        s[0] = 0xC0;
        s[1] = if len == 0 {
            0x01
        } else if no_fat_chain {
            0x03
        } else {
            0x01
        };
        s[3] = units.len() as u8;
        s[4..6].copy_from_slice(&name_hash(&units).to_le_bytes());
        s[8..16].copy_from_slice(&len.to_le_bytes());
        s[20..24].copy_from_slice(&first.to_le_bytes());
        s[24..32].copy_from_slice(&len.to_le_bytes());
        for (i, chunk) in units.chunks(15).enumerate() {
            let e = &mut set[(2 + i) * ENTRY..(3 + i) * ENTRY];
            e[0] = 0xC1;
            for (k, u) in chunk.iter().enumerate() {
                e[2 + k * 2..4 + k * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let sum = set_checksum(&set);
        set[2..4].copy_from_slice(&sum.to_le_bytes());

        let at = self.find_slots(dir, sc + 1);
        self.bytes[at as usize..at as usize + set.len()].copy_from_slice(&set);
        (at, sc as u8)
    }

    /// Create a folder of `clusters` contiguous clusters.
    pub fn mkdir(&mut self, parent: Node, name: &str, clusters: u32) -> Node {
        let first = self.alloc_contiguous(clusters);
        let cl: Vec<u32> = (first..first + clusters).collect();
        self.claim(&cl);
        for &c in &cl {
            let off = self.cluster_off(c) as usize;
            self.bytes[off..off + self.cluster_size as usize].fill(0);
        }
        let len = u64::from(clusters) * self.cluster_size;
        let (entry_offset, secondary_count) = self.write_entry_set(parent, name, true, first, len, true);
        self.items.push(Item {
            parent: Some(parent),
            entry_offset,
            secondary_count,
            clusters: cl,
            fat_chained: false,
            deleted: false,
        });
        Node(self.items.len() - 1)
    }

    /// Create a file with `data` laid out according to `layout`.
    pub fn add_file(&mut self, parent: Node, name: &str, data: &[u8], layout: Layout) -> Node {
        let n = (data.len() as u64).div_ceil(self.cluster_size) as u32;
        let (clusters, fat_chained) = match layout {
            _ if n == 0 => (Vec::new(), false),
            Layout::Contiguous => {
                let f = self.alloc_contiguous(n);
                ((f..f + n).collect(), false)
            }
            Layout::ContiguousAt(f) => ((f..f + n).collect(), false),
            Layout::Chain(list) => {
                assert_eq!(list.len(), n as usize, "chain length must match data size");
                (list, true)
            }
        };
        self.claim(&clusters);
        if fat_chained {
            self.link_chain(&clusters);
        }
        let cs = self.cluster_size as usize;
        for (i, &c) in clusters.iter().enumerate() {
            let off = self.cluster_off(c) as usize;
            let chunk = &data[i * cs..((i + 1) * cs).min(data.len())];
            self.bytes[off..off + cs].fill(0);
            self.bytes[off..off + chunk.len()].copy_from_slice(chunk);
        }
        let first = clusters.first().copied().unwrap_or(0);
        let (entry_offset, secondary_count) =
            self.write_entry_set(parent, name, false, first, data.len() as u64, !fat_chained);
        self.items.push(Item {
            parent: Some(parent),
            entry_offset,
            secondary_count,
            clusters,
            fat_chained,
            deleted: false,
        });
        Node(self.items.len() - 1)
    }

    /// Delete a file, or a folder and everything in it, as a driver would.
    /// Clears the InUse bit on every entry of each set and frees the clusters.
    pub fn delete(&mut self, node: Node) {
        assert!(node.0 != 0, "cannot delete the root");
        let children: Vec<usize> =
            (0..self.items.len()).filter(|&i| self.items[i].parent == Some(node) && !self.items[i].deleted).collect();
        for c in children {
            self.delete(Node(c));
        }
        let item = self.items[node.0].clone();
        if item.deleted {
            return;
        }
        for k in 0..=u64::from(item.secondary_count) {
            let o = (item.entry_offset + k * ENTRY as u64) as usize;
            self.bytes[o] &= 0x7F;
        }
        for &c in &item.clusters {
            self.alloc[(c - 2) as usize] = false;
            if item.fat_chained && self.delete_policy == DeletePolicy::ZeroFat {
                self.set_fat(c, 0);
            }
        }
        self.write_bitmap();
        self.items[node.0].deleted = true;
    }

    /// Overwrite raw volume bytes, e.g. to damage a boot sector.
    pub fn poke(&mut self, offset: u64, data: &[u8]) {
        let o = offset as usize;
        self.bytes[o..o + data.len()].copy_from_slice(data);
    }

    /// Quick format: new boot region, FAT, bitmap, up-case table and empty
    /// root, written over the old ones. File data and old subdirectory
    /// clusters stay in the heap.
    pub fn quick_format(&mut self) {
        self.serial = self.serial.wrapping_add(0x1111);
        self.write_fresh_metadata();
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// The image with a `pad`-byte prefix and an MBR with one exFAT (0x07)
    /// partition, like a real SD card or USB stick.
    pub fn into_mbr_disk(self, pad: u64) -> Vec<u8> {
        assert!(pad >= 512 && pad.is_multiple_of(512));
        let mut disk = vec![0u8; pad as usize];
        let e = &mut disk[446..462];
        e[4] = 0x07;
        e[8..12].copy_from_slice(&((pad / 512) as u32).to_le_bytes());
        e[12..16].copy_from_slice(&((self.bytes.len() as u64 / 512) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        disk.extend_from_slice(&self.bytes);
        disk
    }
}

fn set_checksum(set: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i != 2 && i != 3 {
            sum = sum.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    sum
}

fn rotating32(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |s, &b| s.rotate_right(1).wrapping_add(u32::from(b)))
}

fn upper(c: u16) -> u16 {
    match char::from_u32(u32::from(c)).map(|ch| {
        let mut u = ch.to_uppercase();
        (u.next(), u.next())
    }) {
        Some((Some(u), None)) => u16::try_from(u32::from(u)).unwrap_or(c),
        _ => c,
    }
}

fn name_hash(units: &[u16]) -> u16 {
    let mut h = 0u16;
    for &u in units {
        for b in upper(u).to_le_bytes() {
            h = h.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    h
}

/// A compressed up-case table covering the whole BMP, like the one Windows
/// and mkfs.exfat write. It runs all the way to U+FFFF, so it doesn't rely
/// on the "missing tail is identity" rule the reader also accepts. Its
/// encoding is deliberately different from the reader's own encoder.
fn upcase_table() -> Vec<u8> {
    let mut out: Vec<u16> = Vec::new();
    let mut c: u32 = 0;
    while c <= 0xFFFF {
        let start = c;
        while c <= 0xFFFF && upper(c as u16) == c as u16 {
            c += 1;
        }
        let run = c - start;
        if run >= 2 {
            out.extend([0xFFFF, run as u16]);
        } else if run == 1 {
            out.push(start as u16);
        }
        if c <= 0xFFFF {
            out.push(upper(c as u16));
            c += 1;
        }
    }
    out.iter().flat_map(|u| u.to_le_bytes()).collect()
}
