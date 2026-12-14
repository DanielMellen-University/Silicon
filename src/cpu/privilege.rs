//! RV64 hart privilege state.

use super::mmu::{Access, Translation};

/// Current architectural privilege of a hart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Privilege {
    User = 0,
    Supervisor = 1,
    #[default]
    Machine = 3,
}

const SIE: u64 = 1 << 1;
const MIE: u64 = 1 << 3;
const SPIE: u64 = 1 << 5;
const MPIE: u64 = 1 << 7;
const SPP: u64 = 1 << 8;
const MPP: u64 = 3 << 11;
const MPRV: u64 = 1 << 17;
const SUM: u64 = 1 << 18;
const MXR: u64 = 1 << 19;
const TVM: u64 = 1 << 20;
const TSR: u64 = 1 << 22;
const S_FIELDS: u64 = SIE | SPIE | SPP | SUM | MXR;
const M_FIELDS: u64 = S_FIELDS | MIE | MPIE | MPP | MPRV | TVM | TSR;
const UXL64: u64 = 2 << 32;
const SXL64: u64 = 2 << 34;
/// `satp.MODE` values this hart accepts: Bare and Sv39.
const SATP_BARE: u64 = 0;
pub(super) const SATP_SV39: u64 = 8;
/// Synchronous causes below machine ECALL, plus instruction, load and
/// store page faults (12, 13 and 15).
const DELEGATED_EXCEPTIONS: u64 = 0x03ff | (1 << 12) | (1 << 13) | (1 << 15);
/// Interrupt cause bits shared by `mie` and `mip`.
pub(super) const SSIP: u64 = 1 << 1;
pub(super) const MSIP: u64 = 1 << 3;
pub(super) const STIP: u64 = 1 << 5;
pub(super) const MTIP: u64 = 1 << 7;
pub(super) const SEIP: u64 = 1 << 9;
pub(super) const MEIP: u64 = 1 << 11;
const INTERRUPT_BITS: u64 = SSIP | MSIP | STIP | MTIP | SEIP | MEIP;
/// Standard interrupt priority order, highest first.
const INTERRUPT_ORDER: [u64; 6] = [MEIP, MSIP, MTIP, SEIP, SSIP, STIP];

#[derive(Default)]
pub(super) struct Csrs {
    status: u64,
    mie: u64,
    mip: u64,
    medeleg: u64,
    mtvec: u64,
    mscratch: u64,
    mepc: u64,
    mcause: u64,
    mtval: u64,
    stvec: u64,
    sscratch: u64,
    sepc: u64,
    scause: u64,
    stval: u64,
    satp: u64,
}

fn previous_machine_mode(status: u64) -> Privilege {
    match (status & MPP) >> 11 {
        1 => Privilege::Supervisor,
        3 => Privilege::Machine,
        _ => Privilege::User,
    }
}

fn vec_base_mode(value: u64) -> u64 {
    if value & 3 > 1 { value & !3 } else { value }
}

impl Csrs {
    /// How an access by a hart running in `mode` translates. Machine-mode
    /// loads and stores with `MPRV` set translate as if in `MPP`.
    pub(super) fn translation(&self, mode: Privilege, access: Access) -> Translation {
        let mode =
            if mode == Privilege::Machine && access != Access::Fetch && self.status & MPRV != 0 {
                previous_machine_mode(self.status)
            } else {
                mode
            };
        Translation {
            satp: self.satp,
            mode,
            sum: self.status & SUM != 0,
            mxr: self.status & MXR != 0,
        }
    }

    /// `sfence.vma` is illegal in U-mode, and in S-mode while
    /// `mstatus.TVM` is set.
    pub(super) fn sfence_allowed(&self, mode: Privilege) -> bool {
        match mode {
            Privilege::Machine => true,
            Privilege::Supervisor => self.status & TVM == 0,
            Privilege::User => false,
        }
    }

    pub(super) fn mret(&mut self, mode: Privilege) -> Option<(Privilege, u64)> {
        if mode != Privilege::Machine {
            return None;
        }
        let to = previous_machine_mode(self.status);
        let previous = self.status & MPIE != 0;
        self.status = (self.status & !(MIE | MPP)) | MPIE;
        if previous {
            self.status |= MIE;
        }
        if to != Privilege::Machine {
            self.status &= !MPRV;
        }
        Some((to, self.mepc))
    }

