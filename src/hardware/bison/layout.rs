// Physical layout and little-endian header shared by the image producer and loaders.
pub const ROM: usize = 0x1000;
pub const ROM_SIZE: usize = 0x10000;
pub const SRAM: usize = 0x08000000;
pub const SRAM_SIZE: usize = 0x40000;
pub const STACK_SIZE: usize = 0x4000;
pub const BOOT_SPI: usize = 0x10001000;
pub const DDR_CTRL: usize = 0x10002000;
pub const XIP: usize = 0x20000000;
pub const NOR_SIZE: usize = 16 << 20;
pub const DDR: usize = 0x80000000;
pub const DTB: usize = 0x80400000;
pub const UEFI: usize = 0x80800000;
pub const MAGIC: u32 = u32::from_le_bytes(*b"BISN");
pub const KINDS: usize = 4;
pub const FSBL: usize = 0;
pub const SBI: usize = 1;
pub const ED_TREE: usize = 2;
pub const ED_UEFI: usize = 3;
pub const HEADER: usize = 8 + KINDS * 16;
pub const START: [usize; KINDS] = [SRAM, DDR, DTB, UEFI];
// Leave room around OpenSBI for BSS, scratch, heap and FDT fixups.
pub const LIMIT: [usize; KINDS] = [SRAM_SIZE - STACK_SIZE, 0x200000, 0x100000, 0x400000];
