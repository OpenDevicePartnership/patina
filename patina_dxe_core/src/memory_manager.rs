//! DXE Core Memory Manager
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::boxed::Box;
use patina::standard::efi;
use patina::{
    MemoryRange, PageAlignedMemoryRange, UEFI_PAGE_SIZE,
    component::service::{
        IntoService, Service,
        memory::{
            AccessType, AllocationOptions, CachingType, MemoryError, MemoryManager, PageAllocation,
            PageAllocationStrategy,
        },
    },
    error::EfiError,
    uefi::memory::EfiMemoryType,
};
use patina_test::{patina_test, u_assert, u_assert_eq};

use crate::{
    GCD,
    allocator::{core_allocate_pages, core_free_pages},
    dxe_services, gcd,
};

/// Structure for wrapper rust allocator APIs.
#[derive(IntoService)]
#[service(dyn MemoryManager)]
pub(crate) struct CoreMemoryManager;

impl MemoryManager for CoreMemoryManager {
    fn allocate_pages(&self, page_count: usize, options: AllocationOptions) -> Result<PageAllocation, MemoryError> {
        allow_allocations_for_type(options.memory_type())?;
        let mut address: efi::PhysicalAddress = 0;
        let alignment = options.alignment();

        if !alignment.is_power_of_two() {
            return Err(MemoryError::InvalidAlignment);
        }

        // Pages are always page aligned, so any power of two alignment below the page size is satisfied by it.
        let alignment = alignment.max(UEFI_PAGE_SIZE);

        let alloc_type = match options.strategy() {
            PageAllocationStrategy::Any => efi::ALLOCATE_ANY_PAGES,
            PageAllocationStrategy::Address(requested_address) => {
                if requested_address % alignment != 0 {
                    return Err(MemoryError::UnalignedAddress);
                }

                address = requested_address as efi::PhysicalAddress;
                efi::ALLOCATE_ADDRESS
            }
            PageAllocationStrategy::MaxAddress(max_address) => {
                address = max_address as efi::PhysicalAddress;
                efi::ALLOCATE_MAX_ADDRESS
            }
        };

        match core_allocate_pages(alloc_type, options.memory_type().into(), page_count, address, Some(alignment)) {
            Ok(address) => {
                // SAFETY: address/page_count come from a successful core_allocate_pages call.
                let allocation = unsafe {
                    PageAllocation::new(address as usize, page_count, &CoreMemoryManager)
                        .map_err(|_| MemoryError::InternalError)?
                };
                Ok(allocation)
            }
            Err(EfiError::OutOfResources) => Err(MemoryError::NoAvailableMemory),
            Err(_) => Err(MemoryError::InternalError),
        }
    }

    /// Frees the block of pages at the given address of the given size.
    ///
    /// ## Safety
    /// Caller must ensure that the given address corresponds to a valid block of pages that was allocated with
    /// [`Self::allocate_pages`].
    unsafe fn free_pages(&self, address: usize, page_count: usize) -> Result<(), MemoryError> {
        // SAFETY: The caller must ensure that the provided address is valid.
        let result = unsafe { core_free_pages(address as efi::PhysicalAddress, page_count) };
        match result {
            Ok(()) => Ok(()),
            Err(EfiError::NotFound) => Err(MemoryError::InvalidAddress),
            Err(_) => Err(MemoryError::InternalError),
        }
    }

