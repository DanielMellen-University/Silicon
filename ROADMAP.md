# Silicon roadmap

Target for the portfolio projects: January 7, 2027, working as fast as possible while keeping quality checked.

## M1. Reference interpreter

Reference interpreter for RV64I and M, official riscv-tests, privilege modes and traps, Sv39 paging.

Done when the interpreter passes the official riscv-tests, including privilege and paging tests.

## M2. Devices, kernel and first JIT

CLINT, PLIC, UART and virtio disk. The own kernel boots on the interpreter. JIT for basic blocks.

Done when the kernel prints a boot message on the interpreter, and JIT blocks match the interpreter's state.

## M3. JIT checked against the interpreter

Differential testing, and the kernel boots on the JIT.

Done when the interpreter and JIT agree on registers, memory and CSRs across the test suite.

## M4. Kernel features, docs and demo (stretch)

Kernel tasks or shell, kernel disk driver, docs and demo.

Done when the kernel runs on both paths and the README shows how to boot it.
