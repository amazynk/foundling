//! Directory entries and entry sets.
//!
//! A file is an *entry set*:
//! - a File entry (`0x85`),
//! - a Stream Extension entry (`0xC0`) holding size, first cluster and flags,
//! - one or more File Name entries (`0xC1`) holding 15 UTF-16 units each,
//! - optionally, vendor entries.
//!
//! The File entry holds a 16-bit checksum over the whole set. Deleting a
//! file clears bit 7 of every entry type and changes nothing else. So for a
//! deleted set, setting those bits back and recomputing the checksum checks
//! the recovered entry exactly.

use foundling_core::Timestamp;

use crate::{time, u16le, u32le, u64le};

pub const ENTRY: usize = 32;

pub mod ty {
    pub const IN_USE: u8 = 0x80;
    pub const BITMAP: u8 = 0x81;
    pub const UPCASE: u8 = 0x82;
    pub const LABEL: u8 = 0x83;
    pub const FILE: u8 = 0x85;
    pub const STREAM: u8 = 0xC0;
    pub const NAME: u8 = 0xC1;
}

pub const ATTR_DIRECTORY: u16 = 0x10;
pub const FLAG_ALLOCATION_POSSIBLE: u8 = 0x01;
pub const FLAG_NO_FAT_CHAIN: u8 = 0x02;

/// The Stream Extension's fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub flags: u8,
    pub name_length: u8,
    pub name_hash: u16,
    pub valid_data_length: u64,
    pub first_cluster: u32,
    pub data_length: u64,
}

/// One parsed entry set, live or deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrySet {
    /// Byte offset of the File entry within the buffer it was parsed from.
    pub offset: usize,
    pub in_use: bool,
    pub secondary_count: u8,
    pub attributes: u16,
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub stream: Stream,
    pub name_units: Vec<u16>,
    pub name: String,
    pub checksum_ok: bool,
}

impl EntrySet {
    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }

    pub fn no_fat_chain(&self) -> bool {
        self.stream.flags & FLAG_NO_FAT_CHAIN != 0
    }

    /// Bytes this set occupies in the directory.
    pub fn len_bytes(&self) -> usize {
        (usize::from(self.secondary_count) + 1) * ENTRY
    }
}

/// The entry set checksum, computed as if every entry were in use.
pub fn set_checksum(set: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        // Undo deletion: bit 7 of each entry's type byte.
        let b = if i % ENTRY == 0 { b | ty::IN_USE } else { b };
        sum = sum.rotate_right(1).wrapping_add(u16::from(b));
    }
    sum
}

/// Try to parse an entry set starting at byte `at` of `buf`.
///
/// Live and deleted sets are both accepted, but every entry of a set must
/// share the same in-use state: a mix means the slots were reused. The
/// checksum is computed and reported but not required, so callers decide
/// how strict to be.
pub fn parse_set(buf: &[u8], at: usize) -> Option<EntrySet> {
    parse_set_why(buf, at).ok()
}

