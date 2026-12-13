//! A JIT that translates RISC-V basic blocks into x86-64 machine code.
//!
//! [`Jit::run`] steps a [`Cpu`] exactly as many times as the same number
//! of [`Cpu::step_hart`] calls, with the same final state. Where it can,
//! it runs a translated block of straight-line integer code natively;
//! everything else goes through the interpreter. A block runs only when
//! no interrupt can arrive part way through it and the step budget
//! covers the whole block, so traps, timer interrupts and `mtime` land on
//! the same instruction either way.
//!
//! Translated blocks are cached by guest PC and the physical address of
//! their code. Before a cached block runs, its guest code is compared with
//! RAM, so code the guest rewrote, or a page mapped somewhere new, is
//! translated again. On targets other than x86-64 Linux every step is
//! interpreted.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod exec;
pub mod translate;
pub mod x86;

use crate::cpu::Cpu;

/// Counters for how the JIT has run the guest so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    /// Blocks translated, including retranslations of changed code.
    pub translated: u64,
    /// Times a translated block ran natively.
    pub block_runs: u64,
    /// Guest instructions retired by native code.
    pub native_steps: u64,
    /// Hart steps taken by the interpreter.
    pub interpreted_steps: u64,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug)]
struct Block {
    /// The guest code the block was translated from.
    guest: Vec<u8>,
    len: u64,
    /// `None` when the first instruction is left to the interpreter.
    code: Option<exec::ExecBuffer>,
}

/// Runs a hart with translated blocks where possible.
#[derive(Debug, Default)]
pub struct Jit {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    blocks: std::collections::HashMap<(u64, u64), Block>,
    stats: Stats,
}

impl Jit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Take exactly `steps` hart steps, as `steps` calls to
    /// [`Cpu::step_hart`] would.
    pub fn run(&mut self, cpu: &mut Cpu, steps: u64) {
        let mut left = steps;
        while left > 0 {
            left -= match self.run_block(cpu, left) {
                Some(retired) => retired,
                None => {
                    cpu.step_hart();
                    self.stats.interpreted_steps += 1;
                    1
                }
            };
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fn run_block(&mut self, _cpu: &mut Cpu, _budget: u64) -> Option<u64> {
        None
    }

    /// Run the block at the PC natively if that is exact. Returns the
    /// steps taken, or `None` to leave the next step to the interpreter.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn run_block(&mut self, cpu: &mut Cpu, budget: u64) -> Option<u64> {
        let pc = cpu.pc();
        let physical = cpu.block_entry()?;
        let key = (pc, physical);
        let fresh = self.blocks.get(&key).is_some_and(|block| {
            cpu.memory
                .read(physical, block.guest.len())
                .is_ok_and(|bytes| bytes == block.guest)
        });
        if !fresh {
            self.blocks.insert(key, Block::translate(cpu, pc, physical));
            self.stats.translated += 1;
        }
        let block = &self.blocks[&key];
        let code = block.code.as_ref()?;
        if block.len > budget || !timer_steady(cpu, block.len) {
            return None;
        }
        let mut next = pc;
        // SAFETY: the buffer holds a translated block, which reads and
        // writes only the 32 registers and `next`.
        let retired = unsafe { code.entry()(cpu.registers_ptr(), &mut next) };
        if retired == 0 {
            return None;
        }
        cpu.finish_block(next, retired);
        self.stats.block_runs += 1;
        self.stats.native_steps += retired;
        Some(retired)
    }
}

