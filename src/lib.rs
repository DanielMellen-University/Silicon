//! Silicon is a RISC-V RV64 emulator written in Rust.
//!
//! The reference CPU runs RV64I and M instructions in machine, supervisor
//! and user mode against checked flat RAM, with Sv39 paging, CLINT and
//! PLIC interrupt devices, a UART and an optional virtio disk. Use
//! [`cpu::Cpu::from_elf`] for static ELF executables. [`kernel`] holds
//! Silicon's own tiny kernel and a runner that boots it. [`jit`] runs
//! straight-line blocks as native x86-64 code with the same results, and
//! [`difftest`] checks that claim by running guests on both paths.
//!
//! ```
//! use silicon::cpu::Cpu;
//!
//! let mut cpu = Cpu::new(64, 0);
//! cpu.memory.write(0, &0x02a0_0093_u32.to_le_bytes()).unwrap(); // addi x1, x0, 42
//! cpu.step().unwrap();
//! assert_eq!(cpu.reg(1), 42);
//! assert_eq!(cpu.pc(), 4);
//! ```

pub mod asm;
pub mod clint;
pub mod cpu;
pub mod difftest;
pub mod elf;
pub mod jit;
pub mod kernel;
pub mod memory;
pub mod plic;
pub mod uart;
pub mod virtio_blk;

/// Returns the crate version from `Cargo.toml`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
