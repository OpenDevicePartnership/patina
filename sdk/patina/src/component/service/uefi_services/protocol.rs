//! Protocol services for Patina components.
//!
//! [`ProtocolServices`] exposes UEFI protocol installation and discovery to components. Its generic methods bind a
//! protocol interface type to its GUID using [`ProtocolInterface`], so components can install and locate protocols
//! without handling a raw pointer or GUID directly. A provider supplies the implementation as a
//! [`ProtocolServicesBackend`], which works with the opaque [`Handle`] and [`ProtocolPtr`] tokens and is not part of
//! the component-facing API.
//!
//! Most components should prefer consuming higher-level Patina services over using protocols
//! directly. This service exists for the cases where a component must publish or consume a
//! protocol. For example, when providing or using code with C drivers that use protocols.
//!
//! # Consuming a protocol over time
//!
//! A UEFI protocol can be installed and uninstalled at any point, so a plain `&P` handed out once
//! can dangle later. [`ProtocolServices`] offers four access styles, focusing on different
//! use cases:
//!
//! - [`with_protocol`](ProtocolServices::with_protocol) - Run a closure with the interface.
//!   Useful for a single, immediate use. The reference cannot escape the closure.
//! - [`with_protocol_on`](ProtocolServices::with_protocol_on) - Like `with_protocol`, but acts
//!   on a specific handle, obtained with [`locate_first_handle`](ProtocolServices::locate_first_handle)
//!   or [`locate_handles_for`](ProtocolServices::locate_handles_for).
//! - [`locate_token`](ProtocolServices::locate_token) - A [`ProtocolToken`] that stores
//!   only a handle and never dangles. Useful for keeping a reference for the rest of boot.
//!   Re-validate each use with [`resolve`](ProtocolServices::resolve).
//! - [`on_protocol_installed`](ProtocolServices::on_protocol_installed) - A callback that runs
//!   for each present and future install of the protocol. Useful when another component installs the
//!   protocol later.
//!
//! [`open_protocol`](ProtocolServices::open_protocol) records a usage in the protocol database
//! for as long as the guard is held (see [`ProtocolGuard`]), so the access is visible to other
//! agents through `OpenProtocolInformation()`. The other accessors do not record a usage.
//!
//! # Opening with attributes
//!
//! [`open_protocol`](ProtocolServices::open_protocol) takes an [`OpenAttributes`] value and the
//! caller's agent [`Handle`], which is obtained from [`ProtocolServices::register_agent`] and kept
//! by the component. The attribute chosen determines what happens when another agent tries to uninstall
//! the protocol while the guard is held:
//!
//! - [`OpenAttributes::Shared`] is advisory only and the DXE Core clears it automatically on uninstall,
//!   so it never blocks.
//! - [`OpenAttributes::Exclusive`] blocks uninstall until closed. When opening, it first attempts to
//!   disconnect an existing `ByDriver` holder so the exclusive open can succeed.
//! - [`OpenAttributes::ByDriver`] and [`OpenAttributes::ByDriverExclusive`] mark the caller as
//!   managing a controller with this protocol. Uninstall attempts to release them by calling the
//!   caller's driver binding `Stop()`, if one was installed with
//!   [`install_driver_binding`](ProtocolServices::install_driver_binding). `Stop()` must close the
//!   usage to actually release it (returning `Ok(())` alone does not). If the usage is still open
//!   afterward, uninstall fails with [`ProtocolError::AccessDenied`]. See [`super::driver_model::driver_binding`]
//!   for details.
//! - [`OpenAttributes::ByChildController`] records that a child controller depends on the parent's
//!   protocol. Like `Exclusive`, it blocks uninstall until closed.
//!
//! Dropping the guard releases the usage automatically.
//!
//! # Marker protocols
//!
//! Some UEFI protocols exist only as a signal, with no interface data. These are marked by a NULL
//! interface pointer.
//!
//! If you need to install such a protocol, implement [`MarkerProtocol`] (in addition to
//! [`ProtocolInterface`]) for a zero-sized type bound to the marker's GUID, then install it with
//! [`install_marker_protocol`](ProtocolServices::install_marker_protocol). Implementing
//! [`MarkerProtocol`] for a type that is not zero-sized fails to compile. You can check whether a
//! marker is installed with [`is_marker_protocol_installed`](ProtocolServices::is_marker_protocol_installed).
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;

use crate::base::UefiSpecVersion;
use crate::base::driver::{
    OPEN_PROTOCOL_BY_CHILD_CONTROLLER, OPEN_PROTOCOL_BY_DRIVER, OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
    OPEN_PROTOCOL_EXCLUSIVE, OPEN_PROTOCOL_GET,
};
use crate::base::error::EfiError;
use crate::base::guid::BinaryGuid;
use crate::base::protocol::{MarkerProtocol, ProtocolInterface};
use crate::component::service::{IntoService, Service};
use crate::uefi::device_path::{DevicePath, DevicePathBuf};

pub use super::driver_model::driver_binding::DriverBinding;
use super::driver_model::{component_name, driver_binding, driver_supported_efi_version};
pub use super::handle::Handle;
pub use super::tpl::Tpl;

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// An opaque pointer to a protocol interface.
///
/// This token is returned by the erased [`ProtocolServicesBackend::locate_interface`] method and consumed
/// by [`ProtocolServicesBackend::install_interface`]. Components should use the typed methods on
/// [`ProtocolServices`] rather than handling this token directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolPtr(NonNull<c_void>);

impl ProtocolPtr {
    /// Wraps a raw interface pointer.
    ///
    /// This is intended for use by service implementations and [`ProtocolServices`], not
    /// component authors.
    #[doc(hidden)]
    pub fn from_raw(interface: *mut c_void) -> Option<Self> {
        NonNull::new(interface).map(Self)
    }

    /// Returns the raw interface pointer.
    ///
    /// This is intended for use by service implementations and [`ProtocolServices`], not
    /// component authors.
    #[doc(hidden)]
    pub fn as_raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

/// A callback invoked with the handle of each interface installed for a watched protocol and
/// its notification registration.
///
/// Supplied to [`ProtocolServicesBackend::register_install_notify`] (usually using
/// [`ProtocolServices::on_protocol_installed`]). It runs for handles already present when the
/// notification is registered and for every future install, until the registration is cancelled.
pub type NotifyCallback = Box<dyn FnMut(Handle, NotifyRegistration) + 'static>;

/// An opaque token for an active protocol-installation notification.
///
/// Returned by [`ProtocolServices::on_protocol_installed`] and carried by [`ProtocolInstallContext`]. Keep it
/// for as long as the notification should stay active, then pass it to
/// [`ProtocolServices::cancel`] to stop it.
/// Dropping the token does not cancel the notification. The registration is intentionally long-lived
/// so it can outlive the component that created it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotifyRegistration {
    event: usize,
    registration: usize,
    context: usize,
}

impl NotifyRegistration {
    /// Wraps the raw pieces of a registration produced by the service implementation.
    ///
    /// This is intended for use by service implementations, not component authors.
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub fn from_raw(event: *mut c_void, registration: *mut c_void, context: *mut c_void) -> Self {
        Self { event: event as usize, registration: registration as usize, context: context as usize }
    }

    /// Returns the raw notification event handle.
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub fn event(&self) -> *mut c_void {
        self.event as *mut c_void
    }

    /// Returns the raw registration key.
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub fn registration(&self) -> *mut c_void {
        self.registration as *mut c_void
    }

    /// Returns the raw notification context pointer.
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub fn context(&self) -> *mut c_void {
        self.context as *mut c_void
    }
}

/// The UEFI `OpenProtocol()` attribute a component is opening a protocol with.
///
/// Each variant matches one of the attribute combinations the UEFI spec defines for
/// `EFI_BOOT_SERVICES.OpenProtocol()`. `BY_HANDLE_PROTOCOL` and `TEST_PROTOCOL` are not
/// represented. `BY_HANDLE_PROTOCOL` only matters for the `HandleProtocol()` compatibility, which is
/// served by [`ProtocolServicesBackend::interface_on_handle`], and `TEST_PROTOCOL` does not return an
/// actual interface, so it does not fit the interface of [`ProtocolServices::open_protocol`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAttributes {
    /// A shared, non-exclusive open. Matches `GET_PROTOCOL`.
    Shared,
    /// An exclusive open. Matches `EXCLUSIVE`.
    Exclusive,
    /// Opens as a driver managing a controller. Matches `BY_DRIVER`.
    ///
    /// `controller` is the controller the driver manages with this protocol. `None` records the handle the protocol
    /// is opened on, which is the usual case. `Some` is for a driver that opens a protocol on another handle on behalf
    /// of the controller it manages, for example a child it created through a service binding protocol.
    ByDriver {
        /// The controller this usage is recorded for, or `None` for the handle being opened.
        controller: Option<Handle>,
    },
    /// Like [`Self::ByDriver`], but also attempts to disconnect an existing `BY_DRIVER` holder
    /// first. Matches `BY_DRIVER | EXCLUSIVE`.
    ByDriverExclusive {
        /// The controller this usage is recorded for, or `None` for the handle being opened.
        controller: Option<Handle>,
    },
    /// Records that a child controller uses the protocol. Matches `BY_CHILD_CONTROLLER`.
    ByChildController {
        /// The child controller using the protocol. Must differ from the handle being opened.
        controller: Handle,
    },
}

impl OpenAttributes {
    /// Returns the controller handle recorded for a usage of `handle` opened with this attribute, if any.
    #[doc(hidden)]
    pub fn controller(self, handle: Handle) -> Option<Handle> {
        match self {
            Self::Shared | Self::Exclusive => None,
            Self::ByDriver { controller } | Self::ByDriverExclusive { controller } => {
                Some(controller.unwrap_or(handle))
            }
            Self::ByChildController { controller } => Some(controller),
        }
    }

    /// Returns the raw `EFI_OPEN_PROTOCOL_*` attribute bits this value represents.
    #[doc(hidden)]
    pub fn bits(self) -> u32 {
        match self {
            Self::Shared => OPEN_PROTOCOL_GET,
            Self::Exclusive => OPEN_PROTOCOL_EXCLUSIVE,
            Self::ByDriver { .. } => OPEN_PROTOCOL_BY_DRIVER,
            Self::ByDriverExclusive { .. } => OPEN_PROTOCOL_BY_DRIVER_EXCLUSIVE,
            Self::ByChildController { .. } => OPEN_PROTOCOL_BY_CHILD_CONTROLLER,
        }
    }
}

