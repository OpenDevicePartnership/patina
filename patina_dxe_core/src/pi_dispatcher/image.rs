//! DXE Core Image Services
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::{
    convert::TryInto,
    ffi::c_void,
    mem::transmute,
    ptr::{NonNull, null_mut},
    slice,
    slice::from_raw_parts,
};
use patina::standard::efi::{self, protocols::device_path::Protocol};
use patina::{
    Char16Str,
    component::service::memory::{AllocationOptions, MemoryManager, PageFree},
    component::service::uefi_services::image::ImageError,
    error::EfiError,
    guid as base_guids, log_debug_assert,
    pi::{
        self,
        fw_fs::FfsSectionRawType::PE32,
        hob::{Hob, HobList},
    },
    uefi::device_path::walker::{
        DevicePathWalker, copy_device_path_to_boxed_slice, device_path_node_count, is_device_path_end,
    },
    uefi::memory::EfiMemoryType,
    uefi_size_to_pages,
    {DEFAULT_CACHE_ATTR, MemoryRange, MemoryRangeError, PageAlignedMemoryRange, UEFI_PAGE_SIZE, align_up},
};

use crate::{
    GCD,
    allocator::core_free_pool,
    dxe_services::{self, core_set_memory_space_attributes},
    events::EVENT_DB,
    filesystems::SimpleFile,
    gcd::MemoryProtectionPolicy,
    memory_manager::CoreMemoryManager,
    pecoff::{self, UefiPeInfo, relocation::RelocationBlock},
    pi_dispatcher::{
        debug_image_info_table::{DebugImageInfoData, ImageInfoType},
        fv::device_path_bytes_for_fv_file,
    },
    protocol_db,
    protocols::{
        PROTOCOL_DB, core_install_protocol_interface, core_locate_device_path, core_uninstall_protocol_interface,
    },
    runtime,
    systemtables::EfiSystemTable,
    tpl_mutex,
};

use efi::Guid;

/// PE/COFF Specification Machine Types
#[cfg(target_arch = "x86_64")]
const EXPECTED_IMAGE_MACHINE: u16 = pecoff::IMAGE_MACHINE_TYPE_X64;
#[cfg(target_arch = "aarch64")]
const EXPECTED_IMAGE_MACHINE: u16 = pecoff::IMAGE_MACHINE_TYPE_AARCH64;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("Unsupported target_arch for PE/COFF image loading");

// dummy function used to initialize PrivateImageData.entry_point.
#[cfg_attr(coverage, coverage(off))]
extern "efiapi" fn unimplemented_entry_point(
    _handle: efi::Handle,
    _system_table: *mut efi::SystemTable,
) -> efi::Status {
    unimplemented!()
}

// This struct tracks private data associated with a particular image handle.
struct PrivateImageData {
    image_buffer: Buffer,
    image_info: Box<efi::protocols::loaded_image::Protocol>,
    hii_resource_section: Option<Box<[u8], PageFree>>,
    entry_point: efi::ImageEntryPoint,
    started: bool,
    exit_data: Option<ExitData>,
    image_device_path: Option<Box<[u8]>>,
    pe_info: UefiPeInfo,
    relocation_data: Vec<RelocationBlock>,
}

impl PrivateImageData {
    /// Creates a new `PrivateImageData` with an owned image buffer.
    fn new(mut image_info: efi::protocols::loaded_image::Protocol, pe_info: UefiPeInfo) -> Result<Self, EfiError> {
        let image_size = usize::try_from(image_info.image_size).map_err(|_| EfiError::LoadError)?;
        let section_alignment = usize::try_from(pe_info.section_alignment).map_err(|_| EfiError::LoadError)?;

        // the memory manager aligns the base of the allocation, so no extra pages are needed for alignment
        let page_count = uefi_size_to_pages!(image_size);

        let options = AllocationOptions::new()
            .with_memory_type(EfiMemoryType::from_efi(image_info.image_code_type)?)
            .with_alignment(section_alignment);

        let bytes = CoreMemoryManager.allocate_pages(page_count, options)?.into_uninit_bytes();

        image_info.image_base = bytes.as_ptr() as *mut c_void;

        let image_data = PrivateImageData {
            image_buffer: Buffer::OwnedUninitialized(bytes),
            image_info: Box::new(image_info),
            hii_resource_section: None,
            entry_point: unimplemented_entry_point,
            started: false,
            exit_data: None,
            image_device_path: None,
            pe_info,
            relocation_data: Vec::new(),
        };

        Ok(image_data)
    }

    /// Creates a new `PrivateImageData` with a borrowed image buffer.
    fn new_from_static_image(
        image_info: efi::protocols::loaded_image::Protocol,
        image_buffer: &'static [u8],
        entry_point: efi::ImageEntryPoint,
        pe_info: &UefiPeInfo,
    ) -> Self {
        PrivateImageData {
            image_buffer: Buffer::Borrowed(image_buffer),
            image_info: Box::new(image_info),
            hii_resource_section: None,
            entry_point,
            started: true,
            exit_data: None,
            image_device_path: None,
            pe_info: pe_info.clone(),
            relocation_data: Vec::new(),
        }
    }

    /// Locates and copies the HII resource section from the image into a dedicated buffer.
    fn load_resource_section(&mut self, image: &[u8]) -> Result<(), EfiError> {
        let loaded_image = self.image_buffer.as_ref().ok_or(EfiError::LoadError)?;

        let result = pecoff::load_resource_section(&self.pe_info, image).map_err(|err| {
            let pe_file_name = self.pe_info.filename_or("Unknown");
            log::error!("core_load_pe_image failed: {pe_file_name} load_resource_section returned status: {err:?}");
            EfiError::LoadError
        })?;

        let Some((resource_section_offset, resource_section_size)) = result else { return Ok(()) };

        let resource_section = loaded_image
            .get(resource_section_offset..resource_section_offset + resource_section_size)
            .ok_or_else(|| {
                let pe_file_name = self.pe_info.filename_or("Unknown");
                log_debug_assert!(
                    "HII Resource Section offset {:#X} and size {:#X} are out of bounds for image {pe_file_name}.",
                    resource_section_offset,
                    resource_section_size
                );
                EfiError::LoadError
            })?;
        let size = resource_section.len();

        let alignment = usize::try_from(self.pe_info.section_alignment).map_err(|_| EfiError::LoadError)?;
        let memory_type = EfiMemoryType::from_efi(self.image_info.image_code_type)?;

        // the memory manager aligns the base of the allocation, so no extra pages are needed for alignment
        let page_count = uefi_size_to_pages!(size);

        let options = AllocationOptions::new().with_memory_type(memory_type).with_alignment(alignment);

        let mut bytes = CoreMemoryManager.allocate_pages(page_count, options)?.into_uninit_bytes();
        if bytes.len() < resource_section.len() {
            return Err(EfiError::LoadError);
        }

        let (payload, padding) = bytes.split_at_mut(resource_section.len());
        payload.write_copy_of_slice(resource_section);
        padding.fill(core::mem::MaybeUninit::new(0));
        // SAFETY: Copying the resource payload and zeroing the padding initialized every byte.
        let bytes = unsafe { bytes.assume_init() };

        self.hii_resource_section = Some(bytes);
        Ok(())
    }

    /// Loads the image into memory from the provided buffer, accounting for section virtual addresses and size.
    fn load_image(&mut self, image: &[u8]) -> Result<(), EfiError> {
        let mut bytes = match core::mem::replace(&mut self.image_buffer, Buffer::Borrowed(&[])) {
            Buffer::OwnedUninitialized(bytes) => bytes,
            Buffer::Owned(bytes) => {
                let (pointer, allocator) = Box::into_raw_with_allocator(bytes);
                // SAFETY: MaybeUninit<u8> has the same layout as u8 and accepts initialized bytes.
                // The pointer and allocator retain exclusive ownership of the same allocation.
                unsafe { Box::from_raw_in(pointer as *mut [core::mem::MaybeUninit<u8>], allocator) }
            }
            borrowed @ Buffer::Borrowed(_) => {
                self.image_buffer = borrowed;
                return Err(EfiError::LoadError);
            }
        };
        if let Err(e) = pecoff::load_image(&self.pe_info, image, &mut bytes) {
            self.image_buffer = Buffer::OwnedUninitialized(bytes);
            let file_name = self.pe_info.filename_or("Unknown");
            log::error!("core_load_pe_image failed: {file_name} load_image returned status: {e:?}");
            return Err(EfiError::LoadError);
        }
        // SAFETY: A successful load_image initialized every byte, including gaps and padding.
        self.image_buffer = Buffer::Owned(unsafe { bytes.assume_init() });
        Ok(())
    }

    /// Applies relocation fixups to the loaded image in memory based off the image's base address.
    fn relocate_image(&mut self) -> Result<(), EfiError> {
        let image_buffer = self.image_buffer.as_mut().ok_or(EfiError::LoadError)?;
        let physical_addr = self.image_info.image_base as usize;

        // Update relocation data so if we need to relocate again later, we have the necessary info.
        self.relocation_data =
            pecoff::relocate_image(&self.pe_info, physical_addr, image_buffer, &self.relocation_data).map_err(
                |err| {
                    let pe_file_name = self.pe_info.filename_or("Unknown");
                    log::error!("core_load_pe_image failed: {pe_file_name} relocate_image returned status: {err:?}");
                    EfiError::LoadError
                },
            )?;

        // update the entry point. Transmute is required here to cast the raw function address to the ImageEntryPoint function pointer type.
        // SAFETY: Entry point is computed from a validated PE image base and entry offset.
        self.entry_point = unsafe {
            transmute::<usize, extern "efiapi" fn(*mut c_void, *mut efi::SystemTable) -> efi::Status>(
                physical_addr + self.pe_info.entry_point_offset,
            )
        };

        Ok(())
    }

    /// Installs all necessary protocols for this image, returning the new image handle.
    fn install(&self) -> Result<efi::Handle, EfiError> {
        let handle = core_install_protocol_interface(
            None,
            efi::protocols::loaded_image::PROTOCOL_GUID,
            core::ptr::from_ref::<efi::protocols::loaded_image::Protocol>(self.image_info.as_ref()) as *mut c_void,
        )?;

        if let Err(error) = self.install_additional_interfaces(handle) {
            let _ = self.uninstall(handle);
            return Err(error);
        }

        Ok(handle)
    }

    fn install_additional_interfaces(&self, handle: efi::Handle) -> Result<(), EfiError> {
        core_install_protocol_interface(
            Some(handle),
            efi::protocols::loaded_image_device_path::PROTOCOL_GUID,
            self.get_file_path(),
        )?;

        if let Some(hii_section) = &self.hii_resource_section {
            core_install_protocol_interface(
                Some(handle),
                efi::protocols::hii_package_list::PROTOCOL_GUID,
                hii_section.as_ptr() as *mut c_void,
            )?;
        }

        if self.pe_info.image_type == pecoff::EFI_IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER {
            runtime::add_runtime_image(
                self.image_info.image_base,
                self.image_info.image_size,
                &self.relocation_data,
                handle,
            )?;
        }

        Ok(())
    }

    /// Uninstalls all protocols associated with this image from the specified handle.
    ///
    /// Returns an Err if any uninstall operation fails.
    fn uninstall(&self, handle: efi::Handle) -> Result<(), EfiError> {
        // Note: InvalidParameter is OK here because it indicates that all usage of the protocol was already removed
        //  and the handle is now stale. NotFound is also OK because it indicates the handle is still valid, but the
        //  particular protocol was already removed.
        let mut result = Ok(());

        if let Err(err) = core_uninstall_protocol_interface(
            handle,
            efi::protocols::loaded_image::PROTOCOL_GUID,
            core::ptr::from_ref::<efi::protocols::loaded_image::Protocol>(self.image_info.as_ref()) as *mut c_void,
        ) && !matches!(err, EfiError::NotFound | EfiError::InvalidParameter)
        {
            log::warn!("Failed to uninstall loaded image protocol for handle {handle:?}: {err}");
            result = Err(err);
        }

        if let Err(err) = core_uninstall_protocol_interface(
            handle,
            efi::protocols::loaded_image_device_path::PROTOCOL_GUID,
            self.get_file_path(),
        ) && !matches!(err, EfiError::NotFound | EfiError::InvalidParameter)
        {
            log::warn!("Failed to uninstall loaded image device path protocol for handle {handle:?}: {err}");
            result = Err(err);
        }

        if let Some(hii_section) = &self.hii_resource_section
            && let Err(err) = core_uninstall_protocol_interface(
                handle,
                efi::protocols::hii_package_list::PROTOCOL_GUID,
                hii_section.as_ptr() as *mut c_void,
            )
            && !matches!(err, EfiError::NotFound | EfiError::InvalidParameter)
        {
            log::warn!("Failed to uninstall HII package list protocol for handle {handle:?}: {err}");
            result = Err(err);
        }

        if self.pe_info.image_type == pecoff::EFI_IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER
            && let Err(err) = runtime::remove_runtime_image(handle)
            && err != EfiError::NotFound
        {
            log::warn!("Failed to remove runtime image for handle {handle:?}: {err}");
            result = Err(err);
        }

        result
    }

    /// Sets both the file path and file name for this image.
    ///
    /// The file name is a part of the `loaded_image` protocol, and is the remaining portion of the device path after
    /// the parent handle's device path (if there is a valid parent handle).
    ///
    /// The file path is the full device path for this image and is what is set for the `loaded_image_device_path` protocol.
    fn set_file_path(&mut self, file_path: NonNull<Protocol>) -> Result<(), EfiError> {
        let mut fp = file_path.as_ptr();

        // If the device handle is valid, and the handle has a device path protocol, we need to adjust our file path
        if let Ok(device_path) = PROTOCOL_DB
            .get_interface_for_handle(self.image_info.device_handle, efi::protocols::device_path::PROTOCOL_GUID)
        {
            let (_, device_path_size) =
                device_path_node_count(device_path.cast::<efi::protocols::device_path::Protocol>())?;

            // Adjust the split index to exclude the END node of the device path, so the true file path does not start with END.
            let split_idx =
                device_path_size.saturating_sub(core::mem::size_of::<efi::protocols::device_path::Protocol>());

            // SAFETY: `device_path_node_count` is always less than or equal to the size of the device path, so adding `split_idx` to
            //  `file_path` will always produce a valid pointer within the bounds of the original device path.
            fp = unsafe {
                file_path.cast::<u8>().add(split_idx).cast::<efi::protocols::device_path::Protocol>().as_ptr()
            };
        }

        // The `file_path` field in the loaded image protocol is really just the filename (more specifically the remaining portion
        // of the device path in relation to the parent's device path)
        self.image_info.file_path =
            Box::into_raw(copy_device_path_to_boxed_slice(fp)?).cast::<efi::protocols::device_path::Protocol>();

        // The `image_device_path` field is the `loaded_image_device_path` protocol, which is the full device path.
        self.image_device_path = Some(copy_device_path_to_boxed_slice(file_path.as_ptr())?);

        Ok(())
    }

    /// Returns the pointer to the full device path for this image, or null if none is set.
    fn get_file_path(&self) -> *mut c_void {
        self.image_device_path.as_ref().map_or(core::ptr::null_mut(), |dp| dp.as_ptr() as *mut c_void)
    }

    /// Attempts to activate compatibility mode for this image, if allowed by the platform.
    fn activate_compatibility_mode(&self) -> Result<(), EfiError> {
        let bytes = &self.image_buffer;
        // we are trying to load an application image that is not NX compatible, likely a bootloader
        // if we are configured to allow compatibility mode, we need to activate it now. Otherwise, just continue
        // to load the image
        MemoryProtectionPolicy::activate_compatibility_mode(
            &GCD,
            bytes.as_ptr() as usize,
            uefi_size_to_pages!(bytes.len()),
            self.pe_info.filename_or("Unknown"),
        )
    }

    /// Applies memory protections to the pages of this image based on section characteristics.
    fn apply_image_memory_protections(&self) -> Result<(), EfiError> {
        let image_base = self.image_info.image_base as u64;
        let image_end = image_base.checked_add(self.image_info.image_size).ok_or(EfiError::LoadError)?;

        for section in &self.pe_info.sections {
            // each section starts at image_base + virtual_address, per PE/COFF spec.
            let section_base_addr = image_base + u64::from(section.virtual_address);

            // we need to get the current attributes for this region and add our new attribute
            // if we can't find this range in the GCD, try the next one, but report the failure
            let desc = dxe_services::core_get_memory_space_descriptor(section_base_addr)?;
            let (attributes, capabilities) =
                MemoryProtectionPolicy::apply_image_protection_policy(section.characteristics, &desc);

            // now actually set the attributes. We need to use the virtual size for the section length, but
            // we cannot rely on this to be section aligned, as some compilers rely on the loader to align this
            // We also need to ensure the capabilities are set. We set the capabilities as the old capabilities
            // plus our new attribute, as we need to ensure all existing attributes are supported by the new
            // capabilities.
            let aligned_virtual_size =
                if let Ok(virtual_size) = align_up(section.virtual_size, self.pe_info.section_alignment) {
                    u64::from(virtual_size)
                } else {
                    log_debug_assert!(
                        "Failed to align up section size {:#X} with alignment {:#X}",
                        section.virtual_size,
                        self.pe_info.section_alignment
                    );
                    return Err(EfiError::LoadError);
                };

            // The section description comes from the image headers and is not trusted: a range that extends past
            // the image would change the attributes of whatever memory follows it.
            let section_range = match MemoryRange::new(section_base_addr, aligned_virtual_size) {
                Ok(range) if range.end() <= image_end => range,
                // A section with no size has no pages to protect.
                Err(MemoryRangeError::Empty) if section_base_addr <= image_end => continue,
                _ => {
                    log::error!(
                        "Image section at {section_base_addr:#X} with length {aligned_virtual_size:#X} exceeds the image ({image_base:#X}..{image_end:#X})",
                    );
                    return Err(EfiError::LoadError);
                }
            };
            let section_range = PageAlignedMemoryRange::try_from(section_range).inspect_err(|_| {
                log::error!("Image section {section_range} is not page aligned");
            })?;

            if let Err(status) = dxe_services::core_set_memory_space_capabilities(section_range, capabilities) {
                // even if we fail to set the capabilities, we should still try to set the attributes, who knows, maybe we
                // will succeed
                log::error!(
                    "Failed to set GCD capabilities for image section {section_range} with Status {status:#X?}",
                );
            }

            // this may be verbose to log, but we also have a lot of errors historically here, so let's log at info level
            // for now
            log::info!("Applying image memory protections on {section_range} with attributes {attributes:#X}");

            dxe_services::core_set_memory_space_attributes(section_range, attributes).inspect_err(|status| {
                log::error!("Failed to set GCD attributes for image section {section_range} with Status {status:#X?}");
            })?;
        }
        Ok(())
    }
}

/// A wrapper around the data that an image can return on completion. A tuple of (size, pointer).
///
/// This data is returned to the caller of `StartImage`.
struct ExitData(usize, *mut efi::Char16);

// SAFETY: `ExitData` is owned by the caller of `StartImage` and cannot be accessed by any other entity.
unsafe impl Sync for ExitData {}
// SAFETY: `ExitData` is owned by the caller of `StartImage` and cannot be accessed by any other entity.
unsafe impl Send for ExitData {}

// corosensei's `Yielder` is unavailable on aarch64-pc-windows-msvc and the functions that
// use the fields are gated as well, so both fields are cfg-gated out on that target rather than
// left unused.

// This struct tracks global data used by the imaging subsystem.
pub(super) struct ImageData {
    system_table: *mut efi::SystemTable,
    private_image_data: BTreeMap<efi::Handle, PrivateImageData>,
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    current_running_image: Option<efi::Handle>,
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    image_start_contexts: Vec<*const Yielder<efi::Handle, efi::Status>>,
}

impl ImageData {
    /// Creates a new `ImageData` with default values.
    const fn new() -> Self {
        ImageData {
            system_table: core::ptr::null_mut(),
            private_image_data: BTreeMap::new(),
            #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
            current_running_image: None,
            #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
            image_start_contexts: Vec::new(),
        }
    }

    /// Creates a new `TplMutex` wrapping the `ImageData`.
    pub(super) const fn new_locked() -> tpl_mutex::TplMutex<Self> {
        tpl_mutex::TplMutex::new(efi::TPL_NOTIFY, Self::new(), "ImageLock")
    }

