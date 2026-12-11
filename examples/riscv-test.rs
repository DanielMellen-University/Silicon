//! Run one upstream instruction test wrapped in Silicon's bare test environment.

use std::{env, fs, process::ExitCode};

use silicon::cpu::{Cpu, Trap};

const RAM_SIZE: usize = 1024 * 1024;
const MAX_STEPS: usize = 100_000;
const EXIT_MAGIC: u64 = 0x5349_4c49;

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

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let Some(path) = args.next().filter(|_| args.next().is_none()) else {
        eprintln!("usage: riscv-test TEST.elf");
        return ExitCode::FAILURE;
    };
    let result = fs::read(&path)
        .map_err(|err| err.to_string())
        .and_then(|bytes| {
            let mut cpu = Cpu::from_elf(&bytes, RAM_SIZE)
                .map_err(|err| format!("ELF load: {err:?}"))?
                .with_misaligned_data();
            run(&mut cpu, MAX_STEPS)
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
