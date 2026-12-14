//! An md array caught in the middle of a reshape: part of it already in
//! the new layout, the rest still in the old one. The kernel moves the
//! data stripe by stripe and records in every superblock how far it got
//! (`reshape_position`, in bytes of the array). Going forwards, addresses
//! below that point are in the new layout and the rest in the old;
//! going backwards (from the end), it's the other way round. That is the
//! test the kernel's `raid5.c` makes for every request.

use std::io;

use foundling_block::{BlockSource, ReadError, check_bounds};

use crate::array::MdArray;

/// Reads each address from the layout that holds it.
#[derive(Debug)]
pub struct Reshaping {
    old: MdArray,
    new: MdArray,
    /// Where the reshape has got to, in bytes from the start of the array:
    /// the part below it is moved going forwards, the part above it going
    /// backwards.
    position: u64,
    backwards: bool,
    len: u64,
}

impl Reshaping {
    /// `old` and `new` read the array in its two layouts; `len` is how
    /// big the array is while the reshape runs. `None` when `position` or
    /// `len` don't fit the layouts.
    pub fn new(old: MdArray, new: MdArray, position: u64, backwards: bool, len: u64) -> Option<Self> {
        let fits = if backwards {
            position <= len && old.len() >= position && new.len() >= len
        } else {
            position <= len && new.len() >= position && old.len() >= len
        };
        fits.then_some(Self { old, new, position, backwards, len })
    }

    /// Which layout holds `off`, and how many bytes from it until the other one takes over.
    fn side(&self, off: u64) -> (&MdArray, u64) {
        let below = off < self.position;
        let in_new = below != self.backwards;
        let until = if below { self.position - off } else { self.len - off };
        (if in_new { &self.new } else { &self.old }, until)
    }
}

impl BlockSource for Reshaping {
    fn len(&self) -> u64 {
        self.len
    }

    fn sector_size(&self) -> u32 {
        self.old.sector_size().max(self.new.sector_size())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        check_bounds(offset, buf.len(), self.len)?;
        let mut pos = 0;
        while pos < buf.len() {
            let off = offset + pos as u64;
            let (src, until) = self.side(off);
            let n = (buf.len() - pos).min(usize::try_from(until).unwrap_or(usize::MAX));
            if n == 0 {
                return Err(ReadError::Io { offset: off, source: io::Error::other("reshape boundary") });
            }
            src.read_at(off, &mut buf[pos..pos + n])?;
            pos += n;
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("{} (being reshaped, at byte {})", self.new.describe(), self.position)
    }
}
