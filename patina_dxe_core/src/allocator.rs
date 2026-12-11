//! Memory Allocator
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
mod fixed_size_block_allocator;
mod uefi_allocator;

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod usage_tests;

use core::{
    ffi::c_void,
    fmt::Debug,
    mem,
    num::NonZeroUsize,
    ops::Range,
    ptr::NonNull,
    slice::{self, from_raw_parts_mut},
};

extern crate alloc;
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use patina::function;

use crate::{
    GCD, config_tables, gcd,
    memory_attributes_table::MemoryAttributesTable,
    memory_bin::MemoryBinManager,
    protocol_db::{self, INVALID_HANDLE},
    protocols::PROTOCOL_DB,
    systemtables::EfiSystemTable,
    tpl_mutex,
};
pub use fixed_size_block_allocator::SpinLockedFixedSizeBlockAllocator;
use patina::pi::{
    dxe_services::GcdMemoryType,
    hob::{self, EFiMemoryTypeInformation, Hob, HobList, MEMORY_TYPE_INFO_HOB_GUID},
};
use patina::standard::efi::{self, TPL_HIGH_LEVEL};
pub use uefi_allocator::UefiAllocator;

#[cfg(test)]
use patina::guid as base_guids;
use patina::{
    PageFrameNumber,
    error::EfiError,
    uefi::memory::EFI_MAX_MEMORY_TYPE,
    uefi_size_to_pages, writelncrlf, {SIZE_4KB, UEFI_PAGE_MASK, UEFI_PAGE_SIZE},
};

// Type alias for a UefiAllocator with a SpinLockedFixedSizeBlockAllocator
pub type UefiAllocatorWithFsb = UefiAllocator<SpinLockedFixedSizeBlockAllocator>;

pub type AllocationStrategy = gcd::AllocateType<PageFrameNumber>;

#[macro_use]
mod macros;

// Allocation Strategy when not specified by caller.
pub const DEFAULT_ALLOCATION_STRATEGY: AllocationStrategy = AllocationStrategy::TopDown(None);

/// Minimum expansion size for higher traffic allocators. A larger minimum expansion is used
/// to reduce the number of expansions required over time.
pub const HIGH_TRAFFIC_ALLOC_MIN_EXPANSION: usize = 0x100000;

/// Minimum expansion size for lower traffic runtime allocators. A smaller minimum expansion is used
/// to reduce memory consumption while still meeting the alignment requirements for runtime allocations.
pub const LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION: usize = RUNTIME_PAGE_ALLOCATION_GRANULARITY;

/// Minimum expansion size for lower traffic allocators. A smaller minimum expansion is used
/// to reduce memory consumption.
pub const LOW_TRAFFIC_ALLOC_MIN_EXPANSION: usize = UEFI_PAGE_SIZE;

// Compile-time checks to ensure the MIN_EXPANSION values are multiples of RUNTIME_PAGE_ALLOCATION_GRANULARITY.
const _: () = assert!(HIGH_TRAFFIC_ALLOC_MIN_EXPANSION.is_multiple_of(RUNTIME_PAGE_ALLOCATION_GRANULARITY));
const _: () = assert!(LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION.is_multiple_of(RUNTIME_PAGE_ALLOCATION_GRANULARITY));

// Compile-time check: HOB list data is guaranteed to be 8-byte aligned per the PI spec.
// This ensures EFiMemoryTypeInformation's alignment requirement is always satisfied by HOB data.
const _: () = assert!(
    mem::align_of::<EFiMemoryTypeInformation>() <= 8,
    "EFiMemoryTypeInformation alignment exceeds the 8-byte alignment guarantee of HOB list data"
);

// Private tracking guid used to generate new handles for allocator tracking
// {9D1FA6E9-0C86-4F7F-A99B-DD229C9B3893}
const PRIVATE_ALLOCATOR_TRACKING_GUID: patina::BinaryGuid =
    patina::BinaryGuid::from_string("9D1FA6E9-0C86-4F7F-A99B-DD229C9B3893");

pub(crate) static MEMORY_BIN_MANAGER: tpl_mutex::TplMutex<MemoryBinManager> =
    tpl_mutex::TplMutex::new(TPL_HIGH_LEVEL, MemoryBinManager::new(), "MemoryBinManagerLock");

pub(crate) const DEFAULT_PAGE_ALLOCATION_GRANULARITY: usize = SIZE_4KB;

// Per the UEFI spec, AARCH64 runtime pages need to be allocated on 64KB boundaries in units of 64KB to accommodate
// OSes that use 16KB or 64KB page sizes. Other architectures use 4KB pages, so we don't have any additional
// granularity requirements for them.
cfg_select! {
    target_arch = "aarch64" => {
        pub(crate) const RUNTIME_PAGE_ALLOCATION_GRANULARITY: usize = patina::SIZE_64KB;
    }
    _ => {
        pub(crate) const RUNTIME_PAGE_ALLOCATION_GRANULARITY: usize = DEFAULT_PAGE_ALLOCATION_GRANULARITY;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AllocationStatistics {
    /// The number of calls to `alloc()`.
    pub pool_allocation_calls: usize,

    /// The number of pool allocation requests larger than, or more aligned than, the largest fixed block.
    pub large_pool_allocation_calls: usize,

    /// The number of calls to `dealloc()`.
    pub pool_free_calls: usize,

    /// The number of calls to allocate pages.
    pub page_allocation_calls: usize,

    /// The number of calls to free pages.
    pub page_free_calls: usize,

    /// The amount of memory set aside in the backing allocator for use by this allocator.
    pub reserved_size: usize,

    /// The amount of the memory used in the pool of memory set aside in the backing allocator for use by this allocator.
    pub reserved_used: usize,

    /// The number of pages claimed for use by this allocator.
    pub claimed_pages: usize,

    /// The number of pool pages that have been fully freed and unmapped.
    pub retired_pages: usize,

    /// The number of retired pool pages that have been re-mapped and returned to service.
    pub reclaimed_pages: usize,
}

impl AllocationStatistics {
    const fn new() -> Self {
        Self {
            pool_allocation_calls: 0,
            large_pool_allocation_calls: 0,
            pool_free_calls: 0,
            page_allocation_calls: 0,
            page_free_calls: 0,
            reserved_size: 0,
            reserved_used: 0,
            claimed_pages: 0,
            retired_pages: 0,
            reclaimed_pages: 0,
        }
    }
}

/// The interface needeed for an allocator used by `UefiAllocator`.
pub trait PageAllocator {
    /// Allocates the given number of pages according to the allocation strategy.
    fn allocate_pages(
        &self,
        allocation_strategy: AllocationStrategy,
        pages: NonZeroUsize,
        alignment: usize,
    ) -> Result<NonNull<[u8]>, EfiError>;

    /// Frees the block of pages at the given address.
    ///
    /// ## Safety
    /// Caller must ensure the address corresponds to a valid block allocated with [`Self::allocate_pages`].
    unsafe fn free_pages(&self, address: PageFrameNumber, pages: NonZeroUsize) -> Result<(), EfiError>;

    /// Frees a pool allocation, returning an error if allocator state is unavailable.
    /// Calls `invalidate` only after acquiring exclusive access and before releasing the allocation.
    ///
    /// # Safety
    /// The pointer and layout must describe a live allocation from this allocator.
    unsafe fn deallocate_pool(
        &self,
        pointer: NonNull<u8>,
        layout: core::alloc::Layout,
        invalidate: impl FnOnce(),
    ) -> Result<(), EfiError>;

    /// Sets the reserved memory range (bin range) for this allocator.
    ///
    /// ## Errors
    ///
    /// Returns [`EfiError::AlreadyStarted`] if a reserved range has already been set.
    fn set_reserved_range(&self, range: Range<efi::PhysicalAddress>) -> Result<(), EfiError>;

    /// Returns an iterator over the memory ranges managed by this allocator.
    /// Returns [`EfiError::AccessDenied`] on contention.
    fn get_memory_ranges(&self) -> Result<alloc::vec::IntoIter<Range<usize>>, EfiError>;

    /// Returns the allocator handle associated with this allocator.
    fn handle(&self) -> efi::Handle;

    /// Returns the reserved memory range, if any.
    /// Returns [`EfiError::AccessDenied`] on contention.
    fn reserved_range(&self) -> Result<Option<Range<efi::PhysicalAddress>>, EfiError>;

    /// Returns allocation statistics for this allocator.
    /// Returns [`EfiError::AccessDenied`] on contention.
    fn stats(&self) -> Result<AllocationStatistics, EfiError>;

    /// Resets allocator state for testing purposes.
    #[cfg(test)]
    fn reset(&self);
}

// The boot services data allocator is special as it is used as the GlobalAllocator instance for the DXE Rust core.
// This means that any rust heap allocations (e.g. Box::new()) will come from this allocator unless explicitly directed
// to a different allocator. This allocator does not need to be public since all dynamic allocations will implicitly
// allocate from it.
#[cfg_attr(target_os = "uefi", global_allocator)]
pub(crate) static EFI_BOOT_SERVICES_DATA_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE,
        efi::BOOT_SERVICES_DATA,
        MemoryBinManager::granularity_for_type(efi::BOOT_SERVICES_DATA),
        HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
    ),
    efi::BOOT_SERVICES_DATA,
);

// The following allocators are directly used by the core. These allocators are declared static so that they can easily
// be used in the core without e.g. the overhead of acquiring a lock to retrieve them from the allocator map that all
// the other allocators use.
pub static EFI_LOADER_CODE_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_LOADER_CODE_ALLOCATOR_HANDLE,
        efi::LOADER_CODE,
        MemoryBinManager::granularity_for_type(efi::LOADER_CODE),
        HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
    ),
    efi::LOADER_CODE,
);

pub static EFI_LOADER_DATA_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_LOADER_DATA_ALLOCATOR_HANDLE,
        efi::LOADER_DATA,
        MemoryBinManager::granularity_for_type(efi::LOADER_DATA),
        HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
    ),
    efi::LOADER_DATA,
);

pub static EFI_BOOT_SERVICES_CODE_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE,
        efi::BOOT_SERVICES_CODE,
        MemoryBinManager::granularity_for_type(efi::BOOT_SERVICES_CODE),
        LOW_TRAFFIC_ALLOC_MIN_EXPANSION,
    ),
    efi::BOOT_SERVICES_CODE,
);

pub static EFI_RUNTIME_SERVICES_CODE_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE,
        efi::RUNTIME_SERVICES_CODE,
        MemoryBinManager::granularity_for_type(efi::RUNTIME_SERVICES_CODE),
        LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
    ),
    efi::RUNTIME_SERVICES_CODE,
);

pub static EFI_RUNTIME_SERVICES_DATA_ALLOCATOR: UefiAllocatorWithFsb = UefiAllocator::new(
    SpinLockedFixedSizeBlockAllocator::new(
        &GCD,
        protocol_db::EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE,
        efi::RUNTIME_SERVICES_DATA,
        MemoryBinManager::granularity_for_type(efi::RUNTIME_SERVICES_DATA),
        LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
    ),
    efi::RUNTIME_SERVICES_DATA,
);

pub static STATIC_ALLOCATORS: [(&UefiAllocatorWithFsb, efi::MemoryType); 6] = [
    (&EFI_BOOT_SERVICES_DATA_ALLOCATOR, efi::BOOT_SERVICES_DATA),
    (&EFI_LOADER_CODE_ALLOCATOR, efi::LOADER_CODE),
    (&EFI_LOADER_DATA_ALLOCATOR, efi::LOADER_DATA),
    (&EFI_BOOT_SERVICES_CODE_ALLOCATOR, efi::BOOT_SERVICES_CODE),
    (&EFI_RUNTIME_SERVICES_CODE_ALLOCATOR, efi::RUNTIME_SERVICES_CODE),
    (&EFI_RUNTIME_SERVICES_DATA_ALLOCATOR, efi::RUNTIME_SERVICES_DATA),
];

fn memory_attributes_to_str(f: &mut core::fmt::Formatter<'_>, attributes: u64) -> core::fmt::Result {
    let mut attrs = Vec::new();
    let mut string_len = 0;

    if attributes & efi::MEMORY_UC != 0 {
        attrs.push("UC");
        string_len += 2;
    }
    if attributes & efi::MEMORY_WC != 0 {
        attrs.push("WC");
        string_len += 2;
    }
    if attributes & efi::MEMORY_WT != 0 {
        attrs.push("WT");
        string_len += 2;
    }
    if attributes & efi::MEMORY_WB != 0 {
        attrs.push("WB");
        string_len += 2;
    }
    if attributes & efi::MEMORY_UCE != 0 {
        attrs.push("UCE");
        string_len += 3;
    }
    if attributes & efi::MEMORY_WP != 0 {
        attrs.push("WP");
        string_len += 2;
    }
    if attributes & efi::MEMORY_RP != 0 {
        attrs.push("RP");
        string_len += 2;
    }
    if attributes & efi::MEMORY_XP != 0 {
        attrs.push("XP");
        string_len += 2;
    }
    if attributes & efi::MEMORY_NV != 0 {
        attrs.push("NV");
        string_len += 2;
    }
    if attributes & efi::MEMORY_MORE_RELIABLE != 0 {
        attrs.push("MR");
        string_len += 2;
    }
    if attributes & efi::MEMORY_RO != 0 {
        attrs.push("RO");
        string_len += 2;
    }
    if attributes & efi::MEMORY_SP != 0 {
        attrs.push("SP");
        string_len += 2;
    }
    if attributes & efi::MEMORY_CPU_CRYPTO != 0 {
        attrs.push("CC");
        string_len += 2;
    }
    if attributes & efi::MEMORY_RUNTIME != 0 {
        attrs.push("RT");
        string_len += 2;
    }

    if string_len + attrs.len() > 20 || attrs.is_empty() {
        write!(f, "{attributes:<#20X}")?;
        return Ok(());
    }

    write!(f, "{:<20}", attrs.join("|"))
}

fn memory_type_to_str(f: &mut core::fmt::Formatter<'_>, memory_type: efi::MemoryType) -> core::fmt::Result {
    let string = match memory_type {
        efi::RESERVED_MEMORY_TYPE => "Reserved Memory",
        efi::LOADER_CODE => "Loader Code",
        efi::LOADER_DATA => "Loader Data",
        efi::BOOT_SERVICES_CODE => "BootServicesCode",
        efi::BOOT_SERVICES_DATA => "BootServicesData",
        efi::RUNTIME_SERVICES_CODE => "RuntimeServicesCode",
        efi::RUNTIME_SERVICES_DATA => "RuntimeServicesData",
        efi::CONVENTIONAL_MEMORY => "Conventional Memory",
        efi::UNUSABLE_MEMORY => "Unusable Memory",
        efi::ACPI_RECLAIM_MEMORY => "ACPI Reclaim Memory",
        efi::ACPI_MEMORY_NVS => "ACPI Memory NVS",
        efi::MEMORY_MAPPED_IO => "Memory Mapped IO",
        efi::MEMORY_MAPPED_IO_PORT_SPACE => "Memory Mapped IO Port Space",
        efi::PAL_CODE => "PAL Code",
        efi::PERSISTENT_MEMORY => "Persistent Memory",
        _ => "Unknown Memory Type",
    };

    write!(f, "{string:<25}")
}

pub struct MemoryDescriptorSlice<'a>(pub &'a [efi::MemoryDescriptor]);

pub struct MemoryDescriptorRef<'a>(pub &'a efi::MemoryDescriptor);

impl Debug for MemoryDescriptorRef<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        memory_type_to_str(f, self.0.r#type)?;
        write!(f, "{:<#20X} {:<#15X} {:<#16X}", self.0.physical_start, self.0.virtual_start, self.0.number_of_pages)?;
        memory_attributes_to_str(f, self.0.attribute)?;
        Ok(())
    }
}

