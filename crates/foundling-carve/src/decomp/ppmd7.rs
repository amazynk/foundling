//! PPMd variant H (Dmitry Shkarin's PPMd var.H, 2001) as 7z uses it
//! (method `03 04 01`): a context model of up to 64 orders over a
//! fixed-size memory arena, coded with 7z's range coder (the LZMA-style
//! one: a leading zero byte, then 32-bit `code`/`range`).
//!
//! The decoder must repeat the encoder's model exactly, down to how its
//! sub-allocator hands out and glues 12-byte units, because running out
//! of memory restarts the model and that moment must match. So the arena
//! is a byte vector addressed by 32-bit offsets, laid out as the
//! algorithm describes (contexts and state lists in 12-byte units, the
//! text area growing up from the bottom), and every read and write is
//! bounds-checked: a fault (which a correct model never makes) turns into
//! [`Stop::Bad`], never a panic.
//!
//! Written from the published descriptions of PPMd var.H (Shkarin's
//! papers and the method notes 7-Zip documents); no outside code was
//! copied.

use std::cell::Cell;

use super::{Input, Limits, Out, Stop};

pub(super) const UNIT: u32 = 12;
pub(super) const MAX_FREQ: u32 = 124;
pub(super) const INT_BITS: u32 = 7;
pub(super) const PERIOD_BITS: u32 = 7;
pub(super) const BIN_SCALE: u32 = 1 << (INT_BITS + PERIOD_BITS);
pub(super) const NUM_INDEXES: usize = 38;
pub(super) const INIT_BIN_ESC: [u16; 8] = [0x3CDD, 0x1F3F, 0x59BF, 0x48F3, 0x64A1, 0x5ABC, 0x6632, 0x6051];
pub(super) const EXP_ESCAPE: [u8; 16] = [25, 14, 9, 7, 5, 5, 4, 4, 4, 3, 3, 3, 2, 2, 2, 2];
const MAX_ORDER: u32 = 64;
/// The smallest memory 7-Zip accepts for PPMd.
pub(super) const MIN_MEM: u32 = 1 << 11;
/// The largest memory 7-Zip accepts for PPMd.
pub(super) const MAX_MEM: u32 = 0xFFFF_FFFF - 12 * 3;

/// The model's memory: bytes addressed by 32-bit offsets. Out-of-range
/// access reads 0 and is remembered as a fault.
pub(super) struct Mem {
    b: Vec<u8>,
    fault: Cell<bool>,
}

impl Mem {
    pub(super) fn new(len: usize) -> Self {
        Self { b: vec![0; len], fault: Cell::new(false) }
    }
    pub(super) fn fault(&self) -> bool {
        self.fault.get()
    }
    pub(super) fn set_fault(&self) {
        self.fault.set(true);
    }
    #[inline]
    fn slot<const N: usize>(&self, at: u32) -> Option<[u8; N]> {
        let a = at as usize;
        match self.b.get(a..a + N) {
            Some(s) => s.try_into().ok(),
            None => {
                self.fault.set(true);
                None
            }
        }
    }
    #[inline]
    fn put<const N: usize>(&mut self, at: u32, v: [u8; N]) {
        let a = at as usize;
        match self.b.get_mut(a..a + N) {
            Some(s) => s.copy_from_slice(&v),
            None => self.fault.set(true),
        }
    }
    #[inline]
    pub(super) fn u8(&self, at: u32) -> u8 {
        self.slot::<1>(at).map_or(0, |b| b[0])
    }
    #[inline]
    pub(super) fn u16(&self, at: u32) -> u16 {
        self.slot::<2>(at).map_or(0, u16::from_le_bytes)
    }
    #[inline]
    pub(super) fn u32(&self, at: u32) -> u32 {
        self.slot::<4>(at).map_or(0, u32::from_le_bytes)
    }
    #[inline]
    pub(super) fn set_u8(&mut self, at: u32, v: u8) {
        self.put(at, [v]);
    }
    #[inline]
    pub(super) fn set_u16(&mut self, at: u32, v: u16) {
        self.put(at, v.to_le_bytes());
    }
    #[inline]
    pub(super) fn set_u32(&mut self, at: u32, v: u32) {
        self.put(at, v.to_le_bytes());
    }
    /// A 6-byte state.
    pub(super) fn state(&self, at: u32) -> [u8; 6] {
        self.slot::<6>(at).unwrap_or([0; 6])
    }
    pub(super) fn set_state(&mut self, at: u32, v: [u8; 6]) {
        self.put(at, v);
    }
    /// Copy `len` bytes from `src` to `dst` (the regions don't overlap).
    pub(super) fn copy(&mut self, dst: u32, src: u32, len: u32) {
        let (d, s, n) = (dst as usize, src as usize, len as usize);
        if s.checked_add(n).is_some_and(|e| e <= self.b.len()) && d.checked_add(n).is_some_and(|e| e <= self.b.len()) {
            self.b.copy_within(s..s + n, d);
        } else {
            self.fault.set(true);
        }
    }
}

