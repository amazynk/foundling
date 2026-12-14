//! A FAT12/16/32 image builder that can delete, overwrite and quick-format.
//!
//! Written from the Microsoft FAT specification, independently of
//! `foundling-fat`'s reader: its own BPB layout, FAT packing, short-name
//! generation and long-name encoding. `fsck.fat -n` validates its images and
//! `mtools` reads them back (see `tests/fat_tools.rs`).
//!
//! ```
//! use foundling_testkit::fat::{FatImage, FatKind, Layout};
//! let mut img = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "CARD");
//! let dcim = img.mkdir(img.root(), "DCIM");
//! let photo = img.add_file(dcim, "Holiday photo.jpg", &[1, 2, 3], Layout::Contiguous);
//! img.delete(photo);
//! img.quick_format();
//! let bytes = img.into_bytes();
//! assert_eq!(&bytes[54..62], b"FAT16   ");
//! ```

const BPS: u64 = 512;
const ENTRY: u64 = 32;

/// Which FAT variant to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

impl FatKind {
    fn eoc(self) -> u32 {
        match self {
            Self::Fat12 => 0xFFF,
            Self::Fat16 => 0xFFFF,
            Self::Fat32 => 0x0FFF_FFFF,
        }
    }

    fn bits(self) -> u64 {
        match self {
            Self::Fat12 => 12,
            Self::Fat16 => 16,
            Self::Fat32 => 32,
        }
    }
}

/// A file or folder handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node(usize);

/// Where a file's data goes. FAT always links clusters through the FAT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// The first run of free clusters long enough to hold it.
    Contiguous,
    /// Contiguous from a specific cluster.
    ContiguousAt(u32),
    /// Exactly these clusters, in this order (fragmented files).
    Chain(Vec<u32>),
}

/// How [`FatImage::delete`] marks things deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeleteStyle {
    /// Linux, macOS and mtools: `0xE5` over the first byte of every entry
    /// and the chain zeroed. The first cluster survives whole.
    #[default]
    KeepCluster,
    /// Windows (and some cameras) on FAT32: as above, but the high 16 bits
    /// of the first cluster are cleared too, so only the low 16 bits survive.
    /// FAT12/16 have no high word, so there it's the same as `KeepCluster`.
    Windows,
}

/// A DOS timestamp: what the builder stamps on new entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    /// Even seconds are exact; odd ones only survive in the creation time.
    pub second: u8,
}

impl Clock {
    fn date(&self) -> u16 {
        ((self.year - 1980) << 9) | (u16::from(self.month) << 5) | u16::from(self.day)
    }

    fn time(&self) -> u16 {
        (u16::from(self.hour) << 11) | (u16::from(self.minute) << 5) | u16::from(self.second / 2)
    }

    /// Creation time's 10 ms count: the odd second.
    fn tenths(&self) -> u8 {
        (self.second % 2) * 100
    }
}

/// The default clock: 2024-06-01 12:30:10.
pub const DEFAULT_CLOCK: Clock = Clock { year: 2024, month: 6, day: 1, hour: 12, minute: 30, second: 10 };

#[derive(Debug, Clone)]
struct Item {
    parent: Option<Node>,
    /// Absolute offsets of this item's directory entries: long-name parts
    /// first, short entry last.
    slots: Vec<u64>,
    clusters: Vec<u32>,
    deleted: bool,
}

/// A FAT image being built in memory, with 512-byte sectors.
#[derive(Debug, Clone)]
pub struct FatImage {
    bytes: Vec<u8>,
    kind: FatKind,
    spc: u8,
    reserved: u16,
    fats: u8,
    root_entries: u16,
    fat_sectors: u32,
    cluster_count: u32,
    serial: u32,
    label: String,
    items: Vec<Item>,
    /// Let new entries reuse the slots of deleted ones, as real drivers do.
    pub reuse_deleted_slots: bool,
    /// The time stamped on entries created from now on.
    pub clock: Clock,
    /// How [`Self::delete`] marks entries deleted.
    pub delete_style: DeleteStyle,
}

