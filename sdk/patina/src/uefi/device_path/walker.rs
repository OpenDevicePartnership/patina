//! UEFI Device Path Utilities
//!
//! This library provides various utilities for interacting with and parsing UEFI device paths.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use crate::standard::efi::protocols::device_path::{End, Hardware, Media, Protocol};
use alloc::{boxed::Box, string::String, vec, vec::Vec};
use core::{
    fmt::Write,
    marker::PhantomData,
    mem::size_of_val,
    ptr::{NonNull, slice_from_raw_parts},
    slice::from_raw_parts,
};

use crate::standard::efi;

/// Minimum length in bytes of a device path node.
///
/// Every node begins with a 4-byte header (type, sub-type, and length fields), so a node whose
/// `length` field is smaller than this is malformed.
const DEVICE_PATH_NODE_MIN_LENGTH: usize = core::mem::size_of::<Protocol>();

/// Returns the count of nodes and size (in bytes) of the given device path.
///
/// count and size outputs both include the terminating end node. A
/// multi-instance device path is walked to its End Entire node, so every
/// instance and each End Instance node is included.
///
/// ## SAFETY
///
/// `device_path` input must point to readable memory containing
/// a well-formed device path that conforms to UEFI spec 2.11 section 10.
///
/// ## Examples
///
/// ```
/// #![feature(pointer_byte_offsets)]
/// use patina::uefi::device_path::walker::device_path_node_count;
/// use patina::standard::efi;
/// let device_path_bytes = [
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6,  //length[0]
///   0x0,  //length[1]
///   0x0,  //func
///   0x1C, //device
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6, //length[0]
///   0x0, //length[1]
///   0x0, //func
///   0x0, //device
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6, //length[0]
///   0x0, //length[1]
///   0x2, //func
///   0x0, //device
///   efi::protocols::device_path::TYPE_END,
///   efi::protocols::device_path::End::SUBTYPE_ENTIRE,
///   0x4,  //length[0]
///   0x00, //length[1]
/// ];
/// let device_path_ptr = core::ptr::NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
/// let (nodes, length) = device_path_node_count(device_path_ptr).unwrap();
/// assert_eq!(nodes, 4);
/// assert_eq!(length, device_path_bytes.len());
/// ```
///
pub fn device_path_node_count(
    device_path: NonNull<efi::protocols::device_path::Protocol>,
) -> Result<(usize, usize), efi::Status> {
    let mut node_count = 0;
    let mut dev_path_size: usize = 0;
    let mut current_node_ptr = device_path.as_ptr();
    loop {
        // SAFETY: caller must guarantee that device_path is a valid pointer to
        // a well-formed device path as described in the function documentation above.
        let current_node = unsafe { current_node_ptr.read_unaligned() };
        let current_length: usize = u16::from_le_bytes(current_node.length).into();
        if current_length < DEVICE_PATH_NODE_MIN_LENGTH {
            return Err(efi::Status::INVALID_PARAMETER);
        }
        node_count += 1;
        dev_path_size += current_length;

        // SAFETY: `current_node` is a local copy, so the pointer is valid and
        // aligned.
        if unsafe { is_device_path_end(&raw const current_node) } {
            break;
        }

        let offset = current_length.try_into().map_err(|_| efi::Status::INVALID_PARAMETER)?;
        // SAFETY: caller must guarantee that device_path is well formed
        current_node_ptr = unsafe { current_node_ptr.byte_offset(offset) };
    }
    Ok((node_count, dev_path_size))
}

/// Copies the device path from the given pointer into a Boxed [u8] slice.
pub fn copy_device_path_to_boxed_slice(
    device_path: NonNull<efi::protocols::device_path::Protocol>,
) -> Result<Box<[u8]>, efi::Status> {
    let dp_slice = device_path_as_slice(device_path)?;
    Ok(dp_slice.to_vec().into_boxed_slice())
}

/// Returns the `device_path` as a byte slice.
pub fn device_path_as_slice(
    device_path: NonNull<efi::protocols::device_path::Protocol>,
) -> Result<&'static [u8], efi::Status> {
    let (_, byte_count) = device_path_node_count(device_path)?;
    // SAFETY: Caller must ensure that device_path is valid, that device_path
    // will remain valid for lifetime of slice and that byte_count is valid
    unsafe { Ok(from_raw_parts(device_path.cast::<u8>().as_ptr(), byte_count)) }
}

