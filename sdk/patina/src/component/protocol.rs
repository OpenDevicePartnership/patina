//! A module for the [Protocol] param type.
//!
//! [Protocol] lets a component depend on a specific UEFI protocol interface being installed,
//! without handling [`ProtocolServices`] directly. The component is not dispatched until both the
//! [`ProtocolServices`] service and an interface for `P` are available.
//!
//! [Protocol] does not directly expose a reference to the interface. The [`resolve`](Protocol::resolve) and
//! [`with_protocol`](Protocol::with_protocol) methods look up the interface each time they are called and return
//! `None` when it is not available. The [`token`](Protocol::token) method returns a [`ProtocolToken`] for the handle
//! that satisfied the dependency, which can also be resolved with [`ProtocolServicesExt::resolve`] in
//! `Service<dyn ProtocolServices>`.
//!
//! The [`resolve_or_rebind`](Protocol::resolve_or_rebind) method can be used to keep using the selected instance
//! while it is available and discover a replacement when it disappears. This can simplify code that only needs an
//! instance of the protocol without concern about the instance details. The [`rebuild`](Protocol::rebuild) always
//! rediscovers a protocol instance, even if the selected instance is still available. Protocol instances are not
//! guaranteed to be in any particular order for either method.
//!
//! ## Example
//!
//! ```rust
//! use patina::{
//!     error::Result,
//!     component::{component, protocol::Protocol},
//!     error::EfiError,
//!     protocol::ProtocolInterface,
//!     BinaryGuid,
//! };
//!
//! #[repr(C)]
//! struct MyProtocol {
//!     value: u32,
//! }
//!
//! unsafe impl ProtocolInterface for MyProtocol {
//!     const PROTOCOL_GUID: BinaryGuid = BinaryGuid::ZERO;
//! }
//!
//! /// A component that will only run once `MyProtocol` is installed.
//! struct MyComponent;
//!
//! #[component]
//! impl MyComponent {
//!     fn entry_point(self, my_protocol: Protocol<MyProtocol>) -> Result<()> {
//!         let interface = my_protocol.resolve().ok_or(EfiError::NotFound)?;
//!         let _value = interface.value;
//!         Ok(())
//!     }
//! }
//!
//! /// A component that will always run, but the protocol will be `None` if not installed.
//! struct MyOtherComponent;
//!
//! #[component]
//! impl MyOtherComponent {
//!     fn entry_point(self, installed: Option<Protocol<MyProtocol>>) -> Result<()> {
//!         if let Some(installed) = installed {
//!             let _value = installed.with_protocol(|interface| interface.value);
//!         }
//!         Ok(())
//!     }
//! }
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::fmt::Debug;

use alloc::borrow::Cow;

use crate::base::protocol::ProtocolInterface;

use super::{
    metadata::MetaData,
    params::Param,
    service::{
        Service,
        uefi_services::protocol::{ProtocolError, ProtocolServices, ProtocolServicesExt, ProtocolToken},
    },
    storage::{Storage, UnsafeStorageCell},
};

/// A dispatch dependency on a UEFI protocol interface being installed.
///
/// A component that requests `Protocol<P>` is not dispatched until both the [`ProtocolServices`]
/// service and an interface for `P` are available.
///
/// This type does not directly provide a reference to the interface. Because components may store protocols, it is
/// preferred to resolve against the protocol as it is needed instead of storing a direct reference. The
/// [`resolve`](Self::resolve) or [`with_protocol`](Self::with_protocol) methods should be used, which query the
/// protocol database on each call and return `None` if the interface is no longer installed. The
/// [`token`](Self::token) method returns [`ProtocolToken`] for the selected handle, initially the handle that
/// satisfied the dependency. [`resolve_or_rebind`](Self::resolve_or_rebind) and [`rebuild`](Self::rebuild) can
/// select a replacement. Tokens can be resolved using [`ProtocolServicesExt::resolve`] in
/// `Service<dyn ProtocolServices>`.
///
/// Wrap this parameter in [`Option`] to run the component regardless of whether the protocol is installed. In that
/// case it is only `Some` if the protocol was installed at dispatch time.
pub struct Protocol<P: ProtocolInterface + 'static> {
    protocols: Service<dyn ProtocolServices>,
    token: Option<ProtocolToken<P>>,
}

