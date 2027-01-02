// Intel 82576EB: per-LAN register file, Clause 22 PHY, advanced TX/RX rings.
// The two PCI functions share their serial EEPROM and communicate over real frames.
use super::DmaMemory;
use crate::hardware::ethernet::{Frame, Frames, Jack, PartialSum, Payload, Port, Spare};
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};
const RCTL: usize = 0x100;
const TCTL: usize = 0x400;
const ICR: usize = 0xc0;
const IMS: usize = 0xd0;
const EICR: usize = 0x1580;
const EIMS: usize = 0x1524;
const EN: u32 = 1 << 25;
fn u32le(s: &[u8]) -> u32 {
    u32::from_le_bytes(s[..4].try_into().unwrap())
}
fn u64le(s: &[u8]) -> u64 {
    u64::from_le_bytes(s[..8].try_into().unwrap())
}
pub(super) struct Shared {
    words: [u16; 512],
    semaphore: AtomicU32,
    sw_fw: AtomicU32,
}
pub(super) fn nvm(p: &[Arc<Jack>; 2]) -> Arc<Shared> {
    let mut w = [0xffff; 512];
    w[0x0c] = 0x8086;
    w[0x0d] = 0x10c9;
    w[0x0b] = 0xa03c;
    w[0x11] = 0x10c9;
    w[0x3d] = 0x80;
    for (f, j) in p.iter().enumerate() {
        for (i, bytes) in j.mac.as_chunks::<2>().0.iter().enumerate() {
            let word = u16::from_le_bytes([bytes[0], bytes[1]]);
            w[0x80 + f * 3 + i] = word;
            if f == 0 {
                w[i] = word
            }
        }
    }
    w[0x3f] = 0xbabau16.wrapping_sub(w[..0x3f].iter().fold(0u16, |a, b| a.wrapping_add(*b)));
    Arc::new(Shared {
        words: w,
        semaphore: AtomicU32::new(0),
        sw_fw: AtomicU32::new(0),
    })
}
#[derive(Clone, Copy, Default)]
struct Context {
    lens: u32,
    kind: u32,
    seg: u32,
}
#[derive(Default)]
struct Tx {
    ctx: [Context; 2],
    frame: Vec<u8>,
    discard: bool,
    packet_meta: Option<u32>,
}
fn ring(tx: bool, q: usize) -> usize {
    match (tx, q < 4) {
        (true, true) => 0x3800 + q * 0x100,
        (false, true) => 0x2800 + q * 0x100,
        (true, false) => 0xe000 + q * 0x40,
        (false, false) => 0xc000 + q * 0x40,
    }
}
fn queue(o: usize) -> Option<(bool, usize, usize)> {
    for (tx, b, stride, count) in [
        (false, 0x2800, 256, 4),
        (true, 0x3800, 256, 4),
        (false, 0xc000, 64, 16),
        (true, 0xe000, 64, 16),
    ] {
        if (b..b + stride * count).contains(&o) {
            return Some((tx, (o - b) / stride, (o - b) % stride));
        }
    }
    None
}
pub(super) fn rx_tail(o: usize) -> bool {
    matches!(queue(o), Some((false, _, 0x18)))
}
// Toeplitz contributions depend on the programmed key, not on each packet.
// Two nibble tables per tuple byte fit all IPv4/IPv6 address-and-port inputs.
struct RssKey(Box<[[[u32; 16]; 2]; 36]>);
impl RssKey {
    fn update(&mut self, words: &[u32]) {
        let mut key = [0u8; 40];
        for (bytes, word) in key.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *bytes = word.to_le_bytes();
        }
        let mut window = u32::from_be_bytes(key[..4].try_into().unwrap());
        for (lookup, &next) in self.0.iter_mut().zip(&key[4..]) {
            let mut bits = [0; 8];
            for (j, contribution) in bits.iter_mut().enumerate() {
                *contribution = window;
                window = window << 1 | u32::from((next >> (7 - j)) & 1);
            }
            for (half, nibble) in lookup.iter_mut().enumerate() {
                for n in 1usize..16 {
                    nibble[n] =
                        nibble[n & (n - 1)] ^ bits[half * 4 + 3 - n.trailing_zeros() as usize];
                }
            }
        }
    }
    fn hash(&self, addresses: &[u8], ports: &[u8]) -> u32 {
        self.0
            .iter()
            .zip(addresses.iter().chain(ports))
            .fold(0, |v, (t, &b)| {
                v ^ t[0][usize::from(b >> 4)] ^ t[1][usize::from(b & 15)]
            })
    }
}
// Lazily retain a bounded set of DMA snapshots and wire headers. No reserve
// for unused cards, and a burst of jumbo frames cannot displace small headers.
#[derive(Default)]
struct Buffers {
    bytes: [Vec<Vec<u8>>; 4],
    packets: Vec<Arc<Vec<u8>>>,
}
impl Buffers {
    fn class(n: usize) -> usize {
        match n {
            0..=256 => 0,
            257..=2048 => 1,
            2049..=16384 => 2,
            _ => 3,
        }
    }
    fn take(&mut self, n: usize) -> Vec<u8> {
        let mut v = self.bytes[Self::class(n)].pop().unwrap_or_default();
        v.reserve(n);
        v
    }
    fn packet(&mut self, data: Vec<u8>) -> (Arc<Vec<u8>>, Vec<u8>) {
        while let Some(mut p) = self.packets.pop() {
            if let Some(v) = Arc::get_mut(&mut p) {
                let spare = std::mem::replace(v, data);
                return (p, spare);
            }
        }
        (Arc::new(data), Vec::new())
    }
    fn keep(&mut self, spare: Spare) {
        let mut v = match spare {
            Spare::Bytes(v) => v,
            Spare::Packet(p) => {
                if p.capacity() <= 131072 && self.packets.len() < 32 {
                    self.packets.push(p);
                }
                return;
            }
        };
        let cap = v.capacity();
        let class = Self::class(cap);
        if cap != 0 && cap <= 131072 && self.bytes[class].len() < [256, 64, 16, 16][class] {
            v.clear();
            self.bytes[class].push(v);
        }
    }
}
pub(super) struct Mac {
    r: Box<[u32]>,
    port: Port,
    outbound: Frames,
    nvm: Arc<Shared>,
    function: usize,
    phy: [u16; 32],
    phy_pages: std::collections::BTreeMap<u16, u16>,
    rss_key: Option<RssKey>,
    tx: [Tx; 16],
    tails: u16,
    dirty: bool,
    legacy_sent: bool,
    ext_sent: u32,
    next_irq: [Option<Instant>; 10],
    due: Option<Instant>,
    incoming: Frames,
    buffers: Buffers,
    returned: std::collections::VecDeque<Spare>,
    mode: u8,
}
impl Mac {
    pub fn new(port: Arc<Jack>, nvm: Arc<Shared>, function: usize) -> Self {
        let mut s = Self {
            r: vec![0; 0x20000 / 4].into_boxed_slice(),
            port: Port::new(port),
            outbound: Frames::with_capacity(64),
            nvm,
            function,
            phy: [0; 32],
            phy_pages: Default::default(),
            rss_key: None,
            tx: Default::default(),
            tails: 0,
            dirty: false,
            legacy_sent: false,
            ext_sent: 0,
            next_irq: [None; 10],
            due: None,
            incoming: Frames::new(),
            buffers: Buffers::default(),
            returned: Default::default(),
            mode: 0,
        };
        s.reset();
        s
    }
    fn get(&self, o: usize) -> u32 {
        self.r[o / 4]
    }
    fn set(&mut self, o: usize, v: u32) {
        self.r[o / 4] = v
    }
    fn add(&mut self, o: usize, v: u32) {
        self.set(o, self.get(o).wrapping_add(v))
    }
    pub fn reset(&mut self) {
        self.r.fill(0);
        self.rss_key = None;
        self.ext_sent = 0;
        self.next_irq.fill(None);
        self.due = None;
        self.tx = Default::default();
        self.outbound.clear();
        self.tails = 0;
        self.dirty = true;
        self.legacy_sent = false;
        self.phy = [0; 32];
        self.phy_pages.clear();
        self.phy[16] = 0x120;
        self.phy[0] = 0x1140;
        self.phy[4] = 0x1e1;
        self.phy[9] = 0x200;
        self.set(0, 0x40);
        self.set(0x10, 0x1f00);
        self.set(0x1010, 0x0c0000);
        self.set(0x1000, 0x00200030);
        self.set(0x2404, 64);
        self.set(0x3404, 32);
        self.set(0x5004, 1518);
        self.set(0x5000, 0x300);
        self.set(0x38, 0x8100);
        let n = 0x80 + 3 * self.function;
        self.set(
            0x5400,
            u32::from(self.nvm.words[n]) | u32::from(self.nvm.words[n + 1]) << 16,
        );
        self.set(0x5404, 0x80000000 | u32::from(self.nvm.words[n + 2]));
        self.negotiate();
        self.mode = self.port.mode.load(Ordering::Acquire);
    }
    fn sample_link(&mut self) {
        let mode = self.port.mode.load(Ordering::Acquire);
        if self.mode != mode {
            self.mode = mode;
            self.event(4, None)
        }
    }
    fn link(&self) -> bool {
        self.mode != 0
    }
    fn negotiate(&self) {
        let c = self.phy[0];
        let modes = if c & 0x0c00 != 0 {
            0
        } else if c & 0x1000 != 0 {
            ((self.phy[4] >> 5) & 15) | ((self.phy[9] >> 4) & 48)
        } else {
            let speed = if c & 0x40 != 0 {
                4
            } else if c & 0x2000 != 0 {
                2
            } else {
                0
            };
            1 << (speed + u16::from(c & 0x100 != 0))
        };
        self.port.advertise(modes as u8)
    }
    fn phy_read(&self, n: usize) -> u16 {
        let up = self.link();
        let partner = if up && matches!(n, 5 | 10) {
            u16::from(self.port.partner())
        } else {
            0
        };
        if (16..31).contains(&n) && self.phy[31] & !31 != 0 {
            return *self
                .phy_pages
                .get(&((self.phy[31] & !31) | n as u16))
                .unwrap_or(&0);
        }
        match n {
            1 => {
                0x7949
                    | if up {
                        4 | if self.phy[0] & 0x1000 != 0 { 32 } else { 0 }
                    } else {
                        0
                    }
            }
            2 => 0x02a8,
            3 => 0x0391,
            5 => {
                if up {
                    1 | ((partner & 15) << 5) | 0x4000
                } else {
                    0
                }
            }
            6 => u16::from(up),
            10 => {
                if up {
                    0x3000 | ((partner & 48) << 6)
                } else {
                    0
                }
            }
            15 => 0x3000,
            17 => {
                if up {
                    u16::from(1 + (self.mode - 1) / 2) << 14
                } else {
                    0
                }
            }
            _ => self.phy[n],
        }
    }
    fn vector(&mut self, v: u32) {
        if v & 128 != 0 && v & 31 < 10 {
            self.set(EICR, self.get(EICR) | (1 << (v & 31)));
            self.dirty = true
        }
    }
    fn event(&mut self, icr: u32, q: Option<(usize, bool)>) {
        self.set(ICR, self.get(ICR) | icr);
        self.dirty = true;
        if self.get(0x1514) & 16 != 0 {
            if let Some((q, tx)) = q {
                self.vector(self.get(0x1700 + (q % 8) * 4) >> ((q / 8) * 16 + usize::from(tx) * 8))
            } else if self.get(IMS) & icr != 0 {
                self.vector(self.get(0x1740) >> 8)
            }
        }
    }
    pub fn intx(&self) -> bool {
        self.get(ICR) & self.get(IMS) != 0
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.due
    }
    pub fn work(&self) -> bool {
        self.due.is_some_and(|t| Instant::now() >= t) || self.work_now()
    }
    pub fn work_now(&self) -> bool {
        self.dirty
            || self.tails != 0
            || self.port.ready()
            || self.port.mode.load(Ordering::Acquire) != self.mode
    }
    pub fn read(&mut self, mut o: usize) -> u32 {
        if let Some((tx, q, d)) = queue(o) {
            o = ring(tx, q) + d
        }
        match o {
            8 => {
                self.sample_link();
                (self.function as u32) << 2
                    | if self.link() {
                        2 | u32::from(self.mode.is_multiple_of(2))
                            | (u32::from((self.mode - 1) / 2) << 6)
                    } else {
                        0
                    }
            }
            0x5b50 => self.nvm.semaphore.fetch_or(1, Ordering::AcqRel),
            0x5b5c => self.nvm.sw_fw.load(Ordering::Acquire),
            ICR => {
                let v = self.get(ICR) | if self.intx() { 1 << 31 } else { 0 };
                self.set(ICR, 0);
                self.legacy_sent = false;
                v
            }
            EICR => {
                self.ext_sent = 0;
                let v = self.get(o);
                self.set(o, 0);
                v
            }
            0x4000..0x4100 => {
                let v = self.get(o);
                self.set(o, 0);
                v
            }
            _ => self.get(o),
        }
    }
    pub fn write(&mut self, mut o: usize, mut v: u32) {
        if let Some((tx, q, d)) = queue(o) {
            o = ring(tx, q) + d;
            v &= match d {
                0 => !127,
                8 => 0xffff0,
                0x10 | 0x18 => 0xffff,
                _ => !0,
            };
            if tx && matches!(d, 0x18 | 0x28) {
                self.tails |= 1 << q
            }
            self.set(o, v);
            return;
        }
        match o {
            0 if v & (1 << 26) != 0 => self.reset(),
            0x5b50 => self.nvm.semaphore.store(v & 3, Ordering::Release),
            0x5b5c => self.nvm.sw_fw.store(v & 65535, Ordering::Release),
            8 | 0x1010 | 0xb600..0xb700 => (),
            0x10 => self.set(
                o,
                (self.get(o) & 0x7f00) | (v & 0x47) | if v & 64 != 0 { 128 } else { 0 },
            ),
            0x14 if v & 1 != 0 => {
                let addr = ((v >> 2) & 0x3fff) as usize;
                self.set(
                    o,
                    (v & 0xffff)
                        | 2
                        | (u32::from(*self.nvm.words.get(addr).unwrap_or(&0xffff)) << 16),
                )
            }
            0x20 => {
                self.sample_link();
                let n = ((v >> 16) & 31) as usize;
                let a = (v >> 21) & 31;
                let mut val = v | (1 << 28);
                if a != 1 {
                    val |= 1 << 30
                } else if v & (1 << 27) != 0 {
                    val = (val & !65535) | u32::from(self.phy_read(n))
                } else if v & (1 << 26) != 0 {
                    if (16..31).contains(&n) && self.phy[31] & !31 != 0 {
                        self.phy_pages
                            .insert((self.phy[31] & !31) | n as u16, v as u16);
                    } else if n == 0 {
                        self.phy[0] = v as u16 & !0x8200
                    } else if !matches!(n, 1 | 2 | 3 | 5 | 6 | 10 | 15 | 17) {
                        self.phy[n] = v as u16
                    }
                    if matches!(n, 0 | 4 | 9) {
                        self.negotiate()
                    }
                }
                self.set(o, val);
                if v & (1 << 29) != 0 {
                    self.event(1 << 9, None)
                }
            }
            ICR => {
                self.set(ICR, self.get(ICR) & !v);
                self.legacy_sent = false
            }
            0xc8 => self.event(v & 0x7fffffff, None),
            IMS => {
                self.set(IMS, self.get(IMS) | v);
                if self.intx() {
                    self.event(self.get(ICR) & self.get(IMS), None)
                }
            }
            0xd8 => {
                self.set(IMS, self.get(IMS) & !v);
                if !self.intx() {
                    self.legacy_sent = false
                }
            }
            0x1520 => {
                self.set(EICR, self.get(EICR) | v);
                self.dirty = true
            }
            EICR => {
                self.ext_sent &= !v;
                self.set(o, self.get(o) & !v)
            }
            EIMS => {
                self.set(o, self.get(o) | v);
                self.dirty = true
            }
            0x1528 => {
                self.ext_sent &= !v;
                self.set(EIMS, self.get(EIMS) & !v)
            }
            0x1514 => {
                self.set(o, v);
                self.dirty = true;
            }
            0x1680..0x16a8 => {
                // The count-ignore command bit is not a stored interval bit.
                self.set(o, v & !(1 << 31));
                if v & (1 << 31) == 0 {
                    self.next_irq[(o - 0x1680) / 4] = None;
                    self.dirty = true;
                }
            }
            0x2c | 0x30 | 0x170 => self.set(o, v & 65535),
            0x5c80..0x5ca8 => {
                self.set(o, v);
                let key = self
                    .rss_key
                    .get_or_insert_with(|| RssKey(Box::new([[[0; 16]; 2]; 36])));
                key.update(&self.r[0x5c80 / 4..0x5ca8 / 4]);
            }
            0x4010..0x4100 => (),
            _ => self.set(o, v),
        }
    }
    fn address(&self, r: usize, i: u32) -> Option<u64> {
        let base = u64::from(self.get(r)) | (u64::from(self.get(r + 4)) << 32);
        base.checked_add(u64::from(i) * 16)
    }
    fn filter(&self, f: &[u8]) -> bool {
        if f.len() < 14 {
            return false;
        }
        let r = self.get(RCTL);
        let a = &f[..6];
        if a == [255; 6] {
            return r & 0x8000 != 0;
        }
        if a[0] & 1 == 0 && r & 8 != 0 || a[0] & 1 != 0 && r & 16 != 0 {
            return true;
        }
        for n in 0..24 {
            let o = if n < 16 {
                0x5400 + n * 8
            } else {
                0x54e0 + (n - 16) * 8
            };
            let hi = self.get(o + 4);
            if hi >> 31 != 0
                && self.get(o) == u32le(a)
                && hi as u16 == u16::from_le_bytes([a[4], a[5]])
            {
                return true;
            }
        }
        if a[0] & 1 != 0 {
            let shift = [4, 3, 2, 0][((r >> 12) & 3) as usize];
            let hash = ((u16::from(a[5]) << 8) | u16::from(a[4])) >> shift;
            let bit = usize::from(hash & 4095);
            return self.get(0x5200 + 4 * (bit / 32)) & (1 << (bit % 32)) != 0;
        }
        false
    }
    // Non-virtualized RSS: choose an RX ring from the programmed key and RETA.
    fn steer(&self, f: &[u8]) -> (usize, u32, u16) {
        let cfg = self.get(0x5818);
        if cfg & 7 != 2 || self.get(0x5000) & (1 << 13) == 0 || f.len() < 14 {
            return (0, 0, 0);
        }
        let mut p = &f[14..];
        let mut typ = be16(&f[12..]);
        if typ == 0x8100 && p.len() >= 4 {
            typ = be16(&p[2..]);
            p = &p[4..]
        }
        let (addresses, off, proto, v4) = match typ {
            0x800 if p.len() >= 20 && p[0] >> 4 == 4 => (
                &p[12..20],
                usize::from(p[0] & 15) * 4,
                if be16(&p[6..]) & 0x3fff == 0 { p[9] } else { 0 },
                true,
            ),
            0x86dd if p.len() >= 40 && p[0] >> 4 == 6 => (&p[8..40], 40, p[6], false),
            _ => return (0, 0, 0),
        };
        let ports = match (v4, proto) {
            (true, 6) if cfg & (1 << 16) != 0 => 1,
            (false, 6) if cfg & (1 << 21) != 0 => 3,
            (true, 17) if cfg & (1 << 22) != 0 => 7,
            (false, 17) if cfg & (1 << 23) != 0 => 8,
            _ => 0,
        };
        let (l4, kind) = if ports != 0 && off + 4 <= p.len() {
            (&p[off..off + 4], ports)
        } else if v4 && cfg & (1 << 17) != 0 {
            (&p[..0], 2)
        } else if !v4 && cfg & (1 << 20) != 0 {
            (&p[..0], 5)
        } else {
            return (0, 0, 0);
        };
        let hash = self.rss_key.as_ref().map_or(0, |k| k.hash(addresses, l4));
        let ix = (hash & 127) as usize;
        let q = (self.get(0x5c00 + ix / 4 * 4) >> (8 * (ix % 4))) & 7;
        (q as usize, hash, kind)
    }
    fn receive(&mut self, b: &mut impl DmaMemory, frame: &mut Frame) {
        if self.get(RCTL) & (1 << 26) == 0 {
            frame.flatten()
        }
        let Frame {
            bytes: f,
            sum,
            payload,
        } = frame;
        let tail = payload.as_ref().map_or(&[][..], Payload::bytes);
        if self.get(RCTL) & 2 == 0 || !self.filter(f) {
            return;
        }
        if f.len() + tail.len()
            > if self.get(RCTL) & 32 != 0 {
                self.get(0x5004).saturating_sub(4) as usize
            } else {
                1518
            }
        {
            self.add(0x40ac, 1);
            return;
        }
        let (q, hash, rss) = self.steer(f);
        let r = ring(false, q);
        if self.get(r + 0x28) & EN == 0 {
            return;
        }
        let mut vlan = 0;
        let mut vp = 0;
        if f.len() >= 18 && u16::from_be_bytes([f[12], f[13]]) == self.get(0x38) as u16 {
            vlan = u16::from_be_bytes([f[14], f[15]]);
            let tag = usize::from(vlan & 4095);
            if self.get(RCTL) & (1 << 18) != 0
                && self.get(0x5600 + (tag / 32) * 4) & (1 << (tag % 32)) == 0
            {
                return;
            }
            if self.get(0) & (1 << 30) != 0 {
                f.drain(12..16);
                if sum.start >= 16 {
                    sum.start -= 4
                } else {
                    sum.len = 0
                }
                vp = 8
            }
        }
        let cs = rx_checksum(f, tail, self.get(0x5000), *sum);
        if self.get(RCTL) & (1 << 26) == 0 {
            let crc = crc(f, 0xedb88320);
            f.extend(crc.to_le_bytes())
        }
        let count = self.get(r + 8) / 16;
        let h = self.get(r + 16);
        let t = self.get(r + 24);
        if count < 2 || h >= count || t >= count {
            return;
        }
        let sr = self.get(r + 12);
        let advanced = sr & 0x0e00_0000 != 0;
        let chunk = if advanced {
            ((sr & 127) as usize * 1024).max(1024)
        } else {
            2048
        };
        let length = f.len() + tail.len();
        if length.div_ceil(chunk) > (t + count - h) as usize % count as usize {
            self.add(0x4010, 1);
            return;
        }
        let mut i = h;
        let mut pos = 0;
        while pos < length {
            let Some(a) = self.address(r, i) else { return };
            let mut d = [0; 16];
            if b.read(a, &mut d).is_err() {
                return;
            }
            let dst = u64le(&d);
            let n = (length - pos).min(chunk);
            let head_n = n.min(f.len().saturating_sub(pos));
            let h = pos.min(f.len());
            let t = pos.saturating_sub(f.len());
            if b.write_pair(dst, &f[h..h + head_n], &tail[t..t + n - head_n])
                .is_err()
            {
                return;
            }
            pos += n;
            let last = pos == length;
            d.fill(0);
            let st = 1 | if last { 2 | cs | vp } else { 0 };
            if advanced {
                d[..2].copy_from_slice(&rss.to_le_bytes());
                d[4..8].copy_from_slice(&hash.to_le_bytes());
                d[8..12].copy_from_slice(&st.to_le_bytes());
                d[12..14].copy_from_slice(&(n as u16).to_le_bytes());
                d[14..].copy_from_slice(&vlan.to_le_bytes())
            } else {
                d[8..10].copy_from_slice(&(n as u16).to_le_bytes());
                d[12] = st as u8;
                d[13] = (st >> 24) as u8;
                d[14..].copy_from_slice(&vlan.to_le_bytes())
            }
            // Both DD and the length polled by igb are in the aligned final
            // 64-bit writeback beat. Publish that beat as one transaction.
            if b.write(a, &d).is_err() {
                return;
            }
            i = (i + 1) % count;
            self.set(r + 16, i);
        }
        self.add(0x4074, 1);
        self.add(0x4088, length as u32);
        self.event(128, Some((q, false)))
    }
    fn wire(&mut self, b: &mut impl DmaMemory, mut frame: Frame, buffers: &mut Buffers) {
        if frame.bytes.len() < 14 {
            return;
        }
        if self.get(TCTL) & 8 != 0 && frame.len() < 60 {
            frame.flatten();
            frame.bytes.resize(60, 0)
        }
        self.add(0x4080, 1);
        self.add(0x4090, frame.len() as u32);
        if self.get(RCTL) & 0xc0 == 0x40 || self.phy[0] & 0x4000 != 0 {
            self.receive(b, &mut frame);
            frame.return_buffers(|v| buffers.keep(v));
        } else if self.link() {
            self.outbound.push_back(frame);
            if self.outbound.len() >= 64 {
                self.port.transmit_batch(&mut self.outbound);
            }
        }
    }
    fn transmit(&mut self, b: &mut impl DmaMemory, q: usize, buffers: &mut Buffers) {
        let r = ring(true, q);
        let count = self.get(r + 8) / 16;
        let mut h = self.get(r + 16);
        let tail = self.get(r + 24);
        self.tails &= !(1 << q);
        if self.get(TCTL) & 2 == 0
            || self.get(r + 0x28) & EN == 0
            || count < 2
            || h >= count
            || tail >= count
        {
            return;
        }
        for _ in 0..256 {
            if h == tail {
                return;
            }
            let Some(a) = self.address(r, h) else { return };
            let mut d = [0; 16];
            if b.read(a, &mut d).is_err() {
                return;
            }
            let flags = u32le(&d[8..]);
            let meta = u32le(&d[12..]);
            let advanced = flags & 0x20000000 != 0;
            if advanced && flags & 0x00f00000 == 0x00200000 {
                self.tx[q].ctx[((meta >> 4) & 1) as usize] = Context {
                    lens: u32le(&d),
                    kind: flags,
                    seg: meta,
                }
            } else {
                let n = (flags & 65535) as usize;
                let tx = &mut self.tx[q];
                if tx.frame.capacity() == 0 && !tx.discard && n != 0 {
                    let hint = if advanced && flags >> 31 != 0 {
                        let ctx = &tx.ctx[((meta >> 4) & 1) as usize];
                        let h = ((ctx.lens >> 9) & 127) + (ctx.lens & 511) + ((ctx.seg >> 8) & 255);
                        (h + (meta >> 14)) as usize
                    } else {
                        n
                    };
                    // Descriptor length is only a capacity hint. Every segment
                    // still undergoes the same length, DMA and protocol checks.
                    tx.frame = buffers.take(hint.max(n).min(131072));
                }
                tx.packet_meta.get_or_insert(meta);
                if !tx.discard {
                    if tx.frame.len() + n <= 131072 {
                        if b.read_append(u64le(&d), n, &mut tx.frame).is_err() {
                            tx.discard = true;
                        }
                    } else {
                        tx.discard = true
                    }
                }
                if flags & 0x01000000 != 0 {
                    let first = tx.packet_meta.take().unwrap_or(meta);
                    let f = std::mem::take(&mut tx.frame);
                    let bad = std::mem::take(&mut tx.discard);
                    let ctx = tx.ctx[((first >> 4) & 1) as usize];
                    if !bad
                        && let Some(mut buffer) =
                            process_frame(f, ctx, flags, first, buffers, |x, bufs| {
                                self.wire(b, x, bufs)
                            })
                    {
                        buffer.clear();
                        self.tx[q].frame = buffer;
                    }
                }
            }
            if flags & 0x08000000 != 0 {
                if b.write(a + 12, &(meta | 1).to_le_bytes()).is_err() {
                    return;
                }
                self.event(1, Some((q, true)))
            }
            h = (h + 1) % count;
            self.set(r + 16, h);
        }
        if h != tail {
            self.tails |= 1 << q
        }
    }
    pub fn tick(&mut self, b: &mut impl DmaMemory) -> u32 {
        self.sample_link();
        let mut q = self.tails;
        let mut buffers = std::mem::take(&mut self.buffers);
        if q != 0 {
            self.port.reclaim(|v| buffers.keep(v));
        }
        while q != 0 {
            let i = q.trailing_zeros() as usize;
            q &= q - 1;
            self.transmit(b, i, &mut buffers)
        }
        self.buffers = buffers;
        if !self.outbound.is_empty() {
            self.port.transmit_batch(&mut self.outbound);
        }
        let mut incoming = std::mem::take(&mut self.incoming);
        self.port.receive_batch(&mut incoming);
        for mut f in incoming.drain(..) {
            self.receive(b, &mut f);
            f.return_buffers(|v| self.returned.push_back(v));
        }
        if !self.returned.is_empty() {
            self.port.give_back(&mut self.returned);
        }
        self.incoming = incoming;
        self.dirty = false;
        self.due = None;
        if self.get(0x1514) & 16 != 0 {
            let eligible = self.get(EICR) & self.get(EIMS) & !self.ext_sent & 0x3ff;
            let mut bits = eligible;
            if eligible != 0 {
                let now = Instant::now();
                for i in 0..10 {
                    if eligible & (1 << i) == 0 {
                        continue;
                    }
                    if let Some(d) = self.next_irq[i]
                        && d > now
                    {
                        self.due = Some(self.due.map_or(d, |v| v.min(d)));
                        bits &= !(1 << i);
                    } else {
                        let ns = u64::from(self.get(0x1680 + 4 * i) & 0x7ffe) * 256;
                        self.next_irq[i] = Some(now + Duration::from_nanos(ns));
                    }
                }
            }
            self.set(EICR, self.get(EICR) & !(bits & self.get(0x152c)));
            if self.get(0x1514) & (1 << 30) != 0 {
                self.set(EIMS, self.get(EIMS) & !(bits & self.get(0x1530)));
            }
            self.ext_sent = self.get(EICR) & self.get(EIMS) & 0x3ff & !(eligible & !bits);
            bits
        } else if self.intx() && !self.legacy_sent {
            self.legacy_sent = true;
            1
        } else {
            0
        }
    }
}
fn crc(bytes: &[u8], poly: u32) -> u32 {
    let mut v = !0u32;
    for byte in bytes {
        v ^= u32::from(*byte);
        for _ in 0..8 {
            v = v >> 1 ^ (poly & 0u32.wrapping_sub(v & 1))
        }
    }
    !v
}
fn sum(bytes: &[u8]) -> u32 {
    let (words, tail) = bytes.as_chunks::<2>();
    words.iter().fold(
        u32::from(tail.first().copied().unwrap_or(0)) << 8,
        |s, &word| s + u32::from(u16::from_be_bytes(word)),
    )
}
fn joined_sum(head: &[u8], tail: &[u8]) -> u32 {
    let a = sum(head);
    if tail.is_empty() {
        return a;
    }
    if head.len() & 1 == 0 {
        return a + sum(tail);
    }
    // The odd byte at the end of the header occupies the high half.
    a + u32::from(tail[0]) + sum(&tail[1..])
}
fn fold(mut v: u32) -> u16 {
    while v >> 16 != 0 {
        v = (v & 65535) + (v >> 16)
    }
    !(v as u16)
}
fn be16(b: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([b[0], b[1]]))
}
fn word(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes())
}
fn rx_checksum(f: &[u8], tail: &[u8], ctrl: u32, cached: PartialSum) -> u32 {
    if f.len() < 14 {
        return 4;
    }
    let mut ip = 14;
    let mut et = be16(&f[12..]);
    if et == 0x8100 && f.len() >= 18 {
        et = be16(&f[16..]);
        ip = 18
    }
    let p = &f[ip..];
    let (proto, pseudo, off, end) = match et {
        0x800 if p.len() >= 20 && p[0] >> 4 == 4 => {
            let off = usize::from(p[0] & 15) * 4;
            let end = be16(&p[2..]);
            if off < 20
                || off > end
                || off > p.len()
                || end > p.len() + tail.len()
                || be16(&p[6..]) & 0x3fff != 0
            {
                return 4;
            }
            if ctrl & (1 << 8) != 0 && fold(sum(&p[..off])) != 0 {
                return 1 << 31;
            }
            (p[9], sum(&p[12..20]), off, end)
        }
        0x86dd if p.len() >= 40 && p[0] >> 4 == 6 => {
            let end = 40 + be16(&p[4..]);
            if end > p.len() + tail.len() {
                return 4;
            }
            (p[6], sum(&p[8..40]), 40, end)
        }
        _ => return 4,
    };
    if ctrl & (1 << 9) == 0 {
        return 4;
    }
    let n = end - off;
    let st = match proto {
        6 if n >= 20 => 0x20,
        17 if n >= 8 && off + 8 <= p.len() && be16(&p[off + 6..]) != 0 => 0x10,
        _ => return 4,
    };
    let data_sum = if cached.start == ip + off && cached.len == n {
        cached.value
    } else {
        joined_sum(
            &p[off..end.min(p.len())],
            &tail[..end.saturating_sub(p.len())],
        )
    };
    st | if fold(pseudo + u32::from(proto) + n as u32 + data_sum) != 0 {
        1 << 29
    } else {
        0
    }
}
fn process_frame(
    f: Vec<u8>,
    ctx: Context,
    flags: u32,
    meta: u32,
    buffers: &mut Buffers,
    mut emit: impl FnMut(Frame, &mut Buffers),
) -> Option<Vec<u8>> {
    let ip = ((ctx.lens >> 9) & 127) as usize;
    let l4 = ip + (ctx.lens & 511) as usize;
    let tcp = ctx.kind & 0x1800 == 0x800;
    let sctp = ctx.kind & 0x1800 == 0x1000;
    let put = |mut pkt: Vec<u8>,
               payload: Option<Payload>,
               seg: bool,
               emit: &mut dyn FnMut(Frame, &mut Buffers),
               buffers: &mut Buffers| {
        let mut partial = PartialSum::default();
        if l4 <= pkt.len() && ip < l4 {
            let v4 = pkt[ip] >> 4 == 4;
            let v6 = pkt[ip] >> 4 == 6;
            let tail = payload.as_ref().map_or(&[][..], Payload::bytes);
            let n = (pkt.len() + tail.len() - l4) as u32;
            if v4 && ip + 20 <= l4 && (meta & 256 != 0 || seg) {
                word(&mut pkt, ip + 10, 0);
                let c = fold(sum(&pkt[ip..l4]));
                word(&mut pkt, ip + 10, c)
            }
            if meta & 512 != 0 || seg {
                let o = if tcp { 16 } else { 6 };
                if sctp && l4 + 12 <= pkt.len() {
                    pkt[l4 + 8..l4 + 12].fill(0);
                    let c = crc(&pkt[l4..], 0x82f63b78);
                    pkt[l4 + 8..l4 + 12].copy_from_slice(&c.to_le_bytes())
                } else if l4 + o + 2 <= pkt.len()
                    && ((v4 && ip + 20 <= l4) || (v6 && ip + 40 <= l4))
                {
                    word(&mut pkt, l4 + o, 0);
                    let seed = if v4 {
                        sum(&pkt[ip + 12..ip + 20])
                    } else {
                        sum(&pkt[ip + 8..ip + 40])
                    };
                    let data_sum = joined_sum(&pkt[l4..], tail);
                    let mut c = fold(seed + if tcp { 6 } else { 17 } + n + data_sum);
                    if !tcp && c == 0 {
                        c = 65535
                    }
                    word(&mut pkt, l4 + o, c);
                    partial = PartialSum {
                        start: l4,
                        len: n as usize,
                        value: u32::from(!fold(data_sum)) + u32::from(c),
                    };
                }
            }
        }
        if flags & (1 << 30) != 0 && pkt.len() >= 14 {
            let tag = (ctx.lens >> 16) as u16;
            let tag = tag.to_be_bytes();
            pkt.splice(12..12, [0x81, 0, tag[0], tag[1]]);
            if partial.start >= 12 {
                partial.start += 4
            } else {
                partial.len = 0
            }
        }
        emit(
            Frame {
                bytes: pkt,
                payload,
                sum: partial,
            },
            buffers,
        );
    };
    if flags >> 31 == 0 {
        put(f, None, false, &mut emit, buffers);
        return None;
    }
    let h = l4 + ((ctx.seg >> 8) & 255) as usize;
    let mss = (ctx.seg >> 16) as usize;
    if mss == 0 || h > f.len() || ip + 20 > l4 || l4 + if tcp { 20 } else { 8 } > h {
        return Some(f);
    }
    let v4 = f[ip] >> 4 == 4;
    let id = be16(&f[ip + 4..]) as u16;
    let sequence = if tcp {
        u32::from_be_bytes(f[l4 + 4..l4 + 8].try_into().unwrap())
    } else {
        0
    };
    if !v4 && ip + 40 > l4 {
        return Some(f);
    }
    let (shared, spare) = buffers.packet(f);
    let (hdr, data) = shared.split_at(h);
    // Only well-formed TCP headers are split from their payload. Other frame
    // formats keep the contiguous representation used for their offloads.
    let split = tcp
        && ((v4 && ip + usize::from(hdr[ip] & 15) * 4 == l4 && hdr[ip + 9] == 6)
            || (!v4 && hdr[ip] >> 4 == 6 && ip + 40 == l4 && hdr[ip + 6] == 6))
        && l4 + usize::from(hdr[l4 + 12] >> 4) * 4 == h
        && hdr[l4 + 12] >> 4 >= 5;
    for (i, chunk) in data.chunks(mss).enumerate() {
        let mut seg = buffers.take(h + 4 + if split { 0 } else { chunk.len() });
        seg.extend_from_slice(hdr);
        let payload = if split {
            let start = h + i * mss;
            Some(Payload {
                packet: shared.clone(),
                start,
                end: start + chunk.len(),
            })
        } else {
            seg.extend_from_slice(chunk);
            None
        };
        let n = h + chunk.len();
        if v4 {
            word(&mut seg, ip + 2, (n - ip) as u16);
            word(&mut seg, ip + 4, id.wrapping_add(i as u16))
        } else {
            word(&mut seg, ip + 4, (n - ip - 40) as u16)
        }
        if tcp {
            seg[l4 + 4..l4 + 8]
                .copy_from_slice(&sequence.wrapping_add((i * mss) as u32).to_be_bytes());
            if (i + 1) * mss < data.len() {
                seg[l4 + 13] &= !9
            }
            if i > 0 {
                seg[l4 + 13] &= !128
            }
        } else {
            word(&mut seg, l4 + 4, (n - l4) as u16)
        }
        put(seg, payload, true, &mut emit, buffers);
    }
    // The last delivered segment returns the backing. If no segment escaped
    // (or no split was used), the transmitter can recycle it directly.
    if Arc::strong_count(&shared) == 1 {
        buffers.keep(Spare::Packet(shared));
    }
    Some(spare)
}
