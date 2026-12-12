//! Guest-level Sv39 tests: supervisor and user code running with paging on.

use silicon::cpu::{Cpu, HartStep, Privilege};

const RAM: usize = 8 << 20;
const ROOT: u64 = 0x1000;
/// Machine trap handler, at a physical address.
const HANDLER: u64 = 0x100;
const SV39: u64 = 8 << 60;

const V: u64 = 1 << 0;
const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;
const U: u64 = 1 << 4;
const A: u64 = 1 << 6;
const D: u64 = 1 << 7;

const SUM: u64 = 1 << 18;
const MXR: u64 = 1 << 19;
const TVM: u64 = 1 << 20;

const NOP: u32 = 0x0000_0013;
const SFENCE_VMA: u32 = 0x1200_0073;

fn csr(csr: u32, op: u32, source: u32, destination: u32) -> u32 {
    csr << 20 | source << 15 | op << 12 | destination << 7 | 0x73
}

fn ld(rd: u32, rs1: u32, offset: u32) -> u32 {
    offset << 20 | rs1 << 15 | 3 << 12 | rd << 7 | 0x03
}

fn sd(rs2: u32, rs1: u32, offset: u32) -> u32 {
    (offset >> 5) << 25 | rs2 << 20 | rs1 << 15 | 3 << 12 | (offset & 31) << 7 | 0x23
}

/// jalr x0, 0(rs1)
fn jr(rs1: u32) -> u32 {
    rs1 << 15 | 0x67
}

fn pte(physical: u64, flags: u64) -> u64 {
    ((physical >> 12) << 10) | flags
}

fn vpn(address: u64, level: u32) -> u64 {
    (address >> (12 + 9 * level)) & 0x1ff
}

/// A hart with page tables rooted at [`ROOT`] and a machine handler that
/// copies mepc, mcause and mtval into x29, x30 and x31.
struct Guest {
    cpu: Cpu,
    next_table: u64,
    medeleg: u64,
    stvec: u64,
}

impl Guest {
    fn new() -> Self {
        let mut guest = Self {
            cpu: Cpu::new(RAM, 0),
            next_table: ROOT + 0x1000,
            medeleg: 0,
            stvec: 0,
        };
        guest.emit(
            HANDLER,
            &[
                csr(0x341, 2, 0, 29),
                csr(0x342, 2, 0, 30),
                csr(0x343, 2, 0, 31),
            ],
        );
        guest
    }

    fn emit(&mut self, physical: u64, words: &[u32]) {
        for (index, word) in words.iter().enumerate() {
            self.cpu
                .memory
                .write(physical + 4 * index as u64, &word.to_le_bytes())
                .unwrap();
        }
    }

    fn put(&mut self, physical: u64, value: u64) {
        self.cpu
            .memory
            .write(physical, &value.to_le_bytes())
            .unwrap();
    }

    fn get(&self, physical: u64) -> u64 {
        u64::from_le_bytes(
            self.cpu
                .memory
                .read(physical, 8)
                .unwrap()
                .try_into()
                .unwrap(),
        )
    }

    /// Map a page with a leaf at `level` (0: 4 KiB, 1: 2 MiB, 2: 1 GiB).
    /// Returns the physical address of the leaf PTE.
    fn map(&mut self, virtual_address: u64, physical: u64, level: u32, flags: u64) -> u64 {
        let mut table = ROOT;
        for above in (level + 1..3).rev() {
            let slot = table + vpn(virtual_address, above) * 8;
            let entry = self.get(slot);
            table = if entry & V != 0 {
                (entry >> 10) << 12
            } else {
                let next = self.next_table;
                self.next_table += 0x1000;
                self.put(slot, pte(next, V));
                next
            };
        }
        let slot = table + vpn(virtual_address, level) * 8;
        self.put(slot, pte(physical, flags | V));
        slot
    }

