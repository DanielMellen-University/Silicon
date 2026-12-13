//! A small RV64IM assembler for guest code written as Rust calls.
//!
//! Each method appends one instruction or directive, in the same operand
//! order as the GNU assembler (`ld(rd, offset, base)`, `sd(src, offset,
//! base)`). Branches, jumps, `la` and `address` may name labels that are
//! defined later. [`Assembler::finish`] lays out the string pool and the
//! zero-filled `.bss` area after the code, resolves every label and
//! reports the first error.
//!
//! ```
//! use silicon::asm::{Assembler, reg::*};
//! use silicon::cpu::Cpu;
//!
//! let mut a = Assembler::new(0);
//! a.li(A0, 5);
//! a.label("loop");
//! a.addi(A0, A0, -1);
//! a.bnez(A0, "loop");
//! a.ebreak();
//! let program = a.finish().unwrap();
//!
//! let mut cpu = Cpu::new(64, 0);
//! cpu.memory.write(0, &program.bytes).unwrap();
//! while cpu.step().is_ok() {}
//! assert_eq!(cpu.reg(10), 0);
//! ```

use std::collections::BTreeMap;

/// One of the 32 integer registers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reg(u8);

impl Reg {
    /// Register `x<index>`. Panics when `index` is not below 32.
    pub const fn x(index: u8) -> Self {
        assert!(index < 32);
        Self(index)
    }

    pub fn index(self) -> usize {
        usize::from(self.0)
    }

    fn bits(self) -> u32 {
        u32::from(self.0)
    }
}

/// Integer registers by their ABI names.
pub mod reg {
    use super::Reg;

    pub const ZERO: Reg = Reg::x(0);
    pub const RA: Reg = Reg::x(1);
    pub const SP: Reg = Reg::x(2);
    pub const GP: Reg = Reg::x(3);
    pub const TP: Reg = Reg::x(4);
    pub const T0: Reg = Reg::x(5);
    pub const T1: Reg = Reg::x(6);
    pub const T2: Reg = Reg::x(7);
    pub const S0: Reg = Reg::x(8);
    pub const S1: Reg = Reg::x(9);
    pub const A0: Reg = Reg::x(10);
    pub const A1: Reg = Reg::x(11);
    pub const A2: Reg = Reg::x(12);
    pub const A3: Reg = Reg::x(13);
    pub const A4: Reg = Reg::x(14);
    pub const A5: Reg = Reg::x(15);
    pub const A6: Reg = Reg::x(16);
    pub const A7: Reg = Reg::x(17);
    pub const S2: Reg = Reg::x(18);
    pub const S3: Reg = Reg::x(19);
    pub const S4: Reg = Reg::x(20);
    pub const S5: Reg = Reg::x(21);
    pub const S6: Reg = Reg::x(22);
    pub const S7: Reg = Reg::x(23);
    pub const S8: Reg = Reg::x(24);
    pub const S9: Reg = Reg::x(25);
    pub const S10: Reg = Reg::x(26);
    pub const S11: Reg = Reg::x(27);
    pub const T3: Reg = Reg::x(28);
    pub const T4: Reg = Reg::x(29);
    pub const T5: Reg = Reg::x(30);
    pub const T6: Reg = Reg::x(31);
}

use reg::{RA, ZERO};

/// Why a program could not be assembled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AsmError {
    DuplicateLabel(String),
    UnknownLabel(String),
    /// An immediate or label offset does not fit its field at `at`.
    OutOfRange {
        at: u64,
        value: i64,
    },
}

/// An assembled image: `bytes` load at `base`, followed by `bss_size`
/// zero bytes.
#[derive(Clone, Debug)]
pub struct Program {
    pub base: u64,
    pub bytes: Vec<u8>,
    pub bss_size: u64,
    labels: BTreeMap<String, u64>,
}

impl Program {
    /// Address of a label, including string pool and `.bss` labels.
    pub fn label(&self, name: &str) -> Option<u64> {
        self.labels.get(name).copied()
    }

    /// First address past the image and its `.bss`.
    pub fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64 + self.bss_size
    }
}

#[derive(Clone, Copy, Debug)]
enum Fix {
    Branch,
    Jump,
    /// An `auipc` and `addi` pair.
    PcRel,
    Absolute,
}

#[derive(Debug)]
struct Fixup {
    offset: usize,
    label: String,
    kind: Fix,
}

