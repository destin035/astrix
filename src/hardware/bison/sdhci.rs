// Single eMMC slot on the DesignWare MSHC standard SDHCI register interface.
use super::RAM;
use super::emmc::{Data, Emmc};
const REFERENCE_HZ: u32 = 10_000_000;
use super::{RAM_SIZE, aia::Fabric, ram::Ram};
use crate::hardware::execution::{Class, Events, Lane, Next};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
struct Dma<'a>(Option<&'a Ram>);
impl Dma<'_> {
    fn span(&self, a: u64, n: usize) -> Option<(&Ram, usize)> {
        let i = usize::try_from(a.checked_sub(RAM)?).ok()?;
        if i.checked_add(n)? > RAM_SIZE {
            return None;
        }
        Some((self.0?, i))
    }
    fn read(&self, a: u64, out: &mut [u8]) -> bool {
        self.span(a, out.len()).is_some_and(|(m, i)| {
            m.dma_read(i, out);
            true
        })
    }
    fn transfer(&mut self, card: &mut Emmc, x: &Transfer, a: u64, n: usize) -> bool {
        let Some((m, i)) = self.span(a, n) else {
            return false;
        };
        let mut address = i;
        // Stream media pages directly through the DMA port. Only the small
        // SD command/EXT_CSD responses below need a scratch buffer.
        if let (Data::Read(b), true) = (&x.data, x.read) {
            return card.read_pages(u64::from(*b) * 512 + x.off as u64, n, |p| {
                m.dma_write(address, p);
                address += p.len()
            });
        }
        if let (Data::Write(b), false) = (&x.data, x.read) {
            return card.fill_pages(u64::from(*b) * 512 + x.off as u64, n, |p| {
                m.dma_read(address, p);
                address += p.len()
            });
        }
        let mut data = vec![0; n];
        if x.read {
            if !card.read(&x.data, x.off, &mut data) {
                return false;
            }
            m.dma_write(i, &data);
            true
        } else {
            m.dma_read(i, &mut data);
            card.write(&x.data, x.off, &data)
        }
    }
}
const CMD: u32 = 1;
const END: u32 = 2;
const DMA: u32 = 8;
const SPACE: u32 = 16;
const AVAIL: u32 = 32;
const CMD_TIMEOUT: u32 = 1 << 16;
const DATA_TIMEOUT: u32 = 1 << 20;
const ADMA: u32 = 1 << 25;
const CAP: u32 = 0x40000000 | (1 << 24) | (1 << 21) | (1 << 19) | (1 << 18) | (52 << 8) | 0x81;
struct Transfer {
    data: Data,
    off: usize,
    len: usize,
    block: usize,
    read: bool,
    stop: Stop,
}
#[derive(Clone, Copy)]
enum Stop {
    SingleOrCounted,
    AutoCmd12,
    Explicit,
}
pub struct DwMshc {
    block: u16,
    count: u16,
    arg: u32,
    command: u16,
    mode: u16,
    resp: [u32; 4],
    host: u8,
    power: u8,
    clock: u16,
    tmout: u8,
    host2: u16,
    ints: u32,
    enabled: u32,
    signal: u32,
    adma: u32,
    adma_error: u8,
    vendor: u16,
    argument2: u32,
    pending: Option<u64>,
    move_at: Option<u64>,
    xfer: Option<Transfer>,
    busy: bool,
}
impl DwMshc {
    pub fn new() -> Self {
        Self {
            block: 0,
            count: 0,
            arg: 0,
            command: 0,
            mode: 0,
            resp: [0; 4],
            host: 0,
            power: 0,
            clock: 0,
            tmout: 0,
            host2: 0,
            ints: 0,
            enabled: 0,
            signal: 0,
            adma: 0,
            adma_error: 0,
            vendor: 1,
            argument2: 0,
            pending: None,
            move_at: None,
            xfer: None,
            busy: false,
        }
    }
    fn reset_lines(&mut self, flags: u8) {
        if flags & 1 != 0 {
            self.block = 0;
            self.count = 0;
            self.arg = 0;
            self.command = 0;
            self.mode = 0;
            self.resp = [0; 4];
            self.host = 0;
            self.power = 0;
            self.clock = 0;
            self.host2 = 0;
            self.ints = 0;
            self.enabled = 0;
            self.signal = 0;
            self.adma = 0;
            self.argument2 = 0;
            self.tmout = 0;
            self.vendor = 1;
        }
        if flags & 3 != 0 {
            self.pending = None
        }
        if flags & 5 != 0 {
            self.xfer = None;
            self.move_at = None;
            self.busy = false;
            self.adma_error = 0
        }
    }
    pub fn deadline(&self) -> Option<u64> {
        self.pending.into_iter().chain(self.move_at).min()
    }
    pub fn irq(&self) -> bool {
        self.ints & self.signal != 0
    }
    fn raise(&mut self, v: u32) {
        self.ints |= v & self.enabled;
    }
    fn ticks(&self, clks: u64) -> u64 {
        let div = ((self.clock >> 8) & 255) | ((self.clock & 0xc0) << 2);
        let scale = if div == 0 { 1 } else { 2 * u64::from(div) };
        (clks * scale * u64::from(REFERENCE_HZ))
            .div_ceil(52_000_000)
            .max(1)
    }
    fn present(&self) -> u32 {
        let mut r = 0x1fff0000; // card inserted, stable/detect, WP pin and CMD/DAT lines high
        if self.busy {
            r &= !(1 << 20);
        } // DAT0 is low during an R1b busy period.
        if self.pending.is_some() {
            r |= 1
        }
        if self.busy || self.xfer.is_some() {
            r |= 2 | 4
        }
        if let Some(x) = &self.xfer {
            r |= if x.read { 1 << 9 } else { 1 << 8 };
            if self.mode & 1 == 0 {
                r |= if x.read { 1 << 11 } else { 1 << 10 }
            }
        }
        r
    }
    fn word(&self, o: u32) -> u32 {
        match o {
            0 => self.argument2,
            4 => self.block as u32 | u32::from(self.count) << 16,
            8 => self.arg,
            12 => self.mode as u32 | u32::from(self.command) << 16,
            0x10 | 0x14 | 0x18 | 0x1c => self.resp[((o - 0x10) / 4) as usize],
            0x24 => self.present(),
            0x28 => self.host as u32 | u32::from(self.power) << 8,
            0x2c => self.clock as u32 | u32::from(self.tmout) << 16,
            0x30 => self.ints | if self.ints >> 16 != 0 { 1 << 15 } else { 0 },
            0x34 => self.enabled,
            0x38 => self.signal,
            0x3c => u32::from(self.host2) << 16,
            0x40 => CAP,
            0x44 => 0,
            0x48 => 50,
            0x54 => u32::from(self.adma_error),
            0x58 => self.adma,
            0xe8 => 0x500,
            0xfc => 0x0002_0000 | u32::from(self.irq()),
            0x52c => u32::from(self.vendor),
            _ => 0,
        }
    }
    pub fn read(&mut self, card: &mut Emmc, o: u32, n: usize) -> u64 {
        if (0x20..0x24).contains(&o) {
            let mut bytes = [0u8; 4];
            self.pio(card, &mut bytes[..n.min(4)], true);
            return u32::from_le_bytes(bytes) as u64;
        }
        let mut v = 0;
        for i in 0..n {
            let p = o + i as u32;
            v |= u64::from((self.word(p & !3) >> (8 * (p % 4))) & 255) << (8 * i);
        }
        v
    }
    pub fn write(&mut self, card: &mut Emmc, o: u32, n: usize, val: u64, now: u64) {
        if (0x20..0x24).contains(&o) {
            self.pio(card, &mut val.to_le_bytes()[..n.min(4)], false);
            return;
        }
        for i in 0..n {
            let p = o + i as u32;
            let b = (val >> (8 * i)) as u8;
            let upd32 =
                |q: &mut u32, k: u32| *q = (*q & !(255 << (8 * k))) | u32::from(b) << (8 * k);
            let upd16 =
                |q: &mut u16, k: u32| *q = (*q & !(255 << (8 * k))) | u16::from(b) << (8 * k);
            match p {
                0..=3 => upd32(&mut self.argument2, p),
                4..=5 => upd16(&mut self.block, p - 4),
                6..=7 => upd16(&mut self.count, p - 6),
                8..=11 => upd32(&mut self.arg, p - 8),
                12..=13 => upd16(&mut self.mode, p - 12),
                14..=15 => {
                    upd16(&mut self.command, p - 14);
                    if p == 15 {
                        self.pending = Some(now + self.ticks(48))
                    }
                }
                0x28 => self.host = b,
                0x29 => {
                    if self.power & 1 != 0 && b & 1 == 0 {
                        card.reset()
                    }
                    self.power = b & 15
                }
                0x2c..=0x2d => {
                    upd16(&mut self.clock, p - 0x2c);
                    self.clock = (self.clock & !2) | ((self.clock & 1) << 1)
                }
                0x2e => self.tmout = b & 15,
                0x2f => self.reset_lines(b),
                0x30..=0x33 => self.ints &= !(u32::from(b) << (8 * (p - 0x30))),
                0x34..=0x37 => upd32(&mut self.enabled, p - 0x34),
                0x38..=0x3b => upd32(&mut self.signal, p - 0x38),
                0x3e..=0x3f => upd16(&mut self.host2, p - 0x3e),
                0x58..=0x5b => upd32(&mut self.adma, p - 0x58),
                0x52c..=0x52d => upd16(&mut self.vendor, p - 0x52c),
                _ => {}
            }
        }
    }
    fn done(&mut self, card: &mut Emmc) {
        let Some(x) = self.xfer.take() else { return };
        self.busy = false;
        self.move_at = None;
        if self.mode & 2 != 0 {
            self.count = 0;
        }
        match x.stop {
            Stop::SingleOrCounted => card.done(),
            Stop::AutoCmd12 => {
                let _ = card.command(12, 0);
            }
            Stop::Explicit => {} // The card stays in data state until a separate CMD12.
        }
        self.raise(END)
    }
    fn pio(&mut self, card: &mut Emmc, buf: &mut [u8], read: bool) {
        let Some(x) = &mut self.xfer else { return };
        if x.read != read || self.mode & 1 != 0 {
            return;
        }
        let n = buf.len().min(x.len - x.off);
        let ok = if read {
            card.read(&x.data, x.off, &mut buf[..n])
        } else {
            card.write(&x.data, x.off, &buf[..n])
        };
        if !ok {
            self.raise(DATA_TIMEOUT);
            self.xfer = None;
            return;
        }
        x.off += n;
        if x.off == x.len {
            self.done(card)
        } else if x.off % x.block == 0 {
            if self.mode & 2 != 0 {
                self.count = self.count.saturating_sub(1)
            }
            self.raise(if read { AVAIL } else { SPACE })
        }
    }
    fn adma(&mut self, card: &mut Emmc, bus: &mut Dma) -> bool {
        if (self.host >> 3) & 3 != 2 {
            self.adma_error = 1;
            return false;
        }
        let Some(x) = &mut self.xfer else {
            return false;
        };
        let mut address = self.adma;
        // Bound a malformed cyclic descriptor chain; normal 32 MiB requests need <=65535 descriptors.
        for _ in 0..131072 {
            let mut d = [0; 8];
            self.adma = address;
            if !bus.read(address.into(), &mut d) || d[0] & 1 == 0 {
                self.adma_error = 1;
                return false;
            }
            let n = u16::from_le_bytes([d[2], d[3]]) as usize;
            let n = if n == 0 { 65536 } else { n };
            let p = u32::from_le_bytes(d[4..8].try_into().unwrap());
            address = address.wrapping_add(8);
            match (d[0] >> 4) & 3 {
                0 => {}
                2 => {
                    if n > x.len - x.off {
                        self.adma_error = 7;
                        return false;
                    }
                    if !bus.transfer(card, x, u64::from(p), n) {
                        self.adma_error = 3;
                        return false;
                    }
                    x.off += n;
                }
                3 => address = p,
                _ => {
                    self.adma_error = 1;
                    return false;
                }
            }
            if d[0] & 4 != 0 {
                self.ints |= self.enabled & DMA
            }
            if d[0] & 2 != 0 {
                if x.off != x.len {
                    self.adma_error = 7;
                    return false;
                }
                self.adma = address;
                return true;
            }
        }
        self.adma_error = 1;
        false
    }
    fn tick(&mut self, card: &mut Emmc, ddr: Option<&Ram>, now: u64) {
        let mut bus = Dma(ddr);
        if self.move_at.is_some_and(|t| t <= now) {
            self.move_at = None;
            if self.busy {
                self.busy = false;
                self.raise(END)
            } else if self.adma(card, &mut bus) {
                self.count = 0;
                self.done(card)
            } else {
                self.xfer = None;
                self.raise(ADMA)
            }
        }
        if !self.pending.is_some_and(|t| t <= now) {
            return;
        }
        // The data and DAT0 phases begin when the card accepts the command,
        // not when the host scheduler happens to service its deadline.
        let accepted = self.pending.take().unwrap();
        let cmd = (self.command >> 8) as u8 & 63;
        let rt = self.command & 3;
        if self.power & 1 == 0 || self.clock & 4 == 0 {
            self.raise(CMD_TIMEOUT);
            return;
        }
        if self.mode & 12 == 8 && matches!(cmd, 18 | 25) {
            let _ = card.command(23, self.argument2);
        }
        let reply = card.command(cmd, self.arg);
        if reply.is_none() && rt != 0 {
            self.raise(CMD_TIMEOUT);
            return;
        }
        self.resp = [0; 4];
        if let Some(r) = reply {
            if rt == 1 {
                for (i, w) in self.resp.iter_mut().enumerate() {
                    *w = (r.bits >> (8 + 32 * i)) as u32
                }
            } else {
                self.resp[0] = r.bits as u32
            }
            if let Some(data) = r.data {
                let wired_width = if self.host & 32 != 0 {
                    8
                } else if self.host & 2 != 0 {
                    4
                } else {
                    1
                };
                if wired_width != card.width() {
                    self.raise(CMD | (1 << 21));
                    card.done();
                    return;
                }
                let block = usize::from(self.block & 0xfff);
                let blocks = if self.mode & 0x20 == 0 {
                    1
                } else if self.mode & 2 != 0 {
                    usize::from(self.count)
                } else {
                    card.count.unwrap_or(1) as usize
                };
                if self.command & 0x20 == 0 || block == 0 || blocks == 0 {
                    self.raise(DATA_TIMEOUT | CMD);
                    return;
                }
                let read = self.mode & 16 != 0;
                self.xfer = Some(Transfer {
                    data,
                    off: 0,
                    len: block * blocks,
                    block,
                    read,
                    stop: if !matches!(cmd, 18 | 25) || card.count == Some(blocks as u32) {
                        Stop::SingleOrCounted
                    } else if self.mode & 12 == 4 {
                        Stop::AutoCmd12
                    } else {
                        Stop::Explicit
                    },
                });
                if self.mode & 1 != 0 {
                    self.move_at = Some(
                        accepted
                            + self
                                .ticks((block * blocks * 8 / usize::from(wired_width)) as u64 + 8),
                    );
                } else {
                    self.raise(if read { AVAIL } else { SPACE })
                }
            } else if rt == 3 {
                self.busy = true;
                self.move_at = Some(accepted + self.ticks(8))
            }
        }
        self.raise(CMD)
    }
}

