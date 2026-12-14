//! Several logical volumes shown as one disk: a GPT names each volume as a
//! partition, and the volumes follow at 1 MiB boundaries. The engine then
//! finds every file system in a volume group the way it finds partitions
//! on any disk, and one search covers them all. The table exists only in
//! memory; nothing is written anywhere.

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds};

const MIB: u64 = 1 << 20;
const HEAD: usize = 34 * 512;
const TAIL: usize = 33 * 512;
/// "Linux filesystem data", 0FC63DAF-8483-4772-8E79-3D69D8477DE4, as stored.
const LINUX_DATA: [u8; 16] =
    [0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4];

/// The volumes of a volume group, as partitions of one disk.
#[derive(Debug)]
pub struct VolumesDisk {
    head: Vec<u8>,
    tail: Vec<u8>,
    parts: Vec<(u64, SharedSource)>,
    len: u64,
    sector: u32,
    name: String,
}

impl VolumesDisk {
    /// `volumes`: (name, source). At most 128.
    pub fn new(name: String, volumes: Vec<(String, SharedSource)>) -> Self {
        let volumes: Vec<_> = volumes.into_iter().take(128).collect();
        let mut parts = Vec::new();
        let mut at = MIB;
        for (_, s) in &volumes {
            parts.push((at, s.clone()));
            at = at.saturating_add(s.len()).next_multiple_of(MIB);
        }
        let len = at.saturating_add(MIB);
        let last = len / 512 - 1;
        let mut entries = vec![0u8; 128 * 128];
        for (i, ((vname, s), (start, _))) in volumes.iter().zip(&parts).enumerate() {
            let e = &mut entries[i * 128..(i + 1) * 128];
            e[..16].copy_from_slice(&LINUX_DATA);
            // A unique GUID made from the index (stable, never random).
            e[16..20].copy_from_slice(b"FNDL");
            e[20..24].copy_from_slice(&(i as u32 + 1).to_le_bytes());
            e[32..40].copy_from_slice(&(start / 512).to_le_bytes());
            e[40..48].copy_from_slice(&((start + s.len().max(512)).div_ceil(512) - 1).to_le_bytes());
            for (k, u) in vname.encode_utf16().take(36).enumerate() {
                e[56 + k * 2..58 + k * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let entries_crc = crc32fast::hash(&entries);
        let header = |this: u64, other: u64, entries_lba: u64| {
            let mut h = vec![0u8; 512];
            h[..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&this.to_le_bytes());
            h[32..40].copy_from_slice(&other.to_le_bytes());
            h[40..48].copy_from_slice(&34u64.to_le_bytes());
            h[48..56].copy_from_slice(&(last - 33).to_le_bytes());
            h[56..72].copy_from_slice(b"FOUNDLING-LVM-VG");
            h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
            h[80..84].copy_from_slice(&128u32.to_le_bytes());
            h[84..88].copy_from_slice(&128u32.to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let c = crc32fast::hash(&h[..92]);
            h[16..20].copy_from_slice(&c.to_le_bytes());
            h
        };
        let mut head = vec![0u8; HEAD];
        // Protective MBR.
        head[446 + 4] = 0xEE;
        head[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        head[446 + 12..446 + 16].copy_from_slice(&(last.min(u64::from(u32::MAX)) as u32).to_le_bytes());
        head[510] = 0x55;
        head[511] = 0xAA;
        head[512..1024].copy_from_slice(&header(1, last, 2));
        head[1024..].copy_from_slice(&entries);
        let mut tail = vec![0u8; TAIL];
        tail[..entries.len()].copy_from_slice(&entries);
        tail[TAIL - 512..].copy_from_slice(&header(last, 1, last - 32));
        let sector = parts.iter().map(|(_, s)| s.sector_size()).max().unwrap_or(512);
        Self { head, tail, parts, len, sector, name }
    }

    /// Where each volume starts on this disk.
    pub fn starts(&self) -> Vec<u64> {
        self.parts.iter().map(|(s, _)| *s).collect()
    }
}

impl BlockSource for VolumesDisk {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let tail_at = self.len - TAIL as u64;
        let mut pos = 0usize;
        while pos < buf.len() {
            let off = offset + pos as u64;
            let rest = buf.len() - pos;
            let out = &mut buf[pos..];
            // Inside a volume?
            let i = self.parts.partition_point(|(s, _)| *s <= off);
            if let Some((start, src)) = i.checked_sub(1).and_then(|i| self.parts.get(i))
                && off < start + src.len()
            {
                let n = rest.min((start + src.len() - off) as usize);
                src.read_at(off - start, &mut out[..n]).map_err(|e| match e {
                    ReadError::BadSector { offset: o } => ReadError::BadSector { offset: o + start },
                    ReadError::NotImaged { offset: o } => ReadError::NotImaged { offset: o + start },
                    ReadError::Io { offset: o, source } => ReadError::Io { offset: o + start, source },
                    other => other,
                })?;
                pos += n;
                continue;
            }
            // Gaps read as zeros; the tables come from memory.
            let next = self.parts.get(i).map_or(self.len, |(s, _)| *s);
            let end = if off < tail_at { next.min(tail_at) } else { self.len };
            let n = rest.min((end - off) as usize);
            for (k, b) in out[..n].iter_mut().enumerate() {
                let o = off + k as u64;
                *b = if o < HEAD as u64 {
                    self.head[o as usize]
                } else if o >= tail_at {
                    self.tail[(o - tail_at) as usize]
                } else {
                    0
                };
            }
            pos += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("volume group {} ({} volumes)", self.name, self.parts.len())
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        if offset < HEAD as u64 || offset >= self.len - TAIL as u64 {
            return 0;
        }
        let i = self.parts.partition_point(|(s, _)| *s <= offset);
        if let Some((start, src)) = i.checked_sub(1).and_then(|i| self.parts.get(i))
            && offset < start + src.len()
        {
            return src.known_zeros(offset - start, len.min(start + src.len() - offset));
        }
        let next = self.parts.get(i).map_or(self.len - TAIL as u64, |(s, _)| *s);
        len.min(next - offset)
    }
}
