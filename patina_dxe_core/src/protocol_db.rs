//! UEFI Protocol Database Support
//!
//! This module provides an UEFI protocol database implementation.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
extern crate alloc;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};
use core::{cmp::Ordering, ffi::c_void, hash::Hasher};
use patina::standard::efi;
use patina::{driver, error::EfiError, hash::Xorshift64starHasher};

use crate::tpl_mutex;

//private UUID used to create the "well-known handles"
const WELL_KNOWN_HANDLE_PROTOCOL_GUID: uuid::Uuid = uuid::Uuid::from_u128(0xfced7c96356e48cba9a9e089b2ddf49b);
#[allow(dead_code)]
pub(crate) const INVALID_HANDLE: efi::Handle = 0 as efi::Handle;
pub(crate) const DXE_CORE_HANDLE: efi::Handle = 1 as efi::Handle;
pub(crate) const RESERVED_MEMORY_ALLOCATOR_HANDLE: efi::Handle = 2 as efi::Handle;
pub(crate) const EFI_LOADER_CODE_ALLOCATOR_HANDLE: efi::Handle = 3 as efi::Handle;
pub(crate) const EFI_LOADER_DATA_ALLOCATOR_HANDLE: efi::Handle = 4 as efi::Handle;
pub(crate) const EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE: efi::Handle = 5 as efi::Handle;
pub(crate) const EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE: efi::Handle = 6 as efi::Handle;
pub(crate) const EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE: efi::Handle = 7 as efi::Handle;
pub(crate) const EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE: efi::Handle = 8 as efi::Handle;
pub(crate) const EFI_ACPI_RECLAIM_MEMORY_ALLOCATOR_HANDLE: efi::Handle = 9 as efi::Handle;
pub(crate) const EFI_ACPI_MEMORY_NVS_ALLOCATOR_HANDLE: efi::Handle = 10 as efi::Handle;

/// This structure is used to track open protocol information on a handle.
///
/// It is returned from [`get_open_protocol_information`](SpinLockedProtocolDb::get_open_protocol_information)],
/// and used internally to track protocol usage within the database.
///
/// The semantics of this structure follow that of the `EFI_OPEN_PROTOCOL_INFORMATION_ENTRY` structure defined in UEFI
/// spec version 2.10 section 7.3.11.
///
#[derive(Clone, Copy, Debug)]
pub(crate) struct OpenProtocolInformation {
    pub agent_handle: Option<efi::Handle>,
    pub controller_handle: Option<efi::Handle>,
    pub attributes: u32,
    pub open_count: u32,
}

impl PartialEq for OpenProtocolInformation {
    fn eq(&self, other: &Self) -> bool {
        self.agent_handle == other.agent_handle
            && self.controller_handle == other.controller_handle
            && self.attributes == other.attributes
    }
}

impl Eq for OpenProtocolInformation {}

impl OpenProtocolInformation {
    fn new(
        handle: efi::Handle,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: u32,
    ) -> Result<Self, EfiError> {
        match attributes {
            driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER => {
                if agent_handle.is_none()
                    || controller_handle.is_none()
                    || handle == controller_handle.ok_or(EfiError::InvalidParameter)?
                {
                    return Err(EfiError::InvalidParameter);
                }
            }
            driver::OPEN_PROTOCOL_BY_DRIVER | driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE => {
                if agent_handle.is_none() || controller_handle.is_none() {
                    return Err(EfiError::InvalidParameter);
                }
            }
            driver::OPEN_PROTOCOL_EXCLUSIVE => {
                if agent_handle.is_none() {
                    return Err(EfiError::InvalidParameter);
                }
            }
            driver::OPEN_PROTOCOL_BY_HANDLE | driver::OPEN_PROTOCOL_GET | driver::OPEN_PROTOCOL_TEST => (),
            _ => return Err(EfiError::InvalidParameter),
        }
        Ok(OpenProtocolInformation { agent_handle, controller_handle, attributes, open_count: 1 })
    }
}

impl From<OpenProtocolInformation> for efi::OpenProtocolInformationEntry {
    fn from(item: OpenProtocolInformation) -> Self {
        efi::OpenProtocolInformationEntry {
            agent_handle: item.agent_handle.unwrap_or_default(),
            controller_handle: item.controller_handle.unwrap_or_default(),
            attributes: item.attributes,
            open_count: item.open_count,
        }
    }
}

struct ProtocolInstance {
    interface: *mut c_void,
    opened_by_driver: bool,
    opened_by_exclusive: bool,
    non_removable: bool,
    usage: Vec<OpenProtocolInformation>,
}

#[derive(Debug, Eq, PartialEq)]
struct OrdGuid(efi::Guid);

impl PartialOrd for OrdGuid {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrdGuid {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.as_bytes().cmp(other.0.as_bytes())
    }
}
/// This structure is used to track notification events for protocol notifies.
///
/// It is returned from [`install_protocol_interface`](SpinLockedProtocolDb::install_protocol_interface) and used
/// internally to track protocol notification registrations.
///
/// The only public member of this structure is `event`, which is an event that the caller can signal to indicate the
/// installation of new protocols.
///
#[derive(Clone, Debug)]
pub(crate) struct ProtocolNotify {
    pub event: efi::Event,
    registration: *mut c_void,
    fresh_handles: BTreeSet<efi::Handle>,
}

struct Handle {
    order: usize,
    protocols: BTreeMap<OrdGuid, ProtocolInstance>,
}

impl Handle {
    fn new(order: usize) -> Self {
        Handle { order, protocols: BTreeMap::new() }
    }

    fn keys(&self) -> impl Iterator<Item = &OrdGuid> {
        self.protocols.keys()
    }

    fn contains_key(&self, key: &OrdGuid) -> bool {
        self.protocols.contains_key(key)
    }

    fn insert(&mut self, key: OrdGuid, value: ProtocolInstance) -> Option<ProtocolInstance> {
        self.protocols.insert(key, value)
    }

    fn get(&self, key: &OrdGuid) -> Option<&ProtocolInstance> {
        self.protocols.get(key)
    }

    fn get_mut(&mut self, key: &OrdGuid) -> Option<&mut ProtocolInstance> {
        self.protocols.get_mut(key)
    }

    fn remove(&mut self, key: &OrdGuid) -> Option<ProtocolInstance> {
        self.protocols.remove(key)
    }

    fn is_empty(&self) -> bool {
        self.protocols.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = (&OrdGuid, &ProtocolInstance)> {
        self.protocols.iter()
    }
}

// This is the main implementation of the protocol database, but public
// interaction with the database should be via [`SpinLockedProtocolDb`] below.
struct ProtocolDb {
    handles: BTreeMap<usize, Handle>,
    notifications: BTreeMap<OrdGuid, Vec<ProtocolNotify>>,
    hash_new_handles: bool,
    next_handle: usize,
    next_registration: usize,
}

impl ProtocolDb {
    const fn new() -> Self {
        ProtocolDb {
            handles: BTreeMap::new(),
            notifications: BTreeMap::new(),
            hash_new_handles: false,
            next_handle: 1,
            next_registration: 1,
        }
    }

    fn enable_handle_hashing(&mut self) {
        self.hash_new_handles = true;
    }

    fn registered_protocols(&self) -> Vec<efi::Guid> {
        let mut protocols: Vec<efi::Guid> =
            self.handles.values().flat_map(|handle| handle.keys().map(|&OrdGuid(guid)| guid)).collect();
        protocols.sort_unstable();
        protocols.dedup();
        protocols
    }

    fn install_protocol_interface(
        &mut self,
        handle: Option<efi::Handle>,
        protocol: efi::Guid,
        interface: *mut c_void,
    ) -> Result<(efi::Handle, Vec<ProtocolNotify>), EfiError> {
        //generate an output handle.
        let (output_handle, key) = if let Some(handle) = handle {
            //installing on existing handle.
            self.validate_handle(handle)?;
            let key = handle as usize;
            (handle, key)
        } else {
            //installing on a new handle. Add a BTreeMap to track protocol instances on the new handle.
            let mut key;
            if self.hash_new_handles {
                let mut hasher = Xorshift64starHasher::default();
                hasher.write_usize(self.next_handle);
                key = hasher.finish() as usize;
                self.next_handle += 1;
                //make sure we don't collide with an existing key. 0 is reserved for "invalid handle".
                while key == 0 || self.handles.contains_key(&key) {
                    hasher.write_usize(self.next_handle);
                    key = hasher.finish() as usize;
                    self.next_handle += 1;
                }
            } else {
                key = self.next_handle;
                self.next_handle += 1;
            }

            self.handles.insert(key, Handle::new(self.next_handle));
            let handle = key as efi::Handle;
            (handle, key)
        };

        debug_assert!(self.handles.contains_key(&key));
        let handle_instance = self.handles.get_mut(&key).ok_or(EfiError::Unsupported)?;

        if handle_instance.contains_key(&OrdGuid(protocol)) {
            return Err(EfiError::InvalidParameter);
        }

        //create a new protocol instance to match the input.
        let protocol_instance = ProtocolInstance {
            interface,
            opened_by_driver: false,
            opened_by_exclusive: false,
            non_removable: false,
            usage: Vec::new(),
        };

        // Attempt to add the protocol to the set of protocols on this handle.
        // This should never fail since we already checked for existence above.
        let exists = handle_instance.insert(OrdGuid(protocol), protocol_instance);
        debug_assert!(exists.is_none(), "Protocol already exists on handle, but was not caught by earlier check");

        //determine if there are any events to be notified.
        if let Some(events) = self.notifications.get_mut(&OrdGuid(protocol)) {
            for event in events {
                event.fresh_handles.insert(output_handle);
            }
        }
        let events = match self.notifications.get(&OrdGuid(protocol)) {
            Some(events) => events.clone(),
            None => vec![],
        };

        Ok((output_handle, events))
    }

