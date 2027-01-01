#![no_std]
#![no_main]
#[path = "../../boot.rs"]
mod boot;
#[allow(dead_code)]
#[path = "../../../../src/hardware/bison/layout.rs"]
mod layout;
use core::arch::{asm, global_asm};
use core::ptr::{read_volatile, write_volatile};

global_asm!(".section .text.entry,\"ax\"", ".global _start", "_start:",
    "li sp, {stack}", "tail start", stack = const layout::SRAM + layout::SRAM_SIZE);

#[repr(C, align(8))]
struct DynamicInfo {
    magic: usize,
    version: usize,
    next: usize,
    mode: usize,
    options: usize,
    boot_hart: usize,
}

#[unsafe(no_mangle)]
extern "C" fn start() -> ! {
    boot::puts(b"Bison FSBL\r\n");
    unsafe {
        write_volatile(layout::DDR_CTRL as *mut u32, 1);
        while read_volatile((layout::DDR_CTRL + 4) as *const u32) & 1 == 0 {}
    }
    let sbi = boot::load_image(layout::SBI);
    boot::load_image(layout::ED_TREE);
    let next = boot::load_image(layout::ED_UEFI);
    let hart: usize;
    unsafe {
        asm!("csrr {}, mhartid", out(reg)hart);
    }
    let info = DynamicInfo {
        magic: 0x4942534f,
        version: 2,
        next,
        mode: 1,
        options: 0,
        boot_hart: hart,
    };
    unsafe {
        asm!("jr {sbi}", sbi=in(reg)sbi, in("a0")hart, in("a1")layout::DTB, in("a2")&info, options(noreturn))
    }
}
