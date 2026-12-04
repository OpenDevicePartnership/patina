//! X64 GDT initialization and task-state construction.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::ptr::{addr_of, addr_of_mut};

use super::DescriptorTablePointer;

// The AP GDT only exists for the `mp` module, which needs `alloc`.
#[cfg(any(feature = "alloc", test))]
pub(crate) mod ap;

struct GdtEntry {
    limit15_0: u16,
    base15_0: u16,
    base23_16: u8,
    type_: u8,
    limit19_16_and_flags: u8,
    base31_24: u8,
}

// SAFETY: This also automatically defines the Into trait for u64. This is safe to do
// but any malformed GdtEntries will cause general protection faults. Only the defaults
// defined here should be used.
impl From<GdtEntry> for u64 {
    fn from(entry: GdtEntry) -> Self {
        u64::from(entry.limit15_0)
            | (u64::from(entry.base15_0) << 16)
            | (u64::from(entry.base23_16) << 32)
            | (u64::from(entry.type_) << 40)
            | (u64::from(entry.limit19_16_and_flags) << 48)
            | (u64::from(entry.base31_24) << 56)
    }
}

const NULL_SEL: GdtEntry = GdtEntry {
    limit15_0: 0,
    base15_0: 0,
    base23_16: 0,
    type_: 0, // NULL
    limit19_16_and_flags: 0,
    base31_24: 0,
};

const LINEAR_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x92,                // present, ring 0, data, read/write
    limit19_16_and_flags: 0xCF, // page-granular, 32-bit
    base31_24: 0x00,
};

const LINEAR_CODE_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x9F,                // present, ring 0, code, execute/read, conforming, accessed
    limit19_16_and_flags: 0xCF, // page-granular, 32-bit
    base31_24: 0x00,
};

const SYS_DATA_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x93,                // present, ring 0, data, read/write, accessed
    limit19_16_and_flags: 0xCF, // page-granular, 32-bit
    base31_24: 0x00,
};

const SYS_CODE_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x9A,                // present, ring 0, code, execute/read
    limit19_16_and_flags: 0xCF, // page-granular, 32-bit
    base31_24: 0x00,
};

const SYS_CODE16_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x9A,                // present, ring 0, code, execute/read
    limit19_16_and_flags: 0x8F, // page-granular, 16-bit
    base31_24: 0x00,
};

const LINEAR_DATA64_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x92,                // present, ring 0, data, read/write
    limit19_16_and_flags: 0xCF, // page-granular, 32-bit
    base31_24: 0x00,
};

const LINEAR_CODE64_SEL: GdtEntry = GdtEntry {
    limit15_0: 0xffff,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x9A,                // present, ring 0, code, execute/read
    limit19_16_and_flags: 0xAF, // page-granular, 64-bit code
    base31_24: 0x00,
};

const SPARE5_SEL: GdtEntry = GdtEntry {
    limit15_0: 0x0000,
    base15_0: 0x0000,
    base23_16: 0x00,
    type_: 0x00,
    limit19_16_and_flags: 0x00,
    base31_24: 0x00,
};

const STACK_SIZE: usize = 4096 * 5;

pub(crate) const GDT_ENTRY_COUNT: usize = 11;
pub(crate) const LONG_MODE_GDT_ENTRY_COUNT: usize = 8;

// Segment selector values (GDT index * 8, RPL = 0)
pub(crate) const CODE_SELECTOR: u16 = 7 * 8; // LINEAR_CODE64_SEL at index 7
pub(crate) const DATA_SELECTOR: u16 = 6 * 8; // LINEAR_DATA64_SEL at index 6
pub(crate) const TSS_SELECTOR: u16 = 8 * 8; // TSS descriptor at index 8

static mut SEPARATE_EXCEPTION_STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];

/// 64-bit task state segment.
///
/// In 64-bit mode the TSS is not used for task switching. It holds the stack pointers the CPU
/// loads on a privilege change (RSP0-RSP2) and on an interrupt whose IDT entry names an
/// interrupt stack table (IST) slot. The layout matches the Intel SDM (104 bytes).
#[repr(C, packed)]
#[derive(zerocopy_derive::FromBytes, zerocopy_derive::IntoBytes, zerocopy_derive::Immutable)]
pub struct TaskStateSegment {
    reserved0: u32,
    privilege_stacks: [u64; 3],
    reserved1: u64,
    interrupt_stacks: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    io_map_base: u16,
}

