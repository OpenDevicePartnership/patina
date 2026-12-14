//! UEFI Boot Services trait definition and implementations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#[cfg(feature = "global_allocator")]
pub mod global_allocator;

pub mod allocation;
pub mod boxed;
pub mod protocol_handler;
pub mod tpl;

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

use crate::base::c_ptr::{self, CMutPtr, CMutRef, CPtr, PtrMetadata};
use alloc::vec::Vec;
use core::{
    any,
    ffi::c_void,
    fmt::Debug,
    mem::{self, MaybeUninit},
    option::Option,
    ptr::{self, NonNull},
};
use spin::Once;

use crate::standard::efi::{self, protocols::device_path::Protocol};

use crate::uefi::event::{EventNotifyCallback, EventTimerType, EventType};
use crate::{base::protocol::ProtocolInterface, log_debug_assert, uefi::memory::EfiMemoryType};
use allocation::{AllocType, MemoryMap};
use boxed::BootServicesBox;
use protocol_handler::{HandleSearchType, Registration};
use tpl::{Tpl, TplGuard};

/// This is the boot services used in the UEFI.
pub struct StandardBootServices {
    efi_boot_services: Once<*mut efi::BootServices>,
}

// Safety: efi::BootServices is not Sync/Send automatically due to the use of *mut c_void as part of function signatures
// within the struct. Those pointers are only used by spec-defined APIs. With respect to the efi_boot_services pointer
// itself, that is protected by the Once wrapper, and is not expected to change once initialized.
unsafe impl Sync for StandardBootServices {}
// Safety: See Sync impl above.
unsafe impl Send for StandardBootServices {}

impl StandardBootServices {
    /// Create a new `StandardBootServices` with the provided [`efi::BootServices`].
    pub fn new(efi_boot_services: *mut efi::BootServices) -> Self {
        let this = Self::new_uninit();
        this.init(efi_boot_services);
        this
    }

    /// Create a new `StandardBootServices` that has not been initialized.
    pub const fn new_uninit() -> Self {
        StandardBootServices { efi_boot_services: Once::new() }
    }

    /// Initialize the `StandardBootServices`.
    pub fn init(&self, efi_boot_services: *mut efi::BootServices) {
        // This struct never mutate the efi_boot_services.
        self.efi_boot_services.call_once(|| efi_boot_services);
    }

    /// Return true if `StandardBootServices` is initialized.
    pub fn is_init(&self) -> bool {
        self.efi_boot_services.is_completed()
    }

    // Returns the boot services pointer if initialized, panics otherwise.
    fn as_mut_ptr(&self) -> *mut efi::BootServices {
        *self.efi_boot_services.get().expect("Standard Boot Services is not initialized!")
    }
}

impl AsRef<StandardBootServices> for StandardBootServices {
    fn as_ref(&self) -> &StandardBootServices {
        self
    }
}

impl Clone for StandardBootServices {
    fn clone(&self) -> Self {
        if let Some(efi_boot_services) = self.efi_boot_services.get() {
            StandardBootServices::new(*efi_boot_services)
        } else {
            StandardBootServices::new_uninit()
        }
    }
}

impl Debug for StandardBootServices {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if !self.is_init() {
            return f.debug_struct("StandardBootServices").field("efi_boot_services", &"Not Initialized").finish();
        }

        // SAFETY: assume that boot services struct is not being externally modified while static reference is in use
        // In this case, if the struct is being modified, the debug print may be inaccurate, but it won't cause
        // undefined behavior beyond that.
        let bs = unsafe { &*self.as_mut_ptr() };
        f.debug_struct("StandardBootServices")
            .field("create_event", &bs.create_event)
            .field("create_event_ex", &bs.create_event_ex)
            .field("close_event", &bs.close_event)
            .field("signal_event", &bs.signal_event)
            .field("wait_for_event", &bs.wait_for_event)
            .field("check_event", &bs.check_event)
            .field("set_timer", &bs.set_timer)
            .field("raise_tpl", &bs.raise_tpl)
            .field("restore_tpl", &bs.restore_tpl)
            .field("allocate_page", &bs.allocate_pages)
            .field("free_pages", &bs.free_pages)
            .field("get_memory_map", &bs.get_memory_map)
            .field("allocate_pool", &bs.allocate_pool)
            .field("free_pool", &bs.free_pool)
            .field("install_protocol_interface", &bs.install_protocol_interface)
            .field("uninstall_protocol_interface", &bs.uninstall_protocol_interface)
            .field("reinstall_protocol_interface", &bs.reinstall_protocol_interface)
            .field("register_protocol_notify", &bs.register_protocol_notify)
            .field("locate_handle", &bs.locate_handle)
            .field("handle_protocol", &bs.handle_protocol)
            .field("locate_device_path", &bs.locate_device_path)
            .field("open_protocol", &bs.open_protocol)
            .field("close_protocol", &bs.close_protocol)
            .field("open_protocol_information", &bs.open_protocol_information)
            .field("connect_controller", &bs.connect_controller)
            .field("disconnect_controller", &bs.disconnect_controller)
            .field("protocols_per_handle", &bs.protocols_per_handle)
            .field("locate_handle_buffer", &bs.locate_handle_buffer)
            .field("locate_protocol", &bs.locate_protocol)
            .field("install_multiple_protocol_interfaces", &bs.install_multiple_protocol_interfaces)
            .field("uninstall_multiple_protocol_interfaces", &bs.uninstall_multiple_protocol_interfaces)
            .field("load_image", &bs.load_image)
            .field("start_image", &bs.start_image)
            .field("unload_image", &bs.unload_image)
            .field("exit", &bs.exit)
            .field("exit_boot_services", &bs.exit_boot_services)
            .field("set_watchdog_timer", &bs.set_watchdog_timer)
            .field("stall", &bs.stall)
            .field("copy_mem", &bs.copy_mem)
            .field("set_mem", &bs.set_mem)
            .field("get_next_monotonic_count", &bs.get_next_monotonic_count)
            .field("install_configuration_table", &bs.install_configuration_table)
            .field("calculate_crc32", &bs.calculate_crc32)
            .finish()
    }
}

