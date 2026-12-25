//! A module defining valid parameters for a [Component](super::Component).
//!
//! This module defines the [Param] trait, which is used to define how data is retrieved from the underlying
//! [Storage]. Any type that implements [Param] can be used as a parameter to a [Component](super::Component).
//!
//! Some custom types exist directly in this module, such as [Config] and [`ConfigMut`], however this trait is
//! implemented on many foreign types, so it is recommended to review the [Param] documentation directly,
//! which will show all types that can be used as parameters.
//!
//! ## Registering Access requirements
//!
//! It is the responsibility of each [Param] implementation to register it's access requirements with the
//! parent component's [`MetaData`]. This is done in the [`init_state`](Param::init_state) function. This is only
//! necessary for `Params` that can access data in both a mutable and immutable way. If accesses are only ever
//! immutable, then it is unnecessary.
//!
//! To enable parallel execution of components by the scheduler, the scheduler needs to be able to track what
//! parameters are used by each component and how these parameters are used. With this information, it can schedule
//! components to execute in parallel if they do not access the same data in a conflicting manner (e.g. one component
//! reads a value while another writes to it).
//!
//! To register access requirements, the [Param] trait has an [`init_state`](Param::init_state) function that is called
//! with mutable access to the component's [`MetaData`] which is used to store read / write access to certain types of
//! data as a bitset that must be maintained on a component-by-component basis. As it stands, the only data that can
//! possibly conflict with eachother are [Config] and [`ConfigMut`] as they reference the same underlying data in a
//! immutable and mutable manner. As new `Params` are added, access information in the [`MetaData`] struct may need to
//! be expanded to track more types of data.
//!
//! ## Param Function Size and Tuple Support
//!
//! For a function that supports dependency injection, a max parameter of 5 was selected. This is an arbitrary number
//! that is open to expansion in the future. The current implementation limit is indicated by the `impl_param_function`
//! macro usage in this module.
//!
//! To support the possible need of more than 5 parameters, tuples of parameters are supported. This also has an
//! arbitrary limit of 5 and is also open to expansion in the future. The current implementation limit is indicated by
//! the `impl_component_param_tuple` macro usage in this module.
//!
//! ### Example Tuple Usage
//!
//! ``` rust
//! use patina::component::params::{Config, ConfigMut};
//!
//! fn extremely_large_function(
//!     _config1: Config<i8>,
//!     _config2: Config<u8>,
//!     _config3: Config<i16>,
//!     _config4: Config<u16>,
//!     _config5: (Config<i32>, Config<u32>, Config<i64>, Config<u64>)
//! ) { /* todo */ }
//! ```
//!
//! ## Option\<P\> support
//!
//! As mentioned previously, components will not be executed unless all dependencies can be retrieved from the
//! underlying storage. In some circumstances, a component may wish to be executed even if the parameter is not
//! available. To support this functionality, you can wrap the parameter in an [Option] type. This will allow the
//! component to always run, but the option will be `None` if underlying parameter is not available.
//!
//! ### Example Option Usage
//!
//! ``` rust
//! # use patina::{error::Result, component::params::{ConfigMut, Config}};
//! // This component will execute even if the config is already locked. If the interface was just
//! // `config: ConfigMut<u32>`, and the config was locked, this component would never execute.
//! fn my_driver(mut config: Option<ConfigMut<u32>>) -> Result<()> {
//!     if let Some(mut config) = config {
//!        *config += 1;
//!     }
//!     // Continue on ...
//!     Ok(())
//! }
//! ```
//!
//! ## `Config` / `ConfigMut`
//!
//! A special note needs to be made about the [Config] and [`ConfigMut`] [Param] types, as they are intertwined.
//! The [Config] type is only available when the underlying datum is locked, while [`ConfigMut`] is only available while
//! the underlying datum is not locked. All Config datums are locked by default, however if a component is registered
//! with storage that requires it to be mutable, the datum will be unlocked. This is important because it means that
//! a component with a [Config] parameter will not be executed until the underlying datum is locked.
//!
//! A config datum can be locked via two separate ways:
//! 1. A component calling [lock](ConfigMut::lock) on the config datum
//! 2. Automatically by the core when all components that can execute, have executed, and components still exist in
//!    the queue.
//!
//! Once a config datum is locked, it cannot be unlocked, and no further components that have a [`ConfigMut`] parameter
//! will be executed.
//!
//! ## Testing component parameters
//!
//! Enable the `mockall` feature on `patina` in your dev-dependencies to import `MockConfig` and
//! `MockCommands` from the [component prelude](super::prelude). Keep the mocks in the test and
//! borrow a fresh parameter for each call to `entry_point`.
//!
//! Check the configuration and its lock state after the writer returns. Unlike the dispatcher,
//! a direct call does not check that the configuration is locked before passing it to a reader.
//! Apply queued commands to [Storage] before looking up a service the component registered.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{
    cell::{Ref, RefCell, RefMut},
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

use alloc::{borrow::Cow, boxed::Box};

use crate::{
    component::{
        metadata::MetaData,
        service::IntoService,
        storage::{Deferred, Storage, UnsafeStorageCell},
    },
    uefi::runtime_services::StandardRuntimeServices,
};

use super::storage::ConfigRaw;

type ParamItem<'w, 'state, P> = <P as Param>::Item<'w, 'state>;

/// A parameter that can be used in a [Component](super::Component).
///
/// ## Safety
///
/// - implementor must ensure [`init_state`](Param::init_state) correctly registers all
///   [Storage] accesses used by [`get_param`](Param::get_param) with provided
///   [`MetaData`].
/// - implementor must ensure [`init_state`](Param::init_state) validates the [Storage]
///   accesses used by [`get_param`](Param::get_param) does not conflict with any other
///   registered accesses found in the [`MetaData`]. Panics are allowed if this is violated.
pub unsafe trait Param {
    /// Data for the parameter that persists across component execution attempts.
    type State: Send + Sync + 'static;

    /// The item type that is retrieved from the [Storage].
    type Item<'storage, 'state>;

    /// Retrieves the item from [Storage].
    ///
    /// ## Safety
    ///
    /// - caller must ensure the [Item](Param::Item)'s access requirement is registered with
    ///   the owning [Component](super::Component).
    unsafe fn get_param<'storage, 'state>(
        _state: &'state Self::State,
        _storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state>;

    /// Validates that [Item](Param::Item) exists and is in a state that can be retrieved
    /// from [Storage].
    fn validate(_state: &Self::State, _storage: UnsafeStorageCell) -> bool;

    /// A wrapper around [validate](Param::validate) that reports the type that failed validation.
    fn try_validate(state: &Self::State, storage: UnsafeStorageCell) -> Result<(), Cow<'static, str>> {
        if Self::validate(state, storage) {
            Ok(())
        } else {
            Err(Cow::from(alloc::format!("{} not available.", super::type_name::normalized::<Self>())))
        }
    }

