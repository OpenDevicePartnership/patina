//! Paging Page Allocator
//!
//! A bump allocator that hands out pages for page table structures (PML4, PDPT, PD and PT)
//! from a pool reserved at initialization.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{
    error::{MmSupervisorError, MmSupervisorResult},
    memory::AllocError,
};
use core::num::NonZeroUsize;
use patina::{MemoryRange, UEFI_PAGE_SIZE, align_up};
use patina_paging::{PtError, page_allocator::PageAllocator as PagingPageAllocator};
use spin::Mutex;

/// Number of pages reserved for page table structures: 128 pages (512 KiB).
///
/// The adopted page table already exists, so this pool only backs tables created by splitting a
/// large mapping for a 4 KiB attribute change, one or two pages per split. Pages are never
/// reclaimed, so 128 pages must cover every split for the supervisor's lifetime. Running out fails
/// the attribute change with `PtError::OutOfResources`.
pub const DEFAULT_PAGING_POOL_PAGES: usize = 128;

/// A bump allocator over a reserved pool of pages, used for page table structures.
///
/// Implements `patina_paging::PageAllocator`. One lock serializes every operation.
pub struct PagingPoolAllocator {
    /// All mutable state.
    state: Mutex<PagingPoolState>,
}

/// Mutable state of the paging pool allocator, guarded by [`PagingPoolAllocator`]'s lock.
struct PagingPoolState {
    /// Base address of the pool (0 until initialized).
    pool_base: u64,
    /// Total number of pages in the pool.
    pool_pages: usize,
    /// Current allocation offset (bump pointer) in bytes.
    current_offset: usize,
    /// Number of pages allocated.
    allocated_pages: usize,
    /// Whether the allocator has been initialized.
    initialized: bool,
}

