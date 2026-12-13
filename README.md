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

There are no C-extension compressed instructions or JIT yet. The interpreter supports `FENCE.I` alongside RV64IM and traps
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

At its entry point (`0x1000`) the kernel clears its `.bss`, points `sp`
at a 4 KiB stack, installs its trap handler in `mtvec`, sets up the UART
and prints a boot banner. Then it runs a console over the serial port:
typed bytes are echoed, backspace erases, and CR, LF or CRLF ends a line.

| Command | What it does |
| --- | --- |
| `help` | Lists the commands |
| `echo TEXT` | Prints `TEXT` |
| `uptime` | Prints `mtime` from the CLINT |
| `info` | Prints the trap vector, stack pointer and number of traps taken |
| `trap` | Runs `ebreak` and comes back through the trap handler |
| `fault` | Loads from unmapped memory and comes back through the trap handler |
| `halt` | Stops the kernel |

The trap handler saves the registers it touches, prints the cause, `mepc`
and `mtval`, steps past the instruction that trapped and returns with
`mret`, so the console keeps running. The kernel runs in machine mode,
polls the UART and leaves interrupts off for now. Timer ticks and paging
are the next backlog item.

Boot it on the interpreter:

```sh
cargo run --example kernel
printf 'help\nuptime\nhalt\n' | cargo run --example kernel
```

```text
Silicon tiny kernel 0.1.0
Type help for commands.
> uptime
uptime: 6371 ticks
> trap
trap: breakpoint (cause 3) at 0x15dc, tval 0x15dc
back from trap
> halt
halted
```

On a terminal, keys go straight to the kernel and Ctrl-D leaves.
`kernel::Machine` does the same from Rust: `send` types bytes, `run`
steps until the kernel waits for input or halts, and `take_output` returns
what it printed. `tests/kernel_console.rs` drives the console this way.

## Upstream RV64 tests

CI runs the 55 `rv64ui` and 13 `rv64um` assembly files from the pinned
[riscv-tests](https://github.com/riscv-software-src/riscv-tests) revision.
The upstream instructions and assertions are unchanged. Our small test
environment replaces the privileged bootstrap and signaling with a checked
guest exit, so these tests do not cover privileged modes or virtual memory.

To reproduce on Linux, install Rust stable, Git, a C preprocessor (`cc`),
and `binutils-riscv64-linux-gnu` on Debian or Ubuntu. From this repository:

```sh
upstream=$(mktemp -d)
git init "$upstream"
git -C "$upstream" fetch --depth=1 https://github.com/riscv-software-src/riscv-tests.git "$(cat tests/riscv/upstream-revision)"
git -C "$upstream" checkout --detach FETCH_HEAD
tests/riscv/run.sh "$upstream"
```

Set `RISCV_PREFIX` if the cross assembler and linker use a different
prefix, and `HOST_CC` to choose a different preprocessor. No RISC-V host,
kernel or C library is needed.

## License

MIT
