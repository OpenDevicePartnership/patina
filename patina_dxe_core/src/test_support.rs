//! DXE Core Test Support
//!
//! Code to help support testing.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use crate::{GCD, protocols::PROTOCOL_DB};
use core::ffi::c_void;
use core::num::NonZeroUsize;
use patina::standard::efi;
use patina::{
    BinaryGuid, PageFrameNumber,
    error::EfiError,
    pi::{
        BootMode,
        dxe_services::GcdMemoryType,
        hob::{self, HobHeader, HobList, MemoryAllocationHeader, ResourceDescriptorV2},
    },
    uefi_size_to_pages,
};
use patina_internal_cpu::paging::{CacheAttributeSource, PagingError, PatinaPageTable};
use patina_paging::MemoryAttributes;
use spin::{Once, RwLock};
use std::{any::Any, cell::RefCell, fs::File, io::Read, slice};

const ZERO: BinaryGuid = BinaryGuid::ZERO;

#[macro_export]
macro_rules! test_collateral {
    ($fname:expr) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/resources/test/", $fname)
    };
}

/// A wrapper around `Once<T>` that can be reset for test purposes.
pub struct TestOnce<T> {
    inner: RwLock<Once<T>>,
}

impl<T> TestOnce<T> {
    /// Constructs a new `TestOnce` instance.
    /// No Default is provided to better match API footprint of Once.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self { inner: RwLock::new(Once::new()) }
    }

    /// Passthru call to the underlying `Once<T>` instance.
    pub fn is_completed(&self) -> bool {
        self.inner.read().is_completed()
    }

    /// Passthru call to the underlying `Once<T>` instance.
    pub fn call_once<F>(&self, f: F)
    where
        F: FnOnce() -> T,
    {
        self.inner.read().call_once(f);
    }

    // further APIs for `Once` can be added here in the future should the need arise.

    /// Resets the underlying `Once<T>` instance.
    pub fn reset(&self) {
        *self.inner.write() = Once::new();
    }
}

/// A global mutex that can be used for tests to synchronize on access to global state.
/// Usage model is for tests that affect or assert things against global state to acquire this mutex to ensure that
/// other tests run in parallel do not modify or interact with global state non-deterministically.
/// The test should acquire the mutex when it starts to care about or modify global state, and release it when it no
/// longer cares about global state or modifies it (typically this would be the start and end of a test case,
/// respectively).
static GLOBAL_STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A guard that executes cleanup logic when dropped.
///
/// This guard is useful for ensuring that global state is properly reset after test execution,
/// including when tests panic, preventing state pollution between tests that could cause
/// non-deterministic failures.
///
/// # Examples
///
/// ```rust,ignore
/// use crate::test_support::StateGuard;
///
/// fn with_reset_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
///     let _guard = StateGuard::new(|| {
///         // Cleanup code that runs even if f() panics
///         reset_global_state();
///     });
///     f();
/// }
/// ```
pub struct StateGuard<F: FnMut()> {
    cleanup: F,
}

impl<F: FnMut()> StateGuard<F> {
    /// Creates a new `StateGuard` with the specified cleanup function.
    ///
    /// The cleanup function will be called when the guard is dropped, even if a panic occurs.
    pub fn new(cleanup: F) -> Self {
        Self { cleanup }
    }
}

impl<F: FnMut()> Drop for StateGuard<F> {
    fn drop(&mut self) {
        (self.cleanup)();
    }
}

pub struct MockPageTable {
    mapped: RefCell<Vec<(u64, u64, MemoryAttributes)>>,
    aliased_mapped: RefCell<Vec<(u64, u64, u64, MemoryAttributes)>>,
    unmapped: RefCell<Vec<(u64, u64)>>,
    map_error: Option<PagingError>,
    map_hook: Option<Box<dyn FnMut()>>,
    map_aliased_error: Option<PagingError>,
    unmap_error: Option<PagingError>,
    installed: RefCell<bool>,
    cache_attribute_source: CacheAttributeSource,
    // Track current mappings to provide realistic query behavior
    current_mappings: RefCell<Vec<(u64, u64, MemoryAttributes)>>,
}

impl PatinaPageTable for MockPageTable {
    fn map_memory_region(
        &mut self,
        base: PageFrameNumber,
        page_count: NonZeroUsize,
        attrs: MemoryAttributes,
    ) -> Result<(), PagingError> {
        let base = base.as_base_address() as u64;
        let len = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        if let Some(hook) = self.map_hook.as_mut() {
            hook();
        }
        if let Some(error) = self.map_error.take() {
            return Err(error);
        }
        self.mapped.borrow_mut().push((base, len, attrs));

        // Mirror the real page tables, which cannot record cache attributes the platform cannot apply.
        let attrs = match self.cache_attribute_source {
            CacheAttributeSource::Unsupported => attrs & MemoryAttributes::AccessAttributesMask,
            _ => attrs,
        };

        // Update current mappings - remove any overlapping regions first
        let mut current = self.current_mappings.borrow_mut();
        current.retain(|(existing_base, existing_len, _)| {
            let existing_end = existing_base + existing_len;
            let new_end = base + len;
            // Keep if no overlap
            !(base < existing_end && new_end > *existing_base)
        });
        // Add new mapping
        current.push((base, len, attrs));
        Ok(())
    }

