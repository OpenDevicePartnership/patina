//! `AArch64` Specific abstractions for Patina.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
//! Portions Copyright 2023 The arm-gic Authors.
//! arm-gic is dual-licensed under Apache 2.0 and MIT terms.

use super::SystemContextDiagnostics;
use crate::{
    UEFI_PAGE_MASK, UEFI_PAGE_SIZE, arch::system_context::log_registers, bit, error::EfiError,
    pi::protocol::cpu_arch::CpuFlushType, standard::efi,
};
use core::num::NonZeroU64;

impl SystemContextDiagnostics for efi::protocols::debug_support::SystemContextAArch64 {
    fn dump_exception(&self, exception_type: usize) {
        if exception_type == 0 {
            log::error!("");
            log::error!("EXCEPTION: Synchronous Exception");
            log::error!("");

            // determine if this was a page fault
            let ec = (self.esr >> 26) & 0x3F;
            let iss = self.esr & 0xFFFFFF;
            let far_valid = (iss & bit!(10)) == 0;

            let sp_page = self.sp & !UEFI_PAGE_MASK as u64;
            let far_page = self.far & !UEFI_PAGE_MASK as u64;
            let same_or_below = (far_page == sp_page) || (far_page == (sp_page.wrapping_sub(UEFI_PAGE_SIZE as u64)));

            if ec == 0x20 || ec == 0x21 {
                // Instruction Abort from a lower EL or same EL.
                log::error!("Page Fault (Instruction Abort)");
            } else if ec == 0x24 || ec == 0x25 {
                // Data Abort from a lower EL or same EL.
                // Stack overflows cause page faults, let's give a hint if it looks like one.
                // The heuristic we are using is that stack overflow will either have FAR on the same page
                // as SP or directly below it. Sometimes SP is decremented first, sometimes second.
                if far_valid && same_or_below {
                    log::error!("Page Fault (Stack Overflow)");
                } else {
                    log::error!("Page Fault (Data Abort)");
                }
            }
            log::error!("");

            if !far_valid {
                log::error!("FAR not valid, page table won't be dumped");
            }
        } else {
            log::error!("EXCEPTION: {exception_type}");
        }
        self.dump_system_context_registers();
        log::error!("");
    }

    fn dump_system_context_registers(&self) {
        log::error!("Exception Registers:");
        log_registers!("ESR", self.esr, "ELR", self.elr, "SPSR", self.spsr, "FAR", self.far,);
        log::error!("");
        log::error!("General-Purpose Registers:");
        log_registers!(
            "x0", self.x0, "x1", self.x1, "x2", self.x2, "x3", self.x3, "x4", self.x4, "x5", self.x5, "x6", self.x6,
            "x7", self.x7, "x8", self.x8, "x9", self.x9, "x10", self.x10, "x11", self.x11, "x12", self.x12, "x13",
            self.x13, "x14", self.x14, "x15", self.x15, "x16", self.x16, "x17", self.x17, "x18", self.x18, "x19",
            self.x19, "x20", self.x20, "x21", self.x21, "x22", self.x22, "x23", self.x23, "x24", self.x24, "x25",
            self.x25, "x26", self.x26, "x27", self.x27, "x28", self.x28, "fp", self.fp, "lr", self.lr, "sp", self.sp
        );
        log::debug!("Full Context: {self:#X?}");
    }

    fn page_fault_address(&self, exception_type: usize) -> Option<u64> {
        let ec = (self.esr >> 26) & 0x3F;
        let iss = self.esr & 0xFFFFFF;
        let page_fault = ec == 0x20 || ec == 0x21 || ec == 0x24 || ec == 0x25;
        let far_valid = (iss & bit!(10)) == 0;
        (exception_type == 0 && page_fault && far_valid).then_some(self.far)
    }
}

/// Returns `false` because confidential guest detection is not yet supported on `AArch64`.
pub fn is_cc_guest() -> bool {
    false
}

const DAIF_WR_IRQ_BIT: u64 = 0x2;

/// Reads and returns the value of the given aarch64 system register.
#[macro_export]
macro_rules! read_sysreg {
    ($name:ident) => {
        {
            let mut value: u64;
            // SAFETY: The caller must provide a valid system register name
            // and ensure that the system is in a state where reading this register is safe.
            unsafe {
                core::arch::asm!(
                    concat!("mrs {value:x}, ", core::stringify!($name)),
                    value = out(reg) value,
                    options(nomem, nostack),
                );
            }
            value
        }
    }
}