impl Debug for MemoryDescriptorSlice<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        writelncrlf!(
            f,
            "{:<24} {:<20} {:<15} {:<15} {:<20}",
            "Type",
            "Physical Start",
            "Virtual Start",
            "Number of Pages",
            "Attributes"
        )?;
        for descriptor in self.0 {
            writelncrlf!(f, "{:?}", MemoryDescriptorRef(descriptor))?;
        }
        Ok(())
    }
}

#[allow(dead_code)]
/// Return a vector of the memory ranges owned by a particular allocator
/// Returns an empty vector if the memory type is not found
/// This function is used for compatibility mode code to set RWX attributes on memory ranges for Loader Code/Data,
/// but it is not specific to compatibility mode, which is why it is marked as `allow(dead_code)` as opposed to behind
/// the `compatibility_mode_allowed` feature flag. It is valid for other code to use this API in the absence of
/// compatibility mode.
pub(crate) fn get_memory_ranges_for_memory_type(
    memory_type: efi::MemoryType,
) -> Result<Vec<Range<efi::PhysicalAddress>>, EfiError> {
    // Check static allocators first, then dynamic allocators
    match_static_allocator!(memory_type, alloc => Ok(alloc.get_memory_ranges()?.collect()), {
        // Check dynamic allocators
        for allocator in ALLOCATORS.checked_lock()?.iter_dynamic() {
            if allocator.memory_type() == memory_type {
                return Ok(allocator.get_memory_ranges()?.collect());
            }
        }
        Ok(Vec::new())
    })
}

// The following structure is used to track additional allocators that are created in response to allocation requests
// that are not satisfied by the static allocators. All dynamic allocators use LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION.
static ALLOCATORS: tpl_mutex::TplMutex<AllocatorMap> = AllocatorMap::new();
struct AllocatorMap {
    map: BTreeMap<efi::MemoryType, &'static UefiAllocatorWithFsb>,
}

impl AllocatorMap {
    const fn new() -> tpl_mutex::TplMutex<Self> {
        tpl_mutex::TplMutex::new(TPL_HIGH_LEVEL, AllocatorMap { map: BTreeMap::new() }, "AllocatorMapLock")
    }
}

impl AllocatorMap {
    // Returns an iterator that yields allocator references.
    fn iter_dynamic(&self) -> impl Iterator<Item = &'static UefiAllocatorWithFsb> + '_ {
        self.map.values().copied()
    }

    // Returns an iterator that checks all allocators by handle.
    fn find_memory_type_by_handle(&self, handle: efi::Handle) -> Option<efi::MemoryType> {
        // Check static allocators first, then dynamic allocators
        for (alloc, mem_type) in &STATIC_ALLOCATORS {
            if alloc.handle() == handle {
                return Some(*mem_type);
            }
        }
        self.iter_dynamic().find(|x| x.handle() == handle).map(uefi_allocator::UefiAllocator::memory_type)
    }

    // Retrieves an allocator for the given memory type, creating one if it doesn't already exist.
    //
    // NOTE: the handle argument is only used if creation of a new allocator is required, and is passed here because
    // creation of the handle requires allocations and cannot be done while holding the allocator lock. An implication
    // of this is that in some race conditions, the handle specified here may not be the final handle of the allocator
    // if it has been created in a separate context asynchronously.
    //
    // Code calling this should provide a handle obtained from the result of [`handle_for_memory_type`], but should not
    // make any assumptions that this handle will be the actual handle associated with the allocator. If the "real"
    // allocator handle is required, it can be obtained with [`UefiAllocator::handle`] on the returned allocator.
    fn get_or_create_allocator(
        &mut self,
        memory_type: efi::MemoryType,
        handle: efi::Handle,
    ) -> Result<&'static UefiAllocatorWithFsb, EfiError> {
        // Check static allocators first, then dynamic allocators
        match memory_type {
            efi::BOOT_SERVICES_DATA => Ok(&EFI_BOOT_SERVICES_DATA_ALLOCATOR),
            efi::LOADER_CODE | efi::LOADER_DATA | efi::BOOT_SERVICES_CODE => Ok(match memory_type {
                efi::LOADER_CODE => &EFI_LOADER_CODE_ALLOCATOR,
                efi::LOADER_DATA => &EFI_LOADER_DATA_ALLOCATOR,
                efi::BOOT_SERVICES_CODE => &EFI_BOOT_SERVICES_CODE_ALLOCATOR,
                _ => unreachable!(),
            }),
            efi::RUNTIME_SERVICES_CODE | efi::RUNTIME_SERVICES_DATA => Ok(match memory_type {
                efi::RUNTIME_SERVICES_CODE => &EFI_RUNTIME_SERVICES_CODE_ALLOCATOR,
                efi::RUNTIME_SERVICES_DATA => &EFI_RUNTIME_SERVICES_DATA_ALLOCATOR,
                _ => unreachable!(),
            }),
            _ => Ok(self.get_or_create_dynamic_allocator(memory_type, handle)),
        }
    }

    // retrieves a dynamic allocator from the map and creates a new one with the given handle if it doesn't exist.
    // All dynamic allocators use LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION.
    // See note on `handle` in [`get_or_create_allocator`]
    fn get_or_create_dynamic_allocator(
        &mut self,
        memory_type: efi::MemoryType,
        handle: efi::Handle,
    ) -> &'static UefiAllocatorWithFsb {
        // the lock ensures exclusive access to the map, but an allocator may have been created already; so only create
        // the allocator if it doesn't yet exist for this memory type. MAT callbacks are only needed for Runtime
        // Services Code and Data, which are static allocators, so we can always do None here
        self.map.entry(memory_type).or_insert_with(|| {
            let granularity = MemoryBinManager::granularity_for_type(memory_type);

            Box::leak(Box::new(UefiAllocator::new(
                SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    handle,
                    memory_type,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                ),
                memory_type,
            )))
        });

        self.map.get(&memory_type).copied().expect("an allocator is expected to exist after insertion")
    }

    // retrieves an allocator if it exists
    #[cfg(test)]
    fn get_allocator(&self, memory_type: efi::MemoryType) -> Option<&'static UefiAllocatorWithFsb> {
        match memory_type {
            efi::BOOT_SERVICES_DATA => return Some(&EFI_BOOT_SERVICES_DATA_ALLOCATOR),
            efi::LOADER_CODE => return Some(&EFI_LOADER_CODE_ALLOCATOR),
            efi::LOADER_DATA => return Some(&EFI_LOADER_DATA_ALLOCATOR),
            efi::BOOT_SERVICES_CODE => return Some(&EFI_BOOT_SERVICES_CODE_ALLOCATOR),
            efi::RUNTIME_SERVICES_CODE => return Some(&EFI_RUNTIME_SERVICES_CODE_ALLOCATOR),
            efi::RUNTIME_SERVICES_DATA => return Some(&EFI_RUNTIME_SERVICES_DATA_ALLOCATOR),
            _ => {}
        }

        self.iter_dynamic().find(|x| x.memory_type() == memory_type)
    }

    //Returns a handle for the given memory type.
    // Handles are sourced from several places (in order).
    // 1. Well-known handles.
    // 2. The handle of an active allocator without a well-known handle that matches the memory type.
    // 3. A freshly created handle.
    //
    // Note: this routine is used to generate new handles for the creation of allocators as needed; this means that an
    // Ok() result from this routine doesn't necessarily guarantee that an allocator associated with this handle exists or
    // memory type exists.
    /// # TPL
    ///
    /// Must be called at or below `TPL_NOTIFY` because creating a handle locks the protocol database.
    fn handle_for_memory_type(memory_type: efi::MemoryType) -> Result<efi::Handle, EfiError> {
        match memory_type {
            efi::RESERVED_MEMORY_TYPE => Ok(protocol_db::RESERVED_MEMORY_ALLOCATOR_HANDLE),
            efi::LOADER_CODE => Ok(protocol_db::EFI_LOADER_CODE_ALLOCATOR_HANDLE),
            efi::LOADER_DATA => Ok(protocol_db::EFI_LOADER_DATA_ALLOCATOR_HANDLE),
            efi::BOOT_SERVICES_CODE => Ok(protocol_db::EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE),
            efi::BOOT_SERVICES_DATA => Ok(protocol_db::EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE),
            efi::RUNTIME_SERVICES_CODE => Ok(protocol_db::EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE),
            efi::RUNTIME_SERVICES_DATA => Ok(protocol_db::EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE),
            efi::ACPI_RECLAIM_MEMORY => Ok(protocol_db::EFI_ACPI_RECLAIM_MEMORY_ALLOCATOR_HANDLE),
            efi::ACPI_MEMORY_NVS => Ok(protocol_db::EFI_ACPI_MEMORY_NVS_ALLOCATOR_HANDLE),
            // Check to see if it is an invalid type. Memory types efi::PERSISTENT_MEMORY and above to 0x6FFFFFFF are illegal.
            efi::PERSISTENT_MEMORY..=0x6FFFFFFF => Err(EfiError::InvalidParameter)?,
            // not a well known handle or illegal memory type - check the active allocators and create a handle if it doesn't
            // already exist.
            _ => {
                if let Some(handle) = ALLOCATORS
                    .checked_lock()?
                    .iter_dynamic()
                    .find_map(|x| if x.memory_type() == memory_type { Some(x.handle()) } else { None })
                {
                    return Ok(handle);
                }
                let (handle, _) = PROTOCOL_DB.install_protocol_interface(
                    None,
                    PRIVATE_ALLOCATOR_TRACKING_GUID.into_inner(),
                    core::ptr::null_mut(),
                )?;
                Ok(handle)
            }
        }
    }

    /// Returns the memory type for the given handle, or None if the handle is not found.
    fn memory_type_for_handle(&self, handle: efi::Handle) -> Option<efi::MemoryType> {
        self.find_memory_type_by_handle(handle)
    }

    // resets the ALLOCATOR map to empty and resets the static allocators.
    #[cfg(test)]
    // SAFETY: Caller must ensure that no allocations are active and that no other
    // contexts can concurrently access the allocator during this call.
    unsafe fn reset(&mut self) {
        self.map.clear();
        let _ = for_each_static_allocator!(alloc => {
            alloc.reset();
            false
        });
    }
}

/// Allocates pool memory of the specified type.
///
/// # TPL
///
/// The UEFI specification requires `AllocatePool` to be called at or below `TPL_NOTIFY`.
/// Allocator handle creation also locks the protocol database at `TPL_NOTIFY`.
///
/// # Safety
///
/// `buffer` must be a pointer pointing to valid, writable memory for a `*mut c_void`.
/// The pointer is null-checked, but validity of the referenced memory is the caller's responsibility.
unsafe extern "efiapi" fn allocate_pool(
    pool_type: efi::MemoryType,
    size: usize,
    buffer: *mut *mut c_void,
) -> efi::Status {
    if buffer.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    match core_allocate_pool(pool_type, size) {
        Err(err) => err.into(),
        // SAFETY: caller must ensure that buffer is a valid pointer. It is null-checked above.
        Ok(allocation) => unsafe {
            buffer.write_unaligned(allocation);
            efi::Status::SUCCESS
        },
    }
}

/// Allocates pool memory of the specified type.
///
/// This function is safe because all input parameters are value types and any internal unsafe
/// operations are fully encapsulated with validated preconditions.
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY`, matching the UEFI Memory Allocation Services limit
/// documented on [`allocate_pool`]. Allocator handle creation also locks the protocol database.
pub fn core_allocate_pool(pool_type: efi::MemoryType, size: usize) -> Result<*mut c_void, EfiError> {
    // It is not valid to attempt to allocate these memory types
    if matches!(pool_type, efi::CONVENTIONAL_MEMORY | efi::PERSISTENT_MEMORY | efi::UNACCEPTED_MEMORY_TYPE) {
        return Err(EfiError::InvalidParameter);
    }

    let handle = AllocatorMap::handle_for_memory_type(pool_type)?;
    match ALLOCATORS.checked_lock()?.get_or_create_allocator(pool_type, handle) {
        Ok(allocator) => {
            let mut buffer: *mut c_void = core::ptr::null_mut();
            // SAFETY: buffer is declared above, we pass the address which guarantees it is a valid pointer.
            unsafe { allocator.allocate_pool(size, core::ptr::addr_of_mut!(buffer)).map(|()| buffer) }
        }
        Err(err) => Err(err),
    }
}

/// Frees pool memory previously allocated with [`allocate_pool`].
///
/// # TPL
///
/// The UEFI specification requires `FreePool` to be called at or below `TPL_NOTIFY`.
/// The allocator map's `TPL_HIGH_LEVEL` lock does not relax this service limit.
///
/// # Safety
///
/// `buffer` must be a pointer pointing to valid, previously allocated memory
/// from [`allocate_pool`]. This is needed to locate allocation signatures. The
/// current implementation does not track allocations, so the caller is
/// responsible for ensuring the pointer is valid.
unsafe extern "efiapi" fn free_pool(buffer: *mut c_void) -> efi::Status {
    let Some(buffer) = NonNull::new(buffer) else {
        return efi::Status::INVALID_PARAMETER;
    };
    // SAFETY: The caller is responsible for ensuring `buffer` points to a valid allocation.
    match unsafe { core_free_pool(buffer) } {
        Ok(()) => efi::Status::SUCCESS,
        Err(status) => status.into(),
    }
}

/// Frees pool memory previously allocated with [`core_allocate_pool`].
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY`, matching the UEFI Memory Allocation Services limit
/// documented on [`free_pool`], even though the allocator map lock permits `TPL_HIGH_LEVEL`.
///
/// # Safety
///
/// `buffer` must be a pointer pointing to valid, previously allocated memory
/// from [`core_allocate_pool`]. This is needed to locate allocation signatures.
/// The current implementation does not track allocations, so the caller is
/// responsible for ensuring the pointer is valid.
pub unsafe fn core_free_pool(buffer: NonNull<c_void>) -> Result<(), EfiError> {
    let allocators = ALLOCATORS.checked_lock()?;
    // SAFETY: caller must ensure that buffer is a valid pointer and that it was
    // originally allocated via allocate_pool(). NonNull establishes that it is not null.
    unsafe {
        for allocator in STATIC_ALLOCATORS.iter().map(|(allocator, _)| *allocator).chain(allocators.iter_dynamic()) {
            match allocator.free_pool(buffer) {
                Ok(()) => return Ok(()),
                Err(EfiError::NotFound) => continue,
                Err(err) => return Err(err),
            }
        }
        Err(EfiError::InvalidParameter)
    }
}

/// Allocates pages of the specified type and returns the address through the `memory` pointer.
///
/// # TPL
///
/// The UEFI specification requires `AllocatePages` to be called at or below `TPL_NOTIFY`.
/// Allocator handle creation and runtime MAT installation also acquire protocol database and
/// system table locks, respectively.
///
/// # Safety
///
/// The caller is responsible for ensuring that `memory` points to writable memory for an
/// `efi::PhysicalAddress`. When `allocation_type` is `ALLOCATE_MAX_ADDRESS` or `ALLOCATE_ADDRESS`,
/// the value at `*memory` must also be initialized; for `ALLOCATE_ANY_PAGES` the input value is
/// ignored per the UEFI specification.
unsafe extern "efiapi" fn allocate_pages(
    allocation_type: efi::AllocateType,
    memory_type: efi::MemoryType,
    pages: usize,
    memory: *mut efi::PhysicalAddress,
) -> efi::Status {
    if memory.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }
    let Some(pages) = NonZeroUsize::new(pages) else {
        return efi::Status::INVALID_PARAMETER;
    };

    // Per the UEFI spec, the input value at `*memory` is only consumed for `ALLOCATE_MAX_ADDRESS`
    // and `ALLOCATE_ADDRESS`. For `ALLOCATE_ANY_PAGES`, the input is ignored, so we must not read
    // from `*memory` (it may be uninitialized).
    let address = match allocation_type {
        efi::ALLOCATE_MAX_ADDRESS | efi::ALLOCATE_ADDRESS => {
            // SAFETY: caller must ensure that "memory" is a valid, initialized pointer for these
            // allocation types. It is null-checked above.
            unsafe { memory.read_unaligned() }
        }
        _ => 0,
    };
    match core_allocate_pages(allocation_type, memory_type, pages, address, None) {
        Ok(address) => {
            // SAFETY: caller must ensure that "memory" is a valid pointer. It is null-checked above.
            unsafe { memory.write_unaligned(address) }
            efi::Status::SUCCESS
        }
        Err(status) => status.into(),
    }
}

