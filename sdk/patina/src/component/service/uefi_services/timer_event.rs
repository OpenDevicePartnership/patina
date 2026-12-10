//! Timer event services for Patina components.
//!
//! [`TimerEventServices`] exposes UEFI timer-event operations, creating and arming a timer event,
//! as a safe, idiomatic Rust service. It is split out from [`EventServices`](super::event::EventServices)
//! because arming a timer depends on the Timer Architectural Protocol, so a component depending on
//! this service is not dispatched until the protocol is available and timers can actually fire.
//!
//! A timer event either runs a closure via [`TimerEventServices::on_timer_event`], or is polled
//! with [`EventServices::check_event`](super::event::EventServices::check_event) after being created
//! with [`TimerEventServices::create_timer_event_no_notify`], which has no notification callback.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::{boxed::Box, sync::Arc};
use core::time::Duration;

use super::event::{Event, EventError, EventNotifyCallback};
pub use super::tpl::Tpl;
use crate::component::service::{IntoService, Service};

#[cfg(any(test, feature = "mockall"))]
use mockall::automock;

/// Describes how a timer configured with [`TimerEventServices::set_timer`] should fire.
///
/// The duration can be expressed in any unit supported by [`core::time::Duration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerType {
    /// Cancels a previously configured timer.
    Cancel,
    /// Fires the timer once, `Duration` from now.
    Relative(Duration),
    /// Fires the timer repeatedly, every `Duration`.
    Periodic(Duration),
}

/// Timer event services.
///
/// This service is implemented by the Patina DXE Core. Components consume it by adding a
/// [`Service<TimerEventServices>`](crate::component::service::Service) parameter to their
/// entry point. The DXE Core only registers this service once the Timer Architectural Protocol is
/// installed, so a component depending on it is not dispatched until `set_timer` can actually
/// succeed.
///
/// Callbacks are closures that this service boxes internally, so callers don't need to write `Box::new`
/// themselves.
///
/// # Examples
///
/// ```rust,no_run
/// use core::time::Duration;
/// use patina::component::service::{Service, uefi_services::timer_event::{TimerEventServices, Tpl, TimerType}};
/// use patina::error::Result;
///
/// fn entry_point(events: Service<TimerEventServices>) -> Result<()> {
///     let event = events.on_timer_event(Tpl::Callback, || {
///         log::info!("tick");
///     })?;
///     events.set_timer(event, TimerType::Periodic(Duration::from_secs(1)))?;
///     Ok(())
/// }
/// ```
///
/// A one-shot timer that closes its own event once it fires. Nothing is returned to the caller,
/// since a relative timer does not fire again and the callback is the event's only owner:
///
/// ```rust,no_run
/// use core::time::Duration;
/// use patina::component::service::{Service, uefi_services::timer_event::{TimerEventServices, Tpl, TimerType}};
/// use patina::error::Result;
///
/// fn entry_point(timer_events: Service<TimerEventServices>) -> Result<()> {
///     timer_events.on_timer_event_self_managed(Tpl::Callback, TimerType::Relative(Duration::from_millis(50)), |context| {
///         log::info!("fired once");
///         context.close().expect("failed to close event");
///     })?;
///     Ok(())
/// }
/// ```
#[derive(Clone, IntoService)]
#[service(TimerEventServices)]
pub struct TimerEventServices {
    backend: Arc<dyn TimerEventServicesBackend>,
}

/// The timer event a self-managed callback is running for.
///
/// Passed to the callback of [`TimerEventServices::on_timer_event_self_managed`]. It is not `Copy` or `Clone`, and
/// [`Self::close`] consumes it, so a callback cannot close the same invocation's event twice.
#[must_use = "the timer event stays registered until it is closed with `close`"]
pub struct TimerEventContext {
    services: TimerEventServices,
    event: Event,
}

impl TimerEventContext {
    /// Returns the event that fired.
    pub fn event(&self) -> Event {
        self.event
    }

    /// Arms, re-arms, or cancels the timer on the event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event is not a valid timer event.
    pub fn set_timer(&self, timer_type: TimerType) -> Result<(), EventError> {
        self.services.set_timer(self.event, timer_type)
    }

    /// Closes the event, dropping the notification callback that is running.
    ///
    /// It is safe to call this from within the callback.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event is not a valid event.
    pub fn close(self) -> Result<(), EventError> {
        self.services.backend.close_timer_event(self.event)
    }
}

impl core::fmt::Debug for TimerEventContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TimerEventContext").field("event", &self.event).finish_non_exhaustive()
    }
}

impl TimerEventServices {
    /// Creates the service from a [`TimerEventServicesBackend`].
    ///
    /// This is intended for the code that produces the service, not for component authors.
    #[doc(hidden)]
    pub fn new(backend: impl TimerEventServicesBackend + 'static) -> Self {
        Self { backend: Arc::new(backend) }
    }

    /// Creates the service from a shared [`TimerEventServicesBackend`], so the producer can keep using its own handle.
    #[doc(hidden)]
    pub fn from_shared(backend: Arc<dyn TimerEventServicesBackend>) -> Self {
        Self { backend }
    }