/// Computes the remaining device path and the number of nodes in common for two device paths.
///
/// if device path `a` is a prefix of or identical to device path `b`, result is Some(pointer to the portion of
/// device path `b` that remains after removing device path `a`, `nodes_in_common`).
/// if device path `a` is not a prefix of device path `b` (i.e. the first node in `a` that is different from
/// `b` is not an end node), then the result is None.
///
/// note: `nodes_in_common` does not count the terminating end node.
///
/// ## Safety
///
/// `a` and `b` must reference well-formed UEFI device paths (i.e. terminated by an End node and
/// with valid node lengths). The memory backing `b` must remain valid for the lifetime of the
/// returned pointer.
///
///
/// ## Examples
///
/// ```
/// #![feature(pointer_byte_offsets)]
/// use patina::uefi::device_path::walker::{device_path_node_count, remaining_device_path};
/// use core::mem::size_of;
/// use patina::standard::efi;
/// let device_path_a_bytes = [
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6,  //length[0]
///   0x0,  //length[1]
///   0x0,  //func
///   0x1C, //device
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6, //length[0]
///   0x0, //length[1]
///   0x0, //func
///   0x0, //device
///   efi::protocols::device_path::TYPE_END,
///   efi::protocols::device_path::End::SUBTYPE_ENTIRE,
///   0x4,  //length[0]
///   0x00, //length[1]
/// ];
/// let device_path_a = unsafe {
///   core::ptr::NonNull::new_unchecked(device_path_a_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol)
/// };
/// let device_path_b_bytes = [
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6,  //length[0]
///   0x0,  //length[1]
///   0x0,  //func
///   0x1C, //device
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6, //length[0]
///   0x0, //length[1]
///   0x0, //func
///   0x0, //device
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6, //length[0]
///   0x0, //length[1]
///   0x2, //func
///   0x0, //device
///   efi::protocols::device_path::TYPE_END,
///   efi::protocols::device_path::End::SUBTYPE_ENTIRE,
///   0x4,  //length[0]
///   0x00, //length[1]
/// ];
/// let device_path_b = unsafe {
///   core::ptr::NonNull::new_unchecked(device_path_b_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol)
/// };
/// let device_path_c_bytes = [
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6,  //length[0]
///   0x0,  //length[1]
///   0x0,  //func
///   0x0A, //device
///   efi::protocols::device_path::TYPE_END,
///   efi::protocols::device_path::End::SUBTYPE_ENTIRE,
///   0x4,  //length[0]
///   0x00, //length[1]
/// ];
/// let device_path_c = unsafe {
///   core::ptr::NonNull::new_unchecked(device_path_c_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol)
/// };
/// // a is a prefix of b.
/// let result = unsafe { remaining_device_path(device_path_a, device_path_b) };
/// assert!(result.is_some());
/// let (remaining, matching_nodes) = result.unwrap();
/// // the remaining device path of b after going past the prefix in a should start at the size of a in bytes minus the size of the end node.
/// let a_path_length = device_path_node_count(device_path_a).unwrap();
/// let offset = a_path_length.1 - size_of::<efi::protocols::device_path::End>();
/// let offset = offset.try_into().unwrap();
/// let expected_ptr =
///   unsafe { device_path_b_bytes.as_ptr().byte_offset(offset) } as *mut efi::protocols::device_path::Protocol;
/// assert_eq!(remaining.as_ptr(), expected_ptr);
/// assert_eq!(matching_nodes, a_path_length.0 - 1);
///
/// //b is equal to b.
/// let result = unsafe { remaining_device_path(device_path_b, device_path_b) };
/// assert!(result.is_some());
/// let (remaining, matching_nodes) = result.unwrap();
/// let b_path_length = device_path_node_count(device_path_b).unwrap();
/// let offset = b_path_length.1 - size_of::<efi::protocols::device_path::End>();
/// let offset = offset.try_into().unwrap();
/// let expected_ptr =
///   unsafe { device_path_b_bytes.as_ptr().byte_offset(offset) } as *mut efi::protocols::device_path::Protocol;
/// assert_eq!(remaining.as_ptr(), expected_ptr);
/// assert_eq!(matching_nodes, b_path_length.0 - 1);
///
/// //a is not a prefix of c.
/// let result = unsafe { remaining_device_path(device_path_a, device_path_c) };
/// assert!(result.is_none());
///
/// //b is not a prefix of a.
/// let result = unsafe { remaining_device_path(device_path_b, device_path_a) };
/// assert!(result.is_none());
/// ```
pub unsafe fn remaining_device_path(a: NonNull<Protocol>, b: NonNull<Protocol>) -> Option<(NonNull<Protocol>, usize)> {
    let mut a_ptr = a.as_ptr().cast_const();
    let mut b_ptr = b.as_ptr().cast_const();
    let mut node_count = 0;
    loop {
        // SAFETY: Caller must ensure pointers are valid device_paths
        let (a_node, b_node) = unsafe { (*a_ptr, *b_ptr) };

        // SAFETY: a_node is a valid device path node structure obtained from valid device path pointer. The
        // caller is responsible for upholding the function safety contract.
        if unsafe { is_device_path_end(&raw const a_node) } {
            // SAFETY: b_ptr is derived from `b` which is non-null and points to a node
            // within the same well-formed device path, so it is non-null.
            return Some((unsafe { NonNull::new_unchecked(b_ptr.cast_mut()) }, node_count));
        }

        node_count += 1;

        let a_length: usize = u16::from_le_bytes(a_node.length).into();
        let b_length: usize = u16::from_le_bytes(b_node.length).into();
        if a_length < DEVICE_PATH_NODE_MIN_LENGTH || b_length < DEVICE_PATH_NODE_MIN_LENGTH {
            return None;
        }
        // SAFETY: caller must assure that device path is valid
        let a_slice = unsafe { slice_from_raw_parts(a_ptr.cast::<u8>(), a_length).as_ref() };

        // SAFETY: caller must assure that device path is valid and that memory will remain
        // available for the lifetime of the slice
        let b_slice = unsafe { slice_from_raw_parts(b_ptr.cast::<u8>(), b_length).as_ref() };

        if a_slice != b_slice {
            return None;
        }

        let a_offset: isize = a_length.try_into().ok()?;
        let b_offset: isize = b_length.try_into().ok()?;
        // SAFETY: Caller must ensure that the device path is well formed and valid
        a_ptr = unsafe { a_ptr.byte_offset(a_offset) };
        // SAFETY: Caller must ensure that the device path is well formed and valid
        b_ptr = unsafe { b_ptr.byte_offset(b_offset) };
    }
}

