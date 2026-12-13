//! A small x86-64 machine code emitter.
//!
//! It covers the baseline integer instructions the JIT needs: moves,
//! ALU operations, shifts, multiplies, compares, conditional moves,
//! forward jumps, calls and the stack moves around them. Memory operands
//! are a base register plus a displacement, or a base plus an index
//! register for guest RAM accesses.

/// A general purpose x86-64 register, numbered as the hardware encodes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Reg {
    fn low(self) -> u8 {
        self as u8 & 7
    }

    fn high(self) -> u8 {
        (self as u8 >> 3) & 1
    }
}

/// Two-operand ALU operations, with their register opcode and the
/// `/digit` used by the immediate form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Alu {
    Add,
    Or,
    And,
    Sub,
    Xor,
    Cmp,
}

impl Alu {
    fn opcode(self) -> u8 {
        match self {
            Alu::Add => 0x01,
            Alu::Or => 0x09,
            Alu::And => 0x21,
            Alu::Sub => 0x29,
            Alu::Xor => 0x31,
            Alu::Cmp => 0x39,
        }
    }

    fn digit(self) -> u8 {
        match self {
            Alu::Add => 0,
            Alu::Or => 1,
            Alu::And => 4,
            Alu::Sub => 5,
            Alu::Xor => 6,
            Alu::Cmp => 7,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shift {
    Shl,
    Shr,
    Sar,
}

impl Shift {
    fn digit(self) -> u8 {
        match self {
            Shift::Shl => 4,
            Shift::Shr => 5,
            Shift::Sar => 7,
        }
    }
}

/// Condition codes for `setcc`, `cmovcc` and `jcc`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Cond {
    Below = 0x2,
    AboveEqual = 0x3,
    Equal = 0x4,
    NotEqual = 0x5,
    BelowEqual = 0x6,
    Above = 0x7,
    Less = 0xc,
    GreaterEqual = 0xd,
}

/// A forward jump whose 32-bit offset is patched by [`Emitter::bind`].
#[derive(Debug)]
#[must_use]
pub struct Jump(usize);

/// Appends encoded instructions to a byte buffer.
#[derive(Debug, Default)]
pub struct Emitter {
    code: Vec<u8>,
}

impl Emitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn code(&self) -> &[u8] {
        &self.code
    }

    pub fn into_code(self) -> Vec<u8> {
        self.code
    }

    fn byte(&mut self, byte: u8) {
        self.code.push(byte);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// REX prefix for a `reg` field and an `rm` field. It is left out
    /// when nothing needs it, unless `byte_regs` asks for the low byte
    /// of rsp, rbp, rsi or rdi.
    fn rex(&mut self, wide: bool, reg: Reg, rm: Reg, byte_regs: bool) {
        let rex = 0x40 | (u8::from(wide) << 3) | (reg.high() << 2) | rm.high();
        let byte_needs_rex = byte_regs && (4..8).contains(&(rm as u8));
        if rex != 0x40 || byte_needs_rex {
            self.byte(rex);
        }
    }

    fn modrm_reg(&mut self, reg: u8, rm: Reg) {
        self.byte(0xc0 | ((reg & 7) << 3) | rm.low());
    }

    /// ModRM, SIB and displacement for `[base + disp]`.
    fn modrm_mem(&mut self, reg: Reg, base: Reg, disp: i32) {
        let short = i8::try_from(disp).is_ok();
        let mode = if short { 0x40 } else { 0x80 };
        self.byte(mode | (reg.low() << 3) | base.low());
        if base.low() == 4 {
            self.byte(0x24);
        }
        if short {
            self.byte(disp as i8 as u8);
        } else {
            self.bytes(&disp.to_le_bytes());
        }
    }

    /// `mov dst, qword [base + disp]`
    pub fn load(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst, base, false);
        self.byte(0x8b);
        self.modrm_mem(dst, base, disp);
    }

    /// `mov qword [base + disp], src`
    pub fn store(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(true, src, base, false);
        self.byte(0x89);
        self.modrm_mem(src, base, disp);
    }

    /// Load a 64-bit constant with the shortest move that leaves flags alone.
    pub fn mov_imm(&mut self, dst: Reg, value: u64) {
        if let Ok(value) = u32::try_from(value) {
            self.rex(false, Reg::Rax, dst, false);
            self.byte(0xb8 + dst.low());
            self.bytes(&value.to_le_bytes());
        } else if let Ok(value) = i32::try_from(value as i64) {
            self.rex(true, Reg::Rax, dst, false);
            self.byte(0xc7);
            self.modrm_reg(0, dst);
            self.bytes(&value.to_le_bytes());
        } else {
            self.rex(true, Reg::Rax, dst, false);
            self.byte(0xb8 + dst.low());
            self.bytes(&value.to_le_bytes());
        }
    }

    /// `mov dst, src`
    pub fn mov(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src, dst, false);
        self.byte(0x89);
        self.modrm_reg(src as u8, dst);
    }

