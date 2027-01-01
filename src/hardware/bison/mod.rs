mod bus;
mod ram;
use ram::Ram;
pub(crate) use ram::RamImage;

use super::Serial;
use super::riscv::{Blocks, Bus, Hart, Isa};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const RAM_SIZE: usize = 512 << 20;
const RAM: u64 = 0x8000_0000;
const ROM: u64 = 0x1000;
const FDT: u64 = 0x2000;
const DTB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bison.dtb"));
// csrr a0,mhartid; lui a1,2; auipc t0,0; ld t0,16(t0); jr t0; padding; .dword RAM
const RESET: [u32; 8] = [
    0xf1402573, 0x000025b7, 0x00000297, 0x0102b283, 0x00028067, 0, RAM as u32, 0,
];
#[derive(Default)]
struct Uart {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    fifo: u8,
    thre: bool,
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    overrun: bool,
    timeout_at: Option<Instant>,
    modem_delta: u8,
}
#[derive(Default)]
struct Plic {
    priority: u32,
    enabled: [u32; 2],
    threshold: [u32; 2],
    pending: bool,
    claimed: bool,
}
struct Board {
    mem: Ram,
    uart: Uart,
    plic: Plic,
    started: Instant,
    time_offset: u64,
    mtimecmp: u64,
    msip: bool,
}
impl Board {
    fn time(&self) -> u64 {
        ((self.started.elapsed().as_nanos() / 100) as u64).wrapping_add(self.time_offset)
    }
    fn sample(&mut self, serial: &Serial, h: &mut Hart) -> u64 {
        let cap = self.uart.capacity();
        let was = self.uart.rx.len();
        let sequence = serial.exchange(&mut self.uart.tx, &mut self.uart.rx, cap);
        if was != self.uart.rx.len() {
            self.uart.rearm_rx();
        }
        if self.uart.iir() & 1 == 0 && !self.plic.claimed {
            self.plic.pending = true;
        }
        h.devices = (u64::from(self.msip) << 3)
            | (u64::from(self.time() >= self.mtimecmp) << 7)
            | (u64::from(self.plic.irq(0)) << 11)
            | (u64::from(self.plic.irq(1)) << 9);
        sequence
    }
}
pub(super) fn start(
    image: &RamImage,
    serial: std::sync::Arc<Serial>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let mem = image.map()?;
    std::thread::Builder::new()
        .name("bison-hart".into())
        .spawn(move || {
            run(mem, &serial);
            serial.close()
        })
}
fn run(mem: Ram, serial: &Serial) {
    // Timer interrupts use real time. Linux's default per-thread timer slack
    // coalesces short waits by tens of microseconds. Tighten only this hart's
    // timer slack without busy-spinning or changing the virtual clock.
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    unsafe {
        prctl(29, 1usize, 0usize, 0usize, 0usize);
    }

    let mut board = Board {
        mem,
        uart: Uart::default(),
        plic: Plic::default(),
        started: Instant::now(),
        time_offset: 0,
        mtimecmp: u64::MAX,
        msip: false,
    };

    let mut cpu = Hart::new(ROM, Isa(Isa::M | Isa::A | Isa::F | Isa::D | Isa::C));
    let mut blocks = Blocks::new();
    loop {
        if serial.closed() {
            break;
        }
        let sequence = board.sample(serial, &mut cpu);
        if cpu.service_interrupt() {
            cpu.wait = false;
        }
        if cpu.wait {
            if cpu.pending() & cpu.csrs[0x304] != 0 {
                cpu.wait = false;
            } else {
                let ns = if cpu.csrs[0x304] & 128 != 0 {
                    board
                        .mtimecmp
                        .saturating_sub(board.time())
                        .saturating_mul(100)
                } else {
                    u64::MAX
                };
                let mut until = Duration::from_nanos(ns.clamp(1, 60_000_000_000));
                if let Some(t) = board
                    .uart
                    .timeout_at
                    .and_then(|t| t.checked_duration_since(Instant::now()))
                {
                    until = until.min(t)
                }
                serial.idle(sequence, until);
                continue;
            }
        }
        cpu.slice(&mut board, &mut blocks);
    }
}

impl Bus for Board {
    #[cfg(target_arch = "x86_64")]
    fn native_ram(&mut self) -> Option<(u64, u64, u64)> {
        Some((self.mem.as_mut_ptr() as u64, RAM, RAM_SIZE as u64))
    }

    #[inline]
    fn fetch16(&mut self, p: u64) -> Option<u16> {
        if self.ram(p) || (ROM..ROM + 32).contains(&p) {
            self.load(p, 2).map(|x| x as u16)
        } else {
            None
        }
    }
    #[inline]
    fn ram(&self, p: u64) -> bool {
        p.wrapping_sub(RAM) < RAM_SIZE as u64
    }
    #[inline]
    fn load(&mut self, p: u64, n: u8) -> Option<u64> {
        Board::load(self, p, n)
    }
    #[inline]
    fn store(&mut self, p: u64, n: u8, v: u64) -> Option<()> {
        Board::store(self, p, n, v)
    }
    #[inline]
    fn time(&self) -> u64 {
        Board::time(self)
    }
}
