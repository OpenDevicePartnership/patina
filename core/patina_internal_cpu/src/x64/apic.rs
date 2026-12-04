//! Local APIC access shared by interrupt initialization and MP support.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

// APIC code cannot be meaningfully tested in unittests as it requires
// hardware access.
#![cfg_attr(coverage, coverage(off))]

use core::{num::NonZeroUsize, ptr::NonNull};
use patina::{
    arch::x64::{read_msr, write_msr},
    bit,
    error::EfiError,
    mmio::{
        UniqueMmioPointer,
        fields::{ReadPureWrite, WriteOnly},
    },
};

use super::cpuid;

const APIC_ENABLE: u64 = bit!(11);
const SVR_OFFSET: usize = 0xF0;
const LINT0_OFFSET: usize = 0x350;
const LINT1_OFFSET: usize = 0x360;
const SPURIOUS_VECTOR_MASK: u32 = 0xFF;
const SOFTWARE_ENABLE: u32 = bit!(8);
const DELIVERY_MODE_MASK: u32 = bit!(8) | bit!(9) | bit!(10);
const ACTIVE_LOW: u32 = bit!(13);
const LEVEL_TRIGGERED: u32 = bit!(15);
const MASKED: u32 = bit!(16);
const EXTINT: u32 = bit!(8) | bit!(9) | bit!(10);
const NMI: u32 = bit!(10);

pub(crate) struct XApic {
    base: Option<NonZeroUsize>,
}

pub(crate) struct X2Apic;

#[cfg_attr(test, mockall::automock)]
pub(crate) trait ApicBackend {
    fn max_apic_id(&self) -> u32;
    fn current_apic_id(&self) -> u32;
    fn send_icr(&self, apic_id: u32, command: u32);
    fn mask_local_interrupts(&self);
    fn initialize_virtual_wire_mode(&self) -> Result<(), EfiError>;
}

pub(crate) enum Apic {
    XApic(XApic),
    X2Apic(X2Apic),
    #[cfg(test)]
    Mock(MockApicBackend),
}

impl XApic {
    const MAX_APIC_ID: u32 = 0xFE;
    const APIC_BASE_MASK: u64 = 0x000F_FFFF_FFFF_F000;
    const VERSION_OFFSET: usize = 0x30;
    const ICR_LOW_OFFSET: usize = 0x300;
    const ICR_HIGH_OFFSET: usize = 0x310;
    const ICR_DELIVERY_STATUS: u32 = bit!(12);
    const LVT_OFFSETS: [usize; 6] = [0x320, 0x330, 0x340, 0x350, 0x360, 0x370];

    fn new(apic_base: u64) -> Self {
        Self { base: NonZeroUsize::new((apic_base & Self::APIC_BASE_MASK) as usize) }
    }
}

impl ApicBackend for XApic {
    fn max_apic_id(&self) -> u32 {
        Self::MAX_APIC_ID
    }

    fn current_apic_id(&self) -> u32 {
        cpuid(1, 0).ebx >> 24
    }

    fn send_icr(&self, apic_id: u32, command: u32) {
        let Some(base) = self.base.and_then(|base| NonNull::new(base.get() as *mut u8)) else {
            return;
        };

        // SAFETY: These addresses are the high and low halves of the local
        // xAPIC interrupt-command register.
        let mut high = unsafe { UniqueMmioPointer::new(base.byte_add(Self::ICR_HIGH_OFFSET).cast::<WriteOnly<u32>>()) };
        // SAFETY: See the ICR-high safety argument above.
        let mut low =
            unsafe { UniqueMmioPointer::new(base.byte_add(Self::ICR_LOW_OFFSET).cast::<ReadPureWrite<u32>>()) };
        while low.read() & Self::ICR_DELIVERY_STATUS != 0 {
            core::hint::spin_loop();
        }
        high.write(apic_id << 24);
        low.write(command);
        while low.read() & Self::ICR_DELIVERY_STATUS != 0 {
            core::hint::spin_loop();
        }
    }

    fn mask_local_interrupts(&self) {
        let Some(base) = self.base.and_then(|base| NonNull::new(base.get() as *mut u8)) else {
            return;
        };

        // SAFETY: `base` is the local APIC register page and this is its version register.
        let version =
            unsafe { UniqueMmioPointer::new(base.byte_add(Self::VERSION_OFFSET).cast::<ReadPureWrite<u32>>()) };
        let lvt_count = (((version.read() >> Apic::MAX_LVT_ENTRY_SHIFT) & Apic::MAX_LVT_ENTRY_MASK) as usize + 1)
            .min(Self::LVT_OFFSETS.len());
        for &offset in Self::LVT_OFFSETS.iter().take(lvt_count) {
            // SAFETY: `base` is the local APIC register page and `offset` identifies
            // one of its local-vector-table registers.
            let mut lvt = unsafe { UniqueMmioPointer::new(base.byte_add(offset).cast::<ReadPureWrite<u32>>()) };
            let value = lvt.read() | Apic::LVT_MASKED;
            lvt.write(value);
        }
    }

