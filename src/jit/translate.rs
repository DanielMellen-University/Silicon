//! Translation of one RISC-V basic block into x86-64.
//!
//! A block is a run of straight-line integer instructions, optionally
//! closed by a branch or jump. It stops before the first instruction the
//! JIT leaves to the interpreter: loads, stores, divides, system and CSR
//! instructions, and anything illegal. The generated code follows the
//! [`BlockFn`](super::exec) contract: `rdi` points at the guest
//! registers, the next guest PC is written through `rsi`, and `rax`
//! returns the number of retired instructions.

use super::x86::{Alu, Cond, Emitter, Reg, Shift};

/// Longest block the JIT translates, in instructions.
pub const MAX_BLOCK: usize = 64;

/// Machine code for a block and the number of guest instructions it covers.
#[derive(Debug)]
pub struct Translation {
    pub code: Vec<u8>,
    pub len: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImmOp {
    Add,
    Slt,
    Sltu,
    Xor,
    Or,
    And,
    Sll,
    Srl,
    Sra,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RegOp {
    Add,
    Sub,
    Sll,
    Slt,
    Sltu,
    Xor,
    Srl,
    Sra,
    Or,
    And,
    Mul,
    Mulh,
    Mulhsu,
    Mulhu,
}

/// The instructions the JIT translates. `word` marks the 32-bit `*W`
/// forms, whose results are sign-extended to 64 bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Inst {
    Imm {
        op: ImmOp,
        rd: u32,
        rs1: u32,
        imm: i32,
        word: bool,
    },
    Reg {
        op: RegOp,
        rd: u32,
        rs1: u32,
        rs2: u32,
        word: bool,
    },
    Const {
        rd: u32,
        value: u64,
    },
    Nop,
    Jal {
        rd: u32,
        target: u64,
    },
    Jalr {
        rd: u32,
        rs1: u32,
        imm: i32,
    },
    Branch {
        cond: Cond,
        rs1: u32,
        rs2: u32,
        target: u64,
    },
}

fn sx(value: u32, bits: u32) -> i64 {
    i64::from(((value << (32 - bits)) as i32) >> (32 - bits))
}

/// Decode an instruction the JIT can run, or `None` to leave it to the
/// interpreter. Jumps and branches to a misaligned target are left too,
/// since taking them traps.
fn decode(pc: u64, word: u32) -> Option<Inst> {
    let rd = (word >> 7) & 31;
    let f3 = (word >> 12) & 7;
    let rs1 = (word >> 15) & 31;
    let rs2 = (word >> 20) & 31;
    let f7 = word >> 25;
    let raw = word >> 20;
    let imm = sx(raw, 12) as i32;
    let aligned = |target: u64| (target & 3 == 0).then_some(target);
    Some(match word & 0x7f {
        0x13 => {
            let (op, imm) = match f3 {
                0 => (ImmOp::Add, imm),
                1 if raw >> 6 == 0 => (ImmOp::Sll, (raw & 63) as i32),
                2 => (ImmOp::Slt, imm),
                3 => (ImmOp::Sltu, imm),
                4 => (ImmOp::Xor, imm),
                5 if raw >> 6 == 0 => (ImmOp::Srl, (raw & 63) as i32),
                5 if raw >> 6 == 0x10 => (ImmOp::Sra, (raw & 63) as i32),
                6 => (ImmOp::Or, imm),
                7 => (ImmOp::And, imm),
                _ => return None,
            };
            Inst::Imm {
                op,
                rd,
                rs1,
                imm,
                word: false,
            }
        }
        0x1b => {
            let (op, imm) = match f3 {
                0 => (ImmOp::Add, imm),
                1 if raw >> 5 == 0 => (ImmOp::Sll, (raw & 31) as i32),
                5 if raw >> 5 == 0 => (ImmOp::Srl, (raw & 31) as i32),
                5 if raw >> 5 == 0x20 => (ImmOp::Sra, (raw & 31) as i32),
                _ => return None,
            };
            Inst::Imm {
                op,
                rd,
                rs1,
                imm,
                word: true,
            }
        }
        opcode @ (0x33 | 0x3b) => {
            let word = opcode == 0x3b;
            let op = match (f7, f3, word) {
                (0, 0, _) => RegOp::Add,
                (0x20, 0, _) => RegOp::Sub,
                (0, 1, _) => RegOp::Sll,
                (0, 5, _) => RegOp::Srl,
                (0x20, 5, _) => RegOp::Sra,
                (1, 0, _) => RegOp::Mul,
                (0, 2, false) => RegOp::Slt,
                (0, 3, false) => RegOp::Sltu,
                (0, 4, false) => RegOp::Xor,
                (0, 6, false) => RegOp::Or,
                (0, 7, false) => RegOp::And,
                (1, 1, false) => RegOp::Mulh,
                (1, 2, false) => RegOp::Mulhsu,
                (1, 3, false) => RegOp::Mulhu,
                _ => return None,
            };
            Inst::Reg {
                op,
                rd,
                rs1,
                rs2,
                word,
            }
        }
        0x37 => Inst::Const {
            rd,
            value: sx(word & 0xffff_f000, 32) as u64,
        },
        0x17 => Inst::Const {
            rd,
            value: pc.wrapping_add(sx(word & 0xffff_f000, 32) as u64),
        },
        0x0f if f3 <= 1 => Inst::Nop,
        0x6f => {
            let offset = ((word >> 31) << 20)
                | (((word >> 12) & 0xff) << 12)
                | (((word >> 20) & 1) << 11)
                | (((word >> 21) & 0x3ff) << 1);
            Inst::Jal {
                rd,
                target: aligned(pc.wrapping_add(sx(offset, 21) as u64))?,
            }
        }
        0x67 if f3 == 0 => Inst::Jalr { rd, rs1, imm },
        0x63 => {
            let cond = match f3 {
                0 => Cond::Equal,
                1 => Cond::NotEqual,
                4 => Cond::Less,
                5 => Cond::GreaterEqual,
                6 => Cond::Below,
                7 => Cond::AboveEqual,
                _ => return None,
            };
            let offset = ((word >> 31) << 12)
                | (((word >> 7) & 1) << 11)
                | (((word >> 25) & 63) << 5)
                | (((word >> 8) & 15) << 1);
            Inst::Branch {
                cond,
                rs1,
                rs2,
                target: aligned(pc.wrapping_add(sx(offset, 13) as u64))?,
            }
        }
        _ => return None,
    })
}

const REGS: Reg = Reg::Rdi;
const NEXT_PC: Reg = Reg::Rsi;

fn slot(register: u32) -> i32 {
    register as i32 * 8
}

fn exit(e: &mut Emitter, next: u64, retired: u64) {
    e.mov_imm(Reg::Rax, next);
    e.store(NEXT_PC, 0, Reg::Rax);
    e.mov_imm(Reg::Rax, retired);
    e.ret();
}

fn emit_imm(e: &mut Emitter, op: ImmOp, rd: u32, rs1: u32, imm: i32, word: bool) {
    e.load(Reg::Rax, REGS, slot(rs1));
    match op {
        ImmOp::Add => e.alu_imm(Alu::Add, Reg::Rax, imm, !word),
        ImmOp::Xor => e.alu_imm(Alu::Xor, Reg::Rax, imm, true),
        ImmOp::Or => e.alu_imm(Alu::Or, Reg::Rax, imm, true),
        ImmOp::And => e.alu_imm(Alu::And, Reg::Rax, imm, true),
        ImmOp::Slt | ImmOp::Sltu => {
            e.alu_imm(Alu::Cmp, Reg::Rax, imm, true);
            let cond = if op == ImmOp::Slt {
                Cond::Less
            } else {
                Cond::Below
            };
            e.set_bool(cond, Reg::Rax);
        }
        ImmOp::Sll => e.shift_imm(Shift::Shl, Reg::Rax, imm as u8, !word),
        ImmOp::Srl => e.shift_imm(Shift::Shr, Reg::Rax, imm as u8, !word),
        ImmOp::Sra => e.shift_imm(Shift::Sar, Reg::Rax, imm as u8, !word),
    }
    if word {
        e.movsxd(Reg::Rax, Reg::Rax);
    }
    e.store(REGS, slot(rd), Reg::Rax);
}

fn emit_reg(e: &mut Emitter, op: RegOp, rd: u32, rs1: u32, rs2: u32, word: bool) {
    e.load(Reg::Rax, REGS, slot(rs1));
    e.load(Reg::Rcx, REGS, slot(rs2));
    let mut result = Reg::Rax;
    match op {
        RegOp::Add => e.alu(Alu::Add, Reg::Rax, Reg::Rcx, !word),
        RegOp::Sub => e.alu(Alu::Sub, Reg::Rax, Reg::Rcx, !word),
        RegOp::Xor => e.alu(Alu::Xor, Reg::Rax, Reg::Rcx, true),
        RegOp::Or => e.alu(Alu::Or, Reg::Rax, Reg::Rcx, true),
        RegOp::And => e.alu(Alu::And, Reg::Rax, Reg::Rcx, true),
        RegOp::Sll => e.shift_cl(Shift::Shl, Reg::Rax, !word),
        RegOp::Srl => e.shift_cl(Shift::Shr, Reg::Rax, !word),
        RegOp::Sra => e.shift_cl(Shift::Sar, Reg::Rax, !word),
        RegOp::Slt | RegOp::Sltu => {
            e.alu(Alu::Cmp, Reg::Rax, Reg::Rcx, true);
            let cond = if op == RegOp::Slt {
                Cond::Less
            } else {
                Cond::Below
            };
            e.set_bool(cond, Reg::Rax);
        }
        RegOp::Mul => e.imul(Reg::Rax, Reg::Rcx, !word),
        RegOp::Mulh | RegOp::Mulhu => {
            e.mul_full(Reg::Rcx, op == RegOp::Mulh);
            result = Reg::Rdx;
        }
        RegOp::Mulhsu => {
            // The unsigned high half, less y when x is negative.
            e.mov(Reg::R8, Reg::Rax);
            e.mul_full(Reg::Rcx, false);
            e.shift_imm(Shift::Sar, Reg::R8, 63, true);
            e.alu(Alu::And, Reg::R8, Reg::Rcx, true);
            e.alu(Alu::Sub, Reg::Rdx, Reg::R8, true);
            result = Reg::Rdx;
        }
    }
    if word {
        e.movsxd(result, result);
    }
    e.store(REGS, slot(rd), result);
}

/// Emit one instruction. Returns whether it ended the block.
fn emit(e: &mut Emitter, pc: u64, inst: Inst, retired: u64) -> bool {
    match inst {
        Inst::Imm { rd: 0, .. } | Inst::Reg { rd: 0, .. } | Inst::Const { rd: 0, .. } => {}
        Inst::Nop => {}
        Inst::Imm {
            op,
            rd,
            rs1,
            imm,
            word,
        } => emit_imm(e, op, rd, rs1, imm, word),
        Inst::Reg {
            op,
            rd,
            rs1,
            rs2,
            word,
        } => emit_reg(e, op, rd, rs1, rs2, word),
        Inst::Const { rd, value } => {
            e.mov_imm(Reg::Rax, value);
            e.store(REGS, slot(rd), Reg::Rax);
        }
        Inst::Jal { rd, target } => {
            if rd != 0 {
                e.mov_imm(Reg::Rax, pc.wrapping_add(4));
                e.store(REGS, slot(rd), Reg::Rax);
            }
            exit(e, target, retired);
            return true;
        }
        Inst::Jalr { rd, rs1, imm } => {
            e.load(Reg::Rax, REGS, slot(rs1));
            e.alu_imm(Alu::Add, Reg::Rax, imm, true);
            e.alu_imm(Alu::And, Reg::Rax, -2, true);
            e.test_imm(Reg::Rax, 2);
            let misaligned = e.jump_if(Cond::NotEqual);
            e.store(NEXT_PC, 0, Reg::Rax);
            if rd != 0 {
                e.mov_imm(Reg::Rcx, pc.wrapping_add(4));
                e.store(REGS, slot(rd), Reg::Rcx);
            }
            e.mov_imm(Reg::Rax, retired);
            e.ret();
            // Stop before the jump so the interpreter raises its trap.
            e.bind(misaligned);
            exit(e, pc, retired - 1);
            return true;
        }
        Inst::Branch {
            cond,
            rs1,
            rs2,
            target,
        } => {
            e.load(Reg::Rax, REGS, slot(rs1));
            e.load(Reg::Rcx, REGS, slot(rs2));
            e.mov_imm(Reg::Rdx, pc.wrapping_add(4));
            e.mov_imm(Reg::R8, target);
            e.alu(Alu::Cmp, Reg::Rax, Reg::Rcx, true);
            e.cmov(cond, Reg::Rdx, Reg::R8);
            e.store(NEXT_PC, 0, Reg::Rdx);
            e.mov_imm(Reg::Rax, retired);
            e.ret();
            return true;
        }
    }
    false
}

/// Translate the block starting at `pc` from its instruction words. The
/// caller passes at most the words left in the page, and the block covers
/// a prefix of them.
pub fn translate(pc: u64, words: &[u32]) -> Translation {
    let mut e = Emitter::new();
    for (index, &word) in words.iter().take(MAX_BLOCK).enumerate() {
        let here = pc.wrapping_add(4 * index as u64);
        let Some(inst) = decode(here, word) else {
            exit(&mut e, here, index as u64);
            return Translation {
                code: e.into_code(),
                len: index,
            };
        };
        if emit(&mut e, here, inst, index as u64 + 1) {
            return Translation {
                code: e.into_code(),
                len: index + 1,
            };
        }
    }
    let len = words.len().min(MAX_BLOCK);
    exit(&mut e, pc.wrapping_add(4 * len as u64), len as u64);
    Translation {
        code: e.into_code(),
        len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};

    fn words(build: impl FnOnce(&mut Assembler)) -> Vec<u32> {
        let mut asm = Assembler::new(0x1000);
        build(&mut asm);
        asm.finish()
            .unwrap()
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect()
    }

    #[test]
    fn blocks_stop_before_memory_divide_and_system_instructions() {
        let stops: [fn(&mut Assembler); 4] = [
            |a| a.ld(T0, 0, SP),
            |a| a.sd(T0, 0, SP),
            |a| a.div(T0, T1, T2),
            |a| a.ecall(),
        ];
        for stop in stops {
            let code = words(|a| {
                a.addi(T0, T0, 1);
                a.mul(T1, T0, T0);
                stop(a);
                a.addi(T0, T0, 1);
            });
            assert_eq!(translate(0x1000, &code).len, 2);
        }
    }

    #[test]
    fn branches_and_jumps_close_the_block() {
        let code = words(|a| {
            a.label("top");
            a.addi(T0, T0, 1);
            a.bne(T0, T1, "top");
            a.addi(T0, T0, 1);
        });
        assert_eq!(translate(0x1000, &code).len, 2);
        let code = words(|a| {
            a.addi(T0, T0, 1);
            a.jalr(ZERO, RA, 0);
        });
        assert_eq!(translate(0x1000, &code).len, 2);
    }

    #[test]
    fn illegal_encodings_and_misaligned_targets_are_left_to_the_interpreter() {
        // slliw with shamt bit 5, a reserved branch funct3, a jal by 2 bytes.
        for word in [0x0200_109b_u32, 0x0000_2063, 0x0020_006f] {
            assert_eq!(translate(0x1000, &[word]).len, 0);
        }
    }

    #[test]
    fn long_runs_stop_at_the_block_limit_or_the_words_given() {
        let nops = vec![0x0000_0013; MAX_BLOCK + 5];
        assert_eq!(translate(0, &nops).len, MAX_BLOCK);
        assert_eq!(translate(0, &nops[..3]).len, 3);
    }
}