    fn uninstall_protocol_interface(
        &mut self,
        handle: efi::Handle,
        protocol: efi::Guid,
        interface: *mut c_void,
    ) -> Result<(), EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance =
            self.handles.get_mut(&key).expect("Invalid handle should not occur due to prior handle validation.");
        let instance = handle_instance.get(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;

        if instance.interface != interface {
            return Err(EfiError::NotFound);
        }

        //Spec requires that an attempt to uninstall an installed protocol interface that is open with an attribute of
        //driver::OPEN_PROTOCOL_BY_DRIVER should force a call to "Disconnect Controller" to attempt to release the interface
        //before uninstalling. As such, this routine simply returns ACCESS_DENIED if any agents are found active on the
        //protocol instance.
        if !instance.usage.is_empty() {
            return Err(EfiError::AccessDenied);
        }
        handle_instance.remove(&OrdGuid(protocol));

        //if the last protocol instance on a handle is removed, delete the structures associated with the handles.
        if handle_instance.is_empty() {
            self.handles.remove(&key);
        }

        if let Some(notifications) = self.notifications.get_mut(&OrdGuid(protocol)) {
            for notification in notifications {
                notification.fresh_handles.remove(&handle);
            }
        }

        Ok(())
    }

    fn locate_handles(&mut self, protocol: Option<efi::Guid>) -> Result<Vec<efi::Handle>, EfiError> {
        let mut handles: Vec<_> = self
            .handles
            .iter()
            .filter_map(|(key, handle_data)| {
                match protocol {
                    None => Some((*key as efi::Handle, handle_data.order)), //"None" means return all handles.
                    Some(protocol) if handle_data.contains_key(&OrdGuid(protocol)) => {
                        Some((*key as efi::Handle, handle_data.order))
                    }
                    _ => None,
                }
            })
            .collect();

        if handles.is_empty() {
            return Err(EfiError::NotFound);
        }

        // Creation orders are unique, so sort stability does not affect the result.
        handles.sort_unstable_by_key(|a| a.1);

        Ok(handles.iter().map(|(handle, _)| *handle).collect())
    }

    fn locate_protocol(&mut self, protocol: efi::Guid) -> Result<*mut c_void, EfiError> {
        let interface = self.handles.values().find_map(|x| x.get(&OrdGuid(protocol)));

        match interface {
            Some(interface) => Ok(interface.interface),
            None => Err(EfiError::NotFound),
        }
    }

    fn get_interface_for_handle(&self, handle: efi::Handle, protocol: efi::Guid) -> Result<*mut c_void, EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance = self.handles.get(&key).ok_or(EfiError::NotFound)?;
        let instance = handle_instance.get(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;
        Ok(instance.interface)
    }

    fn validate_handle(&self, handle: efi::Handle) -> Result<(), EfiError> {
        let handle = handle as usize;
        //to be valid the handle must exist in the handle database (i.e. not have been deleted).
        if !self.handles.contains_key(&handle) {
            return Err(EfiError::InvalidParameter);
        }
        Ok(())
    }

    /// Validates the handles and attributes of an open request without consulting the protocol's usage list.
    fn new_open_protocol_info(
        &self,
        handle: efi::Handle,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: u32,
    ) -> Result<OpenProtocolInformation, EfiError> {
        self.validate_handle(handle)?;

        if let Some(agent) = agent_handle {
            self.validate_handle(agent)?;
        }

        if let Some(controller) = controller_handle {
            self.validate_handle(controller)?;
        }

        OpenProtocolInformation::new(handle, agent_handle, controller_handle, attributes)
    }

    fn add_protocol_usage(
        &mut self,
        handle: efi::Handle,
        protocol: efi::Guid,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: u32,
    ) -> Result<(), EfiError> {
        let new_using_agent = self.new_open_protocol_info(handle, agent_handle, controller_handle, attributes)?;

        let key = handle as usize;
        let handle_instance = self.handles.get_mut(&key).ok_or(EfiError::Unsupported)?;
        let instance = handle_instance.get_mut(&OrdGuid(protocol)).ok_or(EfiError::Unsupported)?;

        match attributes {
            driver::OPEN_PROTOCOL_BY_DRIVER | driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE => {
                // This matches EDK II behavior where only an identical agent, controller and
                // attributes is considered ALREADY_STARTED.
                if instance.usage.contains(&new_using_agent) {
                    return Err(EfiError::AlreadyStarted);
                }
                // Note: Per UEFI spec, a request to open with driver::OPEN_PROTOCOL_EXCLUSIVE set should result in a
                // disconnect of existing controllers that have the driver driver::OPEN_PROTOCOL_BY_DRIVER. This needs
                // to be done in the caller, since this library doesn't have access to DisconnectController, and is also
                // executing under the SpinLockedProtocolDb lock (which would cause deadlock if DisconnectController
                // attempted to use any of the protocol services). Instead, return ACCESS_DENIED.
                if instance.opened_by_exclusive || instance.opened_by_driver {
                    return Err(EfiError::AccessDenied);
                }
            }
            driver::OPEN_PROTOCOL_EXCLUSIVE => {
                // The note above about disconnecting BY_DRIVER holders in the caller applies here too.
                if instance.opened_by_exclusive || instance.opened_by_driver {
                    return Err(EfiError::AccessDenied);
                }
            }
            _ => {
                if let Some(exact_match) = instance.usage.iter_mut().find(|usage| **usage == new_using_agent) {
                    exact_match.open_count += 1;
                    return Ok(());
                }
            }
        }

        if agent_handle.is_none() {
            return Ok(()); //don't add the new using_agent if no agent is actually specified.
        }

        if (new_using_agent.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
            instance.opened_by_driver = true;
        }
        if (new_using_agent.attributes & driver::OPEN_PROTOCOL_EXCLUSIVE) != 0 {
            instance.opened_by_exclusive = true;
        }
        instance.usage.push(new_using_agent);

        Ok(())
    }

    fn remove_protocol_usage(
        &mut self,
        handle: efi::Handle,
        protocol: efi::Guid,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: Option<u32>,
    ) -> Result<(), EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance = self.handles.get_mut(&key).expect("valid handle, but no entry in self.handles");
        let instance = handle_instance.get_mut(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;

        let mut status = Err(EfiError::NotFound);
        while let Some(idx) = instance.usage.iter().rposition(|x| {
            (x.agent_handle == agent_handle)
                && (x.controller_handle == controller_handle)
                && attributes.is_none_or(|attr| x.attributes == attr)
        }) {
            let usage = instance.usage.remove(idx);
            //if we are removing the usage that had this instance open by driver (there should be only one)
            //then clear the flag that the instance was opened by driver.
            if (usage.attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
                instance.opened_by_driver = false;
            }
            //if we are removing the usage that had this instance open exclusive (there should be only one)
            //then clear the flag that the instance was opened exclusive.
            if (usage.attributes & driver::OPEN_PROTOCOL_EXCLUSIVE) != 0 {
                instance.opened_by_exclusive = false;
            }
            status = Ok(());
        }

        status
    }

    fn set_protocol_non_removable(
        &mut self,
        handle: efi::Handle,
        protocol: efi::Guid,
        non_removable: bool,
    ) -> Result<(), EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance = self.handles.get_mut(&key).ok_or(EfiError::NotFound)?;
        let instance = handle_instance.get_mut(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;

        instance.non_removable = non_removable;

        Ok(())
    }

    fn is_protocol_non_removable(&self, handle: efi::Handle, protocol: efi::Guid) -> Result<bool, EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance = self.handles.get(&key).ok_or(EfiError::NotFound)?;
        let instance = handle_instance.get(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;
        Ok(instance.non_removable)
    }

    fn get_open_protocol_information_by_protocol(
        &mut self,
        handle: efi::Handle,
        protocol: efi::Guid,
    ) -> Result<Vec<OpenProtocolInformation>, EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        let handle_instance = self.handles.get_mut(&key).ok_or(EfiError::NotFound)?;
        let instance = handle_instance.get_mut(&OrdGuid(protocol)).ok_or(EfiError::NotFound)?;

        Ok(instance.usage.clone())
    }

    fn get_open_protocol_information(
        &mut self,
        handle: efi::Handle,
    ) -> Result<Vec<(efi::Guid, Vec<OpenProtocolInformation>)>, EfiError> {
        let key = handle as usize;
        let handle_instance = self.handles.get(&key).ok_or(EfiError::NotFound)?;

        let usages = handle_instance.iter().map(|(guid, instance)| (guid.0, instance.usage.clone())).collect();

        Ok(usages)
    }

    fn get_protocols_on_handle(&mut self, handle: efi::Handle) -> Result<Vec<efi::Guid>, EfiError> {
        self.validate_handle(handle)?;

        let key = handle as usize;
        Ok(self.handles.get(&key).ok_or(EfiError::InvalidParameter)?.keys().map(|&OrdGuid(guid)| guid).collect())
    }

