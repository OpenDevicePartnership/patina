//! Task priority level (TPL) services for Patina components.
//!
//! [`TplServices`] exposes the UEFI `RaiseTPL`/`RestoreTPL` boot services. It offers two styles of
//! use:
//!
//! - **Ergonomic (recommended):** [`TplServices::raise`] returns a [`TplGuard`] that
//!   restores the previous TPL when dropped, and [`TplServices::with_raised_tpl`] runs a closure
//!   at a raised TPL.
//! - **Manual:** [`TplServices::raise_tpl`] returns an opaque [`PreviousTpl`] token that is passed
//!   back to [`TplServices::restore_tpl`], for cases where the raise and restore cannot be scoped
//!   to a single lexical block.
//!
//! Raising to a level below the current TPL, or restoring to a level above the current TPL, is a
//! programming error.
//!
//! [`Service<TplServices>`](crate::component::service::Service) also implements [`TplController`],
//! so it can be used directly as the controller for a [`TplMutex`](crate::uefi::tpl_mutex::TplMutex) in
//! place of a [`BootServices`](crate::uefi::boot_services::BootServices) implementation.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::{boxed::Box, sync::Arc};

use crate::{
    component::service::{IntoService, Service},
    standard::efi,
    uefi::{boot_services::tpl::Tpl as BootServicesTpl, tpl_mutex::TplController},
};

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// A task priority level, used to serialize access to shared state in the UEFI event model.
///
/// Variants are declared in ascending priority order, so derived [`PartialOrd`]/[`Ord`] compare
/// TPLs by priority (e.g. `Tpl::Notify > Tpl::Callback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tpl {
    /// The lowest priority level, used for normal execution (`TPL_APPLICATION`).
    Application,
    /// The priority level for most notification callbacks (`TPL_CALLBACK`).
    Callback,
    /// The priority level for notifications that must not be interrupted by other callbacks
    /// (`TPL_NOTIFY`).
    Notify,
    /// The highest priority level. Disables interrupts for the duration (`TPL_HIGH_LEVEL`).
    HighLevel,
}

/// An opaque token representing the TPL that was active before a raise.
///
/// It is produced by [`TplServices::raise_tpl`] and consumed by [`TplServices::restore_tpl`]. It
/// captures the exact previous level (including intermediate levels), so restoring is always
/// faithful.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviousTpl(usize);

impl PreviousTpl {
    /// Wraps a raw TPL value produced by the service implementation.
    ///
    /// This is intended for use by service implementations, not component authors.
    #[doc(hidden)]
    pub fn from_raw(tpl: usize) -> Self {
        Self(tpl)
    }

    /// Returns the raw TPL value for use by the service implementation.
    ///
    /// This is intended for use by service implementations, not component authors.
    #[doc(hidden)]
    pub fn as_raw(&self) -> usize {
        self.0
    }
}

/// Task Priority Level (TPL) Services.
///
/// This service is implemented by the Patina DXE Core. Components consume it by adding a
/// [`Service<TplServices>`](crate::component::service::Service) parameter to their entry point.
///
/// Most components should prefer [`Self::raise`] and [`Self::with_raised_tpl`] over calling
/// [`Self::raise_tpl`]/[`Self::restore_tpl`] directly.
///
/// # Examples
///
/// ```rust,no_run
/// use patina::component::service::{Service, uefi_services::tpl::{TplServices, Tpl}};
/// use patina::error::Result;
///
/// fn entry_point(tpl: Service<TplServices>) -> Result<()> {
///     // Scoped raise via a guard.
///     {
///         let _guard = tpl.raise(Tpl::Notify);
///         // ... critical section runs at TPL_NOTIFY ...
///     } // previous TPL restored here
///
///     // Or run a closure at a raised TPL.
///     let value = tpl.with_raised_tpl(Tpl::Notify, || 42);
///     assert_eq!(value, 42);
///     Ok(())
/// }
/// ```
#[derive(Clone, IntoService)]
#[service(TplServices)]
pub struct TplServices {
    backend: Arc<dyn TplServicesBackend>,
}

impl TplServices {
    /// Creates the service from a [`TplServicesBackend`].
    ///
    /// This is intended for the code that produces the service, not for component authors.
    #[doc(hidden)]
    pub fn new(backend: impl TplServicesBackend + 'static) -> Self {
        Self { backend: Arc::new(backend) }
    }

    /// Creates the service from a shared [`TplServicesBackend`], so the producer can keep using its own handle.
    #[doc(hidden)]
    pub fn from_shared(backend: Arc<dyn TplServicesBackend>) -> Self {
        Self { backend }
    }

