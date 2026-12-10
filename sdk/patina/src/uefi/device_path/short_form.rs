//! Expansion of short-form device paths.
//!
//! [UEFI Spec Documentation: 3.1.2. Load Option Processing](https://uefi.org/specs/UEFI/2.10/03_Boot_Manager.html#load-option-processing)
//!
//! [`DevicePath::expand_short_form`] decodes the first node of a short-form device path and lets
//! that node find the devices it refers to: each node type that can start a short-form device
//! path has an `expand_short_form` method that returns the full device path candidates.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::vec::Vec;
use core::{mem, ptr, slice};

use crate::{
    base::error::EfiError,
    component::service::{
        compat_memory::CompatMemoryManager,
        uefi_services::protocol::{Handle, ProtocolError, ProtocolPtr, ProtocolServices},
    },
    standard::efi::{self, protocols::usb_io},
    uefi::device_path::{
        DevicePath, DevicePathBuf,
        node::{EndEntire, FilePath, HardDrive, Uri, UsbClass, UsbWwid},
    },
};

impl DevicePath {
    /// Expand a short-form device path into the full device paths it can refer to, in the
    /// order a boot manager tries them.
    ///
    /// [UEFI Spec Documentation: 3.1.2. Load Option Processing](https://uefi.org/specs/UEFI/2.10/03_Boot_Manager.html#load-option-processing)
    ///
    /// A device path that is not short-form is returned unchanged, as the only candidate. For a
    /// short-form device path, the first node selects how the devices are searched:
    ///
    /// | First node | Matching devices | Candidate |
    /// |---|---|---|
    /// | [`HardDrive`] | Device paths with an equal hard drive node | The device path up to the hard drive node, then the nodes after the first one |
    /// | [`UsbWwid`] | USB I/O handles with the same vendor ID, product ID, interface number, and serial number suffix | The handle's device path, then the nodes after the first one |
    /// | [`UsbClass`] | USB I/O handles with the same vendor ID, product ID, class, subclass, and protocol; a field of all ones matches any value | The handle's device path, then the nodes after the first one |
    /// | [`FilePath`] | Simple file system handles: removable media, then fixed media, then file systems without block I/O | The handle's device path, then the whole short-form path |
    /// | [`Uri`] | Load file handles | The handle's device path, then the whole short-form path, so that loading it passes the short-form path to the handle's `LoadFile` |
    ///
    /// For USB, the class, subclass, and protocol come from the interface descriptor when the
    /// device descriptor class is zero. The USB WWID serial number is compared with the end of
    /// the device's serial number string in each language the device supports.
    ///
    /// When several devices match, the specification lets the boot manager pick any of them;
    /// trying the candidates in order does that. Controllers are not connected: connect them
    /// first so that the devices to search exist.
    ///
    /// Protocol discovery uses `protocols`; `compat_memory` releases the foreign pool allocations
    /// returned by USB serial-number queries. Call this at or below `TPL_NOTIFY`, before exit from
    /// boot services.
    ///
    /// # Errors
    ///
    /// - [`EfiError::InvalidParameter`] if the path has no node besides its end node.
    /// - [`EfiError::NotFound`] if no device matches.
    /// - [`EfiError::OutOfResources`] if a candidate cannot be allocated.
    /// - Any error other than [`ProtocolError::NotFound`] returned by [`ProtocolServices::locate_handles_for`].
    pub fn expand_short_form(
        &self,
        protocols: &ProtocolServices,
        compat_memory: &dyn CompatMemoryManager,
    ) -> Result<Vec<DevicePathBuf>, EfiError> {
        let Some(first_node) = self.iter().next().filter(|node| !node.header.is_type::<EndEntire>()) else {
            log::error!("Cannot expand an empty device path");
            return Err(EfiError::InvalidParameter);
        };
        if !self.is_short_form() {
            return Ok(Vec::from([self.into()]));
        }
        // The short-form device path after its first node.
        let rest = DevicePath::try_from_bytes(self.buffer.get(first_node.as_bytes().len()..).unwrap_or_default())
            .map_err(|_| EfiError::InvalidParameter)?;

        let header = first_node.header;
        let candidates = if header.is_type::<HardDrive>() {
            HardDrive::try_from(first_node)
                .map_err(|_| EfiError::InvalidParameter)?
                .expand_short_form(protocols, rest)?
        } else if header.is_type::<UsbWwid>() {
            UsbWwid::try_from(first_node).map_err(|_| EfiError::InvalidParameter)?.expand_short_form(
                protocols,
                compat_memory,
                rest,
            )?
        } else if header.is_type::<UsbClass>() {
            UsbClass::try_from(first_node)
                .map_err(|_| EfiError::InvalidParameter)?
                .expand_short_form(protocols, rest)?
        } else if header.is_type::<FilePath>() {
            FilePath::expand_short_form(protocols, self)?
        } else if header.is_type::<Uri>() {
            Uri::expand_short_form(protocols, self)?
        } else {
            log::error!("Short-form device path starts with an invalid node");
            return Err(EfiError::InvalidParameter);
        };

        if candidates.is_empty() {
            log::error!("No device matches the short-form device path");
            return Err(EfiError::NotFound);
        }
        Ok(candidates)
    }

