//! Sv39 address translation: the three-level page table walk and the
//! permission checks that decide between a physical address and a page
//! fault.
//!
//! There is no TLB. Every fetch, load and store walks the tables in RAM,
//! so a changed PTE takes effect on the next access.
//!
//! The hart sets the accessed (A) and dirty (D) bits itself, as the
//! privileged spec allows (the Svadu behavior): any access sets A in the
//! leaf PTE and a store also sets D. Guests never see a fault for a clear
//! A or D bit.

use super::Privilege;
use super::privilege::SATP_SV39;
use crate::memory::Memory;

/// Kind of guest memory access. It picks the permission bit a leaf PTE
/// needs and the page fault cause when translation fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Fetch,
    Load,
    Store,
}

impl Access {
    /// Exception code of a page fault for this access: 12, 13 or 15.
    pub fn page_fault_cause(self) -> u64 {
        match self {
            Access::Fetch => 12,
            Access::Load => 13,
            Access::Store => 15,
        }
    }
}

/// Why a translation failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Fault {
    /// The mapping is missing or forbids the access: raise a page fault.
    Page,
    /// A page table entry lies outside RAM: raise an access fault.
    Access,
}

const PAGE_SHIFT: u32 = 12;
pub(super) const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
const LEVELS: u32 = 3;
const VPN_BITS: u32 = 9;
const V: u64 = 1 << 0;
const R: u64 = 1 << 1;
const W: u64 = 1 << 2;
const X: u64 = 1 << 3;
const U: u64 = 1 << 4;
const A: u64 = 1 << 6;
const D: u64 = 1 << 7;
/// PTE bits 63:54 (N, PBMT and reserved). Without Svnapot and Svpbmt
/// they must be zero.
const PTE_RESERVED: u64 = !0 << 54;
const PPN_MASK: u64 = (1 << 44) - 1;

/// What `satp` and `mstatus` say about one access.
#[derive(Clone, Copy, Debug)]
pub(super) struct Translation {
    pub(super) satp: u64,
    /// Effective privilege. Data accesses under `mstatus.MPRV` use `MPP`.
    pub(super) mode: Privilege,
    pub(super) sum: bool,
    pub(super) mxr: bool,
}

/// A leaf PTE that maps an address, and where it sits in RAM.
struct Leaf {
    physical: u64,
    pte_address: u64,
    pte: u64,
}

impl Translation {
    /// Physical address for `address`, or the fault the access raises.
    /// Sets A, and D for a store, in the leaf PTE when they are clear.
    pub(super) fn translate(
        self,
        memory: &mut Memory,
        address: u64,
        access: Access,
    ) -> Result<u64, Fault> {
        let Some(leaf) = self.walk(memory, address, access)? else {
            return Ok(address);
        };
        let used = if access == Access::Store { A | D } else { A };
        if leaf.pte & used != used {
            memory
                .write(leaf.pte_address, &(leaf.pte | used).to_le_bytes())
                .map_err(|_| Fault::Access)?;
        }
        Ok(leaf.physical)
    }

    /// Whether addresses pass through unchanged: machine mode, or `satp`
    /// with paging off.
    pub(super) fn is_bare(self) -> bool {
        self.mode == Privilege::Machine || self.satp >> 60 != SATP_SV39
    }

    /// Like [`Self::translate`] but never changes RAM, for looking at the
    /// instruction that trapped.
    pub(super) fn peek(self, memory: &Memory, address: u64, access: Access) -> Option<u64> {
        match self.walk(memory, address, access).ok()? {
            Some(leaf) => Some(leaf.physical),
            None => Some(address),
        }
    }

    /// Walk levels 2, 1 and 0. `None` means translation is off.
    fn walk(&self, memory: &Memory, address: u64, access: Access) -> Result<Option<Leaf>, Fault> {
        if self.is_bare() {
            return Ok(None);
        }
        // Bits 63:39 must all copy bit 38.
        if (((address << 25) as i64) >> 25) as u64 != address {
            return Err(Fault::Page);
        }
        let mut table = (self.satp & PPN_MASK) << PAGE_SHIFT;
        for level in (0..LEVELS).rev() {
            let shift = PAGE_SHIFT + VPN_BITS * level;
            let vpn = (address >> shift) & ((1 << VPN_BITS) - 1);
            let pte_address = table + vpn * 8;
            let bytes = memory.read(pte_address, 8).map_err(|_| Fault::Access)?;
            let pte = u64::from_le_bytes(bytes.try_into().unwrap());
            if pte & V == 0 || (pte & R == 0 && pte & W != 0) || pte & PTE_RESERVED != 0 {
                return Err(Fault::Page);
            }
            let base = ((pte >> 10) & PPN_MASK) << PAGE_SHIFT;
            if pte & (R | X) == 0 {
                table = base;
                continue;
            }
            let offset = (1 << shift) - 1;
            if !self.permits(pte, access) || base & offset != 0 {
                return Err(Fault::Page);
            }
            return Ok(Some(Leaf {
                physical: base | (address & offset),
                pte_address,
                pte,
            }));
        }
        // The level 0 entry pointed to yet another table.
        Err(Fault::Page)
    }

