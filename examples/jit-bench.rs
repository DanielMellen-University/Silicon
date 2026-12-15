//! Time the interpreter against the JIT on a compute loop, a
//! memory-heavy sieve and the kernel boot, and report how well the block
//! cache did. Each workload runs REPEATS times on each path and the
//! median is reported.
//!
//! cargo run --release --example jit-bench [ITERATIONS] [REPEATS]

use std::{env, time::Instant};

use silicon::asm::{Assembler, reg::*};
use silicon::cpu::Cpu;
use silicon::jit::{Exit, Jit, Stats};
use silicon::kernel;

const BASE: u64 = 0x1000;
const SIEVE: u64 = 0x10000;
const SIEVE_SIZE: i64 = 65536;

fn hash_loop(iterations: i64) -> Vec<u8> {
    let mut a = Assembler::new(BASE);
    a.li(T0, iterations);
    a.li(A0, 0x2545_f491);
    a.label("loop");
    a.slli(T1, A0, 13);
    a.xor(A0, A0, T1);
    a.srli(T1, A0, 7);
    a.xor(A0, A0, T1);
    a.slli(T1, A0, 17);
    a.xor(A0, A0, T1);
    a.mul(T2, A0, T0);
    a.add(A1, A1, T2);
    a.addi(T0, T0, -1);
    a.addi(A2, A2, 1);
    a.bnez(T0, "loop");
    a.label("done");
    a.j("done");
    a.finish().unwrap().bytes
}

/// Sieve of Eratosthenes over 64 KiB, `rounds` times; a0 ends with the
/// number of primes below 65536.
fn sieve(rounds: i64) -> Vec<u8> {
    let mut a = Assembler::new(BASE);
    a.li(S3, rounds);
    a.li(T5, 1);
    a.li(S1, SIEVE as i64 + SIEVE_SIZE);
    a.label("round");
    a.li(S0, SIEVE as i64);
    a.label("clear");
    a.sd(ZERO, 0, S0);
    a.addi(S0, S0, 8);
    a.bltu(S0, S1, "clear");
    a.li(T0, 2);
    a.li(T2, SIEVE_SIZE);
    a.label("outer");
    a.mul(T1, T0, T0);
    a.bgeu(T1, T2, "count");
    a.li(S0, SIEVE as i64);
    a.add(T3, S0, T0);
    a.lbu(T4, 0, T3);
    a.bnez(T4, "next");
    a.add(T3, S0, T1);
    a.label("mark");
    a.sb(T5, 0, T3);
    a.add(T3, T3, T0);
    a.bltu(T3, S1, "mark");
    a.label("next");
    a.addi(T0, T0, 1);
    a.j("outer");
    a.label("count");
    a.li(S0, SIEVE as i64 + 2);
    a.li(A0, 0);
    a.label("tally");
    a.lbu(T4, 0, S0);
    a.xori(T4, T4, 1);
    a.add(A0, A0, T4);
    a.addi(S0, S0, 1);
    a.bltu(S0, S1, "tally");
    a.addi(S3, S3, -1);
    a.bnez(S3, "round");
    a.label("done");
    a.j("done");
    a.finish().unwrap().bytes
}

fn same(reference: &Cpu, cpu: &Cpu) -> bool {
    (0..32).all(|r| reference.reg(r) == cpu.reg(r))
        && reference.pc() == cpu.pc()
        && reference.clint.mtime() == cpu.clint.mtime()
}

