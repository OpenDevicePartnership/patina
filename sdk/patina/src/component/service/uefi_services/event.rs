//! Event services for Patina components.
//!
//! [`EventServices`] exposes UEFI event operations as a Rust service. Notification callbacks are
//! supplied as Rust closures rather than C function pointers with an opaque context argument, and
//! events are represented by the opaque [`Event`] handle rather than a raw pointer.
//!
//! ## Ownership Model
//!
//! APIs are split into "caller-managed" and "self-managed" functions where the closure is responsible
//! for managing the event in "self-managed" mode.
//!
//! ### Caller-Managed
//!
//! The goal is to constrain an event to a single owner at a time. [`EventServices::on_event`]/
//! [`EventServices::on_event_group`] return the [`Event`] to the caller, who is responsible for
//! signaling, checking, and closing it. Their callback does not receive it.
//!
//! ### Self-Managed
//!
//! [`EventServices::on_event_group_self_managed`] hands an [`EventContext`] to the callback and
//! returns nothing to the caller, for groups that are always signaled by something other than the
//! code that registered the listener (for example, BDS/platform code signaling
//! [`crate::pi::event::END_OF_DXE_EVENT_GROUP_GUID`]), the callback can then close its own event
//! once its job is done, with nobody else left holding a copy. There is intentionally not a
//! non-group self-managed function, since if the caller receives nothing in return and the callback
//! doesn't signal itself, nothing could signal it.
//!
//! ### Wait Events
//!
//! For [`EventServices::on_wait_event`], the caller and the callback need the event. A wait
//! callback runs because something else checked or waited on the event while it was not yet signaled,
//! and it is the callback's job to decide whether to call [`EventServices::signal_event`] on its
//! event. The caller still owns the event, to publish it and to close it once it is no longer needed.
//!
//! It is safe for an event to be closed from within its own callback (or an ancestor's, if closed from a nested
//! notification).
//!
//! Timer events are handled separately by [`TimerEventServices`](super::timer_event::TimerEventServices),
//! since arming a timer depends on the Timer Architectural Protocol.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::{boxed::Box, sync::Arc};
use core::ffi::c_void;
use core::ptr::NonNull;

use crate::base::error::EfiError;
use crate::base::guid::BinaryGuid;
use crate::component::service::{IntoService, Service};

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// A notification callback invoked when an event is signaled.
///
/// The callback is supplied to [`EventServicesBackend::create_event`],
/// [`EventServicesBackend::create_event_for_group`], and
/// [`TimerEventServicesBackend::create_timer_event`](super::timer_event::TimerEventServicesBackend::create_timer_event),
/// and is owned by the event until the event is closed. It is passed the [`Event`] that fired,
/// which can be used to signal, check, or close the event from within its own callback.
pub type EventNotifyCallback = Box<dyn FnMut(Event) + 'static>;

/// An opaque handle to a created event.
///
/// A handle is returned by [`EventServices::on_event`] and
/// [`TimerEventServices::on_timer_event`](super::timer_event::TimerEventServices::on_timer_event)
/// and is passed back to the other service methods to refer to the event. The handle is a
/// copyable token; it does not own the event, and the event must be released with
/// [`EventServices::close_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event(NonNull<c_void>);

impl Event {
    /// Wraps a raw event handle produced by the service implementation.
    ///
    /// This is intended for use by service implementations, not component authors.
    #[doc(hidden)]
    pub fn from_raw(handle: *mut c_void) -> Option<Self> {
        NonNull::new(handle).map(Self)
    }

    /// Returns the raw event handle for use by the service implementation.
    ///
    /// This is intended for use by service implementations, not component authors.
    #[doc(hidden)]
    pub fn as_raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

/// The task priority level (TPL) at which an event's notification runs.
pub use super::tpl::Tpl;

/// Errors that can occur when using [`EventServices`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum EventError {
    /// A provided parameter (such as an unknown event handle) was invalid.
    InvalidParameter,
    /// The requested resource was not found.
    NotFound,
    /// An unexpected internal error occurred.
    Internal,
}

impl From<EventError> for EfiError {
    fn from(value: EventError) -> Self {
        match value {
            EventError::InvalidParameter => EfiError::InvalidParameter,
            EventError::NotFound => EfiError::NotFound,
            EventError::Internal => EfiError::Unsupported,
        }
    }
}

