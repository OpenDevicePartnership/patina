//! An optional, simple way for a component to manage controllers through the UEFI Driver Model.
//!
//! [`DriverBinding`] exposes the raw `Supported()`/`Start()`/`Stop()` calls. Most drivers repeat the same kind of
//! activities around them: open a protocol `BY_DRIVER` to probe and release it, open it again to start managing the
//! controller, keep some per-controller state, and close everything again when stopped. [`ControllerDriver`] lets the
//! SDK do that work, so a driver only describes the protocol it manages, the state it keeps per controller, and what
//! to do on start and stop. This helps reduce code in the component and makes its actual functionality easier to
//! understand.
//!
//! [`install_controller_driver`] installs the driver and returns a [`ControllerDriverRef`], which reads and modifies
//! a controller's state at any time, for example from an event callback.
//!
//! ## Example
//!
//! ```rust,no_run
//! use patina::component::service::{
//!     Service,
//!     uefi_services::{
//!         driver_model::{
//!             controller_driver::{ControllerDriver, StartContext, SupportedContext, install_controller_driver},
//!             driver::DriverServices,
//!         },
//!         protocol::{ProtocolError, ProtocolServices},
//!         tpl::TplServices,
//!     },
//! };
//! use patina::standard::efi::protocols::block_io;
//!
//! /// Manages every controller with a Block I/O protocol and counts how often it is used.
//! struct BlockCounter;
//!
//! impl ControllerDriver for BlockCounter {
//!     type Protocol = block_io::Protocol;
//!     type State = u64;
//!
//!     fn supported(&self, _context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
//!         Ok(())
//!     }
//!
//!     fn start(&self, _context: &StartContext<'_, Self>) -> Result<u64, ProtocolError> {
//!         Ok(0)
//!     }
//! }
//!
//! fn entry_point(
//!     protocols: Service<ProtocolServices>,
//!     drivers: Service<DriverServices>,
//!     tpl: Service<TplServices>,
//! ) -> patina::error::Result<()> {
//!     let driver = install_controller_driver(protocols.clone(), tpl, BlockCounter)?;
//!     for controller in protocols.locate_handles_for::<block_io::Protocol>()? {
//!         // ConnectController() calls BlockCounter's supported() and start().
//!         let _ = drivers.connect_controller(controller, false);
//!     }
//!     for controller in driver.controllers() {
//!         driver.with_state(controller, |uses| *uses += 1)?;
//!     }
//!     Ok(())
//! }
//! ```
//!
//! ## Opening other protocols for a controller
//!
//! A driver can depend on protocols on other handles, for example a child it created through a service binding
//! protocol. [`StartContext::open_by_driver`] opens such a protocol `BY_DRIVER` on behalf of the controller being
//! started. If that protocol is later uninstalled or reinstalled, or another agent opens it exclusively, the core
//! calls `Stop()` with the other handle. The SDK routes that request to every controller that opened a protocol on
//! the handle and calls [`ControllerDriver::dependency_lost`] for each:
//!
//! - [`DependencyAction::Stop`] (the default) stops the whole controller.
//! - [`DependencyAction::Release`] keeps managing the controller and only releases the protocols opened on the handle.
//!
//! A controller stopped this way is not restarted automatically. `ReinstallProtocolInterface()` reconnects the
//! handle whose protocol changed, but not the controller that depended on it, so a driver that needs to keep running
//! across a reinstall of a dependency should return [`DependencyAction::Release`], or connect the controller again
//! with [`DriverServices::connect_controller`](super::driver::DriverServices::connect_controller).
//!
//! While a controller is being stopped, the driver may destroy the children it created. The SDK releases the
//! driver's usage of a child's protocols when the core asks, so the child can be destroyed from within
//! [`ControllerDriver::stop`], or from [`ControllerDriver::stop_children`] for the children being stopped. A request
//! to stop the controller while it is being stopped is refused with [`ProtocolError::AccessDenied`], since the outer
//! stop may still fail and keep managing it.
//!
//! ## Sharing state between callbacks
//!
//! [`ControllerDriverRef::with_state`] borrows the state mutably, so a callback (including a shared state callback)
//! that preempts another one using it will get [`ControllerError::Busy`]. To share state across borrows, such as in
//! different callbacks, use [`ControllerDriverRef::with_shared_state`] with interior mutability as needed. The record
//! of managed controllers is updated at `TPL_NOTIFY` without calling out, so the driver and its [`ControllerDriverRef`]
//! can be used at TPL <= `TPL_NOTIFY`. Interior mutability within the state should use atomic types, or a `TplMutex`
//! if the data is accessed from code running at different TPLs.
//!
//! Note that while a shared borrow is held, a request to stop the controller is refused.
//!
//! A general rule of thumb is:
//!
//! - If mutable access is needed only within a single context (callback), use [`ControllerDriverRef::with_state`]
//!   if that makes the code simpler as it doesn't require interior mutability.
//! - If mutable access is needed across multiple contexts (callbacks), use [`ControllerDriverRef::with_shared_state`]
//!   with interior mutability.
//!
//! ## Bus drivers
//!
//! A bus driver records each child it creates with [`StartContext::open_for_child`], which opens
//! [`ControllerDriver::Protocol`] `BY_CHILD_CONTROLLER` for the child. `DisconnectController()` then asks the driver
//! to destroy specific children through [`ControllerDriver::stop_children`] before, or instead of, stopping the
//! controller itself.
//!
//! A bus driver that creates children over several `ConnectController()` calls, for example one child per
//! `RemainingDevicePath`, sets [`ControllerDriver::RESTARTABLE`]. [`ControllerDriver::supported`] is then also called
//! for a controller the driver already manages (see [`SupportedContext::is_managed`]), and
//! [`ControllerDriver::restart`] runs in place of [`ControllerDriver::start`].
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use atomic_refcell::AtomicRefCell;
use core::{cell::Cell, ffi::c_void, fmt};

use crate::base::error::EfiError;
use crate::base::protocol::ProtocolInterface;
use crate::component::service::Service;
use crate::standard::efi;
use crate::uefi::{
    boot_services::tpl::Tpl as BootServicesTpl, device_path::walker::BorrowedDevicePathWalker, tpl_mutex::TplMutex,
};

use super::driver_binding::DriverBinding;
use crate::component::service::uefi_services::handle::Handle;
use crate::component::service::uefi_services::protocol::{
    OpenAttributes, ProtocolError, ProtocolPtr, ProtocolServices,
};
use crate::component::service::uefi_services::tpl::TplServices;

