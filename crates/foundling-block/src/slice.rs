use crate::{BlockSource, ReadError, SharedSource, check_bounds};

/// A window `[start, start + len)` into another source, such as a partition.
///
/// Offsets passed to [`BlockSource::read_at`] are relative to `start`.
#[derive(Debug, Clone)]
pub struct Slice {
    inner: SharedSource,
    start: u64,
    len: u64,
}

impl Slice {
    /// Create a slice. The window is clamped to the end of `inner`.
    pub fn new(inner: SharedSource, start: u64, len: u64) -> Self {
        let avail = inner.len().saturating_sub(start);
        Self { inner, start, len: len.min(avail) }
    }

    pub fn start(&self) -> u64 {
        self.start
    }

    pub fn inner(&self) -> &SharedSource {
        &self.inner
    }
}

impl BlockSource for Slice {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        // Errors come back in the parent's coordinates, so translate them.
        self.inner.read_at(self.start + offset, buf).map_err(|e| match e {
            ReadError::BadSector { offset: o } => ReadError::BadSector { offset: o - self.start },
            ReadError::NotImaged { offset: o } => ReadError::NotImaged { offset: o - self.start },
            ReadError::Io { offset: o, source } => ReadError::Io { offset: o.saturating_sub(self.start), source },
            other => other,
        })
    }

    fn describe(&self) -> String {
        format!("{} @ {}", self.inner.describe(), self.start)
    }

    fn known_zeros(&self, offset: u64, len: u64) -> u64 {
        let len = len.min(self.len.saturating_sub(offset));
        if len == 0 {
            return 0;
        }
        self.inner.known_zeros(self.start + offset, len).min(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemSource;
    use std::sync::Arc;

    #[test]
    fn slice_offsets_and_clamping() {
        let src: SharedSource = Arc::new(MemSource::new((0u8..100).collect::<Vec<_>>()));
        let s = Slice::new(src, 90, 50);
        assert_eq!(s.len(), 10);
        let mut b = [0u8; 3];
        assert!(s.read_at(0, &mut b).is_ok());
        assert_eq!(b, [90, 91, 92]);
        assert!(s.read_at(8, &mut b).is_err());
    }
}