    /// Turn Sv39 on and `mret` into `mode` at `entry` with extra
    /// `mstatus` bits. Uses x1 to x4, x26 and x27.
    fn enter(&mut self, mode: Privilege, status: u64, entry: u64) {
        let cpu = &mut self.cpu;
        cpu.set_reg(1, SV39 | (ROOT >> 12));
        cpu.set_reg(2, entry);
        cpu.set_reg(3, status | (mode as u64) << 11);
        cpu.set_reg(4, HANDLER);
        cpu.set_reg(26, self.medeleg);
        cpu.set_reg(27, self.stvec);
        self.emit(
            0,
            &[
                csr(0x180, 1, 1, 0),  // csrw satp, x1
                csr(0x341, 1, 2, 0),  // csrw mepc, x2
                csr(0x300, 1, 3, 0),  // csrw mstatus, x3
                csr(0x305, 1, 4, 0),  // csrw mtvec, x4
                csr(0x302, 1, 26, 0), // csrw medeleg, x26
                csr(0x105, 1, 27, 0), // csrw stvec, x27
                0x3020_0073,          // mret
            ],
        );
        for _ in 0..7 {
            assert_eq!(self.cpu.step_hart(), HartStep::Retired);
        }
        assert_eq!((self.cpu.privilege(), self.cpu.pc()), (mode, entry));
    }

    fn step(&mut self) -> HartStep {
        self.cpu.step_hart()
    }

    /// Expect a trap from `from` into machine mode with `cause`, run the
    /// handler and return (mepc, mtval).
    fn machine_fault(&mut self, from: Privilege, cause: u64) -> (u64, u64) {
        assert_eq!(
            self.step(),
            HartStep::TookException {
                from,
                to: Privilege::Machine,
                cause
            }
        );
        assert_eq!(self.cpu.pc(), HANDLER);
        for _ in 0..3 {
            assert_eq!(self.step(), HartStep::Retired);
        }
        assert_eq!(self.cpu.reg(30), cause);
        (self.cpu.reg(29), self.cpu.reg(31))
    }
}

/// Supervisor code lives at this virtual address, physical 0x10_0000.
const CODE: u64 = 0x40_0000;
const CODE_PHYSICAL: u64 = 0x10_0000;

/// A guest with [`CODE`] mapped for `mode` and holding `words`.
fn guest_running(mode: Privilege, words: &[u32]) -> Guest {
    let mut guest = Guest::new();
    let user = if mode == Privilege::User { U } else { 0 };
    guest.map(CODE, CODE_PHYSICAL, 0, R | X | user);
    guest.emit(CODE_PHYSICAL, words);
    guest
}

#[test]
fn four_kib_pages_translate_fetches_loads_and_stores() {
    let data = 0xffff_ffc0_1234_5000; // A canonical address in the upper half.
    let mut guest = Guest::new();
    let code_leaf = guest.map(CODE, CODE_PHYSICAL, 0, R | X);
    let data_leaf = guest.map(data, 0x10_1000, 0, R | W);
    guest.emit(CODE_PHYSICAL, &[ld(6, 5, 8), sd(7, 5, 16)]);
    guest.put(0x10_1008, 0xdead_beef);
    guest.cpu.set_reg(5, data);
    guest.cpu.set_reg(7, 0x1234);
    guest.enter(Privilege::Supervisor, 0, CODE);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!(guest.cpu.reg(6), 0xdead_beef);
    assert_eq!(guest.get(0x10_1010), 0x1234);
    assert_eq!(guest.cpu.pc(), CODE + 8);
    // The hart marks what it used: code read, data read and written.
    assert_eq!(guest.get(code_leaf) & (A | D), A);
    assert_eq!(guest.get(data_leaf) & (A | D), A | D);
}

#[test]
fn megapages_map_two_mebibytes() {
    let base = 0x8020_0000;
    let mut guest = Guest::new();
    guest.map(base, 0x20_0000, 1, R | W | X);
    guest.emit(0x20_0000, &[ld(6, 5, 0), sd(7, 5, 8)]);
    guest.put(0x21_2340, 77);
    guest.cpu.set_reg(5, base + 0x1_2340);
    guest.cpu.set_reg(7, 88);
    guest.enter(Privilege::Supervisor, 0, base);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!((guest.cpu.reg(6), guest.get(0x21_2348)), (77, 88));
}

