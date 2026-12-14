//! Turning inodes, folders and the journal into a [`Listing`].
//!
//! 1. Every inode is read (with the orphan scan, every slot, including the
//!    ones a quick format left untouched). Live inodes, and freed ones that
//!    still say something, are kept.
//! 2. The journal is read: every copy of every block it still holds.
//!    Copies of inode-table blocks give older versions of inodes, from
//!    before they were deleted; copies of folder blocks give older versions
//!    of folders, with the names of files since deleted.
//! 3. Folders are read from the root down. Entries in live folders are live
//!    files; entries found in gaps, in older copies or in deleted folders
//!    are deleted files, unless the file still exists.
//! 4. Each deleted file's data is placed from the best version of its
//!    inode: the freed inode itself if it kept its map (ext2, inline data),
//!    else the newest journal copy that has one, else extent blocks found in
//!    free space whose checksum names the inode. If none survives, the name
//!    is listed with the reason.
//! 5. Folders whose own name is gone are placed through `..`; what can't be
//!    placed goes under "Lost folders".
//! 6. Blocks are given one owner: live files (the block bitmap) first, then
//!    newer deleted files before older ones.

use foundling_block::diag::Tally;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{ControlFlow, Range};

use foundling_core::{EntryId, EntryKind, Evidence, Extent, Listing, NewEntry, Origin, Recoverability, push_extent};

use crate::crc::{crc32c, crc32c_zeros};
use crate::dir::{self, DirEntry, Parse};
use crate::extent::{self, CsumCtx, Mapping, MetaReader, Run, Want};
use crate::inode::{FileType, I_BLOCK, I_BLOCK_LEN, Inode, flag, ino};
use crate::journal::{self, JournalSb, Logged};
use crate::le32;
use crate::sb::feature;
use crate::volume::{ExtVolume, ScanOptions, ScanProgress};

/// How an entry's data was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// A live file, as the file system has it now.
    Live,
    /// The (freed) inode still holds its map or inline data.
    Inode,
    /// An older copy of the inode in the journal, from transaction `seq`.
    Journal { seq: u32 },
    /// Extent blocks left in free space, matched to the inode by their
    /// checksum. The size is rounded up to whole blocks.
    ExtentBlocks,
    /// Only the name survives.
    NameOnly,
}

/// A scan's listing plus how each entry's data was found.
#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub listing: Listing,
    pub found: Vec<(EntryId, Found)>,
}

/// Why Foundling can't restore a file encrypted with fscrypt.
pub const ENCRYPTED_REASON: &str = "encrypted by Linux or Android (file-based encryption); it can only be opened on \
    the device that encrypted it, after its owner has unlocked it";
/// Why a name has no data.
pub const NAME_ONLY_REASON: &str = "name found, but where its data was is gone";

/// Inode tables are read in chunks of this many bytes.
const INODE_CHUNK: u64 = 1 << 20;
/// Free space is read in chunks of this many bytes by the orphan scan.
const ORPHAN_CHUNK: u64 = 4 << 20;
/// Older versions kept per inode.
const MAX_HISTORY: usize = 8;
/// Folders larger than this are corrupt.
const MAX_DIR_BLOCKS: u64 = 1 << 16;

/// Where a version of an inode came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src {
    Current,
    Journal { seq: u32, age: u32 },
}

/// One copy of an inode.
#[derive(Debug, Clone)]
struct Version {
    inode: Inode,
    /// Volume offset of the inode's bytes, for inline data.
    at: Option<u64>,
    src: Src,
}

impl Version {
    /// Whether this version says where data is (or is a real empty file).
    fn has_content(&self) -> bool {
        let i = &self.inode;
        match i.file_type() {
            FileType::Regular | FileType::Directory => {
                // A map with no size says nothing about how much is data.
                (i.has_block_map() && (i.size > 0 || i.file_type() == FileType::Directory))
                    || (i.has_inline_data() && i.size > 0)
                    || (i.file_type() == FileType::Regular && i.size == 0 && i.links > 0 && i.dtime == 0)
            }
            _ => false,
        }
    }
}

/// Everything known about one inode number.
#[derive(Debug, Clone, Default)]
struct Ino {
    allocated: Option<bool>,
    current: Option<Version>,
    /// Older copies from the journal, newest first.
    history: Vec<Version>,
}

impl Ino {
    /// In use now, with a link from somewhere.
    fn live(&self) -> bool {
        self.allocated != Some(false) && self.current.as_ref().is_some_and(|v| v.inode.links > 0 && v.inode.mode != 0)
    }
}

/// The journal, ready for lookups.
#[derive(Debug)]
struct JournalData {
    sb: JournalSb,
    /// Journal block → volume block.
    runs: Vec<Run>,
    /// Copies of each file system block, newest first.
    copies: HashMap<u64, Vec<Logged>>,
}

impl JournalData {
    fn phys(&self, j: u32) -> Option<u64> {
        let j = u64::from(j);
        self.runs.iter().find(|r| (r.logical..r.logical + r.len).contains(&j)).map(|r| r.physical + j - r.logical)
    }

    fn age(&self, seq: u32) -> u32 {
        self.sb.sequence.wrapping_sub(seq)
    }

    /// A copy's contents, if it's readable and its checksum (if any) fits.
    fn read(&self, vol: &ExtVolume, l: &Logged) -> Option<Vec<u8>> {
        let mut b = vol.read_block(self.phys(l.jblock)?)?;
        if self.sb.copy_checksum_ok(l, &b) == Some(false) {
            return None;
        }
        journal::unescape(l, &mut b);
        Some(b)
    }
}

/// Fetches index and indirect blocks for a block map: the disk as it is,
/// and older copies from the journal.
struct Reader<'a> {
    vol: &'a ExtVolume,
    journal: Option<&'a JournalData>,
    /// Try the journal's copies first (for versions that came from it).
    journal_first: bool,
}

impl MetaReader for Reader<'_> {
    fn read_meta(&mut self, block: u64, _want: Want, accept: &mut dyn FnMut(&[u8]) -> bool) -> Option<Vec<u8>> {
        let mut try_current = || self.vol.read_block(block).filter(|b| accept(b));
        if !self.journal_first
            && let Some(b) = try_current()
        {
            return Some(b);
        }
        if let Some(j) = self.journal {
            for l in j.copies.get(&block).into_iter().flatten() {
                if let Some(b) = j.read(self.vol, l)
                    && accept(&b)
                {
                    return Some(b);
                }
            }
        }
        if self.journal_first {
            return self.vol.read_block(block).filter(|b| accept(b));
        }
        None
    }
}

/// A name found in a folder.
#[derive(Debug, Clone)]
struct Named {
    dir: u32,
    name: Vec<u8>,
    ino: u32,
    /// In a live folder's current block, not deleted.
    live: bool,
    /// 0 for what's on disk now; journal copies count up with age.
    age: u64,
    /// Read from the gap a deletion left, not as an entry of its block: the
    /// weakest kind of name (the inode may have been reused since).
    from_gap: bool,
}

/// What a node of the tree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Live,
    /// Deleted from this file system.
    Deleted,
    /// From before a format: in a free inode slot, never deleted.
    Stale,
}

