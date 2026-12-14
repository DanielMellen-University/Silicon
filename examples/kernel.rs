//! Boot Silicon's own kernel with its UART on this terminal. It runs on the
//! interpreter, or on the JIT with `--jit`.
//!
//! ```sh
//! cargo run --example kernel
//! cargo run --example kernel -- --jit
//! cargo run --example kernel -- --jit --stats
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

/// What the JIT did, on stderr so the console output stays clean.
fn report(machine: &Machine) {
    if let Some(stats) = machine.jit_stats() {
        eprintln!(
            "jit: {} native steps, {} interpreted, {:.1}% native, {} blocks, {:.1}% cache hits",
            stats.native_steps,
            stats.interpreted_steps,
            100.0 * stats.native_share(),
            stats.translated,
            100.0 * stats.hit_rate(),
        );
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let raw = stdin.is_terminal().then(RawTerminal::enter).flatten();
    let newline = if raw.is_some() { "\r\n" } else { "\n" };
    if raw.is_some() {
        eprint!("Press Ctrl-D to leave.{newline}");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (jit, stats) = (
        args.iter().any(|arg| arg == "--jit"),
        args.iter().any(|arg| arg == "--stats"),
    );
    let mut machine = if jit {
        Machine::boot_jit()
    } else {
        Machine::boot()
    };
    let result = console(&mut machine, newline);
    if stats {
        report(&machine);
    }
    result
}

/// Run the kernel until it halts or the input ends.
fn console(machine: &mut Machine, newline: &str) -> io::Result<()> {
    let mut input = io::stdin().lock();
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
