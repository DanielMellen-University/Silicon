//! Differential tests: the same guest runs on the interpreter and the JIT
//! and must end in the same state.

use silicon::asm::{Assembler, reg::*};
use silicon::cpu::Cpu;
use silicon::difftest::Rng;
use silicon::jit::{Exit, Jit};
use silicon::kernel;

const RAM: usize = 64 * 1024;
const BASE: u64 = 0x1000;

fn assert_same(reference: &Cpu, jit: &Cpu, ram: usize, context: &str) {
    for index in 0..32 {
        assert_eq!(reference.reg(index), jit.reg(index), "{context}: x{index}");
    }
    assert_eq!(reference.pc(), jit.pc(), "{context}: pc");
    assert_eq!(reference.privilege(), jit.privilege(), "{context}: mode");
    assert_eq!(
        reference.clint.mtime(),
        jit.clint.mtime(),
        "{context}: mtime"
    );
    assert!(
        reference.memory.read(0, ram).unwrap() == jit.memory.read(0, ram).unwrap(),
        "{context}: memory"
    );
}

#[test]
fn the_kernel_boots_with_paging_and_timer_ticks_on_both_paths() {
    let image = kernel::image();
    let mut reference = Cpu::from_elf(&image, kernel::RAM_SIZE).unwrap();
    let mut cpu = Cpu::from_elf(&image, kernel::RAM_SIZE).unwrap();
    let mut jit = Jit::new();
    let (mut expected, mut output) = (Vec::new(), Vec::new());
    for chunk in 0..400 {
        for _ in 0..997 {
            reference.step_hart();
        }
        jit.run(&mut cpu, 997);
        expected.extend(reference.uart.drain_output());
        output.extend(cpu.uart.drain_output());
        assert_same(
            &reference,
            &cpu,
            kernel::RAM_SIZE,
            &format!("chunk {chunk}"),
        );
    }
    assert_eq!(output, expected);
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("> "), "{text}");
    let ticks = kernel::program().label("ticks").unwrap();
    let ticks = u64::from_le_bytes(cpu.memory.read(ticks, 8).unwrap().try_into().unwrap());
    assert!(ticks > 10, "{ticks} ticks");
    let stats = jit.stats();
    // The idle loop polls the UART, so a third of its steps are device
    // loads the interpreter runs. Everything else is native.
    assert!(stats.native_share() > 0.69, "{stats:?}");
    assert!(stats.hit_rate() > 0.99, "{stats:?}");
    assert!(stats.exits(Exit::Device) > 0, "{stats:?}");
    assert!(stats.flushes >= 1, "satp and sfence.vma flush: {stats:?}");
}

#[test]
fn a_compute_loop_gives_the_same_hash() {
    let program = {
        let mut a = Assembler::new(BASE);
        silicon_bench_loop(&mut a, 20_000);
        a.finish().unwrap()
    };
    let make = || {
        let mut cpu = Cpu::new(RAM, BASE);
        cpu.memory.write(BASE, &program.bytes).unwrap();
        cpu
    };
    let (mut reference, mut cpu) = (make(), make());
    let steps = 20_000 * 11 + 10;
    for _ in 0..steps {
        reference.step_hart();
    }
    let mut jit = Jit::new();
    jit.run(&mut cpu, steps);
    assert_same(&reference, &cpu, RAM, "hash loop");
    assert_eq!(cpu.pc(), program.label("done").unwrap());
    assert!(
        jit.stats().native_steps * 10 > steps * 9,
        "{:?}",
        jit.stats()
    );
}

const SV39: i64 = 8 << 60;
const ROOT: u64 = 0x10000;
const PAGED: i64 = 0x4000_0000;

fn pte(physical: u64, flags: u64) -> u64 {
    ((physical >> 12) << 10) | flags
}

