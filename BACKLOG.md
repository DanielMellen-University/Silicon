# Silicon backlog

Items are ranked from highest priority. Agents claim the lowest-numbered open item, one item per PR. Each PR is made of small working commits and is merged with a normal merge, never a squash.

1. **Repo setup and design doc (done).** Cargo project, CI and this plain-English design doc of the interpreter, JIT, devices and kernel. Done when CI is green and the design doc explains the safety net.
2. **Reference interpreter, RV64I and M (done).** Decodes and runs base integer, multiply and divide instructions, loads ELF files. Done when hand-written instruction tests match expected register values.
3. **Official riscv-tests (done).** Runs the official RISC-V test suite on the interpreter. Done when the RV64 integer and multiply tests in riscv-tests pass.
4. **CSRs, privilege modes and traps (done).** M, S and U modes, control registers, traps, `mret` and `sret`. Done when a trap from U-mode enters the handler and returns correctly.
5. **Sv39 paging (done).** Three-level page tables, address translation, page faults. Done when a mapped address reads the right memory and an unmapped one faults.
6. **CLINT and PLIC (done).** Timer, software interrupts and external interrupt controller. Done when a timer interrupt fires at the set time and a device interrupt is claimed through the PLIC.
7. **UART (done).** Serial console for output and keyboard input. Done when guest output shows in the terminal and typed input reaches the guest.
8. **Virtio block disk (done).** Disk device the guest reads and writes in sectors. Done when a guest test reads and writes sectors and checks the contents.
9. **Own tiny kernel: boot and console (done).** Kernel entry, stack setup, printing over the UART. Done when the kernel prints its boot message on the interpreter.
10. **Kernel traps, timer and paging (done).** Trap handler, timer ticks, turning on Sv39. Done when the kernel counts timer ticks while running with paging on.
11. **JIT: basic blocks (done).** Translates straight-line RISC-V blocks into baseline x86-64 in executable memory. Done when translated blocks run on battlestation and match the interpreter's registers.
12. **JIT block cache and exits (done).** Reuses translated blocks, leaves JIT code on branches, traps and device access. Done when a loop runs from the cache, and a trap returns control to the emulator.
13. **Differential testing (done).** Runs the same programs on interpreter and JIT and compares state. Done when riscv-tests and random instruction streams agree on both paths.
14. **Kernel on the JIT (done).** Boots the kernel through the JIT. Done when the boot message and timer ticks match the interpreter run.
15. **Kernel tasks or shell (done, #14).** A minimal shell or switching between two tasks. Done when the kernel responds to a command or switches tasks.
16. **Kernel disk driver (done, #15).** Reads the virtio disk from the kernel. Done when the kernel reads a file or sector from disk and prints it.
17. **Docs, benchmarks and demo (done, #16).** README, interpreter against JIT speed, demo recording steps. Done when a new reader can run the tests and boot the kernel from the README.
