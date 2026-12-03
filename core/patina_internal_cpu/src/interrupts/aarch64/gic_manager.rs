use arm_gic::{
    IntId, InterruptGroup, Trigger,
    gicv3::{
        GicCpuInterface, GicDistributor, GicRedistributor, GicRedistributorIterator, GicV3,
        registers::{Gicd, GicrSgi},
    },
};
use core::ptr::NonNull;
use patina::{
    arch::aarch64::{AArch64El, get_current_el},
    error::EfiError,
    mmio::{UniqueMmioPointer, field_shared},
    read_sysreg, write_sysreg,
};

// This masks out bits in MPIDR_EL1 that are not part of the affinity fields used to identify a core.
// See definition of MPIDR_EL1 in the ARM Architecture Reference Manual for details.
const MPIDR_AFFINITY_MASK: u64 = 0x0000_00ff_00ff_ffff;

// Create basic enum for GIC version
#[allow(dead_code)]
#[derive(PartialEq)]
pub enum GicVersion {
    ArmGicV2 = 2,
    ArmGicV3 = 3,
}

#[allow(dead_code)]
fn get_control_system_reg_enable() -> u64 {
    let current_el = get_current_el();
    // Arms read different EL-specific registers. Identical only when built against the host stub macros.
    #[allow(clippy::match_same_arms)]
    match current_el {
        AArch64El::EL2 => read_sysreg!(ICC_SRE_EL2),
        AArch64El::EL1 => read_sysreg!(ICC_SRE_EL1),
    }
}

#[allow(dead_code)]
fn set_control_system_reg_enable(icc_sre: u64) -> u64 {
    let current_el = get_current_el();
    // Arms write different EL-specific registers. Identical only when built against the host stub macros.
    #[allow(clippy::match_same_arms)]
    match current_el {
        AArch64El::EL2 => {
            write_sysreg!(reg ICC_SRE_EL2, icc_sre);
        }
        AArch64El::EL1 => {
            write_sysreg!(reg ICC_SRE_EL1, icc_sre);
        }
    }

    get_control_system_reg_enable()
}

#[allow(dead_code)]
fn get_system_gic_version() -> GicVersion {
    let pfr0_el1 = read_sysreg!(ID_AA64PFR0_EL1);

    if (pfr0_el1 & (0xf << 24)) == 0 {
        return GicVersion::ArmGicV2;
    }

    let mut icc_sre = get_control_system_reg_enable();

    if icc_sre & 0x1 == 1 {
        return GicVersion::ArmGicV3;
    }

    icc_sre |= 0x1;
    icc_sre = set_control_system_reg_enable(icc_sre);
    if icc_sre & 0x1 == 1 {
        return GicVersion::ArmGicV3;
    }

    GicVersion::ArmGicV2
}

pub struct AArch64InterruptInitializer {
    gicd: UniqueMmioPointer<'static, Gicd>,
    gicr: UniqueMmioPointer<'static, GicrSgi>,
}

