//! Run random guests on the interpreter and the JIT over a range of seeds.
//!
//! Usage: difftest FIRST_SEED COUNT [STEPS]
//!
//! Prints the first mismatch with its seed, step and differing state and
//! exits with failure, or a summary when every seed agrees.

use std::{env, process::ExitCode};

use silicon::difftest::compare_paths;
use silicon::difftest::random::{Guest, Mode};

fn main() -> ExitCode {
    let args: Vec<u64> = env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let (first, count, steps) = match args[..] {
        [first, count] => (first, count, 6000),
        [first, count, steps] => (first, count, steps),
        _ => {
            eprintln!("usage: difftest FIRST_SEED COUNT [STEPS]");
            return ExitCode::FAILURE;
        }
    };
    let mut native = 0;
    let mut failures = 0;
    for seed in first..first.saturating_add(count) {
        for mode in Mode::ALL {
            let guest = Guest::new(seed, mode);
            match compare_paths(&format!("{mode:?}"), seed, steps, 200, &|| guest.cpu()) {
                Ok(report) => native += report.jit.native_steps,
                Err(mismatch) => {
                    println!("{mismatch}");
                    failures += 1;
                }
            }
        }
    }
    println!(
        "{count} seeds x {} modes, {native} native steps, {failures} mismatches",
        Mode::ALL.len()
    );
    if failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