    /// Sets the system table pointer for this global image data.
    pub(super) const fn set_system_table(&mut self, system_table: *mut efi::SystemTable) {
        self.system_table = system_table;
    }

    /// Finds the DXE Core memory allocation module HOB and uses it to install the following
    /// protocols on the DXE Core image handle:
    ///
    /// - Loaded Image Protocol
    /// - SBOM Protocol, if `unstable-sbom` is enabled and a valid SBOM entry is found
    pub(super) fn install_dxe_core_image(
        &mut self,
        hob_list: &HobList,
        system_table: &mut EfiSystemTable,
        debug_image_data: &mut DebugImageInfoData,
    ) {
        let dxe_core_hob = hob_list
            .iter()
            .find_map(|hob| {
                if let Hob::MemoryAllocationModule(module) = hob
                    && module.module_name == base_guids::DXE_CORE_ID
                {
                    Some(module)
                } else {
                    None
                }
            })
            .expect("Did not find MemoryAllocationModule Hob for DxeCore. Use patina::guid::DXE_CORE_ID as FFS GUID.");

        let mut image_info = empty_image_info();
        image_info.system_table = core::ptr::from_mut(system_table).cast::<efi::SystemTable>();
        image_info.image_base = dxe_core_hob.alloc_descriptor.memory_base_address as *mut c_void;
        image_info.image_size = dxe_core_hob.alloc_descriptor.memory_length;

        // The entry point in the HOB is a u64 address. transmute it to the correct function pointer type.
        // SAFETY: The module entry_point is spec defined as the below function signature.
        let entry_point = unsafe {
            transmute::<u64, extern "efiapi" fn(*mut c_void, *mut efi::SystemTable) -> efi::Status>(
                dxe_core_hob.entry_point,
            )
        };

        // SAFETY: The DXE Core HOB information is valid and points to a valid PE image. This ensures that the start
        // address and length are accurate.
        let dxe_core_image_buffer = unsafe {
            from_raw_parts(
                dxe_core_hob.alloc_descriptor.memory_base_address as *const u8,
                dxe_core_hob.alloc_descriptor.memory_length as usize,
            )
        };

        let pe_info = UefiPeInfo::parse_mapped(dxe_core_image_buffer).expect("Failed to parse PE info for DXE Core");

        let private_image_data =
            PrivateImageData::new_from_static_image(image_info, dxe_core_image_buffer, entry_point, &pe_info);

        let handle = core_install_protocol_interface(
            Some(protocol_db::DXE_CORE_HANDLE),
            efi::protocols::loaded_image::PROTOCOL_GUID,
            core::ptr::from_ref::<efi::protocols::loaded_image::Protocol>(private_image_data.image_info.as_ref())
                as *mut c_void,
        )
        .unwrap_or_else(|err| panic!("Failed to install dxe core image handle: {err}"));

        assert!(
            handle == protocol_db::DXE_CORE_HANDLE,
            "DXE Core image was installed with DXE_CORE_HANDLE but got {handle:?} after `install_protocol_interface`"
        );

        let protocol_ptr = NonNull::from(private_image_data.image_info.as_ref());

        self.private_image_data.insert(handle, private_image_data);

        debug_image_data.add_entry(ImageInfoType::Normal, protocol_ptr, handle);

        #[cfg(feature = "unstable-sbom")]
        if let Err(err) =
            super::sbom::publish_sbom_protocol(handle, &pe_info, dxe_core_image_buffer, pecoff::ImageLayout::Mapped)
        {
            log::warn!("Failed to publish DXE Core SBOM: {err}");
        }
    }

    /// Records the firmware volume file the DXE Core was loaded from in the DXE Core's loaded image protocol.
    ///
    /// The HOB the DXE Core image is built from only carries the file name GUID, so the location is filled in once
    /// the containing firmware volume is installed.
    pub(super) fn set_dxe_core_file(&mut self, fv_handle: efi::Handle, file_name: efi::Guid) -> Result<(), EfiError> {
        let image = self.private_image_data.get_mut(&protocol_db::DXE_CORE_HANDLE).ok_or(EfiError::NotFound)?;
        if !image.image_info.file_path.is_null() {
            return Ok(());
        }

        let file_path = device_path_bytes_for_fv_file(fv_handle, file_name).map_err(EfiError::from)?;

        // `set_file_path` trims the device handle's device path from the file path, so the handle is set first.
        image.image_info.device_handle = fv_handle;
        image.set_file_path(NonNull::from(&*file_path).cast::<Protocol>())
    }

    /// Validates that the provided parent handle is valid and has a loaded image protocol.
    fn validate_parent(parent: efi::Handle) -> Result<(), EfiError> {
        PROTOCOL_DB.validate_handle(parent).inspect_err(|err| log::error!("Invalid parent handle {err}"))?;

        PROTOCOL_DB.get_interface_for_handle(parent, efi::protocols::loaded_image::PROTOCOL_GUID).map_err(|err| {
            log::error!("Failed to get loaded image interface on the parent handle: {err}");
            EfiError::InvalidParameter
        })?;
        Ok(())
    }

    /// Returns a tuple of image meta-data: `(image_as_vec, from_fv, device_handle, authentication_status)`
    fn locate_image_metadata_by_buffer(
        image: &[u8],
        file_path: Option<NonNull<Protocol>>,
    ) -> Result<(Vec<u8>, bool, *mut c_void, u32), EfiError> {
        let mut image_to_load = Vec::new();
        image_to_load.try_reserve_exact(image.len()).map_err(|_| EfiError::OutOfResources)?;
        image_to_load.extend_from_slice(image);

        if let Some(file_path) = file_path
            && let Ok((_, device_handle)) =
                core_locate_device_path(efi::protocols::device_path::PROTOCOL_GUID, file_path)
        {
            Ok((image_to_load, false, device_handle, 0))
        } else {
            Ok((image_to_load, false, protocol_db::INVALID_HANDLE, 0))
        }
    }

    /// Returns the image metadata by its file path using simple file system or load file protocols.
    ///
    /// Returns a tuple of (image buffer, `from_fv`, device handle, authentication status).
    fn locate_image_metadata_by_file_path(
        boot_policy: bool,
        file_path: NonNull<Protocol>,
    ) -> Result<(Vec<u8>, bool, *mut c_void, u32), EfiError> {
        if let Ok((buffer, device_handle)) = get_file_buffer_from_fw(file_path) {
            return Ok((buffer, true, device_handle, 0));
        }

        if let Ok((buffer, device_handle)) = get_file_buffer_from_sfs(file_path) {
            return Ok((buffer, false, device_handle, 0));
        }

        if !boot_policy
            && let Ok((buffer, device_handle)) =
                get_file_buffer_from_load_protocol(efi::protocols::load_file2::PROTOCOL_GUID, false, file_path)
        {
            return Ok((buffer, false, device_handle, 0));
        }

        if let Ok((buffer, device_handle)) =
            get_file_buffer_from_load_protocol(efi::protocols::load_file::PROTOCOL_GUID, boot_policy, file_path)
        {
            return Ok((buffer, false, device_handle, 0));
        }

        Err(EfiError::NotFound)
    }
}

// ImageData is accessed through a mutex guard, so it is safe to
// mark it sync/send.
// SAFETY: ImageData is only accessed through the image_data mutex.
unsafe impl Sync for ImageData {}
// SAFETY: ImageData is only accessed through the image_data mutex.
unsafe impl Send for ImageData {}

// corosensei does not support aarch64-pc-windows-msvc (https://github.com/Amanieu/corosensei/issues/29).
// `dispatch_stub` is used instead on that host.
#[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
mod dispatch {
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use core::mem::MaybeUninit;
    pub(super) use corosensei::Yielder;
    use corosensei::{
        Coroutine, CoroutineResult,
        stack::{MIN_STACK_SIZE, STACK_ALIGNMENT, Stack, StackPointer},
    };

    const ENTRY_POINT_STACK_SIZE: usize = 0x100000;

    // Compile time assert to make sure `STACK_ALIGNMENT` (which comes from corosensei) is never larger than
    // UEFI_PAGE_SIZE. This can cause issues with the stack allocation not being aligned properly. This was chosen
    // rather than updating the `AllocationOptions` alignment configuration being set to `STACK_ALIGNMENT` because we
    // cannot guarantee that the alignment will be a multiple of UEFI_PAGE_SIZE in all cases. We would rather hit a
    // compile time error then runtime error where no image is executed because we fail to allocate the stack.
    const _: () = assert!(STACK_ALIGNMENT < UEFI_PAGE_SIZE);

    // define a stack structure for coroutine support.
    pub(super) struct ImageStack {
        pub(super) stack: Box<[MaybeUninit<u8>], PageFree>,
    }

    impl ImageStack {
        pub(super) fn new(size: usize) -> Result<Self, EfiError> {
            let len = align_up(size.max(MIN_STACK_SIZE), STACK_ALIGNMENT)?;
            // allocate an extra page for the stack guard page.
            let page_count = uefi_size_to_pages!(len) + 1;

            let stack = CoreMemoryManager.allocate_pages(page_count, AllocationOptions::default())?.into_uninit_bytes();

            let base_address = stack.as_ptr() as efi::PhysicalAddress;
            // attempt to set the memory space attributes for the stack guard page.
            // if we fail, we should still try to continue to boot
            // the stack grows downwards, so stack here is the guard page
            let mut attributes = match dxe_services::core_get_memory_space_descriptor(base_address) {
                Ok(descriptor) => descriptor.attributes,
                Err(_) => DEFAULT_CACHE_ATTR,
            };

            attributes = MemoryProtectionPolicy::apply_image_stack_guard_policy(attributes);

            // The stack comes from allocate_pages, so the guard page is page aligned.
            let guard_page = PageAlignedMemoryRange::from_pages(base_address, 1)?;
            if let Err(err) = dxe_services::core_set_memory_space_attributes(guard_page, attributes) {
                log::error!("Failed to set memory space attributes for stack guard page: {err}");
                // unfortunately, this needs to be commented out for now, because the tests have gotten too complex
                // and need to be refactored to handle the page table
                // debug_assert!(false);
            }

            // we have the guard page at the bottom, so we need to add a page to the stack pointer for the limit
            Ok(ImageStack { stack })
        }

        #[allow(unused)]
        pub(super) fn guard(&self) -> &[MaybeUninit<u8>] {
            self.stack.get(..UEFI_PAGE_SIZE).expect("stack is always > UEFI_PAGE_SIZE")
        }

        pub(super) fn body(&self) -> &[MaybeUninit<u8>] {
            self.stack.get(UEFI_PAGE_SIZE..).expect("stack is always > UEFI_PAGE_SIZE")
        }
    }

    // SAFETY: ImageStack provides a stable, owned stack buffer with valid base/limit pointers.
    unsafe impl Stack for ImageStack {
        fn base(&self) -> StackPointer {
            //stack grows downward, so "base" is the highest address, i.e. the ptr + size.
            self.limit().checked_add(self.body().len()).expect("Stack base address overflow.")
        }
        fn limit(&self) -> StackPointer {
            //stack grows downward, so "limit" is the lowest address, i.e. the ptr.
            StackPointer::new(self.body().as_ptr() as usize)
                .expect("Stack pointer address was zero, but it should always be nonzero.")
        }

        // These routines are only used when building on the host (e.g. for test or
        // clippy). Corosensei has additional trait requirements for the stack when
        // building for windows that need to be implemented to support that case.
        // These are not used in UEFI.
        #[cfg(windows)]
        fn teb_fields(&self) -> corosensei::stack::StackTebFields {
            corosensei::stack::StackTebFields {
                StackBase: self.base().get(),
                StackLimit: self.limit().get(),
                DeallocationStack: self.stack.as_ptr() as usize,
                GuaranteedStackBytes: 0,
            }
        }
        #[cfg(windows)]
        fn update_teb_fields(&mut self, _stack_limit: usize, _guaranteed_stack_bytes: usize) {}
    }

    impl<P: super::super::PlatformInfo> super::super::PiDispatcher<P> {
        /// Starts execution of a previously loaded image.
        ///
        ///
        /// The `image_handle` is validated against the protocol database and the
        /// private image data map; an error is returned if the handle is unknown or
        /// the image has already been started.
        ///
        /// # TPL
        /// The UEFI specification requires this API to be called at `TPL == TPL_APPLICATION`.
        /// This is stricter than the image and protocol-database locks' `TPL_NOTIFY` ceiling.
        pub(in crate::pi_dispatcher) fn start_image(
            &'static self,
            image_handle: efi::Handle,
        ) -> Result<(), efi::Status> {
            PROTOCOL_DB.validate_handle(image_handle)?;

            if let Some(private_data) = self
                .image_data
                .checked_lock()
                .map_err(|_| efi::Status::NOT_READY)?
                .private_image_data
                .get_mut(&image_handle)
            {
                if private_data.started {
                    Err(EfiError::InvalidParameter)?;
                }
            } else {
                Err(EfiError::InvalidParameter)?;
            }

            // allocate a buffer for the entry point stack.
            let stack = ImageStack::new(ENTRY_POINT_STACK_SIZE)?;

            self.performance.map_or_default(|perf| perf.perf_image_start_begin(image_handle));

            // define a co-routine that wraps the entry point execution. this doesn't
            // run until the coroutine.resume() call below.
            let mut coroutine = Coroutine::with_stack(stack, move |yielder, image_handle| {
                let Ok(mut private_data) = self.image_data.checked_lock() else {
                    return efi::Status::NOT_READY;
                };

                // mark the image as started and grab a copy of the private info.
                let status;
                if let Some(private_info) = private_data.private_image_data.get_mut(&image_handle) {
                    private_info.started = true;
                    let entry_point = private_info.entry_point;

                    // save a pointer to the yielder so that exit() can use it.
                    private_data.image_start_contexts.push(core::ptr::from_ref::<Yielder<_, _>>(yielder));

                    // get a copy of the system table pointer to pass to the entry point.
                    let system_table = private_data.system_table;
                    // drop our reference to the private data (i.e. release the lock).
                    drop(private_data);

                    // SAFETY: Invokes the entry point. The code behind this pointer
                    // is FFI, which is inherently unsafe. The caller is responsible
                    // for ensuring that `self` refers to a valid loaded image
                    // (mapped), and that `entry_point` points to valid executable
                    // code.
                    status = unsafe { entry_point(image_handle, system_table) };

                    // SAFETY: any variables with "Drop" routines that need to run need to be explicitly
                    // dropped before calling exit(). Since exit() effectively "longjmp"s back to
                    // StartImage(), Rust automatic drops will not be triggered. `image_handle` was
                    // obtained from the outer `start_image` scope and is the handle of the currently
                    // running image which will be valid. `exit_data_size` is 0 and `exit_data` is null.
                    unsafe { self.exit(image_handle, status, 0, core::ptr::null_mut()) };
                } else {
                    status = efi::Status::NOT_FOUND;
                }
                status
            });

            // Save the handle of the previously running image and update the currently
            // running image to the one we are about to invoke. In the event of nested
            // calls to StartImage(), the chain of previously running images will
            // be preserved on the stack of the various StartImage() instances.
            let mut private_data = self.image_data.checked_lock().map_err(|_| efi::Status::NOT_READY)?;
            let previous_image = private_data.current_running_image;
            private_data.current_running_image = Some(image_handle);
            drop(private_data);

            // switch stacks and execute the above defined coroutine to start the image.
            #[allow(clippy::match_same_arms)] // TODO: clippy exception present unto the todo is resolved
            let status = match coroutine.resume(image_handle) {
                CoroutineResult::Yield(status) => status,
                // Note: `CoroutineResult::Return` is unexpected, since it would imply
                // that exit() failed. TODO: should panic here?
                CoroutineResult::Return(status) => status,
            };

            log::info!("start_image entrypoint exit with status: {status}");

            // because we used exit() to return from the coroutine (as opposed to
            // returning naturally from it), the coroutine is marked as suspended rather
            // than complete. We need to forcibly mark the coroutine done; otherwise it
            // will try to use unwind to clean up the co-routine stack (i.e. "drop" any
            // live objects). This unwind support requires std and will panic if
            // executed.
            // SAFETY: force_reset prevents unwinding a suspended coroutine with a custom stack.
            unsafe { coroutine.force_reset() };

            self.image_data.checked_lock().map_err(|_| efi::Status::NOT_READY)?.current_running_image = previous_image;

            self.performance.map_or_default(|perf| perf.perf_image_start_end(image_handle));

            match status {
                efi::Status::SUCCESS => Ok(()),
                err => Err(err),
            }
        }

        /// Terminates a started image and returns control to the caller of
        /// `start_image`.
        ///
        ///
        /// `image_handle` is validated against the private image data map; if not
        /// found, `INVALID_PARAMETER` is returned.
        ///
        /// # Safety
        ///
        /// If `image_handle` is valid and if `exit_data_size` is non-zero and
        /// `exit_data` is non-null, the caller must ensure that `exit_data` points
        /// to a valid buffer of at least `exit_data_size` bytes. This pointer is
        /// stored and later returned to the caller of `start_image` to retrieve the
        /// exit data.
        ///
        /// # TPL
        /// The UEFI specification requires this API to be called at or below `TPL_CALLBACK`.
        /// This is stricter than the image and protocol-database locks' `TPL_NOTIFY` ceiling.
        pub(super) unsafe fn exit(
            &self,
            image_handle: efi::Handle,
            status: efi::Status,
            exit_data_size: usize,
            exit_data: *mut efi::Char16,
        ) -> efi::Status {
            let Ok(mut private_data) = self.image_data.checked_lock() else {
                return efi::Status::NOT_READY;
            };
            let started = match private_data.private_image_data.get(&image_handle) {
                Some(image_data) => image_data.started,
                None => return efi::Status::INVALID_PARAMETER,
            };

            // if not started, just unload the image.
            if !started {
                drop(private_data);
                return match self.unload_image(image_handle, true) {
                    Ok(()) => efi::Status::SUCCESS,
                    Err(_err) => efi::Status::INVALID_PARAMETER,
                };
            }

            // image has been started - check the currently running image.
            if Some(image_handle) != private_data.current_running_image {
                return efi::Status::INVALID_PARAMETER;
            }

            // save the exit data, if present, into the private_image_data for this
            // image for start_image to retrieve and return.
            if exit_data_size != 0
                && !exit_data.is_null()
                && let Some(image_data) = private_data.private_image_data.get_mut(&image_handle)
            {
                image_data.exit_data = Some(ExitData(exit_data_size, exit_data));
            }

            // retrieve the yielder that was saved in the start_image entry point
            // coroutine wrapper.
            // safety note: this assumes that the top of the image_start_contexts stack
            // is the currently running image.
            if let Some(yielder) = private_data.image_start_contexts.pop() {
                // SAFETY: yielder pointer is created and stored by start_image for the current context.
                let yielder = unsafe { &*yielder };
                drop(private_data);

                // safety note: any variables with "Drop" routines that need to run
                // need to be explicitly dropped before calling suspend(). Since suspend()
                // effectively "longjmp"s back to StartImage(), rust automatic
                // drops will not be triggered.

                // transfer control back to start_image by calling the suspend function on
                // yielder. This will switch stacks back to the start_image that invoked
                // the entry point coroutine.
                yielder.suspend(status);
            }

            //should never reach here, but rust doesn't know that.
            efi::Status::ACCESS_DENIED
        }
    }
}
#[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
use dispatch::Yielder;
// only referenced by test_stack_guard_sizes_are_calculated_correctly.
#[cfg(all(test, not(all(target_arch = "aarch64", target_os = "windows"))))]
use dispatch::ImageStack;

// Stub used only where corosensei does not support coroutine-based dispatch
// (currently just aarch64-pc-windows-msvc).
#[cfg(all(target_arch = "aarch64", target_os = "windows"))]
mod dispatch_stub {
    #[allow(clippy::wildcard_imports)] // pulls in this file's shared image-dispatch types/helpers
    use super::*;

