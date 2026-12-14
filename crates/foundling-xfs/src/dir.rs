//! Folders (XFS Algorithms & Data Structures, "Directories").
//!
//! Short-form folders live in the inode. Larger ones keep their names in
//! *data blocks* (the single block of a block folder, or the data blocks
//! below 32 GiB of a leaf or node folder); the leaf, node and free-index
//! blocks above that only index them, so names are read from the data
//! blocks alone, whatever the folder's form.
//!
//! A removed entry becomes part of an unused region: `0xffff` and the
//! region's length over the first four bytes of its inode number, and the
//! region's offset in its last two bytes. The rest (the low half of the
//! inode number, the name) stays until reused, so unused regions are
//! searched for entries that fit.

use crate::sb::Superblock;
use crate::{be16, be32, be64, crc};

/// Byte offset in a folder where its leaf blocks start: data blocks are
/// below it.
pub const LEAF_OFFSET: u64 = 32 << 30;

/// A name in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub ino: u64,
    /// Folder entry file type (1 file, 2 folder), when the volume keeps it.
    pub ftype: Option<u8>,
    /// Found in an unused region (or a short-form folder's leftovers): the
    /// file was removed.
    pub removed: bool,
    /// Only the low 32 bits of the inode number survived.
    pub ino_low_only: bool,
    /// Where the entry's bytes are on the volume.
    pub at: u64,
}

pub const FT_REG: u8 = 1;
pub const FT_DIR: u8 = 2;

fn name_ok(n: &[u8]) -> bool {
    !n.is_empty() && !n.contains(&0) && !n.contains(&b'/') && n != b"." && n != b".."
}

/// The entries of a short-form folder (`b`: the inode's data fork bytes,
/// all of them, so leftovers past `size` can be searched too). `at` is
/// where the fork is on the volume. Returns the parent's inode number and
/// the entries.
pub fn shortform(b: &[u8], size: usize, sb: &Superblock, at: u64) -> (Option<u64>, Vec<Entry>) {
    let mut out = Vec::new();
    let (Some(&count), Some(&i8count)) = (b.first(), b.get(1)) else { return (None, out) };
    let wide = i8count > 0;
    let ilen = if wide { 8 } else { 4 };
    let ino_at = |p: usize| if wide { be64(b, p) } else { be32(b, p).map(u64::from) };
    let parent = ino_at(2);
    let ft = usize::from(sb.ftype);
    let mut p = 2 + ilen;
    let live_end = size.min(b.len());
    let n = usize::from(if wide { i8count } else { count });
    for _ in 0..n {
        let Some(&len) = b.get(p) else { break };
        let len = usize::from(len);
        let end = p + 3 + len + ft + ilen;
        if len == 0 || end > live_end {
            break;
        }
        let name = &b[p + 3..p + 3 + len];
        let ftype = if sb.ftype { b.get(p + 3 + len).copied() } else { None };
        if let Some(ino) = ino_at(p + 3 + len + ft) {
            out.push(Entry { name: name.to_vec(), ino, ftype, removed: false, ino_low_only: false, at: at + p as u64 });
        }
        p = end;
    }
    // Leftovers: when a short-form folder shrinks, the bytes past its new
    // end stay as they were. Entries there that no live entry repeats are
    // names of removed files.
    let mut q = p.max(live_end);
    while q < b.len() {
        let Some(&len) = b.get(q) else { break };
        let len = usize::from(len);
        let end = q + 3 + len + ft + ilen;
        if len == 0 || end > b.len() {
            q += 1;
            continue;
        }
        let name = &b[q + 3..q + 3 + len];
        let ftype = if sb.ftype { b.get(q + 3 + len).copied() } else { None };
        let ino = ino_at(q + 3 + len + ft).unwrap_or(0);
        let plausible = name_ok(name)
            && ftype.is_none_or(|t| (1..=7).contains(&t))
            && ino != 0
            && ino <= sb.max_ino()
            && sb.inode_byte(ino).is_some();
        if plausible {
            if !out.iter().any(|e| e.name == name) {
                out.push(Entry {
                    name: name.to_vec(),
                    ino,
                    ftype,
                    removed: true,
                    ino_low_only: false,
                    at: at + q as u64,
                });
            }
            q = end;
        } else {
            q += 1;
        }
    }
    (parent, out)
}

