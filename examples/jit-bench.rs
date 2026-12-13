//! Time the interpreter against the JIT on a compute loop, a
//! memory-heavy sieve and the kernel boot, and report how well the block
//! cache did.
//!
//! cargo run --release --example jit-bench [ITERATIONS]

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
fn compare(name: &str, steps: u64, make: impl Fn() -> Cpu) {
    let mut reference = make();
    let start = Instant::now();
    for _ in 0..steps {
        reference.step_hart();
        reference.uart.drain_output();
    }
    let interpreted = start.elapsed().as_secs_f64();

    let mut cpu = make();
    let mut jit = Jit::new();
    let start = Instant::now();
    // The same chunking for the kernel's console output.
    let mut left = steps;
    while left > 0 {
        let chunk = left.min(100_000);
        jit.run(&mut cpu, chunk);
        cpu.uart.drain_output();
        left -= chunk;
    }
    let jitted = start.elapsed().as_secs_f64();

    let mips = |seconds: f64| steps as f64 / seconds / 1e6;
    println!("{name}: {steps} steps");
    println!(
        "  interpreter  {interpreted:.3} s, {:.1} MIPS",
        mips(interpreted)
    );
    println!("  jit          {jitted:.3} s, {:.1} MIPS", mips(jitted));
    println!("  speedup      {:.2}x", interpreted / jitted);
    report(&jit.stats());
    assert!(
        same(&reference, &cpu),
        "{name}: the JIT and interpreter disagree"
    );
    println!("  same state   true");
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

fn main() {
    let iterations: u64 = env::args().nth(1).map_or(2_000_000, |arg| {
        arg.parse().expect("ITERATIONS is a number")
    });
    let code = hash_loop(iterations as i64);
    compare("hash loop", iterations * 11 + 4, || {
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
    compare("sieve", steps, make);

    let image = kernel::image();
    compare("kernel boot", 4_000_000, || {
        Cpu::from_elf(&image, kernel::RAM_SIZE).unwrap()
    });
}
