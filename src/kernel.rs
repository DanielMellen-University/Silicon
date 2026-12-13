//! Silicon's own tiny kernel and a host runner that boots it.
//!
//! The kernel is RV64IM machine-mode code built by the in-repo assembler
//! ([`crate::asm`]), so it needs no RISC-V cross toolchain. At its entry it
//! clears its `.bss`, sets up a stack, brings up the UART,
//! prints a boot banner and runs a line-based console over the
//! serial port. [`Machine`] loads the kernel's ELF image into a [`Cpu`] and
//! connects the UART to host byte queues.
//!
//! ```
//! use silicon::kernel::{Machine, Stop};
//!
//! let mut machine = Machine::boot();
//! assert_eq!(machine.run(1_000_000), Stop::WaitingForInput);
//! assert!(machine.take_output().starts_with("Silicon tiny kernel"));
//! machine.send("echo hi\n");
//! machine.run(1_000_000);
//! assert_eq!(machine.take_output(), "echo hi\nhi\n> ");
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
/// Longest console line the kernel keeps; extra typed bytes are ignored.
pub const LINE_MAX: usize = 63;
/// Default step budget for one [`Machine::run`] call in the helpers.
pub const STEP_BUDGET: u64 = 2_000_000;

const STACK_SIZE: u64 = 0x1000;
const HELP: &str = "commands:
  help        show this list
  echo TEXT   print TEXT
  halt        stop the kernel
";

/// Console commands in dispatch order: name and handler label.
const COMMANDS: [(&str, &str); 3] = [
    ("help", "cmd_help"),
    ("echo", "cmd_echo"),
    ("halt", "cmd_halt"),
];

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

/// Entry: clear `.bss`, set the stack, start the console.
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
    a.la_str(
        A0,
        &format!(
            "Silicon tiny kernel {}\nType help for commands.\n",
            crate::version()
        ),
    );
    a.call("puts");
    a.label("shell");
    a.la_str(A0, "> ");
    a.call("puts");
    a.la(A0, "line");
    a.li(A1, LINE_MAX as i64 + 1);
    a.call("readline");
    a.la(A0, "line");
    a.call("run_command");
    a.j("shell");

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

/// `readline(a0 = buffer, a1 = size) -> a0 = length` with echo,
/// backspace and CR, LF or CRLF line endings.
fn readline(a: &mut Assembler) {
    a.label("readline");
    push(a, &[RA, S0, S1, S2]);
    a.mv(S0, A0);
    a.addi(S1, A1, -1);
    a.li(S2, 0);
    a.label("rl_next");
    a.call("getc");
    a.la(T2, "last_cr");
    a.ld(T3, 0, T2);
    a.sd(ZERO, 0, T2);
    a.li(T0, i64::from(b'\n'));
    a.bne(A0, T0, "rl_not_lf");
    a.bnez(T3, "rl_next"); // the LF of a CRLF pair
    a.j("rl_done");
    a.label("rl_not_lf");
    a.li(T0, i64::from(b'\r'));
    a.bne(A0, T0, "rl_not_cr");
    a.li(T0, 1);
    a.sd(T0, 0, T2);
    a.j("rl_done");
    a.label("rl_not_cr");
    a.li(T0, 8);
    a.beq(A0, T0, "rl_backspace");
    a.li(T0, 127);
    a.beq(A0, T0, "rl_backspace");
    a.li(T0, i64::from(b' '));
    a.bltu(A0, T0, "rl_next");
    a.bgeu(S2, S1, "rl_next");
    a.add(T1, S0, S2);
    a.sb(A0, 0, T1);
    a.addi(S2, S2, 1);
    a.call("putc");
    a.j("rl_next");
    a.label("rl_backspace");
    a.beqz(S2, "rl_next");
    a.addi(S2, S2, -1);
    a.la_str(A0, "\x08 \x08");
    a.call("puts");
    a.j("rl_next");
    a.label("rl_done");
    a.add(T1, S0, S2);
    a.sb(ZERO, 0, T1);
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    a.mv(A0, S2);
    pop(a, &[RA, S0, S1, S2]);
    a.ret();
}

/// `run_command(a0 = line)` skips leading spaces and dispatches through
/// the command table. `match_word(a0 = line, a1 = name) -> a0` returns the
/// argument text after the name, or 0 when the first word differs.
fn commands(a: &mut Assembler) {
    a.label("run_command");
    push(a, &[RA, S0, S1]);
    a.mv(S0, A0);
    a.li(T1, i64::from(b' '));
    a.label("rc_skip");
    a.lbu(T0, 0, S0);
    a.bne(T0, T1, "rc_dispatch");
    a.addi(S0, S0, 1);
    a.j("rc_skip");
    a.label("rc_dispatch");
    a.beqz(T0, "rc_done");
    a.la(S1, "command_table");
    a.label("rc_try");
    a.ld(A1, 0, S1);
    a.beqz(A1, "rc_unknown");
    a.mv(A0, S0);
    a.call("match_word");
    a.bnez(A0, "rc_found");
    a.addi(S1, S1, 16);
    a.j("rc_try");
    a.label("rc_found");
    a.ld(T0, 8, S1);
    a.jalr(RA, T0, 0);
    a.j("rc_done");
    a.label("rc_unknown");
    a.la_str(A0, "unknown command: ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("puts");
    a.la_str(A0, "\ntype help for commands\n");
    a.call("puts");
    a.label("rc_done");
    pop(a, &[RA, S0, S1]);
    a.ret();

    a.label("match_word");
    a.label("mw_next");
    a.lbu(T0, 0, A1);
    a.beqz(T0, "mw_end");
    a.lbu(T1, 0, A0);
    a.bne(T0, T1, "mw_fail");
    a.addi(A0, A0, 1);
    a.addi(A1, A1, 1);
    a.j("mw_next");
    a.label("mw_end");
    a.lbu(T1, 0, A0);
    a.beqz(T1, "mw_ok");
    a.li(T2, i64::from(b' '));
    a.bne(T1, T2, "mw_fail");
    a.addi(A0, A0, 1);
    a.label("mw_ok");
    a.ret();
    a.label("mw_fail");
    a.li(A0, 0);
    a.ret();

    a.label("cmd_help");
    a.la_str(A0, HELP);
    a.j("puts");

    a.label("cmd_echo");
    push(a, &[RA]);
    a.call("puts");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    pop(a, &[RA]);
    a.ret();

    a.label("cmd_halt");
    a.la_str(A0, "halted\n");
    a.call("puts");
    a.j("halt");
}

/// Read-only tables, then the zero-filled `.bss`.
fn data(a: &mut Assembler) {
    a.label("command_table");
    for (name, handler) in COMMANDS {
        a.address(&format!("name_{name}"));
        a.address(handler);
    }
    a.dword(0);
    a.dword(0);
    for (name, _) in COMMANDS {
        a.label(&format!("name_{name}"));
        a.asciz(name);
    }

    a.bss("bss_start", 0, 16);
    a.bss("last_cr", 8, 8);
    a.bss("line", LINE_MAX as u64 + 1, 8);
    a.bss("stack", STACK_SIZE, 16);
    a.bss("stack_top", 0, 16);
    a.bss("bss_end", 0, 8);
}

/// Assemble the kernel. Its entry point is [`BASE`].
pub fn program() -> Program {
    let mut a = Assembler::new(BASE);
    boot(&mut a);
    uart_driver(&mut a);
    readline(&mut a);
    commands(&mut a);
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
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    }
}