    /// Initializes this Parameter's [State](Param::State).
    ///
    /// This is when the parameter should register its access requirements with the [`MetaData`]. See this module's
    /// top level documentation on how to properly register access requirements.
    ///
    /// Returns an error string explaining the reason for failure if initialization fails.
    fn init_state(storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>>;
}

/// A hidden marker for functions that consume their input (take `In` by value).
/// These functions can only be executed once since they take ownership.
#[doc(hidden)]
pub struct RunOnce;

/// A hidden marker for functions that borrow their input (take `&In` or `&mut In`).
/// These functions can be executed multiple times since they don't consume the input.
#[doc(hidden)]
pub struct RunMany;

/// A trait that must be implemented by all components that have input.
#[doc(hidden)]
pub trait ComponentInput: Sized {}

#[doc(hidden)]
impl ComponentInput for () {}

/// A trait that allows the implementor to define a function whose parameters can be automatically retrieved from the
/// underlying [Storage] before being immediately executed.
#[diagnostic::on_unimplemented(
    message = "The function signature does not meet the requirements.\n\n{Self}\n",
    note = "1. The first parameter must be Self, &Self, or &mut Self.",
    note = "2. The remaining parameters must implement patina::component::params::Param",
    note = "3. Only a function with up to 5 parameters, excluding self, is supported.",
    note = "4. The return type must be patina::error::Result<()>"
)]
pub trait ParamFunction<Marker>: Send + Sync + 'static {
    /// All parameters of the function that are retrievable from [Storage].
    type Param: Param;
    /// The first input type of the function, () if there is no special input type.
    type In: ComponentInput;
    /// The return type of the function.
    type Out;

    /// Runs the function with the given input and parameter values.
    fn run(&mut self, input: &mut Option<Self::In>, param_value: ParamItem<Self::Param>) -> Self::Out;
}

