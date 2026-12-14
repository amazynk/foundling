//! Old Office files and Outlook messages (compound files): the title from
//! SummaryInformation, an Outlook message's subject and body, and the text
//! runs of a document's main stream.
//!
//! Word, Excel and PowerPoint text isn't decoded through their record
//! structures: runs of readable UTF-16 or 8-bit characters are picked out
//! of the main stream, with strict rules so random data never passes.

use crate::Preview;
use crate::ctx::{Ctx, fact, le16, le32};
use crate::text::{TextOut, cp1252, utf16_string};

pub(crate) const MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
/// Largest stream read.
const STREAM_MAX: u64 = 4 << 20;
/// How much of a main stream is searched for text runs (the text of a
/// Word file starts near the beginning of its stream).
const RUNS_MAX: usize = 512 << 10;
/// Largest sector table kept (entries).
const FAT_MAX: usize = 1 << 20;

struct Cfb {
    sector: u64,
    mini_sector: u64,
    cutoff: u64,
    fat: Vec<u32>,
    minifat: Vec<u32>,
    /// (name, start sector, size)
    dir: Vec<(String, u32, u64)>,
    mini_stream: Vec<u8>,
}

impl Cfb {
    fn open(ctx: &Ctx<'_>) -> Option<Self> {
        let h = ctx.bytes(0, 512)?;
        let shift = le16(&h, 0x1E)?;
        let mini_shift = le16(&h, 0x20)?;
        if !(9..=12).contains(&shift) || mini_shift > shift {
            return None;
        }
        let sector = 1u64 << shift;
        let mut c = Self {
            sector,
            mini_sector: 1u64 << mini_shift,
            cutoff: u64::from(le32(&h, 0x38)?),
            fat: Vec::new(),
            minifat: Vec::new(),
            dir: Vec::new(),
            mini_stream: Vec::new(),
        };
        // The FAT: sectors listed in the header's DIFAT, then the DIFAT chain.
        let mut fat_sectors: Vec<u32> = (0..109).filter_map(|i| le32(&h, 0x4C + i * 4)).collect();
        let mut difat = le32(&h, 0x44)?;
        let per = (sector / 4) as usize;
        for _ in 0..64 {
            if difat >= 0xFFFF_FFFA {
                break;
            }
            let Some(d) = ctx.bytes((u64::from(difat) + 1) * sector, sector as usize) else { break };
            fat_sectors.extend((0..per - 1).filter_map(|i| le32(&d, i * 4)));
            difat = le32(&d, (per - 1) * 4).unwrap_or(END_OF_CHAIN);
        }
        for s in fat_sectors.into_iter().filter(|&s| s < 0xFFFF_FFFA) {
            if c.fat.len() >= FAT_MAX || !ctx.step() {
                break;
            }
            let Some(d) = ctx.bytes((u64::from(s) + 1) * sector, sector as usize) else { continue };
            c.fat.extend(d.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)));
        }
        let dir = c.chain(ctx, le32(&h, 0x30)?, STREAM_MAX);
        for e in dir.as_chunks::<128>().0.iter().take(4096) {
            let n = usize::from(le16(e, 64).unwrap_or(0)).min(64);
            let name = utf16_string(&e[..n.saturating_sub(2)], true);
            let ty = e[66];
            if ty == 0 {
                continue;
            }
            let start = le32(e, 116).unwrap_or(END_OF_CHAIN);
            let size = u64::from(le32(e, 120).unwrap_or(0));
            c.dir.push((name, start, size));
        }
        let minifat = c.chain(ctx, le32(&h, 0x3C)?, STREAM_MAX);
        c.minifat = minifat.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
        if let Some(&(_, start, size)) = c.dir.first() {
            c.mini_stream = c.chain(ctx, start, size.min(STREAM_MAX));
        }
        Some(c)
    }

    /// A chain of regular sectors from `start`, at most `max` bytes.
    fn chain(&self, ctx: &Ctx<'_>, start: u32, max: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut s = start;
        let mut n = 0;
        while (s as usize) < self.fat.len() && (out.len() as u64) < max && n <= self.fat.len() {
            let d = ctx.head((u64::from(s) + 1) * self.sector, self.sector as usize);
            let short = d.len() < self.sector as usize;
            out.extend(d);
            if short {
                break;
            }
            s = self.fat[s as usize];
            n += 1;
        }
        out.truncate(max as usize);
        out
    }

    fn stream(&self, ctx: &Ctx<'_>, name: &str) -> Option<Vec<u8>> {
        let &(_, start, size) = self.dir.iter().skip(1).find(|(n, _, _)| n == name)?;
        let size = size.min(STREAM_MAX);
        if size < self.cutoff {
            let mut out = Vec::new();
            let mut s = start;
            let mut n = 0;
            while (s as usize) < self.minifat.len() && (out.len() as u64) < size && n <= self.minifat.len() {
                let a = (u64::from(s) * self.mini_sector) as usize;
                let Some(d) = self.mini_stream.get(a..a + self.mini_sector as usize) else { break };
                out.extend_from_slice(d);
                s = self.minifat[s as usize];
                n += 1;
            }
            out.truncate(size as usize);
            Some(out)
        } else {
            let mut d = self.chain(ctx, start, size);
            d.truncate(size as usize);
            Some(d)
        }
    }
}

