//! Share page checks across independent, interleaved address streams.
//! A pointer remains valid through integer arithmetic and ordinary RAM
//! accesses. All exits, including the first MMIO access, discard it.
use super::super::cpu::BLOCK_LEN;
use super::*;

#[derive(Default, Clone, Copy)]
struct Span {
    last: usize,
    anchor: i32,
    low: i32,
    high: i32,
    width: i32,
    write: bool,
    pointer: Pointer,
}
#[derive(Default, Clone, Copy)]
enum Pointer {
    #[default]
    Single,
    Consecutive,
    AcrossArithmetic,
    AcrossMemory(u8),
}
#[derive(Default)]
pub(super) struct MemoryPlan {
    spans: [Span; BLOCK_LEN],
    uses: [Option<(usize, i32)>; BLOCK_LEN],
}
impl MemoryPlan {
    pub(super) fn analyze(ops: &[Ins]) -> Self {
        let mut plan = Self::default();
        // Values are an SSA definition plus a constant byte displacement.
        // ADDI preserves the definition, including for in-place increments.
        let initial = std::array::from_fn::<_, 32, _>(|g| (g, 0i32));
        let mut regs = initial;
        let mut first: [Option<usize>; 32 + BLOCK_LEN] = [None; 32 + BLOCK_LEN];

        for (j, &i) in ops.iter().enumerate() {
            let (origin, delta) = regs[i.a as usize];
            if Compiler::ordinary_memory(i) {
                let off = delta + i.imm as i32;
                let n: i32 = 1 << (i.f & 3);
                let write = i.op == 0x23;
                let k = first[origin]
                    .filter(|&k| {
                        let s = &plan.spans[k];
                        (off - s.anchor) & (n.min(s.width) - 1) == 0
                            && s.high.max(off + n) - s.low.min(off) <= 4096
                    })
                    .unwrap_or(j);
                if k == j {
                    first[origin] = Some(j);
                    plan.spans[j] = Span {
                        anchor: off,
                        low: off,
                        high: off + n,
                        width: n,
                        ..Default::default()
                    };
                }
                let s = &mut plan.spans[k];
                if n > s.width {
                    s.anchor = off;
                    s.width = n;
                }
                s.low = s.low.min(off);
                s.high = s.high.max(off + n);
                s.last = j;
                s.write |= write;
                plan.uses[j] = Some((k, off));
                if write {
                    continue;
                }
            } else if !matches!(i.op, 0x13 | 0x1b | 0x37 | 0x17 | 0x33 | 0x3b)
                || matches!(i.op, 0x33 | 0x3b) && i.word >> 25 == 1 && i.f != 0
            {
                if j + 1 == ops.len() {
                    break;
                }
                // A barrier may change a base or clobber host temporaries.
                // Start fresh for the remaining straight-line instructions.
                first.fill(None);
                regs = initial;
                continue;
            }
            if i.rd != 0 {
                regs[i.rd as usize] = if i.op == 0x13 && i.f == 0 {
                    (origin, delta + i.imm as i32)
                } else if i.op == 0x33 && i.word >> 25 == 0 && i.f == 0 && i.a == 0 {
                    regs[i.b as usize]
                } else {
                    (32 + j, 0)
                };
            }
        }
        let mut xmm = 0;
        for (k, s) in plan.spans[..ops.len()].iter_mut().enumerate() {
            if s.last <= k {
                continue;
            }
            let interleaved = (k..s.last).any(|j| plan.uses[j].is_some_and(|(g, _)| g != k));
            s.pointer = if interleaved {
                // At least two accesses per live span, at most half a block
                // of integer-only temporaries. No calls or FP ops in a span.
                let r = xmm;
                xmm += 1;
                Pointer::AcrossMemory(r)
            } else if (k..s.last).all(|j| plan.uses[j].is_some()) {
                Pointer::Consecutive
            } else {
                Pointer::AcrossArithmetic
            };
        }
        plan
    }
    pub(super) fn emit(&self, c: &mut Compiler, j: usize, i: Ins) -> bool {
        let Some((k, off)) = self.uses[j] else {
            return false;
        };
        if c.terminated {
            return false;
        }
        let s = &self.spans[k];
        if matches!(s.pointer, Pointer::Single) {
            return false;
        }
        let range_check = |c: &mut Compiler, base: u8, low: i32| {
            if low == 0 {
                c.e.rr(false, 0x89, C, base);
            } else {
                c.e.mem(false, &[0x8d], C, base, low);
            }
            c.e.alu_i(false, C, 4, 4095);
            c.e.alu_i(false, C, 7, 4096 - (s.high - s.low));
            c.e.j(Some(7))
        };
        let crosses = s.high - s.low > s.width;
        let check_after = c.translated && s.anchor == off;
        let (base, index) = if j == k {
            let delta = off - i.imm as i32;
            if crosses && !check_after {
                let r = c.e.get(i.a, C);
                let branch = range_check(c, r, s.low - delta);
                c.splits.push((branch, c.pc, c.done, Some(i)));
            }
            // The widest access proves alignment for the group. RISC-V
            // writable leaves also permit reads, never the reverse.
            if c.translated {
                c.effective_address(i.a, s.anchor - delta);
                let bias = c.translated_bias(A, s.width as u8, s.write);
                c.e.indexed(true, &[0x8b], D, TLB_BASE, D, bias);
                (A, Some(D))
            } else {
                c.address(i.a, (s.anchor - delta) as i64, s.width as u8, s.write);
                (A, None)
            }
        } else {
            match s.pointer {
                Pointer::Consecutive => (A, c.translated.then_some(D)),
                Pointer::AcrossArithmetic => (D, None),
                Pointer::AcrossMemory(xmm) => {
                    c.e.b(0x66);
                    c.e.rr2(true, 0x7e, xmm, A);
                    (A, None)
                }
                Pointer::Single => unreachable!(),
            }
        };
        c.e.memory_value(i, base, index, off - s.anchor);
        if i.op == 0x23 {
            c.cancel_reservation();
        }
        c.pc = c.pc.wrapping_add(i.len as u64);
        c.done += 1;
        if j == k {
            // When the first operation uses the checked VA, retire it
            // before the range test. A crossing then needs only the suffix.
            if check_after && crosses {
                let branch = range_check(c, A, s.low - off);
                c.splits.push((branch, c.pc, c.done, None));
            }
            // Keep the two inputs of the AGU for consecutive accesses.
            // Otherwise materialize a host pointer in a surviving register.
            match s.pointer {
                Pointer::AcrossArithmetic => {
                    if c.translated {
                        c.e.rr(true, 0x01, D, A)
                    } else {
                        c.e.mov(D, A)
                    }
                }
                Pointer::AcrossMemory(xmm) => {
                    if c.translated {
                        c.e.rr(true, 0x01, A, D);
                    }
                    c.e.b(0x66);
                    c.e.rr2(true, 0x6e, xmm, A);
                }
                _ => {}
            }
        }
        true
    }
}