impl FatImage {
    /// Format a fresh volume of `size` bytes.
    ///
    /// FAT12 must end up with fewer than 4085 clusters and FAT16 with fewer
    /// than 65525, or the reader (and every driver) would see another type.
    /// FAT32 may be smaller than the specification's 65525 clusters, as
    /// `mkfs.fat -F 32` allows.
    pub fn format(kind: FatKind, size: u64, cluster_size: u64, label: &str) -> Self {
        assert!(cluster_size.is_power_of_two() && (BPS..=BPS * 128).contains(&cluster_size));
        assert!(size.is_multiple_of(BPS) && size / BPS <= u64::from(u32::MAX));
        let (reserved, root_entries) = match kind {
            FatKind::Fat32 => (32, 0),
            _ => (1, 512),
        };
        let mut img = Self {
            bytes: vec![0; size as usize],
            kind,
            spc: (cluster_size / BPS) as u8,
            reserved,
            fats: 2,
            root_entries,
            fat_sectors: 0,
            cluster_count: 0,
            serial: 0x1234_5678,
            label: label.to_string(),
            items: Vec::new(),
            reuse_deleted_slots: false,
            clock: DEFAULT_CLOCK,
            delete_style: DeleteStyle::KeepCluster,
        };
        img.layout();
        match kind {
            FatKind::Fat12 => assert!(img.cluster_count < 4085, "too many clusters for FAT12"),
            FatKind::Fat16 => assert!((4085..65525).contains(&img.cluster_count), "wrong cluster count for FAT16"),
            FatKind::Fat32 => assert!(img.cluster_count >= 16, "volume too small"),
        }
        img.write_fresh_metadata();
        img
    }

    /// Work out the FAT size: the FAT must cover every cluster, and the
    /// clusters are what's left after the FATs.
    fn layout(&mut self) {
        let total = self.bytes.len() as u64 / BPS;
        let spc = u64::from(self.spc);
        let root_sectors = u64::from(self.root_entries) * ENTRY / BPS;
        let mut fat_sectors = 1u64;
        loop {
            let data = total - u64::from(self.reserved) - u64::from(self.fats) * fat_sectors - root_sectors;
            let clusters = data / spc;
            let need = ((clusters + 2) * self.kind.bits()).div_ceil(8).div_ceil(BPS);
            if need <= fat_sectors {
                self.fat_sectors = fat_sectors as u32;
                self.cluster_count = clusters as u32;
                return;
            }
            fat_sectors = need;
        }
    }

    fn root_dir_offset(&self) -> u64 {
        (u64::from(self.reserved) + u64::from(self.fats) * u64::from(self.fat_sectors)) * BPS
    }

    fn data_offset(&self) -> u64 {
        self.root_dir_offset() + u64::from(self.root_entries) * ENTRY
    }

    pub fn cluster_size(&self) -> u64 {
        u64::from(self.spc) * BPS
    }

    pub fn cluster_count(&self) -> u32 {
        self.cluster_count
    }

    pub fn kind(&self) -> FatKind {
        self.kind
    }

    pub fn cluster_off(&self, c: u32) -> u64 {
        assert!(c >= 2 && c < self.cluster_count + 2, "cluster {c} out of range");
        self.data_offset() + u64::from(c - 2) * self.cluster_size()
    }

    pub fn root(&self) -> Node {
        Node(0)
    }

    /// The clusters a file or folder occupies.
    pub fn clusters(&self, n: Node) -> &[u32] {
        &self.items[n.0].clusters
    }

    /// Absolute offset of a file's or folder's short entry.
    pub fn entry_offset(&self, n: Node) -> u64 {
        *self.items[n.0].slots.last().expect("the root has no entry")
    }

    // ---- the FAT ----------------------------------------------------------

    fn set_fat(&mut self, c: u32, v: u32) {
        for f in 0..u64::from(self.fats) {
            let base = (u64::from(self.reserved) + f * u64::from(self.fat_sectors)) * BPS;
            match self.kind {
                FatKind::Fat12 => {
                    let o = (base + u64::from(c) * 3 / 2) as usize;
                    let v = (v & 0xFFF) as u16;
                    let old = u16::from_le_bytes([self.bytes[o], self.bytes[o + 1]]);
                    let new = if c % 2 == 0 { (old & 0xF000) | v } else { (old & 0x000F) | (v << 4) };
                    self.bytes[o..o + 2].copy_from_slice(&new.to_le_bytes());
                }
                FatKind::Fat16 => {
                    let o = (base + u64::from(c) * 2) as usize;
                    self.bytes[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes());
                }
                FatKind::Fat32 => {
                    let o = (base + u64::from(c) * 4) as usize;
                    // The top four bits are reserved and must be preserved.
                    let old = u32::from_le_bytes(self.bytes[o..o + 4].try_into().unwrap());
                    let new = (old & 0xF000_0000) | (v & 0x0FFF_FFFF);
                    self.bytes[o..o + 4].copy_from_slice(&new.to_le_bytes());
                }
            }
        }
    }

