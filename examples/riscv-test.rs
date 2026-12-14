//! Run one upstream instruction test wrapped in Silicon's bare test environment.

use std::{env, fs, process::ExitCode};

use silicon::cpu::{Cpu, Trap};
use silicon::difftest::{compare_paths, steps_until};

const RAM_SIZE: usize = 1024 * 1024;
const MAX_STEPS: usize = 100_000;
const EXIT_MAGIC: u64 = 0x5349_4c49;
const ECALL: [u8; 4] = 0x0000_0073_u32.to_le_bytes();
/// Chunk sizes tried when comparing the two paths.
const CHUNKS: [u64; 4] = [1, 7, 64, MAX_STEPS as u64];

fn run(cpu: &mut Cpu, step_limit: usize) -> Result<(), String> {
    for _ in 0..step_limit {
        match cpu.step() {
            Ok(()) => (),
            Err(Trap::EnvironmentCall) if cpu.reg(17) == EXIT_MAGIC => {
                return match cpu.reg(10) {
                    0 => Ok(()),
                    test => Err(format!("upstream assertion {test} failed")),
                };
            }
            Err(trap) => return Err(format!("{trap:?} at guest PC {:#x}", cpu.pc())),
        }
    }
    Err(format!(
        "instruction limit ({step_limit}) at guest PC {:#x}",
        cpu.pc()
    ))
}

/// The hart is about to make the environment call that ends the test.
fn at_exit_call(cpu: &Cpu) -> bool {
    cpu.reg(17) == EXIT_MAGIC && cpu.memory.read(cpu.pc(), 4) == Ok(&ECALL)
}

/// Run the test again on the interpreter and on the JIT and require the
/// same state after every chunk of steps. Returns a one-line summary.
fn compare(name: &str, bytes: &[u8]) -> Result<String, String> {
    let make = || {
        Cpu::from_elf(bytes, RAM_SIZE)
            .expect("the ELF loaded once already")
            .with_misaligned_data()
    };
    let steps = steps_until(&make, at_exit_call, MAX_STEPS as u64)
        .ok_or_else(|| format!("no exit call within {MAX_STEPS} steps"))?;
    let mut native = 0;
    for (seed, chunk) in CHUNKS.into_iter().enumerate() {
        let report =
            compare_paths(name, seed as u64, steps, chunk, &make).map_err(|m| m.to_string())?;
        native = report.jit.native_steps;
    }
    Ok(format!(
        "{name}: both paths agree over {steps} steps ({native} native)"
    ))
}

fn main() -> ExitCode {
    let mut args: Vec<_> = env::args_os().skip(1).collect();
    let both = args.first().is_some_and(|arg| arg == "--both");
    if both {
        args.remove(0);
    }
    let [path] = &args[..] else {
        eprintln!("usage: riscv-test [--both] TEST.elf");
        return ExitCode::FAILURE;
    };
    let result = fs::read(path)
        .map_err(|err| err.to_string())
        .and_then(|bytes| {
            let mut cpu = Cpu::from_elf(&bytes, RAM_SIZE)
                .map_err(|err| format!("ELF load: {err:?}"))?
                .with_misaligned_data();
            run(&mut cpu, MAX_STEPS)?;
            if both {
                let name = path.to_string_lossy();
                println!("{}", compare(&name, &bytes)?);
            }
            Ok(())
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}: {err}", path.to_string_lossy());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_with(word: u32) -> Cpu {
        let mut cpu = Cpu::new(4, 0);
        cpu.memory.write(0, &word.to_le_bytes()).unwrap();
        cpu
    }

    #[test]
    fn only_marked_environment_calls_report_a_test_result() {
        let mut cpu = cpu_with(0x0000_0073); // ecall
        assert!(run(&mut cpu, 1).unwrap_err().contains("EnvironmentCall"));
        cpu.set_reg(17, EXIT_MAGIC);
        assert_eq!(run(&mut cpu, 1), Ok(()));
        cpu.set_reg(10, 7);
        assert_eq!(run(&mut cpu, 1), Err("upstream assertion 7 failed".into()));
    }

    #[test]
    fn a_loop_is_bounded() {
        let mut cpu = cpu_with(0x0000_006f); // jal x0, 0
        assert!(run(&mut cpu, 8).unwrap_err().contains("limit (8)"));
    }
}
