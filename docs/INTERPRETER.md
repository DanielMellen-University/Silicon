# Reference interpreter

The library executes one unprivileged RV64IM instruction at a time via
`cpu::Cpu::step`. Load hand-encoded instructions into guest RAM or construct
a CPU with `cpu::Cpu::from_elf(bytes, memory_size)`. The ELF loader accepts
static little-endian RV64 executables with non-overlapping loadable segments
and uses their virtual addresses as offsets into the caller-sized RAM.
A breakpoint, environment call, illegal instruction, or failed access returns
a trap to the caller, without advancing the program counter.

There are no C-extension compressed instructions. The interpreter supports `FENCE.I` alongside RV64IM and traps
unaligned data accesses by default. The test environment opts into unaligned
data loads and stores; instruction addresses must still be 4-byte aligned.
