//! DXE Core implementation of [`DriverServicesBackend`].
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::vec::Vec;

use patina::component::service::uefi_services::{
    driver_model::driver::{DriverError, DriverServicesBackend},
    handle::Handle,
};
use patina::standard::efi;
use patina::uefi::device_path::DevicePath;

use crate::driver_services::{core_connect_controller, core_disconnect_controller};

/// Core implementation of [`DriverServicesBackend`], delegating to the core driver model by calling the internal
/// `core_*` Rust APIs.
pub(crate) struct CoreDriverServices;

impl DriverServicesBackend for CoreDriverServices {
    fn connect_controller_with(
        &self,
        controller: Handle,
        driver_images: &[Handle],
        remaining_device_path: Option<&[u8]>,
        recursive: bool,
    ) -> Result<(), DriverError> {
        let device_path = match remaining_device_path {
            Some(bytes) => {
                let path = DevicePath::try_from_bytes(bytes).map_err(|error| {
                    log::error!("Invalid remaining device path: {error}");
                    DriverError::InvalidParameter
                })?;
                Some(path)
            }
            None => None,
        };
        let driver_handles: Vec<efi::Handle> = driver_images.iter().map(Handle::as_raw).collect();
        // SAFETY: protocol producers retain their installed interfaces during connection, and the remaining path
        // borrows the caller's bytes for this call. Handles are validated inside the core routine.
        unsafe { core_connect_controller(controller.as_raw(), driver_handles, device_path, recursive) }
            .map_err(DriverError::from)
    }

    fn disconnect_controller(
        &self,
        controller: Handle,
        driver: Option<Handle>,
        child: Option<Handle>,
    ) -> Result<(), DriverError> {
        // SAFETY: All handles are validated inside `core_disconnect_controller`.
        unsafe {
            core_disconnect_controller(controller.as_raw(), driver.map(|h| h.as_raw()), child.map(|h| h.as_raw()))
        }
        .map_err(DriverError::from)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::{protocols::PROTOCOL_DB, test_support};
    use patina::standard::efi;

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_global_lock(|| {
            test_support::init_test_logger();
            // SAFETY: Called within the global test lock.
            unsafe {
                test_support::init_test_protocol_db();
            }
            f();
        })
        .unwrap();
    }

    #[test]
    fn test_connect_controller_no_driver_binding_returns_not_found() {
        with_locked_state(|| {
            let controller_path = [0x7fu8, 0xff, 4, 0];
            let (raw_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    controller_path.as_ptr().cast_mut().cast(),
                )
                .unwrap();
            let handle = Handle::from_raw(raw_handle).unwrap();

            let result = CoreDriverServices.connect_controller_with(handle, &[], None, false);

            assert_eq!(result, Err(DriverError::NotFound));
        });
    }

    #[test]
    fn test_disconnect_controller_with_no_managing_driver_is_a_no_op() {
        with_locked_state(|| {
            let (raw_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2222usize as *mut core::ffi::c_void,
                )
                .unwrap();
            let handle = Handle::from_raw(raw_handle).unwrap();

            // core_disconnect_controller treats "no drivers currently managing the controller" as
            // success, so this shows that the driver/child Option<Handle> -> Option<raw> translation
            // compiles and reaches that path rather than an error.
            let result = CoreDriverServices.disconnect_controller(handle, None, None);

            assert_eq!(result, Ok(()));
        });
    }

    #[test]
    fn test_connect_controller_invalid_handle_returns_invalid_parameter() {
        with_locked_state(|| {
            let handle = Handle::from_raw(0x9999 as efi::Handle).unwrap();

            let result = CoreDriverServices.connect_controller_with(handle, &[], None, false);

            assert_eq!(result, Err(DriverError::InvalidParameter));
        });
    }

    #[test]
    fn test_disconnect_controller_invalid_handle_returns_invalid_parameter() {
        with_locked_state(|| {
            let handle = Handle::from_raw(0x9999 as efi::Handle).unwrap();

            let result = CoreDriverServices.disconnect_controller(handle, None, None);

            assert_eq!(result, Err(DriverError::InvalidParameter));
        });
    }

    #[test]
    fn test_connect_controller_with_validates_remaining_path() {
        with_locked_state(|| {
            let end = [0x7f, 0xff, 4, 0];
            let (raw_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    end.as_ptr().cast_mut().cast(),
                )
                .unwrap();
            let handle = Handle::from_raw(raw_handle).unwrap();
            assert_eq!(CoreDriverServices.connect_controller_with(handle, &[], Some(&end), false), Ok(()));
            let child = patina::devpath!("PciRoot(0)/Pci(0x11,0)");
            assert_eq!(
                CoreDriverServices.connect_controller_with(handle, &[], Some(&child), false),
                Err(DriverError::NotFound)
            );
            for bytes in [
                &[][..],
                &[0x01, 0x01, 8, 0, 0x7f, 0xff],
                &[0x01, 0x01, 2, 0, 0x7f, 0xff, 4, 0],
                &[0x7f, 0x01, 4, 0],
                &[0x7f, 0xff, 6, 0, 0, 0],
                &[0x7f, 0xff, 4, 0, 0],
            ] {
                assert_eq!(
                    CoreDriverServices.connect_controller_with(handle, &[], Some(bytes), false),
                    Err(DriverError::InvalidParameter)
                );
            }
        });
    }

    #[test]
    fn test_connect_controller_with_rejects_malformed_device_path() {
        with_locked_state(|| {
            let (raw_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x3333usize as *mut core::ffi::c_void,
                )
                .unwrap();
            let handle = Handle::from_raw(raw_handle).unwrap();

            let result = CoreDriverServices.connect_controller_with(handle, &[], Some(&[0x7f, 0xff]), false);

            assert_eq!(result, Err(DriverError::InvalidParameter));
        });
    }
}
