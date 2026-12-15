//! Boot Silicon's own kernel on the interpreter and drive its console
//! through the UART, the way a person at a serial terminal would.

use silicon::cpu::Privilege;
use silicon::kernel::{ALIAS, BASE, LINE_MAX, Machine, STEP_BUDGET, Stop, TIMER_INTERVAL};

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

fn label(machine: &Machine, name: &str) -> u64 {
    machine.program().label(name).unwrap()
}

#[test]
fn boots_from_the_elf_entry_and_prints_its_banner() {
    let mut machine = Machine::boot();
    assert_eq!(machine.cpu().pc(), BASE);
    assert_eq!(machine.cpu().privilege(), Privilege::Machine);
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    assert_eq!(
        machine.take_output(),
        format!(
            "Silicon tiny kernel {}\nType help for commands.\n> ",
            silicon::version()
        )
    );
    let stack_top = label(&machine, "stack_top");
    let sp = machine.cpu().reg(2);
    assert!(sp <= stack_top && sp > label(&machine, "stack"));
    assert_eq!(machine.cpu().privilege(), Privilege::Supervisor);
    assert_eq!(machine.cpu().uart.dropped_tx(), 0);
}

#[test]
fn help_lists_every_command() {
    let mut machine = booted();
    let output = type_in(&mut machine, "help\n");
    assert!(output.starts_with("help\ncommands:\n"));
    for command in [
        "help",
        "echo TEXT",
        "uptime",
        "ticks",
        "sleep N",
        "info",
        "trap",
        "fault",
        "vm",
        "protect",
        "disk",
        "read N",
        "cat N",
        "tasks",
        "spawn KIND",
        "yield",
        "trace",
        "halt",
    ] {
        assert!(output.contains(&format!("\n  {command} ")), "{command}");
    }
    assert!(output.ends_with("\n> "));
    assert_eq!(machine.cpu().uart.dropped_tx(), 0);
}

#[test]
fn echo_prints_its_argument_and_unknown_commands_are_reported() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "echo hello, kernel\n"),
        "echo hello, kernel\nhello, kernel\n> "
    );
    assert_eq!(type_in(&mut machine, "echo\n"), "echo\n\n> ");
    assert_eq!(
        type_in(&mut machine, "echoes\n"),
        "echoes\nunknown command: echoes\ntype help for commands\n> "
    );
    assert_eq!(
        type_in(&mut machine, "reboot now\n"),
        "reboot now\nunknown command: reboot now\ntype help for commands\n> "
    );
}

#[test]
fn blank_lines_reprompt_and_leading_spaces_are_skipped() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "\n"), "\n> ");
    assert_eq!(type_in(&mut machine, "   \n"), "   \n> ");
    assert_eq!(type_in(&mut machine, "  echo x\n"), "  echo x\nx\n> ");
}

#[test]
fn backspace_and_delete_erase_typed_bytes() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "echp\x08o hi\n"),
        "echp\x08 \x08o hi\nhi\n> "
    );
    assert_eq!(
        type_in(&mut machine, "\x7f\x7fecho ok\x7f\x7fyes\n"),
        "echo ok\x08 \x08\x08 \x08yes\nyes\n> "
    );
}

#[test]
fn cr_lf_and_crlf_each_end_one_line() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "echo a\r\necho b\recho c\n"),
        "echo a\na\n> echo b\nb\n> echo c\nc\n> "
    );
    assert_eq!(type_in(&mut machine, "\r\n\r\n"), "\n> \n> ");
}

#[test]
fn other_control_bytes_are_ignored() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "ec\x1bho\t z\n"), "echo z\nz\n> ");
}

#[test]
fn long_lines_keep_the_first_line_max_bytes() {
    let mut machine = booted();
    let typed = format!("echo {}", "x".repeat(100));
    let kept = &typed[..LINE_MAX];
    assert_eq!(
        type_in(&mut machine, &format!("{typed}\n")),
        format!("{kept}\n{}\n> ", &kept[5..])
    );
}

#[test]
fn input_can_arrive_in_pieces() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "ec"), "ec");
    assert_eq!(type_in(&mut machine, "ho spl"), "ho spl");
    assert_eq!(type_in(&mut machine, "it\n"), "it\nsplit\n> ");
}

fn uptime(machine: &mut Machine) -> u64 {
    let output = type_in(machine, "uptime\n");
    let ticks = output
        .strip_prefix("uptime\nuptime: ")
        .and_then(|rest| rest.strip_suffix(" ticks\n> "))
        .unwrap_or_else(|| panic!("{output:?}"));
    ticks.parse().unwrap()
}

#[test]
fn uptime_reports_timer_ticks_that_grow() {
    let mut machine = booted();
    let first = uptime(&mut machine);
    assert!(first > 0 && first < machine.cpu().clint.mtime());
    let second = uptime(&mut machine);
    assert!(second > first);
    assert!(second < machine.cpu().clint.mtime());
}

