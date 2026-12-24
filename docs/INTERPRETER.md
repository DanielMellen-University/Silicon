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

## Privilege and synchronous traps

A hart starts in machine mode. Use `Cpu::step_hart` to route synchronous
exceptions into guest handlers and inspect whether an instruction retired
or took an exception. The supported machine/supervisor control registers
cover status, trap vectors, exception PC/cause/value, scratch registers and
exception delegation. Guests can enter lower privilege modes and return
with `mret` or `sret`.

`Cpu::step` still reports a raw trap to the caller, which the upstream test
runner uses for its exit convention. Physical memory protection is not
implemented. The mode/CSR and trap behavior follows the
[RISC-V privileged architecture](https://docs.riscv.org/reference/isa/priv/priv-index.html)
for the supported subset.