    fn map_aliased_memory_region(
        &mut self,
        virtual_address: PageFrameNumber,
        physical_address: PageFrameNumber,
        page_count: NonZeroUsize,
        attrs: MemoryAttributes,
    ) -> Result<(), PagingError> {
        let virtual_address = virtual_address.as_base_address() as u64;
        let physical_address = physical_address.as_base_address() as u64;
        let len = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        if let Some(error) = self.map_aliased_error.take() {
            return Err(error);
        }
        self.aliased_mapped.borrow_mut().push((virtual_address, physical_address, len, attrs));
        self.current_mappings.borrow_mut().push((virtual_address, len, attrs));
        Ok(())
    }

    fn unmap_memory_region(&mut self, base: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError> {
        let base = base.as_base_address() as u64;
        let len = page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or(PagingError::InvalidMemoryRange)? as u64;
        if let Some(error) = self.unmap_error.take() {
            return Err(error);
        }
        self.unmapped.borrow_mut().push((base, len));

        // Remove from current mappings
        let mut current = self.current_mappings.borrow_mut();
        current.retain(|(existing_base, existing_len, _)| {
            let existing_end = existing_base + existing_len;
            let new_end = base + len;
            // Keep if no overlap
            !(base < existing_end && new_end > *existing_base)
        });
        Ok(())
    }

    fn query_memory_region(
        &self,
        base: PageFrameNumber,
        page_count: NonZeroUsize,
    ) -> Result<MemoryAttributes, (PagingError, Option<MemoryAttributes>)> {
        let base = base.as_base_address() as u64;
        let len =
            page_count.get().checked_mul(patina::UEFI_PAGE_SIZE).ok_or((PagingError::InvalidMemoryRange, None))? as u64;
        let current = self.current_mappings.borrow();
        let end = base + len;

        // Find a mapping that covers the requested range
        for (mapped_base, mapped_len, attrs) in current.iter() {
            let mapped_end = mapped_base + mapped_len;
            if *mapped_base <= base && end <= mapped_end {
                return Ok(*attrs);
            }
        }

        // No mapping found - return NoMapping error with no cache attributes
        Err((PagingError::NoMapping, None))
    }

    fn cache_attribute_source(&self) -> CacheAttributeSource {
        self.cache_attribute_source
    }

    fn install_page_table(&mut self) -> Result<(), PagingError> {
        *self.installed.borrow_mut() = true;
        Ok(())
    }
    fn dump_page_tables(&self, _address: PageFrameNumber, _page_count: NonZeroUsize) -> Result<(), PagingError> {
        // No-op for testing
        Ok(())
    }

    fn handle_cacheability_change(
        &self,
        _address: u64,
        _size: u64,
        _old_cache_attributes: MemoryAttributes,
        _new_cache_attributes: MemoryAttributes,
    ) {
    }
}

// SAFETY: MockPageTable uses interior mutability for test-only state and is not shared across threads in tests.
unsafe impl Send for MockPageTable {}
// SAFETY: MockPageTable's interior mutability is confined to test usage where concurrent access is controlled.
unsafe impl Sync for MockPageTable {}

impl Default for MockPageTable {
    fn default() -> Self {
        Self::new()
    }
}

impl MockPageTable {
    pub fn set_map_hook(&mut self, hook: impl FnMut() + 'static) {
        self.map_hook = Some(Box::new(hook));
    }

    pub fn fail_next_map_memory_region(&mut self, error: PagingError) {
        self.map_error = Some(error);
    }

    pub fn fail_next_map_aliased_memory_region(&mut self, error: PagingError) {
        self.map_aliased_error = Some(error);
    }

    pub fn fail_next_unmap_memory_region(&mut self, error: PagingError) {
        self.unmap_error = Some(error);
    }

    pub fn set_cache_attribute_source(&mut self, source: CacheAttributeSource) {
        self.cache_attribute_source = source;
    }

    pub fn get_mapped_regions(&self) -> Vec<(u64, u64, MemoryAttributes)> {
        self.mapped.borrow().clone()
    }

    pub fn get_unmapped_regions(&self) -> Vec<(u64, u64)> {
        self.unmapped.borrow().clone()
    }

    pub fn get_aliased_mapped_regions(&self) -> Vec<(u64, u64, u64, MemoryAttributes)> {
        self.aliased_mapped.borrow().clone()
    }

    pub fn get_current_mappings(&self) -> Vec<(u64, u64, MemoryAttributes)> {
        self.current_mappings.borrow().clone()
    }

