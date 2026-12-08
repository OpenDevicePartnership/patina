//! DXE Core Protocol
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{ffi::c_void, mem::size_of, ptr::NonNull};

use alloc::{slice, vec, vec::Vec};
use patina::standard::efi;
use patina::{
    OwnedGuid, driver,
    error::EfiError,
    log_debug_assert,
    uefi::device_path::{DevicePath, node::EndEntire},
};
use tpl_mutex::TplMutex;

use crate::{
    allocator::core_allocate_pool,
    driver_services::{core_connect_controller, core_disconnect_controller},
    events::{EVENT_DB, signal_event},
    protocol_db::{DXE_CORE_HANDLE, SpinLockedProtocolDb},
    systemtables::EfiSystemTable,
    tpl_mutex,
};

pub static PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

/// Installs a protocol interface on a handle.
///
///
/// This function is safe because `interface` is an opaque pointer that is stored but never
/// dereferenced. All other parameters are value types.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
pub fn core_install_protocol_interface(
    handle: Option<efi::Handle>,
    protocol: efi::Guid,
    interface: *mut c_void,
) -> Result<efi::Handle, EfiError> {
    #[cfg(test)]
    if tests::InstallFailure::take() {
        return Err(EfiError::OutOfResources);
    }

    log::info!("InstallProtocolInterface: {:?} @ {:#x?}", OwnedGuid::from(protocol), interface);

    // Keep TPL raised while signaling all protocol notifications, matching EDK II.
    // CALLBACK and NOTIFY callbacks remain pending until TPL is restored below
    // their notification level.
    let tpl_mutex = TplMutex::new(efi::TPL_NOTIFY, (), "protocol_install_notify");
    tpl_mutex
        .with_checked_lock(|()| {
            let (handle, notifies) = PROTOCOL_DB.install_protocol_interface(handle, protocol, interface)?;

            let mut closed_events = Vec::new();

            for notify in notifies {
                if signal_event(notify.event) == efi::Status::INVALID_PARAMETER {
                    //means event doesn't exist (probably closed).
                    closed_events.push(notify.event); // Other error cases not actionable.
                }
            }

            if !closed_events.is_empty()
                && let Err(err) = PROTOCOL_DB.unregister_protocol_notify_events(closed_events)
            {
                log::warn!("Could not remove closed protocol notifications: {err}");
            }

            Ok(handle)
        })
        .map_err(|_| EfiError::NotReady)?
}

/// Installs a protocol interface on a handle.
///
///
/// # Safety
///
/// `handle` must be a valid pointer to an `efi::Handle` (may point to a null handle for new handle
/// creation). `protocol` must be a valid pointer to an `efi::Guid`. Both are null checked, but
/// validity of the referenced memory is the caller's responsibility. The `interface` pointer is
/// stored in the protocol database and the caller must ensure it remains valid for as long as the
/// interface is registered in the protocol database (i.e. until it is uninstalled via
/// `uninstall_protocol_interface` or `uninstall_multiple_protocol_interfaces`, or replaced via
/// `reinstall_protocol_interface`).
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_install_protocol_interface`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn install_protocol_interface(
    handle: *mut efi::Handle,
    protocol: *mut efi::Guid,
    interface_type: efi::InterfaceType,
    interface: *mut c_void,
) -> efi::Status {
    if handle.is_null() || protocol.is_null() || interface_type != efi::NATIVE_INTERFACE {
        return efi::Status::INVALID_PARAMETER;
    }
    // SAFETY: Caller must ensure that handle and protocol are valid pointers. They are null-checked above.
    let caller_handle = unsafe { handle.read_unaligned() };
    // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
    let caller_protocol = unsafe { protocol.read_unaligned() };

    let caller_handle = if caller_handle.is_null() { None } else { Some(caller_handle) };

    let installed_handle = match core_install_protocol_interface(caller_handle, caller_protocol, interface) {
        Err(err) => return err.into(),
        Ok(handle) => handle,
    };

    // SAFETY: Caller must ensure that handle is a valid pointer. It is checked for null above.
    unsafe { handle.write_unaligned(installed_handle) };

    efi::Status::SUCCESS
}

/// Uninstalls a protocol interface on a handle.
///
///
/// This function is safe because `interface` is an opaque pointer used for
/// comparison but never dereferenced. All other parameters are value types.
///
/// Instances the core marked non-removable (FV, FVB and device path instances
/// the dispatcher depends on, see #1126) are never uninstalled and
/// `ACCESS_DENIED` is returned.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
pub fn core_uninstall_protocol_interface(
    handle: efi::Handle,
    protocol: efi::Guid,
    interface: *mut c_void,
) -> Result<(), EfiError> {
    log::info!("UninstallProtocolInterface: {:?} @ {:#x?}", OwnedGuid::from(protocol), interface);

    // Check if the handle/protocol/interface triple is legitimate
    let found_interface = PROTOCOL_DB.get_interface_for_handle(handle, protocol)?;
    if found_interface != interface {
        return Err(EfiError::NotFound);
    }

    if PROTOCOL_DB.is_protocol_non_removable(handle, protocol)? {
        return Err(EfiError::AccessDenied);
    }

    //attempt to close all OPEN_BY_DRIVER usages.
    let mut usage_close_status = Ok(());
    let mut disconnected_agents = Vec::new();
    loop {
        let mut item_found = false;
        let usages = match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol) {
            Ok(usages) => usages,
            Err(EfiError::NotFound) => Vec::new(),
            Err(err) => return Err(err),
        };

        for usage in usages {
            if (usage.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
                debug_assert!(usage.agent_handle.is_some());
                // Prevent a Stop() that succeeds without closing its usage from causing an infinite loop.
                if disconnected_agents.contains(&usage.agent_handle) {
                    usage_close_status = Err(EfiError::AccessDenied);
                    break;
                }
                // SAFETY: handles are validated inside core_disconnect_controller. The implicit UEFI
                // spec assumption that driver bindings remain valid for the duration of the call
                // cannot be verified here; see core_disconnect_controller's safety documentation.
                usage_close_status = unsafe { core_disconnect_controller(handle, usage.agent_handle, None) };
                if usage_close_status.is_ok() {
                    item_found = true;
                    disconnected_agents.push(usage.agent_handle);
                }
                break;
            }
        }

        if !item_found {
            break;
        }
    }

    //Attempt to remove BY_HANDLE_PROTOCOL, GET_PROTOCOL, and TEST_PROTOCOL usages.
    let mut unclosed_usages = false;
    if usage_close_status.is_ok() {
        let usages = match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol) {
            Ok(usages) => usages,
            Err(EfiError::NotFound) => Vec::new(),
            Err(err) => return Err(err),
        };

        for usage in usages {
            if usage.attributes
                & (driver::OPEN_PROTOCOL_BY_HANDLE | driver::OPEN_PROTOCOL_GET | driver::OPEN_PROTOCOL_TEST)
                != 0
            {
                let result = PROTOCOL_DB.remove_protocol_usage(
                    handle,
                    protocol,
                    usage.agent_handle,
                    usage.controller_handle,
                    Some(usage.attributes),
                );
                if result.is_err() {
                    unclosed_usages = true;
                }
            } else {
                unclosed_usages = true;
            }
        }
    }

    if usage_close_status.is_err() || unclosed_usages {
        // SAFETY: Handle is validated above and reconnect is best-effort to restore state.
        unsafe {
            let _result = core_connect_controller(handle, Vec::new(), None, true);
        }
        return Err(EfiError::AccessDenied);
    }

    PROTOCOL_DB.uninstall_protocol_interface(handle, protocol, interface)
}

/// Uninstalls a protocol interface from a handle.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. It is null checked, but validity of the
/// referenced memory is the caller's responsibility. NOTE: `interface` is not dereferenced in this
/// function, so its validity is not required for safety.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_uninstall_protocol_interface`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn uninstall_protocol_interface(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    interface: *mut c_void,
) -> efi::Status {
    if protocol.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
    let caller_protocol = unsafe { protocol.read_unaligned() };

    core_uninstall_protocol_interface(handle, caller_protocol, interface)
        .map_or_else(core::convert::Into::into, |()| efi::Status::SUCCESS)
}

// {2ED6CB57-3A78-4C39-9A2A-CA037841D286}
const PRIVATE_DUMMY_INTERFACE_GUID: efi::Guid =
    efi::Guid::from_fields(0x2ed6cb57, 0x3a78, 0x4c39, 0x9a, 0x2a, &[0xca, 0x03, 0x78, 0x41, 0xd2, 0x86]);

/// Keeps a handle alive across protocol removal and rollback.
///
/// Reentrant operations borrow the existing dummy interface. Only the installing
/// stack frame removes it, after all other (nested) operations have returned.
struct DummyInterfaceGuard {
    owned_handle: Option<efi::Handle>,
}

impl DummyInterfaceGuard {
    fn new(handle: efi::Handle) -> Result<Self, EfiError> {
        match PROTOCOL_DB.install_protocol_interface(Some(handle), PRIVATE_DUMMY_INTERFACE_GUID, core::ptr::null_mut())
        {
            Ok(_) => Ok(Self { owned_handle: Some(handle) }),
            Err(EfiError::InvalidParameter) => {
                // The dummy protocol is only installed once per handle. If INVALID_PARAMETER
                // is returned, then the dummy protocol is already installed on this handle.
                PROTOCOL_DB.get_interface_for_handle(handle, PRIVATE_DUMMY_INTERFACE_GUID)?;
                Ok(Self { owned_handle: None })
            }
            Err(err) => Err(err),
        }
    }
}

impl Drop for DummyInterfaceGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.owned_handle
            && let Err(err) =
                PROTOCOL_DB.uninstall_protocol_interface(handle, PRIVATE_DUMMY_INTERFACE_GUID, core::ptr::null_mut())
        {
            log_debug_assert!("Failed to uninstall dummy interface on handle {handle:?} with error {err}");
        }
    }
}

/// Reinstalls a protocol interface on a handle.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. It is null checked, but validity of the
/// referenced memory is the caller's responsibility. Throughout the lifetime of the interface
/// reference, the caller must ensure it remains valid.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn reinstall_protocol_interface(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    old_interface: *mut c_void,
    new_interface: *mut c_void,
) -> efi::Status {
    if protocol.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // A dummy protocol is installed onto the handle to keep it alive in case the last
    // protocol interface on the handle fails to uninstall. A guard is used to prevent
    // multiple dummy interfaces from being installed on the same handle when that handle
    // might have already had the dummy interface installed (nested call protection).
    let dummy_interface = match DummyInterfaceGuard::new(handle) {
        Ok(guard) => guard,
        Err(err) => return err.into(),
    };

    // Call uninstall to close all agents that are currently consuming old_interface.
    // SAFETY: `protocol` is checked for null above. `handle` and `old_interface` are passed
    // through from the caller per the function-level safety contract.
    match unsafe { uninstall_protocol_interface(handle, protocol, old_interface) } {
        efi::Status::SUCCESS => (),
        err => return err,
    }

    // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
    let protocol = unsafe { protocol.read_unaligned() };

    // Call install to install the new interface and trigger any notifies
    if let Err(err) = core_install_protocol_interface(Some(handle), protocol, new_interface) {
        return err.into();
    }

    // Drop the dummy interface before reconnecting the controller.
    drop(dummy_interface);

    // Connect controller so agents that were forced to release old_interface can now consume new_interface. Error
    // status is ignored.
    // SAFETY: handle is valid and reconnect is best-effort to restore state after reinstall.
    unsafe {
        let _ = core_connect_controller(handle, Vec::new(), None, true);
    }

    efi::Status::SUCCESS
}

/// Registers for notification when a protocol interface is installed.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `registration` must be a valid pointer
/// to receive the registration key. Both are null checked, but validity of the referenced memory
/// is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn register_protocol_notify(
    protocol: *mut efi::Guid,
    event: efi::Event,
    registration: *mut *mut c_void,
) -> efi::Status {
    if protocol.is_null() || registration.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }
    match EVENT_DB.is_valid(event) {
        Ok(true) => (),
        Ok(false) => return efi::Status::INVALID_PARAMETER,
        Err(err) => return err.into(),
    }
    let protocol_guid = {
        // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
        unsafe { protocol.read_unaligned() }
    };
    match PROTOCOL_DB.register_protocol_notify(protocol_guid, event) {
        Err(err) => err.into(),
        Ok(new_registration) => {
            // SAFETY: Caller must ensure that registration is a valid pointer. It is checked for null above.
            unsafe { registration.write_unaligned(new_registration) };
            efi::Status::SUCCESS
        }
    }
}

