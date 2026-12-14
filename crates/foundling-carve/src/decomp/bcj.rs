//! The filters 7z and xz put before LZMA to make programs compress
//! better, undone on the way out: the branch converters for x86 (`E8`/`E9`
//! call and jump targets made absolute), ARM (`BL`), ARM-Thumb (`BL`
//! pairs), ARM64 (`BL` and `ADRP`), PowerPC (`bl`), SPARC (`call`), IA-64
//! (branch slots of a bundle) and RISC-V (`JAL`, and `AUIPC` pairs), and
//! delta (each byte stored as its difference from the one `distance`
//! before). They follow the algorithms 7-Zip and xz document for their
//! branch converters and delta filter (the xz file format specification
//! and xz's filter descriptions). BCJ2, which splits x86 code into four
//! streams, is in [`super::bcj2`].

use super::{Out, Stop};

/// Which filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    X86,
    Arm,
    ArmThumb,
    Arm64,
    Ppc,
    Sparc,
    Ia64,
    RiscV,
    /// Delta, by this distance (1 to 256).
    Delta(usize),
}

/// A filter undone between a decoder and `out`.
pub(crate) struct Filter<'o> {
    kind: Kind,
    out: &'o mut dyn Out,
    /// Bytes held back until enough follow to convert them.
    buf: Vec<u8>,
    ip: u32,
    state: u32,
    hist: [u8; 256],
    n: usize,
}

impl<'o> Filter<'o> {
    /// `start` is the position the converters count from (0 unless the
    /// filter's properties say otherwise).
    pub(crate) fn new(kind: Kind, start: u32, out: &'o mut dyn Out) -> Self {
        Self { kind, out, buf: Vec::new(), ip: start, state: 0, hist: [0; 256], n: 0 }
    }

    /// Hand on what's left: the last few bytes, which no branch can start.
    pub(crate) fn finish(&mut self) -> Result<(), Stop> {
        let r = self.out.put(&self.buf);
        self.buf.clear();
        r
    }
}

impl Out for Filter<'_> {
    fn put(&mut self, data: &[u8]) -> Result<(), Stop> {
        match self.kind {
            Kind::Delta(dist) => {
                let mut v = data.to_vec();
                for b in &mut v {
                    *b = b.wrapping_add(self.hist[self.n.wrapping_sub(dist) & 0xFF]);
                    self.hist[self.n & 0xFF] = *b;
                    self.n = self.n.wrapping_add(1);
                }
                self.out.put(&v)
            }
            kind => {
                self.buf.extend_from_slice(data);
                let done = match kind {
                    Kind::X86 => x86(&mut self.buf, self.ip, &mut self.state),
                    Kind::Arm => arm(&mut self.buf, self.ip),
                    Kind::ArmThumb => arm_thumb(&mut self.buf, self.ip),
                    Kind::Arm64 => arm64(&mut self.buf, self.ip),
                    Kind::Ppc => ppc(&mut self.buf, self.ip),
                    Kind::Sparc => sparc(&mut self.buf, self.ip),
                    Kind::Ia64 => ia64(&mut self.buf, self.ip),
                    // (Delta is undone above.)
                    Kind::RiscV | Kind::Delta(_) => riscv(&mut self.buf, self.ip),
                };
                self.ip = self.ip.wrapping_add(done as u32);
                let r = self.out.put(&self.buf[..done]);
                self.buf.drain(..done);
                r
            }
        }
    }
}

impl Kind {
    /// The filter xz's filter ID `id` names (with its properties), or
    /// 7z's method ID: the short form (the same numbers as xz's) or the
    /// long `03 03 …` form.
    pub(crate) fn from_id(id: &[u8], props: &[u8]) -> Option<(Self, u32)> {
        let start = || match props {
            [] => Some(0),
            [a, b, c, d] => Some(u32::from_le_bytes([*a, *b, *c, *d])),
            _ => None,
        };
        let kind = match id {
            [3] => {
                return match props {
                    [d] => Some((Self::Delta(usize::from(*d) + 1), 0)),
                    _ => None,
                };
            }
            [4] | [3, 3, 1, 3] => Self::X86,
            [5] | [3, 3, 2, 5] => Self::Ppc,
            [6] | [3, 3, 4, 1] => Self::Ia64,
            [7] | [3, 3, 5, 1] => Self::Arm,
            [8] | [3, 3, 7, 1] => Self::ArmThumb,
            [9] | [3, 3, 8, 5] => Self::Sparc,
            [0x0A] => Self::Arm64,
            [0x0B] => Self::RiscV,
            _ => return None,
        };
        Some((kind, start()?))
    }
}