    fn fat(&self, c: u32) -> u32 {
        let base = u64::from(self.reserved) * BPS;
        match self.kind {
            FatKind::Fat12 => {
                let o = (base + u64::from(c) * 3 / 2) as usize;
                let pair = u16::from_le_bytes([self.bytes[o], self.bytes[o + 1]]);
                u32::from(if c % 2 == 0 { pair & 0xFFF } else { pair >> 4 })
            }
            FatKind::Fat16 => {
                let o = (base + u64::from(c) * 2) as usize;
                u32::from(u16::from_le_bytes([self.bytes[o], self.bytes[o + 1]]))
            }
            FatKind::Fat32 => {
                let o = (base + u64::from(c) * 4) as usize;
                u32::from_le_bytes(self.bytes[o..o + 4].try_into().unwrap()) & 0x0FFF_FFFF
            }
        }
    }

    fn is_free(&self, c: u32) -> bool {
        self.fat(c) == 0
    }

    fn link(&mut self, clusters: &[u32]) {
        for (i, &c) in clusters.iter().enumerate() {
            assert!(self.is_free(c), "cluster {c} already allocated");
            let next = clusters.get(i + 1).copied().unwrap_or(self.kind.eoc());
            self.set_fat(c, next);
        }
        self.write_fsinfo();
    }

    fn first_fit(&self, n: u32) -> u32 {
        let mut run = 0;
        for c in 2..self.cluster_count + 2 {
            run = if self.is_free(c) { run + 1 } else { 0 };
            if run == n {
                return c + 1 - n;
            }
        }
        panic!("volume full: no run of {n} free clusters");
    }

    fn zero_cluster(&mut self, c: u32) {
        let o = self.cluster_off(c) as usize;
        let cs = self.cluster_size() as usize;
        self.bytes[o..o + cs].fill(0);
    }

    // ---- metadata --------------------------------------------------------

    /// Boot sector(s), FSInfo, FATs and an empty root directory, written
    /// over whatever is there, as a quick format does.
    fn write_fresh_metadata(&mut self) {
        let fat_start = (u64::from(self.reserved) * BPS) as usize;
        let fat_end = self.root_dir_offset() as usize;
        self.bytes[fat_start..fat_end].fill(0);
        self.items.clear();
        let media_entry = match self.kind {
            FatKind::Fat12 => 0xFF8,
            FatKind::Fat16 => 0xFFF8,
            FatKind::Fat32 => 0x0FFF_FFF8,
        };
        self.set_fat(0, media_entry);
        self.set_fat(1, self.kind.eoc());

        let mut root = Item { parent: None, slots: Vec::new(), clusters: Vec::new(), deleted: false };
        if self.kind == FatKind::Fat32 {
            self.zero_cluster(2);
            self.set_fat(2, self.kind.eoc());
            root.clusters = vec![2];
        } else {
            let o = self.root_dir_offset() as usize;
            self.bytes[o..o + (u64::from(self.root_entries) * ENTRY) as usize].fill(0);
        }
        self.items.push(root);
        self.write_boot_sectors();
        self.write_fsinfo();

        if !self.label.is_empty() {
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(&pad11(&self.label.to_ascii_uppercase()));
            e[11] = 0x08;
            self.stamp(&mut e, false);
            let at = self.find_slots(Node(0), 1);
            self.put_entry(at[0], &e);
        }
    }