/// Locates handles that support a specified protocol.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid` when `search_type` is `BY_PROTOCOL`.
/// `search_key` must be a valid registration key when `search_type` is `BY_REGISTER_NOTIFY`.
/// `buffer_size` must be a valid pointer to a `usize`.
/// `handle_buffer` must be valid for writes of the number of handles indicated by `buffer_size`.
///  All pointers are null checked, but validity of the referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn locate_handle(
    search_type: efi::LocateSearchType,
    protocol: *mut efi::Guid,
    search_key: *mut c_void,
    buffer_size: *mut usize,
    handle_buffer: *mut efi::Handle,
) -> efi::Status {
    let search_result = match search_type {
        efi::ALL_HANDLES => PROTOCOL_DB.locate_handles(None),
        efi::BY_REGISTER_NOTIFY => {
            if search_key.is_null() || buffer_size.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }

            // SAFETY: The caller provides a readable and writable size, null-checked above.
            let input_size = unsafe { buffer_size.read_unaligned() };

            match PROTOCOL_DB.next_handle_for_registration_with_capacity(
                search_key,
                input_size,
                !handle_buffer.is_null(),
            ) {
                Ok(handle) => Ok(vec![handle]),
                Err(EfiError::BufferTooSmall) => {
                    // SAFETY: The caller provides a writable size, null-checked above.
                    unsafe { buffer_size.write_unaligned(size_of::<efi::Handle>()) };
                    return efi::Status::BUFFER_TOO_SMALL;
                }
                Err(err) => Err(err),
            }
        }
        efi::BY_PROTOCOL => {
            if protocol.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }
            // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
            PROTOCOL_DB.locate_handles(Some(unsafe { protocol.read_unaligned() }))
        }
        _ => return efi::Status::INVALID_PARAMETER,
    };

    match search_result {
        Err(err) => err.into(),
        Ok(mut list) => {
            if list.is_empty() {
                return efi::Status::NOT_FOUND;
            }
            if buffer_size.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }

            list.shrink_to_fit();
            // SAFETY: Caller must ensure that buffer_size is a valid pointer. It is checked for null above.
            let input_size = unsafe { buffer_size.read_unaligned() };
            // SAFETY: Caller must ensure that buffer_size is a valid pointer. It is checked for null above.
            unsafe {
                buffer_size.write_unaligned(list.len() * size_of::<efi::Handle>());
            }
            if input_size < list.len() * size_of::<efi::Handle>() {
                return efi::Status::BUFFER_TOO_SMALL;
            }
            if handle_buffer.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }

            // SAFETY: Caller must ensure that handle_buffer is valid for writes of list.len() handles. It is checked for null above.
            unsafe {
                core::ptr::copy(
                    list.as_ptr().cast::<u8>(),
                    handle_buffer.cast::<u8>(),
                    list.len() * core::mem::size_of::<efi::Handle>(),
                );
            }

            efi::Status::SUCCESS
        }
    }
}

/// Retrieves a protocol interface from a handle.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `interface` must be a valid pointer to
/// receive the protocol interface pointer. Both are null checked by the underlying `open_protocol`
/// implementation, but validity of the referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by the underlying protocol open operation.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
#[cfg_attr(coverage, coverage(off))]
pub unsafe extern "efiapi" fn handle_protocol(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    interface: *mut *mut c_void,
) -> efi::Status {
    // SAFETY: `protocol` and `interface` are forwarded from the caller per this function's safety
    // contract. `DXE_CORE_HANDLE` is a valid static handle. A null controller handle and
    // `BY_HANDLE_PROTOCOL` attributes are safe constant values.
    unsafe {
        open_protocol(
            handle,
            protocol,
            interface,
            DXE_CORE_HANDLE,
            core::ptr::null_mut(),
            driver::OPEN_PROTOCOL_BY_HANDLE,
        )
    }
}

/// Opens a protocol interface on a handle, recording the usage in the protocol database.
///
///
/// Returns the interface pointer.
///
/// # Errors
///
/// Returns the status codes `EFI_BOOT_SERVICES.OpenProtocol()` defines.
///
/// # Safety
///
/// The implicit UEFI spec assumption that driver bindings remain valid for the duration of the
/// call cannot be verified here, see `core_disconnect_controller`'s safety documentation. This
/// function inherits that same caveat when `attributes` has `EXCLUSIVE` set, since preempting an
/// existing `BY_DRIVER` holder calls `core_disconnect_controller`.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
pub unsafe fn core_open_protocol(
    handle: efi::Handle,
    protocol: efi::Guid,
    agent_handle: Option<efi::Handle>,
    controller_handle: Option<efi::Handle>,
    attributes: u32,
) -> Result<*mut c_void, EfiError> {
    // Reject invalid requests before any side effect (such as disconnecting drivers) takes place.
    PROTOCOL_DB.validate_open_protocol_parameters(handle, agent_handle, controller_handle, attributes)?;

    // EXCLUSIVE (and BY_DRIVER | EXCLUSIVE) first request every BY_DRIVER holder to release the protocol.
    if (attributes & driver::OPEN_PROTOCOL_EXCLUSIVE) != 0 {
        let usages = match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol) {
            Err(EfiError::NotFound) => Vec::new(),
            Err(err) => return Err(err),
            Ok(usages) => usages,
        };

        // An existing exclusive holder cannot be preempted, add_protocol_usage reports it below.
        if !usages.iter().any(|usage| (usage.attributes & driver::OPEN_PROTOCOL_EXCLUSIVE) != 0) {
            // The loop stops when a BY_DRIVER holder no longer exists, a disconnect fails, or
            // a holder that was already disconnected still has a BY_DRIVER usage.
            let mut disconnected_agents = Vec::new();
            loop {
                let usages = match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol) {
                    Err(EfiError::NotFound) => break,
                    Err(err) => return Err(err),
                    Ok(usages) => usages,
                };

                let Some(usage) = usages.iter().find(|usage| (usage.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0)
                else {
                    break;
                };

                // A driver whose Stop() succeeds without closing its BY_DRIVER usage could allow the loop to
                // run infinitely. The UEFI spec states that ACCESS_DENIED should be returned when a BY_DRIVER
                // usage remains after DisconnectController() is called, so that case is denied here.
                if disconnected_agents.contains(&usage.agent_handle) {
                    return Err(EfiError::AccessDenied);
                }

                // SAFETY: handles are validated inside core_disconnect_controller. The implicit UEFI
                // spec assumption that driver bindings remain valid for the duration of the call
                // cannot be verified here. See core_disconnect_controller's safety documentation.
                // Note: A failed disconnect is reported as ACCESS_DENIED immediately.
                if unsafe { core_disconnect_controller(handle, usage.agent_handle, None) }.is_err() {
                    return Err(EfiError::AccessDenied);
                }
                disconnected_agents.push(usage.agent_handle);
            }
        }
    }

    PROTOCOL_DB.add_protocol_usage(handle, protocol, agent_handle, controller_handle, attributes)?;

    PROTOCOL_DB.get_interface_for_handle(handle, protocol)
}

/// Closes a protocol usage previously opened by [`core_open_protocol`].
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
#[cfg_attr(coverage, coverage(off))]
pub fn core_close_protocol(
    handle: efi::Handle,
    protocol: efi::Guid,
    agent_handle: efi::Handle,
    controller_handle: Option<efi::Handle>,
) -> Result<(), EfiError> {
    PROTOCOL_DB.remove_protocol_usage(handle, protocol, Some(agent_handle), controller_handle, None)
}

/// Opens a protocol interface on a handle with usage tracking.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `interface` must be a valid pointer to
/// receive the protocol interface pointer (may be null only when `attributes` is
/// `OPEN_PROTOCOL_TEST_PROTOCOL`). Both are null checked, but validity of the referenced memory
/// is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_open_protocol`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn open_protocol(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    interface: *mut *mut c_void,
    agent_handle: efi::Handle,
    controller_handle: efi::Handle,
    attributes: u32,
) -> efi::Status {
    if protocol.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
    let protocol = unsafe { protocol.read_unaligned() };

    if interface.is_null() && attributes != driver::OPEN_PROTOCOL_TEST {
        return efi::Status::INVALID_PARAMETER;
    }

    let agent_handle = match PROTOCOL_DB.validate_handle(agent_handle) {
        Ok(()) => Some(agent_handle),
        Err(EfiError::InvalidParameter) => None,
        Err(err) => return err.into(),
    };

    let controller_handle = match PROTOCOL_DB.validate_handle(controller_handle) {
        Ok(()) => Some(controller_handle),
        Err(EfiError::InvalidParameter) => None,
        Err(err) => return err.into(),
    };

    // SAFETY: handles are validated above. The implicit UEFI spec assumption that driver bindings
    // remain valid for the duration of the call cannot be verified here. See
    // core_disconnect_controller's safety documentation.
    let desired_interface =
        match unsafe { core_open_protocol(handle, protocol, agent_handle, controller_handle, attributes) } {
            Ok(interface) => interface,
            Err(EfiError::Unsupported) => {
                if attributes != driver::OPEN_PROTOCOL_TEST && !interface.is_null() {
                    // SAFETY: Caller must ensure that interface is a valid pointer if it is non-null.
                    unsafe { interface.write_unaligned(core::ptr::null_mut()) };
                }
                return efi::Status::UNSUPPORTED;
            }
            Err(EfiError::AlreadyStarted) => {
                // Matches EDK II behavior to hand back the interface, since a bus driver treats this as non-fatal.
                if !interface.is_null()
                    && let Ok(desired_interface) = PROTOCOL_DB.get_interface_for_handle(handle, protocol)
                {
                    // SAFETY: Caller must ensure that interface is a valid pointer if it is non-null.
                    unsafe { interface.write_unaligned(desired_interface) };
                }
                return efi::Status::ALREADY_STARTED;
            }
            Err(err) => return err.into(),
        };

    if attributes != driver::OPEN_PROTOCOL_TEST {
        // SAFETY: Caller must ensure that interface is a valid pointer if it is non-null.
        unsafe { interface.write_unaligned(desired_interface) };
    }
    efi::Status::SUCCESS
}

/// Closes a protocol on a handle that was previously opened.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. It is null checked, but validity of the
/// referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_close_protocol`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn close_protocol(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    agent_handle: efi::Handle,
    controller_handle: efi::Handle,
) -> efi::Status {
    if protocol.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    if let Err(err) = PROTOCOL_DB.validate_handle(agent_handle) {
        return err.into();
    }

    let controller_handle = match controller_handle {
        _ if controller_handle.is_null() => None,
        _ => {
            if let Err(err) = PROTOCOL_DB.validate_handle(controller_handle) {
                return err.into();
            }
            Some(controller_handle)
        }
    };

    let protocol_guid = {
        // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
        unsafe { protocol.read_unaligned() }
    };
    match core_close_protocol(handle, protocol_guid, agent_handle, controller_handle) {
        Err(err) => err.into(),
        Ok(()) => efi::Status::SUCCESS,
    }
}

/// Retrieves the list of agents that currently have a protocol interface opened.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `entry_buffer` must be a valid pointer
/// to receive an allocated array of `OpenProtocolInformationEntry`. `entry_count` must be a valid
/// pointer to receive the number of entries. All pointers are null checked, but validity of the
/// referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn open_protocol_information(
    handle: efi::Handle,
    protocol: *mut efi::Guid,
    entry_buffer: *mut *mut efi::OpenProtocolInformationEntry,
    entry_count: *mut usize,
) -> efi::Status {
    if protocol.is_null() || entry_buffer.is_null() || entry_count.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let protocol_guid = {
        // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
        unsafe { protocol.read_unaligned() }
    };
    let mut open_info: Vec<efi::OpenProtocolInformationEntry> =
        match PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, protocol_guid) {
            Err(err) => return err.into(),
            Ok(info) => info.into_iter().map(efi::OpenProtocolInformationEntry::from).collect(),
        };

    open_info.shrink_to_fit();

    let buffer_size = open_info.len() * size_of::<efi::OpenProtocolInformationEntry>();
    //caller is supposed to free the entry buffer using FreePool, so we need to allocate it using allocate pool.
    match core_allocate_pool(efi::BOOT_SERVICES_DATA, buffer_size) {
        Err(err) => err.into(),
        Ok(allocation) =>
        // SAFETY: Caller must ensure that entry_buffer and entry_count are valid pointers. They are null-checked above.
        unsafe {
            entry_buffer.write_unaligned(allocation.cast::<efi::OpenProtocolInformationEntry>());
            entry_count.write_unaligned(open_info.len());
            core::ptr::copy(
                open_info.as_ptr().cast::<u8>(),
                allocation.cast::<u8>(),
                open_info.len() * size_of::<efi::OpenProtocolInformationEntry>(),
            );
            efi::Status::SUCCESS
        },
    }
}

// `VaList::arg` was renamed to `next_arg` when `c_variadic` was stabilized in Rust 1.99.
#[rustversion::since(1.99)]
macro_rules! va_arg {
    ($args:expr) => {
        $args.next_arg()
    };
}

#[rustversion::before(1.99)]
macro_rules! va_arg {
    ($args:expr) => {
        $args.arg()
    };
}

