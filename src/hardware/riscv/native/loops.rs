//! Page-bounded versions of pure integer guest loops. The original body is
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
        if out.terms.iter().filter(|v| **v != 0).count() > 2 {
            return None;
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
    base: u8,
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
    less: bool,
}
#[derive(Clone, Copy)]
pub(super) struct LoopPlan {
    ranges: [LoopRange; 2],
    len: usize,
    head: u64,
    entry: usize,
    body: usize,
    counter: Option<(u8, u8)>,
    access: [u8; 48],
    word: Option<WordInduction>,
    simple: bool,
    elide: bool,
    materialize: bool,
    offsets: [i32; 48],
    skip: u64,
    branch: Option<BranchGuard>,
    advance_word: bool,
}
impl LoopPlan {
    pub(super) fn can_elide(&self) -> bool {
        self.branch.is_some()
    }
    pub(super) fn simple_analyze(
        start: u64,
        ops: &[Ins],
        translated: bool,
        compressed: bool,
    ) -> Option<Self> {
        if !translated || ops.len() < 5 {
            return None;
        }
        let mut plan = Self {
            ranges: [LoopRange::default(); 2],
            len: 0,
            head: start,
            entry: 0,
            body: 0,
            counter: None,
            access: [0; 48],
            word: None,
            simple: true,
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
            if matches!(i.op, 3 | 0x23) {
                let w = i.op == 0x23;
                let n = 1 << (i.f & 3);
                if let Some(range) = plan.ranges[..plan.len].iter().find(|r| r.base == i.a) {
                    if range.write != w || range.width != n {
                        return None;
                    }
                } else {
                    if plan.len == 2 || i.a == 0 {
                        return None;
                    }
                    plan.ranges[plan.len] = LoopRange {
                        base: i.a,
                        write: w,
                        width: n,
                        low: i32::MAX,
                        high: i32::MIN,
                        ..Default::default()
                    };
                    plan.len += 1;
                }
            }
            pc = pc.wrapping_add(i.len as u64);
        }
        if ops.last()?.op != 0x63 || mem < 2 {
            return None;
        }
        let mut spare = MAP.into_iter().filter(|(g, _)| live & (1u32 << *g) == 0);
        for q in &mut plan.ranges[..plan.len] {
            (q.saved, q.host) = spare.next()?;
            let n = q.width as i32;
            let mut shift = 0i32;
            for i in ops {
                if matches!(i.op, 3 | 0x23) && i.a == q.base {
                    let off = shift + i.imm as i32;
                    if q.low != i32::MAX && (off - q.low) & (n - 1) != 0 {
                        return None;
                    }
                    q.low = q.low.min(off);
                    q.high = q.high.max(off + n);
                }
                if matches!(i.op, 3 | 0x13 | 0x1b | 0x33 | 0x3b) && i.rd == q.base {
                    if i.op != 0x13 || i.f != 0 || i.a != q.base {
                        return None;
                    }
                    shift += i.imm as i32;
                }
            }
            if q.high - q.low > 4096
                || shift & (n - 1) != 0
                || (shift != 0 && !shift.unsigned_abs().is_power_of_two())
            {
                return None;
            }
            q.expr = Affine::initial(q.base as usize, shift);
        }
        for (j, i) in ops.iter().enumerate() {
            if matches!(i.op, 3 | 0x23) {
                plan.access[j] = plan.ranges[..plan.len].iter().position(|q| q.base == i.a)? as u8;
            }
        }
        plan.counter = spare.next();
        if plan.ranges[..plan.len].iter().all(|q| q.expr.stride == 0) {
            return None;
        }
        Some(plan)
    }
    pub(super) fn analyze(
        start: u64,
        ops: &[Ins],
        translated: bool,
        compressed: bool,
    ) -> Option<Self> {
        if !translated || ops.len() < 5 || ops.len() > 48 {
            return None;
        }
        let mut plan = Self {
            ranges: Default::default(),
            len: 0,
            head: start,
            entry: 0,
            body: 0,
            counter: None,
            access: [0; 48],
            word: None,
            simple: false,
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
        if ops.last()?.op != 0x63 || mem < 2 {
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
            if matches!(i.op, 3 | 0x23) {
                let mut e = a.expr()?.offset(i.imm as i32)?;
                let off = e.off;
                e.off = 0;
                let write = i.op == 0x23;
                let width = 1 << (f & 3);
                let k = if let Some(k) = plan.ranges[..plan.len]
                    .iter()
                    .position(|q| q.expr == e && q.write == write && q.width == width)
                {
                    k
                } else {
                    if plan.len == 2 {
                        return None;
                    }
                    let k = plan.len;
                    plan.len += 1;
                    plan.ranges[k] = LoopRange {
                        base: 0,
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
        let mut spare = MAP.into_iter().filter(|(g, _)| live & (1u32 << *g) == 0);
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
        plan.counter = spare.next();
        if plan.ranges[..plan.len].iter().all(|q| q.expr.stride == 0) {
            return None;
        }
        plan.analyze_elision(ops);
        Some(plan)
    }
    fn analyze_elision(&mut self, ops: &[Ins]) {
        let last = ops[ops.len() - 1];
        if !matches!(last.f, 1 | 6) {
            return;
        }
        let mut inputs = 0u32;
        let mut defined = 1u32;
        let mut writes = 0u32;
        for i in ops {
            let uses = match i.op {
                3 | 0x13 | 0x1b => 1u32 << i.a,
                0x23 | 0x33 | 0x3b | 0x63 => (1u32 << i.a) | (1u32 << i.b),
                _ => 0,
            };
            inputs |= uses & !defined;
            if matches!(i.op, 3 | 0x13 | 0x1b | 0x33 | 0x3b) && i.rd != 0 {
                defined |= 1u32 << i.rd;
                writes |= 1u32 << i.rd;
            }
        }
        let Some(w) = self.word else { return };
        let bound = if last.a == w.r {
            last.b
        } else if last.f == 1 && last.b == w.r {
            last.a
        } else {
            return;
        };
        if bound == 0 || writes & (1u32 << bound) != 0 {
            return;
        }
        let branch = BranchGuard {
            cursor: w.r,
            bound,
            stride: w.stride,
            less: last.f == 6,
        };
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
        self.branch = Some(branch);
        self.skip = skip;
        for (j, i) in ops.iter().enumerate() {
            if matches!(i.op, 3 | 0x23) {
                self.offsets[j] -= self.ranges[self.access[j] as usize].low;
            }
        }
    }
}

impl Compiler {
    pub(super) fn loop_tail(&mut self, target: u64) -> Option<bool> {
        let accounted = if let Some(plan) = self.fast_loop {
            if plan.materialize {
                self.e.load(A, CT, LOOP_INITIAL);
                self.e.alu_i(true, A, 0, 1);
                self.e.rex(true, A, 0, A);
                self.e.v.extend([0x69, 0xc0]);
                self.e.d(self.done);
                self.e.rr(true, 0x29, BUD, A);
                self.restore_loop(plan);
                true
            } else if target == plan.head {
                if let Some((_, r)) = plan.counter {
                    self.e.alu_i(true, r, 5, 1);
                } else {
                    self.e.mem(true, &[0x83], 5, CT, LOOP_LEFT);
                    self.e.b(1);
                }
                let next = self.e.j(Some(5));
                self.e.patch(next, plan.body);
                self.account_loop(plan, false);
                self.restore_loop(plan);
                let more = self.e.j(Some(15));
                self.e.patch(more, plan.entry);
                self.e.guest_pc(A, target, self.relative);
                self.exits.push(self.e.j(None));
                return None;
            } else {
                self.account_loop(plan, true);
                self.restore_loop(plan);
                true
            }
        } else {
            false
        };
        Some(accounted)
    }
    // A translated pure loop observes neither cycle CSRs nor interrupts in
    // its body. Budget is charged in aggregate at the identical block boundary,
    // bounded at entry by ceil(remaining / block length).
    fn account_loop(&mut self, p: LoopPlan, last: bool) {
        self.e.load(A, CT, LOOP_INITIAL);
        if last {
            if let Some((_, r)) = p.counter {
                self.e.rr(true, 0x29, A, r);
            } else {
                self.e.mem(true, &[0x2b], A, CT, LOOP_LEFT);
            }
            self.e.alu_i(true, A, 0, 1);
        }
        self.e.rex(true, A, 0, A);
        self.e.v.extend([0x69, 0xc0]);
        self.e.d(self.done);
        self.e.rr(true, 0x29, BUD, A);
    }
    fn restore_loop(&mut self, plan: LoopPlan) {
        for q in &plan.ranges[..plan.len] {
            self.e.load(q.host, G, q.saved as i32 * 8);
        }
        if let Some((g, r)) = plan.counter {
            self.e.load(r, G, g as i32 * 8);
        }
    }
    fn limit_loop(&mut self) {
        self.e.mem(true, &[0x3b], C, CT, LOOP_LEFT);
        let larger = self.e.j(Some(3));
        self.e.save(CT, LOOP_LEFT, C);
        self.e.here(larger);
    }
    fn loop_guard(&mut self, p: LoopPlan, ops: &[Ins], extended: bool) {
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
        if p.elide {
            let b = p.branch.unwrap();
            let r = self.e.get(b.bound, C);
            self.e.mov(C, r);
            if p.word.is_some() {
                self.e.alu_i(true, C, 7, i32::MAX);
                self.check(7);
            }
            let r = self.e.get(b.cursor, A);
            self.e.mov(A, r);
            self.e.rr(true, 0x29, C, A);
            self.check(6);
            if b.less {
                self.e.alu_i(true, C, 5, 1);
                self.e.shift(true, C, 5, b.stride.trailing_zeros() as u8);
                self.e.alu_i(true, C, 0, 1);
            } else {
                self.e.rex(true, 0, 0, C);
                self.e.v.extend([0xf7, 0xc1]);
                self.e.d(b.stride - 1);
                self.check(5);
                self.e.shift(true, C, 5, b.stride.trailing_zeros() as u8);
            }
            self.limit_loop();
        }
        if p.simple {
            for (k, q) in p.ranges[..p.len].iter().enumerate() {
                let span = q.high - q.low;
                let b = self.e.get(q.base, C);
                self.e.mem(false, &[0x8d], C, b, q.low);
                self.e.alu_i(false, C, 4, 4095);
                self.e.alu_i(false, C, 7, 4096 - span);
                self.check(7);
                if q.expr.stride != 0 {
                    if q.expr.stride > 0 {
                        self.e.rex(false, 0, 0, C);
                        self.e.v.extend([0xf7, 0xd9]); // neg ecx
                        self.e.alu_i(false, C, 0, 4096 - span);
                    }
                    self.e.shift(
                        false,
                        C,
                        5,
                        q.expr.stride.unsigned_abs().trailing_zeros() as u8,
                    );
                    self.e.alu_i(false, C, 0, 1);
                    self.e.mem(true, &[0x3b], C, CT, LOOP_LEFT);
                    let larger = self.e.j(Some(3));
                    self.e.save(CT, LOOP_LEFT, C);
                    self.e.here(larger);
                }
                self.address(q.base, q.low as i64, q.width, q.write);
                let b = self.e.get(q.base, C);
                self.e.mem(true, &[0x8d], C, b, q.low);
                self.e.rr(true, 0x29, A, C);
                self.e.save(CT, LOOP_BIAS + k as i32 * 8, A);
            }
        } else {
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
                self.translated_address(q.width, q.write);
                if !p.elide {
                    anchor.emit(&mut self.e, D, C);
                    self.e.rr(true, 0x29, A, D);
                }
                self.e.save(CT, LOOP_BIAS + k as i32 * 8, A);
            }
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
        self.loop_guard(p, ops, extended);
        let mut guards = std::mem::take(&mut self.faults);
        for (k, q) in p.ranges[..p.len].iter().enumerate() {
            self.e.save(G, q.saved as i32 * 8, q.host);
            self.e.load(q.host, CT, LOOP_BIAS + k as i32 * 8);
        }
        self.e.load(A, CT, LOOP_LEFT);
        self.e.save(CT, LOOP_INITIAL, A);
        if let Some((g, r)) = p.counter {
            self.e.save(G, g as i32 * 8, r);
            self.e.mov(r, A);
        }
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
        if let Some((_, r)) = p.counter {
            self.e.alu_i(true, r, 5, 1);
        } else {
            self.e.mem(true, &[0x83], 5, CT, LOOP_LEFT);
            self.e.b(1);
        }
        let next = self.e.j(Some(5));
        self.e.patch(next, p.body);
        // Do not exit with stale address temporaries, or re-enter code which
        // could fault or decode a newly modified instruction. Execute the
        // final, fully materializing iteration using the already proven host
        // pointers and the same immutable guest instruction snapshot.
        if p.advance_word {
            let w = p.word.unwrap();
            self.e.load(C, CT, LOOP_INITIAL);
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
        self.checked = None;
        self.reuse_load = false;
    }
    pub(super) fn loop_version(&mut self, mut p: LoopPlan, ops: &[Ins], extended: bool) {
        p.entry = self.e.v.len();
        self.loop_guard(p, ops, extended);
        let mut guards = std::mem::take(&mut self.faults);
        for (k, q) in p.ranges[..p.len].iter().enumerate() {
            self.e.save(G, q.saved as i32 * 8, q.host);
            self.e.load(q.host, CT, LOOP_BIAS + k as i32 * 8);
        }
        self.e.load(A, CT, LOOP_LEFT);
        self.e.save(CT, LOOP_INITIAL, A);
        if let Some((g, r)) = p.counter {
            self.e.save(G, g as i32 * 8, r);
            self.e.mov(r, A);
        }
        if p.ranges[..p.len].iter().any(|q| q.write) {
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
        if self.done != ops.len() as i32 || !self.terminated || !self.faults.is_empty() {
            self.begin(p.head, self.translated, self.compressed, self.relative);
            return;
        }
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
        self.checked = None;
        self.reuse_load = false;
    }
    pub(super) fn loop_memory(&mut self, i: Ins, n: u8, write: bool, f: u8) -> Option<bool> {
        let p = self.fast_loop?;
        let q = &p.ranges[p.access[self.done as usize] as usize];
        let e = &mut self.e;
        let b = if p.elide { q.host } else { e.get(i.a, A) };
        let disp = if p.elide {
            p.offsets[self.done as usize]
        } else {
            i.imm as i32
        };
        let access = |e: &mut E, w: bool, op: &[u8], r: u8| {
            if p.elide {
                e.mem(w, op, r, b, disp)
            } else {
                e.indexed(w, op, r, q.host, b, disp)
            }
        };
        if write {
            let r = e.get(i.b, C);
            if n == 2 {
                e.b(0x66)
            }
            if n == 1 && (4..8).contains(&r) {
                e.b(0x40)
            }
            access(e, n == 8, &[if n == 1 { 0x88 } else { 0x89 }], r);
        } else {
            let r = mapped(i.rd).unwrap_or(C);
            if n == 4 && f == 2 {
                access(e, true, &[0x63], r)
            } else if n <= 2 {
                access(
                    e,
                    f < 4,
                    &[
                        0x0f,
                        match (n, f < 4) {
                            (1, true) => 0xbe,
                            (2, true) => 0xbf,
                            (1, false) => 0xb6,
                            _ => 0xb7,
                        },
                    ],
                    r,
                )
            } else {
                access(e, n == 8, &[0x8b], r)
            }
            e.put(i.rd, r);
        }
        Some(true)
    }
}
