//! `.lzma` files (LZMA Utils, `xz --format=lzma`, 7-Zip's "lzma" type;
//! one that decodes to a tar archive is named `.tar.lzma`).
//!
//! The format has no signature: 13 bytes of header (the properties byte,
//! the dictionary size, the uncompressed size or all ones), then LZMA
//! data, which always starts with a zero byte. Only the properties every
//! encoder writes by default (`0x5D`) are looked for, with a dictionary of
//! 2ⁿ or 2ⁿ + 2ⁿ⁻¹ bytes and a size that is unknown or under 256 GiB; so
//! the header is weak (it doesn't mark where another file cut one off).
//!
//! Nothing records where the data ends, so it is decoded (see
//! [`crate::decomp`]): it ends where the recorded size is reached with the
//! range coder finished, or at the end marker. A file that decodes so is
//! verified. One that stops decoding is damaged from there, with its
//! length a guess; one that stops in its first 4 KiB isn't taken for a
//! file at all (a header-like block before noise). A file too big to
//! decode here (over [`MAX_OUT`] bytes) or reaching back further than 64
//! MiB is reported damaged with a guessed length too: its end is unknown.

use super::{GRID, name_tar, open_end};
use crate::decomp::{Head, Input, Limits, lzma};
use crate::{Carved, Category, Check, Format, Reader, why};

#[derive(Debug)]
pub struct Lzma;

const MAX_LEN: u64 = 16 << 30;
/// The most bytes decoded from one file.
pub(crate) const MAX_OUT: u64 = 4 << 30;
/// Decoding that fails this soon was never a file.
const MIN_GOOD: u64 = 4096;

impl Format for Lzma {
    fn name(&self) -> &'static str {
        "lzma"
    }

    fn first_bytes(&self) -> Option<&'static [u8]> {
        Some(&[0x5D])
    }

    fn matches(&self, h: &[u8; 32]) -> bool {
        // The range coder's first byte is 0, and its code can't be all ones.
        h[0] == 0x5D
            && lzma::plausible_alone_header(&h[..13])
            && h[13] == 0
            && h[14..18] != [0xFF; 4]
            && h[5..13] != [0; 8]
    }

    fn weak_header(&self) -> bool {
        true
    }

    fn carve(&self, r: &Reader<'_>, start: u64) -> Option<Carved> {
        let limit = (r.len() - start).min(MAX_LEN);
        let mut inp = Input::reader(r, start, start + limit);
        let lim = Limits { max_out: MAX_OUT, ..Limits::default() };
        let mut head = Head::default();
        match lzma::alone(&mut inp, &mut head, &lim) {
            Ok(_) => {
                let mut c = Carved::new(inp.pos() - start, "lzma", Category::Archive, Check::Verified);
                name_tar(&mut c, &head.0, "tar.lzma");
                Some(c)
            }
            Err(_) if inp.pos() - start < MIN_GOOD => why::not(why::FAILED_VALIDATION),
            Err(_) => {
                let at = inp.pos() - start;
                let len = open_end(r, start, at, limit);
                Some(Carved::new(len, "lzma", Category::Archive, Check::DamagedFrom { intact: at / GRID * GRID }))
            }
        }
    }
}
