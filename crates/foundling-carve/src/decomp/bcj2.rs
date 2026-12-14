//! BCJ2, 7-Zip's x86 branch converter that splits code into four
//! streams: the main stream with call (`E8`) and jump (`E9`, `0F 8x`)
//! targets taken out, the call and jump targets (big-endian absolute
//! addresses), and a range-coded stream of one bit per such opcode saying
//! whether it was converted. Undone as the main stream's bytes come, from
//! the algorithm as 7-Zip documents it (the bit coder is LZMA's).

use super::{Input, Out, Stop};

/// BCJ2 put back together as the main stream's bytes come.
pub(crate) struct Bcj2<'o, 'a> {
    out: &'o mut dyn Out,
    pub(crate) call: Vec<u8>,
    pub(crate) ci: usize,
    pub(crate) jump: Vec<u8>,
    pub(crate) ji: usize,
    pub(crate) rc: Input<'a>,
    range: u32,
    code: u32,
    /// For `E8` after each byte value, for `E9`, and for `0F 8x`.
    probs: [u16; 258],
    prev: u8,
    pub(crate) written: u64,
    size: u64,
    /// A fault of BCJ2's own (not the main stream's decoder).
    pub(crate) err: Option<Stop>,
    buf: Vec<u8>,
}

impl<'o, 'a> Bcj2<'o, 'a> {
    pub(crate) fn new(
        out: &'o mut dyn Out,
        call: Vec<u8>,
        jump: Vec<u8>,
        mut rc: Input<'a>,
        size: u64,
    ) -> Result<Self, Stop> {
        let mut code = 0u32;
        for _ in 0..5 {
            code = code << 8 | u32::from(rc.byte()?);
        }
        Ok(Self {
            out,
            call,
            ci: 0,
            jump,
            ji: 0,
            rc,
            range: 0xFFFF_FFFF,
            code,
            probs: [1024; 258],
            prev: 0,
            written: 0,
            size,
            err: None,
            buf: Vec::new(),
        })
    }

    /// One bit with probability `probs[k]` (LZMA's binary coder).
    fn bit(&mut self, k: usize) -> Result<bool, Stop> {
        let p = u32::from(self.probs[k]);
        let bound = (self.range >> 11) * p;
        let one = if self.code < bound {
            self.range = bound;
            self.probs[k] = (p + ((2048 - p) >> 5)) as u16;
            false
        } else {
            self.range -= bound;
            self.code -= bound;
            self.probs[k] = (p - (p >> 5)) as u16;
            true
        };
        if self.range < 1 << 24 {
            self.range <<= 8;
            self.code = self.code << 8 | u32::from(self.rc.byte()?);
        }
        Ok(one)
    }

    fn emit(&mut self, b: u8) -> bool {
        if self.written >= self.size {
            return false;
        }
        self.buf.push(b);
        self.written += 1;
        true
    }

    fn byte(&mut self, b: u8) -> Result<(), Stop> {
        if !self.emit(b) {
            return Err(Stop::Bad);
        }
        let jcc = self.prev == 0x0F && b & 0xF0 == 0x80;
        if b & 0xFE != 0xE8 && !jcc || self.written == self.size {
            self.prev = b;
            return Ok(());
        }
        let k = match b {
            0xE8 => usize::from(self.prev),
            0xE9 => 256,
            _ => 257,
        };
        if !self.bit(k)? {
            self.prev = b;
            return Ok(());
        }
        let (v, i) = if b == 0xE8 { (&self.call, &mut self.ci) } else { (&self.jump, &mut self.ji) };
        let a = v.get(*i..i.saturating_add(4)).ok_or(Stop::Bad)?;
        let src = u32::from_be_bytes([a[0], a[1], a[2], a[3]]);
        *i += 4;
        let dest = src.wrapping_sub((self.written as u32).wrapping_add(4));
        for d in dest.to_le_bytes() {
            if !self.emit(d) {
                break;
            }
        }
        self.prev = (dest >> 24) as u8;
        Ok(())
    }
}

impl Out for Bcj2<'_, '_> {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        for &b in data {
            if let Err(e) = self.byte(b) {
                self.err = Some(e);
                return Err(e);
            }
        }
        let r = self.out.put(&self.buf);
        self.buf.clear();
        r
    }
}

#[cfg(test)]
mod tests {
    use crate::decomp::bcj2;

    #[test]
    fn calls_are_put_back_when_the_bit_says_so() {
        // A range coder whose code is all ones decodes a 1 first: the
        // call at 2 is converted, its absolute target 0x1000 taken from
        // the call stream and made relative to the byte after it.
        let main = [0x90, 0x90, 0xE8, 0x90];
        let call = 0x1000u32.to_be_bytes();
        let d = bcj2(&main, &call, &[], &[0, 0xFF, 0xFF, 0xFF, 0xFF], 8);
        assert_eq!(d.stop, None, "{d:?}");
        let mut want = vec![0x90, 0x90, 0xE8];
        want.extend((0x1000u32 - 7).to_le_bytes());
        want.push(0x90);
        assert_eq!((d.produced, d.crc32), (8, crc32fast::hash(&want)));
        // A code of zeros decodes a 0: left as it is, and then the call
        // stream isn't used up, which is damage.
        assert!(bcj2(&main, &call, &[], &[0; 5], 4).stop.is_some());
        assert_eq!(bcj2(&main, &[], &[], &[0; 5], 4).stop, None);
        // Too few bytes for the range coder.
        assert!(bcj2(&main, &[], &[], &[0; 2], 4).stop.is_some());
    }
}
