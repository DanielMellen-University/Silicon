//! Core Local Interruptor (CLINT): machine software and timer interrupts.
//!
//! Register layout follows the SiFive CLINT as used by QEMU `virt`:
//! `msip` at `0x0000` (32-bit, hart 0), `mtimecmp` at `0x4000` (64-bit,
//! hart 0) and `mtime` at `0xbff8` (64-bit). Only hart 0 exists here.
//! The timer interrupt is pending while `mtime >= mtimecmp`.

/// Physical base address of the CLINT in the device map.
pub const CLINT_BASE: u64 = 0x0200_0000;
/// Size of the CLINT MMIO window.
pub const CLINT_SIZE: u64 = 0x1_0000;

const MSIP: u64 = 0x0000;
const MTIMECMP: u64 = 0x4000;
const MTIME: u64 = 0xbff8;

/// CLINT state for the single hart.
#[derive(Debug)]
pub struct Clint {
    msip: bool,
    mtime: u64,
    mtimecmp: u64,
}

impl Default for Clint {
    fn default() -> Self {
        Self::new()
    }
}

impl Clint {
    pub fn new() -> Self {
        // mtimecmp resets to all-ones so no timer interrupt fires until
        // software programs a deadline.
        Self {
            msip: false,
            mtime: 0,
            mtimecmp: u64::MAX,
        }
    }

    /// Advance `mtime` by `ticks`. The CPU ticks once per retired
    /// instruction; hosts may tick faster to model a real clock rate.
    pub fn tick(&mut self, ticks: u64) {
        self.mtime = self.mtime.wrapping_add(ticks);
    }

    pub fn mtime(&self) -> u64 {
        self.mtime
    }

    pub fn mtimecmp(&self) -> u64 {
        self.mtimecmp
    }

    /// Machine timer interrupt pending (MTIP): `mtime >= mtimecmp`.
    pub fn timer_pending(&self) -> bool {
        self.mtime >= self.mtimecmp
    }

    /// Machine software interrupt pending (MSIP).
    pub fn software_pending(&self) -> bool {
        self.msip
    }

    /// MMIO read at `offset` inside the CLINT window, `size` bytes.
    /// Returns `None` for offsets or sizes the device does not decode.
    pub fn read(&self, offset: u64, size: usize) -> Option<u64> {
        let value = match (offset, size) {
            (MSIP, 4) => u64::from(self.msip),
            (MTIMECMP, 8) => self.mtimecmp,
            (MTIMECMP, 4) => self.mtimecmp & 0xffff_ffff,
            (o, 4) if o == MTIMECMP + 4 => self.mtimecmp >> 32,
            (MTIME, 8) => self.mtime,
            (MTIME, 4) => self.mtime & 0xffff_ffff,
            (o, 4) if o == MTIME + 4 => self.mtime >> 32,
            _ => return None,
        };
        Some(value)
    }

    /// MMIO write at `offset` inside the CLINT window, `size` bytes.
    /// Returns `false` for offsets or sizes the device does not decode.
    pub fn write(&mut self, offset: u64, size: usize, value: u64) -> bool {
        match (offset, size) {
            (MSIP, 4) => self.msip = value & 1 != 0,
            (MTIMECMP, 8) => self.mtimecmp = value,
            (MTIMECMP, 4) => self.mtimecmp = (self.mtimecmp & !0xffff_ffff) | (value & 0xffff_ffff),
            (o, 4) if o == MTIMECMP + 4 => {
                self.mtimecmp = (self.mtimecmp & 0xffff_ffff) | (value << 32)
            }
            (MTIME, 8) => self.mtime = value,
            (MTIME, 4) => self.mtime = (self.mtime & !0xffff_ffff) | (value & 0xffff_ffff),
            (o, 4) if o == MTIME + 4 => self.mtime = (self.mtime & 0xffff_ffff) | (value << 32),
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_fires_exactly_at_mtimecmp() {
        let mut clint = Clint::new();
        assert!(!clint.timer_pending());
        assert!(clint.write(MTIMECMP, 8, 100));
        clint.tick(99);
        assert!(!clint.timer_pending());
        clint.tick(1);
        assert!(clint.timer_pending());
        // Reprogramming the deadline into the future clears it again.
        assert!(clint.write(MTIMECMP, 8, 200));
        assert!(!clint.timer_pending());
    }

    #[test]
    fn msip_and_split_32_bit_accesses() {
        let mut clint = Clint::new();
        assert!(clint.write(MSIP, 4, 1));
        assert!(clint.software_pending());
        assert_eq!(clint.read(MSIP, 4), Some(1));
        assert!(clint.write(MSIP, 4, 0));
        assert!(!clint.software_pending());

        assert!(clint.write(MTIMECMP, 4, 0xdead_beef));
        assert!(clint.write(MTIMECMP + 4, 4, 0x1234));
        assert_eq!(clint.read(MTIMECMP, 8), Some(0x0000_1234_dead_beef));
        assert_eq!(clint.read(MTIMECMP + 4, 4), Some(0x1234));
        assert!(clint.write(MTIME, 8, 0x1_0000_0000));
        assert_eq!(clint.read(MTIME, 4), Some(0));
        assert_eq!(clint.read(MTIME + 4, 4), Some(1));
    }

    #[test]
    fn undecoded_offsets_and_sizes_are_rejected() {
        let mut clint = Clint::new();
        assert_eq!(clint.read(0x2000, 4), None);
        assert_eq!(clint.read(MSIP, 8), None);
        assert!(!clint.write(0x2000, 4, 1));
        assert!(!clint.write(MTIME, 1, 1));
    }
}
