//! Stub `Architecture` implementation for host (non-UEFI) builds.
//!
//! Provides no-op versions of the architecture-specific interfaces for test code to consume. It
//! currently only contains the set of code needed for patina to run tests.
//!
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{error::EfiError, pi::protocol::cpu_arch::CpuFlushType, standard::efi};
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicBool, Ordering};

impl super::SystemContextDiagnostics for efi::protocols::debug_support::SystemContextX64 {
    fn dump_exception(&self, _exception_type: usize) {}

    fn dump_system_context_registers(&self) {}

    fn page_fault_address(&self, _exception_type: usize) -> Option<u64> {
        None
    }
}

impl super::SystemContextDiagnostics for efi::protocols::debug_support::SystemContextAArch64 {
    fn dump_exception(&self, _exception_type: usize) {}

    fn dump_system_context_registers(&self) {}

    fn page_fault_address(&self, _exception_type: usize) -> Option<u64> {
        None
    }
}

/// Returns `false` for host builds.
pub fn is_cc_guest() -> bool {
    false
}

static INTERRUPTS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Marks the simulated interrupt state as enabled.
pub(crate) fn enable_interrupts() {
    INTERRUPTS_ENABLED.store(true, Ordering::SeqCst);
}

/// Marks the simulated interrupt state as disabled.
pub(crate) fn disable_interrupts() {
    INTERRUPTS_ENABLED.store(false, Ordering::SeqCst);
}

/// Returns the simulated interrupt state.
pub fn interrupts_enabled() -> bool {
    INTERRUPTS_ENABLED.load(Ordering::SeqCst)
}

/// Marks the simulated interrupt state as enabled and returns immediately.
pub fn enable_interrupts_and_sleep() {
    INTERRUPTS_ENABLED.store(true, Ordering::SeqCst);
}

/// No-op data cache flush for host builds.
///
/// ## Errors
///
/// Never fails.
pub fn flush_data_cache(_start: efi::PhysicalAddress, _length: u64, _flush_type: CpuFlushType) -> Result<(), EfiError> {
    Ok(())
}

/// Returns a fixed 64 byte cache writeback granule for host builds.
pub fn cache_writeback_granule() -> u32 {
    64
}

/// Returns `0` for host builds.
pub fn get_timer_value() -> u64 {
    0
}

/// Returns `None` for host builds.
pub fn get_timer_frequency() -> Option<NonZeroU64> {
    None
}

//
// Architecture-specific stubs
//

/// Host stub of the aarch64 architecture surface.
#[cfg(target_arch = "aarch64")]
pub mod aarch64 {
    /// Stub of the real `aarch64` exception level enum for host builds.
    #[derive(Debug, PartialEq, Eq)]
    pub enum AArch64El {
        EL1,
        EL2,
    }

    /// Stub of the real `get_current_el`. Reports `EL2` always.
    pub fn get_current_el() -> AArch64El {
        AArch64El::EL2
    }

    /// Stub of the `read_sysreg!` macro. Evaluates to `0` without touching any system register.
    #[macro_export]
    macro_rules! read_sysreg {
        ($name:ident) => {{ 0u64 }};
    }

    /// Stub of the `write_sysreg!` macro. Consumes any value operand and expands to a no-op.
    #[macro_export]
    macro_rules! write_sysreg {
        (reg $dest:ident, imm $imm:expr) => {{
            let _ = $imm;
        }};
        (reg $dest:ident, imm $imm:expr, $($barrier:literal),+) => {{
            let _ = $imm;
        }};
        (reg $dest:ident, reg $src:ident) => {{}};
        (reg $dest:ident, reg $src:ident, $($barrier:literal),+) => {{}};
        (reg $name:ident, $value:expr) => {{
            let _: u64 = $value;
        }};
        (reg $name:ident, $value:expr, $($barrier:literal),+) => {{
            let _: u64 = $value;
        }};
    }
}

/// Host stub of the x64 architecture surface.
#[cfg(target_arch = "x86_64")]
pub mod x64 {
    /// Stub of the real `x64` `io_out8`. No-op on host builds.
    ///
    /// # Safety
    ///
    /// Always safe; this stub performs no I/O.
    pub unsafe fn io_out8(_port: u16, _value: u8) {}

    /// Stub of the real `x64` `io_in8`. Returns 0 on host builds.
    ///
    /// # Safety
    ///
    /// Always safe; this stub performs no I/O.
    pub unsafe fn io_in8(_port: u16) -> u8 {
        0
    }

    /// Stub of the real `x64` `read_msr`. Returns 0 on host builds.
    ///
    /// # Safety
    ///
    /// Always safe; this stub reads no register.
    pub unsafe fn read_msr(_msr: u32) -> u64 {
        0
    }

    /// Stub of the real `x64` `write_msr`. No-op on host builds.
    ///
    /// # Safety
    ///
    /// Always safe; this stub writes no register.
    pub unsafe fn write_msr(_msr: u32, _value: u64) {}
}