/// Where a node goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Parent {
    Root,
    Node(usize),
    /// A folder (by inode) that couldn't be placed or named.
    LostDir(u32),
    /// Files whose name is gone.
    Nameless,
}

/// One entry to be listed.
#[derive(Debug, Clone)]
struct Node {
    ino: u32,
    name: Option<String>,
    parent_dir: Option<u32>,
    is_dir: bool,
    state: State,
    version: Option<Version>,
    found: Found,
    /// Leaf-matched runs (for [`Found::ExtentBlocks`]).
    leaf_runs: Vec<Run>,
    link_of: Option<usize>,
    encrypted_name: bool,
    /// The name was matched to the inode by position
    /// ([`Scanner::tie_cleared_names`]), not read from a link.
    name_by_position: bool,
    entry: Option<EntryId>,
    layout: Option<Layout>,
}

/// Where a file's bytes are.
#[derive(Debug, Clone, Default)]
struct Layout {
    size: u64,
    extents: Vec<Extent>,
    evidence: Vec<Evidence>,
    /// Data blocks, for ownership.
    blocks: Vec<Range<u64>>,
    broken: bool,
    unsupported: bool,
}

struct Scanner<'a> {
    vol: &'a ExtVolume,
    inodes: BTreeMap<u32, Ino>,
    journal: Option<JournalData>,
    names: Vec<Named>,
    /// Names of deleted entries that led their block, whose inode number
    /// was cleared: (folder, name, `file_type`).
    cleared: Vec<(u32, Vec<u8>, u8)>,
    /// Folder → parent, from `..` (live first).
    dotdot: HashMap<u32, u32>,
    /// Folders whose names are encrypted.
    encrypted_dirs: HashSet<u32>,
    /// Blocks known to belong to a folder (any version).
    dir_blocks: HashMap<u64, u32>,
    /// (block, journal sequence or u32::MAX for current) already parsed.
    parsed: HashSet<(u64, u32)>,
    /// Extent leaves found in free space, by the inode their checksum names.
    leaves: HashMap<u32, Vec<Run>>,
    stopped: bool,
    folders_read: u64,
    /// What couldn't be used, and why (for the log).
    skipped: Tally,
}

impl ExtVolume {
    /// Scan the volume: every inode, the journal, every folder, and
    /// optionally free space. Each entry comes with how its data was found.
    pub fn scan_detailed(
        &self,
        opts: ScanOptions,
        progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>,
    ) -> ScanResult {
        let mut s = Scanner {
            vol: self,
            inodes: BTreeMap::new(),
            journal: None,
            names: Vec::new(),
            cleared: Vec::new(),
            dotdot: HashMap::new(),
            encrypted_dirs: HashSet::new(),
            dir_blocks: HashMap::new(),
            parsed: HashSet::new(),
            leaves: HashMap::new(),
            stopped: false,
            folders_read: 0,
            skipped: Tally::new(module_path!(), "ext: inodes and folder blocks skipped or doubtful"),
        };
        s.read_inodes(opts.orphan_scan, progress);
        if !s.stopped {
            if progress(ScanProgress::ReadingJournal).is_break() {
                s.stopped = true;
            } else {
                s.read_journal();
                s.journal_inodes();
            }
        }
        if !s.stopped {
            s.read_folders(progress);
            s.journal_folders();
        }
        if opts.orphan_scan && !s.stopped {
            s.orphan_scan(progress);
        }
        log::debug!("ext: {} inodes read, {} folders read", s.inodes.len(), s.folders_read);
        s.skipped.log(log::Level::Info);
        s.into_result()
    }
}