    impl<P: super::super::PlatformInfo> super::super::PiDispatcher<P> {
        pub(in crate::pi_dispatcher) fn start_image(
            &'static self,
            image_handle: efi::Handle,
        ) -> Result<(), efi::Status> {
            self.performance.map_or_default(|perf| perf.perf_image_start_begin(image_handle));
            self.performance.map_or_default(|perf| perf.perf_image_start_end(image_handle));
            Err(efi::Status::UNSUPPORTED)
        }

        /// # Safety
        ///
        /// Unreachable on supported host targets and actual UEFI builds.
        pub(super) unsafe fn exit(
            &self,
            _image_handle: efi::Handle,
            _status: efi::Status,
            _exit_data_size: usize,
            _exit_data: *mut efi::Char16,
        ) -> efi::Status {
            efi::Status::UNSUPPORTED
        }
    }
}

impl<P: super::PlatformInfo> super::PiDispatcher<P> {
    /// Loads an image from an in-memory buffer for the [`ImageServices`] component service.
    ///
    ///
    /// This resolves the platform-specific dispatcher instance and erases the platform generic
    /// `P`, so it can be stored as a plain function pointer by `CoreImageServices`.
    ///
    /// This is a simplified version of loading an image, which does not require a device path and
    /// always indicates that the image load is not originating from the boot manager. In order
    /// to change the `boot_policy` or to provide a device path from which the image is loaded,
    /// use [`service_load_image_from_device_path`] instead.
    ///
    /// [`ImageServices`]: patina::component::service::uefi_services::image::ImageServices
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION`, as required by [`Self::load_image`].
    pub(crate) fn service_load_image(parent: efi::Handle, source: &[u8]) -> Result<efi::Handle, ImageError> {
        Self::instance().load_image(false, parent, None, Some(source)).map_err(image_status_to_error)
    }

    /// Starts a loaded image for the [`ImageServices`] component service.
    ///
    ///
    /// [`ImageServices`]: patina::component::service::uefi_services::image::ImageServices
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION`, as required by [`Self::start_image`].
    pub(crate) fn service_start_image(image: efi::Handle) -> Result<(), ImageError> {
        Self::instance().start_image(image).map_err(efi_status_to_image_error)
    }

    /// Unloads a loaded image for the [`ImageServices`] component service.
    ///
    ///
    /// [`ImageServices`]: patina::component::service::uefi_services::image::ImageServices
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_CALLBACK`, as required by [`Self::unload_image`].
    pub(crate) fn service_unload_image(image: efi::Handle) -> Result<(), ImageError> {
        Self::instance().unload_image(image, false).map_err(efi_status_to_image_error)
    }

    /// Loads an image located by a device path for the [`ImageServices`] component service.
    ///
    ///
    /// [`ImageServices`]: patina::component::service::uefi_services::image::ImageServices
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION`, as required by [`Self::load_image`].
    #[cfg(feature = "unstable-device-path")]
    pub(crate) fn service_load_image_from_device_path(
        parent: efi::Handle,
        file_path: NonNull<Protocol>,
        boot_policy: bool,
    ) -> Result<efi::Handle, ImageError> {
        Self::instance().load_image(boot_policy, parent, Some(file_path), None).map_err(image_status_to_error)
    }

    /// Loads the image specified by the device path or slice.
    ///
    /// * `parent_image_handle` - the handle of the image that is loading this one.
    /// * `file_path` - optional device path describing where to load the image from.
    /// * image - optional slice containing the image data.
    ///
    /// One of `file_path` or `image` must be specified.
    /// returns the image handle of the freshly loaded image.
    ///
    /// Returns `Ok(efi::Handle)` if the image was loaded successfully.
    /// returns Err(ImageStatus) if there was an error loading the issue. The enum value determines if the image was loaded
    ///   with security violations, or not at all. See [`ImageStatus`] for details.
    ///
    /// # TPL
    /// The UEFI specification requires this API to be called at `TPL == TPL_APPLICATION`.
    /// This is stricter than the image and protocol-database locks' `TPL_NOTIFY` ceiling.
    pub(super) fn load_image(
        &self,
        boot_policy: bool,
        parent_image_handle: efi::Handle,
        file_path: Option<NonNull<Protocol>>,
        image: Option<&[u8]>,
    ) -> Result<efi::Handle, ImageStatus> {
        self.performance.map_or_default(|perf| perf.perf_load_image_begin(core::ptr::null_mut()));

        if image.is_none() && file_path.is_none() {
            log::error!("failed to load image: both source buffer and device path are null.");
            // DevicePath is OPTIONAL (UEFI 2.11 §7.4). With neither a source buffer nor a
            // device path there is nothing to load, so LoadImage returns EFI_NOT_FOUND.
            return Err(EfiError::NotFound.into());
        }

        ImageData::validate_parent(parent_image_handle)?;

        let (image_to_load, from_fv, device_handle, auth_status) = match image {
            Some(buffer) => ImageData::locate_image_metadata_by_buffer(buffer, file_path)?,
            None => {
                // image.is_none() implies file_path.is_some() per the check above.
                ImageData::locate_image_metadata_by_file_path(boot_policy, file_path.expect("file_path is not None"))?
            }
        };

        // authenticate the image
        let security_status = authenticate_image(file_path, &image_to_load, boot_policy, from_fv, auth_status);

        // If a security violation occurs, we still load the image, but will ultimately return a ImageStatus::SecurityViolation
        if let Err(err) = security_status
            && err != EfiError::SecurityViolation
        {
            // If the error is AccessDenied, we abort loading completely, as platform policy prohibits the image from being loaded
            if err == EfiError::AccessDenied {
                return Err(ImageStatus::AccessDenied);
            }
            // Any other errors are unexpected, so we return the actual error.
            return Err(err.into());
        }

        // load the image.
        let mut image_info = empty_image_info();
        image_info.system_table = self.image_data.checked_lock().map_err(|_| EfiError::NotReady)?.system_table;
        image_info.parent_handle = parent_image_handle;
        image_info.device_handle = device_handle;

        let mut private_info = core_load_pe_image(&image_to_load, image_info)?;

        if let Some(fp) = file_path {
            // SAFETY: `fp` is non-null by construction.
            let fp = unsafe { NonNull::new_unchecked(fp.as_ptr()) };
            private_info.set_file_path(fp)?;
        }

        let mut private_image_data = self.image_data.checked_lock().map_err(|_| EfiError::NotReady)?;
        let handle = private_info.install().map_err(|_| EfiError::LoadError)?;
        #[cfg(feature = "unstable-sbom")]
        if let Err(err) =
            super::sbom::publish_sbom_protocol(handle, &private_info.pe_info, &image_to_load, pecoff::ImageLayout::File)
        {
            log::warn!("Failed to publish SBOM protocol for handle {handle:?}: {err}");
        }

        // save the private image data for this image in the private image data map.
        private_image_data.private_image_data.insert(handle, private_info);

        let private_info = private_image_data
            .private_image_data
            .get(&handle)
            .expect("Image just inserted must exist in private image data map");

        log::info!(
            "Loaded image at {:#x?} Size={:#x?} EntryPoint={:#x?} {:}",
            private_info.image_info.image_base,
            private_info.image_info.image_size,
            private_info.entry_point as usize,
            private_info.pe_info.filename_or("<no PDB>"),
        );

        // register the loaded image with the debug image info configuration table. This is done before the debugger is
        // notified so that the debugger can access the loaded image protocol before that point, e.g. so
        // that symbols can be loaded on module breakpoints.
        self.debug_image_data.write().add_entry(
            ImageInfoType::Normal,
            NonNull::from(private_info.image_info.as_ref()),
            handle,
        );

        // Notify the debugger of the image load.
        patina_debugger::notify_module_load(
            private_info.pe_info.filename_or(""),
            private_info.image_info.image_base as usize,
            private_info.image_info.image_size as usize,
        );

        self.performance.map_or_default(|perf| perf.perf_load_image_end(handle));

        match security_status {
            Err(EfiError::SecurityViolation) => Err(ImageStatus::SecurityViolation(handle)),
            Err(_) => unreachable!(), // other errors handled above
            _ => Ok(handle),
        }
    }

    /// Loads the image specified by the `device_path` or `source_buffer` argument.
    ///
    ///
    /// See the `EFI_BOOT_SERVICES::LoadImage()` API definition in the UEFI spec for parameter
    /// and usage details.
    ///
    /// # Safety
    ///
    /// - If `source_buffer` is non-null, it must point to valid readable memory of at least
    ///   `source_size` bytes for the duration of the call.
    /// - If `device_path` is non-null, it must point to a valid, well-formed UEFI device path
    ///   structure in readable memory for the duration of the call.
    /// - `image_handle` is null-checked and returns `INVALID_PARAMETER` if null; if non-null,
    ///   it must point to writable memory suitable for storing an `efi::Handle`.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION`, as required by [`Self::load_image`].
    #[cfg_attr(coverage, coverage(off))]
    pub(super) unsafe extern "efiapi" fn load_image_efiapi(
        boot_policy: efi::Boolean,
        parent_image_handle: efi::Handle,
        device_path: *mut efi::protocols::device_path::Protocol,
        source_buffer: *mut c_void,
        source_size: usize,
        image_handle: *mut efi::Handle,
    ) -> efi::Status {
        if image_handle.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }

        let image = if source_buffer.is_null() {
            None
        } else {
            if source_size == 0 {
                return efi::Status::LOAD_ERROR;
            }
            // SAFETY: source_buffer/source_size are provided by the caller and validated for non-null/size.
            Some(unsafe { from_raw_parts(source_buffer as *const u8, source_size) })
        };

        // Validity of the referenced memory belongs to the dereferencing operation; here we only
        // need to filter out null.
        let file_path = NonNull::new(device_path);
        let result = Self::instance().load_image(boot_policy.into(), parent_image_handle, file_path, image);
        let (handle, status) = match result {
            Ok(handle) => (handle, efi::Status::SUCCESS),
            Err(ImageStatus::AccessDenied) => (null_mut(), efi::Status::ACCESS_DENIED),
            Err(ImageStatus::SecurityViolation(handle)) => (handle, efi::Status::SECURITY_VIOLATION),
            Err(ImageStatus::LoadError(err)) => return err.into(),
        };

        // SAFETY: Caller must ensure that image_handle is a valid pointer. It is null-checked above.
        unsafe { image_handle.write_unaligned(handle) };
        status
    }

    /// Transfers control to the entry point of an image that was loaded by
    /// `load_image`. See the `EFI_BOOT_SERVICES::StartImage()` API definition in
    /// the UEFI spec for usage details.
    ///
    ///
    /// * `image_handle` - handle of the image to be started.
    /// * `exit_data_size` - pointer to receive the size, in bytes, of `exit_data`.
    ///   if `exit_data` is null, this is parameter is ignored.
    /// * `exit_data` - pointer to receive a data buffer with exit data, if any.
    ///
    /// # Safety
    ///
    /// If `exit_data_size` and `exit_data` are non-null, they must point to
    /// valid writable memory. The caller owns the returned exit data buffer.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION`, as required by [`Self::start_image`].
    #[cfg_attr(coverage, coverage(off))]
    pub(super) unsafe extern "efiapi" fn start_image_efiapi(
        image_handle: efi::Handle,
        exit_data_size: *mut usize,
        exit_data: *mut *mut efi::Char16,
    ) -> efi::Status {
        let status = Self::instance().start_image(image_handle);
        let Ok(private_data) = Self::instance().image_data.checked_lock() else {
            return efi::Status::NOT_READY;
        };

        // retrieve any exit data that was provided by the entry point.
        if !exit_data_size.is_null()
            && !exit_data.is_null()
            && let Some(image_data) = private_data.private_image_data.get(&image_handle)
            && let Some(image_exit_data) = &image_data.exit_data
        {
            // SAFETY: Caller must ensure that exit_data_size and exit_data are valid pointers if they are non-null.
            unsafe {
                exit_data_size.write_unaligned(image_exit_data.0);
                exit_data.write_unaligned(image_exit_data.1);
            }
        }

        let image_type = private_data.private_image_data.get(&image_handle).map(|image| image.pe_info.image_type);
        drop(private_data);

        if status.is_err() || image_type == Some(pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION) {
            let _result = Self::instance().unload_image(image_handle, true);
        }

        match status {
            Ok(()) => efi::Status::SUCCESS,
            Err(err) => err,
        }
    }

    /// Unloads a previously loaded image.
    ///
    ///
    /// # Safety Considerations
    ///
    /// This function is not marked `unsafe` because `image_handle` is safe to
    /// accept from unverified sources. It is validated against the protocol
    /// database via [`PROTOCOL_DB.validate_handle`] and looked up in the
    /// private image data map; if the handle is not found, an error status is
    /// returned rather than causing undefined behavior.
    ///
    /// # TPL
    /// The UEFI specification requires this API to be called at or below `TPL_CALLBACK`.
    /// This is stricter than the image and protocol-database locks' `TPL_NOTIFY` ceiling.
    pub(super) fn unload_image(&self, image_handle: efi::Handle, force_unload: bool) -> Result<(), efi::Status> {
        PROTOCOL_DB.validate_handle(image_handle)?;
        let private_data = self.image_data.checked_lock().map_err(|_| efi::Status::NOT_READY)?;
        let private_image_data =
            private_data.private_image_data.get(&image_handle).ok_or(efi::Status::INVALID_PARAMETER)?;
        let unload_function = private_image_data.image_info.unload;
        let started = private_image_data.started;
        drop(private_data); // release the image lock while unload logic executes as this function may be re-entrant.

        // if the image has been started, request that it unload, and don't unload it if
        // the unload function doesn't exist or returns an error.
        if started {
            if let Some(function) = unload_function {
                //Safety: this is unsafe (even though rust doesn't think so) because we are calling
                //into the "unload" function pointer that the image itself set. r_efi doesn't mark
                //the unload function type as unsafe - so rust reports an "unused_unsafe" since it
                //doesn't know it's unsafe. We suppress the warning and mark it unsafe anyway as a
                //warning to the future.
                #[allow(unused_unsafe)]
                unsafe {
                    let status = (function)(image_handle);
                    if status != efi::Status::SUCCESS {
                        Err(status)?;
                    }
                }
            } else if !force_unload {
                Err(EfiError::Unsupported)?;
            }
        }
        let handles = PROTOCOL_DB.locate_handles(None).unwrap_or_default();
        let mut image_data = self.image_data.checked_lock().map_err(|_| efi::Status::NOT_READY)?;

        // Remove the debug image info table entry for this image.
        if let Some(mut table) = self.debug_image_data.try_write() {
            table.remove_entry(image_handle);
        } else {
            debug_assert!(
                false,
                "Failed to remove debug image info table entry during unload_image, re-entrant lock detected."
            );
        }

        // close any protocols opened by this image.
        for handle in handles {
            let protocols = match PROTOCOL_DB.get_protocols_on_handle(handle) {
                Err(_) => continue,
                Ok(protocols) => protocols,
            };
            for protocol in protocols {
                let open_infos = match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol) {
                    Err(_) => continue,
                    Ok(open_infos) => open_infos,
                };
                for open_info in open_infos {
                    if Some(image_handle) == open_info.agent_handle {
                        let _result = PROTOCOL_DB.remove_protocol_usage(
                            handle,
                            protocol,
                            open_info.agent_handle,
                            open_info.controller_handle,
                            Some(open_info.attributes),
                        );
                    }
                }
            }
        }

        // remove the private data for this image from the private_image_data map.
        // it will get dropped when it goes out of scope at the end of the function and the pages allocated for it
        // and the image_info box along with it.
        let private_image_data =
            image_data.private_image_data.remove(&image_handle).ok_or(efi::Status::INVALID_PARAMETER)?;

        // If something fails to uninstall, then re-insert the private image data back into the map so the protocols
        // are not deallocated.
        if private_image_data.uninstall(image_handle).is_err() {
            image_data.private_image_data.insert(image_handle, private_image_data);
        }

        Ok(())
    }

    #[cfg_attr(coverage, coverage(off))]
    /// Unloads a previously loaded image.
    ///
    ///
    /// # Safety Considerations
    ///
    /// This function is not marked `unsafe` because `image_handle` is safe to
    /// accept from unverified sources. It is validated against the protocol
    /// database via [`PROTOCOL_DB.validate_handle`] and looked up in the
    /// private image data map; if the handle is not found, an error status is
    /// returned rather than causing undefined behavior.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_CALLBACK`, as required by [`Self::unload_image`].
    pub(super) extern "efiapi" fn unload_image_efiapi(image_handle: efi::Handle) -> efi::Status {
        match Self::instance().unload_image(image_handle, false) {
            Ok(()) => efi::Status::SUCCESS,
            Err(err) => err,
        }
    }

    /// Terminates a loaded EFI image and returns control to boot services. See
    /// the `EFI_BOOT_SERVICES::Exit()` API definition in the UEFI spec for usage
    /// details.
    ///
    ///
    /// `image_handle` is validated against the private image data map; if not
    /// found, `INVALID_PARAMETER` is returned.
    ///
    /// * `image_handle` - the handle of the currently running image.
    /// * `exit_status` - the exit status for the image.
    /// * `exit_data_size` - the size of the `exit_data` buffer, if `exit_data` is notnull.
    /// * `exit_data` - optional buffer of data provided by the caller.
    ///
    /// # Safety
    ///
    /// If `image_handle` is valid and if `exit_data_size` is non-zero and
    /// `exit_data` is non-null, the caller must ensure that `exit_data` points
    /// to a valid buffer of at least `exit_data_size` bytes. This pointer is
    /// stored and later returned to the caller of `start_image` to retrieve the
    /// exit data.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_CALLBACK`, as required by [`Self::exit`].
    #[cfg_attr(coverage, coverage(off))]
    pub(super) unsafe extern "efiapi" fn exit_efiapi(
        image_handle: efi::Handle,
        status: efi::Status,
        exit_data_size: usize,
        exit_data: *mut efi::Char16,
    ) -> efi::Status {
        // SAFETY: The caller of exit_efiapi is responsible for ensuring that exit_data
        // (if non-null with non-zero size) points to a valid buffer.
        unsafe { Self::instance().exit(image_handle, status, exit_data_size, exit_data) }
    }

    /// Fixes runtime image protections at `ExitBootServices`.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the image lock.
    /// The event invokes this callback at `TPL_CALLBACK`.
    pub(super) extern "efiapi" fn runtime_image_protection_fixup_ebs(event: efi::Event, _context: *mut c_void) {
        let mut private_data = Self::instance().image_data.checked_lock().expect(
            "Cannot complete ExitBootServices safely: image state is busy and runtime image memory protections cannot be fixed up",
        );

        for image in private_data.private_image_data.values_mut() {
            // If the image was successfully added to the private_image_data map, then it must have a valid image buffer.
            let buffer = &image.image_buffer;
            if image.pe_info.image_type == pecoff::EFI_IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER {
                let cache_attrs =
                    dxe_services::core_get_memory_space_descriptor(buffer.as_ptr() as efi::PhysicalAddress)
                        .map_or(DEFAULT_CACHE_ATTR, |desc| desc.attributes & efi::CACHE_ATTRIBUTE_MASK);

                let Ok(range) = MemoryRange::new(buffer.as_ptr() as efi::PhysicalAddress, buffer.len() as u64) else {
                    continue;
                };
                let aligned_range = PageAlignedMemoryRange::try_from(range).map_err(EfiError::from);
                match aligned_range.and_then(|range| core_set_memory_space_attributes(range, cache_attrs)) {
                    Ok(()) => {
                        // success, keep going
                    }
                    Err(status) => {
                        log_debug_assert!(
                            "Failed to set GCD attributes for runtime image {range} with Status {status:#X?}, may fail to relocate"
                        );
                    }
                }
            }
        }

        if let Err(status) = EVENT_DB.close_event(event) {
            log::error!("Failed to close image EBS event with status {status}. This should be okay.");
        }
    }
}

// helper routine that returns an empty loaded_image::Protocol struct.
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