/// A secondary escape estimation context.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct See {
    pub(super) summ: u16,
    pub(super) shift: u8,
    pub(super) count: u8,
}

impl See {
    pub(super) fn update(&mut self) {
        if u32::from(self.shift) < PERIOD_BITS {
            self.count = self.count.wrapping_sub(1);
            if self.count == 0 {
                self.summ = self.summ.wrapping_shl(1);
                self.count = (3u32 << self.shift) as u8;
                self.shift += 1;
            }
        }
    }
    /// Take the mean out of the sum: the escape frequency.
    pub(super) fn mean(&mut self) -> u32 {
        let r = u32::from(self.summ >> self.shift);
        self.summ = self.summ.wrapping_sub(r as u16);
        r + u32::from(r == 0)
    }
}

pub(super) fn get_mean(prob: u16) -> u16 {
    ((u32::from(prob) + (1 << (PERIOD_BITS - 2))) >> PERIOD_BITS) as u16
}

/// The sub-allocator's size tables (shared with variant I).
pub(super) struct Tables {
    pub(super) i2u: [u8; NUM_INDEXES],
    pub(super) u2i: [u8; 128],
}

impl Tables {
    pub(super) fn new() -> Self {
        let mut i2u = [0u8; NUM_INDEXES];
        let mut u2i = [0u8; 128];
        let mut k = 0usize;
        for (i, slot) in i2u.iter_mut().enumerate() {
            let step = if i >= 12 { 4 } else { (i >> 2) + 1 };
            for _ in 0..step {
                u2i[k] = i as u8;
                k += 1;
            }
            *slot = k as u8;
        }
        Self { i2u, u2i }
    }
    /// Units in a block of list `i`.
    #[inline]
    pub(super) fn i2u(&self, i: usize) -> u32 {
        u32::from(self.i2u.get(i).copied().unwrap_or(0))
    }
    /// The list for a block of `nu` units (1 to 128).
    #[inline]
    pub(super) fn u2i(&self, nu: u32) -> usize {
        usize::from(self.u2i.get((nu as usize).wrapping_sub(1)).copied().unwrap_or(NUM_INDEXES as u8 - 1))
    }
}

/// 7z's range decoder for PPMd.
pub(super) struct Range7 {
    range: u32,
    code: u32,
}

impl Range7 {
    pub(super) fn new(inp: &mut Input<'_>) -> Result<Self, Stop> {
        if inp.byte()? != 0 {
            return Err(Stop::Bad);
        }
        let mut code = 0u32;
        for _ in 0..4 {
            code = (code << 8) | u32::from(inp.byte()?);
        }
        if code == u32::MAX {
            return Err(Stop::Bad);
        }
        Ok(Self { range: u32::MAX, code })
    }
    fn threshold(&mut self, total: u32) -> Result<u32, Stop> {
        self.range = self.range.checked_div(total).ok_or(Stop::Bad)?;
        self.code.checked_div(self.range).ok_or(Stop::Bad)
    }
    fn normalize(&mut self, inp: &mut Input<'_>) -> Result<(), Stop> {
        for _ in 0..2 {
            if self.range < 1 << 24 {
                self.code = (self.code << 8) | u32::from(inp.byte()?);
                self.range <<= 8;
            }
        }
        Ok(())
    }
    fn decode(&mut self, inp: &mut Input<'_>, start: u32, size: u32) -> Result<(), Stop> {
        self.code = self.code.wrapping_sub(start.wrapping_mul(self.range));
        self.range = self.range.wrapping_mul(size);
        self.normalize(inp)
    }
    fn bit(&mut self, inp: &mut Input<'_>, size0: u32, total: u32) -> Result<u32, Stop> {
        let bound = (self.range / total).wrapping_mul(size0);
        let bit = if self.code < bound {
            self.range = bound;
            0
        } else {
            self.code -= bound;
            self.range -= bound;
            1
        };
        self.normalize(inp)?;
        Ok(bit)
    }
    /// Whether the encoder's flush ends here, as 7-Zip checks.
    pub(super) fn finished_ok(&self) -> bool {
        self.code == 0
    }
}

/// What decoding one symbol came to.
pub(super) enum Sym {
    Byte(u8),
    /// The end marker (an escape from the order -1 context).
    End,
}

// Context layout: NumStats u16 @0, SummFreq u16 @2, Stats u32 @4,
// Suffix u32 @8; a one-state context keeps its state at @2.
// State layout: Symbol @0, Freq @1, Successor u32 @2.

/// The PPMd var.H model.
pub(super) struct Model {
    m: Mem,
    t: Tables,
    size: u32,
    align: u32,
    min_ctx: u32,
    max_ctx: u32,
    found: u32,
    order_fall: u32,
    init_esc: u32,
    prev_success: u32,
    max_order: u32,
    hi_bits_flag: u32,
    run_length: i32,
    init_rl: i32,
    glue_count: u32,
    text: u32,
    units_start: u32,
    lo_unit: u32,
    hi_unit: u32,
    free: [u32; NUM_INDEXES],
    ns2indx: [u8; 256],
    ns2bsindx: [u8; 256],
    hb2flag: [u8; 256],
    /// 25 × 16 contexts, then the dummy one.
    see: Vec<See>,
    bin: Vec<[u16; 64]>,
}

