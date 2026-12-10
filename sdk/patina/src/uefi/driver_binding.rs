//! This module provides way of implementing driver binding and installing and uninstalling the driver binding protocol.
//!
//! # Example
//!
//! ```rust, no_run
//! use core::ptr::NonNull;
//!
//! use patina::standard::efi;
//! use patina::uefi::device_path::DevicePath;
//!
//! use patina::uefi::boot_services::{BootServices, StandardBootServices};
//! use patina::uefi::driver_binding::{DriverBinding, UefiDriverBinding};
//!
//! struct MockDriverBinding {/* ... */}
//!
//! impl DriverBinding for MockDriverBinding {
//!     fn driver_binding_supported<T: BootServices + 'static>(
//!         &self,
//!         boot_services: &'static T,
//!         controller: efi::Handle,
//!         remaining_device_path: Option<&DevicePath>,
//!     ) -> Result<bool, efi::Status> {
//!         // ...
//!         Ok(true)
//!     }
//!
//!     fn driver_binding_start<T: BootServices + 'static>(
//!         &mut self,
//!         boot_services: &'static T,
//!         controller: efi::Handle,
//!         remaining_device_path: Option<&DevicePath>,
//!     ) -> Result<(), efi::Status> {
//!         // ...
//!         Ok(())
//!     }
//!
//!     fn driver_binding_stop<T: BootServices + 'static>(
//!         &mut self,
//!         boot_services: &'static T,
//!         controller: efi::Handle,
//!         number_of_children: usize,
//!         child_handle_buffer: Option<NonNull<efi::Handle>>,
//!     ) -> Result<(), efi::Status> {
//!         // ...
//!         Ok(())
//!     }
//! }
//!
//! let handle = 0 as usize as efi::Handle;
//! static BOOT_SERVICES: StandardBootServices = StandardBootServices::new_uninit();
//!
//! let driver = MockDriverBinding {};
//! let mut uefi_driver_binding = UefiDriverBinding::new(driver, handle, &BOOT_SERVICES);
//! uefi_driver_binding.install().unwrap();
//!
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use alloc::boxed::Box;
use core::{
    mem::{self, ManuallyDrop},
    ptr::NonNull,
};

use crate::standard::efi::{
    self,
    protocols::{device_path::Protocol as EfiDevicePathProtocol, driver_binding::Protocol as EfiDriverBindingProtocol},
};

use crate::base::c_ptr::{CPtr, PtrMetadata};
use crate::uefi::boot_services::BootServices;
use crate::uefi::device_path::DevicePath;

/// Driver binding protocol interface to enable mocking in tests.
pub trait DriverBinding {
    /// Tests to see if this driver supports a given controller.
    /// If a child device is provided, it further tests to see if this driver supports creating a handle for the specified child device.
    fn driver_binding_supported<T: BootServices + 'static>(
        &self,
        boot_services: &'static T,
        controller: efi::Handle,
        remaining_device_path: Option<&DevicePath>,
    ) -> Result<bool, efi::Status>;

    /// Starts a device controller or a bus controller.
    fn driver_binding_start<T: BootServices + 'static>(
        &mut self,
        boot_services: &'static T,
        controller: efi::Handle,
        remaining_device_path: Option<&DevicePath>,
    ) -> Result<(), efi::Status>;

    /// Stops a device controller or a bus controller.
    fn driver_binding_stop<T: BootServices + 'static>(
        &mut self,
        boot_services: &'static T,
        controller: efi::Handle,
        number_of_children: usize,
        child_handle_buffer: Option<NonNull<efi::Handle>>,
    ) -> Result<(), efi::Status>;
}

// Mockall cannot combine a generic BootServices argument with a lifetime nested in Option.
// Present the borrowed wire bytes to mock expectations; a valid DevicePath is never empty.
#[cfg(any(test, feature = "mockall"))]
mod mock {
    use super::{BootServices, NonNull, efi};

    #[mockall::automock]
    pub trait DriverBinding {
        fn driver_binding_supported<T: BootServices + 'static>(
            &self,
            boot_services: &'static T,
            controller: efi::Handle,
            remaining_device_path: &[u8],
        ) -> Result<bool, efi::Status>;
        fn driver_binding_start<T: BootServices + 'static>(
            &mut self,
            boot_services: &'static T,
            controller: efi::Handle,
            remaining_device_path: &[u8],
        ) -> Result<(), efi::Status>;
        fn driver_binding_stop<T: BootServices + 'static>(
            &mut self,
            boot_services: &'static T,
            controller: efi::Handle,
            number_of_children: usize,
            child_handle_buffer: Option<NonNull<efi::Handle>>,
        ) -> Result<(), efi::Status>;
    }
}

