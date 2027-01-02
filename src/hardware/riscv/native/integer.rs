//! Demand analysis for straight-line integer code. Only instructions
//! accepted by the arithmetic emitter can hide an intermediate guest value.
use super::super::cpu::BLOCK_LEN;
use super::*;

fn operation(i: Ins) -> Option<u8> {
    if !matches!(i.op, 0x13 | 0x1b | 0x33 | 0x3b) {
        return None;
    }
    let f = i.f;
    let is_imm = matches!(i.op, 0x13 | 0x1b);
    let word = matches!(i.op, 0x1b | 0x3b);
    let fun = i.word >> 25;
    let op = if is_imm {
        match f {
            0 => 0,
            1 if (if word { fun } else { i.word >> 26 }) == 0 => 1,
            2 if !word => 2,
            3 if !word => 3,
            4 if !word => 4,
            5 if (if word { fun } else { i.word >> 26 }) == 0 => 5,
            5 if (if word { fun } else { i.word >> 26 }) == (if word { 32 } else { 16 }) => 8,
            6 if !word => 6,
            7 if !word => 7,
            _ => return None,
        }
    } else {
        match (fun, f) {
            (0, 0) => 0,
            (32, 0) => 9,
            (0, 1) => 1,
            (0, 2) if !word => 2,
            (0, 3) if !word => 3,
            (0, 4) if !word => 4,
            (0, 5) => 5,
            (32, 5) => 8,
            (0, 6) if !word => 6,
            (0, 7) if !word => 7,
            (1, 0) => 10,
            _ => return None,
        }
    };
    Some(op)
}