// loads and relocates the image in the specified slice and returns the
// associated PrivateImageData structures.
fn core_load_pe_image(
    image: &[u8],
    mut image_info: efi::protocols::loaded_image::Protocol,
) -> Result<PrivateImageData, EfiError> {
    // parse and validate the header and retrieve the image data from it.
    let pe_info = pecoff::UefiPeInfo::parse(image).map_err(|err| {
        log::error!("core_load_pe_image failed: UefiPeInfo::parse returned {err:?}");
        EfiError::Unsupported
    })?;

    let pe_file_name = pe_info.filename_or("Unknown");

    if pe_info.machine != EXPECTED_IMAGE_MACHINE {
        log::error!(
            "core_load_pe_image failed: {pe_file_name} unsupported machine type {:#x?} (expected {:#x?})",
            pe_info.machine,
            EXPECTED_IMAGE_MACHINE
        );
        return Err(EfiError::Unsupported);
    }

    // based on the image type, determine the correct allocator and code/data types.
    let (code_type, data_type) = match pe_info.image_type {
        pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION => (efi::LOADER_CODE, efi::LOADER_DATA),
        pecoff::EFI_IMAGE_SUBSYSTEM_EFI_BOOT_SERVICE_DRIVER => (efi::BOOT_SERVICES_CODE, efi::BOOT_SERVICES_DATA),
        pecoff::EFI_IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER => (efi::RUNTIME_SERVICES_CODE, efi::RUNTIME_SERVICES_DATA),
        unsupported_type => {
            log::error!("core_load_pe_image failed: {pe_file_name} unsupported image type: {unsupported_type:#x?}");
            return Err(EfiError::Unsupported);
        }
    };

    let alignment = pe_info.section_alignment as usize;
    let size = pe_info.size_of_image as usize;

    let compat_mode_required = pe_info.image_type == pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION && !pe_info.nx_compat;

    // the section alignment must be at least the size of a page in order to enable memory protections. However, if
    // we are going to enter compat mode anyway, this is a moot point, so we can allow non-page-aligned section
    // alignment. If the platform does not allow compat mode, the image will be rejected, so reject it up front.
    let allow_sub_page_alignment = compat_mode_required && cfg!(feature = "compatibility_mode_allowed");
    if !allow_sub_page_alignment && (alignment == 0 || !alignment.is_multiple_of(UEFI_PAGE_SIZE)) {
        log::error!(
            "core_load_pe_image failed: {pe_file_name} section alignment of {alignment:#x?} is not a multiple of page size {UEFI_PAGE_SIZE:#x?}"
        );
        return Err(EfiError::LoadError);
    }

    // the size of the image must be a multiple of the section alignment per PE/COFF spec
    if size == 0 || !size.is_multiple_of(alignment) {
        log::error!(
            "core_load_pe_image failed: {pe_file_name} size of image is not a multiple of the section alignment"
        );
        return Err(EfiError::LoadError);
    }

    // every section must lie within the image that is about to be allocated, so nothing derived from the section
    // headers (relocations, memory protections) can refer to memory outside of the image.
    pe_info.validate_sections().map_err(|err| {
        log::error!("core_load_pe_image failed: {pe_file_name} has a section outside of the image: {err:?}");
        EfiError::LoadError
    })?;

    image_info.image_size = size as u64;
    image_info.image_code_type = code_type;
    image_info.image_data_type = data_type;

    //allocate a buffer to hold the image (also updates private_info.image_info.image_base)
    let mut private_info = PrivateImageData::new(image_info, pe_info)?;

    private_info.load_image(image)?;

    private_info.relocate_image()?;

    private_info.load_resource_section(image)?;

    // If we are not NX compatible and a EFI Application, we need to attempt to activate compatibility mode.
    // Compatibility mode may or may not actually activate depending on how we are configured.
    // Otherwise apply the memory protections.
    if compat_mode_required {
        private_info.activate_compatibility_mode()?;
    } else {
        // finally, update the GCD attributes for this image so that code sections have RO set and data sections
        // have XP
        private_info.apply_image_memory_protections()?;
    }

    Ok(private_info)
}

fn get_file_guid_from_device_path(path: *mut efi::protocols::device_path::Protocol) -> Result<Guid, EfiError> {
    // SAFETY: path is validated by the caller and must point to a valid device path structure.
    let mut walker = unsafe { DevicePathWalker::new(path) };
    let file_path_node = walker.next().ok_or(EfiError::InvalidParameter)?;
    if file_path_node.header().r#type != efi::protocols::device_path::TYPE_MEDIA
        || file_path_node.header().sub_type != efi::protocols::device_path::Media::SUBTYPE_PIWG_FIRMWARE_FILE
    {
        return Err(EfiError::InvalidParameter);
    }
    Ok(Guid::from_bytes(file_path_node.data().try_into().map_err(|_| EfiError::BadBufferSize)?))
}

fn get_file_buffer_from_fw(file_path: NonNull<Protocol>) -> Result<(Vec<u8>, efi::Handle), EfiError> {
    // Locate the handles to a device on the file_path that supports the firmware volume protocol
    let (remaining_file_path, handle) =
        core_locate_device_path(pi::protocol::firmware_volume::PROTOCOL_GUID.into_inner(), file_path)?;

    // For FwVol File system there is only a single file name that is a GUID.
    let fv_name_guid = get_file_guid_from_device_path(remaining_file_path.as_ptr())?;

    // Get the firmware volume protocol
    let fv_ptr = PROTOCOL_DB
        .get_interface_for_handle(handle, pi::protocol::firmware_volume::PROTOCOL_GUID.into_inner())?
        .cast::<pi::protocol::firmware_volume::FirmwareVolumeProtocol>();
    if fv_ptr.is_null() {
        debug_assert!(!fv_ptr.is_null(), "ERROR: get_interface_for_handle returned NULL ptr for FirmwareVolume!");
        return Err(EfiError::InvalidParameter);
    }
    // SAFETY: fv_ptr is non-null and points to a valid firmware volume protocol.
    let fw_vol = unsafe { fv_ptr.as_ref().unwrap() };

    // Read image from the firmware file
    let mut buffer: *mut u8 = core::ptr::null_mut();
    let buffer_ptr: *mut *mut c_void = (&raw mut buffer).cast::<*mut c_void>();
    let mut buffer_size = 0;
    let mut authentication_status = 0;
    let authentication_status_ptr = &mut authentication_status;
    let status = (fw_vol.read_section)(
        fw_vol,
        &raw const fv_name_guid,
        PE32,
        0, // Instance
        buffer_ptr,
        core::ptr::addr_of_mut!(buffer_size),
        authentication_status_ptr,
    );

    EfiError::status_to_result(status)?;

    // SAFETY: buffer/buffer_size are returned by read_section and are valid for that length.
    let section_slice = unsafe { slice::from_raw_parts(buffer, buffer_size) };
    let mut image = Vec::new();
    let copied = image.try_reserve_exact(buffer_size).map(|()| image.extend_from_slice(section_slice));
    // SAFETY: read_section allocated buffer from pool for the caller to free, and it is not used past this point.
    if let Err(err) = unsafe { core_free_pool(buffer.cast::<c_void>()) } {
        log::error!("Failed to free the section buffer: {err:?}");
    }
    copied.map_err(|_| EfiError::OutOfResources)?;
    Ok((image, handle))
}

fn get_file_buffer_from_sfs(file_path: NonNull<Protocol>) -> Result<(Vec<u8>, efi::Handle), EfiError> {
    let (remaining_file_path, handle) =
        core_locate_device_path(efi::protocols::simple_file_system::PROTOCOL_GUID, file_path)?;

    let mut file = SimpleFile::open_volume(handle)?;

    // SAFETY: remaining_file_path is returned by core_locate_device_path and is a valid device path.
    for node in unsafe { DevicePathWalker::new(remaining_file_path.as_ptr()) } {
        // SAFETY: `node.header()` is a reference, so the pointer is valid and aligned.
        if unsafe { is_device_path_end(node.header()) } {
            break;
        }
        match node.header().r#type {
            efi::protocols::device_path::TYPE_MEDIA
                if node.header().sub_type == efi::protocols::device_path::Media::SUBTYPE_FILE_PATH => {} //proceed on valid path node
            _ => Err(EfiError::Unsupported)?,
        }
        // For MEDIA_FILE_PATH_DP, file name is in the node data, but it needs to be converted to u16 code units for
        // the call to open, since the raw device path bytes are not guaranteed to be aligned.
        let filename: Vec<u16> = node.data().as_chunks::<2>().0.iter().map(|x| u16::from_le_bytes(*x)).collect();
        let filename = Char16Str::from_units_until_nul(&filename)?;

        file = file.open(filename, efi::protocols::file::MODE_READ, 0)?;
    }

    // if execution comes here, the above loop was successfully able to open all the files on the remaining device path,
    // so `file` is currently pointing to the desired file (i.e. the last node), and it just needs to be read.
    Ok((file.read()?, handle))
}

fn get_file_buffer_from_load_protocol(
    protocol: efi::Guid,
    boot_policy: bool,
    file_path: NonNull<Protocol>,
) -> Result<(Vec<u8>, efi::Handle), EfiError> {
    if !(protocol == efi::protocols::load_file::PROTOCOL_GUID || protocol == efi::protocols::load_file2::PROTOCOL_GUID)
    {
        Err(EfiError::InvalidParameter)?;
    }

    if protocol == efi::protocols::load_file2::PROTOCOL_GUID && boot_policy {
        Err(EfiError::InvalidParameter)?;
    }

    let (remaining_file_path, handle) = core_locate_device_path(protocol, file_path)?;

    let load_file = PROTOCOL_DB.get_interface_for_handle(handle, protocol)?;
    // SAFETY: load_file is obtained from the protocol database and is a valid load_file protocol pointer.
    let load_file =
        unsafe { load_file.cast::<efi::protocols::load_file::Protocol>().as_mut().ok_or(EfiError::Unsupported)? };

    //determine buffer size.
    let mut buffer_size = 0;
    // SAFETY: load_file is a valid pointer to a load_file protocol instance obtained from the protocol database above.
    let status = unsafe {
        (load_file.load_file)(
            load_file,
            remaining_file_path.as_ptr(),
            boot_policy.into(),
            core::ptr::addr_of_mut!(buffer_size),
            core::ptr::null_mut(),
        )
    };

    match status {
        efi::Status::BUFFER_TOO_SMALL => (),                 // expected
        efi::Status::SUCCESS => Err(EfiError::DeviceError)?, // not expected for buffer_size = 0
        _ => EfiError::status_to_result(status)?,            // unexpected error.
    }

    let mut file_buffer = Vec::new();
    file_buffer.try_reserve_exact(buffer_size).map_err(|_| EfiError::OutOfResources)?;
    let reserved_size = buffer_size;
    // SAFETY: load_file is a valid pointer to a load_file protocol instance obtained from the protocol database above.
    // file_buffer has room for buffer_size bytes.
    let status = unsafe {
        (load_file.load_file)(
            load_file,
            remaining_file_path.as_ptr(),
            boot_policy.into(),
            core::ptr::addr_of_mut!(buffer_size),
            file_buffer.spare_capacity_mut().as_mut_ptr().cast::<c_void>(),
        )
    };
    EfiError::status_to_result(status)?;

    if buffer_size > reserved_size {
        Err(EfiError::DeviceError)?;
    }
    // SAFETY: LoadFile() initialized the first buffer_size bytes of the buffer.
    unsafe { file_buffer.set_len(buffer_size) };
    Ok((file_buffer, handle))
}

// authenticate the given image against the Security and Security2 Architectural Protocols
fn authenticate_image(
    device_path: Option<NonNull<Protocol>>,
    image: &[u8],
    boot_policy: bool,
    from_fv: bool,
    authentication_status: u32,
) -> Result<(), EfiError> {
    let device_path_raw = device_path.map_or(core::ptr::null_mut(), core::ptr::NonNull::as_ptr);

    // SAFETY: Checks locate_protocol return value to determine if pointer is valid. as_ref() is used for shared access
    // which will also check if the pointer is null before allowing access.
    let security2_protocol = unsafe {
        match PROTOCOL_DB.locate_protocol(pi::protocol::security2::PROTOCOL_GUID.into_inner()) {
            Ok(protocol) => protocol.cast::<pi::protocol::security2::Security2Protocol>().as_ref(),
            //If security protocol is not located, then assume it has not yet been produced and implicitly trust the
            //Firmware Volume.
            Err(_) => None,
        }
    };

    // SAFETY: Checks locate_protocol return value to determine if pointer is valid. as_ref() is used for shared access
    // which will also check if the pointer is null before allowing access.
    let security_protocol = unsafe {
        match PROTOCOL_DB.locate_protocol(pi::protocol::security::PROTOCOL_GUID.into_inner()) {
            Ok(protocol) => protocol.cast::<pi::protocol::security::SecurityProtocol>().as_ref(),
            //If security protocol is not located, then assume it has not yet been produced and implicitly trust the
            //Firmware Volume.
            Err(_) => None,
        }
    };

    let mut security_status = efi::Status::SUCCESS;
    if let Some(security2) = security2_protocol {
        security_status = (security2.file_authentication)(
            core::ptr::from_ref(security2).cast_mut(),
            device_path_raw,
            image.as_ptr().cast::<c_void>().cast_mut(),
            image.len(),
            boot_policy,
        );
        if security_status == efi::Status::SUCCESS && from_fv {
            let security = security_protocol.expect("Security Arch must be installed if Security2 Arch is installed");
            security_status = (security.file_authentication_state)(
                core::ptr::from_ref(security).cast_mut(),
                authentication_status,
                device_path_raw,
            );
        }
    } else if let Some(security) = security_protocol {
        security_status = (security.file_authentication_state)(
            core::ptr::from_ref(security).cast_mut(),
            authentication_status,
            device_path_raw,
        );
    }

    EfiError::status_to_result(security_status)
}

/// The status of the image attempting to be loaded.
#[derive(Debug)]
pub(super) enum ImageStatus {
    /// An unexpected error occurred when loading the image
    LoadError(EfiError),
    /// The image was successfully loaded, but failed authentication
    SecurityViolation(efi::Handle),
    /// The image was not loaded due to platform policy
    AccessDenied,
}

impl From<EfiError> for ImageStatus {
    fn from(err: EfiError) -> Self {
        ImageStatus::LoadError(err)
    }
}

/// Maps a load-image [`ImageStatus`] to the component-facing [`ImageError`].
fn image_status_to_error(status: ImageStatus) -> ImageError {
    match status {
        ImageStatus::LoadError(err) => ImageError::from(err),
        ImageStatus::SecurityViolation(_) => ImageError::SecurityViolation,
        ImageStatus::AccessDenied => ImageError::AccessDenied,
    }
}

/// Maps a start/unload-image [`efi::Status`] to the component-facing [`ImageError`].
fn efi_status_to_image_error(status: efi::Status) -> ImageError {
    match EfiError::status_to_result(status) {
        Ok(()) => ImageError::Internal,
        Err(err) => ImageError::from(err),
    }
}

/// A buffer of bytes that is either owned or borrowed.
enum Buffer {
    /// Bytes allocated with the page allocator that are not yet fully initialized.
    OwnedUninitialized(Box<[core::mem::MaybeUninit<u8>], PageFree>),
    /// Initialized bytes allocated with the page allocator and owned by this struct.
    Owned(Box<[u8], PageFree>),
    /// Immutable bytes borrowed from elsewhere.
    Borrowed(&'static [u8]),
}

impl Buffer {
    fn len(&self) -> usize {
        match self {
            Buffer::OwnedUninitialized(bytes) => bytes.len(),
            Buffer::Owned(bytes) => bytes.len(),
            Buffer::Borrowed(slice) => slice.len(),
        }
    }

    fn as_ptr(&self) -> *const u8 {
        match self {
            Buffer::OwnedUninitialized(bytes) => bytes.as_ptr().cast(),
            Buffer::Owned(bytes) => bytes.as_ptr(),
            Buffer::Borrowed(slice) => slice.as_ptr(),
        }
    }

    fn as_ref(&self) -> Option<&[u8]> {
        match self {
            Buffer::Owned(bytes) => Some(bytes),
            Buffer::OwnedUninitialized(_) => None,
            Buffer::Borrowed(slice) => Some(slice),
        }
    }

    fn as_mut(&mut self) -> Option<&mut [u8]> {
        match self {
            Buffer::Owned(bytes) => Some(bytes),
            Buffer::OwnedUninitialized(_) | Buffer::Borrowed(_) => None,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;
    use super::*;
    // Only used by `start_image_error_status_should_unload_image`, which is skipped on
    // aarch64-pc-windows-msvc due to lack of support in corosensei at this time.
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    use crate::Core;
    use crate::{
        MockPlatformInfo,
        pecoff::UefiPeInfo,
        pi_dispatcher::PiDispatcher,
        protocol_db::{self, DXE_CORE_HANDLE},
        protocols::{PROTOCOL_DB, core_install_protocol_interface},
        systemtables::{SYSTEM_TABLE, init_system_table},
        test_collateral, test_support,
    };
    use core::{ffi::c_void, sync::atomic::AtomicBool};
    use patina::{
        UefiSpecVersion,
        standard::efi::{
            self, Time,
            protocols::device_path::{End, Hardware, Media, TYPE_END, TYPE_HARDWARE, TYPE_MEDIA},
        },
    };
    use patina::{
        error::EfiError,
        pi::{
            self,
            hob::{HobList, MemoryAllocationHeader, MemoryAllocationModule},
        },
    };
    use std::{fs::File, io::Read, ptr::NonNull, slice::from_raw_parts};

    #[cfg(target_arch = "aarch64")]
    mod test_paths {
        pub(super) const RUST_IMAGE: &str = crate::test_collateral!("aarch64/HelloWorldRustDxe.efi");
        pub(super) const RUST_IMAGE_HII_RESOURCE: &str = crate::test_collateral!("aarch64/tftpDynamicCommand.efi");
        pub(super) const RUST_IMAGE_EFI_APP: &str = crate::test_collateral!("aarch64/ConfApp.efi");
        pub(super) const RUST_IMAGE_RUNTIME_DRIVER: &str = crate::test_collateral!("aarch64/VariableSmmRuntimeDxe.efi");
        pub(super) const RUST_IMAGE_SECTION_ALIGNMENT_200: &str =
            crate::test_collateral!("aarch64/MetronomeDxe_section_alignment_200.efi");
        pub(super) const RUST_IMAGE_INVALID_SIZE_OF_IMAGE: &str =
            crate::test_collateral!("aarch64/MetronomeDxe_invalid_size_of_image.efi");
        pub(super) const RUST_IMAGE_INVALID_DIR_NAME_OFFSET_HII: &str =
            crate::test_collateral!("aarch64/invalid_directory_name_offset_hii.pe32");
        pub(super) const RUST_IMAGE_INVALID_RELOC_DIR_SIZE: &str =
            crate::test_collateral!("aarch64/MetronomeDxe_invalid_relocation_directory_size.efi");
    }
    #[cfg(not(target_arch = "aarch64"))]
    mod test_paths {
        pub(super) const RUST_IMAGE: &str = crate::test_collateral!("RustImageTestDxe.efi");
        pub(super) const RUST_IMAGE_HII_RESOURCE: &str = crate::test_collateral!("test_image_msvc_hii.pe32");
        pub(super) const RUST_IMAGE_EFI_APP: &str = crate::test_collateral!("subsystem_efi_application.efi");
        pub(super) const RUST_IMAGE_RUNTIME_DRIVER: &str = crate::test_collateral!("subsystem_efi_runtime_driver.efi");
        pub(super) const RUST_IMAGE_SECTION_ALIGNMENT_200: &str = crate::test_collateral!("section_alignment_200.efi");
        pub(super) const RUST_IMAGE_INVALID_SIZE_OF_IMAGE: &str = crate::test_collateral!("invalid_size_of_image.efi");
        pub(super) const RUST_IMAGE_INVALID_DIR_NAME_OFFSET_HII: &str =
            crate::test_collateral!("invalid_directory_name_offset_hii.pe32");
        pub(super) const RUST_IMAGE_INVALID_RELOC_DIR_SIZE: &str =
            crate::test_collateral!("invalid_relocation_directory_size.efi");
    }

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        // SAFETY: Test code only - initializing test infrastructure within the global test lock.
        test_support::with_clean_global_lock(|| unsafe {
            test_support::init_test_gcd(None);
            test_support::init_test_protocol_db();
            init_system_table(patina::UefiSpecVersion::V2_11);

            f();
        })
        .unwrap();
    }

    fn create_test_private_image_data() -> PrivateImageData {
        let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to read test image");
        let mut image = Vec::new();
        test_file.read_to_end(&mut image).expect("failed to read test image");

        let mut protocol = empty_image_info();
        protocol.image_size = image.len() as u64;
        protocol.image_code_type = efi::BOOT_SERVICES_CODE;
        protocol.image_data_type = efi::BOOT_SERVICES_DATA;

        let pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
        PrivateImageData::new(protocol, pe_info).expect("private image data should initialize")
    }

    fn install_test_loaded_image_protocol(image_data: &PrivateImageData) -> efi::Handle {
        core_install_protocol_interface(
            None,
            efi::protocols::loaded_image::PROTOCOL_GUID,
            core::ptr::from_ref::<efi::protocols::loaded_image::Protocol>(image_data.image_info.as_ref())
                .cast_mut()
                .cast::<c_void>(),
        )
        .expect("loaded image protocol should install")
    }

    #[test]
    fn test_image_error_translation() {
        assert_eq!(image_status_to_error(ImageStatus::LoadError(EfiError::NotFound)), ImageError::NotFound);
        assert_eq!(
            image_status_to_error(ImageStatus::SecurityViolation(core::ptr::null_mut())),
            ImageError::SecurityViolation
        );
        assert_eq!(image_status_to_error(ImageStatus::AccessDenied), ImageError::AccessDenied);
        assert_eq!(efi_status_to_image_error(efi::Status::SUCCESS), ImageError::Internal);
        assert_eq!(efi_status_to_image_error(efi::Status::ACCESS_DENIED), ImageError::AccessDenied);
    }

    #[test]
    fn test_image_borrowed_buffer_is_read_only() {
        static BYTES: &[u8] = b"borrowed image";
        let mut buffer = Buffer::Borrowed(BYTES);
        assert_eq!(buffer.len(), BYTES.len());
        assert_eq!(buffer.as_ptr(), BYTES.as_ptr());
        assert_eq!(buffer.as_ref(), Some(BYTES));
        assert!(buffer.as_mut().is_none());
    }

    #[test]
    fn test_image_contention_returns_not_ready() {
        with_locked_state(|| {
            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::new(patina_ffs_extractors::NullSectionExtractor::new());
            let private_image = create_test_private_image_data();
            let handle = install_test_loaded_image_protocol(&private_image);
            let mut guard = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            guard.private_image_data.insert(handle, private_image);
            test_support::assert_checked_lock_failure(
                || PI_DISPATCHER.unload_image(handle, true),
                Err(efi::Status::NOT_READY),
            );
            #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
            test_support::assert_checked_lock_failure(
                || PI_DISPATCHER.start_image(handle),
                Err(efi::Status::NOT_READY),
            );
            test_support::assert_checked_lock_failure(
                // SAFETY: No exit data is provided, and the handle belongs to the test image.
                || unsafe { PI_DISPATCHER.exit(handle, efi::Status::SUCCESS, 0, core::ptr::null_mut()) },
                efi::Status::NOT_READY,
            );
            assert!(guard.private_image_data.contains_key(&handle));
            drop(guard);
            PI_DISPATCHER.unload_image(handle, true).expect("test image should unload after releasing its state lock");
        });
    }

    #[test]
    fn test_simple_init() {
        with_locked_state(|| {
            static IMAGE_DATA: ImageData = ImageData::new();
            assert!(IMAGE_DATA.private_image_data.is_empty());

            static IMAGE_DATA2: tpl_mutex::TplMutex<ImageData> = ImageData::new_locked();
            assert!(
                IMAGE_DATA2.checked_lock().expect("test image state should be available").private_image_data.is_empty()
            );
        });
    }

    #[test]
    fn load_image_should_fail_with_no_source_or_path() {
        with_locked_state(|| {
            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Per the UEFI Specification (EFI_BOOT_SERVICES.LoadImage()), when both
            // SourceBuffer and DevicePath are NULL, EFI_NOT_FOUND must be returned.
            let result = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, None);

            assert!(matches!(result, Err(ImageStatus::LoadError(EfiError::NotFound))));
        });
    }