#[test]
fn gigapages_map_one_gibibyte() {
    let base = 0x4000_0000;
    let mut guest = Guest::new();
    guest.map(base, 0, 2, R | W | X | U);
    guest.emit(0x30_0000, &[ld(6, 5, 0), sd(7, 5, 8)]);
    guest.put(0x70_0000, 55);
    guest.cpu.set_reg(5, base + 0x70_0000);
    guest.cpu.set_reg(7, 66);
    guest.enter(Privilege::User, 0, base + 0x30_0000);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!((guest.cpu.reg(6), guest.get(0x70_0008)), (55, 66));
}

#[test]
fn unmapped_pages_fault_with_the_virtual_address() {
    let missing = 0x50_0000;
    for (word, cause) in [(ld(6, 5, 0), 13), (sd(6, 5, 0), 15), (jr(5), 12)] {
        let mut guest = guest_running(Privilege::Supervisor, &[word]);
        guest.cpu.set_reg(5, missing);
        guest.enter(Privilege::Supervisor, 0, CODE);
        let epc = if cause == 12 {
            assert_eq!(guest.step(), HartStep::Retired); // The jump itself.
            missing
        } else {
            CODE
        };
        assert_eq!(
            guest.machine_fault(Privilege::Supervisor, cause),
            (epc, missing)
        );
    }
}

#[test]
fn entering_an_unmapped_page_is_an_instruction_page_fault() {
    let mut guest = Guest::new();
    guest.enter(Privilege::User, 0, CODE);
    assert_eq!(guest.machine_fault(Privilege::User, 12), (CODE, CODE));
}

#[test]
fn non_canonical_addresses_fault_even_when_the_low_bits_are_mapped() {
    let data = 0x50_0000;
    for bad in [data | (1 << 39), 0xff00_0000_0000_0000 | data] {
        for (word, cause) in [(ld(6, 5, 0), 13), (sd(6, 5, 0), 15), (jr(5), 12)] {
            let mut guest = guest_running(Privilege::Supervisor, &[word]);
            guest.map(data, 0x10_1000, 0, R | W | X);
            guest.cpu.set_reg(5, bad);
            guest.enter(Privilege::Supervisor, 0, CODE);
            if cause == 12 {
                assert_eq!(guest.step(), HartStep::Retired);
            }
            assert_eq!(guest.machine_fault(Privilege::Supervisor, cause).1, bad);
        }
    }
}

#[test]
fn malformed_leaves_fault() {
    let data = 0x8060_0000;
    for (physical, level, flags) in [
        (0x10_1000, 0, W),     // writable but not readable
        (0x20_1000, 1, R | W), // 2 MiB page not on a 2 MiB boundary
        (0x20_0000, 2, R | W), // 1 GiB page not on a 1 GiB boundary
    ] {
        let mut guest = guest_running(Privilege::Supervisor, &[ld(6, 5, 0)]);
        guest.map(data, physical, level, flags);
        guest.cpu.set_reg(5, data);
        guest.enter(Privilege::Supervisor, 0, CODE);
        assert_eq!(
            guest.machine_fault(Privilege::Supervisor, 13),
            (CODE, data),
            "{physical:#x} level {level}"
        );
    }
}

