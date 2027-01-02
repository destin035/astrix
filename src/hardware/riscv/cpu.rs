use super::{decode::Ins, *};
pub(super) const BLOCK_LEN: usize = 16;
#[derive(Clone, Copy)]
pub(super) struct Block {
    epoch: u64,
    fetch_satp: u64,
    fetch_mode: u8,
    start: u64,
    len: usize,
    ops: [Ins; BLOCK_LEN],
}
pub(in crate::hardware) struct Blocks(
    Box<[Block]>,
    #[cfg(target_arch = "x86_64")] super::native::Pool,
);
impl Blocks {
    pub fn new() -> Self {
        Self(
            vec![
                Block {
                    epoch: 0,
                    fetch_satp: 0,
                    fetch_mode: 3,
                    start: 1,
                    len: 0,
                    ops: [Ins::default(); BLOCK_LEN]
                };
                1024
            ]
            .into_boxed_slice(),
            #[cfg(target_arch = "x86_64")]
            super::native::Pool::new(),
        )
    }
    pub(super) fn get<'a>(
        blocks: &'a mut [Block],
        h: &mut Hart,
        b: &mut impl Bus,
    ) -> Res<&'a [Ins]> {
        let start = h.pc;
        let i =
            ((start >> 1) ^ (start >> 12) ^ (u64::from(h.mode) << 8)) as usize & (blocks.len() - 1);
        let entry = &mut blocks[i];
        if entry.len == 0
            || entry.start != start
            || entry.epoch != h.decode_epoch()
            || entry.fetch_mode != h.mode
            || entry.fetch_satp != h.fetch_satp()
        {
            Self::fill(entry, h, b, start)?
        }
        Ok(&entry.ops[..entry.len])
    }
    #[cold]
    fn fill(e: &mut Block, h: &mut Hart, b: &mut impl Bus, start: u64) -> Res<()> {
        let mut pc = start;
        for n in 0..BLOCK_LEN {
            if n != 0 && (pc >> 12 != start >> 12 || pc & 4095 == 4094) {
                break;
            }
            let ins = match h.decode_at(b, pc) {
                Ok(ins) => ins,
                Err(f) if n == 0 => return Err(f),
                Err(_) => break,
            };
            if n != 0 && matches!(ins.op, 0x73 | 0x0f) {
                break;
            }
            e.ops[n] = ins;
            e.len = n + 1;
            if matches!(ins.op, 0 | 0x63 | 0x67 | 0x6f | 0x73 | 0x0f) {
                break;
            }
            pc = pc.wrapping_add(ins.len as u64);
        }
        e.start = start;
        e.epoch = h.decode_epoch();
        e.fetch_mode = h.mode;
        e.fetch_satp = h.fetch_satp();
        Ok(())
    }
}
#[derive(Clone, Copy)]
pub(super) struct Translation {
    pub(super) domain: u64,
    pub(super) fence: u64,
    pub vpn: u64,
    pub base: u64,
}
pub(in crate::hardware) struct Hart {
    pub(super) isa: Isa,
    pub(super) x: [u64; 32],
    pub(super) fp: [u64; 32],
    pub(super) pc: u64,
    pub(super) mode: u8,
    pub csrs: Box<[u64; 4096]>,
    pub wait: bool,
    pub(super) interrupt_check: bool,
    pub devices: u64,
    pub(super) cycles: u64,
    pub(super) retired: u64,
    pub(super) reservation: Option<(u64, u8)>,
    pub(super) tlb: Box<[[Translation; 256]; 3]>,
    pub(super) epoch: u64,
    #[cfg(target_arch = "x86_64")]
    native_access: Option<(usize, u64, u64)>,
    pub(super) generation: u64,
    pub(super) instruction_fence: u64,
    pub(super) mapping_fence: u64,
    // A local fence must cover a previously cached superpage as a whole,
    // even when the fast TLB represents it with individual 4 KiB entries.
    pub(super) superpages: [std::collections::HashSet<u64>; 2],
    #[cfg(target_arch = "x86_64")]
    pending_fence: Option<u64>,
}

