//! Silicon's own tiny kernel and a host runner that boots it.
//!
//! The kernel is RV64IM machine-mode code built by the in-repo assembler
//! ([`crate::asm`]), so it needs no RISC-V cross toolchain. At its entry it
//! clears its `.bss`, sets up a stack, brings up the UART,
//! prints a boot banner and stops in a
//! halt loop. [`Machine`] loads the kernel's ELF image into a [`Cpu`] and
//! connects the UART to host byte queues.
//!
//! ```
//! use silicon::kernel::{Machine, Stop};
//!
//! let mut machine = Machine::boot();
//! assert_eq!(machine.run(1_000_000), Stop::Halted);
//! assert!(machine.take_output().starts_with("Silicon tiny kernel"));
//! ```

use std::collections::VecDeque;

use crate::{
    asm::{Assembler, Program, Reg, reg::*},
    cpu::Cpu,
    elf, uart,
};

/// Address the kernel image loads and starts at.
pub const BASE: u64 = 0x1000;
/// Guest RAM the runner gives the kernel.
pub const RAM_SIZE: usize = 1 << 20;
/// Default step budget for one [`Machine::run`] call in the helpers.
pub const STEP_BUDGET: u64 = 2_000_000;

const STACK_SIZE: u64 = 0x1000;
/// Stack frame size for saving `regs`, keeping `sp` 16-byte aligned.
fn frame(regs: &[Reg]) -> i64 {
    (regs.len() * 8).next_multiple_of(16) as i64
}

/// Save registers in a new stack frame.
fn push(a: &mut Assembler, regs: &[Reg]) {
    a.addi(SP, SP, -frame(regs));
    for (slot, &reg) in regs.iter().enumerate() {
        a.sd(reg, slot as i64 * 8, SP);
    }
}

/// Restore registers saved by [`push`] and drop the frame.
fn pop(a: &mut Assembler, regs: &[Reg]) {
    let frame = frame(regs);
    for (slot, &reg) in regs.iter().enumerate() {
        a.ld(reg, slot as i64 * 8, SP);
    }
    a.addi(SP, SP, frame);
}

/// Entry: clear `.bss`, set the stack, print the banner and halt.
fn boot(a: &mut Assembler) {
    a.label("_start");
    a.la(T0, "bss_start");
    a.la(T1, "bss_end");
    a.label("clear_bss");
    a.bgeu(T0, T1, "bss_clear");
    a.sd(ZERO, 0, T0);
    a.addi(T0, T0, 8);
    a.j("clear_bss");
    a.label("bss_clear");
    a.la(SP, "stack_top");
    a.call("uart_init");
    a.la_str(A0, &format!("Silicon tiny kernel {}\n", crate::version()));
    a.call("puts");
    a.label("halt");
    a.j("halt");
}

/// Polled 16550 driver: `uart_init`, `putc(a0)`, `getc() -> a0`, `puts(a0)`.
fn uart_driver(a: &mut Assembler) {
    let reg = |offset: u64| offset as i64;
    a.label("uart_init");
    a.li(T0, uart::BASE_ADDRESS as i64);
    a.sb(ZERO, reg(uart::REG_IER), T0);
    a.li(T1, i64::from(uart::LCR_DLAB));
    a.sb(T1, reg(uart::REG_LCR), T0);
    a.li(T1, 1);
    a.sb(T1, reg(uart::REG_DATA), T0);
    a.sb(ZERO, reg(uart::REG_IER), T0);
    a.li(T1, 3); // 8 data bits, no parity, one stop bit
    a.sb(T1, reg(uart::REG_LCR), T0);
    a.li(
        T1,
        i64::from(uart::FCR_FIFO_ENABLE | uart::FCR_RX_RESET | uart::FCR_TX_RESET),
    );
    a.sb(T1, reg(uart::REG_IIR_FCR), T0);
    a.ret();

    a.label("putc");
    a.li(T0, uart::BASE_ADDRESS as i64);
    a.label("putc_wait");
    a.lbu(T1, reg(uart::REG_LSR), T0);
    a.andi(T1, T1, i64::from(uart::LSR_TX_EMPTY));
    a.beqz(T1, "putc_wait");
    a.sb(A0, reg(uart::REG_DATA), T0);
    a.ret();

    a.label("getc");
    a.li(T0, uart::BASE_ADDRESS as i64);
    a.label("getc_wait");
    a.lbu(T1, reg(uart::REG_LSR), T0);
    a.andi(T1, T1, i64::from(uart::LSR_DATA_READY));
    a.beqz(T1, "getc_wait");
    a.lbu(A0, reg(uart::REG_DATA), T0);
    a.ret();

    a.label("puts");
    push(a, &[RA, S0]);
    a.mv(S0, A0);
    a.label("puts_next");
    a.lbu(A0, 0, S0);
    a.beqz(A0, "puts_done");
    a.call("putc");
    a.addi(S0, S0, 1);
    a.j("puts_next");
    a.label("puts_done");
    pop(a, &[RA, S0]);
    a.ret();
}