    pub fn new() -> Self {
        Self {
            mapped: RefCell::new(Vec::new()),
            aliased_mapped: RefCell::new(Vec::new()),
            unmapped: RefCell::new(Vec::new()),
            map_error: None,
            map_hook: None,
            map_aliased_error: None,
            unmap_error: None,
            installed: RefCell::new(false),
            cache_attribute_source: CacheAttributeSource::Processor,
            current_mappings: RefCell::new(Vec::new()),
        }
    }
}

pub struct MockPageTableWrapper {
    inner: std::rc::Rc<std::cell::RefCell<MockPageTable>>,
}

impl MockPageTableWrapper {
    pub fn new(inner: std::rc::Rc<std::cell::RefCell<MockPageTable>>) -> Self {
        Self { inner }
    }
}

impl PatinaPageTable for MockPageTableWrapper {
    fn map_memory_region(
        &mut self,
        base: PageFrameNumber,
        page_count: NonZeroUsize,
        attrs: MemoryAttributes,
    ) -> Result<(), PagingError> {
        self.inner.borrow_mut().map_memory_region(base, page_count, attrs)
    }

    fn map_aliased_memory_region(
        &mut self,
        virtual_address: PageFrameNumber,
        physical_address: PageFrameNumber,
        page_count: NonZeroUsize,
        attrs: MemoryAttributes,
    ) -> Result<(), PagingError> {
        self.inner.borrow_mut().map_aliased_memory_region(virtual_address, physical_address, page_count, attrs)
    }

    fn unmap_memory_region(&mut self, base: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError> {
        self.inner.borrow_mut().unmap_memory_region(base, page_count)
    }

    fn query_memory_region(
        &self,
        base: PageFrameNumber,
        page_count: NonZeroUsize,
    ) -> Result<MemoryAttributes, (PagingError, Option<MemoryAttributes>)> {
        self.inner.borrow().query_memory_region(base, page_count)
    }

    fn cache_attribute_source(&self) -> CacheAttributeSource {
        self.inner.borrow().cache_attribute_source()
    }

    fn install_page_table(&mut self) -> Result<(), PagingError> {
        self.inner.borrow_mut().install_page_table()
    }

    fn dump_page_tables(&self, address: PageFrameNumber, page_count: NonZeroUsize) -> Result<(), PagingError> {
        self.inner.borrow().dump_page_tables(address, page_count)
    }

    fn handle_cacheability_change(
        &self,
        address: u64,
        size: u64,
        old_cache_attributes: MemoryAttributes,
        new_cache_attributes: MemoryAttributes,
    ) {
        self.inner.borrow().handle_cacheability_change(address, size, old_cache_attributes, new_cache_attributes);
    }
}

/// Checks a lock failure's debug assertion or its release return value.
pub(crate) fn assert_checked_lock_failure<T: core::fmt::Debug + PartialEq>(operation: impl FnOnce() -> T, expected: T) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation));
    if cfg!(debug_assertions) {
        assert!(result.is_err(), "checked lock failure should panic in debug builds");
    } else {
        assert_eq!(result.expect("checked lock failure should not panic in release builds"), expected);
    }
}

/// All tests should run from inside this.
pub(crate) fn with_global_lock<F: Fn() + std::panic::RefUnwindSafe>(f: F) -> Result<(), Box<dyn Any + Send>> {
    let _guard = GLOBAL_STATE_TEST_LOCK.lock().unwrap();
    let result = std::panic::catch_unwind(|| {
        f();
    });

    // Some tests exercise code paths that disable CPU interrupts (e.g. the CPU arch protocol or
    // TPL handling). On host test builds the SDK arch tracks interrupt state in a process-global
    // static shared by every test in this binary, so a test that leaves interrupts disabled would
    // pollute later tests. Restore interrupts to enabled here (runs even if `f` panicked, since the
    // panic was caught above) so the state never leaks across tests.
    patina::arch::enable_interrupts();

    result
}

/// Like [`with_global_lock`], but additionally resets the shared global state via
/// [`reset_global_state`] both before running `f` (so the test starts from a clean slate
/// regardless of what a prior test left behind) and after `f` returns or panics (so nothing
/// leaks to the next test).
///
/// This is the preferred entry point for tests that mutate the global GCD, protocol database, or
/// allocators as it makes correct cleanup automatic.
///
/// Tests that also mutate *other* global state (for example the system table pointer or a
/// per-module static) should register an additional [`StateGuard`] inside the closure to reset
/// that state or use [`with_global_lock`] directly, since [`reset_global_state`] intentionally
/// does not touch subsystem-specific state.
pub(crate) fn with_clean_global_lock<F: Fn() + std::panic::RefUnwindSafe>(f: F) -> Result<(), Box<dyn Any + Send>> {
    with_global_lock(|| {
        // Reset on exit (even if `f` panics), and up front, so the test both starts and ends clean.
        let _guard = StateGuard::new(reset_global_state);
        reset_global_state();
        f();
    })
}

/// Allocates a chunk of memory of the specified size from the system allocator.
///
/// The memory allocated will be 64Kb aligned to simplify alignment requirements such
/// as `AArch64` runtime memory.
///
/// ## Safety
/// This function is intended for test code only. The caller must ensure that the size is valid
/// for allocation.
pub(crate) unsafe fn get_memory(size: usize) -> &'static mut [u8] {
    // SAFETY: Test code - allocates memory from the system allocator with UEFI page alignment.
    // The returned slice is intentionally leaked for test simplicity and valid for 'static lifetime.
    let addr = unsafe { alloc::alloc::alloc(alloc::alloc::Layout::from_size_align(size, 0x10000).unwrap()) };
    // SAFETY: The allocated pointer is valid for `size` bytes and properly aligned.
    unsafe { core::slice::from_raw_parts_mut(addr, size) }
}