    fn initialize_virtual_wire_mode(&self) -> Result<(), EfiError> {
        let base = self.base.and_then(|base| NonNull::new(base.get() as *mut u8)).ok_or(EfiError::Unsupported)?;
        program_virtual_wire_mode(|offset, clear, set| {
            // SAFETY: The enabled xAPIC's base MSR identifies its mapped register page.
            // These aligned SVR and LINT registers have no read side effects, and only
            // their documented configuration fields are changed during initialization.
            let mut register = unsafe { UniqueMmioPointer::new(base.byte_add(offset).cast::<ReadPureWrite<u32>>()) };
            let value = register.read();
            register.write((value & !clear) | set);
        });
        Ok(())
    }
}

impl X2Apic {
    const MAX_APIC_ID: u32 = u32::MAX - 1;
    const VERSION_MSR: u32 = 0x803;
    const ICR_MSR: u32 = 0x830;
    const LVT_MSRS: [u32; 6] = [0x832, 0x833, 0x834, 0x835, 0x836, 0x837];
}

impl ApicBackend for X2Apic {
    fn max_apic_id(&self) -> u32 {
        Self::MAX_APIC_ID
    }

    fn current_apic_id(&self) -> u32 {
        cpuid(0xB, 0).edx
    }

    fn send_icr(&self, apic_id: u32, command: u32) {
        let icr = (u64::from(apic_id) << 32) | u64::from(command);
        // SAFETY: IA32_X2APIC_ICR is the architectural x2APIC interrupt-command MSR.
        unsafe { write_msr(Self::ICR_MSR, icr) };
    }

    fn mask_local_interrupts(&self) {
        // SAFETY: This is the architectural x2APIC version register.
        let version = unsafe { read_msr(Self::VERSION_MSR) } as u32;
        let lvt_count = (((version >> Apic::MAX_LVT_ENTRY_SHIFT) & Apic::MAX_LVT_ENTRY_MASK) as usize + 1)
            .min(Self::LVT_MSRS.len());
        for &msr in Self::LVT_MSRS.iter().take(lvt_count) {
            // SAFETY: These architectural x2APIC MSRs are the calling processor's
            // local-vector-table registers.
            let value = unsafe { read_msr(msr) } | u64::from(Apic::LVT_MASKED);
            // SAFETY: Preserving the register and setting its mask bit is valid for
            // every maskable local-vector-table entry.
            unsafe { write_msr(msr, value) };
        }
    }

    fn initialize_virtual_wire_mode(&self) -> Result<(), EfiError> {
        const X2APIC_MSR_BASE: u32 = 0x800;
        program_virtual_wire_mode(|offset, clear, set| {
            let msr = X2APIC_MSR_BASE + (offset >> 4) as u32;
            // SAFETY: The enabled x2APIC exposes SVR and LINT0/1 at these architectural MSRs.
            let value = unsafe { read_msr(msr) } as u32;
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            // SAFETY: Only the documented SVR and LINT configuration fields are changed.
            unsafe { write_msr(msr, u64::from((value & !clear) | set)) };
        });
        Ok(())
    }
}

impl Apic {
    const BASE_MSR: u32 = 0x1B;
    const X2APIC_ENABLE_BIT: u64 = bit!(10);
    const ICR_DELIVERY_MODE_INIT: u32 = 0b101 << 8;
    const ICR_DELIVERY_MODE_STARTUP: u32 = 0b110 << 8;
    const ICR_LEVEL_ASSERT: u32 = bit!(14);
    const LVT_MASKED: u32 = bit!(16);
    const MAX_LVT_ENTRY_SHIFT: u32 = 16;
    const MAX_LVT_ENTRY_MASK: u32 = 0xFF;

    pub(crate) fn current() -> Self {
        // SAFETY: Reading IA32_APIC_BASE is valid on any x86_64 platform with a local APIC.
        let apic_base = unsafe { read_msr(Self::BASE_MSR) };
        Self::from_base(apic_base)
    }

    fn from_base(apic_base: u64) -> Self {
        if apic_base & Self::X2APIC_ENABLE_BIT != 0 { Self::X2Apic(X2Apic) } else { Self::XApic(XApic::new(apic_base)) }
    }

    #[cfg(test)]
    pub(crate) fn mock(mock: MockApicBackend) -> Self {
        Self::Mock(mock)
    }

    fn backend(&self) -> &dyn ApicBackend {
        match self {
            Self::XApic(apic) => apic,
            Self::X2Apic(apic) => apic,
            #[cfg(test)]
            Self::Mock(apic) => apic,
        }
    }

