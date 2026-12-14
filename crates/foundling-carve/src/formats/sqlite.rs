//! SQLite databases: the message, contact and history stores of phones and
//! browsers.
//!
//! The 100-byte header gives the page size and, in any file written since
//! SQLite 3.7.0, the page count, so the length is exact. Checks: every
//! b-tree page reachable from the schema (and every table and index the
//! schema lists) has a valid page header, cell pointers inside the page,
//! and child, overflow and freelist pages inside the file. The first bad
//! page is where the file is damaged. Named after the tables it holds.

use std::collections::HashSet;

use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Sqlite;

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const MAX_LEN: u64 = 16 << 30;
/// Pages checked at most; beyond, structure only.
const MAX_PAGES_CHECKED: usize = 1 << 18;

struct Db<'a, 'r> {
    r: &'a Reader<'r>,
    start: u64,
    page: u64,
    usable: u64,
    pages: u64,
    avail_pages: u64,
    seen: HashSet<u32>,
    bad: Option<u32>,
    tables: Vec<String>,
    roots: Vec<u32>,
}

fn varint(b: &[u8], mut p: usize) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for i in 0..9 {
        let x = *b.get(p)?;
        p += 1;
        if i == 8 {
            return Some(((v << 8) | u64::from(x), p));
        }
        v = (v << 7) | u64::from(x & 0x7F);
        if x & 0x80 == 0 {
            return Some((v, p));
        }
    }
    None
}

impl Db<'_, '_> {
    fn mark_bad(&mut self, p: u32) {
        self.bad = Some(self.bad.map_or(p, |b| b.min(p)));
    }

    fn read_page(&self, p: u32) -> Option<Vec<u8>> {
        self.r.bytes(self.start + (u64::from(p) - 1) * self.page, self.page as usize)
    }

    /// Whether `p` is a page number inside the file. Pages past the end of
    /// what's readable are the truncation's business, not damage.
    fn in_file(&self, p: u32) -> bool {
        p >= 1 && u64::from(p) <= self.pages
    }

    /// Follow an overflow chain from a cell on page `owner`.
    fn overflow(&mut self, owner: u32, mut p: u32, mut n: u64) {
        while n > 0 {
            if !self.in_file(p) || !self.seen.insert(p) {
                return self.mark_bad(owner);
            }
            if u64::from(p) > self.avail_pages {
                return;
            }
            let Some(b) = self.r.bytes(self.start + (u64::from(p) - 1) * self.page, 4) else { return };
            p = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            n -= 1;
        }
    }

    /// Walk the b-tree rooted at `root`.
    fn tree(&mut self, root: u32, schema: bool) {
        let mut stack = vec![root];
        while let Some(p) = stack.pop() {
            if self.seen.len() >= MAX_PAGES_CHECKED {
                return;
            }
            if !self.in_file(p) {
                continue;
            }
            if !self.seen.insert(p) {
                // A page in two places: one of them was overwritten.
                self.mark_bad(p);
                continue;
            }
            if u64::from(p) > self.avail_pages {
                continue;
            }
            let Some(b) = self.read_page(p) else { continue };
            if !self.page_ok(p, &b, schema, &mut stack) {
                self.mark_bad(p);
            }
        }
    }