/// Run a decoder (`run`, which writes to the `Out` it's given) with the
/// `filters` undone on its output on the way to `out`, outermost first
/// (the order xz and 7z list them in: the first is the one applied
/// first when the data was made). What `run` returns is handed back.
pub(crate) fn through(
    filters: &[(Kind, u32)],
    out: &mut dyn Out,
    run: &mut dyn FnMut(&mut dyn Out) -> Result<u64, Stop>,
) -> Result<u64, Stop> {
    match filters.split_first() {
        None => run(out),
        Some((&(kind, start), rest)) => {
            let mut f = Filter::new(kind, start, out);
            through(rest, &mut f, run).and_then(|n| f.finish().map(|()| n))
        }
    }
}

/// Undo BCJ x86 on `data`, which starts at position `ip`: how many bytes
/// are final (the rest wait for more).
fn x86(data: &mut [u8], ip: u32, state: &mut u32) -> usize {
    const ALLOWED: [bool; 8] = [true, true, true, false, true, false, false, false];
    const BIT: [usize; 8] = [0, 1, 2, 2, 3, 3, 3, 3];
    let test = |b: u8| b == 0 || b == 0xFF;
    let size = data.len();
    if size < 5 {
        return 0;
    }
    let ip = ip.wrapping_add(5);
    let limit = size - 4;
    let mut pos = 0usize;
    let mut prev_pos = usize::MAX;
    let mut mask = *state & 7;
    loop {
        while pos < limit && data[pos] & 0xFE != 0xE8 {
            pos += 1;
        }
        if pos >= limit {
            break;
        }
        let d = pos.wrapping_sub(prev_pos);
        if d > 3 {
            mask = 0;
        } else {
            mask = (mask << (d - 1)) & 7;
            if mask != 0 {
                let b = data[pos + 4 - BIT[mask as usize]];
                if !ALLOWED[mask as usize] || test(b) {
                    prev_pos = pos;
                    mask = ((mask << 1) & 7) | 1;
                    pos += 1;
                    continue;
                }
            }
        }
        prev_pos = pos;
        if test(data[pos + 4]) {
            let mut src = u32::from_le_bytes([data[pos + 1], data[pos + 2], data[pos + 3], data[pos + 4]]);
            let mut dest;
            loop {
                dest = src.wrapping_sub(ip.wrapping_add(pos as u32));
                if mask == 0 {
                    break;
                }
                let index = BIT[mask as usize] * 8;
                if !test((dest >> (24 - index)) as u8) {
                    break;
                }
                src = dest ^ ((1u32 << (32 - index)) - 1);
            }
            data[pos + 4] = !(((dest >> 24) & 1).wrapping_sub(1)) as u8;
            data[pos + 3] = (dest >> 16) as u8;
            data[pos + 2] = (dest >> 8) as u8;
            data[pos + 1] = dest as u8;
            pos += 5;
        } else {
            mask = ((mask << 1) & 7) | 1;
            pos += 1;
        }
    }
    let d = pos.wrapping_sub(prev_pos);
    *state = if d > 3 { 0 } else { (mask << (d - 1)) & 7 };
    pos
}

/// Undo BCJ ARM (`BL` instructions, 4-byte aligned) on `data`, which
/// starts at position `ip`: how many bytes are final.
fn arm(data: &mut [u8], ip: u32) -> usize {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i + 3] == 0xEB {
            let src = (u32::from(data[i + 2]) << 16 | u32::from(data[i + 1]) << 8 | u32::from(data[i])) << 2;
            let dest = src.wrapping_sub(ip.wrapping_add(i as u32).wrapping_add(8)) >> 2;
            data[i + 2] = (dest >> 16) as u8;
            data[i + 1] = (dest >> 8) as u8;
            data[i] = dest as u8;
        }
        i += 4;
    }
    i
}

/// Undo BCJ ARM-Thumb (`BL` as two 16-bit halves, 2-byte aligned).
fn arm_thumb(data: &mut [u8], ip: u32) -> usize {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i + 1] & 0xF8 == 0xF0 && data[i + 3] & 0xF8 == 0xF8 {
            let src = ((u32::from(data[i + 1]) & 7) << 19
                | u32::from(data[i]) << 11
                | (u32::from(data[i + 3]) & 7) << 8
                | u32::from(data[i + 2]))
                << 1;
            let dest = src.wrapping_sub(ip.wrapping_add(i as u32).wrapping_add(4)) >> 1;
            data[i + 1] = 0xF0 | ((dest >> 19) & 7) as u8;
            data[i] = (dest >> 11) as u8;
            data[i + 3] = 0xF8 | ((dest >> 8) & 7) as u8;
            data[i + 2] = dest as u8;
            i += 4;
        } else {
            i += 2;
        }
    }
    i
}