/// Machine code that enters supervisor mode with Sv39 on and loops over
/// loads and stores on a mapped page, then touches an unmapped page. The
/// first 2 MiB are identity mapped, `PAGED` maps to physical 0x20000 with
/// A and D clear, and the page after it is unmapped.
fn paged_guest() -> Cpu {
    let mut a = Assembler::new(BASE);
    a.la(T0, "handler");
    a.csrw(0x305, T0);
    a.la(T0, "smode");
    a.csrw(0x341, T0);
    a.li(T0, 1 << 11);
    a.csrs(0x300, T0);
    a.li(T0, SV39 | (ROOT >> 12) as i64);
    a.csrw(0x180, T0);
    a.mret();
    a.align(4);
    a.label("handler");
    a.csrr(S2, 0x342);
    a.csrr(S3, 0x343);
    a.label("spin");
    a.j("spin");
    a.label("smode");
    a.li(S0, PAGED);
    a.li(T0, 300);
    a.label("loop");
    a.ld(A0, 0, S0);
    a.add(A0, A0, T0);
    a.sd(A0, 0, S0);
    a.lw(A1, 8, S0);
    a.addi(A1, A1, 3);
    a.sw(A1, 8, S0);
    a.sb(T0, 16, S0);
    a.lbu(A2, 16, S0);
    a.lh(A3, 16, S0);
    a.addi(T0, T0, -1);
    a.bnez(T0, "loop");
    a.li(S1, PAGED + 0x1000);
    a.ld(A4, 0, S1);
    a.label("end");
    a.j("end");
    let program = a.finish().unwrap();
    let mut cpu = Cpu::new(1 << 20, BASE);
    cpu.memory.write(BASE, &program.bytes).unwrap();
    let (v, r, w, x, accessed, dirty) = (1, 2, 4, 8, 64, 128);
    let entries = [
        (ROOT, pte(0x11000, v)),
        (0x11000, pte(0, v | r | w | x | accessed | dirty)),
        (ROOT + 8, pte(0x12000, v)),
        (0x12000, pte(0x13000, v)),
        (0x13000, pte(0x20000, v | r | w)),
    ];
    for (address, entry) in entries {
        cpu.memory.write(address, &entry.to_le_bytes()).unwrap();
    }
    cpu
}

#[test]
fn paged_loads_and_stores_run_natively_and_a_page_fault_traps() {
    let (mut reference, mut cpu) = (paged_guest(), paged_guest());
    let mut jit = Jit::new();
    for chunk in 0..40 {
        for _ in 0..101 {
            reference.step_hart();
        }
        jit.run(&mut cpu, 101);
        assert_same(&reference, &cpu, 1 << 20, &format!("chunk {chunk}"));
    }
    assert_eq!(cpu.reg(10), 300 * 301 / 2);
    assert_eq!((cpu.reg(18), cpu.reg(19)), (13, PAGED as u64 + 0x1000));
    let leaf = u64::from_le_bytes(cpu.memory.read(0x13000, 8).unwrap().try_into().unwrap());
    assert_eq!(leaf & 0xc0, 0xc0, "accessed and dirty set");
    let stats = jit.stats();
    assert_eq!(stats.exits(Exit::Fault), 1, "{stats:?}");
    assert!(stats.native_share() > 0.95, "{stats:?}");
    assert!(stats.flushes >= 1, "{stats:?}");
}

const SIEVE: u64 = 0x10000;

/// Sieve of Eratosthenes over `size` bytes at `SIEVE`, `rounds` times,
/// leaving the prime count in a0. It prints one `.` per round on the UART.
fn sieve(a: &mut Assembler, size: i64, rounds: i64) {
    a.li(S3, rounds);
    a.li(T5, 1);
    a.li(S1, SIEVE as i64 + size);
    a.li(S4, silicon::uart::BASE_ADDRESS as i64);
    a.label("round");
    a.li(S0, SIEVE as i64);
    a.label("clear");
    a.sd(ZERO, 0, S0);
    a.addi(S0, S0, 8);
    a.bltu(S0, S1, "clear");
    a.li(T0, 2);
    a.li(T2, size);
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
    a.li(T4, '.' as i64);
    a.sb(T4, 0, S4);
    a.addi(S3, S3, -1);
    a.bnez(S3, "round");
    a.label("done");
    a.j("done");
}

#[test]
fn a_memory_heavy_sieve_matches_and_runs_from_the_cache() {
    let program = {
        let mut a = Assembler::new(BASE);
        sieve(&mut a, 4096, 3);
        a.finish().unwrap()
    };
    let make = || {
        let mut cpu = Cpu::new(1 << 17, BASE);
        cpu.memory.write(BASE, &program.bytes).unwrap();
        cpu
    };
    let (mut reference, mut cpu) = (make(), make());
    let mut jit = Jit::new();
    let mut rng = Rng::new(7);
    let mut output = Vec::new();
    while reference.pc() != program.label("done").unwrap() {
        let steps = u64::from(rng.below(5000)) + 1;
        for _ in 0..steps {
            reference.step_hart();
        }
        jit.run(&mut cpu, steps);
        output.extend(cpu.uart.drain_output());
        assert_same(&reference, &cpu, 1 << 17, "sieve");
    }
    assert_eq!(cpu.reg(10), 564, "primes below 4096");
    assert_eq!(output, b"...");
    let stats = jit.stats();
    assert!(stats.hits > 1000 * stats.misses, "{stats:?}");
    assert!(stats.native_share() > 0.99, "{stats:?}");
    assert_eq!(stats.exits(Exit::Device), 3, "{stats:?}");
}

/// Xorshift hash loop, the same one `examples/jit-bench.rs` times.
fn silicon_bench_loop(a: &mut Assembler, iterations: i64) {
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
}
