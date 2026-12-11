//! A standalone 16550-style UART MMIO device.
//!
//! The guest talks to eight byte-wide registers at offsets `0..8` from
//! [`BASE_ADDRESS`]. Bytes the guest writes to the transmit holding
//! register are queued for the host to drain with [`Uart::drain_output`];
//! bytes the host queues with [`Uart::push_input`] are read back by the
//! guest from the receive buffer register. This module owns no CPU, bus,
//! or interrupt-controller state: it only reports whether an interrupt
//! is pending, leaving delivery to the caller.
//!
//! ```
//! use silicon::uart::{Uart, REG_DATA};
//!
//! let mut uart = Uart::new();
//! uart.write(REG_DATA, b'H').unwrap();
//! uart.write(REG_DATA, b'i').unwrap();
//! assert_eq!(uart.drain_output(), b"Hi");
//! uart.push_input(b'x');
//! assert_eq!(uart.read(REG_DATA).unwrap(), b'x');
//! ```

use std::collections::VecDeque;

/// Conventional physical base address of the UART (QEMU `virt` layout).
pub const BASE_ADDRESS: u64 = 0x1000_0000;
/// Number of byte-wide MMIO registers.
pub const SIZE: u64 = 8;
/// Depth of each of the transmit and receive FIFOs when enabled.
pub const FIFO_CAPACITY: usize = 16;

/// Receive buffer (read) / transmit holding register (write).
pub const REG_DATA: u64 = 0;
/// Interrupt enable register.
pub const REG_IER: u64 = 1;
/// Interrupt identification (read) / FIFO control register (write).
pub const REG_IIR_FCR: u64 = 2;
/// Line control register.
pub const REG_LCR: u64 = 3;
/// Modem control register.
pub const REG_MCR: u64 = 4;
/// Line status register (read only).
pub const REG_LSR: u64 = 5;
/// Modem status register (read only).
pub const REG_MSR: u64 = 6;
/// Scratch register.
pub const REG_SCR: u64 = 7;

/// IER bit: interrupt when received data is ready.
pub const IER_RX_READY: u8 = 0x01;
/// IER bit: interrupt when the transmitter can accept more bytes.
pub const IER_TX_EMPTY: u8 = 0x02;

/// IIR value when no interrupt is pending.
pub const IIR_NONE: u8 = 0x01;
/// IIR value for a transmit-empty interrupt.
pub const IIR_TX_EMPTY: u8 = 0x02;
/// IIR value for a received-data interrupt (highest priority here).
pub const IIR_RX_READY: u8 = 0x04;

/// FCR bit: enable the 16-byte FIFOs (otherwise one byte each).
pub const FCR_FIFO_ENABLE: u8 = 0x01;
/// FCR bit: clear the receive FIFO (self-clearing).
pub const FCR_RX_RESET: u8 = 0x02;
/// FCR bit: clear the transmit FIFO (self-clearing).
pub const FCR_TX_RESET: u8 = 0x04;

/// LCR bit: offsets 0 and 1 access the baud divisor latch instead
/// of the data and interrupt-enable registers.
pub const LCR_DLAB: u8 = 0x80;

/// LSR bit: received data is ready to read.
pub const LSR_DATA_READY: u8 = 0x01;
/// LSR bit: input was dropped because the receive FIFO was full.
pub const LSR_OVERRUN: u8 = 0x02;
/// LSR bit: the transmit holding register can accept more bytes.
pub const LSR_TX_EMPTY: u8 = 0x20;
/// LSR bit: the transmitter is fully idle (nothing queued).
pub const LSR_TX_IDLE: u8 = 0x40;

/// Failure when a guest access lands outside the register window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UartError {
    pub offset: u64,
}

/// A byte-wide UART with transmit and receive FIFOs.
#[derive(Debug)]
pub struct Uart {
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    overrun: bool,
    ier: u8,
    fifo_enabled: bool,
    lcr: u8,
    divisor: u16,
    mcr: u8,
    scr: u8,
    dropped_tx: u64,
}

