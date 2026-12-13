//! Translation of one RISC-V basic block into x86-64.
//!
//! A block is a run of integer, load and store instructions, optionally
//! closed by a branch or jump. It stops before the first instruction the
//! JIT leaves to the interpreter: divides, system and CSR instructions,
//! `fence.i`, and anything illegal. The generated code follows the
//! [`BlockFn`](super::exec) contract: `rdi` points at the guest
//! registers, `rsi` at the run's [`Context`](super::Context), and `rax`
//! returns the number of retired instructions. Every way out writes the
//! next guest PC and an [`Exit`] reason into the context.
//!
//! Loads and stores take a fast path straight into guest RAM when the
//! address is aligned and below the context's direct limit, which is only
//! nonzero while data addresses are untranslated. Otherwise they call the
//! context's access helper, which walks Sv39 like the interpreter. A
//! device address, a misaligned address or a fault leaves the block
//! before the instruction, so the interpreter runs it and raises any
//! trap. A store into the block's own code leaves right after it.

use super::Exit;
use super::x86::{Alu, Cond, Emitter, Jump, Reg, Shift};

/// Longest block the JIT translates, in instructions.
pub const MAX_BLOCK: usize = 64;

/// Byte offsets of the [`Context`](super::Context) fields that translated
/// code reads and writes.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub next_pc: i32,
    pub exit: i32,
    pub value: i32,
    pub ram: i32,
    pub limit: i32,
}

/// Where a block's code lives and how it reaches the access helper.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub pc: u64,
    /// Physical address of the block's first instruction.
    pub physical: u64,
    /// Address of the access helper translated code calls.
    pub helper: u64,
    pub layout: Layout,
}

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
/// forms, whose results are sign-extended to 64 bits. `funct3` of a load
/// or store holds its width and, for loads, whether it zero-extends.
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
    Load {
        rd: u32,
        rs1: u32,
        imm: i32,
        funct3: u32,
    },
    Store {
        rs1: u32,
        rs2: u32,
        imm: i32,
        funct3: u32,
    },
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

impl Inst {
    fn ends_block(self) -> bool {
        matches!(
            self,
            Inst::Jal { .. } | Inst::Jalr { .. } | Inst::Branch { .. }
        )
    }
}

fn sx(value: u32, bits: u32) -> i64 {
    i64::from(((value << (32 - bits)) as i32) >> (32 - bits))
}

/// Decode an instruction the JIT can run, or say why the block stops
/// before it. Jumps and branches to a misaligned target are left to the
/// interpreter, since taking them traps.
fn decode(pc: u64, word: u32) -> Result<Inst, Exit> {
    let rd = (word >> 7) & 31;
    let f3 = (word >> 12) & 7;
    let rs1 = (word >> 15) & 31;
    let rs2 = (word >> 20) & 31;
    let f7 = word >> 25;
    let raw = word >> 20;
    let imm = sx(raw, 12) as i32;
    let aligned = |target: u64| {
        if target & 3 == 0 {
            Ok(target)
        } else {
            Err(Exit::Misaligned)
        }
    };
    let unsupported = Err(Exit::Unsupported);
    Ok(match word & 0x7f {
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
                _ => return unsupported,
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
                _ => return unsupported,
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
                _ => return unsupported,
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
        0x03 if f3 != 7 => Inst::Load {
            rd,
            rs1,
            imm,
            funct3: f3,
        },
        0x23 if f3 < 4 => Inst::Store {
            rs1,
            rs2,
            imm: sx(((word >> 25) << 5) | ((word >> 7) & 31), 12) as i32,
            funct3: f3,
        },
        // A plain fence orders nothing on one hart. `fence.i` goes to the
        // interpreter, which tells the JIT to drop its cached blocks.
        0x0f if f3 == 0 => Inst::Nop,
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
                _ => return unsupported,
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
        _ => return unsupported,
    })
}

const REGS: Reg = Reg::Rdi;
const CTX: Reg = Reg::Rsi;

fn slot(register: u32) -> i32 {
    register as i32 * 8
}

/// Emits one block's code.
struct Block<'a> {
    e: Emitter,
    target: &'a Target,
    /// Physical end of the block's guest code.
    code_end: u64,
}