impl From<EfiError> for EventError {
    fn from(value: EfiError) -> Self {
        match value {
            EfiError::InvalidParameter => EventError::InvalidParameter,
            EfiError::NotFound => EventError::NotFound,
            _ => EventError::Internal,
        }
    }
}

/// An implementation of [`EventServices`].
///
/// This trait is object-safe and its creation methods take a pre-boxed [`EventNotifyCallback`]. It is
/// implemented by the code that produces the service, such as the Patina DXE Core, and by test mocks.
/// Components do not call it. They use [`EventServices`].
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait EventServicesBackend: Send + Sync {
    /// Creates an event with a notification callback that runs when the event is signaled.
    ///
    /// The `callback` is invoked at `notify_tpl` each time the event is signaled. The callback is
    /// owned by the event and is dropped when the event is closed with [`Self::close_event`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    fn create_event(&self, notify_tpl: Tpl, callback: EventNotifyCallback) -> Result<Event, EventError>;

    /// Creates an event with a notification callback that runs whenever `group` is signaled.
    ///
    /// The `callback` runs at `notify_tpl` when any event that is a member of `group` (including
    /// this one) is signaled. For example, [`crate::pi::event::END_OF_DXE_EVENT_GROUP_GUID`]. This
    /// lets a component defer work until an event group fires, without taking a dispatch
    /// dependency on whatever signals it. The callback is owned by the event and is dropped when
    /// the event is closed with [`Self::close_event`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    fn create_event_for_group(
        &self,
        group: BinaryGuid,
        notify_tpl: Tpl,
        callback: EventNotifyCallback,
    ) -> Result<Event, EventError>;

    /// Creates a wait-type event with a notification callback that decides whether to signal it.
    ///
    /// The callback runs because something else called [`Self::check_event`] on it while it was not
    /// yet signaled. The callback often checks some external condition(s) and calls [`Self::signal_event`]
    /// on the event it is given if that condition is now met. The producer remains responsible for
    /// closing the event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    fn create_wait_event(&self, notify_tpl: Tpl, callback: EventNotifyCallback) -> Result<Event, EventError>;

    /// Signals an event, queuing its notification callback for dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid event.
    fn signal_event(&self, event: Event) -> Result<(), EventError>;

    /// Signals every event that is a member of `group`, including events this component created
    /// with [`Self::create_event_for_group`].
    ///
    /// # Errors
    ///
    /// This cannot currently fail. It returns `Result` for consistency with the rest of this trait.
    fn signal_group(&self, group: BinaryGuid) -> Result<(), EventError>;

    /// Checks whether an event is in the signaled state, clearing it if so.
    ///
    /// Returns `true` if the event was signaled. The event must not be a notify-signal event. For
    /// example, a timer event to be polled here must be created with
    /// [`TimerEventServices::create_timer_event_no_notify`](super::timer_event::TimerEventServices::create_timer_event_no_notify),
    /// not [`TimerEventServices::on_timer_event`](super::timer_event::TimerEventServices::on_timer_event).
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid non-signal event.
    fn check_event(&self, event: Event) -> Result<bool, EventError>;

    /// Closes an event, releasing it and dropping its notification callback.
    ///
    /// It is safe to call this from within the event's own notification callback (or an
    /// ancestor's, if closed from a nested notification). Once an event is closed,
    /// whether from within its own callback or by the code that created it, any further
    /// operation on it returns [`EventError::InvalidParameter`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid event.
    fn close_event(&self, event: Event) -> Result<(), EventError>;
}

/// Event services.
///
/// This service is implemented by the Patina DXE Core. Components consume it by adding a
/// [`Service<EventServices>`](crate::component::service::Service) parameter to their entry point.
///
/// Callbacks are plain closures that this service boxes internally, so callers never write `Box::new` themselves.
///
/// # Examples
///
/// A callback registered on an event. The caller owns the returned [`Event`] and is
/// responsible for signaling, checking, and closing it; the callback does not receive it:
///
/// ```rust,no_run
/// use patina::component::service::{Service, uefi_services::event::{EventServices, Tpl}};
/// use patina::error::Result;
///
/// fn entry_point(events: Service<EventServices>) -> Result<()> {
///     let _event = events.on_event(Tpl::Callback, || {
///         log::info!("signaled");
///     })?;
///     Ok(())
/// }
/// ```
///
/// A group listener that closes its own event once it has run. Nothing is returned to the
/// caller, since the callback is the event's only owner:
///
/// ```rust,no_run
/// use patina::component::service::{Service, uefi_services::event::{EventServices, Tpl}};
/// use patina::error::Result;
/// use patina::pi::event::END_OF_DXE_EVENT_GROUP_GUID;
///
/// fn entry_point(events: Service<EventServices>) -> Result<()> {
///     events.on_event_group_self_managed(END_OF_DXE_EVENT_GROUP_GUID, Tpl::Callback, |context| {
///         log::info!("signaled once");
///         context.close().expect("failed to close event");
///     })?;
///     Ok(())
/// }
/// ```
#[derive(Clone, IntoService)]
#[service(EventServices)]
pub struct EventServices {
    backend: Arc<dyn EventServicesBackend>,
}

