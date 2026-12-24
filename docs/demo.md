# Demo recording

How to record a short demo of Silicon: the tests, the kernel shell, tasks,
the disk and the JIT. Everything below was run on x86-64 Linux with Rust
stable. Output that depends on timing, such as task counters and trace
order, can differ from run to run.

## Short session shown in the README

The screenshot and [terminal cast](silicon-guest-demo.cast) record the bundled guest on the JIT on x86-64 Linux. The input is synthetic and uses the built-in demo disk only.

```sh
printf 'disk\ncat 0\nsleep 3\nticks\nhalt\n' | cargo run --quiet --release --example kernel -- --jit --stats
```

The terminal capture used the same commands interactively. The JIT counts describe execution in that session, not a speed benchmark.

## Before recording

```sh
git clone https://github.com/DanielMellen-University/Silicon.git
cd Silicon
cargo build --release --examples
```

Use a terminal of about 100 columns by 40 rows so the hex dumps fit on one
line each.

## Scripted run

This pipes a fixed script into the kernel, so the output is repeatable and
needs no typing:

```sh
printf 'help\ndisk\ncat 0\nread 1\nspawn\nspawn yield\nsleep 6\ntasks\ntrace\nkill 1\nvm\nprotect\nhalt\n' \
  | cargo run --release --example kernel
```

Expected output, shortened where `help` and `read 1` print long lists:

```text
Silicon tiny kernel 1.0.0
Type help for commands.
> help
commands:
  help        show this list
  ...
  halt        stop the kernel
> disk
disk: virtio block device
features: 0x40
sectors: 8
> cat 0
Silicon demo disk
This sector was read by the kernel's virtio block driver.
> read 1
sector 1:
0000: 00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f |................|
...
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
> kill 1
killed 1
> vm
paging: sv39
satp: 0x8000000000000004
alias: 0x2000000000 -> 0xb000 read-only
wrote 1 at 0xb000, read 1 at 0x2000000000
> protect
trap: store page fault (cause 15) at 0x2210, tval 0x2000000000
back from protect
> halt
halted
```

The same script on the JIT prints the same bytes. `--stats` adds one line
on standard error:

```sh
printf 'help\ndisk\ncat 0\nread 1\nspawn\nspawn yield\nsleep 6\ntasks\ntrace\nkill 1\nvm\nprotect\nhalt\n' \
  | cargo run --release --example kernel -- --jit --stats
```

```text
jit: 130197 native steps, 8264 interpreted, 94.0% native, 489 blocks, 99.2% cache hits
```

## Interactive run

```sh
cargo run --release --example kernel
```

Keys go straight to the kernel. Type commands one at a time, for example
`disk`, `cat 0`, `spawn`, `sleep 3`, `tasks`, then `halt`. Ctrl-D leaves.

## Checking the two paths agree

```sh
cargo run --release --example difftest -- 1 50
```

This runs 50 random guests on the interpreter and the JIT and reports any
difference. The differential tests in `cargo test` do the same for 200
seeds in each of four modes.

## Suggested order

1. `cargo test` and let the summary lines scroll by.
2. The scripted run on the interpreter.
3. The same script on the JIT, and point at the stats line.
4. `cargo run --release --example jit-bench` for the speed table.

## Recording with asciinema

```sh
asciinema rec demo.cast
# run the commands above, then type exit
asciinema play demo.cast
```

Keep captures local unless you mean to publish them. Convert one to a GIF locally with `agg demo.cast demo.gif`.

## Recording with a terminal recorder

Any screen recorder works. Start it, run the commands in the order above,
and stop it. Keep each command on screen for a few seconds so the output
can be read.
