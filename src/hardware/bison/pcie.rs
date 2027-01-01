// A PCI segment, one type-1 Root Port, and its point-to-point downstream slot.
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
pub(super) struct Pcie {
    root: Config,
    endpoint: Config,
    table: [[u32; 4]; VECTORS],
    pba: u64,
    pub nvme: Controller,
}
impl Pcie {
    pub fn new(disk: Disk) -> Self {
        Self {
            root: Config::new(true),
            endpoint: Config::new(false),
            table: [[0, 0, 0, 1]; VECTORS],
            pba: 0,
            nvme: Controller::new(disk),
        }
    }
    fn config(&self, a: u64) -> Option<(bool, usize)> {
        let offset = a - ECAM;
        let bus = (offset >> 20) as u8;
        let devfn = (offset >> 12) as u8;
        if bus == 0 && devfn == 8 {
            return Some((true, offset as usize & 4095));
        }
        let b = &self.root.b;
        if bus != 0 && bus == b[0x19] && bus <= b[0x1a] && devfn == 0 && b[0x3e] & 0x40 == 0 {
            return Some((false, offset as usize & 4095));
        }
        None
    }
    fn bar(&self, a: u64) -> Option<usize> {
        if self.root.cmd() & 2 == 0 || self.endpoint.cmd() & 2 == 0 || self.root.b[0x3e] & 0x40 != 0
        {
            return None;
        }
        let cfg = &self.root.b[..];
        let start = u64::from(u16at(cfg, 0x20) & 0xfff0) << 16;
        let end = (u64::from(u16at(cfg, 0x22) & 0xfff0) << 16) | 0xfffff;
        let pbase =
            (u64::from(u32at(cfg, 0x28)) << 32) | (u64::from(u16at(cfg, 0x24) & 0xfff0) << 16);
        let pend = (u64::from(u32at(cfg, 0x2c)) << 32)
            | (u64::from(u16at(cfg, 0x26) & 0xfff0) << 16)
            | 0xfffff;
        if !(start..=end).contains(&a) && !(pbase..=pend).contains(&a) {
            return None;
        }
        let ep = &self.endpoint.b[..];
        let base = (u64::from(u32at(ep, 0x14)) << 32) | u64::from(u32at(ep, 0x10) & !15);
        let o = a.wrapping_sub(base);
        (o < SIZE).then_some(o as usize)
    }
    pub fn mapped(a: u64) -> bool {
        a.wrapping_sub(ECAM) < 0x1000_0000 || REGIONS.iter().any(|&(b, n)| a.wrapping_sub(b) < n)
    }
    pub fn read(&self, a: u64, n: u8) -> u64 {
        let ones = u64::MAX >> (64 - 8 * n);
        if a.wrapping_sub(ECAM) < 0x1000_0000 {
            return self
                .config(a)
                .and_then(|(r, o)| {
                    peek(
                        if r {
                            &self.root.b[..]
                        } else {
                            &self.endpoint.b[..]
                        },
                        o,
                        n,
                    )
                })
                .unwrap_or(ones);
        }
        let Some(o) = self.bar(a) else { return ones };
        let word = |o: usize| match o {
            0x2000..0x2050 => self.table[(o - 0x2000) / 16][(o / 4) & 3],
            0x3000 => self.pba as u32,
            0x3004 => (self.pba >> 32) as u32,
            _ => self.nvme.read(o),
        };
        let x = u64::from(word(o & !3));
        if n == 8 {
            x | (u64::from(word(o + 4)) << 32)
        } else {
            (x >> ((o & 3) * 8)) & ones
        }
    }
    pub fn write(&mut self, a: u64, n: u8, v: u64) {
        if a.wrapping_sub(ECAM) < 0x1000_0000 {
            if let Some((r, o)) = self.config(a) {
                if r {
                    let old = self.root.b[0x3e];
                    self.root.write(o, n, v);
                    if old & 64 == 0 && self.root.b[0x3e] & 64 != 0 {
                        self.endpoint = Config::new(false);
                        self.table = [[0, 0, 0, 1]; VECTORS];
                        self.pba = 0;
                        self.nvme.write(20, 0)
                    }
                } else {
                    self.endpoint.write(o, n, v)
                }
            }
            return;
        }
        let Some(o) = self.bar(a) else { return };
        if n < 4 || o & 3 != 0 {
            return;
        }
        let mut word = |o: usize, v: u32| match o {
            0x2000..0x2050 => {
                let i = (o - 0x2000) / 16;
                let w = (o / 4) & 3;
                self.table[i][w] = v & match w {
                    0 => !3,
                    3 => 1,
                    _ => u32::MAX,
                }
            }
            0x3000..0x3008 => (),
            _ => self.nvme.write(o, v),
        };
        word(o, v as u32);
        if n == 8 {
            word(o + 4, (v >> 32) as u32)
        }
    }
    pub fn intx(&self) -> bool {
        self.endpoint.cmd() & (1 << 10) == 0
            && self.endpoint.b[MSI + 2] & 1 == 0
            && self.endpoint.b[MSIX + 3] & 128 == 0
            && self.nvme.intx()
    }
    pub fn tick<F: FnMut(u64, usize)>(&mut self, b: &mut Dma<'_, F>) {
        if (!self.nvme.has_work() && self.pba == 0)
            || self.endpoint.cmd() & 4 == 0
            || self.root.cmd() & 4 == 0
        {
            return;
        }
        let cfg = &self.endpoint.b[..];
        let table = &self.table;
        let before = self.pba;
        let pending = &mut self.pba;
        let mut send = |b: &mut Dma<'_, F>, vector: u16| {
            if cfg[MSIX + 3] & 128 != 0 {
                let i = usize::from(vector);
                if i >= VECTORS {
                    return;
                }
                let t = table[i];
                let bit = 1 << i;
                if cfg[MSIX + 3] & 64 != 0 || t[3] & 1 != 0 {
                    *pending |= bit
                } else {
                    *pending &= !bit;
                    b.message(u64::from(t[0]) | (u64::from(t[1]) << 32), t[2]);
                }
            } else if cfg[MSI + 2] & 1 != 0 {
                b.message(
                    u64::from(u32at(cfg, MSI + 4)) | (u64::from(u32at(cfg, MSI + 8)) << 32),
                    u32::from(u16at(cfg, MSI + 12)),
                );
            }
        };
        if before != 0 && cfg[MSIX + 3] & 0xc0 == 0x80 {
            for (i, e) in table.iter().enumerate() {
                if e[3] & 1 == 0 && before & (1 << i) != 0 {
                    send(b, i as u16)
                }
            }
        }
        self.nvme.run(b, send);
    }
}
