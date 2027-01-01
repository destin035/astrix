mod aia;
mod boot;
mod bus;
mod dma;
mod emmc;
use super::igb;
mod layout;
mod nvme;
use super::ethernet::Jack;
type Ports = [Arc<Jack>; 2];
mod pcie;
mod ram;
mod sdhci;
pub(crate) use boot::BootImage;
use boot::BootSpi;
use layout::{BOOT_SPI, DDR_CTRL, NOR_SIZE, ROM_SIZE, SRAM, SRAM_SIZE, XIP};
use ram::Ram;
use std::sync::Arc;

use super::Serial;
use super::riscv::{Blocks, Bus, Hart, Isa, StoreEffect};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const RAM_SIZE: usize = 512 << 20;
const RAM: u64 = layout::DDR as u64;
const ROM: u64 = layout::ROM as u64;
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
const SYSCON_COMMAND: u64 = 0x10003000;
enum PowerRequest {
    Reboot,
    PowerOff,
}
struct Board {
    power_request: Option<PowerRequest>,
    mem: Ram,
    boot: Arc<BootImage>,
    sram: Box<[u8]>,
    spi: BootSpi,
    mmc: emmc::Emmc,
    sdhci: sdhci::DwMshc,
    ddr_ready: bool,
    uart: Uart,
    drained_input: u64,
    aia: aia::Aia,
    pcie: pcie::Pcie,
    started: Instant,
    time_offset: u64,
    mtimecmp: u64,
    msip: bool,
}
impl Board {
    fn new(
        mem: Ram,
        boot: Arc<BootImage>,
        mmc: emmc::Emmc,
        disk: nvme::Disk,
        ports: Ports,
    ) -> Self {
        Self {
            power_request: None,
            mem,
            mmc,
            sdhci: sdhci::DwMshc::new(),
            boot,
            sram: vec![0; SRAM_SIZE].into_boxed_slice(),
            spi: BootSpi::default(),
            ddr_ready: false,
            uart: Uart::default(),
            drained_input: 0,
            aia: aia::Aia::default(),
            pcie: pcie::Pcie::new(disk, ports),
            started: Instant::now(),
            time_offset: 0,
            mtimecmp: u64::MAX,
            msip: false,
        }
    }

