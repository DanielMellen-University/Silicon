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
        without_numbers(&type_in(&mut machine, "tasks\n")),
        "tasks\ntasks:\n  0 shell running runs N count N\n  1 spin ready runs N count N\n  2 spin ready runs N count N\n  3 spin ready runs N count N\n> "
    );
    assert!((0..4).all(|id| machine.task_live(id)));
}

#[test]
fn spawn_rejects_an_unknown_kind() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "spawn nap\n"),
        "spawn nap\nusage: spawn spin|yield\n> "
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
fn every_switch_is_counted_per_task() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\nspawn\n");
    type_in(&mut machine, "sleep 9\n");
    let runs: Vec<u64> = (0..3).map(|id| machine.task_runs(id)).collect();
    // Round robin over three live tasks: each gets about a third of the 9+ ticks.
    for (id, &count) in runs.iter().enumerate() {
        assert!(
            (3..=6).contains(&count),
            "task {id} ran {count} times: {runs:?}"
        );
    }
    let listing = type_in(&mut machine, "tasks\n");
    assert!(
        listing.contains(&format!("runs {} count ", machine.task_runs(1))),
        "{listing}"
    );
}

/// Replace the number after each `key` with `N`.
fn mask(listing: &str, key: &str) -> String {
    listing
        .split(key)
        .enumerate()
        .map(|(index, part)| match index {
            0 => part.to_string(),
            _ => format!("N{}", part.trim_start_matches(|c: char| c.is_ascii_digit())),
        })
        .collect::<Vec<_>>()
        .join(key)
}

/// A listing with its `runs` and `count` numbers replaced by `N`.
fn without_numbers(listing: &str) -> String {
    mask(&mask(listing, "runs "), "count ")
}

#[test]
fn tasks_prints_the_counter_the_task_publishes() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\nsleep 3\n");
    let listing = type_in(&mut machine, "tasks\n");
    let line = listing.lines().find(|l| l.contains(" spin ")).unwrap();
    let printed: u64 = line.rsplit(' ').next().unwrap().parse().unwrap();
    // The spinner keeps counting while the console prints, so what was
    // printed can only be behind the counter's value afterwards.
    assert!(
        printed > 1_000 && printed <= machine.task_count(1),
        "{listing}"
    );
}

/// The task ids a `trace` command printed.
fn trace(machine: &mut Machine) -> Vec<u64> {
    let output = type_in(machine, "trace\n");
    let ids = output
        .strip_prefix("trace\ntrace:")
        .and_then(|rest| rest.strip_suffix("\n> "))
        .unwrap_or_else(|| panic!("{output:?}"));
    ids.split_whitespace()
        .map(|id| id.parse().unwrap())
        .collect()
}

#[test]
fn trace_is_empty_until_the_first_switch() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "trace\n"), "trace\ntrace:\n> ");
    assert_eq!(machine.switches(), 0);
}

#[test]
fn trace_shows_round_robin_order_over_the_live_tasks() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\nspawn\nsleep 12\n");
    let ids = trace(&mut machine);
    assert!(ids.len() >= 6, "{ids:?}");
    assert_eq!(ids.last(), Some(&0), "the console is printing: {ids:?}");
    for pair in ids.windows(2) {
        assert_eq!(pair[1], (pair[0] + 1) % 3, "{ids:?}");
    }
}

#[test]
fn a_yielding_task_counts_once_per_turn_and_a_spinner_once_per_tick() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "spawn yield\n"),
        "spawn yield\nspawned 1 (yield)\n> "
    );
    type_in(&mut machine, "spawn spin\nsleep 12\n");
    let (turns, count) = (machine.task_runs(1), machine.task_count(1));
    assert!(count >= 4, "{count}");
    assert!(turns.abs_diff(count) <= 2, "{turns} turns, {count} counted");
    assert!(
        machine.task_count(2) > 100 * count,
        "{}",
        machine.task_count(2)
    );
}

#[test]
fn kill_stops_a_task_and_frees_its_slot() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\nspawn yield\nsleep 4\n");
    assert_eq!(type_in(&mut machine, "kill 1\n"), "kill 1\nkilled 1\n> ");
    assert!(!machine.task_live(1) && machine.task_live(2));
    let frozen = machine.task_count(1);
    type_in(&mut machine, "sleep 4\n");
    assert_eq!(machine.task_count(1), frozen);
    assert!(machine.task_count(2) > 0);
    let trace = trace(&mut machine);
    assert!(trace.iter().rev().take(4).all(|&id| id != 1), "{trace:?}");
    // The next spawn takes the freed slot and starts counting from zero.
    assert_eq!(
        type_in(&mut machine, "spawn yield\n"),
        "spawn yield\nspawned 1 (yield)\n> "
    );
    assert_eq!(machine.task_count(1), 0);
    type_in(&mut machine, "sleep 4\n");
    assert!(machine.task_count(1) > 0 && machine.task_count(1) < frozen);
}

#[test]
fn kill_refuses_the_console_free_slots_and_bad_numbers() {
    let mut machine = booted();
    type_in(&mut machine, "spawn\n");
    for line in [
        "kill",
        "kill 0",
        "kill 2",
        "kill 9",
        "kill x",
        "kill 99999999999999999999",
    ] {
        assert_eq!(
            type_in(&mut machine, &format!("{line}\n")),
            format!("{line}\nno such task\n> "),
            "{line}"
        );
    }
    assert!(machine.task_live(0) && machine.task_live(1));
}

#[test]
fn info_counts_the_live_tasks() {
    let mut machine = booted();
    assert!(type_in(&mut machine, "info\n").ends_with("\ntasks live: 1\n> "));
    type_in(&mut machine, "spawn\nspawn yield\n");
    assert!(type_in(&mut machine, "info\n").ends_with("\ntasks live: 3\n> "));
    type_in(&mut machine, "kill 2\n");
    assert!(type_in(&mut machine, "info\n").ends_with("\ntasks live: 2\n> "));
}

#[test]
fn traps_report_the_same_address_whatever_the_timer_phase() {
    let address = |text: &str| {
        text.split(" at ")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .to_string()
    };
    let expected = address(&type_in(&mut booted(), "fault\n"));
    // A longer line typed first moves the fault later in the tick.
    for padding in 0..150 {
        let mut machine = booted();
        type_in(&mut machine, "spawn\nspawn yield\n");
        let line = format!("echo {}\nfault\n", "x".repeat(padding));
        let output = type_in(&mut machine, &line);
        let fault = output.split("fault\n").nth(1).unwrap();
        assert_eq!(address(fault), expected, "padding {padding}: {output}");
        assert!(output.ends_with("back from fault\n> "), "{output}");
    }
}

#[test]
fn tasks_lists_the_console_alone_after_boot() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "tasks\n"),
        "tasks\ntasks:\n  0 shell running runs 1 count 0\n> "
    );
}
