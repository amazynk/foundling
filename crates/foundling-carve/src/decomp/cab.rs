//! A cabinet folder's data blocks (CFDATA), decoded in turn, so a `.cab`
//! is checked by what its compressed data decodes to, not only by the
//! checksums of its compressed bytes (which are optional).
//!
//! A folder is one compressed stream cut into blocks; each block records
//! its compressed and uncompressed sizes. The methods:
//!
//! - MSZIP ([MS-MCI]): each block is "CK" and a whole Deflate stream, with
//!   the 32 KiB history carried over from the blocks before it. Decoded by
//!   [`inflate::Mszip`].
//! - LZX (the cabinet SDK's "Microsoft LZX Data Compression Format" and
//!   [MS-PATCH]): one bitstream across the folder, in 32 KiB output frames,
//!   each word-aligned at its end and making up exactly one block; window
//!   of 2^15 to 2^21 bytes (bits 8–12 of `typeCompress`). Decoded by
//!   compcol's LZX decoder (vendored, MIT), with binal's CAB-frame patch.
//! - Quantum: likewise in 32 KiB frames; window of 2^10 to 2^21 bytes and
//!   a level 1–7 in `typeCompress`. Decoded by compcol's Quantum decoder,
//!   handed a `0xFF` after each block (the frame trailer the cabinet reader
//!   supplies), as binal's `archive/cab_content.rs` does.
//!
//! Every block must decode to exactly its recorded size, and (LZX,
//! Quantum) every block but the last must be one whole 32 KiB frame. A
//! block whose frame needs more than a few bytes past the block's end
//! ([`SLACK`]: the codecs read a word or two ahead) is damaged. Nothing
//! decoded is kept; the window is at most 2 MiB ([`Limits::max_window`]
//! permitting) and the output is bounded by [`Limits::max_out`].
//!
//! These codes carry no check of their own, so decoding finds damage that
//! breaks the stream or its sizes, not every changed byte: a literal
//! swapped for another of the same code length, a match offset's raw
//! bits, or the bytes of an LZX block stored as it is, still decode.
//! Only the block checksums verify the content.

use compcol::{Decoder as _, Error, Status};

use super::inflate::Mszip;
use super::{Input, Limits, Out, Stop};

/// A cabinet's output frame: every block but a folder's last holds one.
pub(crate) const FRAME: u16 = 0x8000;

/// How many bytes past its block's end an LZX or Quantum frame may be
/// handed, for the codec's look-ahead (an LZX Huffman code is read 16
/// bits at a time from 16-bit words, which a block with an odd length can
/// leave half used).
const SLACK: usize = 4;

/// The compression a folder's `typeCompress` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Stored,
    Mszip,
    Quantum { window_bits: u8 },
    Lzx { window_bits: u8 },
}

impl Method {
    /// Parse `typeCompress`: the method in bits 0–3; for Quantum the level
    /// (1–7) in bits 4–7 and the window in bits 8–12; for LZX the window
    /// in bits 8–12 (bits 4–7 zero). Anything else isn't a cabinet's.
    pub(crate) fn parse(type_compress: u16) -> Option<Self> {
        let window = ((type_compress >> 8) & 0x1F) as u8;
        let level = (type_compress >> 4) & 0x0F;
        match type_compress & 0x0F {
            0 => Some(Self::Stored),
            1 => Some(Self::Mszip),
            2 if (1..=7).contains(&level) && (10..=21).contains(&window) && type_compress & 0xE000 == 0 => {
                Some(Self::Quantum { window_bits: window })
            }
            3 if level == 0 && (15..=21).contains(&window) && type_compress & 0xE000 == 0 => {
                Some(Self::Lzx { window_bits: window })
            }
            _ => None,
        }
    }
}

enum Codec {
    Mszip(Mszip),
    Lzx(Box<compcol::lzx::Decoder>),
    Quantum(Box<compcol::quantum::Decoder>),
}

/// One folder's blocks, decoded as they are handed over.
///
/// LZX and Quantum blocks are decoded one block late, when the next
/// block's first bytes are there for the codec's look-ahead (or at
/// [`Folder::finish`]).
pub(crate) struct Folder {
    codec: Codec,
    /// Compressed bytes not yet given to the codec: the rest of the block
    /// waiting to be decoded, then the next block's.
    carry: Vec<u8>,
    /// The block waiting to be decoded: where its bytes end in `carry`,
    /// and its recorded size.
    waiting: Option<(usize, u16)>,
    /// Where decoded bytes go before being forgotten.
    scratch: Vec<u8>,
    /// Blocks decoded in all.
    pub(crate) done: u64,
    /// After an error, the first block that may be at fault.
    blame: u64,
    /// The folder's recorded size (all the blocks to come).
    total: u64,
    produced: u64,
}

