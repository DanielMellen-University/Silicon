# Testing and upstream RV64 coverage

`silicon::difftest` runs one guest on the interpreter and on the JIT and
compares registers, pc, privilege, the control registers, the timer, UART
output and all of RAM after every chunk of steps. Chunk sizes come from a
seed, so a run repeats exactly. On a difference it replays the run,
bisects to the first step at which the paths disagree and reports the
seed, the step and every differing register, CSR and RAM word.

Random guests come from a small seeded generator in
`silicon::difftest::random`, in four modes:

| Mode | What the 256-instruction program does |
| --- | --- |
| Plain | Arithmetic and M instructions on operands biased to 0, 1, -1 and the 32 and 64-bit limits, aligned and unaligned loads and stores, branches, jumps and scratch CSR accesses. It never traps. |
| Straight | No branches, divides or CSR accesses, then a jump back to the start. Long blocks that run again and again from the cache. |
| Traps | Plain, plus loads and stores through wild pointers and device addresses, illegal words, `ecall`, `ebreak`, fences and unaligned accesses on a hart that rejects them. A handler skips each trapping instruction. |
| SelfModifying | Traps, plus stores that overwrite the program itself. |

`cargo test` runs 200 seeds of 6000 steps in each mode. To search more
seeds:

```sh
cargo run --release --example difftest -- FIRST_SEED COUNT
```

## Upstream RV64 tests

CI runs the 55 `rv64ui` and 13 `rv64um` assembly files from the pinned
[riscv-tests](https://github.com/riscv-software-src/riscv-tests) revision.
The upstream instructions and assertions are unchanged. Our small test
environment replaces the privileged bootstrap and signaling with a checked
guest exit, so these tests do not cover privileged modes or virtual memory.
Each test also runs on both the interpreter and the JIT, and the run fails
if the JIT's state differs from the interpreter's after any chunk of steps.

To reproduce on Linux, install Rust stable, Git, a C preprocessor (`cc`),
and `binutils-riscv64-linux-gnu` on Debian or Ubuntu. From this repository:

```sh
upstream=$(mktemp -d)
git init "$upstream"
git -C "$upstream" fetch --depth=1 https://github.com/riscv-software-src/riscv-tests.git "$(cat tests/riscv/upstream-revision)"
git -C "$upstream" checkout --detach FETCH_HEAD
tests/riscv/run.sh "$upstream"
```

The script builds each test with the cross assembler and linker, runs it on
both paths and prints `Passed: 68; failed: 0` when all pass.

Set `RISCV_PREFIX` if the cross assembler and linker use a different
prefix, and `HOST_CC` to choose a different preprocessor. No RISC-V host,
kernel or C library is needed.