    fn time(&self) -> u64 {
        ((self.started.elapsed().as_nanos() / 100) as u64).wrapping_add(self.time_offset)
    }
    fn sample(&mut self, serial: &Serial, h: &mut Hart) -> u64 {
        let cap = self.uart.capacity();
        let was = self.uart.rx.len();
        let sequence = serial.exchange(
            &mut self.uart.tx,
            &mut self.uart.rx,
            cap,
            &mut self.drained_input,
        );
        if was != self.uart.rx.len() {
            self.uart.rearm_rx();
        }
        if let Some(deadline) = self.sdhci.deadline() {
            let now = self.time();
            if now >= deadline {
                let ddr = if self.ddr_ready {
                    &mut self.mem[..]
                } else {
                    &mut []
                };
                self.sdhci
                    .tick(&mut self.mmc, ddr, now, |a, n| h.external_store(a, n));
            }
        }
        self.pcie.tick(&mut dma::Dma {
            ram: if self.ddr_ready {
                &mut self.mem[..]
            } else {
                &mut []
            },
            aia: &mut self.aia,
            snoop: |a, n| h.external_store(a, n),
        });
        let levels = (u32::from(self.pcie.intx()) << 3)
            | u32::from(self.uart.iir() & 1 == 0) << 1
            | u32::from(self.sdhci.irq()) << 2;
        self.aia.lines(levels);
        h.devices = (u64::from(self.msip) << 3)
            | (u64::from(self.time() >= self.mtimecmp) << 7)
            | self.aia.pins();
        sequence
    }
}
pub(super) fn start(
    image: Arc<BootImage>,
    serial: std::sync::Arc<Serial>,
    ports: Ports,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let mem = Ram::new()?;
    let disk = nvme::Disk::new()?;
    std::thread::Builder::new()
        .name("bison-hart".into())
        .spawn(move || {
            run(mem, image, &serial, disk, ports);
            serial.close()
        })
}
fn run(mem: Ram, boot: Arc<BootImage>, serial: &Serial, disk: nvme::Disk, ports: Ports) {
    // Timer interrupts use real time. Linux's default per-thread timer slack
    // coalesces short waits by tens of microseconds. Tighten only this hart's
    // timer slack without busy-spinning or changing the virtual clock.
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    unsafe {
        prctl(29, 1usize, 0usize, 0usize, 0usize);
    }

    let mmc = emmc::Emmc::new(boot.emmc.clone());
    let mut board = Board::new(mem, boot, mmc, disk, ports.clone());
    loop {
        let Some(request) = execute(&mut board, serial) else {
            return;
        };
        // Publish already transmitted bytes without moving more host input into
        // the old UART. The external console endpoint survives reset.
        serial.exchange(
            &mut board.uart.tx,
            &mut board.uart.rx,
            0,
            &mut board.drained_input,
        );
        let Board {
            mut mem,
            boot,
            mut mmc,
            pcie,
            ..
        } = board;
        for p in &ports {
            p.powered(false)
        }
        mmc.reset();
        match request {
            PowerRequest::Reboot => {
                mem.clear();
                for p in &ports {
                    p.powered(true)
                }
                board = Board::new(mem, boot, mmc, pcie.nvme.disk, ports.clone());
            }
            PowerRequest::PowerOff => {
                drop(mem);
                // Keep the card (including its private writes) attached until
                // deletion. No hart or device clocks run while power is off.
                serial.wait_closed();
                return;
            }
        }
    }
}
fn execute(board: &mut Board, serial: &Serial) -> Option<PowerRequest> {
    let mut cpu = Hart::new(ROM, Isa(Isa::M | Isa::A | Isa::F | Isa::D | Isa::C));
    let mut blocks = Blocks::new();
    loop {
        if serial.closed() {
            return None;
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
                if let Some(t) = board.sdhci.deadline() {
                    until = until.min(Duration::from_nanos(
                        t.saturating_sub(board.time()).saturating_mul(100).max(1),
                    ));
                }
                serial.idle(sequence, until);
                continue;
            }
        }
        cpu.slice(board, &mut blocks);
        if let Some(request) = board.power_request.take() {
            return Some(request);
        }
    }
}

impl Bus for Board {
    fn imsic(
        &mut self,
        supervisor: bool,
        top: bool,
        select: u64,
        value: Option<u64>,
    ) -> Option<u64> {
        self.aia.csr(supervisor, top, select, value)
    }
    fn external_interrupts(&self) -> u64 {
        self.aia.pins()
    }
    #[cfg(target_arch = "x86_64")]
    fn code_page(&self, physical: u64) -> Option<&[u8; 4096]> {
        if !self.ddr_ready {
            return None;
        }
        let off = physical.checked_sub(RAM)? as usize;
        self.mem.get(off..off.checked_add(4096)?)?.try_into().ok()
    }
    #[cfg(target_arch = "x86_64")]
    fn native_ram(&mut self) -> Option<(u64, u64, u64)> {
        self.ddr_ready
            .then_some((self.mem.as_mut_ptr() as u64, RAM, RAM_SIZE as u64))
    }

    #[inline]
    fn fetch16(&mut self, p: u64) -> Option<u16> {
        if self.ram(p)
            || p.wrapping_sub(ROM) < ROM_SIZE as u64
            || p.wrapping_sub(XIP as u64) < NOR_SIZE as u64
        {
            self.load(p, 2).map(|x| x as u16)
        } else {
            None
        }
    }
    #[inline]
    fn ram(&self, p: u64) -> bool {
        (self.ddr_ready && p.wrapping_sub(RAM) < RAM_SIZE as u64)
            || p.wrapping_sub(SRAM as u64) < SRAM_SIZE as u64
    }
    #[inline]
    fn load(&mut self, p: u64, n: u8) -> Option<u64> {
        Board::load(self, p, n)
    }
    #[inline]
    fn store(&mut self, p: u64, n: u8, v: u64) -> Option<StoreEffect> {
        Board::store(self, p, n, v)
    }
    #[inline]
    fn time(&self) -> u64 {
        Board::time(self)
    }
}
