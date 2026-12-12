//! UEFI Allocator
//!
//! Provides memory-type tracking and UEFI pool allocation semantics on top of a `PageAllocator` implementation.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use patina::standard::efi;
use patina::{error::EfiError, writelncrlf};

use super::{AllocationStatistics, AllocationStrategy, PageAllocator};
use core::{
    alloc::{AllocError, Allocator, GlobalAlloc, Layout, LayoutError},
    ffi::c_void,
    fmt::{self, Display},
    ops::Range,
    ptr::NonNull,
};

const POOL_SIG: u32 = 0x04151980; //arbitrary number.
const UEFI_POOL_ALIGN: usize = 8; //per UEFI spec.

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct AllocationInfo {
    signature: u32,
    memory_type: efi::MemoryType,
    layout: Layout,
}

impl AllocationInfo {
    fn allocation_layout(layout: Layout) -> Result<(Layout, usize), LayoutError> {
        Layout::new::<Self>().extend(layout.align_to(UEFI_POOL_ALIGN)?)
    }
}

/// UEFI Allocator
///
/// Wraps a `PageAllocator` to provide additional UEFI-specific functionality:
/// - Association of a particular [`efi::MemoryType`] with the allocator
/// - A pool implementation that allows tracking the layout and `memory_type` of UEFI pool allocations.
pub(crate) struct UefiAllocator<A>
where
    A: PageAllocator + GlobalAlloc + Allocator + Display + Sync + Send,
{
    allocator: A,
    memory_type: efi::MemoryType,
}