    /// Creates a [`Service`] backed by `backend` for use in tests.
    ///
    /// See [`Service::mock`].
    pub fn mock(backend: impl TimerEventServicesBackend + 'static) -> Service<Self> {
        Service::mock(Box::new(Self::new(backend)))
    }

    /// Creates a timer event with no notification callback.
    ///
    /// The returned event can be armed with [`Self::set_timer`].
    ///
    /// While [`Self::on_timer_event`] requires a notification callback, this does not and it
    /// can be polled with [`EventServices::check_event`](super::event::EventServices::check_event) instead.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so keep it to arm, poll, and close it"]
    pub fn create_timer_event_no_notify(&self) -> Result<Event, EventError> {
        self.backend.create_timer_event_no_notify()
    }

    /// Arms, re-arms, or cancels the timer on a timer event.
    ///
    /// The event must have been created with [`Self::on_timer_event`] or
    /// [`Self::create_timer_event_no_notify`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid timer event.
    pub fn set_timer(&self, event: Event, timer_type: TimerType) -> Result<(), EventError> {
        self.backend.set_timer(event, timer_type)
    }

    /// Creates a timer event with a notification callback.
    ///
    /// The callback does not receive the event. The caller owns the returned [`Event`] and is responsible for
    /// arming it with [`Self::set_timer`] and for signaling, checking, and closing it (with
    /// [`EventServices::close_event`](super::event::EventServices::close_event)). The callback runs at `notify_tpl`
    /// each time the timer fires, and is dropped when the event is closed. Use
    /// [`Self::on_timer_event_with_event`] if the callback also needs the event, or
    /// [`Self::on_timer_event_self_managed`] if only the callback should own it.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so keep it to arm and close it"]
    pub fn on_timer_event(&self, notify_tpl: Tpl, mut callback: impl FnMut() + 'static) -> Result<Event, EventError> {
        self.on_timer_event_with_event(notify_tpl, move |_event| callback())
    }

    /// Creates a caller-owned timer whose callback receives the event that fired.
    ///
    /// Use this when a callback must re-arm its timer while the caller also retains the event
    /// for signaling or cleanup. The caller must close the returned event when it is no longer needed.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    #[must_use = "dropping the returned event leaks it, so it should be kept and eventually closed"]
    pub fn on_timer_event_with_event(
        &self,
        notify_tpl: Tpl,
        callback: impl FnMut(Event) + 'static,
    ) -> Result<Event, EventError> {
        self.backend.create_timer_event(notify_tpl, Box::new(callback))
    }

    /// Creates and arms a timer event in one call, giving the callback a [`TimerEventContext`] for its own event
    /// instead of returning the event to the caller.
    ///
    /// Nothing is returned on success. The callback is the event's only owner, so there is
    /// nothing left for the caller to arm again, signal, check, or close. This is useful for a timer
    /// whose callback fully manages its own lifecycle. For example, a one-shot [`TimerType::Relative`]
    /// timer that closes itself once it fires, since it is only ever going to fire the once.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created. If the event
    /// is created but [`Self::set_timer`] then fails, that error is returned and the
    /// event is left registered but unarmed, with no handle left to close it; this mirrors arming a
    /// [`Self::on_timer_event`]-created event failing after creation succeeds.
    pub fn on_timer_event_self_managed(
        &self,
        notify_tpl: Tpl,
        timer_type: TimerType,
        mut callback: impl FnMut(TimerEventContext) + 'static,
    ) -> Result<(), EventError> {
        let services = self.clone();
        let event = self.backend.create_timer_event(
            notify_tpl,
            Box::new(move |event| callback(TimerEventContext { services: services.clone(), event })),
        )?;
        self.set_timer(event, timer_type)
    }
}

/// An implementation of [`TimerEventServices`].
///
/// This trait is object-safe and [`Self::create_timer_event`] takes a pre-boxed [`EventNotifyCallback`]. It is
/// implemented by the code that produces the service, such as the Patina DXE Core, and by test mocks.
/// Components do not call it. They use [`TimerEventServices`].
#[cfg_attr(any(test, feature = "mockall"), automock)]
pub trait TimerEventServicesBackend: Send + Sync {
    /// Creates a timer event with a notification callback.
    ///
    /// The returned event can be armed with [`Self::set_timer`]. The `callback` runs at
    /// `notify_tpl` each time the timer fires, and is dropped when the event is closed.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    fn create_timer_event(&self, notify_tpl: Tpl, callback: EventNotifyCallback) -> Result<Event, EventError>;

    /// Creates a timer event with no notification callback.
    ///
    /// The returned event can be armed with [`Self::set_timer`].
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if the event could not be created.
    fn create_timer_event_no_notify(&self) -> Result<Event, EventError>;

    /// Arms, re-arms, or cancels the timer on a timer event.
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid timer event.
    fn set_timer(&self, event: Event, timer_type: TimerType) -> Result<(), EventError>;

