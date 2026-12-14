mod alu;
mod mmu;
mod privilege;

pub use mmu::Access;
use mmu::{Fault, PAGE_SIZE};
use privilege::Csrs;
pub use privilege::Privilege;

use crate::{
    clint::{CLINT_BASE, CLINT_SIZE, Clint},
    elf::{ElfError, load_elf},
    memory::{Memory, MemoryError},
    plic::{PLIC_BASE, PLIC_SIZE, Plic},
    uart::{self, Uart},
    virtio_blk::{self, VirtioBlk},
};

/// Synchronous stop conditions reported by the reference interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trap {
    Memory(MemoryError),
    MisalignedInstruction(u64),
    MisalignedData {
        address: u64,
        size: usize,
    },
    IllegalInstruction(u32),
    EnvironmentCall,
    Breakpoint,
    /// Sv39 refused the access at this virtual address.
    PageFault {
        access: Access,
        address: u64,
    },
}

impl From<MemoryError> for Trap {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

/// Outcome when the hart handles synchronous exceptions architecturally.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HartStep {
    Retired,
    TookException {
        from: Privilege,
        to: Privilege,
        cause: u64,
    },
    /// An enabled pending interrupt entered the machine handler instead
    /// of retiring an instruction. `cause` is the interrupt code (for
    /// example 7 for machine timer, 11 for machine external).
    TookInterrupt {
        from: Privilege,
        to: Privilege,
        cause: u64,
    },
}

/// A single RV64 hart with flat RAM plus CLINT, PLIC, UART and an optional
/// virtio block disk.
///
/// The CLINT sits at [`CLINT_BASE`], the PLIC at [`PLIC_BASE`] and the
/// UART at [`uart::BASE_ADDRESS`] in the guest physical map; loads and
/// stores there go to the devices instead of RAM. `mtime` ticks once per
/// retired instruction, and the UART interrupt drives PLIC source
/// [`uart::IRQ`]. A disk attached with [`Cpu::with_disk`] answers at
/// [`virtio_blk::MMIO_BASE`], runs its queue against guest RAM when the
/// guest notifies it, and drives PLIC source [`virtio_blk::IRQ`].
pub struct Cpu {
    registers: [u64; 32],
    pc: u64,
    mode: Privilege,
    csrs: Csrs,
    allow_misaligned_data: bool,
    pub memory: Memory,
    pub clint: Clint,
    pub plic: Plic,
    pub uart: Uart,
    pub disk: Option<VirtioBlk>,
    /// Set when an instruction may have changed which code a guest PC
    /// runs: `fence.i`, `sfence.vma` or a `satp` access.
    code_fence: bool,
}

/// Why [`Cpu::ram_access`] left an access to the interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RamMiss {
    Misaligned,
    /// A page fault, or an address outside RAM.
    Fault,
    Device,
}

impl Cpu {
    pub fn new(memory_size: usize, entry: u64) -> Self {
        Self {
            registers: [0; 32],
            pc: entry,
            mode: Privilege::Machine,
            csrs: Csrs::default(),
            allow_misaligned_data: false,
            memory: Memory::new(memory_size),
            clint: Clint::new(),
            plic: Plic::new(),
            uart: Uart::new(),
            disk: None,
            code_fence: false,
        }
    }

    /// Attach a virtio block disk to the bus.
    pub fn with_disk(mut self, disk: VirtioBlk) -> Self {
        self.disk = Some(disk);
        self
    }

    fn disk_window(&mut self, address: u64) -> Option<&mut VirtioBlk> {
        let window = virtio_blk::MMIO_BASE..virtio_blk::MMIO_BASE + virtio_blk::MMIO_SIZE;
        self.disk.as_mut().filter(|_| window.contains(&address))
    }

    /// Start a hart at the entry of a supported static RV64 executable.
    pub fn from_elf(bytes: &[u8], memory_size: usize) -> Result<Self, ElfError> {
        let (memory, pc) = load_elf(bytes, memory_size)?;
        let mut cpu = Self::new(0, pc);
        cpu.memory = memory;
        Ok(cpu)
    }

    /// Let ordinary loads and stores access unaligned bytes in flat RAM.
    ///
    /// The default traps instead. Instruction alignment is unchanged.
    pub fn with_misaligned_data(mut self) -> Self {
        self.allow_misaligned_data = true;
        self
    }

    /// Privilege the next instruction will execute with.
    pub fn privilege(&self) -> Privilege {
        self.mode
    }

    pub fn pc(&self) -> u64 {
        self.pc
    }

    /// Value of a control register the hart implements, read without the
    /// side effects or privilege checks of a CSR instruction.
    pub fn csr(&self, number: u32) -> Option<u64> {
        self.csrs.read(number)
    }

    pub fn reg(&self, index: usize) -> u64 {
        self.registers[index]
    }

    pub fn set_reg(&mut self, index: usize, value: u64) {
        if index != 0 {
            self.registers[index] = value;
        }
    }

    /// Execute one instruction, routing any synchronous exception into a guest handler.
    pub fn step_hart(&mut self) -> HartStep {
        self.refresh_pending();
        if let Some((to, entry, cause)) = self.csrs.take_interrupt(self.mode, self.pc) {
            let from = self.mode;
            self.mode = to;
            self.pc = entry;
            return HartStep::TookInterrupt { from, to, cause };
        }
        match self.step() {
            Ok(()) => {
                self.clint.tick(1);
                HartStep::Retired
            }
            Err(trap) => {
                let from = self.mode;
                let (cause, value) = self.exception_details(trap);
                let (to, entry) = self.csrs.take_exception(from, cause, self.pc, value);
                self.mode = to;
                self.pc = entry;
                HartStep::TookException { from, to, cause }
            }
        }
    }

