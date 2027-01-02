// One IMSIC interrupt file per supported external-interrupt privilege.
#[derive(Default)]
pub(super) struct File {
    delivery: bool,
    threshold: u16,
    pending: [u64; 4],
    enabled: [u64; 4],
}
impl File {
    fn insert(&mut self, id: u32) {
        if (1..256).contains(&id) {
            self.pending[id as usize / 64] |= 1 << (id % 64);
        }
    }
    fn top(&self) -> u32 {
        for i in 0..4 {
            let bits = self.pending[i] & self.enabled[i];
            if bits != 0 {
                let id = i as u32 * 64 + bits.trailing_zeros();
                return if self.threshold == 0 || id < self.threshold as u32 {
                    id
                } else {
                    0
                };
            }
        }
        0
    }
    pub(super) fn irq(&self) -> bool {
        self.delivery && self.top() != 0
    }
    fn access(&mut self, select: u64, value: Option<u64>) -> Option<u64> {
        match select {
            0x70 => {
                let old = self.delivery as u64;
                if let Some(v) = value {
                    self.delivery = v == 1
                };
                Some(old)
            }
            0x72 => {
                let old = self.threshold;
                if let Some(v) = value {
                    self.threshold = (v & 255) as u16
                };
                Some(old as u64)
            }
            0x80..=0x86 | 0xc0..=0xc6 if select & 1 == 0 => {
                let i = (select as usize & 7) / 2;
                let r = if select < 0xc0 {
                    &mut self.pending[i]
                } else {
                    &mut self.enabled[i]
                };
                let old = *r;
                if let Some(v) = value {
                    *r = if i == 0 { v & !1 } else { v }
                };
                Some(old)
            }
            // Fixed architectural interrupt priorities for the single hart.
            0x30..=0x3f if select & 1 == 0 => Some(0),
            _ => None,
        }
    }
}
#[derive(Default)]
struct Domain {
    ie: bool,
    sources: [u16; 32],
    targets: [u32; 32],
    enabled: u32,
    pending: u32,
    active: u32,
}
#[derive(Default)]
pub(super) struct Aia {
    files: [File; 2],
    domains: [Domain; 2],
    cfg: [u32; 4],
    lines: u32,
}
impl Aia {
    pub(super) fn pins(&self) -> u64 {
        (u64::from(self.files[0].irq()) << 11) | (u64::from(self.files[1].irq()) << 9)
    }
    pub(super) fn csr(
        &mut self,
        supervisor: bool,
        topei: bool,
        select: u64,
        v: CsrOp,
    ) -> Option<u64> {
        let file = &mut self.files[supervisor as usize];
        if !topei {
            let old = file.access(select, None)?;
            if let Some(new) = v.value(old) {
                file.access(select, Some(new))?;
            }
            return Some(old);
        }
        let id = file.top();
        if !matches!(v, CsrOp::Read) {
            file.pending[id as usize / 64] &= !(1 << (id % 64));
        }
        Some(u64::from((id << 16) | id))
    }
    pub(super) fn msi(&mut self, addr: u64, data: u32) -> bool {
        let index = match addr & !7 {
            0x24000000 => 0,
            0x28000000 => 1,
            _ => return false,
        };
        if addr & 3 != 0 {
            return false;
        }
        self.files[index].insert(if addr & 4 == 0 {
            data
        } else {
            data.swap_bytes()
        });
        true
    }
    fn delegated(&self, i: usize) -> bool {
        self.domains[0].sources[i] & 1024 != 0
    }
    fn active(&self, d: usize, i: usize) -> bool {
        let mode = self.domains[d].sources[i];
        let high = self.lines & (1 << i) != 0;
        (d == 1) == self.delegated(i)
            && match mode {
                4 | 6 => high,
                5 | 7 => !high,
                _ => false,
            }
    }
    pub(super) fn lines(&mut self, levels: u32) {
        let changed = self.lines ^ levels;
        self.lines = levels;
        let mut bits = changed & !1;
        while bits != 0 {
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let d = self.delegated(i) as usize;
            self.sample(d, i);
        }
        self.deliver()
    }
    fn sample(&mut self, d: usize, i: usize) {
        let b = 1 << i;
        let high = self.active(d, i);
        let x = &mut self.domains[d];
        if high && x.active & b == 0 {
            x.pending |= b
        }
        if x.sources[i] >= 6 && !high {
            x.pending &= !b
        }
        if high { x.active |= b } else { x.active &= !b }
    }
    fn deliver(&mut self) {
        for d in 0..2 {
            if !self.domains[d].ie {
                continue;
            }
            let mut bits = self.domains[d].pending & self.domains[d].enabled;
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                let b = 1 << i;
                bits &= !b;
                let t = self.domains[d].targets[i];
                let base = ((self.cfg[d * 2] as u64)
                    | ((u64::from(self.cfg[d * 2 + 1]) & 0xfff) << 32))
                    << 12;
                if t >> 12 == 0 && self.msi(base, t & 0x7ff) {
                    self.domains[d].pending &= !b;
                }
            }
        }
    }
    pub(super) fn read(&self, d: usize, o: u64) -> u32 {
        let x = &self.domains[d];
        match o {
            0 => 0x80000004 | ((x.ie as u32) << 8),
            4..=0x7c => x.sources[o as usize / 4] as u32,
            0x1bc0..=0x1bcc if d == 0 => self.cfg[(o as usize - 0x1bc0) / 4],
            0x1c00 => x.pending,
            0x1d00 => x.active,
            0x1e00 => x.enabled,
            0x3004..=0x307c => x.targets[(o as usize - 0x3000) / 4],
            _ => 0,
        }
    }
    pub(super) fn write(&mut self, d: usize, o: u64, v: u32) {
        let old_deleg = self.delegated_mask();
        let own = if d == 0 { !old_deleg } else { old_deleg };
        let mut mask = 0u32;
        for (i, cfg) in self.domains[d].sources.iter().enumerate().skip(1) {
            if cfg & 7 != 0 {
                mask |= 1 << i
            }
        }
        let mask = mask & own;
        let num = if (1..32).contains(&v) { 1 << v } else { 0 };
        let x = &mut self.domains[d];
        match o {
            0 => x.ie = v & 256 != 0,
            4..=0x7c => {
                let i = o as usize / 4;
                let b = 1 << i;
                if d == 1 && own & b == 0 {
                    return;
                }
                let cfg = if d == 0 && v & 1024 != 0 {
                    1024
                } else {
                    match v & 7 {
                        1 | 4..=7 => v & 7,
                        _ => 0,
                    }
                };
                if x.sources[i] != cfg as u16 {
                    x.sources[i] = cfg as u16;
                    x.active &= !b;
                    x.pending &= !b;
                    if cfg == 0 || cfg == 1024 {
                        x.enabled &= !b;
                        x.targets[i] = 0
                    }
                    if d == 0 && old_deleg & b != 0 && cfg != 1024 {
                        let s = &mut self.domains[1];
                        s.sources[i] = 0;
                        s.pending &= !b;
                        s.enabled &= !b;
                        s.active &= !b;
                        s.targets[i] = 0;
                    }
                    self.sample(d, i);
                }
            }
            0x1bc0..=0x1bcc if d == 0 => {
                let i = (o as usize - 0x1bc0) / 4;
                if self.cfg[i | 1] >> 31 == 0 {
                    self.cfg[i] = v;
                }
            }
            0x1c00 => x.pending |= v & mask,
            0x1cdc | 0x2000 | 0x2004 => {
                let n = if o == 0x2004 { v.swap_bytes() } else { v };
                if (1..32).contains(&n) {
                    let b = 1 << n;
                    if mask & b != 0 && (x.sources[n as usize] < 6 || x.active & b != 0) {
                        x.pending |= b
                    }
                }
            }
            0x1d00 => x.pending &= !(v & mask),
            0x1ddc => x.pending &= !(num & mask),
            0x1e00 => x.enabled |= v & mask,
            0x1edc => x.enabled |= num & mask,
            0x1f00 => x.enabled &= !(v & mask),
            0x1fdc => x.enabled &= !(num & mask),
            0x3000 => {
                let a = (u64::from(self.cfg[d * 2])
                    | ((u64::from(self.cfg[d * 2 + 1]) & 0xfff) << 32))
                    << 12;
                if v >> 18 == 0 {
                    self.msi(a, v & 2047);
                }
            }
            0x3004..=0x307c => {
                let i = (o as usize - 0x3000) / 4;
                if mask & (1 << i) != 0 {
                    x.targets[i] = v & 0xfffff7ff
                }
            }
            _ => (),
        };
        self.deliver()
    }
    fn delegated_mask(&self) -> u32 {
        let mut m = 0;
        for i in 1..32 {
            if self.delegated(i) {
                m |= 1 << i
            }
        }
        m
    }
}

