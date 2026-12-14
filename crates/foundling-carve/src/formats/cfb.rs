//! Compound files (OLE2/CFB): old Office documents (DOC, XLS, PPT, Visio
//! VSD, Publisher PUB, Works WPS) and Outlook messages (MSG).
//!
//! A compound file is a little FAT filesystem. Its length is where the last
//! sector the FAT uses ends. Checks: the FAT sectors are where the header's
//! DIFAT says and marked as FAT sectors; the directory chain, and every
//! stream's chain (in the FAT or the mini FAT), is free of loops and exactly
//! as long as the stream. The directory says what the file is:
//! `WordDocument` is Word, `Workbook`/`Book` is Excel, `PowerPoint Document`
//! is PowerPoint, `__substg1.0_…` streams are an Outlook message,
//! `VisioDocument` is Visio, `Contents` beside a `Quill` storage is
//! Publisher, `MatOST` is a Works word-processor file and `WksSSWorkBook`
//! a Works spreadsheet, `StarWriterDocument`, `StarCalcDocument`,
//! `StarImpressDocument` and `StarDrawDocument3` are StarOffice files, and
//! `NativeContent_MAIN` is Quattro Pro. Other compound
//! files (thumbnail caches, installers) aren't reported.
//!
//! Named from the SummaryInformation title and creation time, or for a
//! message from its subject and sent time.

use foundling_core::Timestamp;

use super::timestamp_from_secs;
use crate::{Carved, Category, Check, Format, Reader};

#[derive(Debug)]
pub struct Cfb;

const SIG: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const FREE: u32 = 0xFFFF_FFFF;
const END: u32 = 0xFFFF_FFFE;
const FATSECT: u32 = 0xFFFF_FFFD;
const MAX_SECTORS: u64 = 1 << 22;
/// The longest directory or mini FAT read (16 MiB of 4 KiB sectors).
const MAX_DIR_SECTORS: u64 = 4096;
/// Days from 1601-01-01 (FILETIME's epoch) to 1970-01-01, negated.
const FILETIME_EPOCH_DAYS: i64 = -134_774;

/// A directory entry.
#[derive(Debug, Clone)]
struct Dir {
    name: String,
    ty: u8,
    start: u32,
    size: u64,
}

struct File<'a, 'r> {
    r: &'a Reader<'r>,
    start: u64,
    ssz: u64,
    fat: Vec<u32>,
    minifat: Vec<u32>,
    cutoff: u64,
}

impl File<'_, '_> {
    fn sector_off(&self, s: u32) -> u64 {
        (u64::from(s) + 1) * self.ssz
    }

    /// Follow a chain in `table`. `None` on a loop, a bad link or a chain
    /// that doesn't end with END.
    fn chain(table: &[u32], first: u32, max: u64) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        let mut s = first;
        while s != END {
            if out.len() as u64 >= max {
                return None;
            }
            out.push(s);
            s = *table.get(s as usize)?;
            if s > 0xFFFF_FFFA && s != END {
                return None;
            }
        }
        Some(out)
    }

    fn read_chain(&self, chain: &[u32], len: u64) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(len as usize);
        for &s in chain {
            if out.len() as u64 >= len {
                break;
            }
            let n = self.ssz.min(len - out.len() as u64);
            out.extend(self.r.bytes(self.start + self.sector_off(s), n as usize)?);
        }
        (out.len() as u64 == len).then_some(out)
    }
}