const DUMMY: usize = 25 * 16;

impl Model {
    /// A model of `mem` bytes (checked by the caller) and order
    /// `max_order` (2 to 64).
    pub(super) fn new(max_order: u32, mem: u32) -> Self {
        let align = 4 - (mem & 3);
        let len = align as usize + mem as usize + UNIT as usize;
        let mut ns2bsindx = [0u8; 256];
        ns2bsindx[0] = 0;
        ns2bsindx[1] = 2;
        ns2bsindx[2..11].fill(4);
        ns2bsindx[11..].fill(6);
        let mut ns2indx = [0u8; 256];
        let (mut m, mut k) = (3u32, 1u32);
        for (i, v) in ns2indx.iter_mut().enumerate() {
            if i < 3 {
                *v = i as u8;
                continue;
            }
            *v = m as u8;
            k -= 1;
            if k == 0 {
                m += 1;
                k = m - 2;
            }
        }
        let mut hb2flag = [0u8; 256];
        hb2flag[0x40..].fill(8);
        let mut p = Self {
            m: Mem::new(len),
            t: Tables::new(),
            size: mem,
            align,
            min_ctx: 0,
            max_ctx: 0,
            found: 0,
            order_fall: 0,
            init_esc: 0,
            prev_success: 0,
            max_order,
            hi_bits_flag: 0,
            run_length: 0,
            init_rl: 0,
            glue_count: 0,
            text: 0,
            units_start: 0,
            lo_unit: 0,
            hi_unit: 0,
            free: [0; NUM_INDEXES],
            ns2indx,
            ns2bsindx,
            hb2flag,
            see: vec![See::default(); DUMMY + 1],
            bin: vec![[0; 64]; 128],
        };
        p.restart();
        p.see[DUMMY] = See { summ: 0, shift: PERIOD_BITS as u8, count: 64 };
        p
    }

    pub(super) fn fault(&self) -> bool {
        self.m.fault()
    }

    // --- field access ---

    fn ns(&self, c: u32) -> u32 {
        u32::from(self.m.u16(c))
    }
    fn set_ns(&mut self, c: u32, v: u32) {
        self.m.set_u16(c, v as u16);
    }
    fn sf(&self, c: u32) -> u32 {
        u32::from(self.m.u16(c.wrapping_add(2)))
    }
    fn set_sf(&mut self, c: u32, v: u32) {
        self.m.set_u16(c.wrapping_add(2), v as u16);
    }
    fn stats(&self, c: u32) -> u32 {
        self.m.u32(c.wrapping_add(4))
    }
    fn set_stats(&mut self, c: u32, v: u32) {
        self.m.set_u32(c.wrapping_add(4), v);
    }
    fn suffix(&self, c: u32) -> u32 {
        self.m.u32(c.wrapping_add(8))
    }
    fn set_suffix(&mut self, c: u32, v: u32) {
        self.m.set_u32(c.wrapping_add(8), v);
    }
    fn sym(&self, s: u32) -> u8 {
        self.m.u8(s)
    }
    fn freq(&self, s: u32) -> u32 {
        u32::from(self.m.u8(s.wrapping_add(1)))
    }
    fn set_freq(&mut self, s: u32, v: u32) {
        self.m.set_u8(s.wrapping_add(1), v as u8);
    }
    fn succ(&self, s: u32) -> u32 {
        self.m.u32(s.wrapping_add(2))
    }
    fn set_succ(&mut self, s: u32, v: u32) {
        self.m.set_u32(s.wrapping_add(2), v);
    }
    fn swap_states(&mut self, a: u32, b: u32) {
        let (x, y) = (self.m.state(a), self.m.state(b));
        self.m.set_state(a, y);
        self.m.set_state(b, x);
    }
    /// The state for `sym` among `c`'s (more than one).
    fn find(&self, c: u32, sym: u8) -> u32 {
        let mut s = self.stats(c);
        for _ in 0..self.ns(c) {
            if self.sym(s) == sym {
                return s;
            }
            s = s.wrapping_add(6);
        }
        self.m.set_fault();
        self.stats(c)
    }

    // --- the sub-allocator ---