pub(super) struct Slot {
    _lane: Lane,
    chip: Arc<Mutex<DwMshc>>,
    card: Arc<Mutex<Emmc>>,
    events: Arc<Events>,
    since: Instant,
    fabric: Arc<Fabric>,
}
impl Slot {
    pub fn new(
        card: Arc<Mutex<Emmc>>,
        mem: Arc<Ram>,
        ready: Arc<AtomicBool>,
        fabric: Arc<Fabric>,
    ) -> Self {
        let chip = Arc::new(Mutex::new(DwMshc::new()));
        let regs = chip.clone();
        let media = card.clone();
        let events = Arc::new(Events::default());
        let since = Instant::now();
        let wires = fabric.clone();
        let lane = Lane::new(Class::Device, &events, move || {
            let mut h = regs.lock().unwrap();
            let now = (since.elapsed().as_nanos() / 100) as u64;
            let prev = h.irq();
            while h.deadline().is_some_and(|t| t <= now) {
                h.tick(
                    &mut media.lock().unwrap(),
                    ready.load(Ordering::Acquire).then_some(&mem),
                    now,
                );
            }
            if h.irq() != prev {
                wires.wire(2, h.irq());
            }
            h.deadline().map_or(Next::Idle, |t| {
                Next::At(since + Duration::from_nanos(t.saturating_mul(100)))
            })
        });
        Self {
            _lane: lane,
            chip,
            card,
            events,
            since,
            fabric,
        }
    }
    pub fn read(&self, o: u32, n: usize) -> u64 {
        let mut h = self.chip.lock().unwrap();
        let prev = h.irq();
        let before = h.deadline();
        let v = h.read(&mut self.card.lock().unwrap(), o, n);
        if prev != h.irq() {
            self.fabric.wire(2, h.irq());
        }
        let changed = before != h.deadline();
        drop(h);
        if changed {
            self.events.notify()
        }
        v
    }
    pub fn write(&self, o: u32, n: usize, v: u64) {
        let mut h = self.chip.lock().unwrap();
        let prev = h.irq();
        let before = h.deadline();
        h.write(
            &mut self.card.lock().unwrap(),
            o,
            n,
            v,
            (self.since.elapsed().as_nanos() / 100) as u64,
        );
        if prev != h.irq() {
            self.fabric.wire(2, h.irq());
        }
        let changed = before != h.deadline();
        drop(h);
        if changed {
            self.events.notify();
        }
    }
}