    pub(crate) fn max_apic_id(&self) -> u32 {
        self.backend().max_apic_id()
    }

    pub(crate) fn current_apic_id(&self) -> u32 {
        self.backend().current_apic_id()
    }

    /// Sends an INIT IPI to one processor by APIC ID.
    pub(crate) fn send_init(&self, apic_id: u32) {
        self.backend().send_icr(apic_id, Self::ICR_DELIVERY_MODE_INIT | Self::ICR_LEVEL_ASSERT);
    }

    /// Sends a STARTUP IPI to one processor by APIC ID.
    pub(crate) fn send_startup(&self, apic_id: u32, startup_vector: u8) {
        self.backend()
            .send_icr(apic_id, Self::ICR_DELIVERY_MODE_STARTUP | Self::ICR_LEVEL_ASSERT | u32::from(startup_vector));
    }

    pub(crate) fn mask_local_interrupts(&self) {
        self.backend().mask_local_interrupts();
    }

    pub(crate) fn initialize_virtual_wire_mode(&self) -> Result<(), EfiError> {
        self.backend().initialize_virtual_wire_mode()
    }
}

fn program_virtual_wire_mode(mut update: impl FnMut(usize, u32, u32)) {
    update(SVR_OFFSET, SPURIOUS_VECTOR_MASK, SOFTWARE_ENABLE | 0x0F);
    let lint_mask = DELIVERY_MODE_MASK | ACTIVE_LOW | LEVEL_TRIGGERED | MASKED;
    update(LINT0_OFFSET, lint_mask, EXTINT);
    update(LINT1_OFFSET, lint_mask, NMI);
}

pub(crate) fn initialize_virtual_wire_mode() -> Result<(), EfiError> {
    let required_features = bit!(5) | bit!(9);
    if cpuid(1, 0).edx & required_features != required_features {
        return Err(EfiError::Unsupported);
    }
    // SAFETY: CPUID confirmed support for the APIC base MSR.
    let apic_base = unsafe { read_msr(Apic::BASE_MSR) };
    if apic_base & APIC_ENABLE == 0 {
        return Err(EfiError::Unsupported);
    }
    Apic::from_base(apic_base).initialize_virtual_wire_mode()
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use mockall::{Sequence, predicate::eq};

    #[test]
    fn test_apic_xapic_virtual_wire_preserves_unrelated_register_bits() {
        let mut registers = [0_u32; 256];
        *registers.get_mut(0xF0 / 4).unwrap() = 0xABCD_12F0;
        *registers.get_mut(0x350 / 4).unwrap() = 0x0003_FF55;
        *registers.get_mut(0x360 / 4).unwrap() = 0x0001_A700;
        let apic = Apic::XApic(XApic { base: NonZeroUsize::new(registers.as_mut_ptr() as usize) });
        apic.initialize_virtual_wire_mode().unwrap();
        assert_eq!(*registers.get(0xF0 / 4).unwrap(), 0xABCD_130F);
        assert_eq!(*registers.get(0x350 / 4).unwrap(), 0x0002_5F55);
        assert_eq!(*registers.get(0x360 / 4).unwrap(), 0x400);
        assert_eq!(*registers.get(0x340 / 4).unwrap(), 0);
    }

    #[test]
    fn test_apic_xapic_virtual_wire_rejects_missing_base() {
        let apic = Apic::XApic(XApic { base: None });
        assert_eq!(apic.initialize_virtual_wire_mode(), Err(EfiError::Unsupported));
    }

    #[test]
    fn test_apic_dispatches_shared_operations_and_encodes_init_and_startup() {
        let mut backend = MockApicBackend::new();
        let mut sequence = Sequence::new();
        backend.expect_max_apic_id().once().in_sequence(&mut sequence).return_const(0xFE_u32);
        backend.expect_current_apic_id().once().in_sequence(&mut sequence).return_const(0x5A_u32);
        backend.expect_initialize_virtual_wire_mode().once().in_sequence(&mut sequence).return_const(Ok(()));
        backend.expect_mask_local_interrupts().once().in_sequence(&mut sequence).return_const(());
        backend.expect_send_icr().with(eq(0x5A), eq(0x4500)).once().in_sequence(&mut sequence).return_const(());
        backend.expect_send_icr().with(eq(0x5A), eq(0x4608)).once().in_sequence(&mut sequence).return_const(());
        let apic = Apic::mock(backend);
        assert_eq!(apic.max_apic_id(), 0xFE);
        assert_eq!(apic.current_apic_id(), 0x5A);
        apic.initialize_virtual_wire_mode().unwrap();
        apic.mask_local_interrupts();
        apic.send_init(0x5A);
        apic.send_startup(0x5A, 8);
    }
}