    fn insert_node(&mut self, node: u32, i: usize) {
        self.m.set_u32(node, self.free[i]);
        self.free[i] = node;
    }
    fn remove_node(&mut self, i: usize) -> u32 {
        let node = self.free[i];
        self.free[i] = self.m.u32(node);
        node
    }
    fn split_block(&mut self, ptr: u32, old: usize, new: usize) {
        let nu = self.t.i2u(old).wrapping_sub(self.t.i2u(new));
        let ptr = ptr.wrapping_add(self.t.i2u(new).wrapping_mul(UNIT));
        let mut i = self.t.u2i(nu);
        if self.t.i2u(i) != nu {
            i -= 1;
            let k = self.t.i2u(i);
            self.insert_node(ptr.wrapping_add(k * UNIT), (nu.wrapping_sub(k).wrapping_sub(1)) as usize);
        }
        self.insert_node(ptr, i);
    }
    fn glue_free_blocks(&mut self) {
        // Nodes: Stamp u16 @0, NU u16 @2, Next u32 @4, Prev u32 @8.
        let head = self.align.wrapping_add(self.size);
        let mut n = head;
        self.glue_count = 255;
        // A doubly-linked list of every free block.
        for i in 0..NUM_INDEXES {
            let nu = self.t.i2u(i) as u16;
            let mut next = self.free[i];
            self.free[i] = 0;
            let mut guard = 0u32;
            while next != 0 {
                let node = next;
                self.m.set_u32(node.wrapping_add(4), n);
                self.m.set_u32(n.wrapping_add(8), next);
                n = next;
                next = self.m.u32(node);
                self.m.set_u16(node, 0);
                self.m.set_u16(node.wrapping_add(2), nu);
                guard += 1;
                if guard > self.size / UNIT + 1 || self.m.fault() {
                    self.m.set_fault();
                    return;
                }
            }
        }
        self.m.set_u16(head, 1);
        self.m.set_u32(head.wrapping_add(4), n);
        self.m.set_u32(n.wrapping_add(8), head);
        if self.lo_unit != self.hi_unit {
            self.m.set_u16(self.lo_unit, 1);
        }
        // Glue neighbours.
        let limit = self.size / UNIT + 2;
        let mut steps = 0u32;
        while n != head {
            let node = n;
            let mut nu = u32::from(self.m.u16(node.wrapping_add(2)));
            loop {
                let node2 = node.wrapping_add(nu.wrapping_mul(UNIT));
                nu = nu.wrapping_add(u32::from(self.m.u16(node2.wrapping_add(2))));
                if self.m.u16(node2) != 0 || nu >= 0x10000 || self.m.fault() {
                    break;
                }
                let prev2 = self.m.u32(node2.wrapping_add(8));
                let next2 = self.m.u32(node2.wrapping_add(4));
                self.m.set_u32(prev2.wrapping_add(4), next2);
                self.m.set_u32(next2.wrapping_add(8), prev2);
                self.m.set_u16(node.wrapping_add(2), nu as u16);
            }
            n = self.m.u32(node.wrapping_add(4));
            steps += 1;
            if steps > limit || self.m.fault() {
                self.m.set_fault();
                return;
            }
        }
        // Back into the lists.
        n = self.m.u32(head.wrapping_add(4));
        steps = 0;
        while n != head {
            let mut node = n;
            let next = self.m.u32(node.wrapping_add(4));
            let mut nu = u32::from(self.m.u16(node.wrapping_add(2)));
            while nu > 128 {
                self.insert_node(node, NUM_INDEXES - 1);
                nu -= 128;
                node = node.wrapping_add(128 * UNIT);
            }
            let mut i = self.t.u2i(nu);
            if self.t.i2u(i) != nu {
                i -= 1;
                let k = self.t.i2u(i);
                self.insert_node(node.wrapping_add(k * UNIT), (nu - k - 1) as usize);
            }
            self.insert_node(node, i);
            n = next;
            steps += 1;
            if steps > limit || self.m.fault() {
                self.m.set_fault();
                return;
            }
        }
    }
    fn alloc_units_rare(&mut self, indx: usize) -> Option<u32> {
        if self.glue_count == 0 {
            self.glue_free_blocks();
            if self.free[indx] != 0 {
                return Some(self.remove_node(indx));
            }
        }
        let mut i = indx;
        loop {
            i += 1;
            if i == NUM_INDEXES {
                let bytes = self.t.i2u(indx) * UNIT;
                self.glue_count = self.glue_count.wrapping_sub(1) & 0xFF;
                return if self.units_start.wrapping_sub(self.text) > bytes {
                    self.units_start -= bytes;
                    Some(self.units_start)
                } else {
                    None
                };
            }
            if self.free[i] != 0 {
                break;
            }
        }
        let r = self.remove_node(i);
        self.split_block(r, i, indx);
        Some(r)
    }
    fn alloc_units(&mut self, indx: usize) -> Option<u32> {
        if self.free[indx] != 0 {
            return Some(self.remove_node(indx));
        }
        let bytes = self.t.i2u(indx) * UNIT;
        if bytes <= self.hi_unit.wrapping_sub(self.lo_unit) {
            let r = self.lo_unit;
            self.lo_unit += bytes;
            return Some(r);
        }
        self.alloc_units_rare(indx)
    }
    fn shrink_units(&mut self, old: u32, old_nu: u32, new_nu: u32) -> u32 {
        let i0 = self.t.u2i(old_nu);
        let i1 = self.t.u2i(new_nu);
        if i0 == i1 {
            return old;
        }
        if self.free[i1] != 0 {
            let ptr = self.remove_node(i1);
            self.m.copy(ptr, old, new_nu * UNIT);
            self.insert_node(old, i0);
            return ptr;
        }
        self.split_block(old, i0, i1);
        old
    }

    // --- the model ---