impl Scanner<'_> {
    fn sb(&self) -> &crate::Superblock {
        &self.vol.sb
    }

    fn read_inodes(&mut self, all_slots: bool, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let vol = self.vol;
        let sb = vol.sb.clone();
        let isz = u64::from(sb.inode_size);
        let ipg = u64::from(sb.inodes_per_group);
        let flags_ok = crate::group::GroupDesc::flags_meaningful(&sb);
        let total = u64::from(sb.inodes_count);
        let per_chunk = (INODE_CHUNK / isz).max(1);
        let mut buf = Vec::new();
        for (g, d) in vol.groups.iter().enumerate() {
            let g = g as u64;
            let done = g * ipg;
            if progress(ScanProgress::ReadingInodes { done, total }).is_break() {
                self.stopped = true;
                return;
            }
            if d.inode_table == 0 || d.inode_table + vol.inode_table_blocks() > sb.blocks_count {
                self.skipped.note("", "inode table outside the volume", || format!("group {g}"));
                continue;
            }
            // Slots past the used part hold nothing of this file system,
            // but may hold inodes from before a format.
            let mut slots = ipg;
            if flags_ok && !all_slots {
                if d.flags & crate::group::INODE_UNINIT != 0 {
                    continue;
                }
                slots = ipg.saturating_sub(u64::from(d.itable_unused));
            }
            let mut i = 0;
            while i < slots {
                let n = per_chunk.min(slots - i);
                buf.resize((n * isz) as usize, 0);
                let at = d.inode_table * sb.block_size() + i * isz;
                if !vol.read_into(at, &mut buf) {
                    self.skipped.note("", "inode table partly unreadable", || format!("group {g}, at {at}"));
                }
                for k in 0..n {
                    let num = (g * ipg + i + k + 1) as u32;
                    let raw = &buf[(k * isz) as usize..((k + 1) * isz) as usize];
                    let allocated = vol.inode_allocated(num);
                    if allocated != Some(true) && raw.iter().all(|&b| b == 0) {
                        continue;
                    }
                    let Some(inode) = Inode::parse(&sb, num, raw) else {
                        self.skipped.note("", "inode too short", || format!("inode {num}"));
                        continue;
                    };
                    if allocated != Some(true) && (inode.mode == 0 || !inode.plausible()) {
                        continue;
                    }
                    if inode.checksum_ok == Some(false) {
                        self.skipped
                            .note("", "inode checksum failed (kept, marked doubtful)", || format!("inode {num}"));
                    }
                    self.inodes.insert(
                        num,
                        Ino {
                            allocated,
                            current: Some(Version { inode, at: Some(at + k * isz), src: Src::Current }),
                            history: Vec::new(),
                        },
                    );
                }
                i += n;
            }
        }
        let _ = progress(ScanProgress::ReadingInodes { done: total, total });
    }

    fn reader(&self, journal_first: bool) -> Reader<'_> {
        Reader { vol: self.vol, journal: self.journal.as_ref(), journal_first }
    }

    /// A version's block map, read the way its source suggests.
    fn mapping(&self, num: u32, v: &Version) -> Mapping {
        let sb = self.sb();
        let i = &v.inode;
        let mut r = self.reader(matches!(v.src, Src::Journal { .. }));
        if i.uses_extents() {
            let csum = sb
                .metadata_csum()
                .then(|| CsumCtx { inode_seed: extent::inode_seed(sb.csum_seed(), num, i.generation) });
            extent::extent_map(&i.block, sb.blocks_count, sb.block_size(), csum, &mut r)
        } else {
            let blocks = i.size.div_ceil(sb.block_size()).max(1);
            extent::indirect_map(&i.block, sb.blocks_count, sb.block_size(), blocks, &mut r)
        }
    }

    fn read_journal(&mut self) {
        let sb = self.vol.sb.clone();
        if !sb.has_compat(feature::COMPAT_HAS_JOURNAL) || sb.has_incompat(feature::INCOMPAT_JOURNAL_DEV) {
            return;
        }
        let jnum = if sb.journal_inum != 0 { sb.journal_inum } else { ino::JOURNAL };
        let cur = match self.inodes.get(&jnum).and_then(|i| i.current.clone()) {
            Some(v) => v,
            None => match self.vol.read_inode(jnum) {
                Some((inode, at)) => Version { inode, at: Some(at), src: Src::Current },
                None => return,
            },
        };
        let m = self.mapping(jnum, &cur);
        if m.runs.is_empty() {
            return;
        }
        let mut jd = JournalData {
            sb: JournalSb {
                block_size: 0,
                maxlen: 0,
                first: 0,
                sequence: 0,
                start: 0,
                incompat: 0,
                uuid: [0; 16],
                fast_commit_blocks: 0,
            },
            runs: m.runs,
            copies: HashMap::new(),
        };
        let Some(first) = jd.phys(0).and_then(|p| self.vol.read_block(p)) else { return };
        let Some(jsb) = JournalSb::parse(&first) else { return };
        if u64::from(jsb.block_size) != sb.block_size() {
            return;
        }
        jd.sb = jsb.clone();
        let bs = sb.block_size() as usize;
        let vol = self.vol;
        let runs = jd.runs.clone();
        let mut read = |j: u32, buf: &mut [u8]| {
            let n = buf.len() / bs;
            let mut ok = true;
            let mut k = 0;
            while k < n {
                let jj = u64::from(j) + k as u64;
                let Some(r) = runs.iter().find(|r| (r.logical..r.logical + r.len).contains(&jj)) else {
                    buf[k * bs..].fill(0);
                    return false;
                };
                let take = ((r.logical + r.len - jj) as usize).min(n - k);
                let phys = r.physical + jj - r.logical;
                ok &= vol.read_into(phys * bs as u64, &mut buf[k * bs..(k + take) * bs]);
                k += take;
            }
            ok
        };
        let logged = journal::scan(&jsb, &mut read);
        for l in logged {
            if l.fs_block < sb.blocks_count {
                jd.copies.entry(l.fs_block).or_default().push(l);
            }
        }
        for v in jd.copies.values_mut() {
            // Newest first; committed transactions before torn ones.
            v.sort_by_key(|l| (!l.committed, jsb.sequence.wrapping_sub(l.seq)));
        }
        self.journal = Some(jd);
    }

    /// Older versions of inodes, from journal copies of inode-table blocks.
    fn journal_inodes(&mut self) {
        let Some(j) = &self.journal else { return };
        let sb = self.vol.sb.clone();
        let isz = usize::from(sb.inode_size);
        let mut found: Vec<(u32, Version)> = Vec::new();
        for (&block, copies) in &j.copies {
            let Some(first) = self.vol.first_inode_in(block) else { continue };
            for l in copies {
                let Some(b) = j.read(self.vol, l) else { continue };
                let Some(phys) = j.phys(l.jblock) else { continue };
                for (k, raw) in b.chunks_exact(isz).enumerate() {
                    let num = first + k as u32;
                    if num > sb.inodes_count {
                        break;
                    }
                    // Live files need no history; live folders do (their
                    // older versions name files since deleted).
                    if self.inodes.get(&num).is_some_and(|e| {
                        e.live() && e.current.as_ref().is_some_and(|c| c.inode.file_type() != FileType::Directory)
                    }) {
                        continue;
                    }
                    let Some(inode) = Inode::parse(&sb, num, raw) else { continue };
                    if inode.links == 0 || inode.dtime != 0 || !inode.plausible() || inode.checksum_ok == Some(false) {
                        continue;
                    }
                    let v = Version {
                        inode,
                        at: Some(phys * sb.block_size() + (k * isz) as u64),
                        src: Src::Journal { seq: l.seq, age: j.age(l.seq) },
                    };
                    found.push((num, v));
                }
            }
        }
        for (num, v) in found {
            let e = self.inodes.entry(num).or_default();
            if e.history.len() < MAX_HISTORY
                && !e.history.iter().any(|h| h.inode.block == v.inode.block && h.inode.size == v.inode.size)
            {
                e.history.push(v);
            }
        }
        for e in self.inodes.values_mut() {
            e.history.sort_by_key(|v| match v.src {
                Src::Journal { age, .. } => age,
                Src::Current => 0,
            });
        }
    }

    /// The version whose data a deleted or stale inode is restored from.
    fn content_version(&self, num: u32) -> Option<Version> {
        let e = self.inodes.get(&num)?;
        if let Some(c) = &e.current
            && c.has_content()
            && c.inode.plausible()
        {
            return Some(c.clone());
        }
        // A copy from the journal belongs to this file if the generation
        // matches what the freed inode still says (it's kept on delete).
        let cur_gen = e.current.as_ref().filter(|c| c.inode.mode != 0).map(|c| c.inode.generation);
        e.history.iter().find(|h| h.has_content() && cur_gen.is_none_or(|g| g == h.inode.generation)).cloned()
    }

    /// The best idea of what an inode is (type, times), even without data.
    fn any_version(&self, num: u32) -> Option<Version> {
        let e = self.inodes.get(&num)?;
        self.content_version(num).or_else(|| e.current.clone().filter(|c| c.inode.plausible()))
    }

    fn dir_parse(&self, dx_root: bool) -> Parse {
        let sb = self.sb();
        Parse {
            filetype: sb.has_incompat(feature::INCOMPAT_FILETYPE),
            inodes_count: sb.inodes_count,
            slack: true,
            dx_root,
        }
    }

    /// Record a block of entries belonging to folder `dir`.
    fn take_entries(&mut self, dir: u32, entries: Vec<DirEntry>, live_block: bool, age: u64) {
        for e in entries {
            if e.name == b".." {
                if live_block || !self.dotdot.contains_key(&dir) {
                    self.dotdot.insert(dir, e.ino);
                }
                continue;
            }
            if e.name == b"." {
                continue;
            }
            if e.ino == 0 {
                if !self.cleared.iter().any(|(d, n, _)| *d == dir && *n == e.name) {
                    self.cleared.push((dir, e.name, e.file_type));
                }
                continue;
            }
            self.names.push(Named {
                dir,
                name: e.name,
                ino: e.ino,
                live: live_block && !e.deleted,
                age,
                from_gap: e.deleted,
            });
        }
    }

    /// Read every version of folder `num`: what's on disk now, and every
    /// older copy of its blocks in the journal.
    fn read_dir(&mut self, num: u32, v: &Version, live: bool) {
        self.folders_read += 1;
        let i = v.inode.clone();
        if i.has_flag(flag::ENCRYPT) {
            self.encrypted_dirs.insert(num);
        }
        if i.has_inline_data() {
            self.read_inline_dir(num, v, live);
            return;
        }
        let m = self.mapping(num, v);
        let indexed = i.has_flag(flag::INDEX);
        let mut logical_blocks = 0u64;
        for r in &m.runs {
            for k in 0..r.len {
                if logical_blocks >= MAX_DIR_BLOCKS {
                    return;
                }
                logical_blocks += 1;
                let block = r.physical + k;
                let first = r.logical + k == 0;
                self.dir_blocks.entry(block).or_insert(num);
                self.read_dir_block(num, block, first && indexed, first, live && v.src == Src::Current);
            }
        }
    }

    /// One folder block: its current contents and its journal copies.
    fn read_dir_block(&mut self, dir: u32, block: u64, dx_root: bool, first: bool, live: bool) {
        let p = self.dir_parse(dx_root);
        if self.parsed.insert((block, u32::MAX)) {
            match self.vol.read_block(block) {
                None => self.skipped.note("", "folder block unreadable or outside the volume", || {
                    format!("folder inode {dir}, block {block}")
                }),
                Some(b) => {
                    // A freed folder's block may have been reused since.
                    let ok = !dir::is_dx_node(&b)
                        && (live || !first || dir::dot_entries(&b).is_some_and(|(me, _)| me == dir));
                    if ok {
                        let parsed = dir::parse_block(&b, &p);
                        if !parsed.intact {
                            self.skipped.note(
                                "",
                                if live {
                                    "folder block damaged (entry chain broken); read as far as it goes"
                                } else {
                                    "deleted folder block damaged; dropped"
                                },
                                || format!("folder inode {dir}, block {block}"),
                            );
                        }
                        if live || parsed.intact {
                            self.take_entries(dir, parsed.entries, live, 0);
                        }
                    } else if !dir::is_dx_node(&b) {
                        self.skipped.note("", "deleted folder's block reused since", || {
                            format!("folder inode {dir}, block {block}")
                        });
                    }
                }
            }
        }
        let copies: Vec<Logged> = self.journal.as_ref().and_then(|j| j.copies.get(&block)).cloned().unwrap_or_default();
        for l in copies {
            if !self.parsed.insert((block, l.seq)) {
                continue;
            }
            let Some(j) = &self.journal else { break };
            let age = u64::from(j.age(l.seq)) + 1;
            let Some(b) = j.read(self.vol, &l) else { continue };
            if dir::is_dx_node(&b) || (first && dir::dot_entries(&b).is_some_and(|(me, _)| me != dir)) {
                continue;
            }
            let parsed = dir::parse_block(&b, &p);
            if parsed.intact {
                self.take_entries(dir, parsed.entries, false, age);
            }
        }
    }

    /// A folder kept inside its inode: the parent's number, then entries,
    /// continued in the `system.data` attribute.
    fn read_inline_dir(&mut self, num: u32, v: &Version, live: bool) {
        let mut versions = vec![v.clone()];
        if let Some(e) = self.inodes.get(&num) {
            versions.extend(e.history.iter().filter(|h| h.inode.has_inline_data()).cloned());
            if let Some(c) = &e.current
                && c.src != v.src
                && c.inode.has_inline_data()
            {
                versions.push(c.clone());
            }
        }
        let p = Parse { dx_root: false, ..self.dir_parse(false) };
        for ver in versions {
            let is_live = live && ver.src == Src::Current;
            let age = match ver.src {
                Src::Current => 0,
                Src::Journal { age, .. } => u64::from(age) + 1,
            };
            let raw = self.inode_bytes(&ver);
            let parent = le32(&ver.inode.block, 0).unwrap_or(0);
            if parent != 0 && (is_live || !self.dotdot.contains_key(&num)) {
                self.dotdot.insert(num, parent);
            }
            let mut entries = dir::parse_block(&ver.inode.block[4..], &p).entries;
            if let (Some(raw), Some((at, len))) = (raw, ver.inode.inline_xattr)
                && let Some(x) = raw.get(at..at + len)
            {
                entries.extend(dir::parse_block(x, &p).entries);
            }
            self.take_entries(num, entries, is_live, age);
        }
    }

    /// A version's raw inode bytes, read again (for inline data past `i_block`).
    fn inode_bytes(&self, v: &Version) -> Option<Vec<u8>> {
        let mut raw = vec![0u8; usize::from(self.sb().inode_size)];
        self.vol.read_into(v.at?, &mut raw).then_some(raw)
    }

    /// Read folders from the root down, then every other folder version.
    fn read_folders(&mut self, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let mut queue = vec![ino::ROOT];
        let mut seen = HashSet::new();
        while let Some(d) = queue.pop() {
            if !seen.insert(d) {
                continue;
            }
            if self.folders_read % 64 == 0
                && progress(ScanProgress::ReadingFolders { folders: self.folders_read }).is_break()
            {
                self.stopped = true;
                return;
            }
            let Some(e) = self.inodes.get(&d) else { continue };
            let live = e.live();
            let v = if live { e.current.clone() } else { self.content_version(d) };
            let Some(v) = v.filter(|v| v.inode.file_type() == FileType::Directory) else { continue };
            let before = self.names.len();
            self.read_dir(d, &v, live);
            for n in &self.names[before..] {
                if !seen.contains(&n.ino) && self.inodes.get(&n.ino).is_some_and(|e| self.is_dir_inode(e)) {
                    queue.push(n.ino);
                }
            }
        }
        // Folders nothing reached: deleted ones, and ones from before a format.
        let rest: Vec<u32> =
            self.inodes.iter().filter(|(n, e)| !seen.contains(*n) && self.is_dir_inode(e)).map(|(n, _)| *n).collect();
        for d in rest {
            let Some(e) = self.inodes.get(&d) else { continue };
            let live = e.live();
            let v = if live { e.current.clone() } else { self.content_version(d) };
            if let Some(v) = v {
                self.read_dir(d, &v, live);
            }
        }
    }

    fn is_dir_inode(&self, e: &Ino) -> bool {
        e.current.iter().chain(&e.history).any(|v| v.inode.file_type() == FileType::Directory)
    }

    /// Journal copies of folder blocks no known folder version points to:
    /// first blocks of folders say whose they are (`.`).
    fn journal_folders(&mut self) {
        let Some(j) = &self.journal else { return };
        let mut todo = Vec::new();
        for (&block, copies) in &j.copies {
            if self.dir_blocks.contains_key(&block) || self.vol.first_inode_in(block).is_some() {
                continue;
            }
            for l in copies {
                if let Some(b) = j.read(self.vol, l)
                    && let Some((me, _)) = dir::dot_entries(&b)
                    && me <= self.sb().inodes_count
                {
                    todo.push((me, block));
                    break;
                }
            }
        }
        for (me, block) in todo {
            self.read_dir_block(me, block, false, true, false);
        }
    }

    /// Read free space for folder blocks and extent blocks nothing points
    /// to any more.
    fn orphan_scan(&mut self, progress: &mut dyn FnMut(ScanProgress) -> ControlFlow<()>) {
        let vol = self.vol;
        let sb = vol.sb.clone();
        let bs = sb.block_size();
        // Inodes whose extent tree is gone, by the seed their leaves'
        // checksums would start from, shifted over a whole leaf of zeros.
        let cap = extent::block_capacity(bs);
        let tail = 12 + usize::from(cap) * 12;
        let mut wanted: HashMap<u32, u32> = HashMap::new();
        if sb.metadata_csum() {
            for (&num, e) in &self.inodes {
                if e.live() || self.content_version(num).is_some() {
                    continue;
                }
                let Some(c) = &e.current else { continue };
                if c.inode.uses_extents() && c.inode.file_type() == FileType::Regular {
                    let seed = extent::inode_seed(sb.csum_seed(), num, c.inode.generation);
                    wanted.insert(crc32c_zeros(seed, tail), num);
                }
            }
        }
        let free: Vec<Range<u64>> = vol.free_byte_ranges();
        let total: u64 = free.iter().map(|r| (r.end - r.start) / bs).sum();
        let mut done = 0u64;
        let mut found_dirs: Vec<(u32, u64)> = Vec::new();
        let mut buf = Vec::new();
        'outer: for r in free {
            let mut at = r.start;
            while at < r.end {
                if progress(ScanProgress::OrphanScan { done_blocks: done, total_blocks: total }).is_break() {
                    self.stopped = true;
                    break 'outer;
                }
                let n = ORPHAN_CHUNK.min(r.end - at);
                buf.resize(n as usize, 0);
                vol.read_into(at, &mut buf);
                for (k, b) in buf.chunks_exact(bs as usize).enumerate() {
                    let block = at / bs + k as u64;
                    if let Some((me, _)) = dir::dot_entries(b) {
                        if me <= sb.inodes_count && !self.dir_blocks.contains_key(&block) {
                            found_dirs.push((me, block));
                        }
                    } else if !wanted.is_empty()
                        && let Some(h) = extent::header(b)
                        && h.depth == 0
                        && h.max == cap
                        && h.entries > 0
                        && let Some(stored) = le32(b, tail)
                        && let Some(&num) = wanted.get(&(stored ^ crc32c(0, &b[..tail])))
                    {
                        self.leaves.entry(num).or_default().extend(extent::leaf_runs(b, h, sb.blocks_count));
                    }
                }
                done += n / bs;
                at += n;
            }
        }
        for (me, block) in found_dirs {
            self.dir_blocks.entry(block).or_insert(me);
            self.read_dir_block(me, block, false, true, false);
        }
        for runs in self.leaves.values_mut() {
            runs.sort_by_key(|r| r.logical);
            let mut end = 0;
            runs.retain(|r| {
                let ok = r.logical >= end;
                end = end.max(r.logical + r.len);
                ok
            });
        }
        if !self.stopped {
            let _ = progress(ScanProgress::OrphanScan { done_blocks: total, total_blocks: total });
        }
    }

    /// Inodes the file system keeps for itself.
    fn is_system(&self, num: u32, i: &Inode) -> bool {
        let sb = self.sb();
        (num < sb.first_ino && num != ino::ROOT)
            || num == sb.journal_inum
            || num == sb.orphan_file_inum
            || sb.quota_inums.contains(&num)
            || i.has_flag(flag::EA_INODE)
    }

    /// Build the nodes of the tree.
    fn nodes(&self) -> Vec<Node> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut primary: HashMap<u32, usize> = HashMap::new();
        let new_node =
            |num: u32, name: Option<String>, dir: Option<u32>, v: Option<Version>, state: State, found| Node {
                ino: num,
                name,
                parent_dir: dir,
                is_dir: v.as_ref().is_some_and(|v| v.inode.file_type() == FileType::Directory),
                state,
                version: v,
                found,
                leaf_runs: Vec::new(),
                link_of: None,
                encrypted_name: false,
                name_by_position: false,
                entry: None,
                layout: None,
            };
        let name_str = |n: &Named| String::from_utf8_lossy(&n.name).into_owned();

        // Live names, in live folders, of live inodes.
        let mut live_keys: HashSet<(u32, &[u8], u32)> = HashSet::new();
        for n in self.names.iter().filter(|n| n.live) {
            live_keys.insert((n.dir, &n.name, n.ino));
        }
        let mut seen_live: HashSet<(u32, &[u8], u32)> = HashSet::new();
        for n in self.names.iter().filter(|n| n.live) {
            if !seen_live.insert((n.dir, &n.name, n.ino)) {
                continue;
            }
            let Some(e) = self.inodes.get(&n.ino) else { continue };
            let Some(cur) = e.current.as_ref().filter(|_| e.live()) else { continue };
            if !matches!(cur.inode.file_type(), FileType::Regular | FileType::Directory)
                || self.is_system(n.ino, &cur.inode)
            {
                continue;
            }
            let mut node = new_node(n.ino, Some(name_str(n)), Some(n.dir), Some(cur.clone()), State::Live, Found::Live);
            node.encrypted_name = self.encrypted_dirs.contains(&n.dir);
            match primary.get(&n.ino) {
                Some(&p) if !node.is_dir => node.link_of = Some(p),
                Some(_) => continue, // a folder has one name
                None => {
                    primary.insert(n.ino, nodes.len());
                }
            }
            nodes.push(node);
        }

        // Deleted names: the newest name each inode had.
        let mut best: BTreeMap<u32, &Named> = BTreeMap::new();
        for n in self.names.iter().filter(|n| !n.live) {
            if live_keys.contains(&(n.dir, &n.name[..], n.ino)) {
                continue;
            }
            // Still exists (renamed, moved, or the number was reused).
            if primary.contains_key(&n.ino) || self.inodes.get(&n.ino).is_some_and(Ino::live) {
                continue;
            }
            if n.dir == n.ino {
                continue;
            }
            // A name its folder still listed (in an older copy) beats one
            // read from a gap; then the newer copy wins.
            match best.get(&n.ino) {
                Some(b) if (b.from_gap, b.age) <= (n.from_gap, n.age) => {}
                _ => {
                    best.insert(n.ino, n);
                }
            }
        }
        for (&num, n) in &best {
            let v = self.content_version(num);
            let any = v.clone().or_else(|| self.any_version(num));
            if let Some(a) = &any {
                if !matches!(a.inode.file_type(), FileType::Regular | FileType::Directory)
                    || self.is_system(num, &a.inode)
                {
                    continue;
                }
            } else if n.name.is_empty() {
                continue;
            }
            let state = self.state_of(num);
            let (found, version, leaf) = self.data_source(num, v);
            let mut node = new_node(num, Some(name_str(n)), Some(n.dir), version.or(any), state, found);
            node.leaf_runs = leaf;
            node.encrypted_name = self.encrypted_dirs.contains(&n.dir);
            primary.insert(num, nodes.len());
            nodes.push(node);
        }

        self.tie_cleared_names(&mut nodes, &mut primary);

        // Inodes with data (or folders) but no name: live ones nothing links
        // to, deleted ones whose name is gone, and ones from before a format.
        for (&num, e) in &self.inodes {
            if primary.contains_key(&num) || num == ino::ROOT {
                continue;
            }
            let v = if e.live() { e.current.clone() } else { self.content_version(num) };
            let Some(v) = v else { continue };
            if self.is_system(num, &v.inode) {
                continue;
            }
            let is_dir = v.inode.file_type() == FileType::Directory;
            if !is_dir && (v.inode.size == 0 || v.inode.file_type() != FileType::Regular) {
                continue;
            }
            let state = if e.live() { State::Live } else { self.state_of(num) };
            let (found, version, _) =
                if e.live() { (Found::Live, Some(v), Vec::new()) } else { self.data_source(num, Some(v)) };
            let node = new_node(num, None, self.dotdot.get(&num).copied().filter(|_| is_dir), version, state, found);
            primary.insert(num, nodes.len());
            nodes.push(node);
        }
        // Freed inodes whose extent blocks were found but nothing else.
        for (&num, runs) in &self.leaves {
            if primary.contains_key(&num) {
                continue;
            }
            let any = self.any_version(num);
            let mut node = new_node(num, None, None, any, self.state_of(num), Found::ExtentBlocks);
            node.leaf_runs = runs.clone();
            primary.insert(num, nodes.len());
            nodes.push(node);
        }

        // Folders named as parents but not found: their own name is gone.
        let mut k = 0;
        while k < nodes.len() {
            if let Some(d) = nodes[k].parent_dir
                && d != ino::ROOT
                && !primary.contains_key(&d)
                && self.inodes.get(&d).is_some_and(|e| self.is_dir_inode(e))
            {
                let state = self.state_of(d);
                let v = self.any_version(d);
                let mut node = new_node(d, None, self.dotdot.get(&d).copied(), v, state, Found::NameOnly);
                node.is_dir = true;
                primary.insert(d, nodes.len());
                nodes.push(node);
            }
            k += 1;
        }
        nodes
    }

    /// Give a name whose inode number was cleared (a deleted entry that
    /// led its folder block) to the freed inode it most likely named.
    ///
    /// The link itself is gone, so this goes by where the inode sits:
    /// a folder and the files made in it one after another get neighbouring
    /// inode numbers. A freed inode no name claims, whose nearest named
    /// inodes on both sides (or the one side there is) are in the same
    /// folder, is that folder's; the nearest one below may also be the
    /// folder itself (its first file). The two are tied only when the folder has exactly
    /// one such name and exactly one such inode, of a matching type;
    /// anything less certain stays apart (the inode under "Files with no
    /// name"), so a name is never given to the wrong file.
    fn tie_cleared_names(&self, nodes: &mut Vec<Node>, primary: &mut HashMap<u32, usize>) {
        if self.cleared.is_empty() {
            return;
        }
        // Folder → its cleared names, minus any it still has under a number.
        let mut names: HashMap<u32, Vec<(&[u8], u8)>> = HashMap::new();
        for (d, name, ft) in &self.cleared {
            let taken = nodes
                .iter()
                .any(|n| n.parent_dir == Some(*d) && n.name.as_deref().map(str::as_bytes) == Some(&name[..]));
            if !taken {
                names.entry(*d).or_default().push((name, *ft));
            }
        }
        if names.is_empty() {
            return;
        }
        // Inode → (its folder, whether it's a folder), for every inode that
        // has a name.
        let named: BTreeMap<u32, (u32, bool)> = nodes
            .iter()
            .filter(|n| n.name.is_some())
            .filter_map(|n| Some((n.ino, (n.parent_dir?, n.is_dir))))
            .collect();
        // Folder → freed, unnamed inodes with data that sit among its files.
        let mut orphans: HashMap<u32, Vec<(u32, Version)>> = HashMap::new();
        for (&num, e) in &self.inodes {
            if primary.contains_key(&num) || num == ino::ROOT || e.live() || self.state_of(num) != State::Deleted {
                continue;
            }
            let Some(v) = self.content_version(num) else { continue };
            if self.is_system(num, &v.inode) {
                continue;
            }
            // Folders the nearest named inodes allow, among those with a
            // cleared name.
            let below = named.range(..num).next_back().map(|(&n, &(d, is_dir))| [Some(d), is_dir.then_some(n)]);
            let above = named.range(num + 1..).next().map(|(_, &(d, _))| [Some(d), None]);
            let mut dirs = below.iter().chain(&above).flatten().flatten().copied().filter(|d| {
                names.contains_key(d)
                    && below.is_none_or(|b| b.contains(&Some(*d)))
                    && above.is_none_or(|a| a.contains(&Some(*d)))
            });
            let Some(dir) = dirs.next() else { continue };
            if dirs.any(|d| d != dir) {
                continue;
            }
            orphans.entry(dir).or_default().push((num, v));
        }
        let fits = |ft: u8, v: &Version| match (ft, v.inode.file_type()) {
            (0 | 1, FileType::Regular) => v.inode.size > 0,
            (0 | 2, FileType::Directory) => true,
            _ => false,
        };
        let mut dirs: Vec<u32> = names.keys().copied().collect();
        dirs.sort_unstable();
        for d in dirs {
            let (Some(ns), Some(os)) = (names.get(&d), orphans.get(&d)) else { continue };
            let ([(name, ft)], [(num, v)]) = (&ns[..], &os[..]) else { continue };
            if !fits(*ft, v) {
                continue;
            }
            let (found, version, leaf) = self.data_source(*num, Some(v.clone()));
            primary.insert(*num, nodes.len());
            nodes.push(Node {
                ino: *num,
                name: Some(String::from_utf8_lossy(name).into_owned()),
                parent_dir: Some(d),
                is_dir: v.inode.file_type() == FileType::Directory,
                state: State::Deleted,
                version,
                found,
                leaf_runs: leaf,
                link_of: None,
                encrypted_name: self.encrypted_dirs.contains(&d),
                name_by_position: true,
                entry: None,
                layout: None,
            });
        }
    }

    /// Whether a non-live inode was deleted here or left from before a format.
    fn state_of(&self, num: u32) -> State {
        let Some(e) = self.inodes.get(&num) else { return State::Deleted };
        match &e.current {
            Some(c) if e.allocated == Some(false) && c.inode.dtime == 0 && c.inode.links > 0 => State::Stale,
            _ => State::Deleted,
        }
    }

    /// Where a non-live inode's data comes from.
    fn data_source(&self, num: u32, v: Option<Version>) -> (Found, Option<Version>, Vec<Run>) {
        match v {
            Some(v) => {
                let f = match v.src {
                    Src::Current => Found::Inode,
                    Src::Journal { seq, .. } => Found::Journal { seq },
                };
                (f, Some(v), Vec::new())
            }
            None => match self.leaves.get(&num) {
                Some(runs) if !runs.is_empty() => (Found::ExtentBlocks, None, runs.clone()),
                _ => (Found::NameOnly, None, Vec::new()),
            },
        }
    }

    /// Where a node's bytes are.
    fn layout(&self, n: &Node) -> Layout {
        let sb = self.sb();
        let bs = sb.block_size();
        let mut l = Layout::default();
        if n.found == Found::ExtentBlocks {
            let end = n.leaf_runs.iter().map(|r| r.logical + r.len).max().unwrap_or(0);
            l.size = end * bs;
            runs_to_extents(&n.leaf_runs, l.size, bs, &mut l);
            l.evidence.push(Evidence::ChainFollowed);
        } else if n.found == Found::NameOnly {
            l.unsupported = true;
            l.evidence.push(Evidence::Unsupported { reason: NAME_ONLY_REASON.into() });
            return l;
        } else if let Some(v) = &n.version {
            let i = &v.inode;
            l.size = i.size;
            if i.has_inline_data() {
                let inline = i.size.min(I_BLOCK_LEN as u64);
                match v.at {
                    Some(at) => push_extent(&mut l.extents, Extent { offset: at + I_BLOCK as u64, len: inline }),
                    None => l.broken = true,
                }
                if i.size > inline {
                    match (v.at, i.inline_xattr) {
                        (Some(at), Some((off, len))) => {
                            let more = (i.size - inline).min(len as u64);
                            push_extent(&mut l.extents, Extent { offset: at + off as u64, len: more });
                            if inline + more < i.size {
                                l.broken = true;
                            }
                        }
                        _ => l.broken = true,
                    }
                }
            } else if i.size > 0 {
                let m = self.mapping(n.ino, v);
                runs_to_extents(&m.runs, i.size, bs, &mut l);
                if m.complete && !m.runs.is_empty() {
                    l.evidence.push(Evidence::ChainFollowed);
                } else {
                    l.broken = true;
                }
                if m.checksum_bad {
                    l.evidence.push(Evidence::MetadataChecksumInvalid);
                }
            }
            if i.has_flag(flag::ENCRYPT) {
                l.unsupported = true;
                l.evidence.push(Evidence::Unsupported { reason: ENCRYPTED_REASON.into() });
            }
        }
        l
    }

    fn into_result(self) -> ScanResult {
        let mut nodes = self.nodes();
        // Hard links share the first name's layout.
        let layouts: Vec<Option<Layout>> =
            nodes.iter().map(|n| (n.link_of.is_none() && !n.is_dir).then(|| self.layout(n))).collect();
        for (n, l) in nodes.iter_mut().zip(layouts) {
            if l.is_some() {
                n.layout = l;
            }
        }
        let primary: HashMap<u32, usize> =
            nodes.iter().enumerate().filter(|(_, n)| n.link_of.is_none()).map(|(i, n)| (n.ino, i)).collect();
        let parent_of = |i: usize| -> Parent {
            let n = &nodes[i];
            match n.parent_dir {
                None if n.name.is_none() && !n.is_dir => Parent::Nameless,
                None => Parent::LostDir(n.ino),
                Some(ino::ROOT) if n.state == State::Stale => Parent::LostDir(ino::ROOT),
                Some(ino::ROOT) => Parent::Root,
                Some(d) => match primary.get(&d) {
                    Some(&p) if p != i && nodes[p].is_dir => Parent::Node(p),
                    _ => Parent::LostDir(d),
                },
            }
        };
        let parents: Vec<Parent> = (0..nodes.len()).map(parent_of).collect();
        let mut children: BTreeMap<Parent, Vec<usize>> = BTreeMap::new();
        for (i, p) in parents.iter().enumerate() {
            children.entry(*p).or_default().push(i);
        }
        for c in children.values_mut() {
            c.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
        }

        let mut em = Emitter { nodes, res: ScanResult::default(), emitted: Vec::new() };
        em.emitted = vec![false; em.nodes.len()];
        em.emit_under(&children, Parent::Root, None, false, false);
        let mut lost_top: Option<EntryId> = None;
        let lost_keys: Vec<Parent> =
            children.keys().copied().filter(|k| matches!(k, Parent::LostDir(_) | Parent::Nameless)).collect();
        for key in lost_keys {
            if children.get(&key).is_none_or(|c| c.iter().all(|&i| em.emitted[i])) {
                continue;
            }
            let top =
                *lost_top.get_or_insert_with(|| em.res.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            match key {
                Parent::LostDir(d) => {
                    // A folder that is itself a node (no name, no parent) is
                    // the group; others get a synthetic folder.
                    let own: Vec<usize> = children[&key].iter().copied().filter(|&i| em.nodes[i].ino == d).collect();
                    let rest: Vec<usize> = children[&key].iter().copied().filter(|&i| em.nodes[i].ino != d).collect();
                    for i in own {
                        em.emit_from(&children, vec![(i, Some(top), false, true)]);
                    }
                    if !rest.is_empty() {
                        let name = if d == ino::ROOT {
                            "Earlier top folder".to_string()
                        } else {
                            format!("Folder (inode {d})")
                        };
                        let g = em.res.listing.push(NewEntry::synthetic_dir(Some(top), name));
                        let q = rest.into_iter().rev().map(|i| (i, Some(g), false, true)).collect();
                        em.emit_from(&children, q);
                    }
                }
                _ => {
                    let g = em.res.listing.push(NewEntry::synthetic_dir(Some(top), "Files with no name"));
                    em.emit_under(&children, key, Some(g), false, true);
                }
            }
        }
        // Anything left is only reachable through a parent cycle.
        while let Some(i) = (0..em.nodes.len()).find(|&i| !em.emitted[i]) {
            let top =
                *lost_top.get_or_insert_with(|| em.res.listing.push(NewEntry::synthetic_dir(None, "Lost folders")));
            em.emit_from(&children, vec![(i, Some(top), false, true)]);
        }
        em.classify(self.vol);
        em.res
    }
}

