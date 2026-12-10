# Silicon

**Status: in development.**

Silicon is a program written in Rust that pretends to be a 64-bit RISC-V computer, with a CPU, memory with page tables, a timer, interrupts, a serial port and a disk. The goal is to boot a small operating system kernel written for it from scratch, first under a reference interpreter and later under a JIT that turns RISC-V code into x86-64 machine code.

- [DESIGN.md](DESIGN.md) explains the locked decisions, the safety net and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features to build.

## Build and test

```sh
cargo build
cargo test
```

## Reference interpreter

The library executes one unprivileged RV64IM instruction at a time via
`cpu::Cpu::step`. Load hand-encoded instructions into guest RAM or construct
a CPU with `cpu::Cpu::from_elf(bytes, memory_size)`. The ELF loader accepts
static little-endian RV64 executables with non-overlapping loadable segments
and uses their virtual addresses as offsets into the caller-sized RAM.
A breakpoint, environment call, illegal instruction, or failed access returns
a trap to the caller, without advancing the program counter.

There are no devices, privileged modes, C-extension compressed instructions,
or JIT yet. The official riscv-tests runner is the next backlog item; the
current tests use hand-encoded instructions and an in-memory ELF fixture.

## License

MIT