/// The event a self-managed callback is running for.
///
/// Passed to the callback of [`EventServices::on_event_group_self_managed`]. It is not `Copy` or `Clone`, and
/// [`Self::close`] consumes it, so a callback cannot close the same invocation's event twice.
#[must_use = "the event stays registered until it is closed with `close`"]
pub struct EventContext {
    services: EventServices,
    event: Event,
}

impl EventContext {
    /// Creates a context for `event`.
    ///
    /// This is intended for [`EventServices`] and [`TimerEventServices`](super::timer_event::TimerEventServices), not
    /// component authors.
    #[doc(hidden)]
    pub fn new(services: EventServices, event: Event) -> Self {
        Self { services, event }
    }

    /// Returns the event that fired.
    pub fn event(&self) -> Event {
        self.event
    }

    /// Signals the event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event is not a valid event.
    pub fn signal(&self) -> Result<(), EventError> {
        self.services.signal_event(self.event)
    }

    /// Closes the event, dropping the notification callback that is running.
    ///
    /// It is safe to call this from within the callback.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event is not a valid event.
    pub fn close(self) -> Result<(), EventError> {
        self.services.close_event(self.event)
    }
}

impl core::fmt::Debug for EventContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventContext").field("event", &self.event).finish_non_exhaustive()
    }
}

impl EventServices {
    /// Creates the service from a [`EventServicesBackend`].
    ///
    /// This is intended for the code that produces the service, not for component authors.
    #[doc(hidden)]
    pub fn new(backend: impl EventServicesBackend + 'static) -> Self {
        Self { backend: Arc::new(backend) }
    }

    /// Creates the service from a shared [`EventServicesBackend`], so the producer can keep using its own handle.
    #[doc(hidden)]
    pub fn from_shared(backend: Arc<dyn EventServicesBackend>) -> Self {
        Self { backend }
    }

    /// Creates a [`Service`] backed by `backend` for use in tests.
    ///
    /// See [`Service::mock`].
    pub fn mock(backend: impl EventServicesBackend + 'static) -> Service<Self> {
        Service::mock(Box::new(Self::new(backend)))
    }

    /// Signals an event, queuing its notification callback for dispatch.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid event.
    pub fn signal_event(&self, event: Event) -> Result<(), EventError> {
        self.backend.signal_event(event)
    }

    /// Signals every event that is a member of `group`, including events this component created
    /// with [`Self::on_event_group`].
    ///
    /// # Errors
    ///
    /// This cannot currently fail. It returns `Result` for consistency with the rest of this service.
    pub fn signal_group(&self, group: BinaryGuid) -> Result<(), EventError> {
        self.backend.signal_group(group)
    }

    /// Checks whether an event is in the signaled state, clearing it if so.
    ///
    /// Returns `true` if the event was signaled. The event must not be a notify-signal event. For
    /// example, a timer event to be polled here must be created with
    /// [`TimerEventServices::create_timer_event_no_notify`](super::timer_event::TimerEventServices::create_timer_event_no_notify),
    /// not [`TimerEventServices::on_timer_event`](super::timer_event::TimerEventServices::on_timer_event).
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid non-signal event.
    pub fn check_event(&self, event: Event) -> Result<bool, EventError> {
        self.backend.check_event(event)
    }

    /// Closes an event, releasing it and dropping its notification callback.
    ///
    /// It is safe to call this from within the event's own notification callback (or an
    /// ancestor's, if closed from a nested notification). Once an event is closed,
    /// whether from within its own callback or by the code that created it, any further
    /// operation on it returns [`EventError::InvalidParameter`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid event.
    pub fn close_event(&self, event: Event) -> Result<(), EventError> {
        self.backend.close_event(event)
    }

