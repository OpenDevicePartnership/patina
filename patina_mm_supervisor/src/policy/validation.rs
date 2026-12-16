//! Firmware policy validation.
//!
//! Decides once, during initialization, whether the supervisor accepts the firmware policy blob
//! from the MM IPL (see [`security_policy_check`]). Also provides [`walk_page_table`], which
//! builds the memory policy from the page table.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use super::{
    InstructionDescriptorV1_0, IoDescriptorV1_0, MemDescriptorV1_0, MsrDescriptorV1_0, PolicyRootV1,
    RESOURCE_ATTR_COND_READ, RESOURCE_ATTR_COND_WRITE, RESOURCE_ATTR_EXECUTE, RESOURCE_ATTR_READ, RESOURCE_ATTR_WRITE,
    SaveStateCondition, SaveStateDescriptorV1_0, SecurePolicyDataV1_0, TYPE_INSTRUCTION, TYPE_IO, TYPE_MEM, TYPE_MSR,
    TYPE_SAVE_STATE, gate::PolicyGate,
};
use core::mem::size_of;

use patina::{MemoryRange, UEFI_PAGE_MASK};

use patina_paging::{MemoryAttributes, PagingType, x64::X64PageTable};

use crate::{
    error::MmSupervisorResult,
    intrinsics::{CR4_LA57, read_cr4},
    memory::SharedPagingAllocator,
    state::security_state,
};

/// Errors that can occur during policy validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PolicyValidationError {
    /// A reserved field contains non-zero data.
    InvalidReservedField {
        /// Policy type of the root or descriptor with the bad field.
        policy_type: u32,
        /// Index of the descriptor within its root, or of the root itself for a root field.
        entry_index: usize,
    },
    /// The same policy type appears in more than one root.
    DuplicatePolicyType {
        /// The repeated policy type.
        policy_type: u32,
    },
    /// The declared policy size does not match the size of the structures it contains.
    SizeMismatch {
        /// Size computed from the header, roots and descriptors.
        expected: usize,
        /// Size declared in the header.
        declared: usize,
    },
    /// A root has a policy type the supervisor does not recognize.
    UnrecognizedPolicyType {
        /// The unrecognized policy type.
        policy_type: u32,
    },
    /// The header sets flag or capability bits the supervisor does not recognize.
    UnrecognizedHeaderBits,
    /// A descriptor sets attribute bits its policy type does not support.
    UnsupportedAttribute {
        /// Policy type of the descriptor.
        policy_type: u32,
        /// Index of the descriptor within its root.
        entry_index: usize,
        /// The attribute bits the descriptor sets.
        attributes: u32,
    },
    /// A save state descriptor combines access conditions that cannot both hold.
    ConflictingCondition {
        /// Index of the descriptor within its root.
        entry_index: usize,
    },
    /// An I/O descriptor has a zero length or runs past the end of the 16-bit port space.
    InvalidIoRange {
        /// Index of the descriptor within its root.
        entry_index: usize,
    },
    /// The policy uses the legacy memory policy fields instead of a `TYPE_MEM` root.
    LegacyMemoryPolicyDetected,
}

impl core::error::Error for PolicyValidationError {}

impl core::fmt::Display for PolicyValidationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidReservedField { policy_type, entry_index } => {
                write!(f, "entry {entry_index} of policy type {policy_type} has a non-zero reserved field")
            }
            Self::DuplicatePolicyType { policy_type } => {
                write!(f, "policy type {policy_type} appears more than once")
            }
            Self::SizeMismatch { expected, declared } => {
                write!(f, "the policy declares a size of {declared} bytes, but {expected} bytes were scanned")
            }
            Self::UnrecognizedPolicyType { policy_type } => write!(f, "policy type {policy_type} is not recognized"),
            Self::UnrecognizedHeaderBits => write!(f, "the policy header sets bits the supervisor does not recognize"),
            Self::UnsupportedAttribute { policy_type, entry_index, attributes } => write!(
                f,
                "entry {entry_index} of policy type {policy_type} requests unsupported attributes 0x{attributes:x}"
            ),
            Self::ConflictingCondition { entry_index } => {
                write!(f, "save-state entry {entry_index} declares conflicting conditions")
            }
            Self::InvalidIoRange { entry_index } => {
                write!(f, "I/O entry {entry_index} has a zero length or runs past port 0xFFFF")
            }
            Self::LegacyMemoryPolicyDetected => {
                write!(f, "the policy uses the legacy memory policy format, which is not accepted")
            }
        }
    }
}