    fn register_protocol_notify(&mut self, protocol: efi::Guid, event: efi::Event) -> Result<*mut c_void, EfiError> {
        // Modeling EDK2 behavior, enumerate handles *already* installed, not only future installs
        let mut fresh_handles = BTreeSet::new();
        for (key, handle_data) in &self.handles {
            if handle_data.contains_key(&OrdGuid(protocol)) {
                fresh_handles.insert(*key as efi::Handle);
            }
        }

        let registration = self.next_registration as *mut c_void;
        self.next_registration += 1;
        let protocol_notify = ProtocolNotify { event, registration, fresh_handles };

        if let Some(existing_key) = self.notifications.get_mut(&OrdGuid(protocol)) {
            existing_key.push(protocol_notify);
        } else {
            let events: Vec<ProtocolNotify> = vec![protocol_notify];
            self.notifications.insert(OrdGuid(protocol), events);
        }
        Ok(registration)
    }

    fn unregister_protocol_notify_event(&mut self, event: efi::Event) {
        for v in self.notifications.values_mut() {
            v.retain(|x| x.event != event);
        }
    }

    fn unregister_protocol_notify_events(&mut self, events: Vec<efi::Event>) {
        for event in events {
            self.unregister_protocol_notify_event(event);
        }
    }

    fn next_handle_for_registration(&mut self, registration: *mut c_void) -> Option<efi::Handle> {
        self.next_handle_for_registration_with_capacity(registration, core::mem::size_of::<efi::Handle>(), true).ok()
    }

    // Retrieves the next handle associated with a given protocol registration.
    // This functions checks if a next handle is available. If not, it will return `EfiError::NotFound`.
    // If a handle is available, the buffer size will be checked against the required size and
    // `EfiError::BufferTooSmall` will be returned if it is insufficient. If it is large enough, then `buffer_present`
    // is checked to ensure that the buffer is actually present before attempting to write into it.
    fn next_handle_for_registration_with_capacity(
        &mut self,
        registration: *mut c_void,
        buffer_size: usize,
        buffer_present: bool,
    ) -> Result<efi::Handle, EfiError> {
        let entry = self
            .notifications
            .values_mut()
            .flatten()
            .find(|notify| notify.registration == registration && !notify.fresh_handles.is_empty())
            .ok_or(EfiError::NotFound)?;
        if buffer_size < core::mem::size_of::<efi::Handle>() {
            return Err(EfiError::BufferTooSmall);
        }
        if !buffer_present {
            return Err(EfiError::InvalidParameter);
        }
        entry.fresh_handles.pop_first().ok_or(EfiError::NotFound)
    }

    fn get_child_handles(&mut self, parent_handle: efi::Handle) -> Vec<efi::Handle> {
        if self.validate_handle(parent_handle).is_err() {
            return Vec::new();
        }

        let Some(handles) = self.handles.get(&(parent_handle as usize)) else {
            return Vec::new();
        };
        let mut child_handles: Vec<efi::Handle> = handles
            .iter()
            .flat_map(|(_, instance)| {
                //iterate over all the protocol instance usages for the parent handle....
                instance.usage.iter().filter_map(|open_info| {
                    //and select the ones that opened a protocol instance on the parent_handle BY_CHILD_CONTROLLER
                    //and return the controller_handles that did so (these are the child handles we're looking for).
                    if (open_info.attributes & driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER) != 0 {
                        Some(
                            open_info
                                .controller_handle
                                .expect("Controller handle must exist if opened by child controller"),
                        )
                    } else {
                        None
                    }
                })
            })
            .collect();
        child_handles.sort_unstable(); //dedup needs a sorted vector
        child_handles.dedup(); //remove any duplicate handles
        child_handles
    }
}

/// Spin-Locked protocol database instance.
///
/// This is the main access point for interaction with the protocol database.
/// The protocol database is intended to be used as a global singleton, so access
/// is only allowed through this structure which ensures that the event database
/// is properly guarded against race conditions.
///
/// Fallible operations return [`EfiError::NotReady`] if the database is locked.
pub(crate) struct SpinLockedProtocolDb {
    inner: tpl_mutex::TplMutex<ProtocolDb>,
}

impl Default for SpinLockedProtocolDb {
    fn default() -> Self {
        Self::new()
    }
}

impl SpinLockedProtocolDb {
    /// Creates a new instance of `SpinLockedProtocolDb`.
    pub const fn new() -> Self {
        SpinLockedProtocolDb { inner: tpl_mutex::TplMutex::new(efi::TPL_NOTIFY, ProtocolDb::new(), "ProtocolLock") }
    }

    /// Resets the protocol database to its initial state.
    ///
    /// # Safety
    ///
    /// This call completely resets the protocol database and is intended mostly for use in test.
    ///
    #[cfg(test)]
    pub unsafe fn reset(&self) {
        let mut inner = self.inner.checked_lock().expect("protocol database must be unlocked during test reset");
        inner.handles.clear();
        inner.notifications.clear();
        inner.hash_new_handles = false;
        inner.next_handle = 1;
        inner.next_registration = 1;
    }