/// Whether the timer interrupt line keeps its level for the next `len`
/// steps. Each step ticks `mtime` once.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn timer_steady(cpu: &Cpu, len: u64) -> bool {
    cpu.clint.timer_pending()
        || cpu
            .clint
            .mtime()
            .checked_add(len - 1)
            .is_some_and(|last| last < cpu.clint.mtimecmp())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Block {
    fn translate(cpu: &Cpu, pc: u64, physical: u64) -> Self {
        const PAGE: u64 = 4096;
        let room = ((PAGE - (pc & (PAGE - 1))) / 4) as usize;
        let words: Vec<u32> = (0..room.min(translate::MAX_BLOCK))
            .map_while(|index| {
                let bytes = cpu.memory.read(physical + 4 * index as u64, 4).ok()?;
                Some(u32::from_le_bytes(bytes.try_into().unwrap()))
            })
            .collect();
        let translation = translate::translate(pc, &words);
        let watched = translation.len.max(1).min(words.len());
        Self {
            guest: words[..watched]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            len: translation.len as u64,
            code: (translation.len > 0)
                .then(|| exec::ExecBuffer::new(&translation.code))
                .flatten(),
        }
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};
    use crate::clint::CLINT_BASE;

    const RAM: usize = 64 * 1024;
    const BASE: u64 = 0x1000;

    fn r_type(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, opcode: u32) -> u32 {
        (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opcode
    }

    fn load(build: impl FnOnce(&mut Assembler)) -> Cpu {
        let mut asm = Assembler::new(BASE);
        build(&mut asm);
        let program = asm.finish().unwrap();
        let mut cpu = Cpu::new(RAM, BASE);
        cpu.memory.write(BASE, &program.bytes).unwrap();
        cpu
    }

    fn assert_same(reference: &Cpu, jit: &Cpu) {
        for index in 0..32 {
            assert_eq!(reference.reg(index), jit.reg(index), "x{index}");
        }
        assert_eq!(reference.pc(), jit.pc());
        assert_eq!(reference.privilege(), jit.privilege());
        assert_eq!(reference.clint.mtime(), jit.clint.mtime());
        assert_eq!(
            reference.memory.read(0, RAM).unwrap(),
            jit.memory.read(0, RAM).unwrap()
        );
    }

    /// Run a program for `steps` hart steps on the interpreter and on the
    /// JIT, check both end in the same state, and return the JIT run.
    fn both(steps: u64, build: impl Fn(&mut Assembler)) -> (Cpu, Stats) {
        let mut reference = load(&build);
        for _ in 0..steps {
            reference.step_hart();
        }
        let mut cpu = load(&build);
        let mut jit = Jit::new();
        jit.run(&mut cpu, steps);
        assert_same(&reference, &cpu);
        (cpu, jit.stats())
    }

    #[test]
    fn integer_arithmetic_and_upper_immediates_match_the_interpreter() {
        let (cpu, stats) = both(40, |a| {
            a.li(T0, 0x1234_5678_9abc_def0);
            a.li(T1, -7);
            a.addi(S0, T0, -2048);
            a.xori(S1, T1, 0x555);
            a.ori(A0, T1, 0x0f0);
            a.andi(A1, T0, -16);
            a.slti(A2, T1, -6);
            a.sltiu(A3, T1, -1);
            a.add(A4, T0, T1);
            a.sub(A5, T1, T0);
            a.xor(A6, T0, T1);
            a.or(A7, T0, T1);
            a.and(S2, T0, T1);
            a.slt(S3, T1, T0);
            a.sltu(S4, T1, T0);
            a.lui(S5, 0x8_0000);
            a.auipc(S6, 0xfffff);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), (-7_i64 | 0x0f0) as u64);
        assert_eq!(cpu.reg(12), 1);
        assert_eq!(cpu.reg(13), 1);
        assert_eq!(cpu.reg(19), 1);
        assert_eq!(cpu.reg(20), 0);
        assert_eq!(cpu.reg(21), 0xffff_ffff_8000_0000);
        assert!(stats.native_steps > 30, "{stats:?}");
    }

    #[test]
    fn shifts_and_word_operations_match_the_interpreter() {
        let (cpu, _) = both(30, |a| {
            a.li(T0, -0x1234_5678_9abc);
            a.li(T1, 68);
            a.slli(S0, T0, 63);
            a.srli(S1, T0, 1);
            a.srai(A0, T0, 33);
            a.sll(A1, T0, T1);
            a.srl(A2, T0, T1);
            a.sra(A3, T0, T1);
            a.addiw(A4, T0, 1);
            a.word(r_type(0, 31, 5, 1, 15, 0x1b)); // slliw a5, t0, 31
            a.word(r_type(0, 4, 5, 5, 16, 0x1b)); // srliw a6, t0, 4
            a.word(r_type(0x20, 4, 5, 5, 17, 0x1b)); // sraiw a7, t0, 4
            a.word(r_type(0, 6, 5, 0, 18, 0x3b)); // addw s2, t0, t1
            a.word(r_type(0x20, 6, 5, 0, 19, 0x3b)); // subw s3, t0, t1
            a.word(r_type(0, 6, 5, 1, 20, 0x3b)); // sllw s4, t0, t1
            a.word(r_type(0, 6, 5, 5, 21, 0x3b)); // srlw s5, t0, t1
            a.word(r_type(0x20, 6, 5, 5, 22, 0x3b)); // sraw s6, t0, t1
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(11), (-0x1234_5678_9abc_i64 as u64) << 4);
        let low = (-0x1234_5678_9abc_i64) as u32;
        assert_eq!(cpu.reg(18), low.wrapping_add(68) as i32 as u64);
    }

    #[test]
    fn multiplies_cover_signed_and_unsigned_high_halves() {
        for (x, y) in [(i64::MIN, -1), (-3, 7), (i64::MAX, i64::MAX), (-1, -1)] {
            both(16, |a| {
                a.li(T0, x);
                a.li(T1, y);
                a.mul(S0, T0, T1);
                a.word(r_type(1, 6, 5, 1, 9, 0x33)); // mulh s1, t0, t1
                a.word(r_type(1, 6, 5, 2, 10, 0x33)); // mulhsu a0, t0, t1
                a.word(r_type(1, 6, 5, 3, 11, 0x33)); // mulhu a1, t0, t1
                a.word(r_type(1, 6, 5, 0, 12, 0x3b)); // mulw a2, t0, t1
                a.label("end");
                a.j("end");
            });
        }
    }

    #[test]
    fn a_counting_loop_runs_from_translated_blocks() {
        let (cpu, stats) = both(3_005, |a| {
            a.li(T0, 1000);
            a.label("loop");
            a.add(A0, A0, T0);
            a.addi(T0, T0, -1);
            a.bnez(T0, "loop");
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), 500_500);
        assert!(stats.block_runs >= 1000, "{stats:?}");
        assert_eq!(stats.interpreted_steps, 0);
    }

    #[test]
    fn writes_to_x0_are_dropped() {
        let (cpu, _) = both(5, |a| {
            a.addi(ZERO, ZERO, 5);
            a.lui(ZERO, 1);
            a.word(r_type(1, 0, 0, 0, 0, 0x33)); // mul x0, x0, x0
            a.add(T0, ZERO, ZERO);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(0), 0);
    }

    #[test]
    fn loads_stores_and_divides_fall_back_to_the_interpreter() {
        let (cpu, stats) = both(12, |a| {
            a.li(SP, 0x8000);
            a.li(T0, 100);
            a.sd(T0, 8, SP);
            a.ld(T1, 8, SP);
            a.li(T2, 7);
            a.div(A0, T1, T2);
            a.addi(A0, A0, 1);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), 15);
        assert!(stats.interpreted_steps >= 3, "{stats:?}");
    }

    #[test]
    fn a_misaligned_jalr_traps_without_writing_its_link_register() {
        let (cpu, _) = both(4, |a| {
            a.li(T0, BASE as i64 + 0x102);
            a.addi(A0, A0, 1);
            a.jalr(RA, T0, 0);
        });
        assert_eq!(cpu.reg(1), 0);
        assert_eq!(cpu.reg(10), 1);
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn rewritten_code_is_translated_again() {
        let mut patch = Assembler::new(0);
        patch.addi(T0, T0, 100);
        let patch = patch.finish().unwrap().bytes;
        let patch = i64::from(u32::from_le_bytes(patch[..4].try_into().unwrap()));
        let (cpu, stats) = both(20, |a| {
            a.li(T1, patch);
            a.la(T2, "patch");
            a.label("patch");
            a.addi(T0, T0, 1);
            a.bnez(T3, "end");
            a.addi(T3, ZERO, 1);
            a.sw(T1, 0, T2);
            a.word(0x0000_100f); // fence.i
            a.j("patch");
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(5), 101);
        assert!(stats.translated >= 5, "{stats:?}");
    }

    #[test]
    fn a_timer_interrupt_lands_on_the_same_instruction() {
        for compare in [30, 47, 64] {
            let (cpu, stats) = both(200, |a| {
                a.la(T0, "handler");
                a.csrw(0x305, T0);
                a.li(T0, 0x80);
                a.csrs(0x304, T0);
                a.li(T0, 8);
                a.csrs(0x300, T0);
                a.li(T0, (CLINT_BASE + 0x4000) as i64);
                a.li(T1, compare);
                a.sd(T1, 0, T0);
                for _ in 0..60 {
                    a.addi(A0, A0, 1);
                }
                a.label("end");
                a.j("end");
                a.align(4);
                a.label("handler");
                a.addi(S1, S1, 1);
                a.label("spin");
                a.j("spin");
            });
            assert_eq!(cpu.reg(9), 1);
            assert!(cpu.reg(10) < 60, "{compare}: {}", cpu.reg(10));
            assert!(stats.block_runs > 0);
        }
    }

    #[test]
    fn a_short_step_budget_leaves_the_tail_to_the_interpreter() {
        let build = |a: &mut Assembler| {
            for _ in 0..10 {
                a.addi(A0, A0, 3);
            }
            a.label("end");
            a.j("end");
        };
        let mut reference = load(build);
        let mut cpu = load(build);
        let mut jit = Jit::new();
        for steps in [3, 1, 7, 2, 5] {
            for _ in 0..steps {
                reference.step_hart();
            }
            jit.run(&mut cpu, steps);
            assert_same(&reference, &cpu);
        }
    }
}