impl<A> UefiAllocator<A>
where
    A: PageAllocator + GlobalAlloc + Allocator + Display + Sync + Send,
{
    /// Creates a new UEFI allocator using the provided allocator and memory type.
    pub const fn new(allocator: A, memory_type: efi::MemoryType) -> Self {
        UefiAllocator { allocator, memory_type }
    }

    #[cfg(test)]
    pub fn reset(&self) {
        self.allocator.reset();
    }

    /// Returns the UEFI memory type associated with this allocator.
    pub fn memory_type(&self) -> efi::MemoryType {
        self.memory_type
    }

    /// Sets the reserved memory range (bin range) for this allocator.
    ///
    /// ## Errors
    ///
    /// Returns [`EfiError::AlreadyStarted`] if a reserved range has already been set.
    pub fn set_reserved_range(&self, range: Range<efi::PhysicalAddress>) -> Result<(), EfiError> {
        self.allocator.set_reserved_range(range)
    }
    /// Returns an iterator over the memory ranges managed by this allocator.
    /// Returns an empty iterator if the allocator has no memory ranges.
    pub(crate) fn get_memory_ranges(&self) -> Result<impl Iterator<Item = Range<efi::PhysicalAddress>>, EfiError> {
        Ok(self
            .allocator
            .get_memory_ranges()?
            .map(|range| range.start as efi::PhysicalAddress..range.end as efi::PhysicalAddress))
    }

    /// Allocates a buffer to satisfy `size` and returns in `buffer`.
    ///
    /// # Safety
    /// Buffer input must be a valid memory location to write the allocation to.
    ///
    /// Memory allocated by this routine should be freed by [`Self::free_pool`]
    pub unsafe fn allocate_pool(&self, size: usize, buffer: *mut *mut c_void) -> Result<(), EfiError> {
        let layout = Layout::from_size_align(size, UEFI_POOL_ALIGN).map_err(|_| EfiError::OutOfResources)?;
        let pointer = self.allocate_with_header(layout).map_err(|_| EfiError::OutOfResources)?;
        // SAFETY: buffer is writable per the caller contract; pointer is a live allocation.
        unsafe { buffer.write(pointer.cast::<c_void>().as_ptr()) };
        Ok(())
    }

    /// Frees a buffer allocated by [`Self::allocate_pool`]
    ///
    /// ## Safety
    ///
    /// Caller must guarantee that `buffer` is a live allocation from this allocator's pool,
    /// [`Allocator`], or [`GlobalAlloc`] interface.
    pub unsafe fn free_pool(&self, buffer: *mut c_void) -> Result<(), EfiError> {
        let payload = NonNull::new(buffer).ok_or(EfiError::InvalidParameter)?.cast::<u8>();
        // SAFETY: the caller guarantees a live allocation with an accessible header.
        unsafe { self.deallocate_with_header(payload) }
    }

    fn allocate_with_header(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let (backing_layout, offset) = AllocationInfo::allocation_layout(layout).map_err(|_| AllocError)?;
        let backing = self.allocator.allocate(backing_layout)?.cast::<u8>();
        // SAFETY: backing_layout reserves offset bytes before an aligned payload and its full requested size.
        // The header immediately preceding the payload is aligned because its size and offset are multiples of
        // its alignment. Any remaining padding precedes the header.
        let payload = unsafe {
            let payload = backing.byte_add(offset);
            payload.cast::<AllocationInfo>().as_ptr().sub(1).write(AllocationInfo {
                signature: POOL_SIG,
                memory_type: self.memory_type,
                layout,
            });
            payload
        };
        Ok(NonNull::slice_from_raw_parts(payload, layout.size()))
    }

    /// ## Safety
    ///
    /// `payload` must point to a live allocation created by this allocator.
    /// Its header must remain accessible and must not be concurrently modified.
    unsafe fn deallocate_with_header(&self, payload: NonNull<u8>) -> Result<(), EfiError> {
        // TODO: trusting that "payload" is legit is pretty naive - but performant. Presently the allocator doesn't have
        // tracking mechanisms that permit the validation of the pointer (hence the unsafe).

        // SAFETY: Every live pool allocation has an initialized header immediately before its payload.
        let (header, allocation_info) = unsafe {
            let header = payload.cast::<AllocationInfo>().as_ptr().sub(1);
            (header, header.read())
        };

        //must be true for any pool allocation
        if allocation_info.signature != POOL_SIG {
            debug_assert!(false, "Pool signature is incorrect: {allocation_info:#x?}");
            return Err(EfiError::InvalidParameter);
        }
        // check if allocation is from this pool.
        if allocation_info.memory_type != self.memory_type() {
            return Err(EfiError::NotFound);
        }
        let (layout, offset) =
            AllocationInfo::allocation_layout(allocation_info.layout).map_err(|_| EfiError::InvalidParameter)?;

        // SAFETY: The stored layout reconstructs the original backing allocation. The callback runs under the
        // allocator lock, before freeing or unmapping the header.
        let result = unsafe {
            self.allocator.deallocate_pool(payload.byte_sub(offset), layout, || {
                (*header).signature = 0;
            })
        };
        if result == Err(EfiError::AccessDenied) {
            // SAFETY: AccessDenied retains the allocation, including when a downstream GCD lock is contended.
            unsafe { (*header).signature = POOL_SIG };
        }
        result
    }

    /// Attempts to allocate the given number of pages according to the given allocation strategy.
    /// Valid allocation strategies are:
    /// - BottomUp(None): Allocate the block of pages from the lowest available free memory.
    /// - BottomUp(Some(address)): Allocate the block of pages from the lowest available free memory. Fail if memory
    ///   cannot be found below `address`.
    /// - TopDown(None): Allocate the block of pages from the highest available free memory.
    /// - TopDown(Some(address)): Allocate the block of pages from the highest available free memory. Fail if memory
    ///   cannot be found above `address`.
    /// - Address(address): Allocate the block of pages at exactly the given address (or fail).
    ///
    /// If an address is specified as part of a strategy, it must be page-aligned.
    pub fn allocate_pages(
        &self,
        allocation_strategy: AllocationStrategy,
        pages: usize,
        alignment: usize,
    ) -> Result<core::ptr::NonNull<[u8]>, EfiError> {
        self.allocator.allocate_pages(allocation_strategy, pages, alignment)
    }

    /// Frees the block of pages at the given address of the given size.
    ///
    /// ## Safety
    /// Caller must ensure that the given address corresponds to a valid block of pages that was allocated with
    /// [`Self::allocate_pages`]
    pub unsafe fn free_pages(&self, address: usize, pages: usize) -> Result<(), EfiError> {
        // SAFETY: address/pages must refer to a valid allocation from this allocator.
        unsafe { self.allocator.free_pages(address, pages) }
    }

    /// Returns the allocator handle associated with this allocator.
    pub fn handle(&self) -> efi::Handle {
        self.allocator.handle()
    }

    /// Returns the reserved memory range, if any.
    #[allow(dead_code)]
    pub fn reserved_range(&self) -> Result<Option<Range<efi::PhysicalAddress>>, EfiError> {
        self.allocator.reserved_range()
    }

    /// Returns the allocator stats
    #[allow(dead_code)]
    pub fn stats(&self) -> Result<AllocationStatistics, EfiError> {
        self.allocator.stats()
    }
}

// SAFETY: Both interfaces share the header implementation and preserve the requested payload layout.
unsafe impl<A> GlobalAlloc for UefiAllocator<A>
where
    A: PageAllocator + GlobalAlloc + Allocator + Display + Sync + Send,
{
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        self.allocate_with_header(layout).map_or(core::ptr::null_mut(), |pointer| pointer.cast::<u8>().as_ptr())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: core::alloc::Layout) {
        // SAFETY: the caller guarantees ptr is non-null and is a live allocation from this allocator.
        match unsafe { self.deallocate_with_header(NonNull::new_unchecked(ptr)) } {
            Ok(()) | Err(EfiError::AccessDenied) => {}
            Err(error) => {
                log::error!("Failed to free pool allocation: {error:?}");
                debug_assert!(false, "Failed to free pool allocation");
            }
        }
    }
}

