//! DXE Core implementation of [`EventServicesBackend`].
//!
//! Notification callbacks supplied by components as Rust closures are boxed and stored with the
//! event's notification context. A single C-ABI "trampoline" recovers the closure and invokes it
//! when the event fires, passing back the [`Event`] that fired. The closure is reclaimed and
//! dropped when the event is closed.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::boxed::Box;
use core::ffi::c_void;

use patina::BinaryGuid;
use patina::component::service::uefi_services::event::{
    Event, EventError, EventNotifyCallback, EventServicesBackend, Tpl,
};
use patina::error::EfiError;
use patina::standard::efi;

use crate::events::{EVENT_DB, check_event as core_check_event};

use super::state::UEFI_SERVICES_STATE;

/// Owns a component-supplied notification closure for the lifetime of an event.
struct ClosureHolder {
    callback: EventNotifyCallback,
}

/// C-ABI trampoline registered with every event created through [`create_event_internal`].
///
/// It recovers the [`ClosureHolder`] from the notification context and invokes the closure,
/// passing back the [`Event`] that fired so the closure can signal, check, or close itself.
extern "efiapi" fn notify_trampoline(event: efi::Event, context: *mut c_void) {
    if context.is_null() {
        return;
    }

    let Some(event) = Event::from_raw(event) else {
        return;
    };

    if let Err(err) = UEFI_SERVICES_STATE.event_notify.enter(context) {
        log::error!("Cannot track event notification dispatch: {err}");
        return;
    }

    // SAFETY: `context` was produced by `Box::into_raw` of a `ClosureHolder` in
    // `create_event_internal` and remains valid until freed below or by `close_event`. UEFI
    // dispatches notifications serially at the event's TPL, so there is no concurrent access.
    let holder = unsafe { &mut *context.cast::<ClosureHolder>() };
    (holder.callback)(event);

    let close_requested = match UEFI_SERVICES_STATE.event_notify.exit(context) {
        Ok(close_requested) => close_requested,
        Err(err) => {
            log::error!("Cannot finish event notification dispatch: {err}");
            return;
        }
    };
    if close_requested {
        // The callback closed its own event above. Free the closure now that it has returned
        // instead of while it was still executing.
        // SAFETY: `context` has not been freed yet, `close_event` only recorded the request earlier.
        drop(unsafe { Box::from_raw(context.cast::<ClosureHolder>()) });
    }
}

/// Creates an event backed by a boxed notification closure.
///
/// Shared by [`CoreEventServices`] and [`CoreTimerEventServices`](super::timer_event::CoreTimerEventServices),
/// since both create events through the same closure mechanism.
pub(crate) fn create_event_internal(
    event_type: u32,
    notify_tpl: Tpl,
    callback: EventNotifyCallback,
    event_group: Option<efi::Guid>,
) -> Result<Event, EventError> {
    let holder = Box::new(ClosureHolder { callback });
    let context = Box::into_raw(holder).cast::<c_void>();

    match EVENT_DB.create_event(event_type, tpl_to_efi(notify_tpl), Some(notify_trampoline), Some(context), event_group)
    {
        Ok(efi_event) => Event::from_raw(efi_event).ok_or_else(|| {
            // The event database returned a null handle. Reclaim the closure to avoid a leak.
            // SAFETY: `context` came from `Box::into_raw` above and has not been freed.
            drop(unsafe { Box::from_raw(context.cast::<ClosureHolder>()) });
            EventError::Internal
        }),
        Err(err) => {
            // SAFETY: `context` came from `Box::into_raw` above and has not been freed.
            drop(unsafe { Box::from_raw(context.cast::<ClosureHolder>()) });
            Err(EventError::from(err))
        }
    }
}

/// Core implementation of [`EventServicesBackend`], delegating to the core event database.
pub(crate) struct CoreEventServices;