/// Run `steps` on both paths from two fresh harts and print the result.
/// CPU model, core count, operating system and profile of this run.
fn host() -> String {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let field = |key: &str| {
        cpuinfo
            .lines()
            .find(|line| line.starts_with(key))
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| value.trim().to_owned())
    };
    let model = field("model name").unwrap_or_else(|| "unknown CPU".to_owned());
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    format!(
        "host: {model}, {cpus} logical CPUs, {} {}, {profile} build",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// The median of `samples`, which is not empty.
fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

/// Seconds for one interpreter run of `steps`, draining UART output.
fn time_interpreter(steps: u64, make: &impl Fn() -> Cpu) -> f64 {
    let mut reference = make();
    let start = Instant::now();
    for _ in 0..steps {
        reference.step_hart();
        reference.uart.drain_output();
    }
    start.elapsed().as_secs_f64()
}

/// Seconds for one JIT run of `steps`, draining UART output as it goes.
fn time_jit(steps: u64, make: &impl Fn() -> Cpu) -> (f64, Jit) {
    let mut cpu = make();
    let mut jit = Jit::new();
    let start = Instant::now();
    let mut left = steps;
    while left > 0 {
        let chunk = left.min(100_000);
        jit.run(&mut cpu, chunk);
        cpu.uart.drain_output();
        left -= chunk;
    }
    (start.elapsed().as_secs_f64(), jit)
}

/// One line of the summary table.
struct Row {
    name: String,
    steps: u64,
    interpreter: f64,
    jit: f64,
    native: f64,
}

fn compare(name: &str, steps: u64, repeats: usize, rows: &mut Vec<Row>, make: impl Fn() -> Cpu) {
    let interpreter_samples: Vec<f64> = (0..repeats)
        .map(|_| time_interpreter(steps, &make))
        .collect();
    let jit_samples: Vec<f64> = (0..repeats).map(|_| time_jit(steps, &make).0).collect();
    let interpreted = median(interpreter_samples.clone());
    let jitted = median(jit_samples.clone());
    let jit = time_jit(steps, &make).1;
    let mut reference = make();
    for _ in 0..steps {
        reference.step_hart();
    }
    let mut cpu = make();
    Jit::new().run(&mut cpu, steps);

    let mips = |seconds: f64| steps as f64 / seconds / 1e6;
    println!("{name}: {steps} steps, median of {repeats}");
    let spread = |samples: &[f64]| {
        let (low, high) = samples
            .iter()
            .fold((f64::MAX, 0.0_f64), |(lo, hi), &s| (lo.min(s), hi.max(s)));
        if samples.len() > 1 {
            format!(" ({:.1} to {:.1})", mips(high), mips(low))
        } else {
            String::new()
        }
    };
    println!(
        "  interpreter  {interpreted:.3} s, {:.1} MIPS{}",
        mips(interpreted),
        spread(&interpreter_samples)
    );
    println!(
        "  jit          {jitted:.3} s, {:.1} MIPS{}",
        mips(jitted),
        spread(&jit_samples)
    );
    println!("  speedup      {:.2}x", interpreted / jitted);
    report(&jit.stats());
    assert!(
        same(&reference, &cpu),
        "{name}: the JIT and interpreter disagree"
    );
    println!("  same state   true");
    rows.push(Row {
        name: name.to_owned(),
        steps,
        interpreter: mips(interpreted),
        jit: mips(jitted),
        native: jit.stats().native_share(),
    });
}

/// Print the results as a Markdown table, ready to paste into the README.
fn table(rows: &[Row]) {
    println!("\n| Workload | Steps | Interpreter | JIT | Speedup | Native steps |");
    println!("| --- | --- | --- | --- | --- | --- |");
    for row in rows {
        println!(
            "| {} | {} | {:.1} MIPS | {:.1} MIPS | {:.1}x | {} |",
            row.name,
            row.steps,
            row.interpreter,
            row.jit,
            row.jit / row.interpreter,
            if row.native.is_nan() {
                "-".to_owned()
            } else {
                format!("{:.0}%", 100.0 * row.native)
            }
        );
    }
}

fn report(stats: &Stats) {
    println!(
        "  cache        {:.4} hit rate, {} hits, {} misses, {} stale, {} translated, {} flushes",
        stats.hit_rate(),
        stats.hits,
        stats.misses,
        stats.stale,
        stats.translated,
        stats.flushes
    );
    println!(
        "  native       {:.1}% of steps, {} block runs",
        100.0 * stats.native_share(),
        stats.block_runs
    );
    let exits: Vec<String> = Exit::ALL
        .iter()
        .filter(|&&exit| stats.exits(exit) > 0)
        .map(|&exit| format!("{exit:?} {}", stats.exits(exit)))
        .collect();
    println!("  exits        {}", exits.join(", "));
}

/// Type `script` into the kernel's UART a byte at a time, waiting until
/// the console polls for each byte, and return the steps taken and the
/// output. Uses the same idle check as `kernel::Machine`.
/// Boot the kernel on the interpreter or the JIT, type `script` one byte at
/// a time whenever the console waits for input, and return the steps taken
/// and the output. `Machine` feeds the UART the same way on both paths.
fn console_session(script: &str, use_jit: bool) -> (u64, String) {
    let mut machine = if use_jit {
        kernel::Machine::boot_jit()
    } else {
        kernel::Machine::boot()
    };
    let mut input = script.bytes();
    let mut output = String::new();
    let mut steps = 0;
    loop {
        assert_eq!(
            machine.run(kernel::STEP_BUDGET),
            kernel::Stop::WaitingForInput
        );
        output += &machine.take_output();
        match input.next() {
            Some(byte) => machine.send([byte]),
            None => break,
        }
        steps = machine.cpu().clint.mtime();
    }
    (steps, output)
}

/// Sessions per timed sample, so one sample lasts long enough to measure.
const SESSION_RUNS: u32 = 20;

const CONSOLE_SCRIPT: &str =
    "help\ndisk\ncat 0\nread 1\nspawn\nspawn yield\nsleep 4\ntasks\ntrace\nkill 1\n";

/// Boot the kernel and run the demo script through its console.
fn console_workload(repeats: usize, rows: &mut Vec<Row>) {
    let mut interpreter = Vec::new();
    let mut jitted = Vec::new();
    let mut steps = 0;
    for _ in 0..repeats {
        let start = Instant::now();
        let mut expected = String::new();
        for _ in 0..SESSION_RUNS {
            let (taken, output) = console_session(CONSOLE_SCRIPT, false);
            steps = taken;
            expected = output;
        }
        interpreter.push(start.elapsed().as_secs_f64() / SESSION_RUNS as f64);
        let start = Instant::now();
        for _ in 0..SESSION_RUNS {
            let (_, output) = console_session(CONSOLE_SCRIPT, true);
            assert_eq!(output, expected, "kernel console: output differs");
        }
        jitted.push(start.elapsed().as_secs_f64() / SESSION_RUNS as f64);
    }
    let (a, b) = (median(interpreter), median(jitted));
    println!("kernel console session: {steps} steps, median of {repeats}");
    println!(
        "  interpreter  {a:.3} s, {:.1} MIPS",
        steps as f64 / a / 1e6
    );
    println!(
        "  jit          {b:.3} s, {:.1} MIPS",
        steps as f64 / b / 1e6
    );
    println!("  speedup      {:.2}x", a / b);
    println!("  same output  true");
    rows.push(Row {
        name: "kernel console session".to_owned(),
        steps,
        interpreter: steps as f64 / a / 1e6,
        jit: steps as f64 / b / 1e6,
        native: f64::NAN,
    });
}
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("usage: jit-bench [ITERATIONS] [REPEATS]");
        println!("  ITERATIONS  hash loop iterations, default 2000000");
        println!("  REPEATS     timed runs per path, median reported, default 5");
        return;
    }
    let number = |index: usize, default: u64, name: &str| -> u64 {
        args.get(index).map_or(default, |arg| {
            arg.parse()
                .unwrap_or_else(|_| panic!("{name} must be a number, got {arg:?}"))
        })
    };
    let iterations = number(0, 2_000_000, "ITERATIONS");
    assert!(iterations > 0, "ITERATIONS must be at least 1");
    println!("{}", host());
    let mut rows = Vec::new();
    let repeats = number(1, 5, "REPEATS") as usize;
    assert!(repeats > 0, "REPEATS must be at least 1");
    let code = hash_loop(iterations as i64);
    compare("hash loop", iterations * 11 + 4, repeats, &mut rows, || {
        let mut cpu = Cpu::new(64 * 1024, BASE);
        cpu.memory.write(BASE, &code).unwrap();
        cpu
    });

    let code = sieve(20);
    let make = || {
        let mut cpu = Cpu::new(1 << 20, BASE);
        cpu.memory.write(BASE, &code).unwrap();
        cpu
    };
    let mut probe = make();
    let mut steps = 0;
    while probe.pc() != BASE + code.len() as u64 - 4 {
        probe.step_hart();
        steps += 1;
    }
    assert_eq!(probe.reg(10), 6542, "primes below 65536");
    compare("sieve", steps, repeats, &mut rows, make);

    let image = kernel::image();
    compare("kernel boot", 4_000_000, repeats, &mut rows, || {
        Cpu::from_elf(&image, kernel::RAM_SIZE).unwrap()
    });

    console_workload(repeats, &mut rows);
    table(&rows);
}