    fn restart(&mut self) {
        self.free = [0; NUM_INDEXES];
        self.text = self.align;
        self.hi_unit = self.text.wrapping_add(self.size);
        self.lo_unit = self.hi_unit - self.size / 8 / UNIT * 7 * UNIT;
        self.units_start = self.lo_unit;
        self.glue_count = 0;

        self.order_fall = self.max_order;
        self.init_rl = -(self.max_order.min(12) as i32) - 1;
        self.run_length = self.init_rl;
        self.prev_success = 0;

        self.hi_unit -= UNIT;
        let c = self.hi_unit;
        self.min_ctx = c;
        self.max_ctx = c;
        self.set_suffix(c, 0);
        self.set_ns(c, 256);
        self.set_sf(c, 257);
        let stats = self.lo_unit;
        self.found = stats;
        self.lo_unit += 128 * UNIT;
        self.set_stats(c, stats);
        for i in 0..256u32 {
            self.m.set_state(stats + i * 6, [i as u8, 1, 0, 0, 0, 0]);
        }
        for (i, row) in self.bin.iter_mut().enumerate() {
            for k in 0..8 {
                let val = (BIN_SCALE - u32::from(INIT_BIN_ESC[k]) / (i as u32 + 2)) as u16;
                for m in (0..64).step_by(8) {
                    row[k + m] = val;
                }
            }
        }
        for i in 0..25 {
            for k in 0..16 {
                let shift = PERIOD_BITS - 4;
                self.see[i * 16 + k] =
                    See { summ: ((5 * i as u32 + 10) << shift) as u16, shift: shift as u8, count: 4 };
            }
        }
    }

    fn create_successors(&mut self, skip: bool) -> Option<u32> {
        let mut c = self.min_ctx;
        let up_branch = self.succ(self.found);
        let fsym = self.sym(self.found);
        let mut ps = [0u32; MAX_ORDER as usize];
        let mut n = 0usize;
        if !skip {
            ps[0] = self.found;
            n = 1;
        }
        while self.suffix(c) != 0 {
            c = self.suffix(c);
            let s = if self.ns(c) != 1 { self.find(c, fsym) } else { c.wrapping_add(2) };
            let succ = self.succ(s);
            if succ != up_branch {
                c = succ;
                if n == 0 {
                    return Some(c);
                }
                break;
            }
            if n >= ps.len() || self.m.fault() {
                self.m.set_fault();
                return Some(c);
            }
            ps[n] = s;
            n += 1;
        }
        let up_sym = self.m.u8(up_branch);
        let up_succ = up_branch.wrapping_add(1);
        let up_freq = if self.ns(c) == 1 {
            self.freq(c.wrapping_add(2))
        } else {
            let s = self.find(c, up_sym);
            let cf = self.freq(s).wrapping_sub(1);
            let s0 = self.sf(c).wrapping_sub(self.ns(c)).wrapping_sub(cf);
            1u32.wrapping_add(if cf.wrapping_mul(2) <= s0 {
                u32::from(cf.wrapping_mul(5) > s0)
            } else {
                let Some(v) = (cf.wrapping_mul(2).wrapping_add(s0.wrapping_mul(3)).wrapping_sub(1))
                    .checked_div(s0.wrapping_mul(2))
                else {
                    self.m.set_fault();
                    return Some(c);
                };
                v
            })
        };
        if n == 0 {
            self.m.set_fault();
            return Some(c);
        }
        let up = {
            let s = up_succ.to_le_bytes();
            [up_sym, up_freq as u8, s[0], s[1], s[2], s[3]]
        };
        while n != 0 {
            let c1 = if self.hi_unit != self.lo_unit {
                self.hi_unit -= UNIT;
                self.hi_unit
            } else if self.free[0] != 0 {
                self.remove_node(0)
            } else {
                self.alloc_units_rare(0)?
            };
            self.set_ns(c1, 1);
            self.m.set_state(c1.wrapping_add(2), up);
            self.set_suffix(c1, c);
            n -= 1;
            self.set_succ(ps[n], c1);
            c = c1;
        }
        Some(c)
    }

    fn update_model(&mut self) {
        if self.update_model_inner().is_none() {
            self.restart();
        }
    }