/// Determines whether the given device path points to an end-of-device-path node.
/// # Safety
///
/// Caller must ensure that the `device_path` is valid and aligned
pub unsafe fn is_device_path_end(device_path: *const efi::protocols::device_path::Protocol) -> bool {
    let node_ptr = device_path;
    // SAFETY: Caller must ensure that device_path is valid and aligned
    if let Some(device_path_node) = unsafe { node_ptr.as_ref() } {
        device_path_node.r#type == efi::protocols::device_path::TYPE_END
            && device_path_node.sub_type == efi::protocols::device_path::End::SUBTYPE_ENTIRE
    } else {
        true
    }
}

/// Produces a new byte vector that is the concatenation of `a` and `b`
pub fn concat_device_path_to_boxed_slice(
    a: NonNull<efi::protocols::device_path::Protocol>,
    b: NonNull<efi::protocols::device_path::Protocol>,
) -> Result<Box<[u8]>, efi::Status> {
    let a_slice = device_path_as_slice(a)?;
    let b_slice = device_path_as_slice(b)?;
    let end_path_size = core::mem::size_of::<efi::protocols::device_path::End>();
    let mut out_bytes = vec![0u8; a_slice.len() + b_slice.len() - end_path_size];
    out_bytes.get_mut(..a_slice.len()).ok_or(efi::Status::BAD_BUFFER_SIZE)?.copy_from_slice(a_slice);
    out_bytes.get_mut(a_slice.len() - end_path_size..).ok_or(efi::Status::BAD_BUFFER_SIZE)?.copy_from_slice(b_slice);
    Ok(out_bytes.into_boxed_slice())
}

/// Device Path Node
#[derive(Debug)]
pub struct GenericDevicePathNode {
    header: efi::protocols::device_path::Protocol,
    data: Vec<u8>,
}

impl PartialEq for GenericDevicePathNode {
    fn eq(&self, other: &Self) -> bool {
        self.header.r#type == other.header.r#type
            && self.header.sub_type == other.header.sub_type
            && self.data == other.data
    }
}
impl Eq for GenericDevicePathNode {}

impl GenericDevicePathNode {
    /// Create a `DevicePathNode` from raw pointer.
    ///
    /// # Safety
    ///
    /// Caller must ensure that the raw pointer points to a valid device path node structure.
    pub unsafe fn new(node: *const efi::protocols::device_path::Protocol) -> Option<Self> {
        // SAFETY: Caller must ensure node is a valid and well formatted device path
        let header = unsafe { core::ptr::read_unaligned(node) };
        let node_len = u16::from_le_bytes(header.length);
        let data_len = node_len.checked_sub(size_of_val(&header).try_into().ok()?)?;
        // SAFETY: Caller must ensure node is a valid and well formatted device path
        let data_ptr = unsafe { node.byte_offset(size_of_val(&header).try_into().ok()?) }.cast::<u8>();
        // SAFETY: Caller must ensure node is a valid and well formatted device path
        let data = unsafe { from_raw_parts(data_ptr, data_len.into()).to_vec() };
        Some(Self { header, data })
    }

