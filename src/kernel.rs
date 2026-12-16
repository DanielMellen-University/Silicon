//! Silicon's own tiny kernel and a host runner that boots it.
//!
//! The kernel is RV64IM code built by the in-repo assembler
//! ([`crate::asm`]), so it needs no RISC-V cross toolchain. It boots in
//! machine mode: it clears its `.bss`, sets up a stack, brings up the UART,
//! builds Sv39 page tables, delegates exceptions to a supervisor trap
//! handler and drops to supervisor mode with paging on. There it prints a
//! boot banner and runs a line-based console over the serial port.
//! [`Machine`] loads the kernel's ELF image into a [`Cpu`] and connects the
//! UART to host byte queues.
//!
//! The console is task 0. `spawn` starts up to three more tasks with
//! their own stacks, and the machine trap handler switches between the live
//! ones round robin on every timer tick or `yield`.
//!
//! The kernel also drives the virtio block disk ([`crate::virtio_blk`]) with
//! its own polled driver. `read N` and `cat N` print a sector as a hex dump or
//! as text; [`demo_disk`] is the image every [`Machine`] boots with.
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
//!
//! machine.send("spawn\nsleep 4\n");
//! machine.run(1_000_000);
//! assert!(machine.task_count(1) > 0);
//! assert_eq!(machine.current_task(), 0);
//! ```

use std::collections::VecDeque;

use crate::{
    asm::{Assembler, Program, Reg, reg::*},
    clint::CLINT_BASE,
    cpu::Cpu,
    elf,
    jit::{Jit, Stats},
    plic::{PLIC_BASE, PLIC_SIZE},
    uart,
    virtio_blk::{self, SECTOR_SIZE, VirtioBlk, reg},
};

/// Address the kernel image loads and starts at.
pub const BASE: u64 = 0x1000;
/// Guest RAM the runner gives the kernel.
pub const RAM_SIZE: usize = 1 << 20;
/// Longest console line the kernel keeps; extra typed bytes are ignored.
pub const LINE_MAX: usize = 63;
/// Default step budget for one [`Machine::run`] call in the helpers.
pub const STEP_BUDGET: u64 = 2_000_000;
/// `mtime` ticks between timer interrupts. `mtime` advances once per
/// retired instruction.
pub const TIMER_INTERVAL: u64 = 5_000;

const STACK_SIZE: u64 = 0x1000;
/// Task slots, the console task included. Slot 0 is the console and runs
/// on the boot stack; every other slot gets a stack of its own.
pub const MAX_TASKS: u64 = 4;
/// Task ids of the most recent switches, kept in a ring.
const TRACE_SIZE: u64 = 32;
/// Switches the `trace` command prints.
const TRACE_SHOWN: i64 = 16;
const MTIME: u64 = CLINT_BASE + 0xbff8;
const MTIMECMP: u64 = CLINT_BASE + 0x4000;
/// `mie.MTIE`, and `mcause` for a machine timer interrupt.
const MTIE: i64 = 1 << 7;
const TIMER_CAUSE: i64 = i64::MIN | 7;
/// `mie.MSIE`, and `mcause` for a machine software interrupt, which
/// `yield` raises through the CLINT's `msip` register.
const MSIE: i64 = 1 << 3;
const SOFTWARE_CAUSE: i64 = i64::MIN | 3;
const MSIP: u64 = CLINT_BASE;
const MIE: u16 = 0x304;
const MTVEC: u16 = 0x305;
const MEPC: u16 = 0x341;
const MCAUSE: u16 = 0x342;
const MTVAL: u16 = 0x343;
const MSTATUS: u16 = 0x300;
const MEDELEG: u16 = 0x302;
const STVEC: u16 = 0x105;
const SEPC: u16 = 0x141;
const SCAUSE: u16 = 0x142;
const STVAL: u16 = 0x143;
const SATP: u16 = 0x180;
/// `mstatus.MPP` and its supervisor value.
const MPP: i64 = 3 << 11;
const MPP_SUPERVISOR: i64 = 1 << 11;
/// Exceptions machine mode hands to the supervisor handler: every cause
/// up to an environment call from U-mode, plus the three page faults.
const DELEGATED: i64 = 0x1ff | 1 << 12 | 1 << 13 | 1 << 15;
/// An address with no page table entry, for the `fault` command.
const UNMAPPED: i64 = 0x0800_0000;

/// Virtual address where the kernel maps its test page a second time,
/// read-only, far above physical RAM.
pub const ALIAS: u64 = 0x20_0000_0000;

/// Size of a base page, and of a leaf at each higher Sv39 level.
pub const PAGE_SIZE: u64 = 1 << 12;
const MEGAPAGE: u64 = 1 << 21;
/// Pages reserved for page tables: the root and the tables under it.
const PAGE_TABLES: u64 = 6;
const SATP_SV39: i64 = 8;
const PTE_V: i64 = 1 << 0;
const PTE_R: i64 = 1 << 1;
const PTE_W: i64 = 1 << 2;
const PTE_X: i64 = 1 << 3;
const PTE_A: i64 = 1 << 6;
const PTE_D: i64 = 1 << 7;
/// Kernel code and read-only data.
const TEXT: i64 = PTE_V | PTE_R | PTE_X | PTE_A;
/// The read-only alias of the test page.
const READ_ONLY: i64 = PTE_V | PTE_R | PTE_A;
/// Kernel `.bss`, free RAM and device registers.
const DATA: i64 = PTE_V | PTE_R | PTE_W | PTE_A | PTE_D;

/// Registers the trap handler saves: every caller-saved register plus
/// the two callee-saved ones it uses itself.
const TRAP_SAVED: [Reg; 18] = [
    RA, T0, T1, T2, T3, T4, T5, T6, A0, A1, A2, A3, A4, A5, A6, A7, S0, S1,
];

const CAUSES: [&str; 16] = [
    "instruction address misaligned",
    "instruction access fault",
    "illegal instruction",
    "breakpoint",
    "load address misaligned",
    "load access fault",
    "store address misaligned",
    "store access fault",
    "environment call from U-mode",
    "environment call from S-mode",
    "reserved",
    "environment call from M-mode",
    "instruction page fault",
    "load page fault",
    "reserved",
    "store page fault",
];

const HELP: &str = "commands:
  help        show this list
  echo TEXT   print TEXT
  uptime      mtime since boot
  ticks       timer interrupts since boot
  sleep N     wait for N timer interrupts
  info        trap vector, stack, trap count and live tasks
  trap        raise a breakpoint and recover
  fault       load from an unmapped page and recover
  vm          paging status and an aliased page check
  protect     store to a read-only page and recover
  disk        set up the virtio disk and describe it
  read N      read disk sector N and print it in hex
  cat N       read disk sector N and print it as text
  tasks       list tasks with their switches and counts
  spawn KIND  start a task: spin or yield
  kill N      stop task N
  yield       switch to the next task
  trace       the last task switches, oldest first
  halt        stop the kernel
";

/// Console commands in dispatch order: name and handler label.
const COMMANDS: [(&str, &str); 19] = [
    ("help", "cmd_help"),
    ("echo", "cmd_echo"),
    ("uptime", "cmd_uptime"),
    ("ticks", "cmd_ticks"),
    ("sleep", "cmd_sleep"),
    ("info", "cmd_info"),
    ("trap", "cmd_trap"),
    ("fault", "cmd_fault"),
    ("vm", "cmd_vm"),
    ("protect", "cmd_protect"),
    ("disk", "cmd_disk"),
    ("read", "cmd_read"),
    ("cat", "cmd_cat"),
    ("tasks", "cmd_tasks"),
    ("spawn", "cmd_spawn"),
    ("kill", "cmd_kill"),
    ("yield", "cmd_yield"),
    ("trace", "cmd_trace"),
    ("halt", "cmd_halt"),
];