/// File-order runs to byte extents and sparse holes, cut at `size`.
fn runs_to_extents(runs: &[Run], size: u64, bs: u64, l: &mut Layout) {
    let mut pos = 0u64; // file byte position reached
    for r in runs {
        let start = r.logical.saturating_mul(bs);
        if start >= size {
            break;
        }
        if start > pos {
            l.evidence.push(Evidence::SparseHole { offset: pos, len: start - pos });
        }
        let len = (r.len * bs).min(size - start);
        if r.unwritten {
            l.evidence.push(Evidence::SparseHole { offset: start, len });
        } else {
            push_extent(&mut l.extents, Extent { offset: r.physical * bs, len });
            l.blocks.push(r.physical..r.physical + len.div_ceil(bs));
        }
        pos = start + len;
    }
    if pos < size && !runs.is_empty() {
        // Past the last run: a hole at the end (truncate -s), zeros.
        l.evidence.push(Evidence::SparseHole { offset: pos, len: size - pos });
    }
}

struct Emitter {
    nodes: Vec<Node>,
    res: ScanResult,
    emitted: Vec<bool>,
}

impl Emitter {
    fn emit_under(
        &mut self,
        children: &BTreeMap<Parent, Vec<usize>>,
        key: Parent,
        parent: Option<EntryId>,
        deleted: bool,
        lost: bool,
    ) {
        let q = children.get(&key).into_iter().flatten().rev().map(|&i| (i, parent, deleted, lost)).collect();
        self.emit_from(children, q);
    }

