//! The guest disk as a [`BlockSource`]: each format maps guest offsets to
//! pieces (stored bytes, a hole, the parent, or decoded chunk bytes), and
//! [`Disk`] does the reading.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use foundling_block::{BlockSource, FileSource, ReadError, SharedSource, check_bounds};

/// What backs the guest bytes at one offset.
#[derive(Debug, Clone)]
pub(crate) enum Piece {
    /// Bytes stored as they are in file `file` at `pos`.
    Stored { file: usize, pos: u64, len: u64 },
    /// A hole: zeros.
    Zero(u64),
    /// Not in this layer: the parent has it (zeros without a parent).
    Parent(u64),
    /// Decoded bytes (a decompressed chunk), from `start`.
    Bytes { data: Arc<[u8]>, start: usize, len: u64 },
}

impl Piece {
    pub fn len(&self) -> u64 {
        match self {
            Self::Stored { len, .. } | Self::Zero(len) | Self::Parent(len) | Self::Bytes { len, .. } => *len,
        }
    }
}

/// One format's map from guest offsets to pieces.
pub(crate) trait Map: Send + Sync + fmt::Debug {
    /// The piece holding guest byte `offset` (always inside the disk), at
    /// most `want` (> 0) bytes long. Never empty.
    fn piece(&self, offset: u64, want: u64) -> Result<Piece, ReadError>;
}

/// A container's damaged data, as a read error at a guest offset.
pub(crate) fn damaged(offset: u64, msg: impl Into<String>) -> ReadError {
    ReadError::Io { offset, source: io::Error::new(io::ErrorKind::InvalidData, msg.into()) }
}

/// The files one layer reads from.
#[derive(Debug, Default)]
pub(crate) struct Files {
    list: Vec<(PathBuf, FileSource)>,
}

impl Files {
    pub fn new(list: Vec<(PathBuf, FileSource)>) -> Self {
        Self { list }
    }

    pub fn one(path: PathBuf, file: FileSource) -> Self {
        Self { list: vec![(path, file)] }
    }

    pub fn len_of(&self, file: usize) -> u64 {
        self.list.get(file).map_or(0, |(_, f)| f.len())
    }

    /// Read `buf` from file `file` at `pos`, on behalf of guest offset
    /// `guest`. Errors come back at the guest offset.
    pub fn read(&self, file: usize, pos: u64, buf: &mut [u8], guest: u64) -> Result<(), ReadError> {
        let Some((path, f)) = self.list.get(file) else { return Err(damaged(guest, "no such file in the container")) };
        f.read_at(pos, buf).map_err(|e| match e {
            ReadError::OutOfBounds { .. } => damaged(
                guest,
                format!(
                    "{} ends early: {} bytes at {pos} are past its end ({} bytes); the file is cut short",
                    path.display(),
                    buf.len(),
                    f.len()
                ),
            ),
            ReadError::BadSector { .. } => ReadError::BadSector { offset: guest },
            ReadError::NotImaged { .. } => ReadError::NotImaged { offset: guest },
            ReadError::Io { source, .. } => ReadError::Io {
                offset: guest,
                source: io::Error::new(source.kind(), format!("{}: {source}", path.display())),
            },
            other => other,
        })
    }

    /// Read a whole range into a new buffer.
    pub fn read_vec(&self, file: usize, pos: u64, len: usize, guest: u64) -> Result<Vec<u8>, ReadError> {
        let mut v = vec![0u8; len];
        self.read(file, pos, &mut v, guest)?;
        Ok(v)
    }
}

/// A guest disk.
pub(crate) struct Disk {
    pub name: String,
    pub len: u64,
    pub sector: u32,
    pub files: Arc<Files>,
    pub map: Box<dyn Map>,
    pub parent: Option<SharedSource>,
}

impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Disk").field("name", &self.name).field("len", &self.len).field("map", &self.map).finish()
    }
}

impl Disk {
    fn read_parent(&self, offset: u64, out: &mut [u8]) -> Result<(), ReadError> {
        let Some(p) = &self.parent else {
            out.fill(0);
            return Ok(());
        };
        // A parent smaller than the child reads as zeros past its end.
        let plen = p.len();
        let have = plen.saturating_sub(offset).min(out.len() as u64) as usize;
        out[have..].fill(0);
        if have > 0 { p.read_at(offset, &mut out[..have]) } else { Ok(()) }
    }
}

impl BlockSource for Disk {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut done = 0usize;
        while done < buf.len() {
            let at = offset + done as u64;
            let want = (buf.len() - done) as u64;
            let piece = self.map.piece(at, want)?;
            let n = piece.len().min(want) as usize;
            if n == 0 {
                return Err(damaged(at, "the container's map has an empty entry here"));
            }
            let out = &mut buf[done..done + n];
            match piece {
                Piece::Stored { file, pos, .. } => self.files.read(file, pos, out, at)?,
                Piece::Zero(_) => out.fill(0),
                Piece::Parent(_) => self.read_parent(at, out)?,
                Piece::Bytes { data, start, .. } => match data.get(start..start + n) {
                    Some(src) => out.copy_from_slice(src),
                    None => return Err(damaged(at, "a decoded chunk is shorter than its map says")),
                },
            }
            done += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.name.clone()
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        // Plenty for the blank check's 4 KiB samples and carving's 8 MiB
        // steps; a hint never needs to be exhaustive.
        const MAX_PIECES: usize = 4096;
        let len = len.min(self.len.saturating_sub(offset));
        let mut done = 0u64;
        for _ in 0..MAX_PIECES {
            if done >= len {
                break;
            }
            let at = offset + done;
            let Ok(piece) = self.map.piece(at, len - done) else { break };
            let n = piece.len().min(len - done);
            let zero = match piece {
                Piece::Zero(_) => n,
                Piece::Parent(_) => match &self.parent {
                    None => n,
                    Some(p) if at >= p.len() => n,
                    Some(p) => p.known_zeros(at, n.min(p.len() - at)),
                },
                Piece::Stored { .. } | Piece::Bytes { .. } => 0,
            };
            done += zero;
            if zero < n || n == 0 {
                break;
            }
        }
        done.min(len)
    }
}