    // Coverage is turned off since this is a simple wrapper function that would necessitate
    // complex mocking to test.
    #[cfg_attr(coverage, coverage(off))]
    fn get_allocator(&self, memory_type: EfiMemoryType) -> Result<&'static dyn core::alloc::Allocator, MemoryError> {
        let allocator =
            crate::allocator::core_get_allocator(memory_type.into()).map_err(|_| MemoryError::UnsupportedMemoryType)?;
        Ok(allocator as &dyn core::alloc::Allocator)
    }

    /// # Safety
    ///
    /// Changing the attributes of a page of memory can result in undefined behavior
    /// if the attributes are not correct for the memory usage. The caller is responsible
    /// for understanding the use of the memory and verifying that all current and
    /// future accesses of the memory align to the attributes configured.
    unsafe fn set_page_attributes(
        &self,
        address: usize,
        page_count: usize,
        access: AccessType,
        caching: Option<CachingType>,
    ) -> Result<(), MemoryError> {
        let range = PageAlignedMemoryRange::from_pages(address as u64, page_count as u64)?;

        let access_attributes = match access {
            AccessType::NoAccess => efi::MEMORY_RP,
            AccessType::ReadOnly => efi::MEMORY_RO | efi::MEMORY_XP,
            AccessType::ReadWrite => efi::MEMORY_XP,
            AccessType::ReadExecute => efi::MEMORY_RO,
            AccessType::ReadWriteExecute => return Err(MemoryError::UnsupportedAttributes),
        };

        let cache_attributes = match caching {
            Some(CachingType::Uncached) => Some(efi::MEMORY_UC),
            Some(CachingType::WriteBack) => Some(efi::MEMORY_WB),
            Some(CachingType::WriteCombining) => Some(efi::MEMORY_WC),
            Some(CachingType::WriteThrough) => Some(efi::MEMORY_WT),
            Some(CachingType::WriteProtect) => return Err(MemoryError::UnsupportedAttributes),
            None => None,
        };

        for desc_result in GCD.iter(range) {
            let desc = desc_result.map_err(|_| MemoryError::InternalError)?;
            let Ok(desc_range) = MemoryRange::try_from(&desc) else {
                continue;
            };
            let Ok(current_range) = desc_range.intersection(&range.into()) else {
                continue;
            };

            // Always clear all access attributes and set the requested ones.
            let mut new_attributes = desc.attributes & !efi::MEMORY_ACCESS_MASK;
            new_attributes |= access_attributes;

            // If no cache attributes were requested, leave them unchanged.
            if let Some(cache_attributes) = cache_attributes {
                new_attributes &= !efi::CACHE_ATTRIBUTE_MASK;
                new_attributes |= cache_attributes;
            }

            gcd::page_aligned(current_range)
                .and_then(|current_range| dxe_services::core_set_memory_space_attributes(current_range, new_attributes))
                .map_err(|_| MemoryError::InternalError)?;
        }

        Ok(())
    }

    fn get_page_attributes(&self, address: usize, page_count: usize) -> Result<(AccessType, CachingType), MemoryError> {
        let range = PageAlignedMemoryRange::from_pages(address as u64, page_count as u64)?;
        let attributes = match dxe_services::core_get_memory_space_descriptor(range.base()) {
            Ok(descriptor) => {
                // GCD descriptors are byte granular, so compare the pages with the descriptor as byte ranges.
                if !MemoryRange::try_from(&descriptor).is_ok_and(|desc_range| desc_range.contains_range(&range.into()))
                {
                    log::error!("Inconsistent attributes for {range}");
                    return Err(MemoryError::InconsistentRangeAttributes);
                }
                descriptor.attributes
            }
            Err(status) => {
                log::error!("Failed to get memory descriptor for address {:#x}: {status:?}", range.base());
                return Err(MemoryError::InvalidAddress);
            }
        };

        Ok((
            AccessType::from_efi_attributes(attributes),
            CachingType::from_efi_attributes(attributes).unwrap_or(CachingType::WriteBack),
        ))
    }
}

fn allow_allocations_for_type(memory_type: EfiMemoryType) -> Result<(), MemoryError> {
    match memory_type {
        EfiMemoryType::ReservedMemoryType
        | EfiMemoryType::LoaderCode
        | EfiMemoryType::LoaderData
        | EfiMemoryType::BootServicesCode
        | EfiMemoryType::BootServicesData
        | EfiMemoryType::RuntimeServicesCode
        | EfiMemoryType::RuntimeServicesData
        | EfiMemoryType::ACPIReclaimMemory
        | EfiMemoryType::ACPIMemoryNVS
        | EfiMemoryType::MemoryMappedIO
        | EfiMemoryType::MemoryMappedIOPortSpace
        | EfiMemoryType::OemMemoryType(_)
        | EfiMemoryType::OsMemoryType(_) => Ok(()),
        _ => Err(MemoryError::UnsupportedMemoryType),
    }
}