    fn permits(&self, pte: u64, access: Access) -> bool {
        let user_page = pte & U != 0;
        let mode_allows = match self.mode {
            Privilege::User => user_page,
            // SUM opens user pages to supervisor loads and stores, never
            // to supervisor instruction fetch.
            Privilege::Supervisor => !user_page || (self.sum && access != Access::Fetch),
            Privilege::Machine => true,
        };
        let kind_allows = match access {
            Access::Fetch => pte & X != 0,
            Access::Load => pte & R != 0 || (self.mxr && pte & X != 0),
            Access::Store => pte & W != 0,
        };
        mode_allows && kind_allows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: u64 = 0x1000;
    const SV39_ROOT: u64 = (SATP_SV39 << 60) | (ROOT >> PAGE_SHIFT);

    fn pte(physical: u64, flags: u64) -> u64 {
        ((physical >> PAGE_SHIFT) << 10) | flags
    }

    fn put(memory: &mut Memory, address: u64, value: u64) {
        memory.write(address, &value.to_le_bytes()).unwrap();
    }

    fn supervisor() -> Translation {
        Translation {
            satp: SV39_ROOT,
            mode: Privilege::Supervisor,
            sum: false,
            mxr: false,
        }
    }

    /// VPN[2] = 1, VPN[1] = 2, VPN[0] = 3, page offset 0x45.
    const VA: u64 = (1 << 30) | (2 << 21) | (3 << 12) | 0x45;

    /// Root -> 0x2000 -> 0x3000 -> leaf at physical 0x8000.
    fn three_levels(leaf_flags: u64) -> Memory {
        let mut memory = Memory::new(0x10000);
        put(&mut memory, ROOT + 8, pte(0x2000, V));
        put(&mut memory, 0x2000 + 2 * 8, pte(0x3000, V));
        put(&mut memory, 0x3000 + 3 * 8, pte(0x8000, leaf_flags));
        memory
    }

    #[test]
    fn machine_mode_and_bare_satp_use_physical_addresses() {
        let mut memory = Memory::new(16);
        let mut translation = supervisor();
        translation.mode = Privilege::Machine;
        assert_eq!(
            translation.translate(&mut memory, u64::MAX, Access::Load),
            Ok(u64::MAX)
        );
        translation.mode = Privilege::User;
        translation.satp = 0;
        assert_eq!(
            translation.translate(&mut memory, 1 << 50, Access::Fetch),
            Ok(1 << 50)
        );
    }

    #[test]
    fn three_level_walk_keeps_the_page_offset() {
        let mut memory = three_levels(V | R | W | X);
        for access in [Access::Fetch, Access::Load, Access::Store] {
            assert_eq!(supervisor().translate(&mut memory, VA, access), Ok(0x8045));
        }
        assert_eq!(supervisor().peek(&memory, VA, Access::Load), Some(0x8045));
    }

    #[test]
    fn loads_set_accessed_and_stores_also_set_dirty() {
        let leaf = 0x3000 + 3 * 8;
        let flags = |memory: &Memory| memory.read(leaf, 1).unwrap()[0] as u64 & (A | D);
        let mut memory = three_levels(V | R | W);
        supervisor().peek(&memory, VA, Access::Store).unwrap();
        assert_eq!(flags(&memory), 0);
        supervisor()
            .translate(&mut memory, VA, Access::Load)
            .unwrap();
        assert_eq!(flags(&memory), A);
        supervisor()
            .translate(&mut memory, VA, Access::Store)
            .unwrap();
        assert_eq!(flags(&memory), A | D);
        // A refused access leaves the entry alone.
        let mut memory = three_levels(V | R);
        assert_eq!(
            supervisor().translate(&mut memory, VA, Access::Store),
            Err(Fault::Page)
        );
        assert_eq!(flags(&memory), 0);
    }

    #[test]
    fn superpages_take_low_bits_from_the_virtual_address() {
        let mut memory = Memory::new(0x4000);
        put(&mut memory, ROOT + 8, pte(0x2000, V));
        put(&mut memory, 0x2000 + 2 * 8, pte(0x60_0000, V | R));
        put(&mut memory, ROOT + 2 * 8, pte(0x4000_0000, V | R));
        let walk =
            |memory: &mut Memory, address| supervisor().translate(memory, address, Access::Load);
        assert_eq!(walk(&mut memory, VA), Ok(0x60_0000 | (3 << 12) | 0x45));
        assert_eq!(walk(&mut memory, (2 << 30) | 0x1234_5678), Ok(0x5234_5678));
    }

    #[test]
    fn malformed_entries_are_page_faults() {
        for leaf in [
            0,                 // not valid
            V | W,             // writable but not readable
            V | R | (1 << 54), // reserved bit
            V | R | (1 << 63), // Svnapot is not supported
        ] {
            let mut memory = three_levels(leaf);
            assert_eq!(
                supervisor().translate(&mut memory, VA, Access::Load),
                Err(Fault::Page),
                "{leaf:#x}"
            );
        }
        // A pointer at level 0 has nowhere left to go.
        let mut memory = three_levels(V);
        assert_eq!(
            supervisor().translate(&mut memory, VA, Access::Load),
            Err(Fault::Page)
        );
    }

    #[test]
    fn misaligned_superpages_and_non_canonical_addresses_fault() {
        let mut memory = Memory::new(0x4000);
        put(&mut memory, ROOT + 8, pte(0x2000, V));
        put(&mut memory, 0x2000 + 2 * 8, pte(0x20_1000, V | R));
        assert_eq!(
            supervisor().translate(&mut memory, VA, Access::Load),
            Err(Fault::Page)
        );
        put(&mut memory, 0x2000 + 2 * 8, pte(0x20_0000, V | R));
        assert!(
            supervisor()
                .translate(&mut memory, VA, Access::Load)
                .is_ok()
        );
        assert_eq!(
            supervisor().translate(&mut memory, VA | (1 << 39), Access::Load),
            Err(Fault::Page)
        );
    }

    #[test]
    fn tables_outside_ram_are_access_faults() {
        let mut memory = Memory::new(0x2000);
        put(&mut memory, ROOT + 8, pte(0x10_0000, V));
        assert_eq!(
            supervisor().translate(&mut memory, VA, Access::Fetch),
            Err(Fault::Access)
        );
        assert_eq!(supervisor().peek(&memory, VA, Access::Fetch), None);
    }

    #[test]
    fn permissions_follow_mode_sum_and_mxr() {
        use Access::{Fetch, Load, Store};
        use Privilege::{Supervisor, User};
        let cases = [
            // (mode, sum, mxr, leaf flags, access, allowed)
            (Supervisor, false, false, R, Load, true),
            (Supervisor, false, false, R, Store, false),
            (Supervisor, false, false, R | W, Store, true),
            (Supervisor, false, false, R, Fetch, false),
            (Supervisor, false, false, X, Fetch, true),
            (Supervisor, false, false, X, Load, false),
            (Supervisor, false, true, X, Load, true),
            (Supervisor, false, true, X, Store, false),
            (User, false, false, R | W | X, Load, false),
            (User, false, false, U | R | W | X, Store, true),
            (Supervisor, false, false, U | R, Load, false),
            (Supervisor, true, false, U | R, Load, true),
            (Supervisor, true, false, U | R | W, Store, true),
            (Supervisor, true, false, U | X, Fetch, false),
            (Supervisor, false, false, U | X, Fetch, false),
        ];
        for (mode, sum, mxr, flags, access, allowed) in cases {
            let mut memory = three_levels(V | flags);
            let translation = Translation {
                satp: SV39_ROOT,
                mode,
                sum,
                mxr,
            };
            let expected = if allowed {
                Ok(0x8045)
            } else {
                Err(Fault::Page)
            };
            assert_eq!(
                translation.translate(&mut memory, VA, access),
                expected,
                "{mode:?} sum={sum} mxr={mxr} flags={flags:#x} {access:?}"
            );
        }
    }
}
