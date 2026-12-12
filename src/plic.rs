//! Platform-Level Interrupt Controller (PLIC): external interrupts.
//!
//! Register layout follows the SiFive PLIC as used by QEMU `virt`:
//! per-source priorities at `0x0000`, pending bits at `0x1000`, per-context
//! enable bits at `0x2000 + 0x80 * context`, and per-context threshold and
//! claim/complete at `0x20_0000 + 0x1000 * context`. Context 0 is the hart's
//! machine external interrupt, context 1 its supervisor external interrupt.
//! Source 0 does not exist; sources are `1..=SOURCES`.
//!
//! A source signals the hart when it is pending, enabled for the context,
//! and its priority is above the context threshold. Reading claim returns
//! the highest-priority such source (lowest id on a tie), clears its
//! pending bit and marks it claimed; writing the id back completes it and
//! re-pends it if the device line is still asserted.

/// Physical base address of the PLIC in the device map.
pub const PLIC_BASE: u64 = 0x0c00_0000;
/// Size of the PLIC MMIO window.
pub const PLIC_SIZE: u64 = 0x40_0000;
/// Number of interrupt sources, excluding the nonexistent source 0.
pub const SOURCES: u32 = 31;
/// Number of contexts: 0 = machine external, 1 = supervisor external.
pub const CONTEXTS: usize = 2;

const PENDING: u64 = 0x1000;
const ENABLE: u64 = 0x2000;
const CONTEXT_REGS: u64 = 0x20_0000;

/// PLIC state.
#[derive(Debug)]
pub struct Plic {
    priority: [u32; (SOURCES + 1) as usize],
    /// Device line level per source, as driven by [`Plic::raise`]/[`Plic::lower`].
    asserted: u32,
    pending: u32,
    claimed: u32,
    enable: [u32; CONTEXTS],
    threshold: [u32; CONTEXTS],
}

impl Default for Plic {
    fn default() -> Self {
        Self::new()
    }
}

impl Plic {
    pub fn new() -> Self {
        Self {
            priority: [0; (SOURCES + 1) as usize],
            asserted: 0,
            pending: 0,
            claimed: 0,
            enable: [0; CONTEXTS],
            threshold: [0; CONTEXTS],
        }
    }

    fn valid(source: u32) -> bool {
        (1..=SOURCES).contains(&source)
    }

    /// Drive a device interrupt line high. Pends the source unless it is
    /// currently claimed, in which case it re-pends on completion.
    pub fn raise(&mut self, source: u32) {
        if Self::valid(source) {
            self.asserted |= 1 << source;
            if self.claimed & (1 << source) == 0 {
                self.pending |= 1 << source;
            }
        }
    }

    /// Drive a device interrupt line low and drop any unclaimed pending bit.
    pub fn lower(&mut self, source: u32) {
        if Self::valid(source) {
            self.asserted &= !(1 << source);
            if self.claimed & (1 << source) == 0 {
                self.pending &= !(1 << source);
            }
        }
    }

    /// Highest-priority source that would signal `context`, if any.
    fn best(&self, context: usize) -> Option<u32> {
        let ready = self.pending & self.enable[context];
        (1..=SOURCES)
            .filter(|&s| {
                ready & (1 << s) != 0 && self.priority[s as usize] > self.threshold[context]
            })
            .max_by_key(|&s| (self.priority[s as usize], u32::MAX - s))
    }

    /// Whether the PLIC is signalling external interrupt to `context`.
    pub fn external_pending(&self, context: usize) -> bool {
        context < CONTEXTS && self.best(context).is_some()
    }

    /// Claim the best source for `context`: returns its id (0 for none),
    /// clears pending and holds off re-pending until completion.
    pub fn claim(&mut self, context: usize) -> u32 {
        match self.best(context) {
            Some(source) => {
                self.pending &= !(1 << source);
                self.claimed |= 1 << source;
                source
            }
            None => 0,
        }
    }

    /// Complete a claimed source; re-pends it if its line is still high.
    pub fn complete(&mut self, source: u32) {
        if Self::valid(source) && self.claimed & (1 << source) != 0 {
            self.claimed &= !(1 << source);
            if self.asserted & (1 << source) != 0 {
                self.pending |= 1 << source;
            }
        }
    }