/// A driver that manages controllers exposing [`Self::Protocol`].
///
/// Install it with [`install_controller_driver`]. The SDK opens `Self::Protocol` `BY_DRIVER` on each controller,
/// keeps it open while the controller is managed, stores the [`Self::State`] returned by [`Self::start`], and closes
/// everything after [`Self::stop`].
pub trait ControllerDriver: Sized + 'static {
    /// The protocol this driver manages a controller through.
    type Protocol: ProtocolInterface;

    /// The state kept for each managed controller, from [`Self::start`] until [`Self::stop`].
    type State: 'static;

    /// The driver binding protocol's version, used by `ConnectController()` to order candidate drivers.
    const VERSION: u32 = 0x10;

    /// Whether `ConnectController()` may call this driver again for a controller it already manages.
    ///
    /// Leave this `false` for a device driver or a bus driver that creates all its children on the first start, so
    /// `Supported()` reports `EFI_ALREADY_STARTED` for a managed controller. Set it for a bus driver that creates
    /// children over several calls, which then receives them through [`Self::restart`].
    const RESTARTABLE: bool = false;

    /// Checks whether this driver can manage a controller.
    ///
    /// This is only called after it has confirmed that [`Self::Protocol`] can be opened `BY_DRIVER` on the
    /// controller, or, for a [`Self::RESTARTABLE`] driver, that the driver already manages it.
    fn supported(&self, context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError>;

    /// Starts managing a controller and returns the state to keep for it.
    ///
    /// Returning `Err` releases everything opened through `context`.
    fn start(&self, context: &StartContext<'_, Self>) -> Result<Self::State, ProtocolError>;

    /// Handles another `Start()` for a controller this [`Self::RESTARTABLE`] driver already manages, typically to
    /// create the children named by [`StartContext::remaining_device_path`].
    ///
    /// Returning `Err` releases everything opened through `context` during this call. The default reports
    /// [`ProtocolError::AlreadyStarted`].
    fn restart(&self, context: &StartContext<'_, Self>, state: &mut Self::State) -> Result<(), ProtocolError> {
        let _ = (context, state);
        Err(ProtocolError::AlreadyStarted)
    }

    /// Destroys `children` of the controller in `context` while it stays managed.
    ///
    /// Called when `DisconnectController()` stops specific children recorded with [`StartContext::open_for_child`].
    /// On `Ok`, the protocols opened for those children are closed. Returning `Err` refuses the request. A driver
    /// that creates children must override this. The default reports [`ProtocolError::Unsupported`].
    fn stop_children(
        &self,
        context: &StopContext<'_, Self>,
        children: &[Handle],
        state: &mut Self::State,
    ) -> Result<(), ProtocolError> {
        let _ = (context, children, state);
        Err(ProtocolError::Unsupported)
    }

    /// Stops managing the controller in `context`.
    ///
    /// `context` still provides the controller's protocol, for example to halt asynchronous transfers. Returning
    /// `Err` refuses the request. The controller stays managed and does not close anything, but it cannot undo what
    /// `stop` already did, such as destroying children. On `Ok`, the protocols opened for the controller are closed
    /// and its state is dropped. The default implementation always returns `Ok(())`.
    fn stop(&self, context: &StopContext<'_, Self>, state: &mut Self::State) -> Result<(), ProtocolError> {
        let _ = (context, state);
        Ok(())
    }

    /// Decides what happens to `controller` when the core asks this driver to release `handle`, a handle it opened a
    /// protocol on with [`StartContext::open_by_driver`].
    ///
    /// The default, [`DependencyAction::Stop`], stops `controller` through [`Self::stop`].
    fn dependency_lost(&self, controller: Handle, handle: Handle, state: &mut Self::State) -> DependencyAction {
        let _ = (controller, handle, state);
        DependencyAction::Stop
    }
}

/// What [`ControllerDriver::dependency_lost`] does with a controller that loses access to a protocol it opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyAction {
    /// Stop managing the controller.
    Stop,
    /// Keep managing the controller and release only the protocols opened on the lost handle.
    ///
    /// The driver must not use those protocols afterwards.
    Release,
}

/// Information passed to [`ControllerDriver::supported`].
pub struct SupportedContext<'a, D: ControllerDriver> {
    /// The driver's agent handle.
    agent: Handle,
    /// The controller being checked.
    controller: Handle,
    /// The controller's protocol interface.
    protocol: &'a D::Protocol,
    /// The unconsumed portion of the device path passed to `ConnectController()`, if any.
    remaining_device_path: Option<BorrowedDevicePathWalker<'a>>,
    /// Whether the driver already manages the controller.
    managed: bool,
}

impl<'a, D: ControllerDriver> SupportedContext<'a, D> {
    /// The driver's agent handle, for opening or closing protocols that the context does not track.
    pub fn agent(&self) -> Handle {
        self.agent
    }

    /// The controller being checked.
    pub fn controller(&self) -> Handle {
        self.controller
    }

    /// Returns `true` if the driver already manages the controller, which only happens for a
    /// [`ControllerDriver::RESTARTABLE`] driver.
    pub fn is_managed(&self) -> bool {
        self.managed
    }

    /// The controller's [`ControllerDriver::Protocol`] interface.
    pub fn protocol(&self) -> &'a D::Protocol {
        self.protocol
    }

    /// The unconsumed portion of the device path passed to `ConnectController()`, if any.
    pub fn remaining_device_path(&self) -> Option<BorrowedDevicePathWalker<'a>> {
        self.remaining_device_path.clone()
    }
}

/// Information and actions available to [`ControllerDriver::start`].
pub struct StartContext<'a, D: ControllerDriver> {
    /// The controller being started.
    controller: Handle,
    /// The controller's protocol interface.
    protocol: &'a D::Protocol,
    /// The unconsumed portion of the device path passed to `ConnectController()`, if any.
    remaining_device_path: Option<BorrowedDevicePathWalker<'a>>,
    /// What this call opened. Only accessible from this call until it returns.
    opened: &'a Cell<Vec<Usage>>,
    /// The driver's shared state, used to open protocols and create state references.
    inner: &'static Inner<D>,
}

impl<'a, D: ControllerDriver> StartContext<'a, D> {
    /// The driver's agent handle, for opening or closing protocols that the context does not track.
    pub fn agent(&self) -> Handle {
        self.inner.agent
    }

    /// The controller being started.
    pub fn controller(&self) -> Handle {
        self.controller
    }

    /// The controller's [`ControllerDriver::Protocol`] interface.
    pub fn protocol(&self) -> &'a D::Protocol {
        self.protocol
    }

    /// The unconsumed portion of the device path passed to `ConnectController()`, if any.
    ///
    /// A bus driver that receives a path holding only an end node should start without creating children. See
    /// [`BorrowedDevicePathWalker::is_end_only`].
    pub fn remaining_device_path(&self) -> Option<BorrowedDevicePathWalker<'a>> {
        self.remaining_device_path.clone()
    }

    /// Opens protocol `Q` on `handle` `BY_DRIVER` for the controller being started.
    ///
    /// The usage is kept until the controller is stopped. If the core asks to release `handle` first,
    /// [`ControllerDriver::dependency_lost`] decides whether the controller is stopped.
    ///
    /// # Errors
    ///
    /// Returns the [`ProtocolError`] from opening the protocol, for example [`ProtocolError::AccessDenied`] if
    /// another driver already manages `handle` through `Q`.
    pub fn open_by_driver<Q: ProtocolInterface>(&self, handle: Handle) -> Result<&'a Q, ProtocolError> {
        let attributes = OpenAttributes::ByDriver { controller: Some(self.controller) };
        let guard = self.inner.services.open_protocol::<Q>(handle, self.inner.agent, attributes)?;
        let interface = core::ptr::from_ref::<Q>(&*guard);
        // The usage stays open until the controller is stopped, so it is closed by `close_all` rather than the guard.
        let _ = guard.keep_open();
        self.record(Usage::new::<Q>(handle, self.controller));
        // SAFETY: `interface` is the interface installed for `Q`'s GUID, which `ProtocolInterface` binds to `Q`'s layout.
        // The `BY_DRIVER` usage cannot be released without this driver's `Stop()`, which is not called for this
        // controller before `start` returns, so the interface outlives `'a`.
        Ok(unsafe { &*interface })
    }

    /// Records `child` as a child of the controller being started, by opening [`ControllerDriver::Protocol`] on the
    /// controller `BY_CHILD_CONTROLLER` for it.
    ///
    /// `DisconnectController()` uses this record to find the children to pass to
    /// [`ControllerDriver::stop_children`]. It is closed once the child or controller is stopped.
    ///
    /// # Errors
    ///
    /// Returns the [`ProtocolError`] from opening the protocol, for example [`ProtocolError::InvalidParameter`] if
    /// `child` is the controller itself.
    pub fn open_for_child(&self, child: Handle) -> Result<(), ProtocolError> {
        let attributes = OpenAttributes::ByChildController { controller: child };
        let guard = self.inner.services.open_protocol::<D::Protocol>(self.controller, self.inner.agent, attributes)?;
        // The usage stays open until the child or controller is stopped, so it is closed by `close_all`.
        let _ = guard.keep_open();
        self.record(Usage::new::<D::Protocol>(self.controller, child));
        Ok(())
    }

    /// Returns a reference to the state of the controller being started, usable once `start` returns.
    ///
    /// The reference can be moved into a callback, such as an event notification, that needs the state later.
    pub fn state_ref(&self) -> ControllerStateRef<D> {
        ControllerStateRef { inner: self.inner, controller: self.controller }
    }

    fn record(&self, usage: Usage) {
        let mut opened = self.opened.take();
        opened.push(usage);
        self.opened.set(opened);
    }
}

/// Information passed to [`ControllerDriver::stop`] and [`ControllerDriver::stop_children`].
///
/// A [`ControllerStateRef`] or [`ControllerDriverRef`] cannot access the controller while it is being stopped, but
/// the protocol interface is provided through this context.
pub struct StopContext<'a, D: ControllerDriver> {
    /// The driver's agent handle.
    agent: Handle,
    /// The controller being stopped.
    controller: Handle,
    /// The controller's protocol interface (still opened `BY_DRIVER` while stopping).
    protocol: &'a D::Protocol,
}

impl<'a, D: ControllerDriver> StopContext<'a, D> {
    /// The driver's agent handle, for opening or closing protocols that the context does not track.
    pub fn agent(&self) -> Handle {
        self.agent
    }

    /// The controller being stopped.
    pub fn controller(&self) -> Handle {
        self.controller
    }

