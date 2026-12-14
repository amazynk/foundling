//! Directory entries, live and deleted.
//!
//! A directory block is a chain of entries, each saying how far it reaches
//! (`rec_len`). Deleting an entry adds its space to the one before it (or,
//! for the first entry of a block, sets its inode to 0, which loses the
//! link: [`parse_block`] reports such a name with inode 0). Older kernels,
//! the ext2 driver and e2fsprogs leave the deleted entry's bytes in place,
//! so it can be read back from the gap. Linux since 5.19 wipes it, so on today's
//! ext4 the names of deleted files survive only in older copies of the
//! block: in the journal, or in free space.

use crate::{le16, le32};

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u32,
    pub name: Vec<u8>,
    /// The `file_type` byte (1 = file, 2 = folder, 7 = symlink), 0 if
    /// the volume doesn't record it.
    pub file_type: u8,
    /// Found in the gap a deletion left, or a cleared entry that led its
    /// block (then `ino` is 0: which inode it named is lost).
    pub deleted: bool,
}

impl DirEntry {
    pub fn is_dot(&self) -> bool {
        self.name == b"." || self.name == b".."
    }
}

/// How to read a block of entries.
#[derive(Debug, Clone, Copy)]
pub struct Parse {
    /// `filetype` feature: the name length is one byte and a type follows.
    pub filetype: bool,
    pub inodes_count: u32,
    /// Look for deleted entries in the gaps.
    pub slack: bool,
    /// The block is the first block of an indexed (htree) folder: what
    /// follows `..` is the index, not entries.
    pub dx_root: bool,
}

/// What a block of entries holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub entries: Vec<DirEntry>,
    /// The chain was whole: every `rec_len` fit and ended at the block's end.
    pub intact: bool,
}

fn rec_len(raw: u16, block_len: usize) -> usize {
    // 64 KiB blocks store 65536 as 0 or 65535.
    if (raw == 0 || raw == 65535) && block_len >= 65536 { 65536 } else { usize::from(raw) }
}

/// An entry at `pos` if its fields make sense, with its `rec_len`.
fn entry_at(b: &[u8], pos: usize, p: &Parse, end: usize) -> Option<(DirEntry, usize, usize)> {
    let ino = le32(b, pos)?;
    let rl = rec_len(le16(b, pos + 4)?, b.len());
    let (name_len, file_type) = if p.filetype {
        (usize::from(*b.get(pos + 6)?), *b.get(pos + 7)?)
    } else {
        (usize::from(le16(b, pos + 6)?), 0)
    };
    if rl < 8 || rl % 4 != 0 || pos + rl > end || 8 + name_len > rl {
        return None;
    }
    let name = b.get(pos + 8..pos + 8 + name_len)?.to_vec();
    Some((DirEntry { ino, name, file_type, deleted: false }, rl, name_len))
}

/// Whether a candidate found in a gap is believable.
fn plausible_deleted(e: &DirEntry, p: &Parse) -> bool {
    e.ino != 0 && e.ino <= p.inodes_count && plausible_name(e, p)
}

/// Whether an entry's name and type look like a real file's.
fn plausible_name(e: &DirEntry, p: &Parse) -> bool {
    !e.name.is_empty()
        && !e.is_dot()
        && !e.name.iter().any(|&c| c == 0 || c == b'/')
        && (!p.filetype || (1..=7).contains(&e.file_type))
}

/// Read every entry of a block (or of an inline folder's area).
pub fn parse_block(b: &[u8], p: &Parse) -> Parsed {
    let mut out = Parsed { entries: Vec::new(), intact: false };
    let len = b.len();
    let mut pos = 0usize;
    while pos + 8 <= len {
        // The checksum tail: a fake entry with inode 0, rec_len 12, type 0xDE.
        if pos + 12 == len && le32(b, pos) == Some(0) && le16(b, pos + 4) == Some(12) && b.get(pos + 7) == Some(&0xDE) {
            out.intact = true;
            return out;
        }
        let Some((e, rl, name_len)) = entry_at(b, pos, p, len) else { return out };
        let real = (8 + name_len + 3) & !3;
        if e.ino > p.inodes_count {
            return out;
        }
        let is_dx = p.dx_root && e.name == b"..";
        if e.ino != 0 {
            out.entries.push(e);
        } else if plausible_name(&e, p) {
            // A deleted entry that led its block: its inode was set to 0
            // (there was no entry before it to merge into), its name and
            // type kept. Reported with inode 0; the scan may tie it to a
            // freed inode by other evidence.
            out.entries.push(DirEntry { deleted: true, ..e });
        }
        if p.slack && !is_dx {
            scan_gap(b, pos + real, pos + rl, p, &mut out.entries);
        }
        pos += rl;
    }
    out.intact = pos == len;
    out
}

/// Deleted entries inside `start..end`, the unused tail of a live entry.
fn scan_gap(b: &[u8], start: usize, end: usize, p: &Parse, out: &mut Vec<DirEntry>) {
    let mut pos = start;
    while pos + 12 <= end {
        // A deleted entry's rec_len was its own reach, which can run on
        // past the gap only if it was the last entry before the merge.
        if let Some((mut e, _rl, name_len)) = entry_at(b, pos, p, b.len())
            && pos + 8 + name_len <= end
            && plausible_deleted(&e, p)
        {
            e.deleted = true;
            out.push(e);
            pos += (8 + name_len + 3) & !3;
            continue;
        }
        pos += 4;
    }
}