    /// Creates an event with a notification callback that runs when the event is signaled.
    ///
    /// The callback does not receive the event. The caller owns the returned [`Event`] and is
    /// responsible for signaling, checking, and closing it. The callback is dropped when the event is closed.
    /// Use [`Self::on_event_group_self_managed`] instead if the callback itself needs to act on its own event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so it should be kept and eventually closed"]
    pub fn on_event(&self, notify_tpl: Tpl, mut callback: impl FnMut() + 'static) -> Result<Event, EventError> {
        self.backend.create_event(notify_tpl, Box::new(move |_event| callback()))
    }

    /// Creates an event with a notification callback that runs whenever `group` is signaled.
    ///
    /// The callback does not receive the event. The caller owns the returned [`Event`] and is
    /// responsible for signaling, checking, and closing it. The callback runs at `notify_tpl` when any event that
    /// is a member of `group` (including this one) is signaled. For example,
    /// [`crate::pi::event::END_OF_DXE_EVENT_GROUP_GUID`]. This lets a component defer work until an event group
    /// fires, without taking a dispatch dependency on whatever signals it. Use
    /// [`Self::on_event_group_self_managed`] if the callback itself needs to act on its own event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so it should be kept and eventually closed"]
    pub fn on_event_group(
        &self,
        group: BinaryGuid,
        notify_tpl: Tpl,
        mut callback: impl FnMut() + 'static,
    ) -> Result<Event, EventError> {
        self.backend.create_event_for_group(group, notify_tpl, Box::new(move |_event| callback()))
    }

