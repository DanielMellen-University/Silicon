//! Guest-level CLINT/PLIC tests: interrupts reaching the hart.

use silicon::clint::CLINT_BASE;
use silicon::cpu::{Cpu, HartStep, Privilege};
use silicon::plic::PLIC_BASE;

fn emit(cpu: &mut Cpu, address: u64, instruction: u32) {
    cpu.memory
        .write(address, &instruction.to_le_bytes())
        .unwrap();
}

fn csr(csr: u32, op: u32, source: u32, destination: u32) -> u32 {
    csr << 20 | source << 15 | op << 12 | destination << 7 | 0x73
}

/// Hart with mtvec at 256, the given mie bits, and mstatus.MIE set,
/// running nops from 0. Setup instructions are already retired.
fn armed_hart(mie: u64) -> Cpu {
    let mut cpu = Cpu::new(1024, 0);
    cpu.set_reg(1, 256);
    cpu.set_reg(2, mie);
    cpu.set_reg(3, 1 << 3); // mstatus.MIE
    emit(&mut cpu, 0, csr(0x305, 1, 1, 0)); // csrw mtvec, x1
    emit(&mut cpu, 4, csr(0x304, 1, 2, 0)); // csrw mie, x2
    emit(&mut cpu, 8, csr(0x300, 1, 3, 0)); // csrw mstatus, x3
    for address in (12..256).step_by(4) {
        emit(&mut cpu, address, 0x0000_0013); // nop
    }
    for _ in 0..3 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
    cpu
}

#[test]
fn timer_interrupt_fires_at_mtimecmp_and_returns() {
    let mut cpu = armed_hart(1 << 7); // MTIE
    // Guest programs mtimecmp = mtime + 20 through CLINT MMIO.
    let deadline = cpu.clint.mtime() + 20;
    cpu.set_reg(4, deadline);
    emit(&mut cpu, 12, 0x0200_42b7); // lui x5, 0x2004 -> CLINT_BASE + 0x4000
    emit(&mut cpu, 16, 0x0042_b023); // sd x4, 0(x5)
    // Handler: record mcause in x6, push mtimecmp far out, return.
    emit(&mut cpu, 256, csr(0x342, 2, 0, 6)); // csrr x6, mcause
    emit(&mut cpu, 260, 0x0200_42b7); // lui x5, 0x2004
    emit(&mut cpu, 264, 0x1000_03b7); // lui x7, 0x10000
    emit(&mut cpu, 268, 0x0072_b023); // sd x7, 0(x5)
    emit(&mut cpu, 272, 0x3020_0073); // mret

    let mut took = None;
    for _ in 0..100 {
        if let step @ HartStep::TookInterrupt { .. } = cpu.step_hart() {
            took = Some(step);
            break;
        }
    }
    assert_eq!(
        took,
        Some(HartStep::TookInterrupt {
            from: Privilege::Machine,
            to: Privilege::Machine,
            cause: 7
        })
    );
    assert_eq!(cpu.pc(), 256);
    assert!(cpu.clint.mtime() >= deadline);
    for _ in 0..5 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
    assert_eq!(cpu.reg(6), (1 << 63) | 7);
    // Back in the nop sled, and no second timer interrupt.
    for _ in 0..10 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
}

#[test]
fn external_interrupt_routes_through_plic_claim_and_complete() {
    let mut cpu = armed_hart(1 << 11); // MEIE
    // Source 9, priority 3, enabled for machine context.
    assert!(cpu.plic.write(4 * 9, 4, 3));
    assert!(cpu.plic.write(0x2000, 4, 1 << 9));
    // Handler: claim into x6, complete it, record mcause in x7, return.
    emit(&mut cpu, 256, 0x0c20_02b7); // lui x5, 0xc200 -> PLIC claim window
    emit(&mut cpu, 260, 0x0042_a303); // lw x6, 4(x5)
    emit(&mut cpu, 264, csr(0x342, 2, 0, 7)); // csrr x7, mcause
    emit(&mut cpu, 268, 0x0062_a223); // sw x6, 4(x5) complete
    emit(&mut cpu, 272, 0x3020_0073); // mret

    cpu.plic.raise(9);
    assert_eq!(
        cpu.step_hart(),
        HartStep::TookInterrupt {
            from: Privilege::Machine,
            to: Privilege::Machine,
            cause: 11
        }
    );
    assert_eq!(cpu.pc(), 256);
    assert_eq!(cpu.step_hart(), HartStep::Retired); // lui
    assert_eq!(cpu.step_hart(), HartStep::Retired); // claim load
    assert_eq!(cpu.reg(6), 9);
    cpu.plic.lower(9);
    for _ in 0..3 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
    assert_eq!(cpu.reg(7), (1 << 63) | 11);
    for _ in 0..10 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
}

