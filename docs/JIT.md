# JIT translator

On x86-64 Linux, `jit::Jit::run(&mut cpu, steps)` takes the same hart
steps as calling `Cpu::step_hart` that many times, with the same final
registers, PC, memory, `mtime` and traps, but runs integer, load and
store code as native x86-64.

- A block starts at the guest PC and covers up to 64 instructions in one
  page: RV64I and `*W` arithmetic, shifts, compares, `lui`, `auipc`,
  `mul`, `mulh`, `mulhsu`, `mulhu`, `mulw`, `fence`, and every load and
  store width. A branch, `jal` or `jalr` ends it.
- Divides, CSR and system instructions, `fence.i` and anything illegal
  end the block before them and run on the interpreter.
- Loads and stores go straight to guest RAM when data addresses are
  untranslated and the address is aligned and below the first device.
  With Sv39 on, they call back into Rust to walk the page tables, which
  sets the accessed and dirty bits just as the interpreter does.
- A device access, a misaligned address or a fault leaves native code
  before the instruction, and the interpreter runs it, so the emulator
  takes every trap. A store into the running block's own code leaves
  right after the store.
- Every exit reports the next PC, the instructions retired and a reason
  (branch taken or not, jump, block end, unsupported instruction,
  misaligned, fault, device or code write).
- Blocks are cached by guest PC and physical address, up to 4096 blocks,
  after which the cache is cleared and refilled. Each run first compares
  the cached guest code with RAM, so rewritten code is translated again.
  `fence.i`, `sfence.vma` and `satp` accesses drop the whole cache.
- After a branch or jump the next block runs straight away, without
  going back through the interpreter loop, as long as the timer line and
  the step budget allow it.
- A block only runs when no interrupt is ready, the timer line cannot
  change inside it and the step budget covers it, so interrupts land on
  the same instruction as on the interpreter.
- `Jit::stats` counts cache hits, misses, stale blocks, evictions,
  flushes, native and interpreted steps, and exits by reason.
- `src/jit/x86.rs` encodes the baseline x86-64 instructions (no SSE or
  AVX), and `src/jit/exec.rs` maps the code with `mmap`, then switches it
  from writable to executable with `mprotect`.

On other targets the JIT wrapper interprets every step; native-step assertions do not apply there. `tests/jit.rs` runs
a paged guest, a sieve and the kernel boot on both paths and compares state
after every chunk. [Differential testing](../README.md#differential-testing) below
covers random programs and the upstream tests.