#[patina_test]
#[category(integration)]
#[cfg_attr(coverage, coverage(off))]
#[allow(clippy::indexing_slicing)]
fn memory_manager_allocations_test(mm: Service<dyn MemoryManager>) -> patina_test::error::Result {
    // Allocate a page, and make sure it is accessible.
    let result = mm.allocate_pages(1, AllocationOptions::new());
    u_assert!(result.is_ok(), "Failed to allocate single page.");
    let allocation = result.unwrap();
    let mut data = allocation.into_boxed_slice::<u8>();
    u_assert_eq!(data.len(), UEFI_PAGE_SIZE, "Failed to free page.");
    data[0] = 42;
    drop(data);

    // Allocate a page, free it then allocate the address.
    let result = mm.allocate_pages(1, AllocationOptions::new());
    u_assert!(result.is_ok(), "Failed to allocate single page.");
    let allocation = result.unwrap();
    let address = allocation.into_raw_ptr::<u8>().unwrap() as usize;
    // SAFETY: address was returned by allocate_pages for this manager.
    let result = unsafe { mm.free_pages(address, 1) };
    u_assert!(result.is_ok(), "Failed to free page.");
    let options = AllocationOptions::new().with_strategy(PageAllocationStrategy::Address(address));
    let result = mm.allocate_pages(1, options);
    u_assert!(result.is_ok(), "Failed to allocate page by address");
    u_assert_eq!(result.unwrap().into_raw_ptr::<u8>().unwrap() as usize, address, "Failed to allocate correct address");

    // Allocate an aligned address.
    const TEST_ALIGNMENT: usize = 0x400000;
    let result = mm.allocate_pages(8, AllocationOptions::new().with_alignment(TEST_ALIGNMENT));
    u_assert!(result.is_ok(), "Failed to allocate single aligned pages.");
    let allocation = result.unwrap();
    u_assert_eq!(allocation.page_count(), 8);
    let address = allocation.into_raw_ptr::<u8>().unwrap() as usize;
    u_assert_eq!(address % TEST_ALIGNMENT, 0, "Allocated page not correctly aligned.");
    // SAFETY: address was returned by allocate_pages for this manager.
    let result = unsafe { mm.free_pages(address, 8) };
    u_assert!(result.is_ok(), "Failed to free page.");

    // Allocate an aligned address smaller than the page size.
    let result = mm.allocate_pages(1, AllocationOptions::new().with_alignment(0x40));
    u_assert!(result.is_ok(), "Failed to allocate with sub-page alignment.");
    let address = result.unwrap().into_raw_ptr::<u8>().unwrap() as usize;
    u_assert_eq!(address % UEFI_PAGE_SIZE, 0, "Sub-page aligned allocation is not page aligned.");
    // SAFETY: address was returned by allocate_pages for this manager.
    let result = unsafe { mm.free_pages(address, 1) };
    u_assert!(result.is_ok(), "Failed to free page.");

    // Allocate with a max address limit.
    let max_address = 0x100_8000_0000;
    let options = AllocationOptions::new().with_strategy(PageAllocationStrategy::MaxAddress(max_address));
    let result = mm.allocate_pages(1, options);
    u_assert!(result.is_ok(), "Failed to allocate with max address limit.");
    let allocation = result.unwrap();
    let address = allocation.into_raw_ptr::<u8>().unwrap() as usize;
    u_assert!((address + UEFI_PAGE_SIZE - 1) <= max_address, "Allocated address exceeds max address limit.");

    // Get an allocator.
    let result = mm.get_allocator(EfiMemoryType::BootServicesData);
    u_assert!(result.is_ok(), "Failed to get allocator.");
    let allocator = result.unwrap();

    // Allocate and free a simple structure using the allocator.
    let boxed_struct = Box::new_in(42, allocator);
    u_assert_eq!(*boxed_struct, 42, "Failed to allocate boxed struct from allocator.");
    drop(boxed_struct);

    // Get a dynamic allocator.
    let result = mm.get_allocator(EfiMemoryType::ACPIReclaimMemory);
    u_assert!(result.is_ok(), "Failed to get dynamic allocator.");
    let allocator = result.unwrap();

    // Allocate and free a simple structure using the allocator.
    let boxed_struct = Box::new_in(42, allocator);
    u_assert_eq!(*boxed_struct, 42, "Failed to allocate boxed struct from dynamic allocator.");
    drop(boxed_struct);

    Ok(())
}

