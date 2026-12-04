//! DXE Core
//!
//! A pure rust implementation of the UEFI DXE Core. Please review the getting started documentation at
//! <https://OpenDevicePartnership.github.io/patina/> for more information.
//!
//! ## Examples
//!
//! ```rust
//! # use core::ffi::c_void;
//! # use patina_dxe_core::*;
//! # use patina_ffs_extractors::NullSectionExtractor;
//! # #[derive(Default)]
//! # struct ExampleComponent;
//! # #[patina::component::component]
//! # impl ExampleComponent {
//! #     fn entry_point(self) -> patina::error::Result<()> { Ok(()) }
//! # }
//! struct ExamplePlatform;
//!
//! impl ComponentInfo for ExamplePlatform {
//!   fn configs(mut add: Add<Config>) {
//!     add.config(32u32);
//!     add.config(true);
//!   }
//!
//!   fn components(mut add: Add<Component>) {
//!     add.component(ExampleComponent::default());
//!   }
//! }
//!
//! impl MemoryInfo for ExamplePlatform {
//!   fn prioritize_32_bit_memory() -> bool {
//!     true
//!   }
//! }
//!
//! impl CpuInfo for ExamplePlatform {
//!   #[cfg(target_arch = "aarch64")]
//!   fn gic_bases() -> GicBases {
//!     /// SAFETY: gicd and gicr bases correctly point to the register spaces.
//!     /// SAFETY: Access to these registers is exclusive to this struct instance.
//!     unsafe { GicBases::new(0x0, 0x0) }
//!   }
//! }
//!
//! impl PlatformInfo for ExamplePlatform {
//!   type MemoryInfo = Self;
//!   type CpuInfo = Self;
//!   type ComponentInfo = Self;
//!   type Extractor = NullSectionExtractor;
//!   const UEFI_SPEC_VERSION: patina::UefiSpecVersion = patina::UefiSpecVersion::V2_11;
//! }
//!
//! static CORE: Core<ExamplePlatform> = Core::new(NullSectionExtractor);
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
// `c_variadic` is stable in Rust 1.99+ but still required to build on the MSRV.
// When the MSRV is updated to >=1.99, `allow(stable_features)` and `feature(c_variadic)`
// can be removed.
#![allow(stable_features)]
#![feature(c_variadic)]
#![feature(allocator_api)]
#![cfg_attr(coverage, feature(coverage_attribute))]

extern crate alloc;

use alloc::boxed::Box;

mod allocator;
mod compat_memory_manager;
mod component_dispatcher;
mod config_tables;
mod cpu;
#[cfg(feature = "debugger_reload")]
mod debugger_reload;
mod decompress;
mod driver_services;
mod dxe_dispatch_service;
mod dxe_services;
mod event_db;
mod events;
mod filesystems;
#[cfg(fuzzing)]
pub mod fuzz;
mod gcd;
mod memory_attributes_protocol;
mod memory_bin;
mod memory_manager;
mod misc_boot_services;
mod pecoff;
mod performance;
mod pi_dispatcher;
mod protocol_db;
mod protocols;
mod runtime;
mod systemtables;
mod tpl_mutex;
mod uefi_services;

#[cfg(test)]
pub use {component_dispatcher::MockComponentInfo, cpu::MockCpuInfo};

pub use component_dispatcher::{Add, Component, ComponentInfo, Config, Service};
pub use cpu::{CpuInfo, ExceptionContext, ExceptionContextX64, ExceptionType, GicBases, InterruptHandler};

use spin::Once;

#[cfg(test)]
#[macro_use]
#[cfg_attr(coverage, coverage(off))]
pub mod test_support;

#[cfg_attr(coverage, coverage(off))]
mod core_patina_tests;

use core::{
    ffi::c_void,
    num::NonZeroUsize,
    ptr::{self, NonNull},
};

use compat_memory_manager::CoreCompatMemoryManager;
use cpu::DxeInterruptManager;
use gcd::SpinLockedGcd;
use memory_manager::CoreMemoryManager;
use patina::component::service::uefi_services::{
    config_table::ConfigurationTableServices, driver_model::driver::DriverServices, event::EventServices,
    image::ImageServices, protocol::ProtocolServices, timer_event::TimerEventServices, timing::TimingServices,
    tpl::TplServices,
};
use patina::{UefiSpecVersion, log_debug_assert, standard::efi};
use patina::{
    component::{IntoComponent, service::performance::PerformanceManager},
    error::{self, Result},
    performance::config::PerformanceConfig,
    pi::{
        hob::{HobList, get_pi_hob_list_size},
        protocol::{bds, status_code},
        status_code::{EFI_PROGRESS_CODE, EFI_SOFTWARE_DXE_CORE, EFI_SW_DXE_CORE_PC_HANDOFF_TO_NEXT},
    },
    uefi::runtime_services::StandardRuntimeServices,
};
use patina_ffs::section::SectionExtractor;
use protocols::PROTOCOL_DB;