// default GCD allocation.
const TEST_GCD_MEM_SIZE: usize = 0x1000000;

/// Reset the GCD with a default chunk of memory from the system allocator. This will ensure that the GCD is able
/// to support interactions with other core subsystem (e.g. allocators).
///
/// Note: for simplicity, this implementation intentionally leaks the memory allocated for the GCD. Expectation is
/// that this should be called few enough times in testing so that this leak does not cause problems.
///
/// ## Safety
/// This function modifies global state. It should be called with the test lock held to ensure
/// that no other tests are concurrently modifying the GCD.
pub(crate) unsafe fn init_test_gcd(size: Option<usize>) {
    let size = size.unwrap_or(TEST_GCD_MEM_SIZE);
    // SAFETY: Allocates memory from the system allocator with UEFI page alignment for GCD memory blocks.
    let addr = unsafe { alloc::alloc::alloc(alloc::alloc::Layout::from_size_align(size, 0x1000).unwrap()) };
    // SAFETY: Resetting the global GCD state in test context - called with test lock held.
    unsafe { GCD.reset() };
    GCD.init(48, 16);
    // SAFETY: Initializing GCD memory blocks with allocated memory.
    unsafe {
        NonZeroUsize::new(uefi_size_to_pages!(TEST_GCD_MEM_SIZE))
            .ok_or(EfiError::InvalidParameter)
            .and_then(|page_count| {
                GCD.init_memory_blocks(
                    GcdMemoryType::SystemMemory,
                    PageFrameNumber::from_base_address((addr as usize) as usize).expect("page-aligned test address"),
                    page_count,
                    efi::MEMORY_WB,
                    efi::MEMORY_UC
                        | efi::MEMORY_WC
                        | efi::MEMORY_WT
                        | efi::MEMORY_WB
                        | efi::MEMORY_WP
                        | efi::MEMORY_RP
                        | efi::MEMORY_XP
                        | efi::MEMORY_RO,
                )
            })
            .unwrap()
    };
}

/// Resets the ALLOCATOR map to empty and resets the static allocators
///
/// ## Safety
/// This function modifies global state. It should be called with the test lock held to ensure
/// that no other tests are concurrently modifying the allocator state.
pub(crate) unsafe fn reset_allocators() {
    // SAFETY: Test code - resetting the global allocator state with the test lock held.
    unsafe { crate::allocator::reset_allocators() }
}

/// Resets the shared global state that tests mutate: the [`GCD`], the protocol database
/// (`PROTOCOL_DB`), and the allocators to a clean, uninitialized state.
///
/// Every reset performed here is idempotent and independent of whether the corresponding subsystem
/// was initialized, and no test relies on inheriting any of this state (each consumer re-initializes
/// what it needs on entry). It is recommended to register it in a [`StateGuard`] before test setup
/// so that cleanup runs even if setup panics.
///
/// This intentionally does not reset subsystem-specific state (for example the system table or
/// per-module statics) so it is more broadly applicable.
///
/// ## Locking
/// Must be called with the global test lock held (see [`with_global_lock`]). It does not acquire
/// the lock itself.
pub(crate) fn reset_global_state() {
    // SAFETY: Callers hold the global test lock, so no other test can access the state concurrently.
    unsafe {
        GCD.reset();
        PROTOCOL_DB.reset();
        reset_allocators();
    }
}

/// Reset and re-initialize the protocol database to default empty state.
///
/// ## Safety
/// This function modifies global state. It should be called with the test lock held to ensure
/// that no other tests are concurrently modifying the protocol database.
pub(crate) unsafe fn init_test_protocol_db() {
    // SAFETY: Test code - resetting the global protocol database state with the test lock held.
    unsafe { PROTOCOL_DB.reset() };
    PROTOCOL_DB.init_protocol_db();
}

/// Size in bytes of one resource descriptor HOB as written by [`write_resource_descriptor_hob`].
/// This matches the format `gcd::parse_resource_descriptor_hob` accepts for this build which is
/// determine by whether the `v1_resource_descriptor_support` feature is enabled.
#[cfg(feature = "v1_resource_descriptor_support")]
const RESOURCE_DESCRIPTOR_HOB_SIZE: usize = core::mem::size_of::<hob::ResourceDescriptor>();
#[cfg(not(feature = "v1_resource_descriptor_support"))]
const RESOURCE_DESCRIPTOR_HOB_SIZE: usize = core::mem::size_of::<ResourceDescriptorV2>();

