//! Seeded random RV64IM programs for differential testing.
//!
//! A [`Guest`] is a program, a register file and a machine setup, all fixed
//! by a seed and a [`Mode`]. Every program is 256 instructions long and
//! ends in a jump to itself. Branches and jumps land on an instruction
//! inside the program, ordinary loads and stores stay in a data area, and
//! operands are biased toward the values that break arithmetic: zero,
//! one, minus one and the signed and 32-bit limits.

use super::Rng;
use crate::asm::{Assembler, reg::*};
use crate::cpu::Cpu;

pub const RAM: usize = 64 * 1024;
/// Where the random instructions start.
pub const BASE: u64 = 0x1000;
/// The data area `sp` points at.
pub const DATA: u64 = 0x8000;
/// Where the trap handler lives in the modes that have one.
pub const HANDLER: u64 = 0x400;
/// Instructions in a program.
pub const LEN: usize = 256;

const EDGES: [u64; 14] = [
    0,
    1,
    u64::MAX,
    i64::MIN as u64,
    i64::MAX as u64,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    0xffff_ffff_8000_0000,
    0x1_0000_0000,
    crate::clint::CLINT_BASE,
    crate::plic::PLIC_BASE,
    crate::uart::BASE_ADDRESS,
    crate::virtio_blk::MMIO_BASE,
];

/// Instructions that trap on purpose, or reach the interpreter through
/// the JIT's exits: illegal words, `ecall`, `ebreak`, an unknown CSR, a
/// fence and `fence.i`.
const ODD_WORDS: [u32; 7] = [
    0,
    0xffff_ffff,
    0x0000_0073,
    0x0010_0073,
    0x7ff0_2073,
    0x0ff0_000f,
    0x0000_100f,
];

/// Control registers with no side effects on the rest of the machine:
/// `mscratch`, `sscratch` and `mtval`.
const SCRATCH_CSRS: [u32; 3] = [0x340, 0x140, 0x343];

/// What a random program may do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// No traps: arithmetic, aligned and unaligned loads and stores in the
    /// data area, branches, jumps and scratch CSR accesses.
    Plain,
    /// Like `Plain` with no branches, jumps, divides or CSR accesses until
    /// the last instruction, which jumps back to the first. The JIT sees
    /// long blocks that run again and again from the cache.
    Straight,
    /// As `Plain`, plus loads and stores through wild pointers, misaligned accesses
    /// on a hart that rejects them, illegal instructions, `ecall` and
    /// `ebreak`. A handler at [`HANDLER`] skips the trapping instruction.
    Traps,
    /// As `Traps`, plus stores that overwrite the program itself.
    SelfModifying,
}

impl Mode {
    pub const ALL: [Mode; 4] = [
        Mode::Plain,
        Mode::Straight,
        Mode::Traps,
        Mode::SelfModifying,
    ];
}

/// A guest the same seed always rebuilds the same way.
#[derive(Clone, Debug)]
pub struct Guest {
    pub seed: u64,
    pub mode: Mode,
    registers: [u64; 32],
    start: u64,
    image: Vec<(u64, Vec<u8>)>,
}

impl Guest {
    pub fn new(seed: u64, mode: Mode) -> Self {
        let mut rng = Rng::new(seed ^ 0x5eed_0000_0000_0000);
        let words: Vec<u32> = (0..LEN - 1)
            .map(|i| instruction(&mut rng, mode, i))
            .collect();
        let mut stream: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let last = match mode {
            Mode::Straight => jal(0, -4 * (LEN as i32 - 1)),
            _ => jal(0, 0),
        };
        stream.extend(last.to_le_bytes());
        let mut registers = [0; 32];
        for value in &mut registers[1..] {
            *value = match rng.below(4) {
                0 => rng.pick(&EDGES),
                _ => rng.next_u64(),
            };
        }
        registers[2] = DATA;
        registers[3] = BASE;
        let mut image = vec![(BASE, stream)];
        let start = if matches!(mode, Mode::Plain | Mode::Straight) {
            BASE
        } else {
            let mut setup = Assembler::new(0);
            setup.li(T0, HANDLER as i64);
            setup.csrw(0x305, T0);
            let mut prologue = setup.finish().expect("prologue assembles").bytes;
            let jump = jal(0, (BASE - prologue.len() as u64) as i32);
            prologue.extend(jump.to_le_bytes());
            image.push((0, prologue));
            let mut handler = Assembler::new(HANDLER);
            handler.csrr(T6, 0x341);
            handler.addi(T6, T6, 4);
            handler.csrw(0x341, T6);
            handler.mret();
            image.push((HANDLER, handler.finish().expect("handler assembles").bytes));
            0
        };
        Self {
            seed,
            mode,
            registers,
            start,
            image,
        }
    }