/// Checks that the supervisor accepts the policy a [`PolicyGate`] was built over.
///
/// Checks:
/// - The header's reserved, flags and capabilities fields are zero.
/// - Each policy type is recognized and appears at most once.
/// - Each root's reserved fields are zero.
/// - The I/O, memory, instruction and save state descriptors pass their own checks.
/// - The legacy memory policy count is zero.
/// - The declared size equals the size of the header, roots and descriptors.
///
/// The layout itself was already checked by [`PolicyGate::new`].
pub(crate) fn security_policy_check(gate: &PolicyGate) -> MmSupervisorResult<()> {
    let policy = gate.policy();
    let policy_ptr = gate.as_ptr();

    log::debug!("Security policy check entry...");

    if policy.reserved != 0 || policy.flags != 0 || policy.capabilities != 0 {
        return Err(PolicyValidationError::UnrecognizedHeaderBits.into());
    }

    let mut total_scanned_size = size_of::<SecurePolicyDataV1_0>();
    let mut type_flags: u64 = 0;

    for (root_index, root) in gate.policy_roots().iter().enumerate() {
        // A type too large for the bitmask cannot be a recognized type.
        let type_bit = 1u64
            .checked_shl(root.policy_type)
            .ok_or(PolicyValidationError::UnrecognizedPolicyType { policy_type: root.policy_type })?;

        if (type_flags & type_bit) != 0 {
            return Err(PolicyValidationError::DuplicatePolicyType { policy_type: root.policy_type }.into());
        }
        type_flags |= type_bit;

        if !root.has_valid_reserved() {
            return Err(PolicyValidationError::InvalidReservedField {
                policy_type: root.policy_type,
                entry_index: root_index,
            }
            .into());
        }

        match root.policy_type {
            TYPE_IO => {
                // SAFETY: `PolicyGate::new` checked that the descriptor array of every root in
                // its buffer is in bounds.
                unsafe { validate_io_policy(policy_ptr, root)? };
                total_scanned_size += (root.count as usize) * size_of::<IoDescriptorV1_0>();
            }
            TYPE_MEM => {
                // SAFETY: as above.
                unsafe { validate_mem_policy(policy_ptr, root)? };
                total_scanned_size += (root.count as usize) * size_of::<MemDescriptorV1_0>();
            }
            TYPE_MSR => {
                // MSR descriptors have no reserved fields.
                total_scanned_size += (root.count as usize) * size_of::<MsrDescriptorV1_0>();
            }
            TYPE_INSTRUCTION => {
                // SAFETY: as above.
                unsafe { validate_instruction_policy(policy_ptr, root)? };
                total_scanned_size += (root.count as usize) * size_of::<InstructionDescriptorV1_0>();
            }
            TYPE_SAVE_STATE => {
                // SAFETY: as above.
                unsafe { validate_save_state_policy(policy_ptr, root)? };
                total_scanned_size += (root.count as usize) * size_of::<SaveStateDescriptorV1_0>();
            }
            _ => {
                return Err(PolicyValidationError::UnrecognizedPolicyType { policy_type: root.policy_type }.into());
            }
        }

        total_scanned_size += size_of::<PolicyRootV1>();
    }

    if policy.memory_policy_count != 0 {
        return Err(PolicyValidationError::LegacyMemoryPolicyDetected.into());
    }

    if total_scanned_size != policy.size as usize {
        return Err(PolicyValidationError::SizeMismatch {
            expected: total_scanned_size,
            declared: policy.size as usize,
        }
        .into());
    }

    log::debug!("Security policy check passed.");
    Ok(())
}

/// Validates the I/O policy descriptors of `root`.
///
/// Checks:
/// - Every reserved field is zero.
/// - Every port range is non-empty and ends at or below port 0xFFFF.
///
/// ## Safety
///
/// `policy_base` must point to a valid policy buffer and `root` must be a policy root from that
/// buffer, so its descriptor offset and count describe an in-bounds, aligned array.
unsafe fn validate_io_policy(policy_base: *const u8, root: &PolicyRootV1) -> MmSupervisorResult<()> {
    // SAFETY: the caller guarantees `root` belongs to the valid policy buffer at
    // `policy_base`, so the descriptor slice is in bounds.
    let descriptors = unsafe { root.get_io_descriptors(policy_base) };

    for (index, desc) in descriptors.iter().enumerate() {
        if desc.reserved != 0 {
            return Err(PolicyValidationError::InvalidReservedField { policy_type: TYPE_IO, entry_index: index }.into());
        }
        let end = u32::from(desc.io_address) + u32::from(desc.length_or_width);
        if desc.length_or_width == 0 || end > u32::from(u16::MAX) + 1 {
            return Err(PolicyValidationError::InvalidIoRange { entry_index: index }.into());
        }
    }
    Ok(())
}

/// Validates the memory policy descriptors of `root`.
///
/// Checks:
/// - Every reserved field is zero.
///
/// ## Safety
///
/// `policy_base` must point to a valid policy buffer and `root` must be a policy root from that
/// buffer, so its descriptor offset and count describe an in-bounds, aligned array.
unsafe fn validate_mem_policy(policy_base: *const u8, root: &PolicyRootV1) -> MmSupervisorResult<()> {
    // SAFETY: the caller guarantees `root` belongs to the valid policy buffer at
    // `policy_base`, so the descriptor slice is in bounds.
    let descriptors = unsafe { root.get_mem_descriptors(policy_base) };

    for (index, desc) in descriptors.iter().enumerate() {
        if desc.reserved != 0 {
            return Err(
                PolicyValidationError::InvalidReservedField { policy_type: TYPE_MEM, entry_index: index }.into()
            );
        }
    }
    Ok(())
}

