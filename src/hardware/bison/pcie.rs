// Bison ECAM segment. Each type-1 Root Port has an independently numbered downstream bus.
// Configuration is routed by BDF and MMIO through the programmed bridge windows.
use super::{
    bus::peek,
    dma::Dma,
    nvme::{Controller, Disk},
};
const ECAM: u64 = 0x3000_0000;
const REGIONS: [(u64, u64); 2] = [(0x4000_0000, 0x2000_0000), (0x4_0000_0000, 0x1_0000_0000)];
const SIZE: u64 = 0x4000;
const PCIE: usize = 0x40;
const MSI: usize = 0x80;
const MSIX: usize = 0x98;
const VECTORS: usize = 5;
const VENDOR: u16 = 0xa57a;
fn u16at(b: &[u8], a: usize) -> u16 {
    u16::from_le_bytes(b[a..a + 2].try_into().unwrap())
}
fn u32at(b: &[u8], a: usize) -> u32 {
    u32::from_le_bytes(b[a..a + 4].try_into().unwrap())
}
fn w16(b: &mut [u8], a: usize, v: u16) {
    b[a..a + 2].copy_from_slice(&v.to_le_bytes())
}
fn w32(b: &mut [u8], a: usize, v: u32) {
    b[a..a + 4].copy_from_slice(&v.to_le_bytes())
}
#[derive(Clone)]
struct Config {
    b: Box<[u8; 4096]>,
    mask: Box<[u8; 4096]>,
}
impl Config {
    fn new(root: bool) -> Self {
        let mut out = Self {
            b: Box::new([0; 4096]),
            mask: Box::new([0; 4096]),
        };
        let b = &mut out.b[..];
        let m = &mut out.mask[..];
        w16(b, 0, VENDOR);
        w16(b, 2, if root { 0x100 } else { 0x200 });
        w16(b, 6, 0x10);
        w32(b, 8, if root { 0x0604_0001 } else { 0x0108_0201 });
        b[14] = u8::from(root);
        b[0x34] = PCIE as u8;
        b[PCIE] = 0x10;
        w16(b, PCIE + 2, if root { 0x142 } else { 2 }); // PCIe capability v2, port/endpoint, slot implemented
        w32(b, PCIE + 4, 2 | (1 << 15));
        w16(m, PCIE + 8, 0x79ff);
        w32(b, PCIE + 12, (1 << 24) | (1 << 20) | (16 << 4) | 5);
        w16(b, PCIE + 18, (16 << 4) | 5 | (1 << 13));
        w16(m, PCIE + 16, 0x48);
        w32(b, PCIE + 44, 0x3e);
        w16(b, PCIE + 48, 5);
        w16(m, 4, 0x406);
        m[0x0c] = 0xff;
        m[0x3c] = 0xff;
        if root {
            w32(b, PCIE + 0x14, 1 << 19);
            w16(b, PCIE + 0x1a, 1 << 6);
            m[0x18..=0x1b].fill(0xff);
            m[0x20] = 0xf0;
            m[0x21] = 0xff;
            m[0x22] = 0xf0;
            m[0x23] = 0xff;
            b[0x24] = 1;
            b[0x26] = 1;
            m[0x24] = 0xf0;
            m[0x25] = 0xff;
            m[0x26] = 0xf0;
            m[0x27] = 0xff;
            m[0x28..0x30].fill(0xff);
            w16(m, 0x3e, 0x40);
        } else {
            w16(b, 0x2c, VENDOR);
            w16(b, 0x2e, 0x200);
            b[0x3d] = 1;
            b[PCIE + 1] = MSI as u8;
            b[MSI] = 5;
            b[MSI + 1] = MSIX as u8;
            w16(b, MSI + 2, 1 << 7);
            m[MSI + 2] = 1;
            m[MSI + 4..MSI + 14].fill(0xff);
            m[MSI + 4] = 0xfc;
            b[MSIX] = 0x11;
            w16(b, MSIX + 2, (VECTORS - 1) as u16);
            m[MSIX + 3] = 0xc0;
            w32(b, MSIX + 4, 0x2000);
            w32(b, MSIX + 8, 0x3000);
            b[0x10] = 4;
            w32(m, 0x10, !(SIZE as u32 - 1));
            m[0x14..0x18].fill(0xff);
        };
        out
    }
    fn write(&mut self, o: usize, n: u8, v: u64) {
        for (i, x) in v.to_le_bytes().iter().take(n as usize).enumerate() {
            let j = o + i;
            self.b[j] = (self.b[j] & !self.mask[j]) | (x & self.mask[j]);
        }
    }
    fn cmd(&self) -> u16 {
        u16at(&self.b[..], 4)
    }
}
impl Config {
    fn intel(port: usize) -> Self {
        let mut c = Self::new(false);
        w16(&mut c.b[..], 0, 0x8086);
        w16(&mut c.b[..], 2, 0x10c9);
        w32(&mut c.b[..], 8, 0x02000001);
        c.b[14] = if port == 0 { 0x80 } else { 0 };
        w16(&mut c.b[..], 0x2c, 0x8086);
        w16(&mut c.b[..], 0x2e, 0xa03c);
        w32(&mut c.b[..], PCIE + 12, (1 << 20) | (4 << 4) | 1);
        w16(&mut c.b[..], PCIE + 18, (4 << 4) | 1);
        w32(&mut c.b[..], PCIE + 44, 2);
        w16(&mut c.b[..], PCIE + 48, 1);
        c.b[0x10..0x28].fill(0);
        c.mask[0x10..0x28].fill(0);
        w32(&mut c.mask[..], 0x10, 0xfffe0000);
        c.b[0x1c] = 4;
        w32(&mut c.mask[..], 0x1c, 0xffffc000);
        w32(&mut c.mask[..], 0x20, u32::MAX);
        w16(&mut c.b[..], MSIX + 2, 9);
        w32(&mut c.b[..], MSIX + 4, 3);
        w32(&mut c.b[..], MSIX + 8, 0x2003);
        c
    }
    fn window(&self, a: u64) -> bool {
        if self.cmd() & 2 == 0 || self.b[0x3e] & 64 != 0 {
            return false;
        }
        let b = &self.b[..];
        let low = |o| u64::from(u16at(b, o) & 0xfff0) << 16;
        let (x, y) = (low(0x20), low(0x22) | 0xfffff);
        let (p, q) = (
            u64::from(u32at(b, 0x28)) << 32 | low(0x24),
            u64::from(u32at(b, 0x2c)) << 32 | low(0x26) | 0xfffff,
        );
        (x..=y).contains(&a) || (p..=q).contains(&a)
    }
}
struct Interrupts<const N: usize> {
    table: [[u32; 4]; N],
    pending: u64,
}
impl<const N: usize> Interrupts<N> {
    fn new() -> Self {
        Self {
            table: [[0, 0, 0, 1]; N],
            pending: 0,
        }
    }
    fn read(&self, o: usize) -> u32 {
        if o < N * 16 {
            self.table[o / 16][o / 4 % 4]
        } else if o == 0x2000 {
            self.pending as u32
        } else {
            0
        }
    }
    fn write(&mut self, o: usize, v: u32) {
        if o < N * 16 {
            let w = o / 4 % 4;
            self.table[o / 16][w] = v & [!3, !0, !0, 1][w]
        }
    }
    fn send(&mut self, c: &Config, b: &mut Dma<'_>, i: usize) {
        let cfg = &c.b[..];
        if cfg[MSIX + 3] & 128 != 0 {
            if i >= N {
                return;
            }
            let t = self.table[i];
            if cfg[MSIX + 3] & 64 != 0 || t[3] & 1 != 0 {
                self.pending |= 1 << i
            } else {
                self.pending &= !(1 << i);
                b.message(u64::from(t[0]) | (u64::from(t[1]) << 32), t[2])
            }
        } else if cfg[MSI + 2] & 1 != 0 {
            b.message(
                u64::from(u32at(cfg, MSI + 4)) | (u64::from(u32at(cfg, MSI + 8)) << 32),
                u32::from(u16at(cfg, MSI + 12)),
            )
        }
    }
    fn flush(&mut self, c: &Config, b: &mut Dma<'_>) {
        let mut bits = self.pending;
        if c.b[MSIX + 3] & 0xc0 == 0x80 {
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if self.table[i][3] & 1 == 0 {
                    self.send(c, b, i)
                }
            }
        }
    }
}
use super::{aia::Fabric, ram::Ram};
use crate::hardware::execution::{Class, Events, Lane, Next};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
enum Chip {
    Net(Box<super::igb::Mac>),
    Disk(Box<Controller>),
}
struct Function {
    cfg: Config,
    bridge_master: bool,
    irq: Interrupts<10>,
    chip: Chip,
    asserted: bool,
}
impl Function {
    fn read(&mut self, bar: usize, o: usize) -> u32 {
        match &mut self.chip {
            Chip::Net(mac) => {
                if bar == 0 {
                    mac.read(o)
                } else {
                    self.irq.read(o)
                }
            }
            Chip::Disk(n) => match o {
                0x2000..0x2050 => self.irq.read(o - 0x2000),
                0x3000 => self.irq.read(0x2000),
                _ => n.read(o),
            },
        }
    }
    fn write(&mut self, bar: usize, o: usize, v: u32) {
        match &mut self.chip {
            Chip::Net(mac) => {
                if bar == 0 {
                    mac.write(o, v)
                } else {
                    self.irq.write(o, v)
                }
            }
            Chip::Disk(n) => match o {
                0x2000..0x2050 => self.irq.write(o - 0x2000, v),
                0x3000..0x3008 => {}
                _ => n.write(o, v),
            },
        }
    }
    fn run(&mut self, dma: &mut Dma<'_>, wire: u8, fetch: bool) -> Next {
        let master = self.bridge_master && self.cfg.cmd() & 4 != 0;
        let mut next = Next::Idle;
        if master {
            self.irq.flush(&self.cfg, dma);
            match &mut self.chip {
                Chip::Net(mac) => {
                    if mac.work() {
                        let mut bits = mac.tick(dma);
                        while bits != 0 {
                            let i = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            self.irq.send(&self.cfg, dma, i)
                        }
                    }
                    if mac.work_now() {
                        next = Next::Ready
                    } else if let Some(t) = mac.deadline() {
                        next = Next::At(t)
                    }
                }
                Chip::Disk(n) => {
                    if n.has_work() {
                        n.run(dma, fetch, |d, i| self.irq.send(&self.cfg, d, i as usize));
                    }
                    if n.has_work() {
                        next = Next::Ready
                    }
                }
            }
        }
        let active = self.cfg.cmd() & 1024 == 0
            && self.cfg.b[MSI + 2] & 1 == 0
            && self.cfg.b[MSIX + 3] & 128 == 0
            && match &self.chip {
                Chip::Net(m) => m.intx(),
                Chip::Disk(n) => n.intx(),
            };
        if self.asserted != active {
            self.asserted = active;
            dma.fabric.wire(wire, active);
        }
        next
    }
}
#[derive(Clone, Copy)]
struct Write {
    bar: usize,
    o: usize,
    n: u8,
    v: u64,
}
// The bridge owns the producer. Register reads may order/fence posted writes
// under the per-function guard, but never run descriptor or DMA work.
use crate::hardware::queue::{self, Receiver, Sender};
struct Registers {
    function: Function,
    writes: Receiver<Write, 512>,
}
impl std::ops::Deref for Registers {
    type Target = Function;
    fn deref(&self) -> &Function {
        &self.function
    }
}
impl std::ops::DerefMut for Registers {
    fn deref_mut(&mut self) -> &mut Function {
        &mut self.function
    }
}
struct Front {
    state: Mutex<Registers>,
    events: Arc<Events>,
}
impl Registers {
    fn flush(&mut self) {
        let s = &mut self.function;
        self.writes.drain(512, |w| {
            s.write(w.bar, w.o, w.v as u32);
            if w.n == 8 {
                s.write(w.bar, w.o + 4, (w.v >> 32) as u32)
            }
        });
    }
}
struct Endpoint {
    posted: Sender<Write, 512>,
    cfg: Config,
    front: Arc<Front>,
    _lane: Lane,
}
impl Endpoint {
    fn new(
        cfg: Config,
        chip: Chip,
        events: Arc<Events>,
        mem: Arc<Ram>,
        ready: Arc<AtomicBool>,
        fabric: Arc<Fabric>,
        wire: u8,
    ) -> Self {
        let class = if matches!(chip, Chip::Disk(_)) {
            Class::Media
        } else {
            Class::Device
        };
        let (posted, writes) = queue::channel();
        let f = Arc::new(Front {
            state: Mutex::new(Registers {
                writes,
                function: Function {
                    cfg: cfg.clone(),
                    bridge_master: false,
                    irq: Interrupts::new(),
                    chip,
                    asserted: false,
                },
            }),
            events: events.clone(),
        });
        let front = f.clone();
        let lane = Lane::new(class, &events, move || {
            let mut s = front.state.lock().unwrap();
            s.flush();
            let dma = || Dma {
                ram: ready.load(Ordering::Acquire).then_some(&*mem),
                fabric: &fabric,
            };
            let next = s.run(&mut dma(), wire, true);
            // A disk lives on a shared blocking-capable lane. Keep its queue
            // and data local; release registers before touching a host file
            // so the hart can continue posting and reading registers.
            if let Chip::Disk(controller) = &mut s.chip
                && let Some(transfer) = controller.transfer.take()
            {
                drop(s);
                transfer.execute();
                // Publish DMA/CQ and the interrupt on the same media turn.
                // Register writes may have reset or disabled this function
                // during host I/O. Order them first, never start a new transfer
                // while yielding the lane, and never publish a stale result.
                let mut s = front.state.lock().unwrap();
                s.flush();
                return s.run(&mut dma(), wire, false);
            }
            next
        });
        Self {
            cfg,
            front: f,
            posted,
            _lane: lane,
        }
    }
    fn configure(&self, bridge_master: bool, reset: bool) {
        let mut s = self.front.state.lock().unwrap();
        s.flush();
        s.cfg = self.cfg.clone();
        s.bridge_master = bridge_master;
        if reset {
            s.irq = Interrupts::new();
            match &mut s.chip {
                Chip::Net(m) => m.reset(),
                Chip::Disk(n) => n.write(20, 0),
            }
        }
        drop(s);
        self.front.events.notify();
    }
    fn post(&mut self, w: Write, notify: bool) {
        if self.posted.send(w).is_err() {
            let mut s = self.front.state.lock().unwrap();
            s.flush();
            assert!(self.posted.send(w).is_ok());
        }
        if notify {
            self.front.events.notify()
        }
    }
    fn read(&self, bar: usize, o: usize, n: u8) -> u64 {
        let mut s = self.front.state.lock().unwrap();
        s.flush();
        let x = u64::from(s.read(bar, o & !3));
        let v = if n == 8 {
            x | (u64::from(s.read(bar, o + 4)) << 32)
        } else {
            (x >> ((o & 3) * 8)) & (u64::MAX >> (64 - 8 * n))
        };
        drop(s);
        if bar == 0 && matches!(o, 0xc0 | 0x1580) {
            self.front.events.notify();
        }
        v
    }
}
pub(super) struct Pcie {
    roots: [Config; 2],
    functions: [Endpoint; 3],
}
impl Pcie {
    pub fn new(
        disk: Disk,
        ports: super::Ports,
        mem: Arc<Ram>,
        ready: Arc<AtomicBool>,
        fabric: Arc<Fabric>,
    ) -> Self {
        let mut roots = [Config::new(true), Config::new(true)];
        w32(
            &mut roots[1].b[..],
            PCIE + 12,
            (2 << 24) | (1 << 20) | (4 << 4) | 1,
        );
        w16(&mut roots[1].b[..], PCIE + 18, (4 << 4) | 1 | (1 << 13));
        w32(&mut roots[1].b[..], PCIE + 0x14, 2 << 19);
        let eeprom = super::igb::nvm(&ports);
        let nve = Arc::new(Events::default());
        let disk = Endpoint::new(
            Config::new(false),
            Chip::Disk(Box::new(Controller::new(disk))),
            nve,
            mem.clone(),
            ready.clone(),
            fabric.clone(),
            3,
        );
        let [a, b] = std::array::from_fn(|i| {
            Endpoint::new(
                Config::intel(i),
                Chip::Net(Box::new(super::igb::Mac::new(
                    ports[i].clone(),
                    eeprom.clone(),
                    i,
                ))),
                ports[i].events.clone(),
                mem.clone(),
                ready.clone(),
                fabric.clone(),
                4 + i as u8,
            )
        });
        Self {
            roots,
            functions: [disk, a, b],
        }
    }
    fn cfg(&self, a: u64) -> Option<(usize, usize)> {
        let n = a - ECAM;
        let bus = (n >> 20) as u8;
        let devfn = (n >> 12) as u8;
        let off = n as usize & 4095;
        if bus == 0 {
            return match devfn {
                8 => Some((0, off)),
                16 => Some((1, off)),
                _ => None,
            };
        }
        for (i, c) in self.roots.iter().enumerate() {
            if bus == c.b[0x19] && bus <= c.b[0x1a] && c.b[0x3e] & 64 == 0 {
                return match (i, devfn) {
                    (0, 0) => Some((2, off)),
                    (1, 0 | 1) => Some((3 + devfn as usize, off)),
                    _ => None,
                };
            }
        }
        None
    }
    fn config(&mut self, i: usize) -> &mut Config {
        match i {
            0 | 1 => &mut self.roots[i],
            _ => &mut self.functions[i - 2].cfg,
        }
    }
    fn mappings(&self, a: u64) -> Option<(usize, usize)> {
        let base = |c: &Config, o: usize, wide| {
            u64::from(u32at(&c.b[..], o) & !15)
                | if wide {
                    u64::from(u32at(&c.b[..], o + 4)) << 32
                } else {
                    0
                }
        };
        if self.roots[0].window(a) && self.functions[0].cfg.cmd() & 2 != 0 {
            let o = a.wrapping_sub(base(&self.functions[0].cfg, 0x10, true));
            if o < SIZE {
                return Some((0, o as usize));
            }
        }
        if self.roots[1].window(a) {
            for (i, l) in self.functions[1..].iter().enumerate() {
                if l.cfg.cmd() & 2 == 0 {
                    continue;
                }
                for (k, (o, wide, size)) in [(0x10, false, 0x20000), (0x1c, true, 0x4000)]
                    .into_iter()
                    .enumerate()
                {
                    let offset = a.wrapping_sub(base(&l.cfg, o, wide));
                    if offset < size {
                        return Some((1 + i * 2 + k, offset as usize));
                    }
                }
            }
        }
        None
    }
    pub fn mapped(a: u64) -> bool {
        a.wrapping_sub(ECAM) < 0x1000_0000 || REGIONS.iter().any(|&(b, n)| a.wrapping_sub(b) < n)
    }
    pub fn read(&mut self, a: u64, n: u8) -> u64 {
        let ones = u64::MAX >> (64 - 8 * n);
        if a.wrapping_sub(ECAM) < 0x1000_0000 {
            return self
                .cfg(a)
                .and_then(|(i, o)| peek(&self.config(i).b[..], o, n))
                .unwrap_or(ones);
        }
        let Some((k, o)) = self.mappings(a) else {
            return ones;
        };
        self.functions[if k == 0 { 0 } else { 1 + (k - 1) / 2 }].read(
            if k == 0 { 0 } else { (k - 1) % 2 },
            o,
            n,
        )
    }
    pub fn write(&mut self, a: u64, n: u8, v: u64) {
        if a.wrapping_sub(ECAM) < 0x1000_0000 {
            if let Some((i, o)) = self.cfg(a) {
                let c = self.config(i);
                let old = c.b[0x3e];
                c.write(o, n, v);
                if i < 2 {
                    let reset = old & 64 == 0 && c.b[0x3e] & 64 != 0;
                    let master = c.cmd() & 4 != 0 && c.b[0x3e] & 64 == 0;
                    for j in if i == 0 { 0..1 } else { 1..3 } {
                        let e = &mut self.functions[j];
                        if reset {
                            e.cfg = if j == 0 {
                                Config::new(false)
                            } else {
                                Config::intel(j - 1)
                            }
                        }
                        e.configure(master, reset)
                    }
                } else {
                    let root = &self.roots[usize::from(i != 2)];
                    self.functions[i - 2]
                        .configure(root.cmd() & 4 != 0 && root.b[0x3e] & 64 == 0, false);
                }
            }
        } else if let Some((k, o)) = self.mappings(a)
            && n >= 4
            && o & 3 == 0
        {
            let w = Write {
                bar: if k == 0 { 0 } else { (k - 1) % 2 },
                o,
                n,
                v,
            };
            // Posting RX buffers cannot start DMA by itself. The next packet,
            // register read or configuration change drains the same FIFO first.
            let refill = k != 0 && w.bar == 0 && n == 4 && super::igb::rx_tail(o);
            self.functions[if k == 0 { 0 } else { 1 + (k - 1) / 2 }].post(w, !refill);
        }
    }
}