    /// The controller's [`ControllerDriver::Protocol`] interface.
    pub fn protocol(&self) -> &'a D::Protocol {
        self.protocol
    }
}

/// An error accessing a controller's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerError {
    /// The driver is not managing the controller, or the controller is being stopped.
    NotManaged,
    /// The controller's state is already in use further up the call stack.
    Busy,
}

impl fmt::Display for ControllerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotManaged => f.write_str("the driver is not managing the controller"),
            Self::Busy => f.write_str("the controller state is already in use"),
        }
    }
}

impl core::error::Error for ControllerError {}

impl From<ControllerError> for ProtocolError {
    fn from(value: ControllerError) -> Self {
        match value {
            ControllerError::NotManaged => ProtocolError::NotFound,
            ControllerError::Busy => ProtocolError::AccessDenied,
        }
    }
}

impl From<ControllerError> for EfiError {
    fn from(value: ControllerError) -> Self {
        ProtocolError::from(value).into()
    }
}

/// A handle to an installed [`ControllerDriver`], used to access the state of the controllers it manages.
pub struct ControllerDriverRef<D: ControllerDriver> {
    /// The driver's shared state.
    inner: &'static Inner<D>,
}

impl<D: ControllerDriver> Clone for ControllerDriverRef<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: ControllerDriver> Copy for ControllerDriverRef<D> {}

impl<D: ControllerDriver> ControllerDriverRef<D> {
    /// The driver's agent handle, which is also its driver binding handle.
    pub fn agent(&self) -> Handle {
        self.inner.agent
    }

    /// The controllers the driver currently manages.
    pub fn controllers(&self) -> Vec<Handle> {
        let records = self.inner.records.checked_lock().expect("controller records must be available for enumeration");
        records.iter().filter(|r| r.phase != Phase::Stopping).map(|r| r.entry.controller).collect()
    }

    /// Returns `true` if the driver currently manages `controller`.
    pub fn is_managing(&self, controller: Handle) -> bool {
        self.inner.managed(controller).is_some()
    }

    /// Runs `f` with mutable access to `controller`'s state.
    ///
    /// While `f` runs, a request to stop `controller` is refused.
    ///
    /// # Errors
    ///
    /// Returns [`ControllerError::NotManaged`] if the driver is not managing `controller`, or
    /// [`ControllerError::Busy`] if its state is already in use further up the call stack.
    pub fn with_state<R>(&self, controller: Handle, f: impl FnOnce(&mut D::State) -> R) -> Result<R, ControllerError> {
        let entry = self.inner.managed(controller).ok_or(ControllerError::NotManaged)?;
        let mut guard = entry.state.try_borrow_mut().map_err(|_| ControllerError::Busy)?;
        let state = guard.as_mut().ok_or(ControllerError::NotManaged)?;
        Ok(f(state))
    }

    /// Runs `f` with mutable access to `controller`'s state and its [`ControllerDriver::Protocol`] interface.
    ///
    /// # Errors
    ///
    /// Same as [`Self::with_state`].
    pub fn with_controller<R>(
        &self,
        controller: Handle,
        f: impl FnOnce(&mut D::State, &D::Protocol) -> R,
    ) -> Result<R, ControllerError> {
        let entry = self.inner.managed(controller).ok_or(ControllerError::NotManaged)?;
        let mut guard = entry.state.try_borrow_mut().map_err(|_| ControllerError::Busy)?;
        let state = guard.as_mut().ok_or(ControllerError::NotManaged)?;
        Ok(f(state, entry.protocol()))
    }

    /// Runs `f` with shared access to `controller`'s state.
    ///
    /// Keep in mind that any number of shared accesses can be active at once. Shared state that is accessed mutably
    /// between callbacks must use interior mutability. A request to stop `controller` is refused while `f` runs.
    ///
    /// # Errors
    ///
    /// Returns [`ControllerError::NotManaged`] if the driver is not managing `controller`, or
    /// [`ControllerError::Busy`] if the state is mutably borrowed further up the call stack, for example by
    /// [`Self::with_state`].
    pub fn with_shared_state<R>(
        &self,
        controller: Handle,
        f: impl FnOnce(&D::State) -> R,
    ) -> Result<R, ControllerError> {
        let entry = self.inner.managed(controller).ok_or(ControllerError::NotManaged)?;
        let guard = entry.state.try_borrow().map_err(|_| ControllerError::Busy)?;
        let state = guard.as_ref().ok_or(ControllerError::NotManaged)?;
        Ok(f(state))
    }

    /// Runs `f` with shared access to `controller`'s state and its [`ControllerDriver::Protocol`] interface.
    ///
    /// # Errors
    ///
    /// Same as [`Self::with_shared_state`].
    pub fn with_shared_controller<R>(
        &self,
        controller: Handle,
        f: impl FnOnce(&D::State, &D::Protocol) -> R,
    ) -> Result<R, ControllerError> {
        let entry = self.inner.managed(controller).ok_or(ControllerError::NotManaged)?;
        let guard = entry.state.try_borrow().map_err(|_| ControllerError::Busy)?;
        let state = guard.as_ref().ok_or(ControllerError::NotManaged)?;
        Ok(f(state, entry.protocol()))
    }

    /// Returns a reference to `controller`'s state that can be stored and used later.
    pub fn state_ref(&self, controller: Handle) -> ControllerStateRef<D> {
        ControllerStateRef { inner: self.inner, controller }
    }
}

/// A reference to one controller's state, which can be stored, for example in an event callback.
///
/// The reference checks on each use that the controller is still managed. If the controller is stopped and started
/// again, the reference refers to the new state.
pub struct ControllerStateRef<D: ControllerDriver> {
    /// The driver's shared state.
    inner: &'static Inner<D>,
    /// The controller this reference refers to.
    controller: Handle,
}

impl<D: ControllerDriver> Clone for ControllerStateRef<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: ControllerDriver> Copy for ControllerStateRef<D> {}

impl<D: ControllerDriver> ControllerStateRef<D> {
    /// The controller this reference refers to.
    pub fn controller(&self) -> Handle {
        self.controller
    }

    /// Runs `f` with mutable access to the controller's state. See [`ControllerDriverRef::with_state`].
    ///
    /// # Errors
    ///
    /// Same as [`ControllerDriverRef::with_state`].
    pub fn with<R>(&self, f: impl FnOnce(&mut D::State) -> R) -> Result<R, ControllerError> {
        ControllerDriverRef { inner: self.inner }.with_state(self.controller, f)
    }

    /// Runs `f` with the controller's state and protocol. See [`ControllerDriverRef::with_controller`].
    ///
    /// # Errors
    ///
    /// Same as [`ControllerDriverRef::with_state`].
    pub fn with_protocol<R>(&self, f: impl FnOnce(&mut D::State, &D::Protocol) -> R) -> Result<R, ControllerError> {
        ControllerDriverRef { inner: self.inner }.with_controller(self.controller, f)
    }

    /// Runs `f` with shared access to the controller's state. See [`ControllerDriverRef::with_shared_state`].
    ///
    /// # Errors
    ///
    /// Same as [`ControllerDriverRef::with_shared_state`].
    pub fn with_shared<R>(&self, f: impl FnOnce(&D::State) -> R) -> Result<R, ControllerError> {
        ControllerDriverRef { inner: self.inner }.with_shared_state(self.controller, f)
    }

    /// Runs `f` with shared access to the controller's state and protocol. See
    /// [`ControllerDriverRef::with_shared_controller`].
    ///
    /// # Errors
    ///
    /// Same as [`ControllerDriverRef::with_shared_state`].
    pub fn with_shared_protocol<R>(&self, f: impl FnOnce(&D::State, &D::Protocol) -> R) -> Result<R, ControllerError> {
        ControllerDriverRef { inner: self.inner }.with_shared_controller(self.controller, f)
    }
}

/// Installs `driver` and returns a [`ControllerDriverRef`] to access the state of the controllers it manages.
///
/// The driver is installed on a new agent handle. Controllers are connected to it through `ConnectController()`,
/// for example with [`DriverServices::connect_controller`](super::driver::DriverServices::connect_controller).
///
/// # Errors
///
/// Returns an error if the agent handle or the driver binding protocol could not be created.
pub fn install_controller_driver<D: ControllerDriver>(
    protocols: Service<ProtocolServices>,
    tpl: Service<TplServices>,
    driver: D,
) -> Result<ControllerDriverRef<D>, ProtocolError> {
    let agent = protocols.register_agent()?;
    // Driver bindings are not uninstalled, so the driver lives for the rest of boot.
    let inner: &'static Inner<D> = Box::leak(Box::new(Inner::new(driver, protocols.clone(), tpl, agent)));
    protocols.install_driver_binding_on(agent, ManagedDriver(inner))?;
    Ok(ControllerDriverRef { inner })
}