    /// A fresh hart with the program loaded and the registers set.
    pub fn cpu(&self) -> Cpu {
        let mut cpu = Cpu::new(RAM, self.start);
        if matches!(self.mode, Mode::Plain | Mode::Straight) {
            cpu = cpu.with_misaligned_data();
        }
        for (address, bytes) in &self.image {
            cpu.memory
                .write(*address, bytes)
                .expect("image fits in RAM");
        }
        for (index, value) in self.registers.iter().enumerate() {
            cpu.set_reg(index, *value);
        }
        cpu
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

fn store(f3: u32, base: u32, source: u32, offset: u32) -> u32 {
    ((offset >> 5) << 25) | (source << 20) | (base << 15) | (f3 << 12) | ((offset & 31) << 7) | 0x23
}

fn load(f3: u32, base: u32, rd: u32, offset: u32) -> u32 {
    (offset << 20) | (base << 15) | (f3 << 12) | (rd << 7) | 0x03
}

/// One legal instruction for slot `index`. Destinations never touch `sp`
/// or `gp`, which hold the data pointer and the program base.
fn instruction(rng: &mut Rng, mode: Mode, index: usize) -> u32 {
    let rd = loop {
        let rd = rng.below(32);
        if rd != 2 && rd != 3 {
            break rd;
        }
    };
    let rs1 = rng.below(32);
    let rs2 = if rng.below(8) == 0 { 0 } else { rng.below(32) };
    let imm = rng.below(4096);
    let target = |rng: &mut Rng| (rng.below(LEN as u64) as i32 - index as i32) * 4;
    let arms = match mode {
        Mode::Plain | Mode::Straight => 14,
        Mode::Traps => 17,
        Mode::SelfModifying => 18,
    };
    let arm = match rng.below(arms) {
        10..=13 if mode == Mode::Straight => 4,
        arm => arm,
    };
    match arm {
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
            // The JIT leaves divides to the interpreter, which ends a block.
            let f3 = if mode == Mode::Straight && f7 == 1 {
                f3 & 3
            } else {
                f3
            };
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
            let f3 = if mode == Mode::Straight && f7 == 1 {
                0
            } else {
                f3
            };
            r_type(f7, rs2, rs1, f3, rd, 0x3b)
        }
        8 => (rng.below(1 << 20) << 12) | (rd << 7) | rng.pick(&[0x37, 0x17]),
        9 => {
            // Plain keeps accesses aligned to eight bytes half the time and
            // anywhere inside the data area otherwise.
            let aligned = rng.below(2) == 0 || mode != Mode::Plain;
            let offset = rng.below(32) * 8 + if aligned { 0 } else { rng.below(8) };
            if rng.below(2) == 0 {
                load(rng.below(7), 2, rd, offset)
            } else {
                store(rng.below(4), 2, rs2, offset)
            }
        }
        10 => branch(rng.pick(&[0, 1, 4, 5, 6, 7]), rs1, rs2, target(rng)),
        11 => jal(rd, target(rng)),
        12 => {
            // jalr through gp, the program base, to a word boundary.
            let offset = rng.below(LEN as u64) * 4;
            (offset << 20) | (3 << 15) | (rd << 7) | 0x67
        }
        13 => {
            let f3 = rng.pick(&[1, 2, 3, 5, 6, 7]);
            let csr = rng.pick(&SCRATCH_CSRS);
            (csr << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | 0x73
        }
        14 => rng.pick(&ODD_WORDS),
        15 => {
            // A load through any register: usually outside RAM.
            let offset = rng.below(2048);
            load(rng.below(7), rng.below(32), rd, offset)
        }
        16 => {
            // A store through any register: devices when it holds one.
            let offset = rng.below(2048);
            store(rng.below(4), rng.below(32), rs2, offset)
        }
        _ => {
            let size = 1_u32 << rng.below(4);
            let offset = rng.below(LEN as u64 * 4 / u64::from(size)) * size;
            store(size.trailing_zeros(), 3, rs2, offset)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(guest: &Guest) -> Vec<(u64, Vec<u8>)> {
        guest.image.clone()
    }

    #[test]
    fn a_seed_builds_the_same_guest_every_time() {
        for mode in Mode::ALL {
            let (a, b) = (Guest::new(42, mode), Guest::new(42, mode));
            assert_eq!(bytes(&a), bytes(&b));
            assert_eq!(a.registers, b.registers);
            assert_ne!(bytes(&a), bytes(&Guest::new(43, mode)));
        }
    }

    #[test]
    fn the_program_ends_in_a_jump_to_itself() {
        let guest = Guest::new(1, Mode::Plain);
        let stream = &guest.image[0].1;
        assert_eq!(stream.len(), LEN * 4);
        assert_eq!(stream[stream.len() - 4..], jal(0, 0).to_le_bytes());
    }

    #[test]
    fn straight_programs_loop_back_to_the_start() {
        let guest = Guest::new(1, Mode::Straight);
        let stream = &guest.image[0].1;
        let words: Vec<u32> = stream
            .chunks(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect();
        assert_eq!(words[LEN - 1], jal(0, -4 * (LEN as i32 - 1)));
        assert!(
            words[..LEN - 1]
                .iter()
                .all(|w| w & 0x7f != 0x63 && w & 0x7f != 0x6f)
        );
    }

    #[test]
    fn registers_hold_the_data_pointer_and_program_base() {
        let cpu = Guest::new(3, Mode::Traps).cpu();
        assert_eq!((cpu.reg(0), cpu.reg(2), cpu.reg(3)), (0, DATA, BASE));
        assert_eq!(Guest::new(3, Mode::Plain).cpu().pc(), BASE);
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn plain_programs_run_without_a_trap() {
        for seed in 1..=20 {
            let mut cpu = Guest::new(seed, Mode::Plain).cpu();
            for _ in 0..3000 {
                assert_eq!(
                    cpu.step_hart(),
                    crate::cpu::HartStep::Retired,
                    "seed {seed}"
                );
            }
        }
    }

    #[test]
    fn trap_modes_take_traps_and_return_from_them() {
        for mode in [Mode::Traps, Mode::SelfModifying] {
            let traps = (1..=20)
                .filter(|&seed| {
                    let mut cpu = Guest::new(seed, mode).cpu();
                    (0..3000).any(|_| cpu.step_hart() != crate::cpu::HartStep::Retired)
                })
                .count();
            assert!(traps >= 15, "{mode:?}: {traps} of 20 seeds trapped");
        }
    }
}