impl Default for Uart {
    fn default() -> Self {
        Self::new()
    }
}

impl Uart {
    pub fn new() -> Self {
        Self {
            tx: VecDeque::new(),
            rx: VecDeque::new(),
            overrun: false,
            ier: 0,
            fifo_enabled: true,
            lcr: 0,
            divisor: 1,
            mcr: 0,
            scr: 0,
            dropped_tx: 0,
        }
    }

    /// Restore power-on state: FIFOs empty, interrupts off, divisor 1.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Guest transmit bytes dropped because the TX FIFO was full.
    pub fn dropped_tx(&self) -> u64 {
        self.dropped_tx
    }

    fn capacity(&self) -> usize {
        if self.fifo_enabled {
            FIFO_CAPACITY
        } else {
            1
        }
    }

    /// Queue one host input byte for the guest. Returns `false` and
    /// drops the byte when the receive FIFO is full.
    pub fn push_input(&mut self, byte: u8) -> bool {
        if self.rx.len() >= self.capacity() {
            self.overrun = true;
            return false;
        }
        self.rx.push_back(byte);
        true
    }

    /// Queue host input bytes, returning how many were accepted.
    pub fn push_input_bytes(&mut self, bytes: &[u8]) -> usize {
        let mut accepted = 0;
        for &byte in bytes {
            if !self.push_input(byte) {
                break;
            }
            accepted += 1;
        }
        accepted
    }

    /// Take every byte the guest has transmitted so far.
    pub fn drain_output(&mut self) -> Vec<u8> {
        self.tx.drain(..).collect()
    }

    pub fn output_len(&self) -> usize {
        self.tx.len()
    }

    pub fn input_len(&self) -> usize {
        self.rx.len()
    }

    /// Baud divisor programmed through the divisor latch.
    pub fn divisor(&self) -> u16 {
        self.divisor
    }

    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    /// Whether an enabled interrupt source is currently asserting.
    /// The caller delivers this to the interrupt controller; reading
    /// the data register or queueing output clears the source.
    pub fn interrupt_pending(&self) -> bool {
        let rx = self.ier & IER_RX_READY != 0 && !self.rx.is_empty();
        let tx = self.ier & IER_TX_EMPTY != 0 && self.tx.is_empty();
        rx || tx
    }

    /// Interrupt identification for the highest-priority pending
    /// source, or [`IIR_NONE`] when nothing enabled is asserting.
    pub fn interrupt_id(&self) -> u8 {
        if self.ier & IER_RX_READY != 0 && !self.rx.is_empty() {
            IIR_RX_READY
        } else if self.ier & IER_TX_EMPTY != 0 && self.tx.is_empty() {
            IIR_TX_EMPTY
        } else {
            IIR_NONE
        }
    }

    /// Current line status. Reading LSR through [`Uart::read`] clears
    /// the overrun bit, matching 16550 behaviour.
    pub fn line_status(&self) -> u8 {
        let mut status = 0;
        if !self.rx.is_empty() {
            status |= LSR_DATA_READY;
        }
        if self.overrun {
            status |= LSR_OVERRUN;
        }
        if self.tx.len() < self.capacity() {
            status |= LSR_TX_EMPTY;
        }
        if self.tx.is_empty() {
            status |= LSR_TX_IDLE;
        }
        status
    }

    /// Whether `address` falls inside this device window.
    pub fn contains(address: u64) -> bool {
        (BASE_ADDRESS..BASE_ADDRESS + SIZE).contains(&address)
    }

    /// Read by absolute physical address, for bus decode callers.
    pub fn read_at(&mut self, address: u64) -> Result<u8, UartError> {
        let offset = address
            .checked_sub(BASE_ADDRESS)
            .ok_or(UartError { offset: address })?;
        self.read(offset)
    }

