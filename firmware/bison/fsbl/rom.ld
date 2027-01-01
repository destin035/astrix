OUTPUT_ARCH(riscv)
ENTRY(_start)
MEMORY { image (rx) : ORIGIN = 0x08000000, LENGTH = 0x3c000 }
SECTIONS {
  .text : { KEEP(*(.text.entry)) *(.text .text.*) } > image
  .rodata : { *(.srodata* .rodata*) } > image
  .forbidden : { *(.data .data.* .sdata* .bss .bss.* .sbss* COMMON) } > image
  ASSERT(SIZEOF(.forbidden) == 0, "unexpected writable static storage")
  /DISCARD/ : { *(.eh_frame*) *(.comment) }
}
