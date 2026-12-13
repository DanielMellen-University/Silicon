//! A JIT that translates RISC-V basic blocks into x86-64 machine code.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod exec;
pub mod x86;