impl TaskStateSegment {
    /// Creates a TSS whose IST1 entry is `ist1`, with every other stack pointer zero and no I/O
    /// permission bitmap.
    pub const fn new(ist1: u64) -> Self {
        Self {
            reserved0: 0,
            privilege_stacks: [0; 3],
            reserved1: 0,
            interrupt_stacks: [ist1, 0, 0, 0, 0, 0, 0],
            reserved2: 0,
            reserved3: 0,
            io_map_base: core::mem::size_of::<Self>() as u16,
        }
    }

    /// Returns RSP0, the stack pointer the CPU loads when it enters Ring 0 from a less
    /// privileged ring.
    pub fn rsp0(&self) -> u64 {
        // Copy the packed array out by value, so no unaligned reference is created.
        let privilege_stacks = self.privilege_stacks;
        privilege_stacks[0]
    }

    /// Sets RSP0, the stack pointer the CPU loads when it enters Ring 0 from a less privileged
    /// ring.
    pub fn set_rsp0(&mut self, rsp0: u64) {
        let mut privilege_stacks = self.privilege_stacks;
        privilege_stacks[0] = rsp0;
        self.privilege_stacks = privilege_stacks;
    }

    #[cfg(test)]
    pub(crate) fn ist1(&self) -> u64 {
        // SAFETY: `addr_of!` does not create an unaligned reference to the packed field.
        unsafe { core::ptr::addr_of!(self.interrupt_stacks[0]).read_unaligned() }
    }
}

const _: () = assert!(core::mem::size_of::<TaskStateSegment>() == 104);
const _: () = assert!(core::mem::offset_of!(TaskStateSegment, privilege_stacks) == 4);
const _: () = assert!(core::mem::offset_of!(TaskStateSegment, interrupt_stacks) == 36);

static mut TSS: TaskStateSegment = TaskStateSegment::new(0);

/// Build a 128-bit (two u64) TSS system segment descriptor from base address and limit.
fn tss_descriptor(base: u64) -> (u64, u64) {
    let limit = (core::mem::size_of::<TaskStateSegment>() - 1) as u32;
    let low: u64 =
        // Limit [15:0]
        (u64::from(limit) & 0xFFFF)
        // Base [15:0] at bits 16..31
        | ((base & 0xFFFF) << 16)
        // Base [23:16] at bits 32..39
        | (((base >> 16) & 0xFF) << 32)
        // Type = 0x9 (64-bit TSS Available) at bits 40..43
        | (0x9u64 << 40)
        // Present bit at bit 47
        | (1u64 << 47)
        // Limit [19:16] at bits 48..51
        | ((u64::from(limit >> 16) & 0xF) << 48)
        // Base [31:24] at bits 56..63
        | (((base >> 24) & 0xFF) << 56);
    // High 8 bytes: Base [63:32]
    let high: u64 = base >> 32;
    (low, high)
}

static GDT: spin::LazyLock<[u64; GDT_ENTRY_COUNT]> = spin::LazyLock::new(|| {
    // SAFETY: LazyLock serializes initialization, before this BSP TSS is loaded.
    unsafe {
        let ist_addr = addr_of!(SEPARATE_EXCEPTION_STACK) as u64 + STACK_SIZE as u64;
        addr_of_mut!(TSS).write(TaskStateSegment::new(ist_addr));
    }
    dxe_gdt_entries(addr_of!(TSS) as u64)
});

pub(crate) fn dxe_gdt_entries(tss_base: u64) -> [u64; GDT_ENTRY_COUNT] {
    let (tss_low, tss_high) = tss_descriptor(tss_base);

    // We need valid 32-bit code segments for MpServices as they start in real mode, go through
    // protected mode, then switch to long mode. They must come before the TSS entry as the
    // MpDxe C code matches the TSS selector to the code selector, even though it is not.
    [
        NULL_SEL.into(),
        LINEAR_SEL.into(),
        LINEAR_CODE_SEL.into(),
        SYS_DATA_SEL.into(),
        SYS_CODE_SEL.into(),
        SYS_CODE16_SEL.into(),
        LINEAR_DATA64_SEL.into(),
        LINEAR_CODE64_SEL.into(),
        tss_low,
        tss_high,
        SPARE5_SEL.into(),
    ]
}