    /// `None` when memory ran out: the model restarts.
    fn update_model_inner(&mut self) -> Option<()> {
        let fs = self.found;
        let fsym = self.sym(fs);
        let mut f_succ = self.succ(fs);
        if self.freq(fs) < MAX_FREQ / 4 && self.suffix(self.min_ctx) != 0 {
            let c = self.suffix(self.min_ctx);
            if self.ns(c) == 1 {
                let s = c.wrapping_add(2);
                if self.freq(s) < 32 {
                    self.set_freq(s, self.freq(s) + 1);
                }
            } else {
                let mut s = self.stats(c);
                if self.sym(s) != fsym {
                    s = self.find(c, fsym);
                    if s != self.stats(c) && self.freq(s) >= self.freq(s.wrapping_sub(6)) {
                        self.swap_states(s, s.wrapping_sub(6));
                        s = s.wrapping_sub(6);
                    }
                }
                if self.freq(s) < MAX_FREQ - 9 {
                    self.set_freq(s, self.freq(s) + 2);
                    self.set_sf(c, self.sf(c).wrapping_add(2));
                }
            }
        }

        if self.order_fall == 0 {
            let c = self.create_successors(true)?;
            self.min_ctx = c;
            self.max_ctx = c;
            self.set_succ(self.found, c);
            return Some(());
        }

        self.m.set_u8(self.text, fsym);
        self.text = self.text.wrapping_add(1);
        let mut successor = self.text;
        if self.text >= self.units_start {
            return None;
        }

        if f_succ != 0 {
            if f_succ <= successor {
                f_succ = self.create_successors(false)?;
            }
            self.order_fall -= 1;
            if self.order_fall == 0 {
                successor = f_succ;
                if self.max_ctx != self.min_ctx {
                    self.text = self.text.wrapping_sub(1);
                }
            }
        } else {
            self.set_succ(self.found, successor);
            f_succ = self.min_ctx;
        }

        let ns = self.ns(self.min_ctx);
        let ffreq = self.freq(self.found);
        let s0 = self.sf(self.min_ctx).wrapping_sub(ns).wrapping_sub(ffreq.wrapping_sub(1));

        let mut c = self.max_ctx;
        let mut steps = 0;
        while c != self.min_ctx {
            steps += 1;
            if steps > MAX_ORDER + 2 || self.m.fault() {
                self.m.set_fault();
                return Some(());
            }
            let ns1 = self.ns(c);
            if ns1 != 1 {
                if ns1 & 1 == 0 {
                    let old_nu = ns1 >> 1;
                    let i = self.t.u2i(old_nu);
                    if i != self.t.u2i(old_nu + 1) {
                        let ptr = self.alloc_units(i + 1)?;
                        let old = self.stats(c);
                        self.m.copy(ptr, old, old_nu * UNIT);
                        self.insert_node(old, i);
                        self.set_stats(c, ptr);
                    }
                }
                let sf = self.sf(c);
                let add = u32::from(2 * ns1 < ns) + 2 * (u32::from(4 * ns1 <= ns) & u32::from(sf <= 8 * ns1));
                self.set_sf(c, sf.wrapping_add(add));
            } else {
                let s = self.alloc_units(0)?;
                let one = self.m.state(c.wrapping_add(2));
                self.m.set_state(s, one);
                self.set_stats(c, s);
                let f = self.freq(s);
                let f = if f < MAX_FREQ / 4 - 1 { f * 2 } else { MAX_FREQ - 4 };
                self.set_freq(s, f);
                self.set_sf(c, f + self.init_esc + u32::from(ns > 3));
            }
            let sfc = self.sf(c);
            let mut cf = 2u32.wrapping_mul(ffreq).wrapping_mul(sfc.wrapping_add(6));
            let sf = s0.wrapping_add(sfc);
            if cf < sf.wrapping_mul(6) {
                cf = 1 + u32::from(cf > sf) + u32::from(cf >= sf.wrapping_mul(4));
                self.set_sf(c, sfc.wrapping_add(3));
            } else {
                cf = 4
                    + u32::from(cf >= sf.wrapping_mul(9))
                    + u32::from(cf >= sf.wrapping_mul(12))
                    + u32::from(cf >= sf.wrapping_mul(15));
                self.set_sf(c, sfc.wrapping_add(cf));
            }
            let s = self.stats(c).wrapping_add(ns1.wrapping_mul(6));
            let succ = successor.to_le_bytes();
            self.m.set_state(s, [fsym, cf as u8, succ[0], succ[1], succ[2], succ[3]]);
            self.set_ns(c, ns1 + 1);
            c = self.suffix(c);
        }
        self.max_ctx = f_succ;
        self.min_ctx = f_succ;
        Some(())
    }

