//! The kernel boots through the JIT and behaves exactly as it does on the
//! interpreter: same console output, same timer ticks, same machine state.

use silicon::cpu::Privilege;
use silicon::difftest::{Rng, compare_paths, differences};
use silicon::jit::{Exit, Jit};
use silicon::kernel::{Machine, STEP_BUDGET, Stop, TIMER_INTERVAL, boot_cpu};

const NATIVE: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// The kernel booted on the interpreter and on the JIT.
fn pair() -> (Machine, Machine) {
    (Machine::boot(), Machine::boot_jit())
}

/// Fail if the two machines differ in registers, pc, privilege, control
/// registers, `mtime` or RAM.
fn assert_same_state(reference: &Machine, jit: &Machine, context: &str) {
    let found = differences(reference.cpu(), jit.cpu());
    assert!(found.is_empty(), "{context}: {}", found.join("; "));
}

/// Type each line on both machines and require the same output and the
/// same state after every one. Returns what the interpreter printed.
fn run_script(lines: &[&str]) -> Vec<String> {
    let (mut reference, mut jit) = pair();
    for machine in [&mut reference, &mut jit] {
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
        machine.take_output();
    }
    let mut printed = Vec::new();
    for line in lines {
        for machine in [&mut reference, &mut jit] {
            machine.send(format!("{line}\n"));
            assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput, "{line}");
        }
        let (want, got) = (reference.take_output(), jit.take_output());
        assert_eq!(got, want, "output of {line:?}");
        assert_same_state(&reference, &jit, line);
        printed.push(want);
    }
    printed
}

#[test]
fn the_boot_message_is_the_same_on_both_paths() {
    let (mut reference, mut jit) = pair();
    assert_eq!(reference.run(STEP_BUDGET), Stop::WaitingForInput);
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    let expected = format!(
        "Silicon tiny kernel {}\nType help for commands.\n> ",
        silicon::version()
    );
    assert_eq!(reference.take_output(), expected);
    assert_eq!(jit.take_output(), expected);
    assert_eq!(jit.cpu().privilege(), Privilege::Supervisor);
    assert_eq!(jit.cpu().privilege(), reference.cpu().privilege());
    let stats = jit.jit_stats().unwrap();
    assert_eq!(stats.native_steps > 0, NATIVE, "{stats:?}");
    assert_same_state(&reference, &jit, "after boot");
}

#[test]
fn informational_commands_print_the_same_on_both_paths() {
    let printed = run_script(&["help", "echo hello", "uptime", "ticks", "info", "nope"]);
    assert!(printed[0].contains("commands:"));
    assert_eq!(printed[1], "echo hello\nhello\n> ");
    assert!(printed[2].starts_with("uptime\n"));
    assert!(printed[4].contains("mode"), "{}", printed[4]);
    assert!(printed[5].contains("unknown command: nope"));
}

#[test]
fn traps_and_faults_return_to_the_console_on_both_paths() {
    let printed = run_script(&["trap", "fault", "protect", "info", "trap", "info"]);
    assert!(
        printed[0].contains("breakpoint (cause 3)"),
        "{}",
        printed[0]
    );
    assert!(
        printed[1].contains("load page fault (cause 13)"),
        "{}",
        printed[1]
    );
    assert!(
        printed[2].contains("store page fault (cause 15)"),
        "{}",
        printed[2]
    );
    assert!(printed[3].contains("traps taken: 3"), "{}", printed[3]);
    assert!(printed[5].contains("traps taken: 4"), "{}", printed[5]);
}

#[test]
fn task_commands_agree_on_both_paths() {
    let printed = run_script(&[
        "spawn",
        "spawn yield",
        "sleep 6",
        "tasks",
        "trace",
        "yield",
        "info",
        "kill 1",
        "sleep 3",
        "tasks",
        "trace",
    ]);
    assert_eq!(printed[0], "spawn\nspawned 1 (spin)\n> ");
    assert!(printed[3].contains("1 spin ready runs "), "{}", printed[3]);
    assert!(printed[3].contains("2 yield ready runs "), "{}", printed[3]);
    assert!(printed[6].ends_with("tasks live: 3\n> "), "{}", printed[6]);
    assert_eq!(printed[7], "kill 1\nkilled 1\n> ");
    assert!(!printed[9].contains("1 spin"), "{}", printed[9]);
}