/// Installs multiple protocol interfaces.
///
/// # Safety
///
/// `handle` must be a valid pointer to an `efi::Handle` (may point to a null handle for new
/// handle creation). `args` must consist of paired `(*mut efi::Guid, *mut c_void)` entries
/// terminated by a null `*mut efi::Guid` sentinel.
/// A non-null device path interface must point to a readable, EndEntire-terminated path
/// that remains unchanged during the call and valid while installed.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the atomic-install and protocol-database locks.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "C" fn install_multiple_protocol_interfaces(handle: *mut efi::Handle, mut args: ...) -> efi::Status {
    // The UEFI spec does not indicate whether the protocols installed here are atomic with respect to notify  - i.e.
    // whether any registered notifies should be invoked between the installation of the multiple protocols, or only
    // after all protocols are installed. Despite the spec ambiguity, the reference EDK2 C implementation does raise to
    // TPL_NOTIFY prior to installing any of the interfaces, which has the effect of deferring any protocol notify
    // callbacks until after all protocols are installed. This code matches those semantics by using a TPL guard here
    // to ensure the logic of this function is conducted at TPL_NOTIFY.
    let tpl_mutex = TplMutex::new(efi::TPL_NOTIFY, (), "atomic_protocol_install");
    let Ok(_tpl_guard) = tpl_mutex.checked_lock() else {
        return efi::Status::NOT_READY;
    };

    if handle.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let mut interfaces_to_install = Vec::new();
    loop {
        //consume the protocol, break the loop if it is null.
        // SAFETY: Variadic argument list is controlled by the caller and accessed in order.
        let protocol: *mut efi::Guid = unsafe { va_arg!(args) };
        if protocol.is_null() {
            break;
        }
        // SAFETY: Variadic argument list is controlled by the caller and accessed in order.
        let interface: *mut c_void = unsafe { va_arg!(args) };
        // SAFETY: protocol is checked for null above before dereferencing.
        //         The caller-supplied pointer may be unaligned.
        if unsafe { protocol.read_unaligned() } == efi::protocols::device_path::PROTOCOL_GUID && !interface.is_null() {
            // SAFETY: the caller guarantees that the interface is a readable, terminated device path
            // that remains unchanged during this call.
            let device_path = match unsafe { DevicePath::try_from_ptr(interface.cast::<u8>()) } {
                Ok(path) => path,
                Err(error) => {
                    log::error!("Invalid device path interface: {error}");
                    return efi::Status::INVALID_PARAMETER;
                }
            };
            if let Ok((remaining, handle)) =
                core_locate_device_path(efi::protocols::device_path::PROTOCOL_GUID, device_path)
                && PROTOCOL_DB.validate_handle(handle).is_ok()
                && remaining.iter().next().is_some_and(|node| node.header.is_type::<EndEntire>())
            {
                return efi::Status::ALREADY_STARTED;
            }
        }

        interfaces_to_install.push((protocol, interface));
    }

    let mut interfaces_to_uninstall_on_error = Vec::new();
    for (protocol, interface) in interfaces_to_install {
        // SAFETY: `handle` is null checked above. `protocol` is null checked when building
        // interfaces_to_install. `interface` validity is the caller's responsibility per the
        // function level safety contract.
        match unsafe { install_protocol_interface(handle, protocol, efi::NATIVE_INTERFACE, interface) } {
            efi::Status::SUCCESS => interfaces_to_uninstall_on_error.push((protocol, interface)),
            err => {
                //on error, attempt to uninstall all the previously installed interfaces. best-effort, errors are ignored.
                for (protocol, interface) in interfaces_to_uninstall_on_error {
                    // SAFETY: handle is validated for null above.
                    let handle_value = unsafe { handle.read_unaligned() };
                    // SAFETY: `protocol` was null-checked when building interfaces_to_install.
                    // Best-effort rollback; errors are ignored.
                    let _ = unsafe { uninstall_protocol_interface(handle_value, protocol, interface) };
                }
                return err;
            }
        }
    }

    efi::Status::SUCCESS
}

/// Uninstalls multiple protocol interfaces from a handle.
///
///
/// # Safety
///
/// `args` must consist of paired `(*mut efi::Guid, *mut c_void)` entries terminated by a null
/// `*mut efi::Guid` sentinel.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` for protocol removal and rollback installation.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "C" fn uninstall_multiple_protocol_interfaces(handle: efi::Handle, mut args: ...) -> efi::Status {
    if handle.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let mut interfaces_to_uninstall = Vec::new();
    loop {
        // SAFETY: Variadic argument list is controlled by the caller and accessed in order.
        let protocol: *mut efi::Guid = unsafe { va_arg!(args) };
        if protocol.is_null() {
            break;
        }
        // SAFETY: Variadic argument list is controlled by the caller and accessed in order.
        let interface: *mut c_void = unsafe { va_arg!(args) };
        // SAFETY: The caller provides a readable GUID, null-checked above.
        let protocol = unsafe { protocol.read_unaligned() };
        interfaces_to_uninstall.push((protocol, interface));
    }

    // It is possible that the entire set of protocols to uninstall is not valid on the handle, but that earlier in
    // the list we have the last valid protocol on this handle. Uninstalling one by one will remove the last valid
    // protocol and then we will destroy the handle. We would then encounter an invalid protocol (and the handle is
    // destroyed) and per spec need to fail and reinstall all protocols. We can't do that because we destroyed the
    // handle.
    let Ok(_dummy_interface) = DummyInterfaceGuard::new(handle) else {
        return efi::Status::INVALID_PARAMETER;
    };

    let mut interfaces_to_reinstall_on_error = Vec::new();
    for (protocol, interface) in interfaces_to_uninstall {
        if let Ok(()) = core_uninstall_protocol_interface(handle, protocol, interface) {
            interfaces_to_reinstall_on_error.push((protocol, interface));
        } else {
            //on error, attempt to re-install all the previously uninstall interfaces. best-effort, errors are ignored.
            for (protocol, interface) in interfaces_to_reinstall_on_error {
                let _ = core_install_protocol_interface(Some(handle), protocol, interface);
            }

            // The UEFI spec only allows invalid param to be returned.
            return efi::Status::INVALID_PARAMETER;
        }
    }

    efi::Status::SUCCESS
}

/// Returns the protocols installed on a handle.
///
/// # Safety
///
/// `protocol_buffer` must be a valid pointer to receive an allocated array of GUID pointers.
/// `protocol_buffer_count` must be a valid pointer to receive the number of entries. Both are
/// null checked, but validity of the referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn protocols_per_handle(
    handle: efi::Handle,
    protocol_buffer: *mut *mut *mut efi::Guid,
    protocol_buffer_count: *mut usize,
) -> efi::Status {
    if protocol_buffer.is_null() || protocol_buffer_count.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }
    if let Err(err) = PROTOCOL_DB.validate_handle(handle) {
        return err.into();
    }

    let mut protocol_list = match PROTOCOL_DB.get_protocols_on_handle(handle) {
        Ok(list) => list,
        Err(err) => return err.into(),
    };
    protocol_list.shrink_to_fit();

    //ProtocolsPerHandle is given a pointer to receive the allocation of a list of pointers to GUIDs.
    //Don't hand out pointers to our internal memory with the GUIDs - instead, allocate enough space
    //for both the list of pointers and the list of actual GUIDs they point to in the same allocated chunk.
    //When caller frees the list of pointers, the memory containing the GUIDs will also be freed. The UEFI
    //spec is not clear about the lifetime of the GUID pointers in the returned list; this code assumes that
    //callers of this routine treat the lifetime of the GUID pointers as coeval with the list itself.
    let ptr_buffer_size = protocol_list.len() * size_of::<*mut efi::Guid>();
    let guid_buffer_size = protocol_list.len() * size_of::<efi::Guid>();
    //caller is supposed to free the entry buffer using free pool, so we need to allocate it using allocate pool.
    match core_allocate_pool(efi::BOOT_SERVICES_DATA, ptr_buffer_size + guid_buffer_size) {
        Err(err) => err.into(),
        // SAFETY: Caller must ensure that protocol_buffer and protocol_buffer_count are valid pointers. They are null-checked above.
        Ok(allocation) => unsafe {
            protocol_buffer.write_unaligned(allocation.cast::<*mut efi::Guid>());
            protocol_buffer_count.write_unaligned(protocol_list.len());

            let guid_buffer = (allocation as usize + ptr_buffer_size) as *mut efi::Guid;
            let guids = slice::from_raw_parts_mut(guid_buffer, protocol_list.len());
            guids.copy_from_slice(&protocol_list);

            let guid_ptrs: Vec<*mut efi::Guid> = guids.iter_mut().map(core::ptr::from_mut::<efi::Guid>).collect();
            slice::from_raw_parts_mut(protocol_buffer.read_unaligned(), protocol_list.len())
                .copy_from_slice(&guid_ptrs);
            efi::Status::SUCCESS
        },
    }
}