use crate::{
    component_dispatcher::ComponentDispatcher, config_tables::memory_attributes_table, performance::CorePerformance,
    pi_dispatcher::PiDispatcher, tpl_mutex::TplMutex,
};

#[doc(hidden)]
#[macro_export]
macro_rules! ensure {
    ($condition:expr, $err:expr) => {{
        if !($condition) {
            error!($err);
        }
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! error {
    ($err:expr) => {{
        return Err($err.into()).into();
    }};
}

pub(crate) static GCD: SpinLockedGcd = SpinLockedGcd::new(Some(events::gcd_map_change));

/// Useful for offline inspection (like debugging) to determine core version.
#[used]
static DXE_CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A trait to be implemented by the platform to provide configuration values and types related to memory management
/// to be used directly by the Patina DXE Core.
///
/// ## Example
///
/// ```rust
/// use patina_dxe_core::*;
///
/// struct ExamplePlatform;
///
/// impl MemoryInfo for ExamplePlatform {
///   fn prioritize_32_bit_memory() -> bool {
///     true
///   }
/// }
#[cfg_attr(test, mockall::automock)]
pub trait MemoryInfo {
    /// Informs the core that it should prioritize allocating 32-bit memory when not otherwise specified.
    ///
    /// This should only be used as a workaround in environments where address width bugs exist in uncontrollable
    /// dependent software. For example, when booting to an OS that erroneously stores UEFI allocated addresses
    /// greater than 32-bits in a 32-bit variable.
    #[inline(always)]
    fn prioritize_32_bit_memory() -> bool {
        false
    }
}

/// A trait to be implemented by the platform to provide configuration values and types to be used directly by the
/// Patina DXE Core.
///
/// ## Example
///
/// ```rust
/// use patina_dxe_core::*;
///
/// struct ExamplePlatform;
///
/// // An example of using the default subsystem implementations.
/// impl PlatformInfo for ExamplePlatform {
///   type MemoryInfo = Self;
///   type CpuInfo = Self;
///   type ComponentInfo = Self;
///   type Extractor = patina_ffs_extractors::NullSectionExtractor;
///   const UEFI_SPEC_VERSION: patina::UefiSpecVersion = patina::UefiSpecVersion::V2_11;
/// }
///
/// impl ComponentInfo for ExamplePlatform {}
/// impl MemoryInfo for ExamplePlatform {}
///
/// impl CpuInfo for ExamplePlatform {
///   #[cfg(target_arch = "aarch64")]
///   fn gic_bases() -> GicBases {
///     unsafe { GicBases::new(0x1E000000, 0x1E010000) }
///   }
/// }
/// ```
pub trait PlatformInfo: 'static {
    /// The platform's memory information and configuration.
    type MemoryInfo: MemoryInfo;

    /// The platform's CPU information and configuration.
    type CpuInfo: CpuInfo;

    /// The platform's component information and configuration.
    type ComponentInfo: ComponentInfo;

    /// The platform's section extractor type, used when extracting sections from firmware volumes.
    type Extractor: SectionExtractor;

    /// The UEFI specification revision advertised by the System.
    const UEFI_SPEC_VERSION: UefiSpecVersion;

    /// The performance measurement configuration used when no performance configuration HOB is present.
    ///
    /// Defaults to disabled. Platforms may override this option to control the default behavior of the performance
    /// measurement service when no configuration HOB is present.
    const DEFAULT_PERFORMANCE_CONFIG: PerformanceConfig = PerformanceConfig::new();
}

#[cfg(test)]
struct MockPlatformInfo;

#[cfg(test)]
impl PlatformInfo for MockPlatformInfo {
    type MemoryInfo = MockMemoryInfo;
    type CpuInfo = MockCpuInfo;
    type ComponentInfo = MockComponentInfo;
    type Extractor = patina_ffs_extractors::NullSectionExtractor;

    const UEFI_SPEC_VERSION: UefiSpecVersion = UefiSpecVersion::V2_11;
}

/// Static reference to the DXE Core instance in the compiled binary.
///
/// This is set during the `entry_point` call of the DXE Core and is used to provide static access to the core for use
/// only in efiapi functions where no reference to the core is otherwise available.
static __SELF: Once<NonZeroUsize> = Once::new();

#[cfg(test)]
type MockCore = Core<MockPlatformInfo>;

/// Platform configured DXE Core responsible for the DXE phase of UEFI booting.
///
/// This struct is generic over the [`PlatformInfo`] trait, which is used to provide platform-specific configuration to
/// the core. The [`PlatformInfo`] trait is composed of multiple sub-traits that configure the different subsystems of
/// the Patina DXE Core. Review the [`PlatformInfo`] trait documentation and each type alias within the trait for more
/// information on the different configurations available to the platform.
///
/// To properly use this struct, the platform must implement the [`PlatformInfo`] on a type and then create a static
/// instance of the [Core] struct with the platform types as generic parameters (See example below). From there, simply
/// call the [`entry_point`](Core::entry_point) method within the main function to start the DXE Core.
///
/// ## Examples
///
/// ```rust
/// # use core::ffi::c_void;
/// # use patina_dxe_core::*;
/// # use patina_ffs_extractors::NullSectionExtractor;
/// # #[derive(Default)]
/// # struct ExampleComponent;
/// # #[patina::component::component]
/// # impl ExampleComponent {
/// #     fn entry_point(self) -> patina::error::Result<()> { Ok(()) }
/// # }
/// struct ExamplePlatform;
///
/// impl ComponentInfo for ExamplePlatform {
///   fn configs(mut add: Add<Config>) {
///     add.config(32u32);
///     add.config(true);
///   }
///
///   fn components(mut add: Add<Component>) {
///     add.component(ExampleComponent::default());
///   }
/// }
///
/// impl MemoryInfo for ExamplePlatform {
///   fn prioritize_32_bit_memory() -> bool { true }
/// }
///
/// impl CpuInfo for ExamplePlatform {
///   #[cfg(target_arch = "aarch64")]
///   fn gic_bases() -> GicBases {
///     /// SAFETY: gicd and gicr bases correctly point to the register spaces.
///     /// SAFETY: Access to these registers is exclusive to this struct instance.
///     unsafe { GicBases::new(0x0, 0x0) }
///   }
/// }
///
/// impl PlatformInfo for ExamplePlatform {
///   type MemoryInfo = Self;
///   type CpuInfo = Self;
///   type ComponentInfo = Self;
///   type Extractor = NullSectionExtractor;
///   const UEFI_SPEC_VERSION: patina::UefiSpecVersion = patina::UefiSpecVersion::V2_11;
/// }
///
/// static CORE: Core<ExamplePlatform> = Core::new(NullSectionExtractor);
/// ```
pub struct Core<P: PlatformInfo> {
    /// A parsed and heap-allocated list of HOBs provided by [`Self::entry_point`].
    hob_list: Once<HobList<'static>>,
    /// The subsystem responsible for data management and dispatch of Patina components.
    component_dispatcher: TplMutex<ComponentDispatcher>,
    /// The subsystem responsible for fv management and dispatch of PI specification compliant UEFI drivers.
    pi_dispatcher: PiDispatcher<P>,
}

#[cfg_attr(coverage, coverage(off))]
impl<P: PlatformInfo> Core<P> {
    /// Creates a new instance of the DXE Core in the `NoAlloc` phase.
    pub const fn new(section_extractor: P::Extractor) -> Self {
        Self {
            hob_list: Once::new(),
            component_dispatcher: ComponentDispatcher::new_locked(),
            pi_dispatcher: PiDispatcher::new(section_extractor),
        }
    }

    /// Sets the static DXE Core instance for global access.
    ///
    /// Returns true if the address of self is the same as the stored address, false otherwise.
    #[must_use]
    fn set_instance(&'static self) -> bool {
        let physical_address = NonNull::from_ref(self).expose_provenance();
        &physical_address == __SELF.call_once(|| physical_address)
    }

    /// Sets the static DXE Core instance for global access regardless of prior initialization.
    ///
    /// This is only to be used in tests where the instance needs to be overridden for tests.
    #[cfg(test)]
    fn override_instance(&'static self) {
        let physical_address = NonNull::from_ref(self).expose_provenance();
        if __SELF.is_completed() {
            // SAFETY: The pointer is valid as `__SELF.is_completed` returned true and there is no casting involved.
            unsafe {
                __SELF.as_mut_ptr().write(physical_address);
            }
        } else {
            __SELF.call_once(|| physical_address);
        }
    }

    /// Gets the static DXE Core instance for global access.
    ///
    /// This should only be used in efiapi functions where no reference to the core is otherwise available.
    #[allow(unused)]
    pub(crate) fn instance<'a>() -> &'a Self {
        // SAFETY: The pointer is guaranteed to be set to a valid reference of this `Self` implementation as the atomic
        // compare_exchange guarantees only one initialization has occurred. If the pointer was already set during the
        // `set_instance` call of another `CORE` it would have returned a failure and then panicked before reaching this point.
        unsafe {
            NonNull::<Self>::with_exposed_provenance(*__SELF.get().expect("DXE Core is already initialized.")).as_ref()
        }
    }

    /// The entry point for the Patina DXE Core.
    ///
    /// # TPL
    /// The caller must be at `TPL_APPLICATION` for component-dispatcher locking and image dispatch.
    pub fn entry_point(&'static self, physical_hob_list: *const c_void) -> ! {
        assert!(self.set_instance(), "DXE Core instance was already set!");

        assert!(!physical_hob_list.is_null(), "DXE Core entry point called with null HOB list pointer!");

        let relocated_hob_list = self.init_memory(physical_hob_list);

        if let Err(err) = self.start_dispatcher(relocated_hob_list) {
            log::error!("DXE Core failed to start: {err}");
        }

        call_bds();
    }

    /// Attempts to set the HOB list for the DXE Core.
    ///
    /// Returns an `EfiError::AlreadyStarted` if the HOB list has already been set.
    fn set_hob_list(&self, hob_list: HobList<'static>) -> Result<&HobList<'static>> {
        if self.hob_list.is_completed() {
            Err(error::EfiError::AlreadyStarted)
        } else {
            Ok(self.hob_list.call_once(|| hob_list))
        }
    }

    /// Returns a reference to the HOB list.
    ///
    /// Must not be called until `set_hob_list` has been called successfully.
    fn hob_list(&self) -> &HobList<'static> {
        self.hob_list.get().expect("HOB list should have been initialized already.")
    }

    /// Initializes the core with the given configuration, including GCD initialization, enabling allocations.
    ///
    ///
    /// Returns the relocated HOB list pointer that should be used for all subsequent operations.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock.
    fn init_memory(&'static self, physical_hob_list: *const c_void) -> *mut c_void {
        log::info!("DXE Core Crate v{DXE_CORE_VERSION}");

        GCD.prioritize_32_bit_memory(P::MemoryInfo::prioritize_32_bit_memory())
            .expect("Cannot initialize memory without setting the allocation policy");

        let mut interrupt_manager = cpu::initialize_cpu_subsystem(P::CpuInfo::exception_handlers())
            .expect("Failed to initialize CPU subsystem!");

        // For early debugging, the "no_alloc" feature must be enabled in the debugger crate.
        // patina_debugger::initialize(&mut interrupt_manager);

        gcd::init_gcd(physical_hob_list);

        log::trace!("Initial GCD:\n{GCD}");

        // After this point Rust Heap usage is permitted (since GCD is initialized with a single known-free region).
        // Relocate the hobs from the input list pointer into a Vec.
        let mut hob_list = HobList::new();
        hob_list.discover_hobs(physical_hob_list);

        log::info!("HOB list discovered is:");
        log::info!("{hob_list:#x?}");

        //make sure that well-known handles exist.
        PROTOCOL_DB.init_protocol_db();

        // Initialize full allocation support.
        allocator::init_memory_support(&hob_list);

        // Relocate the PI Spec HOB list
        //
        // SAFETY: physical_hob_list is checked for null when it is accepted at the DXE core entry point.
        let pi_hob_list_size = unsafe { get_pi_hob_list_size(physical_hob_list) };

        // SAFETY: Creating a slice from the original PI HOB list pointer with the calculated size.
        let pi_hob_slice = unsafe { core::slice::from_raw_parts(physical_hob_list.cast::<u8>(), pi_hob_list_size) };

        // Leak a DXE allocated PI HOB list so it is available throughout the DXE phase.
        let relocated_hob_list = Box::leak(pi_hob_slice.to_vec().into_boxed_slice()).as_mut_ptr().cast::<c_void>();

        // Relocate the Rust HOB list
        //
        // we have to relocate HOBs after memory services are initialized as we are going to allocate memory and
        // the initial free memory may not be enough to contain the HOB list. We need to relocate the HOBs because
        // the initial HOB list is not in mapped memory as passed from pre-DXE.
        hob_list.relocate_hobs();
        assert!(self.set_hob_list(hob_list).is_ok(), "HOB list was already set!");

        // Add custom monitor commands to the debugger before initializing so that
        // they are available in the initial breakpoint.
        #[cfg(feature = "debugger_reload")]
        debugger_reload::initialize_debugger_reload(physical_hob_list);

        // Initialize the debugger if it is enabled.
        let perf_frequency = P::CpuInfo::perf_timer_frequency().unwrap_or(0);
        patina_debugger::initialize(
            &mut interrupt_manager,
            Some(Box::leak(Box::new(cpu::PerfTimer::with_frequency(perf_frequency)))),
        );

        #[cfg(feature = "debugger_reload")]
        debugger_reload::tear_down_debugger_reload();

        log::info!("GCD - After memory init:\n{GCD}");

        self.component_dispatcher.with_checked_lock(|component_dispatcher| {
            component_dispatcher.add_service(DxeInterruptManager(interrupt_manager));
            component_dispatcher.add_service(CoreMemoryManager);
            component_dispatcher.add_service(CoreCompatMemoryManager);
            component_dispatcher.add_service(dxe_dispatch_service::CoreDxeDispatch::new(self));
            component_dispatcher.add_service(cpu::PerfTimer::with_frequency(perf_frequency));
            component_dispatcher.add_service(EventServices::new(uefi_services::CoreEventServices));
            component_dispatcher.add_service(ProtocolServices::new(uefi_services::CoreProtocolServices));
            component_dispatcher
                .add_service(ConfigurationTableServices::new(uefi_services::CoreConfigurationTableServices));
            component_dispatcher.add_service(DriverServices::new(uefi_services::CoreDriverServices));
            component_dispatcher.add_service(ImageServices::new(uefi_services::CoreImageServices::new::<P>()));
            component_dispatcher.add_service(TplServices::new(uefi_services::CoreTplServices));
            self.initialize_performance(perf_frequency, component_dispatcher);
        }).expect(
            "Cannot initialize core services: component dispatcher is already in use before core memory initialization completes",
        );

        relocated_hob_list
    }

    fn initialize_performance(&'static self, perf_frequency: u64, component_dispatcher: &mut ComponentDispatcher) {
        let performance = CorePerformance::new();

        // Initialize the core performance service from the HOB configuration (or the platform default) before
        // registering it below, so the service is published only when performance measurement is enabled. The engine
        // relies only on the arch timer and its own `TplMutex`, both of which are available at this point.
        let perf_config =
            performance::read_performance_config(self.hob_list()).unwrap_or(P::DEFAULT_PERFORMANCE_CONFIG);
        let perf_hob_records = performance::read_hob_performance_records(self.hob_list());
        performance.init(perf_frequency, perf_config, perf_hob_records);
        if performance.enabled() {
            // Record the PEI-end / DXE-begin cross-module markers. This runs during core memory initialization, as early
            // as the performance engine can record into its table, so the DXE span is captured close to the phase boundary.
            let dxe_core_guid = patina::guid::DXE_CORE_ID.into_inner();
            performance.perf_cross_module_end("PEI", &dxe_core_guid);
            performance.perf_cross_module_begin("DXE", &dxe_core_guid);

            // Register the performance service with the dispatcher.
            component_dispatcher.add_service(performance);

            let service = component_dispatcher
                .get_service::<CorePerformance>()
                .expect("CorePerformance was added, but not found");

            // Register the performance service with the dispatcher.
            self.pi_dispatcher.set_performance(&service);

            // This should be removed once more code is converted to use platform generic.
            performance::CORE_PERFORMANCE.publish(service).expect("CORE_PERFORMANCE was already published");
        }
    }

    /// Registers the `TimingServices` component service once the Metronome and Watchdog Timer Architectural
    /// Protocols are both available.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock.
    fn try_register_timing_service(&self) -> Result<()> {
        static REGISTERED: Once<()> = Once::new();
        if !REGISTERED.is_completed() && misc_boot_services::timing_arch_protocols_ready() {
            self.component_dispatcher
                .with_checked_lock(|dispatcher| {
                    REGISTERED.call_once(|| {
                        dispatcher.add_service(TimingServices::new(uefi_services::CoreTimingServices));
                    });
                })
                .map_err(|_| error::EfiError::NotReady)?;
        }
        Ok(())
    }

    /// Registers the `TimerEventServices` component service once the Timer Architectural Protocol is available.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock.
    fn try_register_timer_event_service(&self) -> Result<()> {
        static REGISTERED: Once<()> = Once::new();
        if !REGISTERED.is_completed() && events::timer_arch_protocol_ready() {
            self.component_dispatcher
                .with_checked_lock(|dispatcher| {
                    REGISTERED.call_once(|| {
                        dispatcher.add_service(TimerEventServices::new(uefi_services::CoreTimerEventServices));
                    });
                })
                .map_err(|_| error::EfiError::NotReady)?;
        }
        Ok(())
    }

    /// Performs a combined dispatch of Patina components and UEFI drivers.
    ///
    ///
    /// This function will continue to loop and perform dispatching until no components have been dispatched in a full
    /// iteration. The dispatching process involves a loop of two distinct dispatch phases:
    ///
    /// 1. A single iteration of dispatching Patina components, retaining those that were not dispatched.
    /// 2. A single iteration of dispatching UEFI drivers via the dispatcher module.
    ///
    /// # TPL
    /// The caller must be at `TPL_APPLICATION` for component-dispatcher locking and image dispatch.
    fn core_dispatcher(&'static self) -> Result<()> {
        loop {
            self.try_register_timing_service()?;
            self.try_register_timer_event_service()?;

            // Patina component dispatch
            let dispatched =
                self.component_dispatcher.checked_lock().map_err(|_| error::EfiError::NotReady)?.dispatch();

            // UEFI driver dispatch
            let dispatched = dispatched
                || self.pi_dispatcher.dispatch().inspect_err(|err| log::error!("UEFI Driver Dispatch error: {err}"))?;

            if !dispatched {
                break;
            }
        }

        Ok(())
    }

    /// Initializes system tables and component state.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock,
    /// which is stricter than the system-table and protocol-database locks' `TPL_NOTIFY` ceiling.
    fn initialize_system_table(&self, physical_hob_list: *mut c_void) -> Result<()> {
        // Instantiate system table.
        systemtables::init_system_table(P::UEFI_SPEC_VERSION);

        let mut st_guard = systemtables::SYSTEM_TABLE.checked_lock().map_err(|_| error::EfiError::NotReady)?;
        let st = st_guard.as_mut().expect("System Table not initialized!");

        allocator::install_memory_services(st);
        gcd::init_paging(self.hob_list());
        events::init_events_support(st);
        protocols::init_protocol_support(st);
        misc_boot_services::init_misc_boot_services_support(st);
        config_tables::init_config_tables_support(st);
        runtime::init_runtime_support();
        self.pi_dispatcher.init(self.hob_list(), st);
        self.install_dxe_services_table(st);
        driver_services::init_driver_services(st);

        memory_attributes_protocol::install_memory_attributes_protocol();

        // re-checksum the system tables after above initialization.
        st.checksum_all();

        // Install HobList configuration table
        config_tables::core_install_configuration_table(
            patina::pi::guid::HOB_LIST_TABLE_GUID.into_inner(),
            physical_hob_list,
            st,
        )
        .expect("Unable to create configuration table due to invalid table entry.");

        // Install Memory Type Info configuration table.
        if let Err(error) = allocator::install_memory_type_info_table(st) {
            log_debug_assert!("Unable to publish Memory Type Info configuration table: {error:?}");
        }

        memory_attributes_table::init_memory_attributes_table_support();

        // The component dispatcher has a TPL_APPLICATION TPLMutex, so we need to drop the TPL_NOTIFY st_guard before
        // attempting to unlock the component dispatcher to prevent TPL inversion
        let runtime_services = StandardRuntimeServices::new(st.runtime_services().as_mut_ptr());
        drop(st_guard);

        self.component_dispatcher
            .with_checked_lock(|dispatcher| {
                dispatcher.set_runtime_services(runtime_services);
                dispatcher.set_image_handle(protocol_db::DXE_CORE_HANDLE);
            })
            .map_err(|_| error::EfiError::NotReady)?;

        Ok(())
    }

    /// Registers platform provided components, configurations, and services.
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock.
    #[inline(always)]
    fn apply_component_info(&self) -> Result<()> {
        self.component_dispatcher
            .checked_lock()
            .map_err(|_| error::EfiError::NotReady)?
            .apply_component_info::<P::ComponentInfo>();
        Ok(())
    }

    /// Registers core provided components
    ///
    /// # TPL
    /// The caller must be at `TPL == TPL_APPLICATION` to acquire the component-dispatcher lock.
    #[allow(clippy::default_constructed_unit_structs)]
    fn add_core_components(&self) -> Result<()> {
        self.component_dispatcher
            .with_checked_lock(|dispatcher| {
                dispatcher.insert_component(0, decompress::DecompressProtocolInstaller::default().into_component());
                dispatcher.insert_component(0, systemtables::SystemTableChecksumInstaller::default().into_component());
                dispatcher.insert_component(0, cpu::CpuArchProtocolInstaller::default().into_component());
                if P::CpuInfo::ENABLE_MP_SERVICES {
                    dispatcher.add_config(cpu::MpServicesEnabled(true));
                    dispatcher.insert_component(0, cpu::MpServicesComponent::default().into_component());
                    dispatcher.insert_component(0, cpu::MpServicesProtocolInstaller::default().into_component());
                    dispatcher.insert_component(0, cpu::MpBistReporter.into_component());
                }
                #[cfg(all(target_os = "uefi", target_arch = "aarch64"))]
                dispatcher.insert_component(
                    0,
                    cpu::HwInterruptProtocolInstaller::new(P::CpuInfo::gic_bases()).into_component(),
                );
            })
            .map_err(|_| error::EfiError::NotReady)?;
        Ok(())
    }

    /// Starts the core, dispatching all drivers.
    ///
    /// # TPL
    /// The caller must be at `TPL_APPLICATION` for component-dispatcher locking and image dispatch.
    fn start_dispatcher(&'static self, physical_hob_list: *mut c_void) -> Result<()> {
        log::info!("Registering platform components");
        self.apply_component_info()?;
        log::info!("Finished.");

        log::info!("Registering default components");
        self.add_core_components()?;
        log::info!("Finished.");

        log::info!("Initializing System Table");
        self.initialize_system_table(physical_hob_list)?;
        log::info!("Finished.");

        log::info!("Parsing HOB list for Guided HOBs.");
        self.component_dispatcher.checked_lock().map_err(|_| error::EfiError::NotReady)?.insert_hobs(self.hob_list());
        log::info!("Finished.");

        log::info!("Installing Firmware Volumes from HOB list.");
        self.pi_dispatcher.install_firmware_volumes_from_hoblist(self.hob_list())?;
        log::info!("Finished.");

        log::info!("Dispatching Drivers");
        self.core_dispatcher()?;
        self.component_dispatcher.checked_lock().map_err(|_| error::EfiError::NotReady)?.lock_configs();
        self.core_dispatcher()?;
        log::info!("Finished Dispatching Drivers");

        if let Ok(dispatcher) = self.component_dispatcher.checked_lock() {
            dispatcher.display_not_dispatched();
        } else {
            log::warn!("Cannot report components that were not dispatched: component dispatcher is busy");
        }

        core_display_missing_arch_protocols();

        self.pi_dispatcher.display_discovered_not_dispatched();

        Ok(())
    }
}

const ARCH_PROTOCOLS: &[(uuid::Uuid, &str)] = &[
    (uuid::uuid!("a46423e3-4617-49f1-b9ff-d1bfa9115839"), "Security"),
    (uuid::uuid!("26baccb1-6f42-11d4-bce7-0080c73c8881"), "Cpu"),
    (uuid::uuid!("26baccb2-6f42-11d4-bce7-0080c73c8881"), "Metronome"),
    (uuid::uuid!("26baccb3-6f42-11d4-bce7-0080c73c8881"), "Timer"),
    (uuid::uuid!("665e3ff6-46cc-11d4-9a38-0090273fc14d"), "Bds"),
    (uuid::uuid!("665e3ff5-46cc-11d4-9a38-0090273fc14d"), "Watchdog"),
    (uuid::uuid!("b7dfb4e1-052f-449f-87be-9818fc91b733"), "Runtime"),
    (uuid::uuid!("1e5668e2-8481-11d4-bcf1-0080c73c8881"), "Variable"),
    (uuid::uuid!("6441f818-6362-4e44-b570-7dba31dd2453"), "Variable Write"),
    (uuid::uuid!("5053697e-2cbc-4819-90d9-0580deee5754"), "Capsule"),
    (uuid::uuid!("1da97072-bddc-4b30-99f1-72a0b56fff2a"), "Monotonic Counter"),
    (uuid::uuid!("27cfac88-46cc-11d4-9a38-0090273fc14d"), "Reset"),
    (uuid::uuid!("27cfac87-46cc-11d4-9a38-0090273fc14d"), "Real Time Clock"),
];

fn core_display_missing_arch_protocols() {
    for (uuid, name) in ARCH_PROTOCOLS {
        let guid = efi::Guid::from_bytes(&uuid.to_bytes_le());
        if protocols::PROTOCOL_DB.locate_protocol(guid).is_err() {
            log::warn!("Missing architectural protocol: {uuid:?}, {name:?}");
        }
    }
}

fn call_bds() -> ! {
    // Enable status code capability in Firmware Performance DXE.
    match protocols::PROTOCOL_DB.locate_protocol(status_code::PROTOCOL_GUID.into_inner()) {
        Ok(status_code_ptr) => {
            if let Some(status_code_protocol_ptr) = NonNull::new(status_code_ptr) {
                // SAFETY: Some(status_code_protocol_ptr) guarantees that the pointer is non-NULL
                let status_code_protocol =
                    unsafe { status_code_protocol_ptr.cast::<status_code::StatusCodeProtocol>().as_ref() };
                let dxe_core_guid = patina::guid::DXE_CORE_ID.into_inner();
                (status_code_protocol.report_status_code)(
                    EFI_PROGRESS_CODE,
                    EFI_SOFTWARE_DXE_CORE | EFI_SW_DXE_CORE_PC_HANDOFF_TO_NEXT,
                    0,
                    &raw const dxe_core_guid,
                    ptr::null(),
                );
            } else {
                log::error!("status_code protocol pointer is NULL");
            }
        }
        Err(err) => log::error!("Unable to locate status code runtime protocol: {err}"),
    }

    match protocols::PROTOCOL_DB.locate_protocol(bds::PROTOCOL_GUID.into_inner()) {
        Ok(bds_ptr) => {
            if let Some(bds_protocol_ptr) = NonNull::new(bds_ptr) {
                let bds_protocol_ptr = bds_protocol_ptr.cast::<bds::BdsProtocol>();
                // SAFETY: The BDS arch protocol is the valid C structure as defined by the UEFI specification. The entry
                // field of the protocol is a valid function pointer that conforms to the expected calling convention.
                // Some(bds_protocol_ptr) guarantees that the pointer is non-NULL
                unsafe {
                    (bds_protocol_ptr.as_ref().entry)(bds_protocol_ptr.as_ptr());
                }
            } else {
                log::error!("bds protocol pointer is NULL");
            }
        }
        Err(err) => log::error!("Unable to locate BDS arch protocol: {err}"),
    }

    unreachable!("BDS arch protocol should be found and should never return.");
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use crate::test_support::with_global_lock;

    use super::*;
    use core::{any::Any, sync::atomic::AtomicBool};

    #[test]
    fn test_cannot_set_instance_twice() {
        with_global_lock(|| {
            static CORE: Core<MockPlatformInfo> =
                Core::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);
            static CORE2: Core<MockPlatformInfo> =
                Core::<MockPlatformInfo>::new(patina_ffs_extractors::NullSectionExtractor);

            // Set the first time. We will do `override_instance` to ensure we set it once. It may have been set by
            // other tests already.
            CORE.override_instance();

            assert!(
                NonNull::from_ref(&CORE) == NonNull::from_ref(Core::<MockPlatformInfo>::instance()),
                "CORE instance mismatch"
            );

            // We return true because its the same address
            assert!(CORE.set_instance());
            // This should fail because CORE2 is a different instance
            assert!(!CORE2.set_instance());

            assert!(
                NonNull::from_ref(&CORE) == NonNull::from_ref(Core::<MockPlatformInfo>::instance()),
                "CORE instance mismatch after second set_instance"
            );
        })
        .unwrap();
    }

    #[test]
    fn test_trait_defaults_do_not_change() {
        /// A simple test to acknowledge that the default implementations of the trait default implementations
        /// should not change without a conscious decision, which requires updating this test.
        struct TestPlatform;

        impl MemoryInfo for TestPlatform {}

        assert!(!<TestPlatform as MemoryInfo>::prioritize_32_bit_memory());
    }

    fn with_reset_global_state<F>(f: F) -> core::result::Result<(), Box<dyn Any + Send>>
    where
        F: Fn() + std::panic::RefUnwindSafe,
    {
        test_support::with_global_lock(|| {
            // SAFETY: init_test_protocol_db modifies global state. It is being called within a
            // lock to have exclusive mutable access to the protocol database.
            unsafe {
                test_support::init_test_protocol_db();
            }

            f();
        })
    }

    #[test]
    fn test_mock_call_bds_valid_non_null() {
        static BDS_CALLED: AtomicBool = AtomicBool::new(false);
        extern "efiapi" fn mock_bds(_this: *mut patina::pi::protocol::bds::BdsProtocol) {
            BDS_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
        }

        assert!(
            with_reset_global_state(|| {
                let protocol = Box::leak(Box::new(patina::pi::protocol::bds::BdsProtocol { entry: mock_bds }));

                protocols::core_install_protocol_interface(
                    None,
                    patina::pi::protocol::bds::PROTOCOL_GUID.into_inner(),
                    std::ptr::from_mut(protocol).cast::<c_void>(),
                )
                .unwrap();

                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );

        assert!(BDS_CALLED.load(core::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_mock_call_bds_valid_null() {
        assert!(
            with_reset_global_state(|| {
                protocols::core_install_protocol_interface(
                    None,
                    patina::pi::protocol::bds::PROTOCOL_GUID.into_inner(),
                    core::ptr::null_mut(),
                )
                .unwrap();

                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );
    }

    #[test]
    fn test_mock_call_bds_invalid() {
        assert!(
            with_reset_global_state(|| {
                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );
    }

    #[test]
    fn test_mock_call_status_code_valid_non_null() {
        static STATUS_CODE_CALLED: AtomicBool = AtomicBool::new(false);
        extern "efiapi" fn mock_status_code(
            _: u32,
            _: u32,
            _: u32,
            _: *const efi::Guid,
            _: *const status_code::EfiStatusCodeData,
        ) -> efi::Status {
            STATUS_CODE_CALLED.store(true, core::sync::atomic::Ordering::Relaxed);
            efi::Status::SUCCESS
        }

        assert!(
            with_reset_global_state(|| {
                let protocol = Box::leak(Box::new(patina::pi::protocol::status_code::StatusCodeProtocol {
                    report_status_code: mock_status_code,
                }));

                protocols::core_install_protocol_interface(
                    None,
                    patina::pi::protocol::status_code::PROTOCOL_GUID.into_inner(),
                    std::ptr::from_mut(protocol).cast::<c_void>(),
                )
                .unwrap();

                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );

        assert!(STATUS_CODE_CALLED.load(core::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_mock_call_status_code_valid_null() {
        assert!(
            with_reset_global_state(|| {
                protocols::core_install_protocol_interface(
                    None,
                    patina::pi::protocol::status_code::PROTOCOL_GUID.into_inner(),
                    core::ptr::null_mut(),
                )
                .unwrap();

                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );
    }

    #[test]
    fn test_mock_call_status_code_invalid() {
        assert!(
            with_reset_global_state(|| {
                call_bds();
            })
            .is_err_and(|err| {
                err.downcast_ref::<&str>()
                    .unwrap()
                    .contains("BDS arch protocol should be found and should never return.")
            })
        );
    }
}