/// Writes one resource descriptor HOB at `cursor`.
///
/// `desc` contains a V1 resource descriptor, so that is simply used if the `v1_resource_descriptor_support`
/// feature is active.
///
/// Returns `cursor` advanced past the written HOB.
///
/// ## Safety
/// `cursor` must be valid for a write of `RESOURCE_DESCRIPTOR_HOB_SIZE` bytes.
unsafe fn write_resource_descriptor_hob(cursor: *mut u8, desc: ResourceDescriptorV2) -> *mut u8 {
    #[cfg(feature = "v1_resource_descriptor_support")]
    {
        let mut v1 = desc.v1;
        v1.header.r#type = hob::RESOURCE_DESCRIPTOR;
        v1.header.length = RESOURCE_DESCRIPTOR_HOB_SIZE as u16;
        // SAFETY: caller guarantees `cursor` is valid for a write of `RESOURCE_DESCRIPTOR_HOB_SIZE` bytes.
        unsafe { core::ptr::copy(&raw const v1, cursor.cast::<hob::ResourceDescriptor>(), 1) };
    }
    #[cfg(not(feature = "v1_resource_descriptor_support"))]
    {
        // SAFETY: caller guarantees `cursor` is valid for a write of `RESOURCE_DESCRIPTOR_HOB_SIZE` bytes.
        unsafe { core::ptr::copy(&raw const desc, cursor.cast::<ResourceDescriptorV2>(), 1) };
    }

    // SAFETY: advances within the same allocation the caller already guaranteed is large enough.
    unsafe { cursor.add(RESOURCE_DESCRIPTOR_HOB_SIZE) }
}