/// Validates the instruction policy descriptors of `root`.
///
/// Checks:
/// - Every reserved field is zero.
///
/// ## Safety
///
/// `policy_base` must point to a valid policy buffer and `root` must be a policy root from that
/// buffer, so its descriptor offset and count describe an in-bounds, aligned array.
unsafe fn validate_instruction_policy(policy_base: *const u8, root: &PolicyRootV1) -> MmSupervisorResult<()> {
    // SAFETY: the caller guarantees `root` belongs to the valid policy buffer at
    // `policy_base`, so the descriptor slice is in bounds.
    let descriptors = unsafe { root.get_instruction_descriptors(policy_base) };

    for (index, desc) in descriptors.iter().enumerate() {
        if desc.reserved != 0 {
            return Err(PolicyValidationError::InvalidReservedField {
                policy_type: TYPE_INSTRUCTION,
                entry_index: index,
            }
            .into());
        }
    }
    Ok(())
}

/// Validates the save state policy descriptors of `root`.
///
/// Checks:
/// - No descriptor grants write or conditional write access, since save state access is read-only.
/// - A descriptor carries the conditional read attribute exactly when it has an access condition.
/// - Every reserved field is zero.
///
/// ## Safety
///
/// `policy_base` must point to a valid policy buffer and `root` must be a policy root from that
/// buffer, so its descriptor offset and count describe an in-bounds, aligned array.
unsafe fn validate_save_state_policy(policy_base: *const u8, root: &PolicyRootV1) -> MmSupervisorResult<()> {
    // SAFETY: the caller guarantees `root` belongs to the valid policy buffer at
    // `policy_base`, so the descriptor slice is in bounds.
    let descriptors = unsafe { root.get_save_state_descriptors(policy_base) };

    for (index, desc) in descriptors.iter().enumerate() {
        if (desc.attributes & (RESOURCE_ATTR_WRITE | RESOURCE_ATTR_COND_WRITE)) != 0 {
            return Err(PolicyValidationError::UnsupportedAttribute {
                policy_type: TYPE_SAVE_STATE,
                entry_index: index,
                attributes: desc.attributes,
            }
            .into());
        }

        // The gate matches a conditional read only against a trap condition, never
        // `Unconditional`, so a conditional read without a condition would match nothing.
        let is_cond_read = (desc.attributes & RESOURCE_ATTR_COND_READ) != 0;
        let is_unconditional = desc.access_condition == SaveStateCondition::Unconditional as u32;
        if is_cond_read == is_unconditional {
            return Err(PolicyValidationError::ConflictingCondition { entry_index: index }.into());
        }

        if desc.reserved != 0 {
            return Err(PolicyValidationError::InvalidReservedField {
                policy_type: TYPE_SAVE_STATE,
                entry_index: index,
            }
            .into());
        }
    }
    Ok(())
}

/// Collects memory policy descriptors while walking the page table.
struct MemoryPolicyBuilder {
    /// Region of the descriptor being built, and its attributes.
    current: Option<(MemoryRange, u32)>,
    /// Maximum number of descriptors the buffer holds.
    max_count: usize,
    /// Descriptor buffer.
    buffer_ptr: *mut MemDescriptorV1_0,
    /// Number of descriptors written to the buffer.
    count: usize,
}

impl MemoryPolicyBuilder {
    /// Creates a memory policy builder that writes into `buffer_ptr`.
    ///
    /// ## Safety
    ///
    /// `buffer_ptr` must point to a writable buffer with space for at least `max_count`
    /// descriptors.
    pub unsafe fn new(buffer_ptr: *mut MemDescriptorV1_0, max_count: usize) -> Self {
        Self { current: None, max_count, buffer_ptr, count: 0 }
    }

    /// Adds a memory region to the policy.
    ///
    /// A region that starts where the current one ends, with the same attributes, is coalesced
    /// into it. Returns `Err(())` if the descriptor buffer is full.
    pub fn add_region(&mut self, range: MemoryRange, attributes: u32) -> Result<(), ()> {
        if let Some((current, current_attributes)) = &mut self.current
            && *current_attributes == attributes
            && current.end() == range.base()
            && let Ok(merged) = current.union(&range)
        {
            *current = merged;
            return Ok(());
        }

        self.flush_current()?;
        self.current = Some((range, attributes));
        Ok(())
    }