#[test]
fn permission_checks_follow_mode_sum_and_mxr() {
    use Privilege::{Supervisor, User};
    let target = 0x60_0000;
    let load = ld(6, 5, 0);
    let store = sd(7, 5, 0);
    let fetch = jr(5);
    // (mode, extra mstatus bits, target page flags, access, fault cause)
    let cases = [
        (Supervisor, 0, R, store, Some(15)),
        (Supervisor, 0, R | W, store, None),
        (Supervisor, 0, R, fetch, Some(12)),
        (Supervisor, 0, X, load, Some(13)),
        (Supervisor, MXR, X, load, None),
        (Supervisor, MXR, X, store, Some(15)),
        (User, 0, R | W | X, load, Some(13)),
        (User, 0, R | W | X, fetch, Some(12)),
        (User, 0, U | R, load, None),
        (User, SUM, U | R, store, Some(15)),
        (Supervisor, 0, U | R | W, load, Some(13)),
        (Supervisor, 0, U | R | W, store, Some(15)),
        (Supervisor, SUM, U | R | W, load, None),
        (Supervisor, SUM, U | R | W, store, None),
        (Supervisor, SUM, U | R | X, fetch, Some(12)),
        (Supervisor, 0, U | X, fetch, Some(12)),
    ];
    for (mode, status, flags, word, cause) in cases {
        let mut guest = guest_running(mode, &[word]);
        guest.map(target, 0x10_2000, 0, flags);
        guest.emit(0x10_2000, &[NOP]);
        guest.cpu.set_reg(5, target);
        guest.enter(mode, status, CODE);
        let context = format!("{mode:?} status={status:#x} flags={flags:#x} {word:#010x}");
        if word == fetch {
            assert_eq!(guest.step(), HartStep::Retired, "{context}");
        }
        match cause {
            None => {
                assert_eq!(guest.step(), HartStep::Retired, "{context}");
                assert_eq!(guest.cpu.privilege(), mode, "{context}");
            }
            Some(cause) => {
                let epc = if word == fetch { target } else { CODE };
                assert_eq!(guest.machine_fault(mode, cause), (epc, target), "{context}");
            }
        }
    }
}

#[test]
fn mprv_translates_machine_loads_and_stores_but_not_fetches() {
    let data = 0x60_0000;
    let missing = 0x70_0000;
    let mut guest = Guest::new();
    guest.map(data, 0x10_2000, 0, R | W);
    guest.put(0x10_2000, 41);
    guest.put(0x10_3000, 42);
    let cpu = &mut guest.cpu;
    cpu.set_reg(1, SV39 | (ROOT >> 12));
    cpu.set_reg(2, HANDLER);
    cpu.set_reg(3, (1 << 17) | (1 << 11)); // MPRV, MPP = S
    cpu.set_reg(4, (1 << 17) | (3 << 11)); // MPRV, MPP = M
    cpu.set_reg(5, data);
    cpu.set_reg(7, 0x10_3000);
    cpu.set_reg(9, missing);
    // Machine code runs from physical 0, which no PTE maps.
    guest.emit(
        0,
        &[
            csr(0x180, 1, 1, 0), // csrw satp, x1
            csr(0x305, 1, 2, 0), // csrw mtvec, x2
            csr(0x300, 1, 3, 0), // csrw mstatus, x3
            ld(6, 5, 0),         // as S: physical 0x10_2000
            csr(0x300, 1, 4, 0), // csrw mstatus, x4
            ld(8, 7, 0),         // as M: physical 0x10_3000
            csr(0x300, 1, 3, 0), // csrw mstatus, x3
            sd(6, 9, 0),         // as S: unmapped
        ],
    );
    for _ in 0..7 {
        assert_eq!(guest.step(), HartStep::Retired);
    }
    assert_eq!((guest.cpu.reg(6), guest.cpu.reg(8)), (41, 42));
    assert_eq!(
        guest.machine_fault(Privilege::Machine, 15),
        (7 * 4, missing)
    );
}