// SAFETY: The backing layout reserves an aligned header and payload; deallocation reconstructs that layout.
unsafe impl<A> Allocator for UefiAllocator<A>
where
    A: PageAllocator + GlobalAlloc + Allocator + Display + Sync + Send,
{
    fn allocate(&self, layout: core::alloc::Layout) -> Result<core::ptr::NonNull<[u8]>, core::alloc::AllocError> {
        self.allocate_with_header(layout)
    }

    unsafe fn deallocate(&self, ptr: core::ptr::NonNull<u8>, _layout: core::alloc::Layout) {
        // SAFETY: ptr is a live allocation from this allocator.
        match unsafe { self.deallocate_with_header(ptr) } {
            Ok(()) | Err(EfiError::AccessDenied) => {}
            Err(error) => {
                log::error!("Failed to free pool allocation: {error:?}");
                debug_assert!(false, "Failed to free pool allocation");
            }
        }
    }
}

// returns a string for the given memory type.
fn string_for_memory_type(memory_type: efi::MemoryType) -> &'static str {
    match memory_type {
        efi::LOADER_CODE => "Loader Code",
        efi::LOADER_DATA => "Loader Data",
        efi::BOOT_SERVICES_CODE => "BootServices Code",
        efi::BOOT_SERVICES_DATA => "BootServices Data",
        efi::RUNTIME_SERVICES_CODE => "RuntimeServices Code",
        efi::RUNTIME_SERVICES_DATA => "RuntimeServices Data",
        efi::ACPI_RECLAIM_MEMORY => "ACPI Reclaim",
        efi::ACPI_MEMORY_NVS => "ACPI NVS",
        _ => "Unknown",
    }
}