pub(crate) fn preview(ctx: &Ctx<'_>) -> Option<Preview> {
    let mut p = Preview::default();
    let mut out = TextOut::new();
    let cfb = Cfb::open(ctx);
    let mut main = None;
    if let Some(c) = &cfb {
        if let Some(si) = c.stream(ctx, "\u{5}SummaryInformation") {
            for (id, label) in [(2, "Title"), (4, "Author")] {
                if let Some(v) = property(&si, id) {
                    fact(&mut p, label, &v);
                }
            }
        }
        // An Outlook message: subject, sender, body.
        let msg = |tag: &str| {
            if let Some(d) = c.stream(ctx, &format!("__substg1.0_{tag}001F")) {
                return Some(utf16_string(&d, true));
            }
            let d = c.stream(ctx, &format!("__substg1.0_{tag}001E"))?;
            Some(d.iter().filter_map(|&b| cp1252(b)).collect())
        };
        if let Some(subject) = msg("0037") {
            if let Some(from) = msg("0C1A") {
                fact(&mut p, "From", &from);
            }
            fact(&mut p, "Subject", &subject);
            if let Some(body) = msg("1000") {
                out.push_str(&body);
            }
        }
        main = ["WordDocument", "PowerPoint Document", "Workbook", "Book"].iter().find_map(|n| c.stream(ctx, n));
    }
    if out.is_empty() {
        // Without a readable directory, the whole start of the file.
        let d = main.unwrap_or_else(|| ctx.head(0, RUNS_MAX));
        text_runs(&d[..d.len().min(RUNS_MAX)], &mut out);
    }
    p.text = out.finish();
    Some(ctx.finish(p))
}

