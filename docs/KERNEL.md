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