    /// Depth first and iterative, so a deep (or hostile) tree can't
    /// overflow the stack.
    fn emit_from(
        &mut self,
        children: &BTreeMap<Parent, Vec<usize>>,
        mut queue: Vec<(usize, Option<EntryId>, bool, bool)>,
    ) {
        while let Some((i, parent, deleted, lost)) = queue.pop() {
            if std::mem::replace(&mut self.emitted[i], true) {
                continue;
            }
            let id = self.emit(i, parent, deleted, lost);
            let deleted = deleted || self.nodes[i].state != State::Live;
            queue.extend(
                children.get(&Parent::Node(i)).into_iter().flatten().rev().map(|&c| (c, Some(id), deleted, lost)),
            );
        }
    }

    fn emit(&mut self, i: usize, parent: Option<EntryId>, deleted: bool, lost: bool) -> EntryId {
        let n = &self.nodes[i];
        let origin = match n.state {
            State::Stale => Origin::Orphaned,
            State::Deleted => Origin::Deleted,
            State::Live if deleted => Origin::Deleted,
            State::Live if lost => Origin::Orphaned,
            State::Live => Origin::Live,
        };
        let name = match (&n.name, n.encrypted_name) {
            (Some(_), true) => format!("Encrypted name (inode {})", n.ino),
            (Some(s), false) if !s.is_empty() => s.clone(),
            _ if n.is_dir => format!("Folder (inode {})", n.ino),
            _ => format!("File (inode {})", n.ino),
        };
        let link_layout = n.link_of.and_then(|p| self.nodes[p].layout.clone());
        let layout = n.layout.clone().or(link_layout).unwrap_or_default();
        let mut evidence = Vec::new();
        if let Some(v) = &n.version {
            match v.inode.checksum_ok {
                Some(true) => evidence.push(Evidence::MetadataChecksumValid),
                Some(false) => evidence.push(Evidence::MetadataChecksumInvalid),
                None => {}
            }
        }
        evidence.extend(layout.evidence.iter().cloned());
        if n.state == State::Deleted {
            evidence.push(Evidence::MarkedDeleted);
        }
        if n.name_by_position {
            evidence.push(Evidence::NameMatchedByPosition);
        }
        let v = n.version.as_ref().map(|v| &v.inode);
        let entry = NewEntry {
            parent,
            name,
            kind: if n.is_dir { EntryKind::Directory } else { EntryKind::File },
            origin,
            size: if n.is_dir { 0 } else { layout.size },
            extents: if n.is_dir { Vec::new() } else { layout.extents.clone() },
            created: v.and_then(|i| i.crtime).and_then(|t| t.timestamp()),
            modified: v.and_then(|i| i.mtime.timestamp()),
            accessed: v.and_then(|i| i.atime.timestamp()),
            recoverability: Recoverability::Full,
            evidence,
            record_offset: n.version.as_ref().and_then(|v| v.at),
        };
        let id = self.res.listing.push(entry);
        self.res.found.push((id, n.found));
        self.nodes[i].entry = Some(id);
        id
    }

