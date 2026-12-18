//! DXE Core SBOM Publication
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::boxed::Box;
use core::ffi::c_void;

use patina::{
    error::EfiError, standard::efi, uefi::acpi_table::sbom::SbomEntryView,
    vendor_protocols::sbom::PROTOCOL_GUID as SBOM_PROTOCOL_GUID,
};

use crate::{
    pecoff::{self, ImageLayout, UefiPeInfo},
    protocols::core_install_protocol_interface,
};

pub(super) fn publish_sbom_protocol(
    handle: efi::Handle,
    pe_info: &UefiPeInfo,
    image: &[u8],
    layout: ImageLayout,
) -> Result<(), EfiError> {
    let file_name = pe_info.filename_or("Unknown");
    let section = match pecoff::get_section(".sbom", pe_info, image, layout) {
        Ok(Some(section)) => section,
        Ok(None) => return Ok(()),
        Err(error) => {
            log::warn!("Ignoring unreadable .sbom section in {file_name}: {error:?}");
            return Ok(());
        }
    };
    let (entry, remaining) = match SbomEntryView::parse_prefix(section) {
        Ok(entry) => entry,
        Err(error) => {
            log::warn!("Ignoring invalid .sbom entry in {file_name}: {error}");
            return Ok(());
        }
    };
    if remaining.iter().any(|byte| *byte != 0) {
        log::warn!("Ignoring .sbom entry with nonzero trailing data in {file_name}");
        return Ok(());
    }

    let section: Box<[u8]> = entry.as_bytes().into();
    let interface = section.as_ptr().cast_mut().cast::<c_void>();
    core_install_protocol_interface(Some(handle), SBOM_PROTOCOL_GUID.into_inner(), interface)?;

    // Published SBOM data outlives the image so ReadyToBoot can include unloaded images.
    Box::leak(section);
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;

    use super::*;
    use alloc::{boxed::Box, vec, vec::Vec};
    use core::{ffi::c_void, ptr::NonNull};
    use std::{fs::File, io::Read};

    use patina::{BinaryGuid, UefiSpecVersion};

    use crate::{
        protocols::{PROTOCOL_DB, core_install_protocol_interface, core_uninstall_protocol_interface},
        systemtables::init_system_table,
        test_support,
    };

    #[cfg(target_arch = "aarch64")]
    const RUST_IMAGE: &str = crate::test_collateral!("aarch64/HelloWorldRustDxe.efi");
    #[cfg(not(target_arch = "aarch64"))]
    const RUST_IMAGE: &str = crate::test_collateral!("RustImageTestDxe.efi");

    struct TestImageHandle {
        handle: efi::Handle,
        loaded_image: Box<efi::protocols::loaded_image::Protocol>,
    }

    impl TestImageHandle {
        fn install() -> Self {
            let mut loaded_image = Box::new(empty_image_info());
            let interface = core::ptr::from_mut(loaded_image.as_mut()).cast::<c_void>();
            let handle = core_install_protocol_interface(None, efi::protocols::loaded_image::PROTOCOL_GUID, interface)
                .expect("loaded image protocol should install");

            Self { handle, loaded_image }
        }

        fn uninstall_loaded_image(&self) -> Result<(), EfiError> {
            let interface = core::ptr::from_ref(self.loaded_image.as_ref()).cast_mut().cast::<c_void>();
            core_uninstall_protocol_interface(self.handle, efi::protocols::loaded_image::PROTOCOL_GUID, interface)
        }
    }

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        // SAFETY: Test code only - initializing test infrastructure within the global test lock.
        test_support::with_clean_global_lock(|| unsafe {
            test_support::init_test_gcd(None);
            test_support::init_test_protocol_db();
            init_system_table(UefiSpecVersion::V2_11);

            f();
        })
        .unwrap();
    }

    fn read_test_image() -> Vec<u8> {
        let mut test_file = File::open(RUST_IMAGE).expect("failed to read test image");
        let mut image = Vec::new();
        test_file.read_to_end(&mut image).expect("failed to read test image");
        image
    }

    fn set_test_sbom_section(pe_info: &mut UefiPeInfo, length: usize) {
        pe_info.sections = vec![goblin::pe::section_table::SectionTable {
            name: *b".sbom\0\0\0",
            virtual_size: length as u32,
            size_of_raw_data: length as u32,
            pointer_to_raw_data: 0,
            ..Default::default()
        }];
    }

    fn test_sbom_entry_bytes() -> Vec<u8> {
        vec![4, 10, 0, 3, 0, 0, 0, 0, 0, 2, b'a', b'b', b'c']
    }

    fn empty_image_info() -> efi::protocols::loaded_image::Protocol {
        efi::protocols::loaded_image::Protocol {
            revision: efi::protocols::loaded_image::REVISION,
            parent_handle: core::ptr::null_mut(),
            system_table: core::ptr::null_mut(),
            device_handle: core::ptr::null_mut(),
            file_path: core::ptr::null_mut(),
            reserved: core::ptr::null_mut(),
            load_options_size: 0,
            load_options: core::ptr::null_mut(),
            image_base: core::ptr::null_mut(),
            image_size: 0,
            image_code_type: efi::BOOT_SERVICES_CODE,
            image_data_type: efi::BOOT_SERVICES_DATA,
            unload: None,
        }
    }

    unsafe fn reclaim_leaked_sbom(interface: *mut c_void, len: usize) {
        // SAFETY: The caller guarantees `interface` came from a leaked `Box<[u8]>` of `len` bytes.
        unsafe {
            drop(Box::from_raw(core::ptr::slice_from_raw_parts_mut(interface.cast::<u8>(), len)));
        }
    }

    #[test]
    fn test_publish_sbom_protocol_install_failure_keeps_existing_interface() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let source = test_sbom_entry_bytes();
            set_test_sbom_section(&mut pe_info, source.len());
            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            let existing = source.as_ptr().cast_mut().cast::<c_void>();
            core_install_protocol_interface(Some(handle), SBOM_PROTOCOL_GUID.into_inner(), existing).unwrap();

            assert_eq!(
                publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File),
                Err(EfiError::InvalidParameter)
            );
            assert_eq!(
                PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap(),
                existing
            );

            core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), existing).unwrap();
            image_handle.uninstall_loaded_image().unwrap();
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_publish_sbom_protocol_survives_loaded_image_uninstall() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let expected = test_sbom_entry_bytes();
            let mut source = expected.clone();
            source.resize(16, 0);
            set_test_sbom_section(&mut pe_info, source.len());

            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
            let interface = PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap();

            // SAFETY: The installed SBOM protocol points to a validated, immutable entry allocation.
            let entry = unsafe { SbomEntryView::from_raw(NonNull::new(interface.cast()).unwrap()) }.unwrap();
            assert_eq!(entry.payload(), b"abc");
            assert_eq!(entry.as_bytes(), &expected);

            image_handle.uninstall_loaded_image().unwrap();
            assert!(PROTOCOL_DB.get_interface_for_handle(handle, efi::protocols::loaded_image::PROTOCOL_GUID).is_err());
            assert_eq!(
                PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap(),
                interface
            );

            core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), interface).unwrap();
            // SAFETY: The protocol was uninstalled, so the leaked allocation can be reclaimed for this test.
            unsafe { reclaim_leaked_sbom(interface, expected.len()) };
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_publish_sbom_protocol_legacy_revisions_are_preserved() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            for entry in [
                vec![1, 7, 0, 1, 0, 0, 0, b'x'],
                vec![2, 8, 0, 1, 0, 0, 0, 1, b'x'],
                vec![3, 10, 0, 1, 0, 0, 0, 1, 2, 0, b'x'],
            ] {
                let mut source = entry.clone();
                source.extend_from_slice(&[0; 4]);
                set_test_sbom_section(&mut pe_info, source.len());
                let image_handle = TestImageHandle::install();
                let handle = image_handle.handle;
                publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
                let interface = PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap();
                assert_eq!(
                    // SAFETY: The installed SBOM protocol points to a validated, immutable entry allocation.
                    unsafe { SbomEntryView::from_raw(NonNull::new(interface.cast()).unwrap()) }.unwrap().as_bytes(),
                    &entry
                );

                image_handle.uninstall_loaded_image().unwrap();
                core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), interface).unwrap();
                // SAFETY: The protocol was uninstalled, so the leaked allocation can be reclaimed for this test.
                unsafe { reclaim_leaked_sbom(interface, entry.len()) };
                assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
            }
        });
    }

    #[test]
    fn test_publish_sbom_protocol_revision_five_is_published() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let mut source = vec![5, 26, 0, 3, 0, 0, 0, 0, 0, 2];
            source.extend_from_slice(&[0xAA; 16]);
            source.extend_from_slice(b"abc");
            set_test_sbom_section(&mut pe_info, source.len());
            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
            let interface = PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap();
            // SAFETY: The installed SBOM protocol points to a validated, immutable entry allocation.
            let entry = unsafe { SbomEntryView::from_raw(NonNull::new(interface.cast()).unwrap()) }.unwrap();
            assert_eq!(entry.as_bytes(), source);
            assert_eq!(entry.payload(), b"abc");
            assert_eq!(entry.source_guid(), Some(BinaryGuid::from_bytes(&[0xAA; 16])));

            image_handle.uninstall_loaded_image().unwrap();
            core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), interface).unwrap();
            // SAFETY: The protocol was uninstalled, so the leaked allocation can be reclaimed for this test.
            unsafe { reclaim_leaked_sbom(interface, source.len()) };
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_publish_sbom_protocol_absent_or_invalid_is_not_published() {
        with_locked_state(|| {
            let image = read_test_image();
            let base_pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let mut invalid_revision = test_sbom_entry_bytes();
            invalid_revision[0] = 0;
            let mut invalid_length = test_sbom_entry_bytes();
            invalid_length[1] = 9;
            let mut nonzero_padding = test_sbom_entry_bytes();
            nonzero_padding.push(1);
            let mut truncated = test_sbom_entry_bytes();
            truncated.pop();
            let mut oversized = test_sbom_entry_bytes();
            oversized[3..7].copy_from_slice(&u32::MAX.to_le_bytes());

            for source in [vec![], vec![0; 9], invalid_revision, invalid_length, nonzero_padding, truncated, oversized]
            {
                let mut pe_info = base_pe_info.clone();
                set_test_sbom_section(&mut pe_info, source.len());
                let image_handle = TestImageHandle::install();
                let handle = image_handle.handle;
                publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
                assert!(PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).is_err());
                image_handle.uninstall_loaded_image().unwrap();
                assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
            }

            let mut pe_info = base_pe_info;
            pe_info.sections.clear();
            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            publish_sbom_protocol(handle, &pe_info, &[], ImageLayout::File).unwrap();
            assert!(PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).is_err());
            image_handle.uninstall_loaded_image().unwrap();
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_publish_sbom_protocol_empty_payload_is_published() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let source = vec![4, 10, 0, 0, 0, 0, 0, 0, 0, 2];
            set_test_sbom_section(&mut pe_info, source.len());
            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
            let interface = PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap();
            assert!(
                // SAFETY: The installed SBOM protocol points to a validated, immutable entry allocation.
                unsafe { SbomEntryView::from_raw(NonNull::new(interface.cast()).unwrap()) }
                    .unwrap()
                    .payload()
                    .is_empty()
            );

            image_handle.uninstall_loaded_image().unwrap();
            core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), interface).unwrap();
            // SAFETY: The protocol was uninstalled, so the leaked allocation can be reclaimed for this test.
            unsafe { reclaim_leaked_sbom(interface, source.len()) };
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_publish_sbom_protocol_uninstall_after_external_removal() {
        with_locked_state(|| {
            let image = read_test_image();
            let mut pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
            let source = test_sbom_entry_bytes();
            set_test_sbom_section(&mut pe_info, source.len());
            let image_handle = TestImageHandle::install();
            let handle = image_handle.handle;
            publish_sbom_protocol(handle, &pe_info, &source, ImageLayout::File).unwrap();
            let interface = PROTOCOL_DB.get_interface_for_handle(handle, SBOM_PROTOCOL_GUID.into_inner()).unwrap();
            core_uninstall_protocol_interface(handle, SBOM_PROTOCOL_GUID.into_inner(), interface).unwrap();
            image_handle.uninstall_loaded_image().unwrap();
            // SAFETY: The protocol was uninstalled, so the leaked allocation can be reclaimed for this test.
            unsafe { reclaim_leaked_sbom(interface, source.len()) };
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }
}