/// Undo BCJ ARM64 (`BL` targets, and `ADRP` pages within ±512 MiB).
fn arm64(data: &mut [u8], ip: u32) -> usize {
    let mut i = 0;
    while i + 4 <= data.len() {
        let pc = ip.wrapping_add(i as u32);
        let mut ins = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        if ins >> 26 == 0x25 {
            let src = ins;
            ins = 0x9400_0000 | (src.wrapping_sub(pc >> 2) & 0x03FF_FFFF);
            data[i..i + 4].copy_from_slice(&ins.to_le_bytes());
        } else if ins & 0x9F00_0000 == 0x9000_0000 {
            let src = ((ins >> 29) & 3) | ((ins >> 3) & 0x001F_FFFC);
            if src.wrapping_add(0x0002_0000) & 0x001C_0000 == 0 {
                let dest = src.wrapping_sub(pc >> 12);
                ins &= 0x9000_001F;
                ins |= (dest & 3) << 29;
                ins |= (dest & 0x0003_FFFC) << 3;
                ins |= 0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000;
                data[i..i + 4].copy_from_slice(&ins.to_le_bytes());
            }
        }
        i += 4;
    }
    i
}

/// Undo BCJ PowerPC (big-endian `bl`: opcode 18 with AA=0, LK=1).
fn ppc(data: &mut [u8], ip: u32) -> usize {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] >> 2 == 0x12 && data[i + 3] & 3 == 1 {
            let src = (u32::from(data[i]) & 3) << 24
                | u32::from(data[i + 1]) << 16
                | u32::from(data[i + 2]) << 8
                | (u32::from(data[i + 3]) & !3);
            let dest = src.wrapping_sub(ip.wrapping_add(i as u32));
            data[i] = 0x48 | ((dest >> 24) & 3) as u8;
            data[i + 1] = (dest >> 16) as u8;
            data[i + 2] = (dest >> 8) as u8;
            data[i + 3] = (data[i + 3] & 3) | dest as u8;
        }
        i += 4;
    }
    i
}

/// Undo BCJ SPARC (`call` with a target within ±16 MiB).
fn sparc(data: &mut [u8], ip: u32) -> usize {
    let mut i = 0;
    while i + 4 <= data.len() {
        if (data[i] == 0x40 && data[i + 1] & 0xC0 == 0) || (data[i] == 0x7F && data[i + 1] & 0xC0 == 0xC0) {
            let src = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) << 2;
            let dest = src.wrapping_sub(ip.wrapping_add(i as u32)) >> 2;
            let dest = ((0u32.wrapping_sub((dest >> 22) & 1) << 22) & 0x3FFF_FFFF) | (dest & 0x003F_FFFF) | 0x4000_0000;
            data[i..i + 4].copy_from_slice(&dest.to_be_bytes());
        }
        i += 4;
    }
    i
}

/// Undo BCJ IA-64: in each 16-byte bundle, the slots the template marks
/// as branches whose opcode is `IP-relative call`/branch.
fn ia64(data: &mut [u8], ip: u32) -> usize {
    const BRANCH: [u32; 32] =
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 6, 6, 0, 0, 7, 7, 4, 4, 0, 0, 4, 4, 0, 0];
    let mut i = 0;
    while i + 16 <= data.len() {
        let mask = BRANCH[usize::from(data[i] & 0x1F)];
        let mut bit_pos = 5usize;
        for slot in 0..3 {
            if (mask >> slot) & 1 != 0 {
                let byte_pos = bit_pos >> 3;
                let bit_res = bit_pos & 7;
                let mut ins = 0u64;
                for j in 0..6 {
                    ins |= u64::from(data[i + j + byte_pos]) << (8 * j);
                }
                let mut norm = ins >> bit_res;
                if (norm >> 37) & 0xF == 0x5 && (norm >> 9) & 0x7 == 0 {
                    let mut src = ((norm >> 13) & 0xF_FFFF) as u32;
                    src |= (((norm >> 36) & 1) as u32) << 20;
                    src <<= 4;
                    let dest = src.wrapping_sub(ip.wrapping_add(i as u32)) >> 4;
                    norm &= !(0x8F_FFFFu64 << 13);
                    norm |= u64::from(dest & 0xF_FFFF) << 13;
                    norm |= u64::from(dest & 0x10_0000) << (36 - 20);
                    ins &= (1u64 << bit_res) - 1;
                    ins |= norm << bit_res;
                    for j in 0..6 {
                        data[i + j + byte_pos] = (ins >> (8 * j)) as u8;
                    }
                }
            }
            bit_pos += 41;
        }
        i += 16;
    }
    i
}