#[test]
fn disk_commands_print_the_same_sectors_on_both_paths() {
    let printed = run_script(&[
        "disk", "read 0", "cat 0", "read 1", "read 9", "cat", "read 7", "cat 5", "disk",
    ]);
    assert!(printed[0].ends_with("sectors: 8\n> "), "{}", printed[0]);
    assert!(
        printed[1].contains(" |Silicon demo dis|\n"),
        "{}",
        printed[1]
    );
    assert!(
        printed[2].contains("virtio block driver.\n> "),
        "{}",
        printed[2]
    );
    assert!(printed[3].contains("00f0: f0 f1 f2"), "{}", printed[3]);
    assert!(printed[4].contains("past the end"), "{}", printed[4]);
    assert_eq!(printed[5], "cat\nusage: cat N\n> ");
    assert_eq!(printed[7], "cat 5\nsector 5\n> ");
    assert_eq!(printed[0], printed[8]);
}

#[test]
fn paging_commands_agree_on_both_paths() {
    let printed = run_script(&["vm", "vm", "protect", "vm"]);
    assert!(printed[0].contains("paging: sv39"), "{}", printed[0]);
    assert!(printed[0].contains("wrote 1"), "{}", printed[0]);
    assert!(printed[1].contains("wrote 2"), "{}", printed[1]);
    assert!(printed[2].contains("store page fault"), "{}", printed[2]);
}

#[test]
fn sleep_waits_for_the_same_ticks_on_both_paths() {
    let printed = run_script(&["sleep", "sleep 3", "ticks", "uptime", "sleep 2", "ticks"]);
    assert_ne!(printed[2], printed[5]);
    assert_ne!(printed[3], "");
}

#[test]
fn halt_stops_both_paths_at_the_same_state() {
    let (mut reference, mut jit) = pair();
    for machine in [&mut reference, &mut jit] {
        machine.send("sleep 2\nhalt\n");
    }
    assert_eq!(reference.run(STEP_BUDGET), Stop::Halted);
    assert_eq!(jit.run(STEP_BUDGET), Stop::Halted);
    let (want, got) = (reference.take_output(), jit.take_output());
    assert!(want.ends_with("halted\n"), "{want}");
    assert_eq!(got, want);
    assert_same_state(&reference, &jit, "halted");
    assert_eq!(jit.run(1000), Stop::Halted);
    assert_eq!(reference.run(1000), Stop::Halted);
    assert_same_state(&reference, &jit, "still halted");
}

#[test]
fn keys_typed_one_at_a_time_give_the_same_run() {
    let (mut reference, mut jit) = pair();
    let typed = "echo hi\n\u{8}\u{7f}sleep 1\nuptime\n";
    let (mut want, mut got) = (String::new(), String::new());
    for byte in typed.bytes() {
        for machine in [&mut reference, &mut jit] {
            machine.send([byte]);
            assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
        }
        want += &reference.take_output();
        got += &jit.take_output();
    }
    assert_eq!(got, want);
    assert_same_state(&reference, &jit, "after typing");
}

#[test]
fn difftest_finds_no_difference_while_the_kernel_idles_through_ticks() {
    let steps = 14 * TIMER_INTERVAL;
    for seed in 1..=4 {
        let report = compare_paths("kernel idle", seed, steps, 1500, &boot_cpu)
            .unwrap_or_else(|mismatch| panic!("{mismatch}"));
        assert_eq!(report.steps, steps);
        assert_eq!(report.jit.native_steps > 0, NATIVE, "{:?}", report.jit);
    }
}

/// Run the kernel on both paths in chunks of `chunk` steps, typing each
/// line of `script` into both UARTs when the run reaches its step count,
/// and compare everything after every chunk. Returns the UART output.
fn lockstep(script: &[(u64, &str)], total: u64, chunk: u64, mut jit: Jit) -> String {
    let (mut reference, mut cpu) = (boot_cpu(), boot_cpu());
    let (mut want, mut got) = (Vec::new(), Vec::new());
    for start in (0..total).step_by(chunk as usize) {
        for (at, text) in script {
            if (start..start + chunk).contains(at) {
                // A full receive FIFO drops the rest, on both paths alike.
                let accepted = reference.uart.push_input_bytes(text.as_bytes());
                assert_eq!(cpu.uart.push_input_bytes(text.as_bytes()), accepted);
            }
        }
        for _ in 0..chunk {
            reference.step_hart();
        }
        jit.run(&mut cpu, chunk);
        want.extend(reference.uart.drain_output());
        got.extend(cpu.uart.drain_output());
        let found = differences(&reference, &cpu);
        assert!(
            found.is_empty(),
            "step {}: {}",
            start + chunk,
            found.join("; ")
        );
        let disk = |cpu: &silicon::cpu::Cpu| {
            let disk = cpu.disk.as_ref().unwrap();
            (disk.read_count(), disk.status(), disk.interrupt_status())
        };
        assert_eq!(
            disk(&cpu),
            disk(&reference),
            "disk at step {}",
            start + chunk
        );
        assert_eq!(got, want, "step {}", start + chunk);
    }
    String::from_utf8(want).unwrap()
}