    /// `op dst, src`, 64-bit when `wide` and 32-bit otherwise.
    pub fn alu(&mut self, op: Alu, dst: Reg, src: Reg, wide: bool) {
        self.rex(wide, src, dst, false);
        self.byte(op.opcode());
        self.modrm_reg(src as u8, dst);
    }

    /// `op dst, imm`, with the immediate sign-extended to the operand size.
    pub fn alu_imm(&mut self, op: Alu, dst: Reg, imm: i32, wide: bool) {
        self.rex(wide, Reg::Rax, dst, false);
        if let Ok(imm) = i8::try_from(imm) {
            self.byte(0x83);
            self.modrm_reg(op.digit(), dst);
            self.byte(imm as u8);
        } else {
            self.byte(0x81);
            self.modrm_reg(op.digit(), dst);
            self.bytes(&imm.to_le_bytes());
        }
    }

    /// `op dst, cl`. The hardware masks the count to the operand width.
    pub fn shift_cl(&mut self, op: Shift, dst: Reg, wide: bool) {
        self.rex(wide, Reg::Rax, dst, false);
        self.byte(0xd3);
        self.modrm_reg(op.digit(), dst);
    }

    /// `op dst, amount`
    pub fn shift_imm(&mut self, op: Shift, dst: Reg, amount: u8, wide: bool) {
        self.rex(wide, Reg::Rax, dst, false);
        self.byte(0xc1);
        self.modrm_reg(op.digit(), dst);
        self.byte(amount);
    }

    /// `imul dst, src`, keeping the low half of the product.
    pub fn imul(&mut self, dst: Reg, src: Reg, wide: bool) {
        self.rex(wide, dst, src, false);
        self.bytes(&[0x0f, 0xaf]);
        self.modrm_reg(dst as u8, src);
    }

    /// One-operand 64-bit `mul src` or `imul src`: rdx:rax = rax * src.
    pub fn mul_full(&mut self, src: Reg, signed: bool) {
        self.rex(true, Reg::Rax, src, false);
        self.byte(0xf7);
        self.modrm_reg(if signed { 5 } else { 4 }, src);
    }

