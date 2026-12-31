//! UEFI Memory Map Utilities
//!
//! Utilities for working with UEFI memory maps.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use alloc::collections::BTreeMap;

use crate::base::{SIZE_1MB, UEFI_PAGE_SIZE};
use crate::standard::efi;
use crate::{MemoryRange, MemoryRangeError, PageAlignedMemoryRange};

/// Prints detailed information about a UEFI memory map from a collection of memory descriptors.
///
/// This function logs detailed information about each memory descriptor in the provided
/// including type, base address, number of pages, size, and attributes.
///
/// It also provides a summary of memory by type.
///
/// # Arguments
///
/// * `descriptors` - A slice of UEFI memory descriptors to analyze and print
///
/// # Example
///
/// ```rust,no_run
/// use patina::uefi::memory_map;
/// use patina::standard::efi;
///
/// let descriptors: Vec<efi::MemoryDescriptor> = vec![]; // Get from get_memory_map()
/// memory_map::print_details(&descriptors);
/// ```
#[cfg_attr(coverage, coverage(off))]
pub fn print_details(descriptors: &[efi::MemoryDescriptor]) {
    log::info!(target: "memory_map_test", "\n");
    log::info!(target: "memory_map_test", "UEFI Memory Map ({} descriptors):", descriptors.len());
    log::info!(target: "memory_map_test", "====================");

    let mut total_memory = 0u64;
    let mut type_counts: BTreeMap<u32, (usize, u64)> = BTreeMap::new();

    log::info!(target: "memory_map_test", "\n");
    log::info!(target: "memory_map_test", "All Descriptors Returned:");
    for (i, desc) in descriptors.iter().enumerate() {
        let size_mb = (desc.number_of_pages * UEFI_PAGE_SIZE as u64) / SIZE_1MB as u64;
        let size_bytes = desc.number_of_pages * UEFI_PAGE_SIZE as u64;

        log::info!(
            target: "memory_map_test",
            "  [{:2}] Type: {:2} | Base: 0x{:016X} | Pages: {:8} | Size: {:4} MB | Attr: 0x{:X}",
            i, desc.r#type, desc.physical_start, desc.number_of_pages, size_mb, desc.attribute
        );

        total_memory += size_bytes;

        let entry = type_counts.entry(desc.r#type).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += size_bytes;
    }

    log::info!(target: "memory_map_test", "\n");
    log::info!(target: "memory_map_test", "Memory Summary by Type:");
    log::info!(target: "memory_map_test", "  Total Memory: {} MB", total_memory / SIZE_1MB as u64);
    for (mem_type, (count, bytes)) in &type_counts {
        let type_name = match *mem_type {
            efi::RESERVED_MEMORY_TYPE => "Reserved",
            efi::LOADER_CODE => "Loader Code",
            efi::LOADER_DATA => "Loader Data",
            efi::BOOT_SERVICES_CODE => "Boot Services Code",
            efi::BOOT_SERVICES_DATA => "Boot Services Data",
            efi::RUNTIME_SERVICES_CODE => "Runtime Services Code",
            efi::RUNTIME_SERVICES_DATA => "Runtime Services Data",
            efi::CONVENTIONAL_MEMORY => "Conventional Memory",
            efi::UNUSABLE_MEMORY => "Unusable",
            efi::ACPI_RECLAIM_MEMORY => "ACPI Reclaim",
            efi::ACPI_MEMORY_NVS => "ACPI NVS",
            efi::MEMORY_MAPPED_IO => "MMIO",
            efi::MEMORY_MAPPED_IO_PORT_SPACE => "MMIO Port Space",
            efi::PAL_CODE => "PAL Code",
            efi::PERSISTENT_MEMORY => "Persistent Memory",
            _ => "Unknown",
        };
        log::info!(target: "memory_map_test", "  {:<25} [{:2}]: {:3} descriptors, {:8} MB", type_name, mem_type, count, bytes / SIZE_1MB as u64);
    }
    log::info!(target: "memory_map_test", "====================");
    log::info!(target: "memory_map_test", "\n");
}

impl TryFrom<&efi::MemoryDescriptor> for MemoryRange {
    type Error = MemoryRangeError;

    /// Converts the `number_of_pages` pages at `physical_start` that the descriptor covers.
    ///
    /// ## Errors
    ///
    /// [`MemoryRangeError::Empty`] if `number_of_pages` is zero; [`MemoryRangeError::Overflow`] if the pages extend
    /// past `u64::MAX`.
    ///
    /// ## Examples
    ///
    /// ```rust
    /// # use patina::{MemoryRange, standard::efi};
    /// let descriptor = efi::MemoryDescriptor {
    ///     r#type: efi::CONVENTIONAL_MEMORY,
    ///     physical_start: 0x1000,
    ///     virtual_start: 0,
    ///     number_of_pages: 2,
    ///     attribute: 0,
    /// };
    /// assert_eq!(MemoryRange::try_from(&descriptor), MemoryRange::new(0x1000, 0x2000));
    /// ```
    fn try_from(descriptor: &efi::MemoryDescriptor) -> Result<Self, Self::Error> {
        MemoryRange::from_pages(descriptor.physical_start, descriptor.number_of_pages)
    }
}

impl TryFrom<&efi::MemoryDescriptor> for PageAlignedMemoryRange {
    type Error = MemoryRangeError;

    /// Converts the pages the descriptor covers when they are page aligned.
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange`]'s conversion from an [`efi::MemoryDescriptor`], and
    /// [`MemoryRangeError::InvalidAlignment`] if `physical_start` or the size is not a multiple of [`UEFI_PAGE_SIZE`](crate::UEFI_PAGE_SIZE).
    ///
    /// ## Examples
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError, standard::efi};
    /// let descriptor = efi::MemoryDescriptor {
    ///     r#type: efi::CONVENTIONAL_MEMORY,
    ///     physical_start: 0x1000,
    ///     virtual_start: 0,
    ///     number_of_pages: 2,
    ///     attribute: 0,
    /// };
    /// let pages = PageAlignedMemoryRange::try_from(&descriptor)?;
    /// assert_eq!(pages.range(), MemoryRange::new(0x1000, 0x2000)?);
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    fn try_from(descriptor: &efi::MemoryDescriptor) -> Result<Self, Self::Error> {
        MemoryRange::try_from(descriptor).and_then(Self::try_from)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    fn descriptor(physical_start: u64, number_of_pages: u64) -> efi::MemoryDescriptor {
        efi::MemoryDescriptor {
            r#type: efi::CONVENTIONAL_MEMORY,
            physical_start,
            virtual_start: 0,
            number_of_pages,
            attribute: 0,
        }
    }

    #[test]
    fn test_memory_descriptor_try_into_memory_range() {
        assert_eq!(MemoryRange::try_from(&descriptor(0x4000, 3)), MemoryRange::new(0x4000, 0x3000));
        assert_eq!(MemoryRange::try_from(&descriptor(0x4000, 0)), Err(MemoryRangeError::Empty));
        assert_eq!(MemoryRange::try_from(&descriptor(u64::MAX - 0xFFF, 2)), Err(MemoryRangeError::Overflow));
    }

    #[test]
    fn test_memory_descriptor_try_into_page_aligned_memory_range() {
        let pages = PageAlignedMemoryRange::try_from(&descriptor(0x4000, 3)).unwrap();
        assert_eq!(pages.range(), MemoryRange::new(0x4000, 0x3000).unwrap());
        assert_eq!(PageAlignedMemoryRange::try_from(&descriptor(0x4800, 3)), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::try_from(&descriptor(0x4000, 0)), Err(MemoryRangeError::Empty));
    }
}
