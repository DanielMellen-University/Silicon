//! Differential testing: run one guest on the interpreter and on the JIT
//! and compare everything the guest can observe.
//!
//! [`compare_paths`] builds the guest twice from the same recipe, takes the same
//! number of hart steps on each path in seeded chunks and compares
//! registers, pc, privilege, control registers, the timer, UART output
//! and all of RAM after every chunk. On a difference it replays the run
//! and bisects to the first step count at which the paths disagree, so
//! the [`Mismatch`] names a seed, a step and the differing state.

use std::fmt;

pub mod random;

use crate::cpu::Cpu;
use crate::jit::{Jit, Stats};

/// Control registers compared after every chunk.
pub const CSRS: [u32; 16] = [
    0x100, 0x105, 0x140, 0x141, 0x142, 0x143, 0x180, 0x300, 0x302, 0x304, 0x305, 0x340, 0x341,
    0x342, 0x343, 0x344,
];

/// Most differing RAM words a [`Mismatch`] lists.
const MEMORY_LINES: usize = 8;

/// A small seeded generator (SplitMix64). The same seed always gives the
/// same sequence, on every platform.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value below `n`, which must be between 1 and 2^32.
    pub fn below(&mut self, n: u64) -> u32 {
        debug_assert!((1..=1 << 32).contains(&n));
        (self.next_u64() % n) as u32
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// The two paths ended in different states.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mismatch {
    pub label: String,
    pub seed: u64,
    /// Smallest number of hart steps after which the states differ.
    pub step: u64,
    pub differences: Vec<String>,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: interpreter and JIT differ at step {} (seed {:#x})",
            self.label, self.step, self.seed
        )?;
        for line in &self.differences {
            write!(f, "\n  {line}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Mismatch {}

/// What a clean run covered.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub steps: u64,
    pub jit: Stats,
}

/// Every way the interpreter's `reference` and the `jit` CPU differ.
pub fn differences(reference: &Cpu, jit: &Cpu) -> Vec<String> {
    let mut found = Vec::new();
    for index in 0..32 {
        let (a, b) = (reference.reg(index), jit.reg(index));
        if a != b {
            found.push(format!("x{index}: interpreter {a:#x}, jit {b:#x}"));
        }
    }
    if reference.pc() != jit.pc() {
        let (a, b) = (reference.pc(), jit.pc());
        found.push(format!("pc: interpreter {a:#x}, jit {b:#x}"));
    }
    if reference.privilege() != jit.privilege() {
        let (a, b) = (reference.privilege(), jit.privilege());
        found.push(format!("privilege: interpreter {a:?}, jit {b:?}"));
    }
    for number in CSRS {
        let (a, b) = (reference.csr(number), jit.csr(number));
        if a != b {
            found.push(format!("csr {number:#x}: interpreter {a:x?}, jit {b:x?}"));
        }
    }
    if reference.clint.mtime() != jit.clint.mtime() {
        let (a, b) = (reference.clint.mtime(), jit.clint.mtime());
        found.push(format!("mtime: interpreter {a}, jit {b}"));
    }
    found.extend(memory_differences(reference, jit));
    found
}

fn memory_differences(reference: &Cpu, jit: &Cpu) -> Vec<String> {
    let (a, b) = (reference.memory.len(), jit.memory.len());
    if a != b {
        return vec![format!("ram size: interpreter {a}, jit {b}")];
    }
    let (left, right) = match (reference.memory.read(0, a), jit.memory.read(0, a)) {
        (Ok(left), Ok(right)) => (left, right),
        _ => return Vec::new(),
    };
    if left == right {
        return Vec::new();
    }
    let word = |bytes: &[u8]| {
        let mut padded = [0; 8];
        padded[..bytes.len()].copy_from_slice(bytes);
        u64::from_le_bytes(padded)
    };
    let mut lines = Vec::new();
    let mut total = 0;
    for (index, (x, y)) in left.chunks(8).zip(right.chunks(8)).enumerate() {
        if x != y {
            total += 1;
            if lines.len() < MEMORY_LINES {
                lines.push(format!(
                    "mem[{:#x}]: interpreter {:#018x}, jit {:#018x}",
                    index * 8,
                    word(x),
                    word(y)
                ));
            }
        }
    }
    if total > lines.len() {
        lines.push(format!("{} more differing RAM words", total - lines.len()));
    }
    lines
}

/// Hart steps the interpreter takes from a fresh guest until `stop` is
/// true of it, or `None` if that takes more than `limit`.
pub fn steps_until(make: &dyn Fn() -> Cpu, stop: impl Fn(&Cpu) -> bool, limit: u64) -> Option<u64> {
    let mut cpu = make();
    for steps in 0..=limit {
        if stop(&cpu) {
            return Some(steps);
        }
        cpu.step_hart();
    }
    None
}

/// Chunk lengths, each between 1 and `max_chunk`, that add up to `steps`.
fn schedule(seed: u64, steps: u64, max_chunk: u64) -> Vec<u64> {
    let mut rng = Rng::new(seed ^ 0xc4a5_1ed0_5eed_0001);
    let mut left = steps;
    let mut chunks = Vec::new();
    while left > 0 {
        let len = (u64::from(rng.below(max_chunk.clamp(1, 1 << 32))) + 1).min(left);
        chunks.push(len);
        left -= len;
    }
    chunks
}

/// Both paths after `steps` in one go: interpreter `step_hart` calls against one
/// JIT run. Returns the differences and the JIT statistics.
fn probe(make: &dyn Fn() -> Cpu, steps: u64) -> Vec<String> {
    let (mut reference, mut cpu) = (make(), make());
    for _ in 0..steps {
        reference.step_hart();
    }
    Jit::new().run(&mut cpu, steps);
    let mut found = differences(&reference, &cpu);
    let (a, b) = (reference.uart.drain_output(), cpu.uart.drain_output());
    if a != b {
        found.push(format!("uart output: interpreter {a:?}, jit {b:?}"));
    }
    found
}

/// Take `steps` hart steps from the guest `make` builds on the interpreter and
/// on the JIT, comparing after each chunk of up to `max_chunk` steps. `make`
/// must build the same guest every time. `seed` fixes the chunk sizes and is
/// reported in a [`Mismatch`].
pub fn compare_paths(
    label: &str,
    seed: u64,
    steps: u64,
    max_chunk: u64,
    make: &dyn Fn() -> Cpu,
) -> Result<Report, Mismatch> {
    let (mut reference, mut cpu) = (make(), make());
    let mut jit = Jit::new();
    let (mut want, mut got) = (Vec::new(), Vec::new());
    let mut done = 0;
    for len in schedule(seed, steps, max_chunk) {
        for _ in 0..len {
            reference.step_hart();
        }
        jit.run(&mut cpu, len);
        done += len;
        want.extend(reference.uart.drain_output());
        got.extend(cpu.uart.drain_output());
        let mut found = differences(&reference, &cpu);
        if want != got {
            found.push(format!("uart output: interpreter {want:?}, jit {got:?}"));
        }
        if !found.is_empty() {
            return Err(locate(label, seed, make, done, found));
        }
    }
    Ok(Report {
        steps,
        jit: jit.stats(),
    })
}

/// Find the smallest step count up to `end` at which the paths differ, by
/// bisection over fresh single-call runs. If the paths only differ when
/// the run is split into chunks, report the chunk boundary instead.
fn locate(
    label: &str,
    seed: u64,
    make: &dyn Fn() -> Cpu,
    end: u64,
    chunked: Vec<String>,
) -> Mismatch {
    let at_end = probe(make, end);
    if at_end.is_empty() {
        return Mismatch {
            label: format!("{label} (only when run in chunks)"),
            seed,
            step: end,
            differences: chunked,
        };
    }
    let start = probe(make, 0);
    if !start.is_empty() {
        return Mismatch {
            label: label.to_string(),
            seed,
            step: 0,
            differences: start,
        };
    }
    let (mut good, mut bad, mut found) = (0, end, at_end);
    while bad - good > 1 {
        let middle = good + (bad - good) / 2;
        let now = probe(make, middle);
        if now.is_empty() {
            good = middle;
        } else {
            bad = middle;
            found = now;
        }
    }
    Mismatch {
        label: label.to_string(),
        seed,
        step: bad,
        differences: found,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};

    #[test]
    fn the_generator_is_deterministic_by_seed() {
        let take = |seed| {
            let mut rng = Rng::new(seed);
            (0..4).map(|_| rng.next_u64()).collect::<Vec<_>>()
        };
        assert_eq!(take(1), take(1));
        assert_ne!(take(1), take(2));
        assert_eq!(Rng::new(0).next_u64(), 0xe220_a839_7b1d_cdaf);
    }

    #[test]
    fn below_stays_in_range_and_pick_takes_every_item() {
        let mut rng = Rng::new(9);
        let mut seen = [false; 5];
        for _ in 0..200 {
            let n = rng.below(5);
            assert!(n < 5);
            seen[n as usize] = true;
        }
        assert!(seen.iter().all(|&s| s));
        assert!([3, 4].contains(&rng.pick(&[3, 4])));
    }

    #[test]
    fn schedules_cover_the_steps_exactly() {
        for seed in 0..20 {
            let chunks = schedule(seed, 1000, 64);
            assert_eq!(chunks.iter().sum::<u64>(), 1000);
            assert!(chunks.iter().all(|&c| (1..=64).contains(&c)));
            assert_eq!(chunks, schedule(seed, 1000, 64));
        }
        assert!(schedule(1, 0, 8).is_empty());
    }

    #[test]
    fn identical_cpus_have_no_differences() {
        let (a, b) = (Cpu::new(64, 0), Cpu::new(64, 0));
        assert!(differences(&a, &b).is_empty());
    }

    #[test]
    fn registers_pc_memory_and_size_differences_are_named() {
        let (a, mut b) = (Cpu::new(64, 0), Cpu::new(64, 0));
        b.set_reg(5, 7);
        b.memory.write(16, &[1]).unwrap();
        let found = differences(&a, &b);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("x5: interpreter 0x0, jit 0x7"));
        assert!(
            found[1]
                .starts_with("mem[0x10]: interpreter 0x0000000000000000, jit 0x0000000000000001")
        );
        let found = differences(&a, &Cpu::new(32, 4));
        assert!(found.iter().any(|line| line.starts_with("pc:")));
        assert!(found.iter().any(|line| line.starts_with("ram size:")));
    }

    #[test]
    fn long_memory_differences_are_summarised() {
        let (a, mut b) = (Cpu::new(256, 0), Cpu::new(256, 0));
        for word in 0..20 {
            b.memory.write(word * 8, &[1]).unwrap();
        }
        let found = differences(&a, &b);
        assert_eq!(found.len(), MEMORY_LINES + 1);
        assert_eq!(found.last().unwrap(), "12 more differing RAM words");
    }

    fn counting_guest() -> Cpu {
        let mut a = Assembler::new(0);
        a.li(T0, 100);
        a.label("loop");
        a.addi(A0, A0, 3);
        a.addi(T0, T0, -1);
        a.bnez(T0, "loop");
        a.label("done");
        a.j("done");
        let program = a.finish().unwrap();
        let mut cpu = Cpu::new(4096, 0);
        cpu.memory.write(0, &program.bytes).unwrap();
        cpu
    }

    #[test]
    fn a_guest_that_agrees_reports_its_steps() {
        let report = compare_paths("count", 5, 600, 50, &counting_guest).unwrap();
        assert_eq!(report.steps, 600);
        assert!(report.jit.native_steps > 0);
    }

    #[test]
    fn steps_until_counts_to_the_stop_and_gives_up_at_the_limit() {
        let done = |cpu: &Cpu| cpu.reg(10) == 300;
        assert_eq!(steps_until(&counting_guest, done, 1000), Some(299));
        assert_eq!(steps_until(&counting_guest, done, 100), None);
    }

    #[test]
    fn a_difference_that_appears_mid_run_is_pinned_to_its_step() {
        use std::cell::Cell;
        // After 301 steps the guest does an unaligned load. The second
        // guest of each pair allows it and the first traps, so the paths
        // part at step 302.
        let built = Cell::new(0);
        let make = || {
            let mut a = Assembler::new(0);
            a.li(T0, 100);
            a.label("loop");
            a.addi(A0, A0, 3);
            a.addi(T0, T0, -1);
            a.bnez(T0, "loop");
            a.lw(A1, 1, ZERO);
            a.label("done");
            a.j("done");
            let program = a.finish().unwrap();
            let mut cpu = Cpu::new(4096, 0);
            cpu.memory.write(0, &program.bytes).unwrap();
            built.set(built.get() + 1);
            if built.get() % 2 == 0 {
                cpu = cpu.with_misaligned_data();
            }
            cpu
        };
        let found = compare_paths("unaligned", 0x77, 400, 30, &make).unwrap_err();
        assert_eq!((found.seed, found.step), (0x77, 302), "{found}");
        assert!(
            found.differences.iter().any(|l| l.starts_with("pc:")),
            "{found}"
        );
        let text = found.to_string();
        assert!(
            text.contains("seed 0x77") && text.contains("step 302"),
            "{text}"
        );
    }

    #[test]
    fn a_difference_present_from_the_start_is_step_zero() {
        use std::cell::Cell;
        let built = Cell::new(0);
        let make = || {
            let mut cpu = counting_guest();
            built.set(built.get() + 1);
            cpu.set_reg(6, built.get() % 2);
            cpu
        };
        let found = compare_paths("start", 1, 10, 4, &make).unwrap_err();
        assert_eq!(found.step, 0, "{found}");
    }
}