    fn page_ok(&mut self, p: u32, b: &[u8], schema: bool, stack: &mut Vec<u32>) -> bool {
        let h = if p == 1 { 100 } else { 0 };
        let Some(&ty) = b.get(h) else { return false };
        let interior = match ty {
            2 | 5 => true,
            10 | 13 => false,
            _ => return false,
        };
        let be16 = |o: usize| b.get(o..o + 2).map(|x| usize::from(u16::from_be_bytes([x[0], x[1]])));
        let be32 = |o: usize| b.get(o..o + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
        let (Some(cells), Some(content)) = (be16(h + 3), be16(h + 5)) else { return false };
        let content = if content == 0 { 65_536 } else { content };
        let ptrs = h + if interior { 12 } else { 8 };
        let usable = self.usable as usize;
        if ptrs + cells * 2 > content.min(usable) || content > usable {
            return false;
        }
        if interior {
            match be32(h + 8) {
                Some(right) if self.in_file(right) => stack.push(right),
                _ => return false,
            }
        }
        let u = self.usable;
        for i in 0..cells {
            let Some(c) = be16(ptrs + i * 2) else { return false };
            if c < content || c + 4 > usable {
                return false;
            }
            let mut q = c;
            if interior {
                let Some(child) = be32(q).filter(|&c| self.in_file(c)) else { return false };
                stack.push(child);
                q += 4;
                if ty == 5 {
                    continue; // interior table cell: child + rowid only
                }
            }
            let Some((size, after)) = varint(b, q) else { return false };
            q = after;
            if ty == 13 {
                let Some((_, after)) = varint(b, q) else { return false };
                q = after;
            }
            let x = if ty == 13 { u - 35 } else { (u - 12) * 64 / 255 - 23 };
            let local = if size <= x {
                size
            } else {
                let m = (u - 12) * 32 / 255 - 23;
                let k = m + (size - m) % (u - 4);
                if k <= x { k } else { m }
            };
            let local_end = q + local as usize;
            if local_end > usable {
                return false;
            }
            if size > local {
                let Some(first) = be32(local_end) else { return false };
                self.overflow(p, first, (size - local).div_ceil(u - 4));
            }
            if schema
                && ty == 13
                && let Some(rec) = b.get(q..local_end)
            {
                self.schema_row(rec);
            }
        }
        true
    }

    /// A `sqlite_master` row: (type, name, tbl_name, rootpage, sql).
    fn schema_row(&mut self, rec: &[u8]) {
        let Some((hlen, mut p)) = varint(rec, 0) else { return };
        let mut types = Vec::new();
        while p < hlen as usize && types.len() < 5 {
            let Some((t, n)) = varint(rec, p) else { return };
            types.push(t);
            p = n;
        }
        let mut at = hlen as usize;
        let mut vals: Vec<(u64, &[u8])> = Vec::new();
        for &t in &types {
            let n = match t {
                0 | 8 | 9 => 0,
                1..=4 => t as usize,
                5 => 6,
                6 | 7 => 8,
                t if t >= 12 => ((t - 12) / 2) as usize,
                _ => return,
            };
            let Some(v) = rec.get(at..at + n) else { return };
            vals.push((t, v));
            at += n;
        }
        let text = |i: usize| vals.get(i).filter(|v| v.0 >= 13 && v.0 % 2 == 1).map(|v| String::from_utf8_lossy(v.1));
        let root = vals.get(3).and_then(|&(t, v)| match t {
            1..=6 => Some(v.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x))),
            9 => Some(1),
            _ => None,
        });
        if let Some(root) = root.filter(|&r| r > 1).and_then(|r| u32::try_from(r).ok())
            && self.in_file(root)
        {
            self.roots.push(root);
        }
        if text(0).as_deref() == Some("table")
            && let Some(name) = text(1)
            && !name.starts_with("sqlite_")
        {
            self.tables.push(name.into_owned());
        }
    }

    fn freelist(&mut self, mut trunk: u32, count: u64) {
        let mut left = count;
        while trunk != 0 && left > 0 {
            if !self.in_file(trunk) {
                return self.mark_bad(1);
            }
            if !self.seen.insert(trunk) {
                return self.mark_bad(trunk);
            }
            if u64::from(trunk) > self.avail_pages {
                return;
            }
            let Some(b) = self.read_page(trunk) else { return };
            let next = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            let n = u64::from(u32::from_be_bytes([b[4], b[5], b[6], b[7]]));
            if n > self.usable / 4 - 2 || n + 1 > left {
                return self.mark_bad(trunk);
            }
            for i in 0..n as usize {
                let leaf = u32::from_be_bytes([b[8 + i * 4], b[9 + i * 4], b[10 + i * 4], b[11 + i * 4]]);
                if !self.in_file(leaf) || !self.seen.insert(leaf) {
                    return self.mark_bad(trunk);
                }
            }
            left -= n + 1;
            trunk = next;
        }
    }
}

impl Format for Sqlite {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(b"S")
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        &h[..16] == MAGIC && h[21..24] == [64, 32, 32] && matches!(h[18], 1 | 2) && matches!(h[19], 1 | 2)
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = (r.len() - start).min(MAX_LEN);
        let h = r.bytes(start, 100)?;
        let be32 = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        let page = match u16::from_be_bytes([h[16], h[17]]) {
            1 => 65_536,
            p if p >= 512 && p.is_power_of_two() => u64::from(p),
            _ => return None,
        };
        let reserved = u64::from(h[20]);
        if page - reserved < 480 || !(1..=4).contains(&be32(44)) || !(1..=3).contains(&be32(56)) {
            return None;
        }
        let header_pages = (be32(24) == be32(92) && be32(28) > 0).then(|| u64::from(be32(28)));
        let mut db = Db {
            r,
            start,
            page,
            usable: page - reserved,
            pages: header_pages.unwrap_or(u64::from(u32::MAX)),
            avail_pages: avail / page,
            seen: HashSet::new(),
            bad: None,
            tables: Vec::new(),
            roots: Vec::new(),
        };
        db.tree(1, true);
        if db.bad == Some(1) {
            return None;
        }
        for root in std::mem::take(&mut db.roots) {
            db.tree(root, false);
        }
        db.freelist(be32(32), u64::from(be32(36)));
        let pages = header_pages.unwrap_or_else(|| u64::from(db.seen.iter().copied().max().unwrap_or(1)));
        let len = pages * page;
        let check = if len > avail {
            Check::DamagedFrom { intact: avail / page * page }
        } else if let Some(p) = db.bad {
            Check::DamagedFrom { intact: (u64::from(p).min(pages).saturating_sub(1)) * page }
        } else {
            Check::StructureOk
        };
        let mut c = Carved::new(len.min(avail), "sqlite", Category::Database, check);
        if !db.tables.is_empty() {
            c.title = Some(db.tables.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
        }
        Some(c)
    }
}
