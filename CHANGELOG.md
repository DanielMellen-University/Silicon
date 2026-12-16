# Changelog

All notable changes to Silicon are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [1.0.0] - 2026-12-15

First release. Silicon is a 64-bit RISC-V emulator written in Rust with no
dependencies outside the standard library. It has a reference interpreter, a
JIT to x86-64 that is checked against the interpreter, and its own small
kernel with a shell, tasks and a disk driver.

### Added

- Reference interpreter for RV64IM with `FENCE.I`, checked flat guest RAM
  and a loader for static little-endian RV64 ELF files.
- The 55 `rv64ui` and 13 `rv64um` tests from a pinned
  [riscv-tests](https://github.com/riscv-software-src/riscv-tests) revision,
  run in CI on the interpreter and the JIT.
- Machine, supervisor and user privilege modes, control registers, trap
  delivery to guest handlers, trap delegation, `mret` and `sret`.
- Sv39 paging with 4 KiB, 2 MiB and 1 GiB pages, permission checks, page
  faults, `MPRV`, `SUM`, `MXR` and `sfence.vma`.
- Devices on the QEMU `virt` layout: CLINT timer and software interrupts,
  PLIC external interrupts, a 16550 UART and a virtio-mmio block disk.
- A small RV64IM assembler in Rust, so guest programs and the kernel build
  without a RISC-V cross toolchain.
- Baseline JIT to x86-64 on Linux: it translates basic blocks into
  executable memory, caches them, chains blocks after branches and leaves
  native code on traps, device access and unsupported instructions.
- Differential testing that runs one guest on the interpreter and the JIT
  and compares registers, control registers, memory and devices, with
  seeded random programs in plain, straight-line, trapping and
  self-modifying modes.
- Silicon's own kernel, written in assembly with the in-repo assembler: boot
  in machine mode, Sv39 page tables, trap handlers, timer ticks and a
  line-based console over the UART.
- A kernel shell with commands for uptime, timer ticks, trap and page fault
  checks and paging.
- Kernel tasks: the console plus up to three tasks, switched round robin on
  timer ticks or `yield`, with `spawn`, `tasks`, `trace` and `kill`.
- A kernel virtio block driver that reads sectors, with `disk`, `read` and
  `cat` commands and a demo disk image.
- A host runner, `kernel::Machine`, that boots the kernel on the interpreter
  or the JIT, and a `kernel` example with `--jit` and `--stats`.
- Examples for differential testing (`difftest`) and interpreter against JIT
  speed (`jit-bench`).
- README with build steps, architecture, feature details, benchmarks and
  known limits, plus demo recording steps in `docs/demo.md`.