/// Functions that are available *before* a successful call to `EFI_BOOT_SERVICES.ExitBootServices()`.
#[cfg_attr(any(test, feature = "mockall"), automock)]
#[allow(clippy::needless_lifetimes)] //https://github.com/rust-lang/rust-clippy/issues/6622
pub trait BootServices {
    /// Create an event.
    ///
    /// [UEFI Spec Documentation: 7.1.1. EFI_BOOT_SERVICES.CreateEvent()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-createevent)
    fn create_event<T>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<T>>,
        notify_context: T,
    ) -> Result<efi::Event, efi::Status>
    where
        T: CPtr<'static> + 'static,
    {
        //SAFETY: ['StaticPtr`] generic is used to guaranteed that rust borowing and rules are meet.
        unsafe {
            self.create_event_unchecked(
                event_type,
                notify_tpl,
                mem::transmute::<
                    Option<unsafe extern "efiapi" fn(*mut c_void, T)>,
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut <T as c_ptr::CPtr<'_>>::Type)>,
                >(notify_function),
                notify_context.into_ptr() as *mut T::Type,
            )
        }
    }

    /// Use [`BootServices::create_event`] when possible.
    ///
    /// # Safety
    ///
    /// When calling this method, you have to make sure that *`notify_context`* pointer is **null** or all of the following is true:
    /// * The pointer must be properly aligned.
    /// * It must be "dereferenceable" into type `T`
    /// * It must remain a valid pointer for the lifetime of the event.
    /// * You must enforce Rust’s borrowing[^borrowing rules] rules rules.
    ///
    /// [^borrowing rules]:
    /// [Rust By Example Book: 15.3. Borrowing](https://doc.rust-lang.org/beta/rust-by-example/scope/borrow.html)
    unsafe fn create_event_unchecked<T: Sized + 'static>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<*mut T>>,
        notify_context: *mut T,
    ) -> Result<efi::Event, efi::Status>;

    /// Create an event in a group.
    ///
    /// [UEFI Spec Documentation: 7.1.2. EFI_BOOT_SERVICES.CreateEventEx()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-createeventex)
    fn create_event_ex<T>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<T>>,
        notify_context: T,
        event_group: &'static efi::Guid,
    ) -> Result<efi::Event, efi::Status>
    where
        T: CPtr<'static> + 'static,
    {
        //SAFETY: [`StaticPtr`] generic is used to guaranteed that rust borowing and rules are meet.
        unsafe {
            self.create_event_ex_unchecked(
                event_type,
                notify_tpl,
                mem::transmute::<
                    Option<unsafe extern "efiapi" fn(*mut c_void, T)>,
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut <T as c_ptr::CPtr<'_>>::Type)>,
                >(notify_function),
                notify_context.into_ptr() as *mut <T as CPtr>::Type,
                event_group,
            )
        }
    }

    /// Use [`BootServices::create_event_ex`] when possible.
    ///
    /// # Safety
    ///
    /// Make sure to comply to the same constraint as [`BootServices::create_event_unchecked`]
    unsafe fn create_event_ex_unchecked<T: Sized + 'static>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<*mut T>>,
        notify_context: *mut T,
        event_group: &'static efi::Guid,
    ) -> Result<efi::Event, efi::Status>;

    /// Close an event.
    ///
    /// [UEFI Spec Documentation: 7.1.3. EFI_BOOT_SERVICES.CloseEvent()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-closeevent)
    ///
    /// Note: It is safe to call *`close_event`* in the notify function.
    fn close_event(&self, event: efi::Event) -> Result<(), efi::Status>;

    /// Signals an event.
    ///
    /// [UEFI Spec Documentation: 7.1.4. EFI_BOOT_SERVICES.SignalEvent()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-signalevent)
    fn signal_event(&self, event: efi::Event) -> Result<(), efi::Status>;

    /// Stops execution until an event is signaled.
    ///
    /// [UEFI Spec Documentation: 7.1.5. EFI_BOOT_SERVICES.WaitForEvent()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-waitforevent)
    fn wait_for_event(&self, events: &mut [efi::Event]) -> Result<usize, efi::Status>;

    /// Checks whether an event is in the signaled state.
    ///
    /// [UEFI Spec Documentation: 7.1.6. EFI_BOOT_SERVICES.CheckEvent()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-checkevent)
    fn check_event(&self, event: efi::Event) -> Result<(), efi::Status>;

    /// Sets the type of timer and the trigger time for a timer event.
    ///
    /// [UEFI Spec Documentation: 7.1.7. EFI_BOOT_SERVICES.SetTimer()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-settimer)
    fn set_timer(&self, event: efi::Event, timer_type: EventTimerType, trigger_time: u64) -> Result<(), efi::Status>;

    /// Raises a task's priority level and returns a [`TplGuard`] that will restore the tpl when dropped.
    ///
    /// See [`BootServices::raise_tpl`] and [`BootServices::restore_tpl`] for more details.
    fn raise_tpl_guarded<'a>(&'a self, tpl: Tpl) -> TplGuard<'a, Self> {
        TplGuard { boot_services: self, restore_tpl: self.raise_tpl(tpl) }
    }

    /// Raises a task’s priority level and returns its previous level.
    ///
    /// [UEFI Spec Documentation: 7.1.8. EFI_BOOT_SERVICES.RaiseTPL()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-raisetpl)
    fn raise_tpl(&self, tpl: Tpl) -> Tpl;

    /// Restores a task’s priority level to its previous value.
    ///
    /// [UEFI Spec Documentation: 7.1.9. EFI_BOOT_SERVICES.RestoreTPL()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-restoretpl)
    fn restore_tpl(&self, tpl: Tpl);

    /// Allocates memory pages from the system.
    ///
    /// [UEFI Spec Documentation: 7.2.1. EFI_BOOT_SERVICES.AllocatePages()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-allocatepages)
    fn allocate_pages(
        &self,
        alloc_type: AllocType,
        memory_type: EfiMemoryType,
        nb_pages: usize,
    ) -> Result<usize, efi::Status>;

    /// Frees memory pages.
    ///
    /// [UEFI Spec Documentation: 7.2.2.
    /// EFI_BOOT_SERVICES.FreePages()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-freepages)
    ///
    /// # Safety
    ///
    /// `address` must be a valid physical address corresponding to a previously
    /// allocated page range from [`Self::allocate_pages`]. The caller must have
    /// exclusive ownership of the memory being freed.
    unsafe fn free_pages(&self, address: usize, nb_pages: usize) -> Result<(), efi::Status>;

    /// Returns the current memory map.
    ///
    /// [UEFI Spec Documentation: 7.2.3. EFI_BOOT_SERVICES.GetMemoryMap()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-getmemorymap)
    fn get_memory_map<'a>(&'a self) -> Result<MemoryMap<'a, Self>, (efi::Status, usize)>;

    /// Allocates pool memory.
    ///
    /// [UEFI Spec Documentation: 7.2.4. EFI_BOOT_SERVICES.AllocatePool()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-allocatepool)
    fn allocate_pool(&self, pool_type: EfiMemoryType, size: usize) -> Result<*mut u8, efi::Status>;

    /// Allocates pool memory casted as given type.
    fn allocate_pool_for_type<T: 'static + Sized>(&self, pool_type: EfiMemoryType) -> Result<*mut T, efi::Status> {
        let ptr = self.allocate_pool(pool_type, mem::size_of::<T>())?;
        Ok(ptr.cast::<T>())
    }

    /// Returns pool memory to the system.
    ///
    /// [UEFI Spec Documentation: 7.2.5. EFI_BOOT_SERVICES.FreePool()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-freepool)
    ///
    /// # Safety
    ///
    /// `buffer` must be a valid pointer pointing to valid readable memory previously allocated from
    /// [`Self::allocate_pool`]. This is needed to locate allocation signatures. The current
    /// implementation does not track allocations, so the caller is responsible for ensuring the
    /// pointer is valid.
    unsafe fn free_pool(&self, buffer: *mut u8) -> Result<(), efi::Status>;

    /// Installs a protocol interface on a device handle.
    /// If the handle does not exist, it is created and added to the list of handles in the system.
    ///
    /// [UEFI Spec Documentation: 7.3.2. EFI_BOOT_SERVICES.InstallProtocolInterface()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-installprotocolinterface)
    ///
    /// ## Example
    /// ```rust ignore
    /// let key = match static_boot_services().install_protocol_interface(
    ///     Some(handle),
    ///     Box::new(protocol_interface),
    /// ) {
    ///     Ok((_handle, key)) => key,
    ///     Err((protocol_interface_box, status)) => return Err(status),
    /// };
    /// Ok(key)
    /// ```
    ///
    fn install_protocol_interface<T, R>(
        &self,
        handle: Option<efi::Handle>,
        protocol_interface: R,
    ) -> Result<(efi::Handle, PtrMetadata<'static, R>), efi::Status>
    where
        R: CMutRef<'static, Type = T> + 'static,
        T: ProtocolInterface + 'static,
    {
        let key = protocol_interface.into_metadata();

        let protocol_interface_ptr = match mem::size_of::<T>() {
            0 => ptr::null_mut(),
            _ => key.ptr_value.cast::<c_void>().cast_mut(),
        };

        // SAFETY: This is safe because ProtocolInterface provide the right guid for the interface.
        unsafe {
            match self.install_protocol_interface_unchecked(handle, &T::PROTOCOL_GUID, protocol_interface_ptr) {
                Ok(handle) => Ok((handle, key)),
                Err(status) => {
                    _ = key.try_into_original_ptr();
                    Err(status)
                }
            }
        }
    }

    /// Use [`BootServices::install_protocol_interface`] when possible.
    ///
    /// # Safety
    ///
    /// When calling this method, you have to make sure that if *interface* pointer is non-null, it is adhereing to
    /// the structure associated with the protocol. Throughout the lifetime of the interface reference, the caller
    /// must ensure it remains valid.
    unsafe fn install_protocol_interface_unchecked(
        &self,
        handle: Option<efi::Handle>,
        protocol: &'static efi::Guid,
        interface: *mut c_void,
    ) -> Result<efi::Handle, efi::Status>;

    /// Removes a protocol interface from a device handle.
    ///
    /// [UEFI Spec Documentation: 7.3.3. EFI_BOOT_SERVICES.UninstallProtocolInterface()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-uninstallprotocolinterface)
    #[allow(clippy::not_unsafe_ptr_arg_deref)] //this is triggered by the fact that efi::Handle aliases to c_void, but they are opaque to the caller.
    fn uninstall_protocol_interface<T, R>(
        &self,
        handle: efi::Handle,
        key: PtrMetadata<'static, R>,
    ) -> Result<R, efi::Status>
    where
        R: CMutRef<'static, Type = T> + 'static,
        T: ProtocolInterface + 'static,
    {
        let interface_ptr = match mem::size_of::<T>() {
            0 => ptr::null_mut(),
            _ => key.ptr_value.cast::<c_void>().cast_mut(),
        };

        // SAFETY: This is safe because ProtocolInterface provide the right guid for the interface.
        unsafe { self.uninstall_protocol_interface_unchecked(handle, &T::PROTOCOL_GUID, interface_ptr) }?;

        // SAFETY: Pointer is leak when installed and kept unchanged.
        unsafe { key.try_into_original_ptr() }.ok_or(efi::Status::INVALID_PARAMETER)
    }

    /// Use [`BootServices::uninstall_protocol_interface`] when possible.
    ///
    /// # Safety
    ///
    /// interface must be a valid pointer and be of the type expected by to protocol.
    unsafe fn uninstall_protocol_interface_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &'static efi::Guid,
        interface: *mut c_void,
    ) -> Result<(), efi::Status>;

    /// Reinstalls a protocol interface on a device handle.
    ///
    /// [UEFI Spec Documentation: 7.3.4. EFI_BOOT_SERVICES.ReinstallProtocolInterface()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-reinstallprotocolinterface)
    #[allow(clippy::not_unsafe_ptr_arg_deref)] //this is triggered by the fact that efi::Handle aliases to c_void, but they are opaque to the caller.
    fn reinstall_protocol_interface<T, K, R>(
        &self,
        handle: efi::Handle,
        old_protocol_interface_key: PtrMetadata<'static, K>,
        new_protocol_interface: R,
    ) -> Result<(PtrMetadata<'static, R>, K), efi::Status>
    where
        K: CMutRef<'static, Type = T> + 'static,
        R: CMutRef<'static, Type = T> + 'static,
        T: ProtocolInterface + 'static,
    {
        let new_key = new_protocol_interface.into_metadata();

        let mut old_protocol_interface_ptr = old_protocol_interface_key.ptr_value.cast::<c_void>().cast_mut();
        let mut new_protocol_interface_ptr = new_key.ptr_value.cast::<c_void>().cast_mut();

        if mem::size_of::<T>() == 0 {
            old_protocol_interface_ptr = ptr::null_mut();
            new_protocol_interface_ptr = ptr::null_mut();
        }

        // SAFETY: This is safe because ProtocolInterface provide the right guid for the interface.
        unsafe {
            self.reinstall_protocol_interface_unchecked(
                handle,
                &T::PROTOCOL_GUID,
                old_protocol_interface_ptr,
                new_protocol_interface_ptr,
            )?;
        }
        // SAFETY: Pointer is leak when installed and kept unchanged.
        let old_interface =
            unsafe { old_protocol_interface_key.try_into_original_ptr() }.ok_or(efi::Status::INVALID_PARAMETER)?;
        Ok((new_key, old_interface))
    }

    /// Use [`BootServices::reinstall_protocol_interface`] when possible.
    ///
    /// # Safety
    /// When calling this method, you have to make sure that if *`new_protocol_interface`* pointer is non-null, it is adhereing to
    /// the structure associated with the protocol.
    unsafe fn reinstall_protocol_interface_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &'static efi::Guid,
        old_protocol_interface: *mut c_void,
        new_protocol_interface: *mut c_void,
    ) -> Result<(), efi::Status>;

    /// Creates an event that is to be signaled whenever an interface is installed for a specified protocol.
    ///
    /// [UEFI Spec Documentation: 7.3.5. EFI_BOOT_SERVICES.RegisterProtocolNotify()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-registerprotocolnotify)
    fn register_protocol_notify(
        &self,
        protocol: &'static efi::Guid,
        event: efi::Event,
    ) -> Result<Registration, efi::Status>;

    /// Returns an array of handles that support a specified protocol.
    ///
    /// [UEFI Spec Documentation: 7.3.6. EFI_BOOT_SERVICES.LocateHandle()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locatehandle)
    fn locate_handle<'a>(
        &'a self,
        search_type: HandleSearchType,
    ) -> Result<BootServicesBox<'a, [efi::Handle], Self>, efi::Status>;

    /// Queries a handle to determine if it supports a specified protocol and return a mutable reference to the interface.
    ///
    /// [UEFI Spec Documentation: 7.3.7. EFI_BOOT_SERVICES.HandleProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-handleprotocol)
    ///
    /// # Safety
    /// Make sure to not create multiple mutable reference of interface.
    unsafe fn handle_protocol<T>(&self, handle: efi::Handle) -> Result<&'static mut T, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        // SAFETY: Caller guarantees handle is valid. handle_protocol_maybe_empty performs the FFI call
        // and returns a properly typed pointer or None based on the protocol interface.
        match unsafe { self.handle_protocol_maybe_empty(handle)? } {
            Some(_) if mem::size_of::<T>() == 0 => {
                debug_assert!(false, "Expect null interface. Type {} need to have a size of 0.", any::type_name::<T>());
                Err(efi::Status::INVALID_PARAMETER)
            }
            None if mem::size_of::<T>() > 0 => {
                debug_assert!(
                    false,
                    "Expect non null interface. Type {} need to have a size greater than 0.",
                    any::type_name::<T>()
                );
                Err(efi::Status::INVALID_PARAMETER)
            }
            Some(i) => Ok(i),
            None => {
                // SAFETY: T is a ZST (size == 0). NonNull::dangling() returns a well-aligned,
                // non-null pointer. For ZSTs, reads/writes are zero-sized accesses. Each call
                // produces its own reference, avoiding aliasing violations.
                Ok(unsafe { NonNull::<T>::dangling().as_mut() })
            }
        }
    }

    /// Queries a handle to determine if it supports a specified protocol and return a mutable reference to the interface or None if the interface was null.
    ///
    /// [UEFI Spec Documentation: 7.3.7. EFI_BOOT_SERVICES.HandleProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-handleprotocol)
    ///
    /// # Safety
    /// Make sure to not create multiple mutable reference of interface.
    unsafe fn handle_protocol_maybe_empty<T>(&self, handle: efi::Handle) -> Result<Option<&'static mut T>, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        // SAFETY: handle_protocol_unchecked returns a raw pointer. Converting to *mut T is considered
        // safe based on T::PROTOCOL_GUID ensuring type correctness. as_mut() may return None if the
        // firmware returns null for zero-sized protocols.
        Ok(unsafe { self.handle_protocol_unchecked(handle, &T::PROTOCOL_GUID)?.cast::<T>().as_mut() })
    }

    /// Use [`BootServices::handle_protocol`] when possible.
    ///
    /// # Safety
    ///
    /// caller must handle conversion of the output `c_void` to proper type appropriately.
    unsafe fn handle_protocol_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
    ) -> Result<*mut c_void, efi::Status>;

    /// Locates the handle to a device on the device path that supports the specified protocol.
    ///
    /// [UEFI Spec Documentation: 7.3.8. EFI_BOOT_SERVICES.LocateDevicePath()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locatedevicepath)
    ///
    /// # Safety
    ///
    /// device path mut be valid pointers.
    unsafe fn locate_device_path(
        &self,
        protocol: &efi::Guid,
        device_path: *mut *mut efi::protocols::device_path::Protocol,
    ) -> Result<efi::Handle, efi::Status>;

    /// Queries a handle to determine if it supports a specified protocol.
    /// If the protocol is supported by the handle, it opens the protocol on behalf of the calling agent.
    ///
    /// [UEFI Spec Documentation: 7.3.9. EFI_BOOT_SERVICES.OpenProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-openprotocol)
    ///
    /// # Safety
    ///
    /// Do not create more than one mutable reference to the interface.
    unsafe fn open_protocol<T>(
        &self,
        handle: efi::Handle,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
        attribute: u32,
    ) -> Result<&'static mut T, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        // SAFETY: Caller guarantees handle is valid. open_protocol_maybe_empty performs the FFI call
        // and returns a properly typed pointer or None based on the protocol interface.
        match unsafe { self.open_protocol_maybe_empty::<T>(handle, agent_handle, controller_handle, attribute)? } {
            Some(_) if mem::size_of::<T>() == 0 => {
                debug_assert!(false, "Expect null interface. Type {} need to have a size of 0.", any::type_name::<T>());
                Err(efi::Status::INVALID_PARAMETER)
            }
            None if mem::size_of::<T>() > 0 => {
                debug_assert!(
                    false,
                    "Expect non null interface. Type {} need to have a size greater than 0.",
                    any::type_name::<T>()
                );
                Err(efi::Status::INVALID_PARAMETER)
            }
            Some(i) => Ok(i),
            None => {
                // SAFETY: T is a ZST (size == 0). NonNull::dangling() returns a well-aligned,
                // non-null pointer. For ZSTs, reads/writes are zero-sized accesses. Each call
                // produces its own reference, avoiding aliasing violations.
                Ok(unsafe { NonNull::<T>::dangling().as_mut() })
            }
        }
    }

    /// Queries a handle to determine if it supports a specified protocol.
    /// If the protocol is supported by the handle, it opens the protocol on behalf of the calling agent.
    /// Return a mutable reference to the interface or None if the interface was null.
    ///
    /// [UEFI Spec Documentation: 7.3.9. EFI_BOOT_SERVICES.OpenProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-openprotocol)
    ///
    /// # Safety
    ///
    /// Do not create more than one mutable reference to the interface.
    unsafe fn open_protocol_maybe_empty<T>(
        &self,
        handle: efi::Handle,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
        attribute: u32,
    ) -> Result<Option<&'static mut T>, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        // SAFETY: open_protocol_unchecked returns a raw pointer. Converting to *mut T is considered
        // safe based on T::PROTOCOL_GUID ensuring type correctness. as_mut() may return None if the
        // firmware returns null for zero-sized protocols.
        Ok(unsafe {
            self.open_protocol_unchecked(handle, &T::PROTOCOL_GUID, agent_handle, controller_handle, attribute)?
                .cast::<T>()
                .as_mut()
        })
    }

    /// Use [`BootServices::open_protocol`] when possible.
    ///
    /// # Safety
    ///
    /// When calling this method, you have to make sure that if *`agent_handle`* pointer is non-null.
    unsafe fn open_protocol_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
        attribute: u32,
    ) -> Result<*mut c_void, efi::Status>;

    /// Closes a protocol on a handle that was previously opened.
    ///
    /// [UEFI Spec Documentation: 7.3.10. EFI_BOOT_SERVICES.CloseProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-closeprotocol)
    fn close_protocol(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
    ) -> Result<(), efi::Status>;

    /// Retrieves the list of agents that currently have a protocol interface opened.
    ///
    /// [UEFI Spec Documentation: 7.3.11. EFI_BOOT_SERVICES.OpenProtocolInformation()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-openprotocolinformation)
    fn open_protocol_information<'a>(
        &'a self,
        handle: efi::Handle,
        protocol: &efi::Guid,
    ) -> Result<BootServicesBox<'a, [efi::OpenProtocolInformationEntry], Self>, efi::Status>;

    /// Connects one or more drivers to a controller.
    ///
    /// # Safety
    ///
    /// When calling this method, you have to make sure that *`driver_image_handle`*'s last entry is null per UEFI specification.
    ///
    /// This function assumes that all driver bindings managing the controller remain valid for the duration of this call.
    ///
    /// [UEFI Spec Documentation: 7.3.12. EFI_BOOT_SERVICES.ConnectController()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-connectcontroller)
    unsafe fn connect_controller(
        &self,
        controller_handle: efi::Handle,
        driver_image_handles: Vec<efi::Handle>,
        remaining_device_path: Option<NonNull<Protocol>>,
        recursive: bool,
    ) -> Result<(), efi::Status>;

    /// Disconnects one or more drivers from a controller.
    ///
    /// # Safety
    ///
    /// This function assumes that all driver bindings managing the controller remain valid for the duration of this call.
    ///
    /// [UEFI Spec Documentation: 7.3.13. EFI_BOOT_SERVICES.DisconnectController()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-disconnectcontroller)
    unsafe fn disconnect_controller(
        &self,
        controller_handle: efi::Handle,
        driver_image_handle: Option<efi::Handle>,
        child_handle: Option<efi::Handle>,
    ) -> Result<(), efi::Status>;

    /// Retrieves the list of protocol interface GUIDs that are installed on a handle in a buffer allocated from pool.
    ///
    /// [UEFI Spec Documentation: 7.3.14. EFI_BOOT_SERVICES.ProtocolsPerHandle()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-protocolsperhandle)
    fn protocols_per_handle<'a>(
        &'a self,
        handle: efi::Handle,
    ) -> Result<BootServicesBox<'a, [&'static efi::Guid], Self>, efi::Status>;

    /// Returns an array of handles that support the requested protocol in a buffer allocated from pool.
    ///
    /// [UEFI Spec Documentation: 7.3.15. EFI_BOOT_SERVICES.LocateHandleBuffer()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locatehandlebuffer)
    fn locate_handle_buffer<'a>(
        &'a self,
        search_type: HandleSearchType,
    ) -> Result<BootServicesBox<'a, [efi::Handle], Self>, efi::Status>;

    /// Returns the first protocol instance that matches the given protocol.
    ///
    /// [UEFI Spec Documentation: 7.3.16. EFI_BOOT_SERVICES.LocateProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locateprotocol)
    ///
    /// # Safety
    ///
    /// Make sure to not create multiple mutable reference when using this api.
    unsafe fn locate_protocol<T>(&self, registration: Option<Registration>) -> Result<&'static mut T, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        // SAFETY: Caller guarantees no aliasing. locate_protocol_maybe_empty performs the FFI call
        // and returns a properly typed pointer or None based on the protocol interface.
        match unsafe { self.locate_protocol_maybe_empty(registration)? } {
            Some(_) if mem::size_of::<T>() == 0 => {
                debug_assert!(false, "Expect null interface. Type {} need to have a size of 0.", any::type_name::<T>());
                Err(efi::Status::INVALID_PARAMETER)
            }
            None if mem::size_of::<T>() > 0 => {
                debug_assert!(
                    false,
                    "Expect non null interface. Type {} need to have a size greater than 0.",
                    any::type_name::<T>()
                );
                Err(efi::Status::INVALID_PARAMETER)
            }
            Some(i) => Ok(i),
            None => {
                // SAFETY: T is a ZST (size == 0). NonNull::dangling() returns a well-aligned,
                // non-null pointer. For ZSTs, reads/writes are zero-sized accesses. Each call
                // produces its own reference, avoiding aliasing violations.
                Ok(unsafe { NonNull::<T>::dangling().as_mut() })
            }
        }
    }

    /// Returns the first protocol instance that matches the given protocol or None if the found interface is null.
    ///
    /// [UEFI Spec Documentation: 7.3.16. EFI_BOOT_SERVICES.LocateProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locateprotocol)
    ///
    /// # Safety
    ///
    /// Make sure to not create multiple mutable reference when using this api.
    unsafe fn locate_protocol_maybe_empty<T>(
        &self,
        registration: Option<Registration>,
    ) -> Result<Option<&'static mut T>, efi::Status>
    where
        T: Sized + ProtocolInterface + 'static,
    {
        //SAFETY: The generic ProtocolInterface ensure that the interfaces is the right type for the specified protocol.
        Ok(unsafe {
            self.locate_protocol_unchecked(&T::PROTOCOL_GUID, registration.map_or(ptr::null_mut(), NonNull::as_ptr))?
                .cast::<T>()
                .as_mut()
        })
    }

    /// Returns the first protocol instance that matches the given marker protocol.
    ///
    /// [UEFI Spec Documentation: 7.3.16. EFI_BOOT_SERVICES.LocateProtocol()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-locateprotocol)
    fn locate_protocol_marker(
        &self,
        protocol_guid: &'static efi::Guid,
        registration: Option<Registration>,
    ) -> Result<(), efi::Status> {
        //SAFETY: The generic Protocol ensure that the interfaces is the right type for the specified protocol.
        let interface_ptr = unsafe {
            self.locate_protocol_unchecked(
                protocol_guid,
                registration.map_or(ptr::null_mut(), core::ptr::NonNull::as_ptr),
            )?
        };
        if interface_ptr.is_null() {
            Ok(())
        } else {
            log_debug_assert!("Marker protocol has no data; interface should be null {:?}", protocol_guid);
            Err(efi::Status::INVALID_PARAMETER)
        }
    }

    /// Use [`BootServices::locate_protocol`] when possible.
    ///
    /// # Safety
    ///
    /// Make sure to deref the pointer with the expected Interface and not create multiple mutable references.
    ///
    unsafe fn locate_protocol_unchecked(
        &self,
        protocol: &'static efi::Guid,
        registration: *mut c_void,
    ) -> Result<*mut c_void, efi::Status>;

    /// Load an EFI image from a memory buffer.
    ///
    /// This uses [`Self::load_image`] behind the scene. This function assume that the request is not originating from the boot manager.
    fn load_image_from_source(
        &self,
        parent_image_handle: efi::Handle,
        device_path: Option<NonNull<Protocol>>,
        source_buffer: &[u8],
    ) -> Result<efi::Handle, efi::Status> {
        self.load_image(false, parent_image_handle, device_path, Some(source_buffer))
    }

    /// Load an EFI image from a file.
    ///
    /// This uses [`Self::load_image`] behind the scene. This function assume that the request is not originating from the boot manager.
    fn load_image_from_file(
        &self,
        parent_image_handle: efi::Handle,
        file_device_path: NonNull<Protocol>,
    ) -> Result<efi::Handle, efi::Status> {
        self.load_image(false, parent_image_handle, Some(file_device_path), None)
    }

    /// Loads an EFI image into memory.
    ///
    /// [UEFI Spec Documentation: 7.4.1. EFI_BOOT_SERVICES.LoadImage()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-loadimage)
    fn load_image<'a>(
        &self,
        boot_policy: bool,
        parent_image_handle: efi::Handle,
        device_path: Option<NonNull<Protocol>>,
        source_buffer: Option<&'a [u8]>,
    ) -> Result<efi::Handle, efi::Status>;

    /// Transfers control to a loaded image’s entry point.
    ///
    ///
    ///  [UEFI Spec Documentation: 7.4.2. EFI_BOOT_SERVICES.StartImage()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-startimage)
    ///
    #[allow(clippy::type_complexity)]
    fn start_image<'a>(
        &'a self,
        image_handle: efi::Handle,
    ) -> Result<(), (efi::Status, Option<BootServicesBox<'a, [u8], Self>>)>;

    /// Unloads an image.
    ///
    /// [UEFI Spec Documentation: 7.4.3. EFI_BOOT_SERVICES.UnloadImage()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-unloadimage)
    ///
    fn unload_image(&self, image_handle: efi::Handle) -> Result<(), efi::Status>;

    /// Terminates a loaded EFI image and returns control to boot services.
    ///
    /// `image_handle` is validated by the firmware; if not found,
    /// an error is returned.
    ///
    /// [UEFI Spec Documentation: 7.4.5. EFI_BOOT_SERVICES.Exit()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-exit)
    ///
    /// # Safety
    ///
    /// If `image_handle` is valid and if `exit_data` is `Some`, the contained
    /// buffer is passed to the firmware as a raw pointer and size. The caller
    /// must ensure the buffer remains valid until the firmware consumes it.
    unsafe fn exit<'a>(
        &'a self,
        image_handle: efi::Handle,
        exit_status: efi::Status,
        exit_data: Option<BootServicesBox<'a, [u8], Self>>,
    ) -> Result<(), efi::Status>;

    /// Terminates all boot services.
    ///
    /// [UEFI Spec Documentation: EFI_BOOT_SERVICES.ExitBootServices()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-exitbootservices)
    ///
    /// # Safety Considerations
    ///
    /// This function is not marked `unsafe` because both parameters are safe to accept from
    /// unverified sources:
    /// - `image_handle` is passed through to the firmware which validates it internally.
    /// - `map_key` is validated against the current memory map key; an invalid key causes the call
    ///   to fail gracefully with an error status rather than undefined behavior.
    ///
    /// On successful return, the entire UEFI Boot Services table is no longer callable. Any
    /// subsequent invocation of a boot service function (via this trait or otherwise) is undefined
    /// behavior. Only Runtime Services remain available to the caller after this point.
    fn exit_boot_services(&self, image_handle: efi::Handle, map_key: usize) -> Result<(), efi::Status>;

    /// Sets the system’s watchdog timer.
    ///
    /// Note:
    /// We deliberately choose to ignore the watchdog code and data parameters because we are not using them.
    /// Feel free to add those if needed.
    ///
    /// [UEFI Spec Documentation: 7.5.1. EFI_BOOT_SERVICES.SetWatchdogTimer()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-setwatchdogtimer)
    fn set_watchdog_timer(&self, timeout: usize) -> Result<(), efi::Status>;

    /// Induces a fine-grained stall
    ///
    /// [UEFI Spec Documentation: 7.5.2. EFI_BOOT_SERVICES.Stall()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-stall)
    fn stall(&self, microseconds: usize) -> Result<(), efi::Status>;

    /// Copies the contents of one buffer to another buffer.
    ///
    /// [UEFI Spec Documentation: 7.5.3. EFI_BOOT_SERVICES.CopyMem()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-copymem)
    fn copy_mem<T: 'static>(&self, dest: &mut T, src: &T) {
        // SAFETY: This is safe because refs are valid pointers and the size is trusted from mem size of.
        unsafe {
            self.copy_mem_unchecked(
                core::ptr::from_mut::<T>(dest).cast(),
                core::ptr::from_ref::<T>(src).cast(),
                mem::size_of::<T>(),
            );
        }
    }

    /// Use of [`Self::copy_mem`] is preferable if the context allows it.
    ///
    /// # Safety
    ///
    /// Dest and src must be valid pointer to a continuous chunk of memory of size length.
    unsafe fn copy_mem_unchecked(&self, dest: *mut c_void, src: *const c_void, length: usize);

    /// Fills a buffer with a specified value.
    ///
    /// [UEFI Spec Documentation: 7.5.4. EFI_BOOT_SERVICES.SetMem()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-setmem)
    fn set_mem(&self, buffer: &mut [u8], value: u8);

    /// Returns a monotonically increasing count for the platform.
    ///
    /// [UEFI Spec Documentation: 7.5.5. EFI_BOOT_SERVICES.GetNextMonotonicCount()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-getnextmonotoniccount)
    fn get_next_monotonic_count(&self) -> Result<u64, efi::Status>;

    /// Adds, updates, or removes a configuration table entry from the EFI System Table.
    ///
    /// [UEFI Spec Documentation: 7.5.6. EFI_BOOT_SERVICES.InstallConfigurationTable()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-installconfigurationtable)
    ///
    /// # Safety
    ///
    /// The configuration table value must match the expected type for the guid.
    unsafe fn install_configuration_table<T: CMutPtr<'static> + 'static>(
        &self,
        guid: &efi::Guid,
        table: T,
    ) -> Result<(), efi::Status> {
        // SAFETY: Caller guarantees table type matches guid. into_mut_ptr() provides a valid pointer
        // that remains valid for the lifetime of boot services as constrained by the trait bound.
        unsafe { self.install_configuration_table_unchecked(guid, table.into_mut_ptr().cast::<c_void>()) }
    }

    /// Use [`BootServices::install_configuration_table`] when possible.
    ///
    /// # Safety
    ///
    /// The table pointer must be the right type associated with the guid, and boot services must not outlive the ptr.
    unsafe fn install_configuration_table_unchecked(
        &self,
        guid: &efi::Guid,
        table: *mut c_void,
    ) -> Result<(), efi::Status>;

    /// Computes and returns a 32-bit CRC for a data buffer.
    ///
    /// [UEFI Spec Documentation: 7.5.7. EFI_BOOT_SERVICES.CalculateCrc32()](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html#efi-boot-services-calculatecrc32)
    fn calculate_crc_32<T: 'static>(&self, data: &T) -> Result<u32, efi::Status> {
        // SAFETY: The reference guarantees that the pointer is valid and properly aligned.
        // size_of::<T>() provides the exact size of the data being pointed to.
        unsafe { self.calculate_crc_32_unchecked(core::ptr::from_ref::<T>(data).cast(), mem::size_of::<T>()) }
    }

    /// Use [`BootServices::calculate_crc_32`] when possible.
    ///
    /// # Safety
    ///
    /// data pointer and size must be correct.
    unsafe fn calculate_crc_32_unchecked(&self, data: *const c_void, data_size: usize) -> Result<u32, efi::Status>;
}