use crate::hardware::{execution::Events, riscv::CsrOp};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
// Wire inputs 3..5 are the individual PCI functions sharing APLIC source 3.
pub(super) struct Fabric {
    state: Mutex<(Aia, u32)>,
    pins: AtomicU64,
    hart: Arc<Events>,
}
impl Fabric {
    pub fn new(hart: Arc<Events>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            pins: 0.into(),
            hart,
        })
    }
    pub fn pins(&self) -> u64 {
        self.pins.load(Ordering::Acquire)
    }
    fn publish(&self, a: &Aia) {
        let p = a.pins();
        let old = self.pins.load(Ordering::Relaxed);
        if p != old {
            self.pins.store(p, Ordering::Release);
            if p & !old != 0 {
                self.hart.notify()
            }
        }
    }
    pub fn wire(&self, source: u8, on: bool) {
        let mut g = self.state.lock().unwrap();
        let bit = 1 << source;
        if (g.1 & bit != 0) == on {
            return;
        }
        g.1 = (g.1 & !bit) | (u32::from(on) << source);
        let lines = g.1 & 6 | ((g.1 & 0x38 != 0) as u32) << 3;
        g.0.lines(lines);
        self.publish(&g.0);
    }
    pub fn csr(&self, s: bool, t: bool, c: u64, v: CsrOp) -> Option<u64> {
        let mut g = self.state.lock().unwrap();
        let r = g.0.csr(s, t, c, v);
        self.publish(&g.0);
        r
    }
    pub fn msi(&self, addr: u64, data: u32) -> bool {
        let mut g = self.state.lock().unwrap();
        let r = g.0.msi(addr, data);
        self.publish(&g.0);
        r
    }
    pub fn read(&self, d: usize, o: u64) -> u32 {
        self.state.lock().unwrap().0.read(d, o)
    }
    pub fn write(&self, d: usize, o: u64, v: u32) {
        let mut g = self.state.lock().unwrap();
        g.0.write(d, o, v);
        self.publish(&g.0)
    }
}