    #[cfg(test)]
    fn lock(&self) -> tpl_mutex::TplGuard<'_, ProtocolDb> {
        self.checked_lock().expect("test protocol database must be unlocked")
    }

    fn checked_lock(&self) -> Result<tpl_mutex::TplGuard<'_, ProtocolDb>, tpl_mutex::TplMutexError> {
        self.inner.checked_lock()
    }

    /// Returns a list of all the protocols that have been registered with the protocol database.
    ///
    /// Returns [`EfiError::NotReady`] if the database is locked.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn registered_protocols(&self) -> Result<Vec<efi::Guid>, EfiError> {
        Ok(self.checked_lock().map_err(|_| EfiError::NotReady)?.registered_protocols())
    }

    /// Initialize the protocol database. Installs well-known handles, and then enables hashing to ensure handles are
    /// opaque.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn init_protocol_db(&self) {
        let well_known_handle_guid = efi::Guid::from_bytes(WELL_KNOWN_HANDLE_PROTOCOL_GUID.as_bytes());

        let well_known_handles = &[
            DXE_CORE_HANDLE,
            RESERVED_MEMORY_ALLOCATOR_HANDLE,
            EFI_LOADER_CODE_ALLOCATOR_HANDLE,
            EFI_LOADER_DATA_ALLOCATOR_HANDLE,
            EFI_BOOT_SERVICES_CODE_ALLOCATOR_HANDLE,
            EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE,
            EFI_RUNTIME_SERVICES_CODE_ALLOCATOR_HANDLE,
            EFI_RUNTIME_SERVICES_DATA_ALLOCATOR_HANDLE,
            EFI_ACPI_RECLAIM_MEMORY_ALLOCATOR_HANDLE,
            EFI_ACPI_MEMORY_NVS_ALLOCATOR_HANDLE,
        ];

        for target_handle in well_known_handles {
            let (handle, _) = self
                .install_protocol_interface(None, well_known_handle_guid, core::ptr::null_mut())
                .expect("failed to install well-known handle");
            assert!(
                handle == *target_handle,
                "Well-known handle installed at unexpected handle value. \
                 `init_protocol_db` must be called before any other protocol database operations. \
                 Expected handle {target_handle:#x?}, got {handle:#x?}"
            );
        }
        self.checked_lock().expect("protocol database must be unlocked during initialization").enable_handle_hashing();
    }

    /// Installs a protocol interface on the given handle.
    ///
    ///
    /// This function closely matches the semantics of the `EFI_BOOT_SERVICES.InstallProtocolInterface()` API in
    /// UEFI spec 2.10 section 7.3.2. Please refer to the spec for details on the input parameters.
    ///
    /// On success, this function returns the handle on which the protocol is installed (which may be newly created if
    /// no handle was provided on input), as well as a vector of [`ProtocolNotify`] structures that the caller can use to
    /// signal events for any registered notifies on this protocol installation.
    ///
    /// ## Errors
    ///
    /// Returns `efi::Status::INVALID_PARAMETER` if incorrect parameters are given.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `InstallProtocolInterface()` to be called at or below `TPL_NOTIFY`.
    pub fn install_protocol_interface(
        &self,
        handle: Option<efi::Handle>,
        guid: efi::Guid,
        interface: *mut c_void,
    ) -> Result<(efi::Handle, Vec<ProtocolNotify>), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.install_protocol_interface(handle, guid, interface)
    }

    /// Removes a protocol interface from the given handle.
    ///
    ///
    /// This function closely matches the semantics of the `EFI_BOOT_SERVICES.UninstallProtocolInterface()` API in
    /// UEFI spec 2.10 section 7.3.3. Please refer to the spec for details on the input parameters.
    ///
    /// ## Errors
    ///
    /// Returns `efi::Status::INVALID_PARAMETER` if incorrect parameters are given.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `UninstallProtocolInterface()` to be called at or below `TPL_NOTIFY`.
    pub fn uninstall_protocol_interface(
        &self,
        handle: efi::Handle,
        guid: efi::Guid,
        interface: *mut c_void,
    ) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.uninstall_protocol_interface(handle, guid, interface)
    }

    /// Returns a vector of handles that have the specified protocol installed on them.
    ///
    ///
    /// On success, this function returns a vector of [`efi::Handle`] that have this protocol installed on them.
    ///
    /// If protocol is `None` on input, then all handles with any protocols installed on them are returned.
    ///
    /// ## Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if no matching handles are found.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `LocateHandle()` and `LocateHandleBuffer()` to be called at or below `TPL_NOTIFY`.
    pub fn locate_handles(&self, protocol: Option<efi::Guid>) -> Result<Vec<efi::Handle>, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.locate_handles(protocol)
    }

    /// Returns an instance of the specified protocol interface from any handle.
    ///
    ///
    /// On success, this function returns the protocol interface pointer for the given protocol from any handle. If
    /// multiple handles exist with this protocol installed on them, no guarantees are made about which handle the
    /// interface will come from.
    ///
    /// ## Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if no matching interfaces are found.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `LocateProtocol()` to be called at or below `TPL_NOTIFY`.
    pub fn locate_protocol(&self, protocol: efi::Guid) -> Result<*mut c_void, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.locate_protocol(protocol)
    }

    /// Returns the interface for the specified protocol on the given handle if it exists
    ///
    ///
    /// On success, this function returns the protocol interface pointer for the given protocol on the specified handle.
    ///
    /// ## Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if no matching interfaces are found on the given handle.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn get_interface_for_handle(&self, handle: efi::Handle, protocol: efi::Guid) -> Result<*mut c_void, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.get_interface_for_handle(handle, protocol)
    }

    /// Returns Ok(()) if the handle is a valid handle, `Err(Status::INVALID_PARAMETER)` otherwise.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn validate_handle(&self, handle: efi::Handle) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.validate_handle(handle)
    }

    /// Adds a protocol usage on the specified handle/protocol.
    ///
    ///
    /// This function generally matches the behavior of `EFI_BOOT_SERVICES.OpenProtocol()` API in the UEFI spec 2.10 section
    /// 7.3.9, with the exception that operations requiring interactions with the UEFI driver model are not supported and
    /// are expected to be handled by the caller. Where appropriate, this function returns error status to allow the
    /// caller to implement the behavior that the spec requires for interaction with the UEFI driver model. Refer to the
    /// UEFI spec description for general operation and details on input parameters.
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`ALREADY_STARTED`](efi::Status::ALREADY_STARTED) if attributes is `driver::OPEN_PROTOCOL_BY_DRIVER` or
    ///     `driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE` and the same agent and controller already have a usage with
    ///     those attributes.
    /// Returns [`ACCESS_DENIED`](efi::Status::ACCESS_DENIED) if attributes is `driver::OPEN_PROTOCOL_BY_DRIVER` |
    ///     `driver::OPEN_PROTOCOL_EXCLUSIVE` | `driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE` and there is an existing
    ///     usage that conflicts with those attributes.
    /// Returns [`UNSUPPORTED`](efi::Status::UNSUPPORTED) if the handle does not support the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `OpenProtocol()` to be called at or below `TPL_NOTIFY`.
    pub fn add_protocol_usage(
        &self,
        handle: efi::Handle,
        protocol: efi::Guid,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: u32,
    ) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.add_protocol_usage(
            handle,
            protocol,
            agent_handle,
            controller_handle,
            attributes,
        )
    }

    /// Validates the handles and attributes of an `EFI_BOOT_SERVICES.OpenProtocol()` request without recording a usage.
    ///
    ///
    /// This lets callers reject invalid requests before performing side effects (such as disconnecting drivers).
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if a handle is invalid, `attributes` is not an
    /// allowed value, or a handle that `attributes` requires is missing.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn validate_open_protocol_parameters(
        &self,
        handle: efi::Handle,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: u32,
    ) -> Result<(), EfiError> {
        self.checked_lock()
            .map_err(|_| EfiError::NotReady)?
            .new_open_protocol_info(handle, agent_handle, controller_handle, attributes)
            .map(|_| ())
    }

    /// Removes a protocol usage from the specified handle/protocol.
    ///
    ///
    /// This function generally matches the behavior of `EFI_BOOT_SERVICES.CloseProtocol()` API in the UEFI spec 2.10
    /// section 7.3.10. Refer to the UEFI spec description for details on input parameters.
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the specified handle does not support the specified protocol.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the protocol interface specified by handle and protocol are not
    ///   opened by the specified agent and controller handle.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `CloseProtocol()` to be called at or below `TPL_NOTIFY`.
    pub fn remove_protocol_usage(
        &self,
        handle: efi::Handle,
        protocol: efi::Guid,
        agent_handle: Option<efi::Handle>,
        controller_handle: Option<efi::Handle>,
        attributes: Option<u32>,
    ) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.remove_protocol_usage(
            handle,
            protocol,
            agent_handle,
            controller_handle,
            attributes,
        )
    }

    /// Returns whether the specified protocol is marked non-removable.
    ///
    ///
    /// See [`Self::set_protocol_non_removable`].
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the handle does not support the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn is_protocol_non_removable(&self, handle: efi::Handle, protocol: efi::Guid) -> Result<bool, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.is_protocol_non_removable(handle, protocol)
    }

    /// Sets or clears the non-removable flag on the specified protocol.
    ///
    ///
    /// Patina extension, not a UEFI API: `core_uninstall_protocol_interface` (and also `ReinstallProtocolInterface`)
    /// refuses a non-removable instance with `ACCESS_DENIED`.
    /// Used by the core to protect the FV, FVB and device path instances the dispatcher depends on.
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the handle does not support the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn set_protocol_non_removable(
        &self,
        handle: efi::Handle,
        protocol: efi::Guid,
        non_removable: bool,
    ) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.set_protocol_non_removable(handle, protocol, non_removable)
    }

    /// Returns open protocol information for the given handle/protocol.
    ///
    ///
    /// This function generally matches the behavior of `EFI_BOOT_SERVICES.OpenProtocolInformation()` API in the UEFI spec
    /// 2.10 section 7.3.11. Refer to the UEFI spec description for details on input parameters.
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the specified handle does not support the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `OpenProtocolInformation()` to be called at or below `TPL_NOTIFY`.
    pub fn get_open_protocol_information_by_protocol(
        &self,
        handle: efi::Handle,
        protocol: efi::Guid,
    ) -> Result<Vec<OpenProtocolInformation>, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.get_open_protocol_information_by_protocol(handle, protocol)
    }

    /// Returns open protocol information for the given handle.
    ///
    ///
    /// # Errors
    ///
    /// Returns [`INVALID_PARAMETER`](efi::Status::INVALID_PARAMETER) if incorrect parameters are given.
    /// Returns [`NOT_FOUND`](efi::Status::NOT_FOUND) if the specified handle does not support the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn get_open_protocol_information(
        &self,
        handle: efi::Handle,
    ) -> Result<Vec<(efi::Guid, Vec<OpenProtocolInformation>)>, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.get_open_protocol_information(handle)
    }

    /// Returns a vector of protocol GUIDs that are installed on the given handle.
    ///
    ///
    /// This function generally matches the behavior of `EFI_BOOT_SERVICES.ProtocolsPerHandle()` API in the UEFI spec
    /// 2.10 section 7.3.14. Refer to the UEFI spec description for details on input parameters.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `ProtocolsPerHandle()` to be called at or below `TPL_NOTIFY`.
    pub fn get_protocols_on_handle(&self, handle: efi::Handle) -> Result<Vec<efi::Guid>, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.get_protocols_on_handle(handle)
    }

    /// Registers a notification event to be returned on protocol installation.
    ///
    ///
    /// This function generally matches the behavior of `EFI_BOOT_SERVICES.RegisterProtocolNotify()` API in the UEFI spec
    /// 2.10 section 7.3.5. Refer to the UEFI spec description for details on input parameters. This implementation does
    /// not actually fire the event; instead, a list notifications is returned by [`install_protocol_interface`](SpinLockedProtocolDb::install_protocol_interface)
    /// so that the caller can fire the events.
    ///
    /// Returns a registration token that can be used with [`next_handle_for_registration`](SpinLockedProtocolDb::next_handle_for_registration)
    /// to iterate over handles that have fresh installations of the specified protocol.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `RegisterProtocolNotify()` to be called at or below `TPL_NOTIFY`.
    pub fn register_protocol_notify(&self, protocol: efi::Guid, event: efi::Event) -> Result<*mut c_void, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.register_protocol_notify(protocol, event)
    }

    /// De-registers a list of previously installed protocol notifies.
    ///
    ///
    /// This can be used by the caller to remove previously registered event notifications.
    /// Returns [`EfiError::NotReady`] if the database is locked.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn unregister_protocol_notify_events(&self, events: Vec<efi::Event>) -> Result<(), EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.unregister_protocol_notify_events(events);
        Ok(())
    }

    /// Returns the next handle for which a protocol has been installed that matches the registration.
    ///
    /// Returns [`EfiError::NotReady`] if the database is locked.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    /// The UEFI specification also requires `LocateHandle()` with `ByRegisterNotify` to be called at or below `TPL_NOTIFY`.
    pub fn next_handle_for_registration(&self, registration: *mut c_void) -> Result<Option<efi::Handle>, EfiError> {
        Ok(self.checked_lock().map_err(|_| EfiError::NotReady)?.next_handle_for_registration(registration))
    }

    /// Consumes the next pending handle only when the caller can receive it.
    ///
    /// Returns [`EfiError::NotFound`] before checking buffer readiness when no handle is pending.
    /// Otherwise, returns [`EfiError::BufferTooSmall`] if `buffer_size` cannot hold one handle,
    /// or [`EfiError::InvalidParameter`] if `buffer_present` is false. Errors do not consume a handle.
    /// Returns [`EfiError::NotReady`] if the database is locked.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn next_handle_for_registration_with_capacity(
        &self,
        registration: *mut c_void,
        buffer_size: usize,
        buffer_present: bool,
    ) -> Result<efi::Handle, EfiError> {
        self.checked_lock().map_err(|_| EfiError::NotReady)?.next_handle_for_registration_with_capacity(
            registration,
            buffer_size,
            buffer_present,
        )
    }

    /// Returns a vector of controller handles that have `parent_handle` open `BY_CHILD_CONTROLLER`.
    ///
    /// Returns [`EfiError::NotReady`] if the database is locked.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the database lock.
    pub fn get_child_handles(&self, parent_handle: efi::Handle) -> Result<Vec<efi::Handle>, EfiError> {
        Ok(self.checked_lock().map_err(|_| EfiError::NotReady)?.get_child_handles(parent_handle))
    }
}