    /// `movsxd dst, src32`: sign-extend the low 32 bits of `src`.
    pub fn movsxd(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst, src, false);
        self.byte(0x63);
        self.modrm_reg(dst as u8, src);
    }

    /// `setcc dst8` followed by `movzx dst32, dst8`, so `dst` holds 0 or 1.
    pub fn set_bool(&mut self, cond: Cond, dst: Reg) {
        self.rex(false, Reg::Rax, dst, true);
        self.bytes(&[0x0f, 0x90 | cond as u8]);
        self.modrm_reg(0, dst);
        self.rex(false, dst, dst, true);
        self.bytes(&[0x0f, 0xb6]);
        self.modrm_reg(dst as u8, dst);
    }

    /// `cmovcc dst, src`, 64-bit.
    pub fn cmov(&mut self, cond: Cond, dst: Reg, src: Reg) {
        self.rex(true, dst, src, false);
        self.bytes(&[0x0f, 0x40 | cond as u8]);
        self.modrm_reg(dst as u8, src);
    }

    /// `test dst, imm`, 64-bit with the immediate sign-extended.
    pub fn test_imm(&mut self, dst: Reg, imm: i32) {
        self.rex(true, Reg::Rax, dst, false);
        self.byte(0xf7);
        self.modrm_reg(0, dst);
        self.bytes(&imm.to_le_bytes());
    }

    /// `jcc rel32` to a target bound later.
    pub fn jump_if(&mut self, cond: Cond) -> Jump {
        self.bytes(&[0x0f, 0x80 | cond as u8]);
        self.bytes(&[0; 4]);
        Jump(self.code.len())
    }

    /// Point a forward jump at the current position.
    pub fn bind(&mut self, jump: Jump) {
        let offset = i32::try_from(self.code.len() - jump.0).unwrap();
        self.code[jump.0 - 4..jump.0].copy_from_slice(&offset.to_le_bytes());
    }

    /// REX prefix for a `reg` field and a `[base + index]` operand. A
    /// byte `reg` of rsp, rbp, rsi or rdi needs the prefix even when empty.
    fn rex_indexed(&mut self, wide: bool, reg: Reg, base: Reg, index: Reg, byte_reg: bool) {
        let rex =
            0x40 | (u8::from(wide) << 3) | (reg.high() << 2) | (index.high() << 1) | base.high();
        if rex != 0x40 || (byte_reg && (4..8).contains(&(reg as u8))) {
            self.byte(rex);
        }
    }

    /// ModRM and SIB for `[base + index]`. A base of rbp or r13 would
    /// mean a bare displacement, and rsp cannot be an index.
    fn modrm_indexed(&mut self, reg: Reg, base: Reg, index: Reg) {
        assert!(base.low() != 5 && index != Reg::Rsp, "unencodable operand");
        self.byte((reg.low() << 3) | 4);
        self.byte((index.low() << 3) | base.low());
    }

    /// Load `size` bytes from `[base + index]` into `dst`, zero- or
    /// sign-extended to 64 bits.
    pub fn load_indexed(&mut self, dst: Reg, base: Reg, index: Reg, size: u8, signed: bool) {
        let (wide, opcode): (bool, &[u8]) = match (size, signed) {
            (1, false) => (false, &[0x0f, 0xb6]),
            (1, true) => (true, &[0x0f, 0xbe]),
            (2, false) => (false, &[0x0f, 0xb7]),
            (2, true) => (true, &[0x0f, 0xbf]),
            (4, false) => (false, &[0x8b]),
            (4, true) => (true, &[0x63]),
            (8, _) => (true, &[0x8b]),
            _ => panic!("no {size} byte load"),
        };
        self.rex_indexed(wide, dst, base, index, false);
        self.bytes(opcode);
        self.modrm_indexed(dst, base, index);
    }

    /// Store the low `size` bytes of `src` to `[base + index]`.
    pub fn store_indexed(&mut self, base: Reg, index: Reg, src: Reg, size: u8) {
        assert!(matches!(size, 1 | 2 | 4 | 8), "no {size} byte store");
        if size == 2 {
            self.byte(0x66);
        }
        self.rex_indexed(size == 8, src, base, index, size == 1);
        self.byte(if size == 1 { 0x88 } else { 0x89 });
        self.modrm_indexed(src, base, index);
    }

    pub fn push(&mut self, reg: Reg) {
        if reg.high() != 0 {
            self.byte(0x41);
        }
        self.byte(0x50 + reg.low());
    }

    pub fn pop(&mut self, reg: Reg) {
        if reg.high() != 0 {
            self.byte(0x41);
        }
        self.byte(0x58 + reg.low());
    }

    /// `call target`, an absolute call through a register.
    pub fn call(&mut self, target: Reg) {
        self.rex(false, Reg::Rax, target, false);
        self.byte(0xff);
        self.modrm_reg(2, target);
    }

    /// `jmp rel32` to a target bound later.
    pub fn jump(&mut self) -> Jump {
        self.byte(0xe9);
        self.bytes(&[0; 4]);
        Jump(self.code.len())
    }

    pub fn ret(&mut self) {
        self.byte(0xc3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(build: impl FnOnce(&mut Emitter)) -> Vec<u8> {
        let mut emitter = Emitter::new();
        build(&mut emitter);
        emitter.into_code()
    }

    #[test]
    fn loads_and_stores_pick_the_short_displacement_when_it_fits() {
        assert_eq!(
            encode(|e| e.load(Reg::Rax, Reg::Rdi, 8)),
            [0x48, 0x8b, 0x47, 0x08]
        );
        assert_eq!(
            encode(|e| e.store(Reg::Rdi, 0x80, Reg::Rax)),
            [0x48, 0x89, 0x87, 0x80, 0, 0, 0]
        );
        assert_eq!(
            encode(|e| e.load(Reg::R8, Reg::Rsi, 16)),
            [0x4c, 0x8b, 0x46, 0x10]
        );
        assert_eq!(
            encode(|e| e.load(Reg::Rax, Reg::Rsp, 0)),
            [0x48, 0x8b, 0x44, 0x24, 0x00]
        );
    }

    #[test]
    fn constants_use_the_shortest_flag_preserving_move() {
        assert_eq!(encode(|e| e.mov_imm(Reg::Rax, 5)), [0xb8, 5, 0, 0, 0]);
        assert_eq!(
            encode(|e| e.mov_imm(Reg::Rax, u64::MAX)),
            [0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff]
        );
        assert_eq!(
            encode(|e| e.mov_imm(Reg::R8, 0x1_0000_0000)),
            [0x49, 0xb8, 0, 0, 0, 0, 1, 0, 0, 0]
        );
    }

    #[test]
    fn alu_shift_and_multiply_encodings() {
        assert_eq!(
            encode(|e| e.alu(Alu::Add, Reg::Rax, Reg::Rcx, true)),
            [0x48, 0x01, 0xc8]
        );
        assert_eq!(
            encode(|e| e.alu(Alu::Sub, Reg::Rax, Reg::Rcx, false)),
            [0x29, 0xc8]
        );
        assert_eq!(
            encode(|e| e.alu_imm(Alu::Xor, Reg::Rax, -1, true)),
            [0x48, 0x83, 0xf0, 0xff]
        );
        assert_eq!(
            encode(|e| e.alu_imm(Alu::And, Reg::Rax, 0x7ff, true)),
            [0x48, 0x81, 0xe0, 0xff, 0x07, 0, 0]
        );
        assert_eq!(
            encode(|e| e.shift_cl(Shift::Shl, Reg::Rax, true)),
            [0x48, 0xd3, 0xe0]
        );
        assert_eq!(
            encode(|e| e.shift_imm(Shift::Sar, Reg::Rax, 5, false)),
            [0xc1, 0xf8, 0x05]
        );
        assert_eq!(
            encode(|e| e.imul(Reg::Rax, Reg::Rcx, true)),
            [0x48, 0x0f, 0xaf, 0xc1]
        );
        assert_eq!(encode(|e| e.mul_full(Reg::Rcx, false)), [0x48, 0xf7, 0xe1]);
        assert_eq!(encode(|e| e.mul_full(Reg::Rcx, true)), [0x48, 0xf7, 0xe9]);
        assert_eq!(encode(|e| e.movsxd(Reg::Rax, Reg::Rax)), [0x48, 0x63, 0xc0]);
        assert_eq!(encode(|e| e.mov(Reg::R8, Reg::Rax)), [0x49, 0x89, 0xc0]);
    }

    #[test]
    fn conditions_jumps_and_return() {
        assert_eq!(
            encode(|e| e.set_bool(Cond::Less, Reg::Rax)),
            [0x0f, 0x9c, 0xc0, 0x0f, 0xb6, 0xc0]
        );
        assert_eq!(
            encode(|e| e.set_bool(Cond::Below, Reg::Rsi)),
            [0x40, 0x0f, 0x92, 0xc6, 0x40, 0x0f, 0xb6, 0xf6]
        );
        assert_eq!(
            encode(|e| e.cmov(Cond::Equal, Reg::Rdx, Reg::R8)),
            [0x49, 0x0f, 0x44, 0xd0]
        );
        assert_eq!(
            encode(|e| e.test_imm(Reg::Rax, 2)),
            [0x48, 0xf7, 0xc0, 2, 0, 0, 0]
        );
        let code = encode(|e| {
            let jump = e.jump_if(Cond::NotEqual);
            e.ret();
            e.bind(jump);
            e.ret();
        });
        assert_eq!(code, [0x0f, 0x85, 1, 0, 0, 0, 0xc3, 0xc3]);
    }

    #[test]
    fn indexed_ram_accesses_extend_and_narrow() {
        type Case = (fn(&mut Emitter), &'static [u8]);
        let cases: [Case; 9] = [
            (
                |e| e.load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, 1, false),
                &[0x0f, 0xb6, 0x14, 0x01],
            ),
            (
                |e| e.load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, 1, true),
                &[0x48, 0x0f, 0xbe, 0x14, 0x01],
            ),
            (
                |e| e.load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, 2, true),
                &[0x48, 0x0f, 0xbf, 0x14, 0x01],
            ),
            (
                |e| e.load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, 4, false),
                &[0x8b, 0x14, 0x01],
            ),
            (
                |e| e.load_indexed(Reg::Rdx, Reg::Rcx, Reg::Rax, 4, true),
                &[0x48, 0x63, 0x14, 0x01],
            ),
            (
                |e| e.load_indexed(Reg::R9, Reg::R8, Reg::R10, 8, false),
                &[0x4f, 0x8b, 0x0c, 0x10],
            ),
            (
                |e| e.store_indexed(Reg::R8, Reg::Rax, Reg::Rdx, 1),
                &[0x41, 0x88, 0x14, 0x00],
            ),
            (
                |e| e.store_indexed(Reg::R8, Reg::Rax, Reg::Rdx, 2),
                &[0x66, 0x41, 0x89, 0x14, 0x00],
            ),
            (
                |e| e.store_indexed(Reg::Rcx, Reg::Rax, Reg::Rsi, 1),
                &[0x40, 0x88, 0x34, 0x01],
            ),
        ];
        for (build, expected) in cases {
            assert_eq!(encode(build), expected);
        }
    }

    #[test]
    fn stack_calls_and_unconditional_jumps() {
        assert_eq!(
            encode(|e| {
                e.push(Reg::Rdi);
                e.push(Reg::R12);
                e.call(Reg::Rax);
                e.pop(Reg::R12);
                e.pop(Reg::Rsi);
            }),
            [0x57, 0x41, 0x54, 0xff, 0xd0, 0x41, 0x5c, 0x5e]
        );
        let code = encode(|e| {
            let jump = e.jump();
            e.ret();
            e.bind(jump);
        });
        assert_eq!(code, [0xe9, 1, 0, 0, 0, 0xc3]);
    }
}