impl AArch64InterruptInitializer {
    /// Create `AArch64InterruptInitializer` from register bases and initialize GICv3/4 hardware for use by the current
    /// cpu.
    ///
    /// * Enable affinity routing and non-secure group 1 interrupts.
    /// * Enable gic cpu interface
    /// * Enable gic distributor
    ///
    /// # Safety
    ///
    /// `gicd_base` must point to the GIC Distributor register space.
    ///
    /// `gicr_base` must point to the GIC Redistributor register space.
    ///
    /// Caller must guarantee that access to these registers is exclusive to this `AArch64InterruptInitializer` instance
    /// for its lifetime. Both regions must be aligned and mapped as device memory. The redistributor region must
    /// be contiguous through the block with `GICR_TYPER.Last` set.
    ///
    pub unsafe fn new(gicd_base: *mut u64, gicr_base: *mut u64) -> Result<Self, EfiError> {
        let gic_v = get_system_gic_version();
        if gic_v == GicVersion::ArmGicV2 {
            debug_assert!(false, "GICv2 is not supported");
            return Err(EfiError::Unsupported);
        }

        // Convert raw GIC address pointers to appropriate types.
        // SAFETY: function safety requirements guarantee valid, exclusive access to the GIC registers.
        let (mut gicd, gicr) = unsafe {
            let gicd = UniqueMmioPointer::new(NonNull::new(gicd_base.cast()).ok_or(EfiError::InvalidParameter)?);
            let gicr = NonNull::new(gicr_base.cast()).ok_or(EfiError::InvalidParameter)?;
            (gicd, gicr)
        };

        //Determine the linear index of the current core and the count of cores.
        let mut cpu_r_idx = usize::MAX;
        let mut cpu_r_offset = 0;
        let mut r_count = 0;

        let mpidr = read_sysreg!(MPIDR_EL1) & MPIDR_AFFINITY_MASK;
        log::debug!("Current CPU MPIDR: {mpidr:#x}");
        // SAFETY: function safety requirements guarantee exclusive access to the GICR registers.
        let redistributors = unsafe { GicRedistributorIterator::new(gicr) }.map_err(|err| {
            log::error!("Failed to discover GIC redistributors: {err}");
            EfiError::DeviceError
        })?;
        for (index, redistributor) in redistributors.enumerate() {
            r_count = index + 1;
            if redistributor.typer().core_mpidr() == mpidr {
                if cpu_r_idx != usize::MAX {
                    log::error!(
                        "Multiple redistributors found for current cpu mpidr {mpidr:#x} at index {cpu_r_idx} and {index}"
                    );
                    return Err(EfiError::DeviceError);
                }
                cpu_r_idx = index;
                // The iterator validates the layout: GICv4 with VLPIs has two GicrSgi-sized frames.
                cpu_r_offset = index * if redistributor.typer().virtual_lpis_supported() { 2 } else { 1 };
            }
            log::debug!(
                "Redistributor Index: {}, MPIDR: {:#x} {}",
                index,
                redistributor.typer().core_mpidr(),
                if redistributor.typer().core_mpidr() == mpidr { "(Current CPU)" } else { "" }
            );
        }
        log::info!("Total Redistributors: {r_count}, Current CPU Redistributor Index: {cpu_r_idx}");
        if cpu_r_idx == usize::MAX {
            log::error!("Failed to find redistributor for current cpu");
            return Err(EfiError::DeviceError);
        }

        // Initialize the GIC:
        // Enable affinity routing and non-secure group 1 interrupts.
        // Enable gic cpu interface
        // Enable gic distributor

        {
            // SAFETY: function safety requirements guarantee valid, exclusive access to the GICR registers.
            let mut gic_v3 = unsafe { GicV3::new(gicd.reborrow(), gicr, r_count) }.map_err(|err| {
                log::error!("Failed to initialize GIC: {err}");
                EfiError::DeviceError
            })?;

            // Only initialize the current CPU's redistributor. Accessing other cores' redistributors may fail.
            gic_v3.init_cpu(cpu_r_idx);
            gic_v3.redistributor(cpu_r_idx).map_err(|_| EfiError::DeviceError)?.configure_default_settings();
            gic_v3.distributor().configure_default_settings();
        }

        // SAFETY: The iterator found this block within the caller's mapped region and validated its stride.
        // The iterator and temporary GicV3 have been dropped, so this pointer owns exclusive access.
        let gicr = unsafe { UniqueMmioPointer::new(gicr.add(cpu_r_offset)) };

        GicCpuInterface::enable_group1(true);

        // Set binary point reg to 0x7 (no preemption)
        // SAFETY: this is a legal value for BPR1 register.
        // Refer to "Arm Generic Interrupt Controller Architecture Specification GIC
        // architecture version 3 and Version 4" (Arm IHI 0069H.b ID041224)
        // 12.2.5: "ICC_BPR1_EL1, Interrupt Controller Binary Point Register 1"
        write_sysreg!(reg ICC_BPR1_EL1, 0x7u64);

        // Set priority mask reg to 0xff to allow all priorities through
        GicCpuInterface::set_priority_mask(0xff);
        Ok(Self { gicd, gicr })
    }

    fn source_to_intid(&self, interrupt_source: u64) -> Result<IntId, EfiError> {
        let int_id: u32 = interrupt_source.try_into().map_err(|_| EfiError::InvalidParameter)?;
        if int_id >= self.max_int() {
            return Err(EfiError::InvalidParameter);
        }
        IntId::try_from(int_id).map_err(|_| EfiError::InvalidParameter)
    }