/// A protocol usage opened `BY_DRIVER` or `BY_CHILD_CONTROLLER` for a managed controller.
#[derive(Debug, Clone, Copy)]
struct Usage {
    /// The handle the protocol is opened on.
    handle: Handle,
    /// Closes the usage of the protocol that was opened, which is only known by type when it is opened.
    close: fn(&ProtocolServices, Handle, Handle, Option<Handle>) -> Result<(), ProtocolError>,
    /// The controller the usage was opened for: the managed controller, or the child for `BY_CHILD_CONTROLLER`.
    controller: Handle,
}

impl Usage {
    fn new<P: ProtocolInterface>(handle: Handle, controller: Handle) -> Self {
        Self { handle, close: ProtocolServices::close_protocol::<P>, controller }
    }
}

/// Removes and returns the usages for which `select` is `true`.
fn take_usages(usages: &mut Vec<Usage>, select: impl FnMut(&Usage) -> bool) -> Vec<Usage> {
    let (taken, kept) = core::mem::take(usages).into_iter().partition(select);
    *usages = kept;
    taken
}

/// What the driver is doing with a managed controller. Only changed while its state is borrowed mutably.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Running,
    Stopping,
    StoppingChildren(Vec<Handle>),
}

/// A managed controller, shared with the callers using its state.
struct Entry<D: ControllerDriver> {
    /// The managed controller's handle.
    controller: Handle,
    /// The controller's [`ControllerDriver::Protocol`] interface, kept open `BY_DRIVER`.
    protocol: ProtocolPtr,
    /// `None` once the controller is stopped.
    state: AtomicRefCell<Option<D::State>>,
}

impl<D: ControllerDriver> Entry<D> {
    /// Must only be called while the state is borrowed and `Some`, or from `stop` or `stop_children`.
    fn protocol(&self) -> &D::Protocol {
        // SAFETY: `protocol` is the interface installed for `D::Protocol`'s GUID. The controller's `BY_DRIVER` usage
        // keeps it installed and is only closed after the state is taken, which the caller's borrow prevents.
        unsafe { &*self.protocol.as_raw().cast::<D::Protocol>() }
    }

    fn stop_context(&self, agent: Handle) -> StopContext<'_, D> {
        StopContext { agent, controller: self.controller, protocol: self.protocol() }
    }
}

/// A record of a given managed controller.
struct Record<D: ControllerDriver> {
    /// The controller's entry, shared with callers using its state.
    entry: Arc<Entry<D>>,
    /// The protocol usages opened for the controller, closed in reverse order when released.
    usages: Vec<Usage>,
    /// What the driver is currently doing with the controller.
    phase: Phase,
}

struct Inner<D: ControllerDriver> {
    /// The driver implementation supplied by the component.
    driver: D,
    /// Protocol services used to open and close protocols on behalf of the driver.
    services: Service<ProtocolServices>,
    /// The driver's agent handle, which is also its driver binding handle.
    agent: Handle,
    /// Should only be locked for short updates that do not call outside this module.
    records: TplMutex<Vec<Record<D>>, Service<TplServices>>,
}

impl<D: ControllerDriver> Inner<D> {
    fn new(driver: D, services: Service<ProtocolServices>, tpl: Service<TplServices>, agent: Handle) -> Self {
        // Raises to TPL_NOTIFY so the driver can be used from any allowable callback TPL.
        let records = TplMutex::new(tpl, BootServicesTpl(efi::TPL_NOTIFY), Vec::new());
        Self { driver, services, agent, records }
    }

    /// The entry for `controller`, unless it is not managed or is being stopped.
    fn managed(&self, controller: Handle) -> Option<Arc<Entry<D>>> {
        self.records
            .with_checked_lock(|records| {
                let record = records.iter().find(|r| r.entry.controller == controller && r.phase != Phase::Stopping)?;
                Some(Arc::clone(&record.entry))
            })
            .expect("controller records must be available for lookup")
    }

    /// Runs `f` on `entry`'s record, which exists while its state is `Some`.
    fn with_record<R>(&self, entry: &Arc<Entry<D>>, f: impl FnOnce(&mut Record<D>) -> R) -> Option<R> {
        self.records
            .with_checked_lock(|records| records.iter_mut().find(|r| Arc::ptr_eq(&r.entry, entry)).map(f))
            .expect("controller records must be available for update")
    }

    /// Removes `entry`'s record and returns its usages.
    fn remove(&self, entry: &Arc<Entry<D>>) -> Vec<Usage> {
        self.records
            .with_checked_lock(|records| match records.iter().position(|r| Arc::ptr_eq(&r.entry, entry)) {
                Some(index) => records.remove(index).usages,
                None => Vec::new(),
            })
            .expect("controller records must be available for cleanup")
    }

    /// Releases what every managed controller holds on `handle`.
    fn release_handle(&self, handle: Handle) -> Result<(), ProtocolError> {
        let mut found = false;
        let mut result = Ok(());
        let mut closing = Vec::new();
        let mut releasing = Vec::new();
        let mut records = self.records.checked_lock()?;
        for record in records.iter_mut() {
            let controller = record.entry.controller;
            if controller != handle && !record.usages.iter().any(|u| u.handle == handle) {
                continue;
            }
            found = true;
            match &record.phase {
                // The outer stop may still fail and keep managing the controller, so its protocols stay open.
                Phase::Stopping if controller == handle => result = Err(ProtocolError::AccessDenied),
                // The driver is destroying a handle it opened a protocol on.
                Phase::Stopping => closing.extend(take_usages(&mut record.usages, |u| u.handle == handle)),
                Phase::StoppingChildren(children) if children.contains(&handle) => {
                    closing.extend(take_usages(&mut record.usages, |u| u.handle == handle));
                }
                _ => releasing.push(Arc::clone(&record.entry)),
            }
        }
        drop(records);

        if !found {
            return Err(ProtocolError::NotFound);
        }
        self.close_all(&closing);
        // Every controller must let go of `handle`, so a refusal does not skip the others.
        for entry in &releasing {
            let released = self.release(entry, handle);
            if result.is_ok() {
                result = released;
            }
        }
        result
    }

    /// Releases what `entry` holds on `handle`, stopping the controller unless `dependency_lost` keeps it.
    fn release(&self, entry: &Arc<Entry<D>>, handle: Handle) -> Result<(), ProtocolError> {
        let mut guard = entry.state.try_borrow_mut().map_err(|_| ProtocolError::AccessDenied)?;
        let Some(state) = guard.as_mut() else {
            // A callback stopped the controller after it was found.
            return Ok(());
        };
        if entry.controller != handle
            && self.driver.dependency_lost(entry.controller, handle, state) == DependencyAction::Release
        {
            let released = self.with_record(entry, |r| take_usages(&mut r.usages, |u| u.handle == handle));
            drop(guard);
            self.close_all(&released.unwrap_or_default());
            return Ok(());
        }

        self.with_record(entry, |r| r.phase = Phase::Stopping);
        if let Err(err) = self.driver.stop(&entry.stop_context(self.agent), state) {
            self.with_record(entry, |r| r.phase = Phase::Running);
            return Err(err);
        }
        // Dropped only after the controller's protocols are closed.
        let stopped = guard.take();
        drop(guard);
        self.close_all(&self.remove(entry));
        drop(stopped);
        Ok(())
    }

    /// Destroys `children` of `controller` through the driver, then closes what was opened for them.
    fn stop_children(&self, controller: Handle, children: &[Handle]) -> Result<(), ProtocolError> {
        let entry = self.records.with_checked_lock(|records| {
            let record = records.iter().find(|r| r.entry.controller == controller).ok_or(ProtocolError::NotFound)?;
            if record.phase == Phase::Stopping {
                // The outer stop may still fail and keep managing the controller.
                return Err(ProtocolError::AccessDenied);
            }
            Ok(Arc::clone(&record.entry))
        })??;
        let mut guard = entry.state.try_borrow_mut().map_err(|_| ProtocolError::AccessDenied)?;
        let state = guard.as_mut().ok_or(ProtocolError::NotFound)?;
        self.with_record(&entry, |r| r.phase = Phase::StoppingChildren(children.to_vec()));
        let result = self.driver.stop_children(&entry.stop_context(self.agent), children, state);
        self.with_record(&entry, |r| r.phase = Phase::Running);
        drop(guard);
        result?;

        let released = self.with_record(&entry, |r| {
            take_usages(&mut r.usages, |u| {
                children.contains(&u.handle) || (u.controller != controller && children.contains(&u.controller))
            })
        });
        self.close_all(&released.unwrap_or_default());
        Ok(())
    }

