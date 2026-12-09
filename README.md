# Silicon

**Status: in development.**

Silicon is a program written in Rust that pretends to be a 64-bit RISC-V computer, with a CPU, memory with page tables, a timer, interrupts, a serial port and a disk. It boots a small operating system kernel written for it from scratch. It runs code two ways: a simple interpreter and a JIT that turns RISC-V code into x86-64 machine code as it runs.

- [DESIGN.md](DESIGN.md) explains the locked decisions, the safety net and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features to build.

## Build and test

```sh
cargo build
cargo test
```

## License

MIT