/// A string property (VT_LPSTR or VT_LPWSTR) of a property set's first section.
fn property(d: &[u8], id: u32) -> Option<String> {
    let sec = le32(d, 44)? as usize;
    let count = le32(d, sec + 4)?.min(256) as usize;
    let codepage = (0..count).find_map(|i| {
        (le32(d, sec + 8 + i * 8)? == 1).then(|| le16(d, sec + le32(d, sec + 12 + i * 8)? as usize + 4)).flatten()
    });
    for i in 0..count {
        if le32(d, sec + 8 + i * 8)? != id {
            continue;
        }
        let at = sec + le32(d, sec + 12 + i * 8)? as usize;
        let ty = le32(d, at)?;
        let len = le32(d, at + 4)? as usize;
        let len = len.min(4096);
        let s = match ty {
            0x1E => {
                let b = d.get(at + 8..at + 8 + len)?;
                let b = b.split(|&c| c == 0).next().unwrap_or(b);
                if codepage == Some(65001) {
                    String::from_utf8_lossy(b).into_owned()
                } else if codepage == Some(1200) {
                    utf16_string(b, true)
                } else {
                    b.iter().filter_map(|&c| cp1252(c)).collect()
                }
            }
            0x1F => utf16_string(d.get(at + 8..at + 8 + len * 2)?, true),
            _ => return None,
        };
        let s = s.trim_end_matches('\0').trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    None
}

/// Script classes of letters a run may be written in.
fn script(c: char) -> Option<u8> {
    match c as u32 {
        0x20..=0x7E | 0xA0..=0x24F | 0x2010..=0x2027 | 0x2030..=0x205E | 0x20A0..=0x20CF => Some(0),
        0x370..=0x3FF => Some(1),
        0x400..=0x4FF => Some(2),
        0x590..=0x5FF => Some(3),
        0x600..=0x6FF => Some(4),
        0x3000..=0x30FF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF => Some(5),
        0xAC00..=0xD7A3 => Some(6),
        _ => None,
    }
}

/// Whether a run reads as words: mostly one script, and for Latin text
/// mostly letters with some spaces.
fn good_run(s: &[char]) -> Option<u8> {
    let mut counts = [0usize; 7];
    for &c in s {
        if let Some(k) = script(c)
            && !c.is_whitespace()
            && !c.is_ascii_punctuation()
            && !c.is_ascii_digit()
        {
            counts[k as usize] += 1;
        }
    }
    let total: usize = counts.iter().sum();
    let (best, &n) = counts.iter().enumerate().max_by_key(|(_, n)| **n).unwrap_or((0, &0));
    if total == 0 || n * 10 < total * 9 {
        return None;
    }
    if best == 0 {
        let letters = s.iter().filter(|c| c.is_alphabetic()).count();
        let spaces = s.iter().filter(|c| **c == ' ').count();
        let non_ascii = s.iter().filter(|c| !c.is_ascii()).count();
        let ok = letters * 10 >= s.len() * 7
            && spaces >= 2
            && spaces * 3 <= s.len()
            && spaces * 15 >= s.len()
            && non_ascii * 10 <= s.len();
        return ok.then_some(0);
    }
    // ASCII text read as UTF-16 looks like CJK; real CJK text has bytes
    // outside the ASCII range.
    // CJK and Hangul blocks are big enough that random data lands in
    // them often: ask for longer, purer runs.
    if (best == 5 || best == 6) && (s.len() < 24 || n * 20 < total * 19) {
        return None;
    }
    if best == 5 {
        let ascii = |b: u32| (0x20..0x7F).contains(&b);
        let both = s.iter().filter(|&&c| ascii(c as u32 & 0xFF) && ascii(c as u32 >> 8)).count();
        if both * 4 > s.len() * 3 {
            return None;
        }
    }
    Some(best as u8)
}

/// A good run's characters, without stray letters of other scripts at its ends.
fn emit(run: &[char], min: usize, out: &mut TextOut) -> bool {
    let Some(k) = good_run(run).filter(|_| run.len() >= min) else { return false };
    let keep = |c: &char| script(*c) == Some(k) || k != 0 && c.is_whitespace();
    let start = run.iter().position(keep).unwrap_or(run.len());
    let end = run.iter().rposition(keep).map_or(start, |e| e + 1);
    for &c in &run[start..end.max(start)] {
        out.push(c);
    }
    out.newline();
    true
}

/// Runs of at least 12 readable UTF-16 characters, or failing those, of at
/// least 20 readable 8-bit ones, each on its own line.
fn text_runs(d: &[u8], out: &mut TextOut) {
    let mut found = false;
    for parity in 0..2 {
        let units = d.get(parity..).unwrap_or(&[]).as_chunks::<2>().0;
        let mut run: Vec<char> = Vec::new();
        for (i, u) in units.iter().enumerate() {
            let c = char::from_u32(u32::from(u16::from_le_bytes(*u)));
            let ok = c.filter(|c| script(*c).is_some() || matches!(c, '\r' | '\t' | '\u{0B}'));
            if let Some(c) = ok {
                run.push(c);
                if run.len() < 4096 && i + 1 < units.len() {
                    continue;
                }
            }
            if emit(&run, 12, out) {
                found = true;
            }
            run.clear();
            if out.is_full() {
                return;
            }
        }
        if found {
            return;
        }
    }
    let mut run: Vec<char> = Vec::new();
    for (i, &b) in d.iter().enumerate() {
        let c = cp1252(b).filter(|c| !c.is_control() || matches!(c, '\r' | '\t'));
        if let Some(c) = c {
            run.push(c);
            if run.len() < 4096 && i + 1 < d.len() {
                continue;
            }
        }
        emit(&run, 20, out);
        run.clear();
        if out.is_full() {
            return;
        }
    }
}