pub(crate) fn build_test_hob_list(mem_size: u64) -> *const c_void {
    // SAFETY: Test code - allocates memory for the test HOB list.
    let mem = unsafe { get_memory(mem_size as usize) };
    let mem_base = mem.as_mut_ptr() as u64;
    assert!(mem_size >= 0x1B0000);

    // Build a test HOB list that describes memory layout as follows:
    //
    // Base:         offset 0                   ************
    // HobList:      offset base+0              HOBS
    // Empty:        offset base+HobListSize    N/A
    // SystemMemory  offset base+0x0E0000       SystemMemory (resource_descriptor1)
    // Reserved      offset base+0x190000       Untested SystemMemory (resource_descriptor2)
    // FreeMemory    offset base+0x1A0000       FreeMemory (phit)
    // End           offset base+mem_size       ************
    //
    // The test HOB list will also include resource descriptor hobs that describe MMIO/IO as follows:
    // MMIO at 0x10000000 size 0x1000000 (resource_descriptor3)
    // FirmwareDevice at 0x11000000 size 0x1000000 (resource_descriptor4)
    // Reserved at 0x12000000 size 0x1000000 (resource_descriptor5)
    // Legacy I/O at 0x1000 size 0xF000 (resource_descriptor6)
    // Reserved Legacy I/O at 0x0000 size 0x1000 (resource_descriptor7)
    //
    // The test HOB list will also include resource allocation hobs that describe allocations as follows:
    // A Memory Allocation Hob for each memory type. This will be placed in the SystemMemory region at base+0xE0000 with
    // appropriate granularity for each type (64KB for runtime types on aarch64, 4KB otherwise). There is also a Memory
    // Allocation Hob for MMIO space at 0x10000000 for 0x2000 bytes. A Firmware Volume HOB located in the FirmwareDevice
    // region at 0x10000000
    //
    // The system memory is of length 0xB0000 bytes. This includes 0xA0000 for the regular allocations plus 0x10000 for
    // potential stack allocations. 0xA0000 bytes allows for each memory type to be aligned up to 64kb. Really, only
    // 0x70000 bytes is needed for that in the current layout of allocation hobs, but leaving room provides flexibility
    // for future changes.
    //
    let phit = hob::PhaseHandoffInformationTable {
        header: HobHeader {
            r#type: hob::HANDOFF,
            length: core::mem::size_of::<hob::PhaseHandoffInformationTable>() as u16,
            reserved: 0x00000000,
        },
        version: 0x0009,
        boot_mode: BootMode::BootAssumingNoConfigurationChanges,
        memory_top: mem_base + mem_size,
        memory_bottom: mem_base,
        free_memory_top: mem_base + mem_size,
        free_memory_bottom: mem_base + 0x1A0000,
        end_of_hob_list: mem_base
            + core::mem::size_of::<hob::PhaseHandoffInformationTable>() as u64
            + core::mem::size_of::<hob::Cpu>() as u64
            + (RESOURCE_DESCRIPTOR_HOB_SIZE as u64) * 7
            + (core::mem::size_of::<hob::MemoryAllocation>() as u64) * 11  // 10 memory type allocations + 1 MMIO
            + core::mem::size_of::<hob::FirmwareVolume>() as u64
            + core::mem::size_of::<HobHeader>() as u64,
    };

    let cpu = hob::Cpu {
        header: HobHeader { r#type: hob::CPU, length: core::mem::size_of::<hob::Cpu>() as u16, reserved: 0 },
        size_of_memory_space: 48,
        size_of_io_space: 16,
        reserved: Default::default(),
    };

    let resource_descriptor1 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_SYSTEM_MEMORY,
            resource_attribute: hob::TESTED_MEMORY_ATTRIBUTES | hob::EFI_RESOURCE_ATTRIBUTE_WRITE_BACK_CACHEABLE,
            physical_start: mem_base + 0xE0000,
            resource_length: 0xB0000,
        },
        attributes: efi::MEMORY_WB,
    };

    let resource_descriptor2 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_SYSTEM_MEMORY,
            resource_attribute: hob::INITIALIZED_MEMORY_ATTRIBUTES | hob::EFI_RESOURCE_ATTRIBUTE_WRITE_BACK_CACHEABLE,
            physical_start: mem_base + 0x190000,
            resource_length: 0x10000,
        },
        attributes: efi::MEMORY_WB,
    };

    let resource_descriptor3 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_MEMORY_MAPPED_IO,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT
                | hob::EFI_RESOURCE_ATTRIBUTE_INITIALIZED
                | hob::EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE,
            physical_start: 0x10000000,
            resource_length: 0x1000000,
        },
        attributes: efi::MEMORY_UC,
    };

    let resource_descriptor4 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_FIRMWARE_DEVICE,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT
                | hob::EFI_RESOURCE_ATTRIBUTE_INITIALIZED
                | hob::EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE,
            physical_start: 0x11000000,
            resource_length: 0x1000000,
        },
        attributes: efi::MEMORY_UC,
    };

    let resource_descriptor5 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_MEMORY_RESERVED,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT
                | hob::EFI_RESOURCE_ATTRIBUTE_INITIALIZED
                | hob::EFI_RESOURCE_ATTRIBUTE_WRITE_BACK_CACHEABLE,
            physical_start: 0x12000000,
            resource_length: 0x1000000,
        },
        attributes: efi::MEMORY_WB,
    };

    let resource_descriptor6 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_IO,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT | hob::EFI_RESOURCE_ATTRIBUTE_INITIALIZED,
            physical_start: 0x1000,
            resource_length: 0xF000,
        },
        attributes: 0, // Cacheability not applicable for I/O space
    };

    let resource_descriptor7 = ResourceDescriptorV2 {
        v1: hob::ResourceDescriptor {
            header: HobHeader {
                r#type: hob::RESOURCE_DESCRIPTOR2,
                length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                reserved: 0x00000000,
            },
            owner: ZERO,
            resource_type: hob::EFI_RESOURCE_IO_RESERVED,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT,
            physical_start: 0x0000,
            resource_length: 0x1000,
        },
        attributes: 0, // Cacheability not applicable for reserved I/O space
    };

    let mut allocation_hob_template = hob::MemoryAllocation {
        header: HobHeader {
            r#type: hob::MEMORY_ALLOCATION,
            length: core::mem::size_of::<hob::MemoryAllocation>() as u16,
            reserved: 0x00000000,
        },
        alloc_descriptor: MemoryAllocationHeader {
            name: ZERO,
            memory_base_address: 0,
            memory_length: 0x1000,
            memory_type: efi::RESERVED_MEMORY_TYPE,
            reserved: Default::default(),
        },
    };

    let firmware_volume_hob = hob::FirmwareVolume {
        header: HobHeader {
            r#type: hob::FV,
            length: core::mem::size_of::<hob::FirmwareVolume>() as u16,
            reserved: 0x00000000,
        },
        base_address: resource_descriptor4.v1.physical_start,
        length: 0x80000,
    };

    let end = HobHeader { r#type: hob::END_OF_HOB_LIST, length: core::mem::size_of::<HobHeader>() as u16, reserved: 0 };

    // SAFETY: Test code - constructing a test HOB list by copying structures into allocated memory.
    // The memory is allocated in this function.
    unsafe {
        let mut cursor = mem.as_mut_ptr();

        //PHIT HOB
        core::ptr::copy(&raw const phit, cursor.cast::<hob::PhaseHandoffInformationTable>(), 1);
        cursor = cursor.add(usize::from(phit.header.length));

        //CPU HOB
        core::ptr::copy(&raw const cpu, cursor.cast::<hob::Cpu>(), 1);
        cursor = cursor.add(usize::from(cpu.header.length));

        // resource descriptor HOBs - created as V1 or V2 depending on whether
        // the `v1_resource_descriptor_support` feature is active.
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor1);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor2);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor3);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor4);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor5);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor6);
        cursor = write_resource_descriptor_hob(cursor, resource_descriptor7);

        //memory allocation HOBs.
        let mut address: u64 = resource_descriptor1.v1.physical_start;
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
            let granularity = crate::memory_bin::MemoryBinManager::granularity_for_type(*memory_type) as u64;

            // Make sure the memory region is aligned as needed.
            address = patina::align_up(address, granularity).unwrap();
            allocation_hob_template.alloc_descriptor.memory_base_address = address;
            allocation_hob_template.alloc_descriptor.memory_type = *memory_type;
            allocation_hob_template.alloc_descriptor.memory_length = granularity;

            core::ptr::copy(&raw const allocation_hob_template, cursor.cast::<hob::MemoryAllocation>(), 1);
            cursor = cursor.add(usize::from(allocation_hob_template.header.length));
            address += granularity;
        }

        // Double check this never over-runs the memory region.
        assert!(address <= resource_descriptor1.v1.physical_start + resource_descriptor1.v1.resource_length);

        // memory allocation HOB for MMIO space
        allocation_hob_template.alloc_descriptor.memory_base_address = resource_descriptor3.v1.physical_start;
        allocation_hob_template.alloc_descriptor.memory_length = 0x2000;
        allocation_hob_template.alloc_descriptor.memory_type = efi::MEMORY_MAPPED_IO;
        core::ptr::copy(&raw const allocation_hob_template, cursor.cast::<hob::MemoryAllocation>(), 1);
        cursor = cursor.add(usize::from(allocation_hob_template.header.length));

        //FV HOB.
        core::ptr::copy(&raw const firmware_volume_hob, cursor.cast::<hob::FirmwareVolume>(), 1);
        cursor = cursor.add(usize::from(firmware_volume_hob.header.length));

        core::ptr::copy(&raw const end, cursor.cast::<HobHeader>(), 1);
    }
    mem.as_ptr().cast::<c_void>()
}

