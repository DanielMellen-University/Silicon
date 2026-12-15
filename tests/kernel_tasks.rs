//! The kernel's tasks: a console task plus up to three more that the
//! timer and `yield` switch between.

use silicon::kernel::{Machine, STEP_BUDGET, Stop};

fn booted() -> Machine {
    let mut machine = Machine::boot();
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output();
    machine
}

/// Type bytes and return what the kernel printed until it next waits.
fn type_in(machine: &mut Machine, input: &str) -> String {
    machine.send(input);
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output()
}

#[test]
fn yield_with_no_other_task_returns_to_the_prompt() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "yield\n"), "yield\nyielded\n> ");
    assert!(!machine.cpu().clint.software_pending());
    assert_eq!(machine.current_task(), 0);
    assert!(type_in(&mut machine, "info\n").contains("\ntraps taken: 0\n"));
}

#[test]
fn tasks_lists_the_console_alone_after_boot() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "tasks\n"),
        "tasks\ntasks:\n  0 shell running\n> "
    );
}