#[patina_test]
#[category(integration)]
fn memory_manager_attributes_test(mm: Service<dyn MemoryManager>) -> patina_test::error::Result {
    // The default attributes for memory should be read/write.
    let result = mm.allocate_pages(1, AllocationOptions::new());
    u_assert!(result.is_ok(), "Failed to allocate single page.");
    let allocation = result.unwrap();
    let address = allocation.into_raw_ptr::<u8>().unwrap() as usize;
    let result = mm.get_page_attributes(address, 1);
    u_assert!(result.is_ok(), "Failed to get original page attributes.");
    let (access, caching) = result.unwrap();
    u_assert_eq!(access, AccessType::ReadWrite, "Allocation did not return Read/Write access.");

    // Test changing the attributes to read only.
    // SAFETY: address was returned by allocate_pages for this manager.
    let result = unsafe { mm.set_page_attributes(address, 1, AccessType::ReadOnly, None) };
    u_assert!(result.is_ok(), "Failed to set page attributes.");
    let result = mm.get_page_attributes(address, 1);
    u_assert!(result.is_ok(), "Failed to get altered page attributes.");
    let (access, new_caching) = result.unwrap();
    u_assert_eq!(access, AccessType::ReadOnly, "Allocation did not return ReadOnly access.");
    u_assert_eq!(new_caching, caching, "Caching type changes unexpectedly.");

    // Free the page
    // SAFETY: address was returned by allocate_pages for this manager.
    let result = unsafe { mm.free_pages(address, 1) };
    u_assert!(result.is_ok(), "Failed to free page.");

    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::test_support::{self, range};
    use patina::pi::dxe_services::GcdMemoryType;

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_global_lock(|| {
            test_support::init_test_logger();
            // SAFETY: Test-only initialization under the global lock.
            unsafe {
                crate::test_support::init_test_gcd(None);
            }
            f();
        })
        .unwrap();
    }

    #[test]
    fn test_core_memory_manager_get_page_attributes_checks_descriptor_range() {
        with_locked_state(|| {
            let base = 0x1800000;
            // SAFETY: The test GCD is initialized and the range is not in use.
            unsafe { GCD.add_memory_space(GcdMemoryType::Reserved, range(base, 0x10000), efi::MEMORY_UC) }
                .expect("Failed to add memory space");

            assert!(CoreMemoryManager.get_page_attributes(base, 0x10).is_ok());
            assert!(matches!(
                CoreMemoryManager.get_page_attributes(base + 0xF000, 2),
                Err(MemoryError::InconsistentRangeAttributes)
            ));
            // A page count whose end wraps the address space.
            assert!(matches!(
                CoreMemoryManager.get_page_attributes(base, usize::MAX / UEFI_PAGE_SIZE),
                Err(MemoryError::InvalidAddress)
            ));
            assert!(matches!(CoreMemoryManager.get_page_attributes(base, 0), Err(MemoryError::InvalidPageCount)));
            assert!(matches!(
                CoreMemoryManager.get_page_attributes(base + 0x800, 1),
                Err(MemoryError::UnalignedAddress)
            ));

            // A descriptor that ends inside a page contains only the pages that end before it does.
            let unaligned_base = 0x1900000;
            // SAFETY: The test GCD is initialized and the range is not in use.
            unsafe { GCD.add_memory_space(GcdMemoryType::Reserved, range(unaligned_base, 0x1800), efi::MEMORY_UC) }
                .expect("Failed to add memory space");
            assert!(CoreMemoryManager.get_page_attributes(unaligned_base, 1).is_ok());
            assert!(matches!(
                CoreMemoryManager.get_page_attributes(unaligned_base + 0x1000, 1),
                Err(MemoryError::InconsistentRangeAttributes)
            ));
        });
    }
}