/// Undo BCJ RISC-V (`JAL` with rd x1 or x5, and `AUIPC` paired with the
/// instruction after it), 2-byte aligned for compressed instructions.
fn riscv(data: &mut [u8], ip: u32) -> usize {
    let le = |d: &[u8], at: usize| u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]);
    let be = |d: &[u8], at: usize| u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]);
    if data.len() < 8 {
        return 0;
    }
    let last = data.len() - 8;
    let mut i = 0;
    while i <= last {
        let mut ins = u32::from(data[i]);
        if ins == 0xEF {
            let b1 = u32::from(data[i + 1]);
            if b1 & 0x0D != 0 {
                i += 2;
                continue;
            }
            let (b2, b3) = (u32::from(data[i + 2]), u32::from(data[i + 3]));
            let pc = ip.wrapping_add(i as u32);
            let addr = (((b1 & 0xF0) << 13) | (b2 << 9) | (b3 << 1)).wrapping_sub(pc);
            data[i + 1] = ((b1 & 0x0F) | ((addr >> 8) & 0xF0)) as u8;
            data[i + 2] = (((addr >> 16) & 0x0F) | ((addr >> 7) & 0x10) | ((addr << 4) & 0xE0)) as u8;
            data[i + 3] = (((addr >> 4) & 0x7F) | ((addr >> 13) & 0x80)) as u8;
            i += 4;
        } else if ins & 0x7F == 0x17 {
            ins = le(data, i);
            let ins2;
            if ins & 0xE80 != 0 {
                // rd isn't x0 or x2: either a plain pair the encoder left,
                // or one it disguised.
                let next = le(data, i + 4);
                if ((ins << 8) ^ next.wrapping_sub(3)) & 0xF_8003 != 0 {
                    i += 6;
                    continue;
                }
                let addr = (ins & 0xFFFF_F000).wrapping_add(next >> 20);
                ins = 0x17 | (2 << 7) | (next << 12);
                ins2 = addr;
            } else {
                let rs1 = ins >> 27;
                if (ins.wrapping_sub(0x3117) << 18) >= (rs1 & 0x1D) {
                    i += 4;
                    continue;
                }
                let addr = be(data, i + 4).wrapping_sub(ip.wrapping_add(i as u32));
                ins2 = (ins >> 12) | (addr << 20);
                ins = 0x17 | (rs1 << 7) | (addr.wrapping_add(0x800) & 0xFFFF_F000);
            }
            data[i..i + 4].copy_from_slice(&ins.to_le_bytes());
            data[i + 4..i + 8].copy_from_slice(&ins2.to_le_bytes());
            i += 8;
        } else {
            i += 2;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decomp::Keep;

    fn undo(kind: Kind, data: &[u8], pieces: usize) -> Vec<u8> {
        let mut keep = Keep { data: Vec::new(), max: usize::MAX };
        let mut f = Filter::new(kind, 0, &mut keep);
        for c in data.chunks(pieces) {
            f.put(c).unwrap();
        }
        f.finish().unwrap();
        keep.data
    }

    #[test]
    fn x86_calls_become_relative() {
        // A call at 16 to absolute 0x1000 is stored as 0x1000; undone it's
        // 0x1000 - (16 + 5).
        let mut data = vec![0x90u8; 32];
        data[16] = 0xE8;
        data[17..21].copy_from_slice(&0x1000u32.to_le_bytes());
        let mut want = data.clone();
        want[17..21].copy_from_slice(&(0x1000u32 - 21).to_le_bytes());
        for pieces in [1, 3, 7, 64] {
            assert_eq!(undo(Kind::X86, &data, pieces), want, "{pieces}");
        }
    }

    #[test]
    fn arm_branches_and_delta() {
        let mut data = vec![0u8; 16];
        data[8..12].copy_from_slice(&[0x10, 0, 0, 0xEB]);
        let mut want = data.clone();
        let rel = ((0x10u32 << 2) - (8 + 8)) >> 2;
        want[8..11].copy_from_slice(&rel.to_le_bytes()[..3]);
        assert_eq!(undo(Kind::Arm, &data, 5), want);
        assert_eq!(undo(Kind::Delta(2), &[1, 2, 1, 1, 1, 1], 4), vec![1, 2, 2, 3, 3, 4]);
    }
}