/// Allocates pages of the specified type and returns the address through the `memory` pointer.
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY`, matching the UEFI Memory Allocation Services limit
/// documented on [`allocate_pages`]. Allocator handle creation and runtime MAT installation also
/// acquire protocol database and system table locks, respectively.
pub fn core_allocate_pages(
    allocation_type: efi::AllocateType,
    memory_type: efi::MemoryType,
    pages: NonZeroUsize,
    memory: efi::PhysicalAddress,
    alignment: Option<usize>,
) -> Result<efi::PhysicalAddress, EfiError> {
    // It is not valid to attempt to allocate these memory types
    if matches!(memory_type, efi::CONVENTIONAL_MEMORY | efi::PERSISTENT_MEMORY | efi::UNACCEPTED_MEMORY_TYPE) {
        return Err(EfiError::InvalidParameter);
    }

    let handle = AllocatorMap::handle_for_memory_type(memory_type)?;
    let alignment = alignment.unwrap_or(UEFI_PAGE_SIZE);

    let res = match ALLOCATORS.checked_lock()?.get_or_create_allocator(memory_type, handle) {
        Ok(allocator) => {
            let result = match allocation_type {
                efi::ALLOCATE_ANY_PAGES => allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, pages, alignment),
                efi::ALLOCATE_MAX_ADDRESS => {
                    allocator.allocate_pages(AllocationStrategy::TopDown(Some(memory as usize)), pages, alignment)
                }
                efi::ALLOCATE_ADDRESS => allocator.allocate_pages(
                    AllocationStrategy::Address(PageFrameNumber::from_base_address(memory as usize)?),
                    pages,
                    alignment,
                ),
                _ => Err(EfiError::InvalidParameter),
            };

            result.map(|ptr| ptr.expose_provenance().get() as efi::PhysicalAddress)
        }
        Err(err) => Err(err),
    };

    // If the memory type is runtime services code or data, we need to install the memory attributes table to reflect
    // the update. The MAT logic will decide if it is a proper time to install the MAT or not.
    match memory_type {
        efi::RUNTIME_SERVICES_CODE | efi::RUNTIME_SERVICES_DATA if res.is_ok() => {
            MemoryAttributesTable::install();
        }
        _ => {}
    }

    res
}

/// # TPL
///
/// Must be called at or below `TPL_NOTIFY` because allocator handle creation locks the protocol database.
pub fn core_get_allocator(memory_type: efi::MemoryType) -> Result<&'static UefiAllocatorWithFsb, EfiError> {
    let handle = AllocatorMap::handle_for_memory_type(memory_type)?;
    ALLOCATORS.checked_lock()?.get_or_create_allocator(memory_type, handle)
}

/// Returns the memory type for the given handle, or None if the handle is not found.
pub fn memory_type_for_handle(handle: efi::Handle) -> Option<efi::MemoryType> {
    ALLOCATORS.checked_lock().ok()?.memory_type_for_handle(handle)
}

/// Frees pages previously allocated with [`allocate_pages`].
///
/// # TPL
///
/// The UEFI specification requires `FreePages` to be called at or below `TPL_NOTIFY`.
/// Runtime MAT installation also locks the system table.
///
/// # Safety
///
/// `memory` must be a valid physical address corresponding to a previously allocated page range.
/// The caller must have exclusive ownership of the memory being freed.
unsafe extern "efiapi" fn free_pages(memory: efi::PhysicalAddress, pages: usize) -> efi::Status {
    let Some(pages) = NonZeroUsize::new(pages) else {
        return efi::Status::INVALID_PARAMETER;
    };
    // SAFETY: The caller is responsible for ensuring `memory` is a valid, previously allocated address.
    match unsafe {
        core_free_pages(
            match PageFrameNumber::from_base_address((memory) as usize) {
                Ok(frame) => frame,
                Err(_) => return efi::Status::INVALID_PARAMETER,
            },
            pages,
        )
    } {
        Ok(()) => efi::Status::SUCCESS,
        Err(status) => status.into(),
    }
}

/// Frees pages previously allocated with [`core_allocate_pages`].
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY`, matching the UEFI Memory Allocation Services limit
/// documented on [`free_pages`]. Runtime MAT installation also locks the system table.
///
/// # Safety
///
/// `memory` must be a valid physical address corresponding to a previously allocated page range.
/// The caller must have exclusive ownership of the memory being freed.
pub unsafe fn core_free_pages(memory: PageFrameNumber, pages: NonZeroUsize) -> Result<(), EfiError> {
    let memory_pfn = memory;
    let memory = memory.as_base_address() as u64;
    let size = match pages.get().checked_mul(UEFI_PAGE_SIZE) {
        Some(size) => size,
        None => return Err(EfiError::InvalidParameter),
    };

    if memory.checked_add(size as u64).is_none() {
        return Err(EfiError::InvalidParameter);
    }

    if memory.checked_rem(UEFI_PAGE_SIZE as efi::PhysicalAddress) != Some(0) {
        return Err(EfiError::InvalidParameter);
    }

    let allocators = ALLOCATORS.checked_lock()?;

    let mut memory_type = efi::CONVENTIONAL_MEMORY;

    // SAFETY: caller must ensure that memory is a valid address and that they have
    // exclusive ownership of this memory. It is validated above.
    let res = unsafe {
        let mut result = Err(EfiError::NotFound);
        for allocator in STATIC_ALLOCATORS.iter().map(|(allocator, _)| *allocator).chain(allocators.iter_dynamic()) {
            memory_type = allocator.memory_type();
            match allocator.free_pages(memory_pfn, pages) {
                Ok(()) => {
                    result = Ok(());
                    break;
                }
                Err(EfiError::AccessDenied) => return Err(EfiError::AccessDenied),
                Err(_) => continue,
            }
        }
        result
    };

    // Release the lock on allocators, as it raises the TPL to TPL_HIGH_LEVEL. During the MAT install, it will attempt
    // to lock the system tables, which will result in an attempt to raise the TPL to a lower level because the system
    // tables are locked at TPL_NOTIFY
    drop(allocators);

    // If the memory type is runtime services code or data, we need to install the memory attributes table to reflect
    // the update. The MAT logic will decide if it is a proper time to install the MAT or not.
    match memory_type {
        efi::RUNTIME_SERVICES_CODE | efi::RUNTIME_SERVICES_DATA if res.is_ok() => {
            MemoryAttributesTable::install();
        }
        _ => {}
    }

    res
}

/// # Safety
///
/// The caller must ensure that `destination` and `source` are valid pointers for `length` bytes
unsafe extern "efiapi" fn copy_mem(destination: *mut c_void, source: *mut c_void, length: usize) {
    if length == 0 {
        return;
    }
    debug_assert!(!destination.is_null(), "copy_mem called with null destination and non-zero length");
    debug_assert!(!source.is_null(), "copy_mem called with null source and non-zero length");
    if destination.is_null() || source.is_null() {
        return;
    }
    // SAFETY: caller must ensure that the source and destination are valid for length bytes.
    //         destination and source have been null-checked above.
    unsafe { core::ptr::copy(source.cast::<u8>(), destination.cast::<u8>(), length) }
}

/// # Safety
///
/// The caller must ensure that `buffer` is a valid pointer to a contiguous region of at least
/// `size` bytes.
unsafe extern "efiapi" fn set_mem(buffer: *mut c_void, size: usize, value: u8) {
    if size == 0 {
        return;
    }
    debug_assert!(!buffer.is_null(), "set_mem called with null buffer and non-zero size");
    if buffer.is_null() {
        return;
    }
    // SAFETY: caller must ensure that the buffer is valid for size bytes.
    //         buffer has been null-checked above.
    unsafe {
        let dst_buffer = from_raw_parts_mut(buffer.cast::<u8>(), size);
        dst_buffer.fill(value);
    }
}

/// Returns the current UEFI memory map.
///
/// # Safety
///
/// `memory_map_size` must be a valid pointer to a `usize` indicating the buffer size.
/// `memory_map` must point to a writable buffer of at least `*memory_map_size` bytes, or be null
/// (in which case only the required size is returned). `map_key`, `descriptor_size`, and
/// `descriptor_version` must each be valid pointers or null.
unsafe extern "efiapi" fn get_memory_map(
    memory_map_size: *mut usize,
    memory_map: *mut efi::MemoryDescriptor,
    map_key: *mut usize,
    descriptor_size: *mut usize,
    descriptor_version: *mut u32,
) -> efi::Status {
    if memory_map_size.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    if !descriptor_size.is_null() {
        // SAFETY: caller must ensure that descriptor_size is a valid pointer if it is not null.
        unsafe { descriptor_size.write_unaligned(mem::size_of::<efi::MemoryDescriptor>()) };
    }

    if !descriptor_version.is_null() {
        // SAFETY: caller must ensure that descriptor_version is a valid pointer if it is not null.
        unsafe { descriptor_version.write_unaligned(efi::MEMORY_DESCRIPTOR_VERSION) };
    }

    // SAFETY: caller must ensure that memory_map_size is a valid pointer. It is null-checked above.
    let map_size = unsafe { memory_map_size.read_unaligned() };

    // Account for additional descriptors that may be produced during bin splitting.
    let Ok(bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        return efi::Status::ACCESS_DENIED;
    };
    let bin_extra_descriptors = bin_manager.max_additional_descriptors();
    drop(bin_manager);
    let base_descriptor_count = match GCD.memory_descriptor_count_for_efi_memory_map() {
        Ok(count) => count,
        Err(err) => return err.into(),
    };
    let total_descriptor_count = base_descriptor_count + bin_extra_descriptors;
    let required_map_size = total_descriptor_count * mem::size_of::<efi::MemoryDescriptor>();
    debug_assert!(required_map_size != 0);
    if required_map_size == 0 {
        return efi::Status::NOT_FOUND;
    }
    // SAFETY: caller must ensure that memory_map_size is a valid pointer. It is null-checked above.
    unsafe { memory_map_size.write_unaligned(required_map_size) };
    if map_size < required_map_size {
        return efi::Status::BUFFER_TOO_SMALL;
    }

    if memory_map.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let descriptor_count = map_size / mem::size_of::<efi::MemoryDescriptor>();

    // SAFETY: caller must ensure that memory_map is a valid pointer for at least descriptor_count elements.
    // It is null-checked above and the size has been validated.
    let buffer = unsafe { slice::from_raw_parts_mut(memory_map, descriptor_count) };

    let actual_count = match GCD.populate_efi_memory_map(buffer, false) {
        Ok(count) => count,
        Err(err) => return err.into(),
    };

    // Apply memory bin descriptors: convert free memory within bin regions to the bin's type.
    let Ok(bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        return efi::Status::ACCESS_DENIED;
    };
    let actual_count = bin_manager.apply_bin_descriptors(buffer, actual_count);
    drop(bin_manager);

    let actual_map_size = actual_count * mem::size_of::<efi::MemoryDescriptor>();

    // Write back the actual map size after merging
    // SAFETY: caller must ensure that memory_map_size is a valid pointer. It is null-checked above.
    unsafe { memory_map_size.write_unaligned(actual_map_size) };

    // SAFETY: caller must ensure that map_key is a valid pointer if it is not null.
    unsafe {
        if !map_key.is_null() {
            let memory_map_as_bytes = slice::from_raw_parts(memory_map.cast::<u8>(), actual_map_size);
            let key = match GCD.set_last_efi_memory_map_key(memory_map_as_bytes) {
                Ok(key) => key,
                Err(err) => return err.into(),
            };
            log::debug!(target: "efi_memory_map", "Calculated EFI memory map key: {key:#X}");
            map_key.write_unaligned(key);
        }
    }

    log::debug!(target: "efi_memory_map", "EFI_MEMORY_MAP: \n{:?}", MemoryDescriptorSlice(
        buffer.get(..actual_count).expect("actual_count <= buffer.len() from populate_efi_memory_map")
    ));

    if log::log_enabled!(target: "memory_bin", log::Level::Debug) {
        dump_memory_bin_stats();
    }

    if log::log_enabled!(target: "allocations", log::Level::Trace) {
        dump_allocator_details();
    }

    efi::Status::SUCCESS
}

/// Dumps bin manager peak tracking data at debug level.
#[cfg_attr(coverage, coverage(off))]
fn dump_memory_bin_stats() {
    let Ok(bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        return;
    };
    if bin_manager.is_initialized() {
        log::debug!(target: "memory_bin", "Bin manager table (peak tracking for BDS):");
        for entry in bin_manager.memory_type_information() {
            log::debug!(
                target: "memory_bin",
                "  {} pages={}",
                crate::memory_bin::memory_type_name(entry.memory_type),
                entry.number_of_pages
            );
        }
    }
}

/// Dumps per-allocator page counts at trace level.
#[cfg_attr(coverage, coverage(off))]
fn dump_allocator_details() {
    log::trace!(target: "allocations", "Allocator page counts:");
    for (alloc, _) in &STATIC_ALLOCATORS {
        let Ok(stats) = alloc.stats() else {
            continue;
        };
        let reserved_free = uefi_size_to_pages!(stats.reserved_size - stats.reserved_used);
        let net_pages = stats.claimed_pages.saturating_sub(reserved_free);
        if net_pages > 0 {
            log::trace!(
                target: "allocations",
                "  {} net_pages={} (claimed={} reserved_free={})",
                crate::memory_bin::memory_type_name(alloc.memory_type()),
                net_pages,
                stats.claimed_pages,
                reserved_free
            );
        }
    }
}

pub fn terminate_memory_map(map_key: usize) -> Result<(), EfiError> {
    match GCD.get_last_efi_memory_map_key()? {
        Some(key) if key == map_key => Ok(()),
        _ => Err(EfiError::InvalidParameter),
    }
}

/// # TPL
///
/// Must be called at or below `TPL_NOTIFY` because configuration table installation locks type metadata.
/// This helper inherits the configuration table installation requirement documented on
/// [`config_tables::core_install_configuration_table`]; it is not itself a UEFI service.
#[cfg_attr(coverage, coverage(off))]
pub fn install_memory_type_info_table(system_table: &mut EfiSystemTable) -> Result<(), EfiError> {
    let bin_manager = MEMORY_BIN_MANAGER.checked_lock()?;
    if !bin_manager.is_initialized() || bin_manager.memory_type_information().is_empty() {
        log::warn!(target: "memory_bin", "No bin manager data available. Memory type information config table not installed.");
        return Ok(());
    }
    let table_ptr = bin_manager.memory_type_information().as_ptr() as *mut c_void;
    drop(bin_manager);

    config_tables::core_install_configuration_table(
        patina::pi::hob::MEMORY_TYPE_INFO_HOB_GUID.into_inner(),
        table_ptr,
        system_table,
    )
    .map(|_| ())
}