    /// Runs [`ControllerDriver::restart`] for a controller the driver already manages.
    fn restart(
        &'static self,
        controller: Handle,
        remaining_device_path: Option<BorrowedDevicePathWalker<'_>>,
    ) -> Result<(), ProtocolError> {
        let entry = self.managed(controller).ok_or(ProtocolError::AlreadyStarted)?;
        let mut guard = entry.state.try_borrow_mut().map_err(|_| ProtocolError::AccessDenied)?;
        let state = guard.as_mut().ok_or(ProtocolError::AlreadyStarted)?;
        let opened = Cell::new(Vec::new());
        let protocol = entry.protocol();
        let context = StartContext { controller, protocol, remaining_device_path, opened: &opened, inner: self };
        let result = self.driver.restart(&context, state);
        let opened = opened.into_inner();
        if result.is_ok() {
            // The borrow of `state` keeps the record in place until the usages are added.
            self.with_record(&entry, |r| r.usages.extend(opened));
        } else {
            self.close_all(&opened);
        }
        result
    }

    fn close_all(&self, usages: &[Usage]) {
        for usage in usages.iter().rev() {
            // A usage may already be gone, for example if its handle was destroyed while stopping.
            let _ = (usage.close)(&self.services, usage.handle, self.agent, Some(usage.controller));
        }
    }
}