impl Format for Cfb {
    fn name(&self) -> &'static str {
        "cfb"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0xD0])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        h[..8] == SIG && h[28..30] == [0xFE, 0xFF] && matches!((h[26], h[30]), (3, 9) | (4, 12))
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let avail = r.len() - start;
        let h = r.bytes(start, 512)?;
        let le32 = |o: usize| u32::from_le_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        let ssz = 1u64 << h[30];
        if u16::from_le_bytes([h[32], h[33]]) != 6 || h[34..40].iter().any(|&b| b != 0) {
            return None;
        }
        let (n_fat, first_dir, first_mini, n_mini, first_difat, n_difat) =
            (le32(44), le32(48), le32(60), le32(64), le32(68), le32(72));
        let cutoff = u64::from(le32(56));
        if n_fat == 0 || u64::from(n_fat) > MAX_SECTORS / (ssz / 4) || cutoff != 4096 {
            return None;
        }
        // The DIFAT: 109 entries in the header, then a chain of DIFAT sectors.
        let mut fat_sectors: Vec<u32> = (0..109).map(|i| le32(76 + i * 4)).take_while(|&s| s != FREE).collect();
        let mut d = first_difat;
        for _ in 0..n_difat {
            if d >= END {
                break;
            }
            let sec = r.bytes(start + (u64::from(d) + 1) * ssz, ssz as usize);
            let sec = sec?;
            let words: Vec<u32> = sec.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
            let (last, entries) = words.split_last()?;
            fat_sectors.extend(entries.iter().copied().filter(|&s| s != FREE));
            d = *last;
        }
        if fat_sectors.len() != n_fat as usize {
            return None;
        }
        let mut fat = Vec::new();
        for &s in &fat_sectors {
            if s >= 0xFFFF_FFFA {
                return None;
            }
            let b = r.bytes(start + (u64::from(s) + 1) * ssz, ssz as usize)?;
            fat.extend(b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)));
        }
        // Each FAT sector is marked as one in the FAT itself.
        if fat_sectors.iter().any(|&s| fat.get(s as usize) != Some(&FATSECT)) {
            return None;
        }
        let used = fat.iter().rposition(|&e| e != FREE)? as u64 + 1;
        let len = (used + 1) * ssz;
        let mut f = File { r, start, ssz, fat, minifat: Vec::new(), cutoff };
        // Without its directory there's no telling what the file is, so
        // that much has to be readable.
        let dir_chain = File::chain(&f.fat, first_dir, MAX_DIR_SECTORS)?;
        let dir_bytes = f.read_chain(&dir_chain, dir_chain.len() as u64 * ssz)?;
        let dirs: Vec<Dir> = dir_bytes.as_chunks::<128>().0.iter().map(dir_entry).collect();
        let root = dirs.first().filter(|d| d.ty == 5)?;
        let mut sound = true;
        if n_mini > 0 {
            match File::chain(&f.fat, first_mini, MAX_DIR_SECTORS)
                .and_then(|mf| f.read_chain(&mf, mf.len() as u64 * ssz))
            {
                Some(b) => f.minifat = b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect(),
                None => sound = false,
            }
        }
        let mini_chain = if root.size > 0 { File::chain(&f.fat, root.start, MAX_SECTORS) } else { Some(Vec::new()) };
        let mini_chain = mini_chain.filter(|c| c.len() as u64 * ssz >= root.size);
        sound &= mini_chain.is_some();
        let mini_chain = mini_chain.unwrap_or_default();

        // Every stream's chain must be exactly as long as the stream.
        for d in dirs.iter().skip(1).filter(|d| d.ty == 2) {
            sound &= if d.size < f.cutoff {
                d.size == 0
                    || File::chain(&f.minifat, d.start, MAX_SECTORS)
                        .is_some_and(|c| c.len() as u64 == d.size.div_ceil(64))
            } else {
                File::chain(&f.fat, d.start, MAX_SECTORS).is_some_and(|c| c.len() as u64 == d.size.div_ceil(ssz))
            };
        }

        let has = |n: &str| dirs.iter().any(|d| d.ty == 2 && d.name == n);
        let (ext, category) = if has("WordDocument") {
            ("doc", Category::Document)
        } else if has("Workbook") || has("Book") {
            ("xls", Category::Document)
        } else if has("PowerPoint Document") {
            ("ppt", Category::Document)
        } else if dirs.iter().any(|d| d.name.starts_with("__substg1.0_")) && has("__properties_version1.0") {
            ("msg", Category::Email)
        } else if has("VisioDocument") {
            ("vsd", Category::Document)
        } else if has("Contents") && dirs.iter().any(|d| d.ty == 1 && d.name == "Quill") {
            ("pub", Category::Document)
        } else if has("MatOST") {
            ("wps", Category::Document)
        } else if has("WksSSWorkBook") {
            ("xlr", Category::Document)
        } else if has("StarWriterDocument") {
            ("sdw", Category::Document)
        } else if has("StarCalcDocument") {
            ("sdc", Category::Document)
        } else if has("StarImpressDocument") {
            ("sdd", Category::Document)
        } else if has("StarDrawDocument3") {
            ("sda", Category::Document)
        } else if has("NativeContent_MAIN") {
            ("qpw", Category::Document)
        } else {
            return None;
        };
        let check = if len > avail {
            // The source ends inside the file.
            Check::DamagedFrom { intact: avail }
        } else if !sound {
            Check::DecodeFailed
        } else {
            Check::StructureOk
        };
        let mut c = Carved::new(len.min(avail), ext, category, check);
        let read = |name: &str, max: u64| -> Option<Vec<u8>> {
            let d = dirs.iter().find(|d| d.ty == 2 && d.name == name && d.size <= max)?;
            if d.size < f.cutoff {
                let chain = File::chain(&f.minifat, d.start, MAX_SECTORS)?;
                let mut out = Vec::new();
                for &m in &chain {
                    let off = u64::from(m) * 64;
                    let (sector, within) = (off / ssz, off % ssz);
                    let s = *mini_chain.get(sector as usize)?;
                    out.extend(r.bytes(start + f.sector_off(s) + within, 64)?);
                }
                out.truncate(d.size as usize);
                Some(out)
            } else {
                f.read_chain(&File::chain(&f.fat, d.start, MAX_SECTORS)?, d.size)
            }
        };
        if ext == "msg" {
            c.title = read("__substg1.0_0037001F", 4096)
                .map(|b| utf16(&b))
                .or_else(|| read("__substg1.0_0037001E", 4096).map(|b| String::from_utf8_lossy(&b).into_owned()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            c.taken = read("__properties_version1.0", 1 << 20).and_then(|p| msg_sent(&p));
        } else if let Some(si) = read("\u{5}SummaryInformation", 1 << 20) {
            let (title, created) = summary_info(&si);
            c.title = title;
            c.taken = created;
        }
        Some(c)
    }
}