fn process_hob_allocations(hob_list: &HobList) {
    for hob in hob_list.iter() {
        match hob {
            Hob::MemoryAllocation(hob::MemoryAllocation { header: _, alloc_descriptor: desc })
            | Hob::MemoryAllocationModule(hob::MemoryAllocationModule {
                header: _,
                alloc_descriptor: desc,
                module_name: _,
                entry_point: _,
            }) => {
                log::trace!("[{}] Processing Memory Allocation HOB:\n{:#x?}\n\n", function!(), hob);

                // Some PEI implementations generate "EfiConventionalMemory" MemoryAllocationHobs as a side effect of
                // using MemoryAllocationHob structures for memory allocation tracking in PEI. These represent "freed"
                // memory, which is the default state for memory in the GCD. So we do not need to insert them here.
                if desc.memory_type == efi::CONVENTIONAL_MEMORY {
                    log::info!(
                        "Skipping Memory Allocation HOB that represents free memory at {:#x?} of length {:#x?}.",
                        desc.memory_base_address,
                        desc.memory_length
                    );
                    continue;
                }

                if desc.memory_length == 0 {
                    log::warn!("Memory Allocation HOB has a 0 length, ignoring.\n{hob:#x?}");
                    continue;
                }

                if desc.memory_base_address == 0 {
                    log::warn!(
                        "Memory Allocation HOB has a 0 base address, ignoring. Page 0 cannot be allocated:\n{hob:#x?}"
                    );
                    debug_assert!(desc.memory_base_address != 0, "Memory Allocation HOB has a 0 base address.");
                    continue;
                }

                //Use allocate_pages here to record these allocations and keep the allocator stats up to date.
                //Note: PI spec 1.8 III-5.4.1.1 stipulates that memory allocations must have page-granularity,
                //which allows us to use allocate_pages. Check and warn if an allocation doesn't meet the alignment
                //criteria and skip it.
                if (desc.memory_base_address & UEFI_PAGE_MASK as u64) != 0
                    || (desc.memory_length & UEFI_PAGE_MASK as u64) != 0
                {
                    log::warn!("Memory Allocation HOB has invalid address or length granularity:\n{hob:#x?}");
                    debug_assert!(
                        (desc.memory_base_address & UEFI_PAGE_MASK as u64) == 0
                            && (desc.memory_length & UEFI_PAGE_MASK as u64) == 0,
                        "Memory Allocation HOB has invalid address or length granularity."
                    );
                    continue;
                }

                let address = desc.memory_base_address;

                if let Ok(gcd_desc) =
                    GCD.get_memory_descriptor_for_address(address, |d, _| d.memory_type != GcdMemoryType::NonExistent)
                {
                    // we found the region in the GCD, so we can allocate it
                    if gcd_desc.base_address == desc.memory_base_address
                        && gcd_desc.length == desc.memory_length
                        && gcd_desc.image_handle != INVALID_HANDLE
                    {
                        // check to see if a duplicate HOB has already added this allocation
                        log::trace!(
                            "Duplicate allocation HOB at {:#x?} of length {:#x?}. Skipping allocation.",
                            desc.memory_base_address,
                            desc.memory_length
                        );
                        continue;
                    }
                    let alloc_res = match gcd_desc.memory_type {
                        // if this is system memory, we use core_allocate_pages to allocate it
                        // so that we can track the allocation in the allocator
                        GcdMemoryType::SystemMemory => {
                            NonZeroUsize::new(uefi_size_to_pages!(desc.memory_length as usize))
                                .ok_or(EfiError::InvalidParameter)
                                .and_then(|pages| {
                                    core_allocate_pages(efi::ALLOCATE_ADDRESS, desc.memory_type, pages, address, None)
                                })
                        }
                        GcdMemoryType::NonExistent | GcdMemoryType::Unaccepted => {
                            // we can't allocate memory in a non-existent or unaccepted memory type
                            log::error!(
                                "Memory Allocation HOB specifies a non-existent or unaccepted memory type: {:#x?}. Cannot allocate memory.",
                                desc.memory_type
                            );
                            continue;
                        }
                        // for all other memory types, we can allocate it directly in the GCD
                        // because they are not managed by the allocators
                        _ => NonZeroUsize::new(uefi_size_to_pages!(desc.memory_length as usize))
                            .ok_or(EfiError::InvalidParameter)
                            .and_then(|page_count| {
                                GCD.allocate_memory_space(
                                    AllocationStrategy::Address(PageFrameNumber::from_base_address(
                                        desc.memory_base_address as usize,
                                    )?),
                                    gcd_desc.memory_type,
                                    0,
                                    page_count,
                                    protocol_db::DXE_CORE_HANDLE,
                                    None,
                                )
                            })
                            .map(|address| address as efi::PhysicalAddress),
                    };

                    if let Err(err) = alloc_res {
                        if err == EfiError::NotFound && desc.name != patina::BinaryGuid::ZERO {
                            // Guided Memory Allocation Hobs are typically MemoryAllocationModule or
                            // MemoryAllocationStack HOBs which have corresponding non-guided allocation HOBs
                            // associated with them; they are rejected as duplicates if we attempt to log them.
                            // Only log trace messages for these.
                            log::trace!(
                                "Failed to allocate memory space for memory allocation HOB at {:#x?} of length {:#x?}. Error: {:x?}",
                                desc.memory_base_address,
                                desc.memory_length,
                                err
                            );
                        } else {
                            log::error!(
                                "Failed to allocate memory space for memory allocation HOB at {:#x?} of length {:#x?}. Error: {:x?}",
                                desc.memory_base_address,
                                desc.memory_length,
                                err
                            );
                        }
                        continue;
                    }
                } else {
                    log::error!(
                        "Failed to get memory descriptor for address {address:#x?} in GCD specified in Memory Allocation HOB:\n{hob:#x?}. Cannot allocate memory."
                    );
                    continue;
                }
            }
            _ => continue,
        }
    }

    // now that we've processed HOBs, lets allocate page 0 because we are going to use it for null pointer detection
    // if we don't allocate it, bootloaders may try to allocate it (as they often allocate by address from what the
    // EFI_MEMORY_MAP reports as EfiConventionalMemory), which will cause a failure that is unnecessary. We do this
    // after HOB processing because we want to ensure that the GCD is fully populated with the memory map
    // before we allocate page 0, as it may not live in system memory, in which case we cannot allocate it.
    match GCD.get_memory_descriptor_for_address(0, |d, _| d.memory_type != GcdMemoryType::NonExistent) {
        Ok(desc) if desc.memory_type == GcdMemoryType::SystemMemory => {
            let address: efi::PhysicalAddress = 0;

            // SAFETY: `address` is a local variable set to 0 for null pointer detection and this is
            // valid expected usage.
            let status =
                core_allocate_pages(efi::ALLOCATE_ADDRESS, efi::BOOT_SERVICES_DATA, NonZeroUsize::MIN, address, None);

            if status.is_err() {
                // if we failed, we should just continue, we will still unmap page 0, but it will be possible to
                // allocate by another entity, which is dangerous.
                log::warn!(
                    "Failed to allocate page 0 for null pointer detection. It will still be unmapped but something may attempt to allocate it by address."
                );
            }
        }
        _ => {
            // if we got here, then page 0 is not part of system memory, it may be absent entirely, or the platform may
            // have this reserved or marked as MMIO. That is a dangerous configuration, because we will unmap it
            // regardless of being able to allocate it.
            log::info!(
                "Page 0 is not part of system memory, it cannot be allocated. It will still be unmapped to use for null pointer detection."
            );
        }
    }
}

/// Initializes memory support
///
/// This routine sets the boot services routines for memory allocation and does initial configuration of the allocators.
/// In particular, this includes reserving a block of pages for each allocator according to the configuration specified
/// by the platform in the form of the `MEMORY_TYPE_INFO` HOB. This allows the platform to reserve blocks of memory for
/// memory types that must be stable across S4 resume flows. By reserving additional space beyond what is required, the
/// memory map reported to the OS can be stable even in the face of small variations in memory from boot-to-boot, which
/// helps to avoid S4 failure due to memory map change.
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY` because memory bin reservation can create allocator handles.
pub fn init_memory_support(hob_list: &HobList) {
    // Add the rest of the system resources to the GCD.
    // Caution: care must be taken to ensure no allocations occur after this call but before the allocation hobs are
    // processed - otherwise they could occupy space corresponding to a pre-DXE memory allocation that has not yet been
    // reserved.
    gcd::add_hob_resource_descriptors_to_gcd(hob_list);

    // Process pre-DXE allocations from the Hob list
    process_hob_allocations(hob_list);

    // After this point the GCD and existing allocations are fully processed and it is safe to arbitrarily allocate.

    // Initialize memory bins from the Memory Type Information HOB if present.
    if let Some(memory_type_info) = crate::memory_bin::extract_memory_type_info_from_hob(hob_list) {
        log::info!(target: "memory_bin", "Memory Type Information HOB found with {} entries.", memory_type_info.len());

        initialize_memory_bins(hob_list, &memory_type_info);
        seed_bin_statistics_from_hobs(hob_list);
    }
}

/// Initializes memory bins from HOB data.
///
/// Bins are initialized from a contiguous address range and then claimed per-type via
/// `reserve_bin_ranges`. The range is resolved in priority order:
///
/// 1. PEI-provided bins: A Resource Descriptor HOB with the `MemoryTypeInformation` owner GUID
///    provides a pre-allocated range from PEI.
/// 2. DXE-allocated bins: If no PEI range exists, a single contiguous block is allocated from the
///    GCD, freed back, and used as the range.
///
/// Note: A local `MemoryBinManager` is used during initialization to avoid holding the global lock
/// during GCD allocations (which would cause re-entrant lock panics since allocation recording also
/// acquires the lock).
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY` because bin reservation can create allocator handles.
#[cfg_attr(coverage, coverage(off))]
fn initialize_memory_bins(hob_list: &HobList, memory_type_info: &[EFiMemoryTypeInformation]) {
    let Ok(bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        log::warn!(target: "memory_bin", "Memory bin initialization skipped: bin manager is in use");
        return;
    };
    if bin_manager.is_initialized() {
        return;
    }
    drop(bin_manager);

    // Resolve the overall bin block to either PEI-provided or DXE-allocated.
    let bin_range =
        find_pei_bin_range(hob_list, memory_type_info).or_else(|| allocate_contiguous_bin_range(memory_type_info));

    let Some((start, length)) = bin_range else {
        log::warn!(target: "memory_bin", "No bin range available. Memory bins will not be initialized.");
        return;
    };

    let mut local_manager = MemoryBinManager::new();
    if !local_manager.initialize_from_range(start, length, memory_type_info) {
        log::warn!(target: "memory_bin", "Failed to initialize bins from range at {start:#X}, length {length:#X}.");
        return;
    }

    let Ok(mut bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        log::warn!(target: "memory_bin", "Memory bin initialization skipped: bin manager is in use");
        return;
    };
    *bin_manager = local_manager;
    drop(bin_manager);
    reserve_bin_ranges();
}

/// Attempts to find a PEI-provided bin range from a Resource Descriptor HOB.
#[cfg_attr(coverage, coverage(off))]
fn find_pei_bin_range(
    hob_list: &HobList,
    memory_type_info: &[EFiMemoryTypeInformation],
) -> Option<(efi::PhysicalAddress, u64)> {
    let (start, length) = crate::memory_bin::find_memory_type_info_resource_hob(hob_list, memory_type_info)?;
    log::info!(target: "memory_bin", "Found PEI bin region at {start:#X}, length {length:#X}.");
    Some((start, length))
}

/// Allocates a single contiguous block from the GCD for all bin types.
///
/// The block is freed back to the GCD immediately so that it can be reclaimed for per-type ranges.
#[cfg_attr(coverage, coverage(off))]
fn allocate_contiguous_bin_range(memory_type_info: &[EFiMemoryTypeInformation]) -> Option<(efi::PhysicalAddress, u64)> {
    log::info!(target: "memory_bin", "No PEI bin region found. Allocating a contiguous bin range from the GCD.");

    let alloc_size = MemoryBinManager::contiguous_alloc_size(memory_type_info)?;
    let page_count = NonZeroUsize::new(uefi_size_to_pages!(alloc_size))
        .ok_or(EfiError::InvalidParameter)
        .inspect_err(|err| log::error!("Invalid contiguous bin allocation size {alloc_size:#x}: {err:?}"))
        .ok()?;
    let max_granularity = MemoryBinManager::max_granularity(memory_type_info);
    let align_shift = max_granularity.trailing_zeros() as usize;

    let temp_handle = memory_type_info
        .iter()
        .find(|e| e.number_of_pages > 0 && (e.memory_type as usize) < EFI_MAX_MEMORY_TYPE)
        .and_then(|e| AllocatorMap::handle_for_memory_type(e.memory_type).ok())?;

    let addr = GCD
        .allocate_memory_space(
            DEFAULT_ALLOCATION_STRATEGY,
            GcdMemoryType::SystemMemory,
            align_shift,
            page_count,
            temp_handle,
            None,
        )
        .inspect_err(|err| {
            log::warn!(
                target: "memory_bin",
                "Failed to allocate contiguous bin range ({alloc_size:#X} bytes) from GCD: {err:?}"
            );
        })
        .ok()?;

    // Free the block so reserve_bin_ranges can re-claim per-type ownership.
    let _ = GCD.free_memory_space(
        PageFrameNumber::from_base_address(addr)
            .inspect_err(|error| log::error!("Invalid page address: {error}"))
            .ok()?,
        page_count,
    );

    Some((addr as efi::PhysicalAddress, alloc_size as u64))
}

/// Seeds bin statistics from PEI Memory Allocation HOBs marked with `MEMORY_TYPE_INFO_HOB_GUID`.
///
/// These HOBs indicate allocations made by PEI's bin-aware allocator and need to be accounted
/// for in the bin statistics.
fn seed_bin_statistics_from_hobs(hob_list: &HobList) {
    let Ok(mut bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        log::warn!(target: "memory_bin", "Memory bin statistics unavailable: bin manager is in use");
        return;
    };
    let mut seeded_count = 0u32;

    for hob_entry in hob_list.iter() {
        let desc = match hob_entry {
            Hob::MemoryAllocation(hob::MemoryAllocation { header: _, alloc_descriptor: desc })
            | Hob::MemoryAllocationModule(hob::MemoryAllocationModule {
                header: _,
                alloc_descriptor: desc,
                module_name: _,
                entry_point: _,
            }) if desc.name == MEMORY_TYPE_INFO_HOB_GUID.into_inner() => desc,
            _ => continue,
        };

        if desc.memory_type == efi::CONVENTIONAL_MEMORY || desc.memory_length == 0 {
            continue;
        }

        let pages = uefi_size_to_pages!(desc.memory_length);
        bin_manager.seed_statistics_from_hob(desc.memory_type, pages);
        seeded_count += 1;
    }

    log::info!(target: "memory_bin", "Seeded bin statistics from {seeded_count} PEI Memory Allocation HOBs.");
}