/// A view of a protocol interface on a specific handle.
///
/// Returned by [`ProtocolServices::open_protocol`]. It dereferences to the protocol interface
/// and ties that reference to the borrow of the service. For access that must persist across dispatch,
/// a [`ProtocolToken`] should be used instead.
///
/// Opening the guard records a usage in the protocol database under the caller's agent handle and
/// chosen [`OpenAttributes`], visible to other agents through `OpenProtocolInformation()`. Dropping
/// the guard releases that usage. See the module documentation for what each attribute means for
/// uninstall.
///
/// A guard returned by [`ProtocolServices::open_protocol_or_started`] for a usage the agent already held
/// (see [`Self::is_already_started`]) does not own that usage and leaves it open when dropped.
#[must_use]
pub struct ProtocolGuard<'a, P: ProtocolInterface> {
    interface: &'a P,
    handle: Handle,
    agent: Handle,
    controller: Option<Handle>,
    service: &'a ProtocolServices,
    owned: bool,
}

impl<P: ProtocolInterface> ProtocolGuard<'_, P> {
    /// Returns `true` if the agent already held this usage before the guard was opened, so dropping the guard
    /// leaves it open.
    pub fn is_already_started(&self) -> bool {
        !self.owned
    }

    /// Keeps the usage open after the guard goes away and returns a [`ProtocolToken`] for the interface.
    ///
    /// Use this in a driver binding's `Start()` to hold a `ByDriver` or `ByChildController` usage until `Stop()`,
    /// which must then release it with [`ProtocolServices::close_protocol`].
    pub fn keep_open(self) -> ProtocolToken<P> {
        let token = ProtocolToken::new(self.handle);
        core::mem::forget(self);
        token
    }
}

impl<P: ProtocolInterface> core::ops::Deref for ProtocolGuard<'_, P> {
    type Target = P;

    fn deref(&self) -> &P {
        self.interface
    }
}

impl<P: ProtocolInterface> Drop for ProtocolGuard<'_, P> {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        let result = self.service.backend.close_interface(self.handle, P::PROTOCOL_GUID, self.agent, self.controller);
        // The core may have released the usage (NotFound) or freed the handle with its last protocol
        // (InvalidParameter).
        debug_assert!(
            matches!(result, Ok(()) | Err(ProtocolError::NotFound | ProtocolError::InvalidParameter)),
            "closing a usage opened by open_protocol failed unexpectedly: {result:?}"
        );
    }
}

/// A protocol interface installed from a `Box<P>` by [`ProtocolServices::install_protocol_owned`].
///
/// The token owns the allocation. It should be passed to [`ProtocolServices::uninstall_protocol`] to uninstall
/// the interface and get the box back. Dropping the token leaves the interface installed and leaks the allocation.
#[must_use]
pub struct InstalledProtocol<P: ProtocolInterface> {
    handle: Handle,
    interface: NonNull<P>,
}

impl<P: ProtocolInterface> InstalledProtocol<P> {
    /// The handle the interface is installed on.
    pub fn handle(&self) -> Handle {
        self.handle
    }

    /// The installed interface.
    pub fn interface(&self) -> &P {
        // SAFETY: `interface` came from `Box::into_raw` and is only freed by `uninstall_protocol`, which consumes
        // this token.
        unsafe { self.interface.as_ref() }
    }
}

impl<P: ProtocolInterface> core::fmt::Debug for InstalledProtocol<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InstalledProtocol").field("handle", &self.handle).field("interface", &self.interface).finish()
    }
}

/// A revocable reference to a protocol interface on a specific handle.
///
/// Unlike a `&P`, a token never dangles. It only stores a handle, so it is safe to keep for the
/// whole boot. Each use is re-validated through [`ProtocolServices::resolve`], which returns
/// `None` if the interface is no longer installed on the handle.
///
/// The token identifies a specific handle. It does not detect handle reuse. For example, if the
/// DXE Core were to recycle a handle value for a different object that also installs `P`, a stale
/// token could resolve to that object. Since the Patina DXE Core does not recycle handle values,
/// this is not expected to occur in practice.
#[derive(Debug)]
pub struct ProtocolToken<P: ProtocolInterface> {
    handle: Handle,
    _marker: PhantomData<fn() -> P>,
}

impl<P: ProtocolInterface> ProtocolToken<P> {
    /// Creates a token referring to `handle`.
    ///
    /// This is intended for use by the typed extension methods. Component authors obtain a token
    /// from [`ProtocolServices::locate_token`].
    #[doc(hidden)]
    pub fn new(handle: Handle) -> Self {
        Self { handle, _marker: PhantomData }
    }

    /// Returns the handle this token refers to.
    pub fn handle(&self) -> Handle {
        self.handle
    }
}

impl<P: ProtocolInterface> Clone for ProtocolToken<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: ProtocolInterface> Copy for ProtocolToken<P> {}

/// Errors that can occur when using [`ProtocolServices`].
#[non_exhaustive]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ProtocolError {
    /// A provided parameter was invalid.
    InvalidParameter,
    /// The requested protocol or handle was not found.
    NotFound,
    /// The requested operation is not supported, for example a driver binding that does not support a controller.
    Unsupported,
    /// The system is out of resources to complete the operation.
    OutOfResources,
    /// The requested access conflicts with an existing exclusive or driver-owned usage.
    AccessDenied,
    /// The same agent already has the protocol open `BY_DRIVER` (or `BY_DRIVER | EXCLUSIVE`) on the
    /// same handle. The original usage is left in place and no new usage is recorded, so
    /// [`ProtocolServices::open_protocol`] returns this as an `Err` rather than a guard.
    AlreadyStarted,
    /// A device error occurred, for example a driver binding that could not start or stop a controller.
    DeviceError,
    /// An unexpected internal error occurred.
    Internal,
}

#[cfg_attr(coverage, coverage(off))]
impl From<crate::uefi::tpl_mutex::TplMutexError> for ProtocolError {
    fn from(_: crate::uefi::tpl_mutex::TplMutexError) -> Self {
        Self::AccessDenied
    }
}

impl From<ProtocolError> for EfiError {
    fn from(value: ProtocolError) -> Self {
        match value {
            ProtocolError::InvalidParameter => EfiError::InvalidParameter,
            ProtocolError::NotFound => EfiError::NotFound,
            ProtocolError::Unsupported | ProtocolError::Internal => EfiError::Unsupported,
            ProtocolError::OutOfResources => EfiError::OutOfResources,
            ProtocolError::AccessDenied => EfiError::AccessDenied,
            ProtocolError::AlreadyStarted => EfiError::AlreadyStarted,
            ProtocolError::DeviceError => EfiError::DeviceError,
        }
    }
}

impl From<EfiError> for ProtocolError {
    fn from(value: EfiError) -> Self {
        match value {
            EfiError::InvalidParameter => ProtocolError::InvalidParameter,
            EfiError::NotFound => ProtocolError::NotFound,
            EfiError::Unsupported => ProtocolError::Unsupported,
            EfiError::OutOfResources => ProtocolError::OutOfResources,
            EfiError::AccessDenied => ProtocolError::AccessDenied,
            EfiError::AlreadyStarted => ProtocolError::AlreadyStarted,
            EfiError::DeviceError => ProtocolError::DeviceError,
            _ => ProtocolError::Internal,
        }
    }
}

/// An implementation of [`ProtocolServices`].
///
/// This trait is object-safe and works with opaque tokens. It is implemented by the code that produces the
/// service, such as the Patina DXE Core, and by test mocks. Components do not call it. They use
/// [`ProtocolServices`], whose methods bind these primitives to typed protocol interfaces.
///
/// # TPL
/// Methods that access the protocol database must be called at or below `TPL_NOTIFY`.
/// The UEFI specification requires the corresponding Protocol Handler Services APIs to be called
/// at or below `TPL_NOTIFY`. Patina's protocol-database lock also requires this ceiling.
/// [`Self::image_handle`] does not access the protocol database and is exempt from this restriction.
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait ProtocolServicesBackend: Send + Sync {
    /// Installs a protocol interface identified by `protocol` on a handle.
    ///
    /// If `handle` is `None`, a new handle is created. The (possibly new) handle is returned.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the interface could not be installed.
    fn install_interface(
        &self,
        handle: Option<Handle>,
        protocol: BinaryGuid,
        interface: ProtocolPtr,
    ) -> Result<Handle, ProtocolError>;

    /// Uninstalls a protocol interface identified by `protocol` from `handle`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if the handle/protocol/interface is not present.
    fn uninstall_interface(
        &self,
        handle: Handle,
        protocol: BinaryGuid,
        interface: ProtocolPtr,
    ) -> Result<(), ProtocolError>;

    /// Installs `protocol` as a marker on a handle, with no associated interface data.
    ///
    /// If `handle` is `None`, a new handle is created. The (possibly new) handle is returned. Internally,
    /// the protocol will have a null interface pointer, representing a marker protocol.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the marker could not be installed.
    fn install_marker(&self, handle: Option<Handle>, protocol: BinaryGuid) -> Result<Handle, ProtocolError>;

    /// Uninstalls the marker for `protocol` previously installed with [`Self::install_marker`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if `handle` does not have a marker for `protocol` installed.
    fn uninstall_marker(&self, handle: Handle, protocol: BinaryGuid) -> Result<(), ProtocolError>;

    /// Locates the first interface installed for `protocol`, from any handle.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no matching interface is installed.
    fn locate_interface(&self, protocol: BinaryGuid) -> Result<ProtocolPtr, ProtocolError>;

    /// Returns all handles that have `protocol` installed.
    ///
    /// Returns an empty list if no handle has the protocol installed.
    fn locate_handles(&self, protocol: BinaryGuid) -> Result<Vec<Handle>, ProtocolError>;

    /// Locates the handle of the device on `path` that supports `protocol`, plus the unmatched
    /// remainder of `path` beyond that device.
    ///
    /// This is the typed counterpart to the UEFI `LocateDevicePath()` boot service. It is commonly
    /// used to find the device (for example, a Simple File System or Firmware Volume) that owns a
    /// file identified by a full device path, leaving the device-relative suffix (a `FilePath` or
    /// PIWG Firmware File node) in the returned remainder.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no handle supporting `protocol` is a prefix of `path`.
    fn locate_device_path(
        &self,
        protocol: BinaryGuid,
        path: &DevicePath,
    ) -> Result<(Handle, DevicePathBuf), ProtocolError>;

    /// Returns the interface for `protocol` installed on a specific `handle`.
    ///
    /// This is a raw interface lookup. Unlike the UEFI `OpenProtocol()`/`HandleProtocol()` boot
    /// services, it does not record a usage (`AgentHandle`/`ControllerHandle`/`Attributes`) in the
    /// protocol database, so it has no effect on whether the protocol can later be uninstalled.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if `handle` does not have `protocol` installed.
    fn interface_on_handle(&self, handle: Handle, protocol: BinaryGuid) -> Result<ProtocolPtr, ProtocolError>;

    /// Opens `protocol` on `handle`, recording a usage in the protocol database so `protocol` is
    /// visible to other agents through `OpenProtocolInformation()`.
    ///
    /// `agent` should be a handle obtained once from [`Self::register_agent`] and kept by the
    /// caller. `attributes` selects the UEFI `OpenProtocol()` semantics to use. See the module
    /// documentation for what each variant means for uninstall.
    ///
    /// Component authors should consider using [`ProtocolServices::open_protocol`], which pairs
    /// this with [`Self::close_interface`] automatically through a [`ProtocolGuard`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Unsupported`] if `handle` does not have `protocol` installed, matching
    /// `OpenProtocol()`.
    /// Returns [`ProtocolError::AccessDenied`] if `attributes` conflicts with an existing usage
    /// held by a different agent (for example, another agent already holds `Exclusive` or
    /// `ByDriver`).
    /// Returns [`ProtocolError::AlreadyStarted`] if `attributes` is `ByDriver` or `ByDriverExclusive`
    /// and `agent` already holds the protocol open with those attributes on `handle`.
    /// Returns [`ProtocolError::InvalidParameter`] if `attributes` is not valid for the given
    /// handles (for example, `ByChildController` with `controller` equal to `handle`).
    fn open_interface(
        &self,
        handle: Handle,
        protocol: BinaryGuid,
        agent: Handle,
        attributes: OpenAttributes,
    ) -> Result<ProtocolPtr, ProtocolError>;

    /// Releases a usage previously recorded by [`Self::open_interface`] for the same `agent` and
    /// `controller`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no matching usage is currently open.
    fn close_interface(
        &self,
        handle: Handle,
        protocol: BinaryGuid,
        agent: Handle,
        controller: Option<Handle>,
    ) -> Result<(), ProtocolError>;

    /// Creates a fresh, stable handle a component can use as its own agent identity.
    ///
    /// Call this once and keep the returned [`Handle`] as a component field (the same "stored
    /// dependencies" pattern used for other services), then pass it as `agent` to
    /// [`Self::open_interface`]/[`Self::close_interface`]. The handle has no protocols installed on
    /// it beyond an internal marker, so it exists only as an identity.
    ///
    /// # Errors
    ///
    /// Returns an error if a handle could not be created, for example [`ProtocolError::OutOfResources`].
    fn register_agent(&self) -> Result<Handle, ProtocolError>;

    /// Returns the handle of the image that the component installing the driver binding protocol belongs to.
    /// For example, components that are part of the Patina DXE Core would return the DXE Core's image handle.
    ///
    /// It carries the `EFI_LOADED_IMAGE_PROTOCOL` that identifies the image by name and location.
    fn image_handle(&self) -> Handle;

    /// Registers `callback` to run for each handle on which `protocol` is installed.
    ///
    /// The callback runs once for each handle that already has the protocol installed, and again
    /// for every future install, until the registration is cancelled with
    /// [`Self::cancel_install_notify`]. The callback runs at `notify_tpl` and receives the
    /// registration, which it may cancel even if invoked before this method returns. In that case
    /// the returned registration is no longer active.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::OutOfResources`] if the notification could not be registered.
    /// Returns [`ProtocolError::InvalidParameter`] if `notify_tpl` is [`Tpl::HighLevel`], which this
    /// registration cannot support.
    fn register_install_notify(
        &self,
        protocol: BinaryGuid,
        notify_tpl: Tpl,
        callback: NotifyCallback,
    ) -> Result<NotifyRegistration, ProtocolError>;

    /// Cancels a notification previously registered with [`Self::register_install_notify`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if `registration` is not an active registration.
    fn cancel_install_notify(&self, registration: NotifyRegistration) -> Result<(), ProtocolError>;
}

