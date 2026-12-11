//! `AArch64` Paging
//!
//! This module provides an in direction to the external paging crate.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::num::NonZeroUsize;
use patina_paging::{MemoryAttributes, PageTable, PagingType, aarch64::AArch64PageTable};

use crate::paging::{CacheAttributeSource, PagingError, PatinaPageTable};
use patina::standard::efi;
use patina::{PageFrameNumber, pi::protocol::cpu_arch::CpuFlushType};
use patina_paging::page_allocator::PageAllocator;

/// Memory attributes that indicate cached mappings (writeback or write-through).
const CACHED_ATTRS: MemoryAttributes = MemoryAttributes::Writeback.union(MemoryAttributes::WriteThrough);

/// Memory attributes that indicate uncached mappings (uncached or write-combining).
const UNCACHED_ATTRS: MemoryAttributes = MemoryAttributes::Uncached.union(MemoryAttributes::WriteCombining);

/// The aarch64 paging implementation. It acts as a bridge between the EFI CPU
/// Architecture Protocol and the aarch64 paging implementation.
#[derive(Debug)]
pub struct EfiCpuPagingAArch64<P>
where
    P: PageTable,
{
    paging: P,
}

/// The aarch64 paging implementation.
impl<P> PatinaPageTable for EfiCpuPagingAArch64<P>
where
    P: PageTable,
{
    fn map_memory_region(
        &mut self,
        address: PageFrameNumber,
        page_count: NonZeroUsize,
        attributes: MemoryAttributes,
    ) -> Result<(), PagingError> {
        let address = address.as_base_address() as u64;
        let size = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        self.paging.map_memory_region(address, size, attributes).map_err(Into::into)
    }

    fn map_aliased_memory_region(
        &mut self,
        virtual_address: PageFrameNumber,
        physical_address: PageFrameNumber,
        page_count: NonZeroUsize,
        attributes: MemoryAttributes,
    ) -> Result<(), PagingError> {
        let virtual_address = virtual_address.as_base_address() as u64;
        let physical_address = physical_address.as_base_address() as u64;
        let size = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        self.paging.map_aliased_memory_region(virtual_address, physical_address, size, attributes).map_err(Into::into)
    }

    fn unmap_memory_region(&mut self, address: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError> {
        let address = address.as_base_address() as u64;
        let size = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        self.paging.unmap_memory_region(address, size).map_err(Into::into)
    }

    fn install_page_table(&mut self) -> Result<(), PagingError> {
        self.paging.install_page_table().map_err(Into::into)
    }

    fn query_memory_region(
        &self,
        address: PageFrameNumber,
        page_count: NonZeroUsize,
    ) -> Result<MemoryAttributes, (PagingError, Option<MemoryAttributes>)> {
        let address = address.as_base_address() as u64;
        let size =
            page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or((PagingError::InvalidMemoryRange, None))? as u64;
        // in AARCH64, the caching attributes are managed in the page table and so we will never return just caching
        // attributes
        self.paging.query_memory_region(address, size).map_err(|error| (error.into(), None))
    }

    fn cache_attribute_source(&self) -> CacheAttributeSource {
        CacheAttributeSource::PageTable
    }

    fn dump_page_tables(&self, address: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError> {
        let address = address.as_base_address() as u64;
        let size = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        self.paging.dump_page_tables(address, size).map_err(Into::into)
    }

    fn handle_cacheability_change(
        &self,
        address: u64,
        size: u64,
        old_cache_attributes: MemoryAttributes,
        new_cache_attributes: MemoryAttributes,
    ) {
        // If the region was previously cached (WB/WT) and is now uncached (UC/WC),
        // clean and invalidate the data cache for the range so that any dirty lines
        // are written back to memory before subsequent accesses bypass the cache.
        if old_cache_attributes.intersects(CACHED_ATTRS) && new_cache_attributes.intersects(UNCACHED_ATTRS) {
            let _ = patina::arch::flush_data_cache(address, size, CpuFlushType::EfiCpuFlushTypeWriteBackInvalidate);
        }
    }
}

/// Create an `AArch64` paging instance under the general `PatinaPageTable` trait.
#[cfg_attr(coverage, coverage(off))]
pub fn create_cpu_aarch64_paging<A: PageAllocator + 'static>(
    page_allocator: A,
) -> Result<impl PatinaPageTable, efi::Status> {
    Ok(EfiCpuPagingAArch64 { paging: AArch64PageTable::new(page_allocator, PagingType::Paging4Level).unwrap() })
}

/// Open the active `AArch64` page table wrapped in the `PatinaPageTable` trait.
///
/// ## Safety
/// The caller must ensure no other entity is concurrently modifying the page tables.
#[cfg_attr(coverage, coverage(off))]
pub unsafe fn open_active_cpu_aarch64_paging<A: PageAllocator + 'static>(
    page_allocator: A,
) -> Result<impl PatinaPageTable, PagingError> {
    // SAFETY: Caller ensures no concurrent page table modifications.
    let page_table = unsafe { AArch64PageTable::open_active(page_allocator)? };
    Ok(EfiCpuPagingAArch64 { paging: page_table })
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use patina_paging::MockPageTable;

    #[test]
    fn test_map_memory_region() {
        let mut mock_page_table = MockPageTable::new();

        mock_page_table.expect_map_memory_region().returning(|_, _, _| Ok(()));

        let mut paging = EfiCpuPagingAArch64 { paging: mock_page_table };

        let result = paging.map_memory_region(0x1000, NonZeroUsize::MIN, MemoryAttributes::Uncached);
        assert!(result.is_ok());
    }

    #[test]
    fn test_map_aliased_memory_region() {
        let mut mock_page_table = MockPageTable::new();

        mock_page_table.expect_map_aliased_memory_region().returning(
            |virtual_address, physical_address, size, attributes| {
                assert_eq!(virtual_address, 0x2000);
                assert_eq!(physical_address, 0x1000);
                assert_eq!(size, 0x1000);
                assert_eq!(attributes, MemoryAttributes::Writeback | MemoryAttributes::ReadOnly);
                Ok(())
            },
        );

        let mut paging = EfiCpuPagingAArch64 { paging: mock_page_table };

        let result = paging.map_aliased_memory_region(
            0x2000,
            0x1000,
            NonZeroUsize::MIN,
            MemoryAttributes::Writeback | MemoryAttributes::ReadOnly,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_unmap_memory_region() {
        let mut mock_page_table = MockPageTable::new();

        mock_page_table.expect_unmap_memory_region().returning(|_, _| Ok(()));

        let mut paging = EfiCpuPagingAArch64 { paging: mock_page_table };

        let result = paging.unmap_memory_region(0x1000, NonZeroUsize::MIN);
        assert!(result.is_ok());
    }

    #[test]
    fn test_remap_memory_region() {
        let mut mock_page_table = MockPageTable::new();

        mock_page_table.expect_map_memory_region().returning(|_, _, _| Ok(()));

        let mut paging = EfiCpuPagingAArch64 { paging: mock_page_table };

        let result = paging.map_memory_region(0x1000, NonZeroUsize::MIN, MemoryAttributes::Uncached);
        assert!(result.is_ok());
    }

    #[test]
    fn test_query_memory_region() {
        let mut mock_page_table = MockPageTable::new();

        mock_page_table
            .expect_query_memory_region()
            .returning(|_, _| Ok(MemoryAttributes::Writeback | MemoryAttributes::Uncached));

        let paging = EfiCpuPagingAArch64 { paging: mock_page_table };

        let result = paging.query_memory_region(0x1000, NonZeroUsize::MIN);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), MemoryAttributes::Writeback | MemoryAttributes::Uncached);
    }

    #[test]
    fn test_handle_cacheability_change() {
        let paging = EfiCpuPagingAArch64 { paging: MockPageTable::new() };
        paging.handle_cacheability_change(0x1000, 0x1000, MemoryAttributes::Writeback, MemoryAttributes::Uncached);
    }
}
