//! Silicon is a RISC-V RV64 emulator written in Rust.
//!
//! The crate is a skeleton for now. See `DESIGN.md`, `ROADMAP.md` and
//! `BACKLOG.md` for the plan.

pub mod cpu;
pub mod elf;
pub mod memory;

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
