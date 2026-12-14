//! A JIT that translates RISC-V basic blocks into x86-64 machine code.
//!
//! [`Jit::run`] steps a [`Cpu`] exactly as many times as the same number
//! of [`Cpu::step_hart`] calls, with the same final state. Where it can,
//! it runs a translated block of integer, load and store instructions
//! natively; everything else goes through the interpreter. A block runs
//! only when no interrupt can arrive part way through it and the step
//! budget covers the whole block, so traps, timer interrupts and `mtime`
//! land on the same instruction either way.
//!
//! Every block leaves native code with the next guest PC, the number of
//! instructions it retired and an [`Exit`] reason: the end of a branch or
//! jump, an instruction the JIT does not translate, or a load or store
//! that needs the interpreter because it touches a device, is misaligned
//! or faults. The interpreter then runs that one instruction, so any trap
//! is taken by the emulator exactly as without the JIT.
//!
//! Translated blocks are cached by guest PC and the physical address of
//! their code, up to a fixed number of blocks, after which the cache is
//! cleared and refilled. Before a cached block runs, its guest code is
//! compared with RAM, so code the guest rewrote is translated again.
//! `fence.i`, `sfence.vma` and `satp` accesses drop the whole cache.
//! After a branch or jump the next block runs straight away, without a
//! trip through the interpreter loop. On targets other than x86-64 Linux
//! every step is interpreted.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod exec;
pub mod translate;
pub mod x86;

use crate::cpu::Cpu;

/// Why translated code handed control back to the runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Exit {
    /// The block ran to its length limit or the end of its page.
    End = 1,
    /// A conditional branch was taken.
    BranchTaken,
    /// A conditional branch fell through.
    BranchNotTaken,
    /// `jal` or `jalr`.
    Jump,
    /// The next instruction is one the JIT leaves to the interpreter: a
    /// divide, a CSR or system instruction, `fence.i` or an illegal one.
    Unsupported,
    /// A jump target or data address is misaligned. The interpreter
    /// raises the trap.
    Misaligned,
    /// A load or store page faults or misses RAM. The interpreter raises
    /// the trap.
    Fault,
    /// A load or store reaches a device, which the interpreter drives.
    Device,
    /// A store changed the running block's own code, or the page table
    /// entry it was fetched through.
    CodeWrite,
}

impl Exit {
    pub const ALL: [Exit; 9] = [
        Exit::End,
        Exit::BranchTaken,
        Exit::BranchNotTaken,
        Exit::Jump,
        Exit::Unsupported,
        Exit::Misaligned,
        Exit::Fault,
        Exit::Device,
        Exit::CodeWrite,
    ];

    fn index(self) -> usize {
        self as usize - 1
    }

    /// Whether the instruction the block stopped at will trap.
    pub fn is_trap(self) -> bool {
        matches!(self, Exit::Misaligned | Exit::Fault)
    }

    /// Whether the block stopped before an instruction only the
    /// interpreter can run.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn needs_interpreter(self) -> bool {
        matches!(
            self,
            Exit::Unsupported | Exit::Misaligned | Exit::Fault | Exit::Device
        )
    }
}

/// Counters for how the JIT has run the guest so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    /// Blocks translated, including retranslations of changed code.
    pub translated: u64,
    /// Lookups that found a current block in the cache.
    pub hits: u64,
    /// Lookups that found no block for the PC.
    pub misses: u64,
    /// Lookups that found a block whose guest code had changed.
    pub stale: u64,
    /// Blocks dropped because the cache was full.
    pub evicted: u64,
    /// Times the whole cache was dropped for `fence.i`, `sfence.vma` or
    /// a `satp` access.
    pub flushes: u64,
    /// Times a translated block ran natively.
    pub block_runs: u64,
    /// Guest instructions retired by native code.
    pub native_steps: u64,
    /// Hart steps taken by the interpreter.
    pub interpreted_steps: u64,
    exits: [u64; Exit::ALL.len()],
}

impl Stats {
    /// How many times native code left for `exit`.
    pub fn exits(&self, exit: Exit) -> u64 {
        self.exits[exit.index()]
    }

    /// Native exits that leave a trapping instruction to the interpreter.
    pub fn trap_exits(&self) -> u64 {
        Exit::ALL
            .iter()
            .filter(|exit| exit.is_trap())
            .map(|&exit| self.exits(exit))
            .sum()
    }