macro_rules! impl_param_function {
    ($($param:ident),*) => {
        #[allow(unused_variables)]
        #[allow(non_snake_case)]
        impl<Out, Func, $($param : Param),*> ParamFunction<fn($($param,)*)->Out> for Func
        where
            Func: Send + Sync + 'static,
            for<'a, 'b> &'a mut Func:
                FnMut($($param), *) -> Out +
                FnMut($(ParamItem<$param>),*) -> Out,
            Out: 'static,
        {
            type Param = ($($param,)*);
            type In = ();
            type Out = Out;
            fn run(&mut self, _input: &mut Option<()>, param_value: ParamItem<($($param,)*)>) -> Out {
                fn call_inner<Out, $($param),*>(
                    mut f: impl FnMut($($param),*) -> Out,
                    $($param: $param,)*
                ) -> Out {
                    f($($param),*)
                }
                let ($($param,)*) = param_value;
                call_inner(self, $($param),*)
            }
        }

        #[allow(unused_variables)]
        #[allow(non_snake_case)]
        impl<In, Out, Func, $($param: Param),*> ParamFunction<(RunOnce, fn(In, $($param,)*)->Out)> for Func
        where
            Func: Send + Sync + 'static,
            for <'a> &'a mut Func:
                FnMut(In, $($param),*) -> Out +
                FnMut(In, $(ParamItem<$param>),*) -> Out,
            In: ComponentInput + 'static,
            Out: 'static,
        {
            type Param = ($($param,)*);
            type In = In;
            type Out = Out;
            fn run(&mut self, input: &mut Option<In>, param_value: ParamItem<($($param,)*)>) -> Out {
                #[allow(clippy::too_many_arguments)]
                fn call_inner<In, Out, $($param,)*>(
                    mut f: impl FnMut(In, $($param),*) -> Out,
                    input: In,
                    $($param: $param,)*
                ) -> Out {
                    f(input, $($param),*)
                }
                let ($($param,)*) = param_value;
                call_inner(self, input.take().unwrap(), $($param),*)
            }
        }

        #[allow(unused_variables)]
        #[allow(non_snake_case)]
        impl<In, Out, Func, $($param: Param),*> ParamFunction<(RunMany, fn(&mut In, $($param,)*)->Out)> for Func
        where
            Func: Send + Sync + 'static,
            for <'a, 'b> &'a mut Func:
                FnMut(&'b mut In, $($param),*) -> Out +
                FnMut(&'b mut In, $(ParamItem<$param>),*) -> Out,
            In: ComponentInput + 'static,
            Out: 'static,
        {
            type Param = ($($param,)*);
            type In = In;
            type Out = Out;
            fn run(&mut self, input: &mut Option<In>, param_value: ParamItem<($($param,)*)>) -> Out {
                #[allow(clippy::too_many_arguments)]
                fn call_inner<In, Out, $($param,)*>(
                    mut f: impl FnMut(&mut In, $($param),*) -> Out,
                    input: &mut In,
                    $($param: $param,)*
                ) -> Out {
                    f(input, $($param),*)
                }
                let ($($param,)*) = param_value;
                call_inner(self, input.as_mut().unwrap(), $($param),*)
            }
        }

        #[allow(unused_variables)]
        #[allow(non_snake_case)]
        impl<In, Out, Func, $($param: Param),*> ParamFunction<(RunMany, fn(&In, $($param,)*)->Out)> for Func
        where
            Func: Send + Sync + 'static,
            for <'a, 'b> &'a mut Func:
                FnMut(&'b In, $($param),*) -> Out +
                FnMut(&'b In, $(ParamItem<$param>),*) -> Out,
            In: ComponentInput + 'static,
            Out: 'static,
        {
            type Param = ($($param,)*);
            type In = In;
            type Out = Out;
            fn run(&mut self, input: &mut Option<In>, param_value: ParamItem<($($param,)*)>) -> Out {
                #[allow(clippy::too_many_arguments)]
                fn call_inner<In, Out, $($param,)*>(
                    mut f: impl FnMut(&In, $($param),*) -> Out,
                    input: &In,
                    $($param: $param,)*
                ) -> Out {
                    f(input, $($param),*)
                }
                let ($($param,)*) = param_value;
                call_inner(self, input.as_ref().unwrap(), $($param),*)
            }
        }
    }
}

impl_param_function!();
impl_param_function!(T1);
impl_param_function!(T1, T2);
impl_param_function!(T1, T2, T3);
impl_param_function!(T1, T2, T3, T4);
impl_param_function!(T1, T2, T3, T4, T5);
impl_param_function!(T1, T2, T3, T4, T5, T6);

// SAFETY: Option<P> makes parameter P optional. Always validates as available (returns Some/None based
// on P::validate). Safe delegation to P::get_param when P validates successfully.
unsafe impl<P: Param> Param for Option<P> {
    type State = P::State;
    type Item<'storage, 'state> = Option<P::Item<'storage, 'state>>;

    unsafe fn get_param<'storage, 'state>(
        state: &'state Self::State,
        storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state> {
        // SAFETY: P::validate returned true, so P::get_param is safe to call with this state and storage.
        if P::validate(state, storage) { Some(unsafe { P::get_param(state, storage) }) } else { None }
    }

    fn validate(_state: &Self::State, _storage: UnsafeStorageCell) -> bool {
        // Always available
        true
    }

    fn init_state(storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        P::init_state(storage, meta)
    }
}

/// Test-owned configuration that remains inspectable after a component consumes its parameter.
///
/// Pass [`Self::as_config_mut`] to a component, then use [`Self::as_config`] and
/// [`Self::is_locked`] to check its changes. Dropping the mock frees the configuration.
///
/// Downstream tests must enable the `mockall` feature on `patina`.
///
/// ## Example
///
/// ```rust
/// use patina::component::prelude::{ConfigMut, MockConfig};
///
/// fn initialize(mut config: ConfigMut<u32>) {
///     *config += 1;
///     config.lock();
/// }
///
/// let mut config = MockConfig::new(41);
/// initialize(config.as_config_mut());
/// assert_eq!(*config.as_config(), 42);
/// assert!(config.is_locked());
/// ```
#[cfg(any(test, feature = "mockall"))]
#[derive(Debug)]
pub struct MockConfig<T: Default + 'static> {
    value: RefCell<ConfigRaw>,
    _marker: PhantomData<T>,
}

#[cfg(any(test, feature = "mockall"))]
impl<T: Default + 'static> MockConfig<T> {
    /// Creates an unlocked configuration with the supplied value.
    pub fn new(value: T) -> Self {
        Self { value: RefCell::new(ConfigRaw::new(false, Box::new(value))), _marker: PhantomData }
    }

    /// Borrows the current value for inspection, even if the component did not lock it.
    pub fn as_config(&self) -> Config<'_, T> {
        Config::from(self.value.borrow())
    }

    /// Borrows the configuration for a component that takes a [`ConfigMut`].
    ///
    /// # Panics
    ///
    /// Panics if a previous call to [`ConfigMut::lock`] locked the configuration.
    pub fn as_config_mut(&mut self) -> ConfigMut<'_, T> {
        let value = self.value.borrow_mut();
        assert!(!value.is_locked(), "Cannot borrow a locked configuration mutably");
        ConfigMut::from(value)
    }

    /// Returns whether the component called [`ConfigMut::lock`].
    pub fn is_locked(&self) -> bool {
        self.value.borrow().is_locked()
    }
}

/// An immutable configuration value registered with [Storage] prior to
/// [Component](super::Component) execution.
#[derive(Debug)]
pub struct Config<'c, T: Default + 'static> {
    value: Ref<'c, ConfigRaw>,
    _marker: PhantomData<T>,
}

impl<T: Default + 'static> Config<'_, T> {
    /// Creates an instance of Config by creating a `RefCell` and leaking it.
    ///
    /// This function is intended for testing purposes only. Dropping the returned value will cause a memory leak as
    /// the underlying (leaked) `RefCell` cannot be deallocated.
    ///
    /// ## Example
    /// ``` rust
    /// use patina::component::params::Config;
    ///
    /// fn my_component_to_test(config: Config<i32>) {
    ///     assert_eq!(*config, 42);
    /// }
    ///
    /// #[test]
    /// fn test_my_component() {
    ///     let config = Config::mock(42);
    ///     my_component_to_test(config);
    /// }
    /// ```
    #[allow(clippy::test_attr_in_doctest)]
    #[deprecated(note = "Use patina::component::params::MockConfig::as_config() instead")]
    pub fn mock(value: T) -> Self {
        let refcell: RefCell<ConfigRaw> = RefCell::new(ConfigRaw::new(true, Box::new(value)));
        let leaked = Box::leak(Box::new(refcell));
        Config { value: leaked.borrow(), _marker: PhantomData }
    }
}

impl<T: Default + 'static> Deref for Config<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value
            .downcast_ref()
            .unwrap_or_else(|| panic!("Config should be of type {}", super::type_name::normalized::<T>()))
    }
}

impl<'c, T: Default + 'static> From<Ref<'c, ConfigRaw>> for Config<'c, T> {
    fn from(value: Ref<'c, ConfigRaw>) -> Self {
        Self { value, _marker: PhantomData }
    }
}

// SAFETY: Config<T> parameter provides immutable access to locked configuration values.
// State tracks the config ID. Validates that config is locked before allowing access.
unsafe impl<T: Default + 'static> Param for Config<'_, T> {
    /// The id of the Config, so we can request it directly without converting T->id.
    type State = usize;
    type Item<'storage, 'state> = Config<'storage, T>;