/// Writes the given value to the given aarch64 system register.
/// Usage:
/// - `write_sysreg!(reg register_name, imm value)` - Write immediate value
/// - `write_sysreg!(reg register_name, imm value, "barrier1", "barrier2", ...)` - Write immediate value with barriers
/// - `write_sysreg!(reg dest_register, reg src_register)` - Copy from one register to sysreg
/// - `write_sysreg!(reg dest_register, reg src_register, "barrier1", "barrier2", ...)` - Copy from one register to sysreg with barriers
/// - `write_sysreg!(reg register_name, value)` - Write literal value
/// - `write_sysreg!(reg register_name, value, "barrier1", "barrier2", ...)` - Write literal value with barriers
#[macro_export]
macro_rules! write_sysreg {
    (reg $dest:ident, imm $imm:expr) => {
        {
            // immediate-to-register copy, no barrier required case
            // SAFETY: The caller must provide valid system register names
            // and ensure that the system is in a state where reading from src and writing to dest is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($dest), ", {imm}"),
                    imm = const $imm,
                    options(nomem, nostack),
                )
            }
        }
    };
    (reg $dest:ident, imm $imm:expr, $($barrier:literal),+) => {
        {
            // immediate-to-register copy, barrier required case
            // SAFETY: The caller must provide valid system register names
            // and ensure that the system is in a state where reading from src and writing to dest is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($dest), ", {imm}"),
                    $($barrier,)+
                    imm = const $imm,
                    options(nomem, nostack),
                )
            }
        }
    };
    (reg $dest:ident, reg $src:ident) => {
        {
            // register-to-register copy, no barrier required case
            // SAFETY: The caller must provide valid system register names
            // and ensure that the system is in a state where reading from src and writing to dest is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($dest), ", ", core::stringify!($src)),
                    options(nomem, nostack),
                )
            }
        }
    };
    (reg $dest:ident, reg $src:ident, $($barrier:literal),+) => {
        {
            // register-to-register copy, barrier required case
            // SAFETY: The caller must provide valid system register names
            // and ensure that the system is in a state where reading from src and writing to dest is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($dest), ", ", core::stringify!($src)),
                    $($barrier,)+
                    options(nomem, nostack),
                )
            }
        }
    };
    (reg $name:ident, $value:expr) => {
        {
            // no barrier required case
            let v: u64 = $value;
            // SAFETY: The caller must provide a valid system register name
            // and ensure that the system is in a state where writing to this register with this value is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($name), ", {value:x}"),
                    value = in(reg) v,
                    options(nomem, nostack),
                )
            }
        }
    };
    (reg $name:ident, $value:expr, $($barrier:literal),+) => {
        {
            // barrier required case
            let v: u64 = $value;
            // SAFETY: The caller must provide a valid system register name
            // and ensure that the system is in a state where writing to this register with this value is safe.
            unsafe {
                core::arch::asm!(
                    concat!("msr ", core::stringify!($name), ", {value:x}"),
                    $($barrier,)+
                    value = in(reg) v,
                    options(nomem, nostack),
                )
            }
        }
    };
}

/// Unmasks IRQs by clearing the `DAIF.I` bit.
pub(crate) fn enable_interrupts() {
    write_sysreg!(reg daifclr, imm DAIF_WR_IRQ_BIT, "isb sy");
}

/// Masks IRQs by setting the `DAIF.I` bit.
pub(crate) fn disable_interrupts() {
    write_sysreg!(reg daifset, imm DAIF_WR_IRQ_BIT, "isb sy");
}

/// Returns whether IRQs are unmasked (`DAIF.I` is clear).
pub fn interrupts_enabled() -> bool {
    let daif = read_sysreg!(daif);
    daif & 0x80 == 0
}

/// Unmasks IRQs and waits for the next interrupt (`wfi`).
pub fn enable_interrupts_and_sleep() {
    // SAFETY: Enabling interrupts and then waiting for an interrupt has no memory safety implications.
    unsafe {
        core::arch::asm!("msr daifclr, {}; wfi", const DAIF_WR_IRQ_BIT, options(nostack, nomem, preserves_flags));
    }
}

/// Supported AARCH64 Exception Levels
#[derive(Debug, PartialEq, Eq)]
pub enum AArch64El {
    EL1,
    EL2,
}

