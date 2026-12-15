//! UEFI Paging Module
//!
//! This module provides implementation for handling paging.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use core::num::NonZeroUsize;
use patina::{PageFrameNumber, error::EfiError};
#[cfg(target_arch = "x86_64")]
use patina_mtrr::error::MtrrError;
use patina_paging::{MemoryAttributes, PtError};

pub use crate::arch_impl::{create_cpu_paging, open_active_cpu_paging};

/// Describes where the cache attributes of a memory region are maintained on this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheAttributeSource {
    /// Cache attributes are maintained in the page table alongside the access attributes.
    PageTable,
    /// Cache attributes are maintained in processor state outside of the page table (x64 MTRRs).
    /// Changes must be replicated to the application processors.
    Processor,
    /// Cache attributes cannot be applied and are not reported by queries. This may be the case for confidential
    /// compute platforms where caching is managed by the HW/VMM.
    Unsupported,
}

/// Errors returned by Patina paging operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagingError {
    /// An input parameter is invalid.
    InvalidParameter,
    /// The paging operation ran out of resources.
    OutOfResources,
    /// No mapping exists for the requested range.
    NoMapping,
    /// The requested operation is not supported.
    Unsupported,
    /// The requested memory attributes are incompatible.
    IncompatibleMemoryAttributes,
    /// The address is not aligned.
    UnalignedAddress,
    /// The memory range is not aligned.
    UnalignedMemoryRange,
    /// The memory range is invalid.
    InvalidMemoryRange,
    /// The range contains both mapped and unmapped pages.
    InconsistentMappingAcrossRange,
    /// An internal paging error occurred.
    InternalError,
    /// The range has non-uniform memory attributes.
    NonUniformMemoryAttributes,
    /// The operation has already started.
    AlreadyStarted,
}

