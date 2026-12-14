//! Partition tables: MBR (with extended partitions) and GPT (with the backup
//! header at the end of the disk).
//!
//! Partition tables are *hints*, not truth. A table can be stale, damaged or
//! simply missing, which is why the engine also probes for filesystems
//! directly. This crate only reports what the tables claim, and how far the
//! tables can be trusted.

use foundling_block::{BlockSource, read_vec};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    Mbr,
    Gpt,
}

/// One partition as a table describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    pub scheme: Scheme,
    /// 1-based index, as tools like `fdisk` number partitions.
    pub index: u32,
    pub offset: u64,
    pub len: u64,
    /// MBR type byte, e.g. `0x07` (NTFS/exFAT) or `0x0C` (FAT32 LBA).
    pub mbr_type: Option<u8>,
    /// GPT partition type GUID, formatted.
    pub gpt_type: Option<String>,
    pub name: Option<String>,
}

/// What the partition tables say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub partitions: Vec<Partition>,
    /// Problems worth showing the user, such as "primary GPT header damaged;
    /// used the backup".
    pub notes: Vec<String>,
}

/// Read every partition table on `src`.
pub fn read_tables(src: &dyn BlockSource) -> Table {
    let mut t = Table::default();
    let Ok(mbr) = read_vec(src, 0, 512) else {
        t.notes.push("sector 0 is unreadable".into());
        return t;
    };
    if mbr[510] != 0x55 || mbr[511] != 0xAA || looks_like_boot_sector(&mbr) {
        // No MBR, or a filesystem starting at sector 0 ("superfloppy",
        // common on USB sticks). The engine probes offset 0 directly.
        return t;
    }
    let entries: Vec<[u8; 16]> = (0..4)
        .map(|i| {
            let mut e = [0u8; 16];
            e.copy_from_slice(&mbr[446 + i * 16..462 + i * 16]);
            e
        })
        .collect();

    if entries.iter().any(|e| e[4] == 0xEE) {
        for sector in [512u64, 4096] {
            if let Some(parts) = read_gpt(src, sector, &mut t.notes) {
                t.partitions = parts;
                return t;
            }
        }
        t.notes.push("protective MBR found, but no usable GPT header".into());
    }

    for (i, e) in entries.iter().enumerate() {
        let ty = e[4];
        let start = u64::from(u32::from_le_bytes([e[8], e[9], e[10], e[11]]));
        let count = u64::from(u32::from_le_bytes([e[12], e[13], e[14], e[15]]));
        if ty == 0 || count == 0 {
            continue;
        }
        if matches!(ty, 0x05 | 0x0F | 0x85) {
            read_ebr_chain(src, start, &mut t);
            continue;
        }
        t.partitions.push(Partition {
            scheme: Scheme::Mbr,
            index: i as u32 + 1,
            offset: start * 512,
            len: count * 512,
            mbr_type: Some(ty),
            gpt_type: None,
            name: None,
        });
    }
    t
}

/// Whether sector 0 is a filesystem boot sector rather than an MBR. Both end in `55 AA`.
fn looks_like_boot_sector(s: &[u8]) -> bool {
    let oem = &s[3..11];
    oem == b"EXFAT   "
        || oem == b"NTFS    "
        || (s[0] == 0xEB && &s[82..87] == b"FAT32")
        || (s[0] == 0xEB && &s[54..59] == b"FAT16")
}

fn read_ebr_chain(src: &dyn BlockSource, ext_start: u64, t: &mut Table) {
    let mut next = ext_start;
    let mut index = 5u32;
    for _ in 0..128 {
        let Ok(ebr) = read_vec(src, next * 512, 512) else {
            t.notes.push(format!("extended partition table at sector {next} is unreadable"));
            return;
        };
        if ebr[510] != 0x55 || ebr[511] != 0xAA {
            return;
        }
        let e1 = &ebr[446..462];
        let e2 = &ebr[462..478];
        let rel = |e: &[u8], o| u64::from(u32::from_le_bytes([e[o], e[o + 1], e[o + 2], e[o + 3]]));
        if e1[4] != 0 && rel(e1, 12) > 0 {
            t.partitions.push(Partition {
                scheme: Scheme::Mbr,
                index,
                offset: (next + rel(e1, 8)) * 512,
                len: rel(e1, 12) * 512,
                mbr_type: Some(e1[4]),
                gpt_type: None,
                name: None,
            });
            index += 1;
        }
        if e2[4] == 0 || rel(e2, 8) == 0 {
            return;
        }
        next = ext_start + rel(e2, 8);
    }
    t.notes.push("extended partition chain too long; stopped".into());
}