    unsafe fn get_param<'storage, 'state>(
        lookup_id: &'state Self::State,
        storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state> {
        // SAFETY: lookup_id is the config ID validated by init_state and validate.
        // UnsafeStorageCell provides exclusive access to storage under Param protocol.
        Config::from(unsafe { storage.storage().get_raw_config(*lookup_id) })
    }

    // `Config` is only available if the underlying datum is locked.
    fn validate(state: &Self::State, storage: UnsafeStorageCell) -> bool {
        // SAFETY: accesses are correctly registered with storage, no conflicts
        unsafe { storage.storage() }.get_raw_config(*state).is_locked()
    }

    fn init_state(storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        let id = storage.add_config_default_if_not_present::<T>();

        if meta.access().has_writes_all_configs() {
            return Err(Cow::from(alloc::format!(
                "Config<{}> conflicts with a previous &mut Storage access.",
                super::type_name::normalized::<T>()
            )));
        }

        if meta.access().has_config_write(id) {
            return Err(Cow::from(alloc::format!(
                "Config<{0}> conflicts with a previous ConfigMut<{0}> access.",
                super::type_name::normalized::<T>()
            )));
        }

        meta.access_mut().add_config_read(id);
        Ok(id)
    }
}

/// A mutable configuration value registered with [Storage] prior to
/// [Component](super::Component) execution.
#[derive(Debug)]
pub struct ConfigMut<'c, T: Default + 'static> {
    value: RefMut<'c, ConfigRaw>,
    _marker: PhantomData<T>,
}

impl<T: Default + 'static> ConfigMut<'_, T> {
    /// Creates an instance of Config by creating a `RefCell` and leaking it.
    ///
    /// This function is intended for testing purposes only. Dropping the returned value will cause a memory leak as
    /// the underlying (leaked) `RefCell` cannot be deallocated.
    ///
    /// ## Example
    /// ``` rust
    /// use patina::component::params::ConfigMut;
    ///
    /// fn my_component_to_test(config: ConfigMut<i32>) {
    ///     assert_eq!(*config, 42);
    /// }
    ///
    /// #[test]
    /// fn test_my_component() {
    ///     let config = ConfigMut::mock(42);
    ///     my_component_to_test(config);
    /// }
    /// ```
    #[allow(clippy::test_attr_in_doctest)]
    #[deprecated(note = "Use the patina::component::params::MockConfig struct instead")]
    pub fn mock(value: T) -> Self {
        let refcell: RefCell<ConfigRaw> = RefCell::new(ConfigRaw::new(false, Box::new(value)));
        let leaked = Box::leak(Box::new(refcell));
        ConfigMut { value: leaked.borrow_mut(), _marker: PhantomData }
    }

    /// Locks the underlying datum, prevent any further changes and allowing [Config] to be used.
    pub fn lock(&mut self) {
        self.value.lock();
    }
}

impl<T: Default + 'static> Deref for ConfigMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value
            .downcast_ref()
            .unwrap_or_else(|| panic!("Config should be of type {}", super::type_name::normalized::<T>()))
    }
}

impl<T: Default + 'static> DerefMut for ConfigMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value
            .downcast_mut()
            .unwrap_or_else(|| panic!("Config should be of type {}", super::type_name::normalized::<T>()))
    }
}

impl<'c, T: Default + 'static> From<RefMut<'c, ConfigRaw>> for ConfigMut<'c, T> {
    fn from(value: RefMut<'c, ConfigRaw>) -> Self {
        Self { value, _marker: PhantomData }
    }
}

// SAFETY: ConfigMut<T> parameter provides mutable access to unlocked configuration values.
// State tracks the config ID. Validates that config is unlocked before allowing mutable access.
unsafe impl<T: Default + 'static> Param for ConfigMut<'_, T> {
    /// The id of the Config, so we can request it directly without converting T->id.
    type State = usize;
    type Item<'storage, 'state> = ConfigMut<'storage, T>;

    unsafe fn get_param<'storage, 'state>(
        lookup_id: &'state Self::State,
        storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state> {
        // SAFETY: lookup_id is the config ID validated by init_state and validate.
        // UnsafeStorageCell provides exclusive mutable access to storage under Param protocol.
        ConfigMut::from(unsafe { storage.storage().get_raw_config_mut(*lookup_id) })
    }

    // `ConfigMut` is only available if the underlying datum is not locked.
    fn validate(state: &Self::State, storage: UnsafeStorageCell) -> bool {
        // SAFETY: accesses are correctly registered with storage, no conflicts
        !unsafe { storage.storage() }.get_raw_config(*state).is_locked()
    }

    fn init_state(storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        let id = storage.add_config_default_if_not_present::<T>();
        // All config is locked by default. We only unlock it (like below) when a component is detected that needs
        // it to be mutable.
        storage.unlock_config(id);

        if meta.access().has_writes_all_configs() {
            return Err(Cow::from(alloc::format!(
                "ConfigMut<{}> conflicts with a previous &mut Storage access.",
                super::type_name::normalized::<T>()
            )));
        }

        if meta.access().has_reads_all_configs() {
            return Err(Cow::from(alloc::format!(
                "ConfigMut<{}> conflicts with a previous &Storage access.",
                super::type_name::normalized::<T>()
            )));
        }

        if meta.access().has_config_write(id) {
            return Err(Cow::from(alloc::format!(
                "ConfigMut<{0}> conflicts with a previous ConfigMut<{0}> access.",
                super::type_name::normalized::<T>()
            )));
        }

        if meta.access().has_config_read(id) {
            return Err(Cow::from(alloc::format!(
                "ConfigMut<{0}> conflicts with a previous Config<{0}> access.",
                super::type_name::normalized::<T>()
            )));
        }

        meta.access_mut().add_config_write(id);
        Ok(id)
    }
}

/// Test-owned command queue that retains commands after a component returns.
///
/// Pass [`Self::as_commands`] to the component, then call [`Self::apply`] to inspect the
/// resulting configurations and services in [`Storage`]. Dropping the mock discards any
/// unapplied commands.
///
/// Downstream tests must enable the `mockall` feature on `patina`.
///
/// ## Example
///
/// ```rust
/// use patina::component::{Storage, prelude::*};
///
/// fn publish(mut config: ConfigMut<u32>, mut commands: Commands) {
///     *config += 1;
///     commands.add_config(*config);
/// }
///
/// let mut config = MockConfig::new(41);
/// let mut commands = MockCommands::default();
/// publish(config.as_config_mut(), commands.as_commands());
///
/// let mut storage = Storage::new();
/// assert!(!commands.is_empty());
/// commands.apply(&mut storage);
/// assert_eq!(*storage.get_config::<u32>().unwrap(), 42);
/// assert!(commands.is_empty());
/// ```
#[cfg(any(test, feature = "mockall"))]
#[derive(Debug, Default)]
pub struct MockCommands {
    queue: Deferred,
}

#[cfg(any(test, feature = "mockall"))]
impl MockCommands {
    /// Borrows the queue for a component that takes [`Commands`].
    pub fn as_commands(&mut self) -> Commands<'_> {
        Commands { queue: &mut self.queue }
    }

    /// Returns whether there are no pending commands.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Drains the queue, applying each command to `storage` in insertion order.
    pub fn apply(&mut self, storage: &mut Storage) {
        self.queue.apply(storage);
    }
}