#[test]
fn commands_typed_at_fixed_steps_leave_both_paths_in_the_same_state() {
    let script = [
        (40_000, "info\n"),
        (60_000, "sleep 2\n"),
        (120_000, "trap\n"),
        (130_000, "fault\n"),
        (140_000, "vm\n"),
    ];
    let output = lockstep(&script, 180_000, 997, Jit::new());
    assert!(output.contains("traps taken: 0"), "{output}");
    assert!(output.contains("back from fault"), "{output}");
    assert!(output.contains("wrote 1"), "{output}");
}

#[test]
fn tasks_switching_mid_run_leave_both_paths_in_the_same_state() {
    let script = [
        (40_000, "spawn\n"),
        (80_000, "spawn yield\n"),
        (120_000, "tasks\n"),
        (160_000, "yield\n"),
        (200_000, "trace\n"),
        (240_000, "kill 1\n"),
        (280_000, "fault\n"),
        (320_000, "tasks\n"),
    ];
    for chunk in [499, 997, 4_001] {
        let output = lockstep(&script, 400_000, chunk, Jit::new());
        assert!(output.contains("spawned 2 (yield)"), "{output}");
        assert!(output.contains("killed 1"), "{output}");
        assert!(output.contains("back from fault"), "{output}");
    }
}

#[test]
fn disk_reads_mid_run_leave_both_paths_and_both_disks_in_the_same_state() {
    let script = [
        (40_000, "disk\n"),
        (80_000, "read 1\n"),
        (200_000, "cat 0\n"),
        (260_000, "read 7\n"),
        (380_000, "read 99\n"),
        (440_000, "cat 3\n"),
    ];
    // The UART holds sixteen bytes until the host drains it after a chunk,
    // so the long dumps need short chunks to finish in the step budget.
    for chunk in [251, 499] {
        let output = lockstep(&script, 520_000, chunk, Jit::new());
        assert!(output.contains("sectors: 8"), "{output}");
        assert!(output.contains("0000: 00 01 02 03"), "{output}");
        assert!(output.contains("past the end"), "{output}");
        assert!(output.contains("sector 3\n"), "{output}");
    }
}

#[test]
fn each_timer_interrupt_lands_on_the_same_step() {
    let handler = silicon::kernel::program().label("machine_trap").unwrap();
    let mut reference = boot_cpu();
    let mut entries = Vec::new();
    for step in 1..=14 * TIMER_INTERVAL {
        reference.step_hart();
        if reference.pc() == handler {
            entries.push(step);
        }
    }
    assert!(entries.len() >= 3, "{entries:?}");
    for entry in entries {
        let mut cpu = boot_cpu();
        let mut jit = Jit::new();
        jit.run(&mut cpu, entry - 1);
        assert_ne!(cpu.pc(), handler, "step {}", entry - 1);
        jit.run(&mut cpu, 1);
        assert_eq!(cpu.pc(), handler, "step {entry}");
        assert_eq!(cpu.csr(0x342), Some(1 << 63 | 7), "mcause at step {entry}");
    }
}

const COMMANDS: [&str; 22] = [
    "help\n",
    "echo seeded\n",
    "uptime\n",
    "ticks\n",
    "info\n",
    "sleep 1\n",
    "trap\n",
    "fault\n",
    "vm\n",
    "protect\n",
    "spawn\n",
    "spawn yield\n",
    "tasks\n",
    "trace\n",
    "yield\n",
    "kill 1\n",
    "disk\n",
    "read 1\n",
    "cat 0\n",
    "read 99\n",
    "echp\u{8}o x\n",
    "nope\n",
];

#[test]
fn seeded_command_scripts_agree_on_both_paths() {
    for seed in 1..=40 {
        let mut rng = Rng::new(seed);
        let mut at = 30_000;
        let mut script = Vec::new();
        for _ in 0..5 {
            at += 4_000 + u64::from(rng.below(30_000));
            script.push((at, rng.pick(&COMMANDS)));
        }
        let chunk = 100 + u64::from(rng.below(1500));
        let output = lockstep(&script, at + 40_000, chunk, Jit::new());
        assert!(output.starts_with("Silicon tiny kernel"), "seed {seed}");
    }
}

#[test]
fn single_steps_around_each_timer_interrupt_agree() {
    let handler = silicon::kernel::program().label("machine_trap").unwrap();
    let mut probe = boot_cpu();
    let mut entries = Vec::new();
    for step in 1..=12 * TIMER_INTERVAL {
        probe.step_hart();
        if probe.pc() == handler {
            entries.push(step);
        }
    }
    assert!(entries.len() >= 2, "{entries:?}");
    for entry in entries {
        let (mut reference, mut cpu) = (boot_cpu(), boot_cpu());
        let mut jit = Jit::new();
        let start = entry - 40;
        for _ in 0..start {
            reference.step_hart();
        }
        jit.run(&mut cpu, start);
        for step in start..entry + 40 {
            reference.step_hart();
            jit.run(&mut cpu, 1);
            let found = differences(&reference, &cpu);
            assert!(found.is_empty(), "step {}: {}", step + 1, found.join("; "));
        }
    }
}