    /// Write by absolute physical address, for bus decode callers.
    pub fn write_at(&mut self, address: u64, value: u8) -> Result<(), UartError> {
        let offset = address
            .checked_sub(BASE_ADDRESS)
            .ok_or(UartError { offset: address })?;
        self.write(offset, value)
    }

    /// Read one MMIO register by offset from [`BASE_ADDRESS`].
    pub fn read(&mut self, offset: u64) -> Result<u8, UartError> {
        match offset {
            REG_DATA if self.dlab() => Ok(self.divisor as u8),
            REG_DATA => Ok(self.rx.pop_front().unwrap_or(0)),
            REG_IER if self.dlab() => Ok((self.divisor >> 8) as u8),
            REG_IER => Ok(self.ier),
            REG_LCR => Ok(self.lcr),
            REG_MCR => Ok(self.mcr),
            REG_MSR => Ok(0),
            REG_SCR => Ok(self.scr),
            REG_IIR_FCR => Ok(self.interrupt_id()),
            REG_LSR => {
                let status = self.line_status();
                self.overrun = false;
                Ok(status)
            }
            _ if offset < SIZE => Ok(0),
            _ => Err(UartError { offset }),
        }
    }

    /// Write one MMIO register by offset from [`BASE_ADDRESS`].
    pub fn write(&mut self, offset: u64, value: u8) -> Result<(), UartError> {
        match offset {
            REG_DATA if self.dlab() => {
                self.divisor = (self.divisor & 0xff00) | u16::from(value);
                Ok(())
            }
            REG_DATA => {
                if self.tx.len() < self.capacity() {
                    self.tx.push_back(value);
                } else {
                    self.dropped_tx += 1;
                }
                Ok(())
            }
            REG_IIR_FCR => {
                self.fifo_enabled = value & FCR_FIFO_ENABLE != 0;
                if value & FCR_RX_RESET != 0 {
                    self.rx.clear();
                    self.overrun = false;
                }
                if value & FCR_TX_RESET != 0 {
                    self.tx.clear();
                }
                Ok(())
            }
            REG_IER if self.dlab() => {
                self.divisor = (self.divisor & 0x00ff) | (u16::from(value) << 8);
                Ok(())
            }
            REG_MCR => {
                self.mcr = value;
                Ok(())
            }
            REG_SCR => {
                self.scr = value;
                Ok(())
            }
            REG_LSR | REG_MSR => Ok(()),
            REG_LCR => {
                self.lcr = value;
                Ok(())
            }
            REG_IER => {
                self.ier = value & (IER_RX_READY | IER_TX_EMPTY);
                Ok(())
            }
            _ if offset < SIZE => Ok(()),
            _ => Err(UartError { offset }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_writes_reach_host_output_in_order() {
        let mut uart = Uart::new();
        for byte in b"boot\n" {
            uart.write(REG_DATA, *byte).unwrap();
        }
        assert_eq!(uart.output_len(), 5);
        assert_eq!(uart.drain_output(), b"boot\n");
        assert_eq!(uart.output_len(), 0);
    }

    #[test]
    fn typed_input_reaches_guest_in_order() {
        let mut uart = Uart::new();
        assert_eq!(uart.push_input_bytes(b"ls\n"), 3);
        assert_eq!(uart.input_len(), 3);
        assert_eq!(uart.read(REG_DATA).unwrap(), b'l');
        assert_eq!(uart.read(REG_DATA).unwrap(), b's');
        assert_eq!(uart.read(REG_DATA).unwrap(), b'\n');
        assert_eq!(uart.read(REG_DATA).unwrap(), 0);
    }

    #[test]
    fn line_status_tracks_rx_and_tx() {
        let mut uart = Uart::new();
        assert_eq!(
            uart.read(REG_LSR).unwrap(),
            LSR_TX_EMPTY | LSR_TX_IDLE
        );
        uart.push_input(b'a');
        uart.write(REG_DATA, b'b').unwrap();
        assert_eq!(
            uart.read(REG_LSR).unwrap(),
            LSR_DATA_READY | LSR_TX_EMPTY
        );
        uart.read(REG_DATA).unwrap();
        uart.drain_output();
        assert_eq!(
            uart.read(REG_LSR).unwrap(),
            LSR_TX_EMPTY | LSR_TX_IDLE
        );
    }

    #[test]
    fn receive_overrun_sets_lsr_bit_until_read() {
        let mut uart = Uart::new();
        assert_eq!(uart.push_input_bytes(&[7; FIFO_CAPACITY]), FIFO_CAPACITY);
        assert!(!uart.push_input(8));
        let status = uart.read(REG_LSR).unwrap();
        assert_ne!(status & LSR_OVERRUN, 0);
        assert_ne!(status & LSR_DATA_READY, 0);
        assert_eq!(uart.read(REG_LSR).unwrap() & LSR_OVERRUN, 0);
    }

    #[test]
    fn rx_interrupt_needs_enable_and_data() {
        let mut uart = Uart::new();
        uart.push_input(b'a');
        assert!(!uart.interrupt_pending());
        uart.write(REG_IER, IER_RX_READY).unwrap();
        assert_eq!(uart.read(REG_IER).unwrap(), IER_RX_READY);
        assert!(uart.interrupt_pending());
        assert_eq!(uart.read(REG_DATA).unwrap(), b'a');
        assert!(!uart.interrupt_pending());
    }

    #[test]
    fn tx_interrupt_clears_when_output_queued() {
        let mut uart = Uart::new();
        uart.write(REG_IER, IER_TX_EMPTY | 0x80).unwrap();
        assert_eq!(uart.read(REG_IER).unwrap(), IER_TX_EMPTY);
        assert!(uart.interrupt_pending());
        uart.write(REG_DATA, b'x').unwrap();
        assert!(!uart.interrupt_pending());
        uart.drain_output();
        assert!(uart.interrupt_pending());
    }

    #[test]
    fn interrupt_id_prefers_rx_over_tx() {
        let mut uart = Uart::new();
        assert_eq!(uart.read(REG_IIR_FCR).unwrap(), IIR_NONE);
        uart.write(REG_IER, IER_RX_READY | IER_TX_EMPTY).unwrap();
        assert_eq!(uart.read(REG_IIR_FCR).unwrap(), IIR_TX_EMPTY);
        uart.push_input(b'a');
        assert_eq!(uart.read(REG_IIR_FCR).unwrap(), IIR_RX_READY);
        uart.read(REG_DATA).unwrap();
        assert_eq!(uart.read(REG_IIR_FCR).unwrap(), IIR_TX_EMPTY);
    }

    #[test]
    fn fcr_resets_clear_queued_bytes() {
        let mut uart = Uart::new();
        uart.push_input_bytes(b"in");
        uart.write(REG_DATA, b'o').unwrap();
        uart.write(REG_IIR_FCR, FCR_FIFO_ENABLE | FCR_RX_RESET)
            .unwrap();
        assert_eq!(uart.input_len(), 0);
        assert_eq!(uart.output_len(), 1);
        uart.write(REG_IIR_FCR, FCR_FIFO_ENABLE | FCR_TX_RESET)
            .unwrap();
        assert_eq!(uart.output_len(), 0);
    }

    #[test]
    fn disabling_fifos_shrinks_capacity_to_one() {
        let mut uart = Uart::new();
        uart.write(REG_IIR_FCR, 0).unwrap();
        assert!(uart.push_input(b'a'));
        assert!(!uart.push_input(b'b'));
        uart.write(REG_DATA, b'x').unwrap();
        uart.write(REG_DATA, b'y').unwrap();
        assert_eq!(uart.drain_output(), b"x");
        assert_eq!(uart.read(REG_LSR).unwrap() & LSR_TX_EMPTY, LSR_TX_EMPTY);
    }

    #[test]
    fn divisor_latch_round_trips_through_dlab() {
        let mut uart = Uart::new();
        assert_eq!(uart.divisor(), 1);
        uart.write(REG_LCR, LCR_DLAB | 0x03).unwrap();
        assert_eq!(uart.read(REG_LCR).unwrap(), LCR_DLAB | 0x03);
        uart.write(REG_DATA, 0x34).unwrap();
        uart.write(REG_IER, 0x12).unwrap();
        assert_eq!(uart.read(REG_DATA).unwrap(), 0x34);
        assert_eq!(uart.read(REG_IER).unwrap(), 0x12);
        assert_eq!(uart.divisor(), 0x1234);
        assert_eq!(uart.output_len(), 0);
        uart.write(REG_LCR, 0x03).unwrap();
        uart.write(REG_DATA, b'z').unwrap();
        assert_eq!(uart.drain_output(), b"z");
    }

    #[test]
    fn scratch_and_modem_registers_behave() {
        let mut uart = Uart::new();
        uart.write(REG_SCR, 0xa5).unwrap();
        uart.write(REG_MCR, 0x03).unwrap();
        assert_eq!(uart.read(REG_SCR).unwrap(), 0xa5);
        assert_eq!(uart.read(REG_MCR).unwrap(), 0x03);
        assert_eq!(uart.read(REG_MSR).unwrap(), 0);
        uart.write(REG_LSR, 0xff).unwrap();
        uart.write(REG_MSR, 0xff).unwrap();
        assert_eq!(uart.read(REG_MSR).unwrap(), 0);
        assert_ne!(uart.read(REG_LSR).unwrap() & LSR_TX_IDLE, 0);
    }

    #[test]
    fn full_tx_fifo_counts_dropped_bytes() {
        let mut uart = Uart::new();
        for _ in 0..FIFO_CAPACITY {
            uart.write(REG_DATA, b'a').unwrap();
        }
        uart.write(REG_DATA, b'b').unwrap();
        assert_eq!(uart.dropped_tx(), 1);
        assert_eq!(uart.read(REG_LSR).unwrap() & LSR_TX_EMPTY, 0);
    }

    #[test]
    fn reset_restores_power_on_state() {
        let mut uart = Uart::new();
        uart.push_input(b'a');
        uart.write(REG_DATA, b'b').unwrap();
        uart.write(REG_IER, IER_RX_READY).unwrap();
        uart.write(REG_SCR, 0x5a).unwrap();
        uart.reset();
        assert_eq!(uart.input_len(), 0);
        assert_eq!(uart.output_len(), 0);
        assert_eq!(uart.read(REG_IER).unwrap(), 0);
        assert_eq!(uart.read(REG_SCR).unwrap(), 0);
        assert_eq!(uart.divisor(), 1);
        assert!(!uart.interrupt_pending());
    }

    #[test]
    fn absolute_addresses_decode_against_base() {
        let mut uart = Uart::new();
        assert!(Uart::contains(BASE_ADDRESS));
        assert!(Uart::contains(BASE_ADDRESS + SIZE - 1));
        assert!(!Uart::contains(BASE_ADDRESS + SIZE));
        assert!(!Uart::contains(BASE_ADDRESS - 1));
        uart.write_at(BASE_ADDRESS + REG_DATA, b'q').unwrap();
        assert_eq!(uart.drain_output(), b"q");
        uart.push_input(b'r');
        assert_eq!(uart.read_at(BASE_ADDRESS + REG_DATA).unwrap(), b'r');
        assert!(uart.read_at(BASE_ADDRESS - 1).is_err());
        assert!(uart.write_at(BASE_ADDRESS + SIZE, 1).is_err());
    }

    #[test]
    fn offsets_outside_window_are_errors() {
        let mut uart = Uart::new();
        assert_eq!(uart.read(SIZE), Err(UartError { offset: SIZE }));
        assert_eq!(uart.write(SIZE + 1, 1), Err(UartError { offset: 9 }));
    }
}