impl std::fmt::Debug for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Folder").field("done", &self.done).field("produced", &self.produced).finish()
    }
}

fn fault(e: Error) -> Stop {
    match e {
        Error::Unsupported => Stop::Unsupported,
        Error::OutputLimitExceeded => Stop::Budget,
        _ => Stop::Bad,
    }
}

impl Folder {
    /// A decoder for a folder compressed with `method` whose blocks record
    /// `total` bytes in all. Stored data has nothing to decode
    /// ([`Stop::Unsupported`]); a folder too large for the limits is
    /// [`Stop::Budget`].
    pub(crate) fn new(method: Method, total: u64, lim: &Limits) -> Result<Self, Stop> {
        if total > lim.max_out {
            return Err(Stop::Budget);
        }
        let window = |bits: u8| if 1usize << bits > lim.max_window { Err(Stop::Budget) } else { Ok(()) };
        let codec = match method {
            Method::Stored => return Err(Stop::Unsupported),
            Method::Mszip => Codec::Mszip(Mszip::new(lim)),
            Method::Lzx { window_bits } => {
                window(window_bits)?;
                let mut d = Box::new(compcol::lzx::Decoder::new());
                // compcol's own framing: the window, then the size in all.
                let mut head = [window_bits, 0, 0, 0, 0];
                head[1..].copy_from_slice(&u32::try_from(total).map_err(|_| Stop::Budget)?.to_le_bytes());
                let (p, _) = d.decode(&head, &mut []).map_err(fault)?;
                if p.consumed != head.len() {
                    return Err(Stop::Bad);
                }
                Codec::Lzx(d)
            }
            Method::Quantum { window_bits } => {
                window(window_bits)?;
                Codec::Quantum(Box::new(
                    compcol::quantum::Decoder::with_window_bits(u32::from(window_bits)).map_err(fault)?,
                ))
            }
        };
        Ok(Self {
            codec,
            carry: Vec::new(),
            waiting: None,
            scratch: vec![0; usize::from(FRAME)],
            done: 0,
            blame: 0,
            total,
            produced: 0,
        })
    }

    /// The next block: its compressed bytes and recorded size. On an
    /// error, block [`Folder::done`] is the one at fault.
    pub(crate) fn push(&mut self, data: &[u8], size: u16, out: &mut dyn Out) -> Result<(), Stop> {
        if let Codec::Mszip(m) = &mut self.codec {
            let mut inp = Input::slice(data);
            self.produced = self.produced.saturating_add(u64::from(size));
            if self.produced > self.total {
                return Err(Stop::Bad);
            }
            self.blame = self.done;
            m.block(&mut inp, u64::from(size), out)?;
            self.done += 1;
            return Ok(());
        }
        self.carry.extend_from_slice(data);
        if matches!(self.codec, Codec::Quantum(_)) {
            self.carry.push(0xFF);
        }
        if let Some((at, waiting)) = self.waiting.take() {
            // Not the last block: it holds one whole frame.
            self.blame = self.done;
            if waiting != FRAME {
                return Err(Stop::Bad);
            }
            // A frame that stopped short of its block's end only shows in
            // the next one.
            self.blame = self.done.saturating_sub(1);
            self.frame(at, waiting, false, out)?;
        }
        // What is left in `carry` now is this block's.
        self.waiting = Some((self.carry.len(), size));
        Ok(())
    }

    /// After an error, the first block that may be at fault (for LZX and
    /// Quantum, a frame's decoding error may come from the block before).
    pub(crate) fn suspect(&self) -> u64 {
        self.blame
    }

    /// No more blocks: decode the last one, which must bring the folder to
    /// exactly its recorded size.
    pub(crate) fn finish(&mut self, out: &mut dyn Out) -> Result<(), Stop> {
        if let Some((at, size)) = self.waiting.take() {
            self.blame = self.done.saturating_sub(1);
            self.frame(at, size, true, out)?;
        }
        if self.produced != self.total {
            return Err(Stop::Bad);
        }
        Ok(())
    }

