mod cpu;
mod decode;
mod float;
#[cfg(target_arch = "x86_64")]
mod native;
mod system;
pub(super) use cpu::{Blocks, Hart};

#[derive(Clone, Copy)]
enum Exit {
    Fault(u64, u64),
    BoardEvent,
}
use Exit::Fault;
type Res<T> = Result<T, Exit>;

pub(super) enum StoreEffect {
    Complete,
    EndSlice,
}

// The hart is specialized for its physical bus by the Rust compiler. The ISA
// is a property of the chip, not a user setting or a per-instruction switch.
#[derive(Copy, Clone)]
pub(super) enum CsrOp {
    Read,
    Write(u64),
    Set(u64),
    Clear(u64),
}
impl CsrOp {
    pub fn value(self, old: u64) -> Option<u64> {
        match self {
            Self::Read => None,
            Self::Write(v) => Some(v),
            Self::Set(v) => Some(old | v),
            Self::Clear(v) => Some(old & !v),
        }
    }
}
pub(super) trait Bus {
    fn fetch16(&mut self, pa: u64) -> Option<u16>;
    fn ram(&self, pa: u64) -> bool;
    fn load(&mut self, pa: u64, width: u8) -> Option<u64>;
    fn store(&mut self, pa: u64, width: u8, x: u64) -> Option<StoreEffect>;
    fn time(&self) -> u64;
    fn imsic(&mut self, supervisor: bool, top: bool, select: u64, value: CsrOp) -> Option<u64>;
    fn external_interrupts(&self) -> u64;
    fn interrupt_lines(&self) -> u64;
    fn sample_interrupts(&self) -> u64;
    #[cfg(target_arch = "x86_64")]
    fn monitor(&self) -> Option<&crate::hardware::reservation::Monitor>;
    fn exclusive_hart(&self) -> bool;
    fn atomic_ram(&mut self, p: u64, n: u8, op: u32, val: u64, reserved: bool) -> Option<u64>;
    #[cfg(target_arch = "x86_64")]
    fn code_page(&self, _physical: u64, _out: &mut [u8; 4096]) -> bool {
        false
    }
    #[cfg(target_arch = "x86_64")]
    fn native_ram(&mut self) -> Option<(u64, u64, u64)> {
        None
    }
}
#[derive(Clone, Copy)]
pub(super) struct Isa(pub u64);
impl Isa {
    pub const A: u64 = 1;
    pub const C: u64 = 1 << 2;
    pub const D: u64 = 1 << 3;
    pub const F: u64 = 1 << 5;
    pub const M: u64 = 1 << 12;
    fn misa(self) -> u64 {
        (2 << 62) | (1 << 20) | (1 << 18) | (1 << 8) | self.0
    }
    fn has(self, ext: u64) -> bool {
        self.0 & ext == ext
    }
    fn permits(self, i: decode::Ins) -> bool {
        if i.len == 2 && !self.has(Self::C) {
            return false;
        }
        let ext = match i.op {
            0x2f => Self::A,
            0x33 | 0x3b if i.word >> 25 == 1 => Self::M,
            7 | 0x27 => {
                if i.f == 3 {
                    Self::F | Self::D
                } else {
                    Self::F
                }
            }
            0x43 | 0x47 | 0x4b | 0x4f | 0x53 => {
                if (i.word >> 25) & 3 == 1 || i.word >> 27 == 8 && i.b == 1 {
                    Self::F | Self::D
                } else {
                    Self::F
                }
            }
            _ => 0,
        };
        self.has(ext)
    }
}