    /// Physical address of the instruction at the PC, when the next hart
    /// step would fetch it rather than take an interrupt. `None` leaves
    /// that step to the interpreter, which raises any fetch trap.
    pub(crate) fn block_entry(&mut self) -> Option<u64> {
        self.refresh_pending();
        if self.csrs.interrupt_ready(self.mode) {
            return None;
        }
        check_pc(self.pc).ok()?;
        self.translate(self.pc, 4, Access::Fetch).ok()
    }

    /// The register file, for translated code to read and write.
    pub(crate) fn registers_ptr(&mut self) -> *mut u64 {
        self.registers.as_mut_ptr()
    }

    /// Account for `retired` steps run by translated code.
    pub(crate) fn finish_block(&mut self, pc: u64, retired: u64) {
        self.pc = pc;
        self.clint.tick(retired);
    }

    /// Whether a `fence.i`, `sfence.vma` or `satp` access ran since the
    /// last call.
    pub(crate) fn take_code_fence(&mut self) -> bool {
        std::mem::take(&mut self.code_fence)
    }

    /// Data accesses of up to 8 bytes that start below this address go
    /// straight to RAM untranslated. It is 0 while data goes through Sv39.
    pub(crate) fn direct_ram_limit(&self) -> u64 {
        let bare = [Access::Load, Access::Store]
            .iter()
            .all(|&access| self.csrs.translation(self.mode, access).is_bare());
        if !bare {
            return 0;
        }
        let mut end = self.memory.len() as u64;
        for base in [CLINT_BASE, PLIC_BASE, uart::BASE_ADDRESS] {
            end = end.min(base);
        }
        if self.disk.is_some() {
            end = end.min(virtio_blk::MMIO_BASE);
        }
        end.saturating_sub(7)
    }

    /// Whether instruction fetch is untranslated.
    pub(crate) fn fetch_is_bare(&self) -> bool {
        self.csrs.translation(self.mode, Access::Fetch).is_bare()
    }

    /// Physical address the PC would fetch from, without touching RAM.
    pub(crate) fn fetch_physical(&self, pc: u64) -> Option<u64> {
        self.csrs
            .translation(self.mode, Access::Fetch)
            .peek(&self.memory, pc, Access::Fetch)
    }

    fn is_device(&mut self, physical: u64) -> bool {
        (CLINT_BASE..CLINT_BASE + CLINT_SIZE).contains(&physical)
            || (PLIC_BASE..PLIC_BASE + PLIC_SIZE).contains(&physical)
            || Uart::contains(physical)
            || self.disk_window(physical).is_some()
    }

    /// An aligned load, or a store of `store`, that hits RAM, with the
    /// same translation and RAM effects as the interpreter. Returns the
    /// raw value read (or 0 for a store) and the physical address.
    /// Anything else is left untouched for the interpreter to redo.
    pub(crate) fn ram_access(
        &mut self,
        address: u64,
        size: usize,
        store: Option<u64>,
    ) -> Result<(u64, u64), RamMiss> {
        if address & (size as u64 - 1) != 0 {
            return Err(RamMiss::Misaligned);
        }
        let access = if store.is_some() {
            Access::Store
        } else {
            Access::Load
        };
        let physical = self
            .translate(address, size, access)
            .map_err(|_| RamMiss::Fault)?;
        if self.is_device(physical) {
            return Err(RamMiss::Device);
        }
        let value = match store {
            Some(value) => {
                self.memory
                    .write(physical, &value.to_le_bytes()[..size])
                    .map_err(|_| RamMiss::Fault)?;
                0
            }
            None => {
                let mut bytes = [0; 8];
                bytes[..size].copy_from_slice(
                    self.memory
                        .read(physical, size)
                        .map_err(|_| RamMiss::Fault)?,
                );
                u64::from_le_bytes(bytes)
            }
        };
        Ok((value, physical))
    }

    /// Mirror device interrupt lines into the PLIC, and CLINT and PLIC
    /// output lines into `mip`.
    fn refresh_pending(&mut self) {
        if self.uart.interrupt_pending() {
            self.plic.raise(uart::IRQ);
        } else {
            self.plic.lower(uart::IRQ);
        }
        if self
            .disk
            .as_ref()
            .is_some_and(|disk| disk.interrupt_status() != 0)
        {
            self.plic.raise(virtio_blk::IRQ);
        } else {
            self.plic.lower(virtio_blk::IRQ);
        }
        let mut bits = 0;
        if self.clint.software_pending() {
            bits |= privilege::MSIP;
        }
        if self.clint.timer_pending() {
            bits |= privilege::MTIP;
        }
        if self.plic.external_pending(0) {
            bits |= privilege::MEIP;
        }
        if self.plic.external_pending(1) {
            bits |= privilege::SEIP;
        }
        self.csrs.set_pending(bits);
    }

