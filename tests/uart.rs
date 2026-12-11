//! Guest-view UART tests: only MMIO offsets and the host byte queues,
//! the way a kernel console driver and the terminal host would use it.

use silicon::uart::{
    BASE_ADDRESS, FCR_FIFO_ENABLE, FCR_RX_RESET, IER_RX_READY, IER_TX_EMPTY, IIR_RX_READY,
    LCR_DLAB, LSR_DATA_READY, LSR_TX_EMPTY, REG_DATA, REG_IER, REG_IIR_FCR, REG_LCR, REG_LSR,
    Uart,
};

fn guest_print(uart: &mut Uart, text: &str) {
    for byte in text.bytes() {
        while uart.read(REG_LSR).unwrap() & LSR_TX_EMPTY == 0 {
            uart.drain_output();
        }
        uart.write(REG_DATA, byte).unwrap();
    }
}

#[test]
fn guest_console_output_and_keyboard_input() {
    let mut uart = Uart::new();
    guest_print(&mut uart, "Silicon ready\n> ");
    assert_eq!(uart.drain_output(), b"Silicon ready\n> ");

    assert_eq!(uart.push_input_bytes(b"help\n"), 5);
    let mut line = Vec::new();
    while uart.read(REG_LSR).unwrap() & LSR_DATA_READY != 0 {
        line.push(uart.read(REG_DATA).unwrap());
    }
    assert_eq!(line, b"help\n");
}

#[test]
fn guest_initialisation_sequence() {
    let mut uart = Uart::new();
    // Disable interrupts, set divisor, 8n1, enable and clear FIFOs,
    // then enable RX and TX interrupts: the usual 16550 bring-up.
    uart.write(REG_IER, 0).unwrap();
    uart.write(REG_LCR, LCR_DLAB).unwrap();
    uart.write(REG_DATA, 1).unwrap();
    uart.write(REG_IER, 0).unwrap();
    uart.write(REG_LCR, 0x03).unwrap();
    uart.write(REG_IIR_FCR, FCR_FIFO_ENABLE | FCR_RX_RESET)
        .unwrap();
    uart.write(REG_IER, IER_RX_READY | IER_TX_EMPTY).unwrap();
    assert_eq!(uart.divisor(), 1);
    assert!(uart.interrupt_pending());
    uart.push_input(b'k');
    assert_eq!(uart.read(REG_IIR_FCR).unwrap(), IIR_RX_READY);
    assert_eq!(uart.read_at(BASE_ADDRESS + REG_DATA).unwrap(), b'k');
}