/// A Command queue to apply structural changes to [Storage] sometime after component execution has completed.
///
/// Allows for a non-conflicting way to manipulate [`Storage`] while also accessing parameters that would be in conflict
/// with [`Storage`] access, such as [`Config`] and [`ConfigMut`] by deferring structural manipulation of [`Storage`]
/// until sometime after the component has executed.
///
/// **Prefer using this over using [Storage] directly in a component.**
///
/// As an example, a component with the interface `fn(&mut Storage, Config<i32>) -> Result<()>` would
/// normally be in conflict, as it allows for the usage of [`Storage::add_config`], which could invalidate the requested
/// `Config<i32>` parameter.
pub struct Commands<'storage> {
    queue: &'storage mut Deferred,
}

impl Commands<'_> {
    /// Adds a config to storage sometime after the component has been executed.
    pub fn add_config<C: Default + 'static>(&mut self, config: C) {
        self.queue.add_command(move |storage| {
            storage.add_config(config);
        });
    }

    /// Adds a service to storage sometime after the component has been executed.
    pub fn add_service<S: IntoService + 'static>(&mut self, service: S) {
        self.queue.add_command(move |storage| {
            storage.add_service(service);
        });
    }

    /// Creates an instance of Commands that will never apply any commands to the storage.
    ///
    /// This function is intended for testing purposes only. Dropping the returned value will cause a memory leak as
    /// the underlying (leaked) Vec cannot be deallocated.
    ///
    /// ## Example
    /// ``` rust
    /// use patina::component::params::Commands;
    ///
    /// fn my_component_to_test(mut commands: Commands) {
    ///     commands.add_config(42);
    /// }
    ///
    /// #[test]
    /// fn test_my_component() {
    ///     my_component_to_test(Commands::mock());
    /// }
    /// ```
    #[allow(clippy::test_attr_in_doctest)]
    #[deprecated(note = "Use the patina::component::params::MockCommands struct instead")]
    pub fn mock() -> Self {
        Commands { queue: Box::leak(Box::new(Deferred::default())) }
    }

    /// Returns if the queue is empty.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

// SAFETY: Commands parameter provides access to the deferred command queue.
// Deferred queue access is tracked in MetaData to prevent conflicts.
unsafe impl Param for Commands<'_> {
    type State = ();
    type Item<'storage, 'state> = Commands<'storage>;

    /// SAFETY: Deferred access is properly registered with the component's metadata.
    unsafe fn get_param<'storage, 'state>(
        _state: &'state Self::State,
        storage: UnsafeStorageCell<'storage>,
    ) -> Self::Item<'storage, 'state> {
        // SAFETY: Deferred queue access is properly registered with the component's metadata
        // via init_state. UnsafeStorageCell provides exclusive mutable access to storage.
        Commands { queue: unsafe { storage.storage_mut().deferred() } }
    }

    fn validate(_state: &Self::State, _storage: UnsafeStorageCell) -> bool {
        true
    }

    fn init_state(_storage: &mut Storage, meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        if meta.access().has_deferred() {
            return Err(Cow::from("Commands conflicts with a previous Commands access."));
        }

        meta.access_mut().deferred();
        Ok(())
    }
}

// SAFETY: StandardRuntimeServices parameter provides access to runtime services.
// Access is validated and no mutation tracking needed for immutable service access.
unsafe impl Param for StandardRuntimeServices {
    type State = ();
    type Item<'storage, 'state> = Self;

    unsafe fn get_param<'state>(
        _state: &'state Self::State,
        storage: UnsafeStorageCell<'_>,
    ) -> Self::Item<'static, 'state> {
        // SAFETY: Runtime services are immutably borrowed from storage.
        // Clone creates a new service handle without violating borrowing rules.
        StandardRuntimeServices::clone(unsafe { storage.storage().runtime_services() })
    }

    fn validate(_state: &Self::State, storage: UnsafeStorageCell) -> bool {
        // SAFETY: Storage access is valid - UnsafeStorageCell ensures proper synchronization.
        unsafe { storage.storage() }.runtime_services().is_init()
    }

    fn init_state(_storage: &mut Storage, _meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        Ok(())
    }
}

/// A UEFI handle that can be used in various UEFI boot service calls.
///
/// This is commonly used as the parent image handle for `LoadImage()` calls when loading
/// boot applications. Per the UEFI specification, the parent image handle must be a valid
/// image handle (one that has the `LoadedImage` protocol installed).
///
/// **Note:** This handle is the DXE Core's image handle, shared across all components. It
/// should not be used as a `DriverBindingHandle` in `EFI_DRIVER_BINDING_PROTOCOL`, as
/// multiple components sharing the same agent handle will conflict with protocol open/close
/// tracking in the UEFI driver model.
///
/// ## Example
///
/// ```rust,ignore
/// use patina::component::{component, params::Handle};
/// use patina::component::service::{Service, uefi_services::image::ImageServices};
/// use patina::error::Result;
///
/// struct BootLoader;
///
/// #[component]
/// impl BootLoader {
///     fn entry_point(self, images: Service<ImageServices>, image_handle: Handle, pe_image: &[u8]) -> Result<()> {
///         // Use image_handle as the parent when loading a boot application
///         let loaded_image = images.load_image(*image_handle, pe_image)?;
///         Ok(())
///     }
/// }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Handle {
    handle: crate::standard::efi::Handle,
}

impl Handle {
    /// Creates a mock Handle for testing purposes.
    #[cfg(any(test, feature = "mockall"))]
    pub fn mock(handle: crate::standard::efi::Handle) -> Self {
        Self { handle }
    }
}

impl core::ops::Deref for Handle {
    type Target = crate::standard::efi::Handle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

// SAFETY: Handle parameter provides access to the DXE Core's image handle.
// Access is validated by checking if the handle has been set in storage.
unsafe impl Param for Handle {
    type State = ();
    type Item<'storage, 'state> = Self;

    unsafe fn get_param<'state>(
        _state: &'state Self::State,
        storage: UnsafeStorageCell<'_>,
    ) -> Self::Item<'static, 'state> {
        // SAFETY: Image handle is immutably borrowed from storage.
        // validate() ensures the handle is set before get_param is called.
        let handle = unsafe { storage.storage() }.image_handle().expect("image_handle validated as Some in validate()");
        Handle { handle }
    }

    fn validate(_state: &Self::State, storage: UnsafeStorageCell) -> bool {
        // Safety: Storage access is valid - UnsafeStorageCell ensures proper synchronization.
        unsafe { storage.storage() }.image_handle().is_some()
    }

    fn init_state(_storage: &mut Storage, _meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
        Ok(())
    }
}