    #[inline]
    /// Returns the header information of the device path node.
    pub fn header(&self) -> &efi::protocols::device_path::Protocol {
        &self.header
    }

    #[inline]
    /// Returns the raw data of the device path node.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    fn len(&self) -> u16 {
        u16::from_le_bytes(self.header.length)
    }
}

/// Iterator that returns `DevicePathNodes` for a given raw device path pointer.
///
/// This iterator copies the device path data into `DevicePathNode` structs to abstract
/// the unsafe raw pointer operations necessary for direct interaction with a device path.
///
#[derive(Clone)]
pub struct DevicePathWalker {
    next_node: Option<NonNull<efi::protocols::device_path::Protocol>>,
}

impl From<DevicePathWalker> for String {
    fn from(device_path_walker: DevicePathWalker) -> Self {
        let mut result = String::new();
        for node in device_path_walker {
            // SAFETY: node.header is a valid device path node structure from the iterator
            if unsafe { is_device_path_end(&raw const node.header) } {
                break;
            }
            result.push_str(protocol_to_subtype_str(node.header));
            if !node.data.is_empty() {
                result.push_str(": ");
                for (i, byte) in node.data.iter().enumerate() {
                    if i > 0 {
                        result.push(',');
                    }
                    let _ = write!(result, "0x{byte:02x}");
                }
                result.push('/');
            }
        }
        result
    }
}

impl DevicePathWalker {
    /// Creates a `DevicePathWalker` iterator for the given raw device path pointer.
    ///
    /// ## Safety
    /// Caller must ensure that the raw pointer points to a valid device path structure,
    /// including a proper device path end node, that remains valid and unchanged while the walker or its clones
    /// are used.
    ///
    /// Note: A null `device_path` produces an empty iterator.
    pub unsafe fn new(device_path: *const efi::protocols::device_path::Protocol) -> Self {
        Self { next_node: NonNull::new(device_path.cast_mut()) }
    }
}

impl Iterator for DevicePathWalker {
    type Item = GenericDevicePathNode;
    fn next(&mut self) -> Option<Self::Item> {
        match self.next_node {
            Some(node) => {
                let node = node.as_ptr().cast_const();
                // SAFETY: Caller must assure that node is a valid, well formatted device path
                let current = unsafe { GenericDevicePathNode::new(node)? };
                // SAFETY: node is a valid device path pointer from a well-formed device path
                if unsafe { is_device_path_end(node) } {
                    self.next_node = None;
                } else {
                    // SAFETY: Caller must ensure that node is a valid, well formatted device path
                    let next = unsafe { node.byte_offset(current.len().try_into().ok()?) };
                    self.next_node = NonNull::new(next.cast_mut());
                }
                Some(current)
            }
            None => None,
        }
    }
}

/// A device path iterator whose access is restricted to the lifetime of the backing device path.
///
/// This type can be passed to safe callbacks without allowing them to retain the iterator beyond the borrowed
/// path's lifetime. Its nodes contain owned copies and can be retained independently.
///
/// ## Examples
///
/// ```
/// use core::ptr::NonNull;
/// use patina::standard::efi;
/// use patina::uefi::device_path::walker::BorrowedDevicePathWalker;
///
/// let device_path_bytes = [
///   efi::protocols::device_path::TYPE_HARDWARE,
///   efi::protocols::device_path::Hardware::SUBTYPE_PCI,
///   0x6,  //length[0]
///   0x0,  //length[1]
///   0x0,  //func
///   0x1C, //device
///   efi::protocols::device_path::TYPE_END,
///   efi::protocols::device_path::End::SUBTYPE_ENTIRE,
///   0x4,  //length[0]
///   0x00, //length[1]
/// ];
///
/// let device_path = NonNull::new(device_path_bytes.as_ptr().cast_mut().cast()).unwrap();
/// // SAFETY: `device_path_bytes` is a well-formed, terminated device path that outlives the walker.
/// let mut walker = unsafe { BorrowedDevicePathWalker::new(device_path) };
/// assert!(!walker.is_end_only());
///
/// // Nodes are owned copies, so they can outlive the walker.
/// let pci_node = walker.next().unwrap();
/// assert!(walker.is_end_only());
/// drop(walker);
/// assert_eq!(pci_node.data(), &[0x0, 0x1C]);
/// ```
///
/// The walker cannot outlive the borrowed path. Returning it as `'static` fails to compile because the
/// lifetime of the input walker is shorter than `'static`:
///
/// ```compile_fail
/// use patina::uefi::device_path::walker::BorrowedDevicePathWalker;
///
/// fn retain(walker: BorrowedDevicePathWalker<'_>) -> BorrowedDevicePathWalker<'static> {
///     walker
/// }
/// ```
#[derive(Clone)]
pub struct BorrowedDevicePathWalker<'a> {
    walker: DevicePathWalker,
    _device_path: PhantomData<&'a efi::protocols::device_path::Protocol>,
}