#[test]
fn info_reports_the_trap_vector_stack_and_trap_count() {
    let mut machine = booted();
    let output = type_in(&mut machine, "info\n");
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines[0], "info");
    assert_eq!(lines[1], "mode: supervisor");
    assert_eq!(
        lines[2],
        format!("trap vector: {:#x}", label(&machine, "trap_vector"))
    );
    let sp = u64::from_str_radix(lines[3].strip_prefix("stack pointer: 0x").unwrap(), 16).unwrap();
    assert!(sp > label(&machine, "stack") && sp < label(&machine, "stack_top"));
    assert_eq!(lines[4], "traps taken: 0");
    assert_eq!(lines[5], "tasks live: 1");
    assert_eq!(lines[6], "> ");

    type_in(&mut machine, "trap\n");
    type_in(&mut machine, "fault\n");
    assert!(type_in(&mut machine, "info\n").contains("\ntraps taken: 2\n"));
}

#[test]
fn a_breakpoint_enters_the_trap_handler_and_returns_to_the_console() {
    let mut machine = booted();
    let ebreak = label(&machine, "cmd_trap") + 8;
    assert_eq!(
        type_in(&mut machine, "trap\n"),
        format!(
            "trap\ntrap: breakpoint (cause 3) at {ebreak:#x}, tval {ebreak:#x}\nback from trap\n> "
        )
    );
    assert_eq!(machine.cpu().privilege(), Privilege::Supervisor);
}

#[test]
fn a_load_from_an_unmapped_page_is_a_page_fault_that_is_skipped() {
    let mut machine = booted();
    let load = label(&machine, "cmd_fault") + 12;
    assert_eq!(
        type_in(&mut machine, "fault\n"),
        format!(
            "fault\ntrap: load page fault (cause 13) at {load:#x}, tval 0x8000000\nback from fault\n> "
        )
    );
}

#[test]
fn the_console_keeps_working_after_traps() {
    let mut machine = booted();
    let sp = machine.cpu().reg(2);
    for _ in 0..3 {
        type_in(&mut machine, "trap\n");
        type_in(&mut machine, "fault\n");
        type_in(&mut machine, "protect\n");
    }
    assert_eq!(machine.cpu().reg(2), sp);
    assert_eq!(
        type_in(&mut machine, "echo still here\n"),
        "echo still here\nstill here\n> "
    );
}

#[test]
fn halt_stops_the_kernel_for_good() {
    let mut machine = booted();
    machine.send("halt\necho ignored\n");
    assert_eq!(machine.run(STEP_BUDGET), Stop::Halted);
    assert_eq!(machine.take_output(), "halt\nhalted\n");
    assert_eq!(machine.run(STEP_BUDGET), Stop::Halted);
    assert_eq!(machine.take_output(), "");
}

/// Walk the kernel's Sv39 tables in guest RAM the way the hart does and
/// return the leaf PTE for a virtual address, if it has one.
fn leaf(machine: &Machine, va: u64) -> Option<u64> {
    let memory = &machine.cpu().memory;
    let mut table = label(machine, "page_tables");
    for level in (0..3).rev() {
        let index = (va >> (12 + 9 * level)) & 511;
        let bytes = memory.read(table + index * 8, 8).unwrap();
        let pte = u64::from_le_bytes(bytes.try_into().unwrap());
        if pte & 1 == 0 {
            return None;
        }
        if pte & 0b1110 != 0 {
            return Some(pte);
        }
        table = (pte >> 10) << 12;
    }
    None
}

const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;

#[test]
fn the_console_runs_in_supervisor_mode_on_identity_mapped_pages() {
    let machine = booted();
    assert_eq!(machine.cpu().privilege(), Privilege::Supervisor);
    assert_eq!(leaf(&machine, 0), None);
    assert_eq!(leaf(&machine, 0x0800_0000), None);
    for (name, flags) in [
        ("_start", R | X),
        ("readline", R | X),
        ("line", R | W),
        ("stack_top", R | W),
        ("page_tables", R | W),
    ] {
        let address = label(&machine, name);
        let pte = leaf(&machine, address).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(pte & (R | W | X), flags, "{name}");
        assert_eq!((pte >> 10) << 12, address & !0xfff, "{name}");
    }
    for device in [
        silicon::clint::CLINT_BASE,
        silicon::plic::PLIC_BASE,
        silicon::uart::BASE_ADDRESS,
    ] {
        let pte = leaf(&machine, device).unwrap();
        assert_eq!(pte & (R | W | X), R | W);
        assert_eq!((pte >> 10) << 12, device);
    }
}