macro_rules! impl_component_param_tuple {
    ($($param: ident), *) => {
        #[allow(non_snake_case)]
        #[allow(clippy::unused_unit)]
        // SAFETY: Tuple parameter delegates to each component parameter's Param impl.
        // Each parameter's safety guarantees are preserved through delegation.
        unsafe impl<$($param: Param),*> Param for ($($param,)*) {
            type State = ($($param::State,)*);
            type Item<'storage, 'state> = ($($param::Item::<'storage, 'state>,)*);

            unsafe fn get_param<'storage, 'state>(state: &'state  Self::State, _storage: UnsafeStorageCell<'storage>) -> Self::Item<'storage, 'state> {
                let ($($param,)*) = state;
                #[allow(unused_unsafe)]
                ($(
                    // SAFETY: Each parameter's get_param is called with its validated state.
                    // Caller ensures state is validated and storage access is exclusive.
                    unsafe { $param::get_param($param, _storage) },
                )*)
            }

            fn try_validate(state: &Self::State, _storage: UnsafeStorageCell) -> Result<(), Cow<'static, str>> {
                let ($($param,)*) = state;
                $(
                    $param::try_validate($param, _storage)?;
                )*
                Ok(())
            }

            fn validate(state: &Self::State, storage: UnsafeStorageCell) -> bool {
                Self::try_validate(state, storage).is_ok()
            }

            fn init_state(_storage: &mut Storage, _meta: &mut MetaData) -> Result<Self::State, Cow<'static, str>> {
                Ok(($($param::init_state(_storage, _meta)?,)*))
            }
        }
    }
}

