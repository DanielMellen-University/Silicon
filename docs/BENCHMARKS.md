# Benchmarks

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

Previously measured on an Intel Xeon processor with 8 logical CPUs, Debian 13,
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
