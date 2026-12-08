//! DXE Core Driver Services
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::ptr::NonNull;
use patina::{
    driver,
    error::EfiError,
    uefi::device_path::{DevicePath, DevicePathBuf},
};

use patina::standard::efi;

use crate::{performance::CORE_PERFORMANCE, protocols::PROTOCOL_DB, systemtables::EfiSystemTable};

macro_rules! perf {
    ($method:ident, $driver_handle:expr, $controller_handle:expr) => {
        CORE_PERFORMANCE.map_or_default(|perf| perf.$method($driver_handle, $controller_handle));
    };
}

fn get_bindings_for_handles(handles: Vec<efi::Handle>) -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    handles
        .iter()
        .filter_map(|x| {
            match PROTOCOL_DB.get_interface_for_handle(*x, efi::protocols::driver_binding::PROTOCOL_GUID) {
                Ok(interface) => {
                    NonNull::new(interface.cast::<efi::protocols::driver_binding::Protocol>()).map(NonNull::as_ptr)
                }
                Err(_) => None, //ignore handles without driver bindings
            }
        })
        .collect()
}

/// Resolves override image handles to driver bindings: the binding on the handle itself, if any, plus every binding
/// whose `ImageHandle` is that handle.
fn get_bindings_for_image_handles(
    image_handles: Vec<efi::Handle>,
) -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    let all_bindings = PROTOCOL_DB
        .locate_handles(Some(efi::protocols::driver_binding::PROTOCOL_GUID))
        .map(get_bindings_for_handles)
        .unwrap_or_default();

    let mut bindings = Vec::new();
    for image_handle in image_handles {
        let by_image = all_bindings.iter().copied().filter(|&binding| {
            // SAFETY: `all_bindings` only holds driver binding interfaces returned by the protocol database.
            unsafe { (*binding).image_handle == image_handle }
        });
        for binding in get_bindings_for_handles(Vec::from([image_handle])).into_iter().chain(by_image) {
            if !bindings.contains(&binding) {
                bindings.push(binding);
            }
        }
    }
    bindings
}

fn get_platform_driver_override_bindings(
    controller_handle: efi::Handle,
) -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    let driver_override_protocol = match PROTOCOL_DB
        .locate_protocol(efi::protocols::platform_driver_override::PROTOCOL_GUID)
    {
        Err(_) => return Vec::new(),
        // SAFETY: Checks locate_protocol return value to determine if pointer is valid. as_mut() is used for mutable
        // access which will also check if the pointer is null before allowing access.
        Ok(protocol) => unsafe {
            let Some(protocol) = protocol.cast::<efi::protocols::platform_driver_override::Protocol>().as_mut() else {
                return Vec::new();
            };
            protocol
        },
    };

    let mut driver_overrides = Vec::new();
    let mut driver_image_handle: efi::Handle = core::ptr::null_mut();
    loop {
        // SAFETY: get_driver is an EFI function pointer that is expected to be safe to call with a valid
        // protocol pointer. We have already verified that driver_override_protocol is a valid pointer above.
        let status = unsafe {
            (driver_override_protocol.get_driver)(
                driver_override_protocol,
                controller_handle,
                core::ptr::addr_of_mut!(driver_image_handle),
            )
        };
        if status != efi::Status::SUCCESS {
            break;
        }
        driver_overrides.push(driver_image_handle);
    }

    get_bindings_for_image_handles(driver_overrides)
}

fn get_family_override_bindings() -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    let driver_binding_handles = match PROTOCOL_DB.locate_handles(Some(efi::protocols::driver_binding::PROTOCOL_GUID)) {
        Err(_) => return Vec::new(),
        Ok(handles) => handles,
    };

    let mut driver_override_map: BTreeMap<u32, efi::Handle> = BTreeMap::new();

    // insert all the handles that have DRIVER_FAMILY_OVERRIDE_PROTOCOL on them into a sorted map
    for handle in driver_binding_handles {
        match PROTOCOL_DB.get_interface_for_handle(handle, efi::protocols::driver_family_override::PROTOCOL_GUID) {
            Ok(protocol) => {
                // SAFETY: get_interface_for_handle guarantees that if `Ok` is returned, a valid pointer is encapsulated in it.
                let Some(driver_override_protocol) =
                    (unsafe { protocol.cast::<efi::protocols::driver_family_override::Protocol>().as_mut() })
                else {
                    continue;
                };

                // SAFETY: get_version is an EFI function pointer that is expected to be safe to call with a valid
                // protocol pointer. We have already verified that driver_override_protocol is a valid pointer above.
                let version = unsafe { (driver_override_protocol.get_version)(driver_override_protocol) };
                driver_override_map.insert(version, handle);
            }
            Err(_) => continue,
        }
    }

    //return the driver bindings for the values from the map in reverse order (highest versions first)
    get_bindings_for_handles(driver_override_map.into_values().rev().collect())
}

fn get_bus_specific_override_bindings(
    controller_handle: efi::Handle,
) -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    let bus_specific_override_protocol = match PROTOCOL_DB
        .get_interface_for_handle(controller_handle, efi::protocols::bus_specific_driver_override::PROTOCOL_GUID)
    {
        Err(_) => return Vec::new(),
        // SAFETY: get_interface_for_handle guarantees that if `Ok` is returned, a valid pointer is encapsulated in it.
        Ok(protocol) => unsafe {
            let Some(protocol) = protocol.cast::<efi::protocols::bus_specific_driver_override::Protocol>().as_mut()
            else {
                return Vec::new();
            };
            protocol
        },
    };

    let mut bus_overrides = Vec::new();
    let mut driver_image_handle: efi::Handle = core::ptr::null_mut();
    loop {
        // SAFETY: get_driver is an EFI function pointer that is expected to be safe to call with a valid
        // protocol pointer. We have already verified that bus_specific_override_protocol is a valid pointer above.
        let status = unsafe {
            (bus_specific_override_protocol.get_driver)(
                bus_specific_override_protocol,
                core::ptr::addr_of_mut!(driver_image_handle),
            )
        };
        if status != efi::Status::SUCCESS {
            break;
        }
        bus_overrides.push(driver_image_handle);
    }

    get_bindings_for_image_handles(bus_overrides)
}

fn get_all_driver_bindings() -> Vec<*mut efi::protocols::driver_binding::Protocol> {
    let mut driver_bindings = match PROTOCOL_DB.locate_handles(Some(efi::protocols::driver_binding::PROTOCOL_GUID)) {
        Err(_) => return Vec::new(),
        Ok(handles) if handles.is_empty() => return Vec::new(),
        Ok(handles) => get_bindings_for_handles(handles),
    };

    // SAFETY: driver_bindings must contain valid pointers/handles (a & b as well as *a & *b)
    // when sort_unstable_by() is called. If .locate_handles() returns 'Ok' and handles is
    // not empty, we rely on get_bindings_for_handles to return a valid Vec.
    driver_bindings.sort_unstable_by(|a, b| unsafe { (*(*b)).version.cmp(&(*(*a)).version) });

    driver_bindings
}

// authenticate a connect call through the security2 arch protocol
fn authenticate_connect(
    controller_handle: efi::Handle,
    remaining_device_path: Option<&DevicePath>,
    recursive: bool,
) -> Result<(), EfiError> {
    let Ok(device_path) =
        PROTOCOL_DB.get_interface_for_handle(controller_handle, efi::protocols::device_path::PROTOCOL_GUID)
    else {
        // No device path is installed on the controller, so authentication is skipped.
        return Ok(());
    };

    // SAFETY: the interface was retrieved using the Device Path protocol GUID. Its producer must keep
    // the complete, EndEntire-terminated buffer readable and unchanged while borrowed and copied here.
    // Only the owned copy reaches Security2; this borrow does not cross that callback.
    let Ok(device_path) = (unsafe { DevicePath::try_from_ptr(device_path.cast::<u8>()) }) else {
        // The controller device path is malformed, so authentication is skipped.
        return Ok(());
    };

    let Ok(security2_ptr) = PROTOCOL_DB.locate_protocol(patina::pi::protocol::security2::PROTOCOL_GUID.into_inner())
    else {
        // No Security2 protocol is installed, so authentication is skipped.
        return Ok(());
    };

    let mut file_path = DevicePathBuf::from(device_path);
    if !recursive && let Some(remaining_path) = remaining_device_path {
        let Ok(()) = file_path.append_device_path(remaining_path) else {
            // The remaining path cannot be appended, so authentication is skipped.
            return Ok(());
        };
    }

    // SAFETY: a non-null installed Security2 interface must point to its protocol structure.
    let security2 = unsafe {
        security2_ptr
            .cast::<patina::pi::protocol::security2::Security2Protocol>()
            .as_ref()
    }
    .ok_or(EfiError::DeviceError)?;
    let security_status = (security2.file_authentication)(
        security2_ptr.cast(),
        // FileAuthentication takes the device path as `CONST`, so it does not write through it.
        file_path.as_bytes().as_ptr().cast_mut().cast(),
        core::ptr::null_mut(),
        0,
        false,
    );
    EfiError::status_to_result(security_status)
}