    /// Return the handles that support `protocol`; none if no handle supports it.
    fn handles(protocols: &ProtocolServices, protocol: efi::Guid) -> Result<Vec<Handle>, EfiError> {
        match protocols.locate_handles(protocol.into()) {
            Ok(handles) => Ok(handles),
            Err(ProtocolError::NotFound) => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    /// Return a copy of the device path installed on `handle`, if it has a valid one.
    ///
    /// The device path is copied because the protocol interface can be uninstalled while the
    /// candidates are still in use.
    fn copy_device_path_from_handle(protocols: &ProtocolServices, handle: Handle) -> Option<DevicePathBuf> {
        let protocol = protocols.interface_on_handle(handle, efi::protocols::device_path::PROTOCOL_GUID.into()).ok()?;
        // SAFETY: this interface was retrieved using the Device Path protocol GUID.
        // We trust the producer to supply a valid device path and keep its buffer readable and unchanged
        // until the owned copy is made below. The lookup does not enforce that lifetime or immutability.
        unsafe { DevicePath::try_from_ptr(protocol.as_raw().cast()) }.ok().map(DevicePathBuf::from)
    }

    /// Return the USB devices that have a device path, with their USB I/O protocol.
    fn usb_devices(protocols: &ProtocolServices) -> Result<Vec<(DevicePathBuf, ProtocolPtr)>, EfiError> {
        let mut devices = Vec::new();
        for handle in Self::handles(protocols, usb_io::PROTOCOL_GUID)? {
            let Some(handle_path) = Self::copy_device_path_from_handle(protocols, handle) else {
                continue;
            };
            if let Ok(usb_io) = protocols.interface_on_handle(handle, usb_io::PROTOCOL_GUID.into()) {
                devices.push((handle_path, usb_io));
            }
        }
        Ok(devices)
    }

    /// Return `prefix` continued with `tail`.
    fn extend(mut prefix: DevicePathBuf, tail: &DevicePath) -> Result<DevicePathBuf, EfiError> {
        prefix.append_device_path(tail).map_err(|_| EfiError::OutOfResources)?;
        Ok(prefix)
    }
}

impl HardDrive {
    /// Expand a short-form device path that starts with this node: for each device path with an
    /// equal hard drive node, that path up to its hard drive node, then `rest`.
    fn expand_short_form(
        &self,
        protocols: &ProtocolServices,
        rest: &DevicePath,
    ) -> Result<Vec<DevicePathBuf>, EfiError> {
        let mut candidates = Vec::new();
        for handle in DevicePath::handles(protocols, efi::protocols::device_path::PROTOCOL_GUID)? {
            let Some(handle_path) = DevicePath::copy_device_path_from_handle(protocols, handle) else {
                continue;
            };
            let mut candidate = DevicePathBuf::new();
            for node in handle_path.iter().take_while(|node| !node.header.is_type::<EndEntire>()) {
                candidate.append(node).map_err(|_| EfiError::OutOfResources)?;
                if HardDrive::try_from(node).is_ok_and(|hard_drive| hard_drive == *self) {
                    candidate.append_device_path(rest).map_err(|_| EfiError::OutOfResources)?;
                    candidates.push(candidate);
                    break;
                }
            }
        }
        Ok(candidates)
    }
}

impl UsbWwid {
    /// Expand a short-form device path that starts with this node: for each USB device that
    /// matches this node, its device path, then `rest`.
    fn expand_short_form(
        &self,
        protocols: &ProtocolServices,
        compat_memory: &dyn CompatMemoryManager,
        rest: &DevicePath,
    ) -> Result<Vec<DevicePathBuf>, EfiError> {
        DevicePath::usb_devices(protocols)?
            .into_iter()
            .filter_map(|(handle_path, usb_io)| {
                // SAFETY: the installed USB I/O interface stays live during this immediate descriptor query.
                let usb_io = unsafe { &mut *usb_io.as_raw().cast::<usb_io::Protocol>() };
                self.matches(compat_memory, usb_io).then_some(handle_path)
            })
            .map(|handle_path| DevicePath::extend(handle_path, rest))
            .collect()
    }

    /// Maximum number of UTF-16 code units read from a USB string descriptor, which holds at
    /// most 126 characters.
    const MAX_USB_STRING_LENGTH: usize = 127;

    /// Return true if the USB device matches this node.
    ///
    /// The vendor ID, product ID, and interface number must be equal, and the device serial
    /// number string, in one of the languages the device supports, must end with this node's
    /// serial number.
    fn matches(&self, compat_memory: &dyn CompatMemoryManager, usb_io: &mut usb_io::Protocol) -> bool {
        // SAFETY: The descriptor holds only integers, so all zero bytes is a valid value.
        let mut device: usb_io::DeviceDescriptor = unsafe { mem::zeroed() };
        // SAFETY: The protocol is installed on a USB device handle, and the descriptor is writable.
        if unsafe { (usb_io.get_device_descriptor)(usb_io, &raw mut device) } != efi::Status::SUCCESS {
            return false;
        }
        if device.id_vendor != self.vendor_id || device.id_product != self.product_id || device.str_serial_number == 0 {
            return false;
        }
        // SAFETY: The descriptor holds only integers, so all zero bytes is a valid value.
        let mut interface: usb_io::InterfaceDescriptor = unsafe { mem::zeroed() };
        // SAFETY: The protocol is installed on a USB device handle, and the descriptor is writable.
        if unsafe { (usb_io.get_interface_descriptor)(usb_io, &raw mut interface) } != efi::Status::SUCCESS
            || u16::from(interface.interface_number) != self.interface
        {
            return false;
        }

        let mut serial_suffix = self.serial_number.as_slice();
        if let [rest @ .., 0] = serial_suffix {
            serial_suffix = rest;
        }
        let mut languages: *mut u16 = ptr::null_mut();
        let mut table_size = 0u16;
        // SAFETY: The protocol is installed on a USB device handle, and both outputs are writable.
        if unsafe { (usb_io.get_supported_languages)(usb_io, &raw mut languages, &raw mut table_size) }
            != efi::Status::SUCCESS
            || languages.is_null()
        {
            return false;
        }
        // SAFETY: The protocol returned a language table of `table_size` bytes, which it owns.
        let languages = unsafe { slice::from_raw_parts(languages, usize::from(table_size) / 2) };
        for &language in languages {
            let mut serial: *mut u16 = ptr::null_mut();
            // SAFETY: The protocol is installed on a USB device handle, and the output is writable.
            if unsafe { (usb_io.get_string_descriptor)(usb_io, language, device.str_serial_number, &raw mut serial) }
                != efi::Status::SUCCESS
                || serial.is_null()
            {
                continue;
            }
            // SAFETY: The protocol returned a NUL-terminated string, read up to the longest USB string.
            let length = (0..Self::MAX_USB_STRING_LENGTH).find(|&index| unsafe { serial.add(index).read() } == 0);
            let matches = length.is_some_and(|length| {
                // SAFETY: The first `length` code units of the string were just read.
                let serial = unsafe { slice::from_raw_parts(serial, length) };
                serial.ends_with(serial_suffix)
            });
            // SAFETY: The string was allocated from pool memory by the protocol, and is not used after this.
            if unsafe { compat_memory.free_pool(serial as usize) }.is_err() {
                log::warn!("Cannot free a USB serial number string");
            }
            if matches {
                return true;
            }
        }
        false
    }
}

impl UsbClass {
    /// Expand a short-form device path that starts with this node: for each USB device that
    /// matches this node, its device path, then `rest`.
    fn expand_short_form(
        &self,
        protocols: &ProtocolServices,
        rest: &DevicePath,
    ) -> Result<Vec<DevicePathBuf>, EfiError> {
        DevicePath::usb_devices(protocols)?
            .into_iter()
            .filter_map(|(handle_path, usb_io)| {
                // SAFETY: the installed USB I/O interface stays live during this immediate descriptor query.
                let usb_io = unsafe { &mut *usb_io.as_raw().cast::<usb_io::Protocol>() };
                self.matches(usb_io).then_some(handle_path)
            })
            .map(|handle_path| DevicePath::extend(handle_path, rest))
            .collect()
    }

    /// Return true if the USB device matches this node; a field of all ones matches any value.
    ///
    /// When the device descriptor class is zero, each interface declares its own class, so the
    /// class, subclass, and protocol come from the interface descriptor.
    fn matches(&self, usb_io: &mut usb_io::Protocol) -> bool {
        // SAFETY: The descriptor holds only integers, so all zero bytes is a valid value.
        let mut device: usb_io::DeviceDescriptor = unsafe { mem::zeroed() };
        // SAFETY: The protocol is installed on a USB device handle, and the descriptor is writable.
        if unsafe { (usb_io.get_device_descriptor)(usb_io, &raw mut device) } != efi::Status::SUCCESS {
            return false;
        }
        let (mut class, mut subclass, mut protocol) =
            (device.device_class, device.device_sub_class, device.device_protocol);
        if class == 0 {
            // SAFETY: The descriptor holds only integers, so all zero bytes is a valid value.
            let mut interface: usb_io::InterfaceDescriptor = unsafe { mem::zeroed() };
            // SAFETY: The protocol is installed on a USB device handle, and the descriptor is writable.
            if unsafe { (usb_io.get_interface_descriptor)(usb_io, &raw mut interface) } != efi::Status::SUCCESS {
                return false;
            }
            (class, subclass, protocol) =
                (interface.interface_class, interface.interface_sub_class, interface.interface_protocol);
        }
        (self.vendor_id == u16::MAX || self.vendor_id == device.id_vendor)
            && (self.product_id == u16::MAX || self.product_id == device.id_product)
            && (self.device_class == u8::MAX || self.device_class == class)
            && (self.device_subclass == u8::MAX || self.device_subclass == subclass)
            && (self.device_protocol == u8::MAX || self.device_protocol == protocol)
    }
}

impl FilePath {
    /// Expand `path`, a short-form device path that starts with a file path node: for each file
    /// system, its device path, then `path`. File systems on removable media come first, then
    /// those on fixed media, then those without block I/O.
    fn expand_short_form(protocols: &ProtocolServices, path: &DevicePath) -> Result<Vec<DevicePathBuf>, EfiError> {
        let (mut removable, mut fixed, mut without_block_io) = (Vec::new(), Vec::new(), Vec::new());
        for handle in DevicePath::handles(protocols, efi::protocols::simple_file_system::PROTOCOL_GUID)? {
            let Some(handle_path) = DevicePath::copy_device_path_from_handle(protocols, handle) else {
                continue;
            };
            match protocols.interface_on_handle(handle, efi::protocols::block_io::PROTOCOL_GUID.into()) {
                Ok(block_io) => {
                    // SAFETY: the installed block I/O interface and its media description remain live during
                    // this lookup; a null media pointer is treated as fixed media.
                    let media =
                        unsafe { (*block_io.as_raw().cast::<efi::protocols::block_io::Protocol>()).media.as_ref() };
                    if media.is_some_and(|media| media.removable_media) {
                        removable.push(handle_path);
                    } else {
                        fixed.push(handle_path);
                    }
                }
                Err(_) => without_block_io.push(handle_path),
            }
        }
        removable
            .into_iter()
            .chain(fixed)
            .chain(without_block_io)
            .map(|handle_path| DevicePath::extend(handle_path, path))
            .collect()
    }
}

impl Uri {
    /// Expand `path`, a short-form device path that starts with a URI node: for each load file
    /// handle, its device path, then `path`, so that loading it passes the short-form path to the
    /// handle's `LoadFile`.
    fn expand_short_form(protocols: &ProtocolServices, path: &DevicePath) -> Result<Vec<DevicePathBuf>, EfiError> {
        DevicePath::handles(protocols, efi::protocols::load_file::PROTOCOL_GUID)?
            .into_iter()
            .filter_map(|handle| DevicePath::copy_device_path_from_handle(protocols, handle))
            .map(|handle_path| DevicePath::extend(handle_path, path))
            .collect()
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;

    use super::*;
    use crate::{
        component::service::{
            compat_memory::MockCompatMemoryManager, uefi_services::protocol::MockProtocolServicesBackend,
        },
        uefi::device_path::node::{Acpi, EncodableNode, Pci, PiwgFirmwareVolume, Usb},
    };
    use alloc::boxed::Box;
    use core::ffi::c_void;

    fn path(nodes: impl IntoIterator<Item = impl EncodableNode>) -> DevicePathBuf {
        nodes.into_iter().try_fold(DevicePathBuf::new(), |mut path, node| path.append(node).map(|()| path)).unwrap()
    }

    fn join(paths: &[&DevicePathBuf]) -> DevicePathBuf {
        let mut joined = DevicePathBuf::new();
        for path in paths {
            joined.append_device_path(path).unwrap();
        }
        joined
    }

    fn hard_drive(guid: [u8; 16]) -> HardDrive {
        HardDrive::new_gpt(1, 2048, 1_000_000, guid)
    }

    fn boot_file() -> DevicePathBuf {
        path([FilePath::new("\\EFI\\BOOT\\BOOTX64.EFI")])
    }

    /// `HD(1,GPT,<guid>)/\EFI\BOOT\BOOTX64.EFI`.
    fn short_form_path(guid: [u8; 16]) -> DevicePathBuf {
        join(&[&path([hard_drive(guid)]), &boot_file()])
    }

    /// `PciRoot(0)/Pci(0x1D,0)/HD(1,GPT,<guid>)`.
    fn disk_path(guid: [u8; 16]) -> DevicePathBuf {
        join(&[&path([Acpi::new_pci_root(0)]), &path([Pci { function: 0, device: 0x1D }]), &path([hard_drive(guid)])])
    }

    /// `PciRoot(0)/Pci(0x14,0)/USB(<port>,0)`.
    fn usb_path(port: u8) -> DevicePathBuf {
        join(&[
            &path([Acpi::new_pci_root(0)]),
            &path([Pci { function: 0, device: 0x14 }]),
            &path([Usb { parent_port_number: port, interface_number: 0 }]),
        ])
    }

    extern "efiapi" fn unsupported_control_transfer(
        _: *mut usb_io::Protocol,
        _: *mut usb_io::DeviceRequest,
        _: usb_io::DataDirection,
        _: u32,
        _: *mut c_void,
        _: usize,
        _: *mut u32,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_bulk_transfer(
        _: *mut usb_io::Protocol,
        _: u8,
        _: *mut c_void,
        _: *mut usize,
        _: usize,
        _: *mut u32,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_async_interrupt_transfer(
        _: *mut usb_io::Protocol,
        _: u8,
        _: efi::Boolean,
        _: usize,
        _: usize,
        _: Option<usb_io::AsyncUsbTransferCallback>,
        _: *mut c_void,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_isochronous_transfer(
        _: *mut usb_io::Protocol,
        _: u8,
        _: *mut c_void,
        _: usize,
        _: *mut u32,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_async_isochronous_transfer(
        _: *mut usb_io::Protocol,
        _: u8,
        _: *mut c_void,
        _: usize,
        _: usb_io::AsyncUsbTransferCallback,
        _: *mut c_void,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_get_config_descriptor(
        _: *mut usb_io::Protocol,
        _: *mut usb_io::ConfigDescriptor,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_get_endpoint_descriptor(
        _: *mut usb_io::Protocol,
        _: u8,
        _: *mut usb_io::EndpointDescriptor,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn unsupported_port_reset(_: *mut usb_io::Protocol) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    /// A USB I/O protocol whose functions read the descriptors that follow it.
    #[repr(C)]
    struct MockUsb {
        protocol: usb_io::Protocol,
        device: usb_io::DeviceDescriptor,
        interface: usb_io::InterfaceDescriptor,
        serial: Vec<u16>,
        languages: Vec<u16>,
    }

    fn mock_usb(this: *mut usb_io::Protocol) -> &'static MockUsb {
        // SAFETY: Test code - every protocol is the first field of a leaked MockUsb.
        unsafe { &*this.cast::<MockUsb>() }
    }

    extern "efiapi" fn get_device_descriptor(
        this: *mut usb_io::Protocol,
        descriptor: *mut usb_io::DeviceDescriptor,
    ) -> efi::Status {
        // SAFETY: Test code - the caller passes a valid descriptor.
        unsafe { descriptor.write(mock_usb(this).device) };
        efi::Status::SUCCESS
    }

    extern "efiapi" fn get_interface_descriptor(
        this: *mut usb_io::Protocol,
        descriptor: *mut usb_io::InterfaceDescriptor,
    ) -> efi::Status {
        // SAFETY: Test code - the caller passes a valid descriptor.
        unsafe { descriptor.write(mock_usb(this).interface) };
        efi::Status::SUCCESS
    }

    extern "efiapi" fn get_string_descriptor(
        this: *mut usb_io::Protocol,
        _lang_id: u16,
        _string_id: u8,
        string: *mut *mut u16,
    ) -> efi::Status {
        // SAFETY: Test code - the caller passes a valid output pointer; free_pool is a no-op.
        unsafe { string.write(mock_usb(this).serial.as_ptr().cast_mut()) };
        efi::Status::SUCCESS
    }

    extern "efiapi" fn get_supported_languages(
        this: *mut usb_io::Protocol,
        table: *mut *mut u16,
        size: *mut u16,
    ) -> efi::Status {
        let languages = &mock_usb(this).languages;
        // SAFETY: Test code - the caller passes valid output pointers.
        unsafe {
            table.write(languages.as_ptr().cast_mut());
            size.write(u16::try_from(languages.len() * 2).unwrap());
        }
        efi::Status::SUCCESS
    }

    fn usb_device(vendor_id: u16, product_id: u16, class: [u8; 3], interface: [u8; 3], serial: &str) -> MockUsb {
        let mut serial = serial.encode_utf16().collect::<Vec<_>>();
        serial.push(0);
        MockUsb {
            protocol: usb_io::Protocol {
                control_transfer: unsupported_control_transfer,
                bulk_transfer: unsupported_bulk_transfer,
                async_interrupt_transfer: unsupported_async_interrupt_transfer,
                sync_interrupt_transfer: unsupported_bulk_transfer,
                isochronous_transfer: unsupported_isochronous_transfer,
                async_isochronous_transfer: unsupported_async_isochronous_transfer,
                get_device_descriptor,
                get_config_descriptor: unsupported_get_config_descriptor,
                get_interface_descriptor,
                get_endpoint_descriptor: unsupported_get_endpoint_descriptor,
                get_string_descriptor,
                get_supported_languages,
                port_reset: unsupported_port_reset,
            },
            device: usb_io::DeviceDescriptor {
                device_class: class[0],
                device_sub_class: class[1],
                device_protocol: class[2],
                id_vendor: vendor_id,
                id_product: product_id,
                str_serial_number: 3,
                length: 18,
                descriptor_type: 1,
                bcd_usb: 0x0200,
                max_packet_size0: 64,
                bcd_device: 0,
                str_manufacturer: 0,
                str_product: 0,
                num_configurations: 1,
            },
            interface: usb_io::InterfaceDescriptor {
                interface_number: 0,
                interface_class: interface[0],
                interface_sub_class: interface[1],
                interface_protocol: interface[2],
                length: 9,
                descriptor_type: 4,
                alternate_setting: 0,
                num_endpoints: 0,
                interface: 0,
            },
            serial,
            languages: Vec::from([0x0409]),
        }
    }

    extern "efiapi" fn reset(_: *mut efi::protocols::block_io::Protocol, _: efi::Boolean) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn transfer(
        _: *mut efi::protocols::block_io::Protocol,
        _: u32,
        _: efi::Lba,
        _: usize,
        _: *mut c_void,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn flush(_: *mut efi::protocols::block_io::Protocol) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    fn block_io(removable: bool) -> &'static mut efi::protocols::block_io::Protocol {
        let media = Box::leak(Box::new(efi::protocols::block_io::Media {
            media_id: 0,
            removable_media: removable,
            media_present: true,
            logical_partition: false,
            read_only: false,
            write_caching: false,
            block_size: 512,
            io_align: 0,
            last_block: 0,
            lowest_aligned_lba: 0,
            logical_blocks_per_physical_block: 1,
            optimal_transfer_length_granularity: 0,
        }));
        Box::leak(Box::new(efi::protocols::block_io::Protocol {
            revision: 0,
            media,
            reset,
            read_blocks: transfer,
            write_blocks: transfer,
            flush_blocks: flush,
        }))
    }

    /// A handle of the mocked system and the protocols installed on it.
    #[derive(Default)]
    struct Device {
        path: Option<DevicePathBuf>,
        usb: Option<MockUsb>,
        file_system: bool,
        removable: Option<bool>,
        load_file: bool,
    }

    impl Device {
        fn with_path(path: DevicePathBuf) -> Self {
            Self { path: Some(path), ..Default::default() }
        }
    }

    struct TestServices {
        protocol: ProtocolServices,
        compat_memory: MockCompatMemoryManager,
    }

    impl Default for TestServices {
        fn default() -> Self {
            Self {
                protocol: ProtocolServices::new(MockProtocolServicesBackend::new()),
                compat_memory: MockCompatMemoryManager::new(),
            }
        }
    }

    /// Service mocks that return the handles supporting a protocol and the interfaces of each handle.
    /// Handle `n` is `devices[n - 1]`.
    fn mock_system(devices: Vec<Device>) -> TestServices {
        let mut paths: Vec<Option<usize>> = Vec::new();
        let mut usb_addresses: Vec<Option<usize>> = Vec::new();
        let mut block_ios: Vec<Option<usize>> = Vec::new();
        // The protocols each handle supports: device path, USB I/O, simple file system, load file.
        let mut protocols: Vec<[bool; 4]> = Vec::new();
        for device in devices {
            protocols.push([device.path.is_some(), device.usb.is_some(), device.file_system, device.load_file]);
            paths
                .push(device.path.map(|path| Box::leak(path.as_bytes().to_vec().into_boxed_slice()).as_ptr() as usize));
            usb_addresses.push(device.usb.map(|usb| ptr::from_mut(Box::leak(Box::new(usb))) as usize));
            block_ios.push(device.removable.map(|removable| ptr::from_mut(block_io(removable)) as usize));
        }
        let supports = move |guid: crate::BinaryGuid, index: usize| -> bool {
            let [path, usb, file_system, load_file] = protocols[index];
            (guid == efi::protocols::device_path::PROTOCOL_GUID && path)
                || (guid == usb_io::PROTOCOL_GUID && usb)
                || (guid == efi::protocols::simple_file_system::PROTOCOL_GUID && file_system)
                || (guid == efi::protocols::load_file::PROTOCOL_GUID && load_file)
        };
        let count = paths.len();
        let mut mock = TestServices::default();
        mock.compat_memory.expect_free_pool().returning(|_| Ok(()));
        let mut protocol = MockProtocolServicesBackend::new();
        protocol.expect_locate_handles().returning(move |guid| {
            Ok((0..count)
                .filter(|&index| supports(guid, index))
                .map(|index| Handle::from_raw((index + 1) as efi::Handle).unwrap())
                .collect())
        });
        protocol.expect_interface_on_handle().returning(move |handle, guid| {
            let index = handle.as_raw() as usize - 1;
            let interfaces = if guid == efi::protocols::device_path::PROTOCOL_GUID {
                &paths
            } else if guid == usb_io::PROTOCOL_GUID {
                &usb_addresses
            } else if guid == efi::protocols::block_io::PROTOCOL_GUID {
                &block_ios
            } else {
                return Err(ProtocolError::Unsupported);
            };
            interfaces
                .get(index)
                .copied()
                .flatten()
                .and_then(|address| ProtocolPtr::from_raw(address as *mut c_void))
                .ok_or(ProtocolError::Unsupported)
        });
        mock.protocol = ProtocolServices::new(protocol);
        mock
    }

    #[test]
    fn test_device_path_is_short_form() {
        assert!(short_form_path([0xaa; 16]).is_short_form());
        assert!(boot_file().is_short_form());
        assert!(path([Uri { uri: "http://a/b.efi".into() }]).is_short_form());
        assert!(
            path([UsbWwid { interface: 0, vendor_id: 1, product_id: 2, serial_number: Vec::from([0x41]) }])
                .is_short_form()
        );
        assert!(
            path([UsbClass {
                vendor_id: u16::MAX,
                product_id: u16::MAX,
                device_class: u8::MAX,
                device_subclass: u8::MAX,
                device_protocol: u8::MAX,
            }])
            .is_short_form()
        );
        assert!(!disk_path([0xaa; 16]).is_short_form());
        assert!(!path([Pci { function: 0, device: 0x1D }]).is_short_form());
        assert!(!path([PiwgFirmwareVolume { fv_name: crate::BinaryGuid::from_bytes(&[0x11; 16]) }]).is_short_form());
        assert!(!path([EndEntire]).is_short_form());
    }

    #[test]
    fn test_device_path_expand_short_form_full_path_is_unchanged() {
        let full = disk_path([0xaa; 16]);
        let mock = TestServices::default();
        assert_eq!(full.expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [full]);
    }

    #[test]
    fn test_device_path_expand_short_form_rejects_empty_path() {
        let mock = TestServices::default();
        assert_eq!(
            path([EndEntire]).expand_short_form(&mock.protocol, &mock.compat_memory),
            Err(EfiError::InvalidParameter)
        );
    }

    #[test]
    fn test_device_path_expand_short_form_matches_hard_drive() {
        let guid = [0xaa; 16];
        let file_system = join(&[&disk_path(guid), &path([FilePath::new("\\ignored")])]);
        let mock = mock_system(Vec::from([
            Device::default(),
            Device::with_path(disk_path([0xbb; 16])),
            Device::with_path(file_system),
        ]));
        let expected = join(&[&disk_path(guid), &boot_file()]);
        assert_eq!(short_form_path(guid).expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [expected]);
    }

    #[test]
    fn test_device_path_expand_short_form_requires_full_identity() {
        let guid = [0xaa; 16];
        let other_partition =
            join(&[&path([Acpi::new_pci_root(0)]), &path([HardDrive::new_gpt(2, 2048, 1_000_000, guid)])]);
        let mock = mock_system(Vec::from([Device::with_path(other_partition)]));
        assert_eq!(
            short_form_path(guid).expand_short_form(&mock.protocol, &mock.compat_memory),
            Err(EfiError::NotFound)
        );
    }

    #[test]
    fn test_device_path_expand_short_form_returns_every_match() {
        let guid = [0xaa; 16];
        let second = join(&[&path([Acpi::new_pci_root(1)]), &path([hard_drive(guid)])]);
        let mock = mock_system(Vec::from([Device::with_path(disk_path(guid)), Device::with_path(second.clone())]));
        let expected = [join(&[&disk_path(guid), &boot_file()]), join(&[&second, &boot_file()])];
        assert_eq!(short_form_path(guid).expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), expected);
    }

    #[test]
    fn test_device_path_expand_short_form_reports_locate_errors() {
        let mut protocol = MockProtocolServicesBackend::new();
        protocol.expect_locate_handles().returning(|_| Err(ProtocolError::NotFound));
        let mock = TestServices { protocol: ProtocolServices::new(protocol), ..Default::default() };
        assert_eq!(
            short_form_path([0xaa; 16]).expand_short_form(&mock.protocol, &mock.compat_memory),
            Err(EfiError::NotFound)
        );

        let mut protocol = MockProtocolServicesBackend::new();
        protocol.expect_locate_handles().returning(|_| Err(ProtocolError::DeviceError));
        let mock = TestServices { protocol: ProtocolServices::new(protocol), ..Default::default() };
        assert_eq!(
            short_form_path([0xaa; 16]).expand_short_form(&mock.protocol, &mock.compat_memory),
            Err(EfiError::DeviceError)
        );
    }

    #[test]
    fn test_device_path_expand_short_form_matches_usb_wwid() {
        let wwid = UsbWwid {
            interface: 0,
            vendor_id: 0x1234,
            product_id: 0x5678,
            serial_number: "123456".encode_utf16().collect(),
        };
        let short_form = join(&[&path([wwid]), &boot_file()]);
        let devices = Vec::from([
            // Wrong serial number.
            Device {
                usb: Some(usb_device(0x1234, 0x5678, [0; 3], [8, 6, 0x50], "SN-999")),
                ..Device::with_path(usb_path(1))
            },
            // The WWID holds the end of the serial number.
            Device {
                usb: Some(usb_device(0x1234, 0x5678, [0; 3], [8, 6, 0x50], "SN-123456")),
                ..Device::with_path(usb_path(2))
            },
            // Wrong product.
            Device {
                usb: Some(usb_device(0x1234, 0x0001, [0; 3], [8, 6, 0x50], "123456")),
                ..Device::with_path(usb_path(3))
            },
        ]);
        let expected = join(&[&usb_path(2), &boot_file()]);
        let mock = mock_system(devices);
        assert_eq!(short_form.expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [expected]);
    }

    #[test]
    fn test_device_path_short_form_wwid_empty_suffix_requires_serial_descriptor() {
        let mut missing = usb_device(1, 2, [0; 3], [0; 3], "");
        missing.device.str_serial_number = 0;
        let mock = mock_system(Vec::from([
            Device { usb: Some(missing), ..Device::with_path(usb_path(1)) },
            Device { usb: Some(usb_device(1, 2, [0; 3], [0; 3], "SN-123")), ..Device::with_path(usb_path(2)) },
        ]));
        for serial_number in [Vec::new(), Vec::from([0])] {
            let short_form = path([UsbWwid { interface: 0, vendor_id: 1, product_id: 2, serial_number }]);
            assert_eq!(short_form.expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [usb_path(2)]);
        }
    }

    #[test]
    fn test_device_path_short_form_wwid_frees_serial_with_compat_memory() {
        for fail_free in [false, true] {
            let usb = usb_device(1, 2, [0; 3], [0; 3], "SN-123");
            let serial_address = usb.serial.as_ptr() as usize;
            let mut mock = mock_system(Vec::from([Device { usb: Some(usb), ..Device::with_path(usb_path(1)) }]));
            mock.compat_memory = MockCompatMemoryManager::new();
            mock.compat_memory.expect_free_pool().once().withf(move |address| *address == serial_address).returning(
                move |_| {
                    if fail_free { Err(crate::component::service::memory::MemoryError::InvalidAddress) } else { Ok(()) }
                },
            );
            let short_form = path([UsbWwid {
                interface: 0,
                vendor_id: 1,
                product_id: 2,
                serial_number: "123".encode_utf16().collect(),
            }]);
            assert_eq!(short_form.expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [usb_path(1)]);
        }
    }

    #[test]
    fn test_device_path_expand_short_form_matches_usb_class() {
        let mass_storage = UsbClass {
            vendor_id: u16::MAX,
            product_id: u16::MAX,
            device_class: 8,
            device_subclass: u8::MAX,
            device_protocol: 0x50,
        };
        let devices = || {
            Vec::from([
                // A HID device.
                Device { usb: Some(usb_device(1, 1, [0; 3], [3, 1, 1], "a")), ..Device::with_path(usb_path(1)) },
                // The device class is zero, so the interface descriptor declares the class.
                Device { usb: Some(usb_device(2, 2, [0; 3], [8, 6, 0x50], "b")), ..Device::with_path(usb_path(2)) },
                // The device descriptor declares the class.
                Device { usb: Some(usb_device(3, 3, [8, 6, 0x50], [0; 3], "c")), ..Device::with_path(usb_path(3)) },
            ])
        };
        let expected = [usb_path(2), usb_path(3)];
        let mock = mock_system(devices());
        assert_eq!(
            path([mass_storage.clone()]).expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(),
            expected
        );

        let vendor_two = UsbClass { vendor_id: 2, ..mass_storage };
        let mock = mock_system(devices());
        assert_eq!(path([vendor_two]).expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [usb_path(2)]);
    }

    #[test]
    fn test_device_path_expand_short_form_orders_file_systems() {
        let fixed = disk_path([1; 16]);
        let removable = usb_path(1);
        let no_block_io = path([Acpi::new_pci_root(7)]);
        let mock = mock_system(Vec::from([
            Device { file_system: true, removable: Some(false), ..Device::with_path(fixed.clone()) },
            Device { file_system: true, ..Device::with_path(no_block_io.clone()) },
            Device { file_system: true, removable: Some(true), ..Device::with_path(removable.clone()) },
            // Not a file system.
            Device { removable: Some(true), ..Device::with_path(path([Acpi::new_pci_root(8)])) },
        ]));
        let expected =
            [join(&[&removable, &boot_file()]), join(&[&fixed, &boot_file()]), join(&[&no_block_io, &boot_file()])];
        assert_eq!(boot_file().expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), expected);
    }

    #[test]
    fn test_device_path_expand_short_form_uses_load_file_handles() {
        let uri = path([Uri { uri: "http://192.168.0.1/boot.efi".into() }]);
        let network = path([Acpi::new_pci_root(3)]);
        let mock = mock_system(Vec::from([
            Device { load_file: true, ..Device::with_path(network.clone()) },
            Device::with_path(disk_path([1; 16])),
        ]));
        assert_eq!(uri.expand_short_form(&mock.protocol, &mock.compat_memory).unwrap(), [join(&[&network, &uri])]);
    }

    #[test]
    fn test_device_path_short_form_handles_treats_not_found_as_empty() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().returning(|_| Err(ProtocolError::NotFound));
        assert_eq!(DevicePath::handles(&ProtocolServices::new(mock), usb_io::PROTOCOL_GUID), Ok(Vec::new()));

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().returning(|_| Err(ProtocolError::DeviceError));
        assert_eq!(
            DevicePath::handles(&ProtocolServices::new(mock), usb_io::PROTOCOL_GUID),
            Err(EfiError::DeviceError)
        );
    }

    #[test]
    fn test_device_path_short_form_extend() {
        let prefix = disk_path([1; 16]);
        assert_eq!(DevicePath::extend(prefix.clone(), &boot_file()).unwrap(), join(&[&prefix, &boot_file()]));
    }

    #[test]
    fn test_device_path_short_form_usb_devices_skip_handles_without_device_path() {
        let mock = mock_system(Vec::from([
            Device { usb: Some(usb_device(1, 1, [0; 3], [0; 3], "a")), ..Device::default() },
            Device { usb: Some(usb_device(2, 2, [0; 3], [0; 3], "b")), ..Device::with_path(usb_path(2)) },
        ]));
        let devices = DevicePath::usb_devices(&mock.protocol).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].0, usb_path(2));
    }

    /// The hard drive candidate keeps the device path up to its hard drive node only.
    #[test]
    fn test_device_path_short_form_hard_drive_keeps_path_up_to_its_node() {
        let guid = [0xaa; 16];
        let installed = join(&[&disk_path(guid), &path([FilePath::new("\\ignored")])]);
        let mock = mock_system(Vec::from([Device::with_path(installed)]));
        let rest = path([FilePath::new("\\a.efi")]);
        assert_eq!(
            hard_drive(guid).expand_short_form(&mock.protocol, &rest).unwrap(),
            [join(&[&disk_path(guid), &rest])]
        );
    }

    /// Without a matching device, each node returns no candidates; only the dispatcher reports
    /// `NotFound`.
    #[test]
    fn test_device_path_short_form_nodes_return_no_candidates_without_devices() {
        let mock = mock_system(Vec::from([Device::with_path(disk_path([1; 16]))]));
        let rest = boot_file();
        let wwid = UsbWwid { interface: 0, vendor_id: 1, product_id: 2, serial_number: Vec::from([0x41]) };
        let class = UsbClass {
            vendor_id: u16::MAX,
            product_id: u16::MAX,
            device_class: u8::MAX,
            device_subclass: u8::MAX,
            device_protocol: u8::MAX,
        };
        let uri = path([Uri { uri: "http://a/b.efi".into() }]);

        assert_eq!(hard_drive([0xaa; 16]).expand_short_form(&mock.protocol, &rest), Ok(Vec::new()));
        assert_eq!(wwid.expand_short_form(&mock.protocol, &mock.compat_memory, &rest), Ok(Vec::new()));
        assert_eq!(class.expand_short_form(&mock.protocol, &rest), Ok(Vec::new()));
        assert_eq!(FilePath::expand_short_form(&mock.protocol, &boot_file()), Ok(Vec::new()));
        assert_eq!(Uri::expand_short_form(&mock.protocol, &uri), Ok(Vec::new()));
    }
}