    /// Creates an event with a notification callback that runs whenever `group` is signaled,
    /// giving the callback an [`EventContext`] for its own event instead of returning the event to the caller.
    ///
    /// Nothing is returned on success. The callback is the event's only owner, so there is
    /// nothing left for the caller to signal, check, or close. This is for a listener that only
    /// needs to act from within its own notification. For example, closing itself once it
    /// has done its job, for a group signaled by external (BDS/platform) code.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    pub fn on_event_group_self_managed(
        &self,
        group: BinaryGuid,
        notify_tpl: Tpl,
        mut callback: impl FnMut(EventContext) + 'static,
    ) -> Result<(), EventError> {
        let services = self.clone();
        self.backend
            .create_event_for_group(
                group,
                notify_tpl,
                Box::new(move |event| callback(EventContext::new(services.clone(), event))),
            )
            .map(|_event| ())
    }

    /// Creates a wait-type event with a notification callback that decides whether to signal it.
    ///
    /// The callback runs because something else called [`Self::check_event`] on it while it was not
    /// yet signaled. The callback receives the event so it can signal it when its condition is met. The caller also
    /// receives the event, to publish it (for example as a protocol field) and to close it once it is no longer
    /// needed.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so keep it to publish and close it later"]
    pub fn on_wait_event(&self, notify_tpl: Tpl, callback: impl FnMut(Event) + 'static) -> Result<Event, EventError> {
        self.backend.create_wait_event(notify_tpl, Box::new(callback))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_event() -> Event {
        Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()
    }

    #[test]
    fn test_event_services_error_to_efi() {
        assert_eq!(EfiError::from(EventError::InvalidParameter), EfiError::InvalidParameter);
        assert_eq!(EfiError::from(EventError::NotFound), EfiError::NotFound);
        assert_eq!(EfiError::from(EventError::Internal), EfiError::Unsupported);
    }

    #[test]
    fn test_event_services_error_from_efi() {
        assert_eq!(EventError::from(EfiError::InvalidParameter), EventError::InvalidParameter);
        assert_eq!(EventError::from(EfiError::NotFound), EventError::NotFound);
        assert_eq!(EventError::from(EfiError::DeviceError), EventError::Internal);
    }

    #[test]
    fn test_event_services_handle_dummy() {
        assert!(Event::from_raw(core::ptr::null_mut()).is_none());
        let event = dummy_event();
        assert_eq!(event.as_raw(), NonNull::<c_void>::dangling().as_ptr());
    }

    #[test]
    fn test_event_services_mock_event_group_flow() {
        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_event_for_group()
            .times(1)
            .returning(|_, _, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        mock.expect_close_event().times(1).returning(|_| Ok(()));
        let events = EventServices::new(mock);

        let event = events.on_event_group(BinaryGuid::ZERO, Tpl::Callback, || {}).unwrap();
        assert!(events.close_event(event).is_ok());
    }

    #[test]
    fn test_event_services_mock_wait_event_flow() {
        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_wait_event()
            .times(1)
            .returning(|_, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        mock.expect_close_event().times(1).returning(|_| Ok(()));
        let events = EventServices::new(mock);

        let event = events.on_wait_event(Tpl::Notify, |_event| {}).unwrap();
        assert!(events.close_event(event).is_ok());
    }

    #[test]
    fn test_event_services_forwards_signal_and_check() {
        let mut mock = MockEventServicesBackend::new();
        mock.expect_signal_event().times(1).returning(|event| {
            assert_eq!(event, dummy_event());
            Ok(())
        });
        mock.expect_signal_group().times(1).returning(|group| {
            assert_eq!(group, BinaryGuid::ZERO);
            Ok(())
        });
        mock.expect_check_event().times(1).returning(|_| Ok(true));
        let events = EventServices::from_shared(Arc::new(mock));

        assert_eq!(events.signal_event(dummy_event()), Ok(()));
        assert_eq!(events.signal_group(BinaryGuid::ZERO), Ok(()));
        assert_eq!(events.check_event(dummy_event()), Ok(true));
    }

    #[test]
    fn test_event_services_on_event() {
        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_event()
            .times(1)
            .returning(|_, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        let events = EventServices::new(mock);

        assert!(events.on_event(Tpl::Callback, || {}).is_ok());
    }

    #[test]
    fn test_event_services_on_event_ignores_its_own_event() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_event().times(1).returning(|_, mut callback| {
            callback(dummy_event());
            Ok(dummy_event())
        });
        let events = EventServices::new(mock);

        let ran: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let ran_in_callback = ran.clone();
        assert!(events.on_event(Tpl::Callback, move || ran_in_callback.set(true)).is_ok());
        assert!(ran.get());
    }

    #[test]
    fn test_event_services_on_event_group() {
        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_event_for_group()
            .times(1)
            .returning(|_, _, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        let events = EventServices::new(mock);

        assert!(events.on_event_group(BinaryGuid::ZERO, Tpl::Callback, || {}).is_ok());
    }

    #[test]
    fn test_event_services_on_event_group_self_managed_closes_its_own_event() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_event_for_group().times(1).returning(|_, _, mut callback| {
            callback(dummy_event());
            Ok(dummy_event())
        });
        mock.expect_signal_event().times(1).returning(|_| Ok(()));
        mock.expect_close_event().times(1).returning(|event| {
            assert_eq!(event, dummy_event());
            Ok(())
        });
        let events = EventServices::new(mock);

        let received: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
        let received_in_callback = received.clone();
        let result = events.on_event_group_self_managed(BinaryGuid::ZERO, Tpl::Callback, move |context| {
            received_in_callback.set(Some(context.event()));
            assert_eq!(context.signal(), Ok(()));
            assert_eq!(context.close(), Ok(()));
        });

        assert_eq!(result, Ok(()));
        assert_eq!(received.get(), Some(dummy_event()));
    }

    #[test]
    fn test_event_context_debug_shows_event() {
        let events = EventServices::new(MockEventServicesBackend::new());
        let context = EventContext::new(events, dummy_event());
        assert!(alloc::format!("{context:?}").contains("EventContext"));
    }

    #[test]
    fn test_event_services_on_wait_event_shares_the_event_with_both_sides() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let mut mock = MockEventServicesBackend::new();
        mock.expect_create_wait_event().times(1).returning(|_, mut callback| {
            callback(dummy_event());
            Ok(dummy_event())
        });
        let events = EventServices::new(mock);

        let received: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
        let received_in_callback = received.clone();
        let event = events.on_wait_event(Tpl::Notify, move |event| received_in_callback.set(Some(event))).unwrap();

        assert_eq!(event, dummy_event());
        assert_eq!(received.get(), Some(dummy_event()));
    }

    #[test]
    fn test_event_notify_callback_receives_its_own_event() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let event = dummy_event();
        let received: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
        let received_in_callback = received.clone();
        let mut callback: EventNotifyCallback = Box::new(move |e| received_in_callback.set(Some(e)));

        callback(event);

        assert_eq!(received.get(), Some(event));
    }
}