/// The [`DriverBinding`] installed for a [`ControllerDriver`].
struct ManagedDriver<D: ControllerDriver>(&'static Inner<D>);

impl<D: ControllerDriver> DriverBinding for ManagedDriver<D> {
    const VERSION: u32 = D::VERSION;

    fn supported(
        &self,
        agent: Handle,
        controller: Handle,
        remaining_device_path: Option<BorrowedDevicePathWalker<'_>>,
    ) -> Result<(), ProtocolError> {
        let inner = self.0;
        let protocol = inner.services.open_protocol_or_started::<D::Protocol>(
            controller,
            agent,
            OpenAttributes::ByDriver { controller: None },
        )?;
        let managed = protocol.is_already_started();
        if managed && !(D::RESTARTABLE && inner.managed(controller).is_some()) {
            return Err(ProtocolError::AlreadyStarted);
        }
        let context =
            SupportedContext { agent: inner.agent, controller, protocol: &*protocol, remaining_device_path, managed };
        inner.driver.supported(&context)
    }

    fn start(
        &self,
        agent: Handle,
        controller: Handle,
        remaining_device_path: Option<BorrowedDevicePathWalker<'_>>,
    ) -> Result<(), ProtocolError> {
        let inner = self.0;
        let guard = match inner.services.open_protocol::<D::Protocol>(
            controller,
            agent,
            OpenAttributes::ByDriver { controller: None },
        ) {
            Ok(guard) => guard,
            Err(ProtocolError::AlreadyStarted) if D::RESTARTABLE => {
                return inner.restart(controller, remaining_device_path);
            }
            Err(err) => return Err(err),
        };
        let ptr = ProtocolPtr::from_raw(core::ptr::from_ref(&*guard).cast_mut().cast::<c_void>())
            .ok_or(ProtocolError::InvalidParameter)?;
        // The usage stays open until this driver's `Stop()`, so it is closed by `close_all` rather than the guard.
        let _ = guard.keep_open();
        // SAFETY: `ptr` is the interface installed for `D::Protocol`'s GUID. The `BY_DRIVER` usage keeps it installed
        // until this driver's `Stop()` runs, which cannot happen for this controller before `start` returns.
        let protocol = unsafe { &*ptr.as_raw().cast::<D::Protocol>() };
        let opened = Cell::new(vec![Usage::new::<D::Protocol>(controller, controller)]);
        let context = StartContext { controller, protocol, remaining_device_path, opened: &opened, inner };
        let result = inner.driver.start(&context);
        let usages = opened.into_inner();

        match result {
            Ok(state) => {
                let entry = Arc::new(Entry { controller, protocol: ptr, state: AtomicRefCell::new(Some(state)) });
                let Ok(mut records) = inner.records.checked_lock() else {
                    inner.close_all(&usages);
                    return Err(ProtocolError::AccessDenied);
                };
                records.push(Record { entry, usages, phase: Phase::Running });
                Ok(())
            }
            Err(err) => {
                inner.close_all(&usages);
                Err(err)
            }
        }
    }

    fn stop(&self, _agent: Handle, handle: Handle, children: &[Handle]) -> Result<(), ProtocolError> {
        if children.is_empty() { self.0.release_handle(handle) } else { self.0.stop_children(handle, children) }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::base::guid::BinaryGuid;
    use crate::component::service::uefi_services::protocol::MockProtocolServicesBackend;
    use crate::component::service::uefi_services::tpl::{MockTplServicesBackend, PreviousTpl, Tpl};
    use crate::standard::efi;
    use core::cell::{Cell, RefCell};
    use core::ffi::c_void;
    use std::sync::{Arc, Mutex};

    static END_NODE: efi::protocols::device_path::Protocol = efi::protocols::device_path::Protocol {
        r#type: efi::protocols::device_path::TYPE_END,
        sub_type: efi::protocols::device_path::End::SUBTYPE_ENTIRE,
        length: [4, 0],
    };

    fn end_only_path() -> BorrowedDevicePathWalker<'static> {
        // SAFETY: `END_NODE` is a static, terminated device path.
        unsafe { BorrowedDevicePathWalker::new(core::ptr::NonNull::from(&END_NODE)) }
    }

    #[repr(C)]
    struct FakeProtocol {
        value: u32,
    }

    // SAFETY: test-only type whose GUID is only used with `FAKE_INSTANCE`, which has this layout.
    unsafe impl ProtocolInterface for FakeProtocol {
        const PROTOCOL_GUID: BinaryGuid = BinaryGuid::from_string("3f1f6bd6-7a52-4c1c-a2d4-4b0f8b5f1c11");
    }

    static FAKE_INSTANCE: FakeProtocol = FakeProtocol { value: 7 };

    const AGENT: usize = 0x100;
    const CONTROLLER: usize = 0x200;
    const CHILD: usize = 0x300;
    const IMAGE: usize = 0x400;

    fn h(value: usize) -> Handle {
        Handle::from_raw(value as *mut c_void).unwrap()
    }

    fn fake_ptr() -> ProtocolPtr {
        ProtocolPtr::from_raw(&raw const FAKE_INSTANCE as *mut c_void).unwrap()
    }

    /// Records closed usages as (handle, controller) raw values.
    type Closed = Arc<Mutex<Vec<(usize, Option<usize>)>>>;

    fn mock_services(closed: &Closed) -> Service<ProtocolServices> {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().returning(|_, _, _, _| Ok(fake_ptr()));
        mock.expect_interface_on_handle().returning(|_, _| Ok(fake_ptr()));
        let closed = Arc::clone(closed);
        mock.expect_close_interface().returning(move |handle, _, _, controller| {
            closed.lock().unwrap().push((handle.as_raw() as usize, controller.map(|c| c.as_raw() as usize)));
            Ok(())
        });
        ProtocolServices::mock(mock)
    }

    fn mock_tpl() -> Service<TplServices> {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl()
            .withf(|tpl| *tpl == Tpl::Notify)
            .returning(|_| PreviousTpl::from_raw(efi::TPL_APPLICATION));
        mock.expect_restore_tpl().return_const(());
        TplServices::mock(mock)
    }

    #[derive(Default)]
    #[allow(clippy::struct_excessive_bools)]
    struct TestDriver {
        open_child: bool,
        child_handle: Option<usize>,
        release_dependencies: bool,
        fail_start: bool,
        fail_stop: bool,
        fail_stop_after_nested: bool,
        stops: Cell<u32>,
        destroy_child_on_stop: Cell<Option<&'static Inner<TestDriver>>>,
        nested_stop_handle: Option<usize>,
        nested_stop_children: bool,
        nested_stop_result: Cell<Option<Result<(), ProtocolError>>>,
        state_access_in_stop: Cell<Option<Result<(), ControllerError>>>,
        supported_seen: Cell<Option<(Handle, Option<bool>)>>,
        start_seen: Cell<Option<(Handle, Option<bool>)>>,
    }

    impl ControllerDriver for TestDriver {
        type Protocol = FakeProtocol;
        type State = u32;

        fn supported(&self, context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
            assert_eq!(context.agent(), h(AGENT));
            let end_only = context.remaining_device_path().map(|path| path.is_end_only());
            self.supported_seen.set(Some((context.controller(), end_only)));
            if context.protocol().value == 7 { Ok(()) } else { Err(ProtocolError::Unsupported) }
        }

        fn start(&self, context: &StartContext<'_, Self>) -> Result<u32, ProtocolError> {
            assert_eq!(context.agent(), h(AGENT));
            let end_only = context.remaining_device_path().map(|path| path.is_end_only());
            self.start_seen.set(Some((context.controller(), end_only)));
            assert_eq!(context.state_ref().controller(), context.controller());
            if self.open_child {
                context.open_by_driver::<FakeProtocol>(h(self.child_handle.unwrap_or(CHILD)))?;
            }
            if self.fail_start {
                return Err(ProtocolError::Unsupported);
            }
            Ok(context.protocol().value)
        }

        fn stop(&self, context: &StopContext<'_, Self>, _state: &mut u32) -> Result<(), ProtocolError> {
            self.stops.set(self.stops.get() + 1);
            assert_eq!(context.agent(), h(AGENT));
            assert_eq!(context.protocol().value, 7);
            if self.fail_stop {
                return Err(ProtocolError::AccessDenied);
            }
            if let Some(inner) = self.destroy_child_on_stop.get() {
                let access = ControllerDriverRef { inner }.with_state(context.controller(), |_| ());
                self.state_access_in_stop.set(Some(access));
                // Simulates the core calling Stop() for a handle while this driver destroys it.
                let nested = h(self.nested_stop_handle.unwrap_or(CHILD));
                let children: &[Handle] = if self.nested_stop_children { &[h(CHILD)] } else { &[] };
                self.nested_stop_result.set(Some(ManagedDriver(inner).stop(h(AGENT), nested, children)));
            }
            if self.fail_stop_after_nested {
                return Err(ProtocolError::DeviceError);
            }
            Ok(())
        }

        fn dependency_lost(&self, _controller: Handle, _handle: Handle, state: &mut u32) -> DependencyAction {
            if self.release_dependencies {
                *state = 99;
                DependencyAction::Release
            } else {
                DependencyAction::Stop
            }
        }
    }

    fn setup(driver: TestDriver, closed: &Closed) -> (ManagedDriver<TestDriver>, ControllerDriverRef<TestDriver>) {
        setup_with(driver, mock_services(closed))
    }

    #[test]
    fn test_controller_driver_supported_checks_protocol_and_closes_probe() {
        let closed = Closed::default();
        let (binding, _) = setup(TestDriver::default(), &closed);

        assert_eq!(binding.supported(h(AGENT), h(CONTROLLER), Some(end_only_path())), Ok(()));
        assert_eq!(binding.0.driver.supported_seen.get(), Some((h(CONTROLLER), Some(true))));
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_supported_propagates_open_failure() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_open_interface().returning(|_, _, _, _| Err(ProtocolError::Unsupported));
        let (binding, _) = setup_with(TestDriver::default(), ProtocolServices::mock(mock));

        assert_eq!(binding.supported(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::Unsupported));
        assert_eq!(binding.0.driver.supported_seen.get(), None);
    }

    #[test]
    #[allow(clippy::clone_on_copy)]
    fn test_controller_driver_start_stores_state_that_can_be_modified() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);

        binding.start(h(AGENT), h(CONTROLLER), Some(end_only_path())).unwrap();
        assert_eq!(binding.0.driver.start_seen.get(), Some((h(CONTROLLER), Some(true))));

        assert_eq!(driver.clone().agent(), h(AGENT));
        assert_eq!(driver.controllers(), vec![h(CONTROLLER)]);
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(driver.with_state(h(CONTROLLER), |state| *state += 1), Ok(()));
        assert_eq!(driver.state_ref(h(CONTROLLER)).with(|state| *state), Ok(8));
        assert_eq!(driver.with_controller(h(CONTROLLER), |state, protocol| *state + protocol.value), Ok(15));
        let state_ref = driver.state_ref(h(CONTROLLER));
        assert_eq!(state_ref.clone().controller(), h(CONTROLLER));
        assert_eq!(state_ref.with_protocol(|_, protocol| protocol.value), Ok(7));
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_with_state_reports_not_managed_and_busy() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);

        assert_eq!(driver.with_state(h(CONTROLLER), |_| ()), Err(ControllerError::NotManaged));

        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        let nested = driver.with_state(h(CONTROLLER), |_| driver.with_state(h(CONTROLLER), |_| ())).unwrap();
        assert_eq!(nested, Err(ControllerError::Busy));
    }

    #[test]
    fn test_controller_driver_start_closes_usages_when_records_are_locked() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, ..Default::default() }, &closed);
        let records = binding.0.records.checked_lock().expect("test records should be available");

        #[cfg(debug_assertions)]
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { binding.start(h(AGENT), h(CONTROLLER), None) }))
                .is_err()
        );
        #[cfg(not(debug_assertions))]
        assert_eq!(binding.start(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::AccessDenied));
        assert!(records.is_empty());
        #[cfg(not(debug_assertions))]
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]);

        drop(records);
        assert!(driver.controllers().is_empty());
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        assert!(driver.is_managing(h(CONTROLLER)));
    }

    #[test]
    fn test_controller_driver_stop_refused_when_records_are_locked() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, ..Default::default() }, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        let records = binding.0.records.checked_lock().expect("test records should be available");

        #[cfg(debug_assertions)]
        for children in [&[][..], &[h(CHILD)][..]] {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    binding.stop(h(AGENT), h(CONTROLLER), children)
                }))
                .is_err()
            );
        }
        #[cfg(not(debug_assertions))]
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Err(ProtocolError::AccessDenied));
        #[cfg(not(debug_assertions))]
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Err(ProtocolError::AccessDenied));
        assert_eq!(binding.0.driver.stops.get(), 0);
        assert!(closed.lock().unwrap().is_empty());

        drop(records);
        assert!(driver.is_managing(h(CONTROLLER)));
        binding.stop(h(AGENT), h(CONTROLLER), &[]).unwrap();
        assert!(!driver.is_managing(h(CONTROLLER)));
    }

    #[test]
    fn test_controller_driver_shared_state_allows_concurrent_shared_access() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);

        assert_eq!(driver.with_shared_state(h(CONTROLLER), |_| ()), Err(ControllerError::NotManaged));
        assert_eq!(driver.with_shared_controller(h(CONTROLLER), |_, _| ()), Err(ControllerError::NotManaged));

        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        let nested = driver
            .with_shared_state(h(CONTROLLER), |outer| {
                driver.state_ref(h(CONTROLLER)).with_shared(|inner| *outer + *inner)
            })
            .unwrap();
        assert_eq!(nested, Ok(14));
        assert_eq!(driver.with_shared_controller(h(CONTROLLER), |state, protocol| *state + protocol.value), Ok(14));
        assert_eq!(
            driver.state_ref(h(CONTROLLER)).with_shared_protocol(|state, protocol| *state * protocol.value),
            Ok(49)
        );
    }

    #[test]
    fn test_controller_driver_shared_state_conflicts_with_mutable_access() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        let shared_in_mut =
            driver.with_state(h(CONTROLLER), |_| driver.with_shared_state(h(CONTROLLER), |_| ())).unwrap();
        assert_eq!(shared_in_mut, Err(ControllerError::Busy));
        let controller_in_mut =
            driver.with_state(h(CONTROLLER), |_| driver.with_shared_controller(h(CONTROLLER), |_, _| ())).unwrap();
        assert_eq!(controller_in_mut, Err(ControllerError::Busy));

        let mut_in_shared =
            driver.with_shared_state(h(CONTROLLER), |_| driver.with_state(h(CONTROLLER), |_| ())).unwrap();
        assert_eq!(mut_in_shared, Err(ControllerError::Busy));
    }

    #[test]
    fn test_controller_driver_stop_refused_while_shared_state_in_use() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        let result = driver.with_shared_state(h(CONTROLLER), |_| binding.stop(h(AGENT), h(CONTROLLER), &[])).unwrap();
        assert_eq!(result, Err(ProtocolError::AccessDenied));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert!(closed.lock().unwrap().is_empty());

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
    }

    #[test]
    fn test_controller_driver_failed_start_closes_everything_opened() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, fail_start: true, ..Default::default() }, &closed);

        assert_eq!(binding.start(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::Unsupported));
        assert!(driver.controllers().is_empty());
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_stop_closes_usages_and_drops_state() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, ..Default::default() }, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert!(!driver.is_managing(h(CONTROLLER)));
        assert_eq!(driver.with_state(h(CONTROLLER), |_| ()), Err(ControllerError::NotManaged));
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_stop_on_opened_handle_stops_owning_controller() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, ..Default::default() }, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CHILD), &[]), Ok(()));
        assert!(!driver.is_managing(h(CONTROLLER)));
        assert_eq!(closed.lock().unwrap().len(), 2);
    }

    #[test]
    fn test_controller_driver_stop_releases_every_controller_using_handle() {
        const OTHER: usize = 0x400;
        let closed = Closed::default();
        let driver = TestDriver { open_child: true, child_handle: Some(CONTROLLER), ..Default::default() };
        let (binding, driver) = setup(driver, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        binding.start(h(AGENT), h(OTHER), None).unwrap();

        // CONTROLLER is one controller's own handle and the other's dependency, so both must let go of it.
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert!(driver.controllers().is_empty());
        assert!(closed.lock().unwrap().iter().all(|(_, controller)| controller.is_some()));
        assert_eq!(closed.lock().unwrap().len(), 4);
    }

    #[test]
    fn test_controller_driver_dependency_release_keeps_controller() {
        let closed = Closed::default();
        let driver = TestDriver { open_child: true, release_dependencies: true, ..Default::default() };
        let (binding, driver) = setup(driver, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CHILD), &[]), Ok(()));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(driver.with_state(h(CONTROLLER), |state| *state), Ok(99));
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER))]);

        // The released handle is no longer associated with the controller.
        assert_eq!(binding.stop(h(AGENT), h(CHILD), &[]), Err(ProtocolError::NotFound));
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_dependency_lost_refused_while_state_in_use() {
        let closed = Closed::default();
        let driver = TestDriver { open_child: true, release_dependencies: true, ..Default::default() };
        let (binding, driver) = setup(driver, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        let result = driver.with_state(h(CONTROLLER), |_| binding.stop(h(AGENT), h(CHILD), &[])).unwrap();
        assert_eq!(result, Err(ProtocolError::AccessDenied));
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_stop_unknown_handle_is_not_found() {
        let closed = Closed::default();
        let (binding, _) = setup(TestDriver::default(), &closed);

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Err(ProtocolError::NotFound));
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Err(ProtocolError::NotFound));
    }

    #[test]
    fn test_controller_driver_stop_refused_by_driver_keeps_controller() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { fail_stop: true, ..Default::default() }, &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Err(ProtocolError::AccessDenied));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_stop_refused_while_state_in_use() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        let result = driver.with_state(h(CONTROLLER), |_| binding.stop(h(AGENT), h(CONTROLLER), &[])).unwrap();
        assert_eq!(result, Err(ProtocolError::AccessDenied));
        assert!(driver.is_managing(h(CONTROLLER)));
    }

    #[test]
    fn test_controller_driver_nested_stop_while_stopping_releases_only_that_handle() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver { open_child: true, ..Default::default() }, &closed);
        binding.0.driver.destroy_child_on_stop.set(Some(binding.0));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Ok(())));
        // The controller is not accessible through its state reference while it is being stopped.
        assert_eq!(binding.0.driver.state_access_in_stop.get(), Some(Err(ControllerError::NotManaged)));
        assert!(!driver.is_managing(h(CONTROLLER)));
        // The child is released by the nested Stop(), then the controller after stop() returns. Nothing twice.
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_nested_stop_of_controller_while_stopping_is_refused() {
        let closed = Closed::default();
        let (binding, driver) =
            setup(TestDriver { nested_stop_handle: Some(CONTROLLER), ..Default::default() }, &closed);
        binding.0.driver.destroy_child_on_stop.set(Some(binding.0));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Err(ProtocolError::AccessDenied)));
        assert!(!driver.is_managing(h(CONTROLLER)));
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CONTROLLER))]);
    }

    #[test]
    fn test_controller_driver_nested_stop_of_children_while_stopping_is_refused() {
        let closed = Closed::default();
        let driver =
            TestDriver { nested_stop_handle: Some(CONTROLLER), nested_stop_children: true, ..Default::default() };
        let (binding, _) = setup(driver, &closed);
        binding.0.driver.destroy_child_on_stop.set(Some(binding.0));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Err(ProtocolError::AccessDenied)));
    }

    #[test]
    fn test_controller_driver_failed_stop_after_nested_stop_of_controller_keeps_it_managed() {
        let closed = Closed::default();
        let driver =
            TestDriver { nested_stop_handle: Some(CONTROLLER), fail_stop_after_nested: true, ..Default::default() };
        let (binding, driver) = setup(driver, &closed);
        binding.0.driver.destroy_child_on_stop.set(Some(binding.0));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Err(ProtocolError::DeviceError));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Err(ProtocolError::AccessDenied)));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(driver.with_state(h(CONTROLLER), |state| *state), Ok(7));
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_error_conversions() {
        assert_eq!(ProtocolError::from(ControllerError::NotManaged), ProtocolError::NotFound);
        assert_eq!(ProtocolError::from(ControllerError::Busy), ProtocolError::AccessDenied);
        assert_eq!(EfiError::from(ControllerError::NotManaged), EfiError::NotFound);
        assert_eq!(EfiError::from(ControllerError::Busy), EfiError::AccessDenied);
        assert!(!alloc::format!("{}", ControllerError::NotManaged).is_empty());
        assert!(!alloc::format!("{}", ControllerError::Busy).is_empty());
    }

    #[test]
    fn test_controller_driver_install_registers_agent_and_driver_binding() {
        let mut mock = MockProtocolServicesBackend::new();
        mock.expect_register_agent().times(1).returning(|| Ok(h(AGENT)));
        mock.expect_image_handle().returning(|| h(IMAGE));
        mock.expect_install_interface().times(1).returning(|handle, _, _| {
            assert_eq!(handle, Some(h(AGENT)));
            Ok(h(AGENT))
        });

        let driver =
            install_controller_driver(ProtocolServices::mock(mock), mock_tpl(), TestDriver::default()).unwrap();
        assert_eq!(driver.agent(), h(AGENT));
        assert!(driver.controllers().is_empty());
    }

    const CHILD2: usize = 0x500;

    /// Like `mock_services`, but reports `AlreadyStarted` for a second `BY_DRIVER` open of the same controller,
    /// as the core does.
    fn mock_core_services(closed: &Closed) -> Service<ProtocolServices> {
        let opened: Arc<Mutex<Vec<usize>>> = Arc::default();
        let mut mock = MockProtocolServicesBackend::new();
        let opened_for_open = Arc::clone(&opened);
        mock.expect_open_interface().returning(move |handle, _, _, attributes| {
            if attributes == (OpenAttributes::ByDriver { controller: None }) {
                let mut opened = opened_for_open.lock().unwrap();
                if opened.contains(&(handle.as_raw() as usize)) {
                    return Err(ProtocolError::AlreadyStarted);
                }
                opened.push(handle.as_raw() as usize);
            }
            Ok(fake_ptr())
        });
        mock.expect_interface_on_handle().returning(|_, _| Ok(fake_ptr()));
        let closed = Arc::clone(closed);
        mock.expect_close_interface().returning(move |handle, _, _, controller| {
            let raw_handle = handle.as_raw() as usize;
            let raw_controller = controller.map(|c| c.as_raw() as usize);
            if raw_controller == Some(raw_handle) {
                opened.lock().unwrap().retain(|h| *h != raw_handle);
            }
            closed.lock().unwrap().push((raw_handle, raw_controller));
            Ok(())
        });
        ProtocolServices::mock(mock)
    }

    #[derive(Default)]
    struct BusDriver {
        fail_restart: bool,
        dependency: Option<usize>,
        seen_managed: RefCell<Vec<bool>>,
        stopped_children: RefCell<Vec<Handle>>,
        nested_stop: Cell<Option<(&'static Inner<BusDriver>, usize)>>,
        nested_stop_result: Cell<Option<Result<(), ProtocolError>>>,
    }

    impl ControllerDriver for BusDriver {
        type Protocol = FakeProtocol;
        type State = u32;
        const RESTARTABLE: bool = true;

        fn supported(&self, context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
            self.seen_managed.borrow_mut().push(context.is_managed());
            Ok(())
        }

        fn start(&self, context: &StartContext<'_, Self>) -> Result<u32, ProtocolError> {
            assert_eq!(context.agent(), h(AGENT));
            context.open_for_child(h(CHILD))?;
            if let Some(dependency) = self.dependency {
                context.open_by_driver::<FakeProtocol>(h(dependency))?;
            }
            Ok(1)
        }

        fn restart(&self, context: &StartContext<'_, Self>, state: &mut u32) -> Result<(), ProtocolError> {
            context.open_for_child(h(CHILD2))?;
            if self.fail_restart {
                return Err(ProtocolError::DeviceError);
            }
            *state += 1;
            Ok(())
        }

        fn stop_children(
            &self,
            context: &StopContext<'_, Self>,
            children: &[Handle],
            _state: &mut u32,
        ) -> Result<(), ProtocolError> {
            assert_eq!(context.agent(), h(AGENT));
            assert_eq!(context.controller(), h(CONTROLLER));
            assert_eq!(context.protocol().value, 7);
            self.stopped_children.borrow_mut().extend_from_slice(children);
            if let Some((inner, handle)) = self.nested_stop.get() {
                // Simulates calling Stop() for a handle while this driver destroys the children.
                self.nested_stop_result.set(Some(ManagedDriver(inner).stop(h(AGENT), h(handle), &[])));
            }
            Ok(())
        }
    }

    fn setup_with<D: ControllerDriver>(
        driver: D,
        services: Service<ProtocolServices>,
    ) -> (ManagedDriver<D>, ControllerDriverRef<D>) {
        let inner: &'static Inner<D> = Box::leak(Box::new(Inner::new(driver, services, mock_tpl(), h(AGENT))));
        (ManagedDriver(inner), ControllerDriverRef { inner })
    }

    #[test]
    fn test_controller_driver_supported_reports_already_started_for_managed_device_driver() {
        let closed = Closed::default();
        let (binding, _) = setup_with(TestDriver::default(), mock_core_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.supported(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::AlreadyStarted));
        assert_eq!(binding.start(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::AlreadyStarted));
        // The existing BY_DRIVER usage is not closed.
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_restartable_bus_driver_restarts_and_stops_children() {
        let closed = Closed::default();
        let (binding, driver) = setup_with(BusDriver::default(), mock_core_services(&closed));

        assert_eq!(binding.supported(h(AGENT), h(CONTROLLER), None), Ok(()));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        assert_eq!(binding.supported(h(AGENT), h(CONTROLLER), None), Ok(()));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        assert_eq!(*binding.0.driver.seen_managed.borrow(), vec![false, true]);
        assert_eq!(driver.with_state(h(CONTROLLER), |state| *state), Ok(2));
        // Only the probe from the first supported() was closed.
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CONTROLLER))]);
        closed.lock().unwrap().clear();

        // Stopping one child leaves the controller managed.
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Ok(()));
        assert_eq!(*binding.0.driver.stopped_children.borrow(), vec![h(CHILD)]);
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CHILD))]);

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        assert!(!driver.is_managing(h(CONTROLLER)));
        assert_eq!(
            *closed.lock().unwrap(),
            vec![(CONTROLLER, Some(CHILD)), (CONTROLLER, Some(CHILD2)), (CONTROLLER, Some(CONTROLLER))]
        );
    }

    #[test]
    fn test_controller_driver_failed_restart_closes_only_what_it_opened() {
        let closed = Closed::default();
        let (binding, driver) =
            setup_with(BusDriver { fail_restart: true, ..Default::default() }, mock_core_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.start(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::DeviceError));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(driver.with_state(h(CONTROLLER), |state| *state), Ok(1));
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CHILD2))]);
    }

    #[test]
    fn test_controller_driver_stop_children_unsupported_by_default_keeps_controller() {
        let closed = Closed::default();
        let (binding, driver) = setup(TestDriver::default(), &closed);
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Err(ProtocolError::Unsupported));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert!(closed.lock().unwrap().is_empty());
    }

    #[test]
    fn test_controller_driver_nested_stop_of_child_while_stopping_children_releases_it() {
        let closed = Closed::default();
        let (binding, driver) =
            setup_with(BusDriver { dependency: Some(CHILD), ..Default::default() }, mock_core_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        binding.0.driver.nested_stop.set(Some((binding.0, CHILD)));

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Ok(())));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(*closed.lock().unwrap(), vec![(CHILD, Some(CONTROLLER)), (CONTROLLER, Some(CHILD))]);
    }

    #[test]
    fn test_controller_driver_nested_stop_of_other_handle_while_stopping_children_is_refused() {
        const DEPENDENCY: usize = 0x700;
        let closed = Closed::default();
        let (binding, driver) =
            setup_with(BusDriver { dependency: Some(DEPENDENCY), ..Default::default() }, mock_core_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        binding.0.driver.nested_stop.set(Some((binding.0, DEPENDENCY)));

        // The dependency is not one of the children, so dependency_lost() must decide, which needs the state.
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Err(ProtocolError::AccessDenied)));
        assert!(driver.is_managing(h(CONTROLLER)));
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CHILD))]);

        binding.0.driver.nested_stop.set(Some((binding.0, CONTROLLER)));
        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[h(CHILD)]), Ok(()));
        assert_eq!(binding.0.driver.nested_stop_result.get(), Some(Err(ProtocolError::AccessDenied)));

        // Once stop_children() returns, losing the dependency stops the controller.
        assert_eq!(binding.stop(h(AGENT), h(DEPENDENCY), &[]), Ok(()));
        assert!(!driver.is_managing(h(CONTROLLER)));
        assert_eq!(
            *closed.lock().unwrap(),
            vec![(CONTROLLER, Some(CHILD)), (DEPENDENCY, Some(CONTROLLER)), (CONTROLLER, Some(CONTROLLER))]
        );
    }

    /// Records `(0, None)` in the closed log when dropped.
    struct DropRecorder(Closed);

    impl Drop for DropRecorder {
        fn drop(&mut self) {
            self.0.lock().unwrap().push((0, None));
        }
    }

    struct DropDriver(Closed);

    impl ControllerDriver for DropDriver {
        type Protocol = FakeProtocol;
        type State = DropRecorder;

        fn supported(&self, _context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
            Ok(())
        }

        fn start(&self, _context: &StartContext<'_, Self>) -> Result<DropRecorder, ProtocolError> {
            Ok(DropRecorder(Arc::clone(&self.0)))
        }
    }

    #[test]
    fn test_controller_driver_state_is_dropped_after_usages_are_closed() {
        let closed = Closed::default();
        let (binding, _) = setup_with(DropDriver(Arc::clone(&closed)), mock_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();
        let stale = binding.0.managed(h(CONTROLLER)).unwrap();

        assert_eq!(binding.stop(h(AGENT), h(CONTROLLER), &[]), Ok(()));
        // The state is dropped even though `stale` still refers to the entry.
        assert_eq!(*closed.lock().unwrap(), vec![(CONTROLLER, Some(CONTROLLER)), (0, None)]);
        assert!(stale.state.try_borrow().unwrap().is_none());
        // A release found before the stop has nothing left to do.
        assert_eq!(binding.0.release(&stale, h(CONTROLLER)), Ok(()));
    }

    /// Only implements the required methods, so every other method uses its default.
    struct DefaultsDriver;

    impl ControllerDriver for DefaultsDriver {
        type Protocol = FakeProtocol;
        type State = ();
        const RESTARTABLE: bool = true;

        fn supported(&self, _context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
            Ok(())
        }

        fn start(&self, context: &StartContext<'_, Self>) -> Result<(), ProtocolError> {
            context.open_by_driver::<FakeProtocol>(h(CHILD))?;
            Ok(())
        }
    }

    #[test]
    fn test_controller_driver_default_restart_and_dependency_lost() {
        let closed = Closed::default();
        let (binding, driver) = setup_with(DefaultsDriver, mock_core_services(&closed));
        binding.start(h(AGENT), h(CONTROLLER), None).unwrap();

        // The default restart reports AlreadyStarted and leaves the controller managed.
        assert_eq!(binding.start(h(AGENT), h(CONTROLLER), None), Err(ProtocolError::AlreadyStarted));
        assert!(driver.is_managing(h(CONTROLLER)));

        // The default dependency_lost stops the controller.
        assert_eq!(binding.stop(h(AGENT), h(CHILD), &[]), Ok(()));
        assert!(!driver.is_managing(h(CONTROLLER)));
    }
}