    fn write_boot_sectors(&mut self) {
        let mut s = [0u8; 512];
        let fat32 = self.kind == FatKind::Fat32;
        s[0..3].copy_from_slice(if fat32 { &[0xEB, 0x58, 0x90] } else { &[0xEB, 0x3C, 0x90] });
        s[3..11].copy_from_slice(b"FNDLTEST");
        s[11..13].copy_from_slice(&(BPS as u16).to_le_bytes());
        s[13] = self.spc;
        s[14..16].copy_from_slice(&self.reserved.to_le_bytes());
        s[16] = self.fats;
        s[17..19].copy_from_slice(&self.root_entries.to_le_bytes());
        let total = (self.bytes.len() as u64 / BPS) as u32;
        if total < 0x10000 && !fat32 {
            s[19..21].copy_from_slice(&(total as u16).to_le_bytes());
        } else {
            s[32..36].copy_from_slice(&total.to_le_bytes());
        }
        s[21] = 0xF8;
        s[24..26].copy_from_slice(&32u16.to_le_bytes()); // sectors per track
        s[26..28].copy_from_slice(&64u16.to_le_bytes()); // heads
        let ext = if fat32 {
            s[36..40].copy_from_slice(&self.fat_sectors.to_le_bytes());
            s[44..48].copy_from_slice(&2u32.to_le_bytes()); // root cluster
            s[48..50].copy_from_slice(&1u16.to_le_bytes()); // FSInfo
            s[50..52].copy_from_slice(&6u16.to_le_bytes()); // backup boot sector
            64
        } else {
            s[22..24].copy_from_slice(&(self.fat_sectors as u16).to_le_bytes());
            36
        };
        s[ext] = 0x80; // drive number
        s[ext + 2] = 0x29;
        s[ext + 3..ext + 7].copy_from_slice(&self.serial.to_le_bytes());
        let label = if self.label.is_empty() { "NO NAME".to_string() } else { self.label.to_ascii_uppercase() };
        s[ext + 7..ext + 18].copy_from_slice(&pad11(&label));
        s[ext + 18..ext + 26].copy_from_slice(match self.kind {
            FatKind::Fat12 => b"FAT12   ",
            FatKind::Fat16 => b"FAT16   ",
            FatKind::Fat32 => b"FAT32   ",
        });
        s[510] = 0x55;
        s[511] = 0xAA;
        self.bytes[..512].copy_from_slice(&s);
        if fat32 {
            // Sector 2 is the third boot sector; sector 6 starts the backup
            // copy of sectors 0–2.
            self.bytes[2 * 512 + 510] = 0x55;
            self.bytes[2 * 512 + 511] = 0xAA;
            let main: Vec<u8> = self.bytes[..3 * 512].to_vec();
            self.bytes[6 * 512..9 * 512].copy_from_slice(&main);
        }
    }

