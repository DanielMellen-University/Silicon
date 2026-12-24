# Tiny kernel

## Boot and memory map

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

## Serial console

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

## Disk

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
`read failed`. [`tests/kernel_disk.rs`](../tests/kernel_disk.rs) checks the printed bytes against the
disk image, and [`tests/kernel_jit.rs`](../tests/kernel_jit.rs) runs the same commands on both paths
and compares the guest and the disk after every chunk of steps.

## Tasks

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

[`tests/kernel_tasks.rs`](../tests/kernel_tasks.rs) drives this from Rust, and [`tests/kernel_jit.rs`](../tests/kernel_jit.rs)
runs the same task scripts on both paths and compares state after every
chunk of steps.

On a terminal, keys go straight to the kernel and Ctrl-D leaves.
[the recording guide](demo.md) walks through a recorded demo.
`kernel::Machine` does the same from Rust: `send` types bytes, `run`
steps until the kernel waits for input or halts, and `take_output` returns
what it printed. [`tests/kernel_console.rs`](../tests/kernel_console.rs) drives the console this way.

## Boot the kernel on the JIT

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