    pub(super) fn sret(&mut self, mode: Privilege) -> Option<(Privilege, u64)> {
        if mode == Privilege::User || (mode == Privilege::Supervisor && self.status & TSR != 0) {
            return None;
        }
        let to = if self.status & SPP == 0 {
            Privilege::User
        } else {
            Privilege::Supervisor
        };
        let previous = self.status & SPIE != 0;
        self.status = (self.status & !(SIE | SPP | MPRV)) | SPIE;
        if previous {
            self.status |= SIE;
        }
        Some((to, self.sepc))
    }

    pub(super) fn take_exception(
        &mut self,
        from: Privilege,
        cause: u64,
        epc: u64,
        value: u64,
    ) -> (Privilege, u64) {
        self.enter(from, cause, epc, value, true)
    }

    fn enter(
        &mut self,
        from: Privilege,
        cause: u64,
        epc: u64,
        value: u64,
        allow_delegate: bool,
    ) -> (Privilege, u64) {
        let target =
            if allow_delegate && from != Privilege::Machine && (self.medeleg >> cause) & 1 != 0 {
                self.sepc = epc & !3;
                self.scause = cause;
                self.stval = value;
                let interrupt_stack = if self.status & SIE != 0 { SPIE } else { 0 };
                let previous_mode = if from == Privilege::Supervisor {
                    SPP
                } else {
                    0
                };
                self.status = (self.status & !(SIE | SPIE | SPP)) | interrupt_stack | previous_mode;
                (Privilege::Supervisor, self.stvec)
            } else {
                self.mepc = epc & !3;
                self.mcause = cause;
                self.mtval = value;
                let interrupt_stack = if self.status & MIE != 0 { MPIE } else { 0 };
                self.status =
                    (self.status & !(MIE | MPIE | MPP)) | interrupt_stack | ((from as u64) << 11);
                (Privilege::Machine, self.mtvec)
            };
        // Synchronous exceptions use BASE even when MODE says vectored.
        (target.0, target.1 & !3)
    }

    /// Refresh device-driven pending bits, keeping software-set SSIP.
    pub(super) fn set_pending(&mut self, device_bits: u64) {
        self.mip = (self.mip & SSIP) | (device_bits & INTERRUPT_BITS & !SSIP);
    }

    /// Highest-priority interrupt the hart would take now, as its `mip` bit.
    fn ready_interrupt(&self, from: Privilege) -> Option<u64> {
        if from == Privilege::Machine && self.status & MIE == 0 {
            return None;
        }
        let ready = self.mip & self.mie;
        INTERRUPT_ORDER.iter().copied().find(|b| ready & b != 0)
    }

    /// Whether [`Csrs::take_interrupt`] would take an interrupt now.
    pub(super) fn interrupt_ready(&self, from: Privilege) -> bool {
        self.ready_interrupt(from).is_some()
    }

    /// Take the highest-priority enabled pending interrupt, if the hart
    /// may take it now. Machine interrupts are taken when running below
    /// machine mode, or in machine mode with `mstatus.MIE` set. There is
    /// no `mideleg` yet, so every interrupt enters the machine handler;
    /// vectored `mtvec` jumps to `BASE + 4 * cause`.
    pub(super) fn take_interrupt(
        &mut self,
        from: Privilege,
        epc: u64,
    ) -> Option<(Privilege, u64, u64)> {
        let bit = self.ready_interrupt(from)?;
        let cause = bit.trailing_zeros() as u64;
        // Interrupts are never delegated (no mideleg yet).
        let (to, entry) = self.enter(from, cause, epc, 0, false);
        self.mcause = cause | (1 << 63);
        let entry = if self.mtvec & 3 == 1 {
            entry.wrapping_add(4 * cause)
        } else {
            entry
        };
        Some((to, entry, cause))
    }

