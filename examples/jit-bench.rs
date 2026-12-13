//! Time the interpreter against the JIT on a compute loop.
//!
//! cargo run --release --example jit-bench [ITERATIONS]

use std::{env, time::Instant};

use silicon::asm::{Assembler, reg::*};
use silicon::cpu::Cpu;
use silicon::jit::Jit;

const BASE: u64 = 0x1000;

fn program(iterations: i64) -> Vec<u8> {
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

fn main() {
    let iterations: u64 = env::args().nth(1).map_or(2_000_000, |arg| {
        arg.parse().expect("ITERATIONS is a number")
    });
    let code = program(iterations as i64);
    let make = || {
        let mut cpu = Cpu::new(64 * 1024, BASE);
        cpu.memory.write(BASE, &code).unwrap();
        cpu
    };
    let steps = iterations * 11 + 4;

    let mut reference = make();
    let start = Instant::now();
    for _ in 0..steps {
        reference.step_hart();
    }
    let interpreted = start.elapsed();

    let mut cpu = make();
    let mut jit = Jit::new();
    let start = Instant::now();
    jit.run(&mut cpu, steps);
    let jitted = start.elapsed();

    let same = (0..32).all(|r| reference.reg(r) == cpu.reg(r))
        && reference.pc() == cpu.pc()
        && reference.clint.mtime() == cpu.clint.mtime();
    let mips = |seconds: f64| steps as f64 / seconds / 1e6;
    println!("steps:        {steps}");
    println!(
        "interpreter:  {:.3} s, {:.1} MIPS",
        interpreted.as_secs_f64(),
        mips(interpreted.as_secs_f64())
    );
    println!(
        "jit:          {:.3} s, {:.1} MIPS",
        jitted.as_secs_f64(),
        mips(jitted.as_secs_f64())
    );
    println!(
        "speedup:      {:.2}x",
        interpreted.as_secs_f64() / jitted.as_secs_f64()
    );
    println!("same state:   {same}");
    println!("jit stats:    {:?}", jit.stats());
    assert!(same, "the JIT and interpreter disagree");
}