    /// Creates a [`Service`] backed by `backend` for use in tests.
    ///
    /// See [`Service::mock`].
    pub fn mock(backend: impl TplServicesBackend + 'static) -> Service<Self> {
        Service::mock(Box::new(Self::new(backend)))
    }

    /// Raises the task priority level to `tpl`, returning a token for the previous level.
    ///
    /// The returned [`PreviousTpl`] must be passed to [`Self::restore_tpl`] to restore the prior
    /// level. Prefer [`Self::raise`] or [`Self::with_raised_tpl`], which handle the restore automatically.
    ///
    /// # Panics
    ///
    /// Panics if `tpl` is below the current TPL, matching the UEFI specification.
    pub fn raise_tpl(&self, tpl: Tpl) -> PreviousTpl {
        self.backend.raise_tpl(tpl)
    }

    /// Restores the task priority level to a previously raised level.
    ///
    /// # Panics
    ///
    /// Panics if `previous` is above the current TPL, matching the UEFI specification.
    pub fn restore_tpl(&self, previous: PreviousTpl) {
        self.backend.restore_tpl(previous);
    }

    /// Raises the TPL to `tpl` and returns a [`TplGuard`] that restores it when dropped.
    pub fn raise(&self, tpl: Tpl) -> TplGuard<'_> {
        let previous = self.raise_tpl(tpl);
        TplGuard { services: self, previous }
    }

    /// Runs `f` with the TPL raised to `tpl`, restoring the previous level afterward.
    pub fn with_raised_tpl<R>(&self, tpl: Tpl, f: impl FnOnce() -> R) -> R {
        let _guard = self.raise(tpl);
        f()
    }
}

/// An implementation of [`TplServices`].
///
/// This trait is implemented by the code that produces the service, such as the Patina DXE Core, and by test
/// mocks. Components do not call it. They use [`TplServices`].
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait TplServicesBackend: Send + Sync {
    /// Raises the task priority level to `tpl`, returning a token for the previous level.
    ///
    /// # Panics
    ///
    /// Panics if `tpl` is below the current TPL, matching the UEFI specification.
    fn raise_tpl(&self, tpl: Tpl) -> PreviousTpl;

    /// Restores the task priority level to a previously raised level.
    ///
    /// # Panics
    ///
    /// Panics if `previous` is above the current TPL, matching the UEFI specification.
    fn restore_tpl(&self, previous: PreviousTpl);
}

/// A guard that restores the previous task priority level when dropped.
///
/// Created by [`TplServices::raise`]. While the guard is alive the TPL remains raised. When it
/// is dropped (for example at the end of a block) the previous level is restored.
#[must_use = "the TPL is restored when the guard is dropped, so bind it to a variable to keep the TPL raised"]
pub struct TplGuard<'a> {
    services: &'a TplServices,
    previous: PreviousTpl,
}

impl Drop for TplGuard<'_> {
    fn drop(&mut self) {
        self.services.restore_tpl(self.previous);
    }
}
impl TryFrom<BootServicesTpl> for Tpl {
    type Error = BootServicesTpl;

    /// Converts a raw TPL value to the [`Tpl`] enum used by [`TplServices`].
    ///
    /// # Errors
    ///
    /// Returns `Err(tpl)` if `tpl` does not match one of the TPL levels defined by the UEFI
    /// specification.
    fn try_from(tpl: BootServicesTpl) -> Result<Self, Self::Error> {
        let raw: usize = tpl.into();
        match raw {
            efi::TPL_APPLICATION => Ok(Self::Application),
            efi::TPL_CALLBACK => Ok(Self::Callback),
            efi::TPL_NOTIFY => Ok(Self::Notify),
            efi::TPL_HIGH_LEVEL => Ok(Self::HighLevel),
            _ => Err(tpl),
        }
    }
}

/// Lets [`Service<TplServices>`] back a [`TplMutex`](crate::uefi::tpl_mutex::TplMutex) directly, so
/// `TplMutex` state does not need a [`BootServices`](crate::uefi::boot_services::BootServices) implementation.
/// `PreviousTpl` and the boot services `Tpl` both just wrap the raw TPL value, so the conversion is straightforward.
///
impl TplController for Service<TplServices> {
    fn checked_tpl_raise(&self, tpl: BootServicesTpl) -> Result<BootServicesTpl, ()> {
        let requested = Tpl::try_from(tpl);
        debug_assert!(requested.is_ok(), "Cannot raise TPL to an unsupported level");
        let previous = TplServices::raise_tpl(self, requested.map_err(|_| ())?);
        Ok(BootServicesTpl::from(previous.as_raw()))
    }