    pub(super) fn read(&self, number: u32) -> Option<u64> {
        Some(match number {
            0x100 => (self.status & S_FIELDS) | UXL64,
            0x105 => self.stvec,
            0x140 => self.sscratch,
            0x141 => self.sepc,
            0x142 => self.scause,
            0x143 => self.stval,
            0x180 => self.satp,
            0x300 => self.status | UXL64 | SXL64,
            0x304 => self.mie,
            0x344 => self.mip,
            0x302 => self.medeleg,
            0x305 => self.mtvec,
            0x340 => self.mscratch,
            0x341 => self.mepc,
            0x342 => self.mcause,
            0x343 => self.mtval,
            _ => return None,
        })
    }

    fn write(&mut self, number: u32, value: u64) -> Option<()> {
        match number {
            0x100 => self.status = (self.status & !S_FIELDS) | (value & S_FIELDS),
            0x105 => self.stvec = vec_base_mode(value),
            0x140 => self.sscratch = value,
            0x141 => self.sepc = value & !3,
            0x142 => self.scause = value,
            0x143 => self.stval = value,
            // An unsupported MODE makes the whole write a no-op. ASID is
            // the full 16 bits and PPN the full 44 bits.
            0x180 => {
                if matches!(value >> 60, SATP_BARE | SATP_SV39) {
                    self.satp = value;
                }
            }
            0x300 => {
                self.status = value & M_FIELDS;
                if self.status & MPP == 2 << 11 {
                    self.status &= !MPP;
                }
            }
            0x304 => self.mie = value & INTERRUPT_BITS,
            // Device-driven mip bits are refreshed by the CPU each step;
            // software writes only stick for supervisor software pending.
            0x344 => self.mip = (self.mip & !SSIP) | (value & SSIP),
            0x302 => self.medeleg = value & DELEGATED_EXCEPTIONS,
            0x305 => self.mtvec = vec_base_mode(value),
            0x340 => self.mscratch = value,
            0x341 => self.mepc = value & !3,
            0x342 => self.mcause = value,
            0x343 => self.mtval = value,
            _ => return None,
        }
        Some(())
    }

