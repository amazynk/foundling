//! `compcol` — a collection of pure-Rust, `no_std`, 100% safe compression
//! algorithms behind a uniform streaming trait.
//!
//! Vendored into Foundling with only the codecs Foundling uses: LZX (with
//! binal's CAB-frame patch, see `BINAL_PATCHES.md`), Quantum, Brotli, PPMd
//! (for RAR 3) and the RAR 3.x and 5 decoders. Upstream:
//! <https://github.com/KarpelesLab/compcol> (MIT), 0.6.11 plus binal's
//! local patches. The rest of the crate is left out.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

mod error;
mod traits;

pub use error::Error;
pub use traits::{Algorithm, Decoder, Encoder, Flush, Progress, Status};

pub mod limit;

#[cfg(feature = "alloc")]
pub mod vec;

#[cfg(feature = "rar3")]
mod checksum;

#[cfg(feature = "brotli")]
pub mod brotli;

#[cfg(feature = "lzx")]
pub mod lzx;

#[cfg(feature = "quantum")]
pub mod quantum;

#[cfg(feature = "ppmd")]
pub mod ppmd;

#[cfg(feature = "rar3")]
pub mod rar3;

#[cfg(feature = "rar5")]
pub mod rar5;

#[cfg(any(feature = "rar3", feature = "rar5"))]
pub(crate) mod rar_filters;