/// Mock driver binding. Path expectations receive the borrowed bytes, or an empty slice for `None`.
#[cfg(any(test, feature = "mockall"))]
pub use mock::MockDriverBinding;

#[cfg(any(test, feature = "mockall"))]
impl DriverBinding for MockDriverBinding {
    fn driver_binding_supported<T: BootServices + 'static>(
        &self,
        boot_services: &'static T,
        controller: efi::Handle,
        remaining_device_path: Option<&DevicePath>,
    ) -> Result<bool, efi::Status> {
        mock::DriverBinding::driver_binding_supported(
            self,
            boot_services,
            controller,
            remaining_device_path.map_or(&[], DevicePath::as_bytes),
        )
    }

    fn driver_binding_start<T: BootServices + 'static>(
        &mut self,
        boot_services: &'static T,
        controller: efi::Handle,
        remaining_device_path: Option<&DevicePath>,
    ) -> Result<(), efi::Status> {
        mock::DriverBinding::driver_binding_start(
            self,
            boot_services,
            controller,
            remaining_device_path.map_or(&[], DevicePath::as_bytes),
        )
    }

    fn driver_binding_stop<T: BootServices + 'static>(
        &mut self,
        boot_services: &'static T,
        controller: efi::Handle,
        number_of_children: usize,
        child_handle_buffer: Option<NonNull<efi::Handle>>,
    ) -> Result<(), efi::Status> {
        mock::DriverBinding::driver_binding_stop(
            self,
            boot_services,
            controller,
            number_of_children,
            child_handle_buffer,
        )
    }
}

/// Internal struct of [`UefiDriverBinding`]. this is used as protocol interface for the driver binding protocol.
#[repr(C)]
pub struct _UefiDriverBinding<T, U>
where
    T: DriverBinding + 'static,
    U: BootServices + 'static,
{
    // This field need to be first and the struct repr C to keep the backward compatibility with efi driver binding when installing the protocol.
    // Here we need to do this hack because we do not have control over the efi driver binding protocol because it is defined in the spec.
    driver_binding_protocol: EfiDriverBindingProtocol,
    driver_binding: T,
    boot_services: &'static U,
}