    /// Work out how much of each deleted or stale file is still its own:
    /// live files (the bitmap) own their blocks; among the rest, newer
    /// beats older.
    fn classify(&mut self, vol: &ExtVolume) {
        let cand = |n: &Node| n.state != State::Live && !n.is_dir && n.link_of.is_none() && n.entry.is_some();
        let rank = |n: &Node| {
            // The latest of written, changed and created: when its blocks
            // were last its own.
            let t = n
                .version
                .as_ref()
                .map(|v| v.inode.mtime.max(v.inode.ctime).max(v.inode.crtime.unwrap_or_default()))
                .unwrap_or_default();
            (n.state == State::Deleted, t, n.ino)
        };
        // Sweep the candidates' blocks to find overlaps.
        let mut events: Vec<(u64, bool, usize)> = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            if !cand(n) {
                continue;
            }
            for r in n.layout.iter().flat_map(|l| &l.blocks) {
                events.push((r.start, true, i));
                events.push((r.end, false, i));
            }
        }
        events.sort_unstable();
        let ranks: Vec<_> = self.nodes.iter().map(rank).collect();
        let mut active: BTreeMap<(_, usize), u32> = BTreeMap::new();
        let mut lost: HashMap<usize, u64> = HashMap::new();
        let mut lost_ranges: HashMap<usize, Vec<Range<u64>>> = HashMap::new();
        let mut k = 0;
        while k < events.len() {
            let pos = events[k].0;
            while k < events.len() && events[k].0 == pos {
                let (_, start, i) = events[k];
                let key = (ranks[i], i);
                if start {
                    *active.entry(key).or_default() += 1;
                } else if let Some(c) = active.get_mut(&key) {
                    *c -= 1;
                    if *c == 0 {
                        active.remove(&key);
                    }
                }
                k += 1;
            }
            let Some(next) = events.get(k).map(|e| e.0) else { break };
            if active.len() > 1
                && let Some((&(_, owner), _)) = active.last_key_value()
            {
                for &(_, i) in active.keys() {
                    if i != owner {
                        *lost.entry(i).or_default() += next - pos;
                        lost_ranges.entry(i).or_default().push(pos..next);
                    }
                }
            }
        }
        for i in 0..self.nodes.len() {
            let n = &self.nodes[i];
            let Some(id) = n.entry else { continue };
            let Some(l) = &n.layout else { continue };
            let Some(e) = self.res.listing.entries.get_mut(id.0 as usize) else { continue };
            if !cand(n) {
                if !n.is_dir && (l.broken || l.unsupported) {
                    e.recoverability = Recoverability::Damaged;
                }
                continue;
            }
            if n.found == Found::NameOnly {
                e.recoverability = Recoverability::NameOnly;
                continue;
            }
            let total: u64 = l.blocks.iter().map(|r| r.end - r.start).sum();
            let overlapped = lost.get(&i).copied().unwrap_or(0);
            let mut in_use = overlapped;
            let theirs = lost_ranges.remove(&i).unwrap_or_default();
            for r in &l.blocks {
                for b in r.clone() {
                    if !theirs.iter().any(|t| t.contains(&b)) && vol.block_allocated(b) == Some(true) {
                        in_use += 1;
                    }
                }
            }
            if in_use > 0 {
                e.evidence.push(Evidence::ClustersInUse { in_use, total });
            }
            if overlapped > 0 {
                e.evidence.push(Evidence::OverlapsNewerFile { clusters: overlapped });
            }
            let r = Recoverability::from_reuse(in_use, total);
            e.recoverability = match r {
                Recoverability::NameOnly => r,
                _ if l.broken || l.unsupported => Recoverability::Damaged,
                other => other,
            };
        }
        // Hard links say what the file they share says.
        for i in 0..self.nodes.len() {
            if let (Some(id), Some(of)) = (self.nodes[i].entry, self.nodes[i].link_of)
                && let Some(src) = self.nodes[of].entry.and_then(|s| self.res.listing.get(s))
            {
                let (r, mut ev) = (src.recoverability, src.evidence.clone());
                // How the name was found is the link's own.
                ev.retain(|v| *v != Evidence::NameMatchedByPosition);
                if self.nodes[i].name_by_position {
                    ev.push(Evidence::NameMatchedByPosition);
                }
                if let Some(e) = self.res.listing.entries.get_mut(id.0 as usize) {
                    e.recoverability = r;
                    e.evidence = ev;
                }
            }
        }
    }
}