#[derive(Clone, Copy, Default)]
struct Integer {
    op: Option<u8>,
    dead: bool,
    wide: bool,
}
impl Compiler {
    pub(super) fn emit_block(&mut self, ops: &[Ins]) {
        let memory = MemoryPlan::analyze(ops);
        let mut plan = [Integer::default(); BLOCK_LEN];
        let mut live = u32::MAX;
        let mut high = u32::MAX;
        for (j, &i) in ops.iter().enumerate().rev() {
            let Some(op) = operation(i) else {
                // A trap, branch or observer can see every architectural bit.
                live = u32::MAX;
                high = u32::MAX;
                continue;
            };
            let dest = 1u32 << i.rd;
            let wide = high & dest != 0;
            let dead = i.rd == 0 || live & dest == 0;
            plan[j] = Integer {
                op: Some(op),
                dead,
                wide,
            };
            if dead {
                continue;
            }
            live &= !dest;
            high &= !dest;
            let a = 1u32 << i.a;
            let b = if matches!(i.op, 0x33 | 0x3b) {
                1u32 << i.b
            } else {
                0
            };
            live |= a | b;
            if !matches!(i.op, 0x1b | 0x3b) {
                if wide || matches!(op, 2 | 3 | 5 | 8) {
                    high |= a;
                }
                if (wide || matches!(op, 2 | 3)) && !matches!(op, 1 | 5 | 8) {
                    high |= b;
                }
            }
        }
        let mut j = 0;
        let mut signed = 1u32;
        while j < ops.len() {
            let i = ops[j];
            let inst = plan[j];
            let dest = 1u32 << i.rd;
            if inst.dead {
                // Retired instruction accounting is independent of code size.
            } else if j + 1 < ops.len() && self.fuse(i, ops[j + 1]) {
                signed &= !dest;
                j += 2;
                continue;
            } else if let Some(op) = inst.op {
                let mut x = i;
                if i.op == 0x1b && op == 0 && i.imm == 0 && signed & (1 << i.a) != 0 {
                    x.op = 0x13;
                }
                self.integer(x, op, inst.wide);
                let word = matches!(i.op, 0x1b | 0x3b) && inst.wide
                    || matches!(op, 2 | 3)
                    || i.op == 0x13
                        && (op == 7 && i.imm < 2048
                            || op == 0 && (i.a == 0 || i.imm == 0 && signed & (1 << i.a) != 0));
                signed = (signed & !dest) | if word { dest } else { 0 } | 1;
            } else {
                signed = match i.op {
                    3 if matches!(i.f, 0..=2 | 4 | 5) => signed | dest,
                    0x37 => signed | dest,
                    0x23 => signed,
                    _ => 1,
                };
                if !memory.emit(self, j, i) && !self.emit(i) {
                    break;
                }
                j += 1;
                continue;
            }
            self.pc = self.pc.wrapping_add(i.len as u64);
            self.done += 1;
            j += 1;
        }
    }
    pub(super) fn arith(&mut self, i: Ins) -> bool {
        let Some(op) = operation(i) else {
            return false;
        };
        self.integer(i, op, true);
        true
    }
    fn integer(&mut self, i: Ins, op: u8, wide: bool) {
        let is_imm = matches!(i.op, 0x13 | 0x1b);
        let word = matches!(i.op, 0x1b | 0x3b);
        if i.rd == 0 {
            return;
        }
        let e = &mut self.e;
        if is_imm && op == 0 && i.a == 0 {
            let r = e.mapped(i.rd).unwrap_or(A);
            e.imm(r, i.imm);
            e.put(i.rd, r);
            return;
        }
        if is_imm && op == 0 && !word && i.a == i.rd && e.mapped(i.a).is_none() {
            let imm = i.imm as i32;
            if let Ok(x) = i8::try_from(imm) {
                e.mem(true, &[0x83], 0, G, x_offset(i.rd));
                e.b(x as u8);
            } else {
                e.mem(true, &[0x81], 0, G, x_offset(i.rd));
                e.d(imm);
            }
            return;
        }
        if op == 0 && !word && (is_imm && i.imm == 0 || !is_imm && i.a == 0) {
            let src = if is_imm { i.a } else { i.b };
            let r = e.get(src, e.mapped(i.rd).unwrap_or(A));
            e.put(i.rd, r);
            return;
        }
        if op == 0 && word && is_imm && i.imm == 0 {
            let r = e.mapped(i.rd).unwrap_or(A);
            if let Some(src) = e.mapped(i.a).or_else(|| e.forwarded(i.a)) {
                if wide {
                    e.rr(true, 0x63, src, r);
                } else {
                    e.mov(r, src);
                }
            } else {
                e.mem(true, &[if wide { 0x63 } else { 0x8b }], r, G, x_offset(i.a));
            }
            e.put(i.rd, r);
            return;
        }
        if op == 9 && i.a == 0 {
            let b = e.get(i.b, A);
            let r = e.mapped(i.rd).unwrap_or(A);
            e.mov(r, b);
            e.rex(!word, 0, 0, r);
            e.v.extend([0xf7, 0xd8 | (r & 7)]);
            if word && wide {
                e.rr(true, 0x63, r, r);
            }
            e.put(i.rd, r);
            return;
        }
        let mut r = e.mapped(i.rd).unwrap_or(A);
        let tmp = if is_imm || i.rd != i.b { r } else { A };
        let mut a = e.get(i.a, tmp);
        match op {
            0 if is_imm && (!word || r != a) => {
                e.mem(!word, &[0x8d], r, a, i.imm as i32);
            }
            4 if is_imm && i.imm == u64::MAX => {
                e.mov(r, a);
                e.rex(true, 0, 0, r);
                e.v.extend([0xf7, 0xd0 | (r & 7)]);
            }
            0 | 4 | 6 | 7 | 9 => {
                // The x86 ALU group number also selects the register and
                // memory opcodes (8*k+1 and 8*k+3).
                let k = match op {
                    0 => 0,
                    4 => 6,
                    6 => 1,
                    7 => 4,
                    _ => 5,
                };
                if is_imm {
                    e.mov(r, a);
                    e.alu_i(!word, r, k, i.imm as i32);
                } else if i.b != 0 && e.mapped(i.b).is_none() && e.forwarded(i.b).is_none() {
                    e.mov(r, a);
                    e.mem(!word, &[k * 8 + 3], r, G, x_offset(i.b));
                } else {
                    let mut b = e.get(i.b, C);
                    if b == r && r != a {
                        if op == 9 {
                            r = A
                        } else {
                            std::mem::swap(&mut a, &mut b)
                        }
                    }
                    if op == 0 && r != a {
                        e.indexed(!word, &[0x8d], r, a, b, 0);
                    } else {
                        e.mov(r, a);
                        e.rr(!word, k * 8 + 1, r, b);
                    }
                }
            }
            1 | 5 | 8 => {
                let k = match op {
                    1 => 4,
                    5 => 5,
                    _ => 7,
                };
                if is_imm {
                    e.mov(r, a);
                    e.shift(!word, r, k, (i.imm & if word { 31 } else { 63 }) as u8)
                } else {
                    let b = e.get(i.b, C);
                    e.shift_reg(!word, r, a, b, k);
                }
            }
            2 | 3 => {
                if is_imm {
                    e.alu_i(true, a, 7, i.imm as i32)
                } else {
                    let b = e.get(i.b, C);
                    e.rr(true, 0x39, a, b)
                }
                e.set(r, if op == 2 { 12 } else { 2 })
            }
            10 => {
                let b = e.get(i.b, C);
                if b == r {
                    e.rr2(!word, 0xaf, r, a)
                } else {
                    e.mov(r, a);
                    e.rr2(!word, 0xaf, r, b)
                }
            }
            _ => unreachable!(),
        }
        if word && wide && !(op == 5 && is_imm && i.imm != 0) {
            e.rex(true, r, 0, r);
            e.b(0x63);
            e.b(0xc0 | ((r & 7) << 3) | (r & 7));
        }
        e.put(i.rd, r);
    }
}