fn core_connect_single_controller(
    controller_handle: efi::Handle,
    driver_handles: Vec<efi::Handle>,
    remaining_device_path: Option<&DevicePath>,
) -> Result<(), EfiError> {
    PROTOCOL_DB.validate_handle(controller_handle)?;

    //The following sources for driver instances are considered per UEFI Spec 2.10 section 7.3.12:
    //1. Context Override
    let mut driver_candidates = Vec::new();
    driver_candidates.extend(get_bindings_for_handles(driver_handles));

    //2. Platform Driver Override
    let mut platform_override_drivers = get_platform_driver_override_bindings(controller_handle);
    platform_override_drivers.retain(|x| !driver_candidates.contains(x));
    driver_candidates.append(&mut platform_override_drivers);

    //3. Driver Family Override Search
    let mut family_override_drivers = get_family_override_bindings();
    family_override_drivers.retain(|x| !driver_candidates.contains(x));
    driver_candidates.append(&mut family_override_drivers);

    //4. Bus Specific Driver Override
    let mut bus_override_drivers = get_bus_specific_override_bindings(controller_handle);
    bus_override_drivers.retain(|x| !driver_candidates.contains(x));
    driver_candidates.append(&mut bus_override_drivers);

    //5. Driver Binding Search
    let mut driver_bindings = get_all_driver_bindings();
    driver_bindings.retain(|x| !driver_candidates.contains(x));
    driver_candidates.append(&mut driver_bindings);

    // Every time Supported() returns EFI_SUCCESS (and Start() is called), the search restarts with the highest
    // precedence candidate and stops once no remaining candidate is supported.
    let mut one_started = false;
    let device_path =
        remaining_device_path.map_or(core::ptr::null_mut(), |path| path.as_bytes().as_ptr().cast_mut().cast());
    loop {
        let mut started_index = None;
        for (index, &driver_binding_interface) in driver_candidates.iter().enumerate() {
            // SAFETY: driver_binding_interface comes from driver_candidates, which is built above from valid driver
            // binding protocol instances.
            let driver_binding = unsafe { &mut *(driver_binding_interface) };

            perf!(perf_driver_binding_support_begin, driver_binding.driver_binding_handle, controller_handle);

            // SAFETY: driver_binding_interface is a valid pointer to a driver binding protocol instance
            // as ensured by the construction of driver_candidates above. The remaining path is null or borrowed
            // for the call, and Supported() treats it as input only.
            let status =
                unsafe { (driver_binding.supported)(driver_binding_interface, controller_handle, device_path) };

            perf!(perf_driver_binding_support_end, driver_binding.driver_binding_handle, controller_handle);

            if status != efi::Status::SUCCESS {
                continue;
            }

            perf!(perf_driver_binding_start_begin, driver_binding.driver_binding_handle, controller_handle);

            // SAFETY: driver_binding_interface is a valid pointer to a driver binding protocol instance
            // as ensured by the construction of driver_candidates above. The remaining path is null or borrowed
            // for the call, and Start() treats it as input only.
            let status = unsafe { (driver_binding.start)(driver_binding_interface, controller_handle, device_path) };
            if status == efi::Status::SUCCESS {
                one_started = true;
            }

            perf!(perf_driver_binding_start_end, driver_binding.driver_binding_handle, controller_handle);

            started_index = Some(index);
            break;
        }
        let Some(index) = started_index else {
            break;
        };
        driver_candidates.remove(index);
    }

    if one_started {
        return Ok(());
    }

    if let Some(device_path) = remaining_device_path
        && device_path.iter().next().is_some_and(|node| node.header.r#type == efi::protocols::device_path::TYPE_END)
    {
        return Ok(());
    }

    Err(EfiError::NotFound)
}

/// Connects a controller to drivers
///
///
/// This function matches the behavior of `EFI_BOOT_SERVICES.ConnectController()` API in the UEFI spec 2.10 section
/// 7.3.12. Refer to the UEFI spec description for details on input parameters, behavior, and error return codes.
///
/// # Safety
/// This routine cannot hold the protocol db lock while executing `DriverBinding->Supported()/Start()` since
/// they need to access protocol db services. That means this routine can't guarantee that driver bindings remain
/// valid for the duration of its execution. For example, if a driver were be unloaded in a timer callback after
/// returning true from `Supported()` before `Start()` is called, then the driver binding instance would be uninstalled or
/// invalid and `Start()` would be an invalid function pointer when invoked. In general, the spec implicitly assumes
/// that driver binding instances that are valid at the start of the call to `ConnectController()` must remain valid for
/// the duration of the `ConnectController()` call. If this is not true, then behavior is undefined. This function is
/// marked unsafe for this reason.
/// Controller device-path producers must also keep their complete buffers readable and unchanged while
/// authentication borrows and copies them.
///
/// ## Example
///
/// ```ignore
/// let result = core_connect_controller(controller_handle, Vec::new(), None, false);
/// ```
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock,
/// including when recursively locating child controllers.
/// The UEFI specification also requires `ConnectController()` to be called at or below `TPL_NOTIFY`.
pub unsafe fn core_connect_controller(
    handle: efi::Handle,
    driver_handles: Vec<efi::Handle>,
    remaining_device_path: Option<&DevicePath>,
    recursive: bool,
) -> Result<(), EfiError> {
    authenticate_connect(handle, remaining_device_path, recursive)?;

    let return_status = core_connect_single_controller(handle, driver_handles, remaining_device_path);

    if recursive {
        for child in PROTOCOL_DB.get_child_handles(handle)? {
            // ignore the return value to match behavior of edk2 reference.
            // SAFETY: We do not remove any of these handles during this call, though it is
            // possible for a different entity at another TPL to do so.
            _ = unsafe { core_connect_controller(child, Vec::new(), None, true) };
        }
    }

    return_status
}

/// Raw UEFI `ConnectController()` entry point installed into the boot services
/// table.
///
///
///  NOTE: This routine cannot hold the protocol db lock while executing
///  `DriverBinding->Supported()/Start()` since they need to access protocol db
///  services. That means this routine can't guarantee that driver bindings
///  remain valid for the duration of its execution. For example, if a driver
///  were be unloaded in a timer callback after returning true from `Supported()`
///  before `Start()` is called, then the driver binding instance would be
///  uninstalled or invalid and `Start()` would be an invalid function pointer
///  when invoked. In general, the spec implicitly assumes that driver binding
///  instances that are valid at the start of the call to `ConnectController()`
///  must remain valid for the duration of the `ConnectController()` call. If this
///  is not true, then behavior is undefined. This function is marked unsafe for
///  this reason.
///
/// # Safety
///
/// The driver bindings that may be invoked to connect the controller must
/// remain valid for the duration of the call. The caller must also ensure
/// that:
/// - If `driver_image_handle` is non-null, it must point to a valid,
///   null-terminated list of image handles.
/// - If `remaining_device_path` is non-null, it must point to a readable, EndEntire-terminated
///   device path whose backing memory remains valid and unchanged for the duration of this call.
/// - The other parameters are either native Rust types or opaque UEFI handles
///   wrapped inside Rust types. Passing an invalid value does not by itself
///   cause undefined behavior; the firmware is expected to reject it by
///   returning an error status.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_connect_controller`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn connect_controller(
    handle: efi::Handle,
    driver_image_handle: *mut efi::Handle,
    remaining_device_path: *mut efi::protocols::device_path::Protocol,
    recursive: efi::Boolean,
) -> efi::Status {
    let driver_handles = if driver_image_handle.is_null() {
        Vec::new()
    } else {
        let mut current_ptr = driver_image_handle;
        let mut handles: Vec<efi::Handle> = Vec::new();
        loop {
            // SAFETY: caller must ensure that driver_image_handle is a valid pointer to a null-terminated list of
            // handles if it is not null.
            let current_val = unsafe { current_ptr.read_unaligned() };
            if current_val.is_null() {
                break;
            }
            handles.push(current_val);
            // SAFETY: caller guarantees a null-terminated list, so safe to advance to the next pointer as the null-terminator
            // has just been checked above.
            current_ptr = unsafe { current_ptr.add(1) };
        }
        handles
    };
    let device_path = if remaining_device_path.is_null() {
        None
    } else {
        // SAFETY: the caller guarantees that this path is readable through its EndEntire node and remains
        // valid and unchanged for the duration of this call.
        match unsafe { DevicePath::try_from_ptr(remaining_device_path.cast::<u8>()) } {
            Ok(path) => Some(path),
            Err(error) => {
                log::error!("Invalid ConnectController remaining device path: {error}");
                return efi::Status::INVALID_PARAMETER;
            }
        }
    };

    // SAFETY: the UEFI caller guarantees the lifetime of the installed driver bindings and controller protocols
    // throughout the connection. The remaining path is borrowed for this call.
    unsafe {
        match core_connect_controller(handle, driver_handles, device_path, recursive.into()) {
            Err(err) => err.into(),
            _ => efi::Status::SUCCESS,
        }
    }
}

