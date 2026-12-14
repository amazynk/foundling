//! Simulated faulty media for testing recovery code against bad sectors.

use std::ops::Range;

use crate::{BlockSource, ReadError};

/// Wraps a source and fails any read that touches one of the `bad` ranges.
///
/// This behaves like a real disk: a large read that covers a bad sector
/// fails as a whole, and only a sector-sized retry gets the good parts back.
#[derive(Debug)]
pub struct FaultySource<S> {
    inner: S,
    bad: Vec<Range<u64>>,
}

impl<S: BlockSource> FaultySource<S> {
    pub fn new(inner: S, bad: Vec<Range<u64>>) -> Self {
        Self { inner, bad }
    }
}

impl<S: BlockSource> BlockSource for FaultySource<S> {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let end = offset + buf.len() as u64;
        if let Some(r) = self.bad.iter().find(|r| r.start < end && offset < r.end) {
            return Err(ReadError::BadSector { offset: r.start.max(offset) });
        }
        self.inner.read_at(offset, buf)
    }

    fn describe(&self) -> String {
        format!("faulty({})", self.inner.describe())
    }
}
