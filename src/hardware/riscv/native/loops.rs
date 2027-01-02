//! Page-bounded versions of affine memory loops. The original body is
//! always available when a proof fails; no guest firmware conventions enter
//! the analysis.
use super::*;
// An expression is relative to the loop entry, with a constant per-iteration
// displacement. Only simple, provably affine integer arithmetic is admitted.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Affine {
    terms: [i8; 32],
    off: i32,
    stride: i32,
}
impl Affine {
    fn initial(g: usize, stride: i32) -> Self {
        let mut x = Self {
            stride,
            ..Default::default()
        };
        if g != 0 {
            x.terms[g] = 1;
        }
        x
    }
    fn add(self, other: Self, neg: bool) -> Option<Self> {
        let mut out = self;
        out.off = if neg {
            self.off.checked_sub(other.off)?
        } else {
            self.off.checked_add(other.off)?
        };
        out.stride = if neg {
            self.stride.checked_sub(other.stride)?
        } else {
            self.stride.checked_add(other.stride)?
        };
        for (a, b) in out.terms.iter_mut().zip(other.terms) {
            *a = if neg {
                a.checked_sub(b)?
            } else {
                a.checked_add(b)?
            };
            if !matches!(*a, 0 | 1 | 2 | 4 | 8) {
                return None;
            }
        }
        Some(out)
    }
    fn offset(mut self, off: i32) -> Option<Self> {
        self.off = self.off.checked_add(off)?;
        Some(self)
    }
    fn scale(mut self, k: u32) -> Option<Self> {
        let factor = 1i32.checked_shl(k)?;
        self.off = self.off.checked_mul(factor)?;
        self.stride = self.stride.checked_mul(factor)?;
        for v in &mut self.terms {
            *v = v.checked_mul(factor as i8)?;
            if !matches!(*v, 0 | 1 | 2 | 4 | 8) {
                return None;
            }
        }
        Some(self)
    }
    fn emit(self, e: &mut E, d: u8, tmp: u8) {
        let mut first = true;
        for (g, &scale) in self.terms.iter().enumerate().filter(|(_, x)| **x != 0) {
            let target = if first { d } else { tmp };
            let r = e.get(g as u8, target);
            e.mov(target, r);
            if scale != 1 {
                e.shift(true, target, 4, scale.trailing_zeros() as u8);
            }
            if !first {
                e.rr(true, 0x01, d, tmp);
            }
            first = false;
        }
        if first {
            e.imm(d, self.off as i64 as u64)
        } else {
            e.alu_i(true, d, 0, self.off)
        }
    }
}
#[derive(Clone, Copy)]
enum Value {
    Unknown,
    Expr(Affine),
    UpperWord(Affine),
}
impl Value {
    fn expr(self) -> Option<Affine> {
        if let Self::Expr(a) = self {
            Some(a)
        } else {
            None
        }
    }
}
#[derive(Clone, Copy, Default)]
struct LoopRange {
    expr: Affine,
    write: bool,
    width: u8,
    low: i32,
    high: i32,
    saved: u8,
    host: u8,
}
#[derive(Clone, Copy)]
struct WordInduction {
    r: u8,
    stride: i32,
    max_off: i32,
}
impl WordInduction {
    fn bound(&mut self, a: Affine) -> Option<Affine> {
        let expected = Affine::initial(self.r as usize, self.stride);
        if a.terms != expected.terms || a.stride != expected.stride || a.off < 0 {
            return None;
        }
        self.max_off = self.max_off.max(a.off);
        Some(a)
    }
}
#[derive(Clone, Copy)]
struct BranchGuard {
    cursor: u8,
    bound: u8,
    stride: i32,
    signed: bool,
}
#[derive(Clone, Copy)]
pub(super) struct LoopPlan {
    ranges: [LoopRange; MAP.len()],
    len: usize,
    head: u64,
    entry: usize,
    body: usize,
    access: [u8; 48],
    word: Option<WordInduction>,
    fregs: u32,
    written: u32,
    round: Option<u8>,
    elide: bool,
    materialize: bool,
    offsets: [i32; 48],
    skip: u64,
    branch: Option<BranchGuard>,
    advance_word: bool,
}
impl LoopPlan {
    // The scalar arithmetic emitter owns XMM0..2. No memory-span
    // temporaries or calls are live inside a guarded loop.
    pub(super) fn xmm(&self, g: u8) -> u8 {
        debug_assert!(self.fregs & (1 << g) != 0);
        3 + (self.fregs & ((1u32 << g) - 1)).count_ones() as u8
    }
    pub(super) fn can_elide(&self) -> bool {
        self.skip != 0
    }
    pub(super) fn analyze(
        start: u64,
        ops: &[Ins],
        translated: bool,
        compressed: bool,
        region: Region,
    ) -> Option<Self> {
        let tail = ops.last()?;
        if !translated || ops.len() < 5 || ops.len() > 48 || tail.op != 0x63 || tail.imm as i64 >= 0
        {
            return None;
        }
        let mut plan = Self {
            ranges: Default::default(),
            len: 0,
            head: start,
            entry: 0,
            body: 0,
            access: [0; 48],
            word: None,
            fregs: 0,
            written: 0,
            round: None,
            elide: false,
            materialize: false,
            offsets: [0; 48],
            skip: 0,
            branch: None,
            advance_word: false,
        };
        let mut live = 0u32;
        let mut pc = start;
        let mut mem = 0;
        let mut writes = [0u8; 32];
        let mut stride = [0i32; 32];
        let mut induction = [true; 32];
        let mut word = [false; 32];
        for (j, i) in ops.iter().enumerate() {
            let regs = match i.op {
                3 if i.f <= 6 => {
                    mem += 1;
                    [i.a, i.rd, 0]
                }
                0x23 if i.f <= 3 => {
                    mem += 1;
                    [i.a, i.b, 0]
                }
                7 | 0x27 if i.f == 3 => {
                    mem += 1;
                    if i.op == 7 {
                        plan.fregs |= 1 << i.rd;
                        plan.written |= 1 << i.rd;
                    } else {
                        plan.fregs |= 1 << i.b;
                    }
                    [i.a, 0, 0]
                }
                0x43 | 0x47 | 0x4b | 0x4f | 0x53
                    if i.word >> 25 & 3 == 1
                        && (i.op != 0x53 || i.word >> 27 <= 3)
                        && (i.f <= 3 || i.f == 7) =>
                {
                    if plan.round.is_some_and(|rm| rm != i.f) {
                        return None;
                    }
                    plan.fregs |= (1 << i.a) | (1 << i.b) | (1 << i.rd);
                    if i.op != 0x53 {
                        plan.fregs |= 1 << (i.word >> 27);
                    }
                    plan.written |= 1 << i.rd;
                    plan.round = Some(i.f);
                    [0; 3]
                }
                0x13 | 0x1b => [i.a, i.rd, 0],
                0x33 | 0x3b if i.word >> 25 != 1 => [i.a, i.b, i.rd],
                0x63 if j + 1 == ops.len()
                    && matches!(i.f, 0 | 1 | 4 | 5 | 6 | 7)
                    && pc.wrapping_add(i.imm) == start
                    && (compressed || start & 3 == 0) =>
                {
                    [i.a, i.b, 0]
                }
                _ => return None,
            };
            for g in regs {
                live |= 1 << g;
            }
            if matches!(i.op, 3 | 0x13 | 0x1b | 0x33 | 0x3b) && i.rd != 0 {
                let d = i.rd as usize;
                writes[d] += 1;
                if i.rd == i.a && i.f == 0 && matches!(i.op, 0x13 | 0x1b) {
                    stride[d] = stride[d].checked_add(i.imm as i32)?;
                    if i.op == 0x1b {
                        word[d] = true;
                    }
                } else {
                    induction[d] = false;
                }
            }
            pc = pc.wrapping_add(i.len as u64);
        }
        if mem < 2 || plan.fregs.count_ones() > 16 - 3 {
            return None;
        }
        let mut vals = [Value::Unknown; 32];
        vals[0] = Value::Expr(Affine::default());
        for g in 1..32 {
            if word[g] {
                if !induction[g]
                    || writes[g] != 1
                    || stride[g] <= 0
                    || !stride[g].unsigned_abs().is_power_of_two()
                    || plan.word.is_some()
                {
                    induction[g] = false;
                } else {
                    plan.word = Some(WordInduction {
                        r: g as u8,
                        stride: stride[g],
                        max_off: 0,
                    });
                }
            }
            if induction[g] {
                vals[g] = Value::Expr(Affine::initial(g, stride[g]));
            }
        }
        for (j, i) in ops.iter().enumerate() {
            let a = vals[i.a as usize];
            let b = vals[i.b as usize];
            let f = i.f;
            if matches!(i.op, 3 | 0x23 | 7 | 0x27) {
                let mut e = a.expr()?.offset(i.imm as i32)?;
                let off = e.off;
                e.off = 0;
                let write = matches!(i.op, 0x23 | 0x27);
                let width = 1 << (f & 3);
                let k = if let Some(k) = plan.ranges[..plan.len]
                    .iter()
                    .position(|q| q.expr == e && q.width == width)
                {
                    k
                } else {
                    if plan.len == plan.ranges.len() {
                        return None;
                    }
                    let k = plan.len;
                    plan.len += 1;
                    plan.ranges[k] = LoopRange {
                        expr: e,
                        write,
                        width,
                        low: off,
                        high: off.checked_add(width as i32)?,
                        ..Default::default()
                    };
                    k
                };
                let q = &mut plan.ranges[k];
                q.write |= write;
                if off.wrapping_sub(q.low) & (width as i32 - 1) != 0 {
                    return None;
                }
                q.low = q.low.min(off);
                q.high = q.high.max(off.checked_add(width as i32)?);
                plan.access[j] = k as u8;
                plan.offsets[j] = off;
            }
            if !matches!(i.op, 3 | 0x13 | 0x1b | 0x33 | 0x3b) || i.rd == 0 {
                continue;
            }
            let expr = match (i.op, f) {
                (0x13, 0) => a.expr().and_then(|a| a.offset(i.imm as i32)),
                (0x1b, 0) => a
                    .expr()
                    .and_then(|a| a.offset(i.imm as i32))
                    .and_then(|a| plan.word.as_mut()?.bound(a)),
                (0x33, 0) if matches!(i.word >> 25, 0 | 32) => {
                    a.expr().and_then(|a| a.add(b.expr()?, i.word >> 25 == 32))
                }
                (0x13, 1) if i.word >> 26 == 0 && i.imm <= 3 => {
                    a.expr().and_then(|a| a.scale(i.imm as u32))
                }
                (0x13, 1) if i.word >> 26 == 0 && i.imm == 32 => {
                    vals[i.rd as usize] = a
                        .expr()
                        .and_then(|a| plan.word.as_mut()?.bound(a))
                        .map_or(Value::Unknown, Value::UpperWord);
                    continue;
                }
                (0x13, 5) if i.word >> 26 == 0 && (29..=32).contains(&i.imm) => {
                    if let Value::UpperWord(a) = a {
                        a.scale(32 - i.imm as u32)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            vals[i.rd as usize] = expr.map_or(Value::Unknown, Value::Expr);
        }
        let spare = region
            .regs
            .into_iter()
            .filter(|(g, _)| live & (1u32 << *g) == 0);
        // All translations are proven before the first iteration. The
        // table register is free until the next guard or side exit.
        let mut spare = std::iter::once((0, TLB_BASE)).chain(spare);
        for q in &mut plan.ranges[..plan.len] {
            (q.saved, q.host) = spare.next()?;
            let stride = q.expr.stride;
            if q.high.checked_sub(q.low)? > 4096
                || stride & (q.width as i32 - 1) != 0
                || (stride != 0 && !stride.unsigned_abs().is_power_of_two())
            {
                return None;
            }
        }
        if plan.ranges[..plan.len].iter().all(|q| q.expr.stride == 0) {
            return None;
        }
        // A positive induction against a loop invariant proves a lower
        // bound on the trip count. Always test the actual final branch:
        // a BNE can skip its bound, and the final increment can wrap.
        let mut cursor = tail.a;
        let mut bound = tail.b;
        if tail.f == 1 && writes[cursor as usize] == 0 {
            std::mem::swap(&mut cursor, &mut bound);
        }
        let step = stride[cursor as usize];
        if matches!(tail.f, 1 | 4 | 6)
            && induction[cursor as usize]
            && step > 0
            && step.unsigned_abs().is_power_of_two()
            && writes[bound as usize] == 0
        {
            plan.branch = Some(BranchGuard {
                cursor,
                bound,
                stride: step,
                signed: tail.f == 4,
            });
            if plan.fregs == 0 && plan.word.is_some_and(|w| w.r == cursor) {
                plan.analyze_elision(ops);
            }
        }
        Some(plan)
    }
    fn analyze_elision(&mut self, ops: &[Ins]) {
        let mut inputs = 0u32;
        let mut defined = 1u32;
        for i in ops {
            let uses = match i.op {
                3 | 0x13 | 0x1b => 1u32 << i.a,
                0x23 | 0x33 | 0x3b | 0x63 => (1u32 << i.a) | (1u32 << i.b),
                _ => 0,
            };
            inputs |= uses & !defined;
            if matches!(i.op, 3 | 0x13 | 0x1b | 0x33 | 0x3b) && i.rd != 0 {
                defined |= 1u32 << i.rd;
            }
        }
        let Some(w) = self.word else { return };
        let mut live = inputs;
        let mut skip = 0u64;
        for (j, i) in ops[..ops.len() - 1].iter().enumerate().rev() {
            match i.op {
                3 => live &= !(1u32 << i.rd),
                0x23 => live |= 1u32 << i.b,
                0x13 | 0x1b | 0x33 | 0x3b => {
                    let bit = 1u32 << i.rd;
                    if i.rd == 0 || live & bit == 0 {
                        skip |= 1u64 << j;
                    } else {
                        live &= !bit;
                        live |= 1u32 << i.a;
                        if matches!(i.op, 0x33 | 0x3b) {
                            live |= 1u32 << i.b;
                        }
                    }
                }
                _ => {}
            }
        }
        // A loop-carried pointer/index used exclusively for address formation,
        // its own constant increment, or the proven branch can be advanced
        // once by the number of completed iterations before materialization.
        {
            let mut updates = 0u64;
            let mut valid = true;
            for (j, i) in ops[..ops.len() - 1].iter().enumerate() {
                if skip & (1u64 << j) != 0 {
                    continue;
                }
                if matches!(i.op, 0x13 | 0x1b) && i.rd == w.r && i.a == w.r && i.f == 0 {
                    updates |= 1u64 << j;
                    continue;
                }
                let touches = match i.op {
                    3 => i.rd == w.r,
                    0x23 => i.b == w.r,
                    0x13 | 0x1b => i.rd == w.r || i.a == w.r,
                    0x33 | 0x3b => i.rd == w.r || i.a == w.r || i.b == w.r,
                    _ => true,
                };
                if touches {
                    valid = false;
                    break;
                }
            }
            if valid && updates != 0 {
                skip |= updates;
                self.advance_word = true;
            }
        }
        if skip.count_ones() < 4 {
            self.advance_word = false;
            return;
        }
        self.skip = skip;
        for (j, i) in ops.iter().enumerate() {
            if matches!(i.op, 3 | 0x23) {
                self.offsets[j] -= self.ranges[self.access[j] as usize].low;
            }
        }
    }
}

impl Compiler {
    pub(super) fn counted_backedge(&mut self) {
        if let Some(p) = &self.fast_loop
            && p.branch.is_some()
            && !p.materialize
        {
            self.e.alu_i(true, D, 5, 1);
            let next = self.e.j(Some(5));
            self.e.patch(next, p.body);
        }
    }
    pub(super) fn loop_tail(&mut self, target: u64) -> Option<bool> {
        let accounted = if let Some(plan) = &self.fast_loop {
            if plan.materialize {
                self.e.load(A, CT, LOOP_LEFT);
                self.e.alu_i(true, A, 0, 1);
                self.e.rex(true, A, 0, A);
                self.e.v.extend([0x69, 0xc0]);
                self.e.d(self.done);
                self.e.rr(true, 0x29, BUD, A);
                self.e.restore_loop(plan);
                true
            } else if target == plan.head {
                if plan.branch.is_none() {
                    self.e.alu_i(true, D, 5, 1);
                    let next = self.e.j(Some(5));
                    self.e.patch(next, plan.body);
                }
                self.e.account_loop(self.done, true, 0);
                self.e.restore_loop(plan);
                let more = self.e.j(Some(15));
                self.e.patch(more, plan.entry);
                self.e.guest_pc(A, target, self.relative);
                self.e.leave_region();
                self.fixups.push((self.e.j(None), Target::Exit));
                return None;
            } else {
                if plan.branch.is_some() {
                    self.e.account_loop(self.done, true, 0);
                } else {
                    self.e.account_loop(self.done, false, self.done);
                }
                self.e.restore_loop(plan);
                true
            }
        } else {
            false
        };
        Some(accounted)
    }
    fn limit_loop(&mut self) {
        self.e.mem(true, &[0x3b], C, CT, LOOP_LEFT);
        let larger = self.e.j(Some(3));
        self.e.save(CT, LOOP_LEFT, C);
        self.e.here(larger);
    }
    fn loop_guard(&mut self, p: &LoopPlan, ops: &[Ins], extended: bool) {
        let n = ops.len() as u32;
        self.e.mov(A, BUD);
        if !extended {
            self.e.alu_i(false, A, 0, n as i32 - 1);
        }
        if n.is_power_of_two() {
            self.e.shift(false, A, 5, n.trailing_zeros() as u8);
        } else {
            self.e.rr(false, 0x31, D, D);
            self.e.imm(C, n as u64);
            self.e.v.extend([0xf7, 0xf1]);
        }
        if extended {
            self.e.rr(false, 0x85, A, A);
            self.check(4);
        }
        self.e.save(CT, LOOP_LEFT, A);
        if let Some(w) = p.word {
            let r = self.e.get(w.r, A);
            self.e.mov(A, r);
            let cap = i32::MAX - w.max_off;
            self.e.alu_i(true, A, 7, cap);
            self.check(7);
            self.e.imm(C, cap as u64);
            self.e.rr(true, 0x29, C, A);
            self.e.shift(false, C, 5, w.stride.trailing_zeros() as u8);
            self.e.alu_i(false, C, 0, 1);
            self.limit_loop();
        }
        if let Some(b) = p.branch {
            let r = self.e.get(b.bound, C);
            self.e.mov(C, r);
            let r = self.e.get(b.cursor, A);
            self.e.mov(A, r);
            self.e.rr(true, 0x29, C, A);
            self.check(if b.signed { 14 } else { 6 });
            self.e.alu_i(true, C, 5, 1);
            self.e.shift(true, C, 5, b.stride.trailing_zeros() as u8);
            self.e.alu_i(true, C, 0, 1);
            self.limit_loop();
        }
        for (k, q) in p.ranges[..p.len].iter().enumerate() {
            let span = q.high - q.low;
            let anchor = q.expr.offset(q.low).unwrap();
            anchor.emit(&mut self.e, A, C);
            self.e.rr(false, 0x89, C, A);
            self.e.alu_i(false, C, 4, 4095);
            self.e.alu_i(false, C, 7, 4096 - span);
            self.check(7);
            if q.expr.stride != 0 {
                if q.expr.stride > 0 {
                    self.e.v.extend([0xf7, 0xd9]);
                    self.e.alu_i(false, C, 0, 4096 - span);
                }
                self.e.shift(
                    false,
                    C,
                    5,
                    q.expr.stride.unsigned_abs().trailing_zeros() as u8,
                );
                self.e.alu_i(false, C, 0, 1);
                self.limit_loop();
            }
            // A is the exact first effective address of this access family.
            if p.elide {
                self.translated_address(q.width, q.write);
            } else {
                let bias = self.translated_bias(A, q.width, q.write);
                self.e.indexed(true, &[0x8b], A, TLB_BASE, D, bias);
            }
            self.e.save(CT, LOOP_BIAS + k as i32 * 8, A);
        }
        if let Some(rm) = p.round {
            self.check_round(rm);
        } else if p.fregs != 0 {
            self.enable_fp();
        }
        if p.elide {
            self.e.mem(true, &[0x83], 5, CT, LOOP_LEFT);
            self.e.b(1);
            self.check(14); // <=0, leave this region to the materializing version.
        }
    }
    pub(super) fn loop_elided_version(&mut self, mut p: LoopPlan, ops: &[Ins], extended: bool) {
        let start_len = self.e.v.len();
        p.entry = start_len;
        p.elide = true;
        self.loop_guard(&p, ops, extended);
        let mut guards = std::mem::take(&mut self.faults);
        self.e.enter_loop(&p);
        if p.ranges[..p.len].iter().any(|q| q.write) {
            self.e.rr(false, 0x31, C, C);
            self.e.save(CT, RSZ, C);
        }
        p.body = self.e.v.len();
        self.fast_loop = Some(p);
        for (j, &i) in ops[..ops.len() - 1].iter().enumerate() {
            if p.skip & (1u64 << j) != 0 {
                // Check legality using the same emitter, but omit its bytes.
                let at = self.e.v.len();
                if !self.arith(i) {
                    break;
                }
                self.e.v.truncate(at);
                self.e.spill = None;
                self.pc = self.pc.wrapping_add(i.len as u64);
                self.done += 1;
            } else if !self.emit(i) {
                break;
            }
        }
        if self.done != ops.len() as i32 - 1 || !self.faults.is_empty() || self.terminated {
            self.begin(p.head, self.translated, self.compressed, self.relative);
            return;
        }
        self.done += 1; // branch is proven taken for every eliminated iteration
        for q in &p.ranges[..p.len] {
            self.e.alu_i(true, q.host, 0, q.expr.stride);
        }
        self.e.alu_i(true, D, 5, 1);
        let next = self.e.j(Some(5));
        self.e.patch(next, p.body);
        // Do not exit with stale address temporaries, or re-enter code which
        // could fault or decode a newly modified instruction. Execute the
        // final, fully materializing iteration using the already proven host
        // pointers and the same immutable guest instruction snapshot.
        if p.advance_word {
            let w = p.word.unwrap();
            self.e.load(C, CT, LOOP_LEFT);
            if w.stride != 1 {
                self.e.rex(true, C, 0, C);
                self.e.v.extend([0x69, 0xc9]);
                self.e.d(w.stride);
            }
            let r = self.e.get(w.r, A);
            self.e.mov(A, r);
            self.e.rr(true, 0x01, A, C);
            self.e.v.extend([0x48, 0x63, 0xc0]);
            self.e.put(w.r, A);
        }
        p.materialize = true;
        self.pc = p.head;
        self.done = 0;
        self.fast_loop = Some(p);
        self.terminated = false;
        for &i in ops {
            if !self.emit(i) {
                break;
            }
        }
        if self.done != ops.len() as i32 || !self.terminated || !self.faults.is_empty() {
            self.begin(p.head, self.translated, self.compressed, self.relative);
            return;
        }
        // Only failures before the first guest instruction take the ordinary
        // version. Completed loops leave via their exact final branch.
        let normal = self.e.v.len();
        for &(at, _, _) in &guards {
            self.e.patch(at, normal);
        }
        guards.clear();
        self.faults = guards;
        self.pc = p.head;
        self.done = 0;
        self.terminated = false;
        self.fast_loop = None;
    }
    pub(super) fn loop_version(&mut self, mut p: LoopPlan, ops: &[Ins], extended: bool) {
        p.entry = self.e.v.len();
        self.loop_guard(&p, ops, extended);
        let mut guards = std::mem::take(&mut self.faults);
        self.e.enter_loop(&p);
        if p.fregs == 0 && p.ranges[..p.len].iter().any(|q| q.write) {
            // All stores in the versioned block are now checked, and the
            // pure body has no additional reservation or trap-producing op.
            self.e.rr(false, 0x31, C, C);
            self.e.save(CT, RSZ, C);
        }
        p.body = self.e.v.len();
        self.fast_loop = Some(p);
        for &i in ops {
            if !self.emit(i) {
                break;
            }
        }
        // Any unsupported instruction cancels this alternate version entirely.
        if self.done != ops.len() as i32
            || !self.terminated
            || (p.fregs == 0 && !self.faults.is_empty())
        {
            self.begin(p.head, self.translated, self.compressed, self.relative);
            return;
        }
        // All page and rounding checks precede the loop. A floating-point
        // operation can still need exact NaN handling on any iteration.
        // Charge only completed iterations and the prefix before that op.
        for (at, pc, done) in self.faults.drain(..) {
            self.fixups.push((at, Target::Cold(self.cold.v.len())));
            self.cold.account_loop(ops.len() as i32, false, done);
            self.cold.restore_loop(&p);
            self.cold.leave_region();
            self.cold.imm(A, pc);
            self.fixups.push((self.cold.j(None), Target::Fault(0)));
        }
        self.fp_enabled = false;
        self.fp_written = false;
        self.fp_round = None;
        self.doubles.fill(None);
        self.reservation_cleared = false;
        let normal = self.e.v.len();
        for &(at, _, _) in &guards {
            self.e.patch(at, normal);
        }
        guards.clear();
        self.faults = guards;
        self.pc = p.head;
        self.done = 0;
        self.terminated = false;
        self.fast_loop = None;
    }
    pub(super) fn loop_bias(&self) -> Option<u8> {
        let p = self.fast_loop.as_ref()?;
        Some(p.ranges[p.access[self.done as usize] as usize].host)
    }
    pub(super) fn loop_memory(&mut self, i: Ins) -> bool {
        let Some(p) = self.fast_loop.as_ref() else {
            return false;
        };
        let j = self.done as usize;
        let host = p.ranges[p.access[j] as usize].host;
        if p.elide {
            self.e.memory_value(i, host, None, p.offsets[j]);
        } else {
            let base = self.e.get(i.a, A);
            self.e.memory_value(i, host, Some(base), i.imm as i32);
            if i.op == 0x23 && p.fregs != 0 {
                self.cancel_reservation();
            }
        }
        true
    }
}

impl E {
    // A translated loop observes neither cycle CSRs nor interrupts in
    // its body. Budget is charged in aggregate at the identical block boundary,
    // bounded at entry by ceil(remaining / block length).
    fn account_loop(&mut self, len: i32, exhausted: bool, prefix: i32) {
        self.load(A, CT, LOOP_LEFT);
        if !exhausted {
            self.rr(true, 0x29, A, D);
        }
        self.rex(true, A, 0, A);
        self.v.extend([0x69, 0xc0]);
        self.d(len);
        self.finish(prefix);
        self.rr(true, 0x29, BUD, A);
    }
    fn transfer_doubles(&mut self, plan: &LoopPlan, spill: bool) {
        let mut mask = if spill { plan.written } else { plan.fregs };
        if mask == 0 {
            return;
        }
        self.load(D, CT, FP);
        while mask != 0 {
            let g = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            self.b(0xf2);
            self.mem(
                false,
                &[0x0f, if spill { 0x11 } else { 0x10 }],
                plan.xmm(g),
                D,
                g as i32 * 8,
            );
        }
    }
    fn enter_loop(&mut self, plan: &LoopPlan) {
        for (k, q) in plan.ranges[..plan.len].iter().enumerate() {
            if q.host != TLB_BASE {
                self.save(G, x_offset(q.saved), q.host);
            }
            self.load(q.host, CT, LOOP_BIAS + k as i32 * 8);
        }
        // A first-iteration fault can precede a destination's first write.
        self.transfer_doubles(plan, false);
        // Guarded accesses need neither a TLB index nor an FP file pointer.
        // The admitted integer operations never use RDX implicitly.
        self.load(D, CT, LOOP_LEFT);
    }
    fn restore_loop(&mut self, plan: &LoopPlan) {
        self.transfer_doubles(plan, true);
        self.load(TLB_BASE, CT, PAGES);
        for q in &plan.ranges[1..plan.len] {
            self.load(q.host, G, x_offset(q.saved));
        }
    }
}