/// Minimal GDT entries retaining the selectors used by long-mode Patina code.
pub(crate) fn minimal_long_mode_entries() -> [u64; LONG_MODE_GDT_ENTRY_COUNT] {
    [NULL_SEL.into(), 0, 0, 0, 0, 0, LINEAR_DATA64_SEL.into(), LINEAR_CODE64_SEL.into()]
}

/// Descriptor-table pointer for the GDT owned by the BSP.
pub(crate) fn descriptor() -> DescriptorTablePointer {
    DescriptorTablePointer {
        limit: (core::mem::size_of::<[u64; GDT_ENTRY_COUNT]>() - 1) as u16,
        base: GDT.as_ptr() as u64,
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_gdt_bsp_descriptor_references_owned_table() {
        let descriptor = descriptor();
        let limit = descriptor.limit;
        let base = descriptor.base;
        assert_eq!(limit, 87);
        assert_eq!(base, GDT.as_ptr() as u64);
        assert_eq!((GDT[8] >> 40) & 0xF, 0x9);
    }

    #[test]
    fn test_gdt_long_mode_entries_preserve_shared_selectors() {
        assert_eq!(minimal_long_mode_entries(), [0, 0, 0, 0, 0, 0, 0x00CF_9200_0000_FFFF, 0x00AF_9A00_0000_FFFF],);
        assert_eq!(CODE_SELECTOR, 0x38);
        assert_eq!(DATA_SELECTOR, 0x30);
        assert_eq!(TSS_SELECTOR, 0x40);
    }

    #[test]
    fn test_gdt_tss_descriptor_preserves_full_base_and_limit() {
        let (low, high) = tss_descriptor(0x1234_5678_9ABC_DEF0);
        let base = ((low >> 16) & 0xFFFF) | (((low >> 32) & 0xFF) << 16) | (((low >> 56) & 0xFF) << 24) | (high << 32);
        assert_eq!(base, 0x1234_5678_9ABC_DEF0);
        assert_eq!(low & 0xFFFF, 103);
        assert_eq!((low >> 40) & 0xF, 9);
        assert_ne!(low & (1 << 47), 0);
        assert_eq!((low >> 48) & 0xF, 0);
    }

    #[test]
    pub fn test_dxe_default_entries() {
        let entries = dxe_gdt_entries(0x1234_5678_9ABC_DEF0);
        for (i, &entry) in entries.iter().enumerate() {
            match i {
                0 => assert_eq!(entry, NULL_SEL.into()),
                1 => assert_eq!(entry, LINEAR_SEL.into()),
                2 => assert_eq!(entry, LINEAR_CODE_SEL.into()),
                3 => assert_eq!(entry, SYS_DATA_SEL.into()),
                4 => assert_eq!(entry, SYS_CODE_SEL.into()),
                5 => assert_eq!(entry, SYS_CODE16_SEL.into()),
                6 => assert_eq!(entry, LINEAR_DATA64_SEL.into()),
                7 => assert_eq!(entry, LINEAR_CODE64_SEL.into()),
                8 => assert!(
                    entry & 0xFF > 0                                          // Limit > 0
                    && ((entry & (((1 << 4) - 1) << 40)) >> 40  == 0x9)       // Type is 9 (TSS Available)
                    && entry & (0x1 << 47) > 0, // Present set
                    "TSS Segment Descriptor is Not Valid"
                ),
                9 => assert!(entry & 0xFFFFFFFF > 0, "TSS Segment Descriptor Base must be set"), // TSS segment limit > 0
                10 => assert_eq!(entry, SPARE5_SEL.into()),
                _ => panic!("Unexpected GDT entry"),
            }
        }
        assert_eq!(entries.len(), 11);
    }

    #[test]
    fn test_gdt_tss_rsp0_round_trips_without_touching_other_fields() {
        let mut tss = TaskStateSegment::new(0x1000);
        assert_eq!(tss.rsp0(), 0);

        tss.set_rsp0(0xFFFF_8000_0000_2000);

        assert_eq!(tss.rsp0(), 0xFFFF_8000_0000_2000);
        assert_eq!(tss.ist1(), 0x1000);
        let io_map_base = tss.io_map_base;
        assert_eq!(usize::from(io_map_base), core::mem::size_of::<TaskStateSegment>());
    }
}
