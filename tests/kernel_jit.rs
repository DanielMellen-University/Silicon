//! The kernel boots through the JIT and behaves exactly as it does on the
//! interpreter: same console output, same timer ticks, same machine state.

use silicon::cpu::Privilege;
use silicon::kernel::{Machine, STEP_BUDGET, Stop};

const NATIVE: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// The kernel booted on the interpreter and on the JIT.
fn pair() -> (Machine, Machine) {
    (Machine::boot(), Machine::boot_jit())
}

#[test]
fn the_boot_message_is_the_same_on_both_paths() {
    let (mut reference, mut jit) = pair();
    assert_eq!(reference.run(STEP_BUDGET), Stop::WaitingForInput);
    assert_eq!(jit.run(STEP_BUDGET), Stop::WaitingForInput);
    let expected = format!(
        "Silicon tiny kernel {}\nType help for commands.\n> ",
        silicon::version()
    );
    assert_eq!(reference.take_output(), expected);
    assert_eq!(jit.take_output(), expected);
    assert_eq!(jit.cpu().privilege(), Privilege::Supervisor);
    assert_eq!(jit.cpu().privilege(), reference.cpu().privilege());
    let stats = jit.jit_stats().unwrap();
    assert_eq!(stats.native_steps > 0, NATIVE, "{stats:?}");
}