/// Closes `event`, reclaiming its notification closure.
///
/// Shared by [`CoreEventServices`] and [`CoreTimerEventServices`](super::timer_event::CoreTimerEventServices).
pub(crate) fn close_event_internal(event: Event) -> Result<(), EventError> {
    let efi_event = event.as_raw();

    // Retrieve the closure context before closing so it can be reclaimed afterward.
    let context = EVENT_DB.get_notification_data(efi_event).ok().and_then(|data| data.notify_context);

    EVENT_DB.close_event(efi_event).map_err(EventError::from)?;

    if let Some(context) = context
        && !context.is_null()
        // The event is closing itself, or an ancestor event if closed from a nested
        // notification. The notify trampoline frees the closure once that callback returns.
        && !UEFI_SERVICES_STATE.event_notify.request_close(context).map_err(EventError::from)?
    {
        // SAFETY: `context` is the `ClosureHolder` pointer created in `create_event_internal`.
        // The event has just been closed and its callback (if any) is not on the call
        // stack, so nothing can reference it any further.
        drop(unsafe { Box::from_raw(context.cast::<ClosureHolder>()) });
    }

    Ok(())
}

impl EventServicesBackend for CoreEventServices {
    fn create_event(&self, notify_tpl: Tpl, callback: EventNotifyCallback) -> Result<Event, EventError> {
        create_event_internal(efi::EVT_NOTIFY_SIGNAL, notify_tpl, callback, None)
    }

    fn create_event_for_group(
        &self,
        group: BinaryGuid,
        notify_tpl: Tpl,
        callback: EventNotifyCallback,
    ) -> Result<Event, EventError> {
        create_event_internal(efi::EVT_NOTIFY_SIGNAL, notify_tpl, callback, Some(group.into_inner()))
    }

    fn create_wait_event(&self, notify_tpl: Tpl, callback: EventNotifyCallback) -> Result<Event, EventError> {
        create_event_internal(efi::EVT_NOTIFY_WAIT, notify_tpl, callback, None)
    }

    fn signal_event(&self, event: Event) -> Result<(), EventError> {
        EVENT_DB.signal_event(event.as_raw()).map_err(EventError::from)
    }

    fn signal_group(&self, group: BinaryGuid) -> Result<(), EventError> {
        EVENT_DB.signal_group(group.into_inner());
        Ok(())
    }

    fn check_event(&self, event: Event) -> Result<bool, EventError> {
        match core_check_event(event.as_raw()) {
            efi::Status::SUCCESS => Ok(true),
            efi::Status::NOT_READY => Ok(false),
            status => Err(EventError::from(EfiError::status_to_result(status).unwrap_err())),
        }
    }

    fn close_event(&self, event: Event) -> Result<(), EventError> {
        close_event_internal(event)
    }
}