/// [`parse_set`], saying why not.
pub fn parse_set_why(buf: &[u8], at: usize) -> Result<EntrySet, &'static str> {
    let file = buf.get(at..at + ENTRY).ok_or("cut off")?;
    if file[0] & !ty::IN_USE != ty::FILE & !ty::IN_USE {
        return Err("not a File entry");
    }
    let in_use = file[0] & ty::IN_USE != 0;
    let secondary_count = file[1];
    if !(2..=18).contains(&secondary_count) {
        return Err("implausible secondary count");
    }
    let total = (usize::from(secondary_count) + 1) * ENTRY;
    let set = buf.get(at..at + total).ok_or("cut off at the end of the folder")?;
    let entry = |i: usize| &set[i * ENTRY..(i + 1) * ENTRY];
    let type_ok = |t: u8, want: u8| t & !ty::IN_USE == want & !ty::IN_USE && (t & ty::IN_USE != 0) == in_use;

    let st = entry(1);
    if !type_ok(st[0], ty::STREAM) {
        return Err("no stream extension entry");
    }
    let stream = Stream {
        flags: st[1],
        name_length: st[3],
        name_hash: u16le(st, 4),
        valid_data_length: u64le(st, 8),
        first_cluster: u32le(st, 20),
        data_length: u64le(st, 24),
    };
    if stream.name_length == 0 || stream.valid_data_length > stream.data_length {
        return Err("size mismatch in the stream entry");
    }
    let name_entries = usize::from(stream.name_length).div_ceil(15);
    if 1 + name_entries > usize::from(secondary_count) {
        return Err("name longer than the set");
    }
    let mut name_units = Vec::with_capacity(usize::from(stream.name_length));
    for i in 0..name_entries {
        let ne = entry(2 + i);
        if !type_ok(ne[0], ty::NAME) {
            return Err("a name entry is missing");
        }
        for k in 0..15 {
            if name_units.len() < usize::from(stream.name_length) {
                name_units.push(u16le(ne, 2 + k * 2));
            }
        }
    }
    // Any further secondaries (vendor extensions) must at least be secondary
    // entries in the same state.
    for i in 2 + name_entries..=usize::from(secondary_count) {
        let t = entry(i)[0];
        if t & 0x40 == 0 || (t & ty::IN_USE != 0) != in_use {
            return Err("a secondary entry is out of place");
        }
    }

    let stored = u16le(file, 2);
    let attributes = u16le(file, 4);
    Ok(EntrySet {
        offset: at,
        in_use,
        secondary_count,
        attributes,
        created: time::decode(u32le(file, 8), file[20], file[22]),
        modified: time::decode(u32le(file, 12), file[21], file[23]),
        accessed: time::decode(u32le(file, 16), 0, file[24]),
        name: String::from_utf16_lossy(&name_units),
        name_units,
        stream,
        checksum_ok: set_checksum(set) == stored,
    })
}

/// Every entry set in `buf`, live or deleted, in on-disk order.
///
/// After a successful parse the scan jumps past the whole set. Otherwise it
/// moves forward one slot, so a set that overwrote part of an older deleted
/// one is still found.
pub fn entry_sets(buf: &[u8]) -> impl Iterator<Item = EntrySet> + '_ {
    entry_sets_with(buf, |_, _| {})
}

/// [`entry_sets`], also telling `rejected` about each in-use File entry
/// whose set doesn't parse (deleted slots are left alone: they are often
/// partly reused), with its offset and why.
pub fn entry_sets_with<'a>(
    buf: &'a [u8],
    mut rejected: impl FnMut(usize, &'static str) + 'a,
) -> impl Iterator<Item = EntrySet> + 'a {
    gen move {
        let mut at = 0;
        while at + ENTRY <= buf.len() {
            match parse_set_why(buf, at) {
                Ok(set) => {
                    at += set.len_bytes();
                    yield set;
                }
                Err(why) => {
                    if buf[at] == ty::FILE {
                        rejected(at, why);
                    }
                    at += ENTRY;
                }
            }
        }
    }
}

/// A cheap check for whether a cluster could hold directory entries, used
/// to skip most data clusters during orphan scanning.
pub fn may_contain_entry_set(buf: &[u8]) -> bool {
    buf.as_chunks::<ENTRY>().0.iter().any(|e| e[0] & !ty::IN_USE == ty::FILE & !ty::IN_USE && (2..=18).contains(&e[1]))
}

/// The root directory's critical entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootSpecials {
    /// `(first_cluster, data_length)` of the first allocation bitmap.
    pub bitmap: Option<(u32, u64)>,
    /// `(checksum, first_cluster, data_length)` of the up-case table.
    pub upcase: Option<(u32, u32, u64)>,
    pub label: Option<String>,
}

pub fn root_specials(buf: &[u8]) -> RootSpecials {
    let mut s = RootSpecials::default();
    for e in buf.as_chunks::<ENTRY>().0 {
        match e[0] {
            ty::BITMAP if s.bitmap.is_none() && e[1] & 1 == 0 => {
                s.bitmap = Some((u32le(e, 20), u64le(e, 24)));
            }
            ty::UPCASE if s.upcase.is_none() => {
                s.upcase = Some((u32le(e, 4), u32le(e, 20), u64le(e, 24)));
            }
            ty::LABEL if s.label.is_none() => {
                let n = usize::from(e[1].min(11));
                let units: Vec<u16> = (0..n).map(|k| u16le(e, 2 + k * 2)).collect();
                s.label = Some(String::from_utf16_lossy(&units));
            }
            _ => {}
        }
    }
    s
}