    fn device_read(&mut self, address: u64, size: usize) -> Option<Result<u64, Trap>> {
        let miss = || Trap::Memory(MemoryError { address, size });
        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE).contains(&address) {
            Some(self.clint.read(address - CLINT_BASE, size).ok_or_else(miss))
        } else if (PLIC_BASE..PLIC_BASE + PLIC_SIZE).contains(&address) {
            Some(self.plic.read(address - PLIC_BASE, size).ok_or_else(miss))
        } else if Uart::contains(address) {
            Some(match size {
                1 => self
                    .uart
                    .read_at(address)
                    .map(u64::from)
                    .map_err(|_| miss()),
                _ => Err(miss()),
            })
        } else {
            self.disk_window(address).map(|disk| match size {
                4 => Ok(u64::from(disk.read_mmio(address))),
                _ => Err(miss()),
            })
        }
    }

    fn device_write(&mut self, address: u64, size: usize, value: u64) -> Option<Result<(), Trap>> {
        let miss = || Err(Trap::Memory(MemoryError { address, size }));
        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE).contains(&address) {
            Some(if self.clint.write(address - CLINT_BASE, size, value) {
                Ok(())
            } else {
                miss()
            })
        } else if (PLIC_BASE..PLIC_BASE + PLIC_SIZE).contains(&address) {
            Some(if self.plic.write(address - PLIC_BASE, size, value) {
                Ok(())
            } else {
                miss()
            })
        } else if Uart::contains(address) {
            Some(match size {
                1 => self.uart.write_at(address, value as u8).or_else(|_| miss()),
                _ => miss(),
            })
        } else if self.disk_window(address).is_some() {
            if size != 4 {
                return Some(miss());
            }
            let disk = self.disk.as_mut().unwrap();
            disk.write_mmio(address, value as u32);
            if disk.notify_pending() {
                // A malformed chain sets the device FAILED status bit,
                // which the guest driver reads back.
                let _ = disk.process_queue(self.memory.bytes_mut());
            }
            Some(Ok(()))
        } else {
            None
        }
    }

    /// Physical address of a guest virtual address for one access.
    fn translate(&mut self, address: u64, size: usize, access: Access) -> Result<u64, Trap> {
        self.csrs
            .translation(self.mode, access)
            .translate(&mut self.memory, address, access)
            .map_err(|fault| match fault {
                Fault::Page => Trap::PageFault { access, address },
                Fault::Access => Trap::Memory(MemoryError { address, size }),
            })
    }

    /// Translate both pages of a misaligned access that crosses a page
    /// boundary. Returns the physical address of the second part and its
    /// offset into the access, or `None` when the access fits one page.
    fn second_page(
        &mut self,
        address: u64,
        size: usize,
        access: Access,
    ) -> Result<Option<(u64, usize)>, Trap> {
        let head = PAGE_SIZE - (address & (PAGE_SIZE - 1));
        if head >= size as u64 {
            return Ok(None);
        }
        let physical = self.translate(address.wrapping_add(head), size, access)?;
        Ok(Some((physical, head as usize)))
    }

    fn load(&mut self, address: u64, size: usize) -> Result<u64, Trap> {
        let physical = self.translate(address, size, Access::Load)?;
        let second = self.second_page(address, size, Access::Load)?;
        let miss = Trap::Memory(MemoryError { address, size });
        let mut bytes = [0; 8];
        match second {
            None => {
                if let Some(result) = self.device_read(physical, size) {
                    return result.map_err(|_| miss);
                }
                bytes[..size].copy_from_slice(self.memory.read(physical, size).map_err(|_| miss)?);
            }
            Some((tail, head)) => {
                bytes[..head].copy_from_slice(self.memory.read(physical, head).map_err(|_| miss)?);
                bytes[head..size]
                    .copy_from_slice(self.memory.read(tail, size - head).map_err(|_| miss)?);
            }
        }
        Ok(u64::from_le_bytes(bytes))
    }

    fn store(&mut self, address: u64, size: usize, value: u64) -> Result<(), Trap> {
        let physical = self.translate(address, size, Access::Store)?;
        let second = self.second_page(address, size, Access::Store)?;
        let miss = Trap::Memory(MemoryError { address, size });
        let bytes = &value.to_le_bytes()[..size];
        match second {
            None => match self.device_write(physical, size, value) {
                Some(result) => result.map_err(|_| miss),
                None => self.memory.write(physical, bytes).map_err(|_| miss),
            },
            Some((tail, head)) => {
                // Check both parts first so a failed store writes nothing.
                self.memory
                    .read(physical, head)
                    .and(self.memory.read(tail, size - head))
                    .map_err(|_| miss)?;
                self.memory.write(physical, &bytes[..head]).unwrap();
                self.memory.write(tail, &bytes[head..]).unwrap();
                Ok(())
            }
        }
    }

    fn exception_details(&self, trap: Trap) -> (u64, u64) {
        let opcode = || {
            let physical = self.csrs.translation(self.mode, Access::Fetch).peek(
                &self.memory,
                self.pc,
                Access::Fetch,
            )?;
            self.memory
                .read(physical, 4)
                .ok()
                .map(|bytes| bytes[0] & 0x7f)
        };
        match trap {
            Trap::MisalignedInstruction(address) => (0, address),
            Trap::Memory(error) => {
                let cause = match opcode() {
                    Some(0x23) => 7,
                    Some(_) => 5,
                    None => 1,
                };
                (cause, error.address)
            }
            Trap::IllegalInstruction(word) => (2, u64::from(word)),
            Trap::Breakpoint => (3, self.pc),
            Trap::MisalignedData { address, .. } => {
                (if opcode() == Some(0x23) { 6 } else { 4 }, address)
            }
            Trap::EnvironmentCall => (8 + self.mode as u64, 0),
            Trap::PageFault { access, address } => (access.page_fault_cause(), address),
        }
    }

    /// Execute one instruction. On a trap, the PC stays at that instruction.
    pub fn step(&mut self) -> Result<(), Trap> {
        let pc = self.pc;
        check_pc(pc)?;
        let fetch = self.translate(pc, 4, Access::Fetch)?;
        let instruction = self.memory.read(fetch, 4).map_err(|_| MemoryError {
            address: pc,
            size: 4,
        })?;
        let instruction = u32::from_le_bytes(instruction.try_into().unwrap());
        let rd = ((instruction >> 7) & 31) as usize;
        let f3 = (instruction >> 12) & 7;
        let x = self.reg(((instruction >> 15) & 31) as usize);
        let y = self.reg(((instruction >> 20) & 31) as usize);
        let imm_i = sx(instruction >> 20, 12);
        let mut next = pc.wrapping_add(4);
        let write = match instruction & 0x7f {
            0x13 | 0x1b => Some(
                alu::immediate(instruction, x, imm_i, instruction & 0x7f == 0x1b)
                    .ok_or(Trap::IllegalInstruction(instruction))?,
            ),
            0x33 | 0x3b => Some(
                alu::registers(instruction, x, y, instruction & 0x7f == 0x3b)
                    .ok_or(Trap::IllegalInstruction(instruction))?,
            ),
            0x03 => {
                let size = match f3 {
                    0 | 4 => 1,
                    1 | 5 => 2,
                    2 | 6 => 4,
                    3 => 8,
                    _ => return Err(Trap::IllegalInstruction(instruction)),
                };
                let address = x.wrapping_add(imm_i);
                if !self.allow_misaligned_data {
                    check_data(address, size)?;
                }
                let raw = self.load(address, size)?;
                let shift = (8 - size) * 8;
                Some(if f3 < 4 {
                    (((raw << shift) as i64) >> shift) as u64
                } else {
                    raw
                })
            }
            0x23 if f3 < 4 => {
                let size = 1_usize << f3;
                let offset = sx(((instruction >> 25) << 5) | ((instruction >> 7) & 31), 12);
                let address = x.wrapping_add(offset);
                if !self.allow_misaligned_data {
                    check_data(address, size)?;
                }
                self.store(address, size, y)?;
                None
            }
            0x37 => Some(sx(instruction & 0xffff_f000, 32)),
            0x17 => Some(pc.wrapping_add(sx(instruction & 0xffff_f000, 32))),
            0x6f => {
                let offset = ((instruction >> 31) << 20)
                    | (((instruction >> 12) & 0xff) << 12)
                    | (((instruction >> 20) & 1) << 11)
                    | (((instruction >> 21) & 0x3ff) << 1);
                let link = next;
                next = pc.wrapping_add(sx(offset, 21));
                Some(link)
            }
            0x67 if f3 == 0 => {
                let link = next;
                next = x.wrapping_add(imm_i) & !1;
                Some(link)
            }
            0x63 => {
                let taken = match f3 {
                    0 => x == y,
                    1 => x != y,
                    4 => (x as i64) < (y as i64),
                    5 => (x as i64) >= (y as i64),
                    6 => x < y,
                    7 => x >= y,
                    _ => return Err(Trap::IllegalInstruction(instruction)),
                };
                if taken {
                    let offset = ((instruction >> 31) << 12)
                        | (((instruction >> 7) & 1) << 11)
                        | (((instruction >> 25) & 63) << 5)
                        | (((instruction >> 8) & 15) << 1);
                    next = pc.wrapping_add(sx(offset, 13));
                }
                None
            }
            // Memory is synchronous, and each fetch reads RAM directly.
            0x0f if f3 <= 1 => {
                self.code_fence |= f3 == 1;
                None
            }
            0x73 if instruction == 0x0000_0073 => return Err(Trap::EnvironmentCall),
            0x73 if instruction == 0x0010_0073 => return Err(Trap::Breakpoint),
            0x73 if instruction == 0x3020_0073 => {
                let (mode, pc) = self
                    .csrs
                    .mret(self.mode)
                    .ok_or(Trap::IllegalInstruction(instruction))?;
                self.mode = mode;
                next = pc;
                None
            }
            0x73 if instruction == 0x1020_0073 => {
                let (mode, pc) = self
                    .csrs
                    .sret(self.mode)
                    .ok_or(Trap::IllegalInstruction(instruction))?;
                self.mode = mode;
                next = pc;
                None
            }
            // SFENCE.VMA with any rs1 and rs2. There is no TLB to flush,
            // since every access walks the page tables.
            0x73 if instruction & 0xfe00_7fff == 0x1200_0073 => {
                if !self.csrs.sfence_allowed(self.mode) {
                    return Err(Trap::IllegalInstruction(instruction));
                }
                self.code_fence = true;
                None
            }
            0x73 if matches!(f3, 1..=3 | 5..=7) => {
                let value = self
                    .csrs
                    .instruction(self.mode, instruction, x)
                    .ok_or(Trap::IllegalInstruction(instruction))?;
                self.code_fence |= instruction >> 20 == 0x180;
                Some(value)
            }
            _ => return Err(Trap::IllegalInstruction(instruction)),
        };
        check_pc(next)?;
        if let Some(value) = write {
            self.set_reg(rd, value);
        }
        self.pc = next;
        Ok(())
    }
}