impl Hart {
    pub fn new(pc: u64, isa: Isa) -> Self {
        let mut csrs = Box::new([0; 4096]);
        csrs[0x300] = (2 << 32) | (2 << 34);
        Self {
            x: [0; 32],
            fp: [0; 32],
            pc,
            isa,
            mode: 3,
            csrs,
            wait: false,
            interrupt_check: false,
            devices: 0,
            cycles: 0,
            retired: 0,
            reservation: None,
            tlb: Box::new(
                [[Translation {
                    domain: 0,
                    fence: 0,
                    vpn: u64::MAX,
                    base: 0,
                }; 256]; 3],
            ),
            epoch: 0,
            #[cfg(target_arch = "x86_64")]
            native_access: None,
            generation: 0,
            instruction_fence: 0,
            mapping_fence: 0,
            superpages: Default::default(),
            #[cfg(target_arch = "x86_64")]
            pending_fence: None,
        }
    }
    pub fn context_changed(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }
    pub fn flush_i(&mut self) {
        self.instruction_fence = self.instruction_fence.wrapping_add(1);
        self.flush();
    }
    pub fn flush(&mut self) {
        self.superpages.iter_mut().for_each(|s| s.clear());
        self.mapping_fence = self.mapping_fence.wrapping_add(1);
        self.context_changed();
        self.generation = self.generation.wrapping_add(1);
    }
    pub(super) fn fence_address(&mut self, va: u64) {
        if self.superpages[0].contains(&(va >> 21)) || self.superpages[1].contains(&(va >> 30)) {
            self.flush();
            return;
        }
        let vpn = va >> 12;
        for tlb in self.tlb.iter_mut() {
            let e = &mut tlb[vpn as usize & 255];
            if e.vpn == vpn {
                e.vpn = u64::MAX;
            }
        }
        // Includes decoded instructions straddling a page boundary.
        self.generation = self.generation.wrapping_add(1);
        #[cfg(target_arch = "x86_64")]
        {
            self.pending_fence = Some(va);
        }
    }
    #[inline]
    fn decode_epoch(&self) -> u64 {
        if self.fetch_satp() >> 60 == 0 {
            self.instruction_fence
        } else {
            self.generation
        }
    }
    #[inline]
    fn fetch_satp(&self) -> u64 {
        if self.mode == 3 { 0 } else { self.csrs[0x180] }
    }
    #[inline]
    fn jump(&self, to: u64) -> Res<u64> {
        if !self.isa.has(Isa::C) && to & 2 != 0 {
            Err(Fault(0, to))
        } else {
            Ok(to)
        }
    }
    fn decode_at(&mut self, b: &mut impl Bus, pc: u64) -> Res<Ins> {
        if pc & 1 != 0 {
            return Err(Fault(0, pc));
        }
        let p = self.translate(b, pc, 0)?;
        let lo = b.fetch16(p).ok_or(Fault(1, pc))? as u32;
        let w = if lo & 3 == 3 {
            let va = pc.wrapping_add(2);
            let p = if pc & 4095 == 4094 {
                self.translate(b, va, 0)?
            } else {
                p + 2
            };
            lo | ((b.fetch16(p).ok_or(Fault(1, va))? as u32) << 16)
        } else {
            lo
        };
        let mut i = Ins::new(w);
        if !self.isa.permits(i) {
            i.op = 0;
        }
        Ok(i)
    }
    #[inline]
    pub(super) fn load(&mut self, b: &mut impl Bus, va: u64, n: u8) -> Res<u64> {
        if va & (n as u64 - 1) != 0 {
            return Err(Fault(4, va));
        }
        let p = self.translate(b, va, 1)?;
        let v = b.load(p, n).ok_or(Fault(5, va))?;
        #[cfg(target_arch = "x86_64")]
        self.remember(b, 1, va, p);
        Ok(v)
    }
    #[inline]
    pub(super) fn store(&mut self, b: &mut impl Bus, va: u64, n: u8, v: u64) -> Res<()> {
        if va & (n as u64 - 1) != 0 {
            return Err(Fault(6, va));
        }
        let p = self.translate(b, va, 2)?;
        self.reservation = None;
        if let StoreEffect::EndSlice = b.store(p, n, v).ok_or(Fault(7, va))? {
            return Err(Exit::BoardEvent);
        }
        #[cfg(target_arch = "x86_64")]
        self.remember(b, 2, va, p);
        Ok(())
    }
    #[cfg(target_arch = "x86_64")]
    pub(super) fn data_translation(&self) -> bool {
        let s = self.csrs[0x300];
        let m = if self.mode == 3 && s & (1 << 17) != 0 {
            ((s >> 11) & 3) as u8
        } else {
            self.mode
        };
        m != 3 && self.csrs[0x180] >> 60 != 0
    }
    #[cfg(target_arch = "x86_64")]
    fn remember(&mut self, b: &mut impl Bus, kind: usize, va: u64, pa: u64) {
        if !self.data_translation() {
            return;
        }
        if let Some((ptr, base, len)) = b.native_ram() {
            let i = pa.wrapping_sub(base);
            if i < len {
                self.native_access = Some((kind, va, ptr + i));
            }
        }
    }
    pub fn slice(&mut self, b: &mut impl Bus, blocks: &mut Blocks) {
        let mut left = 1536usize;
        while left > 0 {
            #[cfg(target_arch = "x86_64")]
            let fallback = if let Some(out) = blocks.1.run(self, b, &mut blocks.0, left) {
                self.pc = out.pc;
                let inh = self.csrs[0x320];
                if inh & 1 == 0 {
                    self.cycles = self.cycles.wrapping_add(out.done as u64);
                }
                if inh & 4 == 0 {
                    self.retired = self.retired.wrapping_add(out.done as u64);
                }
                left = left.saturating_sub(out.done);
                use super::native::Resume;
                match out.resume {
                    Resume::Dispatch => continue,
                    Resume::Interrupt => {
                        self.devices = b.interrupt_lines();
                        self.service_interrupt();
                        continue;
                    }
                    Resume::Interpret => {
                        if left == 0 {
                            return;
                        }
                        true
                    }
                    Resume::Ecall | Resume::Sret => {
                        if inh & 1 == 0 {
                            self.cycles = self.cycles.wrapping_add(1);
                        }
                        if matches!(out.resume, Resume::Ecall) {
                            self.trap(8 + self.mode as u64, 0, false);
                            return;
                        }
                        let Some(pc) = self.sret() else {
                            self.trap(2, 0x10200073, false);
                            return;
                        };
                        self.pc = pc;
                        if inh & 4 == 0 {
                            self.retired = self.retired.wrapping_add(1);
                        }
                        left -= 1;
                        self.devices = b.interrupt_lines();
                        self.service_interrupt();
                        continue;
                    }
                }
            } else {
                false
            };
            #[cfg(not(target_arch = "x86_64"))]
            let fallback = false;
            let single;
            let ops = if fallback {
                single = match self.decode_at(b, self.pc) {
                    Ok(i) => [i],
                    Err(Exit::BoardEvent) => return,
                    Err(Fault(c, v)) => {
                        self.trap(c, v, false);
                        return;
                    }
                };
                &single[..]
            } else {
                match Blocks::get(&mut blocks.0, self, b) {
                    Ok(ops) => ops,
                    Err(Exit::BoardEvent) => return,
                    Err(Fault(c, v)) => {
                        if self.csrs[0x320] & 1 == 0 {
                            self.cycles = self.cycles.wrapping_add(1);
                        }
                        self.trap(c, v, false);
                        return;
                    }
                }
            };
            let n = ops.len().min(left);
            let mut done = 0;
            let inhibit = self.csrs[0x320];
            for &op in &ops[..n] {
                match self.step(b, op) {
                    Ok(pc) => {
                        self.pc = pc;
                        #[cfg(target_arch = "x86_64")]
                        if let Some(va) = self.pending_fence.take() {
                            blocks.1.fence_address(va);
                        }
                        done += 1;
                        #[cfg(target_arch = "x86_64")]
                        if let Some((kind, va, ptr)) = self.native_access.take() {
                            blocks.1.remember(self, kind, va, ptr);
                        }
                    }
                    Err(Exit::BoardEvent) => return,
                    Err(Fault(c, v)) => {
                        if inhibit & 1 == 0 {
                            self.cycles = self.cycles.wrapping_add(done + 1)
                        }
                        if inhibit & 4 == 0 {
                            self.retired = self.retired.wrapping_add(done)
                        }
                        self.trap(c, v, false);
                        return;
                    }
                }
            }
            let op = ops[0]; // a SYSTEM instruction always occupies a block alone
            let explicit = if op.op == 0x73 && op.f != 0 && (op.f & 3 == 1 || op.a != 0) {
                op.word >> 20
            } else {
                0
            };
            if inhibit & 1 == 0 && explicit != 0xb00 {
                self.cycles = self.cycles.wrapping_add(done)
            }
            if inhibit & 4 == 0 && explicit != 0xb02 {
                self.retired = self.retired.wrapping_add(done)
            }
            if std::mem::take(&mut self.interrupt_check) {
                self.devices = b.interrupt_lines();
                self.service_interrupt();
            }
            if self.wait {
                return;
            }
            left -= n;
        }
    }
    #[inline]
    fn step(&mut self, b: &mut impl Bus, i: Ins) -> Res<u64> {
        let a = self.x[i.a as usize];
        let v = self.x[i.b as usize];
        let f = i.f;
        let w = i.word;
        let fun = w >> 25;
        let bad = Fault(2, i.raw as u64);
        let mut next = self.pc.wrapping_add(i.len as u64);
        let k = i.imm;
        let dest = i.rd as usize;
        let result = match i.op {
            0x37 => k,
            0x17 => self.pc.wrapping_add(k),
            0x6f => {
                let link = next;
                next = self.jump(self.pc.wrapping_add(k))?;
                link
            }
            0x67 if f == 0 => {
                let link = next;
                next = self.jump(a.wrapping_add(k) & !1)?;
                link
            }
            0x63 => {
                let cond = match f {
                    0 => a == v,
                    1 => a != v,
                    4 => (a as i64) < v as i64,
                    5 => (a as i64) >= v as i64,
                    6 => a < v,
                    7 => a >= v,
                    _ => return Err(bad),
                };
                return if cond {
                    self.jump(self.pc.wrapping_add(k))
                } else {
                    Ok(next)
                };
            }
            3 if f < 7 => {
                let n = 1 << (f & 3);
                let z = self.load(b, a.wrapping_add(k), n)?;
                match f {
                    0 => z as i8 as i64 as u64,
                    1 => z as i16 as i64 as u64,
                    2 => z as i32 as i64 as u64,
                    _ => z,
                }
            }
            0x23 if f < 4 => {
                self.store(b, a.wrapping_add(k), 1 << f, v)?;
                return Ok(next);
            }
            0x13 => match f {
                0 => a.wrapping_add(k),
                1 if w >> 26 == 0 => a << (k & 63),
                2 => u64::from((a as i64) < k as i64),
                3 => u64::from(a < k),
                4 => a ^ k,
                5 if w >> 26 == 0 => a >> (k & 63),
                5 if w >> 26 == 16 => ((a as i64) >> (k & 63)) as u64,
                6 => a | k,
                7 => a & k,
                _ => return Err(bad),
            },
            0x1b => {
                let n = match f {
                    0 => (a as u32).wrapping_add(k as u32),
                    1 if fun == 0 => (a as u32) << (k & 31),
                    5 if fun == 0 => (a as u32) >> (k & 31),
                    5 if fun == 32 => ((a as i32) >> (k & 31)) as u32,
                    _ => return Err(bad),
                };
                n as i32 as i64 as u64
            }
            0x33 => match (fun, f) {
                (0, 0) => a.wrapping_add(v),
                (32, 0) => a.wrapping_sub(v),
                (0, 1) => a << (v & 63),
                (0, 2) => u64::from((a as i64) < v as i64),
                (0, 3) => u64::from(a < v),
                (0, 4) => a ^ v,
                (0, 5) => a >> (v & 63),
                (32, 5) => ((a as i64) >> (v & 63)) as u64,
                (0, 6) => a | v,
                (0, 7) => a & v,
                (1, 0) => a.wrapping_mul(v),
                (1, 1) => (((a as i64 as i128) * (v as i64 as i128)) >> 64) as u64,
                (1, 2) => (((a as i64 as i128) * (v as i128)) >> 64) as u64,
                (1, 3) => (((a as u128) * (v as u128)) >> 64) as u64,
                (1, 4) => {
                    if v == 0 {
                        u64::MAX
                    } else {
                        (a as i64).wrapping_div(v as i64) as u64
                    }
                }
                (1, 5) => a.checked_div(v).unwrap_or(u64::MAX),
                (1, 6) => {
                    if v == 0 {
                        a
                    } else {
                        (a as i64).wrapping_rem(v as i64) as u64
                    }
                }
                (1, 7) => a.checked_rem(v).unwrap_or(a),
                _ => return Err(bad),
            },
            0x3b => {
                let (a, v) = (a as u32, v as u32);
                let n = match (fun, f) {
                    (0, 0) => a.wrapping_add(v),
                    (32, 0) => a.wrapping_sub(v),
                    (0, 1) => a << (v & 31),
                    (0, 5) => a >> (v & 31),
                    (32, 5) => ((a as i32) >> (v & 31)) as u32,
                    (1, 0) => a.wrapping_mul(v),
                    (1, 4) => {
                        if v == 0 {
                            u32::MAX
                        } else {
                            (a as i32).wrapping_div(v as i32) as u32
                        }
                    }
                    (1, 5) => a.checked_div(v).unwrap_or(u32::MAX),
                    (1, 6) => {
                        if v == 0 {
                            a
                        } else {
                            (a as i32).wrapping_rem(v as i32) as u32
                        }
                    }
                    (1, 7) => a.checked_rem(v).unwrap_or(a),
                    _ => return Err(bad),
                };
                n as i32 as i64 as u64
            }
            0x0f if f <= 1 => {
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                if f == 1 {
                    self.flush_i()
                }
                return Ok(next);
            }
            0x73 => return self.system(b, i, next),
            0x2f if f == 2 || f == 3 => self.atomic(b, i, a, v)?,
            7 | 0x27 | 0x43 | 0x47 | 0x4b | 0x4f | 0x53 => {
                self.float(b, i)?;
                return Ok(next);
            }
            _ => return Err(bad),
        };
        if dest != 0 {
            self.x[dest] = result
        }
        Ok(next)
    }
    fn atomic(&mut self, b: &mut impl Bus, i: Ins, va: u64, value: u64) -> Res<u64> {
        let n = 1 << i.f;
        let op = i.word >> 27;
        let lr = op == 2;
        let bad = Fault(2, i.raw as u64);
        if !matches!(op, 0 | 1 | 2 | 3 | 4 | 8 | 12 | 16 | 20 | 24 | 28) || lr && i.b != 0 {
            return Err(bad);
        }
        if va & (n as u64 - 1) != 0 {
            return Err(Fault(if lr { 4 } else { 6 }, va));
        }
        let p = self.translate(b, va, if lr { 1 } else { 2 })?;
        if !b.ram(p) {
            return Err(Fault(if lr { 5 } else { 7 }, va));
        }
        #[cfg(target_arch = "x86_64")]
        self.remember(b, if lr { 1 } else { 2 }, va, p);
        if op == 3 && i.word & (3 << 25) == 0 && self.reservation.is_none() {
            return Ok(1);
        }
        if !b.exclusive_hart()
            && let Some(v) = b.atomic_ram(p, n, op, value, self.reservation == Some((p, n)))
        {
            self.reservation = if lr { Some((p, n)) } else { None };
            return Ok(v);
        }
        let old = b.load(p, n).unwrap();
        let old = if n == 4 {
            old as i32 as i64 as u64
        } else {
            old
        };
        let v = if n == 4 {
            value as i32 as i64 as u64
        } else {
            value
        };
        if lr {
            self.reservation = Some((p, n));
            return Ok(old);
        }
        let match_lr = self.reservation.take() == Some((p, n));
        if op == 3 && !match_lr {
            return Ok(1);
        }
        let val = match op {
            0 => old.wrapping_add(v),
            1 | 3 => v,
            4 => old ^ v,
            8 => old | v,
            12 => old & v,
            16 => (old as i64).min(v as i64) as u64,
            20 => (old as i64).max(v as i64) as u64,
            24 => old.min(v),
            28 => old.max(v),
            _ => return Err(bad),
        };
        b.store(p, n, val);
        Ok(if op == 3 { 0 } else { old })
    }
}