/// Builds one program image at a fixed base address.
#[derive(Debug)]
pub struct Assembler {
    base: u64,
    bytes: Vec<u8>,
    labels: BTreeMap<String, u64>,
    fixups: Vec<Fixup>,
    strings: Vec<(String, String)>,
    bss: Vec<(String, u64, u64)>,
    error: Option<AsmError>,
}

fn fits(value: i64, bits: u32) -> bool {
    let limit = 1_i64 << (bits - 1);
    (-limit..limit).contains(&value)
}

fn b_bits(offset: u32) -> u32 {
    ((offset >> 12) & 1) << 31
        | ((offset >> 5) & 0x3f) << 25
        | ((offset >> 1) & 0xf) << 8
        | ((offset >> 11) & 1) << 7
}

fn j_bits(offset: u32) -> u32 {
    ((offset >> 20) & 1) << 31
        | ((offset >> 1) & 0x3ff) << 21
        | ((offset >> 11) & 1) << 20
        | ((offset >> 12) & 0xff) << 12
}

impl Assembler {
    pub fn new(base: u64) -> Self {
        Self {
            base,
            bytes: Vec::new(),
            labels: BTreeMap::new(),
            fixups: Vec::new(),
            strings: Vec::new(),
            bss: Vec::new(),
            error: None,
        }
    }

    /// Address the next byte will be placed at.
    pub fn here(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }

    fn fail(&mut self, error: AsmError) {
        self.error.get_or_insert(error);
    }

    fn define(&mut self, name: &str, address: u64) {
        if self.labels.insert(name.to_owned(), address).is_some() {
            self.fail(AsmError::DuplicateLabel(name.to_owned()));
        }
    }

    /// Name the current address.
    pub fn label(&mut self, name: &str) {
        self.define(name, self.here());
    }

    fn fixup(&mut self, label: &str, kind: Fix) {
        self.fixups.push(Fixup {
            offset: self.bytes.len(),
            label: label.to_owned(),
            kind,
        });
    }

    /// Check that `value` fits a signed field and return its low bits.
    fn imm(&mut self, value: i64, bits: u32) -> u32 {
        if !fits(value, bits) {
            self.fail(AsmError::OutOfRange {
                at: self.here(),
                value,
            });
        }
        (value as u32) & ((1 << bits) - 1)
    }

    pub fn word(&mut self, word: u32) {
        self.bytes.extend_from_slice(&word.to_le_bytes());
    }

    pub fn dword(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub fn bytes(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    /// A NUL-terminated string.
    pub fn asciz(&mut self, text: &str) {
        self.bytes(text.as_bytes());
        self.bytes.push(0);
    }

    /// Pad with zero bytes up to a multiple of `alignment`.
    pub fn align(&mut self, alignment: u64) {
        while !self.here().is_multiple_of(alignment) {
            self.bytes.push(0);
        }
    }

    /// The 64-bit absolute address of a label.
    pub fn address(&mut self, label: &str) {
        self.fixup(label, Fix::Absolute);
        self.dword(0);
    }

    /// Reserve `size` zero bytes in `.bss`, after the image.
    pub fn bss(&mut self, label: &str, size: u64, alignment: u64) {
        self.bss.push((label.to_owned(), size, alignment));
    }

    fn r(&mut self, funct7: u32, rs2: Reg, rs1: Reg, funct3: u32, rd: Reg, opcode: u32) {
        self.word(
            funct7 << 25
                | rs2.bits() << 20
                | rs1.bits() << 15
                | funct3 << 12
                | rd.bits() << 7
                | opcode,
        );
    }

    fn i(&mut self, imm: i64, rs1: Reg, funct3: u32, rd: Reg, opcode: u32) {
        let imm = self.imm(imm, 12);
        self.word(imm << 20 | rs1.bits() << 15 | funct3 << 12 | rd.bits() << 7 | opcode);
    }

    fn s(&mut self, imm: i64, rs2: Reg, rs1: Reg, funct3: u32) {
        let imm = self.imm(imm, 12);
        self.word(
            (imm >> 5) << 25
                | rs2.bits() << 20
                | rs1.bits() << 15
                | funct3 << 12
                | (imm & 31) << 7
                | 0x23,
        );
    }

    fn shift(&mut self, high: u32, rs1: Reg, funct3: u32, rd: Reg, shamt: u32) {
        if shamt > 63 {
            self.fail(AsmError::OutOfRange {
                at: self.here(),
                value: i64::from(shamt),
            });
        }
        self.word(
            high << 20
                | (shamt & 63) << 20
                | rs1.bits() << 15
                | funct3 << 12
                | rd.bits() << 7
                | 0x13,
        );
    }

    fn branch(&mut self, funct3: u32, rs1: Reg, rs2: Reg, label: &str) {
        self.fixup(label, Fix::Branch);
        self.word(rs2.bits() << 20 | rs1.bits() << 15 | funct3 << 12 | 0x63);
    }

    fn csr(&mut self, funct3: u32, rd: Reg, csr: u16, rs1: Reg) {
        self.word(
            u32::from(csr & 0xfff) << 20 | rs1.bits() << 15 | funct3 << 12 | rd.bits() << 7 | 0x73,
        );
    }

    pub fn add(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 0, rd, 0x33);
    }

    pub fn sub(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0x20, rs2, rs1, 0, rd, 0x33);
    }