#[test]
fn page_faults_leave_the_page_tables_alone() {
    let mut machine = booted();
    let before = leaf(&machine, label(&machine, "line"));
    type_in(
        &mut machine,
        "fault
",
    );
    assert_eq!(leaf(&machine, label(&machine, "line")), before);
    assert_eq!(leaf(&machine, 0x0800_0000), None);
}

fn ticks(machine: &mut Machine) -> u64 {
    let output = type_in(machine, "ticks\n");
    let ticks = output
        .strip_prefix("ticks\ntimer ticks: ")
        .and_then(|rest| rest.strip_suffix("\n> "))
        .unwrap_or_else(|| panic!("{output:?}"));
    ticks.parse().unwrap()
}

#[test]
fn the_kernel_counts_timer_ticks_with_paging_on() {
    let mut machine = booted();
    let start = ticks(&mut machine);
    assert!(start <= machine.ticks());
    assert_eq!(
        type_in(&mut machine, "sleep 5\n"),
        "sleep 5\nslept 5 ticks\n> "
    );
    let after = ticks(&mut machine);
    assert!((start + 5..=start + 6).contains(&after), "{start} {after}");
    assert_eq!(after, machine.ticks());
    assert_eq!(machine.cpu().privilege(), Privilege::Supervisor);
    assert!(leaf(&machine, label(&machine, "ticks")).is_some());
    let clint = &machine.cpu().clint;
    assert!(clint.mtimecmp() > clint.mtime());
}

#[test]
fn ticks_follow_mtime_at_the_timer_interval() {
    let mut machine = booted();
    let (ticks, mtime) = (machine.ticks(), machine.cpu().clint.mtime());
    type_in(
        &mut machine,
        "sleep 40
",
    );
    let ticks = machine.ticks() - ticks;
    let elapsed = machine.cpu().clint.mtime() - mtime;
    assert!(ticks >= 40);
    assert!(elapsed >= (ticks - 1) * TIMER_INTERVAL);
    // Each tick also pays for one handler run on top of the interval.
    assert!(elapsed <= (ticks + 1) * (TIMER_INTERVAL + 200));
}

#[test]
fn sleep_defaults_to_one_tick_and_timer_ticks_are_not_traps() {
    let mut machine = booted();
    let start = machine.ticks();
    assert_eq!(type_in(&mut machine, "sleep\n"), "sleep\nslept 1 ticks\n> ");
    assert!(machine.ticks() > start);
    let output = type_in(&mut machine, "sleep 3\n");
    assert!(!output.contains("trap"), "{output:?}");
    assert!(type_in(&mut machine, "info\n").contains("\ntraps taken: 0\n"));
}

#[test]
fn the_console_stays_responsive_between_ticks() {
    let mut machine = booted();
    for round in 0..5 {
        type_in(&mut machine, "sleep 2\n");
        assert_eq!(
            type_in(&mut machine, &format!("echo round {round}\n")),
            format!("echo round {round}\nround {round}\n> ")
        );
    }
    assert!(machine.ticks() >= 10);
    assert_eq!(machine.cpu().uart.dropped_tx(), 0);
}

fn test_page(machine: &Machine) -> u64 {
    let bytes = machine
        .cpu()
        .memory
        .read(label(machine, "test_page"), 8)
        .unwrap();
    u64::from_le_bytes(bytes.try_into().unwrap())
}

#[test]
fn vm_reads_the_test_page_back_through_its_read_only_alias() {
    let mut machine = booted();
    let page = label(&machine, "test_page");
    let pte = leaf(&machine, ALIAS).unwrap();
    assert_eq!(pte & (R | W | X), R);
    assert_eq!((pte >> 10) << 12, page);
    let satp = 8 << 60 | label(&machine, "page_tables") >> 12;
    for count in 1..=2 {
        assert_eq!(
            type_in(&mut machine, "vm\n"),
            format!(
                "vm\npaging: sv39\nsatp: {satp:#x}\nalias: {ALIAS:#x} -> {page:#x} read-only\n\
                 wrote {count} at {page:#x}, read {count} at {ALIAS:#x}\n> "
            )
        );
        assert_eq!(test_page(&machine), count);
    }
}

#[test]
fn a_store_to_the_read_only_alias_is_a_store_page_fault() {
    let mut machine = booted();
    type_in(&mut machine, "vm\n");
    let store = label(&machine, "cmd_protect") + 16;
    let word = machine.cpu().memory.read(store, 4).unwrap();
    assert_eq!(word[0] & 0x7f, 0x23);
    assert_eq!(
        type_in(&mut machine, "protect\n"),
        format!(
            "protect\ntrap: store page fault (cause 15) at {store:#x}, tval {ALIAS:#x}\nback from protect\n> "
        )
    );
    assert_eq!(test_page(&machine), 1);
    assert!(type_in(&mut machine, "info\n").contains("\ntraps taken: 1\n"));
    assert_eq!(type_in(&mut machine, "echo ok\n"), "echo ok\nok\n> ");
}