#[test]
fn sfence_vma_after_remapping_reads_the_new_page() {
    let data = 0x60_0000;
    let window = 0x70_0000;
    let mut guest = guest_running(
        Privilege::Supervisor,
        &[ld(6, 5, 0), sd(8, 9, 0), SFENCE_VMA | 5 << 15, ld(7, 5, 0)],
    );
    let leaf = guest.map(data, 0x10_2000, 0, R | W);
    // The supervisor edits its own page table through this window.
    guest.map(window, leaf & !0xfff, 0, R | W);
    guest.put(0x10_2000, 1);
    guest.put(0x10_3000, 2);
    let remapped = pte(0x10_3000, V | R | W);
    guest.cpu.set_reg(5, data);
    guest.cpu.set_reg(8, remapped);
    guest.cpu.set_reg(9, window | (leaf & 0xfff));
    guest.enter(Privilege::Supervisor, 0, CODE);
    for _ in 0..4 {
        assert_eq!(guest.step(), HartStep::Retired);
    }
    assert_eq!((guest.cpu.reg(6), guest.cpu.reg(7)), (1, 2));
    assert_eq!(guest.get(leaf), remapped | A);
}

#[test]
fn tvm_traps_supervisor_satp_access_and_sfence_vma() {
    let read_satp = csr(0x180, 2, 0, 6);
    for word in [read_satp, SFENCE_VMA] {
        let mut guest = guest_running(Privilege::Supervisor, &[word]);
        guest.enter(Privilege::Supervisor, 0, CODE);
        assert_eq!(guest.step(), HartStep::Retired);

        let mut guest = guest_running(Privilege::Supervisor, &[word]);
        guest.enter(Privilege::Supervisor, TVM, CODE);
        assert_eq!(
            guest.machine_fault(Privilege::Supervisor, 2),
            (CODE, u64::from(word))
        );
    }
    let mut guest = guest_running(Privilege::Supervisor, &[read_satp]);
    guest.enter(Privilege::Supervisor, 0, CODE);
    assert_eq!(guest.step(), HartStep::Retired);
    assert_eq!(guest.cpu.reg(6), SV39 | (ROOT >> 12));

    let mut guest = guest_running(Privilege::User, &[SFENCE_VMA]);
    guest.enter(Privilege::User, 0, CODE);
    assert_eq!(guest.machine_fault(Privilege::User, 2).0, CODE);
}

#[test]
fn delegated_page_faults_run_the_supervisor_handler() {
    use Privilege::{Supervisor, User};
    let handler = 0x45_0000;
    let missing = 0x50_0000;
    let page_faults = (1 << 12) | (1 << 13) | (1 << 15);
    for (mode, word, cause) in [
        (Supervisor, ld(6, 5, 0), 13),
        (User, sd(6, 5, 0), 15),
        (User, jr(5), 12),
    ] {
        let mut guest = guest_running(mode, &[word]);
        guest.map(handler, 0x10_3000, 0, R | X);
        guest.emit(
            0x10_3000,
            &[
                csr(0x141, 2, 0, 29), // csrr x29, sepc
                csr(0x142, 2, 0, 30), // csrr x30, scause
                csr(0x143, 2, 0, 31), // csrr x31, stval
            ],
        );
        guest.medeleg = page_faults;
        guest.stvec = handler;
        guest.cpu.set_reg(5, missing);
        guest.enter(mode, 0, CODE);
        let epc = if cause == 12 {
            assert_eq!(guest.step(), HartStep::Retired);
            missing
        } else {
            CODE
        };
        assert_eq!(
            guest.step(),
            HartStep::TookException {
                from: mode,
                to: Supervisor,
                cause
            }
        );
        assert_eq!(guest.cpu.pc(), handler);
        for _ in 0..3 {
            assert_eq!(guest.step(), HartStep::Retired);
        }
        let registers = (guest.cpu.reg(29), guest.cpu.reg(30), guest.cpu.reg(31));
        assert_eq!(registers, (epc, cause, missing), "{mode:?} {cause}");
    }

    // A page fault left out of medeleg still goes to machine mode.
    let mut guest = guest_running(Supervisor, &[sd(6, 5, 0)]);
    guest.medeleg = 1 << 13;
    guest.stvec = handler;
    guest.cpu.set_reg(5, missing);
    guest.enter(Supervisor, 0, CODE);
    assert_eq!(guest.machine_fault(Supervisor, 15), (CODE, missing));
}