// SAFETY: SpinLockedProtocolDb enforces mutual exclusion and interior mutability with locking.
unsafe impl Send for SpinLockedProtocolDb {}
// SAFETY: SpinLockedProtocolDb enforces mutual exclusion and interior mutability with locking.
unsafe impl Sync for SpinLockedProtocolDb {}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;
    use core::str::FromStr;
    use std::println;

    use patina::standard::efi;
    use uuid::Uuid;

    use crate::test_support;

    use super::*;

    fn with_locked_state<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
        test_support::with_global_lock(|| {
            test_support::init_test_logger();
            f();
        })
        .unwrap();
    }

    #[test]
    fn new_should_create_protocol_db() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();
            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.lock().handles.len(), 0);
        });
    }

    #[test]
    fn test_protocol_db_uninstall_removes_pending_notifications() {
        with_locked_state(|| {
            let db = SpinLockedProtocolDb::new();
            let protocol = efi::protocols::device_path::PROTOCOL_GUID;
            let other_protocol = efi::protocols::driver_binding::PROTOCOL_GUID;
            let interface = core::ptr::null_mut();
            let first_registration = db.register_protocol_notify(protocol, core::ptr::null_mut()).unwrap();
            let second_registration = db.register_protocol_notify(protocol, core::ptr::null_mut()).unwrap();
            let (surviving, _) = db.install_protocol_interface(None, protocol, interface).unwrap();
            db.install_protocol_interface(Some(surviving), other_protocol, interface).unwrap();
            let (deleted, _) = db.install_protocol_interface(None, protocol, interface).unwrap();
            let (pending, _) = db.install_protocol_interface(None, protocol, interface).unwrap();

            db.uninstall_protocol_interface(surviving, protocol, interface).unwrap();
            db.uninstall_protocol_interface(deleted, protocol, interface).unwrap();

            assert_eq!(db.validate_handle(surviving), Ok(()));
            assert_eq!(db.validate_handle(deleted), Err(EfiError::InvalidParameter));
            for registration in [first_registration, second_registration] {
                assert_eq!(db.next_handle_for_registration(registration), Ok(Some(pending)));
                assert_eq!(db.next_handle_for_registration(registration), Ok(None));
            }
        });
    }

    #[test]
    fn test_protocol_db_failed_uninstall_preserves_pending_notification() {
        with_locked_state(|| {
            let db = SpinLockedProtocolDb::new();
            let protocol = efi::protocols::device_path::PROTOCOL_GUID;
            let (handle, _) = db.install_protocol_interface(None, protocol, core::ptr::null_mut()).unwrap();
            let registration = db.register_protocol_notify(protocol, core::ptr::null_mut()).unwrap();
            assert_eq!(
                db.uninstall_protocol_interface(handle, protocol, core::ptr::dangling_mut()),
                Err(EfiError::NotFound)
            );
            assert_eq!(db.next_handle_for_registration(registration), Ok(Some(handle)));
        });
    }

    #[test]
    fn test_protocol_db_contention_returns_not_ready_without_mutation() {
        with_locked_state(|| {
            let db = SpinLockedProtocolDb::new();
            let protocol = efi::protocols::device_path::PROTOCOL_GUID;
            let interface = core::ptr::null_mut();
            let (handle, _) = db.install_protocol_interface(None, protocol, interface).unwrap();
            let registration = db.register_protocol_notify(protocol, core::ptr::null_mut()).unwrap();
            let guard = db.checked_lock().expect("test database must be unlocked");

            test_support::assert_checked_lock_failure(|| db.registered_protocols(), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(
                || db.install_protocol_interface(None, protocol, interface).err(),
                Some(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.uninstall_protocol_interface(handle, protocol, interface),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| db.locate_handles(None), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(|| db.locate_protocol(protocol), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(
                || db.get_interface_for_handle(handle, protocol),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| db.validate_handle(handle), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(
                || db.add_protocol_usage(handle, protocol, None, None, 0),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.validate_open_protocol_parameters(handle, None, None, 0),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.remove_protocol_usage(handle, protocol, None, None, None),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.is_protocol_non_removable(handle, protocol),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.set_protocol_non_removable(handle, protocol, true),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.get_open_protocol_information_by_protocol(handle, protocol).err(),
                Some(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.get_open_protocol_information(handle).err(),
                Some(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| db.get_protocols_on_handle(handle), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(
                || db.register_protocol_notify(protocol, core::ptr::null_mut()),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.unregister_protocol_notify_events(Vec::new()),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || db.next_handle_for_registration(registration),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| db.get_child_handles(handle), Err(EfiError::NotReady));

            assert_eq!(guard.handles.len(), 1);
            drop(guard);
            assert_eq!(db.get_interface_for_handle(handle, protocol), Ok(interface));
            assert_eq!(db.next_handle_for_registration(registration), Ok(Some(handle)));
            assert_eq!(db.is_protocol_non_removable(handle, protocol), Ok(false));
        });
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn test_protocol_db_contention_propagates_through_handle_protocol() {
        with_locked_state(|| {
            let db = &crate::protocols::PROTOCOL_DB;
            let guard = db.checked_lock().expect("global test protocol database must be unlocked");
            let mut protocol = efi::protocols::device_path::PROTOCOL_GUID;
            let mut interface = core::ptr::null_mut();
            let status =
                // SAFETY: protocol and interface are valid, aligned pointers to writable local values.
                unsafe { crate::protocols::handle_protocol(DXE_CORE_HANDLE, &raw mut protocol, &raw mut interface) };
            assert_eq!(status, efi::Status::NOT_READY);
            assert!(interface.is_null());
            drop(guard);
        });
    }

    #[test]
    fn install_protocol_interface_should_install_protocol_interface() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            assert_ne!(handle, core::ptr::null_mut::<c_void>());
            let test_instance = ProtocolInstance {
                interface: interface1,
                opened_by_driver: false,
                opened_by_exclusive: false,
                non_removable: false,
                usage: Vec::new(),
            };
            let key = handle as usize;
            let mut db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_instance = db.handles.get_mut(&key).unwrap();
            let created_instance = protocol_instance.get(&OrdGuid(guid1)).unwrap();
            assert_eq!(test_instance.interface, created_instance.interface);
        });
    }

    #[test]
    fn uninstall_protocol_interface_should_uninstall_protocol_interface() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let key = handle as usize;

            SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle, guid1, interface1).unwrap();

            let mut db = SPIN_LOCKED_PROTOCOL_DB.lock();
            assert!(db.handles.get_mut(&key).is_none());
        });
    }

    #[test]
    fn uninstall_protocol_interface_should_give_access_denied_if_interface_in_use() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let key = handle as usize;

            // fish out the created instance, and add a fake ProtocolUsingAgent to simulate the
            // protocol being "driver::OPEN_PROTOCOL_BY_DRIVER"
            let mut instance =
                SPIN_LOCKED_PROTOCOL_DB.lock().handles.get_mut(&key).unwrap().remove(&OrdGuid(guid1)).unwrap();

            instance.usage.push(OpenProtocolInformation {
                agent_handle: None,
                controller_handle: None,
                attributes: driver::OPEN_PROTOCOL_BY_DRIVER,
                open_count: 1,
            });

            SPIN_LOCKED_PROTOCOL_DB.lock().handles.get_mut(&key).unwrap().insert(OrdGuid(guid1), instance);

            let err = SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle, guid1, interface1);
            assert_eq!(err, Err(EfiError::AccessDenied));

            let mut db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_instance = db.handles.get_mut(&key).unwrap();
            assert!(protocol_instance.contains_key(&OrdGuid(guid1)));
        });
    }

    #[test]
    fn set_protocol_non_removable_should_set_and_clear_flag() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            assert_eq!(Ok(false), SPIN_LOCKED_PROTOCOL_DB.is_protocol_non_removable(handle1, guid1));

            assert_eq!(Ok(()), SPIN_LOCKED_PROTOCOL_DB.set_protocol_non_removable(handle1, guid1, true));

            assert_eq!(Ok(true), SPIN_LOCKED_PROTOCOL_DB.is_protocol_non_removable(handle1, guid1));

            assert_eq!(Ok(()), SPIN_LOCKED_PROTOCOL_DB.set_protocol_non_removable(handle1, guid1, false));

            assert_eq!(Ok(false), SPIN_LOCKED_PROTOCOL_DB.is_protocol_non_removable(handle1, guid1));
        });
    }

    #[test]
    fn non_removable_accessors_should_reject_bad_handle_or_protocol() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let uuid2 = Uuid::from_str("39578142-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            assert_eq!(
                Err(EfiError::NotFound),
                SPIN_LOCKED_PROTOCOL_DB.set_protocol_non_removable(handle1, guid2, true)
            );
            assert_eq!(Err(EfiError::NotFound), SPIN_LOCKED_PROTOCOL_DB.is_protocol_non_removable(handle1, guid2));

            let handle2 = (handle1 as usize + 1) as efi::Handle;
            assert_eq!(
                Err(EfiError::InvalidParameter),
                SPIN_LOCKED_PROTOCOL_DB.set_protocol_non_removable(handle2, guid1, true)
            );
            assert_eq!(
                Err(EfiError::InvalidParameter),
                SPIN_LOCKED_PROTOCOL_DB.is_protocol_non_removable(handle2, guid1)
            );

            // NOTE: the check is in core_uninstall_protocol_interface; the DB layer does not check the flag
            assert_eq!(Ok(()), SPIN_LOCKED_PROTOCOL_DB.set_protocol_non_removable(handle1, guid1, true));
            assert_eq!(Ok(()), SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle1, guid1, interface1));
        });
    }

    #[test]
    fn uninstall_protocol_interface_should_give_not_found_if_not_found() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let uuid2 = Uuid::from_str("9c5dca1d-ac0f-46db-9eba-2bc961c711a2").unwrap();
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface2: *mut c_void = 0x4321 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            let err = SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle, guid2, interface1);
            assert_eq!(err, Err(EfiError::NotFound));

            let err = SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle, guid1, interface2);
            assert_eq!(err, Err(EfiError::NotFound));
        });
    }

    #[test]
    fn locate_handle_should_locate_handles() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let uuid2 = Uuid::from_str("9c5dca1d-ac0f-46db-9eba-2bc961c711a2").unwrap();
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface2: *mut c_void = 0x4321 as *mut c_void;

            let uuid3 = Uuid::from_str("2a32017e-7e6b-4563-890d-fff945530438").unwrap();
            let guid3 = efi::Guid::from_bytes(uuid3.as_bytes());

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            assert_eq!(
                handle1,
                SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(Some(handle1), guid2, interface2).unwrap().0
            );
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle4, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            assert_eq!(
                handle4,
                SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(Some(handle4), guid2, interface2).unwrap().0
            );

            let handles = SPIN_LOCKED_PROTOCOL_DB.locate_handles(None).unwrap();
            for handle in [handle1, handle2, handle3, handle4] {
                assert!(handles.contains(&handle));
            }

            let handles = SPIN_LOCKED_PROTOCOL_DB.locate_handles(Some(guid2)).unwrap();
            for handle in [handle1, handle4] {
                assert!(handles.contains(&handle));
            }
            for handle in [handle2, handle3] {
                assert!(!handles.contains(&handle));
            }

            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.locate_handles(Some(guid3)), Err(EfiError::NotFound));
        });
    }

    #[test]
    fn locate_handles_should_return_handles_in_creation_order() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            SPIN_LOCKED_PROTOCOL_DB.lock().enable_handle_hashing();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let mut created_handles = Vec::new();
            for _ in 0..100 {
                let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                created_handles.push(handle);
            }

            let handles = SPIN_LOCKED_PROTOCOL_DB.locate_handles(Some(guid1)).unwrap();
            assert_eq!(handles, created_handles);
            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.locate_handles(None).unwrap(), created_handles);
        });
    }

    #[test]
    fn validate_handle_should_validate_good_handles_and_reject_bad_ones() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.validate_handle(handle1), Ok(()));
            let handle2 = (handle1 as usize + 1) as efi::Handle;
            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.validate_handle(handle2), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn validate_handle_empty_handles_are_invalid() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(handle1, guid1, interface1).unwrap();
            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.validate_handle(handle1), Err(EfiError::InvalidParameter));
        });
    }

    #[test]
    fn add_protocol_usage_should_update_protocol_usages() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            //Adding a usage
            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), driver::OPEN_PROTOCOL_GET)
                .unwrap();
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            drop(protocol_db);

            //Adding the exact same usage should not create a new usage; it should update open_count
            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), driver::OPEN_PROTOCOL_GET)
                .unwrap();
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(2, protocol_user_list[0].open_count);
            drop(protocol_db);
        });
    }
    #[test]
    fn add_protocol_usage_by_child_controller() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle4, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            //Adding a usage BY_CHILD_CONTROLLER should succeed.
            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(
                    handle1,
                    guid1,
                    Some(handle2),
                    Some(handle3),
                    driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                )
                .unwrap();
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            drop(protocol_db);

            //Adding a protocol BY_CHILD_CONTROLLER should fail if agent and controller not specified.
            let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                handle1,
                guid1,
                None,
                None,
                driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
            );
            assert_eq!(result, Err(EfiError::InvalidParameter));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            drop(protocol_db);

            //Adding a protocol BY_CHILD_CONTROLLER should fail if controller_handle matches handle.
            let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                handle1,
                guid1,
                Some(handle2),
                Some(handle1),
                driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
            );
            assert_eq!(result, Err(EfiError::InvalidParameter));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            drop(protocol_db);

            //Adding a protocol BY_CHILD_CONTROLLER should succeed even if another agent has protocol open on handle with "exclusive".
            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle4, guid1, Some(handle2), Some(handle1), driver::OPEN_PROTOCOL_EXCLUSIVE)
                .unwrap();
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle4 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            assert_eq!(driver::OPEN_PROTOCOL_EXCLUSIVE, protocol_user_list[0].attributes);
            drop(protocol_db);

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(
                    handle4,
                    guid1,
                    Some(handle2),
                    Some(handle3),
                    driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                )
                .unwrap();
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle4 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(2, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            assert_eq!(1, protocol_user_list[1].open_count);
            assert_eq!(driver::OPEN_PROTOCOL_EXCLUSIVE, protocol_user_list[0].attributes);
            assert_eq!(driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER, protocol_user_list[1].attributes);
            drop(protocol_db);
        });
    }

    fn test_driver_and_exclusive_protocol_usage(test_attributes: u32) {
        println!("Testing add_protocol_usage for attributes: {test_attributes:#x?}");
        static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

        let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
        let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
        let interface1: *mut c_void = 0x1234 as *mut c_void;

        let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle4, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

        //Adding a usage BY_DRIVER should succeed if no other handles are in the database.
        SPIN_LOCKED_PROTOCOL_DB
            .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), test_attributes)
            .unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding the same usage with same attributes again should result in ALREADY_STARTED if it was opened BY_DRIVER.
        if (test_attributes & driver::OPEN_PROTOCOL_BY_DRIVER) != 0 {
            let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                handle1,
                guid1,
                Some(handle2),
                Some(handle3),
                test_attributes,
            );
            assert_eq!(result, Err(EfiError::AlreadyStarted));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            assert_eq!(1, protocol_user_list[0].open_count);
            assert_eq!(test_attributes, protocol_user_list[0].attributes);
            drop(protocol_db);
        }

        //Adding a different usage with BY_DRIVER on same handle should result in ACCESS_DENIED
        let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
            handle1,
            guid1,
            Some(handle4),
            Some(handle3),
            driver::OPEN_PROTOCOL_BY_DRIVER,
        );
        assert_eq!(result, Err(EfiError::AccessDenied));
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding a different usage with EXCLUSIVE should result in ACCESS_DENIED
        let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
            handle1,
            guid1,
            Some(handle4),
            Some(handle3),
            driver::OPEN_PROTOCOL_EXCLUSIVE,
        );
        assert_eq!(result, Err(EfiError::AccessDenied));
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding a usage BY_CHILD_CONTROLLER should result in a new usage record.
        SPIN_LOCKED_PROTOCOL_DB
            .add_protocol_usage(handle1, guid1, Some(handle4), Some(handle3), driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER)
            .unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(2, protocol_user_list.len());
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER, protocol_user_list[1].attributes);
        assert_eq!(1, protocol_user_list[1].open_count);
        drop(protocol_db);
    }

    #[test]
    fn add_protocol_usage_by_driver_and_exclusive() {
        with_locked_state(|| {
            //For this library implementation, BY_DRIVER, EXCLUSIVE, and BY_DRIVER_EXCLUSIVE function identically (except
            //for the contents of the attributes field in the usage record). See note in [`add_protocol_usage()`] above for
            //further discussion.
            for test_attributes in [
                driver::OPEN_PROTOCOL_BY_DRIVER,
                driver::OPEN_PROTOCOL_EXCLUSIVE,
                driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
            ] {
                test_driver_and_exclusive_protocol_usage(test_attributes);
            }
        });
    }

    fn test_handle_get_or_test_protocol_usage(test_attributes: u32) {
        println!("Testing add_protocol_usage for attributes: {test_attributes:#x?}");
        static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

        let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
        let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
        let interface1: *mut c_void = 0x1234 as *mut c_void;

        let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
        let (handle4, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

        //Adding a usage should succeed if no other handles are in the database.
        SPIN_LOCKED_PROTOCOL_DB
            .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), test_attributes)
            .unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding a usage should succeed even if agent_handle is None, but new record should not be added.
        SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(handle1, guid1, None, Some(handle3), test_attributes).unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding a usage should succeed even if agent_handle is None and ControllerHandle is node, but new record should not be added.
        SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(handle1, guid1, None, None, test_attributes).unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(1, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        drop(protocol_db);

        //Adding a usage should succeed even if controller_handle is none, and a new record should be added.
        SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(handle1, guid1, Some(handle2), None, test_attributes).unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(2, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[0].open_count);
        assert_eq!(test_attributes, protocol_user_list[0].attributes);
        assert_eq!(1, protocol_user_list[1].open_count);
        assert_eq!(test_attributes, protocol_user_list[1].attributes);
        drop(protocol_db);

        //Add a BY_DRIVER_EXCLUSIVE usage for testing.
        SPIN_LOCKED_PROTOCOL_DB
            .add_protocol_usage(handle4, guid1, Some(handle2), Some(handle3), driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE)
            .unwrap();

        //Adding a usage should succeed even though the handle is already open BY_DRIVER_EXCLUSIVE
        SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(handle4, guid1, Some(handle2), None, test_attributes).unwrap();
        let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
        let protocol_user_list =
            &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
        assert_eq!(2, protocol_user_list.len());
        assert_eq!(1, protocol_user_list[1].open_count);
        assert_eq!(test_attributes, protocol_user_list[1].attributes);
        drop(protocol_db);
    }

    #[test]
    fn add_protocol_usage_by_handle_get_or_test() {
        with_locked_state(|| {
            for test_attributes in
                [driver::OPEN_PROTOCOL_BY_HANDLE, driver::OPEN_PROTOCOL_GET, driver::OPEN_PROTOCOL_TEST]
            {
                test_handle_get_or_test_protocol_usage(test_attributes);
            }
        });
    }

    #[test]
    fn remove_protocol_usage_should_succeed_regardless_of_attributes() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            for attributes in [
                driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                driver::OPEN_PROTOCOL_BY_DRIVER,
                driver::OPEN_PROTOCOL_BY_HANDLE,
                driver::OPEN_PROTOCOL_EXCLUSIVE,
                driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
                driver::OPEN_PROTOCOL_GET,
                driver::OPEN_PROTOCOL_TEST,
            ] {
                let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                SPIN_LOCKED_PROTOCOL_DB
                    .add_protocol_usage(handle, guid1, Some(agent), Some(controller), attributes)
                    .unwrap();
                SPIN_LOCKED_PROTOCOL_DB
                    .remove_protocol_usage(handle, guid1, Some(agent), Some(controller), None)
                    .unwrap();
                let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
                let protocol_user_list =
                    &protocol_db.handles.get(&(handle as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
                assert_eq!(0, protocol_user_list.len());
                drop(protocol_db);
            }
        });
    }

    #[test]
    fn remove_protocol_usage_should_remove_only_matching_attributes() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid = efi::Guid::from_bytes(uuid.as_bytes());
            let interface: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (agent1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (agent2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();

            // Add two usages with different attributes
            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle, guid, Some(agent1), Some(controller), driver::OPEN_PROTOCOL_GET)
                .unwrap();
            let result = SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                handle,
                guid,
                Some(agent2),
                Some(controller),
                driver::OPEN_PROTOCOL_EXCLUSIVE,
            );
            assert_eq!(result, Ok(()));

            // OPEN_PROTOCOL_BY_DRIVER should not remove either usage
            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(
                handle,
                guid,
                Some(agent1),
                Some(controller),
                Some(driver::OPEN_PROTOCOL_BY_DRIVER),
            );
            assert_eq!(result, Err(EfiError::NotFound));

            // Remove the GET_PROTOCOL usage
            SPIN_LOCKED_PROTOCOL_DB
                .remove_protocol_usage(handle, guid, Some(agent1), Some(controller), Some(driver::OPEN_PROTOCOL_GET))
                .unwrap();

            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let usage_list = &protocol_db.handles.get(&(handle as usize)).unwrap().get(&OrdGuid(guid)).unwrap().usage;
            assert_eq!(usage_list.len(), 1);
            assert_eq!(usage_list[0].agent_handle, Some(agent2));
            assert_eq!(usage_list[0].attributes, driver::OPEN_PROTOCOL_EXCLUSIVE);

            // Remove the remaining EXCLUSIVE usage
            drop(protocol_db);
            SPIN_LOCKED_PROTOCOL_DB
                .remove_protocol_usage(
                    handle,
                    guid,
                    Some(agent2),
                    Some(controller),
                    Some(driver::OPEN_PROTOCOL_EXCLUSIVE),
                )
                .unwrap();

            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let usage_list = &protocol_db.handles.get(&(handle as usize)).unwrap().get(&OrdGuid(guid)).unwrap().usage;
            assert_eq!(usage_list.len(), 0);
        });
    }

    #[test]
    fn remove_protocol_usage_should_return_not_found_if_usage_not_found() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            let result =
                SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(handle1, guid1, Some(handle3), Some(handle2), None);
            assert_eq!(result, Err(EfiError::NotFound));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            drop(protocol_db);

            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(handle1, guid1, None, Some(handle3), None);
            assert_eq!(result, Err(EfiError::NotFound));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            drop(protocol_db);

            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(handle1, guid1, Some(handle2), None, None);
            assert_eq!(result, Err(EfiError::NotFound));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            drop(protocol_db);

            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(handle1, guid1, None, None, None);
            assert_eq!(result, Err(EfiError::NotFound));
            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let protocol_user_list =
                &protocol_db.handles.get(&(handle1 as usize)).unwrap().get(&OrdGuid(guid1)).unwrap().usage;
            assert_eq!(1, protocol_user_list.len());
            drop(protocol_db);
        });
    }

    #[test]
    fn remove_protocol_usage_should_allow_cleanup_when_agent_handle_is_stale() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid = efi::Guid::from_bytes(uuid.as_bytes());
            let interface: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle, guid, Some(agent), Some(controller), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(agent, guid, interface).unwrap();

            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(
                handle,
                guid,
                Some(agent),
                Some(controller),
                Some(driver::OPEN_PROTOCOL_BY_DRIVER),
            );
            assert_eq!(result, Ok(()));

            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let usage_list = &protocol_db.handles.get(&(handle as usize)).unwrap().get(&OrdGuid(guid)).unwrap().usage;
            assert_eq!(usage_list.len(), 0);
            drop(protocol_db);
        });
    }

    #[test]
    fn remove_protocol_usage_should_allow_cleanup_when_controller_handle_is_stale() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid = efi::Guid::from_bytes(uuid.as_bytes());
            let interface: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid, interface).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle, guid, Some(agent), Some(controller), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            SPIN_LOCKED_PROTOCOL_DB.uninstall_protocol_interface(controller, guid, interface).unwrap();

            let result = SPIN_LOCKED_PROTOCOL_DB.remove_protocol_usage(
                handle,
                guid,
                Some(agent),
                Some(controller),
                Some(driver::OPEN_PROTOCOL_BY_DRIVER),
            );
            assert_eq!(result, Ok(()));

            let protocol_db = SPIN_LOCKED_PROTOCOL_DB.lock();
            let usage_list = &protocol_db.handles.get(&(handle as usize)).unwrap().get(&OrdGuid(guid)).unwrap().usage;
            assert_eq!(usage_list.len(), 0);
            drop(protocol_db);
        });
    }

    #[test]
    fn add_protocol_usage_should_succeed_after_remove_protocol_usage() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle4, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle1, guid1, Some(handle2), Some(handle3), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            //adding it again with different agent handle should fail with access denied.
            assert_eq!(
                SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                    handle1,
                    guid1,
                    Some(handle4),
                    Some(handle3),
                    driver::OPEN_PROTOCOL_BY_DRIVER
                ),
                Err(EfiError::AccessDenied)
            );

            SPIN_LOCKED_PROTOCOL_DB
                .remove_protocol_usage(
                    handle1,
                    guid1,
                    Some(handle2),
                    Some(handle3),
                    Some(driver::OPEN_PROTOCOL_BY_DRIVER),
                )
                .unwrap();

            //adding it again with different agent handle should succeed.
            assert_eq!(
                SPIN_LOCKED_PROTOCOL_DB.add_protocol_usage(
                    handle1,
                    guid1,
                    Some(handle4),
                    Some(handle3),
                    driver::OPEN_PROTOCOL_BY_DRIVER
                ),
                Ok(())
            );
        });
    }

    #[test]
    fn get_open_protocol_information_by_protocol_returns_information() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let attributes_list = [
                driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
                driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                driver::OPEN_PROTOCOL_BY_HANDLE,
                driver::OPEN_PROTOCOL_GET,
                driver::OPEN_PROTOCOL_TEST,
            ];

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let mut test_info = Vec::new();
            for attributes in attributes_list {
                let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                let (controller, _) =
                    SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                test_info.push((Some(agent), Some(controller), attributes));
                SPIN_LOCKED_PROTOCOL_DB
                    .add_protocol_usage(handle, guid1, Some(agent), Some(controller), attributes)
                    .unwrap();
            }

            let open_protocol_info_list =
                SPIN_LOCKED_PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, guid1).unwrap();
            assert_eq!(attributes_list.len(), test_info.len());
            assert_eq!(attributes_list.len(), open_protocol_info_list.len());
            for idx in 0..attributes_list.len() {
                assert_eq!(test_info[idx].0, open_protocol_info_list[idx].agent_handle);
                assert_eq!(test_info[idx].1, open_protocol_info_list[idx].controller_handle);
                assert_eq!(test_info[idx].2, open_protocol_info_list[idx].attributes);
                assert_eq!(1, open_protocol_info_list[idx].open_count);
            }
        });
    }

    #[test]
    fn get_open_protocol_information_by_protocol_should_return_not_found_if_handle_or_protocol_not_present() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let uuid2 = Uuid::from_str("98d32ea1-e980-46b5-bb2c-564934c8cce6").unwrap();
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface2: *mut c_void = 0x4321 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (handle2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid2, interface2).unwrap();
            let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle, guid1, Some(agent), Some(controller), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            let result = SPIN_LOCKED_PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, guid2);
            assert_eq!(result, Err(EfiError::NotFound));

            let result = SPIN_LOCKED_PROTOCOL_DB.get_open_protocol_information_by_protocol(handle2, guid1);
            assert_eq!(result, Err(EfiError::NotFound));
        });
    }

    #[test]
    fn to_efi_open_protocol_should_match_source_open_protocol_information_entry() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            SPIN_LOCKED_PROTOCOL_DB
                .add_protocol_usage(handle, guid1, Some(agent), Some(controller), driver::OPEN_PROTOCOL_BY_DRIVER)
                .unwrap();

            for info in SPIN_LOCKED_PROTOCOL_DB.get_open_protocol_information_by_protocol(handle, guid1).unwrap() {
                let efi_info = efi::OpenProtocolInformationEntry::from(info);
                assert_eq!(efi_info.agent_handle, info.agent_handle.unwrap());
                assert_eq!(efi_info.controller_handle, info.controller_handle.unwrap());
                assert_eq!(efi_info.attributes, info.attributes);
                assert_eq!(efi_info.open_count, info.open_count);
            }
        });
    }

    #[test]
    fn get_open_protocol_information_should_return_all_open_protocol_info() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let attributes_list = [
                driver::OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
                driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                driver::OPEN_PROTOCOL_BY_HANDLE,
                driver::OPEN_PROTOCOL_GET,
                driver::OPEN_PROTOCOL_TEST,
            ];

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let mut test_info = Vec::new();
            for attributes in attributes_list {
                let (agent, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                let (controller, _) =
                    SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
                test_info.push((Some(agent), Some(controller), attributes));
                SPIN_LOCKED_PROTOCOL_DB
                    .add_protocol_usage(handle, guid1, Some(agent), Some(controller), attributes)
                    .unwrap();
            }

            let open_protocol_info_list = SPIN_LOCKED_PROTOCOL_DB.get_open_protocol_information(handle).unwrap();
            assert_eq!(attributes_list.len(), test_info.len());
            assert_eq!(open_protocol_info_list.len(), 1);
            #[allow(clippy::needless_range_loop)]
            for idx in 0..attributes_list.len() {
                assert_eq!(guid1, open_protocol_info_list[0].0);
                assert_eq!(test_info[idx].0, open_protocol_info_list[0].1[idx].agent_handle);
                assert_eq!(test_info[idx].1, open_protocol_info_list[0].1[idx].controller_handle);
                assert_eq!(test_info[idx].2, open_protocol_info_list[0].1[idx].attributes);
                assert_eq!(1, open_protocol_info_list[0].1[idx].open_count);
            }
        });
    }

    #[test]
    fn get_interface_for_handle_should_return_the_interface() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            let returned_interface = SPIN_LOCKED_PROTOCOL_DB.get_interface_for_handle(handle, guid1).unwrap();
            assert_eq!(interface1, returned_interface);
        });
    }

    #[test]
    fn get_protocols_on_handle_should_return_protocols_on_handle() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let uuid2 = Uuid::from_str("98d32ea1-e980-46b5-bb2c-564934c8cce6").unwrap();
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface2: *mut c_void = 0x4321 as *mut c_void;

            let (handle, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(Some(handle), guid2, interface2).unwrap();

            let protocol_list = SPIN_LOCKED_PROTOCOL_DB.get_protocols_on_handle(handle).unwrap();
            assert_eq!(protocol_list.len(), 2);
            assert!(protocol_list.contains(&guid1));
            assert!(protocol_list.contains(&guid2));
        });
    }

    #[test]
    fn locate_protocol_should_return_protocol() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let uuid2 = Uuid::from_str("98d32ea1-e980-46b5-bb2c-564934c8cce6").unwrap();
            let guid2 = efi::Guid::from_bytes(uuid2.as_bytes());
            let interface2: *mut c_void = 0x4321 as *mut c_void;

            SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid2, interface2).unwrap();

            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.locate_protocol(guid1), Ok(interface1));
            assert_eq!(SPIN_LOCKED_PROTOCOL_DB.locate_protocol(guid2), Ok(interface2));
        });
    }

    #[test]
    fn register_protocol_notify_should_register_protocol_notify() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());

            let event = 0x1234 as *mut c_void;
            let result = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event);
            assert!(result.is_ok());
            assert!(!result.unwrap().is_null());

            {
                let notifications = &SPIN_LOCKED_PROTOCOL_DB.lock().notifications;
                assert_eq!(notifications.len(), 1);
                let notify_list = notifications.get(&OrdGuid(guid1)).unwrap();
                assert_eq!(notify_list.len(), 1);
                assert_eq!(notify_list[0].event, event);
                assert_eq!(notify_list[0].fresh_handles.len(), 0);
                assert_eq!(notify_list[0].registration, result.unwrap());
            }

            let event2 = 0x4321 as *mut c_void;
            let result = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event2);
            assert!(result.is_ok());
            assert!(!result.unwrap().is_null());

            {
                let notifications = &SPIN_LOCKED_PROTOCOL_DB.lock().notifications;
                assert_eq!(notifications.len(), 1);
                let notify_list = notifications.get(&OrdGuid(guid1)).unwrap();
                assert_eq!(notify_list.len(), 2);
                assert_eq!(notify_list[0].event, event);
                assert_eq!(notify_list[0].fresh_handles.len(), 0);

                assert_eq!(notify_list[1].event, event2);
                assert_eq!(notify_list[1].fresh_handles.len(), 0);
                assert_eq!(notify_list[1].registration, result.unwrap());
            }
        });
    }
    #[test]
    fn install_protocol_interface_should_return_registered_notifies() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let event = 0x8765 as *mut c_void;
            let reg1 = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event).unwrap();
            let event2 = 0x4321 as *mut c_void;
            let reg2 = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event2).unwrap();

            let result = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1);
            assert!(result.is_ok());
            let result = result.unwrap();
            let notify_list = result.1;
            assert_eq!(notify_list.len(), 2);
            assert_eq!(notify_list[0].event, event);
            assert_eq!(notify_list[0].fresh_handles.len(), 1);
            assert!(notify_list[0].fresh_handles.contains(&result.0));
            assert_eq!(notify_list[0].registration, reg1);

            assert_eq!(notify_list[1].event, event2);
            assert_eq!(notify_list[1].fresh_handles.len(), 1);
            assert!(notify_list[1].fresh_handles.contains(&result.0));
            assert_eq!(notify_list[1].registration, reg2);
        });
    }

    #[test]
    fn register_protocol_notify_should_seed_existing_handles() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            // Create existing protocol
            let existing_handle =
                SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap().0;

            // Register for notification
            let event = 0x8765 as *mut c_void;
            let reg = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event).unwrap();

            // First call after register should return handle to existing protocol
            let next = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg).unwrap();
            assert_eq!(next, Some(existing_handle));

            // Second call should return no more protocols
            let next = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg).unwrap();
            assert_eq!(next, None);
        });
    }

    #[test]
    fn unregister_protocol_notifies_should_unregister_protocol_notifies() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let event = 0x8765 as *mut c_void;
            SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event).unwrap();
            let event2 = 0x4321 as *mut c_void;
            SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event2).unwrap();

            let (_, notifies) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            let events = notifies.iter().map(|x| x.event).collect();

            SPIN_LOCKED_PROTOCOL_DB.unregister_protocol_notify_events(events).unwrap();

            let (_, notifies) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            assert_eq!(notifies.len(), 0);
        });
    }

    #[test]
    fn next_handle_for_registration_should_return_next_handle_for_registration() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let event = 0x8765 as *mut c_void;
            let reg1 = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event).unwrap();
            let event2 = 0x4321 as *mut c_void;
            let reg2 = SPIN_LOCKED_PROTOCOL_DB.register_protocol_notify(guid1, event2).unwrap();

            let hnd1 = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap().0;
            let hnd2 = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap().0;
            let hnd3 = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap().0;

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg1).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd1);

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg1).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd2);

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg1).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd3);

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg2).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd1);

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg2).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd2);

            let result = SPIN_LOCKED_PROTOCOL_DB.next_handle_for_registration(reg2).unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap(), hnd3);
        });
    }

    #[test]
    fn get_child_handles_should_return_child_handles() {
        with_locked_state(|| {
            static SPIN_LOCKED_PROTOCOL_DB: SpinLockedProtocolDb = SpinLockedProtocolDb::new();

            let uuid1 = Uuid::from_str("0e896c7a-57dc-4987-bc22-abc3a8263210").unwrap();
            let guid1 = efi::Guid::from_bytes(uuid1.as_bytes());
            let interface1: *mut c_void = 0x1234 as *mut c_void;

            let (controller, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (driver, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (child1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (child2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (child3, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (_notchild1, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();
            let (_notchild2, _) = SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(None, guid1, interface1).unwrap();

            for child in [child3, child1, child2] {
                SPIN_LOCKED_PROTOCOL_DB
                    .add_protocol_usage(
                        controller,
                        guid1,
                        Some(driver),
                        Some(child),
                        driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                    )
                    .unwrap();
            }

            let guid2 = efi::Guid::from_bytes(&[0x42; 16]);
            SPIN_LOCKED_PROTOCOL_DB.install_protocol_interface(Some(controller), guid2, interface1).unwrap();
            for child in [child3, child1] {
                SPIN_LOCKED_PROTOCOL_DB
                    .add_protocol_usage(
                        controller,
                        guid2,
                        Some(driver),
                        Some(child),
                        driver::OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
                    )
                    .unwrap();
            }

            let child_list = SPIN_LOCKED_PROTOCOL_DB.get_child_handles(controller).unwrap();
            assert_eq!(child_list, vec![child1, child2, child3]);
        });
    }
}