#[test]
fn spinning_tasks_run_native_on_the_jit() {
    if !NATIVE {
        return;
    }
    let mut jit = Machine::boot_jit();
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    jit.send("spawn\nspawn yield\nsleep 10\n");
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    assert!(jit.task_count(1) > 1_000 && jit.task_count(2) > 0);
    let stats = jit.jit_stats().unwrap();
    assert!(stats.native_share() > 0.9, "{stats:?}");
    assert!(jit.switches() >= 10, "{}", jit.switches());
}

#[test]
fn disk_reads_run_native_and_reach_the_device_through_exits() {
    if !NATIVE {
        return;
    }
    let mut jit = Machine::boot_jit();
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    let before = jit.jit_stats().unwrap().exits(Exit::Device);
    jit.send("read 1\nread 2\ncat 0\n");
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    let stats = jit.jit_stats().unwrap();
    assert_eq!(jit.cpu().disk.as_ref().unwrap().read_count(), 3);
    // Every UART and virtio register access leaves native code.
    assert!(stats.exits(Exit::Device) - before > 3 * 15, "{stats:?}");
    assert!(stats.native_share() > 0.8, "{stats:?}");
}

#[test]
fn the_kernel_mostly_runs_native_and_leaves_native_code_for_traps_and_devices() {
    if !NATIVE {
        return;
    }
    let mut jit = Machine::boot_jit();
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    jit.send("sleep 3\ntrap\nfault\nvm\n");
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    let stats = jit.jit_stats().unwrap();
    assert!(stats.native_share() > 0.9, "{stats:?}");
    assert!(stats.exits(Exit::Device) > 100, "{stats:?}");
    assert!(stats.exits(Exit::Unsupported) > 20, "{stats:?}");
    assert_eq!(stats.exits(Exit::Fault), 1, "{stats:?}");
    assert!(stats.hit_rate() > 0.95, "{stats:?}");
    assert!(stats.trap_exits() > 0, "{stats:?}");
    assert!(stats.flushes > 0, "{stats:?}");
    assert!(
        jit.jit_stats().is_some() && stats.translated > 20,
        "{stats:?}"
    );
}

#[test]
fn a_tiny_block_cache_keeps_the_kernel_exact() {
    let script = [
        (40_000, "sleep 2\n"),
        (90_000, "vm\n"),
        (110_000, "fault\n"),
    ];
    for capacity in [1, 3, 17] {
        let jit = Jit::with_capacity(capacity);
        let output = lockstep(&script, 140_000, 1013, jit);
        assert!(output.contains("slept 2 ticks"), "capacity {capacity}");
    }
}

#[test]
fn small_step_budgets_stop_both_paths_in_the_same_place() {
    let (mut reference, mut jit) = pair();
    reference.send("sleep 6\nuptime\n");
    jit.send("sleep 6\nuptime\n");
    let mut rng = Rng::new(7);
    let mut total = 0;
    while total < 60_000 {
        let budget = 1 + u64::from(rng.below(700));
        let want = reference.run(budget);
        assert_eq!(jit.run(budget), want, "after {total} steps");
        total += budget;
        assert_same_state(&reference, &jit, &format!("after {total} steps"));
    }
    assert_eq!(jit.take_output(), reference.take_output());
}

#[test]
fn the_same_ticks_are_counted_after_a_fixed_number_of_steps() {
    let (mut reference, mut jit) = pair();
    for machine in [&mut reference, &mut jit] {
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
        machine.send("sleep 12\n");
    }
    let steps = 5 * TIMER_INTERVAL + 321;
    assert_eq!(reference.run(steps), Stop::StepLimit);
    assert_eq!(jit.run(steps), Stop::StepLimit);
    assert!(reference.ticks() >= 4, "{} ticks", reference.ticks());
    assert_eq!(jit.ticks(), reference.ticks());
    assert_same_state(&reference, &jit, "five ticks in");
    assert_eq!(reference.run(STEP_BUDGET), Stop::WaitingForInput);
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    assert!(reference.ticks() >= 12, "{} ticks", reference.ticks());
    assert_eq!(jit.ticks(), reference.ticks());
    assert_eq!(jit.take_output(), reference.take_output());
    assert_same_state(&reference, &jit, "twelve ticks in");
}
