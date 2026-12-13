//! Boot Silicon's own kernel on the interpreter and drive its console
//! through the UART, the way a person at a serial terminal would.

use silicon::cpu::Privilege;
use silicon::kernel::{BASE, Machine, STEP_BUDGET, Stop};

fn label(machine: &Machine, name: &str) -> u64 {
    machine.program().label(name).unwrap()
}

#[test]
fn boots_from_the_elf_entry_and_prints_its_banner() {
    let mut machine = Machine::boot();
    assert_eq!(machine.cpu().pc(), BASE);
    assert_eq!(machine.cpu().privilege(), Privilege::Machine);
    assert_eq!(machine.run(STEP_BUDGET), Stop::Halted);
    assert_eq!(
        machine.take_output(),
        format!("Silicon tiny kernel {}\n", silicon::version())
    );
    let stack_top = label(&machine, "stack_top");
    let sp = machine.cpu().reg(2);
    assert!(sp <= stack_top && sp > label(&machine, "stack"));
    assert_eq!(machine.cpu().privilege(), Privilege::Machine);
    assert_eq!(machine.cpu().uart.dropped_tx(), 0);
}
