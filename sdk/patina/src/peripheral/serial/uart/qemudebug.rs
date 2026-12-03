//! [`UartQemuDebug`] - [`SerialIO`](crate::peripheral::serial::SerialIO) implementation.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::arch::x64::{io_in8, io_out8};

/// Byte-wide access to the I/O port of an `isa-debugcon` device.
trait DebugConPort {
    /// Reads a byte from the port.
    fn read(&mut self) -> u8;
    /// Writes a byte to the port.
    fn write(&mut self, value: u8);
}

/// An x64 I/O port.
#[derive(Debug)]
struct IoPort(u16);

impl DebugConPort for IoPort {
    fn read(&mut self) -> u8 {
        // SAFETY: `UartQemuDebug::new`'s caller safety contract guarantees the port is a valid isa-debugcon port.
        unsafe { io_in8(self.0) }
    }

    fn write(&mut self, value: u8) {
        // SAFETY: `UartQemuDebug::new`'s caller safety contract guarantees the port is a valid isa-debugcon port.
        unsafe { io_out8(self.0, value) }
    }
}

/// Device logic, independent of how the port is accessed.
#[derive(Debug)]
struct DebugCon<P: DebugConPort> {
    port: P,
    present: bool,
}

impl<P: DebugConPort> DebugCon<P> {
    /// Value read from the port when the device is present.
    const PROBE: u8 = 0xe9;

    const fn new(port: P) -> Self {
        Self { port, present: false }
    }

    fn init(&mut self) {
        self.present = self.port.read() == Self::PROBE;
    }

    fn write(&mut self, buffer: &[u8]) {
        if self.present {
            for byte in buffer {
                self.port.write(*byte);
            }
        }
    }
}

/// An interface for the QEMU debug console.
///
/// The `isa-debugcon` device logs any data written to the port
/// specified via the `iobase` property. On reads it returns 0xe9. The
/// latter allows presence detection. It is not possible to actually
/// read input data, as this is an output-only device.
///
/// By convention `iobase=0x402` is used for firmware logging.
///
/// typical usage:
/// ```shell
/// qemu-system-x86_64 \
///     -chardev file,path=/path/to/firmware.log,id=fw \
///     -device isa-debugcon,iobase=0x402,chardev=fw \
///     ${more_args}
/// ```
#[derive(Debug)]
pub struct UartQemuDebug {
    inner: DebugCon<IoPort>,
}

impl UartQemuDebug {
    /// Creates a `UartQemuDebug` with the given I/O base.
    ///
    /// # Safety
    ///
    /// The caller must ensure `io_base` points to a valid isa-debugcon io port.
    pub const unsafe fn new(io_base: u16) -> Self {
        Self { inner: DebugCon::new(IoPort(io_base)) }
    }
}

impl crate::peripheral::serial::SerialIO for UartQemuDebug {
    fn init(&mut self) {
        self.inner.init();
    }

    fn write(&mut self, buffer: &[u8]) {
        self.inner.write(buffer);
    }

    fn read(&mut self) -> u8 {
        // PANIC: Would loop forever, better to panic.
        panic!();
    }

    fn try_read(&mut self) -> Option<u8> {
        None
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::peripheral::serial::SerialIO;

    struct FakePort {
        probe: u8,
        written: Vec<u8>,
    }

    impl FakePort {
        fn new(probe: u8) -> Self {
            Self { probe, written: Vec::new() }
        }
    }

    impl DebugConPort for FakePort {
        fn read(&mut self) -> u8 {
            self.probe
        }

        fn write(&mut self, value: u8) {
            self.written.push(value);
        }
    }

    #[test]
    fn test_uart_qemudebug_init_detects_device() {
        let mut dev = DebugCon::new(FakePort::new(0xe9));
        assert!(!dev.present);
        dev.init();
        assert!(dev.present);
    }

    #[test]
    fn test_uart_qemudebug_init_detects_missing_device() {
        let mut dev = DebugCon::new(FakePort::new(0xff));
        dev.init();
        assert!(!dev.present);
    }

    #[test]
    fn test_uart_qemudebug_write_forwards_bytes_when_present() {
        let mut dev = DebugCon::new(FakePort::new(0xe9));
        dev.init();
        dev.write(b"abc");
        assert_eq!(dev.port.written, b"abc");
    }

    #[test]
    fn test_uart_qemudebug_write_is_noop_when_absent() {
        let mut dev = DebugCon::new(FakePort::new(0xff));
        dev.init();
        dev.write(b"abc");
        assert!(dev.port.written.is_empty());
    }

    #[test]
    fn test_uart_qemudebug_write_is_noop_before_init() {
        let mut dev = DebugCon::new(FakePort::new(0xe9));
        dev.write(b"abc");
        assert!(dev.port.written.is_empty());
    }

    #[test]
    fn test_uart_qemudebug_public_interface_with_stubbed_io() {
        // SAFETY: Host builds use the no-op architecture stubs, so no port I/O occurs.
        let mut uart = unsafe { UartQemuDebug::new(0x402) };
        uart.init();
        // The host stub reads 0, so the device is reported absent and writes are dropped.
        uart.write(b"abc");
        assert_eq!(uart.try_read(), None);
    }

    #[test]
    #[should_panic]
    fn test_uart_qemudebug_read_panics() {
        // SAFETY: Host builds use the no-op architecture stubs, so no port I/O occurs.
        let mut uart = unsafe { UartQemuDebug::new(0x402) };
        uart.read();
    }
}
