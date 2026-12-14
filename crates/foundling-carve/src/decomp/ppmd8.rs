//! PPMd variant I revision 1 (Dmitry Shkarin's PPMd var.I, 2002) as ZIP
//! uses it (method 98): a context model of up to 16 orders, with its own
//! carry-less range coder, and a choice of what to do when the model's
//! memory runs out (restart it, or cut it down).
//!
//! As for variant H ([`super::ppmd7`]), the decoder repeats the encoder's
//! model exactly, sub-allocator included, in a bounds-checked arena. The
//! third way of dealing with full memory ("freeze") isn't done: such a
//! member is [`Stop::Unsupported`]. 7-Zip writes only the other two.
//!
//! Written from the published descriptions of PPMd var.I and of ZIP's
//! method 98 (PKWARE's APPNOTE); no outside code was copied.

use super::ppmd7::{
    BIN_SCALE, EXP_ESCAPE, INIT_BIN_ESC, INT_BITS, MAX_FREQ, Mem, NUM_INDEXES, PERIOD_BITS, See, Tables, UNIT, get_mean,
};
use super::{Input, Limits, Out, Stop};

const MAX_ORDER: u32 = 16;
const EMPTY: u32 = 0xFFFF_FFFF;
const TOP: u32 = 1 << 24;
const BOT: u32 = 1 << 15;

/// What to do when memory runs out.
const RESTART: u32 = 0;
const FREEZE: u32 = 2;

/// The carry-less range decoder of PPMd var.I.
struct Range8 {
    low: u32,
    range: u32,
    code: u32,
}

impl Range8 {
    fn new(inp: &mut Input<'_>) -> Result<Self, Stop> {
        let mut code = 0u32;
        for _ in 0..4 {
            code = (code << 8) | u32::from(inp.byte()?);
        }
        if code == u32::MAX {
            return Err(Stop::Bad);
        }
        Ok(Self { low: 0, range: u32::MAX, code })
    }
    fn threshold(&mut self, total: u32) -> Result<u32, Stop> {
        self.range = self.range.checked_div(total).ok_or(Stop::Bad)?;
        self.code.checked_div(self.range).ok_or(Stop::Bad)
    }
    fn decode(&mut self, inp: &mut Input<'_>, start: u32, size: u32) -> Result<(), Stop> {
        let start = start.wrapping_mul(self.range);
        self.low = self.low.wrapping_add(start);
        self.code = self.code.wrapping_sub(start);
        self.range = self.range.wrapping_mul(size);
        loop {
            if (self.low ^ self.low.wrapping_add(self.range)) >= TOP {
                if self.range >= BOT {
                    break;
                }
                self.range = self.low.wrapping_neg() & (BOT - 1);
            }
            self.code = (self.code << 8) | u32::from(inp.byte()?);
            self.range <<= 8;
            self.low <<= 8;
        }
        Ok(())
    }
}

enum Sym {
    Byte(u8),
    End,
}

// Context layout: NumStats u8 @0 (symbols less one), Flags u8 @1,
// SummFreq u16 @2, Stats u32 @4, Suffix u32 @8; a one-state context keeps
// its state at @2. State: Symbol @0, Freq @1, Successor u32 @2. A free
// block: Stamp u32 @0 (all ones), Next u32 @4, NU u32 @8.

struct Model {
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
    restore: u32,
    run_length: i32,
    init_rl: i32,
    glue_count: u32,
    text: u32,
    units_start: u32,
    lo_unit: u32,
    hi_unit: u32,
    free: [u32; NUM_INDEXES],
    stamps: [u32; NUM_INDEXES],
    ns2indx: [u8; 260],
    ns2bsindx: [u8; 256],
    /// 24 × 32 contexts, then the dummy one.
    see: Vec<See>,
    bin: Vec<[u16; 64]>,
}

const DUMMY: usize = 24 * 32;

/// Where a free-list link lives: a list head, or a node's `Next`.
#[derive(Clone, Copy)]
enum Slot {
    Head(usize),
    At(u32),
}