    /// Writes the pending descriptor to the buffer. Returns `Err(())` if the buffer is full.
    fn flush_current(&mut self) -> Result<(), ()> {
        if let Some((range, mem_attributes)) = self.current.take() {
            if self.count >= self.max_count {
                log::error!("Memory policy buffer is full at {} descriptor(s); cannot record {range}", self.max_count);
                return Err(());
            }

            let desc =
                MemDescriptorV1_0 { base_address: range.base(), size: range.size(), mem_attributes, reserved: 0 };

            // SAFETY: `count < max_count` (checked above), and `new` requires the buffer to hold
            // `max_count` descriptors.
            unsafe {
                *self.buffer_ptr.add(self.count) = desc;
            }
            self.count += 1;
        }
        Ok(())
    }

    /// Writes the pending descriptor and returns the descriptor count. Returns `Err(())` if the
    /// buffer is full.
    pub fn finish(mut self) -> Result<usize, ()> {
        self.flush_current()?;
        Ok(self.count)
    }
}

/// Converts effective page-table memory attributes to policy R/W/X attributes.
///
/// The attributes are the effective ones of a present leaf, so read is always granted, write
/// unless read-only, and execute unless execute-protected.
fn mem_attrs_to_policy_attrs(attributes: MemoryAttributes) -> u32 {
    let mut attrs = RESOURCE_ATTR_READ;

    if !attributes.contains(MemoryAttributes::ReadOnly) {
        attrs |= RESOURCE_ATTR_WRITE;
    }

    if !attributes.contains(MemoryAttributes::ExecuteProtect) {
        attrs |= RESOURCE_ATTR_EXECUTE;
    }

    attrs
}

/// Errors that can occur during page table walking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageTableWalkError {
    /// Buffer is full, cannot add more descriptors.
    BufferFull,
    /// The CR3 value or the descriptor buffer is null, or the root table cannot be opened.
    InvalidCr3,
    /// The page table reported a mapped region that is empty or runs past the end of the address
    /// space.
    InvalidRegion {
        /// Base address of the region.
        base: u64,
        /// Size of the region in bytes.
        size: u64,
    },
}

impl core::error::Error for PageTableWalkError {}

impl core::fmt::Display for PageTableWalkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BufferFull => write!(f, "the descriptor buffer is full, the walk cannot continue"),
            Self::InvalidCr3 => {
                write!(f, "the CR3 value or the descriptor buffer is null, so no page table can be walked")
            }
            Self::InvalidRegion { base, size } => {
                write!(f, "the page table maps an invalid region at 0x{base:x} (size 0x{size:x})")
            }
        }
    }
}

/// Callback that returns `true` if a range is fully inside MMRAM.
pub(super) type IsInsideMmramFn = fn(&MemoryRange) -> bool;

