//! An XFS volume over two devices: the data device and its realtime device
//! (realtime groups only; see [`crate::rt`]).
//!
//! [`join`] puts them one after another in one source: the data device's
//! file system blocks first, then, from there rounded up to
//! [`rt::RT_ALIGN`], the realtime device. [`XfsVolume::open`] finds the
//! realtime device there again by its realtime superblock, as it would on
//! any source. Between the two, and past either one's end, reads fail.
//! Nothing is ever written.
//!
//! [`XfsVolume::open`]: crate::XfsVolume::open

use std::io;
use std::sync::Arc;

use foundling_block::{BlockSource, ReadError, SharedSource, check_bounds, read_tolerant};

use crate::rt::{self, Geometry};
use crate::sb::{self, Superblock};

/// A data device followed by its realtime device, read as one source.
#[derive(Debug)]
pub struct DataAndRt {
    data: SharedSource,
    data_len: u64,
    rt: SharedSource,
    rt_base: u64,
    len: u64,
    sector: u32,
    label: String,
}

impl DataAndRt {
    /// Where the realtime device starts.
    pub fn rt_base(&self) -> u64 {
        self.rt_base
    }

    fn unreadable(offset: u64) -> ReadError {
        ReadError::Io { offset, source: io::Error::new(io::ErrorKind::InvalidData, "between the XFS devices") }
    }
}

impl BlockSource for DataAndRt {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0usize;
        while pos < buf.len() {
            let at = offset + pos as u64;
            let left = buf.len() - pos;
            let (src, dev, room) = if at < self.data_len {
                (&self.data, at, self.data_len - at)
            } else if at >= self.rt_base {
                (&self.rt, at - self.rt_base, self.len - at)
            } else {
                return Err(Self::unreadable(at));
            };
            let n = left.min(usize::try_from(room).unwrap_or(usize::MAX));
            src.read_at(dev, &mut buf[pos..pos + n])?;
            pos += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("XFS file system {} (data and realtime devices)", self.label)
    }
}

/// What an XFS device found on a disk is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Device {
    /// A data device (its superblock checks out); `wants_rt` when its
    /// realtime groups are on another device.
    Data { uuid: [u8; 16], wants_rt: bool, label: String },
    /// A realtime device of realtime groups (its superblock's magic and
    /// CRC check out): the file system's UUID.
    Realtime { uuid: [u8; 16] },
}

/// Whether `src` starts with an XFS data or realtime device.
pub fn identify(src: &dyn BlockSource) -> Option<Device> {
    if let Ok((s, false)) = sb::read_any(src, 0) {
        let wants_rt = matches!(Geometry::of(&s), Ok(Some(_)));
        return Some(Device::Data { uuid: s.uuid, wants_rt, label: s.label });
    }
    rt::rtsb_uuid(src).map(|uuid| Device::Realtime { uuid })
}

/// `data` and `rt` as one source, when `rt` is the realtime device of the
/// volume on `data` (realtime superblock, label and UUIDs all match);
/// otherwise `data` alone.
pub fn join(data: SharedSource, rt: SharedSource) -> SharedSource {
    match try_join(&data, &rt) {
        Some(j) => Arc::new(j),
        None => data,
    }
}

/// `data` and `rt` as one source, when `rt` is the realtime device of the
/// volume on `data`.
pub fn try_join(data: &SharedSource, rt: &SharedSource) -> Option<DataAndRt> {
    let (s, _) = sb::read_any(&**data, 0).ok()?;
    joined(data, rt, &s)
}

fn joined(data: &SharedSource, rt: &SharedSource, s: &Superblock) -> Option<DataAndRt> {
    let g = Geometry::of(s).ok()??;
    let mut b = vec![0u8; s.block_size as usize];
    if !read_tolerant(&**rt, 0, &mut b).is_complete() {
        return None;
    }
    if let Err(r) = rt::check_rtsb(&b, s) {
        log::info!("xfs: the device given as the realtime device isn't this volume's: {r}");
        return None;
    }
    let data_len = s.volume_bytes().min(data.len());
    let rt_base = rt::rt_base(s)?;
    let rt_len = g.rt_blocks.checked_mul(u64::from(s.block_size))?.min(rt.len());
    let len = rt_base.checked_add(rt_len)?;
    let sector = data.sector_size().max(rt.sector_size()).max(512);
    Some(DataAndRt {
        data: data.clone(),
        data_len,
        rt: rt.clone(),
        rt_base,
        len,
        sector,
        label: if s.label.is_empty() { "(no label)".into() } else { s.label.clone() },
    })
}
