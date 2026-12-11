//! SMI Handler Profile
//!
//! Reports the loaded MM images and MMI handlers to non-MM code for the MMI handler audit.
//! Enabled with [`MmUserCore::new_with_smi_handler_profile`], for debug and test builds only.
//!
//! - `StartUserCore` installs the profile protocol for hardware handler reports.
//! - MM Ready To Lock registers the profile MMI handler and takes the snapshot.
//! - On the user channel, `GET_INFO` returns the snapshot size and `GET_DATA_BY_OFFSET` returns
//!   a chunk, written after the request and cut to the space left in the buffer.
//!
//! Root and GUID handlers report their own address as the caller, and the supervisor image is
//! not listed.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::vec::Vec;
use core::{ffi::c_void, ptr::NonNull};

use patina::{
    management_mode::mm_services::MmServices, standard::efi, uefi::device_path::walker::copy_device_path_to_boxed_slice,
};
use spin::{Mutex, Once};

use crate::MmUserCore;

/// `gSmiHandlerProfileGuid`. Names the profile MMI handler and the profile protocol.
pub(crate) const SMI_HANDLER_PROFILE_GUID: efi::Guid =
    efi::Guid::from_fields(0x49174342, 0x7108, 0x409b, 0x8b, 0xbe, &[0x65, 0xfd, 0xa8, 0x53, 0x89, 0xf5]);

/// `gEfiMmSwDispatchProtocolGuid` (also `gEfiSmmSwDispatch2ProtocolGuid`).
const MM_SW_DISPATCH_PROTOCOL_GUID: efi::Guid =
    efi::Guid::from_fields(0x18a3c6dc, 0x5eea, 0x48c8, 0xa1, 0xc1, &[0xb5, 0x33, 0x89, 0xf9, 0x89, 0x99]);

/// `gEfiMmUsbDispatchProtocolGuid` (also `gEfiSmmUsbDispatch2ProtocolGuid`).
const MM_USB_DISPATCH_PROTOCOL_GUID: efi::Guid =
    efi::Guid::from_fields(0xee9b8d90, 0xc5a6, 0x40a2, 0xbd, 0xe2, &[0x52, 0x55, 0x8d, 0x33, 0xcc, 0xa1]);

/// `SMM_CORE_IMAGE_DATABASE_SIGNATURE`, `'SCID'`.
const IMAGE_DATABASE_SIGNATURE: u32 = u32::from_le_bytes(*b"SCID");
/// `SMM_CORE_SMI_DATABASE_SIGNATURE`, `'SCSD'`.
const SMI_DATABASE_SIGNATURE: u32 = u32::from_le_bytes(*b"SCSD");
/// Revision of both record types.
const DATABASE_REVISION: u32 = 1;

/// Size of `SMM_CORE_IMAGE_DATABASE_STRUCTURE`.
const IMAGE_RECORD_SIZE: usize = 64;
/// Size of `SMM_CORE_SMI_DATABASE_STRUCTURE`.
const SMI_DATABASE_RECORD_SIZE: usize = 40;
/// Size of `SMM_CORE_SMI_HANDLER_STRUCTURE`.
const SMI_HANDLER_RECORD_SIZE: usize = 32;

/// `SMM_CORE_SMI_HANDLER_CATEGORY` values.
const CATEGORY_ROOT: u32 = 0;
const CATEGORY_GUID: u32 = 1;
const CATEGORY_HARDWARE: u32 = 2;

/// `ImageRef` of a handler that lies outside every listed image.
const NO_IMAGE_REF: u32 = u32::MAX;

/// `SMI_HANDLER_PROFILE_COMMAND_*` values.
const COMMAND_GET_INFO: u32 = 1;
const COMMAND_GET_DATA_BY_OFFSET: u32 = 2;

/// Size of `SMI_HANDLER_PROFILE_PARAMETER_HEADER`.
const PARAMETER_HEADER_SIZE: usize = 16;
/// Size of `SMI_HANDLER_PROFILE_PARAMETER_GET_INFO`.
const GET_INFO_SIZE: usize = 24;
/// Size of `SMI_HANDLER_PROFILE_PARAMETER_GET_DATA_BY_OFFSET`.
const GET_DATA_BY_OFFSET_SIZE: usize = 40;

/// Field offsets in the parameter structures.
const COMMAND_OFFSET: usize = 0;
const RETURN_STATUS_OFFSET: usize = 8;
const DATA_SIZE_OFFSET: usize = 16;
const DATA_OFFSET_OFFSET: usize = 32;

/// Largest registration context the profile copies.
const MAX_CONTEXT_SIZE: usize = 0x1000;
/// Largest USB device path the profile records, end node included.
const MAX_DEVICE_PATH_SIZE: usize = 0x1000;
/// Largest PDB path the profile reports, NUL terminator included.
const MAX_PDB_PATH_SIZE: usize = 0x1000;

/// `EFI_MM_USB_REGISTER_CONTEXT`.
#[repr(C)]
#[derive(Clone, Copy)]
struct UsbRegisterContext {
    /// `EFI_USB_MMI_TYPE`.
    usb_type: u32,
    /// The USB device path.
    device: *const u8,
}

/// Size of `EFI_MM_SW_REGISTER_CONTEXT`, which holds one `UINTN`.
const SW_REGISTER_CONTEXT_SIZE: usize = size_of::<usize>();

/// A loaded MM image, as listed in the profile.
#[derive(Debug, Clone)]
pub(crate) struct ImageRecord {
    /// The FFS file GUID of the image.
    pub(crate) file_guid: efi::Guid,
    /// The image entry point.
    pub(crate) entry_point: u64,
    /// The base address of the loaded image.
    pub(crate) image_base: u64,
    /// The size of the loaded image.
    pub(crate) image_size: u64,
    /// The `CodeView` PDB path, without its NUL terminator.
    pub(crate) pdb_path: Option<Vec<u8>>,
}

impl ImageRecord {
    /// Returns whether `address` lies inside the image.
    fn contains(&self, address: u64) -> bool {
        address >= self.image_base && address - self.image_base < self.image_size
    }
}

/// One handler entry in a handler group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandlerRecord {
    /// The handler address.
    pub(crate) handler: u64,
    /// The address of the code that registered the handler.
    pub(crate) caller: u64,
    /// The registration context in its profile form. Empty when there is none.
    pub(crate) context: Vec<u8>,
}

/// The handlers registered for one handler type.
#[derive(Debug, Clone)]
pub(crate) struct HandlerGroup {
    /// The handler type GUID.
    pub(crate) handler_type: efi::Guid,
    /// The handlers, in registration order.
    pub(crate) handlers: Vec<HandlerRecord>,
}

/// `SMI_HANDLER_PROFILE_PROTOCOL`.
///
/// Only the core produces this protocol, and its one static instance sets both functions, so
/// neither can be null.
#[repr(C)]
struct SmiHandlerProfileProtocol {
    register_handler: RegisterHandlerFn,
    unregister_handler: UnregisterHandlerFn,
}