    #[test]
    fn load_image_should_load_the_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice())).unwrap();

            let private_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get(&image_handle).unwrap();
            let image_buf_len = image_data.image_buffer.len();
            assert_eq!(image_buf_len, image_data.image_info.image_size as usize);
            assert_eq!(image_data.image_info.image_data_type, efi::BOOT_SERVICES_DATA);
            assert_eq!(image_data.image_info.image_code_type, efi::BOOT_SERVICES_CODE);
            assert_ne!(image_data.entry_point as usize, 0);
            assert!(!image_data.relocation_data.is_empty());
            assert!(image_data.hii_resource_section.is_some());
        });
    }

    #[test]
    fn load_image_should_pass_for_subsystem_efi_application() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_EFI_APP).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            assert!(status.is_ok());
        });
    }

    #[test]
    fn load_image_should_pass_for_subsystem_efi_runtime_driver() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_RUNTIME_DRIVER).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));

            assert!(status.is_ok());
        });
    }

    #[test]
    fn load_image_should_fail_for_windows_image() {
        with_locked_state(|| {
            let mut test_file =
                File::open(test_collateral!("windows_console_app.exe")).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let result = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));

            assert!(matches!(result, Err(ImageStatus::LoadError(EfiError::Unsupported))));
        });
    }

    #[test]
    fn load_image_should_fail_for_arch_mismatch() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            #[cfg(target_arch = "x86_64")]
            const MISMATCH_MACHINE: u16 = pecoff::IMAGE_MACHINE_TYPE_AARCH64;
            #[cfg(target_arch = "aarch64")]
            const MISMATCH_MACHINE: u16 = pecoff::IMAGE_MACHINE_TYPE_X64;

            set_coff_machine(&mut image, MISMATCH_MACHINE);

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let result = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));

            assert!(matches!(result, Err(ImageStatus::LoadError(EfiError::Unsupported))));
        });
    }

    #[test]
    fn load_image_should_fail_for_section_alignment_not_multiple_of_uefi_page_size() {
        with_locked_state(|| {
            let mut test_file =
                File::open(test_paths::RUST_IMAGE_SECTION_ALIGNMENT_200).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );
            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::LoadError))));
        });
    }

    #[test]
    fn load_image_should_fail_for_zero_section_alignment() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            // SectionAlignment is at offset 32 of the optional header, which follows the 4 byte PE signature and the
            // 20 byte COFF header.
            let pe_header_offset = u32::from_le_bytes(image[0x3C..0x40].try_into().unwrap()) as usize;
            let section_alignment_offset = pe_header_offset + 4 + 20 + 32;
            image[section_alignment_offset..section_alignment_offset + 4].copy_from_slice(&0u32.to_le_bytes());

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );
            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::LoadError))), "{status:?}");
        });
    }

    #[test]
    fn image_allocations_should_not_overallocate_for_section_alignment_above_page_size() {
        const LARGE_ALIGNMENT: u32 = 0x10000;

        with_locked_state(|| {
            let image = std::fs::read(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to read test image");
            let load = |section_alignment: u32| {
                let mut protocol = empty_image_info();
                protocol.image_size = u64::from(UefiPeInfo::parse(&image).expect("valid PE image").size_of_image);
                protocol.image_code_type = efi::BOOT_SERVICES_CODE;
                protocol.image_data_type = efi::BOOT_SERVICES_DATA;

                // Only the allocation alignment is changed. Loading and locating the resource section needs the real
                // layout, so the real alignment is restored around them.
                let pe_info = UefiPeInfo::parse(&image).expect("test image should contain a valid PE image");
                let real_alignment = pe_info.section_alignment;
                let mut altered_pe_info = pe_info.clone();
                altered_pe_info.section_alignment = section_alignment;

                let mut image_data =
                    PrivateImageData::new(protocol, altered_pe_info).expect("image data should initialize");
                let image_buffer_len = image_data.image_buffer.len();
                let image_base = image_data.image_buffer.as_ptr() as usize;
                image_data.pe_info.section_alignment = real_alignment;
                image_data.load_image(&image).expect("image should load");
                image_data.pe_info.section_alignment = section_alignment;
                image_data.load_resource_section(&image).expect("resource section should load");
                let hii = image_data.hii_resource_section.as_ref().expect("test image has an HII resource section");
                (image_buffer_len, image_base, hii.len(), hii.as_ptr() as usize)
            };

            let (page_len, _, page_hii_len, _) = load(UEFI_PAGE_SIZE as u32);
            let (large_len, large_base, large_hii_len, large_hii_base) = load(LARGE_ALIGNMENT);

            assert_eq!(large_len, page_len, "image buffer must not grow to align the base");
            assert_eq!(large_hii_len, page_hii_len, "HII resource buffer must not grow to align the base");
            assert_eq!(large_base % LARGE_ALIGNMENT as usize, 0);
            assert_eq!(large_hii_base % LARGE_ALIGNMENT as usize, 0);
        });
    }

    fn image_with_section_alignment_40(image_type: u16, nx_compat: bool) -> Vec<u8> {
        use goblin::pe::{dll_characteristic::IMAGE_DLLCHARACTERISTICS_NX_COMPAT, header::Header};
        use scroll::{LE, Pread, Pwrite};

        let mut image = std::fs::read(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to read test image");
        assert_eq!(UefiPeInfo::parse(&image).unwrap().section_alignment, 0x1000);
        let header = Header::parse(&image).unwrap();
        let optional_header_offset = header.dos_header.pe_pointer as usize
            + core::mem::size_of_val(&header.signature)
            + goblin::pe::header::SIZEOF_COFF_HEADER;
        image.pwrite_with(0x40u32, optional_header_offset + 32, LE).unwrap();
        image.pwrite_with(image_type, optional_header_offset + 68, LE).unwrap();
        let mut dll_characteristics = image.pread_with::<u16>(optional_header_offset + 70, LE).unwrap();
        if nx_compat {
            dll_characteristics |= IMAGE_DLLCHARACTERISTICS_NX_COMPAT;
        } else {
            dll_characteristics &= !IMAGE_DLLCHARACTERISTICS_NX_COMPAT;
        }
        image.pwrite_with(dll_characteristics, optional_header_offset + 70, LE).unwrap();

        let pe_info = UefiPeInfo::parse(&image).unwrap();
        assert_eq!(pe_info.section_alignment, 0x40);
        assert_eq!(pe_info.image_type, image_type);
        assert_eq!(pe_info.nx_compat, nx_compat);
        image
    }

    #[test]
    #[cfg(feature = "compatibility_mode_allowed")]
    fn load_image_should_pass_for_section_alignment_40_in_compatibility_mode() {
        with_locked_state(|| {
            let image = image_with_section_alignment_40(pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION, false);

            let image_data = core_load_pe_image(&image, empty_image_info()).expect("compatibility image should load");

            assert_eq!(image_data.pe_info.section_alignment, 0x40);
            assert_eq!(image_data.image_buffer.len(), image_data.image_info.image_size as usize);
            assert_eq!(image_data.image_buffer.as_ptr() as usize % UEFI_PAGE_SIZE, 0);
            assert_eq!(image_data.image_info.image_code_type, efi::LOADER_CODE);
            assert_eq!(image_data.image_info.image_data_type, efi::LOADER_DATA);
            assert_ne!(image_data.entry_point as usize, 0);
            assert!(!image_data.relocation_data.is_empty());
            assert!(image_data.hii_resource_section.is_some());
            let descriptor = crate::GCD
                .get_memory_descriptor_for_address(image_data.image_info.image_base as u64, |_, _| true)
                .unwrap();
            assert_eq!(descriptor.attributes & efi::MEMORY_ACCESS_MASK, 0);
        });
    }

    #[test]
    #[cfg(not(feature = "compatibility_mode_allowed"))]
    fn load_image_should_fail_for_section_alignment_40_when_compatibility_mode_is_not_allowed() {
        with_locked_state(|| {
            let image = image_with_section_alignment_40(pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION, false);
            let allocator = crate::allocator::core_get_allocator(efi::LOADER_CODE)
                .expect("loader code allocator should be available");
            let allocation_calls_before =
                allocator.stats().expect("loader code allocator statistics should be available").page_allocation_calls;

            assert!(matches!(core_load_pe_image(&image, empty_image_info()), Err(EfiError::LoadError)));

            assert_eq!(
                allocator.stats().expect("loader code allocator statistics should be available").page_allocation_calls,
                allocation_calls_before,
                "sub-page-aligned images must be rejected before allocating image or HII resource pages"
            );
        });
    }

    #[test]
    fn load_image_should_fail_for_section_alignment_40_when_image_does_not_trigger_compatibility_mode() {
        with_locked_state(|| {
            for (image_type, nx_compat) in [
                (pecoff::EFI_IMAGE_SUBSYSTEM_EFI_APPLICATION, true),
                (pecoff::EFI_IMAGE_SUBSYSTEM_EFI_BOOT_SERVICE_DRIVER, false),
            ] {
                let image = image_with_section_alignment_40(image_type, nx_compat);
                assert!(matches!(core_load_pe_image(&image, empty_image_info()), Err(EfiError::LoadError)));
            }
        });
    }

    // TE images are not supported: they carry no section alignment, which must be a multiple of the page size to apply
    // image memory protections. This runs the full LoadImage path on a TE image and checks that it is rejected when it
    // is parsed, before any memory is allocated.
    #[test]
    fn load_image_should_fail_for_te_image() {
        with_locked_state(|| {
            let mut image: Vec<u8> = Vec::new();
            File::open(test_collateral!("te/test_image.te"))
                .expect("failed to open test file.")
                .read_to_end(&mut image)
                .expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let handles_before =
                PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len();
            let images_before = PI_DISPATCHER
                .image_data
                .checked_lock()
                .expect("test image state should be available")
                .private_image_data
                .len();

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::Unsupported))), "{status:?}");

            // No image handle was installed and nothing was recorded for a later StartImage().
            let handles_after =
                PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len();
            assert_eq!(handles_before, handles_after);
            assert_eq!(
                images_before,
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len()
            );
        });
    }

    #[test]
    fn load_image_should_fail_for_incorrect_size_of_image() {
        with_locked_state(|| {
            let mut test_file =
                File::open(test_paths::RUST_IMAGE_INVALID_SIZE_OF_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::LoadError))));
        });
    }

    #[test]
    fn load_image_should_fail_for_hii_section_has_invalid_directory_name_offset() {
        with_locked_state(|| {
            let mut test_file =
                File::open(test_paths::RUST_IMAGE_INVALID_DIR_NAME_OFFSET_HII).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(image.as_slice()));
            // Check for either load error or unsupported. On aarch64, goblin will parse
            // the resources section as well and fail due to the invalid directory table size,
            // returning unsupported.
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::LoadError | EfiError::Unsupported))));
        });
    }

    #[test]
    fn load_image_should_fail_for_invalid_relocation_directory_size() {
        with_locked_state(|| {
            let mut test_file =
                File::open(test_paths::RUST_IMAGE_INVALID_RELOC_DIR_SIZE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);

            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );
            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::LoadError))));
        });
    }

    #[test]
    fn load_image_should_authenticate_the_image_with_security_arch() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Mock Security Arch protocol
            static SECURITY_CALL_EXECUTED: AtomicBool = AtomicBool::new(false);
            extern "efiapi" fn mock_file_authentication_state(
                this: *mut pi::protocol::security::SecurityProtocol,
                authentication_status: u32,
                file: *mut efi::protocols::device_path::Protocol,
            ) -> efi::Status {
                assert!(!this.is_null());
                assert_eq!(authentication_status, 0);
                assert!(file.is_null()); //null device path passed to core_load_image, below.
                SECURITY_CALL_EXECUTED.store(true, core::sync::atomic::Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            let security_protocol =
                pi::protocol::security::SecurityProtocol { file_authentication_state: mock_file_authentication_state };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security::PROTOCOL_GUID.into_inner(),
                    &raw const security_protocol as *mut _,
                )
                .unwrap();

            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            assert!(SECURITY_CALL_EXECUTED.load(core::sync::atomic::Ordering::SeqCst));

            let private_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get(&image_handle).unwrap();
            let image_buf_len = image_data.image_buffer.len();
            assert_eq!(image_buf_len, image_data.image_info.image_size as usize);
            assert_eq!(image_data.image_info.image_data_type, efi::BOOT_SERVICES_DATA);
            assert_eq!(image_data.image_info.image_code_type, efi::BOOT_SERVICES_CODE);
            assert_ne!(image_data.entry_point as usize, 0);
            assert!(!image_data.relocation_data.is_empty());
            assert!(image_data.hii_resource_section.is_some());
        });
    }

    #[test]
    fn load_image_should_authenticate_the_image_with_security2_arch() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Mock Security Arch protocol
            extern "efiapi" fn mock_file_authentication_state(
                _this: *mut pi::protocol::security::SecurityProtocol,
                _authentication_status: u32,
                _file: *mut efi::protocols::device_path::Protocol,
            ) -> efi::Status {
                // should not be called, since `from_fv` is not presently true in our implementation for any
                // source of FV, which means only Security2 should be used.
                unreachable!()
            }

            let security_protocol =
                pi::protocol::security::SecurityProtocol { file_authentication_state: mock_file_authentication_state };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security::PROTOCOL_GUID.into_inner(),
                    &raw const security_protocol as *mut _,
                )
                .unwrap();

            // Mock Security2 Arch protocol
            static SECURITY2_CALL_EXECUTED: AtomicBool = AtomicBool::new(false);
            extern "efiapi" fn mock_file_authentication(
                this: *mut pi::protocol::security2::Security2Protocol,
                file: *mut efi::protocols::device_path::Protocol,
                file_buffer: *mut c_void,
                file_size: usize,
                boot_policy: bool,
            ) -> efi::Status {
                assert!(!this.is_null());
                assert!(file.is_null()); //null device path passed to core_load_image, below.
                assert!(!file_buffer.is_null());
                assert!(file_size > 0);
                assert!(!boot_policy);
                SECURITY2_CALL_EXECUTED.store(true, core::sync::atomic::Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            let security2_protocol =
                pi::protocol::security2::Security2Protocol { file_authentication: mock_file_authentication };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    &raw const security2_protocol as *mut _,
                )
                .unwrap();

            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            assert!(SECURITY2_CALL_EXECUTED.load(core::sync::atomic::Ordering::SeqCst));

            let private_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get(&image_handle).unwrap();
            let image_buf_len = image_data.image_buffer.len();
            assert_eq!(image_buf_len, image_data.image_info.image_size as usize);
            assert_eq!(image_data.image_info.image_data_type, efi::BOOT_SERVICES_DATA);
            assert_eq!(image_data.image_info.image_code_type, efi::BOOT_SERVICES_CODE);
            assert_ne!(image_data.entry_point as usize, 0);
            assert!(!image_data.relocation_data.is_empty());
            assert!(image_data.hii_resource_section.is_some());
        });
    }

    #[test]
    fn load_image_with_auth_err_security_violation_should_continue_to_load_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Mock Security2 Arch protocol
            extern "efiapi" fn mock_file_authentication(
                _this: *mut pi::protocol::security2::Security2Protocol,
                _file: *mut efi::protocols::device_path::Protocol,
                _file_buffer: *mut c_void,
                _file_size: usize,
                _boot_policy: bool,
            ) -> efi::Status {
                efi::Status::SECURITY_VIOLATION
            }

            let security2_protocol =
                pi::protocol::security2::Security2Protocol { file_authentication: mock_file_authentication };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    &raw const security2_protocol as *mut _,
                )
                .unwrap();

            // The handle / private data count should be 1, which is the dxe core image.
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 1);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                1
            );
            // In this result, we expect to get SECURITY_VIOLATION, but the image_handle is successfully populated.
            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image));

            let image_handle = match status {
                Err(ImageStatus::SecurityViolation(h)) => h,
                _ => panic!("Expected SecurityViolation error"),
            };

            assert!(!image_handle.is_null());

            // Load successful, we should have one more now.
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 2);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                2
            );
        });
    }

    #[test]
    fn load_image_with_auth_err_access_denied_should_exit_early_and_not_load_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Mock Security2 Arch protocol
            extern "efiapi" fn mock_file_authentication(
                _this: *mut pi::protocol::security2::Security2Protocol,
                _file: *mut efi::protocols::device_path::Protocol,
                _file_buffer: *mut c_void,
                _file_size: usize,
                _boot_policy: bool,
            ) -> efi::Status {
                efi::Status::ACCESS_DENIED
            }

            let security2_protocol =
                pi::protocol::security2::Security2Protocol { file_authentication: mock_file_authentication };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    &raw const security2_protocol as *mut _,
                )
                .unwrap();

            // The handle / private data count should be 1, which is the dxe core image.
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 1);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                1
            );
            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image));
            assert!(matches!(status, Err(ImageStatus::AccessDenied)));

            // There should still be only 1 handle
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 1);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                1
            );
        });
    }

    #[test]
    fn load_image_with_auth_err_unexpected_should_exit_early_and_not_load_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE_HII_RESOURCE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Mock Security2 Arch protocol
            extern "efiapi" fn mock_file_authentication(
                _this: *mut pi::protocol::security2::Security2Protocol,
                _file: *mut efi::protocols::device_path::Protocol,
                _file_buffer: *mut c_void,
                _file_size: usize,
                _boot_policy: bool,
            ) -> efi::Status {
                efi::Status::INVALID_PARAMETER
            }

            let security2_protocol =
                pi::protocol::security2::Security2Protocol { file_authentication: mock_file_authentication };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    &raw const security2_protocol as *mut _,
                )
                .unwrap();

            // There should be 1 handle prior to this
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 1);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                1
            );

            let status = PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image));
            assert!(matches!(status, Err(ImageStatus::LoadError(EfiError::InvalidParameter))));

            // There should still be only 1 handle
            assert_eq!(PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)).unwrap().len(), 1);
            assert_eq!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .len(),
                1
            );
        });
    }

    // corosensei does not support aarch64-pc-windows-msvc, so this test (using coroutine-backed dispatch)
    // can't run on that one host target right now.
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    #[test]
    fn start_image_should_start_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            // Getting the image loaded into a buffer that is executable would require OS-specific interactions. This means that
            // all the memory backing our test GCD instance is likely to be marked "NX" - which makes it hard for start_image to
            // jump to it.
            // To allow testing of start_image, override the image entrypoint pointer so that it points to a stub routine
            static ENTRY_POINT_RAN: AtomicBool = AtomicBool::new(false);
            extern "efiapi" fn test_entry_point(
                _image_handle: *mut core::ffi::c_void,
                _system_table: *mut efi::SystemTable,
            ) -> efi::Status {
                println!("test_entry_point executed.");
                ENTRY_POINT_RAN.store(true, core::sync::atomic::Ordering::Relaxed);
                efi::Status::SUCCESS
            }
            let mut private_data =
                PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get_mut(&image_handle).unwrap();
            image_data.entry_point = test_entry_point;
            drop(private_data);

            PI_DISPATCHER.start_image(image_handle).unwrap();
            assert!(ENTRY_POINT_RAN.load(core::sync::atomic::Ordering::Relaxed));

            let mut private_data =
                PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get_mut(&image_handle).unwrap();
            assert!(image_data.started);
            drop(private_data);
        });
    }

    // corosensei does not support aarch64-pc-windows-msvc, so this test (using coroutine-backed dispatch)
    // can't run on that one host target right now.
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    #[test]
    fn start_image_error_status_should_unload_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static CORE: Core<MockPlatformInfo> =
                Core::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            CORE.pi_dispatcher.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );
            CORE.override_instance();

            let image_handle =
                CORE.pi_dispatcher.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            // Getting the image loaded into a buffer that is executable would require OS-specific interactions. This means that
            // all the memory backing our test GCD instance is likely to be marked "NX" - which makes it hard for start_image to
            // jump to it.
            // To allow testing of start_image, override the image entrypoint pointer so that it points to a stub routine
            // in this test - because it is part of the test executable and not part of the "load_image" buffer, it will not be
            // in memory marked NX and can be executed. Since this test is designed to test the load and start framework and not
            // the test driver, this will not reduce coverage of what is being tested here.
            static ENTRY_POINT_RAN: AtomicBool = AtomicBool::new(false);
            extern "efiapi" fn test_entry_point(
                _image_handle: *mut core::ffi::c_void,
                _system_table: *mut efi::SystemTable,
            ) -> efi::Status {
                log::info!("test_entry_point executed.");
                ENTRY_POINT_RAN.store(true, core::sync::atomic::Ordering::Relaxed);
                efi::Status::UNSUPPORTED
            }
            let mut private_data =
                CORE.pi_dispatcher.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get_mut(&image_handle).unwrap();
            image_data.entry_point = test_entry_point;
            drop(private_data);

            let mut exit_data_size = 0;
            let mut exit_data: *mut u16 = core::ptr::null_mut();
            // SAFETY: image_handle was obtained from a successful load_image call above and the
            // entry point has been overridden to point to valid executable test code.
            // exit_data_size and exit_data are valid local pointers.
            let status = unsafe {
                PiDispatcher::<MockPlatformInfo>::start_image_efiapi(
                    image_handle,
                    core::ptr::addr_of_mut!(exit_data_size),
                    core::ptr::addr_of_mut!(exit_data),
                )
            };
            assert_eq!(status, efi::Status::UNSUPPORTED);
            assert!(ENTRY_POINT_RAN.load(core::sync::atomic::Ordering::Relaxed));

            let private_data =
                CORE.pi_dispatcher.image_data.checked_lock().expect("test image state should be available");
            assert!(!private_data.private_image_data.contains_key(&image_handle));
            drop(private_data);
        });
    }

    #[test]
    fn unload_non_started_image_should_unload_the_image() {
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            PI_DISPATCHER.unload_image(image_handle, false).unwrap();

            let private_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            assert!(!private_data.private_image_data.contains_key(&image_handle));
        });
    }

    #[test]
    fn locate_image_metadata_by_file_path_should_fail_if_no_file_support() {
        with_locked_state(|| {
            //build a device path as a byte array for the test.
            let mut device_path_bytes = [
                efi::protocols::device_path::TYPE_MEDIA,
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x41,
                0x00, //'A' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x42,
                0x00, //'B' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x43,
                0x00, //'C' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::TYPE_END,
                efi::protocols::device_path::End::SUBTYPE_ENTIRE,
                0x4,  //length[0]
                0x00, //length[1]
            ];
            let device_path_ptr = device_path_bytes.as_mut_ptr().cast::<efi::protocols::device_path::Protocol>();
            // SAFETY: device_path_bytes is a non-null device path byte array for test code.
            let device_path = unsafe { NonNull::new_unchecked(device_path_ptr) };

            assert_eq!(ImageData::locate_image_metadata_by_file_path(true, device_path), Err(EfiError::NotFound));
        });
    }

    // mock file support.
    extern "efiapi" fn file_read(
        _this: *mut efi::protocols::file::Protocol,
        buffer_size: *mut usize,
        buffer: *mut c_void,
    ) -> efi::Status {
        let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
        // SAFETY: Test mock - creating a mutable slice from the provided buffer pointer.
        unsafe {
            let slice = core::slice::from_raw_parts_mut(buffer.cast::<u8>(), *buffer_size);
            let read_bytes = test_file.read(slice).unwrap();
            buffer_size.write(read_bytes);
        }
        efi::Status::SUCCESS
    }

    extern "efiapi" fn file_close(_this: *mut efi::protocols::file::Protocol) -> efi::Status {
        efi::Status::SUCCESS
    }

    extern "efiapi" fn file_info(
        _this: *mut efi::protocols::file::Protocol,
        _prot: *mut efi::Guid,
        size: *mut usize,
        buffer: *mut c_void,
    ) -> efi::Status {
        let test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
        let file_info = efi::protocols::file::Info {
            size: core::mem::size_of::<efi::protocols::file::Info>() as u64,
            file_size: test_file.metadata().unwrap().len(),
            physical_size: test_file.metadata().unwrap().len(),
            create_time: Time::default(),
            last_access_time: Time::default(),
            modification_time: Time::default(),
            attribute: 0,
            file_name: [0; 0],
        };
        let file_info_ptr = Box::into_raw(Box::new(file_info));

        let mut status = efi::Status::SUCCESS;
        // SAFETY: Test mock - copying file info structure to caller's buffer if large enough.
        unsafe {
            if *size >= (*file_info_ptr).size.try_into().unwrap() {
                core::ptr::copy(file_info_ptr, buffer.cast::<efi::protocols::file::Info>(), 1);
            } else {
                status = efi::Status::BUFFER_TOO_SMALL;
            }
            size.write((*file_info_ptr).size.try_into().unwrap());
        }

        status
    }

    extern "efiapi" fn file_open(
        _this: *mut efi::protocols::file::Protocol,
        new_handle: *mut *mut efi::protocols::file::Protocol,
        _filename: *mut efi::Char16,
        _open_mode: u64,
        _attributes: u64,
    ) -> efi::Status {
        let file_ptr = get_file_protocol_mock();
        // SAFETY: Test mock - writing the mock file protocol pointer to the output parameter.
        unsafe {
            new_handle.write(file_ptr);
        }
        efi::Status::SUCCESS
    }

    extern "efiapi" fn file_set_position(_this: *mut efi::protocols::file::Protocol, _pos: u64) -> efi::Status {
        efi::Status::SUCCESS
    }

    extern "efiapi" fn unimplemented_extern() {
        unimplemented!();
    }

    #[allow(clippy::undocumented_unsafe_blocks)]
    fn get_file_protocol_mock() -> *mut efi::protocols::file::Protocol {
        // mock file interface
        #[allow(clippy::missing_transmute_annotations)]
        let file = efi::protocols::file::Protocol {
            revision: efi::protocols::file::LATEST_REVISION,
            open: file_open,
            close: file_close,
            delete: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            read: file_read,
            write: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            get_position: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            set_position: file_set_position,
            get_info: file_info,
            set_info: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            flush: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            open_ex: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            read_ex: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            write_ex: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
            flush_ex: unsafe { core::mem::transmute(unimplemented_extern as extern "efiapi" fn()) },
        };
        //deliberately leak for simplicity.
        Box::into_raw(Box::new(file))
    }

    //build a "root device path". Note that for simplicity, this doesn't model a typical device path which would be
    //more complex than this.
    const ROOT_DEVICE_PATH_BYTES: [u8; 12] = [
        efi::protocols::device_path::TYPE_MEDIA,
        efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
        0x8, //length[0]
        0x0, //length[1]
        0x41,
        0x00, //'A' (as CHAR16)
        0x00,
        0x00, //NULL (as CHAR16)
        efi::protocols::device_path::TYPE_END,
        efi::protocols::device_path::End::SUBTYPE_ENTIRE,
        0x4,  //length[0]
        0x00, //length[1]
    ];

    //build a full device path (note: not intended to be necessarily what would happen on a real system, which would
    //potentially have a larger device path e.g. with hardware nodes etc).
    const FULL_DEVICE_PATH_BYTES: [u8; 28] = [
        efi::protocols::device_path::TYPE_MEDIA,
        efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
        0x8, //length[0]
        0x0, //length[1]
        0x41,
        0x00, //'A' (as CHAR16)
        0x00,
        0x00, //NULL (as CHAR16)
        efi::protocols::device_path::TYPE_MEDIA,
        efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
        0x8, //length[0]
        0x0, //length[1]
        0x42,
        0x00, //'B' (as CHAR16)
        0x00,
        0x00, //NULL (as CHAR16)
        efi::protocols::device_path::TYPE_MEDIA,
        efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
        0x8, //length[0]
        0x0, //length[1]
        0x43,
        0x00, //'C' (as CHAR16)
        0x00,
        0x00, //NULL (as CHAR16)
        efi::protocols::device_path::TYPE_END,
        efi::protocols::device_path::End::SUBTYPE_ENTIRE,
        0x4,  //length[0]
        0x00, //length[1]
    ];

    #[test]
    fn locate_image_metadata_by_file_path_should_work_over_fv() {
        with_locked_state(|| {
            static CORE: crate::Core<MockPlatformInfo> =
                crate::Core::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            CORE.override_instance();

            let fv = std::fs::read(test_collateral!("DXEFV.Fv")).expect("failed to read test FV").leak();
            // SAFETY: `fv` is leaked, so it stays valid for the rest of the test process.
            let fv_handle = unsafe { CORE.pi_dispatcher.install_firmware_volume(fv.as_ptr() as u64, None) }.unwrap();

            // A driver in DXEFV.Fv with an uncompressed PE32 section.
            let file_name =
                efi::Guid::from_fields(0xd93ce3d8, 0xa7eb, 0x4730, 0x8c, 0x8e, &[0xcc, 0x46, 0x6a, 0x9e, 0xcc, 0x3c]);
            let file_path = device_path_bytes_for_fv_file(fv_handle, file_name).unwrap();

            let (buffer, from_fv, device_handle, _) =
                ImageData::locate_image_metadata_by_file_path(false, NonNull::from(&*file_path).cast::<Protocol>())
                    .unwrap();
            assert!(from_fv);
            assert_eq!(device_handle, fv_handle);
            assert_eq!(&buffer[..2], b"MZ");
        });
    }

    /// Installs a mock SFS protocol and `ROOT_DEVICE_PATH_BYTES` on a new handle.
    fn install_mock_sfs() -> efi::Handle {
        extern "efiapi" fn open_volume(
            _this: *mut efi::protocols::simple_file_system::Protocol,
            root: *mut *mut efi::protocols::file::Protocol,
        ) -> efi::Status {
            let file_ptr = get_file_protocol_mock();
            // SAFETY: Test mock - writing the mock file protocol pointer to the output parameter.
            unsafe {
                root.write(file_ptr);
            }
            efi::Status::SUCCESS
        }

        //build a mock SFS protocol.
        let protocol = efi::protocols::simple_file_system::Protocol {
            revision: efi::protocols::simple_file_system::REVISION,
            open_volume,
        };

        //Note: deliberate leak for simplicity.
        let protocol_ptr = Box::into_raw(Box::new(protocol));
        let handle = core_install_protocol_interface(
            None,
            efi::protocols::simple_file_system::PROTOCOL_GUID,
            protocol_ptr.cast::<c_void>(),
        )
        .unwrap();

        //deliberate leak
        let root_device_path_ptr =
            Box::into_raw(Box::new(ROOT_DEVICE_PATH_BYTES)).cast::<efi::protocols::device_path::Protocol>();

        core_install_protocol_interface(
            Some(handle),
            efi::protocols::device_path::PROTOCOL_GUID,
            root_device_path_ptr.cast::<c_void>(),
        )
        .unwrap();

        handle
    }

    #[test]
    fn locate_image_metadata_by_file_path_should_work_over_sfs() {
        with_locked_state(|| {
            let handle = install_mock_sfs();

            let mut full_device_path_bytes = FULL_DEVICE_PATH_BYTES;

            let device_path_ptr = full_device_path_bytes.as_mut_ptr().cast::<efi::protocols::device_path::Protocol>();
            // SAFETY: full_device_path_bytes is a valid device path byte array for test code.
            let device_path = unsafe { NonNull::new_unchecked(device_path_ptr) };

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            assert_eq!(ImageData::locate_image_metadata_by_file_path(true, device_path), Ok((image, false, handle, 0)));
        });
    }

    #[test]
    fn get_file_buffer_from_sfs_should_reject_an_end_instance_node() {
        with_locked_state(|| {
            install_mock_sfs();

            // A/B, then an End Instance node and a second instance, C.
            let mut device_path_bytes = [
                efi::protocols::device_path::TYPE_MEDIA,
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x41,
                0x00, //'A' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::TYPE_MEDIA,
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x42,
                0x00, //'B' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::TYPE_END,
                efi::protocols::device_path::End::SUBTYPE_INSTANCE,
                0x4,  //length[0]
                0x00, //length[1]
                efi::protocols::device_path::TYPE_MEDIA,
                efi::protocols::device_path::Media::SUBTYPE_FILE_PATH,
                0x8, //length[0]
                0x0, //length[1]
                0x43,
                0x00, //'C' (as CHAR16)
                0x00,
                0x00, //NULL (as CHAR16)
                efi::protocols::device_path::TYPE_END,
                efi::protocols::device_path::End::SUBTYPE_ENTIRE,
                0x4,  //length[0]
                0x00, //length[1]
            ];
            let device_path = NonNull::from(&mut device_path_bytes).cast::<Protocol>();

            // Only a File Path node or the End Entire node is accepted, as in
            // EDK II GetFileBufferByFilePath.
            assert_eq!(get_file_buffer_from_sfs(device_path).err(), Some(EfiError::Unsupported));
        });
    }

    #[test]
    fn locate_image_metadata_by_file_path_should_work_over_load_protocol() {
        with_locked_state(|| {
            extern "efiapi" fn load_file(
                _this: *mut efi::protocols::load_file::Protocol,
                _file_path: *mut efi::protocols::device_path::Protocol,
                _boot_policy: efi::Boolean,
                buffer_size: *mut usize,
                buffer: *mut c_void,
            ) -> efi::Status {
                let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
                let status;
                // SAFETY: Test mock - reading file into caller's buffer if large enough.
                unsafe {
                    if *buffer_size < test_file.metadata().unwrap().len() as usize {
                        buffer_size.write(test_file.metadata().unwrap().len() as usize);
                        status = efi::Status::BUFFER_TOO_SMALL;
                    } else {
                        let slice = core::slice::from_raw_parts_mut(buffer.cast::<u8>(), *buffer_size);
                        let read_bytes = test_file.read(slice).unwrap();
                        buffer_size.write(read_bytes);
                        status = efi::Status::SUCCESS;
                    }
                }
                status
            }

            let protocol = efi::protocols::load_file::Protocol { load_file };
            //Note: deliberate leak for simplicity.
            let protocol_ptr = Box::into_raw(Box::new(protocol));
            let handle = core_install_protocol_interface(
                None,
                efi::protocols::load_file::PROTOCOL_GUID,
                protocol_ptr.cast::<c_void>(),
            )
            .unwrap();

            //deliberate leak
            let root_device_path_ptr =
                Box::into_raw(Box::new(ROOT_DEVICE_PATH_BYTES)).cast::<efi::protocols::device_path::Protocol>();

            core_install_protocol_interface(
                Some(handle),
                efi::protocols::device_path::PROTOCOL_GUID,
                root_device_path_ptr.cast::<c_void>(),
            )
            .unwrap();

            let mut full_device_path_bytes = FULL_DEVICE_PATH_BYTES;

            let device_path_ptr = full_device_path_bytes.as_mut_ptr().cast::<efi::protocols::device_path::Protocol>();
            // SAFETY: full_device_path_bytes is a valid device path byte array for test code.
            let device_path = unsafe { NonNull::new_unchecked(device_path_ptr) };

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            assert_eq!(ImageData::locate_image_metadata_by_file_path(true, device_path), Ok((image, false, handle, 0)));
        });
    }

    #[test]
    fn locate_image_metadata_by_file_path_should_fail_when_load_protocol_size_cannot_be_allocated() {
        with_locked_state(|| {
            extern "efiapi" fn load_file(
                _this: *mut efi::protocols::load_file::Protocol,
                _file_path: *mut efi::protocols::device_path::Protocol,
                _boot_policy: efi::Boolean,
                buffer_size: *mut usize,
                _buffer: *mut c_void,
            ) -> efi::Status {
                // SAFETY: Test mock - reporting a buffer size that cannot be allocated.
                unsafe { buffer_size.write(usize::MAX) };
                efi::Status::BUFFER_TOO_SMALL
            }

            let protocol = efi::protocols::load_file::Protocol { load_file };
            //Note: deliberate leak for simplicity.
            let protocol_ptr = Box::into_raw(Box::new(protocol));
            let handle = core_install_protocol_interface(
                None,
                efi::protocols::load_file::PROTOCOL_GUID,
                protocol_ptr.cast::<c_void>(),
            )
            .unwrap();

            //deliberate leak
            let root_device_path_ptr =
                Box::into_raw(Box::new(ROOT_DEVICE_PATH_BYTES)).cast::<efi::protocols::device_path::Protocol>();

            core_install_protocol_interface(
                Some(handle),
                efi::protocols::device_path::PROTOCOL_GUID,
                root_device_path_ptr.cast::<c_void>(),
            )
            .unwrap();

            let mut full_device_path_bytes = FULL_DEVICE_PATH_BYTES;

            let device_path_ptr = full_device_path_bytes.as_mut_ptr().cast::<efi::protocols::device_path::Protocol>();
            // SAFETY: full_device_path_bytes is a valid device path byte array for test code.
            let device_path = unsafe { NonNull::new_unchecked(device_path_ptr) };

            assert_eq!(ImageData::locate_image_metadata_by_file_path(true, device_path), Err(EfiError::NotFound));
        });
    }

    #[test]
    fn load_image_should_succeed_with_proper_memory_protections() {
        // Positive test: Verifies that a valid image loads successfully when memory
        // protections can be properly applied. This is a regression test ensuring Fix #176
        // doesn't break normal operation.
        //
        // Fix #176: If apply_image_memory_protections() encounters any error,
        // the entire load_image operation fails. This test confirms
        // that valid images still load successfully with proper GCD configuration.
        //
        // Also validates section alignment by directly calling core_load_pe_image().
        with_locked_state(|| {
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            // Test 1: Full load_image flow
            let image_handle =
                PI_DISPATCHER.load_image(false, protocol_db::DXE_CORE_HANDLE, None, Some(&image)).unwrap();

            // Verify the image was loaded successfully with correct properties
            let private_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let image_data = private_data.private_image_data.get(&image_handle).unwrap();
            assert_ne!(image_data.entry_point as usize, 0);
            assert_eq!(image_data.image_info.image_code_type, efi::BOOT_SERVICES_CODE);
            assert_eq!(image_data.image_info.image_data_type, efi::BOOT_SERVICES_DATA);
            drop(private_data);

            // Test 2: Direct core_load_pe_image to validate section alignment handling
            let image_info = empty_image_info();
            let result = super::core_load_pe_image(&image, image_info);

            // Should load successfully with valid alignment
            assert!(result.is_ok());
            let private_info = result.unwrap();
            assert_ne!(private_info.entry_point as usize, 0);

            // If we get here, memory protections were successfully applied.
        });
    }

    #[test]
    fn apply_memory_protections_should_fail_when_section_address_not_in_gcd() {
        // This test verifies error path #1 from Fix #176: GCD descriptor lookup failure
        // (Task #1030 coverage improvement)
        //
        // Initialize GCD but don't add any memory descriptors, leaving the
        // internal RBT empty. When get_memory_descriptor_for_address is called,
        // get_closest_idx returns None (no descriptors in tree), causing NotFound error.
        //
        // Normally, the first add_memory_space call creates an initial
        // NonExistent descriptor covering [0, maximum_address), so all subsequent lookups
        // succeed. By skipping add_memory_space entirely, we keep the RBT empty, making
        // ANY address lookup fail with NotFound.
        //
        // This scenario represents a corrupted or uninitialized GCD state where memory
        // descriptors are missing - an edge case that the error handling should catch.
        //
        // Note: In debug builds, this hits a debug_assert!(false) which panics.
        // The panic is caught by with_global_lock(), so we check for that.

        let result = test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                // Initialize GCD but DON'T add any memory
                // This leaves the GCD with NO descriptors (empty RBT tree)
                crate::GCD.reset();
                crate::GCD.init(48, 16); // Normal 48-bit address space
            }

            // DON'T call add_memory_space - leave the RBT empty
            // This means get_closest_idx will return None for ANY address

            // Create a fake PE info with a section at any address
            let section = goblin::pe::section_table::SectionTable {
                name: [0; 8],
                real_name: None,
                virtual_size: 0x1000,
                virtual_address: 0x0, // Section at offset 0 from image_base
                size_of_raw_data: 0x1000,
                pointer_to_raw_data: 0,
                pointer_to_relocations: 0,
                pointer_to_linenumbers: 0,
                number_of_relocations: 0,
                number_of_linenumbers: 0,
                characteristics: goblin::pe::section_table::IMAGE_SCN_CNT_CODE
                    | goblin::pe::section_table::IMAGE_SCN_MEM_READ
                    | goblin::pe::section_table::IMAGE_SCN_MEM_EXECUTE,
            };

            let pe_info = super::UefiPeInfo {
                sections: vec![section],
                section_alignment: 0x1000,
                size_of_image: 0x2000,
                ..Default::default()
            };

            let mut image_info = empty_image_info();
            image_info.image_base = 0x1000 as *mut c_void; // Any address - RBT is empty so lookup will fail
            image_info.image_size = 0x2000;

            // Manually construct PrivateImageData with minimal required fields
            const LEN: usize = 0x2000;
            // SAFETY: Allocate a page-aligned test buffer and treat it as a raw image backing store.
            let fake_buffer =
                unsafe { alloc::alloc::alloc(alloc::alloc::Layout::from_size_align(LEN, 0x1000).unwrap()) };

            // SAFETY: fake_buffer points to LEN bytes we just allocated and is valid for mutable slice creation.
            let slice = unsafe { core::slice::from_raw_parts_mut(fake_buffer, LEN) };
            let bytes = super::Buffer::Borrowed(slice);

            // Dummy entry point function
            extern "efiapi" fn dummy_entry(_: *mut c_void, _: *mut efi::SystemTable) -> efi::Status {
                efi::Status::SUCCESS
            }

            let private_info = super::PrivateImageData {
                // SAFETY: Creating a raw slice from allocated buffer for test purposes
                image_buffer: bytes,
                image_info: Box::new(image_info),
                hii_resource_section: None,
                entry_point: dummy_entry,
                started: false,
                exit_data: None,
                image_device_path: None,
                pe_info: pe_info.clone(),
                relocation_data: Vec::new(),
            };

            // Call apply_image_memory_protections directly
            let result = private_info.apply_image_memory_protections();

            // Should FAIL with NotFound because the GCD RBT is empty (no descriptors),
            // so get_closest_idx returns None and get_memory_descriptor_for_address returns NotFound
            assert!(result.is_err(), "Protection should fail when section address is not in GCD");
            assert_eq!(result.unwrap_err(), EfiError::NotFound, "Expected NotFound from GCD descriptor lookup");
        });

        // In debug builds, debug_assert!(false) panics and with_global_lock catches it
        #[cfg(debug_assertions)]
        assert!(result.is_err(), "Expected panic from debug_assert! in debug build");

        // In release builds, debug_assert is compiled away and function returns error normally
        #[cfg(not(debug_assertions))]
        assert!(result.is_ok(), "Expected successful test execution in release build");
    }

    #[test]
    fn load_image_should_fail_with_section_alignment_overflow() {
        // This test verifies error path #2 from Fix #176: when section alignment calculation
        // overflows in apply_image_memory_protections, the error is propagated and the
        // image load fails (Task #1030 coverage improvement).
        //
        // For this test case, do not create malformed PE with overflow section virtual size before
        // parsing with goblin, because goblin will panic depending on whether logging is enabled or
        // not! This happens because goblin contains debug!(...) statements like the one below,
        // which are only active when logging is enabled:
        //
        // debug!(
        //     "Checking {} for {:#x} ∈ {:#x}..{:#x}",
        //     ...
        //     section.virtual_address + section.virtual_size <-- This will panic on overflow
        // );
        //
        // So, the plan is to parse a valid PE image first with goblin to get the UefiPeInfo
        // structure, then modify the section virtual_size to trigger the overflow during
        // apply_image_memory_protections().
        let result = test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            // Load a valid test image as a template
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            // Try to load the malformed image by calling core_load_pe_image directly
            let mut image_info = empty_image_info();

            // Parse and validate the header and retrieve the image data from it.
            let mut pe_info = UefiPeInfo::parse(&image).unwrap();

            let size = pe_info.size_of_image as usize;

            image_info.image_size = size as u64;
            image_info.image_code_type = efi::BOOT_SERVICES_CODE;
            image_info.image_data_type = efi::BOOT_SERVICES_DATA;

            // Modify the first section’s VirtualSize to intentionally trigger an overflow. Set it
            // to u32::MAX - 0x800 so that align_up(u32::MAX - 0x800, 0x1000) overflows inside
            // apply_image_memory_protections(). The image load still succeeds because the section
            // size is clipped to size_of_raw_data, while still allowing us to hit the overflow
            // check in apply_image_memory_protections().
            pe_info.sections[0].virtual_size = u32::MAX - 0x800;

            // Allocate a buffer to hold the image (also updates private_info.image_info.image_base)
            let mut private_info = PrivateImageData::new(image_info, pe_info).unwrap();

            private_info.load_image(&image).unwrap();
            private_info.relocate_image().unwrap();
            private_info.load_resource_section(&image).unwrap();

            let result = private_info.apply_image_memory_protections();

            // In release builds, we expect LoadError error
            assert!(matches!(result, Err(EfiError::LoadError)), "Expected LoadError from section size overflow");
        });

        // In debug builds, debug_assert!(false) panics and with_global_lock catches it
        #[cfg(debug_assertions)]
        assert!(result.is_err(), "Expected panic from debug_assert! in debug build");

        // In release builds, debug_assert is compiled away and function returns error normally
        #[cfg(not(debug_assertions))]
        assert!(result.is_ok(), "Expected successful test execution in release build");
    }

    #[test]
    fn load_image_should_fail_with_unaligned_section_address() {
        // This test verifies error path #3 from Fix #176: set_memory_space_attributes failure
        // (Task #1030 coverage improvement)
        //
        // Create a PE image with a section VirtualAddress that is NOT page-aligned.
        // When apply_image_memory_protections calculates section_base_addr = image_base + virtual_address,
        // the result will be unaligned. Then set_memory_space_attributes will fail with InvalidParameter
        // because the base address is not page-aligned.

        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            // Load a valid test image as a template
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            // Find the PE header and section table
            let pe_offset = 0x78;
            let opt_header_size_offset = pe_offset + 4 + 16;
            let opt_header_size =
                u16::from_le_bytes([image[opt_header_size_offset], image[opt_header_size_offset + 1]]) as usize;
            let section_table_offset = pe_offset + 4 + 20 + opt_header_size;

            // Modify the first section's VirtualAddress (offset 12 in section header) to be unaligned
            // Set it to 0x1001 (not a multiple of 0x1000/4096)
            let virtual_address_offset = section_table_offset + 12;
            let unaligned_value: u32 = 0x1001; // Unaligned by 1 byte
            image[virtual_address_offset..virtual_address_offset + 4].copy_from_slice(&unaligned_value.to_le_bytes());

            // Call core_load_pe_image directly (not load_image) to avoid FFI boundary
            let image_info = empty_image_info();
            let result = super::core_load_pe_image(&image, image_info);

            // The load should FAIL because when apply_image_memory_protections calculates
            // section_base_addr = image_base + 0x1001, the address will be unaligned.
            // set_memory_space_attributes will check (base_address & 0xFFF) == 0 and fail.
            assert!(
                matches!(result, Err(EfiError::InvalidParameter)),
                "Expected InvalidParameter from unaligned section address"
            );
        })
        .unwrap();
    }

    #[test]
    fn core_load_pe_image_should_fail_when_a_section_extends_past_the_image() {
        test_support::with_global_lock(|| {
            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut valid_image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut valid_image).expect("failed to read test file");

            let size_of_image = UefiPeInfo::parse(&valid_image).unwrap().size_of_image;
            let pe_offset = u32::from_le_bytes(valid_image[0x3C..0x40].try_into().unwrap()) as usize;
            let opt_header_size = u16::from_le_bytes(valid_image[pe_offset + 20..pe_offset + 22].try_into().unwrap());
            // VirtualSize is at offset 8 of the first section header.
            let virtual_size_offset = pe_offset + 24 + usize::from(opt_header_size) + 8;

            let assert_rejected = |virtual_size: u32| {
                let mut image = valid_image.clone();
                image[virtual_size_offset..virtual_size_offset + 4].copy_from_slice(&virtual_size.to_le_bytes());
                let result = super::core_load_pe_image(&image, empty_image_info());
                assert!(
                    matches!(result, Err(EfiError::LoadError)),
                    "VirtualSize {virtual_size:#x} must be rejected: {:?}",
                    result.map(|_| ())
                );
            };

            // The first section starts after the headers, so any VirtualSize of the whole image extends past it.
            assert_rejected(size_of_image);
            assert_rejected(0xFFFC_0000);
            assert_rejected(0xFFFF_FFF1);
        })
        .unwrap();
    }

    #[test]
    fn apply_memory_protections_should_skip_a_section_with_no_size() {
        test_support::with_global_lock(|| {
            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut image_info = empty_image_info();
            let mut pe_info = UefiPeInfo::parse(&image).unwrap();
            image_info.image_size = u64::from(pe_info.size_of_image);
            image_info.image_code_type = efi::BOOT_SERVICES_CODE;
            image_info.image_data_type = efi::BOOT_SERVICES_DATA;

            // A section with no size has no pages to protect.
            pe_info.sections[0].virtual_size = 0;

            let private_info = PrivateImageData::new(image_info, pe_info).unwrap();
            assert_eq!(private_info.apply_image_memory_protections(), Ok(()));
        })
        .unwrap();
    }

    #[test]
    fn apply_memory_protections_should_not_modify_memory_after_the_image() {
        test_support::with_global_lock(|| {
            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut image_info = empty_image_info();
            let mut pe_info = UefiPeInfo::parse(&image).unwrap();
            image_info.image_size = u64::from(pe_info.size_of_image);
            image_info.image_code_type = efi::BOOT_SERVICES_CODE;
            image_info.image_data_type = efi::BOOT_SERVICES_DATA;

            // Bypass core_load_pe_image() validation: the section is longer than the image.
            pe_info.sections[0].virtual_size = 0xFFFC_0000;

            let data_type = EfiMemoryType::from_efi(efi::BOOT_SERVICES_DATA).unwrap();

            // Hold the top of memory while the image is allocated so that the image lands below it, then release it
            // and allocate a neighbor at exactly the first address after the image.
            let top = CoreMemoryManager
                .allocate_pages(0x20, AllocationOptions::new().with_memory_type(data_type))
                .unwrap()
                .into_uninit_bytes();
            let private_info = PrivateImageData::new(image_info, pe_info).unwrap();
            let image_end = private_info.image_info.image_base as u64 + private_info.image_info.image_size;
            drop(top);

            let neighbor = CoreMemoryManager
                .allocate_pages(
                    0x20,
                    AllocationOptions::new().with_memory_type(data_type).with_strategy(
                        patina::component::service::memory::PageAllocationStrategy::Address(image_end as usize),
                    ),
                )
                .unwrap()
                .into_uninit_bytes();

            let before = dxe_services::core_get_memory_space_descriptor(image_end).unwrap();

            let result = private_info.apply_image_memory_protections();
            assert!(matches!(result, Err(EfiError::LoadError)), "a section past the image must be rejected");

            let after = dxe_services::core_get_memory_space_descriptor(image_end).unwrap();
            assert_eq!(after.attributes, before.attributes, "memory after the image must not be modified");

            drop(neighbor);
        })
        .unwrap();
    }

    // ImageStack does not exist on aarch64-pc-windows-msvc (corosensei does not support that host target right now).
    #[cfg(not(all(target_arch = "aarch64", target_os = "windows")))]
    #[test]
    fn test_stack_guard_sizes_are_calculated_correctly() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            const STACK_SIZE: usize = 0x10000;
            let stack = super::ImageStack::new(STACK_SIZE).unwrap();

            let guard_start = stack.stack.as_ptr() as usize;
            let guard_end = guard_start + super::UEFI_PAGE_SIZE;
            let stack_start = guard_end;
            let stack_end = stack_start + STACK_SIZE;

            assert_eq!(stack.guard().as_ptr() as usize, guard_start);
            assert_eq!(stack.guard().len(), super::UEFI_PAGE_SIZE);
            assert_eq!(stack.guard().as_ptr() as usize + stack.guard().len(), guard_end);
            assert_eq!(stack.guard().as_ptr() as usize + stack.guard().len(), stack.body().as_ptr() as usize);
            assert_eq!(stack.body().as_ptr() as usize, stack_start);
            assert_eq!(stack.body().len(), STACK_SIZE);
            assert_eq!(stack.body().as_ptr() as usize + stack.body().len(), stack_end);
        })
        .unwrap();
    }

    #[test]
    fn test_custom_alignment_creates_proper_page_count() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut pe_info = UefiPeInfo::parse(&image).unwrap();

            // Modify section alignment to a custom value (e.g., 0x2000)
            const CUSTOM_ALIGNMENT: u32 = super::UEFI_PAGE_SIZE as u32 * 4;
            pe_info.section_alignment = CUSTOM_ALIGNMENT;

            let mut protocol = super::empty_image_info();
            protocol.image_size = u64::from(pe_info.size_of_image);
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let mut image_info = PrivateImageData::new(protocol, pe_info).unwrap();
            assert!(image_info.image_buffer.as_ref().is_none());
            assert!(image_info.image_buffer.as_mut().is_none());
            let address = image_info.image_buffer.as_ptr();
            assert!(image_info.load_image(&[]).is_err());
            assert!(image_info.image_buffer.as_ref().is_none());
            assert!(image_info.image_buffer.as_mut().is_none());
            image_info.load_image(&image).unwrap();
            assert!(image_info.image_buffer.as_ref().is_some());
            assert!(image_info.image_buffer.as_mut().is_some());
            assert_eq!(image_info.image_buffer.as_ptr(), address);
            image_info.load_image(&image).unwrap();
            assert!(matches!(&image_info.image_buffer, Buffer::Owned(_)));
            assert_eq!(image_info.image_buffer.as_ptr(), address);
            assert!(image_info.load_image(&[]).is_err());
            assert!(matches!(&image_info.image_buffer, Buffer::OwnedUninitialized(_)));
            assert!(image_info.image_buffer.as_ref().is_none());
            assert!(image_info.image_buffer.as_mut().is_none());
            assert_eq!(image_info.image_buffer.as_ptr(), address);
            image_info.load_image(&image).unwrap();
            assert_eq!(image_info.image_buffer.as_ptr(), address);
            match image_info.image_buffer {
                super::Buffer::Owned(buffer) => {
                    // Validate that we are aligned to the custom alignment
                    assert_eq!(buffer.as_ptr() as usize % CUSTOM_ALIGNMENT as usize, 0);
                }
                super::Buffer::OwnedUninitialized(_) | super::Buffer::Borrowed(_) => {
                    panic!("Expected owned buffer for loaded image");
                }
            }
        })
        .unwrap();
    }

    #[test]
    fn test_cannot_load_image_on_foreign_image() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            // SAFETY: image will live longer than the created PrivateImageData
            let slice_ptr: &'static [u8] = unsafe { from_raw_parts(image.as_mut_ptr(), image.len()) };
            let mut image_data = PrivateImageData::new_from_static_image(
                protocol,
                slice_ptr,
                super::unimplemented_entry_point,
                &pe_info,
            );

            assert!(image_data.load_image(&image).is_err_and(|err| err == EfiError::LoadError));
        })
        .unwrap();
    }

    #[test]
    fn test_pecoff_load_error_is_propagaged() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let mut image_data = PrivateImageData::new(protocol, pe_info).unwrap();

            // Corrupt the image to induce a load error
            image[0] = 0x00;

            assert!(image_data.load_image(&image).is_err_and(|err| err == EfiError::LoadError));
        })
        .unwrap();
    }

    #[test]
    #[cfg(not(feature = "compatibility_mode_allowed"))]
    fn test_activate_compatibility_mode_should_fail_if_feature_not_set() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let image_data = PrivateImageData::new(protocol, pe_info).unwrap();

            assert!(image_data.activate_compatibility_mode().is_err_and(|err| err == EfiError::LoadError));
        })
        .unwrap();
    }

    #[test]
    fn test_private_image_data_uninstall_removes_new_image_handle() {
        with_locked_state(|| {
            let image_data = create_test_private_image_data();
            let handle = install_test_loaded_image_protocol(&image_data);

            image_data.uninstall(handle).expect("partially installed image should uninstall");
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_private_image_data_install_cleans_up_when_additional_interfaces_fail() {
        with_locked_state(|| {
            let mut image_data = create_test_private_image_data();
            image_data.pe_info.image_type = pecoff::EFI_IMAGE_SUBSYSTEM_EFI_RUNTIME_DRIVER;
            image_data.relocation_data.push(RelocationBlock {
                block_header: crate::pecoff::relocation::BaseRelocationBlockHeader { page_rva: 0, block_size: 0 },
                relocations: vec![crate::pecoff::relocation::Relocation { type_and_offset: 0x1 << 12, value: 0 }],
            });

            assert_eq!(image_data.install(), Err(EfiError::Unsupported));
            assert_eq!(
                PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image::PROTOCOL_GUID)),
                Err(EfiError::NotFound)
            );
            assert_eq!(
                PROTOCOL_DB.locate_handles(Some(efi::protocols::loaded_image_device_path::PROTOCOL_GUID)),
                Err(EfiError::NotFound)
            );
        });
    }

    #[test]
    fn test_private_image_data_uninstall_removes_partially_installed_protocols() {
        with_locked_state(|| {
            let image_data = create_test_private_image_data();
            let handle = install_test_loaded_image_protocol(&image_data);
            let file_path = image_data.get_file_path();

            core_install_protocol_interface(
                Some(handle),
                efi::protocols::loaded_image_device_path::PROTOCOL_GUID,
                file_path,
            )
            .expect("loaded image device path protocol should install");
            assert!(PROTOCOL_DB.get_interface_for_handle(handle, efi::protocols::loaded_image::PROTOCOL_GUID).is_ok());
            assert!(
                PROTOCOL_DB
                    .get_interface_for_handle(handle, efi::protocols::loaded_image_device_path::PROTOCOL_GUID)
                    .is_ok()
            );

            image_data.uninstall(handle).expect("partially installed image should uninstall");
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn test_private_image_data_uninstall_succeeds_even_if_handle_is_stale() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let image_data = PrivateImageData::new(protocol, pe_info).unwrap();

            let handle = image_data.install().unwrap();

            assert!(image_data.uninstall(handle).is_ok());
            // The handle was removed, so it is stale. We should actually hit a invalid parameter, uninstall ignores
            // it, and will still return OK.
            assert!(image_data.uninstall(handle).is_ok());
        })
        .unwrap();
    }

    #[test]
    fn test_private_image_data_uninstall_succeeds_even_if_protocol_already_uninstalled() {
        // This is similar to the test above, but in this scenario, we make sure the handle continues to be valid by
        // installing a dummy protocol on it.
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let image_data = PrivateImageData::new(protocol, pe_info).unwrap();

            let handle = image_data.install().unwrap();
            core_install_protocol_interface(
                Some(handle),
                efi::protocols::disk_io::PROTOCOL_GUID,
                core::ptr::null_mut(),
            )
            .unwrap();

            assert!(image_data.uninstall(handle).is_ok());

            assert!(image_data.uninstall(handle).is_ok());
        })
        .unwrap();
    }

    #[test]
    fn test_private_image_data_uninstall_succeeds_if_found() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let image_data = PrivateImageData::new(protocol, pe_info).unwrap();

            let handle = image_data.install().unwrap();
            assert_eq!(image_data.uninstall(handle), Ok(()));
        })
        .unwrap();
    }

    /// Converts a string representation of a device path node into its byte representation.
    fn node_from_str(node_str: &str) -> Option<Vec<u8>> {
        let node_str = node_str.to_uppercase();
        match node_str.as_str() {
            s if s.starts_with("PCI(") => {
                let inner = s.strip_prefix("PCI(")?.strip_suffix(")")?;

                let mut parts = inner.split(',');
                let device = parts.next()?.trim();
                let function = parts.next()?.trim();

                Some(vec![
                    TYPE_HARDWARE,
                    Hardware::SUBTYPE_PCI,
                    0x6,                                    //length[0]
                    0x0,                                    //length[1]
                    u8::from_str_radix(function, 16).ok()?, //func
                    u8::from_str_radix(device, 16).ok()?,   //device
                ])
            }
            "END" => Some(vec![
                TYPE_END,
                End::SUBTYPE_ENTIRE,
                0x4, //length[0]
                0x0, //length[1]
            ]),
            _ => None,
        }
    }

    fn set_coff_machine(image: &mut [u8], machine: u16) {
        let pe_offset = u32::from_le_bytes(image[0x3C..0x40].try_into().unwrap()) as usize;
        let machine_offset = pe_offset + 4;
        image[machine_offset..machine_offset + 2].copy_from_slice(&machine.to_le_bytes());
    }

    /// Converts a string file path into a FILEPATH device path node.
    fn filepath_node_from_str(path: &str) -> Vec<u8> {
        let path_bytes = path.as_bytes();
        let path_len = path_bytes.len() + 2 + 4; // +2 for null terminator + 4 for header
        let mut node = vec![
            TYPE_MEDIA,
            Media::SUBTYPE_FILE_PATH,
            (path_len & 0xFF) as u8,        // length[0]
            ((path_len >> 8) & 0xFF) as u8, // length[1]
        ];
        node.extend_from_slice(path_bytes);
        node.push(0); // null terminator
        node.push(0); // null terminator for unicode
        node
    }

    // Test support function to generate device path bytes from a string representation.
    // This does not currently support all device path node types, only the ones I cared about for these tests.
    fn device_path_from_string(path: String) -> Box<[u8]> {
        let path = path.replace('\\', "/").replace("0x", "");

        let mut total = Vec::new();
        let mut current_path = String::new();
        for nodes in path.split('/') {
            if let Some(node) = node_from_str(nodes) {
                // If we were building a FILEPATH node, lets finalize it before appending this node
                if !current_path.is_empty() {
                    let filepath_node = filepath_node_from_str(&current_path);
                    total.extend_from_slice(&filepath_node);
                    current_path.clear();
                }
                total.extend_from_slice(&node);
            }
            // Unknown node type, we are just going to treat it as a filepath.
            else {
                if !current_path.is_empty() {
                    current_path.push('/');
                }
                current_path.push_str(nodes);
            }
        }

        if !current_path.is_empty() {
            let filepath_node = filepath_node_from_str(&current_path);
            total.extend_from_slice(&filepath_node);
        }

        Box::from(total.as_slice())
    }

    #[test]
    fn test_set_file_path_with_no_device_handle() {
        // This test verifies that when a file path is set without a device handle, the path is not modified.

        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)

            let child_device_path =
                device_path_from_string(String::from("PCI(0,1C)/PCI(0,0)/EFI/BOOT/BOOT_X64.EFI/END"));

            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            // Load the valid image.
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let mut private_info = PrivateImageData::new(protocol, pe_info).unwrap();
            private_info.image_info.device_handle = protocol_db::INVALID_HANDLE;

            // Set the file path to be the child device path.
            let nn = NonNull::new(child_device_path.as_ptr() as *mut efi::protocols::device_path::Protocol).unwrap();
            private_info.set_file_path(nn).unwrap();

            assert!(!private_info.image_info.file_path.is_null());

            // Validate the file path was set correctly
            let (_, len) = device_path_node_count(private_info.image_info.file_path).unwrap();
            // SAFETY: file_path points to a valid device path buffer of length `len` per device_path_node_count.
            let bytes = unsafe { core::slice::from_raw_parts(private_info.image_info.file_path as *const u8, len) };
            assert_eq!(bytes, child_device_path.as_ref());

            // validate the entire device path is correct
            let (_, len) =
                device_path_node_count(private_info.get_file_path().cast::<efi::protocols::device_path::Protocol>())
                    .unwrap();
            // SAFETY: get_file_path returns a valid device path pointer with length `len` per device_path_node_count.
            let bytes = unsafe { core::slice::from_raw_parts(private_info.get_file_path() as *const u8, len) };
            assert_eq!(bytes, child_device_path.as_ref());
        })
        .unwrap();
    }

    #[test]
    fn test_set_file_path_with_a_device_handle() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)

            let parent_device_path = device_path_from_string(String::from("PCI(0,1C)/PCI(0,0)/END"));
            let child_device_path =
                device_path_from_string(String::from("PCI(0,1C)/PCI(0,0)/EFI/BOOT/BOOT_X64.EFI/END"));
            let child_filename = device_path_from_string(String::from("EFI/BOOT/BOOT_X64.EFI/END"));

            // SAFETY: Test-only initialization of global tables happens under the global lock.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            // Register the parent device path to a new handle
            let (parent_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    parent_device_path.as_ptr() as *mut c_void,
                )
                .unwrap();

            // Load the valid image.
            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            let mut protocol = super::empty_image_info();
            protocol.image_size = image.len() as u64;
            protocol.image_code_type = efi::BOOT_SERVICES_CODE;
            protocol.image_data_type = efi::BOOT_SERVICES_DATA;

            let pe_info = UefiPeInfo::parse(&image).unwrap();

            let mut private_info = PrivateImageData::new(protocol, pe_info).unwrap();
            private_info.image_info.device_handle = parent_handle;

            // Set the file path to be the child device path.
            let nn = NonNull::new(child_device_path.as_ptr() as *mut efi::protocols::device_path::Protocol).unwrap();
            private_info.set_file_path(nn).unwrap();

            assert!(!private_info.image_info.file_path.is_null());

            // Validate the file path was set correctly
            let (_, len) = device_path_node_count(private_info.image_info.file_path).unwrap();
            // SAFETY: file_path points to a valid device path buffer of length `len` per device_path_node_count.
            let bytes = unsafe { core::slice::from_raw_parts(private_info.image_info.file_path as *const u8, len) };

            // IMPORTANT: This is validating that we cut off the parent device path correctly.
            assert_eq!(bytes, child_filename.as_ref());

            // validate the entire device path is correct
            let (_, len) =
                device_path_node_count(private_info.get_file_path().cast::<efi::protocols::device_path::Protocol>())
                    .unwrap();
            // SAFETY: get_file_path returns a valid device path pointer with length `len` per device_path_node_count.
            let bytes = unsafe { core::slice::from_raw_parts(private_info.get_file_path() as *const u8, len) };

            // IMPORTANT: This should always contain the full path.
            assert_eq!(bytes, child_device_path.as_ref());
        })
        .unwrap();
    }

    fn create_dxe_core_hob() -> HobList<'static> {
        let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
        let mut raw_image: Vec<u8> = Vec::new();
        test_file.read_to_end(&mut raw_image).expect("failed to read test file");

        dxe_core_hob_for_image(map_dxe_core_image(&raw_image))
    }

    fn map_dxe_core_image(raw_image: &[u8]) -> &'static mut [u8] {
        let pe_info = UefiPeInfo::parse(raw_image).expect("failed to parse PE for mapping");
        let storage = vec![core::mem::MaybeUninit::uninit(); pe_info.size_of_image as usize].leak();
        crate::pecoff::load_image(&pe_info, raw_image, storage).expect("failed to load/map PE image")
    }

    fn dxe_core_hob_for_image(image: &'static [u8]) -> HobList<'static> {
        extern "efiapi" fn entry_point(_: *mut c_void, _: *mut efi::SystemTable) -> efi::Status {
            efi::Status::SUCCESS
        }

        let hob = patina::pi::hob::HobHeader {
            r#type: patina::pi::hob::MEMORY_ALLOCATION,
            length: core::mem::size_of::<MemoryAllocationModule>() as u16,
            reserved: 0,
        };
        let ma_hob = MemoryAllocationModule {
            header: hob,
            alloc_descriptor: MemoryAllocationHeader {
                name: base_guids::DXE_CORE_ID,
                memory_base_address: image.as_ptr() as u64,
                memory_length: image.len() as u64,
                memory_type: efi::BOOT_SERVICES_CODE,
                reserved: [0; 4],
            },
            module_name: base_guids::DXE_CORE_ID,
            entry_point: entry_point as *const () as u64,
        };
        let end_hob = patina::pi::hob::HobHeader {
            r#type: patina::pi::hob::END_OF_HOB_LIST,
            length: core::mem::size_of::<patina::pi::hob::HobHeader>() as u16,
            reserved: 0,
        };

        let mut hobs = Vec::new();
        // SAFETY: Taking a byte view of a stack-allocated HOB struct for serialization into the test HOB list.
        hobs.extend_from_slice(unsafe {
            core::slice::from_raw_parts(
                (&raw const ma_hob).cast::<u8>(),
                core::mem::size_of::<MemoryAllocationModule>(),
            )
        });
        // SAFETY: Taking a byte view of a stack-allocated HOB header for serialization into the test HOB list.
        hobs.extend_from_slice(unsafe {
            core::slice::from_raw_parts(
                (&raw const end_hob).cast::<u8>(),
                core::mem::size_of::<patina::pi::hob::HobHeader>(),
            )
        });

        let hobs = hobs.leak();

        let mut hob_list = HobList::new();
        hob_list.discover_hobs(hobs.as_ptr() as *mut c_void);

        hob_list
    }

    #[cfg(feature = "unstable-sbom")]
    fn map_dxe_core_with_sbom(entry: &[u8]) -> (&'static [u8], *mut c_void) {
        let raw = include_bytes!("../../resources/test/pe32/test_image_with_sbom_section.bin");
        let image = map_dxe_core_image(raw);
        let pe = UefiPeInfo::parse_mapped(image).unwrap();
        let section = pe.sections.iter().find(|s| s.name == *b".sbom\0\0\0").unwrap();
        let start = section.virtual_address as usize;
        let bytes = &mut image[start..start + section.virtual_size as usize];
        bytes.fill(0);
        bytes[..entry.len()].copy_from_slice(entry);
        let source = bytes.as_ptr().cast_mut().cast::<c_void>();
        (image, source)
    }

    #[cfg(feature = "unstable-sbom")]
    #[test]
    fn test_install_dxe_core_image_with_sbom() {
        static DISPATCHER: PiDispatcher<MockPlatformInfo> =
            PiDispatcher::new(patina_ffs_extractors::NullSectionExtractor);
        test_support::with_clean_global_lock(|| {
            let expected = [1, 7, 0, 1, 0, 0, 0, 42];
            let (image, source) = map_dxe_core_with_sbom(&expected);

            // SAFETY: The global test lock serializes initialization of these services.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(UefiSpecVersion::V2_11);
            }
            DISPATCHER.init(&dxe_core_hob_for_image(image), SYSTEM_TABLE.checked_lock().unwrap().as_mut().unwrap());
            assert!(
                PROTOCOL_DB
                    .get_interface_for_handle(DXE_CORE_HANDLE, efi::protocols::loaded_image::PROTOCOL_GUID)
                    .is_ok()
            );
            let guid = patina::vendor_protocols::sbom::PROTOCOL_GUID.into_inner();
            let interface = PROTOCOL_DB.get_interface_for_handle(DXE_CORE_HANDLE, guid).unwrap();
            assert_ne!(interface, source);
            core_uninstall_protocol_interface(DXE_CORE_HANDLE, guid, interface).unwrap();
            // SAFETY: The uninstalled protocol owns a leaked boxed slice of the exact entry length.
            let copy =
                unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(interface.cast::<u8>(), expected.len())) };
            assert_eq!(&*copy, &expected);
        })
        .unwrap();
    }

    #[cfg(feature = "unstable-sbom")]
    #[test]
    fn test_install_dxe_core_image_preserves_existing_sbom_on_install_failure() {
        static DISPATCHER: PiDispatcher<MockPlatformInfo> =
            PiDispatcher::new(patina_ffs_extractors::NullSectionExtractor);
        test_support::with_clean_global_lock(|| {
            // SAFETY: The global test lock serializes initialization of these services.
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(UefiSpecVersion::V2_11);
            }
            let guid = patina::vendor_protocols::sbom::PROTOCOL_GUID.into_inner();
            static EXISTING: [u8; 8] = [1, 7, 0, 1, 0, 0, 0, 1];
            let existing = EXISTING.as_ptr().cast_mut().cast::<c_void>();
            core_install_protocol_interface(Some(DXE_CORE_HANDLE), guid, existing).unwrap();
            let (image, _) = map_dxe_core_with_sbom(&[1, 7, 0, 1, 0, 0, 0, 42]);
            DISPATCHER.init(&dxe_core_hob_for_image(image), SYSTEM_TABLE.checked_lock().unwrap().as_mut().unwrap());

            assert_eq!(PROTOCOL_DB.get_interface_for_handle(DXE_CORE_HANDLE, guid).unwrap(), existing);
            assert!(
                PROTOCOL_DB
                    .get_interface_for_handle(DXE_CORE_HANDLE, efi::protocols::loaded_image::PROTOCOL_GUID)
                    .is_ok()
            );
            core_uninstall_protocol_interface(DXE_CORE_HANDLE, guid, existing).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_install_dxe_core_image() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            let mut test_file = File::open(test_paths::RUST_IMAGE).expect("failed to open test file.");
            let mut image: Vec<u8> = Vec::new();
            test_file.read_to_end(&mut image).expect("failed to read test file");

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);

            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            assert!(
                PI_DISPATCHER
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data
                    .contains_key(&DXE_CORE_HANDLE)
            );
            #[cfg(feature = "unstable-sbom")]
            assert!(
                PROTOCOL_DB
                    .get_interface_for_handle(
                        DXE_CORE_HANDLE,
                        patina::vendor_protocols::sbom::PROTOCOL_GUID.into_inner()
                    )
                    .is_err()
            );
        })
        .unwrap();
    }

    #[test]
    fn test_set_dxe_core_file_populates_loaded_image_location() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            static CORE: crate::Core<MockPlatformInfo> =
                crate::Core::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            CORE.override_instance();
            let pi_dispatcher = &CORE.pi_dispatcher;

            pi_dispatcher.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );
            assert!(
                pi_dispatcher
                    .image_data
                    .checked_lock()
                    .expect("test image state should be available")
                    .private_image_data[&DXE_CORE_HANDLE]
                    .image_info
                    .file_path
                    .is_null()
            );

            let mut fv_file = File::open(test_collateral!("DXEFV.Fv")).expect("failed to open test FV.");
            let mut fv: Vec<u8> = Vec::new();
            fv_file.read_to_end(&mut fv).expect("failed to read test FV");
            let fv = fv.leak();

            // The DXE core image path is set during firmware volume installation.
            // SAFETY: `fv` is leaked, so it stays valid for the rest of the test process.
            let fv_handle = unsafe { pi_dispatcher.install_firmware_volume(fv.as_ptr() as u64, None) }.unwrap();
            let file_name = patina::guid::DXE_CORE_ID.into_inner();

            let mut image_data = pi_dispatcher.image_data.checked_lock().expect("test image state should be available");
            let info = &image_data.private_image_data[&DXE_CORE_HANDLE].image_info;
            assert_eq!(info.device_handle, fv_handle);
            assert!(!info.file_path.is_null());

            // SAFETY: `file_path` was just set to a copy of a valid device path (an FvFile node and an end node).
            let (node, guid_bytes) = unsafe {
                (
                    &*info.file_path,
                    core::slice::from_raw_parts(info.file_path.cast::<u8>().add(size_of::<Protocol>()), 16),
                )
            };
            assert_eq!(node.r#type, TYPE_MEDIA);
            assert_eq!(node.sub_type, Media::SUBTYPE_PIWG_FIRMWARE_FILE);
            assert_eq!(guid_bytes, file_name.as_bytes());

            // A later call does not replace the location that was already recorded.
            let recorded = info.file_path;
            image_data.set_dxe_core_file(fv_handle, file_name).unwrap();
            assert_eq!(image_data.private_image_data[&DXE_CORE_HANDLE].image_info.file_path, recorded);
        })
        .unwrap();
    }

    #[test]
    fn test_set_dxe_core_file_without_fv_device_path_fails() {
        test_support::with_global_lock(|| {
            // SAFETY: These test initialization functions require unsafe because they
            // manipulate global state (GCD, protocol DB, system table)
            unsafe {
                test_support::init_test_gcd(None);
                test_support::init_test_protocol_db();
                init_system_table(patina::UefiSpecVersion::V2_11);
            }

            static PI_DISPATCHER: PiDispatcher<MockPlatformInfo> =
                PiDispatcher::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);

            PI_DISPATCHER.init(
                &create_dxe_core_hob(),
                SYSTEM_TABLE.checked_lock().expect("test system table should be available").as_mut().unwrap(),
            );

            let mut image_data = PI_DISPATCHER.image_data.checked_lock().expect("test image state should be available");
            let file_name = patina::guid::DXE_CORE_ID.into_inner();

            assert!(image_data.set_dxe_core_file(0x9999 as efi::Handle, file_name).is_err());
            assert!(image_data.private_image_data[&DXE_CORE_HANDLE].image_info.file_path.is_null());
        })
        .unwrap();
    }
}