fn check_data(address: u64, size: usize) -> Result<(), Trap> {
    if address & ((size as u64) - 1) != 0 {
        return Err(Trap::MisalignedData { address, size });
    }
    Ok(())
}

fn check_pc(pc: u64) -> Result<(), Trap> {
    if pc & 3 != 0 {
        return Err(Trap::MisalignedInstruction(pc));
    }
    Ok(())
}

fn sx(value: u32, bits: u32) -> u64 {
    (((value << (32 - bits)) as i32) >> (32 - bits)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Assembler, reg::*};

    fn emit(cpu: &mut Cpu, address: u64, instruction: u32) {
        cpu.memory
            .write(address, &instruction.to_le_bytes())
            .unwrap();
    }

    #[test]
    fn csr_reads_show_implemented_registers_only() {
        let mut cpu = Cpu::new(64, 0);
        emit(&mut cpu, 0, csr_word(0x340, 1, 5, 0));
        cpu.set_reg(5, 0x1234);
        cpu.step().unwrap();
        assert_eq!(cpu.csr(0x340), Some(0x1234));
        assert_eq!(cpu.csr(0x7ff), None);
    }

    fn csr_word(csr: u32, op: u32, source: u32, destination: u32) -> u32 {
        csr << 20 | source << 15 | op << 12 | destination << 7 | 0x73
    }

    #[test]
    fn user_ecall_without_delegation_returns_through_machine_handler() {
        let mut cpu = Cpu::new(256, 0);
        cpu.set_reg(1, 64);
        cpu.set_reg(2, 128);
        for (address, instruction) in [
            (0, csr_word(0x341, 1, 1, 0)),
            (4, csr_word(0x305, 1, 2, 0)),
            (8, 0x3020_0073),
            (64, 0x0000_0073),
            (68, 0x01b0_0513), // addi a0, zero, 27
            (128, csr_word(0x342, 2, 0, 5)),
            (132, csr_word(0x341, 2, 0, 6)),
            (136, 0x0043_0313),
            (140, csr_word(0x341, 1, 6, 0)),
            (144, 0x3020_0073),
        ] {
            emit(&mut cpu, address, instruction);
        }
        for _ in 0..3 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
        }
        assert_eq!(
            cpu.step_hart(),
            HartStep::TookException {
                from: Privilege::User,
                to: Privilege::Machine,
                cause: 8
            }
        );
        assert_eq!(cpu.pc(), 128);
        for _ in 0..6 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
        }
        assert_eq!(
            (cpu.privilege(), cpu.reg(5), cpu.reg(10)),
            (Privilege::User, 8, 27)
        );
    }

    #[test]
    fn fetch_load_and_store_faults_report_their_own_cause_and_address() {
        for (entry, instruction, expected) in [
            (128, None, 1),
            (0, Some(0x0000_b103), 5), // ld x2, 0(x1)
            (0, Some(0x0020_b023), 7), // sd x2, 0(x1)
        ] {
            let mut cpu = Cpu::new(64, entry);
            cpu.set_reg(1, 128);
            if let Some(word) = instruction {
                emit(&mut cpu, entry, word);
            }
            assert_eq!(
                cpu.step_hart(),
                HartStep::TookException {
                    from: Privilege::Machine,
                    to: Privilege::Machine,
                    cause: expected
                }
            );
            emit(&mut cpu, 0, csr_word(0x343, 2, 0, 3));
            cpu.step().unwrap();
            assert_eq!(cpu.reg(3), 128);
        }
    }

    #[test]
    fn user_ecall_runs_a_supervisor_handler_and_returns_to_user_code() {
        let mut cpu = Cpu::new(256, 0);
        cpu.set_reg(1, 64); // MRET entry
        cpu.set_reg(2, 128); // stvec
        cpu.set_reg(3, 1 << 8); // delegate U ECALL
        for (address, instruction) in [
            (0, csr_word(0x341, 1, 1, 0)),
            (4, csr_word(0x105, 1, 2, 0)),
            (8, csr_word(0x302, 1, 3, 0)),
            (12, 0x3020_0073), // mret
            (64, 0x0000_0073), // ecall
            (68, 0x02a0_0513), // addi a0, zero, 42
            (128, csr_word(0x142, 2, 0, 5)),
            (132, csr_word(0x141, 2, 0, 6)),
            (136, 0x0043_0313), // addi x6, x6, 4
            (140, csr_word(0x141, 1, 6, 0)),
            (144, 0x1020_0073), // sret
        ] {
            emit(&mut cpu, address, instruction);
        }
        for _ in 0..4 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
        }
        assert_eq!((cpu.privilege(), cpu.pc()), (Privilege::User, 64));
        assert_eq!(
            cpu.step_hart(),
            HartStep::TookException {
                from: Privilege::User,
                to: Privilege::Supervisor,
                cause: 8
            }
        );
        assert_eq!((cpu.privilege(), cpu.pc()), (Privilege::Supervisor, 128));
        for _ in 0..5 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
        }
        assert_eq!((cpu.privilege(), cpu.pc()), (Privilege::User, 68));
        assert_eq!(cpu.reg(5), 8);
        assert_eq!(cpu.step_hart(), HartStep::Retired);
        assert_eq!(cpu.reg(10), 42);
    }

    #[test]
    fn machine_calls_cannot_be_delegated_and_save_the_faulting_pc() {
        let mut cpu = Cpu::new(128, 0);
        cpu.set_reg(1, 65); // vectored mtvec, but synchronous exceptions go to BASE
        cpu.set_reg(2, u64::MAX);
        emit(&mut cpu, 0, csr_word(0x305, 1, 1, 0));
        emit(&mut cpu, 4, csr_word(0x302, 1, 2, 0));
        emit(&mut cpu, 8, 0x0000_0073);
        emit(&mut cpu, 64, csr_word(0x341, 2, 0, 3));
        assert_eq!(cpu.step_hart(), HartStep::Retired);
        assert_eq!(cpu.step_hart(), HartStep::Retired);
        assert_eq!(
            cpu.step_hart(),
            HartStep::TookException {
                from: Privilege::Machine,
                to: Privilege::Machine,
                cause: 11
            }
        );
        assert_eq!(cpu.pc(), 64);
        cpu.step().unwrap();
        assert_eq!(cpu.reg(3), 8);
    }

    #[test]
    fn mret_restores_user_mode_and_rejects_execution_in_user_mode() {
        let mut cpu = Cpu::new(64, 0);
        cpu.set_reg(1, 16);
        emit(&mut cpu, 0, csr_word(0x341, 1, 1, 0));
        emit(&mut cpu, 4, 0x3020_0073);
        emit(&mut cpu, 16, 0x3020_0073);
        cpu.step().unwrap();
        cpu.step().unwrap();
        assert_eq!((cpu.privilege(), cpu.pc()), (Privilege::User, 16));
        assert_eq!(cpu.step(), Err(Trap::IllegalInstruction(0x3020_0073)));
        assert_eq!((cpu.privilege(), cpu.pc()), (Privilege::User, 16));
    }

    #[test]
    fn raw_and_elf_harts_start_in_machine_mode() {
        assert_eq!(Cpu::new(0, 0).privilege(), Privilege::Machine);
        let blob = crate::elf::tests::elf(&[0x0000_0013]);
        assert_eq!(
            Cpu::from_elf(&blob, 64).unwrap().privilege(),
            Privilege::Machine
        );
    }

    #[test]
    fn branches_jumps_and_sign_extended_upper_immediates() {
        let mut cpu = Cpu::new(32, 0);
        for (index, instruction) in [
            0xffff_f0b7_u32, // lui x1, 0xfffff
            0x0000_0117,     // auipc x2, 0
            0x0021_0463,     // beq x2, x2, +8
            0xffff_ffff,     // skipped
            0x0080_01ef,     // jal x3, +8
            0xffff_ffff,     // skipped
            0x00c1_0267,     // jalr x4, 12(x2)
        ]
        .into_iter()
        .enumerate()
        {
            cpu.memory
                .write((index * 4) as u64, &instruction.to_le_bytes())
                .unwrap();
        }
        for _ in 0..5 {
            cpu.step().unwrap();
        }
        assert_eq!(cpu.reg(1), (-4096_i64) as u64);
        assert_eq!(cpu.reg(2), 4);
        assert_eq!(cpu.reg(3), 20);
        assert_eq!(cpu.reg(4), 28);
        assert_eq!(cpu.pc(), 16);
    }

    #[test]
    fn a_trapping_jump_does_not_write_the_link_register() {
        let mut cpu = Cpu::new(8, 0);
        cpu.memory.write(0, &0x0020_00ef_u32.to_le_bytes()).unwrap(); // jal x1, 2
        assert_eq!(cpu.step(), Err(Trap::MisalignedInstruction(2)));
        assert_eq!(cpu.pc(), 0);
        assert_eq!(cpu.reg(1), 0);
    }

    #[test]
    fn data_access_respects_width_signedness_and_alignment() {
        let mut cpu = Cpu::new(32, 0);
        cpu.set_reg(1, 24);
        cpu.set_reg(2, u64::MAX);
        let words = [0xfe20_9f23_u32, 0xffe0_9183, 0xffe0_d203, 0x0010_b283];
        for (n, word) in words.iter().enumerate() {
            cpu.memory
                .write((n * 4) as u64, &word.to_le_bytes())
                .unwrap();
        }
        for _ in 0..3 {
            cpu.step().unwrap();
        }
        assert_eq!(cpu.memory.read(22, 2).unwrap(), &[255, 255]);
        assert_eq!(cpu.reg(3), u64::MAX);
        assert_eq!(cpu.reg(4), 65_535);
        assert_eq!(
            cpu.step(),
            Err(Trap::MisalignedData {
                address: 25,
                size: 8
            })
        );
        assert_eq!(cpu.pc(), 12);
        assert_eq!(cpu.reg(5), 0);
    }

    #[test]
    fn an_unaligned_store_past_ram_traps_without_a_partial_write() {
        let mut cpu = Cpu::new(16, 0).with_misaligned_data();
        cpu.set_reg(1, 13);
        cpu.set_reg(2, u64::MAX);
        cpu.memory.write(0, &0x0020_b023_u32.to_le_bytes()).unwrap(); // sd x2, 0(x1)
        assert!(matches!(cpu.step(), Err(Trap::Memory(_))));
        assert_eq!(cpu.pc(), 0);
        assert_eq!(cpu.memory.read(13, 3).unwrap(), &[0; 3]);
    }

    /// Supervisor hart with Sv39 on: code at virtual 0 is physical 0 and
    /// virtual pages 0x5000 and 0x6000 are physical 0x8000 and 0xa000.
    fn split_pages() -> Cpu {
        let mut cpu = Cpu::new(0x10000, 0).with_misaligned_data();
        let pte = |physical: u64, flags: u64| ((physical >> 12) << 10) | flags;
        for (address, entry) in [
            (0x1000, pte(0x2000, 1)),
            (0x2000, pte(0x3000, 1)),
            (0x3000, pte(0, 0xcb)),              // V R X A D
            (0x3000 + 5 * 8, pte(0x8000, 0xc7)), // V R W A D
            (0x3000 + 6 * 8, pte(0xa000, 0xc7)),
        ] {
            cpu.memory.write(address, &u64::to_le_bytes(entry)).unwrap();
        }
        cpu.set_reg(5, (8 << 60) | 1);
        emit(&mut cpu, 0, csr_word(0x180, 1, 5, 0));
        cpu.step().unwrap();
        cpu.mode = Privilege::Supervisor;
        cpu.pc = 0;
        cpu
    }

    #[test]
    fn misaligned_accesses_split_across_pages() {
        let mut cpu = split_pages();
        cpu.set_reg(1, 0x5ffc);
        cpu.set_reg(2, 0x1122_3344_5566_7788);
        emit(&mut cpu, 0, 0x0020_b023); // sd x2, 0(x1)
        emit(&mut cpu, 4, 0x0000_b183); // ld x3, 0(x1)
        cpu.step().unwrap();
        assert_eq!(
            cpu.memory.read(0x8ffc, 4).unwrap(),
            &[0x88, 0x77, 0x66, 0x55]
        );
        assert_eq!(
            cpu.memory.read(0xa000, 4).unwrap(),
            &[0x44, 0x33, 0x22, 0x11]
        );
        cpu.step().unwrap();
        assert_eq!(cpu.reg(3), 0x1122_3344_5566_7788);

        let mut cpu = split_pages();
        cpu.memory.write(0x3000 + 6 * 8, &[0; 8]).unwrap();
        cpu.set_reg(1, 0x5ffc);
        cpu.set_reg(2, u64::MAX);
        emit(&mut cpu, 0, 0x0020_b023);
        assert_eq!(
            cpu.step(),
            Err(Trap::PageFault {
                access: Access::Store,
                address: 0x6000
            })
        );
        assert_eq!(cpu.memory.read(0x8ffc, 4).unwrap(), &[0; 4]);
    }

    #[test]
    fn sfence_vma_needs_supervisor_without_tvm() {
        let sfence = 0x1220_8073; // sfence.vma x1, x2
        let mut cpu = Cpu::new(64, 0);
        emit(&mut cpu, 0, sfence);
        for (mode, allowed) in [
            (Privilege::Machine, true),
            (Privilege::Supervisor, true),
            (Privilege::User, false),
        ] {
            cpu.mode = mode;
            cpu.pc = 0;
            let expected = if allowed {
                Ok(())
            } else {
                Err(Trap::IllegalInstruction(sfence))
            };
            assert_eq!(cpu.step(), expected, "{mode:?}");
        }
        cpu.mode = Privilege::Machine;
        cpu.pc = 4;
        cpu.set_reg(1, 1 << 20); // mstatus.TVM
        emit(&mut cpu, 4, csr_word(0x300, 1, 1, 0));
        emit(&mut cpu, 8, sfence);
        cpu.step().unwrap();
        cpu.step().unwrap();
        cpu.mode = Privilege::Supervisor;
        cpu.pc = 8;
        assert_eq!(cpu.step(), Err(Trap::IllegalInstruction(sfence)));
    }

    #[test]
    fn executes_a_hand_encoded_elf_through_fetch_decode_and_trap() {
        let bytes = crate::elf::tests::elf(&[
            0x0060_0093, // addi x1, x0, 6
            0x0070_0113, // addi x2, x0, 7
            0x0220_81b3, // mul x3, x1, x2
            0x0430_3023, // sd x3, 64(x0)
            0x0400_3203, // ld x4, 64(x0)
            0x0012_0013, // addi x0, x4, 1 (discard)
            0x0010_0073, // ebreak
        ]);
        let mut cpu = Cpu::from_elf(&bytes, 96).unwrap();
        for _ in 0..6 {
            cpu.step().unwrap();
        }
        assert_eq!(cpu.step(), Err(Trap::Breakpoint));
        assert_eq!(cpu.pc(), 56);
        assert_eq!(cpu.reg(0), 0);
        assert_eq!(cpu.reg(4), 42);
        assert_eq!(cpu.memory.read(64, 8).unwrap(), &42_u64.to_le_bytes());
    }

    #[test]
    fn branch_conditions_differ_for_signed_and_unsigned_and_use_backward_offsets() {
        let mut cpu = Cpu::new(16, 8);
        cpu.set_reg(1, u64::MAX);
        let branch = |f3: u32| 0xfe00_8ce3_u32 | f3 << 12; // x1, x0, -8.
        cpu.memory.write(8, &branch(6).to_le_bytes()).unwrap();
        cpu.step().unwrap(); // BLTU: -1 as unsigned is not below zero.
        assert_eq!(cpu.pc(), 12);
        cpu.pc = 8;
        cpu.memory.write(8, &branch(4).to_le_bytes()).unwrap();
        cpu.step().unwrap(); // BLT: -1 as signed is below zero.
        assert_eq!(cpu.pc(), 0);
    }

    #[test]
    fn reserved_encodings_and_ecall_leave_pc_and_registers_untouched() {
        let mut cpu = Cpu::new(8, 0);
        cpu.set_reg(1, 99);
        for (instruction, expected) in [
            (0x0200_909b_u32, Trap::IllegalInstruction(0x0200_909b)), // SLLIW with shamt 32.
            (0x0000_200f, Trap::IllegalInstruction(0x0000_200f)),     // FENCE.I not in base I.
            (0x0000_0073, Trap::EnvironmentCall),
        ] {
            cpu.memory.write(0, &instruction.to_le_bytes()).unwrap();
            assert_eq!(cpu.step(), Err(expected));
            assert_eq!(cpu.pc(), 0);
            assert_eq!(cpu.reg(1), 99);
        }
    }

    #[test]
    fn guest_bytes_reach_the_uart_and_its_interrupt_reaches_the_plic() {
        let mut a = Assembler::new(0);
        a.li(T0, uart::BASE_ADDRESS as i64);
        for byte in *b"OK" {
            a.li(T1, i64::from(byte));
            a.sb(T1, uart::REG_DATA as i64, T0);
        }
        a.lbu(A0, uart::REG_DATA as i64, T0);
        a.lbu(A1, uart::REG_LSR as i64, T0);
        a.li(T1, i64::from(uart::IER_RX_READY));
        a.sb(T1, uart::REG_IER as i64, T0);
        a.nop();
        a.lh(A2, 0, T0);
        let program = a.finish().unwrap();
        let mut cpu = Cpu::new(256, 0);
        cpu.memory.write(0, &program.bytes).unwrap();
        cpu.uart.push_input_bytes(b"xy");
        cpu.plic.write(4 * u64::from(uart::IRQ), 4, 1);
        cpu.plic.write(0x2000, 4, 1 << uart::IRQ);

        while cpu.pc() < program.bytes.len() as u64 - 8 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
            assert!(!cpu.plic.external_pending(0));
        }
        assert_eq!(cpu.uart.drain_output(), b"OK");
        assert_eq!(cpu.reg(10), u64::from(b'x'));
        assert_ne!(cpu.reg(11) & u64::from(uart::LSR_DATA_READY), 0);
        assert_eq!(cpu.step_hart(), HartStep::Retired);
        assert!(cpu.plic.external_pending(0));
        assert_eq!(cpu.plic.claim(0), uart::IRQ);
        assert!(matches!(cpu.step(), Err(Trap::Memory(_))));
    }

    #[test]
    fn a_guest_notify_runs_the_disk_queue_and_raises_its_plic_source() {
        use virtio_blk::{DESC_F_NEXT, DESC_F_WRITE, MMIO_BASE, REQ_OUT, SECTOR_SIZE, reg};
        let mut disk = VirtioBlk::new_sectors(4);
        for (offset, value) in [
            (reg::QUEUE_NUM, 8),
            (reg::QUEUE_DESC_LOW, 0x000),
            (reg::QUEUE_AVAIL_LOW, 0x400),
            (reg::QUEUE_USED_LOW, 0x800),
            (reg::QUEUE_READY, 1),
        ] {
            disk.write_mmio(MMIO_BASE + offset, value);
        }
        let mut cpu = Cpu::new(0x2000, 0x1800).with_disk(disk);
        let mut put = |at: u64, bytes: &[u8]| cpu.memory.write(at, bytes).unwrap();
        for (index, address, len, flags, next) in [
            (0_u64, 0xc00_u64, 16_u32, DESC_F_NEXT, 1_u16),
            (1, 0x1000, SECTOR_SIZE as u32, DESC_F_NEXT, 2),
            (2, 0x1400, 1, DESC_F_WRITE, 0),
        ] {
            let mut desc = address.to_le_bytes().to_vec();
            desc.extend(len.to_le_bytes());
            desc.extend(flags.to_le_bytes());
            desc.extend(next.to_le_bytes());
            put(index * 16, &desc);
        }
        put(0xc00, &REQ_OUT.to_le_bytes());
        put(0xc08, &1_u64.to_le_bytes());
        put(0x1000, &[0xa5; SECTOR_SIZE]);
        put(0x1400, &[0xff]);
        put(0x402, &1_u16.to_le_bytes());

        let mut a = Assembler::new(0x1800);
        a.li(T0, MMIO_BASE as i64);
        a.sw(ZERO, reg::QUEUE_NOTIFY as i64, T0);
        a.lw(A0, reg::INTERRUPT_STATUS as i64, T0);
        a.nop();
        a.sh(ZERO, reg::QUEUE_NOTIFY as i64, T0);
        cpu.memory
            .write(0x1800, &a.finish().unwrap().bytes)
            .unwrap();
        cpu.plic.write(4 * u64::from(virtio_blk::IRQ), 4, 1);
        cpu.plic.write(0x2000, 4, 1 << virtio_blk::IRQ);
        for _ in 0..4 {
            assert_eq!(cpu.step_hart(), HartStep::Retired);
        }
        let disk = cpu.disk.as_ref().unwrap();
        assert_eq!(disk.write_count(), 1);
        assert_eq!(
            &disk.image()[SECTOR_SIZE..2 * SECTOR_SIZE],
            &[0xa5; SECTOR_SIZE]
        );
        assert_eq!(cpu.memory.read(0x1400, 1).unwrap(), &[0]);
        assert_eq!(cpu.reg(10), 1);
        assert_eq!(cpu.plic.claim(0), virtio_blk::IRQ);
        assert!(matches!(cpu.step(), Err(Trap::Memory(_))));
    }
}