#[test]
fn software_interrupt_and_mie_gating() {
    // MTIE only: a pending software interrupt must not be taken.
    let mut cpu = armed_hart(1 << 7);
    assert!(cpu.clint.write(0, 4, 1)); // msip
    for _ in 0..5 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
    // Enable MSIE through the CSR and it is taken at once.
    cpu.set_reg(2, 1 << 3);
    let pc = cpu.pc();
    emit(&mut cpu, pc, csr(0x304, 1, 2, 0));
    assert_eq!(cpu.step_hart(), HartStep::Retired);
    assert_eq!(
        cpu.step_hart(),
        HartStep::TookInterrupt {
            from: Privilege::Machine,
            to: Privilege::Machine,
            cause: 3
        }
    );
    assert_eq!(CLINT_BASE, 0x0200_0000);
    assert_eq!(PLIC_BASE, 0x0c00_0000);
}

#[test]
fn external_beats_timer_and_vectored_mtvec_offsets_by_cause() {
    let mut cpu = Cpu::new(1024, 0);
    cpu.set_reg(1, 257); // mtvec BASE 256, vectored mode
    cpu.set_reg(2, (1 << 11) | (1 << 7));
    cpu.set_reg(3, 1 << 3);
    emit(&mut cpu, 0, csr(0x305, 1, 1, 0));
    emit(&mut cpu, 4, csr(0x304, 1, 2, 0));
    emit(&mut cpu, 8, csr(0x300, 1, 3, 0));
    emit(&mut cpu, 12, 0x0000_0013);
    for _ in 0..3 {
        assert_eq!(cpu.step_hart(), HartStep::Retired);
    }
    assert!(cpu.clint.write(0x4000, 8, 0)); // timer already due
    assert!(cpu.plic.write(4 * 2, 4, 1));
    assert!(cpu.plic.write(0x2000, 4, 1 << 2));
    cpu.plic.raise(2);
    assert_eq!(
        cpu.step_hart(),
        HartStep::TookInterrupt {
            from: Privilege::Machine,
            to: Privilege::Machine,
            cause: 11
        }
    );
    assert_eq!(cpu.pc(), 256 + 4 * 11);
}

#[test]
fn mip_reflects_device_lines_and_mie_is_writable() {
    let mut cpu = armed_hart(0); // nothing enabled: no interrupt taken
    assert!(cpu.clint.write(0x4000, 8, 0));
    cpu.set_reg(2, 0);
    let pc = cpu.pc();
    emit(&mut cpu, pc, csr(0x344, 2, 0, 6)); // csrr x6, mip
    emit(&mut cpu, pc + 4, csr(0x304, 2, 0, 7)); // csrr x7, mie
    assert_eq!(cpu.step_hart(), HartStep::Retired);
    assert_eq!(cpu.step_hart(), HartStep::Retired);
    assert_eq!(cpu.reg(6) & (1 << 7), 1 << 7); // MTIP visible in mip
    assert_eq!(cpu.reg(7), 0);
}

#[test]
fn supervisor_context_enable_drives_seip_not_meip() {
    let mut cpu = armed_hart((1 << 11) | (1 << 9)); // MEIE | SEIE
    assert!(cpu.plic.write(4 * 4, 4, 2));
    assert!(cpu.plic.write(0x2000 + 0x80, 4, 1 << 4)); // context 1 only
    cpu.plic.raise(4);
    assert_eq!(
        cpu.step_hart(),
        HartStep::TookInterrupt {
            from: Privilege::Machine,
            to: Privilege::Machine,
            cause: 9
        }
    );
}
