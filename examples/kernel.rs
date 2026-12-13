//! Boot Silicon's own kernel on the interpreter with its UART on this
//! terminal.
//!
//! ```sh
//! cargo run --example kernel
//! printf 'help\nuptime\nhalt\n' | cargo run --example kernel
//! ```
//!
//! On a terminal, keys go straight to the kernel and Ctrl-D leaves. Piped
//! input is sent byte by byte until the kernel halts or the input ends.

use std::io::{self, IsTerminal, Read, Write};
use std::process::{Command, Stdio};

use silicon::kernel::{Machine, STEP_BUDGET, Stop};

const CTRL_D: u8 = 4;

/// Raw terminal mode through `stty`, restored when dropped.
struct RawTerminal(String);

impl RawTerminal {
    fn enter() -> Option<Self> {
        let saved = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let saved = String::from_utf8(saved.stdout).ok()?.trim().to_owned();
        let raw = Command::new("stty").args(["raw", "-echo"]).status().ok()?;
        raw.success().then_some(Self(saved))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = Command::new("stty").arg(&self.0).status();
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let raw = stdin.is_terminal().then(RawTerminal::enter).flatten();
    let newline = if raw.is_some() { "\r\n" } else { "\n" };
    if raw.is_some() {
        eprint!("Press Ctrl-D to leave.{newline}");
    }
    let mut machine = Machine::boot();
    let mut input = stdin.lock();
    let mut stdout = io::stdout().lock();
    loop {
        let stop = machine.run(STEP_BUDGET);
        stdout.write_all(machine.take_output().replace('\n', newline).as_bytes())?;
        stdout.flush()?;
        match stop {
            Stop::Halted => return Ok(()),
            Stop::StepLimit => (),
            Stop::WaitingForInput => {
                let mut byte = [0];
                if input.read(&mut byte)? == 0 || byte[0] == CTRL_D {
                    write!(stdout, "{newline}")?;
                    return Ok(());
                }
                machine.send(byte);
            }
        }
    }
}