    fn restore_tpl(&self, tpl: BootServicesTpl) {
        TplServices::restore_tpl(self, PreviousTpl::from_raw(tpl.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn test_tpl_services_previous_previous_raw_is_correct() {
        let previous = PreviousTpl::from_raw(16);
        assert_eq!(previous.as_raw(), 16);
    }

    #[test]
    fn test_tpl_controller_bridge_try_from_converts_all_levels() {
        assert_eq!(Tpl::try_from(BootServicesTpl::APPLICATION), Ok(Tpl::Application));
        assert_eq!(Tpl::try_from(BootServicesTpl::CALLBACK), Ok(Tpl::Callback));
        assert_eq!(Tpl::try_from(BootServicesTpl::NOTIFY), Ok(Tpl::Notify));
        assert_eq!(Tpl::try_from(BootServicesTpl(efi::TPL_HIGH_LEVEL)), Ok(Tpl::HighLevel));
    }

    #[test]
    fn test_tpl_controller_bridge_try_from_rejects_unknown_value() {
        let invalid = BootServicesTpl(usize::MAX);
        assert_eq!(Tpl::try_from(invalid), Err(invalid));
    }

    #[test]
    #[allow(deprecated)]
    #[should_panic]
    fn test_tpl_controller_bridge_deprecated_raise_tpl_rejects_unknown_value() {
        let service = TplServices::mock(MockTplServicesBackend::new());
        TplController::raise_tpl(&service, BootServicesTpl(usize::MAX));
    }

    #[test]
    fn test_tpl_controller_bridge_checked_tpl_raise_rejects_unknown_value() {
        let service = TplServices::mock(MockTplServicesBackend::new());
        #[cfg(debug_assertions)]
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                TplController::checked_tpl_raise(&service, BootServicesTpl(usize::MAX))
            }))
            .is_err()
        );
        #[cfg(not(debug_assertions))]
        assert_eq!(TplController::checked_tpl_raise(&service, BootServicesTpl(usize::MAX)), Err(()));
    }

    #[test]
    fn test_tpl_controller_bridge_checked_tpl_raise_converts_and_delegates() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl().times(1).returning(|tpl| {
            assert_eq!(tpl, Tpl::Notify);
            PreviousTpl::from_raw(efi::TPL_APPLICATION)
        });
        let service = TplServices::mock(mock);

        assert_eq!(
            TplController::checked_tpl_raise(&service, BootServicesTpl::NOTIFY),
            Ok(BootServicesTpl::APPLICATION)
        );
    }

    #[test]
    #[allow(deprecated)]
    fn test_tpl_controller_bridge_deprecated_raise_tpl_converts_and_delegates() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl().times(1).returning(|tpl| {
            assert_eq!(tpl, Tpl::Notify);
            PreviousTpl::from_raw(efi::TPL_APPLICATION)
        });
        let service = TplServices::mock(mock);

        let previous = TplController::raise_tpl(&service, BootServicesTpl::NOTIFY);

        assert_eq!(previous, BootServicesTpl::APPLICATION);
    }

    #[test]
    fn test_tpl_controller_bridge_restore_tpl_converts_and_delegates() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_restore_tpl().times(1).returning(|previous| {
            assert_eq!(previous.as_raw(), efi::TPL_NOTIFY);
        });
        let service = TplServices::mock(mock);

        TplController::restore_tpl(&service, BootServicesTpl::NOTIFY);
    }

    #[test]
    fn test_tpl_services_manual_raise_restore() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl().times(1).returning(|tpl| {
            assert_eq!(tpl, Tpl::Notify);
            PreviousTpl::from_raw(4)
        });
        mock.expect_restore_tpl().times(1).returning(|previous| {
            assert_eq!(previous.as_raw(), 4);
        });
        let service = TplServices::new(mock);

        let previous = service.raise_tpl(Tpl::Notify);
        service.restore_tpl(previous);
    }

    #[test]
    fn test_tpl_services_guard_restores_on_drop() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl().times(1).returning(|_| PreviousTpl::from_raw(8));
        mock.expect_restore_tpl().times(1).returning(|previous| {
            assert_eq!(previous.as_raw(), 8);
        });
        let service = TplServices::new(mock);

        {
            let _guard = service.raise(Tpl::HighLevel);
            // Guard is alive here. Restore has not been called yet.
        }
        // Guard dropped. Restore has now been called (verified by mock expectations).
    }

    #[test]
    fn test_tpl_services_with_raised_tpl_runs_closure() {
        let mut mock = MockTplServicesBackend::new();
        mock.expect_raise_tpl().times(1).returning(|_| PreviousTpl::from_raw(8));
        mock.expect_restore_tpl().times(1).returning(|_| {});
        let service = TplServices::new(mock);

        let ran = Cell::new(false);
        let result = service.with_raised_tpl(Tpl::Callback, || {
            ran.set(true);
            123
        });
        assert!(ran.get());
        assert_eq!(result, 123);
    }
}