    fn write_fsinfo(&mut self) {
        if self.kind != FatKind::Fat32 || self.items.is_empty() {
            return;
        }
        let free = (2..self.cluster_count + 2).filter(|&c| self.is_free(c)).count() as u32;
        let mut s = [0u8; 512];
        s[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        s[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        s[488..492].copy_from_slice(&free.to_le_bytes());
        s[492..496].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        s[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        self.bytes[512..1024].copy_from_slice(&s);
        self.bytes[7 * 512..8 * 512].copy_from_slice(&s);
    }

    fn stamp(&self, e: &mut [u8; 32], with_create: bool) {
        let (d, t) = (self.clock.date(), self.clock.time());
        if with_create {
            e[13] = self.clock.tenths();
            e[14..16].copy_from_slice(&t.to_le_bytes());
            e[16..18].copy_from_slice(&d.to_le_bytes());
            e[18..20].copy_from_slice(&d.to_le_bytes());
        }
        e[22..24].copy_from_slice(&t.to_le_bytes());
        e[24..26].copy_from_slice(&d.to_le_bytes());
    }

    // ---- directories -----------------------------------------------------

    /// Absolute offsets of every slot of a directory, in order.
    fn dir_slots(&self, dir: Node) -> Vec<u64> {
        let item = &self.items[dir.0];
        if dir.0 == 0 && self.kind != FatKind::Fat32 {
            let o = self.root_dir_offset();
            return (0..u64::from(self.root_entries)).map(|i| o + i * ENTRY).collect();
        }
        let per = self.cluster_size() / ENTRY;
        item.clusters
            .iter()
            .flat_map(|&c| (0..per).map(move |i| (c, i)))
            .map(|(c, i)| self.cluster_off(c) + i * ENTRY)
            .collect()
    }

    /// Find `n` consecutive free slots in a directory, growing it by a
    /// cluster when it's full (not possible for the FAT12/16 root).
    fn find_slots(&mut self, dir: Node, n: usize) -> Vec<u64> {
        loop {
            let slots = self.dir_slots(dir);
            let mut run = 0;
            for (i, &o) in slots.iter().enumerate() {
                let b = self.bytes[o as usize];
                let free = b == 0 || (self.reuse_deleted_slots && b == 0xE5);
                run = if free { run + 1 } else { 0 };
                if run == n {
                    return slots[i + 1 - n..=i].to_vec();
                }
            }
            assert!(dir.0 != 0 || self.kind == FatKind::Fat32, "root directory full");
            let c = self.first_fit(1);
            self.grow_dir_at(dir, c);
        }
    }

    /// Grow a folder by one cluster at `cluster`, as a driver does when the
    /// folder fills up. Entries written later go there once the earlier
    /// clusters are full.
    pub fn grow_dir_at(&mut self, dir: Node, cluster: u32) {
        assert!(dir.0 != 0 || self.kind == FatKind::Fat32, "the FAT12/16 root can't grow");
        assert!(self.is_free(cluster), "cluster {cluster} already allocated");
        self.zero_cluster(cluster);
        let last = *self.items[dir.0].clusters.last().unwrap();
        self.set_fat(last, cluster);
        self.set_fat(cluster, self.kind.eoc());
        self.items[dir.0].clusters.push(cluster);
        self.write_fsinfo();
    }

    fn put_entry(&mut self, at: u64, e: &[u8; 32]) {
        self.bytes[at as usize..at as usize + 32].copy_from_slice(e);
    }

    fn sibling_short_names(&self, dir: Node) -> Vec<[u8; 11]> {
        self.dir_slots(dir)
            .into_iter()
            .map(|o| self.bytes[o as usize..o as usize + 11].try_into().unwrap())
            .filter(|n: &[u8; 11]| n[0] != 0 && n[0] != 0xE5)
            .collect()
    }

    /// Write the entries for `name` and return their slots.
    fn write_entries(&mut self, dir: Node, name: &str, attr: u8, first: u32, size: u32) -> Vec<u64> {
        let taken = self.sibling_short_names(dir);
        let (short, case, needs_long) = short_name_for(name, &taken);
        let long: Vec<[u8; 32]> = if needs_long { long_entries(name, &short) } else { Vec::new() };
        let slots = self.find_slots(dir, long.len() + 1);
        for (e, &at) in long.iter().zip(&slots) {
            self.put_entry(at, e);
        }
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&short);
        e[11] = attr;
        e[12] = case;
        self.stamp(&mut e, true);
        e[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&(first as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        self.put_entry(*slots.last().unwrap(), &e);
        slots
    }

    /// Create a folder of one cluster.
    pub fn mkdir(&mut self, parent: Node, name: &str) -> Node {
        let c = self.first_fit(1);
        self.zero_cluster(c);
        self.link(&[c]);
        let slots = self.write_entries(parent, name, 0x10, c, 0);
        // `.` and `..` (`..` of a top-level folder is 0, even on FAT32).
        let parent_cluster = if parent.0 == 0 { 0 } else { self.items[parent.0].clusters[0] };
        let o = self.cluster_off(c);
        for (i, (n, cl)) in [(".", c), ("..", parent_cluster)].into_iter().enumerate() {
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(&pad11(n));
            e[11] = 0x10;
            self.stamp(&mut e, true);
            e[20..22].copy_from_slice(&((cl >> 16) as u16).to_le_bytes());
            e[26..28].copy_from_slice(&(cl as u16).to_le_bytes());
            self.put_entry(o + i as u64 * ENTRY, &e);
        }
        self.items.push(Item { parent: Some(parent), slots, clusters: vec![c], deleted: false });
        Node(self.items.len() - 1)
    }

    /// Create a file with `data` laid out according to `layout`.
    pub fn add_file(&mut self, parent: Node, name: &str, data: &[u8], layout: Layout) -> Node {
        let n = (data.len() as u64).div_ceil(self.cluster_size()) as u32;
        let clusters: Vec<u32> = match layout {
            _ if n == 0 => Vec::new(),
            Layout::Contiguous => {
                let f = self.first_fit(n);
                (f..f + n).collect()
            }
            Layout::ContiguousAt(f) => (f..f + n).collect(),
            Layout::Chain(list) => {
                assert_eq!(list.len(), n as usize, "chain length must match data size");
                list
            }
        };
        self.link(&clusters);
        let cs = self.cluster_size() as usize;
        for (i, &c) in clusters.iter().enumerate() {
            self.zero_cluster(c);
            let off = self.cluster_off(c) as usize;
            let chunk = &data[i * cs..((i + 1) * cs).min(data.len())];
            self.bytes[off..off + chunk.len()].copy_from_slice(chunk);
        }
        let first = clusters.first().copied().unwrap_or(0);
        let slots =
            self.write_entries(parent, name, 0x20, first, u32::try_from(data.len()).expect("file too big for FAT"));
        self.items.push(Item { parent: Some(parent), slots, clusters, deleted: false });
        Node(self.items.len() - 1)
    }

    /// Delete a file, or a folder and everything in it, as Windows and Linux
    /// do: `0xE5` over the first byte of every entry (long-name parts too),
    /// and the FAT chain zeroed. With [`DeleteStyle::Windows`] on FAT32 the
    /// high 16 bits of each short entry's first cluster are cleared as well.
    /// A folder's own `.` and `..` entries are left alone, as every driver
    /// does.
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
        for &o in &item.slots {
            self.bytes[o as usize] = 0xE5;
        }
        if self.delete_style == DeleteStyle::Windows
            && self.kind == FatKind::Fat32
            && let Some(&short) = item.slots.last()
        {
            self.bytes[short as usize + 20..short as usize + 22].fill(0);
        }
        for &c in &item.clusters {
            self.set_fat(c, 0);
        }
        self.items[node.0].deleted = true;
        self.write_fsinfo();
    }

    /// Overwrite raw volume bytes, e.g. to damage a boot sector.
    pub fn poke(&mut self, offset: u64, data: &[u8]) {
        let o = offset as usize;
        self.bytes[o..o + data.len()].copy_from_slice(data);
    }

    /// Quick format: new boot sector, FSInfo, FATs and an empty root,
    /// written over the old ones. File data and old subfolder clusters stay.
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

    /// The image with a `pad`-byte prefix and an MBR with one partition of
    /// the matching type, like a real SD card or USB stick.
    pub fn into_mbr_disk(self, pad: u64) -> Vec<u8> {
        assert!(pad >= 512 && pad.is_multiple_of(512));
        let ty = match self.kind {
            FatKind::Fat12 => 0x01,
            FatKind::Fat16 => 0x06,
            FatKind::Fat32 => 0x0C,
        };
        let mut disk = vec![0u8; pad as usize];
        let e = &mut disk[446..462];
        e[4] = ty;
        e[8..12].copy_from_slice(&((pad / 512) as u32).to_le_bytes());
        e[12..16].copy_from_slice(&((self.bytes.len() as u64 / 512) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        disk.extend_from_slice(&self.bytes);
        disk
    }
}

fn pad11(s: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    for (o, b) in out.iter_mut().zip(s.bytes()) {
        *o = b;
    }
    out
}

fn short_ok(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b"!#$%&'()-@^_`{}~".contains(&b)
}

/// The short entry name for `name`: `(name, case flags, needs a long name)`.
///
/// - `PHOTO.JPG` is stored as is.
/// - `photo.jpg` (each part all one case) is stored as `PHOTO   JPG` with
///   the lowercase flags set, as Windows NT and Linux do.
/// - Anything else gets a long name and a generated `BASIS~N.EXT`.
fn short_name_for(name: &str, taken: &[[u8; 11]]) -> ([u8; 11], u8, bool) {
    let (base, ext) = match name.rfind('.') {
        Some(p) if p > 0 => (&name[..p], &name[p + 1..]),
        _ => (name, ""),
    };
    let part_case = |p: &str| -> Option<u8> {
        if p.bytes().all(|b| short_ok(b.to_ascii_uppercase()) && !b.is_ascii_lowercase()) {
            Some(0)
        } else if p.bytes().all(|b| short_ok(b.to_ascii_uppercase()) && !b.is_ascii_uppercase()) {
            Some(1)
        } else {
            None
        }
    };
    if (1..=8).contains(&base.len())
        && ext.len() <= 3
        && name.is_ascii()
        && let (Some(bc), Some(ec)) = (part_case(base), part_case(ext))
    {
        let mut n = pad11(&base.to_ascii_uppercase());
        n[8..].copy_from_slice(&pad11(&ext.to_ascii_uppercase())[..3]);
        return (n, (bc * 0x08) | (ec * 0x10), false);
    }
    let basis = |s: &str| -> Vec<u8> {
        s.chars()
            .filter(|&c| c != ' ' && c != '.')
            .map(|c| {
                let u = c.to_ascii_uppercase();
                if u.is_ascii() && short_ok(u as u8) { u as u8 } else { b'_' }
            })
            .collect()
    };
    let trimmed = name.trim_start_matches(['.', ' ']);
    let (b, e) = match trimmed.rfind('.') {
        Some(p) if p > 0 => (basis(&trimmed[..p]), basis(&trimmed[p + 1..])),
        _ => (basis(trimmed), Vec::new()),
    };
    for n in 1..=999_999u32 {
        let tail = format!("~{n}");
        let keep = (8 - tail.len()).min(b.len());
        let mut s = [b' '; 11];
        s[..keep].copy_from_slice(&b[..keep]);
        s[keep..keep + tail.len()].copy_from_slice(tail.as_bytes());
        for (i, &c) in e.iter().take(3).enumerate() {
            s[8 + i] = c;
        }
        if !taken.contains(&s) {
            return (s, 0, true);
        }
    }
    panic!("no free short name for {name}");
}

/// Long-name entries for `name`, in on-disk order (last part first).
fn long_entries(name: &str, short: &[u8; 11]) -> Vec<[u8; 32]> {
    let sum =
        short.iter().fold(0u8, |s, &b| (if s & 1 != 0 { 0x80u8 } else { 0 }).wrapping_add(s >> 1).wrapping_add(b));
    let mut units: Vec<u16> = name.encode_utf16().collect();
    assert!(units.len() <= 255, "long name too long");
    if units.len() % 13 != 0 {
        units.push(0);
        units.resize(units.len().div_ceil(13) * 13, 0xFFFF);
    }
    let parts = units.len() / 13;
    let offsets = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    (0..parts)
        .rev()
        .map(|k| {
            let mut e = [0u8; 32];
            e[0] = (k as u8 + 1) | if k + 1 == parts { 0x40 } else { 0 };
            e[11] = 0x0F;
            e[13] = sum;
            for (j, &o) in offsets.iter().enumerate() {
                e[o..o + 2].copy_from_slice(&units[k * 13 + j].to_le_bytes());
            }
            e
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        assert_eq!(short_name_for("PHOTO.JPG", &[]), (*b"PHOTO   JPG", 0, false));
        assert_eq!(short_name_for("readme.txt", &[]), (*b"README  TXT", 0x18, false));
        assert_eq!(short_name_for("Holiday photo.jpg", &[]), (*b"HOLIDA~1JPG", 0, true));
        assert_eq!(short_name_for("Holiday photo.jpg", &[*b"HOLIDA~1JPG"]).0, *b"HOLIDA~2JPG");
        assert_eq!(short_name_for(".bashrc", &[]).0, *b"BASHRC~1   ");
        assert_eq!(short_name_for("a+b.tar.gz", &[]).0, *b"A_BTAR~1GZ ");
    }

    #[test]
    fn checksum_matches_mtools() {
        // mtools stored 0xAE in the long-name entries of "Holiday photo.jpg".
        assert_eq!(long_entries("Holiday photo.jpg", b"HOLIDA~1JPG")[0][13], 0xAE);
    }

    #[test]
    fn fat_types_by_size() {
        assert_eq!(FatImage::format(FatKind::Fat12, 2 << 20, 1024, "A").kind(), FatKind::Fat12);
        let f16 = FatImage::format(FatKind::Fat16, 16 << 20, 2048, "B");
        assert!((4085..65525).contains(&f16.cluster_count()));
        let f32 = FatImage::format(FatKind::Fat32, 34 << 20, 512, "C");
        assert!(f32.cluster_count() >= 65525);
    }
}