impl<P: ProtocolInterface + 'static> Protocol<P> {
    /// Returns a [`ProtocolToken`] for the current handle.
    ///
    /// ## Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if the interface is not available. This method should be called in the
    /// component entry point. It is very unlikely that the protocol would not be available unless it was uninstalled
    /// between the dispatch check and execution of the component entry point. Regardless, this method returns a
    /// `Result` to allow caller handling as opposed to panicking.
    pub fn token(&self) -> Result<ProtocolToken<P>, ProtocolError> {
        self.token.ok_or(ProtocolError::NotFound)
    }

    /// Resolves the interface for `P` on the selected handle.
    ///
    /// The protocol database is queried on every call, so `None` is returned if the interface has been uninstalled
    /// since dispatch. The returned reference borrows `self` and should not be held across points where the protocol
    /// may be uninstalled.
    pub fn resolve(&self) -> Option<&P> {
        self.protocols.resolve(&self.token?)
    }

    /// Resolves the selected instance. If it is no longer installed, attempts to discover a replacement.
    ///
    /// A successful rebind updates the [`token`](Self::token) for this instance. A rebind that fails leaves
    /// the selection unchanged. Selection changes do not update previously returned tokens or clones of this
    /// parameter.
    ///
    /// The returned reference borrows `self` and must not be held across operations that may uninstall the
    /// interface. This method does not open the protocol or block uninstall.
    ///
    /// The order of protocol instances returned by this function is not guaranteed to be consistent.
    ///
    /// ## Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if an instance is not found. Other discovery and lookup errors
    /// are propagated without rebinding.
    pub fn resolve_or_rebind(&mut self) -> Result<&P, ProtocolError> {
        let token = match self.token {
            Some(token) => token,
            None => return self.rebuild(),
        };
        let interface = match self.protocols.interface_on_handle(token.handle(), P::PROTOCOL_GUID) {
            Ok(interface) => interface,
            Err(ProtocolError::NotFound | ProtocolError::InvalidParameter) => return self.rebuild(),
            Err(error) => return Err(error),
        };
        // SAFETY: ProtocolInterface binds P's layout to this GUID. The service returned a non-null
        // interface for that GUID. The reference borrows self and does not span an uninstall per contract.
        Ok(unsafe { &*interface.as_raw().cast::<P>() })
    }

    /// Discovers and selects an available instance of `P`.
    ///
    /// This will discover available instances even if the currently selected instance is still installed.
    ///
    /// - Selection order is unspecified and the same handle may be selected again.
    /// - A failed rebuild leaves the selection unchanged.
    /// - Previously returned tokens and clones of this parameter are not updated.
    /// - The returned reference borrows `self` and must not be held across operations that may uninstall the
    ///   interface.
    /// - This method does not open the protocol or block uninstall (does not influence driver bindings).
    ///
    /// ## Example
    ///
    /// ```rust
    /// use patina::{
    ///     component::{protocol::Protocol, service::uefi_services::protocol::ProtocolError},
    ///     protocol::ProtocolInterface,
    /// };
    ///
    /// fn get_interface<P: ProtocolInterface>(protocol: &mut Protocol<P>) -> Result<&P, ProtocolError> {
    ///     if protocol.resolve().is_none() {
    ///         let interface = protocol.rebuild()?;
    ///         log::info!("Updated to new protocol instance");
    ///         Ok(interface)
    ///     } else {
    ///         protocol.resolve().ok_or(ProtocolError::NotFound)
    ///     }
    /// }
    /// ```
    ///
    /// ## Errors
    ///
    /// Returns [`ProtocolError::NotFound`] if an available instance is not found. Other discovery and lookup errors
    /// are propagated.
    pub fn rebuild(&mut self) -> Result<&P, ProtocolError> {
        for handle in self.protocols.locate_handles_for::<P>()? {
            let interface = match self.protocols.interface_on_handle(handle, P::PROTOCOL_GUID) {
                Ok(interface) => interface,
                Err(ProtocolError::NotFound | ProtocolError::InvalidParameter) => continue,
                Err(error) => return Err(error),
            };
            self.token = Some(ProtocolToken::new(handle));
            // SAFETY: ProtocolInterface binds P's layout to this GUID. The service returned a non-null
            // interface for that GUID. The reference borrows self.
            return Ok(unsafe { &*interface.as_raw().cast::<P>() });
        }
        Err(ProtocolError::NotFound)
    }

    /// Runs `f` with the interface for `P` if it is still installed, returning `None` otherwise.
    ///
    /// ## Example
    ///
    /// ```rust
    /// use patina::{component::protocol::Protocol, protocol::ProtocolInterface, BinaryGuid};
    ///
    /// #[repr(C)]
    /// struct MyProtocol {
    ///     value: u32,
    /// }
    ///
    /// unsafe impl ProtocolInterface for MyProtocol {
    ///     const PROTOCOL_GUID: BinaryGuid = BinaryGuid::ZERO;
    /// }
    ///
    /// fn read_value(protocol: &Protocol<MyProtocol>) -> Option<u32> {
    ///     protocol.with_protocol(|p| p.value)
    /// }
    /// ```
    pub fn with_protocol<R>(&self, f: impl FnOnce(&P) -> R) -> Option<R> {
        self.resolve().map(f)
    }

    /// Creates a `Protocol<P>` for testing, whose [`token`](Self::token) refers to `handle` and which resolves
    /// through `protocols`.
    ///
    /// This function is intended for testing purposes only.
    ///
    /// ## Example
    /// ``` rust
    /// use core::ffi::c_void;
    /// use patina::{
    ///     component::{
    ///         protocol::Protocol,
    ///         service::{
    ///             Service,
    ///             uefi_services::protocol::{Handle, MockProtocolServices},
    ///         },
    ///     },
    ///     protocol::ProtocolInterface,
    ///     BinaryGuid,
    /// };
    ///
    /// #[repr(C)]
    /// struct MyProtocol {
    ///     value: u32,
    /// }
    ///
    /// unsafe impl ProtocolInterface for MyProtocol {
    ///     const PROTOCOL_GUID: BinaryGuid = BinaryGuid::ZERO;
    /// }
    ///
    /// fn my_component_to_test(protocol: Protocol<MyProtocol>) {
    ///     assert!(protocol.token().is_ok());
    /// }
    ///
    /// #[test]
    /// fn test_component() {
    ///     let handle = Handle::from_raw(0x1000 as *mut c_void).unwrap();
    ///     let protocols = Service::mock(Box::new(MockProtocolServices::new()));
    ///     my_component_to_test(Protocol::mock(handle, protocols));
    /// }
    /// ```
    #[cfg(any(test, feature = "mockall"))]
    #[allow(clippy::test_attr_in_doctest)]
    pub fn mock(
        handle: super::service::uefi_services::protocol::Handle,
        protocols: Service<dyn ProtocolServices>,
    ) -> Self {
        Self { protocols, token: Some(ProtocolToken::new(handle)) }
    }
}