/// `SMI_HANDLER_PROFILE_REGISTER_HANDLER`. The handler is only recorded, never called, so it
/// is taken as a plain pointer.
type RegisterHandlerFn = unsafe extern "efiapi" fn(
    this: *const SmiHandlerProfileProtocol,
    handler_guid: *const efi::Guid,
    handler: *const c_void,
    caller_address: u64,
    context: *const c_void,
    context_size: usize,
) -> efi::Status;

/// `SMI_HANDLER_PROFILE_UNREGISTER_HANDLER`.
type UnregisterHandlerFn = unsafe extern "efiapi" fn(
    this: *const SmiHandlerProfileProtocol,
    handler_guid: *const efi::Guid,
    handler: *const c_void,
    context: *const c_void,
    context_size: usize,
) -> efi::Status;

/// The protocol instance installed at `StartUserCore`.
static SMI_HANDLER_PROFILE_PROTOCOL: SmiHandlerProfileProtocol =
    SmiHandlerProfileProtocol { register_handler: register_handler_impl, unregister_handler: unregister_handler_impl };

/// The profile state kept by the user core.
pub(crate) struct SmiHandlerProfile {
    /// Whether the platform enabled the profile.
    enabled: bool,
    /// Hardware handlers reported through the profile protocol, grouped by handler type.
    hardware: Mutex<Vec<HandlerGroup>>,
    /// The snapshot built at MM Ready To Lock.
    snapshot: Once<Vec<u8>>,
}

impl SmiHandlerProfile {
    /// Creates the profile state. A disabled profile records and serves nothing.
    pub(crate) const fn new(enabled: bool) -> Self {
        Self { enabled, hardware: Mutex::new(Vec::new()), snapshot: Once::new() }
    }

    /// Returns whether the platform enabled the profile.
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns the snapshot, or `None` before MM Ready To Lock.
    pub(crate) fn snapshot(&self) -> Option<&[u8]> {
        self.snapshot.get().map(Vec::as_slice)
    }

    /// Returns a copy of the recorded hardware handlers.
    fn hardware_groups(&self) -> Vec<HandlerGroup> {
        self.hardware.lock().clone()
    }

