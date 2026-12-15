//! Patina Test Test Runner Component
//!
//! This module provides the [`TestRunner`] component, which is responsible for discovering and registering tests marked
//! with the `#[patina_test]` attribute for execution. See the [`TestRunner`] documentation for details on how to
//! configure and use the test runner. Multiple test runners can be registered to run different sets of tests with
//! different configurations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use crate::{
    __private_api::{self, DispatchInfo},
    alloc::vec::Vec,
    service::{Recorder, TestRecord},
};

use patina::component::{
    Query, Storage, component,
    service::{
        Service,
        uefi_services::{event::EventServices, timer_event::TimerEventServices},
    },
};

/// A filter applied to test names or explicit metadata.
///
/// See [`TestRunner::with_filter`] for how filters match tests and combine.
///
/// # Example
///
/// The `patina_test::component` module is only public when the `test-runner` feature is enabled
/// (or when building docs). Gate the doctest's code fence on the `test-runner` feature so it compiles
/// and runs when the feature is on, and is silently skipped otherwise.
#[cfg_attr(feature = "test-runner", doc = "```rust")]
#[cfg_attr(not(feature = "test-runner"), doc = "```ignore")]
/// use patina_test::component::{TestRunner, Filter};
///
/// let runner = TestRunner::default()
///     .with_filter(Filter::include("x64"))
///     .with_filter(Filter::exclude("aarch64"))
///     .with_filter(Filter::EXCLUDE_MODIFIER_SLOW);
/// ```
#[derive(Debug, Clone)]
pub enum Filter {
    /// Include tests whose fully qualified name contains the pattern.
    Include(&'static str),
    /// Exclude tests whose fully qualified name contains the pattern.
    Exclude(&'static str),
    /// Include tests with this `#[category(...)]` value, ignoring ASCII case.
    Category(&'static str),
    /// Exclude tests with this `#[category(...)]` value, ignoring ASCII case.
    ExcludeCategory(&'static str),
    /// Require this `#[modifier(...)]` value, ignoring ASCII case.
    Modifier(&'static str),
    /// Exclude tests with this `#[modifier(...)]` value, ignoring ASCII case.
    ExcludeModifier(&'static str),
}

impl Filter {
    /// Includes tests in the `integration` category.
    pub const INCLUDE_CATEGORY_INTEGRATION: Self = Self::Category("integration");
    /// Includes tests in the `stress` category.
    pub const INCLUDE_CATEGORY_STRESS: Self = Self::Category("stress");
    /// Includes tests in the `smoke` category.
    pub const INCLUDE_CATEGORY_SMOKE: Self = Self::Category("smoke");
    /// Includes tests in the `audit` category.
    pub const INCLUDE_CATEGORY_AUDIT: Self = Self::Category("audit");
    /// Excludes tests in the `integration` category.
    pub const EXCLUDE_CATEGORY_INTEGRATION: Self = Self::ExcludeCategory("integration");
    /// Excludes tests in the `stress` category.
    pub const EXCLUDE_CATEGORY_STRESS: Self = Self::ExcludeCategory("stress");
    /// Excludes tests in the `smoke` category.
    pub const EXCLUDE_CATEGORY_SMOKE: Self = Self::ExcludeCategory("smoke");
    /// Excludes tests in the `audit` category.
    pub const EXCLUDE_CATEGORY_AUDIT: Self = Self::ExcludeCategory("audit");
    /// Keeps tests with the `slow` modifier.
    pub const REQUIRE_MODIFIER_SLOW: Self = Self::Modifier("slow");
    /// Keeps tests with the `heavy` modifier.
    pub const REQUIRE_MODIFIER_HEAVY: Self = Self::Modifier("heavy");
    /// Keeps tests with the `destructive` modifier.
    pub const REQUIRE_MODIFIER_DESTRUCTIVE: Self = Self::Modifier("destructive");
    /// Excludes tests with the `slow` modifier.
    pub const EXCLUDE_MODIFIER_SLOW: Self = Self::ExcludeModifier("slow");
    /// Excludes tests with the `heavy` modifier.
    pub const EXCLUDE_MODIFIER_HEAVY: Self = Self::ExcludeModifier("heavy");
    /// Excludes tests with the `destructive` modifier.
    pub const EXCLUDE_MODIFIER_DESTRUCTIVE: Self = Self::ExcludeModifier("destructive");

    /// Creates an include filter. Tests whose name contains `pattern` will be included.
    pub fn include(pattern: &'static str) -> Self {
        Self::Include(pattern)
    }

    /// Creates an exclude filter. Tests whose name contains `pattern` will be excluded.
    pub fn exclude(pattern: &'static str) -> Self {
        Self::Exclude(pattern)
    }
}

/// A component that runs all test cases marked with the `#[patina_test]` attribute when loaded by the DXE core.
#[derive(Default, Clone)]
pub struct TestRunner {
    filters: Vec<Filter>,
    debug_mode: bool,
    fail_callback: Option<fn(&'static str, &'static str)>,
}

#[component]
impl TestRunner {
    /// Adds a filter to control which tests are executed.
    ///
    /// [`Filter::Include`] and [`Filter::Exclude`] match substrings of the fully qualified test name,
    /// including the module path (for example, `my_crate::tests::test_case`). [`Filter::Category`] and
    /// [`Filter::ExcludeCategory`] match the category assigned by `#[category(...)]`; [`Filter::Modifier`]
    /// and [`Filter::ExcludeModifier`] match modifiers assigned by `#[modifier(...)]`. Name matches are
    /// case-sensitive. Category and modifier matches compare entire ASCII identifier values, ignoring ASCII case.
    ///
    /// Call this method multiple times to combine filters:
    ///
    /// - Name includes and category includes form one **OR** group: if any are present, a test must
    ///   match at least one of them. A matching name include can therefore select a test in a different
    ///   category. Without either kind of include, all categories, including unclassified tests, are eligible.
    /// - Every modifier requirement must match (**AND**). A test without that modifier does not match.
    /// - Any matching name, category, or modifier exclusion prevents the test from running, even if an include
    ///   matches. Category exclusions do not exclude unclassified tests.
    /// - A test marked `#[skip]` never runs, regardless of filters.
    #[must_use]
    pub fn with_filter(mut self, filter: Filter) -> Self {
        self.filters.push(filter);
        self
    }

    /// Any log messages generated by the test case will be logged if this is set to true.
    ///
    /// Defaults to false.
    #[must_use]
    pub fn debug_mode(mut self, debug_mode: bool) -> Self {
        self.debug_mode = debug_mode;
        self
    }

    /// Attach a callback function that will be called on test failure.
    ///
    /// `fn(test_name: &'static str, fail_msg: &'static str)`
    #[must_use]
    pub fn with_callback(mut self, callback: fn(&'static str, &'static str)) -> Self {
        self.fail_callback = Some(callback);
        self
    }

    /// The entry point for the test runner component.
    #[cfg_attr(coverage, coverage(off))]
    fn entry_point(
        self,
        events: Service<dyn EventServices>,
        timer: Service<dyn TimerEventServices>,
        recorder: Option<Service<Recorder>>,
        storage: &mut Storage,
    ) -> patina::error::Result<()> {
        let test_list: &'static [__private_api::TestCase] = __private_api::test_cases();

        let recorder = if let Some(recorder) = recorder {
            recorder
        } else {
            storage.add_service(Recorder::default());
            let recorder = storage.get_service::<Recorder>().ok_or(patina::error::EfiError::NotFound)?;
            Recorder::initialize(recorder.clone(), &events, storage)?;
            recorder
        };

        self.register_tests(test_list, &events, &timer, &recorder, storage)
    }

    /// Registers the tests to be executed by the test runner.
    fn register_tests(
        &self,
        test_list: &'static [__private_api::TestCase],
        events: &Service<dyn EventServices>,
        timer: &Service<dyn TimerEventServices>,
        recorder: &Service<Recorder>,
        storage: &mut Storage,
    ) -> patina::error::Result<()> {
        let component_query = Query::<&DispatchInfo>::new();
        let component_ids = component_query.query(storage).map(DispatchInfo::component_type_id).collect::<Vec<_>>();

        for test_case in test_list {
            // Tests that are skipped, filtered out, or missing their required component are reported as skipped.
            if !test_case.should_run(self.filters.as_slice(), component_ids.as_slice()) {
                recorder.update_record(TestRecord::skipped(test_case));
                continue;
            }

            let record = TestRecord::new(self.debug_mode, test_case, self.fail_callback, component_query);
            // Only schedule a run if we have not already scheduled for this test.
            if !recorder.is_test_scheduled(record.name()) {
                record.schedule_run(events, timer, recorder, storage)?;
            }

            recorder.update_record(record);
        }

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
pub(crate) mod tests {
    extern crate std;

    use core::any::TypeId;

    use super::*;

    use crate::alloc::{boxed::Box, format};
    use patina::{
        BinaryGuid,
        component::{IntoComponent, Storage, params::Config},
    };

    // A test function where we mock DxeComponentInterface to return what we want for the test.
    fn test_function(config: Config<i32>) -> crate::error::Result {
        assert_eq!(*config, 1);
        Ok(())
    }

    fn test_function_fail() -> crate::error::Result {
        Err("Intentional Failure")
    }

    fn test_function_invalid(_: &mut Storage, _: &mut Storage) -> crate::error::Result {
        Ok(())
    }

    struct OwningComponent;

    fn owning_component_type_id() -> TypeId {
        TypeId::of::<OwningComponent>()
    }

    // This is mirroring the logic in __private_api.rs to ensure we do properly register test cases.
    #[linkme::distributed_slice]
    pub static TEST_TESTS: [super::__private_api::TestCase];

    #[linkme::distributed_slice(TEST_TESTS)]
    pub static TEST_CASE1: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "test",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Manual],
        skip: false,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function).run(storage.into()),
    };

    #[linkme::distributed_slice(TEST_TESTS)]
    pub static TEST_CASE2: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "test",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Manual],
        skip: true,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function).run(storage.into()),
    };

    pub static TEST_CASE3: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "test_that_fails",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Manual],
        skip: false,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function_fail).run(storage.into()),
    };

    pub static TEST_CASE4: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "event_triggered_test",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Event(BinaryGuid::from_bytes(&[0; 16]))],
        skip: false,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function_fail).run(storage.into()),
    };

    pub static TEST_CASE5: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "timer_triggered_test",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Timer(1_000_000)],
        skip: false,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function_fail).run(storage.into()),
    };

    pub static TEST_CASE_INVALID: super::__private_api::TestCase = super::__private_api::TestCase {
        name: "invalid_test",
        category: None,
        modifiers: &[],
        component_id: None,
        triggers: &[super::__private_api::TestTrigger::Event(BinaryGuid::from_bytes(&[0; 16]))],
        skip: false,
        should_fail: false,
        fail_msg: None,
        func: |storage| crate::__private_api::FunctionTest::new(test_function_invalid).run(storage.into()),
    };

    #[test]
    fn test_func_implements_into_component() {
        let _ = TestRunner::default().into_component();
    }

    #[test]
    fn test_runner_omits_tests_for_unregistered_components() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, timer_event::MockTimerEventServices,
        };

        let test_case = Box::leak(Box::new(super::__private_api::TestCase {
            name: "owned_test",
            category: None,
            modifiers: &[],
            component_id: Some(owning_component_type_id),
            triggers: &[super::__private_api::TestTrigger::Manual],
            skip: false,
            should_fail: false,
            fail_msg: None,
            func: |_| Ok(true),
        }));
        let tests = Box::leak(Box::new([*test_case]));
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(MockEventServices::new()));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(MockTimerEventServices::new()));
        let mut storage = Storage::new();

        TestRunner::default().register_tests(tests, &events, &timer, &recorder, &mut storage).unwrap();
        assert!(!recorder.is_test_scheduled("owned_test"));

        storage
            .create_entity()
            .add_fields((super::__private_api::DispatchInfo::new(owning_component_type_id()),))
            .unwrap();
        TestRunner::default().register_tests(tests, &events, &timer, &recorder, &mut storage).unwrap();
        assert!(recorder.is_test_scheduled("owned_test"));
    }

    #[test]
    fn verify_default_values() {
        let config = TestRunner::default();
        assert_eq!(config.filters.len(), 0);
        assert!(!config.debug_mode);
    }

    #[test]
    fn verify_config_sets_properly() {
        let config = TestRunner::default()
            .with_filter(Filter::include("aarch64"))
            .with_filter(Filter::include("test"))
            .with_filter(Filter::exclude("skip_me"))
            .debug_mode(true);
        assert_eq!(config.filters.len(), 3);
        assert!(config.debug_mode);
    }

    #[test]
    #[should_panic(expected = "Callback called")]
    fn test_test_failure_callback_handler() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, timer_event::MockTimerEventServices,
        };

        let test_runner = crate::component::TestRunner::default().with_callback(|_, _| {
            panic!("Callback called");
        });

        let mut storage = Storage::new();
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(MockEventServices::new()));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(MockTimerEventServices::new()));

        // TEST_CASE3 is designed to fail.
        test_runner
            .register_tests(Box::leak(Box::new([TEST_CASE3])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        recorder.run_manual_tests(&mut storage);
    }

    #[test]
    fn test_filter_should_work() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        use patina::component::service::uefi_services::{
            event::{Event, MockEventServices},
            timer_event::MockTimerEventServices,
        };
        use std::sync::Arc;

        fn dummy_event() -> Event {
            Event::from_raw(core::ptr::NonNull::<core::ffi::c_void>::dangling().as_ptr())
                .expect("a dangling non-null pointer should produce a test event")
        }

        let event_group_calls = Arc::new(AtomicUsize::new(0));
        let event_group_calls_for_mock = Arc::clone(&event_group_calls);
        let mut events = MockEventServices::new();
        events.expect_create_event_for_group().times(2).returning(move |_, _, _| {
            event_group_calls_for_mock.fetch_add(1, Ordering::Relaxed);
            Ok(dummy_event())
        });

        let timer_event_calls = Arc::new(AtomicUsize::new(0));
        let timer_event_calls_for_mock = Arc::clone(&timer_event_calls);
        let mut timer = MockTimerEventServices::new();
        timer.expect_create_timer_event().once().returning(move |_, _| {
            timer_event_calls_for_mock.fetch_add(1, Ordering::Relaxed);
            Ok(dummy_event())
        });

        let set_timer_calls = Arc::new(AtomicUsize::new(0));
        let set_timer_calls_for_mock = Arc::clone(&set_timer_calls);
        timer.expect_set_timer().once().returning(move |_, _| {
            set_timer_calls_for_mock.fetch_add(1, Ordering::Relaxed);
            Ok(())
        });

        let test_runner = TestRunner::default().with_filter(Filter::include("triggered_test"));

        let mut storage = Storage::new();
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(events));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(timer));

        // Failure tests
        assert!(
            test_runner
                .register_tests(
                    Box::leak(Box::new([TEST_CASE3, TEST_CASE4, TEST_CASE5])),
                    &events,
                    &timer,
                    &recorder,
                    &mut storage,
                )
                .is_ok()
        );
        assert_eq!(event_group_calls.load(Ordering::Relaxed), 2);
        assert_eq!(timer_event_calls.load(Ordering::Relaxed), 1);
        assert_eq!(set_timer_calls.load(Ordering::Relaxed), 1);
        recorder.run_manual_tests(&mut storage);

        let output = format!("{}", *recorder);

        // This test is filtered out, so it is never run and is reported as skipped.
        assert!(output.contains("test_that_fails ... skipped"));
        // This test is not filtered out, but never triggered, so it is reported as not triggered.
        assert!(output.contains("event_triggered_test ... not triggered"));
        assert!(output.contains("totals: 0 passes, 0 fails"));
    }

    #[test]
    fn test_skipped_and_filtered_tests_are_reported_as_skipped_and_never_run() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, timer_event::MockTimerEventServices,
        };

        let mut storage = Storage::new();
        storage.add_config(1i32);
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(MockEventServices::new()));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(MockTimerEventServices::new()));

        // Both tests are manual, so they would run if scheduled, but neither matches the include filter.
        TestRunner::default()
            .with_filter(Filter::include("event"))
            .register_tests(Box::leak(Box::new([TEST_CASE1, TEST_CASE3])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        assert!(!recorder.is_test_scheduled("test"));
        assert!(!recorder.is_test_scheduled("test_that_fails"));
        recorder.run_manual_tests(&mut storage);

        let output = format!("{}", *recorder);
        assert!(output.contains("  test ... skipped"));
        assert!(output.contains("test_that_fails ... skipped"));
        assert!(output.contains("totals: 0 passes, 0 fails"));

        // A later runner that does not filter the test out still schedules and runs it.
        TestRunner::default()
            .register_tests(Box::leak(Box::new([TEST_CASE1])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        assert!(recorder.is_test_scheduled("test"));
        recorder.run_manual_tests(&mut storage);
        let output = format!("{}", *recorder);
        assert!(output.contains("  test ... ok (1 passes)"));
        assert!(output.contains("test_that_fails ... skipped"));

        // A test marked `#[skip]` is skipped even without filters.
        let skip_recorder = Service::mock(Box::new(Recorder::default()));
        TestRunner::default()
            .register_tests(Box::leak(Box::new([TEST_CASE2])), &events, &timer, &skip_recorder, &mut storage)
            .expect("test registration should succeed");
        assert!(!skip_recorder.is_test_scheduled("test"));
        skip_recorder.run_manual_tests(&mut storage);
        assert!(format!("{}", *skip_recorder).contains("  test ... skipped"));
    }

    #[test]
    fn test_modifier_filter_selects_tests_for_registration() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, timer_event::MockTimerEventServices,
        };

        let mut storage = Storage::new();
        storage.add_config(1i32);
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(MockEventServices::new()));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(MockTimerEventServices::new()));

        let tagged = __private_api::TestCase { modifiers: &["slow"], ..TEST_CASE1 };
        TestRunner::default()
            .with_filter(Filter::REQUIRE_MODIFIER_SLOW)
            .register_tests(Box::leak(Box::new([tagged, TEST_CASE3])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        assert!(recorder.is_test_scheduled("test"));
        assert!(!recorder.is_test_scheduled("test_that_fails"));
        recorder.run_manual_tests(&mut storage);
        let output = format!("{}", *recorder);
        assert!(output.contains("  test ... ok (1 passes)"));
        assert!(output.contains("test_that_fails ... skipped"));
    }

    #[test]
    fn test_filtered_test_still_runs_if_scheduled_by_an_earlier_runner() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, timer_event::MockTimerEventServices,
        };

        let mut storage = Storage::new();
        let recorder = Service::mock(Box::new(Recorder::default()));
        let events: Service<dyn EventServices> = Service::mock(Box::new(MockEventServices::new()));
        let timer: Service<dyn TimerEventServices> = Service::mock(Box::new(MockTimerEventServices::new()));

        TestRunner::default()
            .register_tests(Box::leak(Box::new([TEST_CASE3])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        // A later runner filtering the test out must not unschedule it.
        TestRunner::default()
            .with_filter(Filter::exclude("test_that_fails"))
            .register_tests(Box::leak(Box::new([TEST_CASE3])), &events, &timer, &recorder, &mut storage)
            .expect("test registration should succeed");
        assert!(recorder.is_test_scheduled("test_that_fails"));

        recorder.run_manual_tests(&mut storage);
        let output = format!("{}", *recorder);
        assert!(output.contains("test_that_fails ... fail (1 fails, 0 passes)"), "{output}");
        assert!(output.contains("totals: 0 passes, 1 fails"), "{output}");
    }
}
