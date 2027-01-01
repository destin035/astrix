#![no_std]
#![no_main]
#[path = "../../boot.rs"]
mod boot;
#[allow(dead_code)]
#[path = "../../../../src/hardware/bison/layout.rs"]
mod layout;
use core::arch::{asm, global_asm};

global_asm!(".section .text.entry,\"ax\"", ".global _start", "_start:",
    "li sp, {stack}", "tail reset", stack = const layout::SRAM + layout::SRAM_SIZE);

#[unsafe(no_mangle)]
extern "C" fn reset() -> ! {
    boot::puts(b"Bison Boot ROM\r\n");
    // Enable the controller's direct-read mode (0x03, 24-bit address).
    unsafe {
        core::ptr::write_volatile(layout::BOOT_SPI as *mut u32, 1);
    }
    let entry = boot::load_image(layout::FSBL);
    unsafe { asm!("jr {entry}", entry=in(reg)entry, options(noreturn)) }
}
