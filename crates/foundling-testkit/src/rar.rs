//! RAR archives of every generation with really compressed members: RAR
//! 1.3/1.4 (`RE~^`), 1.5, 2.0, 2.9 and 5, stored or compressed, solid,
//! encrypted, in volumes. Written by the `rars` crate's archive writer
//! (Apache-2.0), whose encoders are independent of the decoders the
//! carver uses for RAR 2.9 and 5 (compcol's); its RAR 1.5 and 2.0
//! decoders are `rars`' own, so those round trips aren't independent.
//! [`crate::documents::rar4`] and [`crate::documents::rar5`] write the
//! container by hand, from the format.

use rars::{ArchiveVersion, Builder};

use crate::compress;

/// Which RAR generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// RAR 1.4 (`RE~^`, the RAR 1.3 format).
    V13,
    V15,
    V20,
    V29,
    V50,
}

/// How the archive is made.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub store: bool,
    pub solid: bool,
    /// Encrypt the members' data with this password.
    pub password: Option<&'static str>,
    /// Encrypt the headers too.
    pub header_encryption: bool,
}

/// 2024-06-01 12:30:10 UTC.
pub const MTIME: u32 = 1_717_245_010;

fn builder(seed: u64, folder: &str, files: usize, len: usize, v: Version, o: Options) -> Builder {
    let format = match v {
        Version::V13 => ArchiveVersion::Rar14,
        Version::V15 => ArchiveVersion::Rar15,
        Version::V20 => ArchiveVersion::Rar20,
        Version::V29 if o.header_encryption => ArchiveVersion::Rar30,
        Version::V29 => ArchiveVersion::Rar29,
        Version::V50 => ArchiveVersion::Rar50,
    };
    let mut b = Builder::new(format)
        .store(o.store)
        .solid(o.solid)
        .password(o.password.map(|p| p.as_bytes().to_vec()))
        .header_encryption(o.header_encryption);
    for i in 0..files {
        // Text, so it compresses, and with repeats across files, so a
        // solid archive's later members refer back to earlier ones.
        let mut data = compress::sample(seed + i as u64, len + i * 77);
        data.extend(compress::sample(seed, len / 3));
        let name = if v == Version::V13 { format!("{folder}\\CLIP{i}.TXT") } else { format!("{folder}/clip{i}.txt") };
        b.add_bytes(name.into_bytes(), data, Some(MTIME), None).expect("member added");
    }
    b
}

/// One archive of `files` text files in `folder`.
pub fn archive(seed: u64, folder: &str, files: usize, len: usize, v: Version, o: Options) -> Vec<u8> {
    builder(seed, folder, files, len, v, o).to_bytes().expect("archive written")
}

/// The same, split into volumes of at most `volume` bytes (RAR 1.5 to
/// 2.9: one file only).
pub fn volumes(
    seed: u64,
    folder: &str,
    files: usize,
    len: usize,
    v: Version,
    o: Options,
    volume: usize,
) -> Vec<Vec<u8>> {
    builder(seed, folder, files, len, v, o).volume_size(Some(volume)).build_volumes(None).expect("volumes written")
}

/// `data` compressed as one member's packed data, for `v`'s decoder
/// (RAR 1.3 shares 1.5's): no archive around it.
pub fn packed(v: Version, data: &[u8]) -> Vec<u8> {
    use rars::codec::{rar13, rar20, rar29, rar50};
    match v {
        Version::V13 | Version::V15 => rar13::unpack15_encode(data),
        Version::V20 => rar20::unpack20_encode_auto(data),
        Version::V29 => rar29::Unpack29Encoder::new().encode_member(data),
        Version::V50 => rar50::encode_lz_member(data, 0),
    }
    .expect("encoded")
}
