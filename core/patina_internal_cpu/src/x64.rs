//! Shared x64 CPU capabilities and descriptor layouts.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(target_os = "uefi"), allow(dead_code))]

#[cfg(target_arch = "x86_64")]
pub(crate) mod apic;
#[cfg(target_arch = "x86_64")]
pub mod gdt;
#[cfg(target_arch = "x86_64")]
pub(crate) mod idt;
pub(crate) mod interrupts;
#[cfg(all(target_arch = "x86_64", feature = "alloc"))]
pub(crate) mod mp;
#[cfg(target_arch = "x86_64")]
pub(crate) mod paging;

/// Pseudo-descriptor used by SGDT, SIDT, LGDT and LIDT: a 16-bit limit followed by a 64-bit
/// base, 10 bytes with no padding.
#[repr(C, packed(2))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, zerocopy_derive::FromBytes, zerocopy_derive::Immutable)]
pub struct DescriptorTablePointer {
    /// Size of the descriptor table in bytes minus one.
    pub limit: u16,
    /// Base address of the descriptor table.
    pub base: u64,
}

const _: () = assert!(core::mem::size_of::<DescriptorTablePointer>() == 10);
const _: () = assert!(core::mem::offset_of!(DescriptorTablePointer, base) == 2);

#[cfg_attr(coverage, coverage(off))]
pub(crate) fn cpuid(leaf: u32, subleaf: u32) -> core::arch::x86_64::CpuidResult {
    #[cfg(not(test))]
    let result = core::arch::x86_64::__cpuid_count(leaf, subleaf);
    #[cfg(test)]
    let result: core::arch::x86_64::CpuidResult = {
        let _ = (leaf, subleaf);
        core::arch::x86_64::CpuidResult { eax: 0, ebx: 0, ecx: 0, edx: 0 }
    };
    result
}

#[cfg_attr(coverage, coverage(off))]
pub(crate) fn flush_tlb() {
    // SAFETY: Writing the active CR3 value back preserves the page tables while
    // invalidating non-global translations on the current processor.
    #[cfg(not(test))]
    unsafe {
        core::arch::asm!(
            "mov {cr3}, cr3",
            "mov cr3, {cr3}",
            cr3 = out(reg) _,
            options(nostack, preserves_flags),
        );
    }
}
