//! UEFI specification definitions and interfaces.
//!
//! Groups the modules that implement or wrap UEFI specification concepts:
//! boot and runtime services, protocols, device paths, decompression, and
//! related base types.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

/// Reads a possibly-null EFI function pointer without constructing a null Rust function pointer.
///
/// # Safety
///
/// `field` must be an aligned pointer to an initialized EFI function-pointer slot with no concurrent
/// writes. A non-null slot must contain a valid function pointer of type `F`, with the same
/// representation as a data pointer.
#[cfg(any(test, feature = "alloc"))]
unsafe fn get_table_function_checked<F: Copy>(field: *const F) -> Option<F> {
    const { assert!(core::mem::size_of::<F>() == core::mem::size_of::<*const ()>()) };
    // SAFETY: The caller guarantees an initialized, pointer-sized slot.
    if unsafe { field.cast::<*const ()>().read() }.is_null() {
        None
    } else {
        // SAFETY: The caller guarantees that a non-null slot contains a valid F.
        Some(unsafe { field.read() })
    }
}

/// Reads an EFI service table slot as a possibly-null function pointer.
///
/// Must be used in an `unsafe` context; see [`get_table_function_checked`] for the safety contract.
#[cfg(any(test, feature = "alloc"))]
macro_rules! efi_service_fn {
    ($table:expr, $field:ident) => {{ crate::uefi::get_table_function_checked(&raw const ($table).$field) }};
}

pub mod acpi_table;
#[cfg(any(test, feature = "alloc"))]
pub mod boot_services;
pub mod decompress;
#[cfg(any(test, feature = "alloc"))]
pub mod device_path;
#[cfg(any(test, feature = "alloc"))]
pub mod driver_binding;
pub mod event;
pub mod memory;
#[cfg(any(test, feature = "alloc"))]
pub mod memory_map;
#[cfg(any(test, feature = "alloc"))]
pub mod runtime_services;
#[cfg(any(test, feature = "alloc"))]
pub mod tpl_mutex;