    /// Decode one block's frame of `size` bytes from `carry`, whose first
    /// `end` bytes are (the rest of) that block's, and drop what was used.
    fn frame(&mut self, end: usize, size: u16, last: bool, out: &mut dyn Out) -> Result<(), Stop> {
        let size = usize::from(size);
        if self.produced.saturating_add(size as u64) > self.total || size > self.scratch.len() {
            return Err(Stop::Bad);
        }
        let reach = if last { self.carry.len() } else { end.saturating_add(SLACK).min(self.carry.len()) };
        let mut pos = 0usize;
        let mut got = 0usize;
        match &mut self.codec {
            Codec::Mszip(_) => return Err(Stop::Bad),
            Codec::Lzx(d) => {
                while got < size {
                    let room = &mut self.scratch[..size - got];
                    let (p, status) = d.decode(self.carry.get(pos..reach).unwrap_or(&[]), room).map_err(fault)?;
                    if p.written > room.len() {
                        return Err(Stop::Bad);
                    }
                    out.put(&room[..p.written])?;
                    got += p.written;
                    pos = pos.saturating_add(p.consumed).min(reach);
                    if p.consumed == 0 && p.written == 0 || status == Status::StreamEnd && got < size {
                        return Err(Stop::Bad);
                    }
                }
                if !last {
                    let n = d.align_cab_frame(self.carry.get(pos..reach).unwrap_or(&[])).map_err(fault)?;
                    pos = pos.saturating_add(n).min(reach);
                }
                // The codec reads whole words as long as it has room, so a
                // frame that ends where its block does has had all of the
                // block (but perhaps a last odd byte or word handed over
                // with the next): bytes it never asked for were left over.
                if pos.saturating_add(2) < end {
                    return Err(Stop::Bad);
                }
            }
            Codec::Quantum(d) => {
                // Quantum takes all it is handed (it buffers): first the
                // block and its trailer byte, then the look-ahead.
                let mut stage = end.min(reach);
                loop {
                    let room = &mut self.scratch[..size - got];
                    let (p, _) = d.decode(self.carry.get(pos..stage).unwrap_or(&[]), room).map_err(fault)?;
                    if p.written > room.len() {
                        return Err(Stop::Bad);
                    }
                    out.put(&room[..p.written])?;
                    got += p.written;
                    pos = pos.saturating_add(p.consumed).min(stage);
                    if got == size {
                        break;
                    }
                    if p.written == 0 && pos == stage {
                        if stage == reach {
                            return Err(Stop::Bad);
                        }
                        stage = reach;
                    }
                }
            }
        }
        self.produced += size as u64;
        self.done += 1;
        self.carry.drain(..pos);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decomp::Keep;

    #[test]
    fn methods() {
        assert_eq!(Method::parse(0), Some(Method::Stored));
        assert_eq!(Method::parse(1), Some(Method::Mszip));
        assert_eq!(Method::parse(0x1503), Some(Method::Lzx { window_bits: 21 }));
        assert_eq!(Method::parse(0x0F03), Some(Method::Lzx { window_bits: 15 }));
        assert_eq!(Method::parse(0x0E03), None);
        assert_eq!(Method::parse(0x1603), None);
        assert_eq!(Method::parse(0x1213), None);
        assert_eq!(Method::parse(0x1222), Some(Method::Quantum { window_bits: 18 }));
        assert_eq!(Method::parse(0x1202), None);
        assert_eq!(Method::parse(4), None);
    }

    #[test]
    fn mszip_history_carries_over() {
        // Two blocks: "CK" + stored "hello", then "CK" + a fixed-code block
        // copying it (length 5, distance 5).
        let first = [b"CK".as_slice(), &[1, 5, 0, 0xFA, 0xFF], b"hello"].concat();
        // Fixed codes: last=1, type=01; length 5 is code 259 (7 bits
        // 0000011), distance 5 is code 4 (5 bits 00100) plus 1 extra bit 0;
        // end of block 256 (0000000).
        let mut bits: Vec<u8> = vec![1, 1, 0];
        bits.extend([0, 0, 0, 0, 0, 1, 1]);
        bits.extend([0, 0, 1, 0, 0, 0]);
        bits.extend([0; 7]);
        let mut second = b"CK".to_vec();
        for chunk in bits.chunks(8) {
            second.push(chunk.iter().enumerate().fold(0u8, |a, (i, &b)| a | (b << i)));
        }
        let lim = Limits::default();
        let mut f = Folder::new(Method::Mszip, 10, &lim).unwrap();
        let mut keep = Keep { data: Vec::new(), max: 100 };
        f.push(&first, 5, &mut keep).unwrap();
        f.push(&second, 5, &mut keep).unwrap();
        f.finish(&mut keep).unwrap();
        assert_eq!(keep.data, b"hellohello");
        // The second alone reaches back before its start.
        let mut f = Folder::new(Method::Mszip, 5, &lim).unwrap();
        assert_eq!(f.push(&second, 5, &mut keep), Err(Stop::Bad));
        // A wrong recorded size.
        let mut f = Folder::new(Method::Mszip, 10, &lim).unwrap();
        assert_eq!(f.push(&first, 4, &mut keep), Err(Stop::Bad));
        let mut f = Folder::new(Method::Mszip, 12, &lim).unwrap();
        assert_eq!(f.push(&first, 6, &mut keep), Err(Stop::Bad));
        // Bytes after the stream's end.
        let mut f = Folder::new(Method::Mszip, 5, &lim).unwrap();
        assert_eq!(f.push(&[first.as_slice(), &[0]].concat(), 5, &mut keep), Err(Stop::Bad));
    }
}
