//! This module provides a Box type whose lifetime is tied to the UEFI Boot Services.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::slice;
use core::{
    mem,
    ops::{Deref, DerefMut},
    ptr,
};

use super::BootServices;
use crate::error::{EfiError, Result};
use crate::uefi::memory::EfiMemoryType;

/// A boxed type to wrap a [`BootServices`] implementation
#[derive(Debug)]
pub struct BootServicesBox<'a, T: ?Sized, B: BootServices + ?Sized> {
    ptr: *mut T,
    boot_services: &'a B,
}

impl<'a, T, B: BootServices> BootServicesBox<'a, T, B> {
    /// Create a new `BootServicesBox` containing the provided value
    ///
    /// ## Errors
    /// Returns an allocation error, or [`EfiError::Unsupported`] if `T` requires more than pool alignment.
    pub fn new(value: T, memory_type: EfiMemoryType, boot_services: &'a B) -> Result<Self> {
        // allocate_pool guarantees 8 byte alignment, so in order to use this, we have to ensure
        // we don't have a larger alignment requirement.
        if mem::align_of::<T>() > 8 {
            return Err(EfiError::Unsupported);
        }

        // Make sure we allocate at least one byte, as allocate_pool requires.
        let size = mem::size_of_val(&value).max(1);
        let ptr = boot_services.allocate_pool(memory_type, size)?.cast::<T>();
        if ptr.is_null() {
            return Err(EfiError::OutOfResources);
        }
        // SAFETY: ptr was just allocated with the exact size needed for T.
        // The pointer is valid and uninitialized, making ptr::write safe.
        unsafe { ptr::write(ptr, value) };
        Ok(Self { ptr, boot_services })
    }

    /// Create a `BootServicesBox` from the provided raw pointer
    ///
    /// # Safety
    /// ptr must be valid, and must be legal to call `boot_services::free_pool(ptr)`. The easiest way to guarantee this
    /// is to only use `from_raw` on pointers created by `BootServicesBox::into_raw`* functions.
    pub unsafe fn from_raw(ptr: *mut T, boot_services: &'a B) -> Self {
        Self { ptr, boot_services }
    }

    /// Consumes the `BootServicesBox`, returning a raw pointer to the underlying data.
    pub fn into_raw(self) -> *const T {
        self.ptr.cast_const()
    }

    /// Consumes the `BootServicesBox`, returning a mutable raw pointer to the underlying data.
    pub fn into_raw_mut(self) -> *mut T {
        self.ptr
    }

    /// Leaks the box, such that the memory will not be freed even if all references to it are dropped.
    pub fn leak(self) -> &'a mut T {
        // SAFETY: ptr is valid for T as it was allocated by allocate_pool and initialized by ptr::write
        // in new(). The returned reference has lifetime 'a, bounded by the BootServices reference.
        let leak = unsafe { self.ptr.as_mut() }.unwrap();
        mem::forget(self);
        leak
    }
}

impl<'a, T, B: BootServices> BootServicesBox<'a, [T], B> {
    /// Create a boot services box from raw pointer and length.
    ///
    /// # Safety
    ///
    /// Caller must ensure that the pointer and len are correct and that rust pointer invariants (e.g. no aliasing) are respected.
    pub unsafe fn from_raw_parts_mut(ptr: *mut T, len: usize, boot_services: &'a B) -> Self {
        // SAFETY: The caller guarantees that ptr and len are valid and that slice invariants are upheld.
        let ptr = unsafe { slice::from_raw_parts_mut(ptr, len) };
        Self { ptr, boot_services }
    }
}

impl<T: ?Sized, B: BootServices + ?Sized> Drop for BootServicesBox<'_, T, B> {
    fn drop(&mut self) {
        // SAFETY: The pointer was allocated by BootServicesBox and is valid.
        let _ = unsafe { self.boot_services.free_pool(self.ptr.cast::<u8>()) };
    }
}

impl<T: ?Sized, B: BootServices> Deref for BootServicesBox<'_, T, B> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: ptr is valid and properly initialized. It was created by allocate_pool and
        // initialized by ptr::write, or created through from_raw with a caller safety contract.
        unsafe { self.ptr.as_ref() }.unwrap()
    }
}

impl<T: ?Sized, B: BootServices> DerefMut for BootServicesBox<'_, T, B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: ptr is valid and properly initialized. It was created by allocate_pool and
        // initialized by ptr::write, or created through from_raw with a caller safety contract.
        // Exclusive access is ensured by &mut self.
        unsafe { self.ptr.as_mut() }.unwrap()
    }
}

impl<T: ?Sized, B: BootServices> AsRef<T> for BootServicesBox<'_, T, B> {
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: ?Sized, B: BootServices> AsMut<T> for BootServicesBox<'_, T, B> {
    fn as_mut(&mut self) -> &mut T {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uefi::boot_services::MockBootServices;

    #[test]
    fn test_boot_services_box_rejects_overaligned_value() {
        #[repr(align(16))]
        struct Overaligned;
        let mut services = MockBootServices::new();
        services.expect_allocate_pool().never();
        assert!(matches!(
            BootServicesBox::new(Overaligned, EfiMemoryType::BootServicesData, &services),
            Err(EfiError::Unsupported)
        ));
    }

    #[test]
    fn test_boot_services_box_allocation_failure() {
        let mut services = MockBootServices::new();
        services.expect_allocate_pool().returning(|_, _| Err(EfiError::OutOfResources.into()));
        assert!(matches!(
            BootServicesBox::new(1u64, EfiMemoryType::BootServicesData, &services),
            Err(EfiError::OutOfResources)
        ));
    }

    #[test]
    fn test_boot_services_box_null_allocation() {
        let mut services = MockBootServices::new();
        services.expect_allocate_pool().returning(|_, _| Ok(core::ptr::null_mut()));
        assert!(matches!(
            BootServicesBox::new(1u64, EfiMemoryType::BootServicesData, &services),
            Err(EfiError::OutOfResources)
        ));
    }
}