    pub(super) fn instruction(&mut self, mode: Privilege, word: u32, register: u64) -> Option<u64> {
        let number = word >> 20;
        let minimum = (number >> 8) & 3;
        if (mode as u32) < minimum {
            return None;
        }
        if number == 0x180 && mode == Privilege::Supervisor && self.status & TVM != 0 {
            return None;
        }
        let funct = (word >> 12) & 7;
        let source = (word >> 15) & 31;
        let operand = if funct & 4 == 0 {
            register
        } else {
            u64::from(source)
        };
        let old = self.read(number)?;
        let update = match funct & 3 {
            1 => Some(operand),
            2 if source != 0 => Some(old | operand),
            3 if source != 0 => Some(old & !operand),
            2 | 3 => None,
            _ => return None,
        };
        if let Some(value) = update {
            if number >> 10 == 3 {
                return None;
            }
            self.write(number, value)?;
        }
        Some(old)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn word(csr: u32, operation: u32, source: u32, destination: u32) -> u32 {
        csr << 20 | source << 15 | operation << 12 | destination << 7 | 0x73
    }

    #[test]
    fn returns_restore_the_interrupt_stack_and_clear_effective_privilege() {
        let mut csrs = Csrs::default();
        csrs.write(0x300, TSR | SPIE | MPRV).unwrap();
        csrs.write(0x141, 0x40).unwrap();
        assert_eq!(csrs.sret(Privilege::Supervisor), None);
        assert_eq!(csrs.sret(Privilege::Machine), Some((Privilege::User, 0x40)));
        assert_eq!(csrs.status & (SIE | SPIE | SPP | MPRV), SIE | SPIE);
        csrs.write(0x300, (1 << 11) | MPIE | MPRV).unwrap();
        csrs.write(0x341, 0x80).unwrap();
        assert_eq!(
            csrs.mret(Privilege::Machine),
            Some((Privilege::Supervisor, 0x80))
        );
        assert_eq!(csrs.status & (MIE | MPIE | MPP | MPRV), MIE | MPIE);
    }

    #[test]
    fn supervisor_status_alias_updates_only_supervisor_fields() {
        let mut csrs = Csrs::default();
        csrs.write(0x300, MIE).unwrap();
        let write = word(0x100, 1, 1, 2);
        assert_eq!(csrs.instruction(Privilege::User, write, SIE), None);
        assert_eq!(
            csrs.instruction(Privilege::Supervisor, write, SIE),
            Some(UXL64)
        );
        assert_eq!(csrs.read(0x300), Some(UXL64 | SXL64 | MIE | SIE));
        csrs.write(0x141, 0xff).unwrap();
        assert_eq!(csrs.read(0x141), Some(0xfc));
    }

    #[test]
    fn sum_and_mxr_show_in_both_status_views_but_tvm_is_machine_only() {
        let mut csrs = Csrs::default();
        csrs.write(0x100, SUM | MXR | TVM).unwrap();
        assert_eq!(csrs.read(0x100), Some(SUM | MXR | UXL64));
        csrs.write(0x300, TVM | MXR).unwrap();
        assert_eq!(csrs.read(0x300), Some(TVM | MXR | UXL64 | SXL64));
        assert_eq!(csrs.read(0x100), Some(MXR | UXL64));
    }

    #[test]
    fn medeleg_accepts_page_faults_but_not_machine_calls() {
        let mut csrs = Csrs::default();
        csrs.write(0x302, u64::MAX).unwrap();
        assert_eq!(csrs.read(0x302), Some(0xb3ff));
        csrs.write(0x105, 0x200).unwrap();
        assert_eq!(
            csrs.take_exception(Privilege::User, 13, 0x40, 0x1234),
            (Privilege::Supervisor, 0x200)
        );
        assert_eq!((csrs.scause, csrs.stval, csrs.sepc), (13, 0x1234, 0x40));
    }

    #[test]
    fn mprv_translates_machine_data_accesses_as_mpp() {
        let mut csrs = Csrs::default();
        csrs.write(0x300, MPRV | (1 << 11) | SUM).unwrap();
        let data = csrs.translation(Privilege::Machine, Access::Store);
        assert_eq!(
            (data.mode, data.sum, data.mxr),
            (Privilege::Supervisor, true, false)
        );
        let fetch = csrs.translation(Privilege::Machine, Access::Fetch);
        assert_eq!(fetch.mode, Privilege::Machine);
        let user = csrs.translation(Privilege::User, Access::Load);
        assert_eq!(user.mode, Privilege::User);
        csrs.write(0x300, MPRV | MPP).unwrap();
        assert_eq!(
            csrs.translation(Privilege::Machine, Access::Load).mode,
            Privilege::Machine
        );
    }

    #[test]
    fn satp_keeps_only_supported_modes_and_obeys_tvm() {
        let mut csrs = Csrs::default();
        let sv39 = (SATP_SV39 << 60) | (0xabcd << 44) | 0x8_0001;
        assert_eq!(
            csrs.instruction(Privilege::Supervisor, word(0x180, 1, 1, 2), sv39),
            Some(0)
        );
        assert_eq!(csrs.read(0x180), Some(sv39));
        csrs.write(0x180, 9 << 60).unwrap(); // Sv48 is not supported.
        assert_eq!(csrs.read(0x180), Some(sv39));
        assert_eq!(
            csrs.instruction(Privilege::User, word(0x180, 2, 0, 2), 0),
            None
        );
        csrs.write(0x300, TVM).unwrap();
        assert_eq!(
            csrs.instruction(Privilege::Supervisor, word(0x180, 2, 0, 2), 0),
            None
        );
        assert_eq!(
            csrs.instruction(Privilege::Machine, word(0x180, 1, 1, 2), 0),
            Some(sv39)
        );
        assert_eq!(csrs.read(0x180), Some(0));
    }

    #[test]
    fn machine_only_csr_reads_and_updates_have_precise_permissions() {
        let mut csrs = Csrs::default();
        assert_eq!(
            csrs.instruction(Privilege::Machine, word(0x340, 1, 1, 2), 11),
            Some(0)
        );
        assert_eq!(
            csrs.instruction(Privilege::Machine, word(0x340, 6, 4, 2), 0),
            Some(11)
        );
        assert_eq!(
            csrs.instruction(Privilege::Supervisor, word(0x340, 1, 1, 2), 99),
            None
        );
        assert_eq!(
            csrs.instruction(Privilege::Machine, word(0x340, 2, 0, 2), 0),
            Some(15)
        );
    }
}