impl_component_param_tuple!();
impl_component_param_tuple!(T1);
impl_component_param_tuple!(T1, T2);
impl_component_param_tuple!(T1, T2, T3);
impl_component_param_tuple!(T1, T2, T3, T4);
impl_component_param_tuple!(T1, T2, T3, T4, T5);
impl_component_param_tuple!(T1, T2, T3, T4, T5, T6);

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::sync::atomic::AtomicBool;

    use crate::{
        base::error::Result,
        component::{IntoComponent, component, storage::Storage},
    };

    use crate as patina;

    use super::*;

    #[test]
    fn test_mock_config_retains_changes_across_component_calls() {
        fn increment(mut config: ConfigMut<i32>) {
            *config += 1;
        }

        let mut config = MockConfig::new(42);
        increment(config.as_config_mut());
        assert_eq!(*config.as_config(), 43);
        assert!(!config.is_locked());

        increment(config.as_config_mut());
        assert_eq!(*config.as_config(), 44);
    }

    #[test]
    #[should_panic(expected = "Cannot borrow a locked configuration mutably")]
    fn test_mock_config_rejects_mutable_access_after_lock() {
        let mut config = MockConfig::new(42);
        config.as_config_mut().lock();
        let _ = config.as_config_mut();
    }

    #[test]
    fn test_mock_params_retain_config_and_defer_registration_until_applied() {
        #[derive(IntoService)]
        #[service(Counter)]
        struct Counter(u32);

        struct Publisher;

        #[component]
        impl Publisher {
            fn entry_point(self, mut config: ConfigMut<u32>, mut commands: Commands) -> Result<()> {
                *config += 1;
                config.lock();
                commands.add_config(*config);
                commands.add_service(Counter(*config));
                Ok(())
            }
        }

        let mut config = MockConfig::new(41);
        let mut commands = MockCommands::default();
        let mut storage = Storage::new();
        Publisher.entry_point(config.as_config_mut(), commands.as_commands()).unwrap();

        assert!(config.is_locked());
        assert_eq!(*config.as_config(), 42);
        assert!(!commands.is_empty());
        assert!(storage.get_config::<u32>().is_none());
        assert!(storage.get_service::<Counter>().is_none());

        commands.apply(&mut storage);
        assert_eq!(*storage.get_config::<u32>().unwrap(), 42);
        assert_eq!(storage.get_service::<Counter>().unwrap().0, 42);
        assert!(commands.is_empty());

        let mut other = Storage::new();
        commands.apply(&mut other);
        assert!(other.get_config::<u32>().is_none());
        assert!(other.get_service::<Counter>().is_none());
    }

    #[test]
    fn test_dropping_mocks_releases_config_and_unapplied_commands() {
        use alloc::rc::Rc;

        let value = Rc::new(42);
        {
            let mut config = MockConfig::new(Rc::clone(&value));
            let mut commands = MockCommands::default();
            commands.as_commands().add_config(Rc::clone(&config.as_config_mut()));
        }
        assert_eq!(Rc::strong_count(&value), 1);
    }

    #[test]
    #[allow(deprecated)]
    fn test_deprecated_mocks_still_supply_component_parameters() {
        fn component(mut config: ConfigMut<i32>, mut commands: Commands) {
            *config += 1;
            assert_eq!(*config, 43);
            commands.add_config(*config);
            assert!(!commands.is_empty());
        }

        assert_eq!(*Config::mock(42), 42);
        component(ConfigMut::mock(42), Commands::mock());
    }

    #[test]
    fn test_config_deref() {
        fn my_fn(cfg: Config<i32>) {
            assert_eq!(*cfg, 42);
        }

        let config = MockConfig::new(42);

        my_fn(config.as_config());
    }

    #[test]
    fn test_config_can_be_accessed_when_locked() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        // Config::init_state adds config which is locked by default
        let id = Config::<i32>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(Config::<i32>::try_validate(&id, (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - Config parameter is available in storage.
        assert_eq!(0_i32, unsafe { *Config::<i32>::get_param(&id, cell_storage) });
    }

    #[test]
    fn test_config_cannot_be_accessed_while_unlocked() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        // ConfigMut will keep config unlocked
        let id = ConfigMut::<i32>::init_state(&mut storage, &mut mock_metadata).unwrap();

        // Trying to access it with config, validation should fail because it is unlocked.
        assert!(
            Config::<i32>::try_validate(&id, (&storage).into())
                .is_err_and(|err| err == "patina::component::params::Config<i32> not available.")
        );
    }

    #[test]
    fn test_config_mut_cannot_be_accessed_while_locked() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        // Config::init_state adds config which is locked by default, so ConfigMut cannot access it
        let id = Config::<i32>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(
            ConfigMut::<i32>::try_validate(&id, (&storage).into())
                .is_err_and(|err| err == "patina::component::params::ConfigMut<i32> not available.")
        );
    }

    #[test]
    fn test_config_mut_can_always_be_retrieved_while_unlocked() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        let id = ConfigMut::<i32>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(ConfigMut::<i32>::try_validate(&id, (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - ConfigMut parameter is available in storage.
        assert_eq!(0_i32, unsafe { *ConfigMut::<i32>::get_param(&id, cell_storage) });
    }

    #[test]
    fn test_config_mut_lock_fn_prevents_future_config_mut_access() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        let id = ConfigMut::<i32>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(ConfigMut::<i32>::try_validate(&id, (&storage).into()).is_ok());

        storage.get_config_mut::<i32>().unwrap().lock();

        assert!(ConfigMut::<i32>::try_validate(&id, (&storage).into()).is_err());
    }

    #[test]
    fn test_storage_can_always_be_retrieved() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        <&Storage as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(<&Storage as Param>::try_validate(&(), (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - Storage parameter has been validated.
        // does not panic
        let _ = unsafe { <&Storage as Param>::get_param(&(), cell_storage) };
    }

    #[test]
    fn test_storage_mut_can_always_be_retrieved() {
        let mut storage = Storage::new();
        let mut mock_metadata = MetaData::new::<i32>();

        <&mut Storage as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();

        assert!(<&mut Storage as Param>::try_validate(&(), (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - Storage parameter has been validated.
        // does not panic
        let _ = unsafe { <&mut Storage as Param>::get_param(&(), cell_storage) };
    }

    #[test]
    fn test_runtime_services_fails_to_validate_when_null() {
        let mut storage = Storage::default(); // runtime_services is an empty pointer
        let mut mock_metadata = MetaData::new::<i32>();

        <StandardRuntimeServices as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
        assert_eq!(
            Err(Cow::from("patina::uefi::runtime_services::StandardRuntimeServices not available.")),
            <StandardRuntimeServices as Param>::try_validate(&(), (&storage).into())
        );
    }

    #[test]
    fn test_runtime_services_can_be_retrieved() {
        let mut storage = Storage::default();
        let mut mock_metadata = MetaData::new::<i32>();

        let mut mock_rt = core::mem::MaybeUninit::<crate::standard::efi::RuntimeServices>::zeroed();
        storage.set_runtime_services(StandardRuntimeServices::new(mock_rt.as_mut_ptr()));

        <StandardRuntimeServices as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
        assert!(<StandardRuntimeServices as Param>::try_validate(&(), (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - StandardRuntimeServices parameter has been validated.
        // does not panic
        let _ = unsafe { <StandardRuntimeServices as Param>::get_param(&(), cell_storage) };
    }

    #[test]
    fn test_handle_fails_to_validate_when_not_set() {
        let mut storage = Storage::default(); // image_handle is None
        let mut mock_metadata = MetaData::new::<i32>();

        <Handle as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
        assert_eq!(
            Err(Cow::from("patina::component::params::Handle not available.")),
            <Handle as Param>::try_validate(&(), (&storage).into())
        );
    }

    #[test]
    fn test_handle_can_be_retrieved() {
        let mut storage = Storage::default();
        let mut mock_metadata = MetaData::new::<i32>();

        let mock_handle = 0x1234usize as crate::standard::efi::Handle;
        storage.set_image_handle(mock_handle);

        <Handle as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
        assert!(<Handle as Param>::try_validate(&(), (&storage).into()).is_ok());

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - Handle parameter has been validated.
        let handle = unsafe { <Handle as Param>::get_param(&(), cell_storage) };
        assert_eq!(*handle, mock_handle);
    }

    #[test]
    fn test_option_returns_none_when_underlying_param_is_unavailable() {
        let mut storage = Storage::default();
        let mut mock_meadata = MetaData::new::<i32>();

        <Option<StandardRuntimeServices> as Param>::init_state(&mut storage, &mut mock_meadata).unwrap();
        assert!(<Option<StandardRuntimeServices> as Param>::try_validate(&(), (&storage).into()).is_ok());
        // SAFETY: Test code - Option<StandardRuntimeServices> parameter has been validated.
        assert!(unsafe { <Option<StandardRuntimeServices> as Param>::get_param(&(), (&storage).into()).is_none() });
    }

    #[test]
    fn test_option_returns_underlying_param() {
        let mut storage = Storage::default();
        let mut mock_metadata = MetaData::new::<i32>();
        storage.add_config(42u32);

        let state = <Option<Config<u32>> as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
        assert!(<Option<Config<u32>> as Param>::try_validate(&state, (&storage).into()).is_ok());
        // SAFETY: Test code - Option<Config<u32>> parameter has been validated.
        assert!(unsafe {
            <Option<Config<u32>> as Param>::get_param(&state, (&storage).into()).is_some_and(|v| *v == 42)
        });
    }

    #[test]
    fn test_try_validate_on_tuple_returns_underlying_param_type_not_full_tuple_name() {
        let mut storage = Storage::default();
        let mut mock_meadata = MetaData::new::<i32>();
        <(StandardRuntimeServices, Config<i32>) as Param>::init_state(&mut storage, &mut mock_meadata).unwrap();
        assert!(!<(StandardRuntimeServices, Config<i32>) as Param>::validate(&((), 0), (&storage).into()));
        assert_eq!(
            Err(Cow::from("patina::uefi::runtime_services::StandardRuntimeServices not available.")),
            <(StandardRuntimeServices, Config<i32>) as Param>::try_validate(&((), 1), (&storage).into())
        );
    }

    #[test]
    fn test_get_commands() {
        let mut storage = Storage::default();
        let mut mock_metadata = MetaData::new::<i32>();

        {
            <Commands as Param>::init_state(&mut storage, &mut mock_metadata).unwrap();
            assert!(<Commands as Param>::try_validate(&(), (&storage).into()).is_ok());

            let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
            // SAFETY: Test code - Commands parameter has been validated.
            let mut commands = unsafe { <Commands as Param>::get_param(&(), cell_storage) };
            assert!(commands.is_empty());
            commands.add_config(42i32);
        }

        let cell_storage = UnsafeStorageCell::new_mutable(&mut storage);
        // SAFETY: Test code - Commands parameter has been validated and storage is mutable.
        let commands = unsafe { <Commands as Param>::get_param(&(), cell_storage) };
        assert!(!commands.is_empty());
    }

    #[test]
    fn test_deferred_commands_are_applied() {
        trait TestService {
            #[allow(dead_code)]
            fn test(self);
        }

        #[derive(IntoService)]
        #[service(dyn TestService)]
        struct TestServiceImpl;
        impl TestService for TestServiceImpl {
            #[allow(dead_code)]
            fn test(self) {
                // do nothing
            }
        }

        struct TestComponent;

        #[component]
        impl TestComponent {
            fn entry_point(self, mut cmds: Commands) -> Result<()> {
                cmds.add_config(42i32);
                cmds.add_service(TestServiceImpl);
                Ok(())
            }
        }

        let mut storage = Storage::new();

        let mut component = TestComponent.into_component();
        component.initialize(&mut storage);
        assert!(storage.get_config::<i32>().is_none());
        assert_eq!(component.run(&mut storage), Ok(true));

        assert!(storage.get_config::<i32>().is_none());
        assert!(storage.get_service::<dyn TestService>().is_none());

        storage.apply_deferred();
        assert_eq!(*(storage.get_config::<i32>().unwrap()), 42);
        assert!(storage.get_service::<dyn TestService>().is_some());
    }

    #[test]
    /// Ensure the common story of "Create service from Config" works
    fn test_deferred_and_config_compatibility() {
        struct TestComponent;

        #[component]
        impl TestComponent {
            fn entry_point(self, _cmds: Commands, _config: Config<i32>, _config2: ConfigMut<u32>) -> Result<()> {
                Ok(())
            }
        }

        let mut storage = Storage::new();

        let mut component = TestComponent.into_component();
        component.initialize(&mut storage);
    }

    #[test]
    fn test_param_function_consume_self_runs_successfully() {
        static DID_RUN: AtomicBool = AtomicBool::new(false);

        struct TestComponent;

        #[component]
        impl TestComponent {
            fn entry_point(self) -> Result<()> {
                DID_RUN.store(true, core::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let mut storage = Storage::new();

        let mut component = TestComponent.into_component();
        component.initialize(&mut storage);
        assert_eq!(component.run(&mut storage), Ok(true));
        assert!(DID_RUN.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_param_function_consume_ref_self_runs_successfully() {
        static DID_RUN: AtomicBool = AtomicBool::new(false);

        struct TestComponent;

        #[component]
        impl TestComponent {
            fn entry_point(&self) -> Result<()> {
                DID_RUN.store(true, core::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let mut storage = Storage::new();

        let mut component = TestComponent.into_component();
        component.initialize(&mut storage);
        assert_eq!(component.run(&mut storage), Ok(true));
        assert!(DID_RUN.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_param_function_consume_mut_ref_self_runs_successfully() {
        static DID_RUN: AtomicBool = AtomicBool::new(false);

        struct TestComponent;

        #[component]
        impl TestComponent {
            fn entry_point(&mut self) -> Result<()> {
                DID_RUN.store(true, core::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let mut storage = Storage::new();

        let mut component = TestComponent.into_component();
        component.initialize(&mut storage);
        assert_eq!(component.run(&mut storage), Ok(true));
        assert!(DID_RUN.load(core::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_config_param_conflict_scenarios() {
        // Scenario 1: `&mut Storage` conflicts with `Config<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<&mut Storage as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <Config<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "Config<i32> conflicts with a previous &mut Storage access."
        );

        // Scenario 2: `ConfigMut<T>`` conflicts with `Config<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <Config<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "Config<i32> conflicts with a previous ConfigMut<i32> access."
        );
    }

    #[test]
    fn test_config_mut_param_conflict_scenarios() {
        // Scenario 1: `&mut Storage` conflicts with `ConfigMut<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<&mut Storage as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "ConfigMut<i32> conflicts with a previous &mut Storage access."
        );

        // Scenario 2: `&Storage` conflicts with `ConfigMut<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<&Storage as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "ConfigMut<i32> conflicts with a previous &Storage access."
        );

        // Scenario 3: `Config<T>` conflicts with `ConfigMut<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<Config<i32> as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "ConfigMut<i32> conflicts with a previous Config<i32> access."
        );

        // Scenario 4: `ConfigMut<T>` conflicts with `ConfigMut<T>`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <ConfigMut<i32> as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "ConfigMut<i32> conflicts with a previous ConfigMut<i32> access."
        );
    }

    #[test]
    fn test_commands_conflict_scenarios() {
        // Scenario 1: `Commands` conflicts with `Commands`
        let mut storage = Storage::new();
        let mut metadata = MetaData::new::<i32>();
        assert!(<Commands as Param>::init_state(&mut storage, &mut metadata).is_ok());
        assert_eq!(
            <Commands as Param>::init_state(&mut storage, &mut metadata).unwrap_err(),
            "Commands conflicts with a previous Commands access."
        );
    }

    #[test]
    fn test_nested_tuple_params() {
        use crate::component::prelude::Service;

        #[derive(IntoService)]
        #[service(S1)]
        struct S1;

        #[derive(IntoService)]
        #[service(S2)]
        struct S2;

        #[derive(IntoService)]
        #[service(S3)]
        struct S3;

        #[derive(IntoService)]
        #[service(S4)]
        struct S4;

        #[derive(IntoService)]
        #[service(S5)]
        struct S5;

        #[derive(IntoService)]
        #[service(S6)]
        struct S6;

        #[derive(IntoService)]
        #[service(S7)]
        struct S7;

        type Arguments = (Service<S1>, Service<S2>, Service<S3>, Service<S4>, Service<S5>, Service<S6>);

        struct Component;

        static DID_RUN: AtomicBool = AtomicBool::new(false);
        #[component]
        impl Component {
            fn entry_point(self, _args: Arguments, _other: Service<S7>) -> Result<()> {
                DID_RUN.store(true, core::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        DID_RUN.store(false, core::sync::atomic::Ordering::SeqCst);
        let mut storage = Storage::new();

        storage.add_service(S1);
        storage.add_service(S2);
        storage.add_service(S3);
        storage.add_service(S4);
        storage.add_service(S5);
        // S6 is intentionally unavailable.
        storage.add_service(S7);

        let mut component = Component.into_component();
        assert!(component.initialize(&mut storage));

        assert_eq!(component.run(&mut storage), Ok(false));
        assert!(!DID_RUN.load(core::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            component.metadata().error_message(),
            Some(Cow::from(alloc::format!(
                "{} not available.",
                crate::component::type_name::normalized::<Service<S6>>()
            )))
        );

        storage.add_service(S6);
        assert_eq!(component.run(&mut storage), Ok(true));
        assert!(DID_RUN.load(core::sync::atomic::Ordering::SeqCst));
    }
}