/// The zero-filled `.bss`.
fn data(a: &mut Assembler) {
    a.bss("bss_start", 0, 16);
    a.bss("stack", STACK_SIZE, 16);
    a.bss("stack_top", 0, 16);
    a.bss("bss_end", 0, 8);
}

/// Assemble the kernel. Its entry point is [`BASE`].
pub fn program() -> Program {
    let mut a = Assembler::new(BASE);
    boot(&mut a);
    uart_driver(&mut a);
    data(&mut a);
    a.finish().expect("the kernel source assembles")
}

/// The kernel as a static RV64 ELF executable.
pub fn image() -> Vec<u8> {
    let program = program();
    elf::executable(program.base, BASE, &program.bytes, program.bss_size)
}

/// Why [`Machine::run`] returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    /// The console is polling for a key and no host input is queued.
    WaitingForInput,
    /// The kernel reached its halt loop.
    Halted,
    /// The step budget ran out first.
    StepLimit,
}

/// The kernel booted on the reference interpreter, with its UART wired to
/// host queues: [`Machine::send`] types bytes, [`Machine::take_output`]
/// collects what the kernel printed.
pub struct Machine {
    cpu: Cpu,
    program: Program,
    input: VecDeque<u8>,
    output: Vec<u8>,
}

impl Default for Machine {
    fn default() -> Self {
        Self::boot()
    }
}

impl Machine {
    /// Load the kernel ELF image and stop at its entry point.
    pub fn boot() -> Self {
        let program = program();
        let image = elf::executable(program.base, BASE, &program.bytes, program.bss_size);
        let cpu = Cpu::from_elf(&image, RAM_SIZE).expect("the kernel image loads");
        Self {
            cpu,
            program,
            input: VecDeque::new(),
            output: Vec::new(),
        }
    }

    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    /// The assembled kernel, for looking up its labels.
    pub fn program(&self) -> &Program {
        &self.program
    }

    /// Queue bytes for the kernel to read from the UART, one at a time.
    pub fn send(&mut self, bytes: impl AsRef<[u8]>) {
        self.input.extend(bytes.as_ref());
    }

    /// Everything the kernel printed since the last call.
    pub fn take_output(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.output)).into_owned()
    }

    /// Run at most `max_steps` hart steps. Stops early when the kernel
    /// halts or polls the UART with no input left to give it.
    pub fn run(&mut self, max_steps: u64) -> Stop {
        let idle = self.program.label("getc_wait").unwrap();
        let halt = self.program.label("halt").unwrap();
        for _ in 0..max_steps {
            if self.cpu.uart.input_len() == 0
                && let Some(byte) = self.input.pop_front()
            {
                self.cpu.uart.push_input(byte);
            }
            match self.cpu.pc() {
                pc if pc == halt => return Stop::Halted,
                pc if pc == idle && self.cpu.uart.input_len() == 0 => {
                    return Stop::WaitingForInput;
                }
                _ => (),
            }
            self.cpu.step_hart();
            if self.cpu.uart.output_len() > 0 {
                self.output.extend(self.cpu.uart.drain_output());
            }
        }
        Stop::StepLimit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::load_elf;

    #[test]
    fn the_image_loads_at_its_entry_with_bss_and_stack_inside_ram() {
        let program = program();
        let (_, entry) = load_elf(&image(), RAM_SIZE).unwrap();
        assert_eq!(entry, BASE);
        assert_eq!(program.label("_start"), Some(BASE));
        let stack_top = program.label("stack_top").unwrap();
        assert_eq!(stack_top % 16, 0);
        assert_eq!(stack_top - program.label("stack").unwrap(), STACK_SIZE);
        assert!(program.end() <= RAM_SIZE as u64);
    }

    #[test]
    fn the_run_budget_bounds_a_boot() {
        let mut machine = Machine::boot();
        assert_eq!(machine.run(10), Stop::StepLimit);
        assert_eq!(machine.run(STEP_BUDGET), Stop::Halted);
    }
}