impl<'a> BorrowedDevicePathWalker<'a> {
    /// Creates an iterator over a borrowed device path.
    ///
    /// # Safety
    ///
    /// `device_path` must point to a valid, properly terminated device path that remains valid and unchanged
    /// for `'a`, including while any clones of the iterator exist.
    pub unsafe fn new(device_path: NonNull<efi::protocols::device_path::Protocol>) -> Self {
        Self { walker: DevicePathWalker { next_node: Some(device_path) }, _device_path: PhantomData }
    }

    /// Returns `true` if the remaining path is an end-of-entire-path node or the iterator is exhausted.
    ///
    /// An end-only `RemainingDevicePath` tells a bus driver to start without creating child handles.
    pub fn is_end_only(&self) -> bool {
        match self.walker.next_node {
            // SAFETY: the pointer is valid for `'a`, per the contract on `new`.
            Some(node) => unsafe { is_device_path_end(node.as_ptr()) },
            None => true,
        }
    }
}

impl Iterator for BorrowedDevicePathWalker<'_> {
    type Item = GenericDevicePathNode;

    fn next(&mut self) -> Option<Self::Item> {
        self.walker.next()
    }
}

impl From<BorrowedDevicePathWalker<'_>> for String {
    fn from(device_path_walker: BorrowedDevicePathWalker<'_>) -> Self {
        device_path_walker.walker.into()
    }
}