impl PagingPoolAllocator {
    /// Creates a new uninitialized paging page allocator.
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(PagingPoolState {
                pool_base: 0,
                pool_pages: 0,
                current_offset: 0,
                allocated_pages: 0,
                initialized: false,
            }),
        }
    }

    /// Converts a page count to bytes without overflowing.
    fn page_bytes(pages: usize) -> Option<usize> {
        pages.checked_mul(UEFI_PAGE_SIZE)
    }

    /// Initializes the allocator over a reserved, page-aligned region and zeroes it.
    ///
    /// ## Safety
    ///
    /// `pool_base` must point to `pool_pages` pages of SMRAM that nothing else uses.
    pub unsafe fn init(&self, pool_base: patina::PageFrameNumber, pool_pages: NonZeroUsize) -> MmSupervisorResult<()> {
        let pool_base_pfn = pool_base;
        let pool_base = pool_base.as_base_address() as u64;
        let mut state = self.state.lock();
        if state.initialized {
            log::error!("Paging allocator init rejected: already initialized");
            return Err(AllocError::AlreadyInitialized.into());
        }

        if pool_base == 0 {
            log::error!("Paging allocator init rejected: base=0x{pool_base:016x}, pages={pool_pages}");
            return Err(AllocError::PoolTooSmall.into());
        }

        let pool = MemoryRange::from_pfn(pool_base_pfn, pool_pages).map_err(|err| {
            log::error!("Paging allocator init rejected: {pool_pages} pages at 0x{pool_base:016x}: {err}");
            AllocError::PoolTooSmall
        })?;
        let pool_bytes = usize::try_from(pool.size()).map_err(|_| {
            log::error!("Paging allocator init rejected: pool {pool} does not fit a usize");
            AllocError::PoolTooSmall
        })?;

        // SAFETY: the caller guarantees `pool_base` and `pool_pages` describe a valid, exclusively
        // owned region of at least `pool_pages * UEFI_PAGE_SIZE` bytes, which is `pool_bytes`.
        // `pool_base` was checked non-zero and page-aligned above.
        unsafe {
            super::write_zeros_volatile(pool_base as *mut u8, pool_bytes);
        }

        *state = PagingPoolState {
            pool_base,
            pool_pages: pool_pages.get(),
            current_offset: 0,
            allocated_pages: 0,
            initialized: true,
        };

        log::info!("Paging allocator initialized: base=0x{pool_base:016x}, pages={pool_pages}");

        Ok(())
    }

    /// Allocates pages for a page table structure.
    ///
    /// `align` must be a power of two of at least `UEFI_PAGE_SIZE`, and `size` at least
    /// `UEFI_PAGE_SIZE`. `_is_root` is unused.
    pub fn allocate_page_internal(&self, align: u64, size: u64, _is_root: bool) -> MmSupervisorResult<u64> {
        let mut state = self.state.lock();
        if !state.initialized {
            return Err(AllocError::NotInitialized.into());
        }

        if align < UEFI_PAGE_SIZE as u64 || !align.is_power_of_two() {
            return Err(AllocError::InvalidAlignment.into());
        }
        if size < UEFI_PAGE_SIZE as u64 {
            return Err(AllocError::InvalidSize.into());
        }

        let size = usize::try_from(size).map_err(|_| AllocError::InvalidSize)?;
        // `div_ceil` instead of `uefi_size_to_pages!`: the paging crate passes `size` unchecked,
        // and the macro's `size + UEFI_PAGE_MASK` overflows for sizes near `usize::MAX`.
        let pages_needed = size.div_ceil(UEFI_PAGE_SIZE);
        let allocation_bytes = Self::page_bytes(pages_needed).ok_or(AllocError::InvalidSize)?;

        let current_offset = u64::try_from(state.current_offset).map_err(|_| AllocError::OutOfMemory)?;
        let current_addr = state.pool_base.checked_add(current_offset).ok_or(AllocError::OutOfMemory)?;
        let aligned_addr = align_up(current_addr, align).map_err(|_| AllocError::InvalidAlignment)?;
        let padding = usize::try_from(aligned_addr - current_addr).map_err(|_| AllocError::OutOfMemory)?;
        let total_bytes = padding.checked_add(allocation_bytes).ok_or(AllocError::OutOfMemory)?;
        let new_offset = state.current_offset.checked_add(total_bytes).ok_or(AllocError::OutOfMemory)?;
        let pool_bytes = Self::page_bytes(state.pool_pages).ok_or(AllocError::OutOfMemory)?;

        if new_offset > pool_bytes {
            // `paging_error_to_pt` logs the request; this adds what the pool had left.
            log::error!(
                "Paging allocator out of memory: need {} bytes, have {} bytes remaining",
                total_bytes,
                pool_bytes - state.current_offset
            );
            return Err(AllocError::OutOfMemory.into());
        }

        let allocated_pages = state.allocated_pages.checked_add(pages_needed).ok_or(AllocError::OutOfMemory)?;
        state.current_offset = new_offset;
        state.allocated_pages = allocated_pages;

        log::trace!("Paging allocator: allocated {pages_needed} page(s) at 0x{aligned_addr:016x} (align=0x{align:x})");

        Ok(aligned_addr)
    }

    /// Returns whether the allocator has been initialized.
    #[cfg(test)]
    pub fn is_initialized(&self) -> bool {
        self.state.lock().initialized
    }

    /// Returns the number of pages still available in the pool.
    #[cfg(test)]
    pub fn free_page_count(&self) -> usize {
        let state = self.state.lock();
        Self::page_bytes(state.pool_pages)
            .map_or(0, |pool_bytes| pool_bytes.saturating_sub(state.current_offset) / UEFI_PAGE_SIZE)
    }

    /// Returns the number of pages allocated so far.
    #[cfg(test)]
    pub fn allocated_page_count(&self) -> usize {
        self.state.lock().allocated_pages
    }
}

impl PagingPageAllocator for PagingPoolAllocator {
    fn allocate_page(&mut self, align: u64, size: u64, is_root: bool) -> Result<u64, PtError> {
        self.allocate_page_internal(align, size, is_root).map_err(|error| paging_error_to_pt(error, align, size))
    }
}

/// Maps an allocator failure onto the `PtError` the paging crate expects.
///
/// Only [`AllocError::OutOfMemory`] becomes `OutOfResources`; everything else is a bad request
/// and becomes `InvalidParameter`.
fn paging_error_to_pt(error: MmSupervisorError, align: u64, size: u64) -> PtError {
    log::error!("Paging allocator failed a request for 0x{size:x} bytes at align 0x{align:x}: {error}");
    match error {
        MmSupervisorError::Alloc(AllocError::OutOfMemory) => PtError::OutOfResources,
        _ => PtError::InvalidParameter,
    }
}

/// Implements `patina_paging::PageAllocator` over a shared `&'static` [`PagingPoolAllocator`].
pub struct SharedPagingAllocator {
    /// The underlying allocator.
    inner: &'static PagingPoolAllocator,
}

impl SharedPagingAllocator {
    /// Creates a new shared paging allocator wrapper.
    pub const fn new(allocator: &'static PagingPoolAllocator) -> Self {
        Self { inner: allocator }
    }
}