/// Disconnects drivers from a controller.
///
/// This function matches the behavior of `EFI_BOOT_SERVICES.DisconnectController()` API in the UEFI spec 2.10 section
/// 7.3.13. Refer to the UEFI spec description for details on input parameters, behavior, and error return codes.
///
/// # Safety
/// This routine cannot hold the protocol db lock while executing `DriverBinding->Stop()` since it needs to access
/// protocol db services. That means this routine can't guarantee that driver bindings remain valid for the duration
/// of its execution. For example, if a driver were to be unloaded in a timer callback while `Stop()` is being called
/// on another driver, the driver binding instance could become invalid and `Stop()` would be an invalid function
/// pointer when invoked. In general, the spec implicitly assumes that driver binding instances that are valid at the
/// start of the call to `DisconnectController()` must remain valid for the duration of the `DisconnectController()`
/// call. If this is not true, then behavior is undefined. This function is marked unsafe for this reason.
///
/// ## Example
///
/// ```ignore
/// let result = core_disconnect_controller(controller_handle, None, None);
/// ```
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database lock.
/// The UEFI specification also requires `DisconnectController()` to be called at or below `TPL_NOTIFY`.
pub unsafe fn core_disconnect_controller(
    controller_handle: efi::Handle,
    driver_image_handle: Option<efi::Handle>,
    child_handle: Option<efi::Handle>,
) -> Result<(), EfiError> {
    PROTOCOL_DB.validate_handle(controller_handle)?;

    if let Some(handle) = driver_image_handle {
        let binding = PROTOCOL_DB
            .get_interface_for_handle(handle, efi::protocols::driver_binding::PROTOCOL_GUID)
            .map_err(|_| EfiError::InvalidParameter)?;
        if binding.is_null() {
            return Err(EfiError::InvalidParameter);
        }
    }

    if let Some(handle) = child_handle {
        PROTOCOL_DB.validate_handle(handle)?;
    }

    // determine which driver_handles should be stopped.
    let mut drivers_managing_controller = {
        match PROTOCOL_DB.get_open_protocol_information(controller_handle) {
            Ok(info) => info
                .iter()
                .flat_map(|(_guid, open_info)| {
                    open_info.iter().filter_map(|x| {
                        if (x.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
                            Some(x.agent_handle.expect("BY_DRIVER usage must have an agent handle"))
                        } else {
                            None
                        }
                    })
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    };

    // remove duplicates but preserve ordering.
    let mut driver_set = BTreeSet::new();
    drivers_managing_controller.retain(|x| driver_set.insert(*x));

    // if the driver image was specified, only disconnect that one (if it is actually managing it)
    if let Some(driver) = driver_image_handle {
        drivers_managing_controller.retain(|x| *x == driver);
    }

    let mut one_or_more_drivers_disconnected = false;
    let mut stop_error = None;
    let no_drivers = drivers_managing_controller.is_empty();
    for driver_handle in drivers_managing_controller {
        let controller_info = match PROTOCOL_DB.get_open_protocol_information(controller_handle) {
            Ok(info) => info,
            Err(_) => continue,
        };

        // Determine whether this driver still has the controller open by driver, and what child handles it has open (if
        // any).
        let mut driver_valid = false;
        let mut child_handles = Vec::new();
        for (_guid, open_info) in &controller_info {
            for info in open_info {
                if info.agent_handle == Some(driver_handle) {
                    if (info.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
                        driver_valid = true;
                    }
                    if (info.attributes & driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER) != 0
                        && let Some(handle) = info.controller_handle
                    {
                        child_handles.push(handle);
                    }
                }
            }
        }

        // This driver no longer has the controller open by driver (may have been closed a side-effect of processing a
        // previous driver in the list), so nothing to do.
        if !driver_valid {
            continue;
        }

        // remove duplicates but preserve ordering.
        let mut child_set = BTreeSet::new();
        child_handles.retain(|x| child_set.insert(*x));

        let total_children = child_handles.len();
        if let Some(handle) = child_handle {
            // A specific child was requested so keep only that child. `child_handles` was deduplicated
            // above, so this leaves at most one entry.
            child_handles.retain(|x| *x == handle);

            // If the requested child isn't managed by this driver, skip it.
            if child_handles.is_empty() {
                continue;
            }
        }

        // resolve the handle to the driver_binding.
        // N.B. Corner case: a driver could install a driver-binding instance; then be asked to manage a controller (and
        // thus, become an agent_handle in the open protocol information), and then something uninstalls the driver binding
        // from the agent_handle. This would mean that the agent_handle now no longer supports the driver binding but is
        // marked in the protocol database as managing the controller. This code just returns INVALID_PARAMETER in this case
        // (which effectively makes the controller "un-disconnect-able" since all subsequent disconnects will also fail for
        // the same reason). This matches the reference C implementation. As an enhancement, the core could track driver
        // bindings that are actively managing controllers and return an ACCESS_DENIED status if something attempts to
        // uninstall a binding that is in use.
        let driver_binding_interface = PROTOCOL_DB
            .get_interface_for_handle(driver_handle, efi::protocols::driver_binding::PROTOCOL_GUID)
            .or(Err(EfiError::InvalidParameter))?;
        let driver_binding_interface = driver_binding_interface as *mut efi::protocols::driver_binding::Protocol;
        // SAFETY: driver_binding_interface is validated above, would have been caught with the .or and ? above with
        // the loop being terminated.
        let driver_binding = unsafe { &mut *(driver_binding_interface) };

        let mut status = efi::Status::SUCCESS;
        perf!(perf_driver_binding_stop_begin, driver_binding.driver_binding_handle, controller_handle);
        if !child_handles.is_empty() {
            // Disconnect the child controller(s).
            // SAFETY: driver_binding_interface is a valid pointer to a driver binding protocol instance
            // as ensured by the construction of driver_candidates above.
            status = unsafe {
                (driver_binding.stop)(
                    driver_binding_interface,
                    controller_handle,
                    child_handles.len(),
                    child_handles.as_mut_ptr(),
                )
            };
        }
        if status == efi::Status::SUCCESS && (child_handle.is_none() || total_children == child_handles.len()) {
            // SAFETY: driver_binding_interface is a valid pointer to a driver binding protocol instance
            // as ensured by the construction of driver_candidates above.
            status =
                unsafe { (driver_binding.stop)(driver_binding_interface, controller_handle, 0, core::ptr::null_mut()) };
        }
        perf!(perf_driver_binding_stop_end, driver_binding.driver_binding_handle, controller_handle);
        match EfiError::status_to_result(status) {
            Ok(()) => one_or_more_drivers_disconnected = true,
            Err(err) => stop_error = Some(err),
        }
    }

    // Reports a Stop() failure (EFI_DEVICE_ERROR, EFI_OUT_OF_RESOURCES) when no driver could be disconnected.
    if one_or_more_drivers_disconnected || no_drivers { Ok(()) } else { Err(stop_error.unwrap_or(EfiError::NotFound)) }
}

/// Raw UEFI `DisconnectController()` entry point installed into the boot
/// services table.
///
/// This routine cannot hold the protocol db lock while executing
/// `DriverBinding->Stop()` since it needs to access protocol db services. That
/// means this routine can't guarantee that driver bindings remain valid for the
/// duration of its execution. For example, if a driver were to be unloaded in a
/// timer callback while `Stop()` is being called on another driver, the driver
/// binding instance could become invalid and `Stop()` would be an invalid
/// function pointer when invoked. In general, the spec implicitly assumes that
/// driver binding instances that are valid at the start of the call to
/// `DisconnectController()` must remain valid for the duration of the
/// `DisconnectController()` call. If this is not true, then behavior is
/// undefined. This function is marked unsafe for this reason.
///
/// # Safety
///
/// The driver bindings managing the controller must remain valid for the
/// duration of the call. The handle parameters are validated internally and
/// passing invalid handles does not by itself cause undefined behavior; the
/// firmware will reject them by returning an error status.
///
/// # TPL
/// The caller must be at `TPL <= TPL_NOTIFY`, as required by [`core_disconnect_controller`].
/// The UEFI specification also requires this API to be called at or below `TPL_NOTIFY`.
unsafe extern "efiapi" fn disconnect_controller(
    controller_handle: efi::Handle,
    driver_image_handle: efi::Handle,
    child_handle: efi::Handle,
) -> efi::Status {
    if controller_handle.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let driver_image_handle = NonNull::new(driver_image_handle).map(core::ptr::NonNull::as_ptr);
    let child_handle = NonNull::new(child_handle).map(core::ptr::NonNull::as_ptr);
    // SAFETY: handles are validated inside core_disconnect_controller. The
    // remaining safety requirement that driver bindings managing the controller
    // remain valid for the duration of the call is an implicit UEFI spec
    // assumption that this code cannot verify; see core_disconnect_controller's
    // safety documentation.
    match unsafe { core_disconnect_controller(controller_handle, driver_image_handle, child_handle) } {
        Err(err) => err.into(),
        _ => efi::Status::SUCCESS,
    }
}

pub fn init_driver_services(st: &mut EfiSystemTable) {
    let mut bs = st.boot_services().get();
    bs.connect_controller = connect_controller;
    bs.disconnect_controller = disconnect_controller;
    st.boot_services().set(bs);
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::{protocol_db::DXE_CORE_HANDLE, test_support};
    use core::ffi::c_void;
    use std::{
        str::FromStr,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use uuid::Uuid;

    // =================== TEST HELPER STATICS ===================
    static SUPPORTED_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
    static START_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);

    // =================== TEST HELPERS ===================
    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_global_lock(|| {
            test_support::init_test_logger();
            // SAFETY: init_test_protocol_db modifies global state. It is being called within a
            // lock to have exclusive mutable access to the protocol database.
            unsafe {
                test_support::init_test_protocol_db();
            }
            f();
        })
        .unwrap();
    }

    // =================== MOCK DRIVER BINDING FUNCTIONS ===================
    // Supported functions
    extern "efiapi" fn mock_supported_success(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        efi::Status::SUCCESS
    }

    extern "efiapi" fn mock_supported_failure(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        efi::Status::UNSUPPORTED
    }

    extern "efiapi" fn mock_supported_with_counter(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        SUPPORTED_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        efi::Status::SUCCESS
    }

    // Start functions
    extern "efiapi" fn mock_start_success(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        efi::Status::SUCCESS
    }

    extern "efiapi" fn mock_start_failure(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        efi::Status::DEVICE_ERROR
    }

    extern "efiapi" fn mock_start_with_counter(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _remaining_device_path: *mut efi::protocols::device_path::Protocol,
    ) -> efi::Status {
        START_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        efi::Status::SUCCESS
    }

    // Stop functions
    extern "efiapi" fn mock_stop_success(
        _this: *mut efi::protocols::driver_binding::Protocol,
        _controller_handle: efi::Handle,
        _num_children: usize,
        _child_handle_buffer: *mut efi::Handle,
    ) -> efi::Status {
        efi::Status::SUCCESS
    }

    // =================== MOCK PROTOCOL VERSION FUNCTIONS ===================
    extern "efiapi" fn mock_get_version_100(_this: *mut efi::protocols::driver_family_override::Protocol) -> u32 {
        100
    }

    extern "efiapi" fn mock_get_version_200(_this: *mut efi::protocols::driver_family_override::Protocol) -> u32 {
        200
    }

    // =================== HELPER FUNCTIONS ===================
    fn create_driver_binding(
        version: u32,
        handle: efi::Handle,
        supported_fn: extern "efiapi" fn(
            *mut efi::protocols::driver_binding::Protocol,
            efi::Handle,
            *mut efi::protocols::device_path::Protocol,
        ) -> efi::Status,
        start_fn: extern "efiapi" fn(
            *mut efi::protocols::driver_binding::Protocol,
            efi::Handle,
            *mut efi::protocols::device_path::Protocol,
        ) -> efi::Status,
        stop_fn: extern "efiapi" fn(
            *mut efi::protocols::driver_binding::Protocol,
            efi::Handle,
            usize,
            *mut efi::Handle,
        ) -> efi::Status,
    ) -> Box<efi::protocols::driver_binding::Protocol> {
        // Create a unique image handle by installing a protocol with arbitrary GUID
        // This is safer than arithmetic that could overflow
        let test_uuid = Uuid::from_str("12345678-1234-5678-9abc-def012345678").unwrap();
        let test_guid = efi::Guid::from_bytes(test_uuid.as_bytes());
        let image_handle = match PROTOCOL_DB.install_protocol_interface(
            None,
            test_guid,
            core::ptr::null_mut(), // Dummy protocol data for test
        ) {
            Ok((handle, _)) => handle,
            Err(_) => DXE_CORE_HANDLE, // Fallback to DXE_CORE_HANDLE
        };

        Box::new(efi::protocols::driver_binding::Protocol {
            version,
            supported: supported_fn,
            start: start_fn,
            stop: stop_fn,
            driver_binding_handle: handle,
            image_handle,
        })
    }

    fn create_default_driver_binding(
        version: u32,
        handle: efi::Handle,
    ) -> Box<efi::protocols::driver_binding::Protocol> {
        create_driver_binding(version, handle, mock_supported_success, mock_start_success, mock_stop_success)
    }

    fn create_vendor_defined_device_path(_vendor_data: u32) -> efi::protocols::device_path::Protocol {
        efi::protocols::device_path::Protocol {
            r#type: efi::protocols::device_path::TYPE_HARDWARE,
            sub_type: efi::protocols::device_path::Hardware::SUBTYPE_VENDOR,
            length: [20, 0],
        }
    }

    /// Installs a device path protocol on a handle and returns that handle.
    ///
    /// Used to create controller and child handles for the driver services tests. `marker` is an
    /// arbitrary non-null value stored as the (never dereferenced) protocol interface so handles are
    /// easy to tell apart while debugging.
    fn new_test_handle(marker: usize) -> efi::Handle {
        PROTOCOL_DB
            .install_protocol_interface(None, efi::protocols::device_path::PROTOCOL_GUID, marker as *mut c_void)
            .unwrap()
            .0
    }

    /// Installs a driver binding (using `stop_fn`) on a new driver handle, records that driver as
    /// managing `controller_handle` through a `BY_DRIVER` open of `protocol`, and registers every handle
    /// in `children` as a `BY_CHILD_CONTROLLER` child of that driver. Returns the new driver handle.
    ///
    /// `controller_handle` must already have `protocol` installed (a controller created with
    /// [`new_test_handle`] already has the device path protocol installed).
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let controller = new_test_handle(0x1111);
    /// let child = new_test_handle(0x3333);
    /// setup_driver_managing_controller(
    ///     controller,
    ///     efi::protocols::device_path::PROTOCOL_GUID,
    ///     mock_stop_success,
    ///     &[child],
    /// );
    /// ```
    fn setup_driver_managing_controller(
        controller_handle: efi::Handle,
        protocol: efi::Guid,
        stop_fn: extern "efiapi" fn(
            *mut efi::protocols::driver_binding::Protocol,
            efi::Handle,
            usize,
            *mut efi::Handle,
        ) -> efi::Status,
        children: &[efi::Handle],
    ) -> efi::Handle {
        let driver_handle = new_test_handle(0x2222);

        let binding = Box::new(efi::protocols::driver_binding::Protocol {
            version: 10,
            supported: mock_supported_success,
            start: mock_start_success,
            stop: stop_fn,
            driver_binding_handle: driver_handle,
            image_handle: DXE_CORE_HANDLE,
        });
        PROTOCOL_DB
            .install_protocol_interface(
                Some(driver_handle),
                efi::protocols::driver_binding::PROTOCOL_GUID,
                Box::into_raw(binding) as *mut core::ffi::c_void,
            )
            .unwrap();

        // Mark the driver as managing the controller.
        PROTOCOL_DB
            .add_protocol_usage(
                controller_handle,
                protocol,
                Some(driver_handle),
                Some(controller_handle),
                driver::OPEN_PROTOCOL_BY_DRIVER,
            )
            .unwrap();

        // Register each child controller created by the driver.
        for child in children {
            PROTOCOL_DB
                .add_protocol_usage(
                    controller_handle,
                    protocol,
                    Some(driver_handle),
                    Some(*child),
                    driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                )
                .unwrap();
        }

        driver_handle
    }

    // =================== TESTS ===================
    #[test]
    fn test_driver_services_null_interfaces() {
        with_locked_state(|| {
            let (handle, _) = PROTOCOL_DB
                .install_protocol_interface(None, efi::protocols::driver_binding::PROTOCOL_GUID, core::ptr::null_mut())
                .unwrap();
            for guid in [
                efi::protocols::platform_driver_override::PROTOCOL_GUID,
                efi::protocols::driver_family_override::PROTOCOL_GUID,
                efi::protocols::bus_specific_driver_override::PROTOCOL_GUID,
            ] {
                PROTOCOL_DB.install_protocol_interface(Some(handle), guid, core::ptr::null_mut()).unwrap();
            }
            assert!(get_bindings_for_handles(vec![handle]).is_empty());
            assert!(get_bindings_for_image_handles(vec![handle]).is_empty());
            assert!(get_all_driver_bindings().is_empty());
            assert!(get_platform_driver_override_bindings(handle).is_empty());
            assert!(get_family_override_bindings().is_empty());
            assert!(get_bus_specific_override_bindings(handle).is_empty());
        });
    }

    #[test]
    fn test_driver_services_null_security2_fails_closed() {
        with_locked_state(|| {
            let controller = new_test_handle(0x1111);
            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    patina::pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    core::ptr::null_mut(),
                )
                .unwrap();
            assert_eq!(authenticate_connect(controller, None, false), Err(EfiError::DeviceError));
        });
    }

    #[test]
    fn test_get_bindings_for_handles_empty() {
        with_locked_state(|| {
            let handles = vec![0x1 as efi::Handle, 0x2 as efi::Handle];
            let bindings = get_bindings_for_handles(handles);
            assert_eq!(bindings.len(), 0);
        });
    }

    #[test]
    fn test_get_bindings_for_handles_with_results() {
        with_locked_state(|| {
            // Create binding protocols
            let binding1 = create_default_driver_binding(10, 0x10 as efi::Handle);
            let binding1_ptr = Box::into_raw(binding1) as *mut core::ffi::c_void;

            let binding2 = create_default_driver_binding(20, 0x20 as efi::Handle);
            let binding2_ptr = Box::into_raw(binding2) as *mut core::ffi::c_void;

            // Create handles and install protocols
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(0x1 as efi::Handle),
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(0x2 as efi::Handle),
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2222 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Install driver binding protocols on the handles
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(0x1 as efi::Handle),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding1_ptr,
                )
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(0x2 as efi::Handle),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding2_ptr,
                )
                .unwrap();

            // Test the function
            let handles = vec![0x1 as efi::Handle, 0x2 as efi::Handle];
            let bindings = get_bindings_for_handles(handles);
            assert_eq!(bindings.len(), 2);

            // Verify the binding versions
            // SAFETY: The length of bindings is being verified above. This should guarantee
            // bindings contains at least two valid elements which are checked below.
            unsafe {
                assert_eq!((*bindings[0]).version, 10);
                assert_eq!((*bindings[1]).version, 20);
            }
        });
    }

    #[test]
    fn test_get_bindings_for_image_handles_expands_by_image_handle() {
        with_locked_state(|| {
            let image = new_test_handle(0x1000);
            let other_image = new_test_handle(0x1100);
            let install = |handle: efi::Handle, image_handle: efi::Handle| {
                let binding = Box::into_raw(Box::new(efi::protocols::driver_binding::Protocol {
                    version: 10,
                    supported: mock_supported_success,
                    start: mock_start_success,
                    stop: mock_stop_success,
                    driver_binding_handle: handle,
                    image_handle,
                }));
                PROTOCOL_DB
                    .install_protocol_interface(
                        Some(handle),
                        efi::protocols::driver_binding::PROTOCOL_GUID,
                        binding.cast::<core::ffi::c_void>(),
                    )
                    .unwrap();
                binding
            };
            let a_handle = new_test_handle(0x2000);
            let a = install(a_handle, image);
            let b = install(new_test_handle(0x2100), image);
            let c = install(new_test_handle(0x2200), other_image);

            assert_eq!(get_bindings_for_image_handles(vec![image]), vec![a, b]);
            assert_eq!(get_bindings_for_image_handles(vec![other_image]), vec![c]);
            // A binding named by its own handle and again through its image handle is returned once.
            assert_eq!(get_bindings_for_image_handles(vec![a_handle, image]), vec![a, b]);
            assert!(get_bindings_for_image_handles(vec![0x9999 as efi::Handle]).is_empty());
        });
    }

    #[test]
    fn test_get_platform_driver_override_bindings_no_drivers() {
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);

            // Mock platform driver override protocol that returns no drivers
            #[repr(C)]
            struct MockPlatformDriverOverrideProtocol {
                get_driver: fn(
                    this: *mut u8,
                    controller_handle: efi::Handle,
                    driver_image_handle: *mut efi::Handle,
                ) -> efi::Status,
            }

            let platform_override = Box::new(MockPlatformDriverOverrideProtocol {
                get_driver: |_this, _controller_handle, _driver_image_handle| {
                    CALL_COUNT.fetch_add(1, Ordering::SeqCst);
                    // Always return failure - no override drivers
                    efi::Status::NOT_FOUND
                },
            });
            let platform_override_ptr = Box::into_raw(platform_override) as *mut core::ffi::c_void;

            // Install the platform driver override protocol
            let (_, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::platform_driver_override::PROTOCOL_GUID,
                    platform_override_ptr,
                )
                .unwrap();

            // Create controller handle
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2000 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Reset call counter
            CALL_COUNT.store(0, Ordering::SeqCst);

            // Test the function
            let bindings = get_platform_driver_override_bindings(controller_handle);

            // Verify results
            assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1, "Should call get_driver once and break on failure");
            assert_eq!(bindings.len(), 0, "Should return empty vector when no drivers available");
        });
    }

    #[test]
    fn test_authenticate_connect_no_device_path() {
        with_locked_state(|| {
            // Create a controller handle without a device path protocol
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::simple_text_output::PROTOCOL_GUID, // Any protocol except device_path
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Call authenticate_connect - should succeed gracefully since no device path exists
            let result = authenticate_connect(controller_handle, None, false);

            assert!(result.is_ok(), "authenticate_connect should succeed when no device path is present");
        });
    }

    #[test]
    fn test_authenticate_connect_with_security2_protocol() {
        with_locked_state(|| {
            use std::sync::atomic::{AtomicBool, Ordering};

            // Track whether security2 was called
            static SECURITY2_CALLED: AtomicBool = AtomicBool::new(false);

            // Mock file_authentication function with proper UEFI calling convention
            extern "efiapi" fn mock_file_authentication(
                _this: *mut u8,
                _device_path: *mut u8,
                _file_buffer: *mut u8,
                _file_size: usize,
                _boot_policy: bool,
            ) -> efi::Status {
                SECURITY2_CALLED.store(true, Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            // Create a mock Security2 protocol that uses the extern function
            #[repr(C)]
            struct MockSecurity2Protocol {
                file_authentication: extern "efiapi" fn(
                    this: *mut u8,
                    device_path: *mut u8,
                    file_buffer: *mut u8,
                    file_size: usize,
                    boot_policy: bool,
                ) -> efi::Status,
            }

            let security2 = Box::new(MockSecurity2Protocol { file_authentication: mock_file_authentication });
            let security2_ptr = Box::into_raw(security2) as *mut core::ffi::c_void;

            // Install the security2 protocol in the protocol database
            let (_, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    patina::pi::protocol::security2::PROTOCOL_GUID.into_inner(),
                    security2_ptr,
                )
                .unwrap();

            // Create a proper END device path that should be safe to process
            let device_path = Box::new(efi::protocols::device_path::Protocol {
                r#type: efi::protocols::device_path::TYPE_END,
                sub_type: efi::protocols::device_path::End::SUBTYPE_ENTIRE,
                length: [4, 0],
            });
            let device_path_ptr = Box::into_raw(device_path) as *mut core::ffi::c_void;

            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(None, efi::protocols::device_path::PROTOCOL_GUID, device_path_ptr)
                .unwrap();

            // Reset the flag
            SECURITY2_CALLED.store(false, Ordering::SeqCst);

            // Call authenticate_connect
            let result = authenticate_connect(controller_handle, None, false);

            assert!(result.is_ok(), "authenticate_connect should succeed");

            // Verify that security2.file_authentication was actually called
            assert!(SECURITY2_CALLED.load(Ordering::SeqCst), "security2.file_authentication should have been called");
        });
    }

    #[test]
    fn test_authenticate_connect_with_borrowed_remaining_path() {
        use patina::pi::protocol::security2::{PROTOCOL_GUID, Security2Protocol};
        use std::sync::Mutex;

        static EXPECTED: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        static CALLS: AtomicUsize = AtomicUsize::new(0);

        extern "efiapi" fn authenticate(
            _this: *mut Security2Protocol,
            file: *mut efi::protocols::device_path::Protocol,
            buffer: *mut core::ffi::c_void,
            size: usize,
            boot_policy: bool,
        ) -> efi::Status {
            // SAFETY: authenticate_connect retains its owned path until this callback returns.
            let path = unsafe { DevicePath::try_from_ptr(file.cast::<u8>()) }.unwrap();
            assert_eq!(path.as_bytes(), EXPECTED.lock().unwrap().as_slice());
            assert!(buffer.is_null());
            assert_eq!(size, 0);
            assert!(!boot_policy);
            CALLS.fetch_add(1, Ordering::SeqCst);
            efi::Status::SUCCESS
        }

        with_locked_state(|| {
            let controller_bytes = patina::devpath!("PciRoot(0)");
            let controller_path = DevicePath::try_from_bytes(&controller_bytes).unwrap();
            let controller_ptr = controller_bytes.as_ptr().cast_mut().cast();
            let path_guid = efi::protocols::device_path::PROTOCOL_GUID;
            let (controller, _) = PROTOCOL_DB.install_protocol_interface(None, path_guid, controller_ptr).unwrap();
            let mut security2 = Security2Protocol { file_authentication: authenticate };
            let security2_ptr = core::ptr::from_mut(&mut security2).cast();
            let (security_handle, _) =
                PROTOCOL_DB.install_protocol_interface(None, PROTOCOL_GUID.into_inner(), security2_ptr).unwrap();
            let remaining_bytes = patina::devpath!("Pci(1,0)");
            let remaining_path = DevicePath::try_from_bytes(&remaining_bytes).unwrap();

            for (remaining, recursive) in [(None, false), (Some(remaining_path), false), (Some(remaining_path), true)] {
                let mut expected = DevicePathBuf::from(controller_path);
                if !recursive && let Some(remaining) = remaining {
                    expected.append_device_path(remaining).unwrap();
                }
                *EXPECTED.lock().unwrap() = expected.as_bytes().to_vec();
                CALLS.store(0, Ordering::SeqCst);
                assert_eq!(authenticate_connect(controller, remaining, recursive), Ok(()));
                assert_eq!(CALLS.load(Ordering::SeqCst), 1);
            }
            PROTOCOL_DB
                .uninstall_protocol_interface(security_handle, PROTOCOL_GUID.into_inner(), security2_ptr)
                .unwrap();
            PROTOCOL_DB.uninstall_protocol_interface(controller, path_guid, controller_ptr).unwrap();
        });
    }

    #[test]
    fn test_get_family_override_bindings() {
        with_locked_state(|| {
            // Create driver binding protocols
            let binding1 = create_default_driver_binding(10, 0x10 as efi::Handle);
            let binding1_ptr = Box::into_raw(binding1) as *mut core::ffi::c_void;

            let binding2 = create_default_driver_binding(20, 0x20 as efi::Handle);
            let binding2_ptr = Box::into_raw(binding2) as *mut core::ffi::c_void;

            let binding3 = create_default_driver_binding(30, 0x30 as efi::Handle);
            let binding3_ptr = Box::into_raw(binding3) as *mut core::ffi::c_void;

            // Create handle objects and install driver binding protocols
            let handle1 = 0x1 as efi::Handle;
            let handle2 = 0x2 as efi::Handle;
            let handle3 = 0x3 as efi::Handle;

            PROTOCOL_DB
                .install_protocol_interface(Some(handle1), efi::protocols::driver_binding::PROTOCOL_GUID, binding1_ptr)
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(Some(handle2), efi::protocols::driver_binding::PROTOCOL_GUID, binding2_ptr)
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(Some(handle3), efi::protocols::driver_binding::PROTOCOL_GUID, binding3_ptr)
                .unwrap();

            // Create family override protocols with different versions
            let family_override1 =
                Box::new(efi::protocols::driver_family_override::Protocol { get_version: mock_get_version_100 });
            let family_override1_ptr = Box::into_raw(family_override1) as *mut core::ffi::c_void;

            let family_override2 =
                Box::new(efi::protocols::driver_family_override::Protocol { get_version: mock_get_version_200 });
            let family_override2_ptr = Box::into_raw(family_override2) as *mut core::ffi::c_void;

            // Only install family override protocol on handles 1 and 2
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(handle1),
                    efi::protocols::driver_family_override::PROTOCOL_GUID,
                    family_override1_ptr,
                )
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(handle2),
                    efi::protocols::driver_family_override::PROTOCOL_GUID,
                    family_override2_ptr,
                )
                .unwrap();

            // Test the function
            let bindings = get_family_override_bindings();

            // Should return 2 bindings sorted by family override version (highest first)
            assert_eq!(bindings.len(), 2);

            // First binding should be from handle2 (version 200)
            // Second binding should be from handle1 (version 100)
            // SAFETY: The length of bindings is being verified above. This should guarantee
            // bindings contains at least two valid elements which are checked below.
            unsafe {
                assert_eq!((*bindings[0]).version, 20); // handle2's binding version
                assert_eq!((*bindings[1]).version, 10); // handle1's binding version
            }

            // Handle3 should not be included as it doesn't have the family override protocol
        });
    }

    #[test]
    fn test_get_all_driver_bindings() {
        with_locked_state(|| {
            // Create driver binding protocols with different versions
            let binding1 = create_default_driver_binding(10, 0x10 as efi::Handle);
            let binding1_ptr = Box::into_raw(binding1) as *mut core::ffi::c_void;

            let binding2 = create_default_driver_binding(30, 0x20 as efi::Handle);
            let binding2_ptr = Box::into_raw(binding2) as *mut core::ffi::c_void;

            let binding3 = create_default_driver_binding(20, 0x30 as efi::Handle);
            let binding3_ptr = Box::into_raw(binding3) as *mut core::ffi::c_void;

            // Create handle objects
            let handle1 = 0x1 as efi::Handle;
            let handle2 = 0x2 as efi::Handle;
            let handle3 = 0x3 as efi::Handle;

            // Install driver binding protocols on the handles
            PROTOCOL_DB
                .install_protocol_interface(Some(handle1), efi::protocols::driver_binding::PROTOCOL_GUID, binding1_ptr)
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(Some(handle2), efi::protocols::driver_binding::PROTOCOL_GUID, binding2_ptr)
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(Some(handle3), efi::protocols::driver_binding::PROTOCOL_GUID, binding3_ptr)
                .unwrap();

            // Call the function we're testing
            let bindings = get_all_driver_bindings();

            // Should return all 3 bindings sorted by version (highest first)
            assert_eq!(bindings.len(), 3);

            // Verify the correct order by version (descending)
            // SAFETY: The length of bindings is being verified above. This should guarantee
            // bindings contains at least three valid elements which are checked below.
            unsafe {
                assert_eq!((*bindings[0]).version, 30); // handle2's binding - highest version
                assert_eq!((*bindings[1]).version, 20); // handle3's binding - middle version
                assert_eq!((*bindings[2]).version, 10); // handle1's binding - lowest version
            }

            // Test with no driver bindings installed
            // First, uninstall all the protocols
            PROTOCOL_DB
                .uninstall_protocol_interface(handle1, efi::protocols::driver_binding::PROTOCOL_GUID, binding1_ptr)
                .unwrap();
            PROTOCOL_DB
                .uninstall_protocol_interface(handle2, efi::protocols::driver_binding::PROTOCOL_GUID, binding2_ptr)
                .unwrap();
            PROTOCOL_DB
                .uninstall_protocol_interface(handle3, efi::protocols::driver_binding::PROTOCOL_GUID, binding3_ptr)
                .unwrap();

            // Now test with empty DB
            let empty_bindings = get_all_driver_bindings();
            assert_eq!(empty_bindings.len(), 0);
        });
    }

    #[test]
    fn test_core_connect_single_controller() {
        with_locked_state(|| {
            // Reset counters
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Initialize the handles in the protocol database
            // Controller protocol
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Driver protocols
            let (driver_handle1, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1010 as *mut core::ffi::c_void,
                )
                .unwrap();

            let (driver_handle2, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2020 as *mut core::ffi::c_void,
                )
                .unwrap();

            let (driver_handle3, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x3030 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Create three driver binding protocols with different behaviors
            let binding1 = create_driver_binding(
                10,
                driver_handle1,
                mock_supported_with_counter,
                mock_start_with_counter,
                mock_stop_success,
            );
            let binding1_ptr = Box::into_raw(binding1) as *mut core::ffi::c_void;

            let binding2 = create_driver_binding(
                20,
                driver_handle2,
                mock_supported_failure, // This one will fail Supported()
                mock_start_success,
                mock_stop_success,
            );
            let binding2_ptr = Box::into_raw(binding2) as *mut core::ffi::c_void;

            let binding3 = create_driver_binding(
                30,
                driver_handle3,
                mock_supported_success,
                mock_start_failure, // This one will fail Start()
                mock_stop_success,
            );
            let binding3_ptr = Box::into_raw(binding3) as *mut core::ffi::c_void;

            // Install driver binding protocols on their handles
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle1),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding1_ptr,
                )
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle2),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding2_ptr,
                )
                .unwrap();

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle3),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding3_ptr,
                )
                .unwrap();

            let result = core_connect_single_controller(
                controller_handle,
                vec![driver_handle1, driver_handle3], // Include only binding1 and binding3
                None,
            );

            assert!(result.is_ok());

            // Verify the right number of calls were made
            assert_eq!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst), 1); // binding1 only
            assert_eq!(START_CALL_COUNT.load(Ordering::SeqCst), 1); // binding1 only

            // Reset counters for next test
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Test connection with an END device path
            let end_path = DevicePath::try_from_bytes(&[0x7f, 0xff, 4, 0]).unwrap();
            let result = core_connect_single_controller(controller_handle, vec![driver_handle1], Some(end_path));

            // Should succeed because this is an END device path
            assert!(result.is_ok());

            // Reset counters for next test
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Test connection where no drivers match
            let _result = core_connect_single_controller(
                controller_handle,
                vec![driver_handle2], // Only the one that fails Supported()
                None,
            );

            // Verify that support was checked but start was not called
            assert_eq!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst), 1); // Since we're using mock_supported_failure
            assert_eq!(START_CALL_COUNT.load(Ordering::SeqCst), 1); // Start should never be called
        });
    }

    #[test]
    fn test_core_connect_single_controller_restarts_search_after_start() {
        use std::sync::Mutex;

        // Records ('S', version) for Supported() and ('B', version) for Start(), in call order.
        static EVENTS: Mutex<Vec<(char, u32)>> = Mutex::new(Vec::new());

        // The highest version driver (30) only supports the controller once the version 20 driver has started.
        extern "efiapi" fn supported(
            this: *mut efi::protocols::driver_binding::Protocol,
            _controller_handle: efi::Handle,
            _remaining_device_path: *mut efi::protocols::device_path::Protocol,
        ) -> efi::Status {
            // SAFETY: `this` is a binding installed by this test that stays allocated.
            let version = unsafe { (*this).version };
            let mut events = EVENTS.lock().unwrap();
            events.push(('S', version));
            match version {
                20 => efi::Status::SUCCESS,
                30 if events.contains(&('B', 20)) => efi::Status::SUCCESS,
                _ => efi::Status::UNSUPPORTED,
            }
        }

        extern "efiapi" fn start(
            this: *mut efi::protocols::driver_binding::Protocol,
            _controller_handle: efi::Handle,
            _remaining_device_path: *mut efi::protocols::device_path::Protocol,
        ) -> efi::Status {
            // SAFETY: `this` is a binding installed by this test that stays allocated.
            EVENTS.lock().unwrap().push(('B', unsafe { (*this).version }));
            efi::Status::SUCCESS
        }

        with_locked_state(|| {
            EVENTS.lock().unwrap().clear();
            let controller = new_test_handle(0x1111);
            for version in [30, 20, 10] {
                let driver = new_test_handle(0x2222);
                let binding = Box::leak(create_driver_binding(version, driver, supported, start, mock_stop_success));
                PROTOCOL_DB
                    .install_protocol_interface(
                        Some(driver),
                        efi::protocols::driver_binding::PROTOCOL_GUID,
                        core::ptr::from_mut(binding).cast(),
                    )
                    .unwrap();
            }

            assert_eq!(core_connect_single_controller(controller, Vec::new(), None), Ok(()));

            // After version 20 starts, the search restarts at version 30 before version 10 is tried.
            assert_eq!(*EVENTS.lock().unwrap(), [('S', 30), ('S', 20), ('B', 20), ('S', 30), ('B', 30), ('S', 10)]);
        });
    }

    #[test]
    fn test_core_connect_controller() {
        with_locked_state(|| {
            // Initialize test handles and protocols
            // Controller handle
            let controller_path = [0x7fu8, 0xff, 4, 0];
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    controller_path.as_ptr().cast_mut().cast(),
                )
                .unwrap();

            // Driver handle
            let (driver_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2222 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Create and install a driver binding protocol
            let binding = create_driver_binding(
                10,
                driver_handle,
                mock_supported_with_counter,
                mock_start_with_counter,
                mock_stop_success,
            );
            let binding_ptr = Box::into_raw(binding) as *mut core::ffi::c_void;

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding_ptr,
                )
                .unwrap();

            // Reset counters
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Test 1: Basic connection (non-recursive)
            // SAFETY: Both controller_handle and driver_handle are required to be valid. Both are
            // set via an .unwrap() call from an .install_protocol_interface() call. These calls
            // would panic if an error was returned.
            unsafe {
                let result = core_connect_controller(
                    controller_handle,
                    vec![driver_handle],
                    None,
                    false, // non-recursive
                );

                assert!(result.is_ok());
                assert_eq!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst), 1);
                assert_eq!(START_CALL_COUNT.load(Ordering::SeqCst), 1);
            }

            // Reset counters
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Test 2: Create a child handle to test recursive behavior
            let child_path = [0x7fu8, 0xff, 4, 0];
            let (child_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    child_path.as_ptr().cast_mut().cast(),
                )
                .unwrap();

            // Make child_handle a child of controller_handle
            PROTOCOL_DB
                .add_protocol_usage(
                    controller_handle,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    Some(driver_handle),
                    Some(child_handle),
                    driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                )
                .unwrap();

            // Test recursive connection
            // SAFETY: Both controller_handle and driver_handle are required to be valid. Both are
            // set via an .unwrap() call from an .install_protocol_interface() call. These calls
            // would panic if an error was returned.
            unsafe {
                let result = core_connect_controller(
                    controller_handle,
                    vec![driver_handle],
                    None,
                    true, // recursive
                );

                assert!(result.is_ok());
                // Should have at least two calls (one for parent, one for child)
                assert!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst) >= 1);
                assert!(START_CALL_COUNT.load(Ordering::SeqCst) >= 1);
            }

            // Test 3: Test with remaining device path
            let end_path = DevicePath::try_from_bytes(&[0x7f, 0xff, 4, 0]).unwrap();

            // Reset counters
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // SAFETY: the installed driver binding remains live throughout the call, and the remaining
            // path borrows a valid byte buffer.
            unsafe {
                let result = core_connect_controller(
                    controller_handle,
                    vec![driver_handle],
                    Some(end_path),
                    false, // non-recursive
                );

                assert!(result.is_ok());
            }
        });
    }

    #[test]
    fn test_connect_controller() {
        with_locked_state(|| {
            // Initialize test handles and protocols
            let controller_path = [0x7fu8, 0xff, 4, 0];
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    controller_path.as_ptr().cast_mut().cast(),
                )
                .unwrap();

            let (driver_handle1, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x2222 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Create and install a driver binding protocol
            let binding = create_driver_binding(
                10,
                driver_handle1,
                mock_supported_with_counter,
                mock_start_with_counter,
                mock_stop_success,
            );
            let binding_ptr = Box::into_raw(binding) as *mut core::ffi::c_void;

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle1),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding_ptr,
                )
                .unwrap();

            // Reset counters
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // Test 1: Call with single driver handle
            let mut driver_handles = vec![driver_handle1, core::ptr::null_mut()];
            // SAFETY: controller_handle is a valid handle installed above. driver_handles is a
            // null-terminated array of valid image handles. Remaining device path is null.
            let status = unsafe {
                connect_controller(
                    controller_handle,
                    driver_handles.as_mut_ptr(),
                    core::ptr::null_mut(), // No remaining device path
                    efi::Boolean::FALSE,
                )
            };

            assert_eq!(status, efi::Status::SUCCESS);
            assert_eq!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst), 1);
            assert_eq!(START_CALL_COUNT.load(Ordering::SeqCst), 1);

            // Test 2: Call with null driver handle (should use all drivers)
            SUPPORTED_CALL_COUNT.store(0, Ordering::SeqCst);
            START_CALL_COUNT.store(0, Ordering::SeqCst);

            // SAFETY: controller_handle is a valid handle installed above. Both driver image
            // handle and remaining device path are null, which are valid inputs.
            let status = unsafe {
                connect_controller(
                    controller_handle,
                    core::ptr::null_mut(), // Null driver handle array
                    core::ptr::null_mut(), // No remaining device path
                    efi::Boolean::FALSE,
                )
            };

            assert_eq!(status, efi::Status::SUCCESS);
            // At least one support call should have happened
            assert!(SUPPORTED_CALL_COUNT.load(Ordering::SeqCst) >= 1);
        });
    }

    #[test]
    fn test_connect_controller_preserves_remaining_path_pointer() {
        static EXPECTED_PATH: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);

        extern "efiapi" fn record_path(
            _this: *mut efi::protocols::driver_binding::Protocol,
            _controller: efi::Handle,
            remaining: *mut efi::protocols::device_path::Protocol,
        ) -> efi::Status {
            assert_eq!(remaining as usize, EXPECTED_PATH.load(Ordering::SeqCst));
            CALLS.fetch_add(1, Ordering::SeqCst);
            efi::Status::SUCCESS
        }

        with_locked_state(|| {
            let end = [0x7f, 0xff, 4, 0];
            let (controller, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    end.as_ptr().cast_mut().cast(),
                )
                .unwrap();
            let (driver, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::simple_text_output::PROTOCOL_GUID,
                    core::ptr::null_mut(),
                )
                .unwrap();
            let mut binding = create_driver_binding(10, driver, record_path, record_path, mock_stop_success);
            let binding_ptr = core::ptr::from_mut(&mut *binding).cast();
            let binding_guid = efi::protocols::driver_binding::PROTOCOL_GUID;
            PROTOCOL_DB.install_protocol_interface(Some(driver), binding_guid, binding_ptr).unwrap();
            let mut driver_images = [driver, core::ptr::null_mut()];
            let child = patina::devpath!("Pci(1,0)");
            let end_path = DevicePath::try_from_bytes(&end).unwrap();
            let child_path = DevicePath::try_from_bytes(&child).unwrap();

            for path in [None, Some(end_path), Some(child_path)] {
                let raw_path = path.map_or(core::ptr::null_mut(), |path| path.as_bytes().as_ptr().cast_mut().cast());
                EXPECTED_PATH.store(raw_path as usize, Ordering::SeqCst);
                CALLS.store(0, Ordering::SeqCst);
                // SAFETY: the binding, installed controller path, remaining path and terminated driver list
                // stay live and unchanged throughout each connection.
                let status = unsafe {
                    connect_controller(controller, driver_images.as_mut_ptr(), raw_path, efi::Boolean::FALSE)
                };
                assert_eq!(status, efi::Status::SUCCESS);
                assert_eq!(CALLS.load(Ordering::SeqCst), 2);
            }
            PROTOCOL_DB.uninstall_protocol_interface(driver, binding_guid, binding_ptr).unwrap();
        });
    }

    #[test]
    fn test_connect_controller_rejects_malformed_remaining_path() {
        with_locked_state(|| {
            let controller_path = [0x7f, 0xff, 4, 0];
            let (controller, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    controller_path.as_ptr().cast_mut().cast(),
                )
                .unwrap();
            let mut path = [efi::protocols::device_path::TYPE_END, 0xff, 3, 0];
            // SAFETY: the malformed EndEntire header is readable and rejected before advancing the pointer.
            // The installed controller path is live, and no driver list is supplied.
            let status = unsafe {
                connect_controller(controller, core::ptr::null_mut(), path.as_mut_ptr().cast(), efi::Boolean::FALSE)
            };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        });
    }

    #[test]
    fn test_core_disconnect_controller() {
        with_locked_state(|| {
            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;
            let (handle1, _) = PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            // Test single driver managing controller
            {
                // Create controller handle with VendorDefined device path
                let controller_device_path = Box::new(create_vendor_defined_device_path(0x1111));
                let controller_device_path_ptr = Box::into_raw(controller_device_path) as *mut core::ffi::c_void;
                let (controller_handle, _) = PROTOCOL_DB
                    .install_protocol_interface(
                        None,
                        efi::protocols::device_path::PROTOCOL_GUID,
                        controller_device_path_ptr,
                    )
                    .unwrap();

                // Create driver handle with VendorDefined device path
                let driver_device_path = Box::new(create_vendor_defined_device_path(0x2222));
                let driver_device_path_ptr = Box::into_raw(driver_device_path) as *mut core::ffi::c_void;
                let (driver_handle, _) = PROTOCOL_DB
                    .install_protocol_interface(
                        None,
                        efi::protocols::device_path::PROTOCOL_GUID,
                        driver_device_path_ptr,
                    )
                    .unwrap();

                // Create and install driver binding protocol
                let binding = create_driver_binding(
                    10,
                    driver_handle,
                    mock_supported_success,
                    mock_start_success,
                    mock_stop_success,
                );
                let binding_ptr = Box::into_raw(binding) as *mut core::ffi::c_void;

                PROTOCOL_DB
                    .install_protocol_interface(
                        Some(driver_handle),
                        efi::protocols::driver_binding::PROTOCOL_GUID,
                        binding_ptr,
                    )
                    .unwrap();

                // Simulate driver managing controller by adding protocol usage
                PROTOCOL_DB
                    .add_protocol_usage(
                        controller_handle,
                        efi::protocols::device_path::PROTOCOL_GUID,
                        Some(driver_handle),
                        Some(handle1),
                        driver::OPEN_PROTOCOL_BY_DRIVER,
                    )
                    .unwrap();

                // Test disconnect without specifying driver or child
                // SAFETY: no concurrent driver unload can occur in this single-threaded test,
                // so driver bindings remain valid for the duration of the call.
                let result = unsafe { core_disconnect_controller(controller_handle, None, None) };
                assert!(result.is_ok(), "Should successfully disconnect all drivers");
            }
        });
    }

    #[test]
    fn test_core_disconnect_controller_with_child_handles() {
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            // Track calls to the stop function and parameters
            static STOP_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
            static LAST_CHILD_COUNT: AtomicUsize = AtomicUsize::new(0);

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;
            let (handle1, _) = PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            // Mock stop function that tracks calls and child count
            extern "efiapi" fn mock_stop_with_tracking(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                STOP_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
                LAST_CHILD_COUNT.store(num_children, Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            // Create controller handle with VendorDefined device path
            let controller_device_path = Box::new(create_vendor_defined_device_path(0x1111));
            let controller_device_path_ptr = Box::into_raw(controller_device_path) as *mut core::ffi::c_void;
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    controller_device_path_ptr,
                )
                .unwrap();

            // Create driver handle with VendorDefined device path
            let driver_device_path = Box::new(create_vendor_defined_device_path(0x2222));
            let driver_device_path_ptr = Box::into_raw(driver_device_path) as *mut core::ffi::c_void;
            let (driver_handle, _) = PROTOCOL_DB
                .install_protocol_interface(None, efi::protocols::device_path::PROTOCOL_GUID, driver_device_path_ptr)
                .unwrap();

            // Create child handle with VendorDefined device path
            let child_device_path = Box::new(create_vendor_defined_device_path(0x3333));
            let child_device_path_ptr = Box::into_raw(child_device_path) as *mut core::ffi::c_void;
            let (child_handle, _) = PROTOCOL_DB
                .install_protocol_interface(None, efi::protocols::device_path::PROTOCOL_GUID, child_device_path_ptr)
                .unwrap();

            // Create driver binding protocol
            let binding = Box::new(efi::protocols::driver_binding::Protocol {
                version: 10,
                supported: mock_supported_success,
                start: mock_start_success,
                stop: mock_stop_with_tracking,
                driver_binding_handle: driver_handle,
                image_handle: DXE_CORE_HANDLE,
            });
            let binding_ptr = Box::into_raw(binding) as *mut core::ffi::c_void;

            // Install driver binding protocol
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver_handle),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    binding_ptr,
                )
                .unwrap();

            // Simulate driver managing controller - add BY_DRIVER usage
            PROTOCOL_DB
                .add_protocol_usage(
                    controller_handle,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    Some(driver_handle),
                    Some(handle1),
                    driver::OPEN_PROTOCOL_BY_DRIVER,
                )
                .unwrap();

            // Simulate child controller managed by this driver - add BY_CHILD_CONTROLLER usage
            PROTOCOL_DB
                .add_protocol_usage(
                    controller_handle,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    Some(driver_handle),
                    Some(child_handle), // child handle for BY_CHILD_CONTROLLER
                    driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                )
                .unwrap();

            // Reset counters
            STOP_CALL_COUNT.store(0, Ordering::SeqCst);
            LAST_CHILD_COUNT.store(999, Ordering::SeqCst); // Set to invalid value to detect changes

            // Test disconnect - should call stop function
            // SAFETY: no concurrent driver unload can occur in this single-threaded test,
            // so driver bindings remain valid for the duration of the call.
            let result = unsafe { core_disconnect_controller(controller_handle, None, None) };
            assert!(result.is_ok(), "disconnect should succeed");

            // Verify stop was called at least once
            let call_count = STOP_CALL_COUNT.load(Ordering::SeqCst);
            assert!(call_count > 0, "stop should be called at least once, but was called {call_count} times");

            // Just verify that the function executed the child handling logic
            // The exact behavior depends on the protocol database implementation
            println!("Stop called {} times, last child count: {}", call_count, LAST_CHILD_COUNT.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn test_core_disconnect_controller_specific_child_only_child() {
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static DRIVER_STOP_CALLED: AtomicUsize = AtomicUsize::new(0); // Track full driver stops (num_children == 0)

            extern "efiapi" fn mock_stop_tracking(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                if num_children == 0 {
                    DRIVER_STOP_CALLED.fetch_add(1, Ordering::SeqCst);
                }
                efi::Status::SUCCESS
            }

            let controller_handle = new_test_handle(0x1111);
            let child_handle = new_test_handle(0x3333);

            // A single driver manages the controller with exactly one child.
            setup_driver_managing_controller(
                controller_handle,
                efi::protocols::device_path::PROTOCOL_GUID,
                mock_stop_tracking,
                &[child_handle],
            );

            DRIVER_STOP_CALLED.store(0, Ordering::SeqCst);

            // Disconnecting the only child fully disconnects the driver, because after filtering to
            // the requested child, total_children (1) == child_handles.len() (1).
            // SAFETY: No concurrent driver unload occurs in this single-threaded test. The
            // driver binding remains valid for the duration of the call.
            let result = unsafe { core_disconnect_controller(controller_handle, None, Some(child_handle)) };
            assert!(result.is_ok(), "disconnect should succeed");

            // Because the specified child was the only child, the driver is fully stopped
            // (Stop() is called with zero children).
            assert!(
                DRIVER_STOP_CALLED.load(Ordering::SeqCst) > 0,
                "Driver should be fully stopped when specified child is the only child"
            );
        });
    }

    #[test]
    fn test_core_disconnect_controller_invalid_driver_binding_is_invalid_parameter() {
        with_locked_state(|| {
            let controller = new_test_handle(0x1111);
            for null_binding in [false, true] {
                let driver = new_test_handle(0x2222);
                if null_binding {
                    PROTOCOL_DB
                        .install_protocol_interface(
                            Some(driver),
                            efi::protocols::driver_binding::PROTOCOL_GUID,
                            core::ptr::null_mut(),
                        )
                        .unwrap();
                }

                // SAFETY: Neither handle has a usable driver binding, so no driver callback can run.
                let result = unsafe { core_disconnect_controller(controller, Some(driver), None) };
                assert_eq!(result, Err(EfiError::InvalidParameter), "null_binding: {null_binding}");

                // SAFETY: The raw entry point validates the same handles before invoking any callback.
                let status = unsafe { disconnect_controller(controller, driver, core::ptr::null_mut()) };
                assert_eq!(status, efi::Status::INVALID_PARAMETER, "null_binding: {null_binding}");
            }
        });
    }

    #[test]
    fn test_core_disconnect_controller_non_managing_driver_succeeds() {
        with_locked_state(|| {
            let controller = new_test_handle(0x1111);
            let driver = new_test_handle(0x2222);
            let mut binding = create_default_driver_binding(10, driver);
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(driver),
                    efi::protocols::driver_binding::PROTOCOL_GUID,
                    core::ptr::from_mut(binding.as_mut()).cast(),
                )
                .unwrap();

            // SAFETY: The driver binding remains allocated throughout the call.
            let result = unsafe { core_disconnect_controller(controller, Some(driver), None) };
            assert_eq!(result, Ok(()));
        });
    }

    #[test]
    fn test_core_disconnect_controller_returns_stop_failure_status() {
        extern "efiapi" fn mock_stop_device_error(
            _this: *mut efi::protocols::driver_binding::Protocol,
            _controller_handle: efi::Handle,
            _num_children: usize,
            _child_handle_buffer: *mut efi::Handle,
        ) -> efi::Status {
            efi::Status::DEVICE_ERROR
        }

        with_locked_state(|| {
            let controller = new_test_handle(0x1111);
            setup_driver_managing_controller(
                controller,
                efi::protocols::device_path::PROTOCOL_GUID,
                mock_stop_device_error,
                &[],
            );

            // SAFETY: The driver binding installed above remains allocated throughout the call.
            let result = unsafe { core_disconnect_controller(controller, None, None) };
            assert_eq!(result, Err(EfiError::DeviceError));
        });
    }

    #[test]
    fn test_core_disconnect_controller_invalid_driver_handle() {
        with_locked_state(|| {
            // Create a valid controller handle
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Use an invalid driver handle (not in protocol database)
            let invalid_driver_handle = 0x9999 as efi::Handle;

            // Test disconnect with invalid driver handle
            // SAFETY: no concurrent driver unload occurs in this single-threaded test; the
            // invalid handle is rejected by core_disconnect_controller's internal validation.
            let result = unsafe {
                core_disconnect_controller(
                    controller_handle,
                    Some(invalid_driver_handle), // Invalid driver handle
                    None,
                )
            };

            // Should fail with InvalidParameter due to driver handle validation
            assert!(result.is_err(), "Should fail with invalid driver handle");
            if let Err(error) = result {
                assert_eq!(
                    error,
                    EfiError::InvalidParameter,
                    "Should return InvalidParameter for invalid driver handle"
                );
            }
        });
    }

    #[test]
    fn test_disconnect_specific_child_not_managed_by_driver() {
        // Verifies that when a specific child handle is requested but not managed by
        // any driver, the driver is skipped and NotFound is returned.
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static STOP_CALLS: AtomicUsize = AtomicUsize::new(0);

            extern "efiapi" fn mock_stop_tracking(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                _num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                STOP_CALLS.fetch_add(1, Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            let controller_handle = new_test_handle(0x1111);
            let managed_child_handle = new_test_handle(0x3333);
            let unmanaged_child_handle = new_test_handle(0x4444);

            // The driver manages the controller and owns only `managed_child_handle`.
            setup_driver_managing_controller(
                controller_handle,
                efi::protocols::device_path::PROTOCOL_GUID,
                mock_stop_tracking,
                &[managed_child_handle],
            );

            STOP_CALLS.store(0, Ordering::SeqCst);

            // Attempt to disconnect a child the driver does not own.
            // SAFETY: No concurrent driver unload occurs in this single-threaded test. The
            // driver binding remains valid for the duration of the call.
            let result = unsafe { core_disconnect_controller(controller_handle, None, Some(unmanaged_child_handle)) };
            assert_eq!(
                result,
                Err(EfiError::NotFound),
                "disconnect should fail when child is not managed by any driver"
            );

            // The driver's stop function must not be called since the child wasn't found.
            assert_eq!(
                STOP_CALLS.load(Ordering::SeqCst),
                0,
                "Driver stop should not be called when specified child is not managed by driver"
            );
        });
    }

    #[test]
    fn test_disconnect_specific_child_among_multiple_children() {
        // Checks that when a specific child is requested and the driver has multiple children,
        // only that specific child is disconnected (not the entire driver).
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static CHILD_STOP_CALLS: AtomicUsize = AtomicUsize::new(0);
            static DRIVER_STOP_CALLS: AtomicUsize = AtomicUsize::new(0);

            extern "efiapi" fn mock_stop_tracking(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                if num_children == 0 {
                    DRIVER_STOP_CALLS.fetch_add(1, Ordering::SeqCst);
                } else {
                    CHILD_STOP_CALLS.fetch_add(1, Ordering::SeqCst);
                }
                efi::Status::SUCCESS
            }

            let controller_handle = new_test_handle(0x1111);
            let child_handle_a = new_test_handle(0x3333);
            let child_handle_b = new_test_handle(0x4444);
            let child_handle_c = new_test_handle(0x5555);

            // A single driver manages the controller with three children.
            setup_driver_managing_controller(
                controller_handle,
                efi::protocols::device_path::PROTOCOL_GUID,
                mock_stop_tracking,
                &[child_handle_a, child_handle_b, child_handle_c],
            );

            CHILD_STOP_CALLS.store(0, Ordering::SeqCst);
            DRIVER_STOP_CALLS.store(0, Ordering::SeqCst);

            // Disconnect only child_handle_a (one of the three children). Because
            // total_children != child_handles.len(), the driver is not fully stopped.
            // SAFETY: No concurrent driver unload occurs in this single-threaded test. The
            // driver binding remains valid for the duration of the call.
            let result = unsafe { core_disconnect_controller(controller_handle, None, Some(child_handle_a)) };
            assert!(result.is_ok(), "disconnect should succeed");

            assert_eq!(
                CHILD_STOP_CALLS.load(Ordering::SeqCst),
                1,
                "Child stop should be called once for the specified child"
            );
            assert_eq!(
                DRIVER_STOP_CALLS.load(Ordering::SeqCst),
                0,
                "Driver stop should not be called when other children still exist"
            );
        });
    }

    #[test]
    fn test_disconnect_specific_child_not_owned_by_either_driver() {
        // Two drivers manage the same controller and each owns a distinct child. A specific child
        // owned by neither driver is requested. Every driver in the loop must be skipped (its stop
        // function must never be called) and the call must return NotFound.
        with_locked_state(|| {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static A_STOP_CALLS: AtomicUsize = AtomicUsize::new(0);
            static B_STOP_CALLS: AtomicUsize = AtomicUsize::new(0);

            extern "efiapi" fn mock_stop_driver_a(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                _num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                A_STOP_CALLS.fetch_add(1, Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            extern "efiapi" fn mock_stop_driver_b(
                _this: *mut efi::protocols::driver_binding::Protocol,
                _controller_handle: efi::Handle,
                _num_children: usize,
                _child_handle_buffer: *mut efi::Handle,
            ) -> efi::Status {
                B_STOP_CALLS.fetch_add(1, Ordering::SeqCst);
                efi::Status::SUCCESS
            }

            let controller_handle = new_test_handle(0x1111);
            let child_a = new_test_handle(0x4444);
            let child_b = new_test_handle(0x5555);
            let orphan_child = new_test_handle(0x6666);

            // Both drivers manage the controller. Driver A opens the device path protocol BY_DRIVER.
            // Driver B opens a second protocol BY_DRIVER, because BY_DRIVER is exclusive per protocol
            // interface. Driver A owns child_a and driver B owns child_b and neither owns orphan_child.
            setup_driver_managing_controller(
                controller_handle,
                efi::protocols::device_path::PROTOCOL_GUID,
                mock_stop_driver_a,
                &[child_a],
            );

            let driver_b_protocol = patina::Guid::from_string("2f7d3b1e-9c4a-4f8b-8a2d-1e6c5b4a3f21");
            PROTOCOL_DB
                .install_protocol_interface(
                    Some(controller_handle),
                    driver_b_protocol.to_efi_guid(),
                    0x2211 as *mut core::ffi::c_void,
                )
                .unwrap();
            setup_driver_managing_controller(
                controller_handle,
                driver_b_protocol.to_efi_guid(),
                mock_stop_driver_b,
                &[child_b],
            );

            A_STOP_CALLS.store(0, Ordering::SeqCst);
            B_STOP_CALLS.store(0, Ordering::SeqCst);

            // Disconnect orphan_child, which is owned by neither driver.
            // SAFETY: No concurrent driver unload occurs in this single-threaded test. The
            // driver bindings remain valid for the duration of the call.
            let result = unsafe { core_disconnect_controller(controller_handle, None, Some(orphan_child)) };
            assert_eq!(
                result,
                Err(EfiError::NotFound),
                "disconnect should return NotFound when no driver owns the requested child"
            );

            // Neither driver owns the requested child, so neither stop function may be called.
            assert_eq!(A_STOP_CALLS.load(Ordering::SeqCst), 0, "Driver A should be skipped. It does not own the child");
            assert_eq!(B_STOP_CALLS.load(Ordering::SeqCst), 0, "Driver B should be skipped. It does not own the child");
        });
    }

    #[test]
    fn test_core_disconnect_controller_invalid_child_handle() {
        with_locked_state(|| {
            // Create a valid controller handle
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Use an invalid child handle (not in protocol database)
            let invalid_child_handle = 0x8888 as efi::Handle;

            // Test disconnect with invalid child handle
            // SAFETY: no concurrent driver unload occurs in this single-threaded test; the
            // invalid handle is rejected by core_disconnect_controller's internal validation.
            let result = unsafe {
                core_disconnect_controller(
                    controller_handle,
                    None,
                    Some(invalid_child_handle), // Invalid child handle
                )
            };

            // Should fail with InvalidParameter due to child handle validation
            assert!(result.is_err(), "Should fail with invalid child handle");
            if let Err(error) = result {
                assert_eq!(
                    error,
                    EfiError::InvalidParameter,
                    "Should return InvalidParameter for invalid child handle"
                );
            }
        });
    }

    #[test]
    fn test_disconnect_controller_extern_function() {
        with_locked_state(|| {
            // Create controller handle
            let (controller_handle, _) = PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    efi::protocols::device_path::PROTOCOL_GUID,
                    0x1111 as *mut core::ffi::c_void,
                )
                .unwrap();

            // Test the extern "efiapi" function with null handles (should succeed for empty controller)
            // SAFETY: no concurrent driver unload can occur in this single-threaded test,
            // so driver bindings remain valid for the duration of the call.
            let status = unsafe {
                disconnect_controller(
                    controller_handle,
                    core::ptr::null_mut(), // No specific driver
                    core::ptr::null_mut(), // No child handle
                )
            };

            assert_eq!(status, efi::Status::SUCCESS, "disconnect_controller should succeed with null handles");

            // Test with invalid controller handle
            let invalid_handle = 0x9999 as efi::Handle;
            // SAFETY: no concurrent driver unload occurs in this single-threaded test; the
            // invalid handle is rejected by the function's internal validation.
            let status = unsafe { disconnect_controller(invalid_handle, core::ptr::null_mut(), core::ptr::null_mut()) };

            // Should return error status for invalid handle
            assert_ne!(status, efi::Status::SUCCESS, "disconnect_controller should fail with invalid handle");
        });
    }

    #[test]
    fn test_init_driver_services() {
        with_locked_state(|| {
            // SAFETY: Test code only - initializing test infrastructure within the global test lock.
            unsafe {
                test_support::init_test_gcd(None);
            }
            let mut st = EfiSystemTable::allocate_new_table();
            init_driver_services(&mut st);

            let boot_services = st.boot_services().get();

            assert!(boot_services.connect_controller as usize == connect_controller as *const () as usize);
            assert!(boot_services.disconnect_controller as usize == disconnect_controller as *const () as usize);
        });
    }
}