// Determine the current exception level
pub fn get_current_el() -> AArch64El {
    match read_sysreg!(CurrentEL) & 0xC {
        0xC => panic!("EL3 is not supported"),
        0x8 => AArch64El::EL2,
        0x4 => AArch64El::EL1,
        0x0 => panic!("EL0 is not supported"),
        _ => unreachable!(),
    }
}

/// Performs the requested data cache maintenance over `[start, start + length)`.
///
/// ## Errors
///
/// Never fails on `AArch64`; all flush types are supported.
pub fn flush_data_cache(start: efi::PhysicalAddress, length: u64, flush_type: CpuFlushType) -> Result<(), EfiError> {
    flush_data_cache_range(start, length, flush_type);
    Ok(())
}

/// Returns the cache writeback granule size in bytes, read from `CTR_EL0.CWG`.
///
/// This value is used to populate the `dma_buffer_alignment` field in the `EFI_CPU_ARCH_PROTOCOL`.
pub fn cache_writeback_granule() -> u32 {
    let ctr_el0 = read_sysreg!(ctr_el0);

    // CWG (Cache Writeback Granule): CTR_EL0 bits [27:24]
    let cwg = ((ctr_el0 >> 24) & 0xF) as u32;

    // CWG is Log2 of the max size in words
    if cwg > 0 {
        4 << cwg
    } else {
        crate::base::SIZE_2KB as u32 // Default to 2K if register contains 0 per Armv8-A spec
    }
}

/// Returns the current value of the physical counter (`CNTPCT_EL0`), in ticks.
pub fn get_timer_value() -> u64 {
    read_sysreg!(CNTPCT_EL0)
}

/// Returns the counter frequency from `CNTFRQ_EL0`, in Hz, or `None` if it is not programmed.
pub fn get_timer_frequency() -> Option<NonZeroU64> {
    NonZeroU64::new(read_sysreg!(CNTFRQ_EL0))
}

fn clean_data_entry_by_mva(mva: efi::PhysicalAddress) {
    // SAFETY: Cleaning the data cache has no impact on safety invariants.
    unsafe {
        core::arch::asm!("dc cvac, {}", in(reg) mva, options(nostack, preserves_flags));
    }
}

fn invalidate_data_cache_entry_by_mva(mva: efi::PhysicalAddress) {
    // SAFETY: Invalidating the data cache does not impact safety checks. It does have the potential
    // to corrupt memory if used incorrectly, but the caller is expected to ensure that they are
    // using this function correctly.
    unsafe {
        core::arch::asm!("dc ivac, {}", in(reg) mva, options(nostack, preserves_flags));
    }
}

fn clean_and_invalidate_data_entry_by_mva(mva: efi::PhysicalAddress) {
    // SAFETY: Cleaning and invalidating the data cache does not impact safety invariants.
    unsafe {
        core::arch::asm!("dc civac, {}", in(reg) mva, options(nostack, preserves_flags));
    }
}

fn data_cache_line_len() -> u64 {
    let ctr_el0 = read_sysreg!(ctr_el0);
    4 << ((ctr_el0 >> 16) & 0xf)
}

/// Performs a data cache maintenance operation over the virtual address range
/// `[start, start + length)` according to `op`, followed by a single `dsb sy`
/// barrier. A no-op if `length` is zero.
fn flush_data_cache_range(start: efi::PhysicalAddress, length: u64, op: CpuFlushType) {
    if length == 0 {
        return;
    }

    let cacheline_size = data_cache_line_len();
    let cacheline_mask = cacheline_size - 1;
    let mut aligned_addr = start & !cacheline_mask;
    let Some(end_addr) = start.checked_add(length) else {
        debug_assert!(false, "Cache range overflow");
        return;
    };

    while aligned_addr < end_addr {
        match op {
            CpuFlushType::EfiCpuFlushTypeWriteBack => clean_data_entry_by_mva(aligned_addr),
            CpuFlushType::EfiCpuFlushTypeInvalidate => invalidate_data_cache_entry_by_mva(aligned_addr),
            CpuFlushType::EfiCpuFlushTypeWriteBackInvalidate => clean_and_invalidate_data_entry_by_mva(aligned_addr),
        }

        match aligned_addr.checked_add(cacheline_size) {
            Some(next) => aligned_addr = next,
            None => break,
        }
    }

    // we have a data barrier after all cache lines have had the operation performed on them as an optimization
    // SAFETY: a data barrier has no impact on safety invariants.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack));
    }
}