/// Walks the page table at `cr3`, 4-level or 5-level as CR4.LA57 selects, writes a memory policy
/// descriptor with the effective R/W/X attributes of each mapped region, and returns the count.
///
/// Adjacent regions with the same attributes are merged, and regions fully inside MMRAM are
/// skipped.
///
/// ## Errors
///
/// Returns `InvalidCr3` for a null `cr3` or `buffer` or a root table that cannot be opened,
/// `InvalidRegion` for an invalid mapped region, and `BufferFull` when more than `max_count`
/// descriptors are needed.
///
/// ## Safety
///
/// `cr3` must point to a valid root table for the active paging mode that does not change during
/// the walk, and `buffer` must have space for `max_count` descriptors.
pub(crate) unsafe fn walk_page_table(
    cr3: u64,
    buffer: *mut MemDescriptorV1_0,
    max_count: usize,
    is_inside_mmram: IsInsideMmramFn,
) -> MmSupervisorResult<usize> {
    if cr3 == 0 || buffer.is_null() {
        return Err(PageTableWalkError::InvalidCr3.into());
    }

    // The walk only reads entries, so the allocator is never called.
    let base = cr3 & !(UEFI_PAGE_MASK as u64);
    let paging_type = if read_cr4() & CR4_LA57 != 0 { PagingType::Paging5Level } else { PagingType::Paging4Level };
    let allocator = SharedPagingAllocator::new(security_state().paging_allocator());
    // SAFETY: the caller guarantees a valid, stable root table at `cr3`.
    let page_table = unsafe { X64PageTable::from_existing(base, allocator, paging_type) }
        .map_err(|_| PageTableWalkError::InvalidCr3)?;

    // SAFETY: the caller guarantees `buffer` holds `max_count` descriptors.
    let mut builder = unsafe { MemoryPolicyBuilder::new(buffer, max_count) };

    for region in page_table.iter_mapped_regions(None) {
        let range = MemoryRange::new(region.pa, region.size)
            .map_err(|_| PageTableWalkError::InvalidRegion { base: region.pa, size: region.size })?;

        if is_inside_mmram(&range) {
            continue;
        }

        let attrs = mem_attrs_to_policy_attrs(region.attributes);
        builder.add_region(range, attrs).map_err(|()| PageTableWalkError::BufferFull)?;
    }

    builder.finish().map_err(|()| PageTableWalkError::BufferFull.into())
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::super::test_support::{Descriptors, PolicyBuilder, TestPageTable, full_policy, mem, save_state};
    use super::super::{
        ACCESS_ATTR_ALLOW, ACCESS_ATTR_DENY, RESOURCE_ATTR_STRICT_WIDTH, SaveStateField, TYPE_SAVE_STATE,
    };
    use super::*;

    #[test]
    fn test_policy_validation_errors_render_each_variant_distinctly() {
        // A rejected blob stops initialization, so the message is what a platform owner has to
        // work from. Each variant carries the identifiers needed to find the offending entry.
        let cases = [
            (
                PolicyValidationError::InvalidReservedField { policy_type: TYPE_MEM, entry_index: 3 },
                "entry 3 of policy type 1 has a non-zero reserved field",
            ),
            (
                PolicyValidationError::DuplicatePolicyType { policy_type: TYPE_IO },
                "policy type 2 appears more than once",
            ),
            (
                PolicyValidationError::SizeMismatch { expected: 64, declared: 32 },
                "the policy declares a size of 32 bytes, but 64 bytes were scanned",
            ),
            (PolicyValidationError::UnrecognizedPolicyType { policy_type: 99 }, "policy type 99 is not recognized"),
            (
                PolicyValidationError::UnrecognizedHeaderBits,
                "the policy header sets bits the supervisor does not recognize",
            ),
            (
                PolicyValidationError::UnsupportedAttribute { policy_type: TYPE_MSR, entry_index: 1, attributes: 0x40 },
                "entry 1 of policy type 3 requests unsupported attributes 0x40",
            ),
            (
                PolicyValidationError::ConflictingCondition { entry_index: 7 },
                "save-state entry 7 declares conflicting conditions",
            ),
            (
                PolicyValidationError::InvalidIoRange { entry_index: 2 },
                "I/O entry 2 has a zero length or runs past port 0xFFFF",
            ),
            (
                PolicyValidationError::LegacyMemoryPolicyDetected,
                "the policy uses the legacy memory policy format, which is not accepted",
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(format!("{error}"), expected);
        }

        // The entry index is part of the message, so two entries failing the same way stay
        // distinguishable in the log.
        assert_ne!(
            format!("{}", PolicyValidationError::ConflictingCondition { entry_index: 1 }),
            format!("{}", PolicyValidationError::ConflictingCondition { entry_index: 2 })
        );
    }

    #[test]
    fn test_page_table_walk_errors_render_each_variant_distinctly() {
        // Each variant aborts a snapshot, and the caller logs the message to say which one it
        // was: a buffer the platform sized too small, a CR3 that was never loaded, or a page
        // table that maps an invalid region.
        let cases = [
            (PageTableWalkError::BufferFull, "the descriptor buffer is full, the walk cannot continue"),
            (
                PageTableWalkError::InvalidCr3,
                "the CR3 value or the descriptor buffer is null, so no page table can be walked",
            ),
            (
                PageTableWalkError::InvalidRegion { base: 0x1000, size: 0 },
                "the page table maps an invalid region at 0x1000 (size 0x0)",
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(format!("{error}"), expected);
        }

        assert_ne!(format!("{}", PageTableWalkError::BufferFull), format!("{}", PageTableWalkError::InvalidCr3));
    }

    #[test]
    fn test_security_policy_check_accepts_a_conforming_policy() {
        let policy = full_policy().build();
        assert_eq!(security_policy_check(&policy.gate()), Ok(()));
    }

    #[test]
    fn test_security_policy_check_rejects_unrecognized_header_bits() {
        let dirty_flags = PolicyBuilder::new().flags(1).build();
        assert_eq!(
            security_policy_check(&dirty_flags.gate()),
            Err(PolicyValidationError::UnrecognizedHeaderBits.into())
        );
    }

    #[test]
    fn test_security_policy_check_rejects_malformed_roots() {
        let duplicate = PolicyBuilder::new()
            .root(ACCESS_ATTR_ALLOW, Descriptors::Msr(vec![]))
            .root(ACCESS_ATTR_ALLOW, Descriptors::Msr(vec![]))
            .build();
        assert_eq!(
            security_policy_check(&duplicate.gate()),
            Err(PolicyValidationError::DuplicatePolicyType { policy_type: TYPE_MSR }.into())
        );

        let dirty_reserved =
            PolicyBuilder::new().root(ACCESS_ATTR_ALLOW, Descriptors::Msr(vec![])).root_reserved([0, 0, 7]).build();
        assert_eq!(
            security_policy_check(&dirty_reserved.gate()),
            Err(PolicyValidationError::InvalidReservedField { policy_type: TYPE_MSR, entry_index: 0 }.into())
        );

        // A root of an unrecognized type never reaches this check: `PolicyGate::new` refuses it
        // (`test_gate_rejects_a_root_of_an_unrecognized_type`).
    }

    #[test]
    fn test_security_policy_check_rejects_legacy_and_mismatched_sizes() {
        let legacy = PolicyBuilder::new().memory_policy_count(1).build();
        assert_eq!(
            security_policy_check(&legacy.gate()),
            Err(PolicyValidationError::LegacyMemoryPolicyDetected.into())
        );

        // A header that undercounts its roots keeps every offset in bounds, so the gate accepts
        // it, but it leaves the trailing root unaccounted for in the final tally.
        let undercounted = PolicyBuilder::new()
            .root(ACCESS_ATTR_ALLOW, Descriptors::Msr(vec![]))
            .root(ACCESS_ATTR_ALLOW, Descriptors::Io(vec![]))
            .declared_root_count(1)
            .build();
        assert_eq!(
            security_policy_check(&undercounted.gate()),
            Err(PolicyValidationError::SizeMismatch { expected: 64, declared: 88 }.into())
        );
    }

    #[test]
    fn test_security_policy_check_rejects_an_io_range_the_port_space_cannot_hold() {
        let io = |io_address, length_or_width| IoDescriptorV1_0 {
            io_address,
            length_or_width,
            attributes: RESOURCE_ATTR_READ as u16,
            reserved: 0,
        };

        // A range that ends exactly at the top of the port space is valid.
        let last_port = PolicyBuilder::new().root(ACCESS_ATTR_ALLOW, Descriptors::Io(vec![io(0xFFFF, 1)])).build();
        assert_eq!(security_policy_check(&last_port.gate()), Ok(()));

        for bad in [io(0x60, 0), io(0xFFFF, 2), io(0xFF00, u16::MAX)] {
            let policy = PolicyBuilder::new().root(ACCESS_ATTR_ALLOW, Descriptors::Io(vec![io(0x60, 1), bad])).build();
            assert_eq!(
                security_policy_check(&policy.gate()),
                Err(PolicyValidationError::InvalidIoRange { entry_index: 1 }.into())
            );
        }
    }

    #[test]
    fn test_security_policy_check_rejects_dirty_descriptor_reserved_fields() {
        let cases: [(Descriptors, u32); 3] = [
            (
                Descriptors::Io(vec![IoDescriptorV1_0 {
                    io_address: 0x60,
                    length_or_width: 1,
                    attributes: RESOURCE_ATTR_READ as u16,
                    reserved: 1,
                }]),
                TYPE_IO,
            ),
            (
                Descriptors::Mem(vec![MemDescriptorV1_0 {
                    base_address: 0x1000,
                    size: 0x1000,
                    mem_attributes: RESOURCE_ATTR_READ,
                    reserved: 1,
                }]),
                TYPE_MEM,
            ),
            (
                Descriptors::Instruction(vec![InstructionDescriptorV1_0 {
                    instruction_index: 0,
                    attributes: RESOURCE_ATTR_EXECUTE as u16,
                    reserved: 1,
                }]),
                TYPE_INSTRUCTION,
            ),
        ];

        for (descriptors, policy_type) in cases {
            let policy = PolicyBuilder::new().root(ACCESS_ATTR_ALLOW, descriptors).build();
            assert_eq!(
                security_policy_check(&policy.gate()),
                Err(PolicyValidationError::InvalidReservedField { policy_type, entry_index: 0 }.into())
            );
        }
    }

    #[test]
    fn test_security_policy_check_rejects_invalid_save_state_descriptors() {
        // Save state policy is read-only; any write attribute is unsupported.
        let writable = PolicyBuilder::new()
            .root(
                ACCESS_ATTR_ALLOW,
                Descriptors::SaveState(vec![save_state(
                    SaveStateField::Rax,
                    RESOURCE_ATTR_WRITE,
                    SaveStateCondition::Unconditional,
                )]),
            )
            .build();
        assert_eq!(
            security_policy_check(&writable.gate()),
            Err(PolicyValidationError::UnsupportedAttribute {
                policy_type: TYPE_SAVE_STATE,
                entry_index: 0,
                attributes: RESOURCE_ATTR_WRITE
            }
            .into())
        );

        // A condition without the conditional-read attribute is contradictory.
        let conflicting = PolicyBuilder::new()
            .root(
                ACCESS_ATTR_ALLOW,
                Descriptors::SaveState(vec![save_state(
                    SaveStateField::Rax,
                    RESOURCE_ATTR_READ,
                    SaveStateCondition::IoRead,
                )]),
            )
            .build();
        assert_eq!(
            security_policy_check(&conflicting.gate()),
            Err(PolicyValidationError::ConflictingCondition { entry_index: 0 }.into())
        );

        // So is a conditional read without a condition, with or without the plain read
        // attribute. The gate never matches it, so a deny entry like this would deny nothing.
        for attributes in [RESOURCE_ATTR_COND_READ, RESOURCE_ATTR_READ | RESOURCE_ATTR_COND_READ] {
            let unconditional = PolicyBuilder::new()
                .root(
                    ACCESS_ATTR_DENY,
                    Descriptors::SaveState(vec![save_state(
                        SaveStateField::Rax,
                        attributes,
                        SaveStateCondition::Unconditional,
                    )]),
                )
                .build();
            assert_eq!(
                security_policy_check(&unconditional.gate()),
                Err(PolicyValidationError::ConflictingCondition { entry_index: 0 }.into()),
                "attributes 0x{attributes:x}"
            );
        }

        let dirty_reserved = PolicyBuilder::new()
            .root(
                ACCESS_ATTR_ALLOW,
                Descriptors::SaveState(vec![SaveStateDescriptorV1_0 {
                    map_field: 0,
                    attributes: RESOURCE_ATTR_READ,
                    access_condition: 0,
                    reserved: 1,
                }]),
            )
            .build();
        assert_eq!(
            security_policy_check(&dirty_reserved.gate()),
            Err(PolicyValidationError::InvalidReservedField { policy_type: TYPE_SAVE_STATE, entry_index: 0 }.into())
        );
    }

    #[test]
    fn test_mem_attrs_to_policy_attrs() {
        assert_eq!(
            mem_attrs_to_policy_attrs(MemoryAttributes::empty()),
            RESOURCE_ATTR_READ | RESOURCE_ATTR_WRITE | RESOURCE_ATTR_EXECUTE
        );
        assert_eq!(mem_attrs_to_policy_attrs(MemoryAttributes::ReadOnly), RESOURCE_ATTR_READ | RESOURCE_ATTR_EXECUTE);
        assert_eq!(
            mem_attrs_to_policy_attrs(MemoryAttributes::ExecuteProtect),
            RESOURCE_ATTR_READ | RESOURCE_ATTR_WRITE
        );
        assert_eq!(
            mem_attrs_to_policy_attrs(MemoryAttributes::ReadOnly | MemoryAttributes::ExecuteProtect),
            RESOURCE_ATTR_READ
        );
    }

    #[test]
    fn test_memory_policy_builder_coalesces_adjacent_regions() {
        let mut buffer = [MemDescriptorV1_0::default(); 4];
        // SAFETY: `buffer` holds 4 descriptors and outlives the builder.
        let mut builder = unsafe { MemoryPolicyBuilder::new(buffer.as_mut_ptr(), buffer.len()) };

        assert_eq!(builder.add_region(MemoryRange::new(0x1000, 0x1000).unwrap(), RESOURCE_ATTR_READ), Ok(()));
        // Adjacent with identical attributes: merged into the pending descriptor.
        assert_eq!(builder.add_region(MemoryRange::new(0x2000, 0x1000).unwrap(), RESOURCE_ATTR_READ), Ok(()));
        // Adjacent but different attributes: starts a new descriptor.
        assert_eq!(builder.add_region(MemoryRange::new(0x3000, 0x1000).unwrap(), RESOURCE_ATTR_WRITE), Ok(()));
        // Same attributes but a gap: also starts a new descriptor.
        assert_eq!(builder.add_region(MemoryRange::new(0x9000, 0x1000).unwrap(), RESOURCE_ATTR_WRITE), Ok(()));

        assert_eq!(builder.finish(), Ok(3));
        assert_eq!(buffer[0], mem(0x1000, 0x2000, RESOURCE_ATTR_READ));
        assert_eq!(buffer[1], mem(0x3000, 0x1000, RESOURCE_ATTR_WRITE));
        assert_eq!(buffer[2], mem(0x9000, 0x1000, RESOURCE_ATTR_WRITE));
    }

    #[test]
    fn test_memory_policy_builder_reports_a_full_buffer() {
        let mut buffer = [MemDescriptorV1_0::default(); 1];
        // SAFETY: `buffer` holds 1 descriptor and outlives the builder.
        let mut builder = unsafe { MemoryPolicyBuilder::new(buffer.as_mut_ptr(), buffer.len()) };

        assert_eq!(builder.add_region(MemoryRange::new(0x1000, 0x1000).unwrap(), RESOURCE_ATTR_READ), Ok(()));
        // Flushing the first descriptor succeeds; the second has nowhere to go.
        assert_eq!(builder.add_region(MemoryRange::new(0x5000, 0x1000).unwrap(), RESOURCE_ATTR_READ), Ok(()));
        assert_eq!(builder.add_region(MemoryRange::new(0x9000, 0x1000).unwrap(), RESOURCE_ATTR_READ), Err(()));
    }

    #[test]
    fn test_memory_policy_builder_finish_is_empty_without_regions() {
        let mut buffer = [MemDescriptorV1_0::default(); 1];
        // SAFETY: `buffer` holds 1 descriptor and outlives the builder.
        let builder = unsafe { MemoryPolicyBuilder::new(buffer.as_mut_ptr(), buffer.len()) };
        assert_eq!(builder.finish(), Ok(0));
    }

    #[test]
    fn test_walk_page_table_rejects_a_missing_page_table_or_buffer() {
        let mut buffer = [MemDescriptorV1_0::default(); 1];

        // SAFETY: both calls bail out on the argument check before dereferencing anything.
        unsafe {
            assert_eq!(
                walk_page_table(0, buffer.as_mut_ptr(), buffer.len(), |_| false),
                Err(PageTableWalkError::InvalidCr3.into())
            );
            assert_eq!(
                walk_page_table(0x1000, core::ptr::null_mut(), 1, |_| false),
                Err(PageTableWalkError::InvalidCr3.into())
            );
        }
    }

    /// Ranges the walk tests below treat as MMRAM.
    fn inside_test_mmram(range: &MemoryRange) -> bool {
        range.base() >= 0x40_0000 && range.end() <= 0x40_1000
    }

    /// A page table with four mappings, one of them inside [`inside_test_mmram`].
    fn walk_test_page_table() -> TestPageTable {
        TestPageTable::new(&[
            (0x10_0000, 0x3000, MemoryAttributes::ExecuteProtect),
            (0x10_3000, 0x1000, MemoryAttributes::ReadOnly),
            (0x40_0000, 0x1000, MemoryAttributes::ReadOnly | MemoryAttributes::ExecuteProtect),
            (0x50_0000, 0x1000, MemoryAttributes::empty()),
        ])
    }

    #[test]
    fn test_walk_page_table_records_each_mapping_outside_mmram() {
        let table = walk_test_page_table();
        let mut buffer = [MemDescriptorV1_0::default(); 4];

        // SAFETY: `table` is a live 4-level table and `buffer` holds 4 descriptors.
        let count = unsafe { walk_page_table(table.cr3(), buffer.as_mut_ptr(), buffer.len(), inside_test_mmram) };

        // The three pages at 0x10_0000 merge into one descriptor, the read-only page next to them
        // starts a new one, and the MMRAM page is left out of the policy.
        assert_eq!(count, Ok(3));
        assert_eq!(
            buffer[..3],
            [
                mem(0x10_0000, 0x3000, RESOURCE_ATTR_READ | RESOURCE_ATTR_WRITE),
                mem(0x10_3000, 0x1000, RESOURCE_ATTR_READ | RESOURCE_ATTR_EXECUTE),
                mem(0x50_0000, 0x1000, RESOURCE_ATTR_READ | RESOURCE_ATTR_WRITE | RESOURCE_ATTR_EXECUTE),
            ]
        );

        // Without an MMRAM range the same page is reported with its effective attributes.
        let mut all = [MemDescriptorV1_0::default(); 4];
        // SAFETY: as above, with a buffer of 4 descriptors.
        assert_eq!(unsafe { walk_page_table(table.cr3(), all.as_mut_ptr(), all.len(), |_| false) }, Ok(4));
        assert_eq!(all[2], mem(0x40_0000, 0x1000, RESOURCE_ATTR_READ));
    }

    #[test]
    fn test_walk_page_table_ignores_the_cr3_flag_bits() {
        let table = walk_test_page_table();
        let mut plain = [MemDescriptorV1_0::default(); 4];
        let mut flagged = [MemDescriptorV1_0::default(); 4];

        // CR3 carries PWT, PCD and PCID bits below the table address, which must not move the
        // root the walk starts from.
        // SAFETY: both calls walk the live table at `table.cr3()` into 4-descriptor buffers.
        let (plain_count, flagged_count) = unsafe {
            (
                walk_page_table(table.cr3(), plain.as_mut_ptr(), plain.len(), inside_test_mmram),
                walk_page_table(table.cr3() | 0x18, flagged.as_mut_ptr(), flagged.len(), inside_test_mmram),
            )
        };
        assert_eq!(plain_count, Ok(3));
        assert_eq!(flagged_count, plain_count);
        assert_eq!(flagged, plain);
    }

    #[test]
    fn test_walk_page_table_reports_a_full_buffer() {
        let table = walk_test_page_table();

        // Exactly enough room for the three descriptors succeeds.
        let mut exact = [MemDescriptorV1_0::default(); 3];
        // SAFETY: `table` is a live 4-level table and `exact` holds 3 descriptors.
        assert_eq!(unsafe { walk_page_table(table.cr3(), exact.as_mut_ptr(), exact.len(), inside_test_mmram) }, Ok(3));

        // Less room fails, whether the overflow happens mid-walk or at the final flush.
        for max_count in [1, 2] {
            let mut short = [MemDescriptorV1_0::default(); 2];
            assert_eq!(
                // SAFETY: `table` is a live 4-level table and `short` holds at least `max_count`
                // descriptors.
                unsafe { walk_page_table(table.cr3(), short.as_mut_ptr(), max_count, inside_test_mmram) },
                Err(PageTableWalkError::BufferFull.into()),
                "max_count {max_count}"
            );
        }
    }

    #[test]
    fn test_policy_check_errors_are_comparable() {
        assert_ne!(PolicyValidationError::LegacyMemoryPolicyDetected, PolicyValidationError::UnrecognizedHeaderBits);
        assert_eq!(RESOURCE_ATTR_STRICT_WIDTH, 0x08);
    }
}