    /// Enables the specified interrupt source.
    pub fn enable_interrupt_source(&mut self, interrupt_source: u64) -> Result<(), EfiError> {
        let int_id = self.source_to_intid(interrupt_source)?;
        if int_id.is_private() {
            GicRedistributor::new(self.gicr.reborrow()).enable_interrupt(int_id, true)
        } else {
            GicDistributor::new(self.gicd.reborrow()).enable_interrupt(int_id, true)
        }
        .map_err(|_| EfiError::InvalidParameter)
    }

    /// Disables the specified interrupt source.
    pub fn disable_interrupt_source(&mut self, interrupt_source: u64) -> Result<(), EfiError> {
        let int_id = self.source_to_intid(interrupt_source)?;
        if int_id.is_private() {
            GicRedistributor::new(self.gicr.reborrow()).enable_interrupt(int_id, false)
        } else {
            GicDistributor::new(self.gicd.reborrow()).enable_interrupt(int_id, false)
        }
        .map_err(|_| EfiError::InvalidParameter)
    }

    /// Returns the interrupt source state.
    pub fn get_interrupt_source_state(&mut self, interrupt_source: u64) -> Result<bool, EfiError> {
        let int_id = self.source_to_intid(interrupt_source)?;
        let index = (interrupt_source / 32) as usize;
        let bit = 1 << (interrupt_source % 32);

        let enabled = if int_id.is_private() {
            let sgi = field_shared!(self.gicr, sgi);
            field_shared!(sgi, isenabler).get(index).ok_or(EfiError::InvalidParameter)?.read()
        } else {
            field_shared!(self.gicd, isenabler).get(index).ok_or(EfiError::InvalidParameter)?.read()
        };
        Ok(enabled & bit != 0)
    }

    /// Executes EOI for the specified interrupt.
    pub fn end_of_interrupt(&self, interrupt_source: u64) -> Result<(), EfiError> {
        GicCpuInterface::end_interrupt(self.source_to_intid(interrupt_source)?, InterruptGroup::Group1);
        Ok(())
    }

    /// Returns the trigger type for the specified interrupt.
    pub fn get_trigger_type(&mut self, interrupt_source: u64) -> Result<Trigger, EfiError> {
        let int_id = self.source_to_intid(interrupt_source)?;
        let index = (interrupt_source / 16) as usize;
        let bit = 1 << (2 * (interrupt_source % 16) + 1);

        let config = if int_id.is_private() {
            let sgi = field_shared!(self.gicr, sgi);
            field_shared!(sgi, icfgr).get(index).ok_or(EfiError::InvalidParameter)?.read()
        } else {
            field_shared!(self.gicd, icfgr).get(index).ok_or(EfiError::InvalidParameter)?.read()
        };

        Ok(if config & bit != 0 { Trigger::Edge } else { Trigger::Level })
    }

    /// Sets the trigger type for the specified interrupt.
    pub fn set_trigger_type(&mut self, interrupt_source: u64, trigger_type: Trigger) -> Result<(), EfiError> {
        let int_id = self.source_to_intid(interrupt_source)?;
        if int_id.is_private() {
            GicRedistributor::new(self.gicr.reborrow()).set_trigger(int_id, trigger_type)
        } else {
            GicDistributor::new(self.gicd.reborrow()).set_trigger(int_id, trigger_type)
        }
        .map_err(|_| EfiError::InvalidParameter)
    }