/// Whether a block is an htree index node (a fake empty entry covering the
/// whole block, then index entries). Its bytes aren't directory entries.
pub fn is_dx_node(b: &[u8]) -> bool {
    le32(b, 0) == Some(0) && rec_len(le16(b, 4).unwrap_or(0), b.len()) == b.len() && b.get(6) == Some(&0)
}

/// If `b` is a folder's first block (`.` pointing at itself, then `..`),
/// the folder's inode and its parent's.
pub fn dot_entries(b: &[u8]) -> Option<(u32, u32)> {
    let me = le32(b, 0)?;
    if me == 0 || le16(b, 4)? != 12 || b.get(6)? != &1 || b.get(8)? != &b'.' {
        return None;
    }
    let parent = le32(b, 12)?;
    let rl = usize::from(le16(b, 16)?);
    let name_len = usize::from(*b.get(18)?);
    (parent != 0 && name_len == 2 && b.get(20..22)? == b".." && rl >= 12 && 12 + rl <= b.len()).then_some((me, parent))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(b: &mut [u8], pos: usize, ino: u32, rl: u16, name: &[u8], ft: u8) {
        b[pos..pos + 4].copy_from_slice(&ino.to_le_bytes());
        b[pos + 4..pos + 6].copy_from_slice(&rl.to_le_bytes());
        b[pos + 6] = name.len() as u8;
        b[pos + 7] = ft;
        b[pos + 8..pos + 8 + name.len()].copy_from_slice(name);
    }

    const P: Parse = Parse { filetype: true, inodes_count: 1000, slack: true, dx_root: false };

    #[test]
    fn finds_names_in_gaps_and_cleared_first_entries() {
        let mut b = vec![0u8; 1024];
        put(&mut b, 0, 0, 24, b"first.txt", 1); // cleared first entry: no inode left
        // "keep" absorbed the deleted "gone.jpg" behind it.
        put(&mut b, 24, 12, 1000, b"keep", 1);
        put(&mut b, 36, 13, 988, b"gone.jpg", 1);
        let p = parse_block(&b, &P);
        assert!(p.intact);
        let names: Vec<(&[u8], u32, bool)> = p.entries.iter().map(|e| (&e.name[..], e.ino, e.deleted)).collect();
        assert_eq!(names, [(&b"first.txt"[..], 0, true), (b"keep", 12, false), (b"gone.jpg", 13, true)]);
    }

    /// An htree leaf (no `.`/`..`) whose first entry, the lowest hash in
    /// its range, was deleted by e2fsprogs (`debugfs rm`): inode 0, name,
    /// type and `rec_len` kept, and a `metadata_csum` tail at the end.
    #[test]
    fn cleared_first_entry_of_a_leaf_block() {
        let mut b = vec![0u8; 4096];
        let name = |i: u32| format!("file-with-a-long-name-number-{i:04}.txt").into_bytes();
        put(&mut b, 0, 0, 48, &name(50), 1);
        put(&mut b, 48, 95, 48, &name(81), 1);
        // The next one absorbed a deleted neighbour (merged into it).
        put(&mut b, 96, 96, 96, &name(82), 1);
        put(&mut b, 144, 97, 48, &name(83), 1);
        put(&mut b, 192, 98, 4096 - 12 - 192, &name(84), 1);
        put(&mut b, 4084, 0, 12, b"", 0xDE);
        let p = parse_block(&b, &P);
        assert!(p.intact);
        let got: Vec<(Vec<u8>, u32, bool)> = p.entries.iter().map(|e| (e.name.clone(), e.ino, e.deleted)).collect();
        assert_eq!(
            got,
            [
                (name(50), 0, true),
                (name(81), 95, false),
                (name(82), 96, false),
                (name(83), 97, true),
                (name(84), 98, false)
            ]
        );
    }

    #[test]
    fn empty_entries_are_not_names() {
        // A fresh folder block: one empty entry over the whole block.
        let mut b = vec![0u8; 1024];
        put(&mut b, 0, 0, 1024, b"", 0);
        let p = parse_block(&b, &P);
        assert!(p.intact);
        assert!(p.entries.is_empty());
        // A cleared entry whose type byte is nonsense isn't a name either.
        put(&mut b, 0, 0, 1024, b"x", 9);
        assert!(parse_block(&b, &P).entries.is_empty());
    }

    #[test]
    fn broken_chain_keeps_what_was_read() {
        let mut b = vec![0u8; 1024];
        put(&mut b, 0, 12, 16, b"a", 1);
        put(&mut b, 16, 13, 3, b"b", 1); // rec_len not a multiple of 4
        let p = parse_block(&b, &P);
        assert!(!p.intact);
        assert_eq!(p.entries.len(), 1);
    }

    #[test]
    fn dots() {
        let mut b = vec![0u8; 1024];
        put(&mut b, 0, 15, 12, b".", 2);
        put(&mut b, 12, 2, 1012, b"..", 2);
        assert_eq!(dot_entries(&b), Some((15, 2)));
        assert!(!is_dx_node(&b));
    }
}