/// What a folder data block holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    pub entries: Vec<Entry>,
    /// Version 5: the block's CRC matched.
    pub crc_ok: Option<bool>,
    /// The block had a data-block magic at all.
    pub valid: bool,
}

/// Size of an entry with a name of `len` bytes.
fn entsize(len: usize, ftype: bool) -> usize {
    (8 + 1 + len + usize::from(ftype) + 2).next_multiple_of(8)
}

/// Parse a folder data block (`b`: one folder block) found at `at`.
pub fn data_block(b: &[u8], sb: &Superblock, at: u64, owner: u64) -> Block {
    let mut out = Block::default();
    let magic = be32(b, 0).unwrap_or(0);
    let (block_form, hdr) = match (magic, sb.has_crc()) {
        (0x5844_3242, false) => (true, 16),  // XD2B
        (0x5844_3244, false) => (false, 16), // XD2D
        (0x5844_4233, true) => (true, 64),   // XDB3
        (0x5844_4433, true) => (false, 64),  // XDD3
        _ => return out,
    };
    out.valid = true;
    if sb.has_crc() {
        let own = be64(b, 8) == Some(at >> 9) && b.get(24..40) == Some(&sb.meta_uuid[..]) && be64(b, 40) == Some(owner);
        out.crc_ok = Some(own && crc::verify(b, 4) == Some(true));
    }
    let mut end = b.len();
    if block_form {
        // Tail: count and stale; the leaf entries before it.
        let count = be32(b, b.len().saturating_sub(8)).unwrap_or(0) as usize;
        end = b.len().saturating_sub(8).saturating_sub(count.saturating_mul(8)).max(hdr);
    }
    let mut p = hdr;
    while p + 8 <= end {
        if be16(b, p) == Some(0xffff) {
            let len = usize::from(be16(b, p + 2).unwrap_or(0));
            if len < 8 || len % 8 != 0 || p + len > end {
                // Damaged: search the rest as if unused.
                search_unused(b, sb, at, p, end, &mut out.entries);
                break;
            }
            search_unused(b, sb, at, p, p + len, &mut out.entries);
            p += len;
            continue;
        }
        let ino = be64(b, p).unwrap_or(0);
        let len = usize::from(b[p + 8]);
        let size = entsize(len, sb.ftype);
        if len == 0 || p + size > end {
            search_unused(b, sb, at, p, end, &mut out.entries);
            break;
        }
        let name = &b[p + 9..p + 9 + len];
        let ftype = if sb.ftype { Some(b[p + 9 + len]) } else { None };
        if name != b"." && name != b".." {
            out.entries.push(Entry {
                name: name.to_vec(),
                ino,
                ftype,
                removed: false,
                ino_low_only: false,
                at: at + p as u64,
            });
        }
        p += size;
    }
    out
}