/// Locates handles and allocates a buffer for the results.
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid` when `search_type` is `BY_PROTOCOL`.
/// `search_key` must be a valid registration key when `search_type` is `BY_REGISTER_NOTIFY`.
/// `no_handles` must be a valid pointer to receive the handle count. `buffer` must be a valid
/// pointer to receive the allocated handle array. Both are null checked, but validity of the
/// referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn locate_handle_buffer(
    search_type: efi::LocateSearchType,
    protocol: *mut efi::Guid,
    search_key: *mut c_void,
    no_handles: *mut usize,
    buffer: *mut *mut efi::Handle,
) -> efi::Status {
    if no_handles.is_null() || buffer.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // EDK2 C reference code unconditionally sets no_handles and buffer to default values regardless of success or failure
    // of the function, and some callers expect this behavior (and don't check return status before using no_handles).
    // SAFETY: Caller must ensure that no_handles and buffer are valid pointers. They are null-checked above.
    unsafe {
        no_handles.write_unaligned(0);
        buffer.write_unaligned(core::ptr::null_mut());
    }

    let handles = match search_type {
        efi::ALL_HANDLES => PROTOCOL_DB.locate_handles(None),
        efi::BY_REGISTER_NOTIFY => {
            if search_key.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }
            let allocation = match core_allocate_pool(efi::BOOT_SERVICES_DATA, size_of::<efi::Handle>()) {
                Ok(allocation) => allocation,
                Err(err) => return err.into(),
            };
            let handle = match PROTOCOL_DB.next_handle_for_registration(search_key) {
                Ok(Some(handle)) => handle,
                result => {
                    // SAFETY: We just allocated this and maintain control of it
                    if let Err(err) = unsafe { crate::allocator::core_free_pool(allocation) } {
                        return err.into();
                    }
                    return match result {
                        Err(err) => err.into(),
                        _ => efi::Status::NOT_FOUND,
                    };
                }
            };
            // SAFETY: The allocation holds one handle; caller outputs were null-checked above.
            unsafe {
                allocation.cast::<efi::Handle>().write_unaligned(handle);
                buffer.write_unaligned(allocation.cast());
                no_handles.write_unaligned(1);
            }
            return efi::Status::SUCCESS;
        }
        efi::BY_PROTOCOL => {
            if protocol.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }
            // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
            unsafe { PROTOCOL_DB.locate_handles(Some(protocol.read_unaligned())) }
        }
        _ => return efi::Status::INVALID_PARAMETER,
    };
    let handles = match handles {
        Err(err) => return err.into(),
        Ok(handles) => handles,
    };

    if handles.is_empty() {
        efi::Status::NOT_FOUND
    } else {
        // caller is supposed to free the handle buffer using free pool, so we need to allocate it using allocate pool.
        let buffer_size = handles.len() * size_of::<efi::Handle>();
        match core_allocate_pool(efi::BOOT_SERVICES_DATA, buffer_size) {
            Err(err) => err.into(),
            // SAFETY: Caller must ensure that no_handles and buffer are valid pointers. They are null-checked above.
            Ok(allocation) => unsafe {
                buffer.write_unaligned(allocation.cast::<efi::Handle>());
                no_handles.write_unaligned(handles.len());
                slice::from_raw_parts_mut(buffer.read_unaligned(), handles.len()).copy_from_slice(&handles);
                efi::Status::SUCCESS
            },
        }
    }
}

/// Locates the first protocol instance matching a protocol GUID.
///
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `interface` must be a valid pointer to
/// receive the protocol interface pointer. `registration` must be null or a valid registration key
/// from a prior call to `register_protocol_notify`. All pointers are null checked, but validity
/// of the referenced memory is the caller's responsibility.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn locate_protocol(
    protocol: *mut efi::Guid,
    registration: *mut c_void,
    interface: *mut *mut c_void,
) -> efi::Status {
    if protocol.is_null() || interface.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: The caller provides a writable interface output, null-checked above.
    unsafe { interface.write_unaligned(core::ptr::null_mut()) };

    if registration.is_null() {
        let protocol_guid = {
            // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
            unsafe { protocol.read_unaligned() }
        };
        match PROTOCOL_DB.locate_protocol(protocol_guid) {
            Err(err) => return err.into(),
            // SAFETY: Caller must ensure that interface is a valid pointer. It is checked for null above.
            Ok(i_face) => unsafe { interface.write_unaligned(i_face) },
        }
    } else {
        let handle = match PROTOCOL_DB.next_handle_for_registration(registration) {
            Ok(Some(handle)) => handle,
            Ok(None) => return efi::Status::NOT_FOUND,
            Err(err) => return err.into(),
        };
        let protocol_guid = {
            // SAFETY: Caller must ensure that protocol is a valid pointer. It is checked for null above.
            unsafe { protocol.read_unaligned() }
        };
        let i_face = match PROTOCOL_DB.get_interface_for_handle(handle, protocol_guid) {
            Ok(interface) => interface,
            Err(err) => return err.into(),
        };
        // SAFETY: Caller must ensure that interface is a valid pointer. It is checked for null above.
        unsafe { interface.write_unaligned(i_face) };
    }
    efi::Status::SUCCESS
}

/// Finds the handle supporting `protocol` whose installed device path is the longest prefix of `search_path`.
///
/// The returned remainder borrows from `search_path` and starts immediately after the matching prefix.
///
/// # Errors
///
/// Returns [`EfiError::NotFound`] if no matching handle exists, or an error from protocol discovery.
pub fn core_locate_device_path(
    protocol: efi::Guid,
    search_path: &DevicePath,
) -> Result<(&DevicePath, efi::Handle), EfiError> {
    let device_path_protocol_guid = core::ptr::from_ref(&efi::protocols::device_path::PROTOCOL_GUID).cast_mut();

    let mut best_device: efi::Handle = core::ptr::null_mut();
    let mut best_match: Option<usize> = None;
    let mut best_remaining_path = None;

    let handles = PROTOCOL_DB.locate_handles(Some(protocol))?;
    let search_node_count = search_path.node_count();

    for handle in handles {
        let mut temp_device_path: *mut efi::protocols::device_path::Protocol = core::ptr::null_mut();
        let temp_device_path_ptr: *mut *mut c_void = (&raw mut temp_device_path).cast::<*mut c_void>();
        // SAFETY: `handle` comes from `locate_handles` and is valid. `device_path_protocol_guid`
        // points to a valid static GUID. `temp_device_path_ptr` is derived from a local variable
        // and is valid for writes.
        let status = unsafe { handle_protocol(handle, device_path_protocol_guid, temp_device_path_ptr) };
        if status != efi::Status::SUCCESS {
            continue;
        }

        // `temp_device_path` was written by `handle_protocol` returning SUCCESS; it points to a
        // valid device path protocol installed on `handle` (validity is required at dereference,
        // not for construction).
        let temp_device_path = match NonNull::new(temp_device_path) {
            Some(p) => p,
            None => continue,
        };

        // SAFETY: The device path protocol installed on the handle points to a valid device path.
        let Ok(handle_path) = (unsafe { DevicePath::try_from_ptr(temp_device_path.as_ptr().cast::<u8>()) }) else {
            continue;
        };
        let Some(remaining_path) = search_path.strip_prefix(handle_path) else {
            continue;
        };
        // The nodes of the search path before the remaining path all matched.
        let matching_nodes = search_node_count - remaining_path.node_count();

        if best_match.is_none_or(|best_match| matching_nodes > best_match) {
            best_match = Some(matching_nodes);
            best_device = handle;
            best_remaining_path = Some(remaining_path);
        }
    }

    match best_remaining_path {
        Some(path) => Ok((path, best_device)),
        None => Err(EfiError::NotFound),
    }
}

/// Locates a handle for a device on a device path that supports a specified protocol.
///
/// # Safety
///
/// `protocol` must be a valid pointer to an `efi::Guid`. `device_path` must be a valid pointer to
/// a `*mut Protocol` pointer that references a valid UEFI device path. `device` must be a valid
/// pointer to receive the located handle. All pointers are null checked, but validity of the
/// referenced memory is the caller's responsibility.
unsafe extern "efiapi" fn locate_device_path(
    protocol: *mut efi::Guid,
    device_path: *mut *mut efi::protocols::device_path::Protocol,
    device: *mut efi::Handle,
) -> efi::Status {
    if protocol.is_null() || device_path.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let current_device_path = {
        // SAFETY: device_path is null-checked above.
        unsafe { device_path.read_unaligned() }
    };
    // SAFETY: the caller provides a readable, EndEntire-terminated device path that remains
    // unchanged throughout this call. The constructor rejects null pointers.
    let current_device_path = match unsafe { DevicePath::try_from_ptr(current_device_path.cast::<u8>()) } {
        Ok(path) => path,
        Err(error) => {
            log::error!("Invalid LocateDevicePath input: {error}");
            return efi::Status::INVALID_PARAMETER;
        }
    };

    let protocol_guid = {
        // SAFETY: protocol is null-checked above.
        unsafe { protocol.read_unaligned() }
    };
    let (best_remaining_path, best_device) = match core_locate_device_path(protocol_guid, current_device_path) {
        Err(err) => return err.into(),
        Ok((path, device)) => (path, device),
    };
    if device.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }
    // SAFETY: Caller must ensure that device_path and device are valid pointers. They are null-checked above.
    unsafe {
        device.write_unaligned(best_device);
        device_path.write_unaligned(best_remaining_path.as_bytes().as_ptr().cast_mut().cast());
    }

    efi::Status::SUCCESS
}

#[cfg_attr(coverage, coverage(off))]
pub fn init_protocol_support(st: &mut EfiSystemTable) {
    let mut bs = st.boot_services().get();

    // This bit of trickery is needed because r_efi definition of (Un)InstallMultipleProtocolInterfaces
    // is not variadic, due to rust only supporting variadic for "unsafe extern C" and not "efiapi"
    // until rust 1.91. For our purposes "efiapi" and "extern C" match, so we can get away with a
    // transmute here. Fixing it properly would require an upstream change in r_efi to pick up. There is also a bug in
    // the r_efi definition for uninstall_multiple_protocol_interfaces - per spec, the first argument is a handle, but
    // r_efi has it as *mut handle.
    // SAFETY: Transmute bridges r_efi signature mismatch for variadic interface. ABI matches for efiapi/extern C.
    bs.install_multiple_protocol_interfaces = unsafe {
        let ptr = install_multiple_protocol_interfaces as *const ();
        core::mem::transmute::<*const (), extern "efiapi" fn(*mut *mut c_void, *mut c_void, *mut c_void) -> efi::Status>(
            ptr,
        )
    };
    // SAFETY: Transmute bridges r_efi signature mismatch for variadic interface. ABI matches for efiapi/extern C.
    bs.uninstall_multiple_protocol_interfaces = unsafe {
        let ptr = uninstall_multiple_protocol_interfaces as *const ();
        core::mem::transmute::<*const (), extern "efiapi" fn(*mut c_void, *mut c_void, *mut c_void) -> efi::Status>(ptr)
    };

    bs.install_protocol_interface = install_protocol_interface;
    bs.uninstall_protocol_interface = uninstall_protocol_interface;
    bs.reinstall_protocol_interface = reinstall_protocol_interface;
    bs.register_protocol_notify = register_protocol_notify;
    bs.locate_handle = locate_handle;
    bs.handle_protocol = handle_protocol;
    bs.open_protocol = open_protocol;
    bs.close_protocol = close_protocol;
    bs.open_protocol_information = open_protocol_information;
    bs.protocols_per_handle = protocols_per_handle;
    bs.locate_handle_buffer = locate_handle_buffer;
    bs.locate_protocol = locate_protocol;
    bs.locate_device_path = locate_device_path;

    st.boot_services().set(bs);
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::test_support;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use patina::driver::{
        OPEN_PROTOCOL_BY_CHILD_CONTROLLER, OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
        OPEN_PROTOCOL_EXCLUSIVE, OPEN_PROTOCOL_GET, OPEN_PROTOCOL_TEST,
    };
    use patina::standard::efi::protocols::device_path::Protocol;

    const TEST_GUID: efi::Guid =
        efi::Guid::from_fields(0x6dc9ceae, 0x63c9, 0x4fe7, 0x96, 0xac, &[0x44, 0xed, 0x34, 0x4f, 0x5a, 0xb1]);
    const OTHER_GUID: efi::Guid =
        efi::Guid::from_fields(0x6d1928ce, 0xefde, 0x4600, 0xa3, 0xb7, &[0xf9, 0x2e, 0xa9, 0xc2, 0x7e, 0x2b]);
    const TEST_INTERFACE: usize = 0x1234;

    std::thread_local! {
        static FAIL_NEXT_INSTALL: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    }

    pub(super) struct InstallFailure;

    impl InstallFailure {
        fn arm() -> Self {
            FAIL_NEXT_INSTALL.with(|failure| assert!(!failure.replace(true)));
            Self
        }

        pub(super) fn take() -> bool {
            FAIL_NEXT_INSTALL.with(|failure| failure.replace(false))
        }
    }

    impl Drop for InstallFailure {
        fn drop(&mut self) {
            FAIL_NEXT_INSTALL.with(|failure| failure.set(false));
        }
    }

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_clean_global_lock(|| {
            test_support::init_test_logger();
            f();
        })
        .unwrap();
    }

    fn new_handle(guid: efi::Guid, interface: usize) -> efi::Handle {
        core_install_protocol_interface(None, guid, interface as *mut c_void).unwrap()
    }

    /// Calls the raw `open_protocol` with a non-null protocol and interface out-pointer.
    fn open(
        handle: efi::Handle,
        agent: efi::Handle,
        controller: efi::Handle,
        attributes: u32,
    ) -> (efi::Status, *mut c_void) {
        let mut interface: *mut c_void = core::ptr::dangling_mut();
        let mut protocol = TEST_GUID;
        // SAFETY: `protocol` and `interface` point to active locals.
        let status =
            unsafe { open_protocol(handle, &raw mut protocol, &raw mut interface, agent, controller, attributes) };
        (status, interface)
    }

    fn usage_count(handle: efi::Handle) -> usize {
        PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, TEST_GUID).unwrap().len()
    }

    static STOP_CALLS: AtomicUsize = AtomicUsize::new(0);

    extern "efiapi" fn driver_supported_or_start_unused(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    /// Closes the driver's `BY_DRIVER` open of `TEST_GUID` on the controller.
    extern "efiapi" fn driver_stop_and_close(
        this: *mut efi::protocols::driver_binding::Protocol,
        controller_handle: efi::Handle,
        _number_of_children: usize,
        _child_handle_buffer: *mut efi::Handle,
    ) -> efi::Status {
        STOP_CALLS.fetch_add(1, Ordering::SeqCst);
        // SAFETY: `this` is the leaked binding installed by `new_driver_agent`.
        let agent = unsafe { (*this).driver_binding_handle };
        match core_close_protocol(controller_handle, TEST_GUID, agent, Some(controller_handle)) {
            Ok(()) => efi::Status::SUCCESS,
            Err(err) => err.into(),
        }
    }

    /// Models a marker protocol being uninstalled before closing the driver's `BY_DRIVER` open.
    extern "efiapi" fn driver_stop_and_uninstall_other(
        this: *mut efi::protocols::driver_binding::Protocol,
        controller_handle: efi::Handle,
        number_of_children: usize,
        child_handle_buffer: *mut efi::Handle,
    ) -> efi::Status {
        let mut protocol = OTHER_GUID;
        // SAFETY: The GUID references a local, the marker has a null interface, and
        // the variadic argument list ends with a null GUID.
        let status = unsafe {
            uninstall_multiple_protocol_interfaces(
                controller_handle,
                &raw mut protocol,
                core::ptr::null_mut::<c_void>(),
                core::ptr::null_mut::<efi::Guid>(),
            )
        };
        if status != efi::Status::SUCCESS {
            return status;
        }

        driver_stop_and_close(this, controller_handle, number_of_children, child_handle_buffer)
    }

    /// Reports success without closing the driver's `BY_DRIVER` open.
    extern "efiapi" fn driver_stop_without_close(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _number_of_children: usize,
        _child_handle_buffer: *mut efi::Handle,
    ) -> efi::Status {
        STOP_CALLS.fetch_add(1, Ordering::SeqCst);
        efi::Status::SUCCESS
    }

    /// Returns a new agent handle with a Driver Binding Protocol that uses `stop`.
    fn new_driver_agent(
        stop: extern "efiapi" fn(
            *mut efi::protocols::driver_binding::Protocol,
            efi::Handle,
            usize,
            *mut efi::Handle,
        ) -> efi::Status,
    ) -> efi::Handle {
        let agent = new_handle(OTHER_GUID, 0x30);
        let binding = Box::leak(Box::new(efi::protocols::driver_binding::Protocol {
            version: 10,
            supported: driver_supported_or_start_unused,
            start: driver_supported_or_start_unused,
            stop,
            driver_binding_handle: agent,
            image_handle: agent,
        }));
        core_install_protocol_interface(
            Some(agent),
            efi::protocols::driver_binding::PROTOCOL_GUID,
            core::ptr::from_mut(binding).cast(),
        )
        .unwrap();
        agent
    }

    static NOTIFY_ORDER: std::sync::Mutex<Vec<efi::Tpl>> = std::sync::Mutex::new(Vec::new());

    extern "efiapi" fn record_notify_tpl(_event: efi::Event, context: *mut c_void) {
        NOTIFY_ORDER.lock().unwrap().push(context as efi::Tpl);
    }

    #[test]
    fn test_install_dispatches_protocol_notifies_in_tpl_order_not_registration_order() {
        with_locked_state(|| {
            crate::events::restore_tpl(efi::TPL_APPLICATION);
            NOTIFY_ORDER.lock().unwrap().clear();

            // Register the TPL_CALLBACK notify first and the TPL_NOTIFY notify later.
            // The TPL_NOTIFY callback must still run first.
            let mut events = Vec::new();
            for tpl in [efi::TPL_CALLBACK, efi::TPL_NOTIFY] {
                let event = EVENT_DB
                    .create_event(efi::EVT_NOTIFY_SIGNAL, tpl, Some(record_notify_tpl), Some(tpl as *mut c_void), None)
                    .unwrap();
                PROTOCOL_DB.register_protocol_notify(TEST_GUID, event).unwrap();
                events.push(event);
            }

            new_handle(TEST_GUID, TEST_INTERFACE);

            assert_eq!(*NOTIFY_ORDER.lock().unwrap(), vec![efi::TPL_NOTIFY, efi::TPL_CALLBACK]);

            PROTOCOL_DB.unregister_protocol_notify_events(events.clone()).unwrap();
            for event in events {
                EVENT_DB.close_event(event).unwrap();
            }
        });
    }

    #[test]
    fn test_install_removes_closed_notifications_and_preserves_live_notifications() {
        with_locked_state(|| {
            crate::events::restore_tpl(efi::TPL_APPLICATION);
            NOTIFY_ORDER.lock().unwrap().clear();
            let closed_event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let live_event = EVENT_DB
                .create_event(
                    efi::EVT_NOTIFY_SIGNAL,
                    efi::TPL_CALLBACK,
                    Some(record_notify_tpl),
                    Some(efi::TPL_CALLBACK as *mut c_void),
                    None,
                )
                .unwrap();
            let closed_registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, closed_event).unwrap();
            let live_registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, live_event).unwrap();
            EVENT_DB.close_event(closed_event).unwrap();

            let first = new_handle(TEST_GUID, TEST_INTERFACE);

            assert_eq!(PROTOCOL_DB.next_handle_for_registration(closed_registration), Ok(None));
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(live_registration), Ok(Some(first)));
            assert_eq!(*NOTIFY_ORDER.lock().unwrap(), vec![efi::TPL_CALLBACK]);

            let second = new_handle(TEST_GUID, TEST_INTERFACE);

            assert_eq!(PROTOCOL_DB.next_handle_for_registration(closed_registration), Ok(None));
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(live_registration), Ok(Some(second)));
            assert_eq!(*NOTIFY_ORDER.lock().unwrap(), vec![efi::TPL_CALLBACK, efi::TPL_CALLBACK]);
            PROTOCOL_DB.unregister_protocol_notify_events(vec![live_event]).unwrap();
            EVENT_DB.close_event(live_event).unwrap();
        });
    }

    #[test]
    fn test_protocol_information_rejects_invalid_outputs_and_handles() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x30);
            let stale_controller = new_handle(OTHER_GUID, 0x40);
            core_uninstall_protocol_interface(stale_controller, OTHER_GUID, 0x40 as *mut c_void).unwrap();
            assert_eq!(PROTOCOL_DB.validate_handle(stale_controller), Err(EfiError::InvalidParameter));
            let mut protocol = TEST_GUID;
            let mut entries = core::ptr::null_mut();
            let mut count = 42;
            let mut guids = core::ptr::null_mut();
            // SAFETY: Non-null pointers reference active locals; null pointers and invalid
            // handles are rejected without dereferencing them.
            unsafe {
                assert_eq!(
                    open_protocol_information(handle, core::ptr::null_mut(), &raw mut entries, &raw mut count),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    open_protocol_information(handle, &raw mut protocol, core::ptr::null_mut(), &raw mut count),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    open_protocol_information(handle, &raw mut protocol, &raw mut entries, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    open_protocol_information(
                        core::ptr::null_mut(),
                        &raw mut protocol,
                        &raw mut entries,
                        &raw mut count
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    protocols_per_handle(handle, core::ptr::null_mut(), &raw mut count),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    protocols_per_handle(handle, &raw mut guids, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    protocols_per_handle(core::ptr::null_mut(), &raw mut guids, &raw mut count),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    close_protocol(handle, core::ptr::null_mut(), agent, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    close_protocol(handle, &raw mut protocol, core::ptr::null_mut(), core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    close_protocol(handle, &raw mut protocol, agent, stale_controller),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(count, 42);
                assert!(entries.is_null());
                assert!(guids.is_null());
            }
        });
    }

    #[test]
    fn test_protocol_registration_locates_existing_and_future_interfaces_once() {
        with_locked_state(|| {
            let first = new_handle(TEST_GUID, TEST_INTERFACE);
            let event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let mut protocol = TEST_GUID;
            let mut registration = core::ptr::null_mut();
            let mut interface = core::ptr::null_mut();
            // SAFETY: Non-null pointers reference active locals; null inputs are rejected.
            unsafe {
                assert_eq!(
                    register_protocol_notify(core::ptr::null_mut(), event, &raw mut registration),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    register_protocol_notify(&raw mut protocol, event, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    register_protocol_notify(&raw mut protocol, core::ptr::null_mut(), &raw mut registration),
                    efi::Status::INVALID_PARAMETER
                );
                assert!(registration.is_null());
                assert_eq!(
                    register_protocol_notify(&raw mut protocol, event, &raw mut registration),
                    efi::Status::SUCCESS
                );
                assert!(!registration.is_null());
                assert_eq!(locate_protocol(&raw mut protocol, registration, &raw mut interface), efi::Status::SUCCESS);
                assert_eq!(interface as usize, TEST_INTERFACE);
                assert_eq!(
                    locate_protocol(&raw mut protocol, registration, &raw mut interface),
                    efi::Status::NOT_FOUND
                );
                assert!(interface.is_null());
                let second = new_handle(TEST_GUID, 0x5678);
                assert_ne!(first, second);
                assert_eq!(locate_protocol(&raw mut protocol, registration, &raw mut interface), efi::Status::SUCCESS);
                assert_eq!(interface as usize, 0x5678);
                assert_eq!(
                    locate_protocol(&raw mut protocol, registration, &raw mut interface),
                    efi::Status::NOT_FOUND
                );
                assert!(interface.is_null());
                assert_eq!(
                    locate_protocol(&raw mut protocol, core::ptr::null_mut(), &raw mut interface),
                    efi::Status::SUCCESS
                );
                assert!([TEST_INTERFACE, 0x5678].contains(&(interface as usize)));
                assert_eq!(
                    locate_protocol(core::ptr::null_mut(), registration, &raw mut interface),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_protocol(&raw mut protocol, registration, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                protocol = OTHER_GUID;
                assert_eq!(
                    locate_protocol(&raw mut protocol, core::ptr::null_mut(), &raw mut interface),
                    efi::Status::NOT_FOUND
                );
                assert!(interface.is_null());
            }
            PROTOCOL_DB.unregister_protocol_notify_events(vec![event]).unwrap();
            EVENT_DB.close_event(event).unwrap();
        });
    }

    #[test]
    fn test_locate_handle_failed_queries_preserve_pending_notification() {
        with_locked_state(|| {
            let expected = new_handle(TEST_GUID, TEST_INTERFACE);
            let event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, event).unwrap();
            let mut size = 0;
            let mut handle = core::ptr::null_mut();
            // SAFETY: Non-null outputs reference locals. Null outputs are rejected before use.
            unsafe {
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        core::ptr::null_mut(),
                        &raw mut handle
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        core::ptr::null_mut()
                    ),
                    efi::Status::BUFFER_TOO_SMALL
                );
                assert_eq!(size, size_of::<efi::Handle>());
                assert!(handle.is_null());
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        core::ptr::null_mut()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        &raw mut handle
                    ),
                    efi::Status::SUCCESS
                );
                assert_eq!(handle, expected);
                size = 0;
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        core::ptr::null_mut()
                    ),
                    efi::Status::NOT_FOUND
                );
                assert_eq!(size, 0);
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        &raw mut handle
                    ),
                    efi::Status::NOT_FOUND
                );
            }
            PROTOCOL_DB.unregister_protocol_notify_events(vec![event]).unwrap();
            EVENT_DB.close_event(event).unwrap();
        });
    }

    #[test]
    fn test_locate_handle_empty_registration_returns_not_found_before_buffer_errors() {
        with_locked_state(|| {
            let event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, event).unwrap();
            for input_size in [0, size_of::<efi::Handle>() - 1, size_of::<efi::Handle>()] {
                let mut size = input_size;
                // SAFETY: The size references a local; no handle is pending, so the null buffer is not used.
                let status = unsafe {
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        core::ptr::null_mut(),
                    )
                };
                assert_eq!(status, efi::Status::NOT_FOUND);
                assert_eq!(size, input_size);
            }
            PROTOCOL_DB.unregister_protocol_notify_events(vec![event]).unwrap();
            EVENT_DB.close_event(event).unwrap();
        });
    }

    #[test]
    fn test_locate_handle_sizes_filters_and_consumes_notifications() {
        with_locked_state(|| {
            let first = new_handle(TEST_GUID, TEST_INTERFACE);
            let second = new_handle(TEST_GUID, 0x5678);
            let unrelated = new_handle(OTHER_GUID, 0x30);
            let mut protocol = TEST_GUID;
            let mut size = 0;
            let mut handles = [core::ptr::null_mut(); 3];
            // SAFETY: The handle array has room for every installed handle, size references
            // a local, and null inputs are rejected before use.
            unsafe {
                assert_eq!(
                    locate_handle(
                        efi::BY_PROTOCOL,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        &raw mut size,
                        handles.as_mut_ptr()
                    ),
                    efi::Status::BUFFER_TOO_SMALL
                );
                assert_eq!(size, 2 * size_of::<efi::Handle>());
                assert_eq!(handles, [core::ptr::null_mut(); 3]);
                assert_eq!(
                    locate_handle(
                        efi::BY_PROTOCOL,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        &raw mut size,
                        handles.as_mut_ptr()
                    ),
                    efi::Status::SUCCESS
                );
                assert!(handles[..2].contains(&first));
                assert!(handles[..2].contains(&second));
                assert!(!handles[..2].contains(&unrelated));
                size = size_of_val(&handles);
                assert_eq!(
                    locate_handle(
                        efi::ALL_HANDLES,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        &raw mut size,
                        handles.as_mut_ptr()
                    ),
                    efi::Status::SUCCESS
                );
                assert!(handles.contains(&unrelated));
                assert_eq!(size, size_of_val(&handles));
                assert_eq!(
                    locate_handle(
                        efi::ALL_HANDLES,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        handles.as_mut_ptr()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_handle(
                        efi::ALL_HANDLES,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        &raw mut size,
                        core::ptr::null_mut()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                for search in [efi::BY_PROTOCOL, efi::BY_REGISTER_NOTIFY, u32::MAX] {
                    assert_eq!(
                        locate_handle(
                            search,
                            core::ptr::null_mut(),
                            core::ptr::null_mut(),
                            &raw mut size,
                            handles.as_mut_ptr()
                        ),
                        efi::Status::INVALID_PARAMETER
                    );
                }
                let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, core::ptr::null_mut()).unwrap();
                let mut notified_handles = Vec::new();
                for _ in 0..2 {
                    assert_eq!(
                        locate_handle(
                            efi::BY_REGISTER_NOTIFY,
                            core::ptr::null_mut(),
                            registration,
                            &raw mut size,
                            handles.as_mut_ptr()
                        ),
                        efi::Status::SUCCESS
                    );
                    notified_handles.push(handles[0]);
                    assert_eq!(size, size_of::<efi::Handle>());
                }
                assert!(notified_handles.contains(&first));
                assert!(notified_handles.contains(&second));
                assert_eq!(
                    locate_handle(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut size,
                        handles.as_mut_ptr()
                    ),
                    efi::Status::NOT_FOUND
                );
                PROTOCOL_DB.unregister_protocol_notify_events(vec![core::ptr::null_mut()]).unwrap();
                core_uninstall_protocol_interface(unrelated, OTHER_GUID, 0x30 as *mut c_void).unwrap();
                protocol = OTHER_GUID;
                assert_eq!(
                    locate_handle(
                        efi::BY_PROTOCOL,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        &raw mut size,
                        handles.as_mut_ptr()
                    ),
                    efi::Status::NOT_FOUND
                );
            }
        });
    }

    #[test]
    fn test_multiple_protocol_install_rolls_back_only_new_interfaces() {
        with_locked_state(|| {
            let mut handle = new_handle(OTHER_GUID, 0x30);
            let mut protocol = TEST_GUID;
            let mut existing = OTHER_GUID;
            // SAFETY: GUIDs and handle reference locals; opaque interfaces are never
            // dereferenced. The variadic list contains pairs followed by a null GUID.
            unsafe {
                assert_eq!(
                    install_multiple_protocol_interfaces(
                        &raw mut handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut existing,
                        0x40 as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
            }
            assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![OTHER_GUID]));
            assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, OTHER_GUID), Ok(0x30 as *mut c_void));
        });
    }

    #[test]
    fn test_multiple_protocol_install_rejects_malformed_device_path() {
        with_locked_state(|| {
            let mut handle = core::ptr::null_mut();
            let mut protocol = efi::protocols::device_path::PROTOCOL_GUID;
            let mut path = [efi::protocols::device_path::TYPE_END, 0xff, 3, 0];
            // SAFETY: all pointers reference live locals. The malformed EndEntire length is
            // rejected after reading its header, without advancing past the buffer.
            let status = unsafe {
                install_multiple_protocol_interfaces(
                    &raw mut handle,
                    &raw mut protocol,
                    path.as_mut_ptr().cast::<c_void>(),
                    core::ptr::null_mut::<efi::Guid>(),
                )
            };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
            assert!(handle.is_null());
        });
    }

    #[test]
    fn test_multiple_protocol_uninstall_rejects_stale_handle() {
        with_locked_state(|| {
            let stale = new_handle(TEST_GUID, TEST_INTERFACE);
            let live = new_handle(OTHER_GUID, 0x30);
            core_uninstall_protocol_interface(stale, TEST_GUID, TEST_INTERFACE as *mut c_void).unwrap();
            let mut protocol = TEST_GUID;
            // SAFETY: The GUID references a local; the stale handle is rejected before use.
            let status = unsafe {
                uninstall_multiple_protocol_interfaces(
                    stale,
                    &raw mut protocol,
                    TEST_INTERFACE as *mut c_void,
                    core::ptr::null_mut::<efi::Guid>(),
                )
            };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
            assert_eq!(PROTOCOL_DB.validate_handle(stale), Err(EfiError::InvalidParameter));
            assert_eq!(PROTOCOL_DB.get_protocols_on_handle(live), Ok(vec![OTHER_GUID]));
        });
    }

    #[test]
    fn test_multiple_protocol_uninstall_preserves_last_interface_on_invalid_request() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let mut protocol = TEST_GUID;
            for mut invalid_protocol in [OTHER_GUID, TEST_GUID] {
                // SAFETY: GUID pointers reference locals and the paired arguments end with a null GUID.
                let status = unsafe {
                    uninstall_multiple_protocol_interfaces(
                        handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut invalid_protocol,
                        TEST_INTERFACE as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>(),
                    )
                };
                assert_eq!(status, efi::Status::INVALID_PARAMETER);
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(TEST_INTERFACE as *mut c_void));
                assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![TEST_GUID]));
            }
        });
    }

    #[test]
    fn test_multiple_protocol_uninstall_removes_dummy_after_partial_success() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            core_install_protocol_interface(Some(handle), OTHER_GUID, core::ptr::null_mut()).unwrap();
            let mut protocol = TEST_GUID;
            // SAFETY: The GUID references a local and the paired arguments end with a null GUID.
            let status = unsafe {
                uninstall_multiple_protocol_interfaces(
                    handle,
                    &raw mut protocol,
                    TEST_INTERFACE as *mut c_void,
                    core::ptr::null_mut::<efi::Guid>(),
                )
            };
            assert_eq!(status, efi::Status::SUCCESS);
            assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![OTHER_GUID]));
        });
    }

    #[test]
    fn test_nested_protocol_uninstall_preserves_outer_protection_through_rollback() {
        for rollback in [false, true] {
            with_locked_state(|| {
                STOP_CALLS.store(0, Ordering::SeqCst);
                let handle = new_handle(TEST_GUID, TEST_INTERFACE);
                core_install_protocol_interface(Some(handle), OTHER_GUID, core::ptr::null_mut()).unwrap();
                let agent = new_driver_agent(driver_stop_and_uninstall_other);
                assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
                let mut protocol = TEST_GUID;
                let mut other = OTHER_GUID;

                // SAFETY: GUID pointers reference locals, interfaces are opaque, and
                // each variadic argument list ends with a null GUID.
                let status = unsafe {
                    if rollback {
                        // The Stop callback removes OTHER_GUID, so the second removal fails
                        // after TEST_GUID has been removed and needs to be restored.
                        uninstall_multiple_protocol_interfaces(
                            handle,
                            &raw mut protocol,
                            TEST_INTERFACE as *mut c_void,
                            &raw mut other,
                            core::ptr::null_mut::<c_void>(),
                            core::ptr::null_mut::<efi::Guid>(),
                        )
                    } else {
                        uninstall_multiple_protocol_interfaces(
                            handle,
                            &raw mut protocol,
                            TEST_INTERFACE as *mut c_void,
                            core::ptr::null_mut::<efi::Guid>(),
                        )
                    }
                };

                assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1);
                if rollback {
                    assert_eq!(status, efi::Status::INVALID_PARAMETER);
                    assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![TEST_GUID]));
                    assert_eq!(
                        PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID),
                        Ok(TEST_INTERFACE as *mut c_void)
                    );
                } else {
                    assert_eq!(status, efi::Status::SUCCESS);
                    assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
                }
            });
        }
    }

    #[test]
    fn test_nested_protocol_uninstall_during_reinstall_releases_outer_protection() {
        for fail_install in [false, true] {
            with_locked_state(|| {
                STOP_CALLS.store(0, Ordering::SeqCst);
                let handle = new_handle(TEST_GUID, TEST_INTERFACE);
                core_install_protocol_interface(Some(handle), OTHER_GUID, core::ptr::null_mut()).unwrap();
                let agent = new_driver_agent(driver_stop_and_uninstall_other);
                assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
                let mut protocol = TEST_GUID;
                let replacement = 0x5678 as *mut c_void;
                let _failure = fail_install.then(InstallFailure::arm);

                // SAFETY: The GUID references a local and the interfaces are opaque.
                let status = unsafe {
                    reinstall_protocol_interface(handle, &raw mut protocol, TEST_INTERFACE as *mut c_void, replacement)
                };

                assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1);
                if fail_install {
                    assert_eq!(status, efi::Status::OUT_OF_RESOURCES);
                    assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
                } else {
                    assert_eq!(status, efi::Status::SUCCESS);
                    assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![TEST_GUID]));
                    assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(replacement));
                }
            });
        }
    }

    #[test]
    fn test_multiple_protocol_uninstall_rolls_back_and_preserves_handle() {
        with_locked_state(|| {
            let mut handle = core::ptr::null_mut();
            let mut protocol = TEST_GUID;
            let mut other = OTHER_GUID;
            // SAFETY: GUIDs and handle reference locals; each variadic list contains pairs
            // followed by a null GUID. Null handles are rejected before reading arguments.
            unsafe {
                assert_eq!(
                    install_multiple_protocol_interfaces(
                        &raw mut handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut other,
                        0x30 as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>()
                    ),
                    efi::Status::SUCCESS
                );
                PROTOCOL_DB.set_protocol_non_removable(handle, OTHER_GUID, true).unwrap();
                assert_eq!(
                    uninstall_multiple_protocol_interfaces(
                        handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut other,
                        0x30 as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(TEST_INTERFACE as *mut c_void));
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, OTHER_GUID), Ok(0x30 as *mut c_void));
                PROTOCOL_DB.set_protocol_non_removable(handle, OTHER_GUID, false).unwrap();
                assert_eq!(
                    uninstall_multiple_protocol_interfaces(
                        handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut other,
                        0x99 as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(TEST_INTERFACE as *mut c_void));
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, OTHER_GUID), Ok(0x30 as *mut c_void));
                assert_eq!(
                    uninstall_multiple_protocol_interfaces(
                        handle,
                        &raw mut protocol,
                        TEST_INTERFACE as *mut c_void,
                        &raw mut other,
                        0x30 as *mut c_void,
                        core::ptr::null_mut::<efi::Guid>()
                    ),
                    efi::Status::SUCCESS
                );
                assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
                assert_eq!(install_multiple_protocol_interfaces(core::ptr::null_mut()), efi::Status::INVALID_PARAMETER);
                assert_eq!(
                    uninstall_multiple_protocol_interfaces(core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
            }
        });
    }

    #[test]
    fn test_protocol_buffers_return_owned_snapshots_and_usage_counts() {
        with_locked_state(|| {
            // SAFETY: The global test lock provides exclusive access to GCD initialization.
            unsafe { test_support::init_test_gcd(None) };
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            core_install_protocol_interface(Some(handle), OTHER_GUID, core::ptr::null_mut()).unwrap();
            let agent = new_handle(OTHER_GUID, 0x30);
            for _ in 0..2 {
                assert_eq!(open(handle, agent, core::ptr::null_mut(), OPEN_PROTOCOL_GET).0, efi::Status::SUCCESS);
            }
            let mut protocol = TEST_GUID;
            let mut entries = core::ptr::null_mut();
            let mut count = 0;
            let mut guids = core::ptr::null_mut();
            // SAFETY: Output pointers reference locals. Successful calls return initialized pool
            // allocations of the reported length, freed once after inspection.
            unsafe {
                assert_eq!(
                    open_protocol_information(handle, &raw mut protocol, &raw mut entries, &raw mut count),
                    efi::Status::SUCCESS
                );
                assert_eq!(count, 1);
                let info = &*entries;
                assert_eq!(info.agent_handle, agent);
                assert!(info.controller_handle.is_null());
                assert_eq!(info.attributes, OPEN_PROTOCOL_GET);
                assert_eq!(info.open_count, 2);
                crate::allocator::core_free_pool(entries.cast()).unwrap();
                assert_eq!(protocols_per_handle(handle, &raw mut guids, &raw mut count), efi::Status::SUCCESS);
                assert_eq!(count, 2);
                let snapshot: Vec<_> = slice::from_raw_parts(guids, count).iter().map(|guid| **guid).collect();
                assert!(snapshot.contains(&TEST_GUID));
                assert!(snapshot.contains(&OTHER_GUID));
                core_uninstall_protocol_interface(handle, OTHER_GUID, core::ptr::null_mut()).unwrap();
                assert!(slice::from_raw_parts(guids, count).iter().any(|guid| **guid == OTHER_GUID));
                crate::allocator::core_free_pool(guids.cast()).unwrap();
                assert_eq!(
                    close_protocol(handle, &raw mut protocol, agent, core::ptr::null_mut()),
                    efi::Status::SUCCESS
                );
                assert_eq!(usage_count(handle), 0);
                assert_eq!(
                    close_protocol(handle, &raw mut protocol, agent, core::ptr::null_mut()),
                    efi::Status::NOT_FOUND
                );
            }
        });
    }

    #[test]
    fn test_locate_handle_buffer_allocation_failure_preserves_pending_notification() {
        with_locked_state(|| {
            crate::GCD.init(48, 16);
            let expected = new_handle(TEST_GUID, TEST_INTERFACE);
            let event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, event).unwrap();
            let mut count = 42;
            let mut buffer = core::ptr::dangling_mut();
            // SAFETY: Outputs reference locals and the registration was created above.
            let status = unsafe {
                locate_handle_buffer(
                    efi::BY_REGISTER_NOTIFY,
                    core::ptr::null_mut(),
                    registration,
                    &raw mut count,
                    &raw mut buffer,
                )
            };
            assert_eq!(status, efi::Status::OUT_OF_RESOURCES);
            assert_eq!(count, 0);
            assert!(buffer.is_null());

            // SAFETY: The global test lock protects GCD initialization; no pool allocation succeeded.
            unsafe { test_support::init_test_gcd(None) };
            // SAFETY: Outputs reference locals; a successful result owns one initialized handle allocation.
            unsafe {
                assert_eq!(
                    locate_handle_buffer(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut count,
                        &raw mut buffer,
                    ),
                    efi::Status::SUCCESS
                );
                assert_eq!(count, 1);
                assert_eq!(*buffer, expected);
                crate::allocator::core_free_pool(buffer.cast()).unwrap();
                assert_eq!(
                    locate_handle_buffer(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut count,
                        &raw mut buffer,
                    ),
                    efi::Status::NOT_FOUND
                );
            }
            assert_eq!(count, 0);
            assert!(buffer.is_null());
            PROTOCOL_DB.unregister_protocol_notify_events(vec![event]).unwrap();
            EVENT_DB.close_event(event).unwrap();
        });
    }

    #[test]
    fn test_locate_handle_buffer_filters_handles_and_resets_failed_outputs() {
        with_locked_state(|| {
            // SAFETY: GCD initialization is protected by the global test lock.
            unsafe { test_support::init_test_gcd(None) };
            let expected = new_handle(TEST_GUID, TEST_INTERFACE);
            let unrelated = new_handle(OTHER_GUID, 0x30);
            let mut protocol = TEST_GUID;
            let mut count = 42;
            let mut buffer = core::ptr::dangling_mut();
            // SAFETY: Outputs reference locals; successful allocations are inspected within
            // their reported bounds and freed once. Invalid inputs are rejected before use.
            unsafe {
                for search in [efi::BY_PROTOCOL, efi::ALL_HANDLES] {
                    assert_eq!(
                        locate_handle_buffer(
                            search,
                            &raw mut protocol,
                            core::ptr::null_mut(),
                            &raw mut count,
                            &raw mut buffer
                        ),
                        efi::Status::SUCCESS
                    );
                    let handles = slice::from_raw_parts(buffer, count);
                    assert!(handles.contains(&expected));
                    assert_eq!(handles.contains(&unrelated), search == efi::ALL_HANDLES);
                    assert_eq!(count, if search == efi::ALL_HANDLES { 2 } else { 1 });
                    crate::allocator::core_free_pool(buffer.cast()).unwrap();
                }
                let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, core::ptr::null_mut()).unwrap();
                assert_eq!(
                    locate_handle_buffer(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut count,
                        &raw mut buffer
                    ),
                    efi::Status::SUCCESS
                );
                assert_eq!(count, 1);
                assert_eq!(*buffer, expected);
                crate::allocator::core_free_pool(buffer.cast()).unwrap();
                assert_eq!(
                    locate_handle_buffer(
                        efi::BY_REGISTER_NOTIFY,
                        core::ptr::null_mut(),
                        registration,
                        &raw mut count,
                        &raw mut buffer
                    ),
                    efi::Status::NOT_FOUND
                );
                assert_eq!(count, 0);
                assert!(buffer.is_null());
                PROTOCOL_DB.unregister_protocol_notify_events(vec![core::ptr::null_mut()]).unwrap();
                for search in [efi::BY_PROTOCOL, efi::BY_REGISTER_NOTIFY, u32::MAX] {
                    count = 42;
                    buffer = core::ptr::dangling_mut();
                    assert_eq!(
                        locate_handle_buffer(
                            search,
                            core::ptr::null_mut(),
                            core::ptr::null_mut(),
                            &raw mut count,
                            &raw mut buffer
                        ),
                        efi::Status::INVALID_PARAMETER
                    );
                    assert_eq!(count, 0);
                    assert!(buffer.is_null());
                }
                assert_eq!(
                    locate_handle_buffer(
                        efi::ALL_HANDLES,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        &raw mut buffer
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_handle_buffer(
                        efi::ALL_HANDLES,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        &raw mut count,
                        core::ptr::null_mut()
                    ),
                    efi::Status::INVALID_PARAMETER
                );
                core_uninstall_protocol_interface(expected, TEST_GUID, TEST_INTERFACE as *mut c_void).unwrap();
                assert_eq!(
                    locate_handle_buffer(
                        efi::BY_PROTOCOL,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        &raw mut count,
                        &raw mut buffer
                    ),
                    efi::Status::NOT_FOUND
                );
                assert_eq!(count, 0);
                assert!(buffer.is_null());
            }
        });
    }

    #[test]
    fn test_locate_device_path_selects_longest_prefix_and_advances_input() {
        with_locked_state(|| {
            use efi::protocols::device_path::{End, Hardware, TYPE_END, TYPE_HARDWARE};

            let first_node = [TYPE_HARDWARE, Hardware::SUBTYPE_PCI, 6, 0, 0, 1];
            let second_node = [TYPE_HARDWARE, Hardware::SUBTYPE_PCI, 6, 0, 0, 2];
            let third_node = [TYPE_HARDWARE, Hardware::SUBTYPE_PCI, 6, 0, 0, 3];
            let end = [TYPE_END, End::SUBTYPE_ENTIRE, 4, 0];
            let mut short_path = [first_node.as_slice(), end.as_slice()].concat();
            let mut long_path = [first_node.as_slice(), second_node.as_slice(), end.as_slice()].concat();
            let mut mismatched_path = [third_node.as_slice(), end.as_slice()].concat();
            let mut input =
                [first_node.as_slice(), second_node.as_slice(), third_node.as_slice(), end.as_slice()].concat();
            let path_guid = efi::protocols::device_path::PROTOCOL_GUID;
            let short = new_handle(TEST_GUID, TEST_INTERFACE);
            let longest = new_handle(TEST_GUID, TEST_INTERFACE);
            let mismatched = new_handle(TEST_GUID, TEST_INTERFACE);
            let missing = new_handle(TEST_GUID, TEST_INTERFACE);
            let null_path = new_handle(TEST_GUID, TEST_INTERFACE);
            for (handle, path) in [
                (short, short_path.as_mut_ptr().cast()),
                (longest, long_path.as_mut_ptr().cast()),
                (mismatched, mismatched_path.as_mut_ptr().cast()),
                (null_path, core::ptr::null_mut()),
            ] {
                core_install_protocol_interface(Some(handle), path_guid, path).unwrap();
            }
            let search_path = DevicePath::try_from_bytes(&input).unwrap();
            let (remaining, device) = core_locate_device_path(TEST_GUID, search_path).unwrap();
            assert_eq!(device, longest);
            assert_eq!(
                remaining.as_bytes().as_ptr(),
                input.as_ptr().wrapping_add(first_node.len() + second_node.len())
            );
            assert_eq!(remaining.as_bytes(), [third_node.as_slice(), end.as_slice()].concat());

            let original = input.as_mut_ptr().cast::<Protocol>();
            let expected_remaining =
                input.as_mut_ptr().wrapping_add(first_node.len() + second_node.len()).cast::<Protocol>();
            let mut remaining = original;
            let mut device = core::ptr::null_mut();
            let mut protocol = TEST_GUID;
            // SAFETY: Every installed non-null path and the input are well-formed,
            // end-terminated byte buffers that remain alive throughout these calls.
            // Output pointers reference locals; null inputs are rejected before use.
            unsafe {
                assert_eq!(
                    locate_device_path(&raw mut protocol, &raw mut remaining, &raw mut device),
                    efi::Status::SUCCESS
                );
                assert_eq!(device, longest);
                assert_eq!(remaining, expected_remaining);
                assert_ne!(device, missing);
                remaining = original;
                assert_eq!(
                    locate_device_path(&raw mut protocol, &raw mut remaining, core::ptr::null_mut()),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(remaining, original);
                assert_eq!(
                    locate_device_path(core::ptr::null_mut(), &raw mut remaining, &raw mut device),
                    efi::Status::INVALID_PARAMETER
                );
                assert_eq!(
                    locate_device_path(&raw mut protocol, core::ptr::null_mut(), &raw mut device),
                    efi::Status::INVALID_PARAMETER
                );
                remaining = core::ptr::null_mut();
                assert_eq!(
                    locate_device_path(&raw mut protocol, &raw mut remaining, &raw mut device),
                    efi::Status::INVALID_PARAMETER
                );
                remaining = original;
                protocol = OTHER_GUID;
                device = core::ptr::null_mut();
                assert_eq!(
                    locate_device_path(&raw mut protocol, &raw mut remaining, &raw mut device),
                    efi::Status::NOT_FOUND
                );
                assert_eq!(remaining, original);
                assert!(device.is_null());
            }
            for handle in [short, longest, mismatched, null_path] {
                let path = PROTOCOL_DB.get_interface_for_handle(handle, path_guid).unwrap();
                core_uninstall_protocol_interface(handle, path_guid, path).unwrap();
            }
        });
    }

    #[test]
    fn test_locate_device_path_rejects_malformed_device_path() {
        with_locked_state(|| {
            let mut protocol = TEST_GUID;
            let mut path = [efi::protocols::device_path::TYPE_END, 0xff, 3, 0];
            let original = path.as_mut_ptr().cast::<Protocol>();
            let mut remaining = original;
            let mut device = core::ptr::null_mut();
            // SAFETY: all pointers reference live locals. The malformed EndEntire length is
            // rejected after reading its header, without advancing past the buffer.
            let status = unsafe { locate_device_path(&raw mut protocol, &raw mut remaining, &raw mut device) };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
            assert_eq!(remaining, original);
            assert!(device.is_null());
        });
    }

    #[test]
    fn test_open_protocol_null_protocol_is_invalid_parameter() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let mut interface: *mut c_void = core::ptr::null_mut();
            // SAFETY: `interface` points to an active local. The null protocol is rejected before use.
            let status = unsafe {
                open_protocol(
                    handle,
                    core::ptr::null_mut(),
                    &raw mut interface,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    OPEN_PROTOCOL_GET,
                )
            };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        });
    }

    #[test]
    fn test_open_protocol_null_interface_requires_test_protocol() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let mut protocol = TEST_GUID;
            // SAFETY: `protocol` points to an active local. A null interface is allowed for TEST_PROTOCOL only.
            let (get_status, test_status) = unsafe {
                (
                    open_protocol(
                        handle,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        OPEN_PROTOCOL_GET,
                    ),
                    open_protocol(
                        handle,
                        &raw mut protocol,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                        OPEN_PROTOCOL_TEST,
                    ),
                )
            };
            assert_eq!(get_status, efi::Status::INVALID_PARAMETER);
            assert_eq!(test_status, efi::Status::SUCCESS);
        });
    }

    #[test]
    fn test_open_protocol_null_or_invalid_handle_is_invalid_parameter() {
        with_locked_state(|| {
            new_handle(TEST_GUID, TEST_INTERFACE);
            assert_eq!(
                open(core::ptr::null_mut(), core::ptr::null_mut(), core::ptr::null_mut(), OPEN_PROTOCOL_GET).0,
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                open(0x9999 as efi::Handle, core::ptr::null_mut(), core::ptr::null_mut(), OPEN_PROTOCOL_GET).0,
                efi::Status::INVALID_PARAMETER
            );
        });
    }

    #[test]
    fn test_open_protocol_unsupported_protocol_returns_unsupported_and_null_interface() {
        with_locked_state(|| {
            let handle = new_handle(OTHER_GUID, TEST_INTERFACE);
            let (status, interface) = open(handle, core::ptr::null_mut(), core::ptr::null_mut(), OPEN_PROTOCOL_GET);
            assert_eq!(status, efi::Status::UNSUPPORTED);
            assert!(interface.is_null());
        });
    }

    #[test]
    fn test_open_protocol_test_protocol_preserves_interface() {
        with_locked_state(|| {
            for (guid, expected_status) in [(TEST_GUID, efi::Status::SUCCESS), (OTHER_GUID, efi::Status::UNSUPPORTED)] {
                let handle = new_handle(guid, TEST_INTERFACE);
                let (status, interface) =
                    open(handle, core::ptr::null_mut(), core::ptr::null_mut(), OPEN_PROTOCOL_TEST);
                assert_eq!(status, expected_status);
                assert_eq!(interface, core::ptr::dangling_mut());
            }
        });
    }

    #[test]
    fn test_open_protocol_invalid_attributes_are_invalid_parameter() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            for attributes in [
                0,
                OPEN_PROTOCOL_GET | OPEN_PROTOCOL_EXCLUSIVE,
                OPEN_PROTOCOL_BY_CHILD_CONTROLLER | OPEN_PROTOCOL_BY_DRIVER,
                0x100,
                u32::MAX,
            ] {
                assert_eq!(open(handle, agent, agent, attributes).0, efi::Status::INVALID_PARAMETER, "{attributes:#x}");
            }
            assert_eq!(usage_count(handle), 0);
        });
    }

    #[test]
    fn test_open_protocol_missing_agent_is_invalid_parameter() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let controller = new_handle(OTHER_GUID, 0x10);
            for attributes in [
                OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                OPEN_PROTOCOL_BY_DRIVER,
                OPEN_PROTOCOL_EXCLUSIVE,
                OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
            ] {
                assert_eq!(
                    open(handle, core::ptr::null_mut(), controller, attributes).0,
                    efi::Status::INVALID_PARAMETER,
                    "{attributes:#x}"
                );
            }
        });
    }

    #[test]
    fn test_open_protocol_missing_controller_is_invalid_parameter() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            for attributes in
                [OPEN_PROTOCOL_BY_CHILD_CONTROLLER, OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE]
            {
                assert_eq!(
                    open(handle, agent, core::ptr::null_mut(), attributes).0,
                    efi::Status::INVALID_PARAMETER,
                    "{attributes:#x}"
                );
            }
            // EXCLUSIVE does not need a controller.
            assert_eq!(open(handle, agent, core::ptr::null_mut(), OPEN_PROTOCOL_EXCLUSIVE).0, efi::Status::SUCCESS);
        });
    }

    #[test]
    fn test_open_protocol_by_child_controller_same_as_handle_is_invalid_parameter() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            assert_eq!(
                open(handle, agent, handle, OPEN_PROTOCOL_BY_CHILD_CONTROLLER).0,
                efi::Status::INVALID_PARAMETER
            );
        });
    }

    #[test]
    fn test_open_protocol_invalid_request_does_not_disconnect_existing_holders() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);

            // The request is invalid (no agent), so it is rejected without any side effect on the BY_DRIVER holder.
            assert_eq!(
                open(handle, core::ptr::null_mut(), handle, OPEN_PROTOCOL_EXCLUSIVE).0,
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(
                open(handle, other_agent, core::ptr::null_mut(), OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0,
                efi::Status::INVALID_PARAMETER
            );
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_exclusive_holder_denies_driver_and_exclusive_opens() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);

            assert_eq!(open(handle, agent, core::ptr::null_mut(), OPEN_PROTOCOL_EXCLUSIVE).0, efi::Status::SUCCESS);
            for attributes in [OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE, OPEN_PROTOCOL_EXCLUSIVE] {
                assert_eq!(
                    open(handle, other_agent, handle, attributes).0,
                    efi::Status::ACCESS_DENIED,
                    "{attributes:#x}"
                );
            }
            // The same agent asking for EXCLUSIVE again is also denied, ALREADY_STARTED only applies to BY_DRIVER.
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_EXCLUSIVE).0, efi::Status::ACCESS_DENIED);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_by_driver_same_agent_and_controller_is_already_started_and_returns_interface() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let controller = new_handle(OTHER_GUID, 0x20);

            assert_eq!(open(handle, agent, controller, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);

            let (status, interface) = open(handle, agent, controller, OPEN_PROTOCOL_BY_DRIVER);
            assert_eq!(status, efi::Status::ALREADY_STARTED);
            assert_eq!(interface as usize, TEST_INTERFACE);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_by_driver_same_agent_different_controller_is_access_denied() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let controller = new_handle(OTHER_GUID, 0x20);

            // Matches edk2 CoreOpenProtocol() behavior, where ALREADY_STARTED needs an identical agent,
            // controller and attributes.
            assert_eq!(open(handle, agent, controller, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::ACCESS_DENIED);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_by_driver_different_agent_is_access_denied() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);

            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
            assert_eq!(open(handle, other_agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::ACCESS_DENIED);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_by_driver_exclusive_same_agent_is_already_started() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);

            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0, efi::Status::SUCCESS);
            let (status, interface) = open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE);
            assert_eq!(status, efi::Status::ALREADY_STARTED);
            assert_eq!(interface as usize, TEST_INTERFACE);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_by_driver_exclusive_different_agent_is_access_denied() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);

            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0, efi::Status::SUCCESS);
            assert_eq!(
                open(handle, other_agent, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0,
                efi::Status::ACCESS_DENIED
            );
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_exclusive_with_no_release_by_driver_holder_is_access_denied() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);

            // Neither agent has a driver binding, so DisconnectController cannot release the BY_DRIVER usage.
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
            for attributes in [OPEN_PROTOCOL_EXCLUSIVE, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE] {
                assert_eq!(
                    open(handle, other_agent, handle, attributes).0,
                    efi::Status::ACCESS_DENIED,
                    "{attributes:#x}"
                );
                // Upgrading the holder's own BY_DRIVER usage is not ALREADY_STARTED, so it is also denied.
                assert_eq!(open(handle, agent, handle, attributes).0, efi::Status::ACCESS_DENIED, "{attributes:#x}");
            }
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_exclusive_disconnects_by_driver_holder() {
        with_locked_state(|| {
            for attributes in [OPEN_PROTOCOL_EXCLUSIVE, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE] {
                let handle = new_handle(TEST_GUID, TEST_INTERFACE);
                let holder = new_driver_agent(driver_stop_and_close);
                let agent = new_handle(OTHER_GUID, 0x20);
                assert_eq!(open(handle, holder, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);

                STOP_CALLS.store(0, Ordering::SeqCst);
                let (status, interface) = open(handle, agent, handle, attributes);
                assert_eq!(status, efi::Status::SUCCESS, "{attributes:#x}");
                assert_eq!(interface as usize, TEST_INTERFACE);
                assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1, "{attributes:#x}");

                let usages = PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, TEST_GUID).unwrap();
                assert_eq!(usages.len(), 1);
                assert_eq!(usages[0].agent_handle, Some(agent));
                assert_eq!(usages[0].attributes, attributes);
            }
        });
    }

    #[test]
    fn test_open_protocol_exclusive_disconnects_requesting_agents_own_by_driver_usage() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_driver_agent(driver_stop_and_close);
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);

            STOP_CALLS.store(0, Ordering::SeqCst);
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0, efi::Status::SUCCESS);
            assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1);

            let usages = PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, TEST_GUID).unwrap();
            assert_eq!(usages.len(), 1);
            assert_eq!(usages[0].attributes, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE);
        });
    }

    #[test]
    fn test_open_protocol_exclusive_with_holder_that_stays_open_after_stop_is_access_denied() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let holder = new_driver_agent(driver_stop_without_close);
            let agent = new_handle(OTHER_GUID, 0x20);
            assert_eq!(open(handle, holder, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);

            STOP_CALLS.store(0, Ordering::SeqCst);
            assert_eq!(open(handle, agent, handle, OPEN_PROTOCOL_EXCLUSIVE).0, efi::Status::ACCESS_DENIED);
            assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_exclusive_does_not_disconnect_existing_exclusive_holder() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let holder = new_driver_agent(driver_stop_and_close);
            let agent = new_handle(OTHER_GUID, 0x20);
            assert_eq!(open(handle, holder, handle, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE).0, efi::Status::SUCCESS);

            STOP_CALLS.store(0, Ordering::SeqCst);
            for attributes in [OPEN_PROTOCOL_EXCLUSIVE, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE] {
                assert_eq!(open(handle, agent, handle, attributes).0, efi::Status::ACCESS_DENIED, "{attributes:#x}");
            }
            assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(usage_count(handle), 1);
        });
    }

    #[test]
    fn test_open_protocol_repeated_shared_open_increments_open_count_even_with_exclusive_holder() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let agent = new_handle(OTHER_GUID, 0x10);
            let other_agent = new_handle(OTHER_GUID, 0x20);

            assert_eq!(
                open(handle, other_agent, core::ptr::null_mut(), OPEN_PROTOCOL_EXCLUSIVE).0,
                efi::Status::SUCCESS
            );
            for _ in 0..2 {
                assert_eq!(open(handle, agent, core::ptr::null_mut(), OPEN_PROTOCOL_GET).0, efi::Status::SUCCESS);
            }

            let usages = PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, TEST_GUID).unwrap();
            assert_eq!(usages.len(), 2);
            assert_eq!(usages.iter().find(|usage| usage.attributes == OPEN_PROTOCOL_GET).unwrap().open_count, 2);
        });
    }

    #[test]
    fn test_open_protocol_shared_open_while_by_driver_held_is_not_already_started() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let driver = new_handle(OTHER_GUID, 0x10);
            let agent = new_handle(OTHER_GUID, 0x20);

            assert_eq!(open(handle, driver, handle, OPEN_PROTOCOL_BY_DRIVER).0, efi::Status::SUCCESS);
            for _ in 0..2 {
                let (status, interface) = open(handle, agent, core::ptr::null_mut(), OPEN_PROTOCOL_GET);
                assert_eq!(status, efi::Status::SUCCESS);
                assert_eq!(interface as usize, TEST_INTERFACE);
            }
        });
    }

    #[test]
    fn test_uninstall_with_by_driver_holder_that_stays_open_after_stop_is_access_denied() {
        with_locked_state(|| {
            for attributes in [OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE] {
                let handle = new_handle(TEST_GUID, TEST_INTERFACE);
                let holder = new_driver_agent(driver_stop_without_close);
                assert_eq!(open(handle, holder, handle, attributes).0, efi::Status::SUCCESS);

                STOP_CALLS.store(0, Ordering::SeqCst);
                let result = core_uninstall_protocol_interface(handle, TEST_GUID, TEST_INTERFACE as *mut c_void);
                assert_eq!(result, Err(EfiError::AccessDenied), "{attributes:#x}");
                assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1, "{attributes:#x}");
                assert_eq!(usage_count(handle), 1);
                assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(TEST_INTERFACE as *mut c_void));
            }
        });
    }

    #[test]
    fn test_uninstall_with_by_driver_holder_that_closes_in_stop_succeeds() {
        with_locked_state(|| {
            for attributes in [OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE] {
                let handle = new_handle(TEST_GUID, TEST_INTERFACE);
                let holder = new_driver_agent(driver_stop_and_close);
                assert_eq!(open(handle, holder, handle, attributes).0, efi::Status::SUCCESS);

                STOP_CALLS.store(0, Ordering::SeqCst);
                let result = core_uninstall_protocol_interface(handle, TEST_GUID, TEST_INTERFACE as *mut c_void);
                assert_eq!(result, Ok(()), "{attributes:#x}");
                assert_eq!(STOP_CALLS.load(Ordering::SeqCst), 1, "{attributes:#x}");
            }
        });
    }

    #[test]
    fn uninstall_should_refuse_a_non_removable_protocol() {
        test_support::with_clean_global_lock(|| {
            let interface = 0x1234 as *mut c_void;
            let handle = core_install_protocol_interface(None, TEST_GUID, interface).unwrap();

            assert_eq!(Ok(()), PROTOCOL_DB.set_protocol_non_removable(handle, TEST_GUID, true));
            assert_eq!(Err(EfiError::AccessDenied), core_uninstall_protocol_interface(handle, TEST_GUID, interface));
            assert_eq!(Ok(interface), PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID));
            assert_eq!(Ok(()), PROTOCOL_DB.set_protocol_non_removable(handle, TEST_GUID, false));
            assert_eq!(Ok(()), core_uninstall_protocol_interface(handle, TEST_GUID, interface));
        })
        .unwrap();
    }

    #[test]
    fn test_reinstall_install_failure_removes_last_interface_handle() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let mut protocol = TEST_GUID;
            let _failure = InstallFailure::arm();

            // SAFETY: The GUID references a local; interface pointers are opaque and never dereferenced.
            let status = unsafe {
                reinstall_protocol_interface(
                    handle,
                    &raw mut protocol,
                    TEST_INTERFACE as *mut c_void,
                    0x5678 as *mut c_void,
                )
            };

            assert_eq!(status, efi::Status::OUT_OF_RESOURCES);
            assert!(!InstallFailure::take());
            assert_eq!(PROTOCOL_DB.validate_handle(handle), Err(EfiError::InvalidParameter));
            assert_eq!(PROTOCOL_DB.locate_handles(Some(PRIVATE_DUMMY_INTERFACE_GUID)), Err(EfiError::NotFound));
        });
    }

    #[test]
    fn test_reinstall_install_failure_preserves_other_protocols() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            core_install_protocol_interface(Some(handle), OTHER_GUID, 0x30 as *mut c_void).unwrap();
            let mut protocol = TEST_GUID;
            let _failure = InstallFailure::arm();

            // SAFETY: The GUID references a local; interface pointers are opaque and never dereferenced.
            let status = unsafe {
                reinstall_protocol_interface(
                    handle,
                    &raw mut protocol,
                    TEST_INTERFACE as *mut c_void,
                    0x5678 as *mut c_void,
                )
            };

            assert_eq!(status, efi::Status::OUT_OF_RESOURCES);
            assert!(!InstallFailure::take());
            assert_eq!(PROTOCOL_DB.get_protocols_on_handle(handle), Ok(vec![OTHER_GUID]));
            assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, OTHER_GUID), Ok(0x30 as *mut c_void));
        });
    }

    #[test]
    fn test_reinstall_invalid_handle_fails() {
        with_locked_state(|| {
            let mut protocol = TEST_GUID;

            // SAFETY: The GUID references a local. Interface pointers are opaque and never dereferenced.
            let status = unsafe {
                reinstall_protocol_interface(
                    0x1234 as efi::Handle,
                    &raw mut protocol,
                    TEST_INTERFACE as *mut c_void,
                    0x5678 as *mut c_void,
                )
            };

            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        });
    }

    #[test]
    fn test_dummy_interface_guard_drop_uninstall_failure() {
        let result = test_support::with_clean_global_lock(|| {
            test_support::init_test_logger();
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            let guard = DummyInterfaceGuard::new(handle).unwrap();

            // Remove the dummy interface from under the guard so the uninstall in drop fails.
            PROTOCOL_DB
                .uninstall_protocol_interface(handle, PRIVATE_DUMMY_INTERFACE_GUID, core::ptr::null_mut())
                .unwrap();
            drop(guard);
        });

        #[cfg(debug_assertions)]
        assert!(result.is_err());
        #[cfg(not(debug_assertions))]
        result.unwrap();
    }

    #[test]
    fn test_reinstall_install_failure_does_not_notify_and_allows_retry() {
        with_locked_state(|| {
            let handle = new_handle(TEST_GUID, TEST_INTERFACE);
            core_install_protocol_interface(Some(handle), OTHER_GUID, 0x30 as *mut c_void).unwrap();
            let event = EVENT_DB.create_event(0, efi::TPL_APPLICATION, None, None, None).unwrap();
            let registration = PROTOCOL_DB.register_protocol_notify(TEST_GUID, event).unwrap();
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(registration), Ok(Some(handle)));
            let mut protocol = TEST_GUID;
            let replacement = 0x5678 as *mut c_void;
            let _failure = InstallFailure::arm();

            // SAFETY: The GUID references a local; interface pointers are opaque and never dereferenced.
            let status = unsafe {
                reinstall_protocol_interface(handle, &raw mut protocol, TEST_INTERFACE as *mut c_void, replacement)
            };

            assert_eq!(status, efi::Status::OUT_OF_RESOURCES);
            assert!(!InstallFailure::take());
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(registration), Ok(None));
            assert_eq!(core_install_protocol_interface(Some(handle), TEST_GUID, replacement), Ok(handle));
            assert_eq!(PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID), Ok(replacement));
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(registration), Ok(Some(handle)));
            assert_eq!(PROTOCOL_DB.next_handle_for_registration(registration), Ok(None));
            assert!(!PROTOCOL_DB.get_protocols_on_handle(handle).unwrap().contains(&PRIVATE_DUMMY_INTERFACE_GUID));

            PROTOCOL_DB.unregister_protocol_notify_events(vec![event]).unwrap();
            EVENT_DB.close_event(event).unwrap();
        });
    }

    #[test]
    fn reinstall_should_refuse_a_non_removable_protocol() {
        test_support::with_clean_global_lock(|| {
            let interface1 = 0x1234 as *mut c_void;
            let interface2 = 0x5678 as *mut c_void;
            let mut guid1 = TEST_GUID;
            let handle = core_install_protocol_interface(None, TEST_GUID, interface1).unwrap();

            assert_eq!(Ok(()), PROTOCOL_DB.set_protocol_non_removable(handle, TEST_GUID, true));
            // SAFETY: `guid1` is a local that outlives the call, so the protocol pointer is valid; the
            // interface pointers are opaque and only compared, never dereferenced.
            let status = unsafe { reinstall_protocol_interface(handle, &raw mut guid1, interface1, interface2) };
            assert_eq!(efi::Status::ACCESS_DENIED, status);
            assert_eq!(Ok(interface1), PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID));
            assert_eq!(Ok(vec![TEST_GUID]), PROTOCOL_DB.get_protocols_on_handle(handle));
            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, TEST_GUID));

            assert_eq!(Ok(()), PROTOCOL_DB.set_protocol_non_removable(handle, TEST_GUID, false));
            // SAFETY: as above; guid1 is still a valid local.
            let status = unsafe { reinstall_protocol_interface(handle, &raw mut guid1, interface1, interface2) };
            assert_eq!(efi::Status::SUCCESS, status);
            assert_eq!(Ok(interface2), PROTOCOL_DB.get_interface_for_handle(handle, TEST_GUID));
            assert_eq!(Ok(vec![TEST_GUID]), PROTOCOL_DB.get_protocols_on_handle(handle));
            assert_eq!(Ok(false), PROTOCOL_DB.is_protocol_non_removable(handle, TEST_GUID));
        })
        .unwrap();
    }
}