/// Claims free GCD pages within each bin range for the corresponding bin type's allocator.
///
/// For each active bin, walks the GCD blocks within the bin's address range and:
/// - Free blocks are claimed with `allocate_memory_space()` at the exact address with the bin
///   type's allocator handle, then `free_memory_space_preserving_ownership()` is used to release the
///   pages while retaining GCD ownership. This prevents other allocators from expanding into the bin range.
/// - Same-type allocated blocks are logged as expected (PEI allocations within the bin).
/// - Different-type allocated blocks are logged as an error with `debug_assert` (should not happen, but
///   the allocation is left in place).
/// - Partial overlaps at bin boundaries are logged as an error with `debug_assert`.
///
/// # TPL
///
/// Must be called at or below `TPL_NOTIFY` because allocator handle creation locks the protocol database.
fn reserve_bin_ranges() {
    let Ok(bin_manager) = MEMORY_BIN_MANAGER.checked_lock() else {
        log::warn!(target: "memory_bin", "Cannot reserve memory bins: bin manager is in use");
        return;
    };
    let bins: Vec<(efi::MemoryType, efi::PhysicalAddress, efi::PhysicalAddress, u64)> =
        bin_manager.active_bins().collect();
    drop(bin_manager);

    for (memory_type, bin_base, bin_max, bin_pages) in bins {
        let bin_end = bin_max + 1; // exclusive end
        let bin_len = (bin_end - bin_base) as usize;
        let mut claimed_pages: usize = 0;
        let mut same_type_pages: usize = 0;
        let mut conflicting_pages: usize = 0;

        let handle = match AllocatorMap::handle_for_memory_type(memory_type) {
            Ok(h) => h,
            Err(err) => {
                log::error!(
                    target: "memory_bin",
                    "Failed to get handle for bin[{}] {}: {:?}",
                    memory_type,
                    crate::memory_bin::memory_type_name(memory_type),
                    err
                );
                continue;
            }
        };

        log::info!(
            target: "memory_bin",
            "Reserving bin[{}] {} range=[{:#X}..{:#X}] ({} pages)",
            memory_type,
            crate::memory_bin::memory_type_name(memory_type),
            bin_base,
            bin_max,
            bin_pages
        );

        for desc_result in GCD.iter(bin_base as usize, bin_len) {
            let desc = match desc_result {
                Ok(d) => d,
                Err(_) => continue,
            };

            // Compute the overlap between this GCD block and the bin range.
            let block_start = desc.base_address.max(bin_base);
            let block_end = (desc.base_address + desc.length).min(bin_end);
            if block_start >= block_end {
                continue;
            }
            let block_len = (block_end - block_start) as usize;
            let block_pages = uefi_size_to_pages!(block_len);

            // Log partial overlaps with allocated blocks of a different type.
            if (desc.base_address < bin_base || (desc.base_address + desc.length) > bin_end)
                && desc.image_handle != INVALID_HANDLE
            {
                let allocated_type = memory_type_for_handle(desc.image_handle);
                if let Some(alloc_type) = allocated_type
                    && alloc_type != memory_type
                {
                    let desc_end = desc.base_address + desc.length;
                    log::error!(
                        target: "memory_bin",
                        "Partial overlap in bin[{}] {}: GCD block [{:#X}..{:#X}) extends beyond bin [{:#X}..{:#X}), type={}",
                        memory_type,
                        crate::memory_bin::memory_type_name(memory_type),
                        desc.base_address,
                        desc_end,
                        bin_base,
                        bin_end,
                        crate::memory_bin::memory_type_name(alloc_type),
                    );
                    debug_assert!(
                        false,
                        "Partial overlap in bin[{}]: GCD block [{:#X}..{:#X}) extends beyond bin [{:#X}..{:#X})",
                        memory_type, desc.base_address, desc_end, bin_base, bin_end,
                    );
                    conflicting_pages += block_pages;
                    continue;
                }
            }

            if desc.image_handle == INVALID_HANDLE && desc.memory_type == GcdMemoryType::SystemMemory {
                // Free block within the bin range by claiming it at the exact address via GCD with
                // ownership preservation. This allocates the pages with the bin type's allocator
                // handle, then frees them while retaining the handle so other allocators cannot
                // expand into these pages.
                match NonZeroUsize::new(uefi_size_to_pages!(block_len)).ok_or(EfiError::InvalidParameter).and_then(
                    |page_count| {
                        GCD.allocate_memory_space(
                            AllocationStrategy::Address(PageFrameNumber::from_base_address(block_start as usize)?),
                            GcdMemoryType::SystemMemory,
                            0,
                            page_count,
                            handle,
                            None,
                        )
                    },
                ) {
                    Ok(_) => {
                        if let Err(err) = NonZeroUsize::new(uefi_size_to_pages!(block_len))
                            .ok_or(EfiError::InvalidParameter)
                            .and_then(|page_count| {
                                GCD.free_memory_space_preserving_ownership(
                                    PageFrameNumber::from_base_address(block_start as usize)?,
                                    page_count,
                                )
                            })
                        {
                            log::error!(
                                target: "memory_bin",
                                "Failed to free-with-ownership bin pages at {block_start:#X}: {err:?}"
                            );
                        }
                        claimed_pages += block_pages;
                    }
                    Err(err) => {
                        log::warn!(
                            target: "memory_bin",
                            "Failed to claim bin pages at {block_start:#X} ({block_pages} pages): {err:?}"
                        );
                    }
                }
            } else if desc.image_handle != INVALID_HANDLE {
                // Check if the allocated block is the correct type.
                let allocated_type = memory_type_for_handle(desc.image_handle);
                if let Some(alloc_type) = allocated_type {
                    if alloc_type == memory_type {
                        same_type_pages += block_pages;
                    } else {
                        conflicting_pages += block_pages;
                        log::error!(
                            target: "memory_bin",
                            "Conflicting allocation in bin[{}] {} range: [{:#X}..{:#X}) is {} (expected {})",
                            memory_type,
                            crate::memory_bin::memory_type_name(memory_type),
                            block_start,
                            block_end,
                            crate::memory_bin::memory_type_name(alloc_type),
                            crate::memory_bin::memory_type_name(memory_type),
                        );
                        debug_assert!(
                            false,
                            "Conflicting allocation in bin[{}] range: [{:#X}..{:#X}) is {} (expected {})",
                            memory_type,
                            block_start,
                            block_end,
                            crate::memory_bin::memory_type_name(alloc_type),
                            crate::memory_bin::memory_type_name(memory_type),
                        );
                    }
                }
            }
        }

        log::info!(
            target: "memory_bin",
            "Reserved bin[{}] {}: claimed={} pages, existing={} pages, conflicting={} pages (of {} total)",
            memory_type,
            crate::memory_bin::memory_type_name(memory_type),
            claimed_pages,
            same_type_pages,
            conflicting_pages,
            bin_pages
        );

        // Set the reserved range so allocations prefer the bin and frees preserve ownership.
        match ALLOCATORS
            .checked_lock()
            .map_err(patina::error::EfiError::from)
            .and_then(|mut allocators| allocators.get_or_create_allocator(memory_type, handle))
        {
            Ok(allocator) => {
                if let Err(err) = allocator.set_reserved_range(bin_base..bin_end) {
                    log::error!(
                        target: "memory_bin",
                        "Failed to set reserved range for bin[{}] {} [{:#X}..{:#X}): {:?}",
                        memory_type,
                        crate::memory_bin::memory_type_name(memory_type),
                        bin_base,
                        bin_end,
                        err
                    );
                }
            }
            Err(err) => {
                log::error!(
                    target: "memory_bin",
                    "Failed to get allocator for bin[{}] {}: {:?}",
                    memory_type,
                    crate::memory_bin::memory_type_name(memory_type),
                    err
                );
            }
        }
    }
}

pub fn install_memory_services(st: &mut EfiSystemTable) {
    let mut bs = st.boot_services().get();
    bs.allocate_pages = allocate_pages;
    bs.free_pages = free_pages;
    bs.allocate_pool = allocate_pool;
    bs.free_pool = free_pool;
    bs.copy_mem = copy_mem;
    bs.set_mem = set_mem;
    bs.get_memory_map = get_memory_map;
    st.boot_services().set(bs);
}