fn dir_entry(e: &[u8; 128]) -> Dir {
    let name_len = usize::from(u16::from_le_bytes([e[64], e[65]])).min(64);
    let name = utf16(&e[..name_len.saturating_sub(2)]);
    let le32 = |o: usize| u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]);
    Dir { name, ty: e[66], start: le32(116), size: u64::from(le32(120)) }
}

fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

pub(crate) fn filetime(ft: u64) -> Option<Timestamp> {
    timestamp_from_secs((ft / 10_000_000) as i64, FILETIME_EPOCH_DAYS)
}

/// Title (PID 2) and creation time (PID 12) from a SummaryInformation
/// property set.
fn summary_info(b: &[u8]) -> (Option<String>, Option<Timestamp>) {
    let le32 = |o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) as usize);
    let Some(sec) = le32(44) else { return (None, None) };
    let Some(count) = le32(sec + 4) else { return (None, None) };
    let mut title = None;
    let mut created = None;
    for i in 0..count.min(256) {
        let (Some(pid), Some(off)) = (le32(sec + 8 + i * 8), le32(sec + 12 + i * 8)) else { break };
        let at = sec + off;
        match (pid, le32(at)) {
            (2, Some(0x1E)) => {
                if let Some(n) = le32(at + 4)
                    && let Some(s) = b.get(at + 8..at + 8 + n.min(512))
                {
                    let s: String =
                        s.iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).filter(|c| !c.is_control()).collect();
                    let s = s.trim().to_string();
                    title = (!s.is_empty()).then_some(s);
                }
            }
            (12, Some(0x40)) => {
                created = b.get(at + 4..at + 12).and_then(|x| filetime(u64::from_le_bytes(x.try_into().ok()?)));
            }
            _ => {}
        }
    }
    (title, created)
}

/// The sent time (PR_CLIENT_SUBMIT_TIME) or, failing that, the delivery
/// time from a message's property stream.
fn msg_sent(p: &[u8]) -> Option<Timestamp> {
    let find = |tag: u32| {
        p.get(32..)?
            .as_chunks::<16>()
            .0
            .iter()
            .find(|e| u32::from_le_bytes([e[0], e[1], e[2], e[3]]) == tag)
            .and_then(|e| filetime(u64::from_le_bytes([e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15]])))
    };
    find(0x0039_0040).or_else(|| find(0x0E06_0040))
}