    /// Closes a timer event created by this service, dropping its notification callback.
    ///
    /// It is safe to call this from within the event's own notification callback. Closing a timer event is the
    /// same as closing it with [`EventServicesBackend::close_event`](super::event::EventServicesBackend::close_event).
    ///
    /// # Errors
    ///
    /// Returns [`EventError::InvalidParameter`] if `event` is not a valid event.
    fn close_timer_event(&self, event: Event) -> Result<(), EventError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use core::ptr::NonNull;

    #[test]
    fn test_timer_event_services_callback_can_rearm_caller_owned_event() {
        let event = Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap();
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event().once().returning_st(move |tpl, mut callback| {
            assert_eq!(tpl, Tpl::Callback);
            callback(event);
            Ok(event)
        });
        mock.expect_set_timer().once().returning_st(move |notified, timer_type| {
            assert_eq!(notified, event);
            assert_eq!(timer_type, TimerType::Relative(Duration::from_millis(1)));
            Ok(())
        });
        mock.expect_close_timer_event().once().returning_st(move |closed| {
            assert_eq!(closed, event);
            Ok(())
        });
        let timers = TimerEventServices::new(mock);
        let callback_timers = timers.clone();
        let created = timers
            .on_timer_event_with_event(Tpl::Callback, move |notified| {
                callback_timers.set_timer(notified, TimerType::Relative(Duration::from_millis(1))).unwrap();
            })
            .unwrap();
        assert_eq!(created, event);
        timers.backend.close_timer_event(created).unwrap();
    }

    #[test]
    fn test_timer_event_services_mock_timer_flow() {
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event()
            .times(1)
            .returning(|_, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        mock.expect_set_timer().times(1).returning(|_, timer_type| {
            assert_eq!(timer_type, TimerType::Periodic(Duration::from_millis(10)));
            Ok(())
        });
        let timers = TimerEventServices::from_shared(Arc::new(mock));

        let event = timers.on_timer_event(Tpl::Callback, || {}).unwrap();
        assert!(timers.set_timer(event, TimerType::Periodic(Duration::from_millis(10))).is_ok());
    }

    #[test]
    fn test_timer_event_services_mock_create_timer_event_no_notify() {
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event_no_notify()
            .times(1)
            .returning(|| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        let timers = TimerEventServices::new(mock);

        assert!(timers.create_timer_event_no_notify().is_ok());
    }

    #[test]
    fn test_timer_event_services_on_timer_event() {
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event()
            .times(1)
            .returning(|_, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        let timers = TimerEventServices::new(mock);

        assert!(timers.on_timer_event(Tpl::Callback, || {}).is_ok());
    }

    #[test]
    fn test_timer_event_services_on_timer_event_ignores_its_own_event() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event().times(1).returning(|_, mut callback| {
            callback(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap());
            Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap())
        });
        let timers = TimerEventServices::new(mock);

        let ran: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let ran_in_callback = ran.clone();
        assert!(timers.on_timer_event(Tpl::Callback, move || ran_in_callback.set(true)).is_ok());
        assert!(ran.get());
    }

    #[test]
    fn test_timer_event_services_on_timer_event_self_managed() {
        use alloc::rc::Rc;
        use core::cell::Cell;

        let dummy = || Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap();
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event().times(1).returning(move |_, mut callback| {
            callback(dummy());
            Ok(dummy())
        });
        mock.expect_set_timer().times(2).returning(|_, timer_type| {
            assert!(matches!(timer_type, TimerType::Relative(_) | TimerType::Cancel));
            Ok(())
        });
        mock.expect_close_timer_event().times(1).returning(move |event| {
            assert_eq!(event, dummy());
            Ok(())
        });
        let timers = TimerEventServices::new(mock);

        let received: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
        let received_in_callback = received.clone();
        let result = timers.on_timer_event_self_managed(
            Tpl::Callback,
            TimerType::Relative(Duration::from_millis(5)),
            move |context| {
                received_in_callback.set(Some(context.event()));
                assert!(alloc::format!("{context:?}").contains("TimerEventContext"));
                assert_eq!(context.set_timer(TimerType::Cancel), Ok(()));
                assert_eq!(context.close(), Ok(()));
            },
        );

        assert_eq!(result, Ok(()));
        assert_eq!(received.get(), Some(dummy()));
    }

    #[test]
    fn test_timer_event_services_on_timer_event_self_managed_propagates_set_timer_error() {
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_create_timer_event()
            .times(1)
            .returning(|_, _| Ok(Event::from_raw(NonNull::<c_void>::dangling().as_ptr()).unwrap()));
        mock.expect_set_timer().times(1).returning(|_, _| Err(EventError::InvalidParameter));
        let timers = TimerEventServices::new(mock);

        let result = timers.on_timer_event_self_managed(
            Tpl::Callback,
            TimerType::Relative(Duration::from_millis(5)),
            |_context| {},
        );

        assert_eq!(result, Err(EventError::InvalidParameter));
    }
}