/// Look through the unused bytes `from..to` of a folder block for entries
/// that were removed.
fn search_unused(b: &[u8], sb: &Superblock, at: u64, from: usize, to: usize, out: &mut Vec<Entry>) {
    let mut k = from;
    while k + 16 <= to {
        let head = k == from || be16(b, k) == Some(0xffff);
        let len = usize::from(b[k + 8]);
        let size = entsize(len, sb.ftype);
        let fits = len > 0 && k + 9 + len + usize::from(sb.ftype) <= to;
        if !fits {
            k += 8;
            continue;
        }
        let name = &b[k + 9..k + 9 + len];
        let ftype = if sb.ftype { Some(b[k + 9 + len]) } else { None };
        // The tag says where the entry starts, unless the region's own
        // tag (in its last two bytes) took its place.
        let tag_at = k + size - 2;
        let tag_ok = tag_at + 2 >= to || be16(b, tag_at).is_some_and(|t| usize::from(t) == k);
        let (ino, low_only) = if head {
            (u64::from(be32(b, k + 4).unwrap_or(0)), sb.max_ino() > u64::from(u32::MAX))
        } else {
            (be64(b, k).unwrap_or(0), false)
        };
        let plausible = name_ok(name)
            && ftype.is_none_or(|t| (1..=7).contains(&t))
            && tag_ok
            && ino != 0
            && (low_only || (ino <= sb.max_ino() && sb.inode_byte(ino).is_some()));
        if plausible {
            out.push(Entry {
                name: name.to_vec(),
                ino,
                ftype,
                removed: true,
                ino_low_only: low_only,
                at: at + k as u64,
            });
            k += size;
        } else {
            k += 8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb() -> Superblock {
        let mut b = vec![0u8; 512];
        b[0..4].copy_from_slice(b"XFSB");
        b[4..8].copy_from_slice(&4096u32.to_be_bytes());
        b[8..16].copy_from_slice(&16384u64.to_be_bytes());
        b[84..88].copy_from_slice(&4096u32.to_be_bytes());
        b[88..92].copy_from_slice(&4u32.to_be_bytes());
        b[100..102].copy_from_slice(&0xB4A4u16.to_be_bytes());
        b[102..104].copy_from_slice(&512u16.to_be_bytes());
        b[104..106].copy_from_slice(&256u16.to_be_bytes());
        b[106..108].copy_from_slice(&16u16.to_be_bytes());
        b[120] = 12;
        b[122] = 8;
        b[123] = 4;
        b[124] = 12;
        b[200..204].copy_from_slice(&0x200u32.to_be_bytes());
        Superblock::parse(&b).unwrap_or_else(|e| panic!("{e}"))
    }

    fn entry(ino: u64, name: &[u8], ft: u8, at: usize) -> Vec<u8> {
        let mut v = ino.to_be_bytes().to_vec();
        v.push(name.len() as u8);
        v.extend(name);
        v.push(ft);
        v.resize(entsize(name.len(), true) - 2, 0);
        v.extend((at as u16).to_be_bytes());
        v
    }

    #[test]
    fn removed_entries_are_found_in_unused_space() {
        let sb = sb();
        let mut b = vec![0u8; 4096];
        b[0..4].copy_from_slice(b"XD2D");
        let mut p = 16;
        for (ino, name) in [(131u64, &b"keep.txt"[..]), (132, b"gone photo.jpg"), (133, b"also gone.mov")] {
            let e = entry(ino, name, FT_REG, p);
            b[p..p + e.len()].copy_from_slice(&e);
            p += e.len();
        }
        // The rest of the block is one unused region.
        let rest = 4096 - p;
        b[p..p + 2].copy_from_slice(&0xffffu16.to_be_bytes());
        b[p + 2..p + 4].copy_from_slice(&(rest as u16).to_be_bytes());
        b[4094..4096].copy_from_slice(&(p as u16).to_be_bytes());
        // Remove the second and third: one region from the second's start.
        let second = 16 + entsize(8, true);
        let len = p - second;
        b[second..second + 2].copy_from_slice(&0xffffu16.to_be_bytes());
        b[second + 2..second + 4].copy_from_slice(&(len as u16).to_be_bytes());
        b[p - 2..p].copy_from_slice(&(second as u16).to_be_bytes());
        let blk = data_block(&b, &sb, 0, 0);
        let names: Vec<(&[u8], u64, bool)> = blk.entries.iter().map(|e| (&e.name[..], e.ino, e.removed)).collect();
        assert_eq!(
            names,
            vec![(&b"keep.txt"[..], 131, false), (b"gone photo.jpg", 132, true), (b"also gone.mov", 133, true)]
        );
    }
}