// `Sealed` is inside the private `sealed` module so that it is `pub` (can be a supertrait of `IntoStaticInterface`)
// but it cannot be implemented itself outside the module (https://rust-lang.github.io/api-guidelines/future-proofing.html).
mod sealed {
    //! Restricts [`IntoStaticInterface`] to the two forms `install_protocol` supports.
    pub trait Sealed {}
    impl<P> Sealed for &'static P {}
    impl<P> Sealed for &'static mut P {}
    impl<P> Sealed for alloc::boxed::Box<P> {}
}

/// A value that [`ProtocolServices::install_protocol`] can commit as a permanent interface.
///
/// Implemented for `&'static P` (and `&'static mut P`), which install at no extra cost since they
/// are already permanent, and for `Box<P>`, which is only leaked once installation actually
/// succeeds. A failed install drops the box instead of leaking it.
pub trait IntoStaticInterface<P>: sealed::Sealed {
    /// Returns a pointer to the interface without giving up ownership yet.
    #[doc(hidden)]
    fn as_interface_ptr(&self) -> *const P;

    /// Called once installation succeeds, committing the interface as permanently `'static`.
    #[doc(hidden)]
    fn commit(self);
}

impl<P> IntoStaticInterface<P> for &'static P {
    fn as_interface_ptr(&self) -> *const P {
        *self
    }

    fn commit(self) {}
}

impl<P> IntoStaticInterface<P> for &'static mut P {
    fn as_interface_ptr(&self) -> *const P {
        &raw const **self
    }

    fn commit(self) {}
}

impl<P> IntoStaticInterface<P> for Box<P> {
    fn as_interface_ptr(&self) -> *const P {
        &raw const **self
    }

    fn commit(self) {
        Box::leak(self);
    }
}

/// Protocol installation and discovery services.
///
/// These generic methods bind a protocol interface type `P` to its GUID with [`ProtocolInterface`],
/// so callers do not need to handle a raw pointer or GUID.
///
/// This service is usually implemented by the Patina DXE Core. Components consume it by adding a
/// [`Service<ProtocolServices>`](crate::component::service::Service) parameter to their entry point.
///
/// # Examples
///
/// ```rust,no_run
/// use patina::component::service::{Service, uefi_services::protocol::ProtocolServices};
/// use patina::error::Result;
/// use patina::standard::efi::protocols::graphics_output::Protocol as GraphicsOutput;
///
/// fn entry_point(protocols: Service<ProtocolServices>) -> Result<()> {
///     if let Ok(gop) = protocols.locate_protocol::<GraphicsOutput>() {
///         let mode = gop.mode;
///         // ... use the protocol ...
///     }
///     Ok(())
/// }
/// ```
///
/// # TPL
/// All methods must be called at or below `TPL_NOTIFY`, matching [`ProtocolServicesBackend`].
/// A returned [`ProtocolGuard`] must also be dropped at or below `TPL_NOTIFY` when it closes the protocol.
#[derive(Clone, IntoService)]
#[service(ProtocolServices)]
pub struct ProtocolServices {
    backend: Arc<dyn ProtocolServicesBackend>,
}

/// The notification a self-managed protocol-installation callback is running for.
///
/// Passed to the callback of [`ProtocolServices::on_protocol_installed_self_managed`] once for each handle the
/// protocol is installed on. [`Self::cancel`] consumes it, so a callback cannot cancel the same invocation's
/// registration twice.
#[must_use = "the notification stays registered until it is cancelled with `cancel`"]
pub struct ProtocolInstallContext {
    services: ProtocolServices,
    handle: Handle,
    registration: NotifyRegistration,
}

impl ProtocolInstallContext {
    /// Returns the handle the protocol was installed on.
    pub fn handle(&self) -> Handle {
        self.handle
    }

    /// Cancels the notification, so the callback is not run for any further installs.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the notification is not active.
    pub fn cancel(self) -> Result<(), ProtocolError> {
        self.services.cancel(self.registration)
    }
}

impl core::fmt::Debug for ProtocolInstallContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ProtocolInstallContext").field("handle", &self.handle).finish_non_exhaustive()
    }
}

impl ProtocolServices {
    /// Creates the service from a [`ProtocolServicesBackend`].
    ///
    /// This is intended for the code that produces the service, not for component authors.
    #[doc(hidden)]
    pub fn new(backend: impl ProtocolServicesBackend + 'static) -> Self {
        Self { backend: Arc::new(backend) }
    }

    /// Creates the service from a shared [`ProtocolServicesBackend`], so the producer can keep using its own handle.
    #[doc(hidden)]
    pub fn from_shared(backend: Arc<dyn ProtocolServicesBackend>) -> Self {
        Self { backend }
    }

    /// Creates a [`Service`] backed by `backend` for use in tests.
    ///
    /// See [`Service::mock`].
    pub fn mock(backend: impl ProtocolServicesBackend + 'static) -> Service<Self> {
        Service::mock(Box::new(Self::new(backend)))
    }

    /// Creates a new, stable handle a component can use as its own agent identity.
    ///
    /// Call this once and keep the returned [`Handle`] as a component field (the same "stored
    /// dependencies" pattern used for other services), then pass it as `agent` to
    /// [`Self::open_protocol`] and [`Self::close_protocol`]. The handle has no protocols installed on
    /// it beyond an internal marker, so it exists only as an identity.
    ///
    /// # Errors
    ///
    /// Returns an error if a handle could not be created, for example [`ProtocolError::OutOfResources`].
    pub fn register_agent(&self) -> Result<Handle, ProtocolError> {
        self.backend.register_agent()
    }

    /// Returns the handle of the image that the component installing the driver binding protocol belongs to.
    /// For example, components that are part of the Patina DXE Core would return the DXE Core's image handle.
    ///
    /// It carries the `EFI_LOADED_IMAGE_PROTOCOL` that identifies the image by name and location.
    pub fn image_handle(&self) -> Handle {
        self.backend.image_handle()
    }