impl Model {
    fn new(max_order: u32, mem: u32, restore: u32) -> Self {
        let align = (4u32.wrapping_sub(mem)) & 3;
        let len = align as usize + mem as usize;
        let mut ns2bsindx = [0u8; 256];
        ns2bsindx[1] = 2;
        ns2bsindx[2..11].fill(4);
        ns2bsindx[11..].fill(6);
        let mut ns2indx = [0u8; 260];
        let (mut m, mut k) = (5u32, 1u32);
        for (i, v) in ns2indx.iter_mut().enumerate() {
            if i < 5 {
                *v = i as u8;
                continue;
            }
            *v = m as u8;
            k -= 1;
            if k == 0 {
                m += 1;
                k = m - 4;
            }
        }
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
            restore,
            run_length: 0,
            init_rl: 0,
            glue_count: 0,
            text: 0,
            units_start: 0,
            lo_unit: 0,
            hi_unit: 0,
            free: [0; NUM_INDEXES],
            stamps: [0; NUM_INDEXES],
            ns2indx,
            ns2bsindx,
            see: vec![See::default(); DUMMY + 1],
            bin: vec![[0; 64]; 25],
        };
        p.restart();
        p.see[DUMMY] = See { summ: 0, shift: PERIOD_BITS as u8, count: 64 };
        p
    }

    // --- field access ---

    fn ns(&self, c: u32) -> u32 {
        u32::from(self.m.u8(c))
    }
    fn set_ns(&mut self, c: u32, v: u32) {
        self.m.set_u8(c, v as u8);
    }
    fn flags(&self, c: u32) -> u32 {
        u32::from(self.m.u8(c.wrapping_add(1)))
    }
    fn set_flags(&mut self, c: u32, v: u32) {
        self.m.set_u8(c.wrapping_add(1), v as u8);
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
    fn hi_flag(sym: u8) -> u32 {
        if sym >= 0x40 { 0x08 } else { 0 }
    }
    /// The state for `sym` among `c`'s (more than one).
    fn find(&self, c: u32, sym: u8) -> u32 {
        let mut s = self.stats(c);
        for _ in 0..=self.ns(c) {
            if self.sym(s) == sym {
                return s;
            }
            s = s.wrapping_add(6);
        }
        self.m.set_fault();
        self.stats(c)
    }

    // --- the sub-allocator ---

    fn slot(&self, s: Slot) -> u32 {
        match s {
            Slot::Head(i) => self.free[i],
            Slot::At(a) => self.m.u32(a),
        }
    }
    fn set_slot(&mut self, s: Slot, v: u32) {
        match s {
            Slot::Head(i) => self.free[i] = v,
            Slot::At(a) => self.m.set_u32(a, v),
        }
    }
    fn insert_node(&mut self, node: u32, i: usize) {
        self.m.set_u32(node, EMPTY);
        self.m.set_u32(node.wrapping_add(4), self.free[i]);
        self.m.set_u32(node.wrapping_add(8), self.t.i2u(i));
        self.free[i] = node;
        self.stamps[i] = self.stamps[i].wrapping_add(1);
    }
    fn remove_node(&mut self, i: usize) -> u32 {
        let node = self.free[i];
        self.free[i] = self.m.u32(node.wrapping_add(4));
        self.stamps[i] = self.stamps[i].wrapping_sub(1);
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
        self.glue_count = 1 << 13;
        self.stamps = [0; NUM_INDEXES];
        if self.lo_unit != self.hi_unit {
            self.m.set_u32(self.lo_unit, 0);
        }
        let limit = self.size / UNIT + 2;
        let mut steps = 0u32;
        let mut head = 0u32;
        let mut prev: Option<u32> = None;
        for i in 0..NUM_INDEXES {
            let mut next = self.free[i];
            self.free[i] = 0;
            while next != 0 {
                let node = next;
                let mut nu = self.m.u32(node.wrapping_add(8));
                if nu != 0 {
                    match prev {
                        None => head = next,
                        Some(p) => self.m.set_u32(p, next),
                    }
                    prev = Some(node.wrapping_add(4));
                    loop {
                        let node2 = node.wrapping_add(nu.wrapping_mul(UNIT));
                        let nu2 = self.m.u32(node2.wrapping_add(8));
                        if self.m.u32(node2) != EMPTY || nu2 == 0 || self.m.fault() {
                            break;
                        }
                        nu = nu.wrapping_add(nu2);
                        self.m.set_u32(node.wrapping_add(8), nu);
                        self.m.set_u32(node2.wrapping_add(8), 0);
                    }
                }
                next = self.m.u32(node.wrapping_add(4));
                steps += 1;
                if steps > limit || self.m.fault() {
                    self.m.set_fault();
                    return;
                }
            }
        }
        match prev {
            None => head = 0,
            Some(p) => self.m.set_u32(p, 0),
        }
        steps = 0;
        while head != 0 {
            let mut node = head;
            head = self.m.u32(node.wrapping_add(4));
            let mut nu = self.m.u32(node.wrapping_add(8));
            steps += 1;
            if steps > limit || self.m.fault() {
                self.m.set_fault();
                return;
            }
            if nu == 0 {
                continue;
            }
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
                self.glue_count = self.glue_count.wrapping_sub(1);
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
    fn free_units(&mut self, ptr: u32, nu: u32) {
        let i = self.t.u2i(nu);
        self.insert_node(ptr, i);
    }
    fn special_free_unit(&mut self, ptr: u32) {
        if ptr != self.units_start {
            self.insert_node(ptr, 0);
        } else {
            self.m.set_u32(ptr, EMPTY);
            self.units_start = self.units_start.wrapping_add(UNIT);
        }
    }
    fn move_units_up(&mut self, old: u32, nu: u32) -> u32 {
        let indx = self.t.u2i(nu);
        if old > self.units_start.wrapping_add(16 * 1024) || old > self.free[indx] {
            return old;
        }
        let ptr = self.remove_node(indx);
        self.m.copy(ptr, old, nu * UNIT);
        if old != self.units_start {
            self.insert_node(old, indx);
        } else {
            self.units_start = self.units_start.wrapping_add(self.t.i2u(indx) * UNIT);
        }
        ptr
    }
    fn expand_text_area(&mut self) {
        let mut count = [0u32; NUM_INDEXES];
        if self.lo_unit != self.hi_unit {
            self.m.set_u32(self.lo_unit, 0);
        }
        let mut node = self.units_start;
        let limit = self.size / UNIT + 2;
        let mut steps = 0u32;
        while self.m.u32(node) == EMPTY {
            let nu = self.m.u32(node.wrapping_add(8));
            self.m.set_u32(node, 0);
            count[self.t.u2i(nu)] += 1;
            node = node.wrapping_add(nu.wrapping_mul(UNIT));
            steps += 1;
            if nu == 0 || steps > limit || self.m.fault() {
                self.m.set_fault();
                return;
            }
        }
        self.units_start = node;
        for i in 0..NUM_INDEXES {
            let mut slot = Slot::Head(i);
            while count[i] != 0 {
                let mut node = self.slot(slot);
                while self.m.u32(node) == 0 {
                    let next = self.m.u32(node.wrapping_add(4));
                    self.set_slot(slot, next);
                    node = next;
                    self.stamps[i] = self.stamps[i].wrapping_sub(1);
                    count[i] -= 1;
                    if count[i] == 0 {
                        break;
                    }
                }
                if node == 0 || self.m.fault() {
                    self.m.set_fault();
                    return;
                }
                slot = Slot::At(node.wrapping_add(4));
            }
        }
    }
    fn used_memory(&self) -> u32 {
        let v: u32 = (0..NUM_INDEXES).map(|i| self.stamps[i].wrapping_mul(self.t.i2u(i))).fold(0, u32::wrapping_add);
        self.size
            .wrapping_sub(self.hi_unit.wrapping_sub(self.lo_unit))
            .wrapping_sub(self.units_start.wrapping_sub(self.text))
            .wrapping_sub(v.wrapping_mul(UNIT))
    }

    // --- the model ---

    fn restart(&mut self) {
        self.free = [0; NUM_INDEXES];
        self.stamps = [0; NUM_INDEXES];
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
        self.set_ns(c, 255);
        self.set_flags(c, 0);
        self.set_sf(c, 257);
        let stats = self.lo_unit;
        self.found = stats;
        self.lo_unit += 128 * UNIT;
        self.set_stats(c, stats);
        for i in 0..256u32 {
            self.m.set_state(stats + i * 6, [i as u8, 1, 0, 0, 0, 0]);
        }
        let mut i = 0usize;
        for m in 0..25u8 {
            while self.ns2indx[i] == m {
                i += 1;
            }
            for k in 0..8 {
                let val = (BIN_SCALE - u32::from(INIT_BIN_ESC[k]) / (i as u32 + 1)) as u16;
                for r in (0..64).step_by(8) {
                    self.bin[usize::from(m)][k + r] = val;
                }
            }
        }
        let mut i = 0usize;
        for m in 0..24u8 {
            while self.ns2indx[i + 3] == m + 3 {
                i += 1;
            }
            let shift = PERIOD_BITS - 4;
            for k in 0..32 {
                self.see[usize::from(m) * 32 + k] =
                    See { summ: ((2 * i as u32 + 5) << shift) as u16, shift: shift as u8, count: 7 };
            }
        }
    }

    fn create_successors(&mut self, skip: bool, s1: Option<u32>, mut c: u32) -> Option<u32> {
        let up_branch = self.succ(self.found);
        let fsym = self.sym(self.found);
        let mut ps = [0u32; 64];
        let mut n = 0usize;
        if !skip {
            ps[0] = self.found;
            n = 1;
        }
        let mut s1 = s1;
        while self.suffix(c) != 0 {
            c = self.suffix(c);
            let s = if let Some(s) = s1.take() {
                s
            } else if self.ns(c) != 0 {
                let s = self.find(c, fsym);
                if self.freq(s) < MAX_FREQ - 9 {
                    self.set_freq(s, self.freq(s) + 1);
                    self.set_sf(c, self.sf(c).wrapping_add(1));
                }
                s
            } else {
                let s = c.wrapping_add(2);
                let f = self.freq(s);
                let bump = u32::from(self.ns(self.suffix(c)) == 0) & u32::from(f < 24);
                self.set_freq(s, f + bump);
                s
            };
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
        let flags = 2 * Self::hi_flag(fsym) + Self::hi_flag(up_sym);
        let up_freq = if self.ns(c) == 0 {
            self.freq(c.wrapping_add(2))
        } else {
            let s = self.find(c, up_sym);
            let cf = self.freq(s).wrapping_sub(1);
            let s0 = self.sf(c).wrapping_sub(self.ns(c)).wrapping_sub(cf);
            1u32.wrapping_add(if cf.wrapping_mul(2) <= s0 {
                u32::from(cf.wrapping_mul(5) > s0)
            } else {
                let Some(v) = cf.wrapping_add(s0.wrapping_mul(2)).wrapping_sub(3).checked_div(s0) else {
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
            self.set_ns(c1, 0);
            self.set_flags(c1, flags);
            self.m.set_state(c1.wrapping_add(2), up);
            self.set_suffix(c1, c);
            n -= 1;
            self.set_succ(ps[n], c1);
            c = c1;
        }
        Some(c)
    }

    fn reduce_order(&mut self, s1: Option<u32>, mut c: u32) -> Option<u32> {
        let c1 = c;
        let up_branch = self.text;
        let fsym = self.sym(self.found);
        self.set_succ(self.found, up_branch);
        self.order_fall = self.order_fall.wrapping_add(1);
        let mut s1 = s1;
        let mut s;
        let mut steps = 0;
        loop {
            if let Some(x) = s1.take() {
                c = self.suffix(c);
                s = x;
            } else {
                if self.suffix(c) == 0 {
                    return Some(c);
                }
                c = self.suffix(c);
                if self.ns(c) != 0 {
                    s = self.find(c, fsym);
                    if self.freq(s) < MAX_FREQ - 9 {
                        self.set_freq(s, self.freq(s) + 2);
                        self.set_sf(c, self.sf(c).wrapping_add(2));
                    }
                } else {
                    s = c.wrapping_add(2);
                    let f = self.freq(s);
                    self.set_freq(s, f + u32::from(f < 32));
                }
            }
            if self.succ(s) != 0 {
                break;
            }
            self.set_succ(s, up_branch);
            self.order_fall = self.order_fall.wrapping_add(1);
            steps += 1;
            if steps > 4 * MAX_ORDER || self.m.fault() {
                self.m.set_fault();
                return None;
            }
        }
        if self.succ(s) <= up_branch {
            let s2 = self.found;
            self.found = s;
            let succ = self.create_successors(false, None, c).unwrap_or(0);
            self.set_succ(s, succ);
            self.found = s2;
        }
        if self.order_fall == 1 && c1 == self.max_ctx {
            self.set_succ(self.found, self.succ(s));
            self.text = self.text.wrapping_sub(1);
        }
        match self.succ(s) {
            0 => None,
            v => Some(v),
        }
    }

    fn refresh(&mut self, ctx: u32, old_nu: u32, scale: u32) {
        let i = self.ns(ctx);
        let s = self.shrink_units(self.stats(ctx), old_nu, (i + 2) >> 1);
        self.set_stats(ctx, s);
        let scale = scale | u32::from(self.sf(ctx) >= 1 << 15);
        let mut flags = (self.flags(ctx) & 0x10) + Self::hi_flag(self.sym(s));
        let mut esc = self.sf(ctx).wrapping_sub(self.freq(s));
        let f = (self.freq(s) + scale) >> scale;
        self.set_freq(s, f);
        let mut sum = f;
        let mut s = s;
        for _ in 0..i {
            s = s.wrapping_add(6);
            esc = esc.wrapping_sub(self.freq(s));
            let f = (self.freq(s) + scale) >> scale;
            self.set_freq(s, f);
            sum += f;
            flags |= Self::hi_flag(self.sym(s));
        }
        self.set_sf(ctx, sum.wrapping_add(esc.wrapping_add(scale) >> scale));
        self.set_flags(ctx, flags);
    }

    fn cut_off(&mut self, ctx: u32, order: u32) -> u32 {
        if self.m.fault() {
            return 0;
        }
        if self.ns(ctx) == 0 {
            let s = ctx.wrapping_add(2);
            if self.succ(s) >= self.units_start {
                if order < self.max_order {
                    let r = self.cut_off(self.succ(s), order + 1);
                    self.set_succ(s, r);
                } else {
                    self.set_succ(s, 0);
                }
                if self.succ(s) != 0 || order <= 9 {
                    return ctx;
                }
            }
            self.special_free_unit(ctx);
            return 0;
        }
        let tmp = (self.ns(ctx) + 2) >> 1;
        let st = self.move_units_up(self.stats(ctx), tmp);
        self.set_stats(ctx, st);
        let ns = self.ns(ctx);
        let mut i = ns as i32;
        for k in (0..=ns).rev() {
            let s = st.wrapping_add(k * 6);
            if self.succ(s) < self.units_start {
                let s2 = st.wrapping_add((i as u32).wrapping_mul(6));
                i -= 1;
                self.set_succ(s, 0);
                self.swap_states(s, s2);
            } else if order < self.max_order {
                let r = self.cut_off(self.succ(s), order + 1);
                self.set_succ(s, r);
            } else {
                self.set_succ(s, 0);
            }
        }
        if i != ns as i32 && order != 0 {
            self.set_ns(ctx, i as u32);
            let s = st;
            if i < 0 {
                self.free_units(s, tmp);
                self.special_free_unit(ctx);
                return 0;
            }
            if i == 0 {
                let flags = (self.flags(ctx) & 0x10) + Self::hi_flag(self.sym(s));
                self.set_flags(ctx, flags);
                let one = self.m.state(s);
                self.m.set_state(ctx.wrapping_add(2), one);
                self.free_units(s, tmp);
                let f = self.freq(ctx.wrapping_add(2));
                self.set_freq(ctx.wrapping_add(2), (f + 11) >> 3);
            } else {
                let scale = u32::from(self.sf(ctx) > 16 * i as u32);
                self.refresh(ctx, tmp, scale);
            }
        }
        ctx
    }

    fn restore_model(&mut self, c1: u32) {
        self.text = self.align;
        let mut c = self.max_ctx;
        let mut steps = 0;
        while c != c1 {
            let n = self.ns(c).wrapping_sub(1) & 0xFF;
            self.set_ns(c, n);
            if n == 0 {
                let s = self.stats(c);
                let flags = (self.flags(c) & 0x10) + Self::hi_flag(self.sym(s));
                self.set_flags(c, flags);
                let one = self.m.state(s);
                self.m.set_state(c.wrapping_add(2), one);
                self.special_free_unit(s);
                let f = self.freq(c.wrapping_add(2));
                self.set_freq(c.wrapping_add(2), (f + 11) >> 3);
            } else {
                self.refresh(c, (n + 3) >> 1, 0);
            }
            c = self.suffix(c);
            steps += 1;
            if steps > 4 * MAX_ORDER || self.m.fault() {
                self.m.set_fault();
                return;
            }
        }
        while c != self.min_ctx {
            if self.ns(c) == 0 {
                let f = self.freq(c.wrapping_add(2));
                self.set_freq(c.wrapping_add(2), f - (f >> 1));
            } else {
                let sf = self.sf(c).wrapping_add(4) & 0xFFFF;
                self.set_sf(c, sf);
                if sf > 128 + 4 * self.ns(c) {
                    self.refresh(c, (self.ns(c) + 2) >> 1, 1);
                }
            }
            c = self.suffix(c);
            steps += 1;
            if steps > 4 * MAX_ORDER || self.m.fault() {
                self.m.set_fault();
                return;
            }
        }
        if self.restore == RESTART || self.used_memory() < self.size >> 1 {
            self.restart();
        } else {
            let mut steps = 0;
            while self.suffix(self.max_ctx) != 0 {
                self.max_ctx = self.suffix(self.max_ctx);
                steps += 1;
                if steps > 4 * MAX_ORDER {
                    self.m.set_fault();
                    return;
                }
            }
            let mut rounds = 0;
            loop {
                self.cut_off(self.max_ctx, 0);
                self.expand_text_area();
                rounds += 1;
                if self.used_memory() <= 3 * (self.size >> 2) {
                    break;
                }
                if rounds > 64 || self.m.fault() {
                    self.m.set_fault();
                    return;
                }
            }
            self.glue_count = 0;
            self.order_fall = self.max_order;
        }
    }

    fn update_model(&mut self) {
        if let Err(c1) = self.update_model_inner() {
            self.restore_model(c1);
        }
    }

    /// `Err(c)` when memory ran out at context `c`: the model is restored.
    fn update_model_inner(&mut self) -> Result<(), u32> {
        let fs = self.found;
        let fsym = self.sym(fs);
        let ffreq = self.freq(fs);
        let mut f_succ = self.succ(fs);
        let mut s = None;
        if ffreq < MAX_FREQ / 4 && self.suffix(self.min_ctx) != 0 {
            let c = self.suffix(self.min_ctx);
            if self.ns(c) == 0 {
                let x = c.wrapping_add(2);
                if self.freq(x) < 32 {
                    self.set_freq(x, self.freq(x) + 1);
                }
                s = Some(x);
            } else {
                let mut x = self.stats(c);
                if self.sym(x) != fsym {
                    x = self.find(c, fsym);
                    if x != self.stats(c) && self.freq(x) >= self.freq(x.wrapping_sub(6)) {
                        self.swap_states(x, x.wrapping_sub(6));
                        x = x.wrapping_sub(6);
                    }
                }
                if self.freq(x) < MAX_FREQ - 9 {
                    self.set_freq(x, self.freq(x) + 2);
                    self.set_sf(c, self.sf(c).wrapping_add(2));
                }
                s = Some(x);
            }
        }

        let c = self.max_ctx;
        if self.order_fall == 0 && f_succ != 0 {
            match self.create_successors(true, s, self.min_ctx) {
                None => {
                    self.set_succ(self.found, 0);
                    return Err(c);
                }
                Some(cs) => {
                    self.set_succ(self.found, cs);
                    self.max_ctx = cs;
                }
            }
            return Ok(());
        }

        self.m.set_u8(self.text, fsym);
        self.text = self.text.wrapping_add(1);
        let mut successor = self.text;
        if self.text >= self.units_start {
            return Err(c);
        }

        if f_succ == 0 {
            f_succ = self.reduce_order(s, self.min_ctx).ok_or(c)?;
        } else if f_succ < self.units_start {
            f_succ = self.create_successors(false, s, self.min_ctx).ok_or(c)?;
        }

        self.order_fall = self.order_fall.wrapping_sub(1);
        if self.order_fall == 0 {
            successor = f_succ;
            if self.max_ctx != self.min_ctx {
                self.text = self.text.wrapping_sub(1);
            }
        }

        let ns = self.ns(self.min_ctx);
        let s0 = self.sf(self.min_ctx).wrapping_sub(ns).wrapping_sub(ffreq);
        let flag = Self::hi_flag(fsym);

        let mut c = self.max_ctx;
        let mut steps = 0;
        while c != self.min_ctx {
            steps += 1;
            if steps > 4 * MAX_ORDER || self.m.fault() {
                self.m.set_fault();
                return Ok(());
            }
            let ns1 = self.ns(c);
            if ns1 != 0 {
                if ns1 & 1 != 0 {
                    let old_nu = (ns1 + 1) >> 1;
                    let i = self.t.u2i(old_nu);
                    if i != self.t.u2i(old_nu + 1) {
                        let ptr = self.alloc_units(i + 1).ok_or(c)?;
                        let old = self.stats(c);
                        self.m.copy(ptr, old, old_nu * UNIT);
                        self.insert_node(old, i);
                        self.set_stats(c, ptr);
                    }
                }
                self.set_sf(c, self.sf(c).wrapping_add(u32::from(3 * ns1 + 1 < ns)));
            } else {
                let s2 = self.alloc_units(0).ok_or(c)?;
                let one = self.m.state(c.wrapping_add(2));
                self.m.set_state(s2, one);
                self.set_stats(c, s2);
                let f = self.freq(s2);
                let f = if f < MAX_FREQ / 4 - 1 { f * 2 } else { MAX_FREQ - 4 };
                self.set_freq(s2, f);
                self.set_sf(c, f + self.init_esc + u32::from(ns > 2));
            }
            let sfc = self.sf(c);
            let mut cf = 2u32.wrapping_mul(ffreq).wrapping_mul(sfc.wrapping_add(6));
            let sf = s0.wrapping_add(sfc);
            if cf < sf.wrapping_mul(6) {
                cf = 1 + u32::from(cf > sf) + u32::from(cf >= sf.wrapping_mul(4));
                self.set_sf(c, sfc.wrapping_add(4));
            } else {
                cf = 4
                    + u32::from(cf > sf.wrapping_mul(9))
                    + u32::from(cf > sf.wrapping_mul(12))
                    + u32::from(cf > sf.wrapping_mul(15));
                self.set_sf(c, sfc.wrapping_add(cf));
            }
            let s2 = self.stats(c).wrapping_add((ns1 + 1) * 6);
            let succ = successor.to_le_bytes();
            self.m.set_state(s2, [fsym, cf as u8, succ[0], succ[1], succ[2], succ[3]]);
            self.set_flags(c, self.flags(c) | flag);
            self.set_ns(c, ns1 + 1);
            c = self.suffix(c);
        }
        self.max_ctx = f_succ;
        self.min_ctx = f_succ;
        Ok(())
    }

    fn rescale(&mut self) {
        let mc = self.min_ctx;
        let stats = self.stats(mc);
        let n = self.ns(mc) as usize + 1;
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
            self.set_ns(mc, (left - 1) as u32);
            if left == 1 {
                let mut tmp = v[0];
                let Some(f) = (2 * u32::from(tmp[1])).wrapping_add(esc).wrapping_sub(1).checked_div(esc) else {
                    self.m.set_fault();
                    return;
                };
                tmp[1] = f.min(MAX_FREQ / 3) as u8;
                self.insert_node(stats, self.t.u2i(((n + 1) >> 1) as u32));
                let flags = (self.flags(mc) & 0x10) + Self::hi_flag(tmp[0]);
                self.set_flags(mc, flags);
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
            let flags = v.iter().take(left).fold(self.flags(mc) & !0x08, |f, s| f | Self::hi_flag(s[0]));
            self.set_flags(mc, flags);
        } else {
            for (i, s) in v.iter().enumerate() {
                self.m.set_state(stats.wrapping_add(i as u32 * 6), *s);
            }
        }
        self.set_sf(mc, sum.wrapping_add(esc).wrapping_sub(esc >> 1));
        self.set_flags(mc, self.flags(mc) | 0x04);
        self.found = self.stats(mc);
    }

    fn next_context(&mut self) {
        let c = self.succ(self.found);
        if self.order_fall == 0 && c >= self.units_start {
            self.min_ctx = c;
            self.max_ctx = c;
        } else {
            self.update_model();
            self.min_ctx = self.max_ctx;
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
        self.prev_success = u32::from(2 * self.freq(self.found) >= self.sf(self.min_ctx));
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
        self.set_freq(self.found, f + u32::from(f < 196));
        self.prev_success = 1;
        self.run_length = self.run_length.wrapping_add(1);
        self.next_context();
    }

    fn update2(&mut self) {
        self.set_sf(self.min_ctx, self.sf(self.min_ctx).wrapping_add(4));
        let f = self.freq(self.found) + 4;
        self.set_freq(self.found, f);
        if f > MAX_FREQ {
            self.rescale();
        }
        self.run_length = self.init_rl;
        self.update_model();
        self.min_ctx = self.max_ctx;
    }

    fn make_esc_freq(&mut self, num_masked: u32) -> (usize, u32) {
        let mc = self.min_ctx;
        let ns = self.ns(mc);
        if ns != 255 {
            let row = usize::from(self.ns2indx[(ns as usize + 2).min(259)]).saturating_sub(3);
            let suffix_ns = self.ns(self.suffix(mc));
            let col = u32::from(self.sf(mc) > 11 * (ns + 1))
                + 2 * u32::from(2 * ns < suffix_ns + num_masked)
                + self.flags(mc);
            let i = (row * 32 + col as usize).min(DUMMY - 1);
            let esc = self.see[i].mean();
            (i, esc)
        } else {
            (DUMMY, 1)
        }
    }

    fn decode(&mut self, rc: &mut Range8, inp: &mut Input<'_>) -> Result<Sym, Stop> {
        let mut mask = [true; 256];
        let mc = self.min_ctx;
        if self.ns(mc) != 0 {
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
            for _ in 0..n {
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
            rc.decode(inp, hi, summ - hi)?;
            let st = self.stats(mc);
            for i in 0..=n {
                mask[usize::from(self.sym(st.wrapping_add(i * 6)))] = false;
            }
        } else {
            let one = mc.wrapping_add(2);
            let freq = self.freq(one);
            let suffix_ns = self.ns(self.suffix(mc));
            let row = usize::from(self.ns2indx[(freq.wrapping_sub(1) as usize).min(259)]).min(24);
            let col = u32::from(self.ns2bsindx[suffix_ns as usize])
                + self.prev_success
                + self.flags(mc)
                + ((self.run_length >> 26) & 0x20) as u32;
            let col = (col as usize).min(63);
            let prob = u32::from(self.bin[row][col]);
            rc.range >>= 14;
            if rc.code.checked_div(rc.range).ok_or(Stop::Bad)? < prob {
                rc.decode(inp, 0, prob)?;
                self.bin[row][col] =
                    (prob as u16).wrapping_add((1 << INT_BITS) as u16).wrapping_sub(get_mean(prob as u16));
                self.found = one;
                let sym = self.sym(one);
                self.update_bin();
                return Ok(Sym::Byte(sym));
            }
            if prob >= BIN_SCALE {
                return Err(Stop::Bad);
            }
            rc.decode(inp, prob, BIN_SCALE - prob)?;
            let prob = (prob as u16).wrapping_sub(get_mean(prob as u16));
            self.bin[row][col] = prob;
            self.init_esc = u32::from(EXP_ESCAPE[usize::from(prob >> 10).min(15)]);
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
            for _ in 0..=ns {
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

/// Decode a ZIP PPMd member (method 98): its 2-byte header (order less
/// one in bits 0–3, memory in MiB less one in bits 4–11, the restore
/// method in bits 12–15), then the coded data, to exactly `size` bytes
/// (and the end marker, if there is one).
pub(crate) fn zip(inp: &mut Input<'_>, size: u64, out: &mut dyn Out, lim: &Limits) -> Result<(), Stop> {
    let h = u32::from(inp.byte()?) | (u32::from(inp.byte()?) << 8);
    let order = (h & 0xF) + 1;
    let mem = ((h >> 4) & 0xFF) + 1;
    let restore = h >> 12;
    if order < 2 || restore > FREEZE {
        return Err(Stop::Bad);
    }
    if restore == FREEZE {
        return Err(Stop::Unsupported);
    }
    let mem = mem << 20;
    if mem as usize > lim.max_window {
        return Err(Stop::Budget);
    }
    let mut rc = Range8::new(inp)?;
    let mut model = Model::new(order, mem, restore);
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
        if model.m.fault() {
            return Err(Stop::Bad);
        }
        produced += 1;
        if buf.len() == 1 << 16 {
            out.put(&buf)?;
            buf.clear();
        }
    }
    out.put(&buf)?;
    // 7-Zip ends the data with the end marker, after which the coder's
    // flushed bytes leave nothing over. Other writers may not write it,
    // and the member's CRC is what verifies the data, so a missing marker
    // is no fault (looking for it finds the data's exact end).
    match model.decode(&mut rc, inp) {
        Ok(Sym::End) if rc.code != 0 => Err(Stop::Bad),
        _ => Ok(()),
    }
}