impl Block<'_> {
    fn layout(&self) -> Layout {
        self.target.layout
    }

    /// Leave the block for `next` after `retired` instructions.
    fn exit(&mut self, next: u64, retired: u64, reason: Exit) {
        self.e.mov_imm(Reg::Rax, reason as u64);
        self.exit_with_rax(next, retired);
    }

    /// Like [`Self::exit`] with the reason code already in `rax`.
    fn exit_with_rax(&mut self, next: u64, retired: u64) {
        let layout = self.layout();
        self.e.store(CTX, layout.exit, Reg::Rax);
        self.e.mov_imm(Reg::Rax, next);
        self.e.store(CTX, layout.next_pc, Reg::Rax);
        self.e.mov_imm(Reg::Rax, retired);
        self.e.ret();
    }

    /// Put the effective address `rs1 + imm` in `rax` and jump to the
    /// returned slow path unless `size` bytes there are directly mapped
    /// RAM.
    fn fast_path(&mut self, rs1: u32, imm: i32, size: u8) -> Vec<Jump> {
        let limit = self.layout().limit;
        let e = &mut self.e;
        e.load(Reg::Rax, REGS, slot(rs1));
        if imm != 0 {
            e.alu_imm(Alu::Add, Reg::Rax, imm, true);
        }
        let mut slow = Vec::new();
        if size > 1 {
            e.test_imm(Reg::Rax, i32::from(size) - 1);
            slow.push(e.jump_if(Cond::NotEqual));
        }
        e.load(Reg::Rcx, CTX, limit);
        e.alu(Alu::Cmp, Reg::Rax, Reg::Rcx, true);
        slow.push(e.jump_if(Cond::AboveEqual));
        slow
    }

    /// Call the access helper for the address in `rax` and, for a store,
    /// the value in `rcx`. The helper's status lands in `rax`.
    fn call_helper(&mut self, funct3: u32, store: bool) {
        let e = &mut self.e;
        // Entry left rsp 8 below a 16-byte boundary; three slots realign it.
        e.push(REGS);
        e.push(CTX);
        e.alu_imm(Alu::Sub, Reg::Rsp, 8, true);
        e.mov(Reg::Rdi, CTX);
        e.mov(Reg::Rsi, Reg::Rax);
        e.mov_imm(Reg::Rdx, u64::from(funct3) | if store { 8 } else { 0 });
        e.mov_imm(Reg::Rax, self.target.helper);
        e.call(Reg::Rax);
        e.alu_imm(Alu::Add, Reg::Rsp, 8, true);
        e.pop(CTX);
        e.pop(REGS);
    }

    fn load(&mut self, pc: u64, index: u64, rd: u32, rs1: u32, imm: i32, funct3: u32) {
        let size = 1 << (funct3 & 3);
        let layout = self.layout();
        let slow = self.fast_path(rs1, imm, size);
        self.e.load(Reg::Rcx, CTX, layout.ram);
        self.e
            .load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, size, funct3 & 4 == 0);
        let done = self.e.jump();
        for jump in slow {
            self.e.bind(jump);
        }
        self.call_helper(funct3, false);
        self.e.alu_imm(Alu::Cmp, Reg::Rax, 0, true);
        let ok = self.e.jump_if(Cond::Equal);
        self.exit_with_rax(pc, index);
        self.e.bind(ok);
        self.e.load(Reg::Rdx, CTX, layout.value);
        self.e.bind(done);
        if rd != 0 {
            self.e.store(REGS, slot(rd), Reg::Rdx);
        }
    }

    fn store(&mut self, pc: u64, index: u64, rs1: u32, rs2: u32, imm: i32, funct3: u32) {
        let size = 1 << funct3;
        let layout = self.layout();
        let next = pc.wrapping_add(4);
        let slow = self.fast_path(rs1, imm, size);
        let e = &mut self.e;
        e.load(Reg::Rdx, REGS, slot(rs2));
        e.load(Reg::R8, CTX, layout.ram);
        e.store_indexed(Reg::R8, Reg::Rax, Reg::Rdx, size);
        // Untranslated, so the physical code range applies as is.
        e.mov_imm(Reg::Rcx, self.code_end);
        e.alu(Alu::Cmp, Reg::Rax, Reg::Rcx, true);
        let past = e.jump_if(Cond::AboveEqual);
        e.mov(Reg::Rcx, Reg::Rax);
        e.alu_imm(Alu::Add, Reg::Rcx, i32::from(size), true);
        e.mov_imm(Reg::Rdx, self.target.physical);
        e.alu(Alu::Cmp, Reg::Rcx, Reg::Rdx, true);
        let before = e.jump_if(Cond::BelowEqual);
        self.exit(next, index + 1, Exit::CodeWrite);
        for jump in slow {
            self.e.bind(jump);
        }
        self.e.load(Reg::Rcx, REGS, slot(rs2));
        self.call_helper(funct3, true);
        self.e.alu_imm(Alu::Cmp, Reg::Rax, 0, true);
        let ok = self.e.jump_if(Cond::Equal);
        self.e
            .alu_imm(Alu::Cmp, Reg::Rax, Exit::CodeWrite as i32, true);
        let missed = self.e.jump_if(Cond::NotEqual);
        self.exit(next, index + 1, Exit::CodeWrite);
        self.e.bind(missed);
        self.exit_with_rax(pc, index);
        for jump in [ok, past, before] {
            self.e.bind(jump);
        }
    }

    fn imm(&mut self, op: ImmOp, rd: u32, rs1: u32, imm: i32, word: bool) {
        let e = &mut self.e;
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

    fn reg(&mut self, op: RegOp, rd: u32, rs1: u32, rs2: u32, word: bool) {
        let e = &mut self.e;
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

    /// Emit instruction number `index` of the block, at `pc`.
    fn emit(&mut self, pc: u64, index: u64, inst: Inst) {
        let retired = index + 1;
        match inst {
            Inst::Imm { rd: 0, .. } | Inst::Reg { rd: 0, .. } | Inst::Const { rd: 0, .. } => {}
            Inst::Nop => {}
            Inst::Imm {
                op,
                rd,
                rs1,
                imm,
                word,
            } => self.imm(op, rd, rs1, imm, word),
            Inst::Reg {
                op,
                rd,
                rs1,
                rs2,
                word,
            } => self.reg(op, rd, rs1, rs2, word),
            Inst::Const { rd, value } => {
                self.e.mov_imm(Reg::Rax, value);
                self.e.store(REGS, slot(rd), Reg::Rax);
            }
            Inst::Load {
                rd,
                rs1,
                imm,
                funct3,
            } => self.load(pc, index, rd, rs1, imm, funct3),
            Inst::Store {
                rs1,
                rs2,
                imm,
                funct3,
            } => self.store(pc, index, rs1, rs2, imm, funct3),
            Inst::Jal { rd, target } => {
                if rd != 0 {
                    self.e.mov_imm(Reg::Rax, pc.wrapping_add(4));
                    self.e.store(REGS, slot(rd), Reg::Rax);
                }
                self.exit(target, retired, Exit::Jump);
            }
            Inst::Jalr { rd, rs1, imm } => {
                let layout = self.layout();
                let e = &mut self.e;
                e.load(Reg::Rax, REGS, slot(rs1));
                e.alu_imm(Alu::Add, Reg::Rax, imm, true);
                e.alu_imm(Alu::And, Reg::Rax, -2, true);
                e.test_imm(Reg::Rax, 2);
                let misaligned = e.jump_if(Cond::NotEqual);
                e.store(CTX, layout.next_pc, Reg::Rax);
                if rd != 0 {
                    e.mov_imm(Reg::Rcx, pc.wrapping_add(4));
                    e.store(REGS, slot(rd), Reg::Rcx);
                }
                e.mov_imm(Reg::Rax, Exit::Jump as u64);
                e.store(CTX, layout.exit, Reg::Rax);
                e.mov_imm(Reg::Rax, retired);
                e.ret();
                // Stop before the jump so the interpreter raises its trap.
                e.bind(misaligned);
                self.exit(pc, index, Exit::Misaligned);
            }
            Inst::Branch {
                cond,
                rs1,
                rs2,
                target,
            } => {
                let layout = self.layout();
                let e = &mut self.e;
                e.load(Reg::Rax, REGS, slot(rs1));
                e.load(Reg::Rcx, REGS, slot(rs2));
                e.mov_imm(Reg::Rdx, pc.wrapping_add(4));
                e.mov_imm(Reg::R8, target);
                e.mov_imm(Reg::R9, Exit::BranchNotTaken as u64);
                e.mov_imm(Reg::R10, Exit::BranchTaken as u64);
                e.alu(Alu::Cmp, Reg::Rax, Reg::Rcx, true);
                e.cmov(cond, Reg::Rdx, Reg::R8);
                e.cmov(cond, Reg::R9, Reg::R10);
                e.store(CTX, layout.next_pc, Reg::Rdx);
                e.store(CTX, layout.exit, Reg::R9);
                e.mov_imm(Reg::Rax, retired);
                e.ret();
            }
        }
    }
}

/// Translate the block starting at `target.pc` from its instruction
/// words. The caller passes at most the words left in the page, and the
/// block covers a prefix of them.
pub fn translate(target: &Target, words: &[u32]) -> Translation {
    let mut insts = Vec::new();
    let mut stop = Exit::End;
    for (index, &word) in words.iter().take(MAX_BLOCK).enumerate() {
        match decode(target.pc.wrapping_add(4 * index as u64), word) {
            Ok(inst) => {
                insts.push(inst);
                if inst.ends_block() {
                    break;
                }
            }
            Err(reason) => {
                stop = reason;
                break;
            }
        }
    }
    let len = insts.len();
    let mut block = Block {
        e: Emitter::new(),
        target,
        code_end: target.physical + 4 * len as u64,
    };
    for (index, &inst) in insts.iter().enumerate() {
        let pc = target.pc.wrapping_add(4 * index as u64);
        block.emit(pc, index as u64, inst);
    }
    if !insts.last().is_some_and(|inst| inst.ends_block()) {
        block.exit(target.pc.wrapping_add(4 * len as u64), len as u64, stop);
    }
    Translation {
        code: block.e.into_code(),
        len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};

    const TARGET: Target = Target {
        pc: 0x1000,
        physical: 0x1000,
        helper: 0,
        layout: Layout {
            next_pc: 0,
            exit: 8,
            value: 16,
            ram: 24,
            limit: 32,
        },
    };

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

    fn len(words: &[u32]) -> usize {
        translate(&TARGET, words).len
    }

    #[test]
    fn blocks_stop_before_divide_system_and_fence_i() {
        let stops: [fn(&mut Assembler); 4] = [
            |a| a.div(T0, T1, T2),
            |a| a.ecall(),
            |a| a.csrw(0x340, T0),
            |a| a.word(0x0000_100f),
        ];
        for stop in stops {
            let code = words(|a| {
                a.addi(T0, T0, 1);
                a.mul(T1, T0, T0);
                stop(a);
                a.addi(T0, T0, 1);
            });
            assert_eq!(len(&code), 2);
        }
    }

    #[test]
    fn loads_and_stores_of_every_width_stay_in_the_block() {
        let code = words(|a| {
            a.ld(T0, 0, SP);
            a.sd(T0, 8, SP);
            a.word(0x0001_0283); // lb t0, 0(sp)
            a.word(0x0001_4283); // lbu t0, 0(sp)
            a.word(0x0001_1283); // lh t0, 0(sp)
            a.word(0x0001_5283); // lhu t0, 0(sp)
            a.word(0x0001_2283); // lw t0, 0(sp)
            a.word(0x0001_6283); // lwu t0, 0(sp)
            a.word(0x0051_0023); // sb t0, 0(sp)
            a.word(0x0051_1023); // sh t0, 0(sp)
            a.word(0x0051_2023); // sw t0, 0(sp)
            a.word(0x0001_7283); // reserved load width
        });
        assert_eq!(len(&code), 11);
    }

    #[test]
    fn branches_and_jumps_close_the_block() {
        let code = words(|a| {
            a.label("top");
            a.addi(T0, T0, 1);
            a.bne(T0, T1, "top");
            a.addi(T0, T0, 1);
        });
        assert_eq!(len(&code), 2);
        let code = words(|a| {
            a.addi(T0, T0, 1);
            a.jalr(ZERO, RA, 0);
        });
        assert_eq!(len(&code), 2);
    }

    #[test]
    fn illegal_encodings_and_misaligned_targets_are_left_to_the_interpreter() {
        // slliw with shamt bit 5, a reserved branch funct3, a jal by 2 bytes.
        for word in [0x0200_109b_u32, 0x0000_2063, 0x0020_006f] {
            assert_eq!(len(&[word]), 0);
        }
        assert_eq!(decode(0x1000, 0x0020_006f), Err(Exit::Misaligned));
        assert_eq!(decode(0x1000, 0x0000_2063), Err(Exit::Unsupported));
    }

    #[test]
    fn long_runs_stop_at_the_block_limit_or_the_words_given() {
        let nops = vec![0x0000_0013; MAX_BLOCK + 5];
        assert_eq!(len(&nops), MAX_BLOCK);
        assert_eq!(len(&nops[..3]), 3);
    }
}
