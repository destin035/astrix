use super::*;
impl Uart {
    pub(super) fn capacity(&self) -> usize {
        if self.fifo & 1 != 0 { 16 } else { 1 }
    }
    pub(super) fn rearm_rx(&mut self) {
        self.timeout_at = if self.fifo & 1 == 0 || self.rx.is_empty() {
            None
        } else {
            let divisor = u16::from_le_bytes([self.dll, self.dlm]).max(1) as u64;
            let bits = 1
                + 5
                + (self.lcr & 3) as u64
                + if self.lcr & 4 == 0 { 1 } else { 2 }
                + u64::from(self.lcr & 8 != 0);
            Some(
                Instant::now()
                    + Duration::from_nanos((bits * 4 * 1_000_000_000 * divisor).div_ceil(115200)),
            )
        }
    }
    fn modem(&self) -> u8 {
        if self.mcr & 16 == 0 {
            0xb0
        } else {
            ((self.mcr & 2) << 3) | ((self.mcr & 1) << 5) | ((self.mcr & 12) << 4)
        }
    }

    pub(super) fn iir(&self) -> u8 {
        (if self.fifo & 1 != 0 { 0xc0 } else { 0 })
            | if self.overrun && self.ier & 4 != 0 {
                6
            } else if self.ier & 1 != 0 && self.rx.len() >= [1, 4, 8, 14][(self.fifo >> 6) as usize]
            {
                4
            } else if self.ier & 1 != 0 && self.timeout_at.is_some_and(|t| Instant::now() >= t) {
                12
            } else if self.thre && self.ier & 2 != 0 {
                2
            } else if self.ier & 8 != 0 && self.modem_delta != 0 {
                0
            } else {
                1
            }
    }
    fn read(&mut self, n: u64) -> u8 {
        match n {
            0 if self.lcr & 128 != 0 => self.dll,
            1 if self.lcr & 128 != 0 => self.dlm,
            0 => {
                let x = self.rx.pop_front().unwrap_or(0);
                self.rearm_rx();
                x
            }
            1 => self.ier,
            2 => {
                let v = self.iir();
                if v & 15 == 2 {
                    self.thre = false
                }
                v
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let v = 0x60 | u8::from(!self.rx.is_empty()) | (u8::from(self.overrun) << 1);
                self.overrun = false;
                v
            }
            6 => self.modem() | std::mem::take(&mut self.modem_delta),
            7 => self.scr,
            _ => 0,
        }
    }
    fn write(&mut self, n: u64, v: u8) {
        match n {
            0 if self.lcr & 128 != 0 => self.dll = v,
            1 if self.lcr & 128 != 0 => self.dlm = v,
            0 => {
                if self.mcr & 16 != 0 {
                    if self.rx.len() < self.capacity() {
                        self.rx.push_back(v);
                        self.rearm_rx()
                    } else {
                        self.overrun = true
                    }
                } else {
                    self.tx.push(v)
                }
                self.thre = true;
            }
            1 => {
                if self.ier & 2 == 0 && v & 2 != 0 {
                    self.thre = true
                }
                self.ier = v & 15
            }
            2 => {
                let toggle = (self.fifo ^ v) & 1 != 0;
                self.fifo = if v & 1 == 0 { 0 } else { v & 0xc1 };
                if v & 2 != 0 || toggle {
                    self.rx.clear();
                    self.rearm_rx()
                }
            }
            3 => self.lcr = v,
            4 => {
                let before = self.modem();
                self.mcr = v & 31;
                let after = self.modem();
                self.modem_delta |= ((before ^ after) >> 4) & 0xb;
                self.modem_delta |= (before & !after & 64) >> 4;
            }
            7 => self.scr = v,
            _ => {}
        }
    }
}
impl Plic {
    fn best(&self, c: usize, threshold: u32) -> u32 {
        let bits = self.enabled[c] & self.pending & !self.claimed;
        let mut best = 0;
        for i in 1..=2 {
            if bits & (1 << i) != 0
                && self.priority[i] > threshold
                && self.priority[i] > self.priority[best]
            {
                best = i;
            }
        }
        best as u32
    }
    pub(super) fn irq(&self, c: usize) -> bool {
        self.best(c, self.threshold[c]) != 0
    }
    fn read(&mut self, o: u64) -> u32 {
        match o {
            4 | 8 => self.priority[(o / 4) as usize],
            0x1000 => self.pending,
            0x2000 => self.enabled[0],
            0x2080 => self.enabled[1],
            0x200000 => self.threshold[0],
            0x201000 => self.threshold[1],
            0x200004 | 0x201004 => {
                let id = self.best(((o - 0x200004) >> 12) as usize, 0);
                if id != 0 {
                    self.pending &= !(1 << id);
                    self.claimed |= 1 << id;
                }
                id
            }
            _ => 0,
        }
    }
    fn write(&mut self, o: u64, v: u32) {
        match o {
            4 | 8 => self.priority[(o / 4) as usize] = v & 7,
            0x2000 => self.enabled[0] = v & 6,
            0x2080 => self.enabled[1] = v & 6,
            0x200000 => self.threshold[0] = v & 7,
            0x201000 => self.threshold[1] = v & 7,
            0x200004 | 0x201004 => {
                let c = ((o - 0x200004) >> 12) as usize;
                if (1..=2).contains(&v) && self.enabled[c] & (1 << v) != 0 {
                    self.claimed &= !(1 << v);
                }
            }
            _ => (),
        }
    }
}
#[inline]
pub(super) fn peek(bytes: &[u8], i: usize, n: u8) -> Option<u64> {
    Some(match n {
        1 => *bytes.get(i)? as u64,
        2 => u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?) as u64,
        4 => u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?) as u64,
        8 => u64::from_le_bytes(bytes.get(i..i + 8)?.try_into().ok()?),
        _ => return None,
    })
}
impl Board {
    #[inline]
    pub(super) fn load(&mut self, a: u64, n: u8) -> Option<u64> {
        if a.wrapping_sub(0x10020000) < 0x1000 && matches!(n, 1 | 2 | 4) {
            return Some(
                self.sdhci
                    .read(&mut self.mmc, (a - 0x10020000) as u32, n as usize),
            );
        }
        let i = a.wrapping_sub(RAM);
        if self.ddr_ready && i < RAM_SIZE as u64 {
            return peek(&self.mem, i as usize, n);
        }
        let rom = a.wrapping_sub(ROM);
        if rom < ROM_SIZE as u64 {
            return peek(&self.boot.rom, rom as usize, n);
        }
        let sram = a.wrapping_sub(SRAM as u64);
        if sram < SRAM_SIZE as u64 {
            return peek(&self.sram, sram as usize, n);
        }
        let flash = a.wrapping_sub(XIP as u64);
        if self.spi.enabled && flash < NOR_SIZE as u64 {
            return self.boot.flash_read(flash as usize, n);
        }
        if a.wrapping_sub(BOOT_SPI as u64) < 16 && n == 4 {
            return self
                .spi
                .read(a - BOOT_SPI as u64, &self.boot)
                .map(u64::from);
        }
        if (a == DDR_CTRL as u64 || a == DDR_CTRL as u64 + 4) && n == 4 {
            return Some(self.ddr_ready as u64);
        }
        Some(match a {
            SYSCON_COMMAND if n == 4 => 0, // write strobes, no persistent register bits
            0x10000000..=0x10000007 if n == 1 => u64::from(self.uart.read(a - 0x10000000)),
            0xc000000..=0xfffffff if n == 4 => u64::from(self.plic.read(a - 0xc000000)),
            0x2000000 if n == 4 => u64::from(self.msip),
            0x2004000 | 0x2004004 | 0x200bff8 | 0x200bffc if n == 4 || (n == 8 && a & 7 == 0) => {
                let v = if a & 0xffff < 0xbff8 {
                    self.mtimecmp
                } else {
                    self.time()
                };
                if n == 8 {
                    v
                } else {
                    (v >> ((a & 4) * 8)) & 0xffff_ffff
                }
            }
            _ => return None,
        })
    }
    #[inline]
    pub(super) fn store(&mut self, a: u64, n: u8, v: u64) -> Option<StoreEffect> {
        if a.wrapping_sub(0x10020000) < 0x1000 && matches!(n, 1 | 2 | 4) {
            let now = self.time();
            self.sdhci
                .write(&mut self.mmc, (a - 0x10020000) as u32, n as usize, v, now);
            return Some(StoreEffect::Complete);
        }
        let i = a.wrapping_sub(RAM);
        if self.ddr_ready && i < RAM_SIZE as u64 {
            let i = i as usize;
            let b = v.to_le_bytes();
            self.mem
                .get_mut(i..i + n as usize)?
                .copy_from_slice(&b[..n as usize]);
            return Some(StoreEffect::Complete);
        }
        let sram = a.wrapping_sub(SRAM as u64);
        if sram < SRAM_SIZE as u64 {
            self.sram
                .get_mut(sram as usize..sram as usize + n as usize)?
                .copy_from_slice(&v.to_le_bytes()[..n as usize]);
            return Some(StoreEffect::Complete);
        }
        if a.wrapping_sub(BOOT_SPI as u64) < 16 && n == 4 {
            return self
                .spi
                .write(a - BOOT_SPI as u64, v as u32)
                .map(|()| StoreEffect::Complete);
        }
        if a == DDR_CTRL as u64 && n == 4 {
            self.ddr_ready |= v & 1 != 0;
            return Some(StoreEffect::Complete);
        }
        match a {
            SYSCON_COMMAND if n == 4 => {
                self.power_request = match v as u32 {
                    1 => Some(PowerRequest::Reboot),
                    2 => Some(PowerRequest::PowerOff),
                    _ => return Some(StoreEffect::Complete),
                };
                return Some(StoreEffect::EndSlice);
            }
            0x10000000..=0x10000007 if n == 1 => self.uart.write(a - 0x10000000, v as u8),
            0xc000000..=0xfffffff if n == 4 => self.plic.write(a - 0xc000000, v as u32),
            0x2000000 if n == 4 => self.msip = v & 1 != 0,
            0x2004000 | 0x2004004 | 0x200bff8 | 0x200bffc if n == 4 || (n == 8 && a & 7 == 0) => {
                let timer = a & 0xffff >= 0xbff8;
                let old = if timer { self.time() } else { self.mtimecmp };
                let shift = (a & 4) * 8;
                let v = if n == 8 {
                    v
                } else {
                    (old & !(0xffff_ffffu64 << shift)) | ((v & 0xffff_ffff) << shift)
                };
                if timer {
                    self.time_offset = self.time_offset.wrapping_add(v.wrapping_sub(self.time()))
                } else {
                    self.mtimecmp = v
                }
            }
            _ => return None,
        }
        Some(StoreEffect::Complete)
    }
}