fn read_gpt(src: &dyn BlockSource, sector: u64, notes: &mut Vec<String>) -> Option<Vec<Partition>> {
    let primary = read_gpt_header(src, sector, 1);
    let header = match primary {
        Some(h) => h,
        None => {
            // A disk smaller than one sector has no last sector.
            let last = (src.len() / sector).checked_sub(1)?;
            let backup = read_gpt_header(src, sector, last)?;
            notes.push("primary GPT header damaged; used the backup at the end of the disk".into());
            backup
        }
    };
    let bytes = usize::try_from(u64::from(header.count) * u64::from(header.entry_size)).ok()?;
    let table = read_vec(src, header.entries_lba.checked_mul(sector)?, bytes).ok()?;
    if crc32fast::hash(&table) != header.entries_crc {
        notes.push("GPT partition entry array fails its CRC; entries may be stale".into());
    }
    let mut parts = Vec::new();
    for (i, e) in table.chunks_exact(header.entry_size as usize).enumerate() {
        if e[..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = u64::from_le_bytes(e[32..40].try_into().ok()?);
        let last = u64::from_le_bytes(e[40..48].try_into().ok()?);
        // Sector numbers come from the disk: skip entries that are
        // backwards or that don't fit in a byte offset.
        let Some((offset, len)) = (last.checked_sub(first))
            .and_then(|n| n.checked_add(1)?.checked_mul(sector))
            .and_then(|len| Some((first.checked_mul(sector)?, len)))
        else {
            continue;
        };
        let name_units: Vec<u16> = e[56..128]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        parts.push(Partition {
            scheme: Scheme::Gpt,
            index: i as u32 + 1,
            offset,
            len,
            mbr_type: None,
            gpt_type: Some(format_guid(&e[..16])),
            name: (!name_units.is_empty()).then(|| String::from_utf16_lossy(&name_units)),
        });
    }
    Some(parts)
}

struct GptHeader {
    entries_lba: u64,
    count: u32,
    entry_size: u32,
    entries_crc: u32,
}

fn read_gpt_header(src: &dyn BlockSource, sector: u64, lba: u64) -> Option<GptHeader> {
    let h = read_vec(src, lba.checked_mul(sector)?, sector as usize).ok()?;
    if &h[..8] != b"EFI PART" {
        return None;
    }
    let size = u32::from_le_bytes(h[12..16].try_into().ok()?) as usize;
    if !(92..=h.len()).contains(&size) {
        return None;
    }
    let stored = u32::from_le_bytes(h[16..20].try_into().ok()?);
    let mut copy = h[..size].to_vec();
    copy[16..20].fill(0);
    if crc32fast::hash(&copy) != stored {
        return None;
    }
    let count = u32::from_le_bytes(h[80..84].try_into().ok()?);
    let entry_size = u32::from_le_bytes(h[84..88].try_into().ok()?);
    if !(128..=4096).contains(&entry_size) || count > 16384 {
        return None;
    }
    Some(GptHeader {
        entries_lba: u64::from_le_bytes(h[72..80].try_into().ok()?),
        count,
        entry_size,
        entries_crc: u32::from_le_bytes(h[88..92].try_into().ok()?),
    })
}

/// Format a GPT GUID (mixed-endian on disk) in the usual text form.
pub fn format_guid(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundling_block::MemSource;

    fn mbr_with(entries: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut d = vec![0u8; 8 << 20];
        for (i, &(ty, start, count)) in entries.iter().enumerate() {
            let e = &mut d[446 + i * 16..462 + i * 16];
            e[4] = ty;
            e[8..12].copy_from_slice(&start.to_le_bytes());
            e[12..16].copy_from_slice(&count.to_le_bytes());
        }
        d[510] = 0x55;
        d[511] = 0xAA;
        d
    }

    #[test]
    fn mbr_primary() {
        let d = mbr_with(&[(0x07, 2048, 8192), (0x0C, 10240, 2048)]);
        let t = read_tables(&MemSource::new(d));
        assert_eq!(t.partitions.len(), 2);
        assert_eq!(t.partitions[0].offset, 2048 * 512);
        assert_eq!(t.partitions[1].mbr_type, Some(0x0C));
    }

    #[test]
    fn mbr_extended_chain() {
        let mut d = mbr_with(&[(0x05, 4096, 8192)]);
        // EBR at 4096: logical at +63 (len 100), next EBR at ext+2000.
        let ebr = 4096 * 512;
        d[ebr + 446 + 4] = 0x83;
        d[ebr + 446 + 8..ebr + 446 + 12].copy_from_slice(&63u32.to_le_bytes());
        d[ebr + 446 + 12..ebr + 446 + 16].copy_from_slice(&100u32.to_le_bytes());
        d[ebr + 462 + 4] = 0x05;
        d[ebr + 462 + 8..ebr + 462 + 12].copy_from_slice(&2000u32.to_le_bytes());
        d[ebr + 510] = 0x55;
        d[ebr + 511] = 0xAA;
        let ebr2 = (4096 + 2000) * 512;
        d[ebr2 + 446 + 4] = 0x07;
        d[ebr2 + 446 + 8..ebr2 + 446 + 12].copy_from_slice(&63u32.to_le_bytes());
        d[ebr2 + 446 + 12..ebr2 + 446 + 16].copy_from_slice(&50u32.to_le_bytes());
        d[ebr2 + 510] = 0x55;
        d[ebr2 + 511] = 0xAA;
        let t = read_tables(&MemSource::new(d));
        let offs: Vec<(u32, u64)> = t.partitions.iter().map(|p| (p.index, p.offset / 512)).collect();
        assert_eq!(offs, vec![(5, 4096 + 63), (6, 4096 + 2000 + 63)]);
    }

    #[test]
    fn superfloppy_is_not_an_mbr() {
        let mut d = vec![0u8; 4096];
        d[3..11].copy_from_slice(b"EXFAT   ");
        d[510] = 0x55;
        d[511] = 0xAA;
        assert!(read_tables(&MemSource::new(d)).partitions.is_empty());
    }

    fn gpt_disk() -> Vec<u8> {
        let mut d = mbr_with(&[(0xEE, 1, 0xFFFF_FFFF)]);
        let sectors = d.len() as u64 / 512;
        let mut entries = vec![0u8; 128 * 128];
        entries[..16].copy_from_slice(&[
            0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
        ]);
        entries[16] = 1;
        entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
        entries[40..48].copy_from_slice(&10000u64.to_le_bytes());
        for (i, u) in "Photos".encode_utf16().enumerate() {
            entries[56 + i * 2..58 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&1u64.to_le_bytes());
        h[32..40].copy_from_slice(&(sectors - 1).to_le_bytes());
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32fast::hash(&entries).to_le_bytes());
        let crc = crc32fast::hash(&h[..92]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        d[512..1024].copy_from_slice(&h);
        d[1024..1024 + entries.len()].copy_from_slice(&entries);
        // Backup header at the last LBA, pointing at the same entries.
        let last = d.len() - 512;
        d[last..].copy_from_slice(&h);
        d
    }

    #[test]
    fn gpt_primary() {
        let t = read_tables(&MemSource::new(gpt_disk()));
        assert_eq!(t.partitions.len(), 1);
        let p = &t.partitions[0];
        assert_eq!(p.offset, 2048 * 512);
        assert_eq!(p.len, (10000 - 2048 + 1) * 512);
        assert_eq!(p.name.as_deref(), Some("Photos"));
        assert_eq!(p.gpt_type.as_deref(), Some("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"));
        assert!(t.notes.is_empty());
    }

    #[test]
    fn gpt_falls_back_to_backup_header() {
        let mut d = gpt_disk();
        d[512 + 40] ^= 0xFF; // break the primary header's CRC
        let t = read_tables(&MemSource::new(d));
        assert_eq!(t.partitions.len(), 1);
        assert!(t.notes.iter().any(|n| n.contains("backup")));
    }

    // Found by fuzzing (docs/fuzzing.md): a protective MBR on a disk too
    // small for a 4 KiB sector underflowed looking for the backup header.
    #[test]
    fn protective_mbr_on_a_tiny_disk() {
        let mut d = vec![0u8; 512];
        d[446 + 4] = 0xEE;
        d[510] = 0x55;
        d[511] = 0xAA;
        let t = read_tables(&MemSource::new(d));
        assert!(t.partitions.is_empty());
    }

    // Found by fuzzing: GPT sector numbers near 2^64 overflowed the byte
    // offsets.
    #[test]
    fn gpt_entries_past_any_disk_are_skipped() {
        let mut d = gpt_disk();
        let e = 1024;
        d[e + 32..e + 40].copy_from_slice(&0u64.to_le_bytes());
        d[e + 40..e + 48].copy_from_slice(&u64::MAX.to_le_bytes());
        let mut second = d[e..e + 128].to_vec();
        second[32..40].copy_from_slice(&(u64::MAX / 4).to_le_bytes());
        d[e + 128..e + 256].copy_from_slice(&second);
        let t = read_tables(&MemSource::new(d));
        assert!(t.partitions.is_empty());
        assert!(t.notes.iter().any(|n| n.contains("CRC")));
    }
}