fn protocol_to_subtype_str(protocol: efi::protocols::device_path::Protocol) -> &'static str {
    match protocol.r#type {
        efi::protocols::device_path::TYPE_HARDWARE => match protocol.sub_type {
            Hardware::SUBTYPE_PCI => "Pci",
            Hardware::SUBTYPE_PCCARD => "PcCard",
            Hardware::SUBTYPE_MMAP => "MemMap",
            Hardware::SUBTYPE_VENDOR => "Vendor",
            Hardware::SUBTYPE_CONTROLLER => "Controller",
            Hardware::SUBTYPE_BMC => "Bmc",
            _ => "UnknownHardware",
        },
        efi::protocols::device_path::TYPE_ACPI => "Acpi",
        efi::protocols::device_path::TYPE_MESSAGING => "Msg",
        efi::protocols::device_path::TYPE_BIOS => "Bios",
        efi::protocols::device_path::TYPE_MEDIA => match protocol.sub_type {
            Media::SUBTYPE_HARDDRIVE => "HardDrive",
            Media::SUBTYPE_CDROM => "CdRom",
            Media::SUBTYPE_VENDOR => "Vendor",
            Media::SUBTYPE_FILE_PATH => "FilePath",
            Media::SUBTYPE_MEDIA_PROTOCOL => "MediaProtocol",
            Media::SUBTYPE_PIWG_FIRMWARE_FILE => "FirmwareFile",
            Media::SUBTYPE_PIWG_FIRMWARE_VOLUME => "FirmwareVolume",
            Media::SUBTYPE_RELATIVE_OFFSET_RANGE => "RelativeOffsetRange",
            Media::SUBTYPE_RAM_DISK => "RamDisk",
            _ => "UnknownMedia",
        },
        efi::protocols::device_path::TYPE_END => match protocol.sub_type {
            End::SUBTYPE_INSTANCE => "EndInstance",
            End::SUBTYPE_ENTIRE => "EndEntire",
            _ => "UnknownEnd",
        },
        _ => "UnknownType",
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::mem::size_of;

    use efi::protocols::device_path::{End, Hardware, TYPE_END, TYPE_HARDWARE};
    use efi::protocols::device_path::{TYPE_ACPI, TYPE_MEDIA};

    use super::*;

    #[test]
    fn test_borrowed_device_path_walker_clones_preserve_position() {
        let bytes = crate::devpath!("PciRoot(0)/Pci(0x11,0)");
        let device_path = NonNull::new(bytes.as_ptr().cast_mut().cast()).unwrap();
        // SAFETY: bytes is a well-formed device path and outlives both walkers.
        let mut walker = unsafe { BorrowedDevicePathWalker::new(device_path) };
        assert!(!walker.is_end_only());
        walker.next().unwrap();
        let cloned = walker.clone();
        assert_eq!(String::from(cloned.clone()), String::from(walker.clone()));
        assert_eq!(cloned.collect::<Vec<_>>(), walker.collect::<Vec<_>>());
    }

    #[test]
    fn test_borrowed_device_path_walker_recognizes_end_and_exhaustion() {
        let bytes = crate::devpath!("PciRoot(0)");
        let device_path = NonNull::new(bytes.as_ptr().cast_mut().cast()).unwrap();
        // SAFETY: bytes is a well-formed device path and outlives the walker.
        let mut walker = unsafe { BorrowedDevicePathWalker::new(device_path) };
        assert!(!walker.is_end_only());
        walker.next().unwrap();
        assert!(walker.is_end_only());
        let end = walker.next().unwrap();
        assert_eq!(end.header().r#type, TYPE_END);
        assert_eq!(end.header().sub_type, End::SUBTYPE_ENTIRE);
        assert!(walker.is_end_only());
        assert_eq!(walker.next(), None);
    }

    #[test]
    fn device_path_node_count_should_return_the_right_number_of_nodes_and_length() {
        //build a device path as a byte array for the test.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x2, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        let (nodes, length) = device_path_node_count(device_path_ptr).unwrap();
        assert_eq!(nodes, 4);
        assert_eq!(length, device_path_bytes.len());
    }

    /// `PciRoot(0x0)/Pci(0x2,0x0),Pci(0x1C,0x0)`: two instances joined by an
    /// End Instance node.
    const MULTI_INSTANCE_DEVICE_PATH: [u8; 32] = [
        // PciRoot(0x0)
        TYPE_ACPI,
        0x01,
        0x0C,
        0x00,
        0xD0,
        0x41,
        0x03,
        0x0A,
        0x00,
        0x00,
        0x00,
        0x00,
        // Pci(0x2,0x0)
        TYPE_HARDWARE,
        Hardware::SUBTYPE_PCI,
        0x06,
        0x00,
        0x00,
        0x02,
        // End Instance
        TYPE_END,
        End::SUBTYPE_INSTANCE,
        0x04,
        0x00,
        // Pci(0x1C,0x0)
        TYPE_HARDWARE,
        Hardware::SUBTYPE_PCI,
        0x06,
        0x00,
        0x00,
        0x1C,
        // End Entire
        TYPE_END,
        End::SUBTYPE_ENTIRE,
        0x04,
        0x00,
    ];

    #[test]
    fn device_path_node_count_should_walk_every_instance_of_a_multi_instance_path() {
        let device_path_ptr = NonNull::from_ref(&MULTI_INSTANCE_DEVICE_PATH).cast();
        assert_eq!(device_path_node_count(device_path_ptr), Ok((5, MULTI_INSTANCE_DEVICE_PATH.len())));
        assert_eq!(copy_device_path_to_boxed_slice(device_path_ptr).unwrap().as_ref(), &MULTI_INSTANCE_DEVICE_PATH[..]);
    }

    #[test]
    fn concat_device_path_should_append_to_the_last_instance_of_a_multi_instance_path() {
        let suffix = [
            // Pci(0x0,0x0)
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x06,
            0x00,
            0x00,
            0x00,
            // End Entire
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x04,
            0x00,
        ];
        let a = NonNull::from_ref(&MULTI_INSTANCE_DEVICE_PATH).cast();
        let b = NonNull::from_ref(&suffix).cast();

        let joined = concat_device_path_to_boxed_slice(a, b).unwrap();

        let prefix_len = MULTI_INSTANCE_DEVICE_PATH.len() - size_of::<End>();
        assert_eq!(joined.len(), prefix_len + suffix.len());
        assert_eq!(&joined[..prefix_len], &MULTI_INSTANCE_DEVICE_PATH[..prefix_len]);
        assert_eq!(&joined[prefix_len..], &suffix[..]);
    }

    #[test]
    fn device_path_node_count_should_reject_node_shorter_than_header() {
        // A node whose length is smaller than the 4-byte header is malformed.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x2, //length[0] invalid: smaller than the node header
            0x0, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        assert_eq!(device_path_node_count(device_path_ptr), Err(efi::Status::INVALID_PARAMETER));
    }

    #[test]
    fn remaining_device_path_should_return_none_for_node_shorter_than_header() {
        let malformed_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x2, //length[0] invalid: smaller than the node header
            0x0, //length[1]
        ];
        // SAFETY: malformed_bytes is a non-null byte array for test code.
        let malformed =
            unsafe { NonNull::new_unchecked(malformed_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol) };
        let valid_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        // SAFETY: valid_bytes is a non-null device path byte array for test code.
        let valid =
            unsafe { NonNull::new_unchecked(valid_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol) };
        // SAFETY: both pointers reference valid test byte arrays.
        let result = unsafe { remaining_device_path(malformed, valid) };
        assert!(result.is_none());
    }

    #[test]
    fn device_path_walker_should_terminate_on_node_shorter_than_header() {
        // A non-end node with a length smaller than the header must not cause an infinite loop.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x0, //length[0] invalid zero length
            0x0, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        // SAFETY: device_path_ptr is a valid pointer to a test byte array.
        let mut device_path_walker = unsafe { DevicePathWalker::new(device_path_ptr.as_ptr()) };
        assert_eq!(device_path_walker.next(), None);
    }

    #[test]
    fn remaining_device_path_should_return_remaining_device_path() {
        //build device paths as byte arrays for the tests.
        let device_path_a_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_a =
            // SAFETY: device_path_a_bytes is a non-null device path byte array for test code.
            unsafe { NonNull::new_unchecked(device_path_a_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol) };
        let device_path_b_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x2, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_b =
            // SAFETY: device_path_b_bytes is a non-null device path byte array for test code.
            unsafe { NonNull::new_unchecked(device_path_b_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol) };
        let device_path_c_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x0A, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_c =
            // SAFETY: device_path_c_bytes is a non-null device path byte array for test code.
            unsafe { NonNull::new_unchecked(device_path_c_bytes.as_ptr() as *mut efi::protocols::device_path::Protocol) };

        // a is a prefix of b.
        // SAFETY: device_path_a and device_path_b are valid device path pointers byte arrays for test code
        let result = unsafe { remaining_device_path(device_path_a, device_path_b) };
        assert!(result.is_some());
        let (remaining, matching_nodes) = result.unwrap();
        // the remaining device path of b after going past the prefix in a should start at the size of a in bytes minus the size of the end node.
        let a_path_length = device_path_node_count(device_path_a).unwrap();
        let offset = a_path_length.1 - size_of::<efi::protocols::device_path::End>();
        let offset = offset.try_into().unwrap();
        // SAFETY: device_path_b_bytes is a valid byte array and the bounds were checked for offset
        let expected_ptr =
            unsafe { device_path_b_bytes.as_ptr().byte_offset(offset) } as *mut efi::protocols::device_path::Protocol;
        assert_eq!(remaining.as_ptr(), expected_ptr);
        assert_eq!(matching_nodes, a_path_length.0 - 1);

        //b is equal to b.
        // SAFETY: device_path_b is a valid device path pointer from a byte array for test code
        let result = unsafe { remaining_device_path(device_path_b, device_path_b) };
        assert!(result.is_some());
        let (remaining, matching_nodes) = result.unwrap();
        let b_path_length = device_path_node_count(device_path_b).unwrap();
        let offset = b_path_length.1 - size_of::<efi::protocols::device_path::End>();
        let offset = offset.try_into().unwrap();
        // SAFETY: device_path_b_bytes is a valid byte array and the bounds were checked for offset
        let expected_ptr =
            unsafe { device_path_b_bytes.as_ptr().byte_offset(offset) } as *mut efi::protocols::device_path::Protocol;
        assert_eq!(remaining.as_ptr(), expected_ptr);
        assert_eq!(matching_nodes, b_path_length.0 - 1);

        //a is not a prefix of c.
        // SAFETY: device_path_a and device_path_c are valid device path pointers from byte arrays for test code
        let result = unsafe { remaining_device_path(device_path_a, device_path_c) };
        assert!(result.is_none());

        //b is not a prefix of a.
        // SAFETY: device_path_b and device_path_a are valid device path pointers from byte arrays for test code
        let result = unsafe { remaining_device_path(device_path_b, device_path_a) };
        assert!(result.is_none());
    }

    #[test]
    fn device_path_walker_should_return_correct_device_path_nodes() {
        //build a device path as a byte array for the test.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x2, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();

        // SAFETY: device_path_ptr is a valid pointer to a well-formed device path from a byte array for test code
        let mut device_path_walker = unsafe { DevicePathWalker::new(device_path_ptr.as_ptr()) };

        let node = device_path_walker.next().unwrap();
        assert_eq!(node.header.r#type, TYPE_HARDWARE);
        assert_eq!(node.header.sub_type, Hardware::SUBTYPE_PCI);
        assert_eq!(node.data, vec![0x0u8, 0x1C]);

        let node = device_path_walker.next().unwrap();
        assert_eq!(node.header.r#type, TYPE_HARDWARE);
        assert_eq!(node.header.sub_type, Hardware::SUBTYPE_PCI);
        assert_eq!(node.data, vec![0x0u8, 0x0]);

        let node = device_path_walker.next().unwrap();
        assert_eq!(node.header.r#type, TYPE_HARDWARE);
        assert_eq!(node.header.sub_type, Hardware::SUBTYPE_PCI);
        assert_eq!(node.data, vec![0x02u8, 0x0]);

        let node = device_path_walker.next().unwrap();
        assert_eq!(node.header.r#type, TYPE_END);
        assert_eq!(node.header.sub_type, End::SUBTYPE_ENTIRE);
        assert_eq!(node.data, Vec::<u8>::new());

        assert_eq!(device_path_walker.next(), None);
    }

    #[test]
    fn device_path_nodes_can_be_compared_for_equality() {
        //build a device path as a byte array for the test.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x2, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        // SAFETY: device_path_ptr is a valid pointer to a well-formed device path from a byte array for test code
        let device_path_walker = unsafe { DevicePathWalker::new(device_path_ptr.as_ptr()) };

        let nodes: Vec<GenericDevicePathNode> = device_path_walker.collect();

        assert_eq!(nodes[0], nodes[0]);
        assert_eq!(nodes[0], nodes[1]);
        assert_ne!(nodes[0], nodes[2]);
        assert_ne!(nodes[0], nodes[3]);
        assert_ne!(nodes[1], nodes[2]);
        assert_ne!(nodes[1], nodes[3]);
        assert_ne!(nodes[2], nodes[3]);
    }

    #[test]
    fn device_path_node_can_be_converted_to_boxed_slice() {
        //build a device path as a byte array for the test.
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x0, //func
            0x0, //device
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6, //length[0]
            0x0, //length[1]
            0x2, //func
            0x0, //device
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        let boxed_device_path = copy_device_path_to_boxed_slice(device_path_ptr);

        assert_eq!(boxed_device_path.unwrap().to_vec(), device_path_bytes.to_vec());
    }

    #[test]
    fn device_path_walker_can_be_converted_to_string() {
        let device_path_bytes = [
            TYPE_HARDWARE,
            Hardware::SUBTYPE_PCI,
            0x6,  //length[0]
            0x0,  //length[1]
            0x0,  //func
            0x1C, //device
            TYPE_ACPI,
            0x0, // subtype doesn't matter for ACPI
            0xC, //length[0]
            0x0, //length[1]
            0x0,
            0x1,
            0x2,
            0x3,
            0x4,
            0x5,
            0x6,
            0x7,
            TYPE_END,
            End::SUBTYPE_ENTIRE,
            0x4,  //length[0]
            0x00, //length[1]
        ];
        let device_path_ptr =
            NonNull::from_ref(device_path_bytes.as_slice()).cast::<efi::protocols::device_path::Protocol>();
        // SAFETY: device_path_ptr is a valid pointer to a well-formed device path from a byte array for test code
        let device_path_walker = unsafe { DevicePathWalker::new(device_path_ptr.as_ptr()) };
        let string: String = device_path_walker.into();

        assert_eq!(string, "Pci: 0x00,0x1c/Acpi: 0x00,0x01,0x02,0x03,0x04,0x05,0x06,0x07/");
    }

    #[test]
    fn test_protocol_to_subtype_str() {
        let mut protocol = efi::protocols::device_path::Protocol {
            r#type: TYPE_HARDWARE,
            sub_type: Hardware::SUBTYPE_PCI,
            length: [0, 0],
        };
        assert_eq!(protocol_to_subtype_str(protocol), "Pci");

        protocol.sub_type = Hardware::SUBTYPE_PCCARD;
        assert_eq!(protocol_to_subtype_str(protocol), "PcCard");

        protocol.sub_type = Hardware::SUBTYPE_MMAP;
        assert_eq!(protocol_to_subtype_str(protocol), "MemMap");

        protocol.sub_type = Hardware::SUBTYPE_VENDOR;
        assert_eq!(protocol_to_subtype_str(protocol), "Vendor");

        protocol.sub_type = Hardware::SUBTYPE_CONTROLLER;
        assert_eq!(protocol_to_subtype_str(protocol), "Controller");

        protocol.sub_type = Hardware::SUBTYPE_BMC;
        assert_eq!(protocol_to_subtype_str(protocol), "Bmc");

        protocol.sub_type = 99; // Unknown hardware subtype
        assert_eq!(protocol_to_subtype_str(protocol), "UnknownHardware");

        protocol.r#type = TYPE_MEDIA;
        protocol.sub_type = Media::SUBTYPE_HARDDRIVE;
        assert_eq!(protocol_to_subtype_str(protocol), "HardDrive");

        protocol.r#type = TYPE_END;
        protocol.sub_type = End::SUBTYPE_INSTANCE;
        assert_eq!(protocol_to_subtype_str(protocol), "EndInstance");

        protocol.r#type = 99; // Unknown type
        assert_eq!(protocol_to_subtype_str(protocol), "UnknownType");
    }
}