impl<T, U> _UefiDriverBinding<T, U>
where
    T: DriverBinding + 'static,
    U: BootServices + 'static,
{
    const fn new(
        image_handle: efi::Handle,
        driver_binding_handle: efi::Handle,
        driver_binding: T,
        boot_services: &'static U,
    ) -> Self {
        Self {
            driver_binding_protocol: EfiDriverBindingProtocol {
                supported: Self::efi_driver_binding_supported,
                start: Self::efi_driver_binding_start,
                stop: Self::efi_driver_binding_stop,
                version: 1,
                image_handle,
                driver_binding_handle,
            },
            driver_binding,
            boot_services,
        }
    }

    extern "efiapi" fn efi_driver_binding_supported(
        this: *mut EfiDriverBindingProtocol,
        controller_handle: efi::Handle,
        remaining_device_path: *mut EfiDevicePathProtocol,
    ) -> efi::Status {
        // SAFETY: Self is passed as the interface when installed and this pointer does not change.
        let this = unsafe {
            let Some(this) = this.cast::<_UefiDriverBinding<T, U>>().as_mut() else {
                return efi::Status::INVALID_PARAMETER;
            };
            this
        };

        // SAFETY: the EFI caller supplies null or a valid device path that stays unchanged during this call.
        let Ok(remaining_device_path) = (unsafe { DevicePath::try_from_efi_ptr(remaining_device_path) }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        match this.driver_binding.driver_binding_supported(this.boot_services, controller_handle, remaining_device_path)
        {
            Ok(true) => efi::Status::SUCCESS,
            Ok(false) => efi::Status::UNSUPPORTED,
            Err(status) => status,
        }
    }

    extern "efiapi" fn efi_driver_binding_start(
        this: *mut EfiDriverBindingProtocol,
        controller_handle: efi::Handle,
        remaining_device_path: *mut EfiDevicePathProtocol,
    ) -> efi::Status {
        // SAFETY: Self is passed as the interface when installed and this pointer does not change.
        let this = unsafe {
            let Some(this) = this.cast::<_UefiDriverBinding<T, U>>().as_mut() else {
                return efi::Status::INVALID_PARAMETER;
            };
            this
        };
        // SAFETY: the EFI caller supplies null or a valid device path that stays unchanged during this call.
        let Ok(remaining_device_path) = (unsafe { DevicePath::try_from_efi_ptr(remaining_device_path) }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        match this.driver_binding.driver_binding_start(this.boot_services, controller_handle, remaining_device_path) {
            Ok(()) => efi::Status::SUCCESS,
            Err(status) => status,
        }
    }

    extern "efiapi" fn efi_driver_binding_stop(
        this: *mut EfiDriverBindingProtocol,
        controller_handle: efi::Handle,
        number_of_children: usize,
        child_handle_buffer: *mut efi::Handle,
    ) -> efi::Status {
        // SAFETY: Self is passed as the interface when installed and this pointer does not change.
        let this = unsafe {
            let Some(this) = this.cast::<_UefiDriverBinding<T, U>>().as_mut() else {
                return efi::Status::INVALID_PARAMETER;
            };
            this
        };
        match this.driver_binding.driver_binding_stop(
            this.boot_services,
            controller_handle,
            number_of_children,
            NonNull::new(child_handle_buffer),
        ) {
            Ok(()) => efi::Status::SUCCESS,
            Err(status) => status,
        }
    }
}

/// This struct is used to install and uninstall driver binding.
/// If the `UefiDriverBinding` go out of scope and it wasn't install, the driver implementing [`DriverBinding`] will be drop.
/// If installed, the box is converted to a raw pointer until the driver binding is uninstalled.
pub enum UefiDriverBinding<T, U>
where
    T: DriverBinding + 'static,
    U: BootServices + 'static,
{
    /// An owned, uninstalled driver binding.
    Uninstalled(Box<_UefiDriverBinding<T, U>>),
    /// A global, installed driver binding as a raw pointer.
    Installed(PtrMetadata<'static, Box<_UefiDriverBinding<T, U>>>),
}

impl<T: DriverBinding + 'static, U: BootServices + 'static> UefiDriverBinding<T, U> {
    /// Create a new driver binding with image handle and driver binding handle set the the same value.
    pub fn new(driver_binding: T, handle: efi::Handle, boot_services: &'static U) -> Self {
        Self::new_with_driver_handle(driver_binding, handle, handle, boot_services)
    }

    /// Create a new driver binding with the option of choosing the value of image handle and driver binding handle.
    pub fn new_with_driver_handle(
        driver_binding: T,
        image_handle: efi::Handle,
        driver_binding_handle: efi::Handle,
        boot_services: &'static U,
    ) -> Self {
        Self::Uninstalled(Box::new(_UefiDriverBinding::new(
            image_handle,
            driver_binding_handle,
            driver_binding,
            boot_services,
        )))
    }

    /// Install the driver binding.
    pub fn install(&mut self) -> Result<(), efi::Status> {
        let Self::Uninstalled(uefi_driver_binding) = self else {
            // Already installed.
            return Ok(());
        };

        // SAFETY: This is safe because _UefiDriverBinding interface is compliant to the expected interface of driver binding guid.
        unsafe {
            uefi_driver_binding.boot_services.install_protocol_interface_unchecked(
                Some(uefi_driver_binding.driver_binding_protocol.driver_binding_handle),
                &efi::protocols::driver_binding::PROTOCOL_GUID,
                // Install the driver binding protocol interface as a _UefiDriverBinding.
                <Box<_> as CPtr>::as_ptr(uefi_driver_binding) as *mut _,
            )
        }?;

        let metadata = Box::metadata(uefi_driver_binding);
        match mem::replace(self, Self::Installed(metadata)) {
            UefiDriverBinding::Uninstalled(uefi_driver_binding) => _ = Box::into_raw(uefi_driver_binding),
            UefiDriverBinding::Installed(_) => (),
        }
        Ok(())
    }

    /// Uninstall the driver binding.
    pub fn uninstall(&mut self) -> Result<(), efi::Status> {
        let Self::Installed(ptr_metadata) = self else {
            // Already uninstalled.
            return Ok(());
        };

        // SAFETY: The pointer behind this metadata was created by Box::into_raw in install and is still valid.
        let uefi_driver_binding = unsafe { PtrMetadata::clone(ptr_metadata).try_into_original_ptr() }
            .ok_or(efi::Status::INVALID_PARAMETER)
            .map(ManuallyDrop::new)?;

        // SAFETY: This is safe because _UefiDriverBinding interface is compliant to the expected interface of driver binding guid.
        unsafe {
            uefi_driver_binding.boot_services.uninstall_protocol_interface_unchecked(
                uefi_driver_binding.driver_binding_protocol.driver_binding_handle,
                &efi::protocols::driver_binding::PROTOCOL_GUID,
                uefi_driver_binding.as_ptr() as *mut _,
            )?;
        }

        *self = Self::Uninstalled(ManuallyDrop::into_inner(uefi_driver_binding));
        Ok(())
    }

    /// Returned weather or not the driver binding is installed.
    pub fn is_installed(&self) -> bool {
        match self {
            UefiDriverBinding::Uninstalled(_) => false,
            UefiDriverBinding::Installed(_) => true,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    #![allow(static_mut_refs)]

    use core::{
        mem::MaybeUninit,
        ptr,
        sync::atomic::{AtomicBool, Ordering},
    };

    use crate::uefi::boot_services::MockBootServices;

    use super::*;

    #[test]
    fn test_driver_binding_remaining_device_path() {
        use crate::uefi::boot_services::StandardBootServices;
        static SERVICES: StandardBootServices = StandardBootServices::new_uninit();
        static PATH: [u8; 4] = [0x7f, 0xff, 4, 0];

        for expected in [None, Some(PATH.as_ptr())] {
            let mut driver = MockDriverBinding::new();
            driver
                .expect_driver_binding_supported::<StandardBootServices>()
                .once()
                .returning_st(move |_, _, path| Ok((!path.is_empty()).then_some(path.as_ptr()) == expected));
            driver.expect_driver_binding_start::<StandardBootServices>().once().returning_st(move |_, _, path| {
                if (!path.is_empty()).then_some(path.as_ptr()) == expected {
                    Ok(())
                } else {
                    Err(efi::Status::DEVICE_ERROR)
                }
            });
            let mut binding = _UefiDriverBinding::new(ptr::null_mut(), ptr::null_mut(), driver, &SERVICES);
            let this = &raw mut binding.driver_binding_protocol;
            let path_ptr = expected.map_or(ptr::null_mut(), |p| p.cast_mut().cast());
            // SAFETY: this points to the live binding. The path is null or backed by PATH for both calls.
            unsafe {
                assert_eq!(
                    (binding.driver_binding_protocol.supported)(this, ptr::null_mut(), path_ptr),
                    efi::Status::SUCCESS
                );
                assert_eq!(
                    (binding.driver_binding_protocol.start)(this, ptr::null_mut(), path_ptr),
                    efi::Status::SUCCESS
                );
            }
        }

        let mut driver = MockDriverBinding::new();
        driver.expect_driver_binding_supported::<StandardBootServices>().never();
        driver.expect_driver_binding_start::<StandardBootServices>().never();
        let mut binding = _UefiDriverBinding::new(ptr::null_mut(), ptr::null_mut(), driver, &SERVICES);
        let this = &raw mut binding.driver_binding_protocol;
        let mut malformed = [0x7fu8, 0xff, 3, 0];
        let path_ptr = malformed.as_mut_ptr().cast();
        // SAFETY: this is live, and the malformed end node is rejected within its readable header.
        unsafe {
            assert_eq!(
                (binding.driver_binding_protocol.supported)(this, ptr::null_mut(), path_ptr),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                (binding.driver_binding_protocol.start)(this, ptr::null_mut(), path_ptr),
                efi::Status::INVALID_PARAMETER
            );
        }
    }

    #[test]
    fn test_install_driver_binding() {
        const TEST_HANDLE: efi::Handle = 12345_usize as efi::Handle;

        static mut BOOT_SERVICES_INIT: MaybeUninit<MockBootServices> = MaybeUninit::uninit();
        // SAFETY: Test code - initializing static MaybeUninit with a mock boot services instance.
        unsafe {
            let mut mock_boot_services = MockBootServices::new();
            mock_boot_services
                .expect_install_protocol_interface_unchecked()
                .once()
                .withf_st(|handle, protocol, interface| {
                    assert_eq!(&Some(TEST_HANDLE), handle);
                    assert_eq!(&efi::protocols::driver_binding::PROTOCOL_GUID, protocol);

                    let interface = (*interface as *const _UefiDriverBinding<MockDriverBinding, MockBootServices>)
                        .as_ref()
                        .unwrap();

                    assert_eq!(TEST_HANDLE, interface.driver_binding_protocol.image_handle);
                    assert_eq!(TEST_HANDLE, interface.driver_binding_protocol.driver_binding_handle);
                    assert_eq!(
                        std::ptr::from_ref::<MockBootServices>(BOOT_SERVICES),
                        std::ptr::from_ref::<MockBootServices>(interface.boot_services)
                    );

                    true
                })
                .return_const_st(Ok(TEST_HANDLE));

            ptr::write(BOOT_SERVICES_INIT.as_mut_ptr(), mock_boot_services);
        }
        // SAFETY: Test code - BOOT_SERVICES_INIT was initialized in the unsafe block above.
        static BOOT_SERVICES: &MockBootServices = unsafe { BOOT_SERVICES_INIT.assume_init_ref() };

        let driver = MockDriverBinding::new();
        let mut uefi_driver_binding = UefiDriverBinding::new(driver, TEST_HANDLE, BOOT_SERVICES);
        assert!(!uefi_driver_binding.is_installed());
        uefi_driver_binding.install().unwrap();
        assert!(uefi_driver_binding.is_installed());
    }

    #[test]
    fn test_install_driver_binding_with_driver_handle() {
        const TEST_HANDLE: efi::Handle = 12345_usize as efi::Handle;
        const TEST_DRIVER_HANDLE: efi::Handle = 54321_usize as efi::Handle;

        static mut BOOT_SERVICES_INIT: MaybeUninit<MockBootServices> = MaybeUninit::uninit();
        // SAFETY: Test code - initializing static MaybeUninit with a mock boot services instance.
        unsafe {
            let mut mock_boot_services = MockBootServices::new();
            mock_boot_services
                .expect_install_protocol_interface_unchecked()
                .once()
                .withf_st(|handle, protocol, interface| {
                    assert_eq!(&Some(TEST_DRIVER_HANDLE), handle);
                    assert_eq!(&efi::protocols::driver_binding::PROTOCOL_GUID, protocol);

                    let interface = (*interface as *const _UefiDriverBinding<MockDriverBinding, MockBootServices>)
                        .as_ref()
                        .unwrap();

                    assert_eq!(TEST_HANDLE, interface.driver_binding_protocol.image_handle);
                    assert_eq!(TEST_DRIVER_HANDLE, interface.driver_binding_protocol.driver_binding_handle);
                    assert_eq!(
                        std::ptr::from_ref::<MockBootServices>(BOOT_SERVICES),
                        std::ptr::from_ref::<MockBootServices>(interface.boot_services)
                    );

                    true
                })
                .return_const_st(Ok(TEST_DRIVER_HANDLE));

            ptr::write(BOOT_SERVICES_INIT.as_mut_ptr(), mock_boot_services);
        }
        // SAFETY: Test code - BOOT_SERVICES_INIT was initialized in the unsafe block above.
        static BOOT_SERVICES: &MockBootServices = unsafe { BOOT_SERVICES_INIT.assume_init_ref() };

        let driver = MockDriverBinding::new();
        let mut uefi_driver_binding: UefiDriverBinding<MockDriverBinding, MockBootServices> =
            UefiDriverBinding::new_with_driver_handle(driver, TEST_HANDLE, TEST_DRIVER_HANDLE, BOOT_SERVICES);
        assert!(!uefi_driver_binding.is_installed());
        uefi_driver_binding.install().unwrap();
        assert!(uefi_driver_binding.is_installed());
    }

    #[test]
    fn test_uninstall_driver_binding() {
        const TEST_HANDLE: efi::Handle = 12345_usize as efi::Handle;
        const TEST_DRIVER_HANDLE: efi::Handle = 54321_usize as efi::Handle;

        static mut BOOT_SERVICES_INIT: MaybeUninit<MockBootServices> = MaybeUninit::uninit();
        // SAFETY: Test code - initializing static MaybeUninit with a mock boot services instance.
        unsafe {
            let mut mock_boot_services = MockBootServices::new();
            mock_boot_services.expect_install_protocol_interface_unchecked().once().return_const_st(Ok(TEST_HANDLE));
            mock_boot_services
                .expect_uninstall_protocol_interface_unchecked()
                .once()
                .withf(|handle, protocol, interface| {
                    assert_eq!(&TEST_DRIVER_HANDLE, handle);
                    assert_eq!(&efi::protocols::driver_binding::PROTOCOL_GUID, protocol);

                    let interface = (*interface as *const _UefiDriverBinding<MockDriverBinding, MockBootServices>)
                        .as_ref()
                        .unwrap();

                    assert_eq!(TEST_HANDLE, interface.driver_binding_protocol.image_handle);
                    assert_eq!(TEST_DRIVER_HANDLE, interface.driver_binding_protocol.driver_binding_handle);
                    assert_eq!(
                        std::ptr::from_ref::<MockBootServices>(BOOT_SERVICES),
                        std::ptr::from_ref::<MockBootServices>(interface.boot_services)
                    );

                    true
                })
                .return_const_st(Ok(()));

            ptr::write(BOOT_SERVICES_INIT.as_mut_ptr(), mock_boot_services);
        }
        // SAFETY: Test code - BOOT_SERVICES_INIT was initialized in the unsafe block above.
        static BOOT_SERVICES: &MockBootServices = unsafe { BOOT_SERVICES_INIT.assume_init_ref() };

        let driver = MockDriverBinding::new();
        let mut uefi_driver_binding: UefiDriverBinding<MockDriverBinding, MockBootServices> =
            UefiDriverBinding::new_with_driver_handle(driver, TEST_HANDLE, TEST_DRIVER_HANDLE, BOOT_SERVICES);
        uefi_driver_binding.install().unwrap();

        assert!(uefi_driver_binding.is_installed());
        uefi_driver_binding.uninstall().unwrap();
        assert!(!uefi_driver_binding.is_installed());
    }

    #[test]
    fn test_driver_binding_lifetime() {
        const TEST_HANDLE: efi::Handle = 12345_usize as efi::Handle;

        static mut BOOT_SERVICES_INIT: MaybeUninit<MockBootServices> = MaybeUninit::uninit();
        // SAFETY: Test code - initializing static MaybeUninit with a mock boot services instance.
        unsafe {
            let mut mock_boot_services = MockBootServices::new();
            mock_boot_services.expect_install_protocol_interface_unchecked().return_const_st(Ok(TEST_HANDLE));
            mock_boot_services.expect_uninstall_protocol_interface_unchecked().return_const_st(Ok(()));
            ptr::write(BOOT_SERVICES_INIT.as_mut_ptr(), mock_boot_services);
        }
        // SAFETY: Test code - BOOT_SERVICES_INIT was initialized in the unsafe block above.
        static BOOT_SERVICES: &MockBootServices = unsafe { BOOT_SERVICES_INIT.assume_init_ref() };

        struct MyDriverBinding;
        impl DriverBinding for MyDriverBinding {
            fn driver_binding_supported<T: BootServices + 'static>(
                &self,
                _boot_services: &'static T,
                _controller: efi::Handle,
                _remaining_device_path: Option<&DevicePath>,
            ) -> Result<bool, efi::Status> {
                Ok(true)
            }

            fn driver_binding_start<T: BootServices + 'static>(
                &mut self,
                _boot_services: &'static T,
                _controller: efi::Handle,
                _remaining_device_path: Option<&DevicePath>,
            ) -> Result<(), efi::Status> {
                Ok(())
            }

            fn driver_binding_stop<T: BootServices + 'static>(
                &mut self,
                _boot_services: &'static T,
                _controller: efi::Handle,
                _number_of_children: usize,
                _child_handle_buffer: Option<NonNull<efi::Handle>>,
            ) -> Result<(), efi::Status> {
                Ok(())
            }
        }

        impl Drop for MyDriverBinding {
            fn drop(&mut self) {
                MY_DRIVER_BINDING_DROPPED.store(true, Ordering::Relaxed);
            }
        }

        static MY_DRIVER_BINDING_DROPPED: AtomicBool = AtomicBool::new(false);

        {
            let mut uefi_driver_binding = UefiDriverBinding::new(MyDriverBinding, TEST_HANDLE, BOOT_SERVICES);
            uefi_driver_binding.install().unwrap();
        }

        assert!(!MY_DRIVER_BINDING_DROPPED.load(Ordering::Relaxed));

        {
            _ = UefiDriverBinding::new(MyDriverBinding, TEST_HANDLE, BOOT_SERVICES);
        }

        assert!(MY_DRIVER_BINDING_DROPPED.load(Ordering::Relaxed));
    }
}
