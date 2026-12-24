# Silicon

[![Rust CI](https://github.com/DanielMellen-University/Silicon/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/DanielMellen-University/Silicon/actions/workflows/rust.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Silicon is a 64-bit RISC-V emulator in Rust. It boots a small kernel built in this repository, with a serial shell, timer-driven tasks and an eight-sector demo disk.

There are two ways to run the same guest: a reference interpreter and an x86-64 Linux JIT. Differential tests compare guest state so the interpreter can catch mistakes in the faster path.

- [DESIGN.md](DESIGN.md) explains the locked decisions, the safety net and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features, all done.
- [docs/demo.md](docs/demo.md) has the steps for recording a demo.
- [CHANGELOG.md](CHANGELOG.md) lists what changed in each version.
- [LICENSE](LICENSE) is the MIT license.

## Contents

- [Try it](#try-it)
- [Features](#features)
- [Build and test](#build-and-test)
- [Use as a library](#use-as-a-library)
- [Architecture](#architecture)
- [Tiny kernel](#tiny-kernel)
- [Benchmarks](#benchmarks)
- [Upstream RV64 tests](#upstream-rv64-tests)
- [Known limits](#known-limits)

## Try it

On x86-64 Linux, install Git and Rust 1.88 or newer. No RISC-V toolchain is needed to boot the bundled guest.

```sh
git clone https://github.com/DanielMellen-University/Silicon.git
cd Silicon
printf 'disk\ncat 0\nhalt\n' | cargo run --quiet --release --example kernel
```

The guest reports an eight-sector virtio disk, reads the text in sector 0 and halts. It uses the built-in demo disk, not a host disk image.

To keep the shell open, run `cargo run --release --example kernel` in a terminal. Type `help` for commands, then `halt` to stop the guest or press Ctrl-D to leave the host runner.

On x86-64 Linux, run the same guest through the JIT:

```sh
printf 'disk\ncat 0\nhalt\n' | cargo run --quiet --release --example kernel -- --jit --stats
```

Guest output goes to stdout. The host prints the JIT counters separately on stderr.

## Features

- RV64IM interpreter with `FENCE.I`, static ELF loading and traps reported to the caller or delivered to guest handlers.
- Machine and supervisor privilege modes, control registers, trap delegation and Sv39 paging with 4 KiB, 2 MiB and 1 GiB pages.
- Devices on the QEMU `virt` layout: CLINT timer, PLIC, 16550 UART and a virtio block disk.
- Baseline JIT to x86-64 on Linux with a block cache, checked against the interpreter by differential testing on random programs and the upstream riscv-tests.
- A kernel written in RISC-V assembly with the in-repo assembler: Sv39, traps, timer ticks, a shell, cooperative and timer-driven tasks, and a virtio disk driver.
- No dependencies outside the Rust standard library.

## Build and test

You need Rust 1.88 or newer and Git. Nothing else is needed for the
normal tests; the upstream RISC-V tests need a few more tools, see
[below](#upstream-rv64-tests).

```sh
git clone https://github.com/DanielMellen-University/Silicon.git
cd Silicon
cargo build
cargo test
```

`cargo test` builds the library, the examples and the integration tests and
runs them. It covers the interpreter, devices, paging, the JIT, differential
testing and the kernel console, tasks, disk and JIT boot.

## Use as a library

Silicon is a library you use from its Git repository. Add it as a Git
dependency in your `Cargo.toml`:

```toml
[dependencies]
silicon = { git = "https://github.com/DanielMellen-University/Silicon" }
```

A path dependency on a local clone works too. To run one instruction:

```rust
use silicon::cpu::Cpu;

let mut cpu = Cpu::new(64, 0);
cpu.memory.write(0, &0x02a0_0093_u32.to_le_bytes()).unwrap(); // addi x1, x0, 42
cpu.step().unwrap();
assert_eq!(cpu.reg(1), 42);
```

## Architecture

```text
            +------------------------------+
 host  ---> | kernel::Machine              |  UART queues in and out
            +------------------------------+
              |                        |
   +-------------------+     +---------------------+
   | cpu::Cpu          |     | jit::Jit            |
   | interpreter       |     | RV64 blocks to      |
   | step_hart         |     | x86-64, block cache |
   +-------------------+     +---------------------+
              |                        |
   +-----------------------------------------------+
   | guest RAM, Sv39 page tables                   |
   | CLINT, PLIC, UART, virtio block disk          |
   +-----------------------------------------------+
              |
   +-----------------------------------------------+
   | kernel image from src/kernel.rs (assembler)   |
   +-----------------------------------------------+
```

- `src/cpu.rs` is the interpreter and the machine state. `src/memory.rs`,
  `src/elf.rs`, `src/clint.rs`, `src/plic.rs`, `src/uart.rs` and
  `src/virtio_blk.rs` are RAM, the loader and the devices.
- `src/jit/` translates blocks, encodes x86-64 and runs the code from
  memory mapped with `mmap`.
- `src/difftest.rs` runs one guest on both paths and compares state.
- `src/asm.rs` is the assembler, and `src/kernel.rs` builds the kernel
  image and the host runner that boots it.

## Reference interpreter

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

## Sv39 paging

Writing `satp` with MODE 8 turns on Sv39 for supervisor and user code, and
for machine-mode loads and stores while `mstatus.MPRV` is set. Every fetch,
load and store then walks the three-level page table, so 4 KiB pages,
2 MiB megapages and 1 GiB gigapages all work. Addresses must be canonical
(bits 63 to 39 copy bit 38). The walk checks the R, W, X and U bits,
`mstatus.SUM` and `mstatus.MXR`, and rejects malformed entries and
misaligned superpages. A refused access raises an instruction (12), load
(13) or store (15) page fault with the virtual address in `mtval` or
`stval`, and `medeleg` can send page faults to the supervisor handler.

The hart sets the accessed and dirty bits in the leaf entry itself rather
than faulting when they are clear. There is no TLB: each access reads the
tables from RAM, so `sfence.vma` only checks privilege (it is illegal in
user mode, and in supervisor mode when `mstatus.TVM` is set). ASIDs are
stored but have no effect. Only Bare and Sv39 modes are accepted.

## Devices

The CPU decodes these physical addresses to devices instead of RAM, using
the QEMU `virt` layout:

| Device | Base | PLIC source | Access |
| --- | --- | --- | --- |
| CLINT | `0x0200_0000` | none | 32 and 64 bit |
| PLIC | `0x0c00_0000` | none | 32 bit |
| UART (16550) | `0x1000_0000` | 10 | 8 bit |
| Virtio block disk | `0x1000_1000` | 1 | 32 bit |

The disk is optional: attach one with `Cpu::with_disk`. When the guest
writes `QueueNotify`, the device runs its virtqueue against guest RAM.
`mtime` ticks once per retired instruction.

## Tiny kernel

Silicon boots its own kernel, written from scratch for this machine. The
kernel is RISC-V assembly written with the small assembler in
`src/asm.rs`, so building it needs no cross toolchain.
`kernel::image()` assembles it into a static ELF file that
`Cpu::from_elf` loads like any other program.

At its entry point (`0x1000`) the kernel runs in machine mode. It clears
its `.bss`, points `sp` at a 4 KiB stack, installs a machine trap handler
in `mtvec` and sets up the UART. Then it builds Sv39 page tables:

| Virtual range | Maps to | Permissions |
| --- | --- | --- |
| Page 0 | nothing, so a null pointer faults | none |
| Kernel code and read-only data | same address, 4 KiB pages | read, execute |
| Kernel `.bss` and the rest of RAM | same address, 4 KiB pages | read, write |
| CLINT, PLIC, UART and virtio disk | same address, 2 MiB pages | read, write |
| `0x2000000000` | the kernel's test page | read only |

It writes `satp`, hands every exception up to a U-mode `ecall` plus the
three page faults to a supervisor handler through `medeleg`, arms the CLINT
timer and drops to supervisor mode with `mret`. From there on the console
and both trap handlers run with paging on.

The console runs over the serial port: typed bytes are echoed, backspace
erases, and CR, LF or CRLF ends a line.

| Command | What it does |
| --- | --- |
| `help` | Lists the commands |
| `echo TEXT` | Prints `TEXT` |
| `uptime` | Prints `mtime` from the CLINT |
| `ticks` | Prints how many timer interrupts the kernel has counted |
| `sleep N` | Waits for N more timer interrupts (default 1) |
| `info` | Prints the mode, trap vector, stack pointer and number of traps taken |
| `trap` | Runs `ebreak` and comes back through the trap handler |
| `fault` | Loads from an unmapped page and comes back through the trap handler |
| `vm` | Prints `satp`, then writes the test page and reads it back through its alias |
| `protect` | Stores to the read-only alias and comes back through the trap handler |
| `disk` | Sets up the virtio disk (once) and prints its features and size in sectors |
| `read N` | Reads sector `N` and prints it as a hex dump with a text column |
| `cat N` | Reads sector `N` and prints it as text up to the first zero byte |
| `spawn KIND` | Starts a task, `spin` (the default) or `yield` |
| `tasks` | Lists the tasks with how often each was switched to and what it has counted |
| `trace` | Prints the ids of the last 16 task switches, oldest first |
| `kill N` | Stops task `N` and frees its slot |
| `yield` | Switches to the next task now instead of at the next tick |
| `halt` | Stops the kernel |

The supervisor trap handler saves the registers it touches, prints the
cause, `sepc` and `stval`, steps past the instruction that trapped and
returns with `sret`, so the console keeps running. Timer interrupts go to
the machine handler, which bumps the tick count, sets `mtimecmp` to
`mtime` plus `kernel::TIMER_INTERVAL` (5000 instructions), may switch
tasks (see below) and returns with `mret`. They are not counted as traps. The UART is still polled.

Boot it on the interpreter:

```sh
cargo run --example kernel
printf 'sleep 3\nticks\nvm\nprotect\nhalt\n' | cargo run --example kernel
```

```text
Silicon tiny kernel 1.0.0
Type help for commands.
> sleep 3
slept 3 ticks
> ticks
timer ticks: 3
> vm
paging: sv39
satp: 0x8000000000000003
alias: 0x2000000000 -> 0xa000 read-only
wrote 1 at 0xa000, read 1 at 0x2000000000
> protect
trap: store page fault (cause 15) at 0x1c10, tval 0x2000000000
back from protect
> halt
halted
```

### Disk

Every `kernel::Machine` boots with `kernel::demo_disk()` on the virtio bus,
eight sectors: a short text in sector 0, the bytes 0 to 255 twice in sector 1
and `sector N` at the start of each of the rest. `Machine::boot_with_disk`
takes any other `VirtioBlk`.

The kernel's driver does the full virtio-mmio handshake the first time a disk
command runs. It checks the magic value, version and device id, resets the
device, sets `ACKNOWLEDGE` and `DRIVER`, takes the block size feature out of
what the device offers and checks that `FEATURES_OK` stuck. It then sets up
queue 0 with eight entries in a page of its own (descriptor table, available
ring, used ring), turns on `DRIVER_OK` and reads the capacity from config
space. A read is a three descriptor chain: the request header, the 512 byte
buffer the device writes, and a status byte. The driver publishes the head in
the available ring, writes the queue notify register, polls the used ring,
acknowledges the interrupt status and checks the status byte. The PLIC is not
involved.

```text
> disk
disk: virtio block device
features: 0x40
sectors: 8
> cat 0
Silicon demo disk
This sector was read by the kernel's virtio block driver.
> read 0
sector 0:
0000: 53 69 6c 69 63 6f 6e 20 64 65 6d 6f 20 64 69 73 |Silicon demo dis|
0010: 6b 0a 54 68 69 73 20 73 65 63 74 6f 72 20 77 61 |k.This sector wa|
0020: 73 20 72 65 61 64 20 62 79 20 74 68 65 20 6b 65 |s read by the ke|
...
```

`read` and `cat` refuse a missing or malformed number and a sector past the
end of the disk before they touch the device. With no disk on the bus the first
register read faults, the trap handler skips it and the command says
`read failed`. `tests/kernel_disk.rs` checks the printed bytes against the
disk image, and `tests/kernel_jit.rs` runs the same commands on both paths
and compares the guest and the disk after every chunk of steps.

### Tasks

The console is task 0. `spawn` adds up to three more, each with its own
4 KiB stack. A `spin` task counts in a loop and never gives up the CPU. A
`yield` task counts once and then asks to be switched out, so it counts once
per turn.

Every switch happens in the machine trap handler. A timer tick or the
`yield` command, which raises a machine software interrupt through the
CLINT's `msip` register, enters it. `task_switch` saves `ra`, `s0` to
`s11` and four CSRs on the old task's stack, stores `sp`, takes the next
live slot in round-robin order and loads that task's `sp` and context. The
trap frame the handler already pushed holds the rest of the registers, and a
new task starts from a hand-built context and frame. Tasks run in supervisor
mode and the console is switched out like any other task, so `sleep`
keeps counting ticks while the others run.

```text
> spawn
spawned 1 (spin)
> spawn yield
spawned 2 (yield)
> sleep 6
slept 6 ticks
> tasks
tasks:
  0 shell running runs 4 count 0
  1 spin ready runs 3 count 4879
  2 yield ready runs 3 count 3
> trace
trace: 1 2 0 1 2 0 1 2 0
```

`tests/kernel_tasks.rs` drives this from Rust, and `tests/kernel_jit.rs`
runs the same task scripts on both paths and compares state after every
chunk of steps.

On a terminal, keys go straight to the kernel and Ctrl-D leaves.
[docs/demo.md](docs/demo.md) walks through a recorded demo.
`kernel::Machine` does the same from Rust: `send` types bytes, `run`
steps until the kernel waits for input or halts, and `take_output` returns
what it printed. `tests/kernel_console.rs` drives the console this way.

### Boot the kernel on the JIT

Add `--jit` to run the same kernel through the JIT, and `--stats` to see
on stderr how much of it ran as native code:

```sh
cargo run --example kernel -- --jit --stats
printf 'sleep 3\nticks\nhalt\n' | cargo run --example kernel -- --jit
```

From Rust, `Machine::boot_jit()` is `Machine::boot()` with `run` taking its
steps on the JIT, and `Machine::jit_stats()` returns the counters. The
output is the same bytes, the timer interrupts land on the same
instructions and every register, CSR and RAM word matches after each chunk
of steps the tests try. `Jit::run_watched` is what makes that exact: it hands
control back before each interpreted step and between blocks, so the host
queues a key and notices the idle poll or halt loop at the same step as the
interpreter loop does. `tests/kernel_jit.rs` checks the boot message,
timer ticks, every console command, typed input and the state after every
chunk on both paths, including runs with a tiny block cache.

## JIT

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

Other targets build fine and interpret every step. `tests/jit.rs` runs
a paged guest, a sieve and the kernel boot on both paths and compares state
after every chunk. [Differential testing](#differential-testing) below
covers random programs and the upstream tests.

## Benchmarks

`examples/jit-bench.rs` times the interpreter against the JIT with
`std::time::Instant`. It takes the median of several runs of each path and
checks that both end in the same state.

```sh
cargo run --release --example jit-bench              # 2,000,000 hash iterations, 5 repeats
cargo run --release --example jit-bench -- 2000000 9  # ITERATIONS REPEATS
cargo run --release --example jit-bench -- --help
```

The workloads are a hash loop of integer and multiply instructions, a
64 KiB sieve of Eratosthenes that is heavy on loads and stores, the kernel
boot for 4 million steps, and a kernel console session that types
`help`, `disk`, `cat 0`, `read 1`, starts two tasks, sleeps and lists them.

Measured on an Intel Xeon processor with 8 logical CPUs, Debian 13,
x86-64 Linux, release build, median of 5 runs:

| Workload | Steps | Interpreter | JIT | Speedup | Native steps |
| --- | --- | --- | --- | --- | --- |
| hash loop | 22000004 | 20.7 MIPS | 919.6 MIPS | 44.4x | 100% |
| sieve | 14523843 | 21.3 MIPS | 355.0 MIPS | 16.6x | 100% |
| kernel boot | 4000000 | 18.6 MIPS | 18.2 MIPS | 1.0x | 68% |
| kernel console session | 122471 | 17.8 MIPS | 14.7 MIPS | 0.8x | - |

Every cache lookup in these runs hits except the first one for each
block. The kernel spends most of its time polling the UART, and each of
those device loads runs on the interpreter, which is why the kernel
workloads gain nothing. The console session is short and the JIT pays for
handing control back to the host at each key, so it comes out a little
slower there. Results vary between runs and machines.

## Differential testing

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

## Known limits

- RV64IM only: no compressed, floating point, atomic or vector instructions.
- Only machine and supervisor modes are used by the kernel; user mode exists
  but has no user programs. There is no physical memory protection.
- Sv39 has no TLB, and ASIDs are stored but ignored.
- The JIT runs on x86-64 Linux only. Other targets build and interpret.
- The kernel is single hart. Tasks run in supervisor mode, cannot block and
  are limited to four slots including the console.
- The disk driver only reads, polls instead of using interrupts, and has no
  file system.
- The UART is polled, and its receive buffer holds 16 bytes.

## License

MIT
