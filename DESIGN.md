# Silicon design

This doc explains what Silicon is, the decisions that are locked, the safety net, and the ideas you need to understand to follow the code.

## What it is

Silicon is a program that pretends to be a 64-bit RISC-V computer: the CPU, memory with page tables, a timer, an interrupt controller, a serial port and a disk. On top of it boots a small operating system kernel written for it from scratch.

It runs code two ways. An interpreter decodes one instruction and runs it. A JIT translates blocks of RISC-V code into native x86-64 machine code at runtime and runs that directly, which is how fast emulators like QEMU work.

## Locked decisions

| Decision | Choice |
| --- | --- |
| Language | Rust |
| CPU target | RV64 with privileged modes (machine, supervisor, user), Sv39 paging, CLINT and PLIC timer and interrupts, UART, virtio disk |
| OS | Own tiny kernel, written from the start |
| Execution | JIT to x86-64 |
| Safety net | A small reference interpreter that passes the official riscv-tests. The JIT is checked against it by differential testing, and the kernel can be debugged on the interpreter. |
| JIT code | Baseline x86-64 only, SSE2 at most, because battlestation's CPU has no AVX |

These decisions only change if Daniel changes them. The order of backlog items can change.

## The safety net

The JIT and the kernel are both new. If both are being debugged at the same time with nothing to compare against, it is hard to tell which one is wrong. So Silicon starts with a small, plain interpreter that is tested against the official RISC-V test suite (riscv-tests). Once the interpreter is trusted:

- The JIT is checked by running the same programs on both and comparing registers, memory and control registers (differential testing).
- When the kernel misbehaves, it can be run on the interpreter to see whether the bug is in the kernel or in the JIT.

The JIT and the kernel both depend on the interpreter passing riscv-tests first.

## How it works

1. **Reference interpreter.** Loads an ELF file into guest memory, then fetches a 32-bit instruction, decodes it, and runs it. It starts with the base integer instructions (RV64I) and multiply and divide (M).
2. **Control registers and privilege.** RISC-V has machine (M), supervisor (S) and user (U) modes. Control and status registers (CSRs) hold settings like the current mode and where the trap handler lives. A trap is an exception or interrupt that jumps into a handler; `mret` and `sret` return from it.
3. **Sv39 paging.** A virtual address is turned into a physical address by walking three levels of page tables. An access to an unmapped page raises a page fault.
4. **Devices.**
   - CLINT: timer and software interrupts.
   - PLIC: external interrupt controller that devices report through.
   - UART: serial console for guest output and keyboard input.
   - Virtio block: a disk the guest reads and writes in sectors.
5. **Own tiny kernel.** Starts in the emulator, sets up a stack, prints over the UART, handles traps and timer ticks, and turns on Sv39. It has a shell, cooperative and timer-driven tasks, and a virtio disk driver.
6. **JIT.** Translates straight-line blocks of RISC-V code into baseline x86-64 instructions written into executable memory. A block cache reuses translated blocks. The JIT leaves its code on branches, traps and device access, handing control back to the emulator.

## Dependencies

- No dependency on the other portfolio projects.
- Inside Silicon, the JIT and the kernel both depend on the reference interpreter passing riscv-tests first.

## Concepts to understand

- How an interpreter decodes an instruction, and how a JIT differs by translating blocks once and reusing them.
- What M, S and U privilege modes are, and what happens on a trap.
- How Sv39 turns a virtual address into a physical one through three levels of page tables.
- Why differential testing against the interpreter finds JIT bugs.
- Why the JIT sticks to baseline x86-64 and SSE2, given battlestation has no AVX.

## Main risks

- This is the most ambitious of the five portfolio projects: a new emulator, a JIT and a new kernel. The reference interpreter has to be solid before the other two grow.
- Writing executable memory for the JIT needs care in Rust. Keep that code in one small module with tests.
- Virtio and the PLIC have fiddly specs. Test each device with a small guest program before the kernel uses it.