#[cfg_attr(coverage, coverage(off))]
impl From<PtError> for PagingError {
    fn from(error: PtError) -> Self {
        match error {
            PtError::InvalidParameter => Self::InvalidParameter,
            PtError::OutOfResources | PtError::AllocationFailure => Self::OutOfResources,
            PtError::NoMapping => Self::NoMapping,
            PtError::IncompatibleMemoryAttributes => Self::IncompatibleMemoryAttributes,
            PtError::UnalignedPageBase | PtError::UnalignedAddress => Self::UnalignedAddress,
            PtError::UnalignedMemoryRange => Self::UnalignedMemoryRange,
            PtError::InvalidMemoryRange => Self::InvalidMemoryRange,
            PtError::InconsistentMappingAcrossRange => Self::InconsistentMappingAcrossRange,
            PtError::UnsupportedPagingType => Self::Unsupported,
            PtError::AdditionOverflow | PtError::SubtractionUnderflow | PtError::InternalError => Self::InternalError,
            PtError::NonUniformMemoryAttributes => Self::NonUniformMemoryAttributes,
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg_attr(coverage, coverage(off))]
impl From<MtrrError> for PagingError {
    fn from(error: MtrrError) -> Self {
        match error {
            MtrrError::MtrrNotSupported => Self::Unsupported,
            MtrrError::VariableRangeMtrrExhausted | MtrrError::OutOfResources => Self::OutOfResources,
            MtrrError::FixedRangeMtrrBaseAddressNotAligned
            | MtrrError::FixedRangeMtrrLengthNotAligned
            | MtrrError::InvalidParameter => Self::InvalidParameter,
            MtrrError::BufferTooSmall => Self::InternalError,
            MtrrError::AlreadyStarted => Self::AlreadyStarted,
        }
    }
}

#[cfg_attr(coverage, coverage(off))]
impl From<EfiError> for PagingError {
    fn from(error: EfiError) -> Self {
        match error {
            EfiError::OutOfResources => Self::OutOfResources,
            EfiError::NotFound | EfiError::NoMapping => Self::NoMapping,
            EfiError::Unsupported => Self::Unsupported,
            EfiError::BufferTooSmall => Self::InternalError,
            EfiError::AlreadyStarted => Self::AlreadyStarted,
            _ => Self::InvalidParameter,
        }
    }
}

#[cfg_attr(coverage, coverage(off))]
impl core::fmt::Display for PagingError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl core::error::Error for PagingError {}

impl From<patina::PageFrameNumberError> for PagingError {
    fn from(error: patina::PageFrameNumberError) -> Self {
        match error {
            patina::PageFrameNumberError::UnalignedAddress => Self::UnalignedAddress,
            patina::PageFrameNumberError::AddressOverflow => Self::InvalidMemoryRange,
        }
    }
}

/// The `PatinaPageTable` trait is Patina's abstraction layer over the `PageTable` trait
/// provided by patina-paging. This trait manages architectural abstractions over the page tables.
pub trait PatinaPageTable {
    /// Function to identity map the designated memory region with the provided
    /// attributes. The requested memory region will be mapped with the specified
    /// attributes, regardless of the current mapping state of the region.
    ///
    /// ## Arguments
    /// * `address` - The memory address to map. VA == PA
    /// * `page_count` - The nonzero number of 4 KB pages to map.
    /// * `attributes` - The memory attributes to map. The acceptable
    ///   input will be `ExecuteProtect`, `ReadOnly`, as well as `Uncached`,
    ///   `WriteCombining`, `WriteThrough`, `Writeback`, `UncachedExport`
    ///   Compatible attributes can be "`ORed`"
    ///
    /// ## Errors
    /// * Returns `Ok(())` if successful else `Err(PagingError)` if failed
    fn map_memory_region(
        &mut self,
        address: PageFrameNumber,
        page_count: NonZeroUsize,
        attributes: MemoryAttributes,
    ) -> Result<(), PagingError>;

    /// Function to map the designated VA to the specified PA with the provided
    /// attributes. The requested memory region will be mapped with the specified
    /// attributes, regardless of the current mapping state of the region.
    ///
    /// ## Arguments
    /// * `va` - The virtual address to map.
    /// * `pa` - The physical address to map.
    /// * `page_count` - The nonzero number of 4 KB pages to map.
    /// * `attributes` - The memory attributes to map. The acceptable
    ///   input will be `ExecuteProtect`, `ReadOnly`, as well as `Uncached`,
    ///   `WriteCombining`, `WriteThrough`, `Writeback`, `UncachedExport`
    ///   Compatible attributes can be "`ORed`"
    ///
    /// ## Errors
    /// * Returns `Ok(())` if successful else `Err(PagingError)` if failed
    fn map_aliased_memory_region(
        &mut self,
        va: PageFrameNumber,
        pa: PageFrameNumber,
        page_count: NonZeroUsize,
        attributes: MemoryAttributes,
    ) -> Result<(), PagingError>;

    /// Function to unmap the memory region provided by the caller. The
    /// requested memory region must be fully mapped prior to this call. The
    /// entire region does not need to have the same mapping state in order
    /// to unmap it. This API works for either identity mapped or aliased mappings.
    ///
    /// ## Arguments
    /// * `address` - The memory address to unmap.
    /// * `page_count` - The nonzero number of 4 KB pages to unmap.
    ///
    /// ## Errors
    /// * Returns `Ok(())` if successful else `Err(PagingError)` if failed
    fn unmap_memory_region(&mut self, address: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError>;

    /// Function to install the page table from this page table instance.
    ///
    /// ## Errors
    /// * Returns `Ok(())` if successful else `Err(PagingError)` if failed
    fn install_page_table(&mut self) -> Result<(), PagingError>;

    /// Function to query the mapping status and return attribute of supplied
    /// memory region if it is properly and consistently mapped.
    ///
    /// ## Arguments
    /// * `address` - The memory address to query.
    /// * `page_count` - The nonzero number of 4 KB pages to query.
    ///
    /// ## Returns
    ///   `Ok(MemoryAttributes)` - the attributes from the page table, combined with any cache
    ///   attributes that are maintained outside of it (see
    ///   [`PatinaPageTable::cache_attribute_source`]).
    ///
    ///   `Err(PagingError, Option<MemoryAttributes>)` - the page table query failed. The
    ///   `MemoryAttributes` are the cache attributes in effect for the region, if they are
    ///   maintained independently of the page table, otherwise `None`.
    fn query_memory_region(
        &self,
        address: PageFrameNumber,
        page_count: NonZeroUsize,
    ) -> Result<MemoryAttributes, (PagingError, Option<MemoryAttributes>)>;

    /// Returns where the cache attributes of a memory region are maintained on this platform.
    fn cache_attribute_source(&self) -> CacheAttributeSource;

    /// Function to dump memory ranges with their attributes. It uses current
    /// cr3 as the base. This function can be used from
    /// `test_dump_page_tables()` test case
    ///
    /// ## Arguments
    /// * `address` - The memory address to map.
    /// * `page_count` - The nonzero number of 4 KB pages to dump.
    fn dump_page_tables(&self, address: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError>;

    /// Function to handle a change in the cacheability of a memory region.
    /// This function is called when the cacheability of a memory region changes.
    ///
    /// ## Arguments
    /// * `address` - The memory address of the region.
    /// * `size` - The size of the region.
    /// * `old_cache_attributes` - The old cache attributes for the region.
    /// * `new_cache_attributes` - The new cache attributes for the region.
    fn handle_cacheability_change(
        &self,
        address: u64,
        size: u64,
        old_cache_attributes: MemoryAttributes,
        new_cache_attributes: MemoryAttributes,
    );
}