    pub fn sll(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 1, rd, 0x33);
    }

    pub fn slt(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 2, rd, 0x33);
    }

    pub fn sltu(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 3, rd, 0x33);
    }

    pub fn xor(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 4, rd, 0x33);
    }

    pub fn srl(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 5, rd, 0x33);
    }

    pub fn sra(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0x20, rs2, rs1, 5, rd, 0x33);
    }

    pub fn or(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 6, rd, 0x33);
    }

    pub fn and(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(0, rs2, rs1, 7, rd, 0x33);
    }

    pub fn mul(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(1, rs2, rs1, 0, rd, 0x33);
    }

    pub fn div(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(1, rs2, rs1, 4, rd, 0x33);
    }

    pub fn divu(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(1, rs2, rs1, 5, rd, 0x33);
    }

    pub fn rem(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(1, rs2, rs1, 6, rd, 0x33);
    }

    pub fn remu(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.r(1, rs2, rs1, 7, rd, 0x33);
    }

    pub fn addi(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 0, rd, 0x13);
    }

    pub fn addiw(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 0, rd, 0x1b);
    }

    pub fn slti(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 2, rd, 0x13);
    }

    pub fn sltiu(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 3, rd, 0x13);
    }

    pub fn xori(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 4, rd, 0x13);
    }

    pub fn ori(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 6, rd, 0x13);
    }

    pub fn andi(&mut self, rd: Reg, rs1: Reg, imm: i64) {
        self.i(imm, rs1, 7, rd, 0x13);
    }

    pub fn slli(&mut self, rd: Reg, rs1: Reg, shamt: u32) {
        self.shift(0, rs1, 1, rd, shamt);
    }

    pub fn srli(&mut self, rd: Reg, rs1: Reg, shamt: u32) {
        self.shift(0, rs1, 5, rd, shamt);
    }

    pub fn srai(&mut self, rd: Reg, rs1: Reg, shamt: u32) {
        self.shift(0x400, rs1, 5, rd, shamt);
    }

    pub fn lb(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 0, rd, 0x03);
    }

    pub fn lh(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 1, rd, 0x03);
    }

    pub fn lw(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 2, rd, 0x03);
    }

    pub fn ld(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 3, rd, 0x03);
    }

    pub fn lbu(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 4, rd, 0x03);
    }

    pub fn lhu(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 5, rd, 0x03);
    }

    pub fn lwu(&mut self, rd: Reg, offset: i64, base: Reg) {
        self.i(offset, base, 6, rd, 0x03);
    }

    pub fn sb(&mut self, src: Reg, offset: i64, base: Reg) {
        self.s(offset, src, base, 0);
    }

    pub fn sh(&mut self, src: Reg, offset: i64, base: Reg) {
        self.s(offset, src, base, 1);
    }

    pub fn sw(&mut self, src: Reg, offset: i64, base: Reg) {
        self.s(offset, src, base, 2);
    }

    pub fn sd(&mut self, src: Reg, offset: i64, base: Reg) {
        self.s(offset, src, base, 3);
    }

    fn upper(&mut self, imm20: u32) -> u32 {
        if imm20 >= 1 << 20 {
            self.fail(AsmError::OutOfRange {
                at: self.here(),
                value: i64::from(imm20),
            });
        }
        imm20 & 0xf_ffff
    }

    /// `lui rd, imm20`: `imm20` is the raw 20-bit upper field.
    pub fn lui(&mut self, rd: Reg, imm20: u32) {
        let imm = self.upper(imm20);
        self.word(imm << 12 | rd.bits() << 7 | 0x37);
    }

    /// `auipc rd, imm20`: `imm20` is the raw 20-bit upper field.
    pub fn auipc(&mut self, rd: Reg, imm20: u32) {
        let imm = self.upper(imm20);
        self.word(imm << 12 | rd.bits() << 7 | 0x17);
    }

    pub fn jal(&mut self, rd: Reg, label: &str) {
        self.fixup(label, Fix::Jump);
        self.word(rd.bits() << 7 | 0x6f);
    }

    pub fn jalr(&mut self, rd: Reg, rs1: Reg, offset: i64) {
        self.i(offset, rs1, 0, rd, 0x67);
    }

    pub fn beq(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(0, rs1, rs2, label);
    }

    pub fn bne(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(1, rs1, rs2, label);
    }

    pub fn blt(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(4, rs1, rs2, label);
    }

    pub fn bge(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(5, rs1, rs2, label);
    }

    pub fn bltu(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(6, rs1, rs2, label);
    }

    pub fn bgeu(&mut self, rs1: Reg, rs2: Reg, label: &str) {
        self.branch(7, rs1, rs2, label);
    }

    pub fn csrrw(&mut self, rd: Reg, csr: u16, rs1: Reg) {
        self.csr(1, rd, csr, rs1);
    }

    pub fn csrrs(&mut self, rd: Reg, csr: u16, rs1: Reg) {
        self.csr(2, rd, csr, rs1);
    }

    pub fn csrrc(&mut self, rd: Reg, csr: u16, rs1: Reg) {
        self.csr(3, rd, csr, rs1);
    }

    pub fn ecall(&mut self) {
        self.word(0x0000_0073);
    }

    pub fn ebreak(&mut self) {
        self.word(0x0010_0073);
    }

    pub fn mret(&mut self) {
        self.word(0x3020_0073);
    }

    pub fn sret(&mut self) {
        self.word(0x1020_0073);
    }

    /// `sfence.vma zero, zero`: order page table writes before later
    /// translations.
    pub fn sfence_vma(&mut self) {
        self.word(0x1200_0073);
    }

    pub fn nop(&mut self) {
        self.addi(ZERO, ZERO, 0);
    }

    pub fn mv(&mut self, rd: Reg, rs: Reg) {
        self.addi(rd, rs, 0);
    }

    /// Load any 64-bit constant in one to eight instructions.
    pub fn li(&mut self, rd: Reg, value: i64) {
        let low = value << 52 >> 52;
        if low == value {
            self.addi(rd, ZERO, value);
        } else if i32::try_from(value).is_ok() {
            self.lui(rd, ((value - low) >> 12) as u32 & 0xf_ffff);
            if low != 0 {
                self.addiw(rd, rd, low);
            }
        } else {
            let high = ((i128::from(value) - i128::from(low)) >> 12) as i64;
            self.li(rd, high);
            self.slli(rd, rd, 12);
            if low != 0 {
                self.addi(rd, rd, low);
            }
        }
    }

    /// Load the address of a label with `auipc` and `addi`.
    pub fn la(&mut self, rd: Reg, label: &str) {
        self.fixup(label, Fix::PcRel);
        self.auipc(rd, 0);
        self.addi(rd, rd, 0);
    }

    /// Load the address of a NUL-terminated copy of `text` kept in the
    /// string pool after the code. Identical strings share one copy.
    pub fn la_str(&mut self, rd: Reg, text: &str) {
        let label = match self.strings.iter().find(|(_, known)| known == text) {
            Some((label, _)) => label.clone(),
            None => {
                let label = format!(".str{}", self.strings.len());
                self.strings.push((label.clone(), text.to_owned()));
                label
            }
        };
        self.la(rd, &label);
    }

    pub fn csrr(&mut self, rd: Reg, csr: u16) {
        self.csrrs(rd, csr, ZERO);
    }

    pub fn csrw(&mut self, csr: u16, rs: Reg) {
        self.csrrw(ZERO, csr, rs);
    }

    pub fn csrs(&mut self, csr: u16, rs: Reg) {
        self.csrrs(ZERO, csr, rs);
    }

    pub fn csrc(&mut self, csr: u16, rs: Reg) {
        self.csrrc(ZERO, csr, rs);
    }

    pub fn j(&mut self, label: &str) {
        self.jal(ZERO, label);
    }

    pub fn jr(&mut self, rs: Reg) {
        self.jalr(ZERO, rs, 0);
    }

    pub fn call(&mut self, label: &str) {
        self.jal(RA, label);
    }

    pub fn ret(&mut self) {
        self.jalr(ZERO, RA, 0);
    }

    pub fn beqz(&mut self, rs: Reg, label: &str) {
        self.beq(rs, ZERO, label);
    }

    pub fn bnez(&mut self, rs: Reg, label: &str) {
        self.bne(rs, ZERO, label);
    }

    pub fn bltz(&mut self, rs: Reg, label: &str) {
        self.blt(rs, ZERO, label);
    }

    fn patch(&mut self, offset: usize, bits: u32) {
        let word = u32::from_le_bytes(self.bytes[offset..offset + 4].try_into().unwrap());
        self.bytes[offset..offset + 4].copy_from_slice(&(word | bits).to_le_bytes());
    }

    fn resolve(&mut self, fix: Fixup) {
        let Some(&target) = self.labels.get(&fix.label) else {
            self.fail(AsmError::UnknownLabel(fix.label));
            return;
        };
        let at = self.base + fix.offset as u64;
        let delta = target.wrapping_sub(at) as i64;
        let out_of_range = AsmError::OutOfRange { at, value: delta };
        match fix.kind {
            Fix::Branch | Fix::Jump => {
                let (bits, encode): (u32, fn(u32) -> u32) = match fix.kind {
                    Fix::Branch => (13, b_bits),
                    _ => (21, j_bits),
                };
                if !fits(delta, bits) || delta & 1 != 0 {
                    return self.fail(out_of_range);
                }
                self.patch(fix.offset, encode(delta as u32));
            }
            Fix::PcRel => {
                let high = (delta + 0x800) >> 12;
                let low = delta - (high << 12);
                if !fits(high, 20) {
                    return self.fail(out_of_range);
                }
                self.patch(fix.offset, (high as u32 & 0xf_ffff) << 12);
                self.patch(fix.offset + 4, (low as u32 & 0xfff) << 20);
            }
            Fix::Absolute => {
                self.bytes[fix.offset..fix.offset + 8].copy_from_slice(&target.to_le_bytes());
            }
        }
    }

    /// Lay out the string pool and `.bss`, then resolve every label.
    pub fn finish(mut self) -> Result<Program, AsmError> {
        for (label, text) in std::mem::take(&mut self.strings) {
            self.label(&label);
            self.asciz(&text);
        }
        self.align(4);
        let mut end = self.here();
        for (label, size, alignment) in std::mem::take(&mut self.bss) {
            end = end.next_multiple_of(alignment.max(1));
            self.define(&label, end);
            end += size;
        }
        for fix in std::mem::take(&mut self.fixups) {
            self.resolve(fix);
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(Program {
            bss_size: end - self.here(),
            base: self.base,
            bytes: self.bytes,
            labels: self.labels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::reg::*;
    use super::*;
    use crate::cpu::{Cpu, Trap};

    fn words(build: impl FnOnce(&mut Assembler)) -> Vec<u32> {
        let mut a = Assembler::new(0);
        build(&mut a);
        let program = a.finish().unwrap();
        program
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect()
    }

    /// Run a program at address 0 until it hits `ebreak`.
    fn run(program: &Program) -> Cpu {
        let mut cpu = Cpu::new(0x4000, 0);
        cpu.memory.write(0, &program.bytes).unwrap();
        for _ in 0..10_000 {
            match cpu.step() {
                Ok(()) => (),
                Err(Trap::Breakpoint) => return cpu,
                Err(trap) => panic!("{trap:?} at {:#x}", cpu.pc()),
            }
        }
        panic!("program did not stop");
    }

    #[test]
    fn encodings_match_hand_assembled_words() {
        let got = words(|a| {
            a.addi(Reg::x(1), ZERO, 42);
            a.mul(Reg::x(3), Reg::x(1), Reg::x(2));
            a.sd(Reg::x(3), 64, ZERO);
            a.ld(Reg::x(4), 64, ZERO);
            a.lui(Reg::x(1), 0xfffff);
            a.auipc(Reg::x(2), 0);
            a.jalr(Reg::x(4), Reg::x(2), 12);
            a.csrw(0x341, Reg::x(1));
            a.csrr(Reg::x(5), 0x342);
            a.sb(Reg::x(2), -2, Reg::x(1));
            a.srai(Reg::x(1), Reg::x(1), 63);
            a.ecall();
            a.mret();
            a.sret();
            a.sfence_vma();
        });
        assert_eq!(
            got,
            [
                0x02a0_0093,
                0x0220_81b3,
                0x0430_3023,
                0x0400_3203,
                0xffff_f0b7,
                0x0000_0117,
                0x00c1_0267,
                0x3410_9073,
                0x3420_22f3,
                0xfe20_8f23,
                0x43f0_d093,
                0x0000_0073,
                0x3020_0073,
                0x1020_0073,
                0x1200_0073,
            ]
        );
    }

    #[test]
    fn branches_and_jumps_resolve_forward_and_backward_labels() {
        let got = words(|a| {
            a.label("top");
            a.beq(Reg::x(2), Reg::x(2), "skip");
            a.nop();
            a.label("skip");
            a.jal(Reg::x(3), "top");
            a.bne(Reg::x(1), ZERO, "top");
        });
        assert_eq!(got[0], 0x0021_0463); // beq x2, x2, +8
        assert_eq!(got[2], 0xff9f_f1ef); // jal x3, -8
        assert_eq!(got[3], 0xfe00_9ae3); // bne x1, x0, -12
    }

    #[test]
    fn li_loads_every_shape_of_constant() {
        for value in [
            0,
            1,
            -1,
            2047,
            -2048,
            2048,
            -2049,
            0x7fff_ffff,
            -0x8000_0000,
            0x8000_0000,
            0x1_0000_0000,
            0x0200_bff8,
            0x1234_5678_9abc_def0,
            -0x1234_5678_9abc,
            i64::MAX,
            i64::MIN,
        ] {
            let mut a = Assembler::new(0);
            a.li(A0, value);
            a.ebreak();
            let cpu = run(&a.finish().unwrap());
            assert_eq!(cpu.reg(10), value as u64, "{value:#x}");
        }
    }

    #[test]
    fn la_strings_bss_and_absolute_addresses_resolve_at_any_base() {
        let mut a = Assembler::new(0x100);
        a.la(A0, "table");
        a.ld(A1, 0, A0);
        a.la_str(A2, "hi");
        a.la_str(A3, "hi");
        a.la(A4, "buffer");
        a.ebreak();
        a.align(8);
        a.label("table");
        a.address("buffer");
        a.bss("buffer", 64, 16);
        let program = a.finish().unwrap();
        let buffer = program.label("buffer").unwrap();
        assert_eq!(buffer % 16, 0);
        assert!(buffer >= program.base + program.bytes.len() as u64);
        assert_eq!(program.end(), buffer + 64);

        let mut cpu = Cpu::new(0x1000, 0x100);
        cpu.memory.write(0x100, &program.bytes).unwrap();
        while cpu.step().is_ok() {}
        assert_eq!(cpu.reg(10), program.label("table").unwrap());
        assert_eq!(cpu.reg(11), buffer);
        assert_eq!(cpu.reg(12), cpu.reg(13));
        assert_eq!(cpu.memory.read(cpu.reg(12), 3).unwrap(), b"hi\0");
        assert_eq!(cpu.reg(14), buffer);
    }

    #[test]
    fn a_counting_loop_runs_on_the_interpreter() {
        let mut a = Assembler::new(0);
        a.li(A0, 0);
        a.li(T0, 10);
        a.label("loop");
        a.add(A0, A0, T0);
        a.addi(T0, T0, -1);
        a.bnez(T0, "loop");
        a.call("double");
        a.ebreak();
        a.label("double");
        a.slli(A0, A0, 1);
        a.ret();
        assert_eq!(run(&a.finish().unwrap()).reg(10), 110);
    }

    #[test]
    fn errors_report_labels_and_ranges() {
        let mut a = Assembler::new(0);
        a.j("nowhere");
        assert_eq!(
            a.finish().unwrap_err(),
            AsmError::UnknownLabel("nowhere".into())
        );

        let mut a = Assembler::new(0);
        a.label("x");
        a.label("x");
        assert_eq!(
            a.finish().unwrap_err(),
            AsmError::DuplicateLabel("x".into())
        );

        let mut a = Assembler::new(0);
        a.addi(A0, A0, 2048);
        assert_eq!(
            a.finish().unwrap_err(),
            AsmError::OutOfRange { at: 0, value: 2048 }
        );

        let mut a = Assembler::new(0);
        a.beqz(A0, "far");
        for _ in 0..1024 {
            a.nop();
        }
        a.label("far");
        assert_eq!(
            a.finish().unwrap_err(),
            AsmError::OutOfRange { at: 0, value: 4100 }
        );
    }
}
