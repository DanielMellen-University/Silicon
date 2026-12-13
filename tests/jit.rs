//! Differential tests: the same guest runs on the interpreter and the JIT
//! and must end in the same state.

use silicon::asm::{Assembler, reg::*};
use silicon::cpu::Cpu;
use silicon::jit::Jit;
use silicon::kernel;

const RAM: usize = 64 * 1024;
const BASE: u64 = 0x1000;
const DATA: u64 = 0x8000;
const LEN: usize = 256;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

fn r_type(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, opcode: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opcode
}

fn branch(f3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
    let o = offset as u32;
    ((o >> 12) & 1) << 31
        | ((o >> 5) & 0x3f) << 25
        | rs2 << 20
        | rs1 << 15
        | f3 << 12
        | ((o >> 1) & 0xf) << 8
        | ((o >> 11) & 1) << 7
        | 0x63
}

fn jal(rd: u32, offset: i32) -> u32 {
    let o = offset as u32;
    ((o >> 20) & 1) << 31
        | ((o >> 1) & 0x3ff) << 21
        | ((o >> 11) & 1) << 20
        | ((o >> 12) & 0xff) << 12
        | rd << 7
        | 0x6f
}

/// A legal RV64IM instruction at `index`. Destinations never touch `sp`,
/// which keeps loads and stores inside the data area, and control flow
/// stays inside the program.
fn random_instruction(rng: &mut Rng, index: usize) -> u32 {
    let rd = loop {
        let rd = rng.below(32);
        if rd != 2 {
            break rd;
        }
    };
    let rs1 = rng.below(32);
    let rs2 = rng.below(32);
    let imm = rng.below(4096);
    let target = |rng: &mut Rng| (rng.below(LEN as u64) as i32 - index as i32) * 4;
    match rng.below(12) {
        0..=2 => {
            let f3 = rng.below(8);
            let imm = match f3 {
                1 => rng.below(64),
                5 => rng.below(64) | rng.pick(&[0, 0x400]),
                _ => imm,
            };
            (imm << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | 0x13
        }
        3 => {
            let (f3, imm) = rng.pick(&[
                (0, imm),
                (1, imm & 31),
                (5, imm & 31),
                (5, (imm & 31) | 0x400),
            ]);
            (imm << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | 0x1b
        }
        4..=6 => {
            let (f7, f3) = rng.pick(&[
                (0, 0),
                (0x20, 0),
                (0, 1),
                (0, 2),
                (0, 3),
                (0, 4),
                (0, 5),
                (0x20, 5),
                (0, 6),
                (0, 7),
                (1, 0),
                (1, 1),
                (1, 2),
                (1, 3),
                (1, 4),
                (1, 5),
                (1, 6),
                (1, 7),
            ]);
            r_type(f7, rs2, rs1, f3, rd, 0x33)
        }
        7 => {
            let (f7, f3) = rng.pick(&[
                (0, 0),
                (0x20, 0),
                (0, 1),
                (0, 5),
                (0x20, 5),
                (1, 0),
                (1, 4),
                (1, 5),
                (1, 6),
                (1, 7),
            ]);
            r_type(f7, rs2, rs1, f3, rd, 0x3b)
        }
        8 => (rng.below(1 << 20) << 12) | (rd << 7) | rng.pick(&[0x37, 0x17]),
        9 => {
            let offset = rng.below(32) * 8;
            if rng.below(2) == 0 {
                (offset << 20) | (2 << 15) | (rng.below(7) << 12) | (rd << 7) | 0x03
            } else {
                let f3 = rng.below(4);
                ((offset >> 5) << 25)
                    | (rs2 << 20)
                    | (2 << 15)
                    | (f3 << 12)
                    | ((offset & 31) << 7)
                    | 0x23
            }
        }
        10 => branch(rng.pick(&[0, 1, 4, 5, 6, 7]), rs1, rs2, target(rng)),
        _ => jal(rd, target(rng)),
    }
}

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
fn random_instruction_streams_agree_on_both_paths() {
    let mut native = 0;
    for seed in 1..=64_u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut program: Vec<u8> = (0..LEN - 1)
            .flat_map(|index| random_instruction(&mut rng, index).to_le_bytes())
            .collect();
        program.extend(jal(0, 0).to_le_bytes());
        let make = |rng: &mut Rng| {
            let mut cpu = Cpu::new(RAM, BASE).with_misaligned_data();
            cpu.memory.write(BASE, &program).unwrap();
            for index in 1..32 {
                cpu.set_reg(index, rng.next());
            }
            cpu.set_reg(2, DATA);
            cpu
        };
        let mut reference = make(&mut Rng(seed));
        let mut cpu = make(&mut Rng(seed));
        let mut jit = Jit::new();
        for chunk in 0..40 {
            let steps = u64::from(rng.below(200)) + 1;
            for _ in 0..steps {
                reference.step_hart();
            }
            jit.run(&mut cpu, steps);
            assert_same(&reference, &cpu, RAM, &format!("seed {seed} chunk {chunk}"));
        }
        native += jit.stats().native_steps;
    }
    assert!(native > 10_000, "only {native} native steps");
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
    assert!(jit.stats().native_steps > 0, "{:?}", jit.stats());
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
