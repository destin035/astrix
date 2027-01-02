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
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::riscv::{Blocks, Bus, Hart, Isa, StoreEffect};
use super::{
    Serial,
    execution::{Class, Events, Lane, Next},
};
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
    mem: Arc<Ram>,
    boot: Arc<BootImage>,
    sram: Box<[u8]>,
    spi: BootSpi,
    slot: sdhci::Slot,
    ddr_signal: Arc<AtomicBool>,
    shared: bool,
    uart_line: bool,
    ddr_ready: bool,
    uart: Uart,
    drained_input: u64,
    aia: Arc<aia::Fabric>,
    pcie: pcie::Pcie,
    started: Instant,
    time_offset: u64,
    mtimecmp: u64,
    msip: bool,
}
impl Board {
    fn new(
        mem: Arc<Ram>,
        boot: Arc<BootImage>,
        card: Arc<Mutex<emmc::Emmc>>,
        disk: nvme::Disk,
        ports: Ports,
        events: Arc<Events>,
    ) -> Self {
        let aia = aia::Fabric::new(events);
        let ready = Arc::new(AtomicBool::new(false));
        let slot = sdhci::Slot::new(card, mem.clone(), ready.clone(), aia.clone());
        let pcie = pcie::Pcie::new(disk, ports, mem.clone(), ready.clone(), aia.clone());
        Self {
            mem,
            boot,
            slot,
            pcie,
            aia,
            ddr_signal: ready,
            shared: false,
            uart_line: false,
            power_request: None,
            sram: vec![0; SRAM_SIZE].into_boxed_slice(),
            spi: BootSpi::default(),
            ddr_ready: false,
            uart: Uart::default(),
            drained_input: 0,
            started: Instant::now(),
            time_offset: 0,
            mtimecmp: u64::MAX,
            msip: false,
        }
    }
    fn time(&self) -> u64 {
        ((self.started.elapsed().as_nanos() / 100) as u64).wrapping_add(self.time_offset)
    }
    fn sample(&mut self, serial: &Serial, h: &mut Hart, now: Option<Instant>) {
        let cap = self.uart.capacity();
        let was = self.uart.rx.len();
        serial.exchange(
            &mut self.uart.tx,
            &mut self.uart.rx,
            cap,
            &mut self.drained_input,
        );
        if was != self.uart.rx.len() {
            self.uart.rearm_rx();
        }
        let line = self.uart.iir() & 1 == 0;
        if self.uart_line != line {
            self.uart_line = line;
            self.aia.wire(1, line);
        }
        h.devices = self.irq_lines_at(now);
    }
    fn irq_lines_at(&self, now: Option<Instant>) -> u64 {
        (u64::from(self.msip) << 3)
            | (u64::from(now.is_some_and(|now| {
                ((now.duration_since(self.started).as_nanos() / 100) as u64)
                    .wrapping_add(self.time_offset)
                    >= self.mtimecmp
            })) << 7)
            | self.aia.pins()
    }
}
// Each hart owns its execution state, not a host thread. A bounded quantum
// returns it to the runnable queue, or WFI parks it until the next real event.
struct Machine {
    board: Board,
    cpu: Hart,
    blocks: Blocks,
}
impl Machine {
    fn new(board: Board) -> Self {
        Self {
            board,
            cpu: Hart::new(ROM, Isa(Isa::M | Isa::A | Isa::F | Isa::D | Isa::C)),
            blocks: Blocks::new(),
        }
    }
    fn step(&mut self, serial: &Serial) -> Next {
        let board = &mut self.board;
        let cpu = &mut self.cpu;
        let until = Instant::now() + Duration::from_micros(700);
        let mut slices = 0u8;
        loop {
            // Sample interrupts at every guest slice boundary as before; use
            // the same host clock for both the timer and the scheduling budget.
            // With no programmed guest timer, amortize host clock reads.
            let boundary = slices & 7 == 0;
            let now = (boundary || board.mtimecmp != u64::MAX).then(Instant::now);
            if boundary && now.is_some_and(|t| t >= until) {
                return Next::Ready;
            }
            slices = slices.wrapping_add(1);
            board.sample(serial, cpu, now);
            if cpu.service_interrupt() {
                cpu.wait = false
            }
            if cpu.wait {
                if cpu.pending() & cpu.csrs[0x304] != 0 {
                    cpu.wait = false
                } else {
                    let irq =
                        (cpu.csrs[0x304] & 128 != 0 && board.mtimecmp != u64::MAX).then(|| {
                            Instant::now()
                                + Duration::from_nanos(
                                    board
                                        .mtimecmp
                                        .saturating_sub(board.time())
                                        .saturating_mul(100),
                                )
                        });
                    let uart = board
                        .uart
                        .timeout_at
                        .filter(|_| !board.uart_line && board.uart.ier & 1 != 0);
                    return irq
                        .into_iter()
                        .chain(uart)
                        .min()
                        .map_or(Next::Idle, Next::At);
                }
            }
            cpu.slice(board, &mut self.blocks);
            if board.power_request.is_some() || serial.closed() {
                return Next::Ready;
            }
        }
    }
}
pub(super) fn start(
    image: Arc<BootImage>,
    serial: Arc<Serial>,
    ports: Ports,
    events: Arc<Events>,
) -> std::io::Result<Lane> {
    let disk = nvme::Disk::new()?;
    let card = Arc::new(Mutex::new(emmc::Emmc::new(image.emmc.clone())));
    let build = {
        let image = image.clone();
        let ports = ports.clone();
        let events = events.clone();
        let card = card.clone();
        move || {
            Ram::new().map(|m| {
                Machine::new(Board::new(
                    Arc::new(m),
                    image.clone(),
                    card.clone(),
                    disk.clone(),
                    ports.clone(),
                    events.clone(),
                ))
            })
        }
    };
    let mut machine = Some(build()?);
    Ok(Lane::new(Class::Hart, &events, move || {
        if serial.closed() {
            return Next::Idle;
        }
        let Some(m) = machine.as_mut() else {
            return Next::Idle;
        };
        let n = m.step(&serial);
        let Some(power) = m.board.power_request.take() else {
            return n;
        };
        serial.exchange(
            &mut m.board.uart.tx,
            &mut m.board.uart.rx,
            0,
            &mut m.board.drained_input,
        );
        drop(machine.take());
        for p in &ports {
            p.powered(false)
        }
        card.lock().unwrap().reset();
        if let PowerRequest::Reboot = power {
            for p in &ports {
                p.powered(true)
            }
            match build() {
                Ok(m) => machine = Some(m),
                Err(_) => {
                    serial.close();
                    return Next::Idle;
                }
            }
            Next::Ready
        } else {
            Next::Idle
        }
    }))
}

