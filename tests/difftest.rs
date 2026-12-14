//! Random instruction streams must end in the same state on the
//! interpreter and the JIT.

use silicon::difftest::compare_paths;
use silicon::difftest::random::{Guest, Mode};
use silicon::jit::Exit;

const SEEDS: u64 = 200;
const STEPS: u64 = 6000;
const MAX_CHUNK: u64 = 200;

#[derive(Default)]
struct Coverage {
    native: u64,
    traps: u64,
    ends: u64,
    devices: u64,
}

fn check(mode: Mode) -> Coverage {
    let mut seen = Coverage::default();
    for seed in 1..=SEEDS {
        let guest = Guest::new(seed, mode);
        let label = format!("{mode:?}");
        match compare_paths(&label, seed, STEPS, MAX_CHUNK, &|| guest.cpu()) {
            Ok(report) => {
                seen.native += report.jit.native_steps;
                seen.traps += report.jit.trap_exits();
                seen.ends += report.jit.exits(Exit::End);
                seen.devices += report.jit.exits(Exit::Device);
            }
            Err(mismatch) => panic!("{mismatch}"),
        }
    }
    seen
}

#[test]
fn plain_streams_agree() {
    let seen = check(Mode::Plain);
    assert!(seen.native > 500_000, "only {} native steps", seen.native);
}

#[test]
fn straight_line_streams_agree() {
    let seen = check(Mode::Straight);
    assert!(seen.native > 500_000, "only {} native steps", seen.native);
    assert!(seen.ends > 1000, "only {} block ends", seen.ends);
}

#[test]
fn streams_with_traps_agree() {
    let seen = check(Mode::Traps);
    assert!(seen.native > 200_000, "only {} native steps", seen.native);
    assert!(seen.traps > 10_000, "only {} trap exits", seen.traps);
    assert!(seen.devices > 100, "only {} device exits", seen.devices);
}

#[test]
fn streams_that_rewrite_themselves_agree() {
    let seen = check(Mode::SelfModifying);
    assert!(seen.native > 200_000, "only {} native steps", seen.native);
    assert!(seen.traps > 10_000, "only {} trap exits", seen.traps);
}
