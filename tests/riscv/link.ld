OUTPUT_ARCH(riscv)
ENTRY(_start)

PHDRS {
  code PT_LOAD FLAGS(5);
  data PT_LOAD FLAGS(6);
}

SECTIONS {
  . = 0x1000;
  .text : { *(.text.init) *(.text .text.*) } :code
  . = ALIGN(0x1000);
  .data : { *(.rodata .rodata.*) *(.data .data.*) BYTE(0) } :data
  .bss : { *(.bss .bss.*) *(COMMON) } :data
}