    fn rescale(&mut self) {
        let mc = self.min_ctx;
        let stats = self.stats(mc);
        let n = self.ns(mc) as usize;
        if n < 2 {
            self.m.set_fault();
            return;
        }
        let mut v: Vec<[u8; 6]> = (0..n).map(|i| self.m.state(stats.wrapping_add(i as u32 * 6))).collect();
        let fi = (self.found.wrapping_sub(stats) / 6) as usize;
        if fi >= n {
            self.m.set_fault();
            return;
        }
        let first = v[fi];
        v.copy_within(0..fi, 1);
        v[0] = first;
        let mut esc = self.sf(mc).wrapping_sub(u32::from(v[0][1]));
        let adder = u32::from(self.order_fall != 0);
        v[0][1] = ((u32::from(v[0][1]) + 4 + adder) >> 1) as u8;
        let mut sum = u32::from(v[0][1]);
        for k in 1..n {
            esc = esc.wrapping_sub(u32::from(v[k][1]));
            v[k][1] = ((u32::from(v[k][1]) + adder) >> 1) as u8;
            sum += u32::from(v[k][1]);
            if v[k][1] > v[k - 1][1] {
                let tmp = v[k];
                let mut j = k;
                while j > 0 && tmp[1] > v[j - 1][1] {
                    v[j] = v[j - 1];
                    j -= 1;
                }
                v[j] = tmp;
            }
        }
        if v[n - 1][1] == 0 {
            let zeros = v.iter().rev().take_while(|s| s[1] == 0).count();
            esc = esc.wrapping_add(zeros as u32);
            let left = n - zeros;
            self.set_ns(mc, left as u32);
            if left == 1 {
                let mut tmp = v[0];
                loop {
                    tmp[1] -= tmp[1] >> 1;
                    esc >>= 1;
                    if esc <= 1 {
                        break;
                    }
                }
                self.insert_node(stats, self.t.u2i(((n + 1) >> 1) as u32));
                self.found = mc.wrapping_add(2);
                self.m.set_state(self.found, tmp);
                return;
            }
            for (i, s) in v.iter().enumerate().take(left) {
                self.m.set_state(stats.wrapping_add(i as u32 * 6), *s);
            }
            let n0 = ((n + 1) >> 1) as u32;
            let n1 = ((left + 1) >> 1) as u32;
            if n0 != n1 {
                let s = self.shrink_units(stats, n0, n1);
                self.set_stats(mc, s);
            }
        } else {
            for (i, s) in v.iter().enumerate() {
                self.m.set_state(stats.wrapping_add(i as u32 * 6), *s);
            }
        }
        self.set_sf(mc, sum.wrapping_add(esc).wrapping_sub(esc >> 1));
        self.found = self.stats(mc);
    }

    fn next_context(&mut self) {
        let c = self.succ(self.found);
        if self.order_fall == 0 && c > self.text {
            self.min_ctx = c;
            self.max_ctx = c;
        } else {
            self.update_model();
        }
    }

    fn update1(&mut self) {
        let s = self.found;
        self.set_freq(s, self.freq(s) + 4);
        self.set_sf(self.min_ctx, self.sf(self.min_ctx).wrapping_add(4));
        let prev = s.wrapping_sub(6);
        if self.freq(s) > self.freq(prev) {
            self.swap_states(s, prev);
            self.found = prev;
            if self.freq(prev) > MAX_FREQ {
                self.rescale();
            }
        }
        self.next_context();
    }

    fn update1_0(&mut self) {
        self.prev_success = u32::from(2 * self.freq(self.found) > self.sf(self.min_ctx));
        self.run_length = self.run_length.wrapping_add(self.prev_success as i32);
        self.set_sf(self.min_ctx, self.sf(self.min_ctx).wrapping_add(4));
        let f = self.freq(self.found) + 4;
        self.set_freq(self.found, f);
        if f > MAX_FREQ {
            self.rescale();
        }
        self.next_context();
    }

    fn update_bin(&mut self) {
        let f = self.freq(self.found);
        self.set_freq(self.found, f + u32::from(f < 128));
        self.prev_success = 1;
        self.run_length = self.run_length.wrapping_add(1);
        self.next_context();
    }

    fn update2(&mut self) {
        let f = self.freq(self.found) + 4;
        self.set_freq(self.found, f);
        self.set_sf(self.min_ctx, self.sf(self.min_ctx).wrapping_add(4));
        if f > MAX_FREQ {
            self.rescale();
        }
        self.run_length = self.init_rl;
        self.update_model();
    }

    fn make_esc_freq(&mut self, num_masked: u32) -> (usize, u32) {
        let mc = self.min_ctx;
        let ns = self.ns(mc);
        if ns != 256 {
            let non_masked = ns.wrapping_sub(num_masked);
            let row = usize::from(self.ns2indx[(non_masked.wrapping_sub(1) & 0xFF) as usize]);
            let suffix_ns = self.ns(self.suffix(mc));
            let col = u32::from(non_masked < suffix_ns.wrapping_sub(ns))
                + 2 * u32::from(self.sf(mc) < 11 * ns)
                + 4 * u32::from(num_masked > non_masked)
                + self.hi_bits_flag;
            let i = (row * 16 + col as usize).min(DUMMY - 1);
            let esc = self.see[i].mean();
            (i, esc)
        } else {
            (DUMMY, 1)
        }
    }