/// To enable logging, set the `RUST_LOG` environment variable to the desired
/// log level (e.g., `debug`, `info`, `warn`, `error`) before running the tests.
///
/// For example:
///
/// ```sh
/// RUST_LOG=debug cargo test -p patina_dxe_core allocator::usage_tests::uefi_memory_map -- --nocapture
/// ```
///
/// `PowerShell` example:
///
/// ```powershell
/// $env:RUST_LOG="debug"; cargo test -p patina_dxe_core allocator::usage_tests::uefi_memory_map -- --nocapture
/// ```
///
/// When `RUST_LOG` is not set, an always-enabled silent logger is installed.This produces no
/// output but causes `log::log_enabled!()` to return `true`, so the format and dispatch branch
/// inside each `log::*!` macro still executes during tests and is counted by coverage instrumentation.
pub(crate) fn init_test_logger() {
    use std::sync::OnceLock;
    static INIT: OnceLock<()> = OnceLock::new();

    /// Logger that reports every record as enabled but discards them. Used in tests so
    /// `log::log_enabled!()` returns `true` without producing any output.
    struct AlwaysEnabledSilentLogger;

    impl log::Log for AlwaysEnabledSilentLogger {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, _record: &log::Record<'_>) {}
        fn flush(&self) {}
    }

    static SILENT_LOGGER: AlwaysEnabledSilentLogger = AlwaysEnabledSilentLogger;

    INIT.get_or_init(|| {
        if std::env::var("RUST_LOG").is_ok() {
            // User asked for output via RUST_LOG, use env_logger.
            env_logger::Builder::from_default_env().init();
        } else {
            // Silent but always-enabled, so log lines are still covered by tests.
            let _ = log::set_logger(&SILENT_LOGGER);
            log::set_max_level(log::LevelFilter::Trace);
        }
    });
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::{
        c_void,
        test_support::{BootMode, HobHeader, MemoryAllocationHeader, get_memory, hob},
    };
    use patina::{
        guid as base_guids,
        pi::hob::{Hob::MemoryAllocationModule, ResourceDescriptorV2},
    };

    // Compact Hoblist with DXE core Alloction hob. Use this when DXE core hob is required.
    pub(crate) fn build_test_hob_list_compact(mem_size: u64) -> *const c_void {
        // SAFETY: Test code - allocates memory for compact test HOB list. mem_size is large
        // enough to hold all HOB structures in the given unit test infrastructure.
        let mem = unsafe { get_memory(mem_size as usize) };
        let mem_base = mem.as_mut_ptr() as u64;

        // Build a test HOB list that describes memory

        let phit = hob::PhaseHandoffInformationTable {
            header: HobHeader {
                r#type: hob::HANDOFF,
                length: core::mem::size_of::<hob::PhaseHandoffInformationTable>() as u16,
                reserved: 0x00000000,
            },
            version: 0x0009,
            boot_mode: BootMode::BootAssumingNoConfigurationChanges,
            memory_top: mem_base + mem_size,
            memory_bottom: mem_base,
            free_memory_top: mem_base + mem_size,
            free_memory_bottom: mem_base + 0x100000,
            end_of_hob_list: mem_base
                + core::mem::size_of::<hob::PhaseHandoffInformationTable>() as u64
                + core::mem::size_of::<hob::Cpu>() as u64
                + RESOURCE_DESCRIPTOR_HOB_SIZE as u64 // Only 1 system memory HOB
                + core::mem::size_of::<HobHeader>() as u64,
        };

        let cpu = hob::Cpu {
            header: HobHeader { r#type: hob::CPU, length: core::mem::size_of::<hob::Cpu>() as u16, reserved: 0 },
            size_of_memory_space: 48,
            size_of_io_space: 16,
            reserved: Default::default(),
        };

        let resource_descriptor1 = ResourceDescriptorV2 {
            v1: hob::ResourceDescriptor {
                header: HobHeader {
                    r#type: hob::RESOURCE_DESCRIPTOR2,
                    length: core::mem::size_of::<ResourceDescriptorV2>() as u16,
                    reserved: 0x00000000,
                },
                owner: ZERO,
                resource_type: hob::EFI_RESOURCE_SYSTEM_MEMORY,
                resource_attribute: hob::TESTED_MEMORY_ATTRIBUTES,
                physical_start: mem_base + 0xE0000,
                resource_length: 0x10000,
            },
            attributes: efi::MEMORY_WB,
        };

        let mut allocation_hob_template: hob::MemoryAllocationModule = hob::MemoryAllocationModule {
            header: HobHeader {
                r#type: hob::MEMORY_ALLOCATION,
                length: core::mem::size_of::<hob::MemoryAllocationModule>() as u16,
                reserved: 0x00000000,
            },
            alloc_descriptor: MemoryAllocationHeader {
                name: ZERO,
                memory_base_address: 0,
                memory_length: 0x1000,
                memory_type: efi::LOADER_CODE,
                reserved: Default::default(),
            },
            module_name: base_guids::DXE_CORE_ID,
            entry_point: 0,
        };

        let end =
            HobHeader { r#type: hob::END_OF_HOB_LIST, length: core::mem::size_of::<HobHeader>() as u16, reserved: 0 };

        // SAFETY: Test code - constructing a compact test HOB list by copying structures into allocated memory.
        // The memory is valid and large enough to hold all HOB structures in the given unit test infrastructure
        // implementation.
        unsafe {
            let mut cursor = mem.as_mut_ptr();

            // PHIT HOB
            core::ptr::copy(&raw const phit, cursor.cast::<hob::PhaseHandoffInformationTable>(), 1);
            cursor = cursor.add(usize::from(phit.header.length));

            // CPU HOB
            core::ptr::copy(&raw const cpu, cursor.cast::<hob::Cpu>(), 1);
            cursor = cursor.add(usize::from(cpu.header.length));

            // Resource descriptor HOB
            cursor = write_resource_descriptor_hob(cursor, resource_descriptor1);

            // Memory allocation HOBs.
            for (idx, memory_type) in [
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
            ]
            .iter()
            .enumerate()
            {
                allocation_hob_template.alloc_descriptor.memory_base_address =
                    resource_descriptor1.v1.physical_start + idx as u64 * 0x1000;
                allocation_hob_template.alloc_descriptor.memory_type = *memory_type;
                allocation_hob_template.module_name = base_guids::DXE_CORE_ID;

                core::ptr::copy(&raw const allocation_hob_template, cursor.cast::<hob::MemoryAllocationModule>(), 1);
                cursor = cursor.add(usize::from(allocation_hob_template.header.length));
            }

            core::ptr::copy(&raw const end, cursor.cast::<HobHeader>(), 1);
        }
        mem.as_ptr().cast::<c_void>()
    }

    //
    // Fill in Dxe Image in to hoblist.
    // Usage - fill_file_buffer_in_memory_allocation_module(&hob_list).unwrap();
    //
    pub(crate) fn fill_file_buffer_in_memory_allocation_module(hob_list: &HobList) -> Result<(), &'static str> {
        let mut file = File::open(test_collateral!("RustImageTestDxe.efi")).expect("failed to open test file.");
        let mut image: Vec<u8> = Vec::new();
        file.read_to_end(&mut image).expect("failed to read test file");

        // Locate the MemoryAllocationModule HOB for the DXE Core
        let dxe_core_hob = hob_list
            .iter()
            .find_map(|hob| match hob {
                MemoryAllocationModule(module) if module.module_name == base_guids::DXE_CORE_ID => Some(module),
                _ => None,
            })
            .ok_or("DXE Core MemoryAllocationModule HOB not found")?;

        let memory_base_address = dxe_core_hob.alloc_descriptor.memory_base_address;
        let memory_length = dxe_core_hob.alloc_descriptor.memory_length;

        // Assert that the memory base address and length are valid
        assert!(memory_base_address > 0, "Memory base address is invalid (0).");
        assert!(memory_length > 0, "Memory length is invalid (0).");

        // Get the file size
        let file_size = file.metadata().map_err(|_| "Failed to get file metadata")?.len();

        if file_size > (memory_length as usize).try_into().unwrap() {
            return Err("File contents exceed allocated memory length");
        }

        // SAFETY: Test code - writing file contents into memory region specified by the DXE core HOB.
        // The memory region is valid and sized according to the HOB. The file size has been checked to
        // verify that it fits within the allocated memory length.
        unsafe {
            let memory_slice = slice::from_raw_parts_mut(memory_base_address as *mut u8, memory_length as usize);
            let file_size = file_size as usize; // Convert file_size to usize
            memory_slice[..file_size].copy_from_slice(&image);
            assert_eq!(
                &memory_slice[..file_size], // Use file_size as usize
                &image[..],
                "File contents were not correctly written to memory."
            );
        }

        Ok(())
    }

    #[test]
    fn test_build_test_hob_list_compact() {
        // Note: The mem_size specified here must  be large enough to hold all HOB structures in this test
        // infrastructure.
        let physical_hob_list = build_test_hob_list_compact(0x2000000);
        let mut hob_list = HobList::default();
        hob_list.discover_hobs(physical_hob_list);
        fill_file_buffer_in_memory_allocation_module(&hob_list).unwrap();
    }
}