impl Bus for Board {
    fn imsic(
        &mut self,
        supervisor: bool,
        top: bool,
        select: u64,
        value: super::riscv::CsrOp,
    ) -> Option<u64> {
        self.aia.csr(supervisor, top, select, value)
    }
    fn external_interrupts(&self) -> u64 {
        self.aia.pins()
    }
    fn interrupt_lines(&self) -> u64 {
        self.irq_lines_at((self.mtimecmp != u64::MAX).then(Instant::now))
    }
    fn exclusive_hart(&self) -> bool {
        !self.shared
    }
    #[cfg(target_arch = "x86_64")]
    fn monitor(&self) -> Option<&crate::hardware::reservation::Monitor> {
        self.shared.then_some(&self.mem.monitor)
    }
    fn atomic_ram(&mut self, p: u64, n: u8, op: u32, val: u64, r: bool) -> Option<u64> {
        (self.ddr_ready && p.wrapping_sub(RAM) < RAM_SIZE as u64)
            .then(|| self.mem.atomic(p, n, op, val, r))
    }
    #[cfg(target_arch = "x86_64")]
    fn code_page(&self, p: u64, out: &mut [u8; 4096]) -> bool {
        let Some(i) = p.checked_sub(RAM) else {
            return false;
        };
        if !self.ddr_ready || i > RAM_SIZE as u64 - 4096 {
            return false;
        }
        self.mem.snapshot(i as usize, out);
        true
    }
    #[cfg(target_arch = "x86_64")]
    fn native_ram(&mut self) -> Option<(u64, u64, u64)> {
        self.ddr_ready
            .then_some((self.mem.base(), RAM, RAM_SIZE as u64))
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
