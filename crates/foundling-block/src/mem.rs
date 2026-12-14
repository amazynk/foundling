use std::sync::Arc;

use crate::{BlockSource, ReadError, check_bounds};

/// An in-memory source, mainly for tests and small images.
#[derive(Clone)]
pub struct MemSource {
    data: Arc<[u8]>,
    sector_size: u32,
    label: String,
}

impl std::fmt::Debug for MemSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemSource").field("len", &self.data.len()).field("label", &self.label).finish()
    }
}

impl MemSource {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Self {
        Self { data: data.into(), sector_size: 512, label: "memory".into() }
    }

    #[must_use]
    pub fn with_sector_size(mut self, sector_size: u32) -> Self {
        self.sector_size = sector_size;
        self
    }

    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }
}

impl BlockSource for MemSource {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len())?;
        let start = offset as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        Ok(())
    }

    fn describe(&self) -> String {
        self.label.clone()
    }
}