    /// MMIO read at `offset` inside the PLIC window. Only 32-bit accesses
    /// are decoded, matching the hardware register width.
    pub fn read(&mut self, offset: u64, size: usize) -> Option<u64> {
        if size != 4 {
            return None;
        }
        let value = if offset < 4 * u64::from(SOURCES + 1) && offset.is_multiple_of(4) {
            self.priority[(offset / 4) as usize]
        } else if offset == PENDING {
            self.pending
        } else if (ENABLE..ENABLE + 0x80 * CONTEXTS as u64).contains(&offset) {
            let context = ((offset - ENABLE) / 0x80) as usize;
            if (offset - ENABLE).is_multiple_of(0x80) {
                self.enable[context]
            } else {
                0
            }
        } else if offset >= CONTEXT_REGS {
            let context = ((offset - CONTEXT_REGS) / 0x1000) as usize;
            if context >= CONTEXTS {
                return None;
            }
            match (offset - CONTEXT_REGS) % 0x1000 {
                0 => self.threshold[context],
                4 => self.claim(context),
                _ => return None,
            }
        } else {
            return None;
        };
        Some(u64::from(value))
    }

    /// MMIO write at `offset` inside the PLIC window, 32-bit only.
    pub fn write(&mut self, offset: u64, size: usize, value: u64) -> bool {
        if size != 4 {
            return false;
        }
        let value = value as u32;
        if offset < 4 * u64::from(SOURCES + 1) && offset.is_multiple_of(4) {
            let source = (offset / 4) as u32;
            if Self::valid(source) {
                self.priority[source as usize] = value & 7;
            }
        } else if offset == PENDING {
            // Pending bits are read-only from software.
        } else if (ENABLE..ENABLE + 0x80 * CONTEXTS as u64).contains(&offset) {
            let context = ((offset - ENABLE) / 0x80) as usize;
            if (offset - ENABLE).is_multiple_of(0x80) {
                self.enable[context] = value & !1;
            }
        } else if offset >= CONTEXT_REGS {
            let context = ((offset - CONTEXT_REGS) / 0x1000) as usize;
            if context >= CONTEXTS {
                return false;
            }
            match (offset - CONTEXT_REGS) % 0x1000 {
                0 => self.threshold[context] = value & 7,
                4 => self.complete(value),
                _ => return false,
            }
        } else {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> Plic {
        let mut plic = Plic::new();
        assert!(plic.write(4 * 3, 4, 2)); // source 3 priority 2
        assert!(plic.write(4 * 5, 4, 5)); // source 5 priority 5
        assert!(plic.write(ENABLE, 4, (1 << 3) | (1 << 5))); // context 0 enables both
        plic
    }

    #[test]
    fn highest_priority_wins_and_claim_complete_cycle() {
        let mut plic = configured();
        plic.raise(3);
        plic.raise(5);
        assert!(plic.external_pending(0));
        assert!(!plic.external_pending(1));
        assert_eq!(plic.read(CONTEXT_REGS + 4, 4), Some(5));
        // Source 3 is still pending and now the best remaining.
        assert_eq!(plic.read(CONTEXT_REGS + 4, 4), Some(3));
        assert_eq!(plic.read(CONTEXT_REGS + 4, 4), Some(0));
        assert!(!plic.external_pending(0));
        // Completing 5 while its line is still high re-pends it.
        assert!(plic.write(CONTEXT_REGS + 4, 4, 5));
        assert!(plic.external_pending(0));
        assert_eq!(plic.claim(0), 5);
        plic.lower(5);
        plic.complete(5);
        plic.lower(3);
        plic.complete(3);
        assert!(!plic.external_pending(0));
    }

    #[test]
    fn threshold_enable_and_priority_zero_gate_the_signal() {
        let mut plic = configured();
        plic.raise(3);
        assert!(plic.write(CONTEXT_REGS, 4, 2)); // threshold = priority: gated
        assert!(!plic.external_pending(0));
        assert!(plic.write(CONTEXT_REGS, 4, 1));
        assert!(plic.external_pending(0));
        assert!(plic.write(ENABLE, 4, 0)); // disabled
        assert!(!plic.external_pending(0));
        assert_eq!(plic.read(PENDING, 4), Some(1 << 3));
    }

    #[test]
    fn ties_go_to_lowest_source_and_bad_accesses_reject() {
        let mut plic = Plic::new();
        for source in [7_u32, 2] {
            assert!(plic.write(4 * u64::from(source), 4, 3));
            plic.raise(source);
        }
        assert!(plic.write(ENABLE, 4, (1 << 7) | (1 << 2)));
        assert_eq!(plic.claim(0), 2);
        assert_eq!(plic.read(0x800, 4), None);
        assert_eq!(plic.read(4, 8), None);
        assert!(!plic.write(0x800, 4, 1));
        plic.raise(0);
        plic.raise(32);
        assert_eq!(plic.read(PENDING, 4), Some(1 << 7));
    }
}