impl<P: ProtocolInterface + 'static> Clone for Protocol<P> {
    #[cfg_attr(coverage, coverage(off))]
    fn clone(&self) -> Self {
        Self { protocols: self.protocols.clone(), token: self.token }
    }
}

impl<P: ProtocolInterface + 'static> Debug for Protocol<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Note: This parameter does not hold the interface, so only the type name can be shown.
        f.debug_struct("Protocol").field("type", &super::type_name::normalized::<P>()).finish()
    }
}

// SAFETY: Protocol<P> delegates its storage access to Service<dyn ProtocolServices>. The service
// is accessed immutably, and availability of both the service and P is checked by validate().
unsafe impl<P: ProtocolInterface + 'static> Param for Protocol<P> {
    type State = <Service<dyn ProtocolServices> as Param>::State;
    type Item<'storage, 'state> = Self;

    unsafe fn get_param<'storage, 'state>(
        state: &'state Self::State,
        storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state> {
        // SAFETY: validate() first delegates to the Service<dyn ProtocolServices> Param
        // implementation, so the service is present in storage under this state.
        let protocols = unsafe { <Service<dyn ProtocolServices> as Param>::get_param(state, storage) };
        let token = protocols.locate_token::<P>().ok();
        Self { protocols, token }
    }

    fn validate(state: &Self::State, storage: UnsafeStorageCell) -> bool {
        if !<Service<dyn ProtocolServices> as Param>::validate(state, storage) {
            return false;
        }

        // SAFETY: The service Param validated successfully immediately above, so retrieving its
        // shared service handle is valid.
        let protocols = unsafe { <Service<dyn ProtocolServices> as Param>::get_param(state, storage) };
        protocols.locate_interface(P::PROTOCOL_GUID).is_ok()
    }

    fn init_state(storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        <Service<dyn ProtocolServices> as Param>::init_state(storage, meta)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate as patina;
    use crate::BinaryGuid;
    use crate::component::service::{
        IntoService,
        uefi_services::protocol::{
            Handle, MockProtocolServices, NotifyCallback, NotifyRegistration, ProtocolError, ProtocolPtr, Tpl,
        },
    };
    use alloc::{boxed::Box, vec::Vec};

    #[repr(C)]
    struct FakeProtocol {
        value: u32,
    }

    // SAFETY: This test-only type declares a fixed GUID used consistently for the mocked locate path.
    unsafe impl ProtocolInterface for FakeProtocol {
        const PROTOCOL_GUID: BinaryGuid = BinaryGuid::from_string("2d33f3f4-5b1e-4d3e-8b8a-3f6f8b2c9a10");
    }

    static FAKE_INSTANCE: FakeProtocol = FakeProtocol { value: 42 };

    /// A minimal, [`ProtocolServices`] used to exercise the [Param] state/`validate`/`get_param`
    /// calls through [Storage], which requires a type implementing
    /// [`IntoService`](crate::component::service::IntoService) instead of a `Service::mock`.
    #[derive(IntoService)]
    #[service(dyn ProtocolServices)]
    struct FakeProtocolServices {
        guid: BinaryGuid,
        installed: bool,
        // Simulates the interface being uninstalled after validate() but before get_param().
        handle_present: bool,
    }

    fn test_handle() -> Handle {
        Handle::from_raw(0x1000_usize as *mut core::ffi::c_void).unwrap()
    }

    impl ProtocolServices for FakeProtocolServices {
        fn install_interface(
            &self,
            _handle: Option<Handle>,
            _protocol: BinaryGuid,
            _interface: ProtocolPtr,
        ) -> Result<Handle, ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn uninstall_interface(
            &self,
            _handle: Handle,
            _protocol: BinaryGuid,
            _interface: ProtocolPtr,
        ) -> Result<(), ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn install_marker(&self, _handle: Option<Handle>, _protocol: BinaryGuid) -> Result<Handle, ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn uninstall_marker(&self, _handle: Handle, _protocol: BinaryGuid) -> Result<(), ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn locate_interface(&self, protocol: BinaryGuid) -> Result<ProtocolPtr, ProtocolError> {
            if self.installed && protocol == self.guid {
                Ok(ProtocolPtr::from_raw(&raw const FAKE_INSTANCE as *mut core::ffi::c_void).unwrap())
            } else {
                Err(ProtocolError::NotFound)
            }
        }

        fn locate_handles(&self, protocol: BinaryGuid) -> Result<Vec<Handle>, ProtocolError> {
            if self.installed && self.handle_present && protocol == self.guid {
                Ok(alloc::vec![test_handle()])
            } else {
                Ok(Vec::new())
            }
        }

        #[cfg(feature = "unstable-device-path")]
        fn locate_device_path(
            &self,
            _protocol: BinaryGuid,
            _path: &crate::uefi::device_path::paths::DevicePath,
        ) -> Result<(Handle, crate::uefi::device_path::paths::DevicePathBuf), ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn interface_on_handle(&self, handle: Handle, protocol: BinaryGuid) -> Result<ProtocolPtr, ProtocolError> {
            if self.installed && self.handle_present && handle == test_handle() && protocol == self.guid {
                Ok(ProtocolPtr::from_raw(&raw const FAKE_INSTANCE as *mut core::ffi::c_void).unwrap())
            } else {
                Err(ProtocolError::NotFound)
            }
        }

        fn open_interface(
            &self,
            _handle: Handle,
            _protocol: BinaryGuid,
            _agent: Handle,
            _attributes: crate::component::service::uefi_services::protocol::OpenAttributes,
        ) -> Result<ProtocolPtr, ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn close_interface(
            &self,
            _handle: Handle,
            _protocol: BinaryGuid,
            _agent: Handle,
            _controller: Option<Handle>,
        ) -> Result<(), ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn register_agent(&self) -> Result<Handle, ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn image_handle(&self) -> Handle {
            unimplemented!("not used by Protocol<P>")
        }

        fn register_install_notify(
            &self,
            _protocol: BinaryGuid,
            _notify_tpl: Tpl,
            _callback: NotifyCallback,
        ) -> Result<NotifyRegistration, ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }

        fn cancel_install_notify(&self, _registration: NotifyRegistration) -> Result<(), ProtocolError> {
            unimplemented!("not used by Protocol<P>")
        }
    }

    #[test]
    fn test_protocol_validate_false_when_service_missing() {
        let mut storage = Storage::default();
        let mut meta = MetaData::new::<i32>();

        let id = <Protocol<FakeProtocol> as Param>::init_state(&mut storage, &mut meta).unwrap();
        assert!(!<Protocol<FakeProtocol> as Param>::validate(&id, (&storage).into()));
    }

    #[test]
    fn test_protocol_validate_false_when_protocol_not_installed() {
        let mut storage = Storage::default();
        let mut meta = MetaData::new::<i32>();

        let id = <Protocol<FakeProtocol> as Param>::init_state(&mut storage, &mut meta).unwrap();
        storage.add_service(FakeProtocolServices {
            guid: FakeProtocol::PROTOCOL_GUID,
            installed: false,
            handle_present: true,
        });

        assert!(!<Protocol<FakeProtocol> as Param>::validate(&id, (&storage).into()));
    }

    #[test]
    fn test_protocol_token_resolves_while_installed() {
        let mut storage = Storage::default();
        let mut meta = MetaData::new::<i32>();

        let id = <Protocol<FakeProtocol> as Param>::init_state(&mut storage, &mut meta).unwrap();
        storage.add_service(FakeProtocolServices {
            guid: FakeProtocol::PROTOCOL_GUID,
            installed: true,
            handle_present: true,
        });

        assert!(<Protocol<FakeProtocol> as Param>::validate(&id, (&storage).into()));
        // SAFETY: Test code - Protocol<FakeProtocol> was just validated above.
        let protocol = unsafe { <Protocol<FakeProtocol> as Param>::get_param(&id, (&storage).into()) };
        assert_eq!(
            alloc::format!("{protocol:?}"),
            alloc::format!("Protocol {{ type: \"{}::FakeProtocol\" }}", module_path!())
        );

        let token = protocol.token().unwrap();
        assert_eq!(token.handle(), test_handle());
        assert_eq!(protocol.resolve().unwrap().value, 42);
        assert_eq!(protocol.with_protocol(|p| p.value), Some(42));
    }

    #[test]
    fn test_protocol_token_not_found_when_uninstalled_after_validate() {
        let mut storage = Storage::default();
        let mut meta = MetaData::new::<i32>();

        let id = <Protocol<FakeProtocol> as Param>::init_state(&mut storage, &mut meta).unwrap();
        storage.add_service(FakeProtocolServices {
            guid: FakeProtocol::PROTOCOL_GUID,
            installed: true,
            handle_present: false,
        });

        // SAFETY: Test code - validate() is intentionally skipped to model the interface disappearing in between.
        let protocol = unsafe { <Protocol<FakeProtocol> as Param>::get_param(&id, (&storage).into()) };
        assert!(matches!(protocol.token(), Err(ProtocolError::NotFound)));
        assert!(protocol.resolve().is_none());
        assert!(protocol.with_protocol(|p| p.value).is_none());
    }

    #[test]
    fn test_protocol_resolve_none_after_uninstall() {
        let uninstalled = Service::<dyn ProtocolServices>::mock(Box::new(FakeProtocolServices {
            guid: FakeProtocol::PROTOCOL_GUID,
            installed: false,
            handle_present: true,
        }));
        let protocol = Protocol::<FakeProtocol>::mock(test_handle(), uninstalled);
        assert!(protocol.token().is_ok());
        assert!(protocol.resolve().is_none());
        assert!(protocol.clone().with_protocol(|p| p.value).is_none());
    }

    #[test]
    fn test_protocol_resolve_or_rebind_keeps_available_instance() {
        let mut protocols = MockProtocolServices::new();
        protocols
            .expect_interface_on_handle()
            .withf(|handle, guid| *handle == test_handle() && *guid == FakeProtocol::PROTOCOL_GUID)
            .times(1)
            .returning(|_, _| Ok(ProtocolPtr::from_raw((&raw const FAKE_INSTANCE).cast_mut().cast()).unwrap()));
        protocols.expect_locate_handles().never();
        let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));

        assert_eq!(protocol.resolve_or_rebind().unwrap().value, 42);
        assert_eq!(protocol.token().unwrap().handle(), test_handle());
    }

    #[test]
    fn test_protocol_resolve_or_rebind_replaces_missing_instance() {
        for missing in [ProtocolError::NotFound, ProtocolError::InvalidParameter] {
            let replacement = Handle::from_raw(0x2000_usize as *mut core::ffi::c_void).unwrap();
            let mut protocols = MockProtocolServices::new();
            protocols.expect_interface_on_handle().times(2).returning_st(move |handle, guid| {
                assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
                if handle == test_handle() {
                    Err(missing)
                } else {
                    assert_eq!(handle, replacement);
                    Ok(ProtocolPtr::from_raw((&raw const FAKE_INSTANCE).cast_mut().cast()).unwrap())
                }
            });
            protocols
                .expect_locate_handles()
                .withf(|guid| *guid == FakeProtocol::PROTOCOL_GUID)
                .times(1)
                .returning_st(move |_| Ok(alloc::vec![replacement]));
            let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));
            let clone = protocol.clone();

            assert_eq!(protocol.resolve_or_rebind().unwrap().value, 42);
            assert_eq!(protocol.token().unwrap().handle(), replacement);
            assert_eq!(clone.token().unwrap().handle(), test_handle());
        }
    }

    #[test]
    fn test_protocol_resolve_or_rebind_without_initial_token() {
        let protocols = Service::<dyn ProtocolServices>::mock(Box::new(FakeProtocolServices {
            guid: FakeProtocol::PROTOCOL_GUID,
            installed: true,
            handle_present: true,
        }));
        let mut protocol = Protocol::<FakeProtocol> { protocols, token: None };

        assert_eq!(protocol.resolve_or_rebind().unwrap().value, 42);
        assert_eq!(protocol.token().unwrap().handle(), test_handle());
    }

    #[test]
    fn test_protocol_resolve_or_rebind_propagates_lookup_error() {
        let mut protocols = MockProtocolServices::new();
        protocols.expect_interface_on_handle().times(1).returning(|_, _| Err(ProtocolError::AccessDenied));
        protocols.expect_locate_handles().never();
        let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));

        assert!(matches!(protocol.resolve_or_rebind(), Err(ProtocolError::AccessDenied)));
        assert_eq!(protocol.token().unwrap().handle(), test_handle());
    }

    #[test]
    fn test_protocol_rebuild_rediscovers_while_current_instance_available() {
        let replacement = Handle::from_raw(0x2000_usize as *mut core::ffi::c_void).unwrap();
        let mut protocols = MockProtocolServices::new();
        protocols.expect_interface_on_handle().times(2).returning_st(move |handle, guid| {
            assert!(handle == test_handle() || handle == replacement);
            assert_eq!(guid, FakeProtocol::PROTOCOL_GUID);
            Ok(ProtocolPtr::from_raw((&raw const FAKE_INSTANCE).cast_mut().cast()).unwrap())
        });
        protocols
            .expect_locate_handles()
            .withf(|guid| *guid == FakeProtocol::PROTOCOL_GUID)
            .times(1)
            .returning_st(move |_| Ok(alloc::vec![replacement]));
        let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));

        assert!(protocol.resolve().is_some());
        assert_eq!(protocol.rebuild().unwrap().value, 42);
        assert_eq!(protocol.token().unwrap().handle(), replacement);
    }

    #[test]
    fn test_protocol_rebuild_skips_disappeared_candidates() {
        let deleted = Handle::from_raw(0x2000_usize as *mut core::ffi::c_void).unwrap();
        let replacement = Handle::from_raw(0x3000_usize as *mut core::ffi::c_void).unwrap();
        let mut protocols = MockProtocolServices::new();
        protocols
            .expect_locate_handles()
            .times(1)
            .returning_st(move |_| Ok(alloc::vec![test_handle(), deleted, replacement]));
        protocols.expect_interface_on_handle().times(3).returning_st(move |handle, _| {
            if handle == test_handle() {
                Err(ProtocolError::NotFound)
            } else if handle == deleted {
                Err(ProtocolError::InvalidParameter)
            } else {
                assert_eq!(handle, replacement);
                Ok(ProtocolPtr::from_raw((&raw const FAKE_INSTANCE).cast_mut().cast()).unwrap())
            }
        });
        let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));

        assert_eq!(protocol.rebuild().unwrap().value, 42);
        assert_eq!(protocol.token().unwrap().handle(), replacement);
    }

    #[test]
    fn test_protocol_rebuild_preserves_selection_on_failure() {
        for (handles, lookup_error, expected) in [
            (Ok(Vec::new()), None, ProtocolError::NotFound),
            (Err(ProtocolError::OutOfResources), None, ProtocolError::OutOfResources),
            (Ok(alloc::vec![test_handle()]), Some(ProtocolError::NotFound), ProtocolError::NotFound),
            (Ok(alloc::vec![test_handle()]), Some(ProtocolError::Internal), ProtocolError::Internal),
        ] {
            let mut protocols = MockProtocolServices::new();
            protocols.expect_locate_handles().times(1).return_once_st(move |_| handles);
            if let Some(error) = lookup_error {
                protocols.expect_interface_on_handle().times(1).returning(move |_, _| Err(error));
            } else {
                protocols.expect_interface_on_handle().never();
            }
            let mut protocol = Protocol::<FakeProtocol>::mock(test_handle(), Service::mock(Box::new(protocols)));

            assert!(matches!(protocol.rebuild(), Err(error) if error == expected));
            assert_eq!(protocol.token().unwrap().handle(), test_handle());
        }
    }

    #[test]
    fn test_option_protocol_returns_none_when_not_installed() {
        let mut storage = Storage::default();
        let mut meta = MetaData::new::<i32>();

        let id = <Option<Protocol<FakeProtocol>> as Param>::init_state(&mut storage, &mut meta).unwrap();
        // SAFETY: Option<P> validate() is always true. get_param() re-checks P internally.
        let protocol = unsafe { <Option<Protocol<FakeProtocol>> as Param>::get_param(&id, (&storage).into()) };
        assert!(protocol.is_none());
    }
}