impl PagingPageAllocator for SharedPagingAllocator {
    fn allocate_page(&mut self, align: u64, size: u64, is_root: bool) -> Result<u64, PtError> {
        let allocator = self.inner;
        allocator.allocate_page_internal(align, size, is_root).map_err(|error| paging_error_to_pt(error, align, size))
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    const TEST_BUFFER_PAGES: usize = 32;
    const TEST_BUFFER_BYTES: usize = patina::uefi_pages_to_size!(TEST_BUFFER_PAGES);

    #[repr(align(4096))]
    struct AlignedBuffer([u8; TEST_BUFFER_BYTES]);

    fn initialized_allocator(pool_pages: usize) -> (PagingPoolAllocator, Box<AlignedBuffer>) {
        assert!(pool_pages <= TEST_BUFFER_PAGES);
        let mut buffer = Box::new(AlignedBuffer([0xA5; TEST_BUFFER_BYTES]));
        let allocator = PagingPoolAllocator::new();

        // SAFETY: `buffer` is page-aligned, remains live in the returned tuple, and
        // contains at least `pool_pages` pages.
        unsafe {
            allocator
                .init(
                    patina::PageFrameNumber::from_base_address((buffer.0.as_mut_ptr() as u64) as usize)
                        .expect("page-aligned test address"),
                    NonZeroUsize::new(pool_pages).unwrap(),
                )
                .unwrap();
        }

        (allocator, buffer)
    }

    #[test]
    fn test_paging_allocator_not_initialized() {
        let allocator = PagingPoolAllocator::new();
        assert!(!allocator.is_initialized());
        assert_eq!(allocator.free_page_count(), 0);
        assert_eq!(allocator.allocated_page_count(), 0);
        assert_eq!(
            allocator.allocate_page_internal(UEFI_PAGE_SIZE as u64, UEFI_PAGE_SIZE as u64, false),
            Err(AllocError::NotInitialized.into())
        );
    }

    #[test]
    fn test_paging_allocator_init_rejects_a_pool_size_that_overflows() {
        let mut buffer = Box::new(AlignedBuffer([0xA5; TEST_BUFFER_BYTES]));
        let base = buffer.0.as_mut_ptr() as u64;

        // SAFETY: the page count is rejected before the allocator touches the buffer.
        unsafe {
            assert_eq!(
                PagingPoolAllocator::new().init(
                    patina::PageFrameNumber::from_base_address((base) as usize).expect("page-aligned test address"),
                    NonZeroUsize::MAX
                ),
                Err(AllocError::PoolTooSmall.into())
            );
        }
    }

    #[test]
    fn test_paging_allocator_init_rejects_a_pool_that_wraps_the_address_space() {
        // A base near the top of the address space cannot hold a one page pool.
        let base = u64::MAX - UEFI_PAGE_SIZE as u64 + 1;

        // SAFETY: the range check fails before the allocator writes anything.
        unsafe {
            assert_eq!(
                PagingPoolAllocator::new().init(
                    patina::PageFrameNumber::from_base_address((base) as usize).expect("page-aligned test address"),
                    NonZeroUsize::new(2).unwrap()
                ),
                Err(AllocError::PoolTooSmall.into())
            );
        }
    }

    #[test]
    fn test_paging_allocator_init_zeroes_only_the_pool() {
        let pool_pages = 8;
        let (allocator, buffer) = initialized_allocator(pool_pages);
        let pool_bytes = patina::uefi_pages_to_size!(pool_pages);

        assert!(allocator.is_initialized());
        assert_eq!(allocator.free_page_count(), pool_pages);
        assert_eq!(allocator.allocated_page_count(), 0);
        assert!(buffer.0[..pool_bytes].iter().all(|&byte| byte == 0));
        assert!(buffer.0[pool_bytes..].iter().all(|&byte| byte == 0xA5));
    }

    #[test]
    fn test_paging_allocator_double_init_preserves_state() {
        let (allocator, mut buffer) = initialized_allocator(8);
        let base = buffer.0.as_mut_ptr() as u64;

        // SAFETY: `buffer` is page-aligned and contains the requested eight pages.
        unsafe {
            assert_eq!(
                allocator.init(
                    patina::PageFrameNumber::from_base_address((base) as usize).expect("page-aligned test address"),
                    NonZeroUsize::new(8).unwrap()
                ),
                Err(AllocError::AlreadyInitialized.into())
            );
        }
        assert_eq!(allocator.free_page_count(), 8);
        assert_eq!(allocator.allocated_page_count(), 0);
    }

    #[test]
    fn test_paging_allocator_rejects_invalid_requests_without_consuming_space() {
        let (allocator, _buffer) = initialized_allocator(8);
        let page_size = UEFI_PAGE_SIZE as u64;

        for align in [0, page_size / 2, page_size + 1] {
            assert_eq!(
                allocator.allocate_page_internal(align, page_size, false),
                Err(AllocError::InvalidAlignment.into())
            );
        }
        for size in [0, page_size - 1, u64::MAX] {
            assert_eq!(allocator.allocate_page_internal(page_size, size, false), Err(AllocError::InvalidSize.into()));
        }

        assert_eq!(PagingPoolAllocator::page_bytes(usize::MAX), None);
        assert_eq!(allocator.free_page_count(), 8);
        assert_eq!(allocator.allocated_page_count(), 0);
    }

    #[test]
    fn test_paging_allocator_allocates_and_rounds_up_to_pages() {
        let (allocator, mut buffer) = initialized_allocator(8);
        let base = buffer.0.as_mut_ptr() as u64;
        let page_size = UEFI_PAGE_SIZE as u64;

        assert_eq!(allocator.allocate_page_internal(page_size, page_size, false), Ok(base));
        assert_eq!(allocator.allocate_page_internal(page_size, page_size + 1, false), Ok(base + page_size));
        assert_eq!(allocator.allocated_page_count(), 3);
        assert_eq!(allocator.free_page_count(), 5);
    }

    #[test]
    fn test_paging_allocator_counts_alignment_padding_as_consumed() {
        let (allocator, mut buffer) = initialized_allocator(12);
        let base = buffer.0.as_mut_ptr() as u64;
        let page_size = UEFI_PAGE_SIZE as u64;
        let double_page = page_size * 2;

        // Move the bump pointer to an odd page relative to a two-page boundary.
        let initial_pages = if base.is_multiple_of(double_page) { 1 } else { 2 };
        allocator.allocate_page_internal(page_size, initial_pages * page_size, false).unwrap();

        let aligned = allocator.allocate_page_internal(double_page, page_size, false).unwrap();
        assert!(aligned.is_multiple_of(double_page));
        assert_eq!(allocator.allocated_page_count(), initial_pages as usize + 1);
        assert_eq!(allocator.free_page_count(), 12 - initial_pages as usize - 2);
    }

    #[test]
    fn test_paging_allocator_out_of_memory_does_not_advance_state() {
        // The out of memory path reports how much pool was left using a plain subtraction.
        // With no logger installed, log::error! skips its arguments and that subtraction never
        // runs. The silent test logger reports every level as enabled, so it runs here and
        // shows it cannot underflow and panic while the build has overflow checks on.
        crate::test_support::init_test_logger();

        let (allocator, _buffer) = initialized_allocator(2);
        let page_size = UEFI_PAGE_SIZE as u64;

        assert!(allocator.allocate_page_internal(page_size, page_size * 2, false).is_ok());
        assert_eq!(allocator.allocate_page_internal(page_size, page_size, false), Err(AllocError::OutOfMemory.into()));
        assert_eq!(allocator.allocated_page_count(), 2);
        assert_eq!(allocator.free_page_count(), 0);
    }

    #[test]
    fn test_paging_allocator_maps_trait_errors() {
        assert_eq!(paging_error_to_pt(AllocError::InvalidSize.into(), 0x1000, 0x1000), PtError::InvalidParameter);
        assert_eq!(paging_error_to_pt(AllocError::OutOfMemory.into(), 0x1000, 0x1000), PtError::OutOfResources);
    }

    #[test]
    fn test_paging_allocator_trait_adapters() {
        let mut allocator = PagingPoolAllocator::new();
        assert_eq!(
            PagingPageAllocator::allocate_page(&mut allocator, UEFI_PAGE_SIZE as u64, UEFI_PAGE_SIZE as u64, false),
            Err(PtError::InvalidParameter)
        );

        let shared_allocator = Box::leak(Box::new(PagingPoolAllocator::new()));
        let mut shared = SharedPagingAllocator::new(shared_allocator);
        assert_eq!(
            PagingPageAllocator::allocate_page(&mut shared, UEFI_PAGE_SIZE as u64, UEFI_PAGE_SIZE as u64, true),
            Err(PtError::InvalidParameter)
        );
    }
}
