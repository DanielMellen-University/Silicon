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
fn spawn_fills_the_free_slots_in_order_and_then_refuses() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "spawn\n"),
        "spawn\nspawned 1 (spin)\n> "
    );
    assert_eq!(
        type_in(&mut machine, "spawn spin\n"),
        "spawn spin\nspawned 2 (spin)\n> "
    );
    type_in(&mut machine, "spawn\n");
    assert_eq!(
        type_in(&mut machine, "spawn\n"),
        "spawn\nno free task slot\n> "
    );
    assert_eq!(
        type_in(&mut machine, "tasks\n"),
        "tasks\ntasks:\n  0 shell running\n  1 spin ready\n  2 spin ready\n  3 spin ready\n> "
    );
    assert!((0..4).all(|id| machine.task_live(id)));
}

#[test]
fn spawn_rejects_an_unknown_kind() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "spawn nap\n"),
        "spawn nap\nusage: spawn spin\n> "
    );
    assert!(!machine.task_live(1));
}

#[test]
fn a_spawned_task_runs_while_the_console_sleeps() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\n");
    assert_eq!(machine.task_count(1), 0);
    assert_eq!(
        type_in(&mut machine, "sleep 4\n"),
        "sleep 4\nslept 4 ticks\n> "
    );
    assert!(machine.task_count(1) > 1_000, "{}", machine.task_count(1));
    assert_eq!(machine.current_task(), 0);
}

#[test]
fn the_task_keeps_counting_across_every_switch() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\n");
    let mut last = 0;
    for _ in 0..8 {
        type_in(&mut machine, "sleep 2\n");
        let now = machine.task_count(1);
        assert!(now > last, "count went from {last} to {now}");
        last = now;
    }
}

#[test]
fn tasks_lists_the_console_alone_after_boot() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "tasks\n"),
        "tasks\ntasks:\n  0 shell running\n> "
    );
}
