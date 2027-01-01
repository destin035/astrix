use crate::layout::*;
use core::{
    arch::asm,
    ptr::{read_volatile, write_volatile},
};

pub fn puts(s: &[u8]) {
    for &c in s {
        unsafe {
            while read_volatile(0x10000005 as *const u8) & 0x20 == 0 {}
            write_volatile(0x10000000 as *mut u8, c);
        }
    }
}

pub fn halt() -> ! {
    puts(b"Bison: invalid boot image\r\n");
    loop {
        unsafe { asm!("wfi") };
    }
}

fn word(offset: usize) -> usize {
    unsafe { read_volatile((XIP + offset) as *const u32) as usize }
}

// The mask ROM only consumes the FSBL descriptor; the FSBL selects the rest.
pub fn load_image(kind: usize) -> usize {
    if word(0) != MAGIC as usize || word(4) != KINDS {
        halt()
    }
    let desc = 8 + kind * 16;
    let flash = word(desc);
    let size = word(desc + 4);
    let load = word(desc + 8);
    let entry = word(desc + 12);
    if flash < HEADER
        || flash & 7 != 0
        || size == 0
        || size > LIMIT[kind]
        || flash > NOR_SIZE - size
        || load != START[kind]
        || (kind == ED_TREE && entry != 0)
        || (kind != ED_TREE && (entry < load || entry >= load + size || entry & 1 != 0))
    {
        halt()
    }
    // Read the controller's memory-mapped SPI window, not a simulator callback.
    let mut pos = 0;
    while size - pos >= 8 {
        unsafe {
            write_volatile(
                (load + pos) as *mut u64,
                read_volatile((XIP + flash + pos) as *const u64),
            );
        }
        pos += 8;
    }
    while pos < size {
        unsafe {
            write_volatile(
                (load + pos) as *mut u8,
                read_volatile((XIP + flash + pos) as *const u8),
            );
        }
        pos += 1;
    }
    unsafe {
        asm!("fence rw,rw", "fence.i");
    }
    entry
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    halt()
}