    /// Records a hardware handler reported through `RegisterHandler`.
    ///
    /// ## Safety
    ///
    /// `handler_guid` must be null or point to a valid GUID. A non-null `context` must be
    /// readable for `context_size` bytes, and a USB context must hold a readable device path.
    unsafe fn register_handler(
        &self,
        handler_guid: *const efi::Guid,
        handler: *const c_void,
        caller_address: u64,
        context: *const c_void,
        context_size: usize,
    ) -> efi::Status {
        if handler_guid.is_null() || handler.is_null() {
            log::error!("SmiHandlerProfile: RegisterHandler called with a null GUID or handler");
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: Null-checked above; the caller guarantees it references a valid GUID.
        let handler_type = unsafe { handler_guid.read_unaligned() };
        // SAFETY: The caller guarantees context is readable for context_size bytes.
        let context = match unsafe { profile_context(&handler_type, context, context_size) } {
            Ok(context) => context,
            Err(status) => return status,
        };

        let record = HandlerRecord { handler: handler.addr() as u64, caller: caller_address, context };
        let mut hardware = self.hardware.lock();
        if let Some(group) = hardware.iter_mut().find(|group| group.handler_type == handler_type) {
            group.handlers.push(record);
        } else {
            hardware.push(HandlerGroup { handler_type, handlers: alloc::vec![record] });
        }
        efi::Status::SUCCESS
    }

    /// Removes a hardware handler reported through `UnregisterHandler`.
    ///
    /// A null `context` removes the first entry for `handler`. Otherwise the entry's context
    /// must also match, after the same conversion `RegisterHandler` applies.
    ///
    /// ## Safety
    ///
    /// As for [`register_handler`](Self::register_handler).
    unsafe fn unregister_handler(
        &self,
        handler_guid: *const efi::Guid,
        handler: *const c_void,
        context: *const c_void,
        context_size: usize,
    ) -> efi::Status {
        if handler_guid.is_null() {
            log::error!("SmiHandlerProfile: UnregisterHandler called with a null GUID");
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: Null-checked above; the caller guarantees it references a valid GUID.
        let handler_type = unsafe { handler_guid.read_unaligned() };
        let match_context = !context.is_null();
        // SAFETY: The caller guarantees context is readable for context_size bytes.
        let search_context = match unsafe { profile_context(&handler_type, context, context_size) } {
            Ok(context) => context,
            Err(status) => return status,
        };
        let handler = handler.addr() as u64;

        let mut hardware = self.hardware.lock();
        let Some(group_index) = hardware.iter().position(|group| group.handler_type == handler_type) else {
            return efi::Status::NOT_FOUND;
        };
        let Some(group) = hardware.get_mut(group_index) else {
            return efi::Status::NOT_FOUND;
        };
        let Some(index) = group
            .handlers
            .iter()
            .position(|record| record.handler == handler && (!match_context || record.context == search_context))
        else {
            return efi::Status::NOT_FOUND;
        };

        group.handlers.remove(index);
        if group.handlers.is_empty() {
            hardware.remove(group_index);
        }
        efi::Status::SUCCESS
    }
}

/// Converts a registration context into the form the profile stores.
///
/// - A SW dispatch context becomes `SMI_HANDLER_PROFILE_SW_REGISTER_CONTEXT`.
/// - A USB dispatch context becomes `SMI_HANDLER_PROFILE_USB_REGISTER_CONTEXT` followed by a
///   copy of the device path.
/// - Any other context is copied as is.
///
/// A SW or USB context of the wrong size, or a USB device path that is malformed or too long,
/// is recorded as no context.
///
/// ## Errors
///
/// Returns `INVALID_PARAMETER` if exactly one of `context` and `context_size` is zero, or if the
/// context is larger than [`MAX_CONTEXT_SIZE`].
///
/// ## Safety
///
/// A non-null `context` must be readable for `context_size` bytes, and a USB context must hold
/// a readable device path.
unsafe fn profile_context(
    handler_type: &efi::Guid,
    context: *const c_void,
    context_size: usize,
) -> Result<Vec<u8>, efi::Status> {
    if context.is_null() != (context_size == 0) {
        log::error!("SmiHandlerProfile: context {context:p} does not match context size {context_size}");
        return Err(efi::Status::INVALID_PARAMETER);
    }
    if context.is_null() {
        return Ok(Vec::new());
    }
    if context_size > MAX_CONTEXT_SIZE {
        log::error!("SmiHandlerProfile: context size 0x{context_size:x} exceeds 0x{MAX_CONTEXT_SIZE:x}");
        return Err(efi::Status::INVALID_PARAMETER);
    }

    if *handler_type == MM_SW_DISPATCH_PROTOCOL_GUID {
        if context_size != SW_REGISTER_CONTEXT_SIZE {
            return Ok(Vec::new());
        }
        // SAFETY: The caller guarantees context is readable for context_size bytes, which
        // is the size of one usize.
        let value = unsafe { context.cast::<usize>().read_unaligned() };
        return Ok((value as u64).to_le_bytes().to_vec());
    }

    if *handler_type == MM_USB_DISPATCH_PROTOCOL_GUID {
        if context_size != size_of::<UsbRegisterContext>() {
            return Ok(Vec::new());
        }
        // SAFETY: The caller guarantees context is readable for context_size bytes, which
        // is the size of UsbRegisterContext.
        let usb = unsafe { context.cast::<UsbRegisterContext>().read_unaligned() };
        let Some(device) = NonNull::new(usb.device.cast_mut()) else {
            return Ok(Vec::new());
        };
        // The caller guarantees a USB context holds a readable device path.
        let Ok(device_path) = copy_device_path_to_boxed_slice(device.cast()) else {
            return Ok(Vec::new());
        };
        if device_path.len() > MAX_DEVICE_PATH_SIZE {
            return Ok(Vec::new());
        }
        let mut converted = Vec::with_capacity(8 + device_path.len());
        converted.extend_from_slice(&usb.usb_type.to_le_bytes());
        converted.extend_from_slice(&(device_path.len() as u32).to_le_bytes());
        converted.extend_from_slice(&device_path);
        return Ok(converted);
    }

    // SAFETY: The caller guarantees context is readable for context_size bytes.
    Ok(unsafe { core::slice::from_raw_parts(context.cast::<u8>(), context_size) }.to_vec())
}

/// `RegisterHandler` thunk into the published core.
///
/// ## Safety
///
/// As for [`SmiHandlerProfile::register_handler`].
unsafe extern "efiapi" fn register_handler_impl(
    _this: *const SmiHandlerProfileProtocol,
    handler_guid: *const efi::Guid,
    handler: *const c_void,
    caller_address: u64,
    context: *const c_void,
    context_size: usize,
) -> efi::Status {
    // SAFETY: The arguments are forwarded unchanged; the caller upholds the contract.
    unsafe {
        MmUserCore::instance().smi_handler_profile.register_handler(
            handler_guid,
            handler,
            caller_address,
            context,
            context_size,
        )
    }
}

/// `UnregisterHandler` thunk into the published core.
///
/// ## Safety
///
/// As for [`SmiHandlerProfile::unregister_handler`].
unsafe extern "efiapi" fn unregister_handler_impl(
    _this: *const SmiHandlerProfileProtocol,
    handler_guid: *const efi::Guid,
    handler: *const c_void,
    context: *const c_void,
    context_size: usize,
) -> efi::Status {
    // SAFETY: The arguments are forwarded unchanged; the caller upholds the contract.
    unsafe {
        MmUserCore::instance().smi_handler_profile.unregister_handler(handler_guid, handler, context, context_size)
    }
}

/// Installs `SMI_HANDLER_PROFILE_PROTOCOL` when the profile is enabled.
pub(crate) fn install_protocol(core: &MmUserCore) {
    if !core.smi_handler_profile.is_enabled() {
        return;
    }
    let interface = core::ptr::from_ref(&SMI_HANDLER_PROFILE_PROTOCOL).cast_mut().cast::<c_void>();
    // SAFETY: The interface is a static that lives for the lifetime of the core, and the
    // database never writes through it.
    match unsafe { core.install_protocol_interface(None, &SMI_HANDLER_PROFILE_GUID, interface) } {
        Ok(_) => log::info!("Installed the SMI handler profile protocol"),
        Err(status) => log::error!("Failed to install the SMI handler profile protocol: {:#x}", status.as_usize()),
    }
}

/// Registers the profile MMI handler and builds the snapshot, once, when the profile is
/// enabled. Called by the MM Ready To Lock handler.
pub(crate) fn on_ready_to_lock(core: &MmUserCore) {
    let profile = &core.smi_handler_profile;
    if !profile.is_enabled() || profile.snapshot().is_some() {
        return;
    }

    // Registered first so the snapshot lists the profile handler itself.
    if let Err(status) = core.mmi_db.register_internal_handler(profile_mmi_handler, Some(&SMI_HANDLER_PROFILE_GUID)) {
        log::error!("Failed to register the SMI handler profile MMI handler: {:#x}", status.as_usize());
        return;
    }

    let images = core.dispatcher.images();
    let (root_handlers, guid_handlers) = core.mmi_db.handler_addresses();
    // MmiHandlerRegister records no caller or context, so the handler address stands in for
    // the caller address.
    let root = root_handlers
        .into_iter()
        .map(|handler| HandlerRecord { handler, caller: handler, context: Vec::new() })
        .collect::<Vec<_>>();
    let guid_groups = guid_handlers
        .into_iter()
        .map(|(handler_type, handlers)| HandlerGroup {
            handler_type,
            handlers: handlers
                .into_iter()
                .map(|handler| HandlerRecord { handler, caller: handler, context: Vec::new() })
                .collect(),
        })
        .collect::<Vec<_>>();
    let hardware = profile.hardware_groups();

    let snapshot = build_snapshot(&images, &root, &guid_groups, &hardware);
    log::info!(
        "SMI handler profile: {} image(s), {} root handler(s), {} GUID type(s), {} hardware type(s), {} byte(s)",
        images.len(),
        root.len(),
        guid_groups.len(),
        hardware.len(),
        snapshot.len()
    );
    profile.snapshot.call_once(|| snapshot);
}

/// The profile MMI handler, registered for [`SMI_HANDLER_PROFILE_GUID`] at MM Ready To Lock.
///
/// Always returns `SUCCESS`, like the `mu_feature_mm_supv` handler. Errors are reported in the
/// parameter's `ReturnStatus`, which starts as `u64::MAX` and is set to 0 on success.
fn profile_mmi_handler(
    _handler_type: &efi::Guid,
    comm_buffer: *mut c_void,
    comm_buffer_size: *mut usize,
) -> efi::Status {
    if comm_buffer.is_null() || comm_buffer_size.is_null() {
        return efi::Status::SUCCESS;
    }
    let core = MmUserCore::instance();
    let Some(snapshot) = core.smi_handler_profile.snapshot() else {
        return efi::Status::SUCCESS;
    };

    // SAFETY: Null-checked above; mmi_manage passes the caller's size.
    let message_length = unsafe { comm_buffer_size.read() };
    // Only the active communication buffer has known space past the message. Any other buffer
    // is limited to its message.
    let capacity = core.comm_payload_capacity(comm_buffer.cast_const().cast()).unwrap_or(message_length);
    if capacity < message_length {
        return efi::Status::SUCCESS;
    }

    // SAFETY: capacity is either the space the core validated after the active payload, or
    // the message length the caller passed with this buffer.
    let payload = unsafe { core::slice::from_raw_parts_mut(comm_buffer.cast::<u8>(), capacity) };
    let response_length = process_request(snapshot, payload, message_length);

    // SAFETY: Null-checked above.
    unsafe { comm_buffer_size.write(response_length) };
    efi::Status::SUCCESS
}

/// Serves one profile request held in the first `message_length` bytes of `payload`, and
/// returns the response length.
///
/// `payload` is the whole space the response may use. A `GET_DATA_BY_OFFSET` chunk is written
/// right after the parameter and is cut to the space left in `payload`.
pub(crate) fn process_request(snapshot: &[u8], payload: &mut [u8], message_length: usize) -> usize {
    if message_length < PARAMETER_HEADER_SIZE || message_length > payload.len() {
        log::error!("SmiHandlerProfile: request size 0x{message_length:x} is invalid");
        return message_length;
    }

    write_u64(payload, RETURN_STATUS_OFFSET, u64::MAX);

    match read_u32(payload, COMMAND_OFFSET) {
        COMMAND_GET_INFO => {
            if message_length != GET_INFO_SIZE {
                log::error!("SmiHandlerProfile: GET_INFO size 0x{message_length:x} is invalid");
                return message_length;
            }
            write_u64(payload, DATA_SIZE_OFFSET, snapshot.len() as u64);
            write_u64(payload, RETURN_STATUS_OFFSET, 0);
            GET_INFO_SIZE
        }
        COMMAND_GET_DATA_BY_OFFSET => {
            if message_length != GET_DATA_BY_OFFSET_SIZE {
                log::error!("SmiHandlerProfile: GET_DATA_BY_OFFSET size 0x{message_length:x} is invalid");
                return message_length;
            }
            let requested = usize::try_from(read_u64(payload, DATA_SIZE_OFFSET)).unwrap_or(usize::MAX);
            let offset = usize::try_from(read_u64(payload, DATA_OFFSET_OFFSET)).unwrap_or(usize::MAX);

            let remaining = snapshot.get(offset..).unwrap_or_default();
            let room = payload.len() - GET_DATA_BY_OFFSET_SIZE;
            let count = remaining.len().min(requested).min(room);
            let (Some(chunk), Some(destination)) =
                (remaining.get(..count), payload.get_mut(GET_DATA_BY_OFFSET_SIZE..GET_DATA_BY_OFFSET_SIZE + count))
            else {
                return message_length;
            };
            destination.copy_from_slice(chunk);

            let next_offset = offset.min(snapshot.len()) + count;
            write_u64(payload, DATA_SIZE_OFFSET, count as u64);
            write_u64(payload, DATA_OFFSET_OFFSET, next_offset as u64);
            write_u64(payload, RETURN_STATUS_OFFSET, 0);
            GET_DATA_BY_OFFSET_SIZE + count
        }
        command => {
            log::error!("SmiHandlerProfile: unknown command 0x{command:x}");
            message_length
        }
    }
}

/// Serializes the images and handlers into the profile record format.
pub(crate) fn build_snapshot(
    images: &[ImageRecord],
    root: &[HandlerRecord],
    guid_groups: &[HandlerGroup],
    hardware: &[HandlerGroup],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (image_ref, image) in images.iter().enumerate() {
        write_image_record(&mut out, image_ref as u32, image);
    }
    if !root.is_empty() {
        write_handler_group(&mut out, images, &patina::BinaryGuid::ZERO.into_inner(), CATEGORY_ROOT, root);
    }
    for group in guid_groups {
        write_handler_group(&mut out, images, &group.handler_type, CATEGORY_GUID, &group.handlers);
    }
    for group in hardware {
        write_handler_group(&mut out, images, &group.handler_type, CATEGORY_HARDWARE, &group.handlers);
    }
    out
}

/// Appends a `SMM_CORE_DATABASE_COMMON_HEADER`.
fn write_common_header(out: &mut Vec<u8>, signature: u32, length: usize) {
    out.extend_from_slice(&signature.to_le_bytes());
    out.extend_from_slice(&(length as u32).to_le_bytes());
    out.extend_from_slice(&DATABASE_REVISION.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
}

/// Appends a `SMM_CORE_IMAGE_DATABASE_STRUCTURE` and its PDB path.
fn write_image_record(out: &mut Vec<u8>, image_ref: u32, image: &ImageRecord) {
    let pdb_path = image
        .pdb_path
        .as_deref()
        .filter(|path| !path.is_empty() && !path.contains(&0) && path.len() < MAX_PDB_PATH_SIZE);
    // The PDB string keeps its NUL terminator.
    let pdb_size = pdb_path.map_or(0, |path| path.len() + 1);
    let length = IMAGE_RECORD_SIZE + pdb_size.next_multiple_of(8);
    let start = out.len();

    write_common_header(out, IMAGE_DATABASE_SIGNATURE, length);
    out.extend_from_slice(image.file_guid.as_bytes());
    out.extend_from_slice(&image.entry_point.to_le_bytes());
    out.extend_from_slice(&image.image_base.to_le_bytes());
    out.extend_from_slice(&image.image_size.to_le_bytes());
    out.extend_from_slice(&image_ref.to_le_bytes());
    let pdb_offset: u16 = if pdb_path.is_some() { IMAGE_RECORD_SIZE as u16 } else { 0 };
    out.extend_from_slice(&pdb_offset.to_le_bytes());
    out.extend_from_slice(&[0; 2]);
    if let Some(path) = pdb_path {
        out.extend_from_slice(path);
        out.push(0);
    }
    out.resize(start + length, 0);
}

/// Appends a `SMM_CORE_SMI_DATABASE_STRUCTURE` and its handler entries.
fn write_handler_group(
    out: &mut Vec<u8>,
    images: &[ImageRecord],
    handler_type: &efi::Guid,
    category: u32,
    handlers: &[HandlerRecord],
) {
    let handlers_size: usize = handlers.iter().map(handler_record_size).sum();
    write_common_header(out, SMI_DATABASE_SIGNATURE, SMI_DATABASE_RECORD_SIZE + handlers_size);
    out.extend_from_slice(handler_type.as_bytes());
    out.extend_from_slice(&category.to_le_bytes());
    out.extend_from_slice(&(handlers.len() as u32).to_le_bytes());

    for handler in handlers {
        let length = handler_record_size(handler);
        let start = out.len();
        let image_ref = images
            .iter()
            .position(|image| image.contains(handler.handler))
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(NO_IMAGE_REF);
        let context_offset: u16 = if handler.context.is_empty() { 0 } else { SMI_HANDLER_RECORD_SIZE as u16 };

        out.extend_from_slice(&(length as u32).to_le_bytes());
        out.extend_from_slice(&image_ref.to_le_bytes());
        out.extend_from_slice(&handler.caller.to_le_bytes());
        out.extend_from_slice(&handler.handler.to_le_bytes());
        out.extend_from_slice(&context_offset.to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out.extend_from_slice(&(handler.context.len() as u32).to_le_bytes());
        out.extend_from_slice(&handler.context);
        out.resize(start + length, 0);
    }
}

/// Size of a handler entry, with its context padded to 8 bytes.
fn handler_record_size(handler: &HandlerRecord) -> usize {
    SMI_HANDLER_RECORD_SIZE + handler.context.len().next_multiple_of(8)
}

/// Reads a little-endian `u32`, or 0 if it does not fit in `bytes`.
fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    bytes.get(offset..offset + 4).and_then(|field| field.try_into().ok()).map_or(0, u32::from_le_bytes)
}

/// Reads a little-endian `u64`, or 0 if it does not fit in `bytes`.
fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    bytes.get(offset..offset + 8).and_then(|field| field.try_into().ok()).map_or(0, u64::from_le_bytes)
}

/// Writes a little-endian `u64`. Does nothing if it does not fit in `bytes`.
fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    if let Some(field) = bytes.get_mut(offset..offset + 8) {
        field.copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use patina::{
        management_mode::{guid::MM_DXE_READY_TO_LOCK_PROTOCOL_GUID, supervisor::UserCommandType},
        pi::protocol::communication::EfiMmCommunicateHeader,
    };

    static GUID_A: efi::Guid = efi::Guid::from_fields(0xA000_0001, 0, 0, 0, 0, &[0, 0, 0, 0, 0, 1]);
    static GUID_B: efi::Guid = efi::Guid::from_fields(0xB000_0002, 0, 0, 0, 0, &[0, 0, 0, 0, 0, 2]);

    /// A handler address that is only recorded, never called.
    fn handler(address: usize) -> *const c_void {
        core::ptr::without_provenance(address)
    }

    fn image(base: u64, size: u64, pdb_path: Option<&[u8]>) -> ImageRecord {
        ImageRecord {
            file_guid: GUID_A,
            entry_point: base + 0x10,
            image_base: base,
            image_size: size,
            pdb_path: pdb_path.map(<[u8]>::to_vec),
        }
    }

    fn record(handler: u64, context: &[u8]) -> HandlerRecord {
        HandlerRecord { handler, caller: handler + 1, context: context.to_vec() }
    }

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        read_u32(bytes, offset)
    }

    fn u64_at(bytes: &[u8], offset: usize) -> u64 {
        read_u64(bytes, offset)
    }

    /// Splits a snapshot into its records, checking each length keeps the next one aligned.
    fn records(snapshot: &[u8]) -> Vec<&[u8]> {
        let mut records = Vec::new();
        let mut rest = snapshot;
        while !rest.is_empty() {
            let length = u32_at(rest, 4) as usize;
            assert_eq!(length % 8, 0, "record lengths keep the next record 8-byte aligned");
            assert_eq!(u32_at(rest, 8), DATABASE_REVISION);
            let (record, tail) = rest.split_at(length);
            records.push(record);
            rest = tail;
        }
        records
    }

    /// A `GET_INFO` or `GET_DATA_BY_OFFSET` parameter in a payload of `capacity` bytes.
    fn request(command: u32, message_length: usize, data_size: u64, data_offset: u64, capacity: usize) -> Vec<u8> {
        let mut payload = vec![0u8; capacity];
        payload[0..4].copy_from_slice(&command.to_le_bytes());
        payload[4..8].copy_from_slice(&(message_length as u32).to_le_bytes());
        if message_length >= GET_INFO_SIZE {
            write_u64(&mut payload, DATA_SIZE_OFFSET, data_size);
        }
        if message_length >= GET_DATA_BY_OFFSET_SIZE {
            write_u64(&mut payload, DATA_OFFSET_OFFSET, data_offset);
        }
        payload
    }

    #[test]
    fn test_snapshot_layout_matches_smi_handler_profile_h() {
        let images = [image(0x1000, 0x1000, Some(b"c:\\build\\DriverA.pdb")), image(0x4000, 0x2000, None)];
        let root = [record(0x1100, &[])];
        let guid_groups =
            [HandlerGroup { handler_type: GUID_A, handlers: vec![record(0x4100, &[]), record(0x9000, &[])] }];
        let hardware = [HandlerGroup { handler_type: GUID_B, handlers: vec![record(0x1200, &[1, 2, 3])] }];

        let snapshot = build_snapshot(&images, &root, &guid_groups, &hardware);
        let records = records(&snapshot);
        assert_eq!(records.len(), 5);

        // Image with a PDB path: the path and its NUL follow the 64-byte record.
        let first = records[0];
        assert_eq!(u32_at(first, 0), IMAGE_DATABASE_SIGNATURE);
        assert_eq!(first.len(), IMAGE_RECORD_SIZE + b"c:\\build\\DriverA.pdb\0".len().next_multiple_of(8));
        assert_eq!(&first[16..32], GUID_A.as_bytes());
        assert_eq!((u64_at(first, 32), u64_at(first, 40), u64_at(first, 48)), (0x1010, 0x1000, 0x1000));
        assert_eq!(u32_at(first, 56), 0, "ImageRef is the image index");
        assert_eq!(u16_at(first, 60), IMAGE_RECORD_SIZE as u16);
        assert_eq!(&first[64..85], b"c:\\build\\DriverA.pdb\0");

        // Image without a PDB path.
        let second = records[1];
        assert_eq!(second.len(), IMAGE_RECORD_SIZE);
        assert_eq!(u32_at(second, 56), 1);
        assert_eq!(u16_at(second, 60), 0);

        // Root handlers use the zero GUID.
        let root_record = records[2];
        assert_eq!(u32_at(root_record, 0), SMI_DATABASE_SIGNATURE);
        assert_eq!(&root_record[16..32], patina::BinaryGuid::ZERO.as_bytes());
        assert_eq!((u32_at(root_record, 32), u32_at(root_record, 36)), (CATEGORY_ROOT, 1));
        assert_eq!(root_record.len(), SMI_DATABASE_RECORD_SIZE + SMI_HANDLER_RECORD_SIZE);

        // GUID handlers: one in the second image, one outside every image.
        let guid_record = records[3];
        assert_eq!(&guid_record[16..32], GUID_A.as_bytes());
        assert_eq!((u32_at(guid_record, 32), u32_at(guid_record, 36)), (CATEGORY_GUID, 2));
        let inside = &guid_record[SMI_DATABASE_RECORD_SIZE..];
        assert_eq!(u32_at(inside, 0) as usize, SMI_HANDLER_RECORD_SIZE);
        assert_eq!(u32_at(inside, 4), 1);
        assert_eq!((u64_at(inside, 8), u64_at(inside, 16)), (0x4101, 0x4100));
        assert_eq!((u16_at(inside, 24), u32_at(inside, 28)), (0, 0));
        let outside = &inside[SMI_HANDLER_RECORD_SIZE..];
        assert_eq!(u32_at(outside, 4), NO_IMAGE_REF);

        // Hardware handlers carry their context, padded to 8 bytes.
        let hardware_record = records[4];
        assert_eq!(&hardware_record[16..32], GUID_B.as_bytes());
        assert_eq!((u32_at(hardware_record, 32), u32_at(hardware_record, 36)), (CATEGORY_HARDWARE, 1));
        let entry = &hardware_record[SMI_DATABASE_RECORD_SIZE..];
        assert_eq!(u32_at(entry, 0) as usize, SMI_HANDLER_RECORD_SIZE + 8);
        assert_eq!(u32_at(entry, 4), 0);
        assert_eq!((u16_at(entry, 24), u32_at(entry, 28)), (SMI_HANDLER_RECORD_SIZE as u16, 3));
        assert_eq!(&entry[32..40], &[1, 2, 3, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn test_snapshot_omits_an_empty_root_group_and_a_pdb_path_with_a_nul() {
        let images = [image(0x1000, 0x1000, Some(b"bad\0path"))];
        let snapshot = build_snapshot(&images, &[], &[], &[]);

        assert_eq!(snapshot.len(), IMAGE_RECORD_SIZE);
        assert_eq!(u16_at(&snapshot, 60), 0);
    }

    #[test]
    fn test_get_info_reports_the_snapshot_size() {
        let snapshot = [7u8; 100];
        let mut payload = request(COMMAND_GET_INFO, GET_INFO_SIZE, 0, 0, 64);

        let response = process_request(&snapshot, &mut payload, GET_INFO_SIZE);

        assert_eq!(response, GET_INFO_SIZE);
        assert_eq!(u64_at(&payload, RETURN_STATUS_OFFSET), 0);
        assert_eq!(u64_at(&payload, DATA_SIZE_OFFSET), 100);
    }

    #[test]
    fn test_get_data_returns_the_snapshot_in_chunks_after_the_parameter() {
        let snapshot = (0..=255u8).cycle().take(1000).collect::<Vec<_>>();
        // Room for 64 bytes of data after the parameter.
        let capacity = GET_DATA_BY_OFFSET_SIZE + 64;
        let mut copy = Vec::new();
        let mut offset = 0u64;

        // The loop MmiHandlerProfileAuditTestApp runs.
        while (offset as usize) < snapshot.len() {
            let wanted = (snapshot.len() - offset as usize).min(64) as u64;
            let mut payload = request(COMMAND_GET_DATA_BY_OFFSET, GET_DATA_BY_OFFSET_SIZE, wanted, offset, capacity);

            let response = process_request(&snapshot, &mut payload, GET_DATA_BY_OFFSET_SIZE);

            assert_eq!(u64_at(&payload, RETURN_STATUS_OFFSET), 0);
            let count = u64_at(&payload, DATA_SIZE_OFFSET) as usize;
            assert_eq!(count as u64, wanted);
            assert_eq!(response, GET_DATA_BY_OFFSET_SIZE + count);
            copy.extend_from_slice(&payload[GET_DATA_BY_OFFSET_SIZE..GET_DATA_BY_OFFSET_SIZE + count]);
            offset = u64_at(&payload, DATA_OFFSET_OFFSET);
        }

        assert_eq!(copy, snapshot);
    }

    #[test]
    fn test_get_data_cuts_the_chunk_to_the_space_in_the_buffer() {
        let snapshot = [5u8; 100];
        let capacity = GET_DATA_BY_OFFSET_SIZE + 10;
        let mut payload = request(COMMAND_GET_DATA_BY_OFFSET, GET_DATA_BY_OFFSET_SIZE, 100, 0, capacity);

        let response = process_request(&snapshot, &mut payload, GET_DATA_BY_OFFSET_SIZE);

        assert_eq!(response, capacity);
        assert_eq!(u64_at(&payload, DATA_SIZE_OFFSET), 10);
        assert_eq!(u64_at(&payload, DATA_OFFSET_OFFSET), 10);
    }

    #[test]
    fn test_get_data_past_the_end_returns_no_data() {
        let snapshot = [5u8; 100];
        let mut payload = request(COMMAND_GET_DATA_BY_OFFSET, GET_DATA_BY_OFFSET_SIZE, 16, u64::MAX, 128);

        let response = process_request(&snapshot, &mut payload, GET_DATA_BY_OFFSET_SIZE);

        assert_eq!(response, GET_DATA_BY_OFFSET_SIZE);
        assert_eq!(u64_at(&payload, RETURN_STATUS_OFFSET), 0);
        assert_eq!(u64_at(&payload, DATA_SIZE_OFFSET), 0);
        assert_eq!(u64_at(&payload, DATA_OFFSET_OFFSET), 100);
    }

    #[test]
    fn test_requests_with_a_wrong_size_or_command_report_an_error() {
        let snapshot = [5u8; 100];

        for (command, message_length) in [
            (COMMAND_GET_INFO, GET_DATA_BY_OFFSET_SIZE),
            (COMMAND_GET_DATA_BY_OFFSET, GET_INFO_SIZE),
            (0x55, GET_INFO_SIZE),
        ] {
            let mut payload = request(command, message_length, 16, 0, 128);
            let before = payload.clone();

            let response = process_request(&snapshot, &mut payload, message_length);

            assert_eq!(response, message_length);
            assert_eq!(u64_at(&payload, RETURN_STATUS_OFFSET), u64::MAX);
            assert_eq!(payload[16..], before[16..], "nothing past the header changes");
        }

        // Too short for the header, or longer than the buffer: nothing is touched.
        for message_length in [PARAMETER_HEADER_SIZE - 1, 129] {
            let mut payload = request(COMMAND_GET_INFO, GET_INFO_SIZE, 0, 0, 128);
            let before = payload.clone();
            assert_eq!(process_request(&snapshot, &mut payload, message_length), message_length);
            assert_eq!(payload, before);
        }
    }

    #[test]
    fn test_register_handler_converts_sw_usb_and_other_contexts() {
        let profile = SmiHandlerProfile::new(true);
        let sw_value: usize = 0x42;
        let device_path: [u8; 10] = [0x03, 0x05, 6, 0, 0x01, 0x02, 0x7F, 0xFF, 4, 0];
        let usb = UsbRegisterContext { usb_type: 1, device: device_path.as_ptr() };
        let other = [9u8, 8, 7];

        // SAFETY: Every pointer references a live local of the stated size.
        unsafe {
            let sw_context = core::ptr::from_ref(&sw_value).cast();
            let usb_context = core::ptr::from_ref(&usb).cast();
            assert_eq!(
                profile.register_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x10), 0x11, sw_context, 8),
                efi::Status::SUCCESS
            );
            assert_eq!(
                profile.register_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x20), 0x21, other.as_ptr().cast(), 3),
                efi::Status::SUCCESS
            );
            assert_eq!(
                profile.register_handler(
                    &MM_USB_DISPATCH_PROTOCOL_GUID,
                    handler(0x30),
                    0x31,
                    usb_context,
                    size_of::<UsbRegisterContext>()
                ),
                efi::Status::SUCCESS
            );
            assert_eq!(
                profile.register_handler(&raw const GUID_A, handler(0x40), 0x41, other.as_ptr().cast(), 3),
                efi::Status::SUCCESS
            );
        }

        let groups = profile.hardware_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].handler_type, MM_SW_DISPATCH_PROTOCOL_GUID);
        assert_eq!(
            groups[0].handlers,
            vec![
                HandlerRecord { handler: 0x10, caller: 0x11, context: 0x42u64.to_le_bytes().to_vec() },
                HandlerRecord { handler: 0x20, caller: 0x21, context: Vec::new() },
            ]
        );
        let mut expected_usb = vec![1, 0, 0, 0, 10, 0, 0, 0];
        expected_usb.extend_from_slice(&device_path);
        assert_eq!(groups[1].handlers, vec![HandlerRecord { handler: 0x30, caller: 0x31, context: expected_usb }]);
        assert_eq!(groups[2].handlers, vec![HandlerRecord { handler: 0x40, caller: 0x41, context: other.to_vec() }]);
    }

    #[test]
    fn test_register_handler_drops_a_malformed_or_oversized_usb_device_path() {
        // The first node claims a length shorter than its own header.
        let malformed = vec![0x03, 0x05, 2, 0, 0x7F, 0xFF, 4, 0];
        // One node of MAX_DEVICE_PATH_SIZE bytes, so the end node goes past
        // the limit.
        let mut oversized = vec![0u8; MAX_DEVICE_PATH_SIZE];
        let [length_low, length_high] = (MAX_DEVICE_PATH_SIZE as u16).to_le_bytes();
        oversized[..4].copy_from_slice(&[0x01, 0x04, length_low, length_high]);
        oversized.extend_from_slice(&[0x7F, 0xFF, 4, 0]);

        for device_path in [malformed, oversized] {
            let profile = SmiHandlerProfile::new(true);
            let usb = UsbRegisterContext { usb_type: 0, device: device_path.as_ptr() };

            // SAFETY: usb and device_path are live locals.
            let status = unsafe {
                profile.register_handler(
                    &MM_USB_DISPATCH_PROTOCOL_GUID,
                    handler(0x30),
                    0,
                    core::ptr::from_ref(&usb).cast(),
                    size_of::<UsbRegisterContext>(),
                )
            };

            assert_eq!(status, efi::Status::SUCCESS);
            assert!(profile.hardware_groups()[0].handlers[0].context.is_empty());
        }
    }

    #[test]
    fn test_register_handler_rejects_invalid_arguments() {
        let profile = SmiHandlerProfile::new(true);
        let big = vec![0u8; MAX_CONTEXT_SIZE + 1];

        // SAFETY: Every non-null pointer references a live buffer of the stated size.
        unsafe {
            assert_eq!(
                profile.register_handler(core::ptr::null(), handler(1), 0, core::ptr::null(), 0),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                profile.register_handler(&raw const GUID_A, core::ptr::null(), 0, core::ptr::null(), 0),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                profile.register_handler(&raw const GUID_A, handler(1), 0, big.as_ptr().cast(), 0),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                profile.register_handler(&raw const GUID_A, handler(1), 0, core::ptr::null(), 4),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                profile.register_handler(&raw const GUID_A, handler(1), 0, big.as_ptr().cast(), big.len()),
                efi::Status::INVALID_PARAMETER
            );
        }

        assert!(profile.hardware_groups().is_empty());
    }

    #[test]
    fn test_unregister_handler_matches_the_handler_and_context() {
        let profile = SmiHandlerProfile::new(true);
        let (first, second): (usize, usize) = (1, 2);

        // SAFETY: Every pointer references a live local of the stated size.
        unsafe {
            let first_context = core::ptr::from_ref(&first).cast();
            let second_context = core::ptr::from_ref(&second).cast();
            profile.register_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x10), 0, first_context, 8);
            profile.register_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x10), 0, second_context, 8);
            profile.register_handler(&raw const GUID_A, handler(0x20), 0, core::ptr::null(), 0);

            // Unknown type, unknown handler, and a context that matches nothing.
            assert_eq!(
                profile.unregister_handler(&raw const GUID_B, handler(0x10), core::ptr::null(), 0),
                efi::Status::NOT_FOUND
            );
            assert_eq!(
                profile.unregister_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x99), core::ptr::null(), 0),
                efi::Status::NOT_FOUND
            );
            let third: usize = 3;
            assert_eq!(
                profile.unregister_handler(
                    &MM_SW_DISPATCH_PROTOCOL_GUID,
                    handler(0x10),
                    core::ptr::from_ref(&third).cast(),
                    8
                ),
                efi::Status::NOT_FOUND
            );

            // The context picks the second registration.
            assert_eq!(
                profile.unregister_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x10), second_context, 8),
                efi::Status::SUCCESS
            );
            assert_eq!(profile.hardware_groups()[0].handlers[0].context, 1u64.to_le_bytes().to_vec());

            // Without a context the first match goes, and the empty group goes with it.
            assert_eq!(
                profile.unregister_handler(&MM_SW_DISPATCH_PROTOCOL_GUID, handler(0x10), core::ptr::null(), 0),
                efi::Status::SUCCESS
            );
            assert_eq!(profile.hardware_groups().len(), 1);
            assert_eq!(profile.hardware_groups()[0].handler_type, GUID_A);

            assert_eq!(
                profile.unregister_handler(core::ptr::null(), handler(0x20), core::ptr::null(), 0),
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                profile.unregister_handler(&raw const GUID_A, handler(0x20), core::ptr::null(), 8),
                efi::Status::INVALID_PARAMETER
            );
        }
    }

    /// A legacy communication buffer of `total` bytes holding `message` for the profile GUID.
    fn profile_comm_buffer(message: &[u8], total: usize) -> Vec<u64> {
        let mut storage = vec![0u64; total.div_ceil(8)];
        let header = EfiMmCommunicateHeader::new(patina::Guid::from_ref(&SMI_HANDLER_PROFILE_GUID), message.len());
        // SAFETY: storage holds total bytes, enough for the header and the message.
        unsafe {
            let base = storage.as_mut_ptr().cast::<u8>();
            core::ptr::copy_nonoverlapping(header.as_bytes().as_ptr(), base, EfiMmCommunicateHeader::size());
            core::ptr::copy_nonoverlapping(message.as_ptr(), base.add(EfiMmCommunicateHeader::size()), message.len());
        }
        storage
    }

    /// The payload of a communication buffer from [`profile_comm_buffer`].
    fn payload_of(storage: &[u64], total: usize) -> &[u8] {
        // SAFETY: storage holds total bytes.
        let bytes = unsafe { core::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), total) };
        &bytes[EfiMmCommunicateHeader::size()..]
    }

    fn guid_handler(_: &efi::Guid, _: *mut c_void, _: *mut usize) -> efi::Status {
        efi::Status::SUCCESS
    }

    #[test]
    fn test_profile_is_served_through_the_user_communication_buffer() {
        static PROFILED: MmUserCore = MmUserCore::new_with_smi_handler_profile();
        let hobs = crate::tests::HobListBuffer::new().driver_at(0x1234).build();
        let status = PROFILED.entry_point_worker::<crate::tests::BarePlatform>(
            UserCommandType::StartUserCore as u64,
            hobs.as_ptr() as u64,
            0,
        );
        assert_eq!(status, efi::Status::SUCCESS.as_usize() as u64);
        let core = MmUserCore::instance();

        // A child dispatcher reports a hardware handler through the installed protocol.
        let protocol = core
            .protocol_db
            .locate_protocol(&SMI_HANDLER_PROFILE_GUID)
            .expect("the profile protocol is installed")
            .cast::<SmiHandlerProfileProtocol>();
        // SAFETY: protocol is the static interface installed at start.
        let status = unsafe {
            ((*protocol).register_handler)(protocol, &raw const GUID_B, handler(0x5000), 0x5001, core::ptr::null(), 0)
        };
        assert_eq!(status, efi::Status::SUCCESS);
        core.mmi_db.register_internal_handler(guid_handler, Some(&GUID_A)).expect("handler registers");

        // Nothing answers the profile GUID before MM Ready To Lock.
        assert!(core.smi_handler_profile.snapshot().is_none());
        let ready_to_lock: &efi::Guid = &MM_DXE_READY_TO_LOCK_PROTOCOL_GUID;
        let status = core.mmi_db.mmi_manage(
            Some(ready_to_lock),
            core::ptr::null(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        );
        assert_eq!(status, efi::Status::SUCCESS);
        let snapshot = core.smi_handler_profile.snapshot().expect("the snapshot is built at MM Ready To Lock").to_vec();

        // The driver image, the GUID handlers (including the profile handler) and the hardware
        // handler are all listed.
        let records = records(&snapshot);
        let image =
            records.iter().find(|record| u32_at(record, 0) == IMAGE_DATABASE_SIGNATURE).expect("an image record");
        assert_eq!(u64_at(image, 32), 0x1234, "the driver entry point");
        let types = records
            .iter()
            .filter(|record| u32_at(record, 0) == SMI_DATABASE_SIGNATURE)
            .map(|record| (record[16..32].to_vec(), u32_at(record, 32)))
            .collect::<Vec<_>>();
        assert!(types.contains(&(GUID_A.as_bytes().to_vec(), CATEGORY_GUID)));
        assert!(types.contains(&(SMI_HANDLER_PROFILE_GUID.as_bytes().to_vec(), CATEGORY_GUID)));
        assert!(types.contains(&(GUID_B.as_bytes().to_vec(), CATEGORY_HARDWARE)));

        // GET_INFO through the communication buffer.
        let total = EfiMmCommunicateHeader::size() + 128;
        let info = request(COMMAND_GET_INFO, GET_INFO_SIZE, 0, 0, GET_INFO_SIZE);
        let buffer = profile_comm_buffer(&info, total);
        let mut returned = 0;
        let status = core.dispatch_synchronous_mmi(buffer.as_ptr() as u64, total as u64, &mut returned);
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(returned as usize, EfiMmCommunicateHeader::size() + GET_INFO_SIZE);
        assert_eq!(u64_at(payload_of(&buffer, total), DATA_SIZE_OFFSET) as usize, snapshot.len());

        // GET_DATA_BY_OFFSET in chunks; each chunk follows the parameter in the same buffer.
        let room = 128 - GET_DATA_BY_OFFSET_SIZE;
        let mut copy = Vec::new();
        while copy.len() < snapshot.len() {
            let get = request(
                COMMAND_GET_DATA_BY_OFFSET,
                GET_DATA_BY_OFFSET_SIZE,
                room as u64,
                copy.len() as u64,
                GET_DATA_BY_OFFSET_SIZE,
            );
            let buffer = profile_comm_buffer(&get, total);
            let status = core.dispatch_synchronous_mmi(buffer.as_ptr() as u64, total as u64, &mut returned);
            assert_eq!(status, efi::Status::SUCCESS);

            let payload = payload_of(&buffer, total);
            assert_eq!(u64_at(payload, RETURN_STATUS_OFFSET), 0);
            let count = u64_at(payload, DATA_SIZE_OFFSET) as usize;
            assert!(count > 0 && count <= room);
            assert_eq!(returned as usize, EfiMmCommunicateHeader::size() + GET_DATA_BY_OFFSET_SIZE + count);
            copy.extend_from_slice(&payload[GET_DATA_BY_OFFSET_SIZE..GET_DATA_BY_OFFSET_SIZE + count]);
            assert_eq!(u64_at(payload, DATA_OFFSET_OFFSET) as usize, copy.len());
        }
        assert_eq!(copy, snapshot);

        // A buffer that is not the active communication buffer gets no data past its message.
        let mut message = request(COMMAND_GET_DATA_BY_OFFSET, GET_DATA_BY_OFFSET_SIZE, 16, 0, 128);
        let mut size = GET_DATA_BY_OFFSET_SIZE;
        let status = core.mmi_db.mmi_manage(
            Some(&SMI_HANDLER_PROFILE_GUID),
            core::ptr::null(),
            message.as_mut_ptr().cast(),
            &raw mut size,
        );
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(size, GET_DATA_BY_OFFSET_SIZE);
        assert_eq!(u64_at(&message, DATA_SIZE_OFFSET), 0);
        assert!(message[GET_DATA_BY_OFFSET_SIZE..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn test_disabled_profile_installs_and_serves_nothing() {
        static PLAIN: MmUserCore = MmUserCore::new();
        let hobs = crate::tests::HobListBuffer::new().build();
        PLAIN.entry_point_worker::<crate::tests::BarePlatform>(
            UserCommandType::StartUserCore as u64,
            hobs.as_ptr() as u64,
            0,
        );
        let core = MmUserCore::instance();

        assert!(core.protocol_db.locate_protocol(&SMI_HANDLER_PROFILE_GUID).is_none());
        let ready_to_lock: &efi::Guid = &MM_DXE_READY_TO_LOCK_PROTOCOL_GUID;
        core.mmi_db.mmi_manage(Some(ready_to_lock), core::ptr::null(), core::ptr::null_mut(), core::ptr::null_mut());

        assert!(core.smi_handler_profile.snapshot().is_none());
        let mut message = request(COMMAND_GET_INFO, GET_INFO_SIZE, 0, 0, GET_INFO_SIZE);
        let mut size = GET_INFO_SIZE;
        let status = core.mmi_db.mmi_manage(
            Some(&SMI_HANDLER_PROFILE_GUID),
            core::ptr::null(),
            message.as_mut_ptr().cast(),
            &raw mut size,
        );
        assert_eq!(status, efi::Status::NOT_FOUND);
    }
}