    /// Decode one symbol.
    pub(super) fn decode(&mut self, rc: &mut Range7, inp: &mut Input<'_>) -> Result<Sym, Stop> {
        let mut mask = [true; 256];
        let mc = self.min_ctx;
        if self.ns(mc) != 1 {
            let mut s = self.stats(mc);
            let summ = self.sf(mc);
            let count = rc.threshold(summ)?;
            let mut hi = self.freq(s);
            if count < hi {
                rc.decode(inp, 0, hi)?;
                self.found = s;
                let sym = self.sym(s);
                self.update1_0();
                return Ok(Sym::Byte(sym));
            }
            self.prev_success = 0;
            let n = self.ns(mc);
            for _ in 1..n {
                s = s.wrapping_add(6);
                let f = self.freq(s);
                hi += f;
                if hi > count {
                    rc.decode(inp, hi - f, f)?;
                    self.found = s;
                    let sym = self.sym(s);
                    self.update1();
                    return Ok(Sym::Byte(sym));
                }
            }
            if count >= summ || hi > summ {
                return Err(Stop::Bad);
            }
            self.hi_bits_flag = u32::from(self.hb2flag[usize::from(self.sym(self.found))]);
            rc.decode(inp, hi, summ - hi)?;
            let st = self.stats(mc);
            for i in 0..n {
                mask[usize::from(self.sym(st.wrapping_add(i * 6)))] = false;
            }
        } else {
            let one = mc.wrapping_add(2);
            let freq = self.freq(one);
            let suffix_ns = self.ns(self.suffix(mc));
            self.hi_bits_flag = u32::from(self.hb2flag[usize::from(self.sym(self.found))]);
            let row = (freq.wrapping_sub(1) as usize).min(127);
            let col = self.prev_success
                + u32::from(self.ns2bsindx[(suffix_ns.wrapping_sub(1) & 0xFF) as usize])
                + self.hi_bits_flag
                + 2 * u32::from(self.hb2flag[usize::from(self.sym(one))])
                + ((self.run_length >> 26) & 0x20) as u32;
            let col = (col as usize).min(63);
            let prob = self.bin[row][col];
            if rc.bit(inp, u32::from(prob), BIN_SCALE)? == 0 {
                self.bin[row][col] = prob.wrapping_add((1 << INT_BITS) as u16).wrapping_sub(get_mean(prob));
                self.found = one;
                let sym = self.sym(one);
                self.update_bin();
                return Ok(Sym::Byte(sym));
            }
            let prob = prob.wrapping_sub(get_mean(prob));
            self.bin[row][col] = prob;
            self.init_esc = u32::from(EXP_ESCAPE[usize::from(prob >> 10)]);
            mask[usize::from(self.sym(one))] = false;
            self.prev_success = 0;
        }
        let mut ps = Vec::with_capacity(256);
        loop {
            let num_masked = self.ns(self.min_ctx);
            loop {
                self.order_fall = self.order_fall.wrapping_add(1);
                let suffix = self.suffix(self.min_ctx);
                if suffix == 0 {
                    return Ok(Sym::End);
                }
                self.min_ctx = suffix;
                if self.ns(suffix) != num_masked {
                    break;
                }
                if self.m.fault() {
                    return Err(Stop::Bad);
                }
            }
            let mc = self.min_ctx;
            let ns = self.ns(mc);
            if ns <= num_masked {
                return Err(Stop::Bad);
            }
            let num = (ns - num_masked) as usize;
            let mut hi = 0u32;
            ps.clear();
            let mut s = self.stats(mc);
            for _ in 0..ns {
                if mask[usize::from(self.sym(s))] {
                    hi += self.freq(s);
                    ps.push(s);
                    if ps.len() == num {
                        break;
                    }
                }
                s = s.wrapping_add(6);
            }
            if ps.len() != num {
                return Err(Stop::Bad);
            }
            let (see, esc) = self.make_esc_freq(num_masked);
            let total = esc + hi;
            let count = rc.threshold(total)?;
            if count < hi {
                let mut acc = 0u32;
                for &s in &ps {
                    let f = self.freq(s);
                    acc += f;
                    if acc > count {
                        rc.decode(inp, acc - f, f)?;
                        self.see[see].update();
                        self.found = s;
                        let sym = self.sym(s);
                        self.update2();
                        return Ok(Sym::Byte(sym));
                    }
                }
                return Err(Stop::Bad);
            }
            if count >= total {
                return Err(Stop::Bad);
            }
            rc.decode(inp, hi, total - hi)?;
            self.see[see].summ = self.see[see].summ.wrapping_add(total as u16);
            for &s in &ps {
                mask[usize::from(self.sym(s))] = false;
            }
        }
    }
}

/// Decode 7z PPMd data (`order`, `mem` from its properties) to exactly
/// `size` bytes into `out`.
pub(crate) fn decode(
    inp: &mut Input<'_>,
    order: u32,
    mem: u32,
    size: u64,
    out: &mut dyn Out,
    lim: &Limits,
) -> Result<(), Stop> {
    if !(2..=MAX_ORDER).contains(&order) || !(MIN_MEM..=MAX_MEM).contains(&mem) {
        return Err(Stop::Bad);
    }
    if mem as usize > lim.max_window {
        return Err(Stop::Budget);
    }
    let mut rc = Range7::new(inp)?;
    let mut model = Model::new(order, mem);
    let mut buf = Vec::with_capacity(1 << 16);
    let mut produced = 0u64;
    while produced < size {
        if produced >= lim.max_out {
            out.put(&buf)?;
            return Err(Stop::Budget);
        }
        match model.decode(&mut rc, inp)? {
            Sym::Byte(b) => buf.push(b),
            Sym::End => {
                out.put(&buf)?;
                return Err(Stop::Bad);
            }
        }
        if model.fault() {
            return Err(Stop::Bad);
        }
        produced += 1;
        if buf.len() == 1 << 16 {
            out.put(&buf)?;
            buf.clear();
        }
    }
    out.put(&buf)?;
    if !rc.finished_ok() {
        return Err(Stop::Bad);
    }
    Ok(())
}