pub(crate) fn tpl_to_efi(tpl: Tpl) -> efi::Tpl {
    match tpl {
        Tpl::Application => efi::TPL_APPLICATION,
        Tpl::Callback => efi::TPL_CALLBACK,
        Tpl::Notify => efi::TPL_NOTIFY,
        Tpl::HighLevel => efi::TPL_HIGH_LEVEL,
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::{cell::Cell, rc::Rc};

    extern "efiapi" fn noop_wait_notify(_event: efi::Event, _context: *mut c_void) {}

    /// Bumps a shared counter when dropped, so a test can confirm that a closure's captured
    /// environment is freed only once, and only after its callback has finished running.
    struct DropCounter(Arc<AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn test_notify_trampoline_returns_when_context_is_null() {
        notify_trampoline(core::ptr::null_mut(), core::ptr::null_mut());
    }

    #[test]
    fn test_notify_trampoline_returns_when_event_is_null() {
        // Context is never dereferenced on this path, so a dangling non-null value is fine.
        notify_trampoline(core::ptr::null_mut(), 0x1234usize as *mut c_void);
    }

    #[test]
    fn test_tpl_to_efi_maps_all_variants() {
        assert_eq!(tpl_to_efi(Tpl::Application), efi::TPL_APPLICATION);
        assert_eq!(tpl_to_efi(Tpl::Callback), efi::TPL_CALLBACK);
        assert_eq!(tpl_to_efi(Tpl::Notify), efi::TPL_NOTIFY);
        assert_eq!(tpl_to_efi(Tpl::HighLevel), efi::TPL_HIGH_LEVEL);
    }

    #[test]
    fn test_core_event_services_create_event_rejects_invalid_notify_tpl() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;

            // TPL_APPLICATION is one level below the minimum notify TPL that `Event::new` accepts.
            let result = service.create_event(Tpl::Application, Box::new(|_event| {}));

            assert_eq!(result, Err(EventError::InvalidParameter));
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_signal_event_invokes_closure_using_trampoline() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let counter = Arc::new(AtomicUsize::new(0));
            let callback_counter = counter.clone();
            let received: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
            let received_in_callback = received.clone();
            let callback: EventNotifyCallback = Box::new(move |event| {
                callback_counter.fetch_add(1, Ordering::SeqCst);
                received_in_callback.set(Some(event));
            });

            let event = service.create_event(Tpl::Callback, callback).unwrap();
            service.signal_event(event).unwrap();

            assert_eq!(counter.load(Ordering::SeqCst), 1);
            assert_eq!(received.get(), Some(event));

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_create_event_for_group_signal_group_invokes_closure() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let counter = Arc::new(AtomicUsize::new(0));
            let callback_counter = counter.clone();
            let callback: EventNotifyCallback = Box::new(move |_event| {
                callback_counter.fetch_add(1, Ordering::SeqCst);
            });

            let event = service.create_event_for_group(BinaryGuid::ZERO, Tpl::Callback, callback).unwrap();
            EVENT_DB.signal_group(BinaryGuid::ZERO.into_inner());

            assert_eq!(counter.load(Ordering::SeqCst), 1);

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_signal_group_dispatches_through_service() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let counter = Arc::new(AtomicUsize::new(0));
            let callback_counter = counter.clone();
            let callback: EventNotifyCallback = Box::new(move |_| {
                callback_counter.fetch_add(1, Ordering::SeqCst);
            });

            let event = service.create_event_for_group(BinaryGuid::ZERO, Tpl::Callback, callback).unwrap();
            assert!(service.signal_group(BinaryGuid::ZERO).is_ok());

            assert_eq!(counter.load(Ordering::SeqCst), 1);

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_check_event_reflects_signaled_state_for_wait_event() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;

            // Created directly through the event database (rather than create_wait_event) so this
            // test stays focused on check_event's signaled/clear logic, independent of the
            // notify-dispatch operations create_wait_event exercises in the test below.
            let raw_event = EVENT_DB
                .create_event(efi::EVT_NOTIFY_WAIT, efi::TPL_NOTIFY, Some(noop_wait_notify), None, None)
                .unwrap();
            let event = Event::from_raw(raw_event).unwrap();

            assert_eq!(service.check_event(event), Ok(false));

            service.signal_event(event).unwrap();

            assert_eq!(service.check_event(event), Ok(true));

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_create_wait_event_signals_when_condition_is_met() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let ready = Arc::new(AtomicBool::new(false));
            let notify_ready = ready.clone();
            let callback: EventNotifyCallback = Box::new(move |event| {
                if notify_ready.load(Ordering::SeqCst) {
                    EVENT_DB.signal_event(event.as_raw()).unwrap();
                }
            });

            let event = service.create_wait_event(Tpl::Notify, callback).unwrap();

            // check_event queues and runs the callback, which does not signal yet.
            assert_eq!(service.check_event(event), Ok(false));

            ready.store(true, Ordering::SeqCst);

            // The callback signals the event this time.
            assert_eq!(service.check_event(event), Ok(true));

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_check_event_rejects_notify_signal_event() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let event = service.create_event(Tpl::Callback, Box::new(|_event| {})).unwrap();

            // check_event's UEFI semantics never accept a NOTIFY_SIGNAL event, which is the only
            // kind this service creates.
            assert_eq!(service.check_event(event), Err(EventError::InvalidParameter));

            service.close_event(event).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_close_event_then_double_close_fails() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;
            let event = service.create_event(Tpl::Callback, Box::new(|_event| {})).unwrap();

            assert_eq!(service.close_event(event), Ok(()));
            assert_eq!(service.close_event(event), Err(EventError::InvalidParameter));
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_close_event_from_within_own_callback_defers_free() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;

            let drop_count = Arc::new(AtomicUsize::new(0));
            let drop_counter = DropCounter(drop_count.clone());
            let ran_after_self_close = Arc::new(AtomicUsize::new(0));
            let ran_after_self_close_in_callback = ran_after_self_close.clone();

            // The closure gets its own `Event` handle as a callback parameter.
            let callback: EventNotifyCallback = Box::new(move |event| {
                let _keep_alive = &drop_counter;
                assert_eq!(CoreEventServices.close_event(event), Ok(()));
                // If the closure's own captured state had been freed by the call above, touching
                // captured state here would be a use-after-free.
                ran_after_self_close_in_callback.fetch_add(1, Ordering::SeqCst);
            });

            let event = service.create_event(Tpl::Callback, callback).unwrap();

            // Releasing the event database lock inside `signal_event` dispatches synchronously, so
            // the callback (and its nested self-close) has already run by the time this returns.
            service.signal_event(event).unwrap();

            assert_eq!(ran_after_self_close.load(Ordering::SeqCst), 1);
            assert_eq!(drop_count.load(Ordering::SeqCst), 1);

            // The event was already closed by its own callback, so closing it again must fail.
            assert_eq!(service.close_event(event), Err(EventError::InvalidParameter));
        })
        .unwrap();
    }

    #[test]
    fn test_core_event_services_close_event_from_nested_notification_defers_free() {
        crate::test_support::with_global_lock(|| {
            let service = CoreEventServices;

            let event_b_slot: Rc<Cell<Option<Event>>> = Rc::new(Cell::new(None));
            let event_b_slot_for_a = event_b_slot.clone();

            // Event A (higher TPL) closes event B when it fires. Event B signals A from its own
            // callback, which nests A's dispatch (and B's close) inside B's still-running callback.
            let event_a = service
                .create_event(
                    Tpl::Notify,
                    Box::new(move |_event| {
                        let event_b = event_b_slot_for_a.get().expect("event B registered before signaling");
                        assert_eq!(CoreEventServices.close_event(event_b), Ok(()));
                    }),
                )
                .unwrap();

            let drop_count = Arc::new(AtomicUsize::new(0));
            let drop_counter = DropCounter(drop_count.clone());
            let ran_after_nested_close = Arc::new(AtomicUsize::new(0));
            let ran_after_nested_close_in_b = ran_after_nested_close.clone();

            let event_b = service
                .create_event(
                    Tpl::Callback,
                    Box::new(move |_event| {
                        let _keep_alive = &drop_counter;
                        CoreEventServices.signal_event(event_a).unwrap();
                        // Event B was closed above, nested inside this call, while this callback
                        // (and its captured `drop_counter`) was still running.
                        ran_after_nested_close_in_b.fetch_add(1, Ordering::SeqCst);
                    }),
                )
                .unwrap();
            event_b_slot.set(Some(event_b));

            service.signal_event(event_b).unwrap();

            assert_eq!(ran_after_nested_close.load(Ordering::SeqCst), 1);
            assert_eq!(drop_count.load(Ordering::SeqCst), 1);
            assert_eq!(service.close_event(event_b), Err(EventError::InvalidParameter));

            service.close_event(event_a).unwrap();
        })
        .unwrap();
    }
}
