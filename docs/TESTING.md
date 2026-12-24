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