    /// Returns the exclusive upper bound for supported SGI, PPI, and SPI interrupt IDs.
    pub fn max_int(&self) -> u32 {
        IntId::SGI_COUNT + IntId::PPI_COUNT + field_shared!(self.gicd, typer).read().num_spis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patina::mmio::{field, fields::ReadPure};
    use std::boxed::Box;
    use zerocopy::{FromBytes, FromZeros};

    fn test_controller(it_lines: u32) -> AArch64InterruptInitializer {
        let gicd = Box::leak(Box::new(Gicd::new_zeroed()));
        gicd.typer = ReadPure(FromBytes::read_from_bytes(&it_lines.to_ne_bytes()).unwrap());
        let gicr = Box::leak(Box::new(GicrSgi::new_zeroed()));
        AArch64InterruptInitializer { gicd: gicd.into(), gicr: gicr.into() }
    }

    #[test]
    fn test_gic_manager_interrupt_state_registers() {
        let mut controller = test_controller(31);
        for source in [0, 15, 16, 31, 32, 63, 64, 1019] {
            let index = (source / 32) as usize;
            let bit = 1 << (source % 32);
            assert!(!controller.get_interrupt_source_state(source).unwrap());
            if source < 32 {
                let mut sgi = field!(controller.gicr, sgi);
                field!(sgi, isenabler).get(index).unwrap().write(bit);
            } else {
                field!(controller.gicd, isenabler).get(index).unwrap().write(bit);
            }
            assert!(controller.get_interrupt_source_state(source).unwrap());
            assert!(!controller.get_interrupt_source_state(source ^ 1).unwrap());
            if source < 32 {
                let mut sgi = field!(controller.gicr, sgi);
                field!(sgi, isenabler).get(index).unwrap().write(0);
            } else {
                field!(controller.gicd, isenabler).get(index).unwrap().write(0);
            }
        }
    }

    #[test]
    fn test_gic_manager_trigger_registers() {
        let mut controller = test_controller(31);
        for source in [16, 31, 32, 47, 48, 1019] {
            let index = (source / 16) as usize;
            let reserved_bit = 1 << (2 * (source % 16));
            if source < 32 {
                let mut sgi = field!(controller.gicr, sgi);
                field!(sgi, icfgr).get(index).unwrap().write(reserved_bit);
            } else {
                field!(controller.gicd, icfgr).get(index).unwrap().write(reserved_bit);
            }
            assert_eq!(controller.get_trigger_type(source).unwrap(), Trigger::Level);
            controller.set_trigger_type(source, Trigger::Edge).unwrap();
            assert_eq!(controller.get_trigger_type(source).unwrap(), Trigger::Edge);
            assert_eq!(controller.get_trigger_type(source ^ 1).unwrap(), Trigger::Level);
            controller.set_trigger_type(source, Trigger::Level).unwrap();
            assert_eq!(controller.get_trigger_type(source).unwrap(), Trigger::Level);
        }
    }

    #[test]
    fn test_gic_manager_enable_disable_direct_writes() {
        let mut controller = test_controller(31);
        for source in [0, 31, 32, 63, 1019] {
            let index = (source / 32) as usize;
            let bit = 1 << (source % 32);
            controller.enable_interrupt_source(source).unwrap();
            controller.disable_interrupt_source(source).unwrap();
            let (enabled, disabled) = if source < 32 {
                let sgi = field_shared!(controller.gicr, sgi);
                (
                    field_shared!(sgi, isenabler).get(index).unwrap().read(),
                    field_shared!(sgi, icenabler).get(index).unwrap().read(),
                )
            } else {
                (
                    field_shared!(controller.gicd, isenabler).get(index).unwrap().read(),
                    field_shared!(controller.gicd, icenabler).get(index).unwrap().read(),
                )
            };
            // Fake registers do not emulate write-one-to-clear behavior.
            assert_eq!(enabled, bit);
            assert_eq!(disabled, bit);
        }
    }

    #[test]
    fn test_gic_manager_source_boundaries() {
        for (it_lines, count) in [(0, 32), (1, 64), (31, 1020)] {
            let mut controller = test_controller(it_lines);
            assert_eq!(controller.max_int(), count);
            for source in [0, 15, 16, 31, count - 1] {
                assert_eq!(controller.source_to_intid(u64::from(source)).unwrap().raw_value(), source);
            }
            for source in [u64::from(count), 1020, 1023, 1056, 4096, 8192, u64::from(u32::MAX), u64::MAX] {
                assert_eq!(controller.source_to_intid(source), Err(EfiError::InvalidParameter));
                assert_eq!(controller.get_interrupt_source_state(source), Err(EfiError::InvalidParameter));
                assert_eq!(controller.get_trigger_type(source), Err(EfiError::InvalidParameter));
                assert_eq!(controller.enable_interrupt_source(source), Err(EfiError::InvalidParameter));
                assert_eq!(controller.disable_interrupt_source(source), Err(EfiError::InvalidParameter));
                assert_eq!(controller.set_trigger_type(source, Trigger::Edge), Err(EfiError::InvalidParameter));
                assert_eq!(controller.end_of_interrupt(source), Err(EfiError::InvalidParameter));
            }
        }
    }
}