/// Clone implementation for `MockBootServices` that creates a new mock with default expectations.
/// `TplMutex` owns its `BootServices` instance, so this Clone impl is needed when passing mocks.
/// Sets up default expectations for `raise_tpl` and `restore_tpl` which are commonly used by `TplMutex`.
#[cfg(any(test, feature = "mockall"))]
impl Clone for MockBootServices {
    fn clone(&self) -> Self {
        let mut mock = Self::new();
        // Set up default expectations for TPL methods used by TplMutex
        mock.expect_raise_tpl().returning(|_| tpl::Tpl::APPLICATION);
        mock.expect_restore_tpl().returning(|_| ());
        mock
    }
}

macro_rules! efi_boot_services_fn {
    ($efi_boot_services:expr, $fn_name:ident) => {{
        match $efi_boot_services.$fn_name {
            f if f as usize == 0 => panic!("Boot services function {} is not initialized.", stringify!($fn_name)),
            f => f,
        }
    }};
}

impl BootServices for StandardBootServices {
    /// # Safety
    ///
    /// If `notify_context` is non-null, the caller must ensure it is properly aligned,
    /// dereferenceable as type `T`, and remains a valid pointer for the entire lifetime of the
    /// created event.
    unsafe fn create_event_unchecked<T: Sized + 'static>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<*mut T>>,
        notify_context: *mut T,
    ) -> Result<efi::Event, efi::Status> {
        let mut event = MaybeUninit::zeroed();
        // SAFETY: If this function pointer is modified in an event callback/interrupt while the read is in progress
        // or if this function is invoked in a callback/interrupt that interrupts an external agent that is modifying
        // the boot services struct, then an incorrect function pointer might be returned that is composed of parts
        // of the pointer from before and after the interrupt. Function pointer read/write operations could consist of
        // several instructions - not necessarily a single atomic operation. The safety of this code therefore relies on
        // the assumption that the boot services struct is not being modified in such a manner, which is true for all
        // known external modifiers of the struct in EDK2. If this code requires stronger guarantees in the future, then
        // synchronization with external modifications may be needed, or the table could be copied to local storage and
        // verified (via CRC) before use with an error returned on mismatch. Present use cases for external modification
        // of boot services don't merit such complexity at this time.
        let create_event = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), create_event) };

        // SAFETY: `notify_context` validity is the caller's responsibility as documented by the `unsafe` on this
        // function. `event` is a local `MaybeUninit` whose address is valid for writes.
        let status = unsafe {
            create_event(
                event_type.into(),
                notify_tpl.into(),
                // Safety: Transmuting function pointer types with matching ABIs and compatible signatures. Both are
                // extern "efiapi" callbacks taking a context pointer - the generic parameter T is erased to c_void for
                // the UEFI FFI interface. Using unsafe blocks within an unsafe block triggers a warning; therefore,
                // it is not used here.
                mem::transmute::<
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut T)>,
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut c_void)>,
                >(notify_function),
                notify_context.cast::<c_void>(),
                event.as_mut_ptr(),
            )
        };
        // SAFETY: If the UEFI call succeeded, event has been initialized by the firmware.
        if status.is_error() { Err(status) } else { Ok(unsafe { event.assume_init() }) }
    }

    /// # Safety
    ///
    /// Same constraints as [`Self::create_event_unchecked`] apply. if `notify_context` is
    /// non-null, it must be properly aligned, dereferenceable as type `T`, and must remain a
    /// valid pointer for the entire lifetime of the created event.
    unsafe fn create_event_ex_unchecked<T: Sized + 'static>(
        &self,
        event_type: EventType,
        notify_tpl: Tpl,
        notify_function: Option<EventNotifyCallback<*mut T>>,
        notify_context: *mut T,
        event_group: &'static efi::Guid,
    ) -> Result<efi::Event, efi::Status> {
        let mut event = MaybeUninit::zeroed();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let create_event_ex = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), create_event_ex) };

        // SAFETY: `notify_context` validity is the caller's responsibility as documented by the
        // `unsafe` on this function. `event_group` is a valid static reference cast to a pointer.
        // `event` is a local `MaybeUninit` whose address is valid for writes.
        let status = unsafe {
            create_event_ex(
                event_type.into(),
                notify_tpl.into(),
                // Safety: Transmuting function pointer types with matching ABIs and compatible signatures. Both are
                // extern "efiapi" callbacks - the generic parameter T is erased to c_void for FFI.
                mem::transmute::<
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut T)>,
                    Option<unsafe extern "efiapi" fn(*mut c_void, *mut c_void)>,
                >(notify_function),
                notify_context.cast::<c_void>(),
                core::ptr::from_ref(event_group),
                event.as_mut_ptr(),
            )
        };
        // SAFETY: If the call succeeded, it is considered initialized.
        if status.is_error() { Err(status) } else { Ok(unsafe { event.assume_init() }) }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn close_event(&self, event: efi::Event) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let close_event = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), close_event) };
        // SAFETY: This function is safe to call with an unverified `event`
        // parameter. The underlying implementation looks up the event by ID in
        // the database and returns a failure status if it is not found. The
        // call requires an unsafe block because r-efi defines close_event as
        // accepting an unsafe extern "efiapi" function pointer.
        match unsafe { close_event(event) } {
            s if s.is_error() => Err(s),
            _ => Ok(()),
        }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn signal_event(&self, event: efi::Event) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let signal_event = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), signal_event) };
        // SAFETY: This function is safe to call with an unverified `event`
        // parameter. The underlying implementation looks up the event by ID in
        // the database and returns a failure status if it is not found. The
        // call requires an unsafe block because r-efi defines signal_event as
        // accepting an unsafe extern "efiapi" function pointer.
        match unsafe { signal_event(event) } {
            s if s.is_error() => Err(s),
            _ => Ok(()),
        }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn wait_for_event(&self, events: &mut [efi::Event]) -> Result<usize, efi::Status> {
        let mut index = MaybeUninit::zeroed();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let wait_for_event = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), wait_for_event) };
        // SAFETY: This function is safe to call with an unverified `event`
        // parameter. The underlying implementation looks up the event by ID in
        // the database and returns a failure status if it is not found. The
        // call requires an unsafe block because r-efi defines wait_for_event as
        // accepting an unsafe extern "efiapi" function pointer.
        let status = unsafe { wait_for_event(events.len(), events.as_mut_ptr(), index.as_mut_ptr()) };
        // SAFETY: If the call succeeded, index has been initialized with the event index.
        if status.is_error() { Err(status) } else { Ok(unsafe { index.assume_init() }) }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn check_event(&self, event: efi::Event) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let check_event = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), check_event) };
        // SAFETY: This function is safe to call with an unverified `event`
        // parameter. The underlying implementation looks up the event by ID in
        // the database and returns a failure status if it is not found. The
        // call requires an unsafe block because r-efi defines check_event as
        // accepting an unsafe extern "efiapi" function pointer.
        match unsafe { check_event(event) } {
            s if s.is_error() => Err(s),
            _ => Ok(()),
        }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn set_timer(&self, event: efi::Event, timer_type: EventTimerType, trigger_time: u64) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let set_timer = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), set_timer) };
        // SAFETY: This function is safe to call with an unverified `event`
        // parameter. The underlying implementation looks up the event by ID in
        // the database and returns a failure status if it is not found. The
        // call requires an unsafe block because r-efi defines set_timer as
        // accepting an unsafe extern "efiapi" function pointer.
        match unsafe { set_timer(event, timer_type.into(), trigger_time) } {
            s if s.is_error() => Err(s),
            _ => Ok(()),
        }
    }

    fn raise_tpl(&self, new_tpl: Tpl) -> Tpl {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let raise_tpl = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), raise_tpl) };
        // SAFETY: The underlying EFI call is safe to call with any TPL value.
        // The function will return the previous TPL value, which is safe to
        // convert into the Rust Tpl type.
        unsafe { raise_tpl(new_tpl.into()).into() }
    }

    fn restore_tpl(&self, old_tpl: Tpl) {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let restore_tpl = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), restore_tpl) };
        // SAFETY: The underlying EFI call is safe to call with any TPL value.
        unsafe { restore_tpl(old_tpl.into()) }
    }

    fn allocate_pages(
        &self,
        alloc_type: AllocType,
        memory_type: EfiMemoryType,
        nb_pages: usize,
    ) -> Result<usize, efi::Status> {
        let mut memory_address = match alloc_type {
            AllocType::Address(address) | AllocType::MaxAddress(address) => address,
            AllocType::AnyPage => 0,
        };
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let allocate_pages = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), allocate_pages) };

        // SAFETY: Although the current function `allocate_pages` is a safe Rust wrapper, the
        // address contained in `AllocType::Address` or `AllocType::MaxAddress` will be dereferenced
        // by the `core_allocate_pages()` during allocation. It is the caller's responsibility to
        // ensure that any address provided in `alloc_type` is valid.
        let status = unsafe {
            allocate_pages(
                alloc_type.into(),
                memory_type.into(),
                nb_pages,
                ptr::addr_of_mut!(memory_address).cast::<u64>(),
            )
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(memory_address),
        }
    }

    /// # Safety
    ///
    /// `address` must be a valid physical address corresponding to a previously allocated page
    /// range from [`BootServices::allocate_pages`], and `nb_pages` must match the number of pages
    /// originally allocated at that address. The caller must have exclusive ownership of the memory
    /// being freed and must not access it after this call.
    unsafe fn free_pages(&self, address: usize, nb_pages: usize) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let free_pages = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), free_pages) };
        // SAFETY: `address` must be a valid physical address corresponding to a previously allocated
        // page range. The caller must have exclusive ownership of the memory being freed.
        match unsafe { free_pages(address as u64, nb_pages) } {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// This is a pure Rust function that does not rely on external input. All
    /// pointer arguments to the underlying `get_memory_map` call are derived
    /// from local variables, so the caller does not need to uphold any safety
    /// invariants.
    fn get_memory_map(&self) -> Result<MemoryMap<'_, Self>, (efi::Status, usize)> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let get_memory_map = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), get_memory_map) };

        let mut memory_map_size = 0;
        let mut map_key = 0;
        let mut descriptor_size = 0;
        let mut descriptor_version = 0;

        // SAFETY: All pointer arguments are derived from local variables declared above,
        // so they are guaranteed to be valid and writable. The memory_map pointer is null,
        // which is valid for a size-query call.
        match unsafe {
            get_memory_map(
                ptr::addr_of_mut!(memory_map_size),
                ptr::null_mut(),
                ptr::addr_of_mut!(map_key),
                ptr::addr_of_mut!(descriptor_size),
                ptr::addr_of_mut!(descriptor_version),
            )
        } {
            s if s == efi::Status::BUFFER_TOO_SMALL => memory_map_size += 0x400, // add more space in case allocation makes the memory map bigger.
            _ => (),
        }

        let buffer = self.allocate_pool(EfiMemoryType::BootServicesData, memory_map_size).map_err(|s| (s, 0))?;

        // SAFETY: All pointer arguments are derived from local variables. The memory_map
        // buffer was allocated via allocate_pool above with sufficient size for the map.
        match unsafe {
            get_memory_map(
                ptr::addr_of_mut!(memory_map_size),
                buffer.cast(),
                ptr::addr_of_mut!(map_key),
                ptr::addr_of_mut!(descriptor_size),
                ptr::addr_of_mut!(descriptor_version),
            )
        } {
            s if s == efi::Status::BUFFER_TOO_SMALL => return Err((s, memory_map_size)),
            s if s.is_error() => return Err((s, 0)),
            _ => (),
        }
        Ok(MemoryMap {
            // SAFETY: buffer was allocated with allocate_pool and size is descriptor_size.
            // The buffer is properly sized and aligned for the memory map descriptors.
            descriptors: unsafe { BootServicesBox::from_raw_parts_mut(buffer.cast(), descriptor_size, self) },
            map_key,
            descriptor_version,
        })
    }

    fn allocate_pool(&self, memory_type: EfiMemoryType, size: usize) -> Result<*mut u8, efi::Status> {
        let mut buffer = ptr::null_mut();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let allocate_pool = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), allocate_pool) };
        // SAFETY: buffer is declared above, we pass the address which guarantees it is a valid pointer.
        // still needed because the API itself is declared unsafe in r-efi.
        let status = unsafe { allocate_pool(memory_type.into(), size, ptr::addr_of_mut!(buffer)) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(buffer.cast::<u8>()),
        }
    }

    /// # Safety
    ///
    /// `buffer` must be a valid pointer pointing to valid readable memory previously allocated from
    /// [`BootServices::allocate_pool`]. The caller must have exclusive ownership of the allocation
    /// being freed and must not use `buffer` after this call.
    unsafe fn free_pool(&self, buffer: *mut u8) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let free_pool = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), free_pool) };
        // SAFETY: The caller is responsible for ensuring `buffer` points to a valid allocation.
        match unsafe { free_pool(buffer.cast::<c_void>()) } {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// # Safety
    ///
    /// Throughout the lifetime of the installed interface, the caller must ensure
    /// that `interface` remains valid.
    unsafe fn install_protocol_interface_unchecked(
        &self,
        handle: Option<efi::Handle>,
        protocol: &'static efi::Guid,
        interface: *mut c_void,
    ) -> Result<efi::Handle, efi::Status> {
        let mut handle = handle.unwrap_or_default();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let install_protocol_interface =
            unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), install_protocol_interface) };
        // SAFETY: `handle` is a local variable whose address is valid. `protocol` is a valid
        // reference cast to a pointer. `interface` validity is the caller's responsibility as
        // documented by the `unsafe` on this function.
        let status = unsafe {
            install_protocol_interface(
                ptr::addr_of_mut!(handle),
                core::ptr::from_ref(protocol).cast_mut(),
                efi::NATIVE_INTERFACE,
                interface,
            )
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(handle),
        }
    }

    /// # Safety
    ///
    /// `interface` must be a valid pointer and be of the type expected by the
    /// protocol. `handle` must refer to a handle on which `protocol` was
    /// previously installed with `interface`.
    unsafe fn uninstall_protocol_interface_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &'static efi::Guid,
        interface: *mut c_void,
    ) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let uninstall_protocol_interface =
            unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), uninstall_protocol_interface) };

        // SAFETY: `protocol` is a valid reference cast to a pointer. `interface` is not
        // dereferenced by the implementation. `handle` validity is the caller's responsibility
        // as documented by the `unsafe` on this function.
        let status =
            unsafe { uninstall_protocol_interface(handle, core::ptr::from_ref(protocol).cast_mut(), interface) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// # Safety
    ///
    /// Throughout the lifetime of the installed interface, the caller must ensure
    /// that `new_protocol_interface` remains valid.
    unsafe fn reinstall_protocol_interface_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &'static efi::Guid,
        old_protocol_interface: *mut c_void,
        new_protocol_interface: *mut c_void,
    ) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let reinstall_protocol_interface =
            unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), reinstall_protocol_interface) };
        // SAFETY: `protocol` is a valid reference cast to a pointer. `old_protocol_interface` and
        // `new_protocol_interface` validity is the caller's responsibility as documented by the
        // `unsafe` on this function.
        let status = unsafe {
            reinstall_protocol_interface(
                handle,
                core::ptr::from_ref(protocol).cast_mut(),
                old_protocol_interface,
                new_protocol_interface,
            )
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn register_protocol_notify(&self, protocol: &efi::Guid, event: efi::Event) -> Result<Registration, efi::Status> {
        let mut registration: MaybeUninit<Registration> = MaybeUninit::uninit();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let register_protocol_notify = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), register_protocol_notify) };

        // SAFETY: `protocol` is a valid reference cast to a pointer. `event` is validated by the
        // implementation. `registration` is a local `MaybeUninit` whose address is valid for writes.
        let status = unsafe {
            register_protocol_notify(core::ptr::from_ref(protocol).cast_mut(), event, registration.as_mut_ptr().cast())
        };
        match status {
            status if status.is_error() => Err(status),
            // SAFETY: If the call succeeded, registration has been initialized.
            _ => Ok(unsafe { registration.assume_init() }),
        }
    }

    fn locate_handle(
        &self,
        search_type: HandleSearchType,
    ) -> Result<BootServicesBox<'_, [efi::Handle], Self>, efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let locate_handle = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), locate_handle) };

        let protocol = match search_type {
            HandleSearchType::ByProtocol(p) => core::ptr::from_ref(p).cast_mut(),
            _ => ptr::null_mut(),
        };
        let search_key = match search_type {
            HandleSearchType::ByRegisterNotify(r) => r.as_ptr(),
            _ => ptr::null_mut(),
        };

        // Expect locate_handle to return BUFFER_TOO_SMALL along with the proper buffer_size
        let mut buffer_size = 0;
        // SAFETY: `protocol` and `search_key` are derived from `search_type` above.
        // `buffer_size` is a local variable whose address is valid. A null handle buffer is
        // valid for a size-query call that is expected to return BUFFER_TOO_SMALL.
        let status = unsafe {
            locate_handle(search_type.into(), protocol, search_key, ptr::addr_of_mut!(buffer_size), ptr::null_mut())
        };
        match status {
            status if status == efi::Status::BUFFER_TOO_SMALL => (),
            status if status.is_error() => return Err(status),
            _ => (),
        }

        let buffer = self.allocate_pool(EfiMemoryType::BootServicesData, buffer_size)?;

        // SAFETY: `protocol` and `search_key` are unchanged from the size query above.
        // `buffer_size` is a local variable whose address is valid. `buffer` was allocated
        // via `allocate_pool` with sufficient size to hold the handles.
        let status = unsafe {
            locate_handle(
                search_type.into(),
                protocol,
                search_key,
                ptr::addr_of_mut!(buffer_size),
                buffer.cast::<efi::Handle>(),
            )
        };
        match status {
            status if status.is_error() => Err(status),
            // SAFETY: buffer was allocated with allocate_pool to hold buffer_size bytes.
            // The number of handles is buffer_size divided by the size of each handle.
            _ => Ok(unsafe {
                BootServicesBox::from_raw_parts_mut(buffer.cast(), buffer_size / mem::size_of::<efi::Handle>(), self)
            }),
        }
    }

    /// # Safety
    ///
    /// The caller must cast the returned pointer to the correct protocol
    /// interface type corresponding to `protocol`. Using an incorrect type
    /// leads to undefined behavior when the pointer is dereferenced.
    unsafe fn handle_protocol_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
    ) -> Result<*mut c_void, efi::Status> {
        let mut interface = ptr::null_mut();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let handle_protocol = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), handle_protocol) };
        // SAFETY: `handle` is validated by the implementation and returns an error if not found.
        // `protocol` is a valid reference cast to a pointer. `interface` is a local variable
        // whose address is valid for writes. The returned `interface` pointer is the caller's
        // responsibility to use correctly, as documented by the `unsafe` on this function.
        let status =
            unsafe { handle_protocol(handle, core::ptr::from_ref(protocol).cast_mut(), ptr::addr_of_mut!(interface)) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(interface),
        }
    }

    /// # Safety
    ///
    /// `device_path` must point to a valid `*mut DevicePath` pointer in writable memory.
    /// On entry the pointer must be a valid device path; on return it is updated to the
    /// remaining (unmatched) portion of the path.
    unsafe fn locate_device_path(
        &self,
        protocol: &efi::Guid,
        device_path: *mut *mut efi::protocols::device_path::Protocol,
    ) -> Result<efi::Handle, efi::Status> {
        let mut device = ptr::null_mut();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let locate_device_path = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), locate_device_path) };
        // SAFETY: `protocol` is a valid reference cast to a pointer. `device_path` validity is
        // the caller's responsibility as documented by the `unsafe` on this function. `device` is
        // a local variable whose address is valid for writes.
        let status = unsafe {
            locate_device_path(core::ptr::from_ref(protocol).cast_mut(), device_path, ptr::addr_of_mut!(device))
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(device),
        }
    }

    /// # Safety
    ///
    /// The caller must cast the returned pointer to the correct protocol interface type
    /// corresponding to `protocol`. `agent_handle` must be a valid handle or null.
    unsafe fn open_protocol_unchecked(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
        attribute: u32,
    ) -> Result<*mut c_void, efi::Status> {
        let mut interface = ptr::null_mut();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let open_protocol = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), open_protocol) };
        // SAFETY: `protocol` is a valid reference cast to a pointer. `interface` is a local
        // variable whose address is valid for writes. `handle`, `agent_handle`, and
        // `controller_handle` validity is the caller's responsibility as documented by the
        // `unsafe` on this function.
        let status = unsafe {
            open_protocol(
                handle,
                core::ptr::from_ref(protocol).cast_mut(),
                ptr::addr_of_mut!(interface),
                agent_handle,
                controller_handle,
                attribute,
            )
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(interface),
        }
    }

    /// Not marked `unsafe` because `protocol` is a Rust reference and is therefore guaranteed
    /// to be valid. All other parameters are opaque handles validated internally by the
    /// implementation.
    // This below lint is triggered by the fact that efi::Handle aliases to *mut
    // c_void, but it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn close_protocol(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
        agent_handle: efi::Handle,
        controller_handle: efi::Handle,
    ) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let close_protocol = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), close_protocol) };
        // SAFETY: `protocol` is a valid Rust reference cast to a pointer. `handle`,
        // `agent_handle`, and `controller_handle` are opaque handles validated internally
        // by the implementation; invalid handles result in an error status, not UB.
        let status = unsafe {
            close_protocol(handle, core::ptr::from_ref(protocol).cast_mut(), agent_handle, controller_handle)
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// Not marked `unsafe` because `protocol` is a Rust reference and is therefore guaranteed
    /// to be valid. `handle` is an opaque handle validated internally by the implementation;
    /// an invalid handle results in an error status, not undefined behavior.
    /// This is triggered by the fact that `efi::Handle` aliases to *mut `c_void`, but
    /// it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn open_protocol_information(
        &self,
        handle: efi::Handle,
        protocol: &efi::Guid,
    ) -> Result<BootServicesBox<'_, [efi::OpenProtocolInformationEntry], Self>, efi::Status>
    where
        Self: Sized,
    {
        let mut entry_buffer = ptr::null_mut();
        let mut entry_count = 0;
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let open_protocol_information = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), open_protocol_information) };
        // SAFETY: `protocol` is a valid Rust reference cast to a pointer. `entry_buffer` and
        // `entry_count` are local variables whose addresses are valid for writes. `handle` is
        // validated internally by the implementation; an invalid handle results in an error status,
        // not UB. The unsafe block is required because r-efi declares open_protocol_information as
        // an unsafe extern "efiapi" function pointer.
        let status = unsafe {
            open_protocol_information(
                handle,
                core::ptr::from_ref(protocol).cast_mut(),
                ptr::addr_of_mut!(entry_buffer),
                ptr::addr_of_mut!(entry_count),
            )
        };
        match status {
            status if status.is_error() => Err(status),
            // SAFETY: The firmware allocates entry_buffer and sets entry_count.
            // from_raw_parts_mut creates a slice with the proper length as specified by the firmware.
            _ => Ok(unsafe { BootServicesBox::from_raw_parts_mut(entry_buffer, entry_count, self) }),
        }
    }

    /// # Safety
    ///
    /// The caller must ensure that:
    /// - If `remaining_device_path` is non-null, it must point to a valid
    ///   device path structure.
    /// - The other parameters are either native Rust types or opaque UEFI handles
    ///   wrapped inside Rust types. Passing an invalid value does not by itself
    ///   cause undefined behavior; the firmware is expected to reject it by
    ///   returning an error status.
    unsafe fn connect_controller(
        &self,
        controller_handle: efi::Handle,
        mut driver_image_handles: Vec<efi::Handle>,
        remaining_device_path: Option<NonNull<Protocol>>,
        recursive: bool,
    ) -> Result<(), efi::Status> {
        let driver_image_handles = if driver_image_handles.is_empty() {
            ptr::null_mut()
        } else {
            driver_image_handles.push(ptr::null_mut());
            driver_image_handles.as_mut_ptr()
        };
        let remaining_device_path = remaining_device_path.map_or(ptr::null_mut(), core::ptr::NonNull::as_ptr);
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let connect_controller = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), connect_controller) };
        // SAFETY: The caller must ensure the function's safety contract.
        let status = unsafe {
            connect_controller(controller_handle, driver_image_handles, remaining_device_path, recursive.into())
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// # Safety
    ///
    /// - The parameters are either native Rust types or opaque UEFI handles
    ///   wrapped inside Rust types. Passing an invalid value does not by itself
    ///   cause undefined behavior; the firmware is expected to reject it by
    ///   returning an error status. The function is marked `unsafe` due to the
    ///   underlying contract of `core_disconnect_controller()` implementation.
    unsafe fn disconnect_controller(
        &self,
        controller_handle: efi::Handle,
        driver_image_handle: Option<efi::Handle>,
        child_handle: Option<efi::Handle>,
    ) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let disconnect_controller = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), disconnect_controller) };

        // SAFETY: `controller_handle` is an opaque handle validated internally by the
        // implementation. `driver_image_handle` and `child_handle` are unwrapped to raw
        // pointers (null if `None`), which the firmware accepts per the UEFI spec.
        let status = unsafe {
            disconnect_controller(
                controller_handle,
                driver_image_handle.unwrap_or_default(),
                child_handle.unwrap_or_default(),
            )
        };

        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// Not marked `unsafe` because `handle` is an opaque handle validated internally by the
    /// implementation; an invalid handle results in an error status, not undefined behavior.
    /// The output pointers are derived from local variables.
    ///
    /// This is triggered by the fact that `efi::Event` aliases to *mut `c_void`, but
    /// it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn protocols_per_handle(
        &self,
        handle: efi::Handle,
    ) -> Result<BootServicesBox<'_, [&'static efi::Guid], Self>, efi::Status> {
        let mut protocol_buffer = ptr::null_mut();
        let mut protocol_buffer_count = 0;
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let protocols_per_handle = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), protocols_per_handle) };

        // SAFETY: `handle` is validated internally by the implementation. `protocol_buffer` and
        // `protocol_buffer_count` are local variables whose addresses are valid for writes.
        let status = unsafe {
            protocols_per_handle(handle, ptr::addr_of_mut!(protocol_buffer), ptr::addr_of_mut!(protocol_buffer_count))
        };

        match status {
            status if status.is_error() => Err(status),
            // SAFETY: The firmware allocates protocol_buffer and sets protocol_buffer_count.
            // from_raw_parts_mut creates a slice with the proper length as specified.
            _ => Ok(unsafe {
                BootServicesBox::<[_], _>::from_raw_parts_mut(protocol_buffer.cast(), protocol_buffer_count, self)
            }),
        }
    }

    /// Not marked `unsafe` because all pointer arguments to the underlying call are derived
    /// from local variables or safe Rust types (`HandleSearchType`). The output buffer and count
    /// are allocated by the firmware and wrapped in a `BootServicesBox` before being returned.
    fn locate_handle_buffer(
        &self,
        search_type: HandleSearchType,
    ) -> Result<BootServicesBox<'_, [efi::Handle], Self>, efi::Status>
    where
        Self: Sized,
    {
        let mut buffer = ptr::null_mut();
        let mut buffer_count = 0;
        let protocol = match search_type {
            HandleSearchType::ByProtocol(p) => core::ptr::from_ref(p).cast_mut(),
            _ => ptr::null_mut(),
        };
        let search_key = match search_type {
            HandleSearchType::ByRegisterNotify(r) => r.as_ptr(),
            _ => ptr::null_mut(),
        };
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let locate_handle_buffer = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), locate_handle_buffer) };
        // SAFETY: `protocol` and `search_key` are derived from the safe `HandleSearchType` enum.
        // `buffer_count` and `buffer` are local variables whose addresses are valid for writes.
        // The firmware populates them on success.
        let status = unsafe {
            locate_handle_buffer(
                search_type.into(),
                protocol,
                search_key,
                ptr::addr_of_mut!(buffer_count),
                ptr::addr_of_mut!(buffer),
            )
        };
        match status {
            status if status.is_error() => Err(status),
            // SAFETY: The firmware allocates buffer and sets buffer_count.
            // from_raw_parts_mut creates a slice with the proper length as specified.
            _ => Ok(unsafe {
                BootServicesBox::<[_], _>::from_raw_parts_mut(buffer.cast::<efi::Handle>(), buffer_count, self)
            }),
        }
    }

    /// # Safety
    ///
    /// `registration` must be null or a valid pointer obtained from a prior call to
    /// `register_protocol_notify`. The caller must cast the returned pointer to the correct
    /// protocol interface type corresponding to `protocol`.
    unsafe fn locate_protocol_unchecked(
        &self,
        protocol: &'static efi::Guid,
        registration: *mut c_void,
    ) -> Result<*mut c_void, efi::Status> {
        let mut interface = ptr::null_mut();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let locate_protocol = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), locate_protocol) };
        // SAFETY: `protocol` is a valid Rust reference cast to a pointer. `registration` validity
        // is the caller's responsibility as documented by the `unsafe` on this function.
        // `interface` is a local variable whose address is valid for writes.
        let status = unsafe {
            locate_protocol(core::ptr::from_ref(protocol).cast_mut(), registration, ptr::addr_of_mut!(interface))
        };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(interface),
        }
    }

    // This is triggered by the fact that efi::Handle aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn load_image(
        &self,
        boot_policy: bool,
        parent_image_handle: efi::Handle,
        device_path: Option<NonNull<Protocol>>,
        source_buffer: Option<&[u8]>,
    ) -> Result<efi::Handle, efi::Status> {
        let source_buffer_ptr =
            source_buffer.map_or(ptr::null_mut(), |buffer| buffer.as_ptr().cast::<c_void>().cast_mut());
        let source_buffer_size = source_buffer.map_or(0, <[u8]>::len);
        let device_path = device_path.map_or(ptr::null_mut(), core::ptr::NonNull::as_ptr);
        let mut image_handle = MaybeUninit::uninit();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let load_image = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), load_image) };
        // SAFETY: `device_path` is either null or a non-null pointer that the caller asserts
        // refers to a valid device path. `source_buffer_ptr` and `source_buffer_size` are derived
        // from the `Option<&[u8]>` slice which guarantees validity when `Some`. `image_handle` is
        // an out-parameter written by the firmware on success and consumed via `assume_init` only
        // after a success check.
        let status = unsafe {
            load_image(
                boot_policy.into(),
                parent_image_handle,
                device_path,
                source_buffer_ptr,
                source_buffer_size,
                image_handle.as_mut_ptr(),
            )
        };

        match status {
            s if s.is_error() => Err(s),
            // SAFETY: If the call succeeded, image_handle has been initialized.
            _ => Ok(unsafe { image_handle.assume_init() }),
        }
    }

    // This is triggered by the fact that efi::Handle aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn start_image(
        &self,
        image_handle: efi::Handle,
    ) -> Result<(), (efi::Status, Option<BootServicesBox<'_, [u8], Self>>)> {
        let mut exit_data_size = MaybeUninit::uninit();
        let mut exit_data = MaybeUninit::uninit();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let start_image = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), start_image) };
        // SAFETY: The caller guarantees that `image_handle` refers to a valid loaded image.
        // `exit_data_size` and `exit_data` are out-parameters written by the firmware; they are
        // only consumed via `assume_init` after a null/success check.
        let status = unsafe { start_image(image_handle, exit_data_size.as_mut_ptr(), exit_data.as_mut_ptr()) };
        match status {
            status if status.is_error() => {
                // SAFETY: The firmware writes to `exit_data` and `exit_data_size` before returning
                // an error status, so the `MaybeUninit` slots are initialized at this point.
                let (exit_data_ptr, exit_data_len) = unsafe { (exit_data.assume_init(), exit_data_size.assume_init()) };
                let data = (!exit_data_ptr.is_null() && exit_data_len > 0).then(|| {
                    // SAFETY: The firmware allocated `exit_data_ptr` as a pool buffer of
                    // `exit_data_len` bytes. `BootServicesBox` takes ownership and will free it via
                    // `free_pool` on drop.
                    unsafe { BootServicesBox::from_raw_parts_mut(exit_data_ptr.cast::<u8>(), exit_data_len, self) }
                });
                Err((status, data))
            }
            _ => Ok(()),
        }
    }

    /// This is triggered by the fact that `efi::Event` aliases to *mut `c_void`, but
    /// it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn unload_image(&self, image_handle: efi::Handle) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let unload_image = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), unload_image) };
        // SAFETY: The unsafe block is required because r-efi declares
        // unload_image as an unsafe extern "efiapi" function pointer. The
        // Patina implementation is fully safe: `image_handle` is validated
        // internally and an invalid handle results in an error status rather
        // than undefined behavior.
        match unsafe { unload_image(image_handle) } {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// Terminates a started image and returns control to the caller of
    /// `start_image`.
    ///
    /// `image_handle` is validated against the private image data map; if not
    /// found, `INVALID_PARAMETER` is returned.
    ///
    /// # Safety
    ///
    /// If `image_handle` is valid and if `exit_data` is `Some`, the contained
    /// buffer is passed to the firmware as a raw pointer and size. The caller
    /// must ensure the buffer remains valid until the firmware consumes it.
    unsafe fn exit<'a>(
        &'a self,
        image_handle: efi::Handle,
        exit_status: efi::Status,
        exit_data: Option<BootServicesBox<'a, [u8], Self>>,
    ) -> Result<(), efi::Status> {
        let exit_data_ptr = exit_data.as_ref().map_or(ptr::null_mut(), |data| data.as_ptr() as *mut u16);
        let exit_data_size = exit_data.as_ref().map_or(0, |data| data.len());
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let exit = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), exit) };
        // SAFETY: `image_handle` is validated by the firmware. When `image_handle` is valid and
        // `exit_data` is `Some`, the caller must ensure the contained buffer remains valid until
        // the firmware consumes it.
        let status = unsafe { exit(image_handle, exit_status, exit_data_size, exit_data_ptr) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    /// Terminates all boot services.
    ///
    /// # Safety Considerations
    ///
    /// This function is not marked `unsafe` because both parameters are safe to accept from
    /// unverified sources:
    /// - `image_handle` is passed through to the firmware which validates it internally.
    /// - `map_key` is validated against the current memory map key; an invalid key causes the call
    ///   to fail gracefully with an error status rather than undefined behavior.
    ///
    /// On successful return, the entire UEFI Boot Services table is no longer callable. Any
    /// subsequent invocation of a boot service function (via this trait or otherwise) is undefined
    /// behavior. Only Runtime Services remain available to the caller after this point.
    // This is triggered by the fact that efi::Event aliases to *mut c_void, but
    // it is an opaque handle used as a database key.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn exit_boot_services(&self, image_handle: efi::Handle, map_key: usize) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let exit_boot_services = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), exit_boot_services) };

        // SAFETY: The unsafe block is required because r-efi declares exit_boot_services as an
        // unsafe extern "efiapi" function pointer. The Patina implementation is fully safe: both
        // `image_handle` and `map_key` are validated internally and invalid values result in an
        // error status rather than undefined behavior.
        match unsafe { exit_boot_services(image_handle, map_key) } {
            s if s.is_error() => Err(s),
            _ => Ok(()),
        }
    }

    /// Sets the system's watchdog timer.
    ///
    /// # Safety Considerations
    ///
    /// This function is not marked `unsafe` because `timeout` is safe to accept from unverified
    /// sources. The implementation uses saturating arithmetic when converting the timeout value,
    /// and will not cause undefined behavior.
    fn set_watchdog_timer(&self, timeout: usize) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let set_watchdog_timer = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), set_watchdog_timer) };

        // SAFETY: The unsafe block is required because r-efi declares set_watchdog_timer as an
        // unsafe extern "efiapi" function pointer. The Patina implementation is fully safe.
        let status = unsafe { set_watchdog_timer(timeout, 0, 0, ptr::null_mut()) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    fn stall(&self, microseconds: usize) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let stall = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), stall) };
        // SAFETY: The underlying EFI call is safe to call with any microsecond value.
        let status = unsafe { stall(microseconds) };
        match status {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    unsafe fn copy_mem_unchecked(&self, dest: *mut c_void, src: *const c_void, length: usize) {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let copy_mem = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), copy_mem) };
        // SAFETY: caller must ensure that the source and destination are valid for length bytes.
        unsafe { copy_mem(dest, src.cast_mut(), length) };
    }

    fn set_mem(&self, buffer: &mut [u8], value: u8) {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let set_mem = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), set_mem) };
        // SAFETY: The parameters are safe because `buffer` is a mutable slice
        // with an associated length, so the pointer and size are guaranteed
        // valid and cannot cause undefined behavior.
        unsafe { set_mem(buffer.as_mut_ptr().cast::<c_void>(), buffer.len(), value) };
    }

    fn get_next_monotonic_count(&self) -> Result<u64, efi::Status> {
        let mut count = MaybeUninit::uninit();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let get_next_monotonic_count = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), get_next_monotonic_count) };
        // SAFETY: The unsafe block is required because r-efi declares get_next_monotonic_count as
        // an unsafe extern "efiapi" function pointer. The Patina do not provide an implementation
        // for this function.
        match unsafe { get_next_monotonic_count(count.as_mut_ptr()) } {
            status if status.is_error() => Err(status),
            // SAFETY: If the UEFI call succeeded, count has been initialized.
            _ => Ok(unsafe { count.assume_init() }),
        }
    }

    unsafe fn install_configuration_table_unchecked(
        &self,
        guid: &efi::Guid,
        table: *mut c_void,
    ) -> Result<(), efi::Status> {
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let install_configuration_table =
            unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), install_configuration_table) };
        // SAFETY: The caller already passed the guid input as a valid Rust reference, table itself
        // is not dereferenced.
        match unsafe { install_configuration_table(core::ptr::from_ref(guid).cast_mut(), table) } {
            status if status.is_error() => Err(status),
            _ => Ok(()),
        }
    }

    unsafe fn calculate_crc_32_unchecked(&self, data: *const c_void, data_size: usize) -> Result<u32, efi::Status> {
        let mut crc32 = MaybeUninit::uninit();
        // SAFETY: See safety comment in create_event_unchecked for details on corner cases around external modifications.
        let calculate_crc32 = unsafe { efi_boot_services_fn!(*self.as_mut_ptr(), calculate_crc32) };
        // SAFETY: The caller is responsible for ensuring that `data` points to valid, readable
        // memory of at least `data_size` bytes.
        match unsafe { calculate_crc32(data.cast_mut(), data_size, crc32.as_mut_ptr()) } {
            status if status.is_error() => Err(status),
            // SAFETY: If the call succeeded, crc32 has been initialized.
            _ => Ok(unsafe { crc32.assume_init() }),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    #![allow(static_mut_refs)]

    use crate::BinaryGuid;
    use c_ptr::CPtr;
    use efi::{Boolean, Char16, protocols::device_path};

    use super::*;
    use core::{
        mem::MaybeUninit,
        slice,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::os::raw::c_void;

    macro_rules! boot_services {
        ($($efi_services:ident = $efi_service_fn:ident),*) => {{
            let bs = Box::into_raw(Box::new(MaybeUninit::<efi::BootServices>::zeroed())).cast::<efi::BootServices>();
            $(
                // SAFETY: bs points to aligned table storage. Raw writes initialize selected slots
                // without constructing a BootServices value containing null function pointers.
                unsafe { ptr::addr_of_mut!((*bs).$efi_services).write($efi_service_fn) };
            )*
            StandardBootServices::new(bs)
        }};
    }

    #[derive(Debug)]
    struct TestProtocol(u32);

    // Safety: TestProtocol provides a test protocol interface with a unique GUID for unit tests.
    // The GUID constant meets the requirements of the ProtocolInterface trait.
    unsafe impl ProtocolInterface for TestProtocol {
        const PROTOCOL_GUID: BinaryGuid =
            BinaryGuid::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    }

    #[derive(Debug)]
    struct TestProtocolEmpty;

    // Safety: TestProtocolEmpty provides a test protocol interface with a unique GUID for unit tests.
    // The GUID constant meets the requirements of the ProtocolInterface trait. Zero-sized type is valid.
    unsafe impl ProtocolInterface for TestProtocolEmpty {
        const PROTOCOL_GUID: BinaryGuid =
            BinaryGuid::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    }

    extern "efiapi" fn efi_allocate_pool_use_box(
        _mem_type: efi::MemoryType,
        size: usize,
        buffer: *mut *mut c_void,
    ) -> efi::Status {
        // Use u64 for ptr alignment.
        let mut allocation = vec![0_u64; 1 + size.div_ceil(mem::size_of::<u64>())].into_boxed_slice();
        allocation[0] = allocation.len() as u64;
        // SAFETY: buffer is a writable output pointer. The first u64 stores the allocation length;
        // the returned payload remains u64-aligned and contains at least size bytes.
        unsafe {
            *buffer = Box::into_raw(allocation).cast::<u64>().add(1).cast::<c_void>();
        }
        efi::Status::SUCCESS
    }

    extern "efiapi" fn efi_free_pool_use_box(buffer: *mut c_void) -> efi::Status {
        if buffer.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }

        // SAFETY: buffer is the payload pointer from efi_allocate_pool_use_box. The preceding
        // word records the original boxed slice length, restoring the exact allocation layout.
        unsafe {
            let allocation = buffer.cast::<u64>().sub(1);
            let len = allocation.read() as usize;
            drop(Box::from_raw(ptr::slice_from_raw_parts_mut(allocation, len)));
        }

        efi::Status::SUCCESS
    }

    fn pool_value<T: Copy>(value: T) -> *mut T {
        assert!(mem::align_of::<T>() <= mem::align_of::<u64>());
        let mut buffer = ptr::null_mut();
        assert_eq!(
            efi_allocate_pool_use_box(efi::BOOT_SERVICES_DATA, mem::size_of::<T>(), &raw mut buffer),
            efi::Status::SUCCESS
        );
        let buffer = buffer.cast::<T>();
        // SAFETY: The pool allocation is sufficiently sized and aligned for T and uniquely owned.
        unsafe { buffer.write(value) };
        buffer
    }

    #[test]
    #[should_panic(expected = "Standard Boot Services is not initialized!")]
    fn test_that_accessing_uninit_boot_services_should_panic() {
        let bs = StandardBootServices::new_uninit();
        // SAFETY: test code - accessing uninitialized boot services should panic.
        bs.as_mut_ptr();
    }

    #[test]
    fn test_debug_print_works_before_init() {
        let bs = StandardBootServices::new_uninit();
        let output = format!("{bs:?}");
        assert!(output.contains("Not Initialized"));
    }

    #[test]
    #[should_panic = "Boot services function create_event is not initialized."]
    fn test_create_event_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.create_event(EventType::RUNTIME, Tpl::APPLICATION, None, ());
    }

    #[test]
    fn test_create_event() {
        let boot_services = boot_services!(create_event = efi_create_event);

        #[inline(never)]
        extern "efiapi" fn notify_callback(_e: efi::Event, ctx: Box<i32>) {
            assert_eq!(10, *ctx);
        }

        extern "efiapi" fn efi_create_event(
            event_type: u32,
            notify_tpl: efi::Tpl,
            notify_function: Option<efi::EventNotify>,
            notify_context: *mut c_void,
            event: *mut efi::Event,
        ) -> efi::Status {
            assert_eq!(efi::EVT_RUNTIME | efi::EVT_NOTIFY_SIGNAL, event_type);
            assert_eq!(efi::TPL_APPLICATION, notify_tpl);
            assert_eq!(notify_function.map(|f| f as usize), Some(notify_callback as *const () as usize));
            assert_ne!(ptr::null_mut(), notify_context);
            assert_ne!(ptr::null_mut(), event);

            if let Some(notify_function) = notify_function {
                // SAFETY: Test code - invoking the notify callback to verify it was registered correctly.
                unsafe { notify_function(ptr::null_mut(), notify_context) };
            }
            efi::Status::SUCCESS
        }

        let ctx = Box::new(10);
        let status = boot_services.create_event(
            EventType::RUNTIME | EventType::NOTIFY_SIGNAL,
            Tpl::APPLICATION,
            Some(notify_callback),
            ctx,
        );

        assert!(status.is_ok());
    }

    #[test]
    fn test_create_event_no_notify() {
        let boot_services = boot_services!(create_event = efi_create_event);

        extern "efiapi" fn efi_create_event(
            event_type: u32,
            notify_tpl: efi::Tpl,
            notify_function: Option<efi::EventNotify>,
            notify_context: *mut c_void,
            event: *mut efi::Event,
        ) -> efi::Status {
            assert_eq!(efi::EVT_RUNTIME | efi::EVT_NOTIFY_SIGNAL, event_type);
            assert_eq!(efi::TPL_APPLICATION, notify_tpl);
            assert!(notify_function.is_none());
            assert_eq!(ptr::null_mut(), notify_context);
            assert_ne!(ptr::null_mut(), event);
            efi::Status::SUCCESS
        }

        let status =
            boot_services.create_event(EventType::RUNTIME | EventType::NOTIFY_SIGNAL, Tpl::APPLICATION, None, ());

        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function create_event_ex is not initialized."]
    fn test_create_event_ex_not_init() {
        static GUID: efi::Guid = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]);
        let boot_services = boot_services!();
        let _ = boot_services.create_event_ex(EventType::RUNTIME, Tpl::APPLICATION, None, (), &GUID);
    }

    #[test]
    fn test_create_event_ex() {
        let boot_services = boot_services!(create_event_ex = efi_create_event_ex);

        extern "efiapi" fn notify_callback(_e: efi::Event, ctx: Box<i32>) {
            assert_eq!(10, *ctx);
        }

        extern "efiapi" fn efi_create_event_ex(
            event_type: u32,
            notify_tpl: efi::Tpl,
            notify_function: Option<efi::EventNotify>,
            notify_context: *const c_void,
            event_group: *const efi::Guid,
            event: *mut efi::Event,
        ) -> efi::Status {
            assert_eq!(efi::EVT_RUNTIME | efi::EVT_NOTIFY_SIGNAL, event_type);
            assert_eq!(efi::TPL_APPLICATION, notify_tpl);
            assert!(notify_function.is_some());
            assert_ne!(ptr::null(), notify_context);
            assert_eq!(ptr::addr_of!(GUID), event_group);
            assert_ne!(ptr::null_mut(), event);

            if let Some(notify_function) = notify_function {
                // SAFETY: Test code - invoking the notify callback to verify it was registered correctly.
                unsafe { notify_function(ptr::null_mut(), notify_context.cast_mut()) };
            }
            efi::Status::SUCCESS
        }
        static GUID: efi::Guid = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]);
        let ctx = Box::new(10);
        let status = boot_services.create_event_ex(
            EventType::RUNTIME | EventType::NOTIFY_SIGNAL,
            Tpl::APPLICATION,
            Some(notify_callback),
            ctx,
            &GUID,
        );

        assert!(status.is_ok());
    }

    #[test]
    fn test_create_event_ex_no_notify() {
        let boot_services = boot_services!(create_event_ex = efi_create_event_ex);

        extern "efiapi" fn efi_create_event_ex(
            event_type: u32,
            notify_tpl: efi::Tpl,
            notify_function: Option<efi::EventNotify>,
            notify_context: *const c_void,
            event_group: *const efi::Guid,
            event: *mut efi::Event,
        ) -> efi::Status {
            assert_eq!(efi::EVT_RUNTIME | efi::EVT_NOTIFY_SIGNAL, event_type);
            assert_eq!(efi::TPL_APPLICATION, notify_tpl);
            assert!(notify_function.is_none());
            assert_eq!(ptr::null(), notify_context);
            assert_eq!(ptr::addr_of!(GUID), event_group);
            assert_ne!(ptr::null_mut(), event);
            efi::Status::SUCCESS
        }
        static GUID: efi::Guid = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]);
        let status = boot_services.create_event_ex(
            EventType::RUNTIME | EventType::NOTIFY_SIGNAL,
            Tpl::APPLICATION,
            None,
            (),
            &GUID,
        );

        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function close_event is not initialized."]
    fn test_close_event_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.close_event(ptr::null_mut());
    }

    #[test]
    fn test_close_event() {
        let boot_services = boot_services!(close_event = efi_close_event);

        extern "efiapi" fn efi_close_event(event: efi::Event) -> efi::Status {
            assert_eq!(1, event as usize);
            efi::Status::SUCCESS
        }

        let event = 1_usize as efi::Event;
        let status = boot_services.close_event(event);
        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function signal_event is not initialized."]
    fn test_signal_event_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.signal_event(ptr::null_mut());
    }

    #[test]
    fn test_signal_event() {
        let boot_services = boot_services!(signal_event = efi_signal_event);

        extern "efiapi" fn efi_signal_event(event: efi::Event) -> efi::Status {
            assert_eq!(1, event as usize);
            efi::Status::SUCCESS
        }

        let event = 1_usize as efi::Event;
        let status = boot_services.signal_event(event);
        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function wait_for_event is not initialized."]
    fn test_wait_for_event_not_init() {
        let boot_services = boot_services!();
        let mut events = vec![];
        let _ = boot_services.wait_for_event(&mut events);
    }

    #[test]
    fn test_wait_for_event() {
        let boot_services = boot_services!(wait_for_event = efi_wait_for_event);

        extern "efiapi" fn efi_wait_for_event(
            number_of_event: usize,
            events: *mut efi::Event,
            index: *mut usize,
        ) -> efi::Status {
            assert_eq!(2, number_of_event);
            assert_ne!(ptr::null_mut(), events);

            // Safety: Test code - index is valid for write.
            unsafe { ptr::write(index, 1) }
            efi::Status::SUCCESS
        }

        let mut events = [1_usize as efi::Event, 2_usize as efi::Event];
        let status = boot_services.wait_for_event(&mut events);
        assert!(matches!(status, Ok(1)));
    }

    #[test]
    #[should_panic = "Boot services function check_event is not initialized."]
    fn test_check_event_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.check_event(ptr::null_mut());
    }

    #[test]
    fn test_check_event() {
        let boot_services = boot_services!(check_event = efi_check_event);

        extern "efiapi" fn efi_check_event(event: efi::Event) -> efi::Status {
            assert_eq!(1, event as usize);
            efi::Status::SUCCESS
        }

        let event = 1_usize as efi::Event;
        let status = boot_services.check_event(event);
        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function set_timer is not initialized."]
    fn test_set_timer_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.set_timer(ptr::null_mut(), EventTimerType::Relative, 0);
    }

    #[test]
    fn test_set_timer() {
        let boot_services = boot_services!(set_timer = efi_set_timer);

        extern "efiapi" fn efi_set_timer(event: efi::Event, r#type: efi::TimerDelay, trigger_time: u64) -> efi::Status {
            assert_eq!(1, event as usize);
            assert_eq!(efi::TIMER_PERIODIC, r#type);
            assert_eq!(200, trigger_time);
            efi::Status::SUCCESS
        }

        let event = 1_usize as efi::Event;
        let status = boot_services.set_timer(event, EventTimerType::Periodic, 200);
        assert!(status.is_ok());
    }

    #[test]
    fn test_raise_tpl_guarded() {
        let boot_services = boot_services!(raise_tpl = efi_raise_tpl, restore_tpl = efi_restore_tpl);

        static CURRENT_TPL: AtomicUsize = AtomicUsize::new(efi::TPL_APPLICATION);

        extern "efiapi" fn efi_raise_tpl(tpl: efi::Tpl) -> efi::Tpl {
            assert_eq!(efi::TPL_NOTIFY, tpl);
            CURRENT_TPL.swap(tpl, Ordering::Relaxed)
        }

        extern "efiapi" fn efi_restore_tpl(tpl: efi::Tpl) {
            assert_eq!(efi::TPL_APPLICATION, tpl);
            CURRENT_TPL.swap(tpl, Ordering::Relaxed);
        }

        let guard = boot_services.raise_tpl_guarded(Tpl::NOTIFY);
        assert_eq!(Tpl::APPLICATION, guard.restore_tpl);
        assert_eq!(efi::TPL_NOTIFY, CURRENT_TPL.load(Ordering::Relaxed));
        drop(guard);
        assert_eq!(efi::TPL_APPLICATION, CURRENT_TPL.load(Ordering::Relaxed));
    }

    #[test]
    #[should_panic = "Boot services function raise_tpl is not initialized."]
    fn test_raise_tpl_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.raise_tpl(Tpl::CALLBACK);
    }

    #[test]
    fn test_raise_tpl() {
        let boot_services = boot_services!(raise_tpl = efi_raise_tpl);

        extern "efiapi" fn efi_raise_tpl(tpl: efi::Tpl) -> efi::Tpl {
            assert_eq!(efi::TPL_NOTIFY, tpl);
            efi::TPL_APPLICATION
        }

        let status = boot_services.raise_tpl(Tpl::NOTIFY);
        assert_eq!(Tpl::APPLICATION, status);
    }

    #[test]
    #[should_panic = "Boot services function restore_tpl is not initialized."]
    fn test_restore_tpl_not_init() {
        let boot_services = boot_services!();
        boot_services.restore_tpl(Tpl::APPLICATION);
    }

    #[test]
    fn test_restore_tpl() {
        let boot_services = boot_services!(restore_tpl = efi_restore_tpl);

        extern "efiapi" fn efi_restore_tpl(tpl: efi::Tpl) {
            assert_eq!(efi::TPL_APPLICATION, tpl);
        }

        boot_services.restore_tpl(Tpl::APPLICATION);
    }

    #[test]
    #[should_panic = "Boot services function allocate_pages is not initialized."]
    fn test_allocate_pages_not_init() {
        let boot_services = boot_services!();
        // The call is expected to panic before reaching the FFI layer because `allocate_pages` is not initialized.
        let _ = boot_services.allocate_pages(AllocType::AnyPage, EfiMemoryType::ACPIMemoryNVS, 0);
    }

    #[test]
    fn test_allocate_pages() {
        let boot_services = boot_services!(allocate_pages = efi_allocate_pages);

        extern "efiapi" fn efi_allocate_pages(
            alloc_type: u32,
            mem_type: u32,
            nb_pages: usize,
            memory: *mut u64,
        ) -> efi::Status {
            let expected_alloc_type: efi::AllocateType = AllocType::AnyPage.into();
            assert_eq!(expected_alloc_type, alloc_type);
            let expected_mem_type: efi::MemoryType = EfiMemoryType::MemoryMappedIO.into();
            assert_eq!(expected_mem_type, mem_type);
            assert_eq!(4, nb_pages);
            assert_ne!(ptr::null_mut(), memory);
            // Safety: Test code - memory is valid for read.
            assert_eq!(0, unsafe { *memory });
            // Safety: Test code - memory is valid for write.
            unsafe { ptr::write(memory, 17) }
            efi::Status::SUCCESS
        }

        let status = boot_services.allocate_pages(AllocType::AnyPage, EfiMemoryType::MemoryMappedIO, 4);

        assert!(matches!(status, Ok(17)));
    }

    #[test]
    fn test_allocate_pages_at_specific_address() {
        let boot_services = boot_services!(allocate_pages = efi_allocate_pages);

        extern "efiapi" fn efi_allocate_pages(
            alloc_type: u32,
            mem_type: u32,
            nb_pages: usize,
            memory: *mut u64,
        ) -> efi::Status {
            let expected_alloc_type: efi::AllocateType = AllocType::Address(17).into();
            assert_eq!(expected_alloc_type, alloc_type);
            let expected_mem_type: efi::MemoryType = EfiMemoryType::MemoryMappedIO.into();
            assert_eq!(expected_mem_type, mem_type);
            assert_eq!(4, nb_pages);
            assert_ne!(ptr::null_mut(), memory);
            // Safety: Test code - memory is valid for read.
            assert_eq!(17, unsafe { *memory });
            efi::Status::SUCCESS
        }

        let status = boot_services.allocate_pages(AllocType::Address(17), EfiMemoryType::MemoryMappedIO, 4);
        assert!(matches!(status, Ok(17)));
    }

    #[test]
    #[should_panic = "Boot services function free_pages is not initialized."]
    fn test_free_pages_not_init() {
        let boot_services = boot_services!();
        // SAFETY: parameters are dummy values; the call is expected to panic before reaching the FFI layer.
        _ = unsafe { boot_services.free_pages(0, 0) };
    }

    #[test]
    fn test_free_pages() {
        let boot_services = boot_services!(free_pages = efi_free_pages);

        extern "efiapi" fn efi_free_pages(address: efi::PhysicalAddress, nb_pages: usize) -> efi::Status {
            assert_eq!(address, 0x100000);
            assert_eq!(nb_pages, 10);

            efi::Status::SUCCESS
        }

        // SAFETY: `0x100000` is a valid test address accepted by the mock; the mock validates the parameters.
        let status = unsafe { boot_services.free_pages(0x100000, 10) };
        assert!(status.is_ok());
    }

    #[test]
    #[should_panic = "Boot services function allocate_pool is not initialized."]
    fn test_allocate_pool_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.allocate_pool(EfiMemoryType::ReservedMemoryType, 0);
    }

    #[test]
    fn test_allocate_pool() {
        let boot_services = boot_services!(allocate_pool = efi_allocate_pool);

        extern "efiapi" fn efi_allocate_pool(
            mem_type: efi::MemoryType,
            size: usize,
            buffer: *mut *mut c_void,
        ) -> efi::Status {
            let expected_mem_type: efi::MemoryType = EfiMemoryType::MemoryMappedIO.into();
            assert_eq!(mem_type, expected_mem_type);
            assert_eq!(size, 10);
            // SAFETY: Test mock - writing a test value to the output parameter.
            unsafe { ptr::write(buffer, 0x55AA as *mut c_void) };
            efi::Status::SUCCESS
        }

        let status = boot_services.allocate_pool(EfiMemoryType::MemoryMappedIO, 10);
        assert_eq!(status, Ok(0x55AA as *mut u8));
    }

    #[test]
    fn test_allocate_pool_for_type() {
        let boot_services = boot_services!(allocate_pool = efi_allocate_pool);

        extern "efiapi" fn efi_allocate_pool(
            mem_type: efi::MemoryType,
            _size: usize,
            buffer: *mut *mut c_void,
        ) -> efi::Status {
            let expected_mem_type: efi::MemoryType = EfiMemoryType::MemoryMappedIO.into();
            assert_eq!(mem_type, expected_mem_type);
            // SAFETY: Test mock - writing a test value to the output parameter.
            unsafe { ptr::write(buffer, 0x55AA as *mut c_void) };
            efi::Status::SUCCESS
        }

        let status = boot_services.allocate_pool_for_type(EfiMemoryType::MemoryMappedIO);
        assert_eq!(status, Ok(0x55AA as *mut u8));
    }

    #[test]
    fn test_free_pool() {
        let boot_services = boot_services!(free_pool = efi_free_pool);

        extern "efiapi" fn efi_free_pool(buffer: *mut c_void) -> efi::Status {
            if buffer.is_null() {
                efi::Status::INVALID_PARAMETER
            } else {
                assert_eq!(buffer, (0xffff0000 as *mut u8).cast::<c_void>());
                efi::Status::SUCCESS
            }
        }

        // positive test
        // SAFETY: `0xffff0000` is a non-null test address accepted by the mock; no real memory is freed.
        let status = unsafe { boot_services.free_pool(0xffff0000 as *mut u8) };
        assert_eq!(status, Ok(()));

        // negative test
        // SAFETY: null pointer is intentional to test the error path.
        let status = unsafe { boot_services.free_pool(ptr::null_mut()) };
        assert_eq!(status, Err(efi::Status::INVALID_PARAMETER));
    }

    #[test]
    #[should_panic = "Boot services function install_protocol_interface is not initialized."]
    fn test_install_protocol_interface_not_init() {
        let boot_services = boot_services!();
        let _ = boot_services.install_protocol_interface(None, Box::new(TestProtocol(10)));
    }

    #[test]
    fn test_install_protocol_interface() {
        let boot_services = boot_services!(install_protocol_interface = efi_install_protocol_interface);

        extern "efiapi" fn efi_install_protocol_interface(
            handle: *mut efi::Handle,
            guid: *mut efi::Guid,
            interface_type: u32,
            interface: *mut c_void,
        ) -> efi::Status {
            assert_ne!(ptr::null_mut(), handle);
            // SAFETY: Test mock - reading input parameter to verify it's null.
            assert_eq!(ptr::null_mut(), unsafe { ptr::read(handle) });
            // SAFETY: Test mock - reading input parameters to verify correctness.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(guid) });
            assert_eq!(efi::NATIVE_INTERFACE, interface_type);
            // SAFETY: Test mock - reading test protocol value.
            assert_eq!(42, unsafe { ptr::read(interface.cast::<u32>()) });

            // SAFETY: Test mock - writing output parameter.
            unsafe {
                ptr::write(handle, 17_usize as _);
            }

            efi::Status::SUCCESS
        }

        let (handle, _) = boot_services.install_protocol_interface(None, Box::new(TestProtocol(42))).unwrap();

        assert_eq!(17, handle as usize);
    }

    #[test]
    fn test_install_protocol_interface_err() {
        let boot_services = boot_services!(install_protocol_interface = efi_install_protocol_interface);

        extern "efiapi" fn efi_install_protocol_interface(
            handle: *mut efi::Handle,
            guid: *mut efi::Guid,
            interface_type: u32,
            interface: *mut c_void,
        ) -> efi::Status {
            assert_ne!(ptr::null_mut(), handle);
            // SAFETY: Test mock - reading input parameter to verify it's null.
            assert_eq!(ptr::null_mut(), unsafe { ptr::read(handle) });
            // SAFETY: Test mock - reading input parameters to verify correctness.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(guid) });
            assert_eq!(efi::NATIVE_INTERFACE, interface_type);
            // SAFETY: Test mock - reading test protocol value.
            assert_eq!(42, unsafe { ptr::read(interface.cast::<u32>()) });

            // SAFETY: Test mock - writing output parameter.
            unsafe {
                ptr::write(handle, 17_usize as _);
            }

            efi::Status::ALREADY_STARTED
        }

        let status = boot_services.install_protocol_interface(None, Box::new(TestProtocol(42))).err().unwrap();

        assert_eq!(efi::Status::ALREADY_STARTED, status);
    }

    #[test]
    fn test_install_protocol_empty() {
        let boot_services = boot_services!(install_protocol_interface = efi_install_protocol_interface);

        extern "efiapi" fn efi_install_protocol_interface(
            handle: *mut efi::Handle,
            guid: *mut efi::Guid,
            interface_type: u32,
            interface: *mut c_void,
        ) -> efi::Status {
            assert_ne!(ptr::null_mut(), handle);
            // SAFETY: Test mock - reading test handle value to verify.
            assert_eq!(17, unsafe { ptr::read::<efi::Handle>(handle) } as usize);
            // SAFETY: Test mock - reading GUID parameter to verify correctness.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(guid) });
            assert_eq!(efi::NATIVE_INTERFACE, interface_type);
            assert_eq!(ptr::null_mut(), interface);

            efi::Status::SUCCESS
        }

        let (handle, _) = boot_services
            .install_protocol_interface(Some(17_usize as efi::Handle), Box::new(TestProtocolEmpty))
            .unwrap();

        assert_eq!(17, handle as usize);
    }

    #[test]
    #[should_panic = "Boot services function uninstall_protocol_interface is not initialized."]
    fn test_uninstall_protocol_interface_not_init() {
        let boot_services = boot_services!();
        let b = Box::new(TestProtocol(10));
        let key = CPtr::metadata(&b);
        _ = boot_services.uninstall_protocol_interface(ptr::null_mut(), key);
    }

    #[test]
    fn test_uninstall_protocol_interface() {
        let boot_services = boot_services!(uninstall_protocol_interface = efi_uninstall_protocol_interface);

        static ADDR: AtomicUsize = AtomicUsize::new(0);

        extern "efiapi" fn efi_uninstall_protocol_interface(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            interface: *mut c_void,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID parameter to verify correctness.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(ADDR.load(Ordering::Relaxed), interface as usize);
            efi::Status::SUCCESS
        }
        let b = Box::new(TestProtocol(10));
        let key = b.into_metadata();
        let ptr = key.ptr_value.cast::<TestProtocol>();
        ADDR.store(key.ptr_value as usize, Ordering::Relaxed);
        let interface = boot_services.uninstall_protocol_interface(1_usize as _, key).unwrap();
        assert_eq!(ptr, interface.as_ptr());
    }

    #[test]
    fn test_uninstall_protocol_empty() {
        let boot_services = boot_services!(uninstall_protocol_interface = efi_uninstall_protocol_interface);

        extern "efiapi" fn efi_uninstall_protocol_interface(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            interface: *mut c_void,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID from test infrastructure to verify it matches TestProtocolEmpty.
            assert_eq!(TestProtocolEmpty::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(ptr::null_mut(), interface);
            efi::Status::SUCCESS
        }
        let b = Box::new(TestProtocolEmpty);
        let key = b.into_metadata();
        boot_services.uninstall_protocol_interface(1_usize as _, key).unwrap();
    }

    #[test]
    #[should_panic = "Boot services function reinstall_protocol_interface is not initialized."]
    fn test_reinstall_protocol_interface_not_init() {
        let boot_services = boot_services!();
        let b = Box::new(TestProtocol(10));
        let key = CPtr::metadata(&b);
        _ = boot_services.reinstall_protocol_interface(ptr::null_mut(), key, Box::new(TestProtocol(20)));
    }

    #[test]
    fn test_reinstall_protocol_interface() {
        let boot_services = boot_services!(reinstall_protocol_interface = efi_reinstall_protocol_interface);

        extern "efiapi" fn efi_reinstall_protocol_interface(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            old_interface: *mut c_void,
            new_interface: *mut c_void,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID from reinstall operation to verify correct protocol.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), old_interface);
            assert_ne!(ptr::null_mut(), new_interface);
            efi::Status::SUCCESS
        }

        let old_interface = Box::new(TestProtocol(10));
        let old_key = old_interface.into_metadata();
        let old_ptr = old_key.ptr_value.cast::<TestProtocol>();

        let new_interface = Box::new(TestProtocol(20));
        let new_ptr = new_interface.as_ptr();

        let (new_key, old_interface) =
            boot_services.reinstall_protocol_interface(1_usize as _, old_key, new_interface).unwrap();

        assert_eq!(new_key.ptr_value, new_ptr.cast());
        assert_eq!(old_ptr, old_interface.into_ptr());
    }

    #[test]
    #[should_panic = "Boot services function register_protocol_notify is not initialized."]
    fn test_register_protocol_notify_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.register_protocol_notify(&TestProtocol::PROTOCOL_GUID, ptr::null_mut());
    }

    #[test]
    fn test_register_protocol_notify() {
        let boot_services = boot_services!(register_protocol_notify = efi_register_protocol_notify);

        extern "efiapi" fn efi_register_protocol_notify(
            protocol: *mut efi::Guid,
            event: *mut c_void,
            registration: *mut *mut c_void,
        ) -> efi::Status {
            // SAFETY: Test mock - reading protocol GUID to verify notification registration for correct protocol.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(1, event as usize);
            assert_ne!(ptr::null_mut(), registration);
            // SAFETY: Test mock - writing registration token output parameter.
            unsafe { ptr::write(registration, 10_usize as _) };
            efi::Status::SUCCESS
        }

        let registration = boot_services.register_protocol_notify(&TestProtocol::PROTOCOL_GUID, 1_usize as _).unwrap();
        assert_eq!(10, registration.as_ptr() as usize);
    }

    #[test]
    #[should_panic = "Boot services function locate_handle is not initialized."]
    fn test_locate_handle_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.locate_handle(HandleSearchType::AllHandle);
    }

    #[test]
    fn test_locate_handle_all_handles() {
        let boot_services = boot_services!(
            locate_handle = efi_locate_handle,
            allocate_pool = efi_allocate_pool_use_box,
            free_pool = efi_free_pool_use_box
        );

        extern "efiapi" fn efi_locate_handle(
            search_type: efi::LocateSearchType,
            protocol: *mut efi::Guid,
            search_key: *mut c_void,
            buffer_size: *mut usize,
            buffer: *mut efi::Handle,
        ) -> efi::Status {
            assert_eq!(efi::ALL_HANDLES, search_type);
            assert_eq!(ptr::null_mut(), protocol);
            assert_eq!(ptr::null_mut(), search_key);
            assert_ne!(ptr::null_mut(), buffer_size);

            match buffer {
                buffer if buffer.is_null() => {
                    // SAFETY: Test mock - reading buffer_size to verify it's initially zero for size query.
                    assert_eq!(0, unsafe { ptr::read(buffer_size) });
                    // SAFETY: Test mock - writing required buffer size back to caller.
                    unsafe { ptr::write(buffer_size, mem::size_of::<usize>()) };
                }
                _ => {
                    // SAFETY: Test mock - writing test handle value to output buffer.
                    unsafe { ptr::write(buffer, 10_usize as _) };
                }
            }

            efi::Status::SUCCESS
        }

        let handles = boot_services.locate_handle(HandleSearchType::AllHandle).unwrap();
        assert_eq!(1, handles.len());
        assert_eq!(10, handles[0] as usize);
    }

    #[test]
    fn test_locate_handle_by_protocol() {
        let boot_services = boot_services!(
            locate_handle = efi_locate_handle,
            allocate_pool = efi_allocate_pool_use_box,
            free_pool = efi_free_pool_use_box
        );

        extern "efiapi" fn efi_locate_handle(
            search_type: efi::LocateSearchType,
            protocol: *mut efi::Guid,
            search_key: *mut c_void,
            buffer_size: *mut usize,
            buffer: *mut efi::Handle,
        ) -> efi::Status {
            assert_eq!(efi::BY_PROTOCOL, search_type);
            // SAFETY: Test mock - reading protocol GUID to verify locate by protocol search.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(ptr::null_mut(), search_key);
            assert_ne!(ptr::null_mut(), buffer_size);

            match buffer {
                buffer if buffer.is_null() => {
                    // SAFETY: Test mock - reading buffer_size to verify size query phase.
                    assert_eq!(0, unsafe { ptr::read(buffer_size) });
                    // SAFETY: Test mock - writing required buffer size for handle array.
                    unsafe { ptr::write(buffer_size, mem::size_of::<usize>()) };
                }
                _ => {
                    // SAFETY: Test mock - writing test handle to output buffer.
                    unsafe { ptr::write(buffer, 10_usize as _) };
                }
            }

            efi::Status::SUCCESS
        }

        let handles = boot_services.locate_handle(HandleSearchType::ByProtocol(&TestProtocol::PROTOCOL_GUID)).unwrap();
        assert_eq!(1, handles.len());
        assert_eq!(10, handles[0] as usize);
    }

    #[test]
    fn test_locate_handle_by_registry_notify() {
        let boot_services = boot_services!(
            locate_handle = efi_locate_handle,
            allocate_pool = efi_allocate_pool_use_box,
            free_pool = efi_free_pool_use_box
        );

        extern "efiapi" fn efi_locate_handle(
            search_type: efi::LocateSearchType,
            protocol: *mut efi::Guid,
            search_key: *mut c_void,
            buffer_size: *mut usize,
            buffer: *mut efi::Handle,
        ) -> efi::Status {
            assert_eq!(efi::BY_REGISTER_NOTIFY, search_type);
            assert_eq!(ptr::null_mut(), protocol);
            assert_eq!(10, search_key as usize);
            assert_ne!(ptr::null_mut(), buffer_size);

            match buffer {
                buffer if buffer.is_null() => {
                    // SAFETY: Test mock - reading buffer_size to verify size query for register notify search.
                    assert_eq!(0, unsafe { ptr::read(buffer_size) });
                    // SAFETY: Test mock - writing required buffer size for notification handles.
                    unsafe { ptr::write(buffer_size, mem::size_of::<usize>()) };
                }
                _ => {
                    // SAFETY: Test mock - writing test handle to notification output buffer.
                    unsafe { ptr::write(buffer, 10_usize as _) };
                }
            }

            efi::Status::SUCCESS
        }

        let handles = boot_services
            .locate_handle(HandleSearchType::ByRegisterNotify(
                // SAFETY: Test code - creating non-null pointer from test registration value (10).
                unsafe { NonNull::new_unchecked(10_usize as _) },
            ))
            .unwrap();
        assert_eq!(1, handles.len());
        assert_eq!(10, handles[0] as usize);
    }

    #[test]
    #[should_panic = "Boot services function handle_protocol is not initialized."]
    fn test_handle_protocol_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - intentionally calling uninitialized function to verify panic.
        _ = unsafe { boot_services.handle_protocol::<TestProtocol>(ptr::null_mut()) };
    }

    #[test]
    fn test_handle_protocol() {
        let boot_services = boot_services!(handle_protocol = efi_handle_protocol);

        extern "efiapi" fn efi_handle_protocol(
            handle: *mut c_void,
            protocol: *mut efi::Guid,
            interface: *mut *mut c_void,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify handle_protocol request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), interface);
            let b = Box::new(12);
            // SAFETY: Test mock - writing test protocol interface pointer to output parameter.
            unsafe { ptr::write(interface, b.into_mut_ptr().cast()) };
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling handle_protocol with test handle (1) to retrieve protocol interface.
        let interface = unsafe { boot_services.handle_protocol::<TestProtocol>(1_usize as _) }.unwrap();
        assert_eq!(12, interface.0);
    }

    #[test]
    fn test_handle_protocol_empty() {
        let boot_services = boot_services!(handle_protocol = efi_handle_protocol);

        extern "efiapi" fn efi_handle_protocol(
            handle: *mut c_void,
            protocol: *mut efi::Guid,
            interface: *mut *mut c_void,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify zero-sized protocol request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), interface);
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling handle_protocol for zero-sized TestProtocolEmpty.
        _ = unsafe { boot_services.handle_protocol::<TestProtocolEmpty>(1_usize as _) }.unwrap();
    }

    #[test]
    #[should_panic = "Boot services function locate_device_path is not initialized."]
    fn test_locate_device_path_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - intentionally calling uninitialized function to verify panic.
        _ = unsafe { boot_services.locate_device_path(&TestProtocol::PROTOCOL_GUID, ptr::null_mut()) };
    }

    #[test]
    fn test_locate_device_path() {
        let boot_services = boot_services!(locate_device_path = efi_locate_device_path);

        extern "efiapi" fn efi_locate_device_path(
            protocol: *mut efi::Guid,
            device_path: *mut *mut device_path::Protocol,
            device: *mut efi::Handle,
        ) -> efi::Status {
            // SAFETY: Test mock - reading protocol GUID to verify device path location request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(1, device_path as usize);
            assert_ne!(ptr::null_mut(), device);
            // SAFETY: Test mock - writing test device handle to output parameter.
            unsafe { ptr::write(device, 12_usize as _) };
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling locate_device_path with test device path pointer (1).
        let handle = unsafe { boot_services.locate_device_path(&TestProtocol::PROTOCOL_GUID, 1_usize as _) }.unwrap();
        assert_eq!(12, handle as usize);
    }

    #[test]
    #[should_panic = "Boot services function open_protocol is not initialized."]
    fn test_open_protocol_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - intentionally calling uninitialized function to verify panic.
        _ = unsafe {
            boot_services.open_protocol::<TestProtocol>(ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), 0)
        };
    }

    #[test]
    fn test_open_protocol() {
        let boot_services = boot_services!(open_protocol = efi_open_protocol);

        extern "efiapi" fn efi_open_protocol(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            interface: *mut *mut c_void,
            agent_handle: efi::Handle,
            controller_handle: efi::Handle,
            attributes: u32,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify open_protocol request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), interface);
            assert_eq!(2, agent_handle as usize);
            assert_eq!(3, controller_handle as usize);
            assert_eq!(4, attributes);

            let b = Box::new(12);
            // SAFETY: Test mock - writing protocol interface pointer to output parameter.
            unsafe { ptr::write(interface, b.into_mut_ptr().cast()) };

            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling open_protocol with test handles to retrieve protocol interface.
        let interface = unsafe {
            boot_services.open_protocol::<TestProtocol>(1_usize as _, 2_usize as _, 3_usize as _, 4).unwrap()
        };

        assert_eq!(12, interface.0);
    }

    #[test]
    fn test_open_protocol_empty() {
        let boot_services = boot_services!(open_protocol = efi_open_protocol);

        extern "efiapi" fn efi_open_protocol(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            interface: *mut *mut c_void,
            agent_handle: efi::Handle,
            controller_handle: efi::Handle,
            attributes: u32,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify zero-sized protocol open request.
            assert_eq!(TestProtocolEmpty::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), interface);
            assert_eq!(2, agent_handle as usize);
            assert_eq!(3, controller_handle as usize);
            assert_eq!(4, attributes);
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling open_protocol for zero-sized TestProtocolEmpty.
        _ = unsafe { boot_services.open_protocol::<TestProtocolEmpty>(1_usize as _, 2_usize as _, 3_usize as _, 4) }
            .unwrap();
    }

    #[test]
    #[should_panic = "Boot services function close_protocol is not initialized."]
    fn test_close_protocol_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.close_protocol(
            ptr::null_mut(),
            &TestProtocol::PROTOCOL_GUID,
            ptr::null_mut(),
            ptr::null_mut(),
        );
    }

    #[test]
    fn test_close_protocol() {
        let boot_services = boot_services!(close_protocol = efi_close_protocol);

        extern "efiapi" fn efi_close_protocol(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            agent_handle: efi::Handle,
            controller_handle: efi::Handle,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify close_protocol request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_eq!(2, agent_handle as usize);
            assert_eq!(3, controller_handle as usize);

            efi::Status::SUCCESS
        }

        boot_services.close_protocol(1_usize as _, &TestProtocol::PROTOCOL_GUID, 2_usize as _, 3_usize as _).unwrap();
    }

    #[test]
    #[should_panic = "Boot services function open_protocol_information is not initialized."]
    fn test_open_protocol_information_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.open_protocol_information(ptr::null_mut(), &TestProtocol::PROTOCOL_GUID);
    }

    #[test]
    fn test_open_protocol_information() {
        let boot_services = boot_services!(
            open_protocol_information = efi_open_protocol_information,
            free_pool = efi_free_pool_use_box
        );

        extern "efiapi" fn efi_open_protocol_information(
            handle: efi::Handle,
            protocol: *mut efi::Guid,
            entry_buffer: *mut *mut efi::OpenProtocolInformationEntry,
            entry_count: *mut usize,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            // SAFETY: Test mock - reading protocol GUID to verify open_protocol_information request.
            assert_eq!(TestProtocol::PROTOCOL_GUID, unsafe { ptr::read(protocol) });
            assert_ne!(ptr::null_mut(), entry_buffer);
            assert_ne!(ptr::null_mut(), entry_count);

            let buff = pool_value(efi::OpenProtocolInformationEntry {
                agent_handle: ptr::null_mut(),
                controller_handle: ptr::null_mut(),
                attributes: 10,
                open_count: 0,
            });

            // SAFETY: Test mock - writing entry buffer pointer and count to output parameters.
            unsafe {
                ptr::write(entry_buffer, buff);
                ptr::write(entry_count, 1);
            };

            efi::Status::SUCCESS
        }

        let info = boot_services.open_protocol_information(1_usize as _, &TestProtocol::PROTOCOL_GUID).unwrap();
        assert_eq!(1, info.len());
        assert_eq!(10, info[0].attributes);
    }

    #[test]
    #[should_panic = "Boot services function connect_controller is not initialized."]
    fn test_connect_controller_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - calling uninitialized connect_controller to verify panic behavior.
        _ = unsafe { boot_services.connect_controller(ptr::null_mut(), vec![], None, false) };
    }

    #[test]
    fn test_connect_controller() {
        let boot_services = boot_services!(connect_controller = efi_connect_controller);

        extern "efiapi" fn efi_connect_controller(
            controller_handle: efi::Handle,
            driver_image_handles: *mut efi::Handle,
            remaining_device_path: *mut device_path::Protocol,
            recursive: Boolean,
        ) -> efi::Status {
            assert_eq!(1, controller_handle as usize);
            assert_eq!(ptr::null_mut(), driver_image_handles);
            assert_eq!(2, remaining_device_path as usize);
            assert!(!bool::from(recursive));
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling connect_controller with valid test parameters.
        unsafe {
            boot_services.connect_controller(1_usize as _, vec![], Some(NonNull::new_unchecked(2_usize as _)), false)
        }
        .unwrap();
    }

    #[test]
    fn test_connect_controller_with_image_handles() {
        let boot_services = boot_services!(connect_controller = efi_connect_controller);

        extern "efiapi" fn efi_connect_controller(
            controller_handle: efi::Handle,
            driver_image_handles: *mut efi::Handle,
            remaining_device_path: *mut device_path::Protocol,
            recursive: Boolean,
        ) -> efi::Status {
            assert_eq!(1, controller_handle as usize);
            assert_ne!(ptr::null_mut(), driver_image_handles);
            // SAFETY: Test mock - reading image handles array to verify correct driver handles provided.
            let image_handles = unsafe { slice::from_raw_parts(driver_image_handles as *const usize, 3) };
            assert_eq!([1, 2, 0], image_handles);
            assert_eq!(2, remaining_device_path as usize);
            assert!(!bool::from(recursive));
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling connect_controller with image handles vector.
        unsafe {
            boot_services.connect_controller(
                1_usize as _,
                vec![1_usize as _, 2_usize as _],
                Some(NonNull::new_unchecked(2_usize as _)),
                false,
            )
        }
        .unwrap();
    }

    #[test]
    #[should_panic = "Boot services function disconnect_controller is not initialized."]
    fn test_disconnect_controller_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - calling uninitialized disconnect_controller to verify panic behavior.
        _ = unsafe { boot_services.disconnect_controller(ptr::null_mut(), None, None) };
    }

    #[test]
    fn test_disconnect_controller() {
        let boot_services = boot_services!(disconnect_controller = efi_disconnect_controller);

        extern "efiapi" fn efi_disconnect_controller(
            controller_handle: efi::Handle,
            driver_image_handle: efi::Handle,
            child_handle: efi::Handle,
        ) -> efi::Status {
            assert_eq!(1, controller_handle as usize);
            assert_eq!(ptr::null_mut(), driver_image_handle);
            assert_eq!(ptr::null_mut(), child_handle);
            efi::Status::SUCCESS
        }
        // SAFETY: Test code - calling disconnect_controller with valid test parameters.
        unsafe { boot_services.disconnect_controller(1_usize as _, None, None) }.unwrap();
    }

    #[test]
    fn test_disconnect_controller_with_handles() {
        let boot_services = boot_services!(disconnect_controller = efi_disconnect_controller);

        extern "efiapi" fn efi_disconnect_controller(
            controller_handle: efi::Handle,
            driver_image_handle: efi::Handle,
            child_handle: efi::Handle,
        ) -> efi::Status {
            assert_eq!(1, controller_handle as usize);
            assert_eq!(2, driver_image_handle as usize);
            assert_eq!(3, child_handle as usize);
            efi::Status::SUCCESS
        }
        // SAFETY: Test code - calling disconnect_controller with specific driver and child handles.
        unsafe { boot_services.disconnect_controller(1_usize as _, Some(2_usize as _), Some(3_usize as _)) }.unwrap();
    }

    #[test]
    #[should_panic = "Boot services function protocols_per_handle is not initialized."]
    fn test_protocol_per_handle_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.protocols_per_handle(ptr::null_mut());
    }

    #[test]
    fn test_protocol_per_handle() {
        let boot_services =
            boot_services!(protocols_per_handle = efi_protocol_per_handle, free_pool = efi_free_pool_use_box);

        extern "efiapi" fn efi_protocol_per_handle(
            handle: efi::Handle,
            protocol_buffer: *mut *mut *mut efi::Guid,
            protocol_buffer_count: *mut usize,
        ) -> efi::Status {
            assert_eq!(1, handle as usize);
            assert_ne!(ptr::null_mut(), protocol_buffer);
            assert_ne!(ptr::null_mut(), protocol_buffer_count);

            static PROTOCOL_GUID: BinaryGuid = TestProtocol::PROTOCOL_GUID;
            let buff = pool_value(std::ptr::from_ref::<efi::Guid>(PROTOCOL_GUID.as_efi_guid()).cast_mut());

            // SAFETY: Test mock - writing protocol GUID buffer pointer and count to output parameters.
            unsafe {
                ptr::write(protocol_buffer, buff);
                ptr::write(protocol_buffer_count, 1);
            }

            efi::Status::SUCCESS
        }

        let protocols = boot_services.protocols_per_handle(1_usize as _).unwrap();
        assert_eq!(1, protocols.len());
        assert_eq!(TestProtocol::PROTOCOL_GUID, *protocols[0]);
    }

    #[test]
    #[should_panic = "Boot services function locate_protocol is not initialized."]
    fn test_locate_protocol_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - calling uninitialized locate_protocol to verify panic behavior.
        _ = unsafe { boot_services.locate_protocol::<TestProtocol>(None) };
    }

    #[test]
    fn test_locate_protocol() {
        let boot_services = boot_services!(locate_protocol = efi_locate_protocol);

        extern "efiapi" fn efi_locate_protocol(
            protocol_guid: *mut efi::Guid,
            registration: *mut c_void,
            interface: *mut *mut c_void,
        ) -> efi::Status {
            assert!(!protocol_guid.is_null());
            assert!(registration.is_null());
            assert!(!interface.is_null());
            // SAFETY: Test mock - reading protocol GUID to verify locate_protocol request for TestProtocol.
            assert_eq!(unsafe { ptr::read(protocol_guid) }, TestProtocol::PROTOCOL_GUID);
            let protocol = Box::into_raw(Box::new(TestProtocol(10)));
            // SAFETY: The output parameter is writable and receives a uniquely owned, mutable protocol.
            unsafe { interface.write(protocol.cast::<c_void>()) };
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling locate_protocol for TestProtocol with no registration.
        let protocol = unsafe { boot_services.locate_protocol::<TestProtocol>(None) }.unwrap();

        assert_eq!(10, protocol.0);
        // SAFETY: The mock returned this uniquely owned Box allocation, which is no longer borrowed.
        drop(unsafe { Box::from_raw(ptr::from_mut(protocol)) });
    }

    #[test]
    fn test_locate_protocol_empty() {
        let boot_services = boot_services!(locate_protocol = efi_locate_protocol);

        extern "efiapi" fn efi_locate_protocol(
            protocol_guid: *mut efi::Guid,
            registration: *mut c_void,
            interface: *mut *mut c_void,
        ) -> efi::Status {
            assert!(!protocol_guid.is_null());
            assert!(registration.is_null());
            assert!(!interface.is_null());
            // SAFETY: Test mock - reading protocol GUID to verify locate_protocol request for zero-sized protocol.
            assert_eq!(unsafe { ptr::read(protocol_guid) }, TestProtocolEmpty::PROTOCOL_GUID);
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - calling locate_protocol for zero-sized TestProtocolEmpty.
        unsafe { boot_services.locate_protocol::<TestProtocolEmpty>(None) }.unwrap();
    }

    #[test]
    #[should_panic = "Boot services function load_image is not initialized."]
    fn test_load_image_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.load_image(false, ptr::null_mut(), None, None);
    }

    #[test]
    fn test_load_image() {
        let boot_services = boot_services!(load_image = efi_load_image);

        extern "efiapi" fn efi_load_image(
            boot_policy: Boolean,
            parent_image_handler: *mut c_void,
            device_path: *mut device_path::Protocol,
            source_buffer: *mut c_void,
            source_size: usize,
            image_handler: *mut *mut c_void,
        ) -> efi::Status {
            assert!(bool::from(boot_policy));
            assert_eq!(1, parent_image_handler as usize);
            assert_eq!(2, device_path as usize);
            assert_eq!(5, source_size);
            // SAFETY: Test mock - reading source buffer to verify image data provided to load_image.
            let source = unsafe { slice::from_raw_parts(source_buffer.cast::<u8>(), source_size) };
            assert_eq!(&[1_u8, 2, 3, 4, 5], source);
            // SAFETY: Test mock - writing image handle to output parameter.
            unsafe {
                ptr::write(image_handler, 3_usize as _);
            }
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - device_path is a fabricated non-null address used only to verify it
        // is passed through; the firmware mock does not dereference it.
        let device_path = unsafe { NonNull::new_unchecked(2_usize as *mut device_path::Protocol) };
        let image_handle = boot_services
            .load_image(true, std::ptr::dangling_mut::<c_void>(), Some(device_path), Some(&[1_u8, 2, 3, 4, 5]))
            .unwrap();

        assert_eq!(3, image_handle as usize);
    }

    #[test]
    fn test_load_image_from_source() {
        let boot_services = boot_services!(load_image = efi_load_image);

        extern "efiapi" fn efi_load_image(
            boot_policy: Boolean,
            parent_image_handler: *mut c_void,
            device_path: *mut device_path::Protocol,
            source_buffer: *mut c_void,
            source_size: usize,
            image_handler: *mut *mut c_void,
        ) -> efi::Status {
            assert!(!bool::from(boot_policy));
            assert_eq!(1, parent_image_handler as usize);
            assert_eq!(2, device_path as usize);
            assert_eq!(5, source_size);
            // SAFETY: Test mock - reading source buffer to verify image data for load_image_from_source.
            let source = unsafe { slice::from_raw_parts(source_buffer.cast::<u8>(), source_size) };
            assert_eq!(&[1_u8, 2, 3, 4, 5], source);
            // SAFETY: The wrapper provides a writable image-handle output parameter.
            unsafe { image_handler.write(ptr::dangling_mut()) };
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - device_path is a fabricated non-null address used only to verify it
        // is passed through; the firmware mock does not dereference it.
        let device_path = unsafe { NonNull::new_unchecked(2_usize as _) };
        _ = boot_services.load_image_from_source(1_usize as _, Some(device_path), &[1_u8, 2, 3, 4, 5]);
    }

    #[test]
    fn test_load_image_from_file() {
        let boot_services = boot_services!(load_image = efi_load_image);

        extern "efiapi" fn efi_load_image(
            boot_policy: Boolean,
            parent_image_handler: *mut c_void,
            device_path: *mut device_path::Protocol,
            source_buffer: *mut c_void,
            source_size: usize,
            image_handler: *mut *mut c_void,
        ) -> efi::Status {
            assert!(!bool::from(boot_policy));
            assert_eq!(1, parent_image_handler as usize);
            assert_eq!(2, device_path as usize);
            assert_eq!(ptr::null_mut(), source_buffer);
            assert_eq!(0, source_size);
            // SAFETY: The wrapper provides a writable image-handle output parameter.
            unsafe { image_handler.write(ptr::dangling_mut()) };
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - file_device_path is a fabricated non-null address backed by a mock.
        let file_device_path = unsafe { NonNull::new_unchecked(2_usize as _) };
        _ = boot_services.load_image_from_file(1_usize as _, file_device_path);
    }

    #[test]
    #[should_panic = "Boot services function start_image is not initialized."]
    fn test_start_image_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.start_image(ptr::null_mut());
    }

    #[test]
    fn test_start_image() {
        let boot_services = boot_services!(start_image = efi_start_image);

        extern "efiapi" fn efi_start_image(
            image_handle: efi::Handle,
            exit_data_size: *mut usize,
            exit_data: *mut *mut Char16,
        ) -> efi::Status {
            assert_eq!(1, image_handle as usize);
            assert_ne!(ptr::null_mut(), exit_data_size);
            assert_ne!(ptr::null_mut(), exit_data);
            efi::Status::SUCCESS
        }

        boot_services.start_image(1_usize as _).unwrap();
    }

    #[test]
    #[should_panic = "Boot services function unload_image is not initialized."]
    fn test_unload_image_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.unload_image(ptr::null_mut());
    }

    #[test]
    fn test_unload_image() {
        let boot_services = boot_services!(unload_image = efi_unload_image);

        extern "efiapi" fn efi_unload_image(image_handle: efi::Handle) -> efi::Status {
            assert_eq!(1, image_handle as usize);
            efi::Status::SUCCESS
        }

        _ = boot_services.unload_image(1_usize as _);
    }

    #[test]
    #[should_panic = "Boot services function exit is not initialized."]
    fn test_exit_not_init() {
        let boot_services = boot_services!();
        // SAFETY: Test code - all pointers are null/None; expected to panic before any dereference.
        _ = unsafe { boot_services.exit(ptr::null_mut(), efi::Status::SUCCESS, None) };
    }

    #[test]
    fn test_exit() {
        let boot_services = boot_services!(exit = efi_exit);

        extern "efiapi" fn efi_exit(
            image_handle: efi::Handle,
            exit_status: efi::Status,
            exit_data_size: usize,
            exit_data: *mut u16,
        ) -> efi::Status {
            assert_eq!(1, image_handle as usize);
            assert_eq!(efi::Status::SUCCESS, exit_status);
            assert_eq!(0, exit_data_size);
            assert_eq!(ptr::null_mut(), exit_data);
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - exit_data is None so no buffer validity is required.
        unsafe { boot_services.exit(1_usize as _, efi::Status::SUCCESS, None) }.unwrap();
    }

    #[test]
    #[should_panic = "Boot services function exit_boot_services is not initialized."]
    fn test_exit_boot_services_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.exit_boot_services(ptr::null_mut(), 0);
    }

    #[test]
    fn test_exit_boot_services() {
        let boot_services = boot_services!(exit_boot_services = efi_exit_boot_services);

        extern "efiapi" fn efi_exit_boot_services(image_handle: efi::Handle, map_key: usize) -> efi::Status {
            assert_eq!(1, image_handle as usize);
            assert_eq!(2, map_key);
            efi::Status::SUCCESS
        }

        boot_services.exit_boot_services(1_usize as _, 2).unwrap();
    }

    #[test]
    fn test_get_memory_map() {
        let boot_services = boot_services!(
            get_memory_map = efi_get_memory_map,
            allocate_pool = efi_allocate_pool_use_box,
            free_pool = efi_free_pool_use_box
        );

        extern "efiapi" fn efi_get_memory_map(
            memory_map_size: *mut usize,
            memory_map: *mut efi::MemoryDescriptor,
            _map_key: *mut usize,
            descriptor_size: *mut usize,
            descriptor_version: *mut u32,
        ) -> efi::Status {
            if memory_map_size.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }

            // SAFETY: Test mock - reading memory_map_size to check if buffer allocation is needed.
            let memory_map_size_value = unsafe { *memory_map_size };
            if memory_map_size_value == 0 {
                // SAFETY: Test mock - writing required buffer size to simulate a BUFFER_TOO_SMALL response.
                unsafe { ptr::write(memory_map_size, 0x400) };
                return efi::Status::BUFFER_TOO_SMALL;
            }

            // SAFETY: Test mock - writing memory map descriptor data to output parameters.
            unsafe {
                (*memory_map).physical_start = 0xffffffffaaaabbbb;
                *descriptor_size = mem::size_of::<efi::MemoryDescriptor>();
                *descriptor_version = 1;
            }
            efi::Status::SUCCESS
        }

        let status = boot_services.get_memory_map();

        match status {
            Ok(memory_map) => {
                assert_eq!(memory_map.map_key, 0);
                assert_eq!(memory_map.descriptor_version, 1);
                assert_eq!(memory_map.descriptors[0].physical_start, 0xffffffffaaaabbbb);
            }
            Err((status, _)) => {
                panic!("Error: {status:?}");
            }
        }
    }

    #[test]
    #[should_panic = "Boot services function set_watchdog_timer is not initialized."]
    fn test_set_watchdog_timer_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.set_watchdog_timer(0);
    }

    #[test]
    fn test_set_watchdog_timer() {
        let boot_services = boot_services!(set_watchdog_timer = efi_set_watchdog_timer);

        extern "efiapi" fn efi_set_watchdog_timer(
            timeout: usize,
            watchdog_code: u64,
            data_size: usize,
            watchdog_data: *mut u16,
        ) -> efi::Status {
            assert_eq!(10, timeout);
            assert_eq!(0, watchdog_code);
            assert_eq!(0, data_size);
            assert_eq!(ptr::null_mut(), watchdog_data);
            efi::Status::SUCCESS
        }

        boot_services.set_watchdog_timer(10).unwrap();
    }

    #[test]
    #[should_panic = "Boot services function stall is not initialized."]
    fn test_stall_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.stall(0);
    }

    #[test]
    fn test_stall() {
        let boot_services = boot_services!(stall = efi_stall);
        extern "efiapi" fn efi_stall(microsecondes: usize) -> efi::Status {
            assert_eq!(10, microsecondes);
            efi::Status::SUCCESS
        }
        let status = boot_services.stall(10);
        assert_eq!(Ok(()), status);
    }

    #[test]
    #[should_panic = "Boot services function copy_mem is not initialized."]
    fn test_copy_mem_not_init() {
        let boot_services = boot_services!();
        let mut dest = 0;
        let src = 0;
        boot_services.copy_mem(&mut dest, &src);
    }

    #[test]
    fn test_copy_mem() {
        let boot_services = boot_services!(copy_mem = efi_copy_mem);

        static A: [i32; 5] = [1, 2, 3, 4, 5];
        static mut B: [i32; 5] = [0; 5];

        extern "efiapi" fn efi_copy_mem(dest: *mut c_void, src: *mut c_void, length: usize) {
            assert_eq!(ptr::addr_of!(B) as usize, dest as usize);
            assert_eq!(ptr::addr_of!(A) as usize, src as usize);
            assert_eq!(5 * mem::size_of::<i32>(), length);
        }
        // SAFETY: Test code - B is a mutable static that we're taking a reference to for the test.
        boot_services.copy_mem(unsafe { &mut B }, &A);
    }

    #[test]
    #[should_panic = "Boot services function set_mem is not initialized."]
    fn test_set_mem_not_init() {
        let boot_services = boot_services!();
        boot_services.set_mem(&mut [0], 0);
    }

    #[test]
    fn test_set_mem() {
        let boot_services = boot_services!(set_mem = efi_set_mem);

        static mut BUFFER: [u8; 16] = [0; 16];

        extern "efiapi" fn efi_set_mem(buffer: *mut c_void, size: usize, value: u8) {
            assert_eq!(ptr::addr_of!(BUFFER) as usize, buffer as usize);
            assert_eq!(16, size);
            assert_eq!(8, value);
        }
        // SAFETY: Test code - BUFFER is a mutable static that we're taking a reference to for the test.
        boot_services.set_mem(unsafe { &mut BUFFER }, 8);
    }

    #[test]
    #[should_panic = "Boot services function get_next_monotonic_count is not initialized."]
    fn test_get_next_monotonic_count_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.get_next_monotonic_count();
    }

    #[test]
    fn test_get_next_monotonic_count() {
        let boot_services = boot_services!(get_next_monotonic_count = efi_get_next_monotonic_count);
        extern "efiapi" fn efi_get_next_monotonic_count(count: *mut u64) -> efi::Status {
            // SAFETY: Test code - writing a known value to the output parameter passed by the caller.
            unsafe { ptr::write(count, 89) };
            efi::Status::SUCCESS
        }
        let status = boot_services.get_next_monotonic_count().unwrap();
        assert_eq!(89, status);
    }

    #[test]
    #[should_panic = "Boot services function install_configuration_table is not initialized."]
    fn test_install_configuration_table_not_init() {
        let boot_services = boot_services!();
        let table = Box::new(());
        // SAFETY: Test code - intentionally testing that the function panics when not initialized.
        _ = unsafe { boot_services.install_configuration_table(&efi::Guid::from_bytes(&[0; 16]), table) };
    }

    #[test]
    fn test_install_configuration_table() {
        let boot_services = boot_services!(install_configuration_table = efi_install_configuration_table);

        static GUID: efi::Guid = efi::Guid::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        static mut TABLE: i32 = 10;

        extern "efiapi" fn efi_install_configuration_table(guid: *mut efi::Guid, table: *mut c_void) -> efi::Status {
            assert_eq!(ptr::addr_of!(GUID) as usize, guid as usize);
            assert_eq!(ptr::addr_of!(TABLE) as usize, table as usize);
            // SAFETY: Test code - reading static data for assertion verification.
            assert_eq!(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16], unsafe { ptr::read(guid) }.as_bytes());
            // SAFETY: Test code - reading static data for assertion verification.
            assert_eq!(10, unsafe { ptr::read(table.cast::<i32>()) });
            efi::Status::SUCCESS
        }

        // SAFETY: Test code - TABLE is a mutable static that we're taking a reference to for the test.
        unsafe { boot_services.install_configuration_table(&GUID, &mut TABLE) }.unwrap();
    }

    #[test]
    #[should_panic = "Boot services function calculate_crc32 is not initialized."]
    fn test_calculate_crc32_not_init() {
        let boot_services = boot_services!();
        _ = boot_services.calculate_crc_32(&[0]);
    }

    #[test]
    fn test_calculate_crc32() {
        let boot_services = boot_services!(calculate_crc32 = efi_calculate_crc32);

        static BUFFER: [u8; 16] = [0; 16];

        extern "efiapi" fn efi_calculate_crc32(
            buffer_ptr: *mut c_void,
            buffer_size: usize,
            crc: *mut u32,
        ) -> efi::Status {
            // SAFETY: Test code - verifying and writing data for testing CRC calculation.
            unsafe {
                assert_eq!(ptr::addr_of!(BUFFER) as usize, buffer_ptr as usize);
                assert_eq!(BUFFER.len(), buffer_size);
                ptr::write(crc, 10);
            }
            efi::Status::SUCCESS
        }

        let crc = boot_services.calculate_crc_32(&BUFFER).unwrap();
        assert_eq!(10, crc);
    }

    #[test]
    fn test_debug_output_should_not_crash() {
        let boot_services = boot_services!();
        let debug_str = format!("{boot_services:?}");
        assert!(!debug_str.is_empty());
        assert!(debug_str.contains("StandardBootServices"));
    }
}