impl<A> Display for UefiAllocator<A>
where
    A: PageAllocator + GlobalAlloc + Allocator + Display + Sync + Send,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writelncrlf!(f, "Memory Type: {}", string_for_memory_type(self.memory_type()))?;
        self.allocator.fmt(f)
    }
}
#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;
    use core::cmp::max;
    use std::alloc::{GlobalAlloc, System};

    use patina::{
        pi::dxe_services,
        uefi_pages_to_size, uefi_size_to_pages,
        {SIZE_4KB, SIZE_64KB, UEFI_PAGE_SIZE, align_up, page_shift_from_alignment},
    };

    use crate::{
        allocator::{
            DEFAULT_ALLOCATION_STRATEGY, DEFAULT_PAGE_ALLOCATION_GRANULARITY, HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
            LOW_TRAFFIC_ALLOC_MIN_EXPANSION, LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
            fixed_size_block_allocator::SpinLockedFixedSizeBlockAllocator,
        },
        gcd::SpinLockedGcd,
        test_support,
    };

    use super::*;
    use crate::test_support::{page_range, range};

    #[test]
    fn test_uefi_allocator_pool_free_contention_is_retryable() {
        with_locked_state(|| {
            static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
            init_gcd(&GCD, 0x400000);
            let allocator = UefiAllocator::new(
                SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::BOOT_SERVICES_DATA,
                    DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                    HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
                ),
                efi::BOOT_SERVICES_DATA,
            );
            let mut buffer = core::ptr::null_mut();
            // SAFETY: buffer is a writable allocation output pointer.
            unsafe { allocator.allocate_pool(32, &raw mut buffer) }.expect("test pool allocation succeeds");
            let guard = allocator.allocator.checked_lock().expect("test FSB unlocked");
            let free_calls = guard.stats().pool_free_calls;
            // SAFETY: buffer is a live allocation from this allocator.
            test_support::assert_checked_lock_failure(
                || unsafe { allocator.free_pool(buffer) },
                Err(EfiError::AccessDenied),
            );
            assert_eq!(guard.stats().pool_free_calls, free_calls);
            drop(guard);
            #[cfg(not(debug_assertions))]
            // SAFETY: failed lock acquisition left the allocation and its signature intact.
            unsafe { allocator.free_pool(buffer) }.expect("pool free succeeds after contention ends");
        });
    }

    fn init_gcd(gcd: &SpinLockedGcd, size: usize) -> u64 {
        // SAFETY: Resetting the test GCD is safe for testing purposes.
        unsafe { gcd.reset() };

        gcd.init(48, 16);
        let layout = Layout::from_size_align(size, UEFI_PAGE_SIZE).unwrap();
        // SAFETY: System allocator is used with a valid layout for test memory backing.
        let base = unsafe { System.alloc(layout) as u64 };
        // SAFETY: init_memory_blocks uses the test backing allocation.
        unsafe {
            gcd.init_memory_blocks(
                dxe_services::GcdMemoryType::SystemMemory,
                range(base as usize, size),
                efi::MEMORY_WB,
                efi::MEMORY_WB,
            )
            .unwrap();
        }
        base
    }

    // this runs each test twice, once with 4KB page allocation granularity and once with 64KB page allocation
    // granularity. This is to ensure that the allocator works correctly with both page allocation granularities.
    fn with_granularity_modulation<F: Fn(usize) + std::panic::RefUnwindSafe>(f: F) {
        f(DEFAULT_PAGE_ALLOCATION_GRANULARITY);
        f(SIZE_64KB);
    }

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_global_lock(|| {
            test_support::init_test_logger();
            f();
        })
        .unwrap();
    }

    #[test]
    fn test_uefi_allocator_new() {
        with_locked_state(|| {
            static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
            let fsb = SpinLockedFixedSizeBlockAllocator::new(
                &GCD,
                1 as _,
                efi::BOOT_SERVICES_DATA,
                DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
            );
            let ua = UefiAllocator::new(fsb, efi::BOOT_SERVICES_DATA);
            assert_eq!(ua.memory_type(), efi::BOOT_SERVICES_DATA);
        });
    }

    #[test]
    fn test_uefi_allocator_pool_layout_overflow() {
        with_locked_state(|| {
            static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
            let fsb = SpinLockedFixedSizeBlockAllocator::new(
                &GCD,
                1 as _,
                efi::BOOT_SERVICES_DATA,
                DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
            );
            let allocator = UefiAllocator::new(fsb, efi::BOOT_SERVICES_DATA);
            let mut buffer = core::ptr::dangling_mut::<c_void>();
            let original = buffer;
            for size in [usize::MAX, (isize::MAX as usize) & !(UEFI_POOL_ALIGN - 1)] {
                // SAFETY: buffer is a live output pointer; rejected layouts never reach the backing allocator.
                assert_eq!(unsafe { allocator.allocate_pool(size, &raw mut buffer) }, Err(EfiError::OutOfResources));
                assert_eq!(buffer, original);
            }
        });
    }

    #[test]
    fn test_allocate_pool() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                let base = init_gcd(&GCD, 0x400000);

                let fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let ua = UefiAllocator::new(fsb, efi::RUNTIME_SERVICES_DATA);

                let mut buffer: *mut c_void = core::ptr::null_mut();
                // SAFETY: The allocator is initialized and buffer is a valid out pointer.
                assert!(unsafe { ua.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer)) }.is_ok());
                assert!(buffer as u64 > base);
                assert!((buffer as u64) < base + 0x400000);

                let (layout, offset) = Layout::new::<AllocationInfo>()
                    .extend(
                        Layout::from_size_align(0x1000, UEFI_POOL_ALIGN)
                            .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}")),
                    )
                    .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}"));

                let allocation_info: *mut AllocationInfo = ((buffer as usize) - offset) as *mut AllocationInfo;
                // SAFETY: allocation_info is derived from a valid allocation.
                unsafe {
                    let allocation_info = &*allocation_info;
                    assert_eq!(allocation_info.signature, POOL_SIG);
                    assert_eq!(allocation_info.memory_type, efi::RUNTIME_SERVICES_DATA);
                    assert_eq!(allocation_info.layout, Layout::from_size_align(0x1000, UEFI_POOL_ALIGN).unwrap());
                }
                assert_eq!(layout.size(), offset + 0x1000);
            });
        });
    }

    #[test]
    fn test_free_pool() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                let base = init_gcd(&GCD, 0x400000);

                let fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let ua = UefiAllocator::new(fsb, efi::RUNTIME_SERVICES_DATA);

                let mut buffer: *mut c_void = core::ptr::null_mut();
                // SAFETY: The allocator is initialized and buffer is a valid out pointer.
                assert!(unsafe { ua.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer)) }.is_ok());

                // SAFETY: buffer was allocated by ua.allocate_pool above.
                assert!(unsafe { ua.free_pool(buffer) }.is_ok());

                let (_, offset) = Layout::new::<AllocationInfo>()
                    .extend(
                        Layout::from_size_align(0x1000, UEFI_POOL_ALIGN)
                            .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}")),
                    )
                    .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}"));

                let allocation_info: *mut AllocationInfo = ((buffer as usize) - offset) as *mut AllocationInfo;
                // SAFETY: allocation_info is derived from a valid allocation made earlier in this test.
                unsafe {
                    let allocation_info = &*allocation_info;
                    assert_eq!(allocation_info.signature, 0);
                }

                let prev_buffer = buffer;
                // SAFETY: The allocator is initialized and buffer is a valid out pointer.
                assert!(unsafe { ua.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer)) }.is_ok());
                assert!(buffer as u64 > base);
                assert!((buffer as u64) < base + 0x400000);
                assert_eq!(buffer, prev_buffer);
            });
        });
    }

    #[test]
    fn test_free_pool_with_invalid_signature() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                init_gcd(&GCD, 0x400000);

                let fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let ua = UefiAllocator::new(fsb, efi::RUNTIME_SERVICES_DATA);

                let mut buffer: *mut c_void = core::ptr::null_mut();

                // SAFETY: The allocator has been setup and the buffer pointer is valid for the allocation.
                assert!(unsafe { ua.allocate_pool(0x1000, core::ptr::addr_of_mut!(buffer)) }.is_ok());

                // Corrupt the signature to test validation
                let (_, offset) = Layout::new::<AllocationInfo>()
                    .extend(
                        Layout::from_size_align(0x1000, UEFI_POOL_ALIGN)
                            .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}")),
                    )
                    .unwrap_or_else(|err| panic!("Allocation layout error: {err:#?}"));

                let allocation_info: *mut AllocationInfo = ((buffer as usize) - offset) as *mut AllocationInfo;
                // SAFETY: The allocation_info pointer is valid. It was derived from a buffer pointer above.
                unsafe {
                    (*allocation_info).signature = 0x01010101; // Corrupt the signature
                }

                // Attempting to free should fail with InvalidParameter due to signature mismatch
                // SAFETY: buffer was allocated by ua.allocate_pool in this test.
                assert_eq!(unsafe { ua.free_pool(buffer) }, Err(EfiError::InvalidParameter));
            });
        });
    }

    #[test]
    fn test_allocate_and_free_pages() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                let base = init_gcd(&GCD, 0x400000);

                let fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let ua = UefiAllocator::new(fsb, efi::RUNTIME_SERVICES_DATA);

                let buffer = ua.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 4, UEFI_PAGE_SIZE).unwrap();
                let buffer_address = buffer.as_ptr().cast::<u8>() as efi::PhysicalAddress;
                assert_eq!(buffer_address & 0xFFF, 0); // must be page aligned.
                assert_eq!(buffer.len(), max(granularity, UEFI_PAGE_SIZE * 4)); //should be 4 pages or granularity pages in size.
                assert!(buffer_address >= base);
                assert!(buffer_address < base + 0x400000);

                // SAFETY: free_pages uses a valid allocation pointer and page count.
                unsafe {
                    ua.free_pages(buffer_address as usize, 4).unwrap();
                }

                let buffer =
                    ua.allocate_pages(AllocationStrategy::Address(buffer_address as usize), 4, UEFI_PAGE_SIZE).unwrap();
                let buffer_address2 = buffer.as_ptr().cast::<u8>() as efi::PhysicalAddress;
                assert_eq!(buffer_address, buffer_address2);
                assert_eq!(buffer.len(), max(granularity, UEFI_PAGE_SIZE * 4)); //should be 4 pages or granularity pages in size.

                // SAFETY: free_pages uses a valid allocation pointer and page count.
                unsafe {
                    ua.free_pages(buffer_address2 as usize, 4).unwrap();
                }
            });
        });
    }

    #[test]
    fn free_pages_should_only_succeed_in_the_source_allocator() {
        with_locked_state(|| {
            static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

            init_gcd(&GCD, 0x400000);

            let bs_fsb = SpinLockedFixedSizeBlockAllocator::new(
                &GCD,
                1 as _,
                efi::BOOT_SERVICES_DATA,
                DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
            );
            let bs_allocator = UefiAllocator::new(bs_fsb, efi::BOOT_SERVICES_DATA);

            let bc_fsb = SpinLockedFixedSizeBlockAllocator::new(
                &GCD,
                2 as _,
                efi::BOOT_SERVICES_CODE,
                DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                LOW_TRAFFIC_ALLOC_MIN_EXPANSION,
            );
            let bc_allocator = UefiAllocator::new(bc_fsb, efi::BOOT_SERVICES_CODE);

            let bs_buffer = bs_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 4, UEFI_PAGE_SIZE).unwrap();
            let bc_buffer = bc_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 4, UEFI_PAGE_SIZE).unwrap();

            let bs_buffer_address = bs_buffer.as_ptr().cast::<u8>() as efi::PhysicalAddress;
            let bc_buffer_address = bc_buffer.as_ptr().cast::<u8>() as efi::PhysicalAddress;

            // SAFETY: free_pages uses valid allocation pointers for each allocator.
            unsafe {
                assert_eq!(bs_allocator.free_pages(bc_buffer_address as usize, 4), Err(EfiError::NotFound));
                assert_eq!(bc_allocator.free_pages(bs_buffer_address as usize, 4), Err(EfiError::NotFound));

                bs_allocator.free_pages(bs_buffer_address as usize, 4).unwrap();
                bc_allocator.free_pages(bc_buffer_address as usize, 4).unwrap();
            }
        });
    }

    #[test]
    fn test_system_alloc_dealloc() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
                let _ = init_gcd(&GCD, 0x400000);

                let fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let ua = UefiAllocator::new(fsb, efi::RUNTIME_SERVICES_DATA);

                let layout = Layout::from_size_align(0x8, 0x8).unwrap();
                // SAFETY: ua.alloc/ua.dealloc are used with a valid layout in tests.
                unsafe {
                    let a = ua.alloc(layout);
                    ua.dealloc(a, layout);
                }

                // SAFETY: ua.alloc returned non-null for this test allocation.
                unsafe {
                    let a = ua.alloc(layout);
                    ua.deallocate(NonNull::new_unchecked(a), layout);
                }
            });
        });
    }

    #[test]
    fn test_uefi_allocator_common_header_alignment_and_backing_layout() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
                init_gcd(&GCD, 0x1000000);
                let allocator = UefiAllocator::new(
                    SpinLockedFixedSizeBlockAllocator::new(
                        &GCD,
                        1 as _,
                        efi::BOOT_SERVICES_DATA,
                        granularity,
                        HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
                    ),
                    efi::BOOT_SERVICES_DATA,
                );
                let header_size = core::mem::size_of::<AllocationInfo>();
                for size in [
                    0,
                    1,
                    UEFI_PAGE_SIZE - header_size,
                    UEFI_PAGE_SIZE - header_size + 1,
                    SIZE_64KB - header_size,
                    SIZE_64KB - header_size + 1,
                    2 * SIZE_64KB,
                ] {
                    for alignment in [1, 8, UEFI_PAGE_SIZE, SIZE_64KB, 2 * SIZE_64KB] {
                        let layout = Layout::from_size_align(size, alignment).unwrap();
                        let allocation = allocator.allocate(layout).unwrap();
                        assert_eq!(allocation.len(), size);
                        let payload = allocation.cast::<u8>();
                        assert_eq!(payload.addr().get() % alignment.max(UEFI_POOL_ALIGN), 0);
                        // SAFETY: every allocation has a header immediately before its payload.
                        let header = unsafe { payload.cast::<AllocationInfo>().as_ptr().sub(1).read() };
                        assert_eq!(header.signature, POOL_SIG);
                        assert_eq!(header.memory_type, efi::BOOT_SERVICES_DATA);
                        assert_eq!(header.layout, layout);
                        if size != 0 {
                            // SAFETY: the allocation contains size writable bytes, including both endpoints.
                            unsafe {
                                payload.as_ptr().write(0xA5);
                                payload.as_ptr().add(size - 1).write(0x5A);
                                assert_eq!(payload.as_ptr().add(size - 1).read(), 0x5A);
                            }
                        }
                        let (backing_layout, offset) = AllocationInfo::allocation_layout(layout).unwrap();
                        let direct = backing_layout.size().max(backing_layout.align()) > SIZE_64KB;
                        let claimed = allocator.stats().unwrap().claimed_pages;
                        let direct_pages = if direct {
                            uefi_size_to_pages!(align_up(backing_layout.size(), granularity).unwrap())
                        } else {
                            0
                        };
                        if direct {
                            let backing = payload.addr().get() - offset;
                            assert_eq!(backing % granularity.max(backing_layout.align()), 0);
                        }
                        // SAFETY: payload is live and free_pool reads its original layout from the common header.
                        unsafe { allocator.free_pool(payload.cast::<c_void>().as_ptr()) }.unwrap();
                        assert_eq!(allocator.stats().unwrap().claimed_pages, claimed - direct_pages);
                    }
                }
            });
        });
    }

    #[test]
    fn test_uefi_allocator_pool_and_rust_interfaces_are_interoperable() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);
                init_gcd(&GCD, 0x1000000);
                let allocator = UefiAllocator::new(
                    SpinLockedFixedSizeBlockAllocator::new(
                        &GCD,
                        1 as _,
                        efi::BOOT_SERVICES_DATA,
                        granularity,
                        HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
                    ),
                    efi::BOOT_SERVICES_DATA,
                );
                for size in [8, UEFI_PAGE_SIZE, SIZE_64KB, SIZE_64KB + 1] {
                    let free_calls = allocator.stats().unwrap().pool_free_calls;
                    let layout = Layout::from_size_align(size, UEFI_POOL_ALIGN).unwrap();
                    let mut buffer = core::ptr::null_mut();
                    // SAFETY: buffer is writable, and both Rust frees receive the live allocation's layout.
                    unsafe {
                        allocator.allocate_pool(size, &raw mut buffer).unwrap();
                        GlobalAlloc::dealloc(&allocator, buffer.cast(), layout);
                        allocator.allocate_pool(size, &raw mut buffer).unwrap();
                        allocator.deallocate(NonNull::new(buffer.cast()).unwrap(), layout);

                        let pointer = GlobalAlloc::alloc(&allocator, layout);
                        assert!(!pointer.is_null());
                        allocator.free_pool(pointer.cast()).unwrap();

                        let pointer = allocator.allocate(layout).unwrap().cast::<c_void>();
                        allocator.free_pool(pointer.as_ptr()).unwrap();
                    }
                    assert_eq!(allocator.stats().unwrap().pool_free_calls, free_calls + 4);
                }
            });
        });
    }

    #[test]
    fn test_uefi_allocator_fn_conformance() {
        with_locked_state(|| {
            // Create a static GCD
            static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

            // Allocate some space on the heap with the global allocator (std) to be used by expand().
            init_gcd(&GCD, 0x400000);

            let fsb = SpinLockedFixedSizeBlockAllocator::new(
                &GCD,
                1 as _,
                efi::BOOT_SERVICES_DATA,
                DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                HIGH_TRAFFIC_ALLOC_MIN_EXPANSION,
            );
            let ua = UefiAllocator::new(fsb, efi::BOOT_SERVICES_DATA);
            assert_eq!(ua.memory_type(), efi::BOOT_SERVICES_DATA);
            assert_eq!(ua.handle(), 1 as _);

            assert_eq!(
                std::format!("{ua}"),
                concat!(
                    "Memory Type: BootServices Data\r\n",
                    "Memory Type: 4\r\n",
                    "Allocation Ranges:\r\n",
                    "Bucket Range: None\r\n",
                    "Allocation Stats:\r\n",
                    "  pool_allocation_calls: 0\r\n",
                    "  large_pool_allocation_calls: 0\r\n",
                    "  pool_free_calls: 0\r\n",
                    "  page_allocation_calls: 0\r\n",
                    "  page_free_calls: 0\r\n",
                    "  reserved_size: 0\r\n",
                    "  reserved_used: 0\r\n",
                    "  claimed_pages: 0\r\n",
                    "  retired_pages: 0\r\n",
                    "  reclaimed_pages: 0\r\n"
                )
            );
        });
    }

    /// Allocates a GCD region with ownership preservation and sets it as the allocator's reserved range.
    fn setup_reserved_range(
        gcd: &SpinLockedGcd,
        allocator: &UefiAllocator<SpinLockedFixedSizeBlockAllocator>,
        pages: usize,
        granularity: usize,
    ) -> Range<efi::PhysicalAddress> {
        let required_pages = align_up(pages, uefi_size_to_pages!(granularity)).unwrap();
        let size = uefi_pages_to_size!(required_pages);
        let addr = gcd
            .allocate_memory_space(
                DEFAULT_ALLOCATION_STRATEGY,
                dxe_services::GcdMemoryType::SystemMemory,
                page_shift_from_alignment(granularity).unwrap(),
                size,
                allocator.handle(),
                None,
            )
            .unwrap();
        gcd.free_memory_space_preserving_ownership(page_range(addr, required_pages)).unwrap();
        let range = addr as efi::PhysicalAddress..(addr + size) as efi::PhysicalAddress;
        allocator.set_reserved_range(range.clone()).unwrap();
        range
    }

    #[test]
    fn reserve_memory_pages_reserves_the_pages() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                let base = init_gcd(&GCD, 0x400000);
                let gcd_range = base..base + 0x400000;

                let reserved_fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let reserved_allocator = UefiAllocator::new(reserved_fsb, efi::RUNTIME_SERVICES_DATA);
                setup_reserved_range(&GCD, &reserved_allocator, 0x100, granularity);

                let unreserved_fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    2 as _,
                    efi::LOADER_DATA,
                    DEFAULT_PAGE_ALLOCATION_GRANULARITY,
                    LOW_TRAFFIC_ALLOC_MIN_EXPANSION,
                );
                let unreserved_allocator = UefiAllocator::new(unreserved_fsb, efi::LOADER_DATA);

                //check that the ranges are set up.
                let allocator = reserved_allocator.allocator.checked_lock().expect("test FSB unlocked");
                let reserved_range = allocator.reserved_range.clone().unwrap();
                assert!(gcd_range.contains(&reserved_range.start));
                assert!(gcd_range.contains(&(reserved_range.end - 1)));
                drop(allocator);

                let allocator = unreserved_allocator.allocator.checked_lock().expect("test FSB unlocked");
                assert!(allocator.reserved_range.is_none());
                drop(allocator);

                let mut reserved_page_addr = 0;

                //verify that the first 0x100 pages from the reserved allocator are in the reserved_range, and that allocating
                //from the unreserved allocator at the same time doesn't allocate from the reserved range or cause the reserved
                //allocator to fail in any way.
                for page in 0..0x100 {
                    // if we are using 64KB granularity, 16 pages will be allocated under the hood, so if at that
                    // granularity, only allocate 16 pages, otherwise just check these addresses are mapped.
                    if granularity == SIZE_4KB || page % 16 == 0 {
                        let reserved_page =
                            reserved_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 1, UEFI_PAGE_SIZE).unwrap();
                        reserved_page_addr = reserved_page.as_ptr().cast::<u8>() as u64;
                    } else {
                        reserved_page_addr += UEFI_PAGE_SIZE as u64;
                    }
                    assert!(reserved_range.contains(&(reserved_page_addr)));
                    assert!(reserved_range.contains(&(reserved_page_addr + 0xFFF)));

                    let unreserved_page =
                        unreserved_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 1, UEFI_PAGE_SIZE).unwrap();
                    let unreserved_page_addr = unreserved_page.as_ptr().cast::<u8>() as u64;
                    assert!(!reserved_range.contains(&(unreserved_page_addr)));
                    assert!(!reserved_range.contains(&(unreserved_page_addr + 0xFFF)));
                }

                //verify that further page allocations from the reserved allocator are outside the reserved range but succeed.
                let reserved_page =
                    reserved_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 1, UEFI_PAGE_SIZE).unwrap();
                let reserved_page_addr = reserved_page.as_ptr().cast::<u8>() as u64;
                assert!(!reserved_range.contains(&(reserved_page_addr)));
                assert!(!reserved_range.contains(&(reserved_page_addr + 0xFFF)));

                //verify that if the reserved allocation that is not in the reserved range is freed, other allocators can
                //use it.
                // SAFETY: reserved_page_addr is a valid allocation address for free_pages.
                unsafe {
                    reserved_allocator.free_pages(reserved_page_addr as usize, 1).unwrap();
                }
                let unreserved_page = unreserved_allocator
                    .allocate_pages(AllocationStrategy::Address(reserved_page_addr as usize), 1, UEFI_PAGE_SIZE)
                    .unwrap();
                let unreserved_page_addr = unreserved_page.as_ptr().cast::<u8>() as u64;
                assert_eq!(
                    reserved_page_addr, unreserved_page_addr,
                    "reserved_page_addr: {reserved_page_addr:#x?}, unreserved_page_addr: {unreserved_page_addr:#x?}",
                );

                //verify that if pages are freed within the reserved range, that other allocators cannot use them.
                // SAFETY: reserved_range.start is a valid allocation address for free_pages in the test harness.
                unsafe {
                    reserved_allocator.free_pages(reserved_range.start as usize, 0x10).unwrap();
                }
                let unreserved_page =
                    unreserved_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 1, UEFI_PAGE_SIZE).unwrap();
                let unreserved_page_addr = unreserved_page.as_ptr().cast::<u8>() as u64;
                assert!(!reserved_range.contains(&(unreserved_page_addr)));
                assert!(!reserved_range.contains(&(unreserved_page_addr + 0xFFF)));

                let mut reserved_page_addr = 0;
                //verify that previously freed pages within the reserved range can be reused by the reserving allocator.
                for page in 0..0x10 {
                    if granularity == SIZE_4KB || page == 0 {
                        let reserved_page =
                            reserved_allocator.allocate_pages(DEFAULT_ALLOCATION_STRATEGY, 1, UEFI_PAGE_SIZE).unwrap();
                        reserved_page_addr = reserved_page.as_ptr().cast::<u8>() as u64;
                    } else {
                        reserved_page_addr += UEFI_PAGE_SIZE as u64;
                    }

                    assert!(reserved_range.contains(&(reserved_page_addr)));
                    assert!(reserved_range.contains(&(reserved_page_addr + 0xFFF)));
                }
            });
        });
    }

    #[test]
    fn allocate_max_address_prefers_reserved_range() {
        with_granularity_modulation(|granularity| {
            with_locked_state(|| {
                static GCD: SpinLockedGcd = SpinLockedGcd::new(None);

                let base = init_gcd(&GCD, 0x400000);
                let gcd_end = base + 0x400000;

                let reserved_fsb = SpinLockedFixedSizeBlockAllocator::new(
                    &GCD,
                    1 as _,
                    efi::RUNTIME_SERVICES_DATA,
                    granularity,
                    LOW_TRAFFIC_RUNTIME_ALLOC_MIN_EXPANSION,
                );
                let reserved_allocator = UefiAllocator::new(reserved_fsb, efi::RUNTIME_SERVICES_DATA);
                let reserved_range = setup_reserved_range(&GCD, &reserved_allocator, 0x100, granularity);

                // TopDown(Some(max)) where max is above the reserved range should land in the bin.
                let page = reserved_allocator
                    .allocate_pages(AllocationStrategy::TopDown(Some(gcd_end as usize)), 1, UEFI_PAGE_SIZE)
                    .unwrap();
                let page_addr = page.as_ptr().cast::<u8>() as u64;
                assert!(
                    reserved_range.contains(&page_addr),
                    "TopDown(Some(gcd_end)) should land in the bin: addr={page_addr:#x}, range={reserved_range:#x?}",
                );

                // TopDown(Some(max)) where max is below the reserved range must not try the bin.
                let page_below = reserved_allocator
                    .allocate_pages(AllocationStrategy::TopDown(Some(reserved_range.start as usize)), 1, UEFI_PAGE_SIZE)
                    .unwrap();
                let page_below_addr = page_below.as_ptr().cast::<u8>() as u64;
                assert!(
                    !reserved_range.contains(&page_below_addr),
                    "TopDown(Some(below_bin)) should not land in the bin: addr={page_below_addr:#x}, range={reserved_range:#x?}",
                );
            });
        });
    }
}