// Resets the ALLOCATOR map to empty and resets the static allocators for test purposes.
// SAFETY: caller must ensure that they have exclusive access such that no other context
// can modify any global state while it's being reset. A global lock is required.
#[cfg(test)]
pub(crate) unsafe fn reset_allocators() {
    // SAFETY: call resets global allocator state. Should only be called when no
    // allocations are active. A lock is used to ensure exclusive access preventing
    // use while reset occurs.
    unsafe { ALLOCATORS.checked_lock().expect("test allocator map unlocked").reset() };
    MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked").reset();
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {

    use crate::{
        gcd,
        test_support::{self, build_test_hob_list},
    };

    use super::*;
    use patina::pi::{
        dxe_services, guid as pi_guids,
        hob::{GUID_EXTENSION, GuidHob, Hob, HobHeader},
    };
    use patina::standard::efi;

    enum GcdInit {
        /// Initializes a simple test GCD (via `init_test_gcd()`) with the given size.
        WithSize(usize),
        /// Initializes a GCD with the given HOB list size (via `build_test_hob_list()`).
        WithHobList(usize),
    }

    /// Initializes global state with either a test GCD or a HOB list, then runs the given
    /// closure `f` with the physical HOB list pointer (or null if a test GCD was used).
    ///
    /// Cleans up global state after `f` returns.
    fn with_locked_state<F: Fn(*const c_void) + std::panic::RefUnwindSafe>(gcd_init: GcdInit, f: F) {
        test_support::with_clean_global_lock(|| {
            let physical_hob_list = match gcd_init {
                GcdInit::WithSize(gcd_size) => {
                    // SAFETY: multiple functions modify global state. Functions are
                    // called within a global lock to ensure exclusive access during
                    // initialization.
                    unsafe {
                        test_support::init_test_logger();
                        test_support::init_test_gcd(Some(gcd_size));
                        test_support::init_test_protocol_db();
                        test_support::reset_allocators();
                    }
                    core::ptr::null()
                }
                GcdInit::WithHobList(hob_size) => {
                    let physical_hob_list = build_test_hob_list(hob_size as u64);
                    // SAFETY: multiple functions modify global state. Functions are
                    // called within a global lock to ensure exclusive access during
                    // initialization.
                    unsafe {
                        test_support::init_test_logger();
                        gcd::init_gcd(physical_hob_list);
                        test_support::init_test_protocol_db();
                        test_support::reset_allocators();
                    }
                    physical_hob_list
                }
            };

            f(physical_hob_list);
        })
        .unwrap();
    }

    /// Finds a bin by memory type from a collected `active_bins()` list and returns `(base, max)`.
    ///
    /// Panics with a descriptive message if the bin is not found.
    fn find_bin_range(
        bins: &[(efi::MemoryType, efi::PhysicalAddress, efi::PhysicalAddress, u64)],
        memory_type: efi::MemoryType,
    ) -> (efi::PhysicalAddress, efi::PhysicalAddress) {
        let (_, base, max, _) = bins
            .iter()
            .find(|(mt, _, _, _)| *mt == memory_type)
            .unwrap_or_else(|| panic!("Expected bin for memory type {memory_type:#X} not found"));
        (*base, *max)
    }

    fn bin_usage(memory_type: efi::MemoryType) -> (u64, u32) {
        let manager = MEMORY_BIN_MANAGER.checked_lock().expect("memory bin manager should be available");
        let peak = manager
            .memory_type_information()
            .iter()
            .find(|entry| entry.memory_type == memory_type)
            .unwrap()
            .number_of_pages;
        (manager.current_pages_for_type(memory_type), peak)
    }

    #[test]
    fn pool_bin_usage_should_include_spillover_and_page_allocations() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_| {
            let memory_type = efi::ACPI_RECLAIM_MEMORY;
            initialize_memory_bins(
                &HobList::default(),
                &[EFiMemoryTypeInformation { memory_type, number_of_pages: 1 }],
            );

            let page = core_allocate_pages(efi::ALLOCATE_ANY_PAGES, memory_type, NonZeroUsize::MIN, 0, None).unwrap();
            let pool_size = 0x23C162;
            let buffer = core_allocate_pool(memory_type, pool_size).unwrap();
            let allocator = core_get_allocator(memory_type).unwrap();
            assert!(!allocator.reserved_range().unwrap().unwrap().contains(&(buffer as efi::PhysicalAddress)));

            let granularity_pages = uefi_size_to_pages!(MemoryBinManager::granularity_for_type(memory_type));
            let page_pages = granularity_pages as u64;
            let pool_pages = (uefi_size_to_pages!(pool_size).div_ceil(granularity_pages) * granularity_pages) as u64;
            let peak = (pool_pages + page_pages) as u32;
            assert_eq!(bin_usage(memory_type), (pool_pages + page_pages, peak));

            // SAFETY: page and buffer were allocated above and have not been freed.
            unsafe {
                core_free_pages(
                    PageFrameNumber::from_base_address((page) as usize).expect("page-aligned test address"),
                    NonZeroUsize::MIN,
                )
                .unwrap();
                core_free_pool(core::ptr::NonNull::new(buffer).unwrap()).unwrap();
            }
            // Large pool allocations return their pages to the GCD when freed.
            assert_eq!(bin_usage(memory_type), (0, peak));

            let reused = core_allocate_pool(memory_type, pool_size).unwrap();
            assert_eq!(bin_usage(memory_type), (pool_pages, peak));
            // SAFETY: reused was allocated above and has not been freed.
            unsafe { core_free_pool(core::ptr::NonNull::new(reused).unwrap()).unwrap() };
        });
    }

    #[test]
    fn pool_bin_usage_should_count_shared_backing_pages_once() {
        for memory_type in [
            efi::ACPI_RECLAIM_MEMORY,
            efi::ACPI_MEMORY_NVS,
            efi::RESERVED_MEMORY_TYPE,
            efi::RUNTIME_SERVICES_DATA,
            efi::RUNTIME_SERVICES_CODE,
        ] {
            with_locked_state(GcdInit::WithSize(0x1000000), |_| {
                initialize_memory_bins(
                    &HobList::default(),
                    &[EFiMemoryTypeInformation { memory_type, number_of_pages: 0x40 }],
                );

                let first = core_allocate_pool(memory_type, 16).unwrap();
                let allocator = core_get_allocator(memory_type).unwrap();
                // Expansion size depends on the architecture granularity and FSB metadata.
                let backing_pages = uefi_size_to_pages!(allocator.stats().unwrap().reserved_used);
                assert!(backing_pages > 0);
                assert_eq!(bin_usage(memory_type), (backing_pages as u64, backing_pages as u32));

                let second = core_allocate_pool(memory_type, 16).unwrap();
                assert_eq!(bin_usage(memory_type), (backing_pages as u64, backing_pages as u32));

                let reserved = allocator.reserved_range().unwrap().unwrap();
                assert!(reserved.contains(&(first as efi::PhysicalAddress)));
                assert!(reserved.contains(&(second as efi::PhysicalAddress)));

                // SAFETY: first and second were allocated above and have not been freed.
                unsafe {
                    core_free_pool(core::ptr::NonNull::new(first).unwrap()).unwrap();
                    core_free_pool(core::ptr::NonNull::new(second).unwrap()).unwrap();
                }
                assert_eq!(bin_usage(memory_type), (backing_pages as u64, backing_pages as u32));
            });
        }
    }

    #[test]
    fn pool_bin_usage_should_not_lock_bin_manager_for_global_allocator() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_| {
            let _manager = MEMORY_BIN_MANAGER.checked_lock().expect("memory bin manager should be available");
            let buffer = core_allocate_pool(efi::BOOT_SERVICES_DATA, UEFI_PAGE_SIZE).unwrap();
            // SAFETY: buffer was allocated above and has not been freed.
            unsafe { core_free_pool(core::ptr::NonNull::new(buffer).unwrap()).unwrap() };
        });
    }

    #[test]
    #[allow(unpredictable_function_pointer_comparisons)]
    fn install_memory_support_should_populate_boot_services_ptrs() {
        with_locked_state(GcdInit::WithSize(0x4000000), |_physical_hob_list| {
            let mut st = EfiSystemTable::allocate_new_table();
            install_memory_services(&mut st);
            let bs = st.boot_services().get();
            assert!(bs.allocate_pages == allocate_pages);
            assert!(bs.free_pages == free_pages);
            assert!(bs.allocate_pool == allocate_pool);
            assert!(bs.free_pool == free_pool);
            assert!(bs.copy_mem == copy_mem);
            assert!(bs.get_memory_map == get_memory_map);
        });
    }

    #[test]
    fn init_memory_support_should_process_memory_bucket_hobs() {
        with_locked_state(GcdInit::WithHobList(0x1000000), |physical_hob_list| {
            let mut hob_list = HobList::default();
            hob_list.discover_hobs(physical_hob_list);

            let guid_hob = GuidHob {
                header: HobHeader { r#type: GUID_EXTENSION, length: 48, reserved: 0 },
                name: MEMORY_TYPE_INFO_HOB_GUID,
            };
            hob_list.push(Hob::GuidHob(
                &guid_hob,
                &[
                    // for test, pick dynamic allocators, since state is easier to clean up for those.
                    0x0d, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, //0x0100 pages of PAL_CODE
                    0x09, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, //0x0200 pages of ACPI_RECLAIM_MEMORY
                    0x0a, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, //0x0300 pages of ACPI_MEMORY_NVS
                ],
            ));

            // Required memory allocation hob for stack
            let mut stack_base_address = 0x18B000;
            stack_base_address = (physical_hob_list as u64).wrapping_add(stack_base_address);
            let stack_hob = Hob::MemoryAllocation(&patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0x00000000,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: pi_guids::MEMORY_ALLOC_STACK_HOB_GUID,
                    memory_base_address: stack_base_address,
                    memory_length: 0x2000,
                    memory_type: efi::BOOT_SERVICES_DATA,
                    reserved: Default::default(),
                },
            });
            hob_list.push(stack_hob);

            init_memory_support(&hob_list);

            let bin_manager = MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked");
            assert!(bin_manager.is_initialized(), "Bin manager should be initialized");

            // Verify bin manager has the expected bin ranges.
            let bins: Vec<_> = bin_manager.active_bins().collect();

            let (pal_base, pal_max) = find_bin_range(&bins, efi::PAL_CODE);
            assert_eq!((pal_max - pal_base + 1), 0x100 * 0x1000, "PAL_CODE bin size mismatch");

            let (reclaim_base, reclaim_max) = find_bin_range(&bins, efi::ACPI_RECLAIM_MEMORY);
            assert_eq!((reclaim_max - reclaim_base + 1), 0x200 * 0x1000, "ACPI_RECLAIM_MEMORY bin size mismatch");

            let (nvs_base, nvs_max) = find_bin_range(&bins, efi::ACPI_MEMORY_NVS);
            assert_eq!((nvs_max - nvs_base + 1), 0x300 * 0x1000, "ACPI_MEMORY_NVS bin size mismatch");
        });
    }

    #[test]
    fn seed_bin_statistics_from_hobs_should_seed_only_matching_pei_allocations() {
        // Verifies seed_bin_statistics_from_hobs():
        //   - skips HOBs whose `name` is not `MEMORY_TYPE_INFO_HOB_GUID`,
        //   - skips matching HOBs with `CONVENTIONAL_MEMORY` or zero length,
        //   - seeds bin statistics for `MemoryAllocation` HOBs with the special GUID,
        //   - seeds bin statistics for `MemoryAllocationModule` HOBs with the special GUID.
        with_locked_state(GcdInit::WithHobList(0x1000000), |physical_hob_list| {
            let mut hob_list = HobList::default();
            hob_list.discover_hobs(physical_hob_list);

            // Bin descriptor HOB activates bins for PAL_CODE, ACPI_RECLAIM, ACPI_NVS.
            let guid_hob = GuidHob {
                header: HobHeader { r#type: GUID_EXTENSION, length: 48, reserved: 0 },
                name: MEMORY_TYPE_INFO_HOB_GUID,
            };
            hob_list.push(Hob::GuidHob(
                &guid_hob,
                &[
                    0x0d, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, // 0x0100 pages PAL_CODE
                    0x09, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, // 0x0200 pages ACPI_RECLAIM
                    0x0a, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, // 0x0300 pages ACPI_NVS
                ],
            ));

            // Build a stack HOB to support memory init.
            let stack_base_address = (physical_hob_list as u64).wrapping_add(0x18B000);
            let stack_hob = Hob::MemoryAllocation(&patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: pi_guids::MEMORY_ALLOC_STACK_HOB_GUID,
                    memory_base_address: stack_base_address,
                    memory_length: 0x2000,
                    memory_type: efi::BOOT_SERVICES_DATA,
                    reserved: Default::default(),
                },
            });
            hob_list.push(stack_hob);

            init_memory_support(&hob_list);
            assert!(
                MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked").is_initialized(),
                "bin manager must be initialized"
            );

            // Build an isolated HOB list to pass to seed_bin_statistics_from_hobs().
            let mut seed_list = HobList::default();

            // Non-matching: MemoryAllocation with a different GUID. Must be ignored.
            let other_guid_alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: pi_guids::MEMORY_ALLOC_STACK_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: (16 * UEFI_PAGE_SIZE) as u64,
                    memory_type: efi::PAL_CODE,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&other_guid_alloc));

            // Non-matching HOB type.
            let unrelated_fv = patina::pi::hob::FirmwareVolume {
                header: patina::pi::hob::HobHeader {
                    r#type: patina::pi::hob::FV,
                    length: core::mem::size_of::<patina::pi::hob::FirmwareVolume>() as u16,
                    reserved: 0,
                },
                base_address: 0,
                length: 0x1000,
            };
            seed_list.push(Hob::FirmwareVolume(&unrelated_fv));

            // Matching GUID + CONVENTIONAL_MEMORY should be ignored.
            let conv_alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: (16 * UEFI_PAGE_SIZE) as u64,
                    memory_type: efi::CONVENTIONAL_MEMORY,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&conv_alloc));

            // Matching GUID + zero length should be ignored.
            let zero_len_alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: 0,
                    memory_type: efi::ACPI_MEMORY_NVS,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&zero_len_alloc));

            // Matching GUID + ACPI_MEMORY_NVS (bin). Should seed 16 pages.
            let nvs_pages: u64 = 16;
            let nvs_alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: nvs_pages * UEFI_PAGE_SIZE as u64,
                    memory_type: efi::ACPI_MEMORY_NVS,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&nvs_alloc));

            // Matching GUID via MemoryAllocationModule for PAL_CODE (bin). Should seed.
            let pal_pages: u64 = 16;
            let pal_alloc_module = patina::pi::hob::MemoryAllocationModule {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocationModule>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: pal_pages * UEFI_PAGE_SIZE as u64,
                    memory_type: efi::PAL_CODE,
                    reserved: Default::default(),
                },
                module_name: base_guids::DXE_CORE_ID,
                entry_point: 0,
            };
            seed_list.push(Hob::MemoryAllocationModule(&pal_alloc_module));

            // Matching GUID but non-bin memory type (BOOT_SERVICES_DATA). Reaches
            // seed_statistics_from_hob but is filtered there by the `special` check.
            let bsdata_alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: (16 * UEFI_PAGE_SIZE) as u64,
                    memory_type: efi::BOOT_SERVICES_DATA,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&bsdata_alloc));

            // Snapshot statistics before invoking seed_bin_statistics_from_hobs().
            let (nvs_before, pal_before, bsdata_before, rt_data_before) = {
                let bm = MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked");
                (
                    bm.current_pages_for_type(efi::ACPI_MEMORY_NVS),
                    bm.current_pages_for_type(efi::PAL_CODE),
                    bm.current_pages_for_type(efi::BOOT_SERVICES_DATA),
                    bm.current_pages_for_type(efi::RUNTIME_SERVICES_DATA),
                )
            };

            seed_bin_statistics_from_hobs(&seed_list);

            let bm = MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked");
            // Bin types with matching HOB entries should have their statistics seeded with the HOB values.
            assert_eq!(
                bm.current_pages_for_type(efi::ACPI_MEMORY_NVS),
                nvs_before + nvs_pages,
                "ACPI_MEMORY_NVS should be seeded by the matching MemoryAllocation HOB",
            );
            assert_eq!(
                bm.current_pages_for_type(efi::PAL_CODE),
                pal_before + pal_pages,
                "PAL_CODE should be seeded by the matching MemoryAllocationModule HOB",
            );
            // Non-matching, conventional, zero-length, and non-bin entries must not
            // alter their counters.
            assert_eq!(
                bm.current_pages_for_type(efi::BOOT_SERVICES_DATA),
                bsdata_before,
                "BOOT_SERVICES_DATA is non-bin and must not be seeded",
            );
            assert_eq!(
                bm.current_pages_for_type(efi::RUNTIME_SERVICES_DATA),
                rt_data_before,
                "RUNTIME_SERVICES_DATA had no matching HOB and must not be seeded",
            );
        });
    }

    #[test]
    fn seed_bin_statistics_from_hobs_should_be_a_noop_when_bin_manager_uninitialized() {
        // When the bin manager is not initialized, seed_bin_statistics_from_hobs() is a no-op,
        // so the outer function should iterate the HOB list without panicking and leave
        // statistics at zero.
        with_locked_state(GcdInit::WithSize(0x4000000), |_physical_hob_list| {
            assert!(!MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked").is_initialized());

            let mut seed_list = HobList::default();
            let alloc = patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: MEMORY_TYPE_INFO_HOB_GUID,
                    memory_base_address: 0,
                    memory_length: (16 * UEFI_PAGE_SIZE) as u64,
                    memory_type: efi::ACPI_MEMORY_NVS,
                    reserved: Default::default(),
                },
            };
            seed_list.push(Hob::MemoryAllocation(&alloc));

            seed_bin_statistics_from_hobs(&seed_list);

            let bm = MEMORY_BIN_MANAGER.checked_lock().expect("test bin manager unlocked");
            assert_eq!(bm.current_pages_for_type(efi::ACPI_MEMORY_NVS), 0);
        });
    }

    #[test]
    fn process_hob_allocations_should_handle_stack_attribute_set_failure() {
        // A stack HOB is created but the corresponding memory region is not added
        // to the GCD. This should cause set_memory_space_attributes to fail with NotFound.
        with_locked_state(GcdInit::WithHobList(0x1000000), |physical_hob_list| {
            let mut hob_list = HobList::default();
            hob_list.discover_hobs(physical_hob_list);

            // Create a stack HOB at an address NOT in the GCD (such as 0x18B000)
            let stack_base_address = 0x18B000;
            let stack_pages = 0x20;

            let stack_hob = Hob::MemoryAllocation(&patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0x00000000,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: pi_guids::MEMORY_ALLOC_STACK_HOB_GUID,
                    memory_base_address: stack_base_address,
                    memory_length: stack_pages * UEFI_PAGE_SIZE as u64,
                    memory_type: efi::BOOT_SERVICES_DATA,
                    reserved: Default::default(),
                },
            });
            hob_list.push(stack_hob);

            // This should fail to set attributes on the stack because the address
            // is not in the GCD, but should continue processing without panicking
            process_hob_allocations(&hob_list);
        });
    }

    #[test]
    fn process_hob_allocations_should_not_allocate_fv_in_system_memory() {
        // Firmware volume HOBs do not claim memory. The pre-DXE phase must describe claimed regions
        // with memory allocation HOBs instead.
        with_locked_state(GcdInit::WithHobList(0x1000000), |_physical_hob_list| {
            // Carve out a page-aligned region of free system memory from the GCD, then free it back so it
            // becomes free (unallocated) system memory. This is where the FV HOB will point.
            let fv_len = 0x10000usize; // 64 KiB
            let fv_base = GCD
                .allocate_memory_space(
                    DEFAULT_ALLOCATION_STRATEGY,
                    GcdMemoryType::SystemMemory,
                    patina::UEFI_PAGE_SHIFT,
                    NonZeroUsize::new(uefi_size_to_pages!(fv_len)).unwrap(),
                    protocol_db::DXE_CORE_HANDLE,
                    None,
                )
                .expect("Failed to reserve system memory for the FV region");
            NonZeroUsize::new(uefi_size_to_pages!(fv_len))
                .ok_or(EfiError::InvalidParameter)
                .and_then(|page_count| {
                    GCD.free_memory_space(
                        PageFrameNumber::from_base_address(fv_base).expect("page-aligned test address"),
                        page_count,
                    )
                })
                .expect("Failed to free the FV region back to the GCD");

            // Confirm the region is free system memory before processing the FV HOB.
            let desc = GCD
                .get_memory_descriptor_for_address(fv_base as u64, |d, allocated| {
                    !allocated && d.memory_type == GcdMemoryType::SystemMemory
                })
                .unwrap();
            assert_eq!(desc.memory_type, dxe_services::GcdMemoryType::SystemMemory);
            assert_eq!(desc.image_handle, INVALID_HANDLE);

            // Build a HOB list containing only the FV HOB pointing at the free system memory region.
            let fv_hob = patina::pi::hob::FirmwareVolume {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::FV,
                    length: core::mem::size_of::<patina::pi::hob::FirmwareVolume>() as u16,
                    reserved: 0,
                },
                base_address: fv_base as u64,
                length: fv_len as u64,
            };
            let mut hob_list = HobList::default();
            hob_list.push(Hob::FirmwareVolume(&fv_hob));

            process_hob_allocations(&hob_list);

            // The FV region should remain free system memory.
            let desc = GCD
                .get_memory_descriptor_for_address(fv_base as u64, |d, allocated| {
                    !allocated && d.memory_type != GcdMemoryType::NonExistent
                })
                .unwrap();
            assert_eq!(desc.memory_type, dxe_services::GcdMemoryType::SystemMemory);
            assert!(desc.base_address <= fv_base as u64);
            assert!(desc.base_address + desc.length >= fv_base as u64 + fv_len as u64);
            assert_eq!(desc.image_handle, INVALID_HANDLE);
        });
    }

    #[test]
    fn init_memory_support_should_process_resource_allocations() {
        // 4 MiB of test memory is required because allocator expansion during initialization
        // may need to handle large allocations for memory buckets and HOBs.
        with_locked_state(GcdInit::WithHobList(0x400000), |physical_hob_list| {
            let mut hob_list = HobList::default();
            hob_list.discover_hobs(physical_hob_list);

            // Required memory allocation hob for stack
            let mut stack_base_address = 0x18B000;
            stack_base_address = (physical_hob_list as u64).wrapping_add(stack_base_address);

            let stack_hob = Hob::MemoryAllocation(&patina::pi::hob::MemoryAllocation {
                header: patina::pi::hob::HobHeader {
                    r#type: hob::MEMORY_ALLOCATION,
                    length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
                    reserved: 0x00000000,
                },
                alloc_descriptor: patina::pi::hob::MemoryAllocationHeader {
                    name: pi_guids::MEMORY_ALLOC_STACK_HOB_GUID,
                    memory_base_address: stack_base_address,
                    memory_length: 0x2000,
                    memory_type: efi::BOOT_SERVICES_DATA,
                    reserved: Default::default(),
                },
            });
            hob_list.push(stack_hob);

            init_memory_support(&hob_list);

            let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");

            // Verify that the memory allocation HOBs resulted in claimed pages in the allocator.
            for memory_type in &[
                efi::RESERVED_MEMORY_TYPE,
                efi::LOADER_CODE,
                efi::LOADER_DATA,
                efi::BOOT_SERVICES_CODE,
                efi::BOOT_SERVICES_DATA,
                efi::RUNTIME_SERVICES_CODE,
                efi::RUNTIME_SERVICES_DATA,
                efi::ACPI_RECLAIM_MEMORY,
                efi::ACPI_MEMORY_NVS,
                efi::PAL_CODE,
            ] {
                let allocator = allocators
                    .get_allocator(*memory_type)
                    .unwrap_or_else(|| panic!("no allocator for type {memory_type:#x}"));

                let granularity = MemoryBinManager::granularity_for_type(*memory_type);

                let expected_pages = match *memory_type {
                    efi::BOOT_SERVICES_DATA => 3, // Stack + build_test_hob_list allocation
                    _ => granularity / patina::SIZE_4KB,
                };

                let claimed = allocator.stats().expect("test stats available").claimed_pages;
                assert_eq!(
                    claimed, expected_pages,
                    "For memory type {memory_type:?}: expected {expected_pages}, got {claimed}"
                );
            }

            // confirm the MMIO memory allocation occurred in the GCD
            let mmio_desc = GCD
                .get_memory_descriptor_for_address(0x10000000, |d, _| d.memory_type != GcdMemoryType::NonExistent)
                .unwrap();
            assert_eq!(mmio_desc.memory_type, dxe_services::GcdMemoryType::MemoryMappedIo);
            assert_eq!(mmio_desc.base_address, 0x10000000);
            assert_eq!(mmio_desc.length, 0x2000);
            assert_eq!(mmio_desc.image_handle, protocol_db::DXE_CORE_HANDLE);

            // confirm the rest of the MMIO region is not allocated
            let mmio_desc = GCD
                .get_memory_descriptor_for_address(0x10002000, |d, _| d.memory_type != GcdMemoryType::NonExistent)
                .unwrap();
            assert_eq!(mmio_desc.memory_type, dxe_services::GcdMemoryType::MemoryMappedIo);
            assert_eq!(mmio_desc.base_address, 0x10002000);
            assert_eq!(mmio_desc.length, 0x2000000 - 0x2000);
            assert_eq!(mmio_desc.image_handle, INVALID_HANDLE);
        });
    }

    #[test]
    fn new_should_create_new_allocator_map() {
        let _map = AllocatorMap::new();
    }

    #[test]
    fn well_known_allocators_should_be_retrievable() {
        with_locked_state(GcdInit::WithSize(0x4000000), |_physical_hob_list| {
            let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");

            for (mem_type, handle) in [
                (efi::LOADER_CODE, protocol_db::EFI_LOADER_CODE_ALLOCATOR_HANDLE),
                (efi::LOADER_DATA, protocol_db::EFI_LOADER_DATA_ALLOCATOR_HANDLE),
                (efi::BOOT_SERVICES_CODE, protocol_db::EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE),
                (efi::BOOT_SERVICES_DATA, protocol_db::EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE),
                (efi::RUNTIME_SERVICES_CODE, protocol_db::EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE),
                (efi::RUNTIME_SERVICES_DATA, protocol_db::EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE),
            ] {
                let allocator = allocators.get_allocator(mem_type).unwrap();
                assert_eq!(allocator.handle(), handle);
            }
        });
    }

    #[test]
    fn new_allocators_should_be_created_on_demand() {
        with_locked_state(GcdInit::WithSize(0x4000000), |_physical_hob_list| {
            for (mem_type, handle) in [
                (efi::RESERVED_MEMORY_TYPE, protocol_db::RESERVED_MEMORY_ALLOCATOR_HANDLE),
                (efi::LOADER_CODE, protocol_db::EFI_LOADER_CODE_ALLOCATOR_HANDLE),
                (efi::LOADER_DATA, protocol_db::EFI_LOADER_DATA_ALLOCATOR_HANDLE),
                (efi::BOOT_SERVICES_CODE, protocol_db::EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE),
                (efi::BOOT_SERVICES_DATA, protocol_db::EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE),
                (efi::RUNTIME_SERVICES_CODE, protocol_db::EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE),
                (efi::RUNTIME_SERVICES_DATA, protocol_db::EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE),
                (efi::ACPI_RECLAIM_MEMORY, protocol_db::EFI_ACPI_RECLAIM_MEMORY_ALLOCATOR_HANDLE),
                (efi::ACPI_MEMORY_NVS, protocol_db::EFI_ACPI_MEMORY_NVS_ALLOCATOR_HANDLE),
            ] {
                let ptr = core_allocate_pool(mem_type, 0x1000).unwrap();
                assert!(!ptr.is_null());

                let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");

                let allocator = allocators.get_allocator(mem_type).unwrap();
                assert_eq!(allocator.handle(), handle);
                assert_eq!(allocators.memory_type_for_handle(handle), Some(mem_type));
                drop(allocators);
                assert_eq!(AllocatorMap::handle_for_memory_type(mem_type).unwrap(), handle);
            }

            // make sure invalid mem types throw an error.
            assert_eq!(core_allocate_pool(efi::PERSISTENT_MEMORY, 0x1000), Err(EfiError::InvalidParameter));
            assert_eq!(core_allocate_pool(efi::PERSISTENT_MEMORY + 0x1000, 0x1000), Err(EfiError::InvalidParameter));

            // check "OEM" and "OS" custom memory types.
            let ptr = core_allocate_pool(0x71234567, 0x1000).unwrap();
            assert!(!ptr.is_null());

            let ptr = core_allocate_pool(0x81234567, 0x1000).unwrap();
            assert!(!ptr.is_null());

            let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");
            let allocator = allocators.get_allocator(0x71234567).unwrap();
            let handle = allocator.handle();
            assert_eq!(allocators.memory_type_for_handle(handle), Some(0x71234567));
            drop(allocators);
            assert_eq!(AllocatorMap::handle_for_memory_type(0x71234567).unwrap(), handle);

            let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");
            let allocator = allocators.get_allocator(0x81234567).unwrap();
            let handle = allocator.handle();
            assert_eq!(allocators.memory_type_for_handle(handle), Some(0x81234567));
            drop(allocators);
            assert_eq!(AllocatorMap::handle_for_memory_type(0x81234567).unwrap(), handle);
        });
    }

    #[test]
    fn allocate_pool_should_allocate_pool() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            let mut buffer_ptr = core::ptr::null_mut();

            // test that disallowed types cannot be allocated
            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::CONVENTIONAL_MEMORY, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::PERSISTENT_MEMORY, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::UNUSABLE_MEMORY, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::SUCCESS
            );

            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::UNACCEPTED_MEMORY_TYPE, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::BOOT_SERVICES_DATA, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::SUCCESS
            );

            assert_eq!(
                // SAFETY: null pointer is passed intentionally to validate the error path.
                unsafe { allocate_pool(efi::BOOT_SERVICES_DATA, 0x2000000, core::ptr::null_mut()) },
                efi::Status::INVALID_PARAMETER
            );
        });
    }

    #[test]
    fn free_pool_should_free_pool() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            let mut buffer_ptr = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: `buffer_ptr` is a valid local variable and its address points to writable memory.
                unsafe { allocate_pool(efi::BOOT_SERVICES_DATA, 0x1000, core::ptr::addr_of_mut!(buffer_ptr)) },
                efi::Status::SUCCESS
            );

            // SAFETY: `buffer_ptr` was successfully allocated above and points to valid pool memory.
            assert_eq!(unsafe { free_pool(buffer_ptr) }, efi::Status::SUCCESS);

            // SAFETY: null pointer is intentional to test the error path.
            assert_eq!(unsafe { free_pool(core::ptr::null_mut()) }, efi::Status::INVALID_PARAMETER);
            //TODO: these cause non-unwinding panic which crashes the test even with "#[should_panic]".
            //assert_eq!(free_pool(buffer_ptr), efi::Status::INVALID_PARAMETER);
            //assert_eq!(free_pool(((buffer_ptr as usize) + 10) as *mut c_void), efi::Status::INVALID_PARAMETER);
        });
    }

    #[test]
    fn allocator_free_pool_high_traffic() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            let allocator = &EFI_BOOT_SERVICES_DATA_ALLOCATOR;
            let mut buffer_ptr = core::ptr::null_mut();

            // SAFETY: allocator is valid for the duration of the test and these asserts are grouped
            // in one block to simplify test structure.
            unsafe {
                assert!(allocator.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer_ptr)).is_ok());
                assert!(!buffer_ptr.is_null());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());
                assert!(allocator.free_pool(NonNull::new(buffer_ptr).unwrap()).is_ok());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());
            }
        });
    }

    #[test]
    fn allocator_free_pool_low_traffic() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            let allocator = &EFI_BOOT_SERVICES_CODE_ALLOCATOR;
            let mut buffer_ptr = core::ptr::null_mut();

            // SAFETY: allocator is valid for the duration of the test and these asserts are grouped
            // in one block to simplify test structure.
            unsafe {
                assert!(allocator.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer_ptr)).is_ok());
                assert!(!buffer_ptr.is_null());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());

                #[allow(clippy::no_effect_underscore_binding)]
                let _alloc_trait: &dyn core::alloc::Allocator = allocator;

                assert!(allocator.free_pool(NonNull::new(buffer_ptr).unwrap()).is_ok());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());
            }
        });
    }

    #[test]
    fn allocator_free_pool_low_traffic_runtime() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            let allocator = &EFI_RUNTIME_SERVICES_DATA_ALLOCATOR;
            let mut buffer_ptr = core::ptr::null_mut();

            // SAFETY: allocator is valid for the duration of the test and these asserts are grouped
            // in one block to simplify test structure.
            unsafe {
                assert!(allocator.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer_ptr)).is_ok());
                assert!(!buffer_ptr.is_null());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());

                #[allow(clippy::no_effect_underscore_binding)]
                let _alloc_trait: &dyn core::alloc::Allocator = allocator;

                assert!(allocator.free_pool(NonNull::new(buffer_ptr).unwrap()).is_ok());
                assert!(allocator.get_memory_ranges().expect("test ranges available").next().is_some());
            }
        });
    }

    #[test]
    fn page_services_reject_invalid_ranges_before_accessing_allocator_state() {
        let mut address = mem::MaybeUninit::<efi::PhysicalAddress>::uninit();
        // SAFETY: The output pointer is writable; AllocateAnyPages must not read its uninitialized value.
        let status =
            unsafe { allocate_pages(efi::ALLOCATE_ANY_PAGES, efi::BOOT_SERVICES_DATA, 0, address.as_mut_ptr()) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);

        // SAFETY: A zero page count must be rejected before attempting to access memory or allocator state.
        assert_eq!(unsafe { free_pages(0, 0) }, efi::Status::INVALID_PARAMETER);

        // SAFETY: The unaligned address must be rejected before attempting to access allocator state.
        assert_eq!(unsafe { free_pages(0x1001, 1) }, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn allocate_pages_should_allocate_pages() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            //test test null memory pointer fails with invalid param.
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::BOOT_SERVICES_DATA,
                        0x4,
                        core::ptr::null_mut::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            //test can't allocate un-allocatable types
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::CONVENTIONAL_MEMORY,
                        0x4,
                        core::ptr::null_mut::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::PERSISTENT_MEMORY,
                        0x4,
                        core::ptr::null_mut::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::UNUSABLE_MEMORY,
                        0x4,
                        core::ptr::null_mut::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::UNACCEPTED_MEMORY_TYPE,
                        0x4,
                        core::ptr::null_mut::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            //test successful allocate_any
            let mut buffer_ptr: *mut u8 = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::BOOT_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );
            // SAFETY: `buffer_ptr` was successfully allocated above and points to a valid page range of 0x10 pages.
            unsafe { free_pages(buffer_ptr as u64, 0x10) };

            //test successful allocate_address at the address that was just freed
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ADDRESS,
                        efi::BOOT_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );
            // SAFETY: `buffer_ptr` was successfully allocated above and points to a valid page range of 0x10 pages.
            unsafe { free_pages(buffer_ptr as u64, 0x10) };

            //test successful allocate_max where max is greater than the address that was just freed.
            buffer_ptr = buffer_ptr.wrapping_add(0x11 * 0x1000);
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_MAX_ADDRESS,
                        efi::BOOT_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );
            // SAFETY: `buffer_ptr` was successfully allocated above and points to a valid page range of 0x10 pages.
            unsafe { free_pages(buffer_ptr as u64, 0x10) };

            //test invalid allocation type
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        0x12345,
                        efi::BOOT_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            //test creation of new allocator for OS/OEM defined allocator type.
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        0x71234567,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );
            // SAFETY: `buffer_ptr` was successfully allocated above and points to a valid page range of 0x10 pages.
            unsafe { free_pages(buffer_ptr as u64, 0x10) };
            let allocators = ALLOCATORS.checked_lock().expect("test allocator map unlocked");
            let allocator = allocators.get_allocator(0x71234567).unwrap();
            let handle = allocator.handle();
            assert_eq!(allocators.memory_type_for_handle(handle), Some(0x71234567));
            drop(allocators);
            assert_eq!(AllocatorMap::handle_for_memory_type(0x71234567).unwrap(), handle);

            //test that creation of new allocator for illegal type fails.
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::PERSISTENT_MEMORY,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::INVALID_PARAMETER
            );

            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::UNUSABLE_MEMORY,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );
        });
    }

    #[test]
    fn free_pages_error_scenarios_should_be_handled_properly() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            // SAFETY: invalid page count to test overflow detection.
            assert_eq!(unsafe { free_pages(0x12345000, !0xFFF) }, efi::Status::INVALID_PARAMETER);
            // SAFETY: address near end of address space to test overflow detection.
            assert_eq!(unsafe { free_pages(!0xFFF, 0x10) }, efi::Status::INVALID_PARAMETER);
            // SAFETY: misaligned address to test alignment validation.
            assert_eq!(unsafe { free_pages(0x12345678, 1) }, efi::Status::INVALID_PARAMETER);
            // SAFETY: valid-looking but unallocated address to test not-found path.
            assert_eq!(unsafe { free_pages(0x12345000, 1) }, efi::Status::NOT_FOUND);
        });
    }

    #[test]
    fn copy_mem_should_copy_mem() {
        let mut dest = vec![0xa5u8; 0x10];
        let mut src = vec![0x5au8; 0x10];
        // SAFETY: The passed in values are safe because they are constructed in this test case.
        unsafe { copy_mem(dest.as_mut_ptr().cast::<c_void>(), src.as_mut_ptr().cast::<c_void>(), 0x10) };
        assert_eq!(dest, src);
    }

    #[test]
    fn copy_mem_zero_length_is_noop_even_with_null() {
        // SAFETY: A zero-length copy is a valid no-op, even with null pointers.
        unsafe { copy_mem(core::ptr::null_mut(), core::ptr::null_mut(), 0) };
    }

    #[test]
    fn set_mem_should_set_mem() {
        let mut dest = vec![0xa5u8; 0x10];
        // SAFETY: The passed in values are safe because they are constructed in this test case.
        unsafe { set_mem(dest.as_mut_ptr().cast::<c_void>(), 0x10, 0x00) };
        assert_eq!(dest, vec![0x00u8; 0x10]);
    }

    #[test]
    fn set_mem_fills_bytes() {
        let mut buf: [u8; 8] = [0; 8];
        // SAFETY: The buffer is valid for writes of its length.
        unsafe { set_mem(buf.as_mut_ptr().cast::<c_void>(), buf.len(), 0xAB) };
        assert_eq!(buf, [0xAB; 8]);
    }

    #[test]
    fn set_mem_zero_size_is_noop_even_with_null() {
        // SAFETY: A zero-size fill is a valid no-op, even with a null pointer.
        unsafe { set_mem(core::ptr::null_mut(), 0, 0xFF) };
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn copy_mem_null_destination_returns_without_writing() {
        let src: [u8; 4] = [1, 2, 3, 4];
        // When given a null destination with a non-zero length, the function either
        // asserts (if debug_assertions are enabled) or returns without dereferencing either pointer.
        // SAFETY: The function returns early on null pointers when debug_assertions are disabled.
        unsafe { copy_mem(core::ptr::null_mut(), src.as_ptr() as *mut c_void, src.len()) };
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn copy_mem_null_source_returns_without_writing() {
        let mut dst: [u8; 4] = [0xAA; 4];
        // When given a null source with a non-zero length, the function either
        // asserts (if debug_assertions are enabled) or returns without dereferencing either pointer.
        // SAFETY: The function returns early on null pointers when debug_assertions are disabled.
        unsafe { copy_mem(dst.as_mut_ptr() as *mut c_void, core::ptr::null_mut(), dst.len()) };
        assert_eq!(dst, [0xAA; 4]);
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn set_mem_null_buffer_returns_without_writing() {
        // A null buffer with a non-zero size returns without dereferencing.
        // SAFETY: The function returns early on null pointers when debug_assertions are disabled.
        unsafe { set_mem(core::ptr::null_mut(), 4, 0xFF) };
    }

    #[test]
    fn get_memory_map_should_return_a_memory_map() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            // allocate some "custom" type pages to create something interesting to find in the map.
            let mut buffer_ptr: *mut u8 = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        0x71234567,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );

            // allocate some "runtime" type pages to create something interesting to find in the map.
            let mut runtime_buffer_ptr: *mut u8 = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::RUNTIME_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(runtime_buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );

            let mut memory_map_size = 0;
            let mut map_key = 0;
            let mut descriptor_size = 0;
            let mut version = 0;
            // SAFETY: all pointers are derived from local variables declared above and are valid.
            // memory_map is null to perform a size query.
            let status = unsafe {
                get_memory_map(
                    core::ptr::addr_of_mut!(memory_map_size),
                    core::ptr::null_mut(),
                    core::ptr::addr_of_mut!(map_key),
                    core::ptr::addr_of_mut!(descriptor_size),
                    core::ptr::addr_of_mut!(version),
                )
            };
            assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
            assert_ne!(memory_map_size, 0);
            assert_eq!(descriptor_size, core::mem::size_of::<efi::MemoryDescriptor>());
            assert_eq!(version, 1);
            assert_eq!(map_key, 0);

            let mut memory_map_buffer: Vec<efi::MemoryDescriptor> = vec![
                efi::MemoryDescriptor {
                    r#type: 0,
                    physical_start: 0,
                    virtual_start: 0,
                    number_of_pages: 0,
                    attribute: 0
                };
                memory_map_size / descriptor_size
            ];

            // SAFETY: all pointers are derived from local variables. memory_map_buffer is
            // properly sized from the previous size query.
            let status = unsafe {
                get_memory_map(
                    core::ptr::addr_of_mut!(memory_map_size),
                    memory_map_buffer.as_mut_ptr(),
                    core::ptr::addr_of_mut!(map_key),
                    core::ptr::addr_of_mut!(descriptor_size),
                    core::ptr::addr_of_mut!(version),
                )
            };
            assert_eq!(status, efi::Status::SUCCESS);
            assert_eq!(descriptor_size, core::mem::size_of::<efi::MemoryDescriptor>());
            assert_eq!(version, 1);
            assert_ne!(map_key, 0);

            //make sure that the custom "allocate_pages" shows up in the map somewhere.
            memory_map_buffer
                .iter()
                .find(|x| {
                    x.physical_start <= buffer_ptr as efi::PhysicalAddress
                        && x.physical_start.checked_add(x.number_of_pages * UEFI_PAGE_SIZE as u64).unwrap()
                            > buffer_ptr as efi::PhysicalAddress
                        && x.r#type == 0x71234567
                })
                .expect("Failed to find custom allocation.");

            // make sure that the runtime "allocate_pages" shows up in the map somewhere.
            // This may be folded into oth ranges or the bucket.
            memory_map_buffer
                .iter()
                .find(|x| {
                    x.physical_start <= runtime_buffer_ptr as efi::PhysicalAddress
                        && x.physical_start.checked_add(x.number_of_pages * UEFI_PAGE_SIZE as u64).unwrap()
                            > runtime_buffer_ptr as efi::PhysicalAddress
                        && x.number_of_pages
                            >= (runtime_buffer_ptr as efi::PhysicalAddress)
                                .checked_sub(x.physical_start)
                                .unwrap()
                                .checked_div(UEFI_PAGE_SIZE as u64)
                                .unwrap()
                                + 0x10
                        && x.r#type == efi::RUNTIME_SERVICES_DATA
                        && (x.attribute & efi::MEMORY_RUNTIME) != 0
                })
                .expect("Failed to find runtime allocation.");

            //get_memory_map with null size should return invalid parameter
            // SAFETY: memory_map_size is intentionally null to test the error path.
            // All other pointers are valid local variables.
            let status = unsafe {
                get_memory_map(
                    core::ptr::null_mut(),
                    memory_map_buffer.as_mut_ptr(),
                    core::ptr::addr_of_mut!(map_key),
                    core::ptr::addr_of_mut!(descriptor_size),
                    core::ptr::addr_of_mut!(version),
                )
            };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        });
    }

    #[test]
    fn terminate_map_should_validate_the_map_key() {
        with_locked_state(GcdInit::WithSize(0x1000000), |_physical_hob_list| {
            // allocate some "custom" type pages to create something interesting to find in the map.
            let mut buffer_ptr: *mut u8 = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        0x71234567,
                        0x10,
                        core::ptr::addr_of_mut!(buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );

            // allocate some "custom" type pages to create something interesting to find in the map.
            let mut runtime_buffer_ptr: *mut u8 = core::ptr::null_mut();
            assert_eq!(
                // SAFETY: the parameters are as expected for the test.
                unsafe {
                    allocate_pages(
                        efi::ALLOCATE_ANY_PAGES,
                        efi::RUNTIME_SERVICES_DATA,
                        0x10,
                        core::ptr::addr_of_mut!(runtime_buffer_ptr).cast::<efi::PhysicalAddress>(),
                    )
                },
                efi::Status::SUCCESS
            );

            //get the map.
            let mut memory_map_size = 0;
            let mut map_key = 0;
            let mut descriptor_size = 0;
            let mut version = 0;
            // SAFETY: all pointers are derived from local variables declared above and are valid.
            // memory_map is null to perform a size query.
            let status = unsafe {
                get_memory_map(
                    core::ptr::addr_of_mut!(memory_map_size),
                    core::ptr::null_mut(),
                    core::ptr::addr_of_mut!(map_key),
                    core::ptr::addr_of_mut!(descriptor_size),
                    core::ptr::addr_of_mut!(version),
                )
            };
            assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);

            let mut memory_map_buffer: Vec<efi::MemoryDescriptor> = vec![
                efi::MemoryDescriptor {
                    r#type: 0,
                    physical_start: 0,
                    virtual_start: 0,
                    number_of_pages: 0,
                    attribute: 0
                };
                memory_map_size / descriptor_size
            ];

            // SAFETY: all pointers are derived from local variables. memory_map_buffer is
            // properly sized from the previous size query.
            let status = unsafe {
                get_memory_map(
                    core::ptr::addr_of_mut!(memory_map_size),
                    memory_map_buffer.as_mut_ptr(),
                    core::ptr::addr_of_mut!(map_key),
                    core::ptr::addr_of_mut!(descriptor_size),
                    core::ptr::addr_of_mut!(version),
                )
            };
            assert_eq!(status, efi::Status::SUCCESS);

            assert!(terminate_memory_map(map_key).is_ok());
            assert_eq!(terminate_memory_map(map_key + 1), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn memory_attributes_to_str_should_format_single_attribute() {
        let test_cases = vec![
            (efi::MEMORY_UC, "UC                  "),
            (efi::MEMORY_WC, "WC                  "),
            (efi::MEMORY_WT, "WT                  "),
            (efi::MEMORY_WB, "WB                  "),
            (efi::MEMORY_UCE, "UCE                 "),
            (efi::MEMORY_WP, "WP                  "),
            (efi::MEMORY_RP, "RP                  "),
            (efi::MEMORY_XP, "XP                  "),
            (efi::MEMORY_NV, "NV                  "),
            (efi::MEMORY_MORE_RELIABLE, "MR                  "),
            (efi::MEMORY_RO, "RO                  "),
            (efi::MEMORY_SP, "SP                  "),
            (efi::MEMORY_CPU_CRYPTO, "CC                  "),
            (efi::MEMORY_RUNTIME, "RT                  "),
        ];

        for (attribute, expected) in test_cases {
            let result = format!(
                "{:?}",
                MemoryDescriptorRef(&efi::MemoryDescriptor {
                    r#type: efi::CONVENTIONAL_MEMORY,
                    physical_start: 0,
                    virtual_start: 0,
                    number_of_pages: 0,
                    attribute,
                })
            );
            assert!(result.contains(expected), "Expected '{expected}' in the result for attribute 0x{attribute:X}");
        }
    }

    #[test]
    fn memory_attributes_to_str_should_format_combined_attributes() {
        let attributes = efi::MEMORY_WB | efi::MEMORY_XP | efi::MEMORY_RUNTIME;
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: attributes,
            })
        );

        // Should contain all three attributes separated by pipes
        assert!(result.contains("WB|XP|RT"), "Expected 'WB|XP|RT' in the result");
    }

    #[test]
    fn memory_attributes_to_str_should_format_many_attributes() {
        let attributes = efi::MEMORY_UC
            | efi::MEMORY_WC
            | efi::MEMORY_WT
            | efi::MEMORY_WB
            | efi::MEMORY_UCE
            | efi::MEMORY_WP
            | efi::MEMORY_RP
            | efi::MEMORY_XP
            | efi::MEMORY_NV
            | efi::MEMORY_MORE_RELIABLE
            | efi::MEMORY_RO
            | efi::MEMORY_SP
            | efi::MEMORY_CPU_CRYPTO
            | efi::MEMORY_RUNTIME;

        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: attributes,
            })
        );

        // When attributes exceed 20 characters, fall back to the hex representation
        // The format is {:<#20X} which is left-aligned uppercase hex with 0x prefix
        // Just verify that the result contains the expected pattern for hex
        assert!(
            result.contains("0X") || result.contains("0x"),
            "Expected hex representation in result when attributes exceed limit, got: {result}"
        );
    }

    #[test]
    fn memory_attributes_to_str_should_format_zero_attributes() {
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: 0,
            })
        );

        assert!(result.contains("0X") || result.contains("0x"), "Expected hex format in result for zero attributes");
    }

    #[test]
    fn memory_attributes_to_str_should_format_common_runtime_attributes() {
        let attributes = efi::MEMORY_WB | efi::MEMORY_RUNTIME | efi::MEMORY_XP;
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::RUNTIME_SERVICES_DATA,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: attributes,
            })
        );

        assert!(result.contains("WB|XP|RT"), "Expected 'WB|XP|RT'");
    }

    #[test]
    fn memory_type_to_str_should_format_all_standard_memory_types() {
        let test_cases = vec![
            (efi::RESERVED_MEMORY_TYPE, "Reserved Memory          "),
            (efi::LOADER_CODE, "Loader Code              "),
            (efi::LOADER_DATA, "Loader Data              "),
            (efi::BOOT_SERVICES_CODE, "BootServicesCode         "),
            (efi::BOOT_SERVICES_DATA, "BootServicesData         "),
            (efi::RUNTIME_SERVICES_CODE, "RuntimeServicesCode      "),
            (efi::RUNTIME_SERVICES_DATA, "RuntimeServicesData      "),
            (efi::CONVENTIONAL_MEMORY, "Conventional Memory      "),
            (efi::UNUSABLE_MEMORY, "Unusable Memory          "),
            (efi::ACPI_RECLAIM_MEMORY, "ACPI Reclaim Memory      "),
            (efi::ACPI_MEMORY_NVS, "ACPI Memory NVS          "),
            (efi::MEMORY_MAPPED_IO, "Memory Mapped IO         "),
            (efi::MEMORY_MAPPED_IO_PORT_SPACE, "Memory Mapped IO Port Space"),
            (efi::PAL_CODE, "PAL Code                 "),
            (efi::PERSISTENT_MEMORY, "Persistent Memory        "),
        ];

        for (memory_type, expected) in test_cases {
            let result = format!(
                "{:?}",
                MemoryDescriptorRef(&efi::MemoryDescriptor {
                    r#type: memory_type,
                    physical_start: 0x1000,
                    virtual_start: 0x2000,
                    number_of_pages: 10,
                    attribute: 0,
                })
            );

            assert!(result.contains(expected), "Expected '{expected}' in result for memory type {memory_type}");
        }
    }

    #[test]
    fn memory_type_to_str_should_format_unknown_memory_type() {
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: 0x71234567,
                physical_start: 0x1000,
                virtual_start: 0x2000,
                number_of_pages: 10,
                attribute: 0,
            })
        );

        assert!(result.contains("Unknown Memory Type"), "Expected 'Unknown Memory Type' for a custom memory type");
    }

    #[test]
    fn memory_descriptor_ref_should_format_complete_descriptor() {
        let descriptor = efi::MemoryDescriptor {
            r#type: efi::BOOT_SERVICES_DATA,
            physical_start: 0x100000,
            virtual_start: 0x200000,
            number_of_pages: 0x10,
            attribute: efi::MEMORY_WB | efi::MEMORY_XP,
        };

        let result = format!("{:?}", MemoryDescriptorRef(&descriptor));

        assert!(result.contains("BootServicesData"), "Expected 'BootServicesData' in result");

        assert!(result.contains("0X") || result.contains("0x"), "Expected hex addresses in result");
        assert!(result.contains("100000") || result.contains("0x100000"), "Expected physical start address");
        assert!(result.contains("200000") || result.contains("0x200000"), "Expected virtual start address");
        assert!(result.contains("WB|XP"), "Expected attributes");
    }

    #[test]
    fn memory_descriptor_slice_should_format_multiple_descriptors() {
        let descriptors = vec![
            efi::MemoryDescriptor {
                r#type: efi::LOADER_CODE,
                physical_start: 0x1000,
                virtual_start: 0,
                number_of_pages: 1,
                attribute: efi::MEMORY_WB,
            },
            efi::MemoryDescriptor {
                r#type: efi::RUNTIME_SERVICES_DATA,
                physical_start: 0x2000,
                virtual_start: 0,
                number_of_pages: 2,
                attribute: efi::MEMORY_WB | efi::MEMORY_RUNTIME,
            },
            efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0x3000,
                virtual_start: 0,
                number_of_pages: 0x100,
                attribute: efi::MEMORY_WB,
            },
        ];

        let result = format!("{:?}", MemoryDescriptorSlice(&descriptors));

        // Verify header is present
        assert!(result.contains("Type"), "Expected 'Type' header");
        assert!(result.contains("Physical Start"), "Expected 'Physical Start' header");
        assert!(result.contains("Virtual Start"), "Expected 'Virtual Start' header");
        assert!(result.contains("Number of Pages"), "Expected 'Number of Pages' header");
        assert!(result.contains("Attributes"), "Expected 'Attributes' header");

        // Verify all descriptors are present
        assert!(result.contains("Loader Code"), "Expected 'Loader Code' in output");
        assert!(result.contains("RuntimeServicesData"), "Expected 'RuntimeServicesData' in output");
        assert!(result.contains("Conventional Memory"), "Expected 'Conventional Memory' in output");

        // Verify attribute formatting
        assert!(result.contains("WB|RT"), "Expected 'WB|RT' for runtime data");
    }

    #[test]
    fn memory_attributes_to_str_should_format_boundary_length_cases() {
        // 3 two-letter attributes + 2 pipes = 8 characters
        let attributes = efi::MEMORY_WB | efi::MEMORY_XP | efi::MEMORY_RUNTIME;
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: attributes,
            })
        );
        assert!(result.contains("WB|XP|RT"), "Expected pipe-separated attributes for short combination");

        // Add more attributes to get closer to the limit (UCE is 3 chars)
        let attributes = efi::MEMORY_UCE | efi::MEMORY_WB | efi::MEMORY_XP | efi::MEMORY_RUNTIME | efi::MEMORY_RO;
        let result = format!(
            "{:?}",
            MemoryDescriptorRef(&efi::MemoryDescriptor {
                r#type: efi::CONVENTIONAL_MEMORY,
                physical_start: 0,
                virtual_start: 0,
                number_of_pages: 0,
                attribute: attributes,
            })
        );
        // 3+2+2+2+2 + 4 pipes = 15 characters
        assert!(result.contains('|'), "Expected pipe-separated format for attributes under the limit");
    }
}