    /// Locates the first interface for protocol `P` and returns a typed reference to it.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no interface for `P` is installed.
    pub fn locate_protocol<P: ProtocolInterface>(&self) -> Result<&'static P, ProtocolError> {
        let ptr = self.backend.locate_interface(P::PROTOCOL_GUID)?;
        // SAFETY: `ProtocolInterface` is an `unsafe trait` whose contract guarantees that the
        // interface installed for `P::PROTOCOL_GUID` has the memory layout of `P`. The core
        // returns a non-null pointer to that interface.
        Ok(unsafe { &*(ptr.as_raw() as *const P) })
    }

    /// Installs `interface` for protocol `P` on a handle, creating a new handle if `handle` is
    /// `None`.
    ///
    /// Accepts a `&'static P`, which installs directly, or a `Box<P>`, which is only leaked once
    /// installation succeeds, so a failed install does not leak memory.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the interface could not be installed.
    pub fn install_protocol<P: ProtocolInterface>(
        &self,
        handle: Option<Handle>,
        interface: impl IntoStaticInterface<P>,
    ) -> Result<Handle, ProtocolError> {
        let ptr = ProtocolPtr::from_raw(interface.as_interface_ptr() as *mut c_void)
            .ok_or(ProtocolError::InvalidParameter)?;
        let handle = self.backend.install_interface(handle, P::PROTOCOL_GUID, ptr)?;
        interface.commit();
        Ok(handle)
    }

    /// Installs externally owned storage for protocol `P` without taking ownership.
    ///
    /// Prefer [`Self::install_protocol_owned`] when the interface owns its allocation. This method
    /// supports interfaces embedded in larger allocations and variable-length protocol buffers.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] for a null pointer, or the backend installation error.
    ///
    /// # Safety
    ///
    /// `interface` must point to a valid `P`, including any trailing data required by that protocol.
    /// The caller must keep the storage at the same address and uphold the protocol's access rules
    /// until it is successfully uninstalled and no permitted users remain.
    pub unsafe fn install_protocol_raw<P: ProtocolInterface>(
        &self,
        handle: Option<Handle>,
        interface: *mut P,
    ) -> Result<Handle, ProtocolError> {
        let interface = ProtocolPtr::from_raw(interface.cast()).ok_or(ProtocolError::InvalidParameter)?;
        self.backend.install_interface(handle, P::PROTOCOL_GUID, interface)
    }

    /// Uninstalls externally owned storage installed with [`Self::install_protocol_raw`].
    ///
    /// This does not free the storage. On failure it remains installed and must not be reclaimed.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] for a null pointer, or the backend removal error.
    ///
    /// # Safety
    ///
    /// `interface` must identify the installed `P` on `handle`. Its storage must remain valid and
    /// satisfy the installation contract until removal succeeds and no permitted users remain.
    pub unsafe fn uninstall_protocol_raw<P: ProtocolInterface>(
        &self,
        handle: Handle,
        interface: *mut P,
    ) -> Result<(), ProtocolError> {
        let interface = ProtocolPtr::from_raw(interface.cast()).ok_or(ProtocolError::InvalidParameter)?;
        self.backend.uninstall_interface(handle, P::PROTOCOL_GUID, interface)
    }

    /// Installs a marker identified by a runtime-selected GUID, without interface data.
    ///
    /// Prefer [`Self::install_marker_protocol`] when the marker type is known at compile time.
    ///
    /// # Errors
    ///
    /// Returns the backend installation error.
    pub fn install_marker(&self, handle: Option<Handle>, protocol: BinaryGuid) -> Result<Handle, ProtocolError> {
        self.backend.install_marker(handle, protocol)
    }

    /// Removes a marker identified by a runtime-selected GUID.
    ///
    /// # Errors
    ///
    /// Returns the backend removal error.
    pub fn uninstall_marker(&self, handle: Handle, protocol: BinaryGuid) -> Result<(), ProtocolError> {
        self.backend.uninstall_marker(handle, protocol)
    }

    /// Installs protocol `P` as a marker on a handle, creating a new handle if `handle` is `None`.
    ///
    /// A marker has no interface data. It is represented with a NULL interface pointer. This is
    /// occassionally used to signal through the protocol database that a capability or condition holds
    /// without publishing callable functions or data. `P` must implement [`MarkerProtocol`], which
    /// requires a zero-sized type.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the marker could not be installed.
    pub fn install_marker_protocol<P: MarkerProtocol>(&self, handle: Option<Handle>) -> Result<Handle, ProtocolError> {
        const { P::ASSERT_ZERO_SIZED };
        self.backend.install_marker(handle, P::PROTOCOL_GUID)
    }

    /// Uninstalls the marker for protocol `P` previously installed with [`Self::install_marker_protocol`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if `handle` does not have a marker for `P` installed.
    pub fn uninstall_marker_protocol<P: MarkerProtocol>(&self, handle: Handle) -> Result<(), ProtocolError> {
        const { P::ASSERT_ZERO_SIZED };
        self.backend.uninstall_marker(handle, P::PROTOCOL_GUID)
    }

    /// Returns whether protocol `P` is installed as a marker on any handle.
    ///
    /// A marker has no interface data, so use this rather than the typed accessors, which
    /// validate the `&P` interface.
    ///
    /// # Errors
    ///
    /// Returns an error only if the underlying query  fails. A marker that is simply not
    /// installed is reported as `Ok(false)`, not an error.
    pub fn is_marker_protocol_installed<P: MarkerProtocol>(&self) -> Result<bool, ProtocolError> {
        const { P::ASSERT_ZERO_SIZED };
        Ok(!self.backend.locate_handles(P::PROTOCOL_GUID)?.is_empty())
    }

    /// Returns all handles that have protocol `P` installed.
    ///
    /// Returns an empty list if no handle has protocol `P` installed.
    pub fn locate_handles_for<P: ProtocolInterface>(&self) -> Result<Vec<Handle>, ProtocolError> {
        self.backend.locate_handles(P::PROTOCOL_GUID)
    }

    pub(crate) fn locate_handles(&self, protocol: BinaryGuid) -> Result<Vec<Handle>, ProtocolError> {
        self.backend.locate_handles(protocol)
    }

    pub(crate) fn interface_on_handle(
        &self,
        handle: Handle,
        protocol: BinaryGuid,
    ) -> Result<ProtocolPtr, ProtocolError> {
        self.backend.interface_on_handle(handle, protocol)
    }

    /// Returns the raw pointer to protocol `P` installed on `handle`, without creating a Rust reference.
    ///
    /// Prefer [`Self::with_protocol_on`] for scoped shared access. This lookup records no usage and
    /// does not keep the interface installed or its storage alive or unchanged. The caller must
    /// establish those requirements, and any aliasing requirements, before dereferencing the pointer.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if `handle` does not have `P` installed.
    pub fn protocol_ptr_on<P: ProtocolInterface>(&self, handle: Handle) -> Result<NonNull<P>, ProtocolError> {
        self.backend.interface_on_handle(handle, P::PROTOCOL_GUID).map(|interface| interface.0.cast())
    }

    /// Locates the handle of the device on `path` that supports protocol `P`, plus the unmatched
    /// remainder of `path` beyond that device.
    ///
    /// This is the typed counterpart to the UEFI `LocateDevicePath()` boot service. It is commonly
    /// used to find the device (for example, a Simple File System or Firmware Volume) that owns a
    /// file identified by a full device path, leaving the device-relative suffix (a `FilePath` or
    /// PIWG Firmware File node) in the returned remainder.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no handle supporting `P` is a prefix of `path`.
    pub fn locate_device_path_for<P: ProtocolInterface>(
        &self,
        path: &DevicePath,
    ) -> Result<(Handle, DevicePathBuf), ProtocolError> {
        self.backend.locate_device_path(P::PROTOCOL_GUID, path)
    }

    /// Locates the first handle with protocol `P` installed.
    ///
    /// Useful for obtaining a [`Handle`] to pass to [`Self::with_protocol_on`], which acts on a
    /// specific handle rather than any installed interface.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no handle has `P` installed.
    pub fn locate_first_handle<P: ProtocolInterface>(&self) -> Result<Handle, ProtocolError> {
        self.backend.locate_handles(P::PROTOCOL_GUID)?.into_iter().next().ok_or(ProtocolError::NotFound)
    }

    /// Runs `f` with the first installed interface for protocol `P`.
    ///
    /// Use this for a single, immediate use of a protocol. The reference passed to `f` cannot
    /// escape the closure, so it cannot dangle.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no interface for `P` is installed.
    pub fn with_protocol<P: ProtocolInterface, R>(&self, f: impl FnOnce(&P) -> R) -> Result<R, ProtocolError> {
        let ptr = self.backend.locate_interface(P::PROTOCOL_GUID)?;
        // SAFETY: `ProtocolInterface` guarantees the interface installed for `P::PROTOCOL_GUID` has
        // the layout of `P`. The pointer is non-null and valid for the duration of the call.
        let interface = unsafe { &*(ptr.as_raw() as *const P) };
        Ok(f(interface))
    }

    /// Runs `f` with the interface for protocol `P` installed on a specific `handle`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if `handle` does not have `P` installed.
    pub fn with_protocol_on<P: ProtocolInterface, R>(
        &self,
        handle: Handle,
        f: impl FnOnce(&P) -> R,
    ) -> Result<R, ProtocolError> {
        let ptr = self.backend.interface_on_handle(handle, P::PROTOCOL_GUID)?;
        // SAFETY: as in `with_protocol`.
        let interface = unsafe { &*(ptr.as_raw() as *const P) };
        Ok(f(interface))
    }

    /// Opens protocol `P` on `handle` for `agent` with `attributes`, returning a [`ProtocolGuard`]
    /// for block-scoped access.
    ///
    /// The guard dereferences to the interface and keeps the reference tied to this service
    /// borrow. It can be useful when several statements need the interface. For a single expression,
    /// [`Self::with_protocol_on`] can be used instead.
    ///
    /// `agent` should be a handle obtained once from [`Self::register_agent`] and kept
    /// by the caller. `attributes` selects the UEFI `OpenProtocol()` semantics to use. See the
    /// module documentation for what each [`OpenAttributes`] variant means for uninstall. Dropping
    /// the guard releases the usage automatically.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Unsupported`] if `handle` does not have `P` installed.
    /// Returns [`ProtocolError::InvalidParameter`] if `attributes` is not valid for the given handles (for
    /// example, `ByChildController` with `controller` equal to `handle`).
    /// Returns [`ProtocolError::AccessDenied`] if `attributes` conflicts with an existing usage
    /// held by a different agent.
    /// Returns [`ProtocolError::AlreadyStarted`] if `agent` already holds `P` open `ByDriver` (or
    /// `ByDriverExclusive`) on the same handle. No guard is returned in that case, so the
    /// existing usage is not released. Use [`Self::open_protocol_or_started`] to get the interface anyway.
    pub fn open_protocol<P: ProtocolInterface>(
        &self,
        handle: Handle,
        agent: Handle,
        attributes: OpenAttributes,
    ) -> Result<ProtocolGuard<'_, P>, ProtocolError> {
        let controller = attributes.controller(handle);
        let ptr = self.backend.open_interface(handle, P::PROTOCOL_GUID, agent, attributes)?;
        // SAFETY: as in `with_protocol`. The reference is bound to `&self`, so it cannot outlive
        // the borrow of the service.
        let interface = unsafe { &*(ptr.as_raw() as *const P) };
        Ok(ProtocolGuard { interface, handle, agent, controller, service: self, owned: true })
    }

    /// Like [`Self::open_protocol`], but treats [`ProtocolError::AlreadyStarted`] as success.
    ///
    /// When `agent` already holds `P` open `ByDriver` on `handle`, the returned guard refers to the existing usage,
    /// reports [`ProtocolGuard::is_already_started`], and leaves the usage open when dropped. This is what a bus
    /// driver that creates children over several `Supported()`/`Start()` calls needs, matching how the UEFI
    /// `OpenProtocol()` still returns the interface along with `EFI_ALREADY_STARTED`.
    ///
    /// # Errors
    ///
    /// Same as [`Self::open_protocol`], except [`ProtocolError::AlreadyStarted`].
    pub fn open_protocol_or_started<P: ProtocolInterface>(
        &self,
        handle: Handle,
        agent: Handle,
        attributes: OpenAttributes,
    ) -> Result<ProtocolGuard<'_, P>, ProtocolError> {
        match self.open_protocol::<P>(handle, agent, attributes) {
            Err(ProtocolError::AlreadyStarted) => {
                let ptr = self.backend.interface_on_handle(handle, P::PROTOCOL_GUID)?;
                // SAFETY: as in `with_protocol`. The agent's existing `ByDriver` usage keeps the interface
                // installed until its own `Stop()` runs, and the reference is bound to `&self`.
                let interface = unsafe { &*(ptr.as_raw() as *const P) };
                let controller = attributes.controller(handle);
                Ok(ProtocolGuard { interface, handle, agent, controller, service: self, owned: false })
            }
            result => result,
        }
    }

    /// Releases a usage of protocol `P` on `handle` held by `agent` for `controller`.
    ///
    /// This releases a usage kept open with [`ProtocolGuard::keep_open`]. `controller` is the controller recorded
    /// for the usage, which is `Some(handle)` for a usual `ByDriver` open and `None` for `Shared`/`Exclusive`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no matching usage is open.
    pub fn close_protocol<P: ProtocolInterface>(
        &self,
        handle: Handle,
        agent: Handle,
        controller: Option<Handle>,
    ) -> Result<(), ProtocolError> {
        self.backend.close_interface(handle, P::PROTOCOL_GUID, agent, controller)
    }

    /// Installs `interface` for protocol `P` and returns an [`InstalledProtocol`] that can uninstall it later.
    ///
    /// This does not leak the allocation like [`Self::install_protocol`]. It is returned by
    /// [`Self::uninstall_protocol`], which makes this suitable for a protocol a driver produces in `Start()` and
    /// removes in `Stop()`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the interface could not be installed. `interface` is dropped in
    /// that case.
    pub fn install_protocol_owned<P: ProtocolInterface>(
        &self,
        handle: Option<Handle>,
        interface: Box<P>,
    ) -> Result<InstalledProtocol<P>, ProtocolError> {
        let interface = NonNull::from(Box::leak(interface));
        let ptr = ProtocolPtr::from_raw(interface.as_ptr().cast::<c_void>()).ok_or(ProtocolError::InvalidParameter)?;
        match self.backend.install_interface(handle, P::PROTOCOL_GUID, ptr) {
            Ok(handle) => Ok(InstalledProtocol { handle, interface }),
            Err(err) => {
                // SAFETY: `interface` was leaked from a `Box` above and was not installed.
                drop(unsafe { Box::from_raw(interface.as_ptr()) });
                Err(err)
            }
        }
    }

    /// Uninstalls an interface installed with [`Self::install_protocol_owned`] and returns its allocation.
    ///
    /// # Errors
    ///
    /// Returns the error from the uninstall along with `installed`, which is still installed, for example
    /// [`ProtocolError::AccessDenied`] if another agent holds the protocol open.
    pub fn uninstall_protocol<P: ProtocolInterface>(
        &self,
        installed: InstalledProtocol<P>,
    ) -> Result<Box<P>, (ProtocolError, InstalledProtocol<P>)> {
        let ptr = ProtocolPtr(installed.interface.cast::<c_void>());
        match self.backend.uninstall_interface(installed.handle, P::PROTOCOL_GUID, ptr) {
            // SAFETY: the interface came from `Box::leak` in `install_protocol_owned`, is no longer installed, and
            // `installed` is consumed here, so it cannot be freed twice.
            Ok(()) => Ok(unsafe { Box::from_raw(installed.interface.as_ptr()) }),
            Err(err) => Err((err, installed)),
        }
    }

    /// Locates the first handle with protocol `P` and returns a [`ProtocolToken`].
    ///
    /// The token can be stored and re-validated later with [`Self::resolve`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if no handle has `P` installed.
    pub fn locate_token<P: ProtocolInterface>(&self) -> Result<ProtocolToken<P>, ProtocolError> {
        Ok(ProtocolToken::new(self.locate_first_handle::<P>()?))
    }

    /// Resolves `token`, returning the interface if `P` is still installed on the token's handle.
    ///
    /// Returns `None` if the interface has since been uninstalled. Re-validating on each use is
    /// what makes a token safe to hold across time.
    pub fn resolve<P: ProtocolInterface>(&self, token: &ProtocolToken<P>) -> Option<&P> {
        let ptr = self.backend.interface_on_handle(token.handle(), P::PROTOCOL_GUID).ok()?;
        // SAFETY: as in `with_protocol`. The reference is bound to `&self`.
        Some(unsafe { &*(ptr.as_raw() as *const P) })
    }

    /// Registers `callback` to run for each present and future install of protocol `P`.
    ///
    /// Store the returned [`NotifyRegistration`] for as long as the notification should stay active
    /// (for example in a service), and cancel it with [`Self::cancel`] when done. Dropping the
    /// registration does not cancel it. The callback runs at `notify_tpl`.
    /// Use [`Self::on_protocol_installed_self_managed`] when the callback needs to cancel itself.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::OutOfResources`] if the notification could not be registered.
    /// Returns [`ProtocolError::InvalidParameter`] if `notify_tpl` is [`Tpl::HighLevel`], which this
    /// registration cannot support.
    #[must_use = "dropping the registration leaves the notification active with no way to cancel it"]
    pub fn on_protocol_installed<P: ProtocolInterface>(
        &self,
        notify_tpl: Tpl,
        mut callback: impl FnMut(Handle) + 'static,
    ) -> Result<NotifyRegistration, ProtocolError> {
        self.backend.register_install_notify(
            P::PROTOCOL_GUID,
            notify_tpl,
            Box::new(move |handle, _registration| callback(handle)),
        )
    }

    /// Registers a callback for each present and future install of protocol `P`, giving it a
    /// [`ProtocolInstallContext`] instead of returning the registration to the caller.
    ///
    /// The callback is responsible for cancelling the notification when it is no longer needed.
    /// It may run and cancel itself before this method returns.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use patina::component::service::{Service, uefi_services::protocol::{ProtocolServices, Tpl}};
    /// use patina::error::Result;
    /// use patina::standard::efi::protocols::rng::Protocol as RngProtocol;
    ///
    /// fn entry_point(protocols: Service<ProtocolServices>) -> Result<()> {
    ///     protocols.on_protocol_installed_self_managed::<RngProtocol>(Tpl::Callback, |context| {
    ///         log::info!("RNG protocol installed on {:?}", context.handle());
    ///         if let Err(error) = context.cancel() {
    ///             log::error!("Failed to cancel notification: {error:?}");
    ///         }
    ///     })?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::OutOfResources`] if the notification could not be registered.
    /// Returns [`ProtocolError::InvalidParameter`] if `notify_tpl` is [`Tpl::HighLevel`], which this
    /// registration cannot support.
    pub fn on_protocol_installed_self_managed<P: ProtocolInterface>(
        &self,
        notify_tpl: Tpl,
        mut callback: impl FnMut(ProtocolInstallContext) + 'static,
    ) -> Result<(), ProtocolError> {
        let services = self.clone();
        self.backend
            .register_install_notify(
                P::PROTOCOL_GUID,
                notify_tpl,
                Box::new(move |handle, registration| {
                    callback(ProtocolInstallContext { services: services.clone(), handle, registration });
                }),
            )
            .map(|_| ())
    }

    /// Cancels a notification created by [`Self::on_protocol_installed`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if `registration` is not active.
    pub fn cancel(&self, registration: NotifyRegistration) -> Result<(), ProtocolError> {
        self.backend.cancel_install_notify(registration)
    }

    /// Builds and installs a driver binding protocol from `binding`, using a newly generated agent
    /// handle as the driver binding's handle and [`Self::image_handle`] as its image handle.
    ///
    /// This is how a component participates in the UEFI driver model. Once installed, `binding`
    /// receives `Supported()`/`Start()`/`Stop()` calls from `ConnectController()`/`DisconnectController()`,
    /// and an existing [`OpenAttributes::ByDriver`] or [`OpenAttributes::ByDriverExclusive`] usage recorded
    /// under the returned handle can be released or preempted, since there is now a `Stop()` for the core to
    /// call. See [`super::driver_model::driver_binding`] for details.
    ///
    /// The returned handle is the driver binding handle. Pass it, not the image handle, as the `DriverImageHandle`
    /// of `ConnectController()` and `DisconnectController()`.
    ///
    /// A component that already has an agent handle from [`Self::register_agent`] should use
    /// [`Self::install_driver_binding_on`] instead, so its existing usages are served by the same driver binding.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent handle could not be created (see [`Self::register_agent`]), or
    /// if the driver binding protocol could not be installed (see [`Self::install_driver_binding_on`]).
    pub fn install_driver_binding<B: DriverBinding + 'static>(&self, binding: B) -> Result<Handle, ProtocolError> {
        let agent = self.register_agent()?;
        self.install_driver_binding_on(agent, binding)?;
        Ok(agent)
    }

    /// Builds and installs a driver binding protocol from `binding` on an existing `agent` handle.
    ///
    /// `agent` is used as the driver binding's own handle, and is passed to `binding` as its agent. The driver
    /// binding's image handle is [`Self::image_handle`]. `agent` is typically a handle obtained from
    /// [`Self::register_agent`] that the component already uses for
    /// [`Self::open_protocol`]. See [`Self::install_driver_binding`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if `agent` is not a valid handle or already has a driver
    /// binding protocol installed.
    /// Returns another error if the driver binding protocol could not be installed (for example
    /// [`ProtocolError::OutOfResources`]).
    pub fn install_driver_binding_on<B: DriverBinding + 'static>(
        &self,
        agent: Handle,
        binding: B,
    ) -> Result<(), ProtocolError> {
        let holder = driver_binding::build_holder(agent, self.image_handle(), binding);
        self.install_protocol::<driver_binding::DriverBindingHolder<B>>(Some(agent), holder).map(|_| ())
    }

    /// Builds and installs `EFI_COMPONENT_NAME2_PROTOCOL` from `names`.
    ///
    /// `EFI_COMPONENT_NAME_PROTOCOL` is not installed as it is deprecated in the UEFI Specification.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Internal`] if a handle could not be created, or
    /// [`ProtocolError::InvalidParameter`] if the name table contains invalid language codes or
    /// the protocol could not be installed.
    pub fn install_uefi_driver_model_component_name<C: component_name::UefiDriverModelComponentName + 'static>(
        &self,
        handle: Option<Handle>,
        names: C,
    ) -> Result<Handle, ProtocolError> {
        let (_v1_shim, v2_shim) = component_name::build_shims(names)?;
        self.install_protocol::<component_name::ComponentName2Shim<C>>(handle, v2_shim)
    }

    /// Builds and installs EFI Driver Supported EFI Version protocol on a handle, creating a new
    /// handle if `handle` is `None`.
    ///
    /// `firmware_version` is the latest UEFI Specification revision the caller conforms to, for
    /// example [`UefiSpecVersion::V2_11`] for UEFI 2.11.
    ///
    /// Required on drivers that are on PCI and other plug in cards.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidParameter`] if the protocol could not be installed.
    pub fn install_uefi_driver_model_driver_supported_efi_version(
        &self,
        handle: Option<Handle>,
        firmware_version: UefiSpecVersion,
    ) -> Result<Handle, ProtocolError> {
        self.install_protocol(handle, driver_supported_efi_version::build_protocol(firmware_version))
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::standard::efi;

    #[repr(C)]
    struct FakeProtocol {
        value: u32,
    }

    // SAFETY: This test-only type declares a fixed GUID that is used consistently for both the
    // (mocked) install and locate paths, so the GUID to layout binding holds within the test.
    unsafe impl ProtocolInterface for FakeProtocol {
        const PROTOCOL_GUID: BinaryGuid = BinaryGuid::from_string("abcdabcd-1234-5678-9abc-def012345678");
    }

    static FAKE_INSTANCE: FakeProtocol = FakeProtocol { value: 42 };

    #[test]
    fn test_protocol_services_raw_storage_retains_ownership_on_failure_and_removal() {
        let handle = Handle::from_raw(1usize as efi::Handle).unwrap();
        let mut interface = FakeProtocol { value: 42 };
        let pointer = &raw mut interface;
        let address = pointer as usize;
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning_st(move |target, guid, ptr| {
            assert_eq!(target, Some(handle));
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(ptr.as_raw() as usize, address);
            Ok(handle)
        });
        mock.expect_interface_on_handle().once().returning_st(move |target, guid| {
            assert_eq!(target, handle);
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(ProtocolPtr::from_raw(address as *mut c_void).unwrap())
        });
        let mut sequence = mockall::Sequence::new();
        mock.expect_uninstall_interface().times(1).in_sequence(&mut sequence).returning_st(move |target, guid, ptr| {
            assert_eq!(target, handle);
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(ptr.as_raw() as usize, address);
            Err(ProtocolError::AccessDenied)
        });
        mock.expect_uninstall_interface().times(1).in_sequence(&mut sequence).returning_st(move |target, guid, ptr| {
            assert_eq!(target, handle);
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(ptr.as_raw() as usize, address);
            Ok(())
        });
        let protocols = ProtocolServices::new(mock);
        // SAFETY: the local interface remains live at the same address throughout these mocked operations.
        unsafe {
            assert_eq!(protocols.install_protocol_raw(Some(handle), pointer), Ok(handle));
            assert_eq!(protocols.protocol_ptr_on::<FakeProtocol>(handle).unwrap().as_ptr(), pointer);
            assert_eq!(protocols.uninstall_protocol_raw(handle, pointer), Err(ProtocolError::AccessDenied));
            assert_eq!(protocols.uninstall_protocol_raw(handle, pointer), Ok(()));
        }
        assert_eq!(interface.value, 42);
    }

    #[test]
    fn test_protocol_services_runtime_markers_propagate_errors() {
        let handle = Handle::from_raw(1usize as efi::Handle).unwrap();
        let guid = BinaryGuid::from_string("11111111-2222-3333-4444-555555555555");
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_marker().times(1).returning_st(move |target, protocol| {
            assert_eq!(target, Some(handle));
            assert_eq!(protocol, guid);
            Ok(handle)
        });
        mock.expect_uninstall_marker().times(1).returning_st(move |target, protocol| {
            assert_eq!(target, handle);
            assert_eq!(protocol, guid);
            Err(ProtocolError::AccessDenied)
        });
        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.install_marker(Some(handle), guid), Ok(handle));
        assert_eq!(protocols.uninstall_marker(handle, guid), Err(ProtocolError::AccessDenied));
    }

    #[repr(C)]
    struct FakeMarker;

    // SAFETY: This test-only marker type is zero-sized and never has data read through it.
    unsafe impl ProtocolInterface for FakeMarker {
        const PROTOCOL_GUID: BinaryGuid = BinaryGuid::from_string("99998888-7777-6666-5555-444433332222");
    }

    impl MarkerProtocol for FakeMarker {}

    #[test]
    fn test_protocol_services_error_to_efi() {
        assert_eq!(EfiError::from(ProtocolError::InvalidParameter), EfiError::InvalidParameter);
        assert_eq!(EfiError::from(ProtocolError::NotFound), EfiError::NotFound);
        assert_eq!(EfiError::from(ProtocolError::Unsupported), EfiError::Unsupported);
        assert_eq!(EfiError::from(ProtocolError::OutOfResources), EfiError::OutOfResources);
        assert_eq!(EfiError::from(ProtocolError::AccessDenied), EfiError::AccessDenied);
        assert_eq!(EfiError::from(ProtocolError::AlreadyStarted), EfiError::AlreadyStarted);
        assert_eq!(EfiError::from(ProtocolError::DeviceError), EfiError::DeviceError);
        assert_eq!(EfiError::from(ProtocolError::Internal), EfiError::Unsupported);
    }

    #[test]
    fn test_protocol_services_error_from_efi() {
        assert_eq!(ProtocolError::from(EfiError::InvalidParameter), ProtocolError::InvalidParameter);
        assert_eq!(ProtocolError::from(EfiError::NotFound), ProtocolError::NotFound);
        assert_eq!(ProtocolError::from(EfiError::Unsupported), ProtocolError::Unsupported);
        assert_eq!(ProtocolError::from(EfiError::OutOfResources), ProtocolError::OutOfResources);
        assert_eq!(ProtocolError::from(EfiError::AccessDenied), ProtocolError::AccessDenied);
        assert_eq!(ProtocolError::from(EfiError::AlreadyStarted), ProtocolError::AlreadyStarted);
        assert_eq!(ProtocolError::from(EfiError::DeviceError), ProtocolError::DeviceError);
        assert_eq!(ProtocolError::from(EfiError::BadBufferSize), ProtocolError::Internal);
    }

    #[test]
    fn test_protocol_services_handle_null() {
        assert!(Handle::from_raw(core::ptr::null_mut()).is_none());
        assert!(ProtocolPtr::from_raw(core::ptr::null_mut()).is_none());
    }

    #[test]
    fn test_protocol_services_locate_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_interface().times(1).returning(|guid| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(ProtocolPtr::from_raw(&raw const FAKE_INSTANCE as *mut c_void).unwrap())
        });

        let protocols = ProtocolServices::new(mock);
        let located = protocols.locate_protocol::<FakeProtocol>().unwrap();
        assert_eq!(located.value, 42);
    }

    #[test]
    fn test_protocol_services_locate_handles_for() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|guid| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(Vec::new())
        });

        let protocols = ProtocolServices::new(mock);
        assert!(protocols.locate_handles_for::<FakeProtocol>().unwrap().is_empty());
    }

    #[test]
    fn test_protocol_services_locate_device_path_for() {
        let bytes = crate::devpath!("PciRoot(0)");
        // SAFETY: `bytes` is a valid, well-formed device path that outlives the returned reference.
        let path = unsafe { DevicePath::try_from_ptr(bytes.as_ptr()) }.unwrap();

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_device_path().times(1).returning(|guid, path| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok((fake_handle(), DevicePathBuf::from(path)))
        });

        let protocols = ProtocolServices::new(mock);
        let (handle, remaining) = protocols.locate_device_path_for::<FakeProtocol>(path).unwrap();
        assert_eq!(handle, fake_handle());
        assert_eq!(remaining, DevicePathBuf::from(path));
    }

    #[test]
    fn test_protocol_services_locate_first_handle() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|guid| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(alloc::vec![fake_handle(), fake_controller()])
        });

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.locate_first_handle::<FakeProtocol>().unwrap(), fake_handle());
    }

    #[test]
    fn test_protocol_services_locate_first_handle_not_found() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|_| Ok(Vec::new()));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.locate_first_handle::<FakeProtocol>().unwrap_err(), ProtocolError::NotFound);
    }

    fn fake_handle() -> Handle {
        Handle::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()
    }

    /// A second, deterministic handle, so tests can tell an agent apart from a controller.
    fn fake_controller() -> Handle {
        Handle::from_raw(0x1000_usize as *mut c_void).unwrap()
    }

    fn fake_ptr() -> ProtocolPtr {
        ProtocolPtr::from_raw(&raw const FAKE_INSTANCE as *mut c_void).unwrap()
    }

    #[test]
    fn test_protocol_services_install_protocol_static_ref() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|handle, guid, _| {
            assert!(handle.is_none());
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle = protocols.install_protocol(None, &FAKE_INSTANCE).unwrap();
        assert_eq!(handle, fake_handle());
    }

    #[test]
    fn test_protocol_services_install_protocol_static_mut_ref() {
        let protocol: &'static mut FakeProtocol = Box::leak(Box::new(FakeProtocol { value: 5 }));
        // The address is captured instead of the pointer because the mock closure must be `Send`.
        let expected = core::ptr::from_ref(protocol).addr();

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(move |handle, guid, interface| {
            assert!(handle.is_none());
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(interface.as_raw().addr(), expected);
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.install_protocol(None, protocol).unwrap(), fake_handle());
    }

    // A protocol type that records whether it was dropped, so tests can tell a leak apart from a drop.
    #[repr(C)]
    struct TrackedProtocol {
        _value: u32,
        dropped: alloc::sync::Arc<core::sync::atomic::AtomicBool>,
    }

    impl Drop for TrackedProtocol {
        fn drop(&mut self) {
            self.dropped.store(true, core::sync::atomic::Ordering::SeqCst);
        }
    }

    // SAFETY: This test-only type is only ever installed and located under its own GUID.
    unsafe impl ProtocolInterface for TrackedProtocol {
        const PROTOCOL_GUID: BinaryGuid = BinaryGuid::from_string("11111111-2222-3333-4444-555555555555");
    }

    #[test]
    fn test_protocol_services_install_protocol_boxed_leaks_on_success() {
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let protocol = Box::new(TrackedProtocol { _value: 7, dropped: dropped.clone() });

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, guid, _| {
            assert_eq!(guid, TrackedProtocol::PROTOCOL_GUID);
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle = protocols.install_protocol(None, protocol).unwrap();
        assert_eq!(handle, fake_handle());
        assert!(!dropped.load(core::sync::atomic::Ordering::SeqCst), "a successful install must leak, not drop");
    }

    #[test]
    fn test_protocol_services_install_protocol_boxed_drops_on_failure() {
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let protocol = Box::new(TrackedProtocol { _value: 7, dropped: dropped.clone() });

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Err(ProtocolError::InvalidParameter));

        let protocols = ProtocolServices::new(mock);
        let result = protocols.install_protocol(None, protocol);
        assert!(result.is_err());
        assert!(dropped.load(core::sync::atomic::Ordering::SeqCst), "a failed install must drop, not leak");
    }

    #[test]
    fn test_protocol_services_with_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_interface().times(1).returning(|_| Ok(fake_ptr()));

        let protocols = ProtocolServices::new(mock);
        let value = protocols.with_protocol::<FakeProtocol, _>(|p| p.value).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn test_protocol_services_with_protocol_on() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_interface_on_handle().times(1).returning(|_, guid| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(fake_ptr())
        });

        let protocols = ProtocolServices::new(mock);
        let value = protocols.with_protocol_on::<FakeProtocol, _>(fake_handle(), |p| p.value).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn test_open_attributes_controller() {
        let handle = fake_handle();
        let child = fake_controller();
        assert_eq!(OpenAttributes::Shared.controller(handle), None);
        assert_eq!(OpenAttributes::Exclusive.controller(handle), None);
        assert_eq!(OpenAttributes::ByDriver { controller: None }.controller(handle), Some(handle));
        assert_eq!(OpenAttributes::ByDriverExclusive { controller: None }.controller(handle), Some(handle));
        assert_eq!(OpenAttributes::ByDriver { controller: Some(child) }.controller(handle), Some(child));
        assert_eq!(OpenAttributes::ByDriverExclusive { controller: Some(child) }.controller(handle), Some(child));
        assert_eq!(OpenAttributes::ByChildController { controller: child }.controller(handle), Some(child));
    }

    #[test]
    fn test_open_attributes_bits() {
        let controller = fake_handle();
        assert_eq!(OpenAttributes::Shared.bits(), efi::OPEN_PROTOCOL_GET_PROTOCOL);
        assert_eq!(OpenAttributes::Exclusive.bits(), efi::OPEN_PROTOCOL_EXCLUSIVE);
        assert_eq!(OpenAttributes::ByDriver { controller: None }.bits(), efi::OPEN_PROTOCOL_BY_DRIVER);
        assert_eq!(
            OpenAttributes::ByDriverExclusive { controller: Some(controller) }.bits(),
            efi::OPEN_PROTOCOL_BY_DRIVER | efi::OPEN_PROTOCOL_EXCLUSIVE
        );
        assert_eq!(OpenAttributes::ByChildController { controller }.bits(), efi::OPEN_PROTOCOL_BY_CHILD_CONTROLLER);
    }

    #[test]
    fn test_protocol_services_open_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, guid, opened_agent, attributes| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(opened_agent, fake_handle());
            assert_eq!(attributes, OpenAttributes::Shared);
            Ok(fake_ptr())
        });
        mock.expect_close_interface().times(1).returning(|_, guid, closed_agent, controller| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(closed_agent, fake_handle());
            assert_eq!(controller, None);
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let guard =
            protocols.open_protocol::<FakeProtocol>(fake_handle(), fake_handle(), OpenAttributes::Shared).unwrap();
        assert_eq!(guard.value, 42);
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_drop_tolerates_usage_already_released() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|_, _, _, _| Err(ProtocolError::NotFound));

        let protocols = ProtocolServices::new(mock);
        let guard =
            protocols.open_protocol::<FakeProtocol>(fake_handle(), fake_handle(), OpenAttributes::Shared).unwrap();
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_drop_tolerates_handle_already_freed() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|_, _, _, _| Err(ProtocolError::InvalidParameter));

        let protocols = ProtocolServices::new(mock);
        let guard =
            protocols.open_protocol::<FakeProtocol>(fake_handle(), fake_handle(), OpenAttributes::Shared).unwrap();
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_by_driver_records_handle_as_controller() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|opened_handle, _, _, attributes| {
            assert_eq!(opened_handle, fake_controller());
            assert_eq!(attributes, OpenAttributes::ByDriver { controller: None });
            Ok(fake_ptr())
        });
        mock.expect_close_interface().times(1).returning(|closed_handle, _, _, closed_controller| {
            assert_eq!(closed_handle, fake_controller());
            assert_eq!(closed_controller, Some(fake_controller()));
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let guard = protocols
            .open_protocol::<FakeProtocol>(
                fake_controller(),
                fake_handle(),
                OpenAttributes::ByDriver { controller: None },
            )
            .unwrap();
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_by_driver_records_explicit_controller() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|closed_handle, _, _, closed_controller| {
            assert_eq!(closed_handle, fake_handle());
            assert_eq!(closed_controller, Some(fake_controller()));
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let attributes = OpenAttributes::ByDriver { controller: Some(fake_controller()) };
        let guard = protocols.open_protocol::<FakeProtocol>(fake_handle(), fake_handle(), attributes).unwrap();
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_by_child_controller_records_child() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|_, _, _, closed_controller| {
            assert_eq!(closed_controller, Some(fake_controller()));
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let guard = protocols
            .open_protocol::<FakeProtocol>(
                fake_handle(),
                fake_handle(),
                OpenAttributes::ByChildController { controller: fake_controller() },
            )
            .unwrap();
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_or_started_keeps_existing_usage() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Err(ProtocolError::AlreadyStarted));
        mock.expect_interface_on_handle().times(1).returning(|_, _| Ok(fake_ptr()));
        mock.expect_close_interface().never();

        let protocols = ProtocolServices::new(mock);
        let guard = protocols
            .open_protocol_or_started::<FakeProtocol>(
                fake_controller(),
                fake_handle(),
                OpenAttributes::ByDriver { controller: None },
            )
            .unwrap();
        assert!(guard.is_already_started());
        assert_eq!(guard.value, 42);
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_or_started_owns_new_usage() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|_, _, _, _| Ok(()));

        let protocols = ProtocolServices::new(mock);
        let guard = protocols
            .open_protocol_or_started::<FakeProtocol>(
                fake_controller(),
                fake_handle(),
                OpenAttributes::ByDriver { controller: None },
            )
            .unwrap();
        assert!(!guard.is_already_started());
        drop(guard);
    }

    #[test]
    fn test_protocol_services_open_protocol_or_started_propagates_other_errors() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Err(ProtocolError::Unsupported));

        let protocols = ProtocolServices::new(mock);
        let result = protocols.open_protocol_or_started::<FakeProtocol>(
            fake_controller(),
            fake_handle(),
            OpenAttributes::Shared,
        );
        assert_eq!(result.err(), Some(ProtocolError::Unsupported));
    }

    #[test]
    fn test_protocol_services_keep_open_then_close_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().times(1).returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_interface_on_handle().times(1).returning(|_, _| Ok(fake_ptr()));
        mock.expect_close_interface().times(1).returning(|closed_handle, guid, closed_agent, closed_controller| {
            assert_eq!(closed_handle, fake_controller());
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(closed_agent, fake_handle());
            assert_eq!(closed_controller, Some(fake_controller()));
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let token = protocols
            .open_protocol::<FakeProtocol>(
                fake_controller(),
                fake_handle(),
                OpenAttributes::ByDriver { controller: None },
            )
            .unwrap()
            .keep_open();
        assert_eq!(token.handle(), fake_controller());
        assert_eq!(protocols.resolve(&token).map(|p| p.value), Some(42));
        protocols.close_protocol::<FakeProtocol>(fake_controller(), fake_handle(), Some(fake_controller())).unwrap();
    }

    #[test]
    fn test_protocol_services_install_protocol_owned_round_trip() {
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let protocol = Box::new(TrackedProtocol { _value: 9, dropped: dropped.clone() });

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Ok(fake_controller()));
        mock.expect_uninstall_interface().times(1).returning(|handle, guid, _| {
            assert_eq!(handle, fake_controller());
            assert_eq!(guid, TrackedProtocol::PROTOCOL_GUID);
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let installed = protocols.install_protocol_owned(None, protocol).unwrap();
        assert_eq!(installed.handle(), fake_controller());
        assert!(!installed.interface().dropped.load(core::sync::atomic::Ordering::SeqCst));

        let protocol = protocols.uninstall_protocol(installed).unwrap();
        assert!(!dropped.load(core::sync::atomic::Ordering::SeqCst));
        drop(protocol);
        assert!(dropped.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_protocol_services_install_protocol_owned_failure_drops_interface() {
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let protocol = Box::new(TrackedProtocol { _value: 9, dropped: dropped.clone() });

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Err(ProtocolError::OutOfResources));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.install_protocol_owned(None, protocol).err(), Some(ProtocolError::OutOfResources));
        assert!(dropped.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_protocol_services_uninstall_protocol_failure_returns_token() {
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let protocol = Box::new(TrackedProtocol { _value: 9, dropped: dropped.clone() });

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Ok(fake_controller()));
        mock.expect_uninstall_interface().times(1).returning(|_, _, _| Err(ProtocolError::AccessDenied));

        let protocols = ProtocolServices::new(mock);
        let installed = protocols.install_protocol_owned(None, protocol).unwrap();
        let Err((err, installed)) = protocols.uninstall_protocol(installed) else {
            panic!("uninstall should fail");
        };
        assert_eq!(err, ProtocolError::AccessDenied);
        assert_eq!(installed.handle(), fake_controller());
        assert!(alloc::format!("{installed:?}").contains("InstalledProtocol"));
        assert!(!dropped.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_protocol_services_register_agent() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_agent().times(1).returning(|| Ok(fake_handle()));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.register_agent().unwrap(), fake_handle());
    }

    #[test]
    fn test_protocol_services_mock_and_from_shared() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_agent().times(1).returning(|| Ok(fake_handle()));
        let service = ProtocolServices::mock(mock);
        assert_eq!(service.register_agent().unwrap(), fake_handle());

        let mut shared = MockProtocolServicesBackend::new();
        shared.expect_register_agent().times(2).returning(|| Ok(fake_controller()));
        let shared: Arc<dyn ProtocolServicesBackend> = Arc::new(shared);
        let first = ProtocolServices::from_shared(shared.clone());
        let second = first.clone();
        assert_eq!(first.register_agent().unwrap(), fake_controller());
        assert_eq!(second.register_agent().unwrap(), fake_controller());
    }

    #[test]
    fn test_protocol_services_install_driver_binding() {
        struct NoOpBinding;
        impl DriverBinding for NoOpBinding {
            fn start(
                &self,
                _agent: Handle,
                _controller: Handle,
                _remaining: Option<&DevicePath>,
            ) -> Result<(), ProtocolError> {
                Ok(())
            }

            fn stop(&self, _agent: Handle, _controller: Handle, _children: &[Handle]) -> Result<(), ProtocolError> {
                Ok(())
            }
        }

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_agent().times(1).returning(|| Ok(fake_handle()));
        mock.expect_image_handle().times(1).returning(fake_controller);
        mock.expect_install_interface().times(1).returning(|handle, guid, interface| {
            assert_eq!(handle, Some(fake_handle()));
            assert_eq!(guid, super::driver_binding::DriverBindingHolder::<NoOpBinding>::PROTOCOL_GUID);
            // SAFETY: `install_driver_binding` passes a valid `DriverBindingHolder`, whose first field is the protocol.
            let protocol = unsafe { &*interface.as_raw().cast::<efi::protocols::driver_binding::Protocol>() };
            assert_eq!(protocol.driver_binding_handle, fake_handle().as_raw());
            assert_eq!(protocol.image_handle, fake_controller().as_raw());
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle = protocols.install_driver_binding(NoOpBinding).unwrap();
        assert_eq!(handle, fake_handle());
    }

    struct EmptyNames;
    impl component_name::UefiDriverModelComponentName for EmptyNames {
        fn driver_name(
            &self,
        ) -> &'static crate::component::service::uefi_services::driver_model::language::LanguageTable {
            static TABLE: crate::component::service::uefi_services::driver_model::language::LanguageTable =
                crate::component::service::uefi_services::driver_model::language::LanguageTable(&[]);
            &TABLE
        }
    }

    #[test]
    fn test_protocol_services_install_uefi_driver_model_component_name_installs_only_v2() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|handle, guid, _| {
            assert_eq!(handle, None);
            assert_eq!(guid, component_name::ComponentName2Shim::<EmptyNames>::PROTOCOL_GUID);
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle = protocols.install_uefi_driver_model_component_name(None, EmptyNames).unwrap();
        assert_eq!(handle, fake_handle());
    }

    #[test]
    fn test_protocol_services_install_uefi_driver_model_component_name_propagates_install_failure() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Err(ProtocolError::InvalidParameter));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(
            protocols.install_uefi_driver_model_component_name(None, EmptyNames).unwrap_err(),
            ProtocolError::InvalidParameter
        );
    }

    #[test]
    #[allow(clippy::clone_on_copy)]
    fn test_protocol_services_install_uefi_driver_model_driver_supported_efi_version() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|handle, guid, ptr| {
            assert_eq!(handle, None);
            assert_eq!(guid, efi::protocols::driver_supported_efi_version::Protocol::PROTOCOL_GUID);
            // SAFETY: `ptr` was built by `build_protocol`, which always produces a valid,
            // aligned `efi::protocols::driver_supported_efi_version::Protocol`.
            let protocol = unsafe { &*(ptr.as_raw() as *const efi::protocols::driver_supported_efi_version::Protocol) };
            assert_eq!(protocol.length, size_of::<efi::protocols::driver_supported_efi_version::Protocol>() as u32);
            assert_eq!(protocol.firmware_version, u32::from(UefiSpecVersion::V2_11));
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle =
            protocols.install_uefi_driver_model_driver_supported_efi_version(None, UefiSpecVersion::V2_11).unwrap();
        assert_eq!(handle, fake_handle());
    }

    #[test]
    fn test_protocol_services_install_uefi_driver_model_driver_supported_efi_version_propagates_error() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_interface().times(1).returning(|_, _, _| Err(ProtocolError::InvalidParameter));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(
            protocols.install_uefi_driver_model_driver_supported_efi_version(None, UefiSpecVersion::V2_11).unwrap_err(),
            ProtocolError::InvalidParameter
        );
    }

    #[test]
    fn test_protocol_services_install_driver_binding_on_existing_agent() {
        struct NoOpBinding;
        impl DriverBinding for NoOpBinding {
            fn start(
                &self,
                _agent: Handle,
                _controller: Handle,
                _remaining: Option<&DevicePath>,
            ) -> Result<(), ProtocolError> {
                Ok(())
            }

            fn stop(&self, _agent: Handle, _controller: Handle, _children: &[Handle]) -> Result<(), ProtocolError> {
                Ok(())
            }
        }

        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_agent().never();
        mock.expect_image_handle().times(1).returning(fake_controller);
        mock.expect_install_interface().times(1).returning(|handle, guid, interface| {
            assert_eq!(handle, Some(fake_handle()));
            assert_eq!(guid, super::driver_binding::DriverBindingHolder::<NoOpBinding>::PROTOCOL_GUID);
            // SAFETY: `install_driver_binding_on` passes a valid `DriverBindingHolder`, whose first field is the protocol.
            let protocol = unsafe { &*interface.as_raw().cast::<efi::protocols::driver_binding::Protocol>() };
            assert_eq!(protocol.driver_binding_handle, fake_handle().as_raw());
            assert_eq!(protocol.image_handle, fake_controller().as_raw());
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        assert_eq!(protocols.install_driver_binding_on(fake_handle(), NoOpBinding), Ok(()));
    }

    #[test]
    #[allow(clippy::clone_on_copy)]
    fn test_protocol_services_token_resolve() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|_| Ok(alloc::vec![fake_handle()]));
        mock.expect_interface_on_handle().times(1).returning(|_, _| Ok(fake_ptr()));

        let protocols = ProtocolServices::new(mock);
        let token = protocols.locate_token::<FakeProtocol>().unwrap();
        assert_eq!(token.clone().handle(), fake_handle());
        let resolved = protocols.resolve(&token).unwrap();
        assert_eq!(resolved.value, 42);
    }

    #[test]
    fn test_protocol_services_token_resolve_gone() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_interface_on_handle().times(1).returning(|_, _| Err(ProtocolError::NotFound));

        let protocols = ProtocolServices::new(mock);
        let token = ProtocolToken::<FakeProtocol>::new(fake_handle());
        assert!(protocols.resolve(&token).is_none());
    }

    #[test]
    fn test_protocol_services_notify() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_install_notify().times(1).returning(|guid, tpl, _| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(tpl, Tpl::Callback);
            Ok(NotifyRegistration::from_raw(core::ptr::dangling_mut::<c_void>(), 2 as *mut c_void, 3 as *mut c_void))
        });
        mock.expect_cancel_install_notify().times(1).returning(|reg| {
            assert_eq!(reg.event(), core::ptr::dangling_mut::<c_void>());
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let registration = protocols.on_protocol_installed::<FakeProtocol>(Tpl::Callback, |_handle| {}).unwrap();
        assert_eq!(registration.registration(), 2 as *mut c_void);
        assert_eq!(registration.context(), 3 as *mut c_void);
        assert!(protocols.cancel(registration).is_ok());
    }

    #[test]
    fn test_protocol_services_on_protocol_installed_callback() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let registration = NotifyRegistration::from_raw(core::ptr::dangling_mut(), 2 as *mut c_void, 3 as *mut c_void);
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_install_notify().once().returning(move |guid, tpl, mut callback| {
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            assert_eq!(tpl, Tpl::Callback);
            callback(fake_handle(), registration);
            Ok(registration)
        });

        let protocols = ProtocolServices::new(mock);
        let received = Rc::new(Cell::new(None));
        let seen = received.clone();
        assert_eq!(
            protocols.on_protocol_installed::<FakeProtocol>(Tpl::Callback, move |handle| seen.set(Some(handle))),
            Ok(registration)
        );
        assert_eq!(received.get(), Some(fake_handle()));
    }

    #[test]
    fn test_protocol_services_on_protocol_installed_self_managed() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let registration = NotifyRegistration::from_raw(core::ptr::dangling_mut(), 2 as *mut c_void, 3 as *mut c_void);
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_install_notify().once().returning(move |guid, tpl, mut callback| {
            assert_eq!(guid, FakeMarker::PROTOCOL_GUID);
            assert_eq!(tpl, Tpl::Notify);
            callback(fake_handle(), registration);
            Ok(registration)
        });
        mock.expect_cancel_install_notify().once().returning(move |cancelled| {
            assert_eq!(cancelled, registration);
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        let received = Rc::new(Cell::new(None));
        let seen = received.clone();
        assert_eq!(
            protocols.on_protocol_installed_self_managed::<FakeMarker>(Tpl::Notify, move |context| {
                seen.set(Some(context.handle()));
                assert!(context.cancel().is_ok());
            }),
            Ok(())
        );
        assert_eq!(received.get(), Some(fake_handle()));
    }

    #[test]
    fn test_protocol_services_on_protocol_installed_propagates_errors() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_install_notify().times(2).returning(|_, _, _| Err(ProtocolError::OutOfResources));

        let protocols = ProtocolServices::new(mock);
        assert_eq!(
            protocols.on_protocol_installed::<FakeProtocol>(Tpl::Callback, |_| {}),
            Err(ProtocolError::OutOfResources)
        );
        assert_eq!(
            protocols.on_protocol_installed_self_managed::<FakeMarker>(Tpl::Callback, |_| {}),
            Err(ProtocolError::OutOfResources)
        );
    }

    #[test]
    fn test_protocol_services_install_marker_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_install_marker().times(1).returning(|handle, guid| {
            assert!(handle.is_none());
            assert_eq!(guid, FakeMarker::PROTOCOL_GUID);
            Ok(fake_handle())
        });

        let protocols = ProtocolServices::new(mock);
        let handle = protocols.install_marker_protocol::<FakeMarker>(None).unwrap();
        assert_eq!(handle, fake_handle());
    }

    #[test]
    fn test_protocol_services_uninstall_marker_protocol() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_uninstall_marker().times(1).returning(|handle, guid| {
            assert_eq!(handle, fake_handle());
            assert_eq!(guid, FakeMarker::PROTOCOL_GUID);
            Ok(())
        });

        let protocols = ProtocolServices::new(mock);
        assert!(protocols.uninstall_marker_protocol::<FakeMarker>(fake_handle()).is_ok());
    }

    #[test]
    fn test_protocol_services_is_marker_protocol_installed_true() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|guid| {
            assert_eq!(guid, FakeMarker::PROTOCOL_GUID);
            Ok(alloc::vec![fake_handle()])
        });

        let protocols = ProtocolServices::new(mock);
        assert!(protocols.is_marker_protocol_installed::<FakeMarker>().unwrap());
    }

    #[test]
    fn test_protocol_services_is_marker_protocol_installed_false() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_locate_handles().times(1).returning(|guid| {
            assert_eq!(guid, FakeMarker::PROTOCOL_GUID);
            Ok(Vec::new())
        });

        let protocols = ProtocolServices::new(mock);
        assert!(!protocols.is_marker_protocol_installed::<FakeMarker>().unwrap());
    }
}
