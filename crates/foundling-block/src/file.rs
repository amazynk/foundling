use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::{BlockSource, ReadError, check_bounds};

/// A read-only file or block device (an image file, `/dev/sdb`, `/dev/rdisk2`).
///
/// It is opened read-only on every platform. Reads are positional
/// (`pread`), so one `FileSource` can be shared between threads without a
/// lock.
///
/// **Devices are read unbuffered** (`O_DIRECT` on Linux; raw devices are
/// unbuffered on Windows and macOS anyway), in whole sectors through an
/// aligned bounce buffer. Through the page cache, one bad sector fails every
/// read in its (often 128 KiB or larger) cache page, so good sectors next to
/// bad ones would be lost, and kernel read-ahead would keep hammering bad
/// areas of a failing drive.
#[derive(Debug)]
pub struct FileSource {
    file: File,
    path: PathBuf,
    len: u64,
    sector_size: u32,
    /// Read whole, aligned sectors only.
    aligned: bool,
}

/// Memory alignment for unbuffered reads. Generous: devices need at most
/// their logical block size.
const MEM_ALIGN: usize = 4096;

impl FileSource {
    /// Open `path` read-only. A block device's size is found by seeking to its end.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let device = is_device(&path);
        let mut file = if device { open_unbuffered(&path)? } else { File::open(&path)? };
        let len = file.seek(SeekFrom::End(0))?;
        let sector_size = if device { logical_sector_size(&path).unwrap_or(512) } else { 512 };
        Ok(Self { file, path, len, sector_size, aligned: device })
    }

    /// Override the logical sector size, e.g. from a device query.
    #[must_use]
    pub fn with_sector_size(mut self, sector_size: u32) -> Self {
        self.sector_size = sector_size.max(1);
        self
    }

    /// Override the size, for raw disks whose size seeking can't tell
    /// (macOS `/dev/rdisk*` and Windows `\\.\PhysicalDrive*` report 0).
    #[must_use]
    pub fn with_len(mut self, len: u64) -> Self {
        self.len = len;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl BlockSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let classify = |source: io::Error| match source.raw_os_error() {
            // EIO: the classic "medium error" from the block layer.
            Some(5) => ReadError::BadSector { offset },
            _ => ReadError::Io { offset, source },
        };
        if !self.aligned || buf.is_empty() {
            return read_exact_at(&self.file, buf, offset).map_err(classify);
        }
        let a = u64::from(self.sector_size.max(512));
        let end = offset + buf.len() as u64;
        let start = offset / a * a;
        let stop = (end.div_ceil(a) * a).min(self.len);
        if start == offset && stop == end && buf.as_ptr().align_offset(MEM_ALIGN) == 0 {
            return read_exact_at(&self.file, buf, offset).map_err(classify);
        }
        let n = (stop - start) as usize;
        let mut bounce = vec![0u8; n + MEM_ALIGN];
        let o = bounce.as_ptr().align_offset(MEM_ALIGN);
        let Some(aligned) = bounce.get_mut(o..o + n) else {
            return Err(ReadError::Io { offset, source: io::Error::other("cannot align read buffer") });
        };
        read_exact_at(&self.file, aligned, start).map_err(classify)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&aligned[skip..skip + buf.len()]);
        Ok(())
    }

    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

fn is_device(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device() || m.file_type().is_char_device())
    }
    #[cfg(windows)]
    {
        path.to_string_lossy().starts_with(r"\\.\")
    }
}

/// Open a device bypassing the page cache where the OS allows it.
fn open_unbuffered(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path) {
            Ok(f) => return Ok(f),
            // A few drivers don't support O_DIRECT; fall back to buffered.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err(e),
        }
    }
    File::open(path)
}

/// The device's logical sector size, where the OS reports it without an ioctl.
fn logical_sector_size(path: &Path) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let name = std::fs::canonicalize(path).ok()?.file_name()?.to_string_lossy().into_owned();
        let s = std::fs::read_to_string(format!("/sys/class/block/{name}/queue/logical_block_size")).ok()?;
        s.trim().parse().ok().filter(|&n: &u32| n >= 512 && n.is_power_of_two())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_file_positionally() -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new()?;
        tmp.write_all(&(0u8..=255).collect::<Vec<_>>())?;
        let src = FileSource::open(tmp.path())?;
        assert_eq!(src.len(), 256);
        let mut buf = [0u8; 4];
        src.read_at(100, &mut buf).map_err(io::Error::other)?;
        assert_eq!(buf, [100, 101, 102, 103]);
        assert!(matches!(src.read_at(254, &mut buf), Err(ReadError::OutOfBounds { .. })));
        Ok(())
    }

    #[test]
    fn aligned_mode_reads_any_range_exactly() -> io::Result<()> {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut tmp = tempfile::NamedTempFile::new()?;
        tmp.write_all(&data)?;
        let mut src = FileSource::open(tmp.path())?;
        src.aligned = true; // as for a device, without needing one
        for (off, len) in [(0usize, 512usize), (1, 1), (511, 2), (513, 4000), (4096, 8192), (19_000, 1000)] {
            let mut buf = vec![0u8; len];
            src.read_at(off as u64, &mut buf).map_err(io::Error::other)?;
            assert_eq!(buf, data[off..off + len], "offset {off} len {len}");
        }
        Ok(())
    }
}