    /// Share of cache lookups that found a current block.
    pub fn hit_rate(&self) -> f64 {
        let lookups = self.hits + self.misses + self.stale;
        if lookups == 0 {
            0.0
        } else {
            self.hits as f64 / lookups as f64
        }
    }

    /// Share of hart steps retired by native code.
    pub fn native_share(&self) -> f64 {
        let steps = self.native_steps + self.interpreted_steps;
        if steps == 0 {
            0.0
        } else {
            self.native_steps as f64 / steps as f64
        }
    }
}

/// Blocks the cache holds before it is cleared.
pub const DEFAULT_CAPACITY: usize = 4096;

/// What a run of translated code shares with the runtime. `rsi` points at
/// it while a block runs; the field offsets go into [`translate::Layout`].
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[repr(C)]
struct Context {
    next_pc: u64,
    exit: u64,
    /// A value the access helper loaded, already extended to 64 bits.
    value: u64,
    ram: *mut u8,
    /// See [`Cpu::direct_ram_limit`].
    limit: u64,
    cpu: *mut Cpu,
    pc: u64,
    code_start: u64,
    code_end: u64,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const LAYOUT: translate::Layout = translate::Layout {
    next_pc: std::mem::offset_of!(Context, next_pc) as i32,
    exit: std::mem::offset_of!(Context, exit) as i32,
    value: std::mem::offset_of!(Context, value) as i32,
    ram: std::mem::offset_of!(Context, ram) as i32,
    limit: std::mem::offset_of!(Context, limit) as i32,
};

/// The load or store slow path of translated code. `op` is the RISC-V
/// `funct3`, plus 8 for a store. Returns 0 when the access hit RAM, with
/// a load's value in `value`, or the code of the [`Exit`] to leave by.
/// [`Exit::CodeWrite`] means the store happened and the block must stop
/// after it.
///
/// # Safety
///
/// `ctx` must point at the running block's context, whose `cpu` is valid
/// and not otherwise borrowed while the block runs.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe extern "sysv64" fn access(ctx: *mut Context, address: u64, op: u64, value: u64) -> u64 {
    use crate::cpu::RamMiss;
    // SAFETY: the caller's contract above.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: as above; translated code does not touch the hart while
    // the helper runs.
    let cpu = unsafe { &mut *ctx.cpu };
    let size = 1_usize << (op & 3);
    let store = op & 8 != 0;
    match cpu.ram_access(address, size, store.then_some(value)) {
        Err(RamMiss::Misaligned) => Exit::Misaligned as u64,
        Err(RamMiss::Fault) => Exit::Fault as u64,
        Err(RamMiss::Device) => Exit::Device as u64,
        Ok((raw, _)) if !store => {
            let shift = 64 - 8 * size as u32;
            ctx.value = if op & 4 == 0 {
                (((raw << shift) as i64) >> shift) as u64
            } else {
                raw
            };
            0
        }
        Ok((_, physical)) => {
            let own_code = physical < ctx.code_end && physical + size as u64 > ctx.code_start;
            let remapped = cpu.fetch_physical(ctx.pc) != Some(ctx.code_start);
            if own_code || remapped {
                Exit::CodeWrite as u64
            } else {
                0
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug)]
struct Block {
    /// The guest code the block was translated from.
    guest: Vec<u8>,
    len: u64,
    /// `None` when the first instruction is left to the interpreter.
    code: Option<exec::ExecBuffer>,
    /// Set once the first instruction reached a device. Later runs leave
    /// it to the interpreter without entering native code; a polling loop
    /// would otherwise enter and leave on every pass.
    device_first: std::cell::Cell<bool>,
}

/// A cheap hash for block keys, which are already well spread addresses.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Clone, Copy, Debug, Default)]
struct KeyHasher(u64);

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl std::hash::Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
type Blocks =
    std::collections::HashMap<(u64, u64), Block, std::hash::BuildHasherDefault<KeyHasher>>;

/// Runs a hart with translated blocks where possible.
#[derive(Debug)]
pub struct Jit {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    blocks: Blocks,
    capacity: usize,
    stats: Stats,
}

impl Default for Jit {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

impl Jit {
    pub fn new() -> Self {
        Self::default()
    }

    /// A JIT whose cache holds at most `blocks` translated blocks.
    pub fn with_capacity(blocks: usize) -> Self {
        Self {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            blocks: Blocks::default(),
            capacity: blocks.max(1),
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Blocks in the cache now.
    pub fn cached_blocks(&self) -> usize {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return self.blocks.len();
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        0
    }

    /// Drop every translated block.
    pub fn flush(&mut self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.blocks.clear();
        self.stats.flushes += 1;
    }

    /// Take exactly `steps` hart steps, as `steps` calls to
    /// [`Cpu::step_hart`] would.
    pub fn run(&mut self, cpu: &mut Cpu, steps: u64) {
        self.run_watched(cpu, steps, &mut |_| false);
    }

    /// Like [`Jit::run`], but calls `watch` each time control is back in the
    /// runtime: before every run of translated blocks and before every step
    /// the interpreter takes. Returning true stops the run before the next
    /// step. Returns the steps taken.
    ///
    /// `watch` may read the guest and feed the UART. It must not change
    /// privilege, paging or interrupt state.
    pub fn run_watched(
        &mut self,
        cpu: &mut Cpu,
        steps: u64,
        watch: &mut dyn FnMut(&mut Cpu) -> bool,
    ) -> u64 {
        let mut left = steps;
        while left > 0 {
            if watch(cpu) {
                break;
            }
            let (retired, interpret, stopped) = self.run_block(cpu, left, watch);
            left -= retired;
            if stopped {
                break;
            }
            if interpret && left > 0 {
                if retired > 0 && watch(cpu) {
                    break;
                }
                cpu.step_hart();
                self.stats.interpreted_steps += 1;
                if cpu.take_code_fence() {
                    self.flush();
                }
                left -= 1;
            }
        }
        steps - left
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fn run_block(
        &mut self,
        _cpu: &mut Cpu,
        _budget: u64,
        _watch: &mut dyn FnMut(&mut Cpu) -> bool,
    ) -> (u64, bool, bool) {
        (0, true, false)
    }

    /// Run translated blocks from the PC for as long as that is exact,
    /// going straight from one block to the next. Returns the steps taken,
    /// whether the next step belongs to the interpreter and whether
    /// `watch` asked to stop between two blocks.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn run_block(
        &mut self,
        cpu: &mut Cpu,
        budget: u64,
        watch: &mut dyn FnMut(&mut Cpu) -> bool,
    ) -> (u64, bool, bool) {
        let Some(mut physical) = cpu.block_entry() else {
            return (0, true, false);
        };
        // Native code changes no privilege, paging or interrupt state
        // except the timer line, so these hold for the whole chain.
        let limit = cpu.direct_ram_limit();
        let fetch_bare = cpu.fetch_is_bare();
        let timer = cpu.clint.timer_pending();
        let mut total = 0;
        loop {
            let pc = cpu.pc();
            let block = self.lookup(cpu, (pc, physical));
            let Some(code) = block.code.as_ref().filter(|_| !block.device_first.get()) else {
                return (total, true, false);
            };
            if block.len > budget - total || !timer_steady(cpu, block.len) {
                return (total, true, false);
            }
            let mut context = Context {
                next_pc: pc,
                exit: 0,
                value: 0,
                ram: cpu.memory.bytes_mut().as_mut_ptr(),
                limit,
                cpu: std::ptr::null_mut(),
                pc,
                code_start: physical,
                code_end: physical + 4 * block.len,
            };
            let registers = cpu.registers_ptr();
            context.cpu = cpu;
            // SAFETY: the buffer holds a translated block, which reads and
            // writes the 32 registers, guest RAM below the context's limit
            // and the context, and calls `access` for anything else. `cpu`
            // is not used until the block returns.
            let retired =
                unsafe { code.entry()(registers, std::ptr::from_mut(&mut context).cast::<u64>()) };
            let exit = Exit::ALL
                .into_iter()
                .find(|exit| *exit as u64 == context.exit)
                .expect("translated code reports an exit");
            if retired == 0 {
                block.device_first.set(exit == Exit::Device);
            }
            self.stats.exits[exit.index()] += 1;
            if retired == 0 {
                return (total, true, false);
            }
            cpu.finish_block(context.next_pc, retired);
            self.stats.block_runs += 1;
            self.stats.native_steps += retired;
            total += retired;
            if !matches!(
                exit,
                Exit::BranchTaken | Exit::BranchNotTaken | Exit::Jump | Exit::End
            ) {
                return (total, exit.needs_interpreter(), false);
            }
            if total == budget || cpu.clint.timer_pending() != timer {
                return (total, false, false);
            }
            if watch(cpu) {
                return (total, false, true);
            }
            physical = if fetch_bare {
                cpu.pc()
            } else {
                match cpu.block_entry() {
                    Some(physical) => physical,
                    None => return (total, true, false),
                }
            };
        }
    }

    /// The current block for `key`, translated if it is missing or its
    /// guest code changed.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn lookup(&mut self, cpu: &Cpu, key: (u64, u64)) -> &Block {
        use std::collections::hash_map::Entry;
        if self.blocks.len() >= self.capacity && !self.blocks.contains_key(&key) {
            self.stats.evicted += self.blocks.len() as u64;
            self.blocks.clear();
        }
        let stats = &mut self.stats;
        match self.blocks.entry(key) {
            Entry::Occupied(entry) => {
                let block = entry.into_mut();
                if block.matches(cpu, key.1) {
                    stats.hits += 1;
                } else {
                    stats.stale += 1;
                    stats.translated += 1;
                    *block = Block::translate(cpu, key.0, key.1);
                }
                block
            }
            Entry::Vacant(entry) => {
                stats.misses += 1;
                stats.translated += 1;
                entry.insert(Block::translate(cpu, key.0, key.1))
            }
        }
    }
}

/// Whether the timer interrupt line keeps its level for the next `len`
/// steps. Each step ticks `mtime` once.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn timer_steady(cpu: &Cpu, len: u64) -> bool {
    cpu.clint.timer_pending()
        || cpu
            .clint
            .mtime()
            .checked_add(len - 1)
            .is_some_and(|last| last < cpu.clint.mtimecmp())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Block {
    fn translate(cpu: &Cpu, pc: u64, physical: u64) -> Self {
        const PAGE: u64 = 4096;
        let room = ((PAGE - (pc & (PAGE - 1))) / 4) as usize;
        let words: Vec<u32> = (0..room.min(translate::MAX_BLOCK))
            .map_while(|index| {
                let bytes = cpu.memory.read(physical + 4 * index as u64, 4).ok()?;
                Some(u32::from_le_bytes(bytes.try_into().unwrap()))
            })
            .collect();
        let target = translate::Target {
            pc,
            physical,
            helper: access as *const () as usize as u64,
            layout: LAYOUT,
        };
        let translation = translate::translate(&target, &words);
        let watched = translation.len.max(1).min(words.len());
        Self {
            guest: words[..watched]
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect(),
            len: translation.len as u64,
            code: (translation.len > 0)
                .then(|| exec::ExecBuffer::new(&translation.code))
                .flatten(),
            device_first: std::cell::Cell::new(false),
        }
    }

    /// Whether the guest code at `physical` is still what was translated.
    fn matches(&self, cpu: &Cpu, physical: u64) -> bool {
        cpu.memory
            .read(physical, self.guest.len())
            .is_ok_and(|bytes| bytes == self.guest)
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};
    use crate::clint::CLINT_BASE;

    const RAM: usize = 64 * 1024;
    const BASE: u64 = 0x1000;

    fn r_type(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, opcode: u32) -> u32 {
        (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | opcode
    }

    fn load(build: impl FnOnce(&mut Assembler)) -> Cpu {
        let mut asm = Assembler::new(BASE);
        build(&mut asm);
        let program = asm.finish().unwrap();
        let mut cpu = Cpu::new(RAM, BASE);
        cpu.memory.write(BASE, &program.bytes).unwrap();
        cpu
    }

    fn assert_same(reference: &Cpu, jit: &Cpu) {
        for index in 0..32 {
            assert_eq!(reference.reg(index), jit.reg(index), "x{index}");
        }
        assert_eq!(reference.pc(), jit.pc());
        assert_eq!(reference.privilege(), jit.privilege());
        assert_eq!(reference.clint.mtime(), jit.clint.mtime());
        assert_eq!(
            reference.memory.read(0, RAM).unwrap(),
            jit.memory.read(0, RAM).unwrap()
        );
    }

    /// Run a program for `steps` hart steps on the interpreter and on the
    /// JIT, check both end in the same state, and return the JIT run.
    fn both(steps: u64, build: impl Fn(&mut Assembler)) -> (Cpu, Stats) {
        let mut reference = load(&build);
        for _ in 0..steps {
            reference.step_hart();
        }
        let mut cpu = load(&build);
        let mut jit = Jit::new();
        jit.run(&mut cpu, steps);
        assert_same(&reference, &cpu);
        (cpu, jit.stats())
    }

    #[test]
    fn integer_arithmetic_and_upper_immediates_match_the_interpreter() {
        let (cpu, stats) = both(40, |a| {
            a.li(T0, 0x1234_5678_9abc_def0);
            a.li(T1, -7);
            a.addi(S0, T0, -2048);
            a.xori(S1, T1, 0x555);
            a.ori(A0, T1, 0x0f0);
            a.andi(A1, T0, -16);
            a.slti(A2, T1, -6);
            a.sltiu(A3, T1, -1);
            a.add(A4, T0, T1);
            a.sub(A5, T1, T0);
            a.xor(A6, T0, T1);
            a.or(A7, T0, T1);
            a.and(S2, T0, T1);
            a.slt(S3, T1, T0);
            a.sltu(S4, T1, T0);
            a.lui(S5, 0x8_0000);
            a.auipc(S6, 0xfffff);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), (-7_i64 | 0x0f0) as u64);
        assert_eq!(cpu.reg(12), 1);
        assert_eq!(cpu.reg(13), 1);
        assert_eq!(cpu.reg(19), 1);
        assert_eq!(cpu.reg(20), 0);
        assert_eq!(cpu.reg(21), 0xffff_ffff_8000_0000);
        assert!(stats.native_steps > 30, "{stats:?}");
    }

    #[test]
    fn shifts_and_word_operations_match_the_interpreter() {
        let (cpu, _) = both(30, |a| {
            a.li(T0, -0x1234_5678_9abc);
            a.li(T1, 68);
            a.slli(S0, T0, 63);
            a.srli(S1, T0, 1);
            a.srai(A0, T0, 33);
            a.sll(A1, T0, T1);
            a.srl(A2, T0, T1);
            a.sra(A3, T0, T1);
            a.addiw(A4, T0, 1);
            a.word(r_type(0, 31, 5, 1, 15, 0x1b)); // slliw a5, t0, 31
            a.word(r_type(0, 4, 5, 5, 16, 0x1b)); // srliw a6, t0, 4
            a.word(r_type(0x20, 4, 5, 5, 17, 0x1b)); // sraiw a7, t0, 4
            a.word(r_type(0, 6, 5, 0, 18, 0x3b)); // addw s2, t0, t1
            a.word(r_type(0x20, 6, 5, 0, 19, 0x3b)); // subw s3, t0, t1
            a.word(r_type(0, 6, 5, 1, 20, 0x3b)); // sllw s4, t0, t1
            a.word(r_type(0, 6, 5, 5, 21, 0x3b)); // srlw s5, t0, t1
            a.word(r_type(0x20, 6, 5, 5, 22, 0x3b)); // sraw s6, t0, t1
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(11), (-0x1234_5678_9abc_i64 as u64) << 4);
        let low = (-0x1234_5678_9abc_i64) as u32;
        assert_eq!(cpu.reg(18), low.wrapping_add(68) as i32 as u64);
    }

    #[test]
    fn multiplies_cover_signed_and_unsigned_high_halves() {
        for (x, y) in [(i64::MIN, -1), (-3, 7), (i64::MAX, i64::MAX), (-1, -1)] {
            both(16, |a| {
                a.li(T0, x);
                a.li(T1, y);
                a.mul(S0, T0, T1);
                a.word(r_type(1, 6, 5, 1, 9, 0x33)); // mulh s1, t0, t1
                a.word(r_type(1, 6, 5, 2, 10, 0x33)); // mulhsu a0, t0, t1
                a.word(r_type(1, 6, 5, 3, 11, 0x33)); // mulhu a1, t0, t1
                a.word(r_type(1, 6, 5, 0, 12, 0x3b)); // mulw a2, t0, t1
                a.label("end");
                a.j("end");
            });
        }
    }

    #[test]
    fn a_counting_loop_runs_from_translated_blocks() {
        let (cpu, stats) = both(3_005, |a| {
            a.li(T0, 1000);
            a.label("loop");
            a.add(A0, A0, T0);
            a.addi(T0, T0, -1);
            a.bnez(T0, "loop");
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), 500_500);
        assert!(stats.block_runs >= 1000, "{stats:?}");
        assert_eq!(stats.interpreted_steps, 0);
    }

    #[test]
    fn writes_to_x0_are_dropped() {
        let (cpu, _) = both(5, |a| {
            a.addi(ZERO, ZERO, 5);
            a.lui(ZERO, 1);
            a.word(r_type(1, 0, 0, 0, 0, 0x33)); // mul x0, x0, x0
            a.add(T0, ZERO, ZERO);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(0), 0);
    }

    /// Run on a JIT with a given cache capacity, against the interpreter.
    fn both_with(jit: &mut Jit, steps: u64, build: impl Fn(&mut Assembler)) -> (Cpu, Cpu) {
        let mut reference = load(&build);
        for _ in 0..steps {
            reference.step_hart();
        }
        let mut cpu = load(&build);
        jit.run(&mut cpu, steps);
        assert_same(&reference, &cpu);
        (reference, cpu)
    }

    /// Point `mtvec` at a handler that copies `mcause` and `mtval` into
    /// s2 and s3, then spins.
    fn trap_handler(a: &mut Assembler) {
        a.la(T6, "handler");
        a.csrw(0x305, T6);
    }

    fn handler(a: &mut Assembler) {
        a.align(4);
        a.label("handler");
        a.csrr(S2, 0x342);
        a.csrr(S3, 0x343);
        a.label("spin");
        a.j("spin");
    }

    #[test]
    fn loads_and_stores_of_every_width_run_natively() {
        let (cpu, stats) = both(40, |a| {
            a.li(SP, 0x8000);
            a.li(T0, -0x0123_4567_89ab_cdf0);
            a.sd(T0, 0, SP);
            a.sw(T0, 8, SP);
            a.sh(T0, 12, SP);
            a.sb(T0, 14, SP);
            a.ld(A0, 0, SP);
            a.lw(A1, 0, SP);
            a.lwu(A2, 0, SP);
            a.lh(A3, 6, SP);
            a.lhu(A4, 6, SP);
            a.lb(A5, 7, SP);
            a.lbu(A6, 7, SP);
            a.lw(A7, 8, SP);
            a.lh(S4, 12, SP);
            a.lb(S5, 14, SP);
            a.ld(ZERO, 0, SP);
            a.label("end");
            a.j("end");
        });
        let value = -0x0123_4567_89ab_cdf0_i64 as u64;
        assert_eq!(cpu.reg(10), value);
        assert_eq!(cpu.reg(11), value as u32 as i32 as u64);
        assert_eq!(cpu.reg(12), value as u32 as u64);
        assert_eq!(cpu.reg(13), (value >> 48) as u16 as i16 as u64);
        assert_eq!(cpu.reg(14), (value >> 48) as u16 as u64);
        assert_eq!(cpu.reg(15), (value >> 56) as u8 as i8 as u64);
        assert_eq!(cpu.reg(16), (value >> 56) as u8 as u64);
        assert_eq!(stats.interpreted_steps, 0, "{stats:?}");
    }

    #[test]
    fn divides_fall_back_to_the_interpreter() {
        let (cpu, stats) = both(8, |a| {
            a.li(T1, 100);
            a.li(T2, 7);
            a.div(A0, T1, T2);
            a.addi(A0, A0, 1);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), 15);
        assert_eq!(stats.interpreted_steps, 1, "{stats:?}");
        assert_eq!(stats.exits(Exit::Unsupported), 1);
    }

    #[test]
    fn device_accesses_leave_native_code_for_the_interpreter() {
        let (cpu, stats) = both(30, |a| {
            a.li(T0, crate::uart::BASE_ADDRESS as i64);
            a.li(T1, 'h' as i64);
            a.sb(T1, 0, T0);
            a.li(T1, 'i' as i64);
            a.sb(T1, 0, T0);
            a.li(T0, (CLINT_BASE + 0xbff8) as i64);
            a.ld(A0, 0, T0);
            a.li(T0, crate::plic::PLIC_BASE as i64 + 4);
            a.li(T1, 5);
            a.sw(T1, 0, T0);
            a.lw(A1, 0, T0);
            a.label("end");
            a.j("end");
        });
        let mut cpu = cpu;
        assert_eq!(cpu.uart.drain_output(), b"hi");
        assert_eq!(cpu.reg(11), 5);
        assert_eq!(stats.exits(Exit::Device), 5, "{stats:?}");
        assert_eq!(stats.interpreted_steps, 5);
    }

    #[test]
    fn misaligned_and_out_of_range_accesses_trap_through_the_emulator() {
        for (address, cause) in [(0x8002, 4), (0x8004, 6), (0x20_0000, 5)] {
            let (cpu, stats) = both(20, |a| {
                trap_handler(a);
                a.li(T0, address);
                a.addi(A0, A0, 1);
                if cause == 6 {
                    a.sd(T0, 0, T0);
                } else {
                    a.ld(T1, 0, T0);
                }
                a.addi(A0, A0, 1);
                a.label("end");
                a.j("end");
                handler(a);
            });
            assert_eq!((cpu.reg(18), cpu.reg(19)), (cause, address as u64));
            assert_eq!(cpu.reg(10), 1);
            assert_eq!(stats.trap_exits(), 1, "{stats:?}");
        }
    }

    #[test]
    fn a_memory_loop_runs_from_the_cache() {
        let (cpu, stats) = both(2_005, |a| {
            a.li(SP, 0x8000);
            a.li(T0, 250);
            a.label("loop");
            a.ld(T1, 0, SP);
            a.add(T1, T1, T0);
            a.sd(T1, 0, SP);
            a.sw(T0, 8, SP);
            a.lw(A0, 8, SP);
            a.addi(T0, T0, -1);
            a.bnez(T0, "loop");
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(6), 250 * 251 / 2);
        assert!(stats.hits > 100 * stats.misses, "{stats:?}");
        assert_eq!(stats.exits(Exit::BranchTaken), 249);
        assert_eq!(stats.interpreted_steps, 0);
    }

    #[test]
    fn fence_i_sfence_vma_and_satp_writes_flush_the_cache() {
        let mut jit = Jit::new();
        let (_, cpu) = both_with(&mut jit, 12, |a| {
            a.addi(A0, A0, 1);
            a.word(0x0000_100f); // fence.i
            a.addi(A0, A0, 1);
            a.sfence_vma();
            a.addi(A0, A0, 1);
            a.csrw(0x180, ZERO);
            a.addi(A0, A0, 1);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(10), 4);
        assert_eq!(jit.stats().flushes, 3, "{:?}", jit.stats());
        assert_eq!(jit.cached_blocks(), 2);
    }

    #[test]
    fn a_full_cache_is_cleared_and_refilled() {
        let program = |a: &mut Assembler| {
            a.li(T0, 50);
            a.label("loop");
            a.addi(A0, A0, 1);
            a.j("b");
            a.label("b");
            a.addi(A1, A1, 1);
            a.j("c");
            a.label("c");
            a.addi(T0, T0, -1);
            a.bnez(T0, "loop");
            a.label("end");
            a.j("end");
        };
        let mut small = Jit::with_capacity(2);
        let (_, cpu) = both_with(&mut small, 400, program);
        assert_eq!(cpu.reg(10), 50);
        assert!(small.stats().evicted > 0, "{:?}", small.stats());
        assert!(small.cached_blocks() <= 2);
        let mut large = Jit::new();
        both_with(&mut large, 400, program);
        assert_eq!(large.stats().evicted, 0);
        assert!(large.stats().hit_rate() > 0.95, "{:?}", large.stats());
    }

    #[test]
    fn a_store_into_the_running_block_takes_effect_on_the_next_instruction() {
        let mut patch = Assembler::new(0);
        patch.addi(T0, T0, 100);
        let patch = patch.finish().unwrap().bytes;
        let patch = i64::from(u32::from_le_bytes(patch[..4].try_into().unwrap()));
        let (cpu, stats) = both(12, |a| {
            a.li(T1, patch);
            a.la(T2, "patch");
            a.sw(T1, 0, T2);
            a.label("patch");
            a.addi(T0, T0, 1);
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(5), 100);
        assert_eq!(stats.exits(Exit::CodeWrite), 1, "{stats:?}");
    }

    #[test]
    fn a_misaligned_jalr_traps_without_writing_its_link_register() {
        let (cpu, _) = both(4, |a| {
            a.li(T0, BASE as i64 + 0x102);
            a.addi(A0, A0, 1);
            a.jalr(RA, T0, 0);
        });
        assert_eq!(cpu.reg(1), 0);
        assert_eq!(cpu.reg(10), 1);
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn rewritten_code_is_translated_again() {
        let mut patch = Assembler::new(0);
        patch.addi(T0, T0, 100);
        let patch = patch.finish().unwrap().bytes;
        let patch = i64::from(u32::from_le_bytes(patch[..4].try_into().unwrap()));
        let (cpu, stats) = both(20, |a| {
            a.li(T1, patch);
            a.la(T2, "patch");
            a.label("patch");
            a.addi(T0, T0, 1);
            a.bnez(T3, "end");
            a.addi(T3, ZERO, 1);
            a.sw(T1, 0, T2);
            a.word(0x0000_100f); // fence.i
            a.j("patch");
            a.label("end");
            a.j("end");
        });
        assert_eq!(cpu.reg(5), 101);
        assert!(stats.translated >= 5, "{stats:?}");
    }

    #[test]
    fn a_timer_interrupt_lands_on_the_same_instruction() {
        for compare in [30, 47, 64] {
            let (cpu, stats) = both(200, |a| {
                a.la(T0, "handler");
                a.csrw(0x305, T0);
                a.li(T0, 0x80);
                a.csrs(0x304, T0);
                a.li(T0, 8);
                a.csrs(0x300, T0);
                a.li(T0, (CLINT_BASE + 0x4000) as i64);
                a.li(T1, compare);
                a.sd(T1, 0, T0);
                for _ in 0..60 {
                    a.addi(A0, A0, 1);
                }
                a.label("end");
                a.j("end");
                a.align(4);
                a.label("handler");
                a.addi(S1, S1, 1);
                a.label("spin");
                a.j("spin");
            });
            assert_eq!(cpu.reg(9), 1);
            assert!(cpu.reg(10) < 60, "{compare}: {}", cpu.reg(10));
            assert!(stats.block_runs > 0);
        }
    }

    #[test]
    fn a_short_step_budget_leaves_the_tail_to_the_interpreter() {
        let build = |a: &mut Assembler| {
            for _ in 0..10 {
                a.addi(A0, A0, 3);
            }
            a.label("end");
            a.j("end");
        };
        let mut reference = load(build);
        let mut cpu = load(build);
        let mut jit = Jit::new();
        for steps in [3, 1, 7, 2, 5] {
            for _ in 0..steps {
                reference.step_hart();
            }
            jit.run(&mut cpu, steps);
            assert_same(&reference, &cpu);
        }
    }

    /// A loop that never leaves native code.
    fn native_loop(a: &mut Assembler) {
        a.li(T0, 1000);
        a.label("loop");
        a.addi(A0, A0, 1);
        a.addi(A1, A1, 2);
        a.addi(T0, T0, -1);
        a.bnez(T0, "loop");
        a.label("end");
        a.j("end");
    }

    /// A loop whose body mixes native code with a CSR read, which only the
    /// interpreter runs.
    fn csr_loop(a: &mut Assembler) {
        a.li(T0, 1000);
        a.label("loop");
        a.addi(A0, A0, 1);
        a.csrr(A1, 0x340);
        a.addi(T0, T0, -1);
        a.bnez(T0, "loop");
        a.label("end");
        a.j("end");
    }

    #[test]
    fn a_watch_that_stops_at_once_takes_no_steps() {
        let mut cpu = load(csr_loop);
        let taken = Jit::new().run_watched(&mut cpu, 100, &mut |_| true);
        assert_eq!(taken, 0);
        assert_eq!(cpu.pc(), BASE);
    }

    #[test]
    fn a_watch_stops_the_run_at_the_same_pc_the_interpreter_reaches() {
        let mut reference = load(csr_loop);
        let mut cpu = load(csr_loop);
        let csr_read = BASE + 8;
        let mut jit = Jit::new();
        let mut seen = 0;
        let taken = jit.run_watched(&mut cpu, 10_000, &mut |cpu| {
            seen += u64::from(cpu.pc() == csr_read);
            seen == 5
        });
        for _ in 0..taken {
            reference.step_hart();
        }
        assert_same(&reference, &cpu);
        assert_eq!(cpu.pc(), csr_read);
        assert_eq!(cpu.reg(10), 5);
    }

    #[test]
    fn a_watch_stops_a_chain_of_native_blocks_between_two_of_them() {
        let mut reference = load(native_loop);
        let mut cpu = load(native_loop);
        let head = BASE + 4;
        let mut jit = Jit::new();
        let mut seen = 0;
        let taken = jit.run_watched(&mut cpu, 10_000, &mut |cpu| {
            seen += u64::from(cpu.pc() == head);
            seen == 7
        });
        for _ in 0..taken {
            reference.step_hart();
        }
        assert_same(&reference, &cpu);
        assert_eq!((cpu.pc(), cpu.reg(10)), (head, 7));
        assert_eq!(jit.stats().interpreted_steps, 0);
    }

    #[test]
    fn the_watch_runs_before_each_interpreted_step() {
        let mut cpu = load(csr_loop);
        let mut jit = Jit::new();
        let mut calls = 0;
        let taken = jit.run_watched(&mut cpu, 400, &mut |_| {
            calls += 1;
            false
        });
        assert_eq!(taken, 400);
        assert!(calls >= jit.stats().interpreted_steps, "{calls}");
    }
}