/// Stack frame size for saving `regs`, keeping `sp` 16-byte aligned.
const fn frame(regs: &[Reg]) -> i64 {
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

/// Machine-mode entry: clear `.bss`, set the stack and machine trap
/// vector, build the page tables, delegate exceptions, arm the timer and
/// drop to supervisor mode at `supervisor_main`.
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
    a.la(T0, "machine_trap");
    a.csrw(MTVEC, T0);
    a.call("uart_init");
    a.call("sched_init");
    a.call("vm_init");
    a.li(T0, DELEGATED);
    a.csrw(MEDELEG, T0);
    a.la(T0, "trap_vector");
    a.csrw(STVEC, T0);
    a.call("timer_arm");
    a.li(T0, MTIE | MSIE);
    a.csrs(MIE, T0);
    a.li(T0, MPP);
    a.csrc(MSTATUS, T0);
    a.li(T0, MPP_SUPERVISOR);
    a.csrs(MSTATUS, T0);
    a.la(T0, "supervisor_main");
    a.csrw(MEPC, T0);
    a.mret();

    a.label("supervisor_main");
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

/// What each task slot runs, by `task_kind` value.
const KINDS: [&str; 3] = ["shell", "spin", "yield"];
/// `task_kind` values and the `spawn` words that create them.
const KIND_SPIN: i64 = 1;
const KIND_YIELD: i64 = 2;
const SPAWNABLE: [(&str, i64); 2] = [("spin", KIND_SPIN), ("yield", KIND_YIELD)];
/// Entry point of each kind: a label, with `shell` (0) having none.
const ENTRIES: [&str; 3] = ["halt", "task_spin", "task_yield"];

/// A saved task context, lowest address first: `ra`, `s0` to `s11`,
/// then the CSRs in [`CONTEXT_CSRS`]. Above it, on the same stack, sits the trap frame the
/// machine trap handler pops on its way out.
const CONTEXT_REGS: [Reg; 13] = [RA, S0, S1, S2, S3, S4, S5, S6, S7, S8, S9, S10, S11];
/// CSRs saved after the registers. A trap handler that a task is inside
/// when the timer fires must find its own `sepc`, `scause` and `stval`
/// again when it runs on.
const CONTEXT_CSRS: [u16; 4] = [MEPC, SEPC, SCAUSE, STVAL];
const CONTEXT_MEPC: i64 = 13 * 8;
const CONTEXT: i64 = frame(&[RA; 17]);
const TRAP_FRAME: i64 = frame(&TRAP_SAVED);
/// Offset of `a0` inside the trap frame, where a new task finds its id.
const TRAP_A0: i64 = 8 * 8;

/// Load word `id` of the task table `table` into `dst`. Clobbers `T6`.
fn load_slot(a: &mut Assembler, dst: Reg, table: &str, id: Reg) {
    a.la(dst, table);
    a.slli(T6, id, 3);
    a.add(dst, dst, T6);
    a.ld(dst, 0, dst);
}

/// Store `src` in word `id` of the task table `table`. Clobbers `tmp` and `T6`.
fn store_slot(a: &mut Assembler, src: Reg, table: &str, id: Reg, tmp: Reg) {
    a.la(tmp, table);
    a.slli(T6, id, 3);
    a.add(tmp, tmp, T6);
    a.sd(src, 0, tmp);
}

/// Task bookkeeping. `sched_init` makes the console task 0, live and
/// current.
fn tasks(a: &mut Assembler) {
    a.label("sched_init");
    a.la(T0, "task_live");
    a.li(T1, 1);
    a.sd(T1, 0, T0);
    a.la(T0, "task_runs");
    a.sd(T1, 0, T0);
    a.ret();

    // task_create(a0 = kind) -> a0 = id, or -1 when every slot is taken.
    // The new task's stack gets a context and a trap frame, so the first
    // switch to it pops them and `mret`s into its entry point with its id
    // in `a0`.
    a.label("task_create");
    a.li(T0, 1);
    a.label("create_find");
    a.li(T1, MAX_TASKS as i64);
    a.bgeu(T0, T1, "create_full");
    load_slot(a, T2, "task_live", T0);
    a.beqz(T2, "create_found");
    a.addi(T0, T0, 1);
    a.j("create_find");
    a.label("create_full");
    a.li(A0, -1);
    a.ret();
    a.label("create_found");
    a.la(T1, "task_stacks");
    a.li(T2, STACK_SIZE as i64);
    a.mul(T2, T2, T0);
    a.add(T1, T1, T2);
    a.addi(T1, T1, -(CONTEXT + TRAP_FRAME));
    a.li(T2, 0);
    a.label("create_zero");
    a.add(T3, T1, T2);
    a.sd(ZERO, 0, T3);
    a.addi(T2, T2, 8);
    a.li(T3, CONTEXT + TRAP_FRAME);
    a.bltu(T2, T3, "create_zero");
    a.la(T2, "machine_trap_return");
    a.sd(T2, 0, T1);
    a.la(T2, "task_entries");
    a.slli(T3, A0, 3);
    a.add(T2, T2, T3);
    a.ld(T2, 0, T2);
    a.sd(T2, CONTEXT_MEPC, T1);
    a.sd(T0, CONTEXT + TRAP_A0, T1);
    store_slot(a, T1, "task_sp", T0, T2);
    store_slot(a, A0, "task_kind", T0, T2);
    store_slot(a, ZERO, "task_count", T0, T2);
    store_slot(a, ZERO, "task_runs", T0, T2);
    a.li(T1, 1);
    store_slot(a, T1, "task_live", T0, T2);
    a.mv(A0, T0);
    a.ret();

    // live_tasks() -> a0, the number of occupied task slots.
    a.label("live_tasks");
    a.la(T0, "task_live");
    a.li(T1, MAX_TASKS as i64);
    a.li(A0, 0);
    a.label("live_next");
    a.beqz(T1, "live_done");
    a.ld(T2, 0, T0);
    a.sltu(T2, ZERO, T2);
    a.add(A0, A0, T2);
    a.addi(T0, T0, 8);
    a.addi(T1, T1, -1);
    a.j("live_next");
    a.label("live_done");
    a.ret();

    // task_switch: the one place the CPU changes tasks. It runs inside the
    // machine trap handler, so the interrupted task's caller-saved registers
    // are already in its trap frame. Save the rest of its context, switch
    // stacks to the next live slot in round-robin order and restore that
    // task's context. It returns on the new stack, to wherever the new
    // task last called it from.
    a.label("task_switch");
    a.la(T0, "current");
    a.ld(T1, 0, T0);
    a.mv(T2, T1);
    a.label("switch_pick");
    a.addi(T2, T2, 1);
    a.li(T3, MAX_TASKS as i64);
    a.bltu(T2, T3, "switch_try");
    a.li(T2, 0);
    a.label("switch_try");
    a.beq(T2, T1, "switch_done");
    load_slot(a, T4, "task_live", T2);
    a.beqz(T4, "switch_pick");
    a.addi(SP, SP, -CONTEXT);
    for (slot, reg) in CONTEXT_REGS.into_iter().enumerate() {
        a.sd(reg, slot as i64 * 8, SP);
    }
    for (slot, csr) in CONTEXT_CSRS.into_iter().enumerate() {
        a.csrr(T3, csr);
        a.sd(T3, CONTEXT_MEPC + slot as i64 * 8, SP);
    }
    store_slot(a, SP, "task_sp", T1, T4);
    a.sd(T2, 0, T0);
    a.la(T3, "trace_len");
    a.ld(T4, 0, T3);
    a.andi(T5, T4, TRACE_SIZE as i64 - 1);
    a.la(T6, "trace");
    a.add(T6, T6, T5);
    a.sb(T2, 0, T6);
    a.addi(T4, T4, 1);
    a.sd(T4, 0, T3);
    load_slot(a, T3, "task_runs", T2);
    a.addi(T3, T3, 1);
    store_slot(a, T3, "task_runs", T2, T4);
    load_slot(a, SP, "task_sp", T2);
    for (slot, reg) in CONTEXT_REGS.into_iter().enumerate() {
        a.ld(reg, slot as i64 * 8, SP);
    }
    for (slot, csr) in CONTEXT_CSRS.into_iter().enumerate() {
        a.ld(T3, CONTEXT_MEPC + slot as i64 * 8, SP);
        a.csrw(csr, T3);
    }
    a.addi(SP, SP, CONTEXT);
    a.label("switch_done");
    a.ret();

    // A task that counts in a callee-saved register and publishes the
    // count, so a switch that loses a register shows up as a count that
    // goes backwards.
    a.label("task_spin");
    a.la(S0, "task_count");
    a.slli(T0, A0, 3);
    a.add(S0, S0, T0);
    a.li(S1, 0);
    a.label("spin_loop");
    a.addi(S1, S1, 1);
    a.sd(S1, 0, S0);
    a.j("spin_loop");

    // A task that gives up the CPU after every pass instead of waiting
    // for the timer, so it counts once per turn.
    a.label("task_yield");
    a.la(S0, "task_count");
    a.slli(T0, A0, 3);
    a.add(S0, S0, T0);
    a.li(S1, 0);
    a.label("yield_loop");
    a.addi(S1, S1, 1);
    a.sd(S1, 0, S0);
    a.call("yield_now");
    a.j("yield_loop");

    // yield_now: raise a machine software interrupt. The handler runs
    // before the next instruction and is where the task switch happens.
    a.label("yield_now");
    a.li(T0, MSIP as i64);
    a.li(T1, 1);
    a.sw(T1, 0, T0);
    a.ret();
}

/// The virtio block driver. `disk_init() -> a0` probes and sets up the
/// device and returns 0, or a nonzero [`DiskError`] code.
fn disk_driver(a: &mut Assembler) {
    let base = virtio_blk::MMIO_BASE as i64;
    // disk_open() -> a0: disk_init the first time, then just success.
    a.label("disk_open");
    push(a, &[RA]);
    a.la(T0, "disk_ready");
    a.ld(T1, 0, T0);
    a.li(A0, DiskError::None as i64);
    a.bnez(T1, "open_done");
    a.call("disk_init");
    a.bnez(A0, "open_done");
    a.la(T0, "disk_ready");
    a.li(T1, 1);
    a.sd(T1, 0, T0);
    a.label("open_done");
    pop(a, &[RA]);
    a.ret();

    // disk_read(a0 = sector) -> a0: read one sector into the DMA page's
    // buffer. Three descriptors chain a request header, the buffer the
    // device writes and a status byte the device writes.
    a.label("disk_read");
    a.la(T3, "disk_dma");
    a.sw(ZERO, DMA_HEADER, T3);
    a.sw(ZERO, DMA_HEADER + 4, T3);
    a.sd(A0, DMA_HEADER + 8, T3);
    a.li(T1, DISK_PENDING);
    a.sb(T1, DMA_STATUS, T3);
    disk_descriptor(a, 0, DMA_HEADER, 16, virtio_blk::DESC_F_NEXT, 1);
    disk_descriptor(
        a,
        1,
        DMA_BUFFER,
        SECTOR_SIZE as i64,
        virtio_blk::DESC_F_NEXT | virtio_blk::DESC_F_WRITE,
        2,
    );
    disk_descriptor(a, 2, DMA_STATUS, 1, virtio_blk::DESC_F_WRITE, 0);
    // Publish head 0 in the next available slot, then bump the index.
    a.la(T5, "disk_avail");
    a.ld(T1, 0, T5);
    a.andi(T2, T1, DISK_QUEUE as i64 - 1);
    a.slli(T2, T2, 1);
    a.add(T2, T3, T2);
    a.sh(ZERO, DMA_AVAIL + 4, T2);
    a.addi(T1, T1, 1);
    a.sd(T1, 0, T5);
    a.sh(T1, DMA_AVAIL + 2, T3);
    a.li(T0, base);
    a.sw(ZERO, reg::QUEUE_NOTIFY as i64, T0);
    // The device runs the request before the notify store retires, but a
    // real one would not, so poll the used ring with a bound.
    a.slli(T1, T1, 48);
    a.srli(T1, T1, 48);
    a.li(T2, DISK_POLLS);
    a.label("read_poll");
    a.lhu(T4, DMA_USED + 2, T3);
    a.beq(T4, T1, "read_done");
    a.addi(T2, T2, -1);
    a.bnez(T2, "read_poll");
    a.li(A0, DiskError::Timeout as i64);
    a.ret();
    a.label("read_done");
    a.lw(T4, reg::INTERRUPT_STATUS as i64, T0);
    a.sw(T4, reg::INTERRUPT_ACK as i64, T0);
    a.lbu(T4, DMA_STATUS, T3);
    a.li(A0, DiskError::None as i64);
    a.beqz(T4, "read_ok");
    a.li(A0, DiskError::Io as i64);
    a.label("read_ok");
    a.ret();

    a.label("disk_init");
    a.li(T0, base);
    a.li(T1, 0);
    a.lw(T1, reg::MAGIC_VALUE as i64, T0);
    a.li(T2, i64::from(virtio_blk::MAGIC_VALUE));
    a.bne(T1, T2, "disk_absent");
    a.lw(T1, reg::VERSION as i64, T0);
    a.li(T2, i64::from(virtio_blk::VERSION));
    a.bne(T1, T2, "disk_absent");
    a.lw(T1, reg::DEVICE_ID as i64, T0);
    a.li(T2, i64::from(virtio_blk::DEVICE_ID_BLOCK));
    a.bne(T1, T2, "disk_absent");
    // Reset, then announce the driver: ACKNOWLEDGE, then DRIVER.
    a.sw(ZERO, reg::STATUS as i64, T0);
    a.li(T1, i64::from(virtio_blk::status::ACKNOWLEDGE));
    a.sw(T1, reg::STATUS as i64, T0);
    a.li(
        T1,
        i64::from(virtio_blk::status::ACKNOWLEDGE | virtio_blk::status::DRIVER),
    );
    a.sw(T1, reg::STATUS as i64, T0);
    // Accept the features the driver uses out of what the device offers.
    a.sw(ZERO, reg::DEVICE_FEATURES_SEL as i64, T0);
    a.lw(T1, reg::DEVICE_FEATURES as i64, T0);
    a.andi(T1, T1, DISK_FEATURES as i64);
    a.la(T2, "disk_features");
    a.sd(T1, 0, T2);
    a.sw(ZERO, reg::DRIVER_FEATURES_SEL as i64, T0);
    a.sw(T1, reg::DRIVER_FEATURES as i64, T0);
    a.li(T1, 1);
    a.sw(T1, reg::DRIVER_FEATURES_SEL as i64, T0);
    a.sw(ZERO, reg::DRIVER_FEATURES as i64, T0);
    // The device keeps FEATURES_OK only if it accepts the subset.
    a.li(T1, i64::from(DISK_STATUS_FEATURES));
    a.sw(T1, reg::STATUS as i64, T0);
    a.lw(T1, reg::STATUS as i64, T0);
    a.andi(T1, T1, i64::from(virtio_blk::status::FEATURES_OK));
    a.beqz(T1, "disk_rejected");
    // One queue in the DMA page. Fresh rings start at index 0 on both
    // sides, since the device restarts its own at QUEUE_READY.
    a.sw(ZERO, reg::QUEUE_SEL as i64, T0);
    a.lw(T1, reg::QUEUE_NUM_MAX as i64, T0);
    a.li(T2, DISK_QUEUE as i64);
    a.bltu(T1, T2, "disk_rejected");
    a.sw(T2, reg::QUEUE_NUM as i64, T0);
    a.la(T3, "disk_dma");
    a.sw(ZERO, DMA_AVAIL, T3);
    a.sw(ZERO, DMA_USED, T3);
    a.la(T4, "disk_avail");
    a.sd(ZERO, 0, T4);
    for (low, high, offset) in [
        (reg::QUEUE_DESC_LOW, reg::QUEUE_DESC_HIGH, DMA_DESC),
        (reg::QUEUE_AVAIL_LOW, reg::QUEUE_AVAIL_HIGH, DMA_AVAIL),
        (reg::QUEUE_USED_LOW, reg::QUEUE_USED_HIGH, DMA_USED),
    ] {
        a.addi(T4, T3, offset);
        a.sw(T4, low as i64, T0);
        a.sw(ZERO, high as i64, T0);
    }
    a.li(T1, 1);
    a.sw(T1, reg::QUEUE_READY as i64, T0);
    a.li(
        T1,
        i64::from(virtio_blk::status::DRIVER_OK | DISK_STATUS_FEATURES),
    );
    a.sw(T1, reg::STATUS as i64, T0);
    // The capacity in sectors is the first 64-bit word of config space.
    a.lwu(T1, reg::CONFIG as i64, T0);
    a.lwu(T2, reg::CONFIG as i64 + 4, T0);
    a.slli(T2, T2, 32);
    a.or(T1, T1, T2);
    a.la(T2, "disk_sectors");
    a.sd(T1, 0, T2);
    a.li(A0, DiskError::None as i64);
    a.ret();
    a.label("disk_absent");
    a.li(A0, DiskError::NoDevice as i64);
    a.ret();
    a.label("disk_rejected");
    a.li(T1, i64::from(virtio_blk::status::FAILED));
    a.sw(T1, reg::STATUS as i64, T0);
    a.li(A0, DiskError::Rejected as i64);
    a.ret();
}

/// Entries in the disk's virtqueue.
const DISK_QUEUE: u64 = 8;
/// Where the driver's DMA page keeps the queue: the descriptor table, the
/// available ring and the used ring.
const DMA_DESC: i64 = 0;
const DMA_AVAIL: i64 = 128;
const DMA_USED: i64 = 256;

/// The request header, the status byte and the sector buffer.
const DMA_HEADER: i64 = 512;
const DMA_STATUS: i64 = 528;
const DMA_BUFFER: i64 = 1024;
/// What the status byte holds until the device overwrites it.
const DISK_PENDING: i64 = 0xff;
/// Polls of the used ring before a transfer counts as lost.
const DISK_POLLS: i64 = 10_000;

/// Fill descriptor `index` of the DMA page's table (base in `T3`) with a
/// buffer at `offset` into the page. Clobbers `T4`.
fn disk_descriptor(a: &mut Assembler, index: i64, offset: i64, len: i64, flags: u16, next: u16) {
    let entry = DMA_DESC + index * 16;
    a.addi(T4, T3, offset);
    a.sd(T4, entry, T3);
    a.li(T4, len);
    a.sw(T4, entry + 8, T3);
    a.li(T4, i64::from(flags) | i64::from(next) << 16);
    a.sw(T4, entry + 12, T3);
}

/// Feature bits the driver uses: the device's block size.
const DISK_FEATURES: u64 = virtio_blk::FEATURE_BLK_SIZE;
/// Status once the driver has acknowledged itself and asked for FEATURES_OK.
const DISK_STATUS_FEATURES: u8 =
    virtio_blk::status::ACKNOWLEDGE | virtio_blk::status::DRIVER | virtio_blk::status::FEATURES_OK;

/// Why `disk_init` or a transfer failed, as the driver's return codes.
#[derive(Clone, Copy)]
enum DiskError {
    None = 0,
    NoDevice = 1,
    Rejected = 2,
    Io = 3,
    Timeout = 4,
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

/// `parse_dec(a0 = text) -> a0 = value, a1 = end` reads leading decimal
/// digits. No digits gives 0, with `a1` at the start.
fn parse_dec(a: &mut Assembler) {
    a.label("parse_dec");
    a.li(T2, 0);
    a.li(T1, 10);
    a.label("parse_digit");
    a.lbu(T0, 0, A0);
    a.addi(T0, T0, -i64::from(b'0'));
    a.bgeu(T0, T1, "parse_done");
    a.mul(T2, T2, T1);
    a.add(T2, T2, T0);
    a.addi(A0, A0, 1);
    a.j("parse_digit");
    a.label("parse_done");
    a.mv(A1, A0);
    a.mv(A0, T2);
    a.ret();
}

/// `put_hex(a0)` prints `0x` and the hex digits without leading zeros;
/// `put_dec(a0)` prints an unsigned decimal.
fn numbers(a: &mut Assembler) {
    a.label("put_hex");
    push(a, &[RA, S0, S1, S2]);
    a.mv(S0, A0);
    a.li(A0, i64::from(b'0'));
    a.call("putc");
    a.li(A0, i64::from(b'x'));
    a.call("putc");
    a.li(S1, 60);
    a.li(S2, 0);
    a.label("hex_digit");
    a.srl(T0, S0, S1);
    a.andi(T0, T0, 15);
    a.bnez(T0, "hex_emit");
    a.bnez(S2, "hex_emit");
    a.beqz(S1, "hex_emit");
    a.j("hex_next");
    a.label("hex_emit");
    a.li(S2, 1);
    a.la(T1, "hex_digits");
    a.add(T1, T1, T0);
    a.lbu(A0, 0, T1);
    a.call("putc");
    a.label("hex_next");
    a.beqz(S1, "hex_done");
    a.addi(S1, S1, -4);
    a.j("hex_digit");
    a.label("hex_done");
    pop(a, &[RA, S0, S1, S2]);
    a.ret();

    // put_byte(a0) prints the low byte as exactly two hex digits.
    a.label("put_byte");
    push(a, &[RA, S0]);
    a.mv(S0, A0);
    a.srli(T0, S0, 4);
    a.andi(T0, T0, 15);
    a.la(T1, "hex_digits");
    a.add(T1, T1, T0);
    a.lbu(A0, 0, T1);
    a.call("putc");
    a.andi(T0, S0, 15);
    a.la(T1, "hex_digits");
    a.add(T1, T1, T0);
    a.lbu(A0, 0, T1);
    a.call("putc");
    pop(a, &[RA, S0]);
    a.ret();

    // Digits are built backwards in a 20-byte buffer above the saved
    // registers, enough for any u64.
    a.label("put_dec");
    a.addi(SP, SP, -48);
    a.sd(RA, 0, SP);
    a.sd(S0, 8, SP);
    a.sd(S1, 16, SP);
    a.mv(S0, A0);
    a.addi(S1, SP, 44);
    a.li(T2, 10);
    a.label("dec_digit");
    a.remu(T0, S0, T2);
    a.divu(S0, S0, T2);
    a.addi(T0, T0, i64::from(b'0'));
    a.addi(S1, S1, -1);
    a.sb(T0, 0, S1);
    a.bnez(S0, "dec_digit");
    a.label("dec_print");
    a.addi(T0, SP, 44);
    a.beq(S1, T0, "dec_done");
    a.lbu(A0, 0, S1);
    a.call("putc");
    a.addi(S1, S1, 1);
    a.j("dec_print");
    a.label("dec_done");
    a.ld(RA, 0, SP);
    a.ld(S0, 8, SP);
    a.ld(S1, 16, SP);
    a.addi(SP, SP, 48);
    a.ret();
}

/// CSRs and labels of one privilege level's trap handler.
struct Handler {
    name: &'static str,
    banner: &'static str,
    cause: u16,
    epc: u16,
    tval: u16,
}

const SUPERVISOR: Handler = Handler {
    name: "trap_vector",
    banner: "trap: ",
    cause: SCAUSE,
    epc: SEPC,
    tval: STVAL,
};

const MACHINE: Handler = Handler {
    name: "machine_trap",
    banner: "machine trap: ",
    cause: MCAUSE,
    epc: MEPC,
    tval: MTVAL,
};

/// Count a synchronous exception whose cause is in `s0`, report it on the
/// console, step past it and jump to the handler's return path.
fn report_exception(a: &mut Assembler, h: &Handler) {
    let name = h.name;
    a.la(T0, "trap_count");
    a.ld(T1, 0, T0);
    a.addi(T1, T1, 1);
    a.sd(T1, 0, T0);
    a.la_str(A0, h.banner);
    a.call("puts");
    a.li(T0, CAUSES.len() as i64);
    a.la_str(A0, "exception");
    a.bgeu(S0, T0, &format!("{name}_named"));
    a.la(T1, "cause_names");
    a.slli(T2, S0, 3);
    a.add(T1, T1, T2);
    a.ld(A0, 0, T1);
    a.label(&format!("{name}_named"));
    a.call("puts");
    a.la_str(A0, " (cause ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, ") at ");
    a.call("puts");
    a.csrr(A0, h.epc);
    a.call("put_hex");
    a.la_str(A0, ", tval ");
    a.call("puts");
    a.csrr(A0, h.tval);
    a.call("put_hex");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    a.csrr(T0, h.epc);
    a.addi(T0, T0, 4);
    a.csrw(h.epc, T0);
    a.j(&format!("{name}_return"));
}

/// Trap handlers. The supervisor handler gets every delegated exception:
/// it reports it, steps past it and returns with `sret`. The machine
/// handler counts timer interrupts and re-arms `mtimecmp`, reports
/// anything else, masks an unexpected interrupt and returns with `mret`.
/// Supervisor code never sees the timer: machine interrupts preempt it
/// whatever `sstatus.SIE` says. Both run on the interrupted stack, which the
/// identity map makes valid in either mode.
fn traps(a: &mut Assembler) {
    a.align(4);
    a.label("trap_vector");
    push(a, &TRAP_SAVED);
    a.csrr(S0, SUPERVISOR.cause);
    report_exception(a, &SUPERVISOR);
    a.label("trap_vector_return");
    pop(a, &TRAP_SAVED);
    a.sret();

    a.align(4);
    a.label("machine_trap");
    push(a, &TRAP_SAVED);
    a.csrr(S0, MACHINE.cause);
    a.li(T0, TIMER_CAUSE);
    a.bne(S0, T0, "machine_not_timer");
    a.la(T0, "ticks");
    a.ld(T1, 0, T0);
    a.addi(T1, T1, 1);
    a.sd(T1, 0, T0);
    a.call("timer_arm");
    a.call("task_switch");
    a.j("machine_trap_return");
    a.label("machine_not_timer");
    a.li(T0, SOFTWARE_CAUSE);
    a.bne(S0, T0, "machine_not_software");
    a.li(T0, MSIP as i64);
    a.sw(ZERO, 0, T0);
    a.call("task_switch");
    a.j("machine_trap_return");
    a.label("machine_not_software");
    a.bltz(S0, "machine_interrupt");
    report_exception(a, &MACHINE);

    a.label("machine_interrupt");
    a.la(T0, "trap_count");
    a.ld(T1, 0, T0);
    a.addi(T1, T1, 1);
    a.sd(T1, 0, T0);
    a.la_str(A0, "machine trap: interrupt ");
    a.call("puts");
    a.slli(S1, S0, 1);
    a.srli(S1, S1, 1);
    a.mv(A0, S1);
    a.call("put_dec");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    a.li(T0, 1);
    a.sll(T0, T0, S1);
    a.csrc(MIE, T0);

    a.label("machine_trap_return");
    pop(a, &TRAP_SAVED);
    a.mret();

    // timer_arm: mtimecmp = mtime + TIMER_INTERVAL. Counting from now
    // rather than from the last deadline means a late tick never queues
    // up a burst of interrupts.
    a.label("timer_arm");
    a.li(T0, MTIME as i64);
    a.ld(T1, 0, T0);
    a.li(T2, TIMER_INTERVAL as i64);
    a.add(T1, T1, T2);
    a.li(T0, MTIMECMP as i64);
    a.sd(T1, 0, T0);
    a.ret();
}

/// Sv39 setup, run in machine mode before paging is on.
///
/// `map_page(a0 = va, a1 = leaf pte, a2 = level)` walks from the root,
/// taking zeroed tables from the `.bss` pool as it goes, and writes the
/// leaf at `level` (0 for 4 KiB, 1 for 2 MiB).
/// `map_range(a0 = va, a1 = pa, a2 = count, a3 = flags, a4 = level)` maps
/// `count` leaves in a row. `vm_init` builds the kernel's map and writes
/// `satp`.
fn vm(a: &mut Assembler) {
    a.label("map_page");
    a.la(T0, "page_tables");
    a.li(T1, 2);
    a.label("map_level");
    a.slli(T3, T1, 3);
    a.add(T3, T3, T1);
    a.addi(T3, T3, 12);
    a.srl(T2, A0, T3);
    a.andi(T2, T2, 511);
    a.slli(T2, T2, 3);
    a.add(T4, T0, T2);
    a.bne(T1, A2, "map_descend");
    a.sd(A1, 0, T4);
    a.ret();
    a.label("map_descend");
    a.ld(T5, 0, T4);
    a.andi(T6, T5, PTE_V);
    a.bnez(T6, "map_next");
    a.la(T6, "page_next");
    a.ld(T5, 0, T6);
    a.li(T2, PAGE_SIZE as i64);
    a.add(T2, T5, T2);
    a.sd(T2, 0, T6);
    a.srli(T5, T5, 12);
    a.slli(T5, T5, 10);
    a.ori(T5, T5, PTE_V);
    a.sd(T5, 0, T4);
    a.label("map_next");
    a.srli(T0, T5, 10);
    a.slli(T0, T0, 12);
    a.addi(T1, T1, -1);
    a.j("map_level");

    let saved = [RA, S0, S1, S2, S3, S4, S5];
    a.label("map_range");
    push(a, &saved);
    a.mv(S0, A0);
    a.mv(S1, A1);
    a.mv(S2, A2);
    a.mv(S3, A3);
    a.mv(S4, A4);
    a.slli(T0, S4, 3);
    a.add(T0, T0, S4);
    a.addi(T0, T0, 12);
    a.li(S5, 1);
    a.sll(S5, S5, T0);
    a.label("map_range_next");
    a.beqz(S2, "map_range_done");
    a.mv(A0, S0);
    a.srli(A1, S1, 12);
    a.slli(A1, A1, 10);
    a.or(A1, A1, S3);
    a.mv(A2, S4);
    a.call("map_page");
    a.add(S0, S0, S5);
    a.add(S1, S1, S5);
    a.addi(S2, S2, -1);
    a.j("map_range_next");
    a.label("map_range_done");
    pop(a, &saved);
    a.ret();

    let identity = |a: &mut Assembler, count: i64, flags: i64, level: i64| {
        a.mv(A1, A0);
        a.li(A2, count);
        a.li(A3, flags);
        a.li(A4, level);
        a.call("map_range");
    };
    a.label("vm_init");
    push(a, &[RA]);
    a.la(T0, "page_tables");
    a.li(T1, PAGE_SIZE as i64);
    a.add(T0, T0, T1);
    a.la(T1, "page_next");
    a.sd(T0, 0, T1);
    // Page 0 stays unmapped so a null pointer faults. Code and read-only
    // data run up to the page-aligned start of .bss; the rest of RAM is
    // read-write and never executable.
    a.li(A0, BASE as i64);
    a.la(A2, "bss_start");
    a.sub(A2, A2, A0);
    a.srli(A2, A2, 12);
    a.mv(A1, A0);
    a.li(A3, TEXT);
    a.li(A4, 0);
    a.call("map_range");
    a.la(A0, "bss_start");
    a.mv(A1, A0);
    a.li(A2, RAM_SIZE as i64);
    a.sub(A2, A2, A0);
    a.srli(A2, A2, 12);
    a.li(A3, DATA);
    a.li(A4, 0);
    a.call("map_range");
    a.li(A0, CLINT_BASE as i64);
    identity(a, 1, DATA, 1);
    a.li(A0, PLIC_BASE as i64);
    identity(a, (PLIC_SIZE / MEGAPAGE) as i64, DATA, 1);
    // The UART and the virtio disk share one 2 MiB page.
    a.li(A0, uart::BASE_ADDRESS as i64);
    identity(a, 1, DATA, 1);
    a.li(A0, ALIAS as i64);
    a.la(A1, "test_page");
    a.li(A2, 1);
    a.li(A3, READ_ONLY);
    a.li(A4, 0);
    a.call("map_range");
    a.la(T0, "page_tables");
    a.srli(T0, T0, 12);
    a.li(T1, SATP_SV39);
    a.slli(T1, T1, 60);
    a.or(T0, T0, T1);
    a.csrw(SATP, T0);
    a.sfence_vma();
    pop(a, &[RA]);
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

    a.label("cmd_uptime");
    push(a, &[RA, S0]);
    a.li(T0, MTIME as i64);
    a.ld(S0, 0, T0);
    a.la_str(A0, "uptime: ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, " ticks\n");
    a.call("puts");
    pop(a, &[RA, S0]);
    a.ret();

    a.label("cmd_ticks");
    push(a, &[RA]);
    a.la_str(A0, "timer ticks: ");
    a.call("puts");
    a.la(T0, "ticks");
    a.ld(A0, 0, T0);
    a.call("put_dec");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    pop(a, &[RA]);
    a.ret();

    // sleep N: N is decimal and defaults to 1. Spin until the machine
    // timer handler has counted N more ticks.
    a.label("cmd_sleep");
    push(a, &[RA, S0, S1]);
    a.call("parse_dec");
    a.mv(S0, A0);
    a.bnez(S0, "sleep_start");
    a.li(S0, 1);
    a.label("sleep_start");
    a.la(T0, "ticks");
    a.ld(S1, 0, T0);
    a.add(S1, S1, S0);
    a.label("sleep_wait");
    a.ld(T1, 0, T0);
    a.bltu(T1, S1, "sleep_wait");
    a.la_str(A0, "slept ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, " ticks\n");
    a.call("puts");
    pop(a, &[RA, S0, S1]);
    a.ret();

    a.label("cmd_info");
    push(a, &[RA, S0]);
    a.mv(S0, SP);
    a.la_str(A0, "mode: supervisor\ntrap vector: ");
    a.call("puts");
    a.csrr(A0, STVEC);
    a.call("put_hex");
    a.la_str(A0, "\nstack pointer: ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_hex");
    a.la_str(A0, "\ntraps taken: ");
    a.call("puts");
    a.la(T0, "trap_count");
    a.ld(A0, 0, T0);
    a.call("put_dec");
    a.la_str(A0, "\ntasks live: ");
    a.call("puts");
    a.call("live_tasks");
    a.call("put_dec");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    pop(a, &[RA, S0]);
    a.ret();

    a.label("cmd_trap");
    push(a, &[RA]);
    a.ebreak();
    a.la_str(A0, "back from trap\n");
    a.call("puts");
    pop(a, &[RA]);
    a.ret();

    a.label("cmd_fault");
    push(a, &[RA]);
    a.li(T0, UNMAPPED);
    a.ld(T1, 0, T0);
    a.la_str(A0, "back from fault\n");
    a.call("puts");
    pop(a, &[RA]);
    a.ret();

    // vm: show satp, then bump the counter in the test page through its
    // identity mapping and read it back through the read-only alias.
    a.label("cmd_vm");
    push(a, &[RA, S0, S1]);
    a.la_str(A0, "paging: ");
    a.call("puts");
    a.csrr(T0, SATP);
    a.srli(T0, T0, 60);
    a.li(T1, SATP_SV39);
    a.la_str(A0, "sv39");
    a.beq(T0, T1, "vm_mode");
    a.la_str(A0, "off");
    a.label("vm_mode");
    a.call("puts");
    a.la_str(A0, "\nsatp: ");
    a.call("puts");
    a.csrr(A0, SATP);
    a.call("put_hex");
    a.la_str(A0, "\nalias: ");
    a.call("puts");
    a.li(A0, ALIAS as i64);
    a.call("put_hex");
    a.la_str(A0, " -> ");
    a.call("puts");
    a.la(A0, "test_page");
    a.call("put_hex");
    a.la_str(A0, " read-only\nwrote ");
    a.call("puts");
    a.la(T0, "test_page");
    a.ld(S0, 0, T0);
    a.addi(S0, S0, 1);
    a.sd(S0, 0, T0);
    a.li(T0, ALIAS as i64);
    a.ld(S1, 0, T0);
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, " at ");
    a.call("puts");
    a.la(A0, "test_page");
    a.call("put_hex");
    a.la_str(A0, ", read ");
    a.call("puts");
    a.mv(A0, S1);
    a.call("put_dec");
    a.la_str(A0, " at ");
    a.call("puts");
    a.li(A0, ALIAS as i64);
    a.call("put_hex");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    pop(a, &[RA, S0, S1]);
    a.ret();

    a.label("cmd_protect");
    push(a, &[RA]);
    a.li(T0, ALIAS as i64);
    a.sd(ZERO, 0, T0);
    a.la_str(A0, "back from protect\n");
    a.call("puts");
    pop(a, &[RA]);
    a.ret();

    // disk: bring up the virtio block device and describe it.
    a.label("cmd_disk");
    push(a, &[RA, S0]);
    a.call("disk_open");
    a.mv(S0, A0);
    a.bnez(A0, "disk_none");
    a.la_str(A0, "disk: virtio block device\nfeatures: ");
    a.call("puts");
    a.la(T0, "disk_features");
    a.ld(A0, 0, T0);
    a.call("put_hex");
    a.la_str(A0, "\nsectors: ");
    a.call("puts");
    a.la(T0, "disk_sectors");
    a.ld(A0, 0, T0);
    a.call("put_dec");
    a.la_str(A0, "\n");
    a.j("disk_say");
    a.label("disk_none");
    a.la_str(A0, "disk: no virtio block device\n");
    a.li(T0, DiskError::Rejected as i64);
    a.bne(S0, T0, "disk_say");
    a.la_str(A0, "disk: the device rejected the features\n");
    a.label("disk_say");
    a.call("puts");
    pop(a, &[RA, S0]);
    a.ret();

    // dump_sector: print the sector buffer, sixteen bytes a line, each
    // line starting with its offset.
    a.label("dump_sector");
    push(a, &[RA, S0, S1]);
    a.li(S0, 0);
    a.label("dump_line");
    a.li(T0, SECTOR_SIZE as i64);
    a.bgeu(S0, T0, "dump_done");
    a.srli(A0, S0, 8);
    a.call("put_byte");
    a.mv(A0, S0);
    a.call("put_byte");
    a.la_str(A0, ":");
    a.call("puts");
    a.li(S1, 0);
    a.label("dump_byte");
    a.li(A0, i64::from(b' '));
    a.call("putc");
    a.la(T0, "disk_dma");
    a.add(T0, T0, S0);
    a.add(T0, T0, S1);
    a.lbu(A0, DMA_BUFFER, T0);
    a.call("put_byte");
    a.addi(S1, S1, 1);
    a.li(T0, 16);
    a.bltu(S1, T0, "dump_byte");
    // The same sixteen bytes as text, with a dot for anything unprintable.
    a.la_str(A0, " |");
    a.call("puts");
    a.li(S1, 0);
    a.label("dump_text");
    a.la(T0, "disk_dma");
    a.add(T0, T0, S0);
    a.add(T0, T0, S1);
    a.lbu(A0, DMA_BUFFER, T0);
    a.li(T1, i64::from(b' '));
    a.bltu(A0, T1, "dump_dot");
    a.li(T1, 127);
    a.bltu(A0, T1, "dump_char");
    a.label("dump_dot");
    a.li(A0, i64::from(b'.'));
    a.label("dump_char");
    a.call("putc");
    a.addi(S1, S1, 1);
    a.li(T0, 16);
    a.bltu(S1, T0, "dump_text");
    a.la_str(A0, "|\n");
    a.call("puts");
    a.addi(S0, S0, 16);
    a.j("dump_line");
    a.label("dump_done");
    pop(a, &[RA, S0, S1]);
    a.ret();

    // fetch_sector(a0 = argument text, a1 = usage message) -> a0 = 0 and
    // a1 = sector, or a0 != 0 after printing why not: no number, past the
    // end, or a failed transfer. The sector is in the DMA buffer on success.
    a.label("fetch_sector");
    push(a, &[RA, S0, S1, S2]);
    a.mv(S2, A1);
    a.mv(S1, A0);
    a.call("parse_dec");
    a.mv(S0, A0);
    a.beq(A1, S1, "fetch_usage");
    a.lbu(T0, 0, A1);
    a.beqz(T0, "fetch_number");
    a.li(T1, i64::from(b' '));
    a.bne(T0, T1, "fetch_usage");
    a.label("fetch_number");
    a.call("disk_open");
    a.bnez(A0, "fetch_failed");
    a.la(T0, "disk_sectors");
    a.ld(T1, 0, T0);
    a.bgeu(S0, T1, "fetch_range");
    a.mv(A0, S0);
    a.call("disk_read");
    a.bnez(A0, "fetch_failed");
    a.mv(A1, S0);
    a.j("fetch_end");
    a.label("fetch_failed");
    a.la_str(A0, "read failed\n");
    a.call("puts");
    a.j("fetch_bad");
    a.label("fetch_usage");
    a.mv(A0, S2);
    a.call("puts");
    a.j("fetch_bad");
    a.label("fetch_range");
    a.la_str(A0, "read: sector ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, " is past the end, the disk has ");
    a.call("puts");
    a.la(T0, "disk_sectors");
    a.ld(A0, 0, T0);
    a.call("put_dec");
    a.la_str(A0, " sectors\n");
    a.call("puts");
    a.label("fetch_bad");
    a.li(A0, 1);
    a.label("fetch_end");
    pop(a, &[RA, S0, S1, S2]);
    a.ret();

    // read N: read sector N and print it.
    a.label("cmd_read");
    push(a, &[RA, S0]);
    a.la_str(A1, "usage: read N\n");
    a.call("fetch_sector");
    a.bnez(A0, "read_end");
    a.mv(S0, A1);
    a.la_str(A0, "sector ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, ":\n");
    a.call("puts");
    a.call("dump_sector");
    a.label("read_end");
    pop(a, &[RA, S0]);
    a.ret();

    // cat N: print sector N as text up to its first zero byte.
    a.label("cmd_cat");
    push(a, &[RA, S0, S1]);
    a.la_str(A1, "usage: cat N\n");
    a.call("fetch_sector");
    a.bnez(A0, "cat_end");
    a.li(S0, 0);
    a.li(S1, i64::from(b'\n'));
    a.label("cat_next");
    a.li(T0, SECTOR_SIZE as i64);
    a.bgeu(S0, T0, "cat_done");
    a.la(T0, "disk_dma");
    a.add(T0, T0, S0);
    a.lbu(A0, DMA_BUFFER, T0);
    a.beqz(A0, "cat_done");
    a.li(T1, i64::from(b'\n'));
    a.beq(A0, T1, "cat_put");
    a.li(T1, i64::from(b' '));
    a.bltu(A0, T1, "cat_dot");
    a.li(T1, 127);
    a.bltu(A0, T1, "cat_put");
    a.label("cat_dot");
    a.li(A0, i64::from(b'.'));
    a.label("cat_put");
    a.mv(S1, A0);
    a.call("putc");
    a.addi(S0, S0, 1);
    a.j("cat_next");
    a.label("cat_done");
    a.li(T0, i64::from(b'\n'));
    a.beq(S1, T0, "cat_end");
    a.mv(A0, T0);
    a.call("putc");
    a.label("cat_end");
    pop(a, &[RA, S0, S1]);
    a.ret();

    // tasks: one line per live task.
    a.label("cmd_tasks");
    push(a, &[RA, S0]);
    a.la_str(A0, "tasks:\n");
    a.call("puts");
    a.li(S0, 0);
    a.label("tasks_next");
    a.li(T0, MAX_TASKS as i64);
    a.bgeu(S0, T0, "tasks_done");
    load_slot(a, T0, "task_live", S0);
    a.beqz(T0, "tasks_skip");
    a.la_str(A0, "  ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.li(A0, i64::from(b' '));
    a.call("putc");
    load_slot(a, T1, "task_kind", S0);
    a.la(T0, "kind_names");
    a.slli(T1, T1, 3);
    a.add(T0, T0, T1);
    a.ld(A0, 0, T0);
    a.call("puts");
    a.li(A0, i64::from(b' '));
    a.call("putc");
    a.la(T0, "current");
    a.ld(T0, 0, T0);
    a.la_str(A0, "ready");
    a.bne(S0, T0, "tasks_state");
    a.la_str(A0, "running");
    a.label("tasks_state");
    a.call("puts");
    a.la_str(A0, " runs ");
    a.call("puts");
    load_slot(a, A0, "task_runs", S0);
    a.call("put_dec");
    a.la_str(A0, " count ");
    a.call("puts");
    load_slot(a, A0, "task_count", S0);
    a.call("put_dec");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    a.label("tasks_skip");
    a.addi(S0, S0, 1);
    a.j("tasks_next");
    a.label("tasks_done");
    pop(a, &[RA, S0]);
    a.ret();

    // spawn [KIND]: create a task. No argument means spin.
    a.label("cmd_spawn");
    push(a, &[RA, S0, S1]);
    a.mv(S0, A0);
    a.li(S1, KIND_SPIN);
    a.lbu(T0, 0, S0);
    a.beqz(T0, "spawn_go");
    for (name, kind) in SPAWNABLE {
        a.mv(A0, S0);
        a.la_str(A1, name);
        a.call("match_word");
        a.li(S1, kind);
        a.bnez(A0, "spawn_go");
    }
    a.la_str(
        A0,
        &format!(
            "usage: spawn {}\n",
            SPAWNABLE.map(|(name, _)| name).join("|")
        ),
    );
    a.call("puts");
    a.j("spawn_done");
    a.label("spawn_go");
    a.mv(A0, S1);
    a.call("task_create");
    a.bltz(A0, "spawn_full");
    a.j("spawn_made");
    a.label("spawn_full");
    a.la_str(A0, "no free task slot\n");
    a.call("puts");
    a.j("spawn_done");
    a.label("spawn_made");
    a.mv(S0, A0);
    a.la_str(A0, "spawned ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.la_str(A0, " (");
    a.call("puts");
    load_slot(a, T1, "task_kind", S0);
    a.la(T0, "kind_names");
    a.slli(T1, T1, 3);
    a.add(T0, T0, T1);
    a.ld(A0, 0, T0);
    a.call("puts");
    a.la_str(A0, ")\n");
    a.call("puts");
    a.label("spawn_done");
    pop(a, &[RA, S0, S1]);
    a.ret();

    // trace: the task ids of the last switches, oldest first. The length is
    // read once, so switches that land while printing do not shift it.
    a.label("cmd_trace");
    push(a, &[RA, S0, S1]);
    a.la_str(A0, "trace:");
    a.call("puts");
    a.la(T0, "trace_len");
    a.ld(S1, 0, T0);
    a.li(T1, TRACE_SHOWN);
    a.mv(S0, ZERO);
    a.bltu(S1, T1, "trace_next");
    a.sub(S0, S1, T1);
    a.label("trace_next");
    a.bgeu(S0, S1, "trace_done");
    a.li(A0, i64::from(b' '));
    a.call("putc");
    a.andi(T0, S0, TRACE_SIZE as i64 - 1);
    a.la(T1, "trace");
    a.add(T1, T1, T0);
    a.lbu(A0, 0, T1);
    a.call("put_dec");
    a.addi(S0, S0, 1);
    a.j("trace_next");
    a.label("trace_done");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    pop(a, &[RA, S0, S1]);
    a.ret();

    // kill N: free a task slot other than the console's. The task stops
    // being scheduled and its stack is reused by the next spawn.
    a.label("cmd_kill");
    push(a, &[RA, S0]);
    a.call("parse_dec");
    a.mv(S0, A0);
    a.beqz(S0, "kill_bad");
    a.li(T0, MAX_TASKS as i64);
    a.bgeu(S0, T0, "kill_bad");
    load_slot(a, T1, "task_live", S0);
    a.beqz(T1, "kill_bad");
    store_slot(a, ZERO, "task_live", S0, T2);
    a.la_str(A0, "killed ");
    a.call("puts");
    a.mv(A0, S0);
    a.call("put_dec");
    a.li(A0, i64::from(b'\n'));
    a.call("putc");
    a.j("kill_done");
    a.label("kill_bad");
    a.la_str(A0, "no such task\n");
    a.call("puts");
    a.label("kill_done");
    pop(a, &[RA, S0]);
    a.ret();

    a.label("cmd_yield");
    push(a, &[RA]);
    a.call("yield_now");
    a.la_str(A0, "yielded\n");
    a.call("puts");
    pop(a, &[RA]);
    a.ret();

    a.label("cmd_halt");
    a.la_str(A0, "halted\n");
    a.call("puts");
    a.j("halt");
}

/// Read-only tables, then the zero-filled `.bss`.
fn data(a: &mut Assembler) {
    a.label("hex_digits");
    a.bytes(b"0123456789abcdef");
    a.align(8);
    a.label("cause_names");
    for index in 0..CAUSES.len() {
        a.address(&format!("cause_{index}"));
    }
    a.label("kind_names");
    for index in 0..KINDS.len() {
        a.address(&format!("kind_{index}"));
    }
    a.label("task_entries");
    for entry in ENTRIES {
        a.address(entry);
    }
    a.label("command_table");
    for (name, handler) in COMMANDS {
        a.address(&format!("name_{name}"));
        a.address(handler);
    }
    a.dword(0);
    a.dword(0);
    for (index, cause) in CAUSES.iter().enumerate() {
        a.label(&format!("cause_{index}"));
        a.asciz(cause);
    }
    for (index, kind) in KINDS.iter().enumerate() {
        a.label(&format!("kind_{index}"));
        a.asciz(kind);
    }
    for (name, _) in COMMANDS {
        a.label(&format!("name_{name}"));
        a.asciz(name);
    }

    a.bss("bss_start", 0, PAGE_SIZE);
    a.bss("page_tables", PAGE_TABLES * PAGE_SIZE, PAGE_SIZE);
    a.bss("page_next", 8, 8);
    a.bss("test_page", PAGE_SIZE, PAGE_SIZE);
    a.bss("trap_count", 8, 8);
    a.bss("ticks", 8, 8);
    a.bss("last_cr", 8, 8);
    a.bss("line", LINE_MAX as u64 + 1, 8);
    a.bss("disk_dma", PAGE_SIZE, PAGE_SIZE);
    a.bss("disk_ready", 8, 8);
    a.bss("disk_sectors", 8, 8);
    a.bss("disk_avail", 8, 8);
    a.bss("disk_features", 8, 8);
    a.bss("task_live", MAX_TASKS * 8, 8);
    a.bss("task_sp", MAX_TASKS * 8, 8);
    a.bss("task_kind", MAX_TASKS * 8, 8);
    a.bss("task_count", MAX_TASKS * 8, 8);
    a.bss("task_runs", MAX_TASKS * 8, 8);
    a.bss("current", 8, 8);
    a.bss("trace", TRACE_SIZE, 8);
    a.bss("trace_len", 8, 8);
    a.bss("task_stacks", (MAX_TASKS - 1) * STACK_SIZE, 16);
    a.bss("stack", STACK_SIZE, 16);
    a.bss("stack_top", 0, 16);
    a.bss("bss_end", 0, 8);
}

/// Assemble the kernel. Its entry point is [`BASE`].
pub fn program() -> Program {
    let mut a = Assembler::new(BASE);
    boot(&mut a);
    tasks(&mut a);
    disk_driver(&mut a);
    uart_driver(&mut a);
    parse_dec(&mut a);
    numbers(&mut a);
    vm(&mut a);
    traps(&mut a);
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

/// A CPU with the kernel image loaded, stopped at the entry point and
/// ready to step. [`Machine`] wraps one; [`crate::difftest`] takes them
/// directly.
pub fn boot_cpu() -> Cpu {
    boot_cpu_with_disk(demo_disk())
}

/// Like [`boot_cpu`], with `disk` on the virtio bus.
pub fn boot_cpu_with_disk(disk: VirtioBlk) -> Cpu {
    Cpu::from_elf(&image(), RAM_SIZE)
        .expect("the kernel image loads")
        .with_disk(disk)
}

/// Sectors on the demo disk.
pub const DEMO_SECTORS: usize = 8;

/// The text in sector 0 of the demo disk.
pub const DEMO_GREETING: &str =
    "Silicon demo disk\nThis sector was read by the kernel's virtio block driver.\n";

/// The disk every [`Machine`] starts with: sector 0 is a short text, sector 1
/// counts bytes 0 to 255 twice, and every later sector starts with its own
/// number as text.
pub fn demo_disk() -> VirtioBlk {
    let mut image = vec![0; DEMO_SECTORS * SECTOR_SIZE];
    image[..DEMO_GREETING.len()].copy_from_slice(DEMO_GREETING.as_bytes());
    for (index, byte) in image[SECTOR_SIZE..2 * SECTOR_SIZE].iter_mut().enumerate() {
        *byte = index as u8;
    }
    for sector in 2..DEMO_SECTORS {
        let text = format!("sector {sector}\n");
        let start = sector * SECTOR_SIZE;
        image[start..start + text.len()].copy_from_slice(text.as_bytes());
    }
    VirtioBlk::from_image(image)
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
    jit: Option<Jit>,
}

impl Default for Machine {
    fn default() -> Self {
        Self::boot()
    }
}

impl Machine {
    /// Load the kernel ELF image and stop at its entry point.
    pub fn boot() -> Self {
        Self::boot_with_disk(demo_disk())
    }

    /// Like [`Machine::boot`], with `disk` instead of the demo disk.
    ///
    /// ```
    /// use silicon::kernel::{Machine, Stop};
    /// use silicon::virtio_blk::VirtioBlk;
    ///
    /// let mut image = vec![0; 1024];
    /// image[..5].copy_from_slice(b"hello");
    /// let mut machine = Machine::boot_with_disk(VirtioBlk::from_image(image));
    /// assert_eq!(machine.run(1_000_000), Stop::WaitingForInput);
    /// machine.take_output();
    /// machine.send("cat 0\n");
    /// assert_eq!(machine.run(1_000_000), Stop::WaitingForInput);
    /// assert_eq!(machine.take_output(), "cat 0\nhello\n> ");
    /// ```
    pub fn boot_with_disk(disk: VirtioBlk) -> Self {
        Self::with_cpu(boot_cpu_with_disk(disk))
    }

    /// Like [`Machine::boot`], but with nothing on the virtio bus.
    pub fn boot_without_disk() -> Self {
        Self::with_cpu(Cpu::from_elf(&image(), RAM_SIZE).expect("the kernel image loads"))
    }

    fn with_cpu(cpu: Cpu) -> Self {
        Self {
            cpu,
            program: program(),
            input: VecDeque::new(),
            output: Vec::new(),
            jit: None,
        }
    }

    /// Like [`Machine::boot`], but [`Machine::run`] takes its steps on the JIT.
    /// The output, timer ticks and machine state are the same.
    ///
    /// ```
    /// use silicon::kernel::{Machine, Stop};
    ///
    /// let mut machine = Machine::boot_jit();
    /// assert_eq!(machine.run(1_000_000), Stop::WaitingForInput);
    /// assert!(machine.take_output().starts_with("Silicon tiny kernel"));
    /// assert!(machine.uses_jit());
    /// ```
    pub fn boot_jit() -> Self {
        Self::boot_jit_with_disk(demo_disk())
    }

    /// [`Machine::boot_jit`] with `disk` instead of the demo disk.
    pub fn boot_jit_with_disk(disk: VirtioBlk) -> Self {
        Self {
            jit: Some(Jit::new()),
            ..Self::boot_with_disk(disk)
        }
    }

    /// Whether [`Machine::run`] uses the JIT.
    pub fn uses_jit(&self) -> bool {
        self.jit.is_some()
    }

    /// How the JIT has run the kernel so far, or `None` on the interpreter.
    pub fn jit_stats(&self) -> Option<Stats> {
        self.jit.as_ref().map(Jit::stats)
    }

    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    /// The assembled kernel, for looking up its labels.
    pub fn program(&self) -> &Program {
        &self.program
    }

    /// Timer interrupts the kernel has counted since boot.
    pub fn ticks(&self) -> u64 {
        let address = self.program.label("ticks").unwrap();
        let bytes = self.cpu.memory.read(address, 8).unwrap();
        u64::from_le_bytes(bytes.try_into().unwrap())
    }

    /// The `index`th 64-bit word at the kernel label `name`.
    fn word(&self, name: &str, index: u64) -> u64 {
        let address = self.program.label(name).unwrap() + index * 8;
        let bytes = self.cpu.memory.read(address, 8).unwrap();
        u64::from_le_bytes(bytes.try_into().unwrap())
    }

    /// Requests the kernel's disk driver has queued since it set the device up.
    pub fn disk_requests(&self) -> u64 {
        self.word("disk_avail", 0)
    }

    /// Whether the kernel's disk driver has finished setting the device up.
    pub fn disk_ready(&self) -> bool {
        self.word("disk_ready", 0) != 0
    }

    /// The task slot the kernel is running right now.
    pub fn current_task(&self) -> u64 {
        self.word("current", 0)
    }

    /// Whether task slot `id` holds a task.
    pub fn task_live(&self, id: u64) -> bool {
        id < MAX_TASKS && self.word("task_live", id) != 0
    }

    /// How far task `id` has counted. Spinning tasks count on every pass of
    /// their loop.
    pub fn task_count(&self, id: u64) -> u64 {
        assert!(id < MAX_TASKS);
        self.word("task_count", id)
    }

    /// How many times the kernel has switched to task `id`, counting the
    /// console's start at boot.
    pub fn task_runs(&self, id: u64) -> u64 {
        assert!(id < MAX_TASKS);
        self.word("task_runs", id)
    }

    /// Task switches since boot.
    pub fn switches(&self) -> u64 {
        self.word("trace_len", 0)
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
        match self.jit.take() {
            Some(mut jit) => {
                let stop = self.run_jit(&mut jit, max_steps);
                self.jit = Some(jit);
                stop
            }
            None => self.run_interpreter(max_steps),
        }
    }

    /// [`Machine::run`] on the JIT. The JIT hands control back before every
    /// step the interpreter takes and between translated blocks, which is
    /// where the kernel can change what the host does: queue a key, stop at
    /// the idle poll or the halt loop. Translated code never reads the UART,
    /// so this sees the same inputs at the same steps as the interpreter loop.
    fn run_jit(&mut self, jit: &mut Jit, max_steps: u64) -> Stop {
        let idle = self.program.label("getc_wait").unwrap();
        let halt = self.program.label("halt").unwrap();
        let (input, output) = (&mut self.input, &mut self.output);
        let mut stop = Stop::StepLimit;
        jit.run_watched(&mut self.cpu, max_steps, &mut |cpu| {
            output.extend(cpu.uart.drain_output());
            if cpu.uart.input_len() == 0
                && let Some(byte) = input.pop_front()
            {
                cpu.uart.push_input(byte);
            }
            match cpu.pc() {
                pc if pc == halt => stop = Stop::Halted,
                pc if pc == idle && cpu.uart.input_len() == 0 => stop = Stop::WaitingForInput,
                _ => return false,
            }
            true
        });
        self.output.extend(self.cpu.uart.drain_output());
        stop
    }

    fn run_interpreter(&mut self, max_steps: u64) -> Stop {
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
        assert_eq!(program.label("trap_vector").unwrap() % 4, 0);
        assert_eq!(program.label("machine_trap").unwrap() % 4, 0);
        assert_eq!(program.label("bss_start").unwrap() % PAGE_SIZE, 0);
        assert_eq!(program.label("page_tables").unwrap() % PAGE_SIZE, 0);
    }

    #[test]
    fn device_windows_fit_the_megapages_the_kernel_maps() {
        use crate::{clint::CLINT_SIZE, virtio_blk};
        let page = |address: u64| address / MEGAPAGE;
        assert_eq!(page(CLINT_BASE), page(CLINT_BASE + CLINT_SIZE - 1));
        assert_eq!(PLIC_BASE % MEGAPAGE, 0);
        assert_eq!(PLIC_SIZE % MEGAPAGE, 0);
        let uart = page(uart::BASE_ADDRESS);
        assert_eq!(uart * MEGAPAGE, uart::BASE_ADDRESS);
        assert_eq!(
            page(virtio_blk::MMIO_BASE + virtio_blk::MMIO_SIZE - 1),
            uart
        );
        assert!((UNMAPPED as u64) < PLIC_BASE && page(UNMAPPED as u64) != page(CLINT_BASE));
    }

    #[test]
    fn the_task_table_and_stacks_sit_inside_bss() {
        let program = program();
        let label = |name: &str| program.label(name).unwrap();
        for table in ["task_live", "task_sp", "task_kind", "task_count"] {
            assert_eq!(label(table) % 8, 0, "{table}");
            assert!(label(table) >= label("bss_start") && label(table) < label("bss_end"));
        }
        let stacks = label("task_stacks");
        assert_eq!(stacks % 16, 0);
        assert_eq!(label("stack") - stacks, (MAX_TASKS - 1) * STACK_SIZE);
        assert!(program.end() <= RAM_SIZE as u64);
    }

    #[test]
    fn the_console_is_the_only_task_after_boot() {
        let mut machine = Machine::boot();
        machine.run(STEP_BUDGET);
        assert_eq!(machine.current_task(), 0);
        assert!(machine.task_live(0));
        assert!((1..=MAX_TASKS).all(|id| !machine.task_live(id)));
    }

    #[test]
    fn the_saved_context_holds_every_register_and_csr_it_names() {
        assert_eq!(CONTEXT_REGS.len() as i64 * 8, CONTEXT_MEPC);
        let slots = CONTEXT_REGS.len() + CONTEXT_CSRS.len();
        assert_eq!(CONTEXT, frame(&vec![RA; slots]));
        assert_eq!(CONTEXT % 16, 0);
        assert_eq!(TRAP_FRAME % 16, 0);
        assert_eq!(TRAP_SAVED[(TRAP_A0 / 8) as usize], A0);
        assert!((CONTEXT + TRAP_FRAME) as u64 <= STACK_SIZE);
    }

    #[test]
    fn a_switched_out_task_keeps_its_stack_pointer_inside_its_own_stack() {
        let mut machine = Machine::boot();
        machine.run(STEP_BUDGET);
        machine.send("spawn\nspawn yield\nspawn\nsleep 9\n");
        machine.run(STEP_BUDGET);
        let stacks = machine.program().label("task_stacks").unwrap();
        for id in 1..MAX_TASKS {
            let sp = machine.word("task_sp", id);
            let (low, high) = (stacks + (id - 1) * STACK_SIZE, stacks + id * STACK_SIZE);
            assert!(
                sp >= low && sp < high,
                "task {id}: {sp:#x} outside {low:#x}..{high:#x}"
            );
            assert_eq!(sp % 16, 0, "task {id}");
        }
    }

    #[test]
    fn the_disk_dma_page_is_page_aligned_inside_bss() {
        let program = program();
        let label = |name: &str| program.label(name).unwrap();
        assert_eq!(label("disk_dma") % PAGE_SIZE, 0);
        assert!(label("disk_dma") >= label("bss_start"));
        assert!(label("disk_dma") + PAGE_SIZE <= label("bss_end"));
        for word in ["disk_ready", "disk_sectors", "disk_avail"] {
            assert_eq!(label(word) % 8, 0, "{word}");
        }
        assert!(program.end() <= RAM_SIZE as u64);
    }

    #[test]
    fn the_queue_regions_fit_the_dma_page_with_the_alignment_virtio_needs() {
        assert!(DMA_DESC + 16 * DISK_QUEUE as i64 <= DMA_AVAIL);
        // Available ring: flags, idx, ring, used_event.
        assert!(DMA_AVAIL + 6 + 2 * DISK_QUEUE as i64 <= DMA_USED);
        // Used ring: flags, idx, ring of (id, len), avail_event.
        assert!(DMA_USED + 6 + 8 * DISK_QUEUE as i64 <= PAGE_SIZE as i64);
        assert_eq!((DMA_DESC % 16, DMA_AVAIL % 2, DMA_USED % 4), (0, 0, 0));
    }

    #[test]
    fn the_demo_disk_holds_the_greeting_a_byte_ramp_and_numbered_sectors() {
        let disk = demo_disk();
        assert_eq!(disk.capacity_sectors(), DEMO_SECTORS as u64);
        let mut sector = [0; SECTOR_SIZE];
        disk.read_sectors(0, &mut sector).unwrap();
        assert!(sector.starts_with(DEMO_GREETING.as_bytes()));
        assert!(sector[DEMO_GREETING.len()..].iter().all(|&b| b == 0));
        disk.read_sectors(1, &mut sector).unwrap();
        assert!(sector.iter().enumerate().all(|(i, &b)| b == i as u8));
        disk.read_sectors(5, &mut sector).unwrap();
        assert!(sector.starts_with(b"sector 5\n"));
    }

    #[test]
    fn every_machine_boots_with_the_demo_disk_on_the_bus() {
        let mut machine = Machine::boot();
        machine.run(STEP_BUDGET);
        let disk = machine.cpu().disk.as_ref().unwrap();
        assert_eq!(disk.image(), demo_disk().image());
        assert_eq!(disk.read_count(), 0);
        assert!(boot_cpu().disk.is_some());
    }

    #[test]
    fn the_run_budget_bounds_a_boot() {
        let mut machine = Machine::boot();
        assert_eq!(machine.run(10), Stop::StepLimit);
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    }

    #[test]
    fn boot_cpu_starts_at_the_entry_in_machine_mode() {
        let cpu = boot_cpu();
        assert_eq!(cpu.pc(), BASE);
        assert_eq!(cpu.privilege(), crate::cpu::Privilege::Machine);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn the_jit_boots_to_the_same_prompt_as_the_interpreter() {
        let mut reference = Machine::boot();
        let mut machine = Machine::boot_jit();
        assert!(machine.uses_jit() && !reference.uses_jit());
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
        assert_eq!(reference.run(STEP_BUDGET), Stop::WaitingForInput);
        assert_eq!(machine.take_output(), reference.take_output());
        assert_eq!(machine.cpu().pc(), reference.cpu().pc());
        assert_eq!(machine.cpu().clint.mtime(), reference.cpu().clint.mtime());
        assert_eq!(machine.ticks(), reference.ticks());
        assert!(machine.jit_stats().unwrap().native_steps > 0);
        assert!(reference.jit_stats().is_none());
    }

    #[test]
    fn boot_leaves_the_timer_armed_for_the_next_tick() {
        let mut machine = Machine::boot();
        machine.run(STEP_BUDGET);
        let clint = &machine.cpu().clint;
        assert!(clint.mtimecmp() > clint.mtime());
        assert!(clint.mtimecmp() - clint.mtime() <= TIMER_INTERVAL);
        assert!(machine.ticks() <= clint.mtime() / TIMER_INTERVAL);
    }
}
