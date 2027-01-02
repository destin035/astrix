use super::{
    cpu::{Hart, Translation},
    decode::Ins,
    *,
};
pub(super) const SUPMASK: u64 = (1 << 1) | (1 << 5) | (1 << 8) | (3 << 13) | (1 << 18) | (1 << 19);
const MMASK: u64 =
    SUPMASK | (1 << 3) | (1 << 7) | (3 << 11) | (1 << 17) | (1 << 20) | (1 << 21) | (1 << 22);
const INTS: u64 = 0xaaa;
pub(super) fn sstatus(s: u64) -> u64 {
    let sd = u64::from((s >> 13) & 3 == 3) << 63;
    (s & (SUPMASK | (3 << 32))) | sd
}
pub(super) fn interrupt_mask(csrs: &[u64; 4096], mode: u8) -> u64 {
    let s = csrs[0x300];
    let del = csrs[0x303];
    let mask = csrs[0x304];
    (if mode < 3 || s & 8 != 0 {
        mask & !del
    } else {
        0
    }) | (if mode < 1 || mode == 1 && s & 2 != 0 {
        mask & del
    } else {
        0
    })
}
impl Hart {
    pub fn pending(&self) -> u64 {
        self.devices | self.csrs[0x344]
    }
    pub fn service_interrupt(&mut self) -> bool {
        let pend = self.pending() & self.csrs[0x304];
        if pend == 0 {
            return false;
        }
        let enabled = pend & interrupt_mask(&self.csrs, self.mode);
        for c in [11, 3, 7, 9, 1, 5] {
            if enabled & (1 << c) != 0 {
                self.trap(c, 0, true);
                return true;
            }
        }
        false
    }
    fn switch(&mut self, mode: u8) {
        if self.mode != mode {
            self.mode = mode;
            self.context_changed()
        }
    }
    pub(super) fn sret(&mut self) -> Option<u64> {
        let s = self.csrs[0x300];
        if self.mode < 1 || self.mode != 3 && s & (1 << 22) != 0 {
            return None;
        }
        self.csrs[0x300] = (s & !(2 | 32 | 256 | (1 << 17))) | 32 | ((s >> 4) & 2);
        self.switch(((s >> 8) & 1) as u8);
        self.context_changed();
        Some(self.csrs[0x141])
    }
    pub fn trap(&mut self, code: u64, value: u64, irq: bool) {
        let del = if irq { 0x303 } else { 0x302 };
        let to_s = self.mode != 3 && self.csrs[del] & (1 << code) != 0;
        let base = if to_s { 0x100 } else { 0x300 };
        let mode = self.mode;
        let s = self.csrs[0x300];
        let status = if to_s {
            (s & !0x122) | ((s & 2) << 4) | ((mode as u64 & 1) << 8)
        } else {
            (s & !(8 | 128 | (3 << 11))) | ((s & 8) << 4) | ((mode as u64) << 11)
        };
        self.csrs[0x300] = status;
        if !to_s && mode == 3 && s & (1 << 17) != 0 && (s ^ status) & (3 << 11) != 0 {
            // M-to-M traps still change the load/store privilege under MPRV.
            self.context_changed();
        }
        self.csrs[base + 0x41] = self.pc;
        self.csrs[base + 0x42] = code | ((irq as u64) << 63);
        self.csrs[base + 0x43] = value;
        let vector = self.csrs[base + 5];
        self.pc = (vector & !3) + if irq && vector & 3 == 1 { code * 4 } else { 0 };
        self.switch(if to_s { 1 } else { 3 });
        self.wait = false;
    }
    #[inline]
    pub(super) fn translate(&mut self, b: &mut impl Bus, va: u64, kind: usize) -> Res<u64> {
        let status = self.csrs[0x300];
        let mode = if self.mode == 3 && kind != 0 && status & (1 << 17) != 0 {
            ((status >> 11) & 3) as u8
        } else {
            self.mode
        };
        if mode == 3 || self.csrs[0x180] >> 60 == 0 {
            return Ok(va);
        }
        let vpn = va >> 12;
        let i = (vpn as usize) & 255;
        let e = self.tlb[kind][i];
        // satp's low 60 bits identify the page-table root and ASID. Sv39
        // is the only translated mode. Fetch ignores SUM/MXR, and a SUM
        // transition must not evict otherwise identical executable mappings.
        let protection = u64::from(mode)
            | if kind == 0 {
                0
            } else {
                ((status >> 19 & 1) << 3)
                    | if mode == 1 {
                        (status >> 18 & 1) << 2
                    } else {
                        0
                    }
            };
        let domain = (self.csrs[0x180] & ((1u64 << 60) - 1)) | (protection << 60);
        if e.vpn == vpn && e.domain == domain && e.fence == self.mapping_fence {
            return Ok(e.base | (va & 4095));
        }
        self.walk(b, va, kind, mode, domain)
    }
    #[cold]
    fn walk(&mut self, b: &mut impl Bus, va: u64, kind: usize, mode: u8, domain: u64) -> Res<u64> {
        let pf = Fault([12, 13, 15][kind], va);
        let af = Fault([1, 5, 7][kind], va);
        if ((va as i64) << 25 >> 25) as u64 != va {
            return Err(pf);
        }
        let mut base = (self.csrs[0x180] & ((1 << 44) - 1)) << 12;
        let vpn = va >> 12;
        for level in (0..=2).rev() {
            let addr = base + ((vpn >> (level * 9)) & 511) * 8;
            if !b.ram(addr) {
                return Err(af);
            }
            let p = b.load(addr, 8).ok_or(af)?;
            if p & 1 == 0 || p & 6 == 4 || p >> 54 != 0 {
                return Err(pf);
            }
            base = ((p >> 10) & ((1 << 44) - 1)) << 12;
            if p & 10 == 0 {
                if p & 0xd0 != 0 {
                    return Err(pf);
                }
                continue;
            }
            let mask = (1u64 << (12 + 9 * level)) - 1;
            if base & mask != 0 {
                return Err(pf);
            }
            let user = p & 16 != 0;
            let s = self.csrs[0x300];
            if mode == 0 && !user || mode == 1 && user && (kind == 0 || s & (1 << 18) == 0) {
                return Err(pf);
            }
            let ok = match kind {
                0 => p & 8 != 0,
                1 => p & 2 != 0 || s & (1 << 19) != 0 && p & 8 != 0,
                _ => p & 4 != 0,
            };
            if !ok {
                return Err(pf);
            }
            let ad = 64 | if kind == 2 { 128 } else { 0 };
            if p & ad != ad {
                b.store(addr, 8, p | ad).ok_or(af)?;
            }
            if level != 0 {
                self.superpages[level - 1].insert(va >> (12 + 9 * level));
            }
            let pa = base | (va & mask);
            self.tlb[kind][vpn as usize & 255] = Translation {
                domain,
                fence: self.mapping_fence,
                vpn,
                base: pa & !4095,
            };
            return Ok(pa);
        }
        Err(pf)
    }
    fn read_csr(&self, b: &mut impl Bus, n: usize) -> Option<u64> {
        if self.mode < (n >> 8 & 3) as u8
            || n == 0x180 && self.mode == 1 && self.csrs[0x300] & (1 << 20) != 0
        {
            return None;
        }
        let s = self.csrs[0x300];
        let sd = if (s >> 13) & 3 == 3 { 1 << 63 } else { 0 };
        Some(match n {
            1..=3 if self.isa.has(Isa::F) && s & (3 << 13) != 0 => match n {
                1 => self.csrs[3] & 31,
                2 => self.csrs[3] >> 5,
                _ => self.csrs[3],
            },
            0x150 | 0x350 => self.csrs[n],
            0x308 => 0, // No major interrupt filtering. MVIP aliases MIP's software latches.
            0x309 => self.csrs[0x344] & 0x222,
            0xfb0 | 0xdb0 => {
                let delegated = self.csrs[0x303];
                let enabled = (b.sample_interrupts() | self.csrs[0x344])
                    & self.csrs[0x304]
                    & if n == 0xdb0 { delegated } else { !delegated };
                [11u64, 3, 7, 9, 1, 5]
                    .into_iter()
                    .find(|c| enabled & (1 << c) != 0)
                    .map_or(0, |c| c << 16 | 1)
            }
            0x100 => sstatus(s),
            0x300 => s | sd,
            0x301 => self.isa.misa(),
            0x104 => self.csrs[0x304] & self.csrs[0x303],
            0x144 => (b.sample_interrupts() | self.csrs[0x344]) & self.csrs[0x303],
            0x344 => b.sample_interrupts() | self.csrs[0x344],
            0xf11..=0xf15 | 0x10a | 0x30a => 0,
            0x302..=0x306 | 0x320 | 0x340..=0x343 | 0x105 | 0x106 | 0x140..=0x143 | 0x180 => {
                self.csrs[n]
            }
            0xb00 => self.cycles,
            0xb02 => self.retired,
            0xc00..=0xc02 => {
                let bit = 1 << (n - 0xc00);
                if self.mode < 3 && self.csrs[0x306] & bit == 0
                    || self.mode == 0 && self.csrs[0x106] & bit == 0
                {
                    return None;
                }
                match n {
                    0xc00 => self.cycles,
                    0xc01 => b.time(),
                    _ => self.retired,
                }
            }
            _ => return None,
        })
    }
    fn write_csr(&mut self, n: usize, v: u64) {
        match n {
            1..=3 => {
                let old = self.csrs[3];
                self.csrs[3] = match n {
                    1 => (self.csrs[3] & !31) | (v & 31),
                    2 => (self.csrs[3] & 31) | ((v & 7) << 5),
                    _ => v & 255,
                };
                self.csrs[0x300] |= 3 << 13;
                if (old ^ self.csrs[3]) & 0xe0 != 0 {
                    self.context_changed()
                }
            }
            0x100 | 0x300 => {
                let mask = if n == 0x100 { SUPMASK } else { MMASK };
                let old = self.csrs[0x300];
                let mut new = (old & !mask) | (v & mask);
                if new & (3 << 11) == 2 << 11 {
                    new &= !(3 << 11)
                }
                self.csrs[0x300] = new;
                if (old ^ new) & ((3 << 11) | (7 << 17)) != 0
                    || (old & (3 << 13) == 0) != (new & (3 << 13) == 0)
                {
                    self.context_changed()
                }
            }
            0x301 | 0x10a | 0x30a => {}
            0x302 => self.csrs[n] = v & 0xb3ff,
            0x303 => self.csrs[n] = v & 0x222,
            0x304 => self.csrs[n] = v & INTS,
            0x104 => {
                let m = self.csrs[0x303];
                self.csrs[0x304] = (self.csrs[0x304] & !m) | (v & m)
            }
            0x309 | 0x344 => self.csrs[0x344] = v & 0x222,
            0x144 => {
                let m = self.csrs[0x303] & 2;
                self.csrs[0x344] = (self.csrs[0x344] & !m) | (v & m)
            }
            0x105 | 0x305 => self.csrs[n] = (v & !3) | u64::from(v & 3 == 1),
            0x141 | 0x341 => self.csrs[n] = v & !1,
            0x140 | 0x142 | 0x143 | 0x340 | 0x342 | 0x343 => self.csrs[n] = v,
            0x106 | 0x306 => self.csrs[n] = v & 7,
            0x320 => self.csrs[n] = v & 5,
            0x180 if matches!(v >> 60, 0 | 8) => {
                self.csrs[n] = v;
                self.context_changed()
            }
            0xb00 => self.cycles = v,
            0xb02 => self.retired = v,
            _ => {}
        }
    }
    pub(super) fn system(&mut self, b: &mut impl Bus, i: Ins, next: u64) -> Res<u64> {
        let w = i.word;
        let bad = Fault(2, i.raw as u64);
        let s = self.csrs[0x300];
        if i.f != 0 {
            let n = (w >> 20) as usize;
            let val = if i.f & 4 == 0 {
                self.x[i.a as usize]
            } else {
                i.a as u64
            };
            let op = match i.f & 3 {
                1 => CsrOp::Write(val),
                2 if i.a != 0 => CsrOp::Set(val),
                3 if i.a != 0 => CsrOp::Clear(val),
                2 | 3 => CsrOp::Read,
                _ => return Err(bad),
            };
            // A claim must return the exact ID it removes; a new MSI can arrive
            // between any two host operations. Perform the entire CSR RMW in
            // the interrupt file's single arbitration window.
            if matches!(n, 0x151 | 0x351 | 0x15c | 0x35c) {
                if self.mode < (n >> 8 & 3) as u8 {
                    return Err(bad);
                }
                let old = b
                    .imsic(
                        n < 0x300,
                        n & 255 == 0x5c,
                        self.csrs[if n < 0x300 { 0x150 } else { 0x350 }],
                        op,
                    )
                    .ok_or(bad)?;
                if !matches!(op, CsrOp::Read) {
                    self.devices = (self.devices & !0xa00) | b.external_interrupts();
                    self.interrupt_check = true;
                }
                if i.rd != 0 {
                    self.x[i.rd as usize] = old
                }
                return Ok(next);
            }
            let old = self.read_csr(b, n).ok_or(bad)?;
            let new = op.value(old);
            if let Some(mut v) = new {
                if n >> 10 == 3 {
                    return Err(bad);
                }
                if matches!(n, 0x344 | 0x144) && i.f & 3 != 1 {
                    let writable = self.csrs[0x344];
                    v = if i.f & 3 == 2 {
                        writable | val
                    } else {
                        writable & !val
                    };
                }
                match n {
                    0x150 | 0x350 => self.csrs[n] = v & 0x1ff,
                    _ => self.write_csr(n, v),
                }
                if matches!(
                    n,
                    0x100 | 0x104 | 0x144 | 0x300 | 0x303 | 0x304 | 0x309 | 0x344
                ) {
                    self.interrupt_check = true;
                }
            }
            if i.rd != 0 {
                self.x[i.rd as usize] = old
            }
            return Ok(next);
        }
        match w {
            0x73 => Err(Fault(8 + self.mode as u64, 0)),
            0x100073 => Err(Fault(3, self.pc)),
            0x30200073 if self.mode == 3 => {
                let mode = ((s >> 11) & 3) as u8;
                self.csrs[0x300] =
                    (s & !(8 | 128 | (3 << 11) | if mode < 3 { 1 << 17 } else { 0 }))
                        | 128
                        | ((s >> 4) & 8);
                self.switch(mode);
                self.context_changed();
                self.interrupt_check = true;
                Ok(self.csrs[0x341])
            }
            0x10200073 => {
                let pc = self.sret().ok_or(bad)?;
                self.interrupt_check = true;
                Ok(pc)
            }
            0x10500073 if self.mode >= 1 && (self.mode == 3 || s & (1 << 21) == 0) => {
                self.wait = true;
                Ok(next)
            }
            _ if w & 0xfe007fff == 0x12000073
                && self.mode >= 1
                && (self.mode == 3 || s & (1 << 20) == 0) =>
            {
                if i.a == 0 {
                    self.flush();
                } else {
                    self.fence_address(self.x[i.a as usize]);
                }
                Ok(next)
            }
            _ => Err(bad),
        }
    }
}
