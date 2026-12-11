//! DXE Core subsystem for the PI Dispatcher.
//!
//! This subsystem is responsible for managing the lifecycle of PI spec compliant drivers and the firmware volumes that
//! contain them.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
mod debug_image_info_table;
mod fv;
mod image;
#[cfg(feature = "unstable-sbom")]
mod sbom;
mod section_decompress;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use core::{cmp::Ordering, ffi::c_void, num::NonZeroUsize, ptr::NonNull};
use patina::standard::efi;
use patina::{
    BinaryGuid, Char16Str, OwnedGuid,
    component::service::{Service, cell::ServiceCell},
    crc32,
    error::EfiError,
    guid::DXE_CORE_ID,
    log_debug_assert,
    pi::{
        fw_fs::ffs,
        hob::{Hob, HobList},
        protocol::firmware_volume_block,
    },
    uefi::device_path::walker::concat_device_path_to_boxed_slice,
};
use patina_ffs::{
    section::{Section, SectionExtractor},
    volume::VolumeRef,
};
use patina_internal_core::depex::{AssociatedDependency, Depex, Opcode};
use spin::RwLock;

use image::ImageStatus;
use section_decompress::CoreExtractor;

use crate::{
    PlatformInfo,
    config_tables::core_install_configuration_table,
    events::EVENT_DB,
    performance::{self, CorePerformance},
    pi_dispatcher::fv::device_path_bytes_for_fv_file,
    protocol_db::DXE_CORE_HANDLE,
    protocols::PROTOCOL_DB,
    systemtables::EfiSystemTable,
    tpl_mutex::TplMutex,
};

// Default Dependency expression per PI spec v1.2 Vol 2 section 10.9.
const ALL_ARCH_DEPEX: &[Opcode] = &[
    Opcode::Push(uuid::Uuid::from_u128(0x665e3ff6_46cc_11d4_9a38_0090273fc14d), false), //BDS Arch
    Opcode::Push(uuid::Uuid::from_u128(0x26baccb1_6f42_11d4_bce7_0080c73c8881), false), //Cpu Arch
    Opcode::Push(uuid::Uuid::from_u128(0x26baccb2_6f42_11d4_bce7_0080c73c8881), false), //Metronome Arch
    Opcode::Push(uuid::Uuid::from_u128(0x1da97072_bddc_4b30_99f1_72a0b56fff2a), false), //Monotonic Counter Arch
    Opcode::Push(uuid::Uuid::from_u128(0x27cfac87_46cc_11d4_9a38_0090273fc14d), false), //Real Time Clock Arch
    Opcode::Push(uuid::Uuid::from_u128(0x27cfac88_46cc_11d4_9a38_0090273fc14d), false), //Reset Arch
    Opcode::Push(uuid::Uuid::from_u128(0xb7dfb4e1_052f_449f_87be_9818fc91b733), false), //Runtime Arch
    Opcode::Push(uuid::Uuid::from_u128(0xa46423e3_4617_49f1_b9ff_d1bfa9115839), false), //Security Arch
    Opcode::Push(uuid::Uuid::from_u128(0x26baccb3_6f42_11d4_bce7_0080c73c8881), false), //Timer Arch
    Opcode::Push(uuid::Uuid::from_u128(0x6441f818_6362_4e44_b570_7dba31dd2453), false), //Variable Write Arch
    Opcode::Push(uuid::Uuid::from_u128(0x1e5668e2_8481_11d4_bcf1_0080c73c8881), false), //Variable Arch
    Opcode::Push(uuid::Uuid::from_u128(0x665e3ff5_46cc_11d4_9a38_0090273fc14d), false), //Watchdog Arch
    Opcode::And,                                                                        //Variable + Watchdog
    Opcode::And,                                                                        //+Variable Write
    Opcode::And,                                                                        //+Timer
    Opcode::And,                                                                        //+Security
    Opcode::And,                                                                        //+Runtime
    Opcode::And,                                                                        //+Reset
    Opcode::And,                                                                        //+Real Time Clock
    Opcode::And,                                                                        //+Monotonic Counter
    Opcode::And,                                                                        //+Metronome
    Opcode::And,                                                                        //+Cpu
    Opcode::And,                                                                        //+Bds
    Opcode::End,
];

/// The internal state of the PI Dispatcher.
pub(crate) struct PiDispatcher<P: PlatformInfo> {
    /// State for the dispatcher itself.
    dispatcher_context: TplMutex<DispatcherContext>,
    /// Image management data for executing images.
    image_data: TplMutex<image::ImageData>,
    /// Debug image data managing the debug image info table published as a configuration table.
    debug_image_data: RwLock<debug_image_info_table::DebugImageInfoData>,
    /// State tracking firmware volumes installed by the Patina DXE Core.
    fv_data: TplMutex<fv::FvProtocolData<P>>,
    /// Section extractor used when working with firmware volumes.
    section_extractor: CoreExtractor<P::Extractor>,
    /// Optional performance service reference.
    performance: ServiceCell<CorePerformance>,
}

impl<P: PlatformInfo> PiDispatcher<P> {
    /// Creates a new `PiDispatcher` instance.
    pub const fn new(section_extractor: P::Extractor) -> Self {
        Self {
            dispatcher_context: DispatcherContext::new_locked(),
            image_data: image::ImageData::new_locked(),
            debug_image_data: debug_image_info_table::DebugImageInfoData::new_locked(),
            fv_data: fv::FvProtocolData::new_locked(),
            section_extractor: CoreExtractor::new(section_extractor),
            performance: ServiceCell::new(),
        }
    }

    pub(crate) fn set_performance(&self, performance: &Service<performance::CorePerformance>) {
        self.performance
            .publish(performance.clone())
            .expect("Performance service was already set on the PI dispatcher!");
    }

    fn instance<'a>() -> &'a Self {
        &crate::Core::<P>::instance().pi_dispatcher
    }

    /// Displays drivers that were discovered but not dispatched.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the dispatcher-context lock.
    pub fn display_discovered_not_dispatched(&self) {
        let Ok(context) = self.dispatcher_context.checked_lock() else {
            log::warn!("Cannot report drivers that were not dispatched: dispatcher context is busy");
            return;
        };
        // Summary report
        for driver in &context.pending_drivers {
            log::warn!(
                "Driver {} ({:?}) found but not dispatched.",
                driver.name.as_deref().unwrap_or("Unnamed"),
                OwnedGuid::from(driver.file_name)
            );
        }

        // Detail report
        drop(context);
        self.detail_report();
    }

    /// Reports driver dependencies. The caller must be at `TPL <= TPL_NOTIFY` to acquire the dispatcher-context lock.
    fn detail_report(&self) {
        let Ok(context) = self.dispatcher_context.checked_lock() else {
            log::debug!("Cannot report driver dependencies: dispatcher context is busy");
            return;
        };
        log::debug!("Begin Report of Drivers Not Dispatched:");
        for driver in &context.pending_drivers {
            log::debug!(
                "Driver {} ({:?}) found but not dispatched. Protocols present:",
                driver.name.as_deref().unwrap_or("Unnamed"),
                OwnedGuid::from(driver.file_name)
            );

            if let Some(depex) = &driver.depex {
                // Number and print each pushed protocol GUID and whether it is present.
                for (index, (guid, present)) in depex.pushes().enumerate() {
                    log::debug!("  [{}] {guid:?} : {present}", index + 1);
                }
                log::debug!("  Expression: {}", depex.infix_expression());
            } else {
                log::debug!("  No Depex");
            }
        }
        log::debug!("End Report of Drivers Not Dispatched.");
    }

    /// Initializes the dispatcher by registering for FV protocol installation events.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the image, dispatcher-context and protocol-database locks.
    pub fn init(&self, hob_list: &HobList<'static>, system_table: &mut EfiSystemTable) {
        const ALIGNMENT_SHIFT_4MB: usize = 22;

        {
            let mut image_data = self.image_data.checked_lock().expect(
                "Cannot initialize DXE image services: image state is already in use before boot services are installed",
            );
            image_data.set_system_table(system_table.as_mut_ptr().cast());
            image_data.install_dxe_core_image(hob_list, system_table, &mut self.debug_image_data.write());
        }

        let mut bs = system_table.boot_services().get();
        bs.load_image = Self::load_image_efiapi;
        bs.start_image = Self::start_image_efiapi;
        bs.unload_image = Self::unload_image_efiapi;
        bs.exit = Self::exit_efiapi;
        system_table.boot_services().set(bs);

        // set up exit boot services callback
        let _ = EVENT_DB
            .create_event(
                efi::EVT_NOTIFY_SIGNAL,
                efi::TPL_CALLBACK,
                Some(Self::runtime_image_protection_fixup_ebs),
                None,
                Some(efi::EVENT_GROUP_EXIT_BOOT_SERVICES),
            )
            .expect("Failed to create callback for runtime image memory protection fixups.");

        // Get the FV2/3 HOBs before we register for FV protocol installation callbacks
        self.dispatcher_context
            .checked_lock()
            .expect("Cannot initialize firmware discovery: dispatcher state is already in use before FV notification registration")
            .cache_pre_extracted_fv_hobs(hob_list);

        //set up call back for FV protocol installation.
        let event = EVENT_DB
            .create_event(
                efi::EVT_NOTIFY_SIGNAL,
                efi::TPL_CALLBACK,
                Some(Self::fw_vol_event_protocol_notify_efiapi),
                None,
                None,
            )
            .expect("Failed to create fv protocol installation callback.");

        PROTOCOL_DB
            .register_protocol_notify(firmware_volume_block::PROTOCOL_GUID.into_inner(), event)
            .expect("Failed to register protocol notify on fv protocol.");

        // Perform image related initialization for the debugger.
        // This includes installing the debug image info table and the system table pointer structure.
        if core_install_configuration_table(
            efi::DEBUG_IMAGE_INFO_TABLE_GUID,
            core::ptr::from_ref(self.debug_image_data.read().header()) as *mut c_void,
            system_table,
        )
        .is_err()
        {
            log::error!("Failed to install configuration table for EFI_DEBUG_IMAGE_INFO_TABLE_GUID");
        }

        // Now create the EFI_SYSTEM_TABLE_POINTER structure
        let system_table_pointer = system_table.as_mut_ptr().cast_const() as u64;

        // we need to align the the pointer to 4MB and near the top of memory
        let Ok(address) = crate::GCD.allocate_memory_space(
            crate::gcd::AllocateType::TopDown(None),
            patina::pi::dxe_services::GcdMemoryType::SystemMemory,
            ALIGNMENT_SHIFT_4MB,
            NonZeroUsize::MIN,
            crate::protocol_db::EFI_BOOT_SERVICES_DATA_ALLOCATOR_HANDLE,
            None,
        ) else {
            return;
        };

        let ptr = address as *mut efi::SystemTablePointer;

        // SAFETY: This is safe because we just allocated this. We have to do a volatile write because we don't use this
        // pointer, an external debugger does
        unsafe {
            core::ptr::write_volatile(
                ptr,
                efi::SystemTablePointer {
                    signature: efi::SYSTEM_TABLE_SIGNATURE,
                    efi_system_table_base: system_table_pointer,
                    crc32: 0,
                },
            );

            let crc32 = crc32::calculate_crc32(alloc::slice::from_raw_parts(
                ptr as *const u8,
                size_of::<efi::SystemTablePointer>(),
            ));

            core::ptr::write_volatile(&raw mut (*ptr).crc32, crc32);
        }

        patina_debugger::add_monitor_command(
            "system_table_ptr",
            Some("Prints the system table pointer"),
            move |_, out| {
                let _ = write!(out, "{address:x}");
            },
        );
    }

    /// Installs any firmware volumes from FV HOBs in the hob list
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the firmware-volume and protocol-database locks.
    #[inline(always)]
    #[cfg_attr(coverage, coverage(off))]
    pub fn install_firmware_volumes_from_hoblist(
        &self,
        hob_list: &patina::pi::hob::HobList,
    ) -> Result<(), efi::Status> {
        self.fv_data.checked_lock().map_err(|_| efi::Status::NOT_READY)?.install_firmware_volumes_from_hoblist(hob_list)
    }

    /// Performs a single dispatch iteration.
    ///
    /// # TPL
    /// The caller must be at `TPL_APPLICATION` because dispatch starts images. The dispatcher-context,
    /// image, firmware-volume and protocol-database locks have a `TPL_NOTIFY` ceiling.
    /// The UEFI specification requires `LoadImage()` and `StartImage()` to be called at `TPL == TPL_APPLICATION`.
    pub fn dispatch(&'static self) -> Result<bool, EfiError> {
        let scheduled: Vec<PendingDriver>;
        {
            let mut dispatcher = self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?;
            if dispatcher.executing {
                return Err(EfiError::AlreadyStarted);
            }
            let registered_protocols = PROTOCOL_DB.registered_protocols()?;
            if !dispatcher.arch_protocols_available {
                dispatcher.arch_protocols_available = Depex::from(ALL_ARCH_DEPEX).eval(&registered_protocols);
            }
            let driver_candidates: Vec<_> = core::mem::take(&mut dispatcher.pending_drivers);
            let mut scheduled_driver_candidates = Vec::new();
            for mut candidate in driver_candidates {
                log::debug!(target: "depex", "Evaluating depex for candidate: {} ({:?})", candidate.name.as_deref().unwrap_or("Unnamed"), OwnedGuid::from(candidate.file_name));
                let depex_satisfied = match candidate.depex {
                    Some(ref mut depex) => depex.eval(&registered_protocols),
                    None => dispatcher.arch_protocols_available,
                };

                if depex_satisfied {
                    scheduled_driver_candidates.push(candidate);
                } else {
                    match candidate.depex.as_ref().map(patina_internal_core::depex::Depex::is_associated) {
                        Some(Some(AssociatedDependency::Before(guid))) => {
                            dispatcher.associated_before.entry(OrdGuid(guid)).or_default().push(candidate);
                        }
                        Some(Some(AssociatedDependency::After(guid))) => {
                            dispatcher.associated_after.entry(OrdGuid(guid)).or_default().push(candidate);
                        }
                        _ => dispatcher.pending_drivers.push(candidate),
                    }
                }
            }

            // insert contents of associated_before/after at the appropriate point in the schedule if the associated driver is present.
            scheduled = scheduled_driver_candidates
                .into_iter()
                .flat_map(|scheduled_driver| {
                    let filename = OrdGuid(scheduled_driver.file_name);
                    let mut list = dispatcher.associated_before.remove(&filename).unwrap_or_default();
                    let mut after_list = dispatcher.associated_after.remove(&filename).unwrap_or_default();
                    list.push(scheduled_driver);
                    list.append(&mut after_list);
                    list
                })
                .collect();
        }
        log::info!("Depex evaluation complete, scheduled {:} drivers", scheduled.len());

        let mut dispatch_attempted = false;
        let mut scheduled = scheduled.into_iter();
        while let Some(mut driver) = scheduled.next() {
            if driver.image_handle.is_none() {
                log::info!("Loading file: {:?}", OwnedGuid::from(driver.file_name));
                let data = driver.pe32.try_content_as_slice()?;

                // `driver.device_path` is constructed from FV and file information and is
                // expected to be valid as long as the underlying FV and file data is valid; the
                // validity obligation belongs to the dereferencing operation, not construction.
                let file_path = core::ptr::NonNull::new(driver.device_path);
                let status = self.load_image(false, DXE_CORE_HANDLE, file_path, Some(data));
                match status {
                    Ok(handle) => {
                        driver.image_handle = Some(handle);
                        driver.security_status = efi::Status::SUCCESS;
                    }
                    Err(ImageStatus::SecurityViolation(handle)) => {
                        driver.image_handle = Some(handle);
                        driver.security_status = efi::Status::SECURITY_VIOLATION;
                    }
                    Err(ImageStatus::AccessDenied) => {
                        driver.image_handle = None;
                        driver.security_status = efi::Status::ACCESS_DENIED;
                    }
                    Err(ImageStatus::LoadError(EfiError::NotReady)) => {
                        let mut dispatcher = self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?;
                        dispatcher.pending_drivers.push(driver);
                        dispatcher.pending_drivers.extend(scheduled);
                        return Err(EfiError::NotReady);
                    }
                    Err(ImageStatus::LoadError(err)) => log::error!("Failed to load: load_image returned {err:x?}"),
                }
            }

            if let Some(image_handle) = driver.image_handle {
                match driver.security_status {
                    efi::Status::SUCCESS => {
                        dispatch_attempted = true;
                        // Note: ignore error result of core_start_image here - an image returning an error code is expected in some
                        // cases, and a debug output for that is already implemented in core_start_image.
                        if self.start_image(image_handle) == Err(efi::Status::NOT_READY) {
                            let mut dispatcher =
                                self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?;
                            dispatcher.pending_drivers.push(driver);
                            dispatcher.pending_drivers.extend(scheduled);
                            return Err(EfiError::NotReady);
                        }
                    }
                    efi::Status::SECURITY_VIOLATION => {
                        log::info!(
                            "Deferring driver: {} ({:?}) due to security status: {}",
                            driver.name.as_deref().unwrap_or("Unnamed"),
                            OwnedGuid::from(driver.file_name),
                            efi::Status::SECURITY_VIOLATION
                        );
                        self.dispatcher_context
                            .checked_lock()
                            .map_err(|_| EfiError::NotReady)?
                            .pending_drivers
                            .push(driver);
                    }
                    unexpected_status => {
                        log::info!(
                            "Dropping driver: {} ({:?}) due to security status: {}",
                            driver.name.as_deref().unwrap_or("Unnamed"),
                            OwnedGuid::from(driver.file_name),
                            unexpected_status
                        );
                    }
                }
            }
        }

        {
            let mut dispatcher = self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?;
            let registered_protocols = PROTOCOL_DB.registered_protocols()?;
            let fv_image_candidates = core::mem::take(&mut dispatcher.pending_firmware_volume_images);
            let mut fv_image_candidates = fv_image_candidates.into_iter();

            while let Some(mut candidate) = fv_image_candidates.next() {
                let depex_satisfied = match candidate.depex {
                    Some(ref mut depex) => depex.eval(&registered_protocols),
                    None => true,
                };

                if depex_satisfied && candidate.evaluate_auth().is_ok() {
                    let mut sections = core::mem::take(&mut candidate.fv_sections).into_iter();
                    while let Some(section) = sections.next() {
                        let fv_data: Box<[u8]> = Box::from(section.try_content_as_slice()?);

                        // Check if this FV is already installed (using the FV name GUID)
                        let fv_name_guid = {
                            // SAFETY: fv_data is a valid FV section allocated above
                            let volume = match unsafe { VolumeRef::new_from_address(fv_data.as_ptr() as u64) } {
                                Ok(vol) => vol,
                                Err(e) => {
                                    log::warn!(
                                        "Failed to parse FV from file {:?}: {:?}",
                                        OwnedGuid::from(candidate.file_name),
                                        e
                                    );
                                    continue;
                                }
                            };
                            volume.fv_name()
                        };

                        if let Some(fv_name_guid) = fv_name_guid
                            && self.is_fv_already_installed(fv_name_guid.into_inner())
                        {
                            log::debug!(
                                "Skipping FV file {:?} - FV with name GUID {:?} is already installed",
                                OwnedGuid::from(candidate.file_name),
                                OwnedGuid::from(fv_name_guid)
                            );
                            continue;
                        }

                        let Ok(mut fv_state) = self.fv_data.checked_lock() else {
                            candidate.fv_sections = core::iter::once(section).chain(sections).collect();
                            dispatcher.pending_firmware_volume_images.push(candidate);
                            dispatcher.pending_firmware_volume_images.extend(fv_image_candidates);
                            return Err(EfiError::NotReady);
                        };
                        dispatcher.fv_section_data.push(fv_data);
                        let data_ptr =
                            dispatcher.fv_section_data.last().expect("freshly pushed fv section data must be valid");

                        let volume_address: u64 = data_ptr.as_ptr() as u64;
                        // SAFETY: FV section data is stored in the dispatcher and is valid until end of UEFI (nothing drops it).
                        let res = unsafe {
                            fv_state.install_firmware_volume(volume_address, Some(candidate.parent_fv_handle))
                        };

                        if res.is_ok() {
                            dispatch_attempted = true;
                        } else {
                            log::warn!(
                                "couldn't install firmware volume image {:?}: {:?}",
                                OwnedGuid::from(candidate.file_name),
                                res
                            );
                        }
                    }
                } else {
                    dispatcher.pending_firmware_volume_images.push(candidate);
                }
            }
        }

        Ok(dispatch_attempted)
    }

    /// Performs a full dispatch until no more drivers can be dispatched.
    ///
    /// # TPL
    /// The caller must be at `TPL_APPLICATION`, as required by [`Self::dispatch`].
    pub fn dispatcher(&'static self) -> Result<(), EfiError> {
        if self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?.executing {
            return Err(EfiError::AlreadyStarted);
        }

        let mut something_dispatched = false;
        while self.dispatch()? {
            something_dispatched = true;
        }

        if something_dispatched { Ok(()) } else { Err(EfiError::NotFound) }
    }

    /// Checks if a firmware volume with the given name GUID is already installed.
    ///
    /// Searches all installed firmware volume block (FVB) protocol handles to determine if
    /// any have a matching FV name GUID.
    ///
    /// # Arguments
    /// * `fv_name_guid` - The firmware volume name GUID to check for
    ///
    /// # Returns
    /// `true` if a firmware volume with the given name GUID is already installed
    /// `false` otherwise
    fn is_fv_already_installed(&self, fv_name_guid: efi::Guid) -> bool {
        // Get all handles with a FVB protocol
        let fvb_handles = match PROTOCOL_DB.locate_handles(Some(firmware_volume_block::PROTOCOL_GUID.into_inner())) {
            Ok(handles) => handles,
            Err(_) => return false,
        };

        // Check each FVB handle to see if it has the same FV name GUID
        for handle in fvb_handles {
            let Ok(ptr) =
                PROTOCOL_DB.get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
            else {
                continue;
            };
            let fvb_ptr = ptr.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();

            // SAFETY: fvb_ptr is obtained from a valid handle that has a FVB protocol instance
            // and the as_ref() call checks for null
            let Some(fvb) = (unsafe { fvb_ptr.as_ref() }) else {
                continue;
            };

            let mut fv_address: u64 = 0;
            let status = (fvb.get_physical_address)(fvb_ptr, core::ptr::addr_of_mut!(fv_address));
            if status.is_error() || fv_address == 0 {
                continue;
            }

            // SAFETY: fv_address is checked for being non-zero above
            let Ok(volume) = (unsafe { VolumeRef::new_from_address(fv_address) }) else {
                continue;
            };

            if let Some(name) = volume.fv_name()
                && name == fv_name_guid
            {
                return true;
            }
        }

        false
    }

    /// Schedules a driver for execution.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the dispatcher-context lock.
    #[inline(always)]
    #[cfg_attr(coverage, coverage(off))]
    pub fn schedule(&self, handle: efi::Handle, file: &efi::Guid) -> Result<(), EfiError> {
        self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?.schedule(handle, file)
    }

    /// Marks a driver as trusted for execution.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the dispatcher-context lock.
    #[inline(always)]
    #[cfg_attr(coverage, coverage(off))]
    pub fn trust(&self, handle: efi::Handle, file: &efi::Guid) -> Result<(), EfiError> {
        self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?.trust(handle, file)
    }

    #[inline(always)]
    #[cfg_attr(coverage, coverage(off))]
    /// Discovers firmware volumes. The caller must be at `TPL <= TPL_NOTIFY` to acquire the dispatcher-context,
    /// image and protocol-database locks.
    fn add_fv_handles(&self, new_handles: Vec<efi::Handle>) -> Result<(), EfiError> {
        let (result, dxe_core_file) = {
            let mut context = self.dispatcher_context.checked_lock().map_err(|_| EfiError::NotReady)?;
            let result = context.add_fv_handles(new_handles, &self.section_extractor);
            (result, context.dxe_core_file.take())
        };

        if let Some((fv_handle, file_name)) = dxe_core_file
            && let Err(err) = self
                .image_data
                .checked_lock()
                .map_err(|_| EfiError::NotReady)
                .and_then(|mut image_data| image_data.set_dxe_core_file(fv_handle, file_name))
        {
            log::warn!("Failed to record the DXE Core firmware volume file in its loaded image: {err}");
        }

        result
    }

    #[inline(always)]
    #[cfg_attr(coverage, coverage(off))]
    /// Caller must ensure that the base address is a valid firmware volume.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the firmware-volume and protocol-database locks.
    pub unsafe fn install_firmware_volume(
        &self,
        base_address: u64,
        parent_handle: Option<efi::Handle>,
    ) -> Result<efi::Handle, EfiError> {
        // SAFETY: Caller must uphold the safety contract of this function.
        unsafe {
            self.fv_data
                .checked_lock()
                .map_err(|_| EfiError::NotReady)?
                .install_firmware_volume(base_address, parent_handle)
        }
    }

    /// EFIAPI event callback to add the FV handles when FVB protocol is installed.
    ///
    /// # TPL
    /// The caller must be at `TPL <= TPL_NOTIFY` to acquire the protocol-database and dispatcher locks.
    /// The event invokes this callback at `TPL_CALLBACK`.
    extern "efiapi" fn fw_vol_event_protocol_notify_efiapi(_event: efi::Event, _context: *mut c_void) {
        let pd = &crate::Core::<P>::instance().pi_dispatcher;
        //Note: runs at TPL_CALLBACK
        match PROTOCOL_DB.locate_handles(Some(firmware_volume_block::PROTOCOL_GUID.into_inner())) {
            Ok(fv_handles) => {
                if let Err(err) = pd.add_fv_handles(fv_handles) {
                    log::error!("Failed to discover firmware volumes in protocol callback: {err}");
                }
            }
            Err(err) => log::error!("Could not locate firmware volume handles in protocol callback: {err:?}"),
        }
    }
}

struct PendingDriver {
    firmware_volume_handle: efi::Handle,
    device_path: *mut efi::protocols::device_path::Protocol,
    file_name: efi::Guid,
    name: Option<String>,
    depex: Option<Depex>,
    pe32: Section,
    image_handle: Option<efi::Handle>,
    security_status: efi::Status,
}

struct PendingFirmwareVolumeImage {
    parent_fv_handle: efi::Handle,
    file_name: efi::Guid,
    depex: Option<Depex>,
    fv_sections: Vec<Section>,
}

impl PendingFirmwareVolumeImage {
    // authenticate the pending firmware volume via the Security Architectural Protocol
    fn evaluate_auth(&self) -> Result<(), EfiError> {
        // SAFETY: locate_protocol returns a valid pointer when present. as_ref is used for shared access.
        let security_protocol = unsafe {
            match PROTOCOL_DB.locate_protocol(patina::pi::protocol::security::PROTOCOL_GUID.into_inner()) {
                Ok(protocol) => protocol
                    .cast::<patina::pi::protocol::security::SecurityProtocol>()
                    .as_ref()
                    .ok_or(EfiError::SecurityViolation)?,
                //If security protocol is not located, then assume it has not yet been produced and implicitly trust the
                //Firmware Volume.
                Err(_) => return Ok(()),
            }
        };
        let file_path = device_path_bytes_for_fv_file(self.parent_fv_handle, self.file_name)
            .map_err(|status| EfiError::status_to_result(status).unwrap_err())?;

        //Important Note: the present section extraction implementation does not support section extraction-based
        //authentication status, so it is hard-coded to zero here. The primary security handlers for the main usage
        //scenarios (TPM measurement and UEFI Secure Boot) do not use it.
        let status = (security_protocol.file_authentication_state)(
            core::ptr::from_ref(security_protocol).cast_mut(),
            0,
            file_path.as_ptr().cast::<efi::protocols::device_path::Protocol>().cast_mut(),
        );
        EfiError::status_to_result(status)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct OrdGuid(efi::Guid);

impl PartialOrd for OrdGuid {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrdGuid {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.as_bytes().cmp(other.0.as_bytes())
    }
}

#[derive(Default)]
struct DispatcherContext {
    executing: bool,
    arch_protocols_available: bool,
    pending_drivers: Vec<PendingDriver>,
    fv_section_data: Vec<Box<[u8]>>,
    pending_firmware_volume_images: Vec<PendingFirmwareVolumeImage>,
    pre_extracted_fv_hobs: BTreeSet<(BinaryGuid, BinaryGuid)>,
    associated_before: BTreeMap<OrdGuid, Vec<PendingDriver>>,
    associated_after: BTreeMap<OrdGuid, Vec<PendingDriver>>,
    processed_fvs: BTreeSet<efi::Handle>,
    dxe_core_file: Option<(efi::Handle, efi::Guid)>,
}

impl DispatcherContext {
    const fn new() -> Self {
        Self {
            executing: false,
            arch_protocols_available: false,
            pending_drivers: Vec::new(),
            fv_section_data: Vec::new(),
            pending_firmware_volume_images: Vec::new(),
            pre_extracted_fv_hobs: BTreeSet::new(),
            associated_before: BTreeMap::new(),
            associated_after: BTreeMap::new(),
            processed_fvs: BTreeSet::new(),
            dxe_core_file: None,
        }
    }

    const fn new_locked() -> TplMutex<Self> {
        TplMutex::new(efi::TPL_NOTIFY, Self::new(), "Dispatcher Context")
    }

    // Find all FV2 and extracted FV3 HOBs and cache them. These will be used to determine if a child FV needs to
    // be extracted or not during FV processing.
    fn cache_pre_extracted_fv_hobs(&mut self, hob_list: &HobList) {
        self.pre_extracted_fv_hobs.extend(hob_list.iter().filter_map(|hob| match hob {
            Hob::FirmwareVolume2(fv2) => Some((fv2.file_name, fv2.fv_name)),
            Hob::FirmwareVolume3(fv3) if fv3.extracted_fv.into() => Some((fv3.file_name, fv3.fv_name)),
            _ => None,
        }));
    }

    /// Check if a child FV has already been extracted. The `FvNameGuid` is optional per FDF spec; when it is
    /// not provided, the HOBs will have the zero GUID.
    fn has_pre_extracted_fv_hob(&self, file_name: efi::Guid, fv_name: Option<BinaryGuid>) -> bool {
        self.pre_extracted_fv_hobs.contains(&(file_name.into(), fv_name.unwrap_or(patina::BinaryGuid::ZERO)))
    }

    fn add_fv_handles(
        &mut self,
        new_handles: Vec<efi::Handle>,
        extractor: &impl SectionExtractor,
    ) -> Result<(), EfiError> {
        for handle in new_handles {
            if self.processed_fvs.insert(handle) {
                //process freshly discovered FV
                let fvb_ptr = match PROTOCOL_DB
                    .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                {
                    Err(e) => {
                        log_debug_assert!("Cannot open firmware volume protocol on handle {handle:?}: {e:?}");
                        self.processed_fvs.remove(&handle);
                        return Err(e);
                    }
                    Ok(protocol) => protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>(),
                };

                // SAFETY: fvb_ptr was successfully returned from get_interface_for_handle and should point to a
                // valid FVB protocol instance. The as_ref() call checks for null.
                let Some(fvb) = (unsafe { fvb_ptr.as_ref() }) else {
                    log::error!("Null firmware volume protocol on handle {handle:?}");
                    self.processed_fvs.remove(&handle);
                    return Err(EfiError::InvalidParameter);
                };

                let mut fv_address: u64 = 0;
                let status = (fvb.get_physical_address)(fvb_ptr, core::ptr::addr_of_mut!(fv_address));
                if status.is_error() {
                    log::error!("Failed to get physical address for fvb handle {handle:#x?}. Error: {status:#x?}");
                    continue;
                }

                // Some FVB implementations return a zero physical address - assume that is invalid.
                if fv_address == 0 {
                    log::error!("Physical address for fvb handle {handle:#x?} is zero - skipping.");
                    continue;
                }

                let fv_device_path =
                    PROTOCOL_DB.get_interface_for_handle(handle, efi::protocols::device_path::PROTOCOL_GUID);
                let fv_device_path = fv_device_path.unwrap_or_default().cast::<efi::protocols::device_path::Protocol>();

                // SAFETY: this code assumes that the fv_address from FVB protocol yields a pointer to a real FV,
                // and that the memory backing the FVB is essentially permanent while the dispatcher is running.
                // Once the FV is accepted below, its FVB (and device path, if present) are flagged non-removable,
                // so UninstallProtocolInterface and ReinstallProtocolInterface on them return ACCESS_DENIED. The
                // flag cannot stop a driver from freeing the memory without uninstalling first; that remains the
                // installing driver's responsibility.
                let fv = match unsafe { VolumeRef::new_from_address(fv_address) } {
                    Ok(fv) => fv,
                    Err(err) => {
                        log::error!(
                            "Failed to instantiate memory mapped FV for fvb handle {handle:#x?}. Error: {err:#x?}"
                        );
                        continue;
                    }
                };

                // KEY: from here the dispatcher holds pointers into this FV, so its FVB (and device path, if
                // present) must not be uninstalled. Core-installed FVs are already flagged; setting it again
                // is harmless. See #1126.
                PROTOCOL_DB.set_protocol_non_removable(
                    handle,
                    firmware_volume_block::PROTOCOL_GUID.into_inner(),
                    true,
                )?;
                if !fv_device_path.is_null() {
                    PROTOCOL_DB.set_protocol_non_removable(handle, efi::protocols::device_path::PROTOCOL_GUID, true)?;
                }

                let fv_name = fv.fv_name();

                // A file that fails to parse is skipped so it does not stop the rest of the FV.
                let read_sections = |file: &patina_ffs::file::FileRef<'_>| {
                    let sections = file.sections_with_extractor(extractor)?;
                    let depex = sections
                        .iter()
                        .find_map(|x| match x.section_type() {
                            Some(ffs::section::Type::DxeDepex) => Some(x.try_content_as_slice()),
                            _ => None,
                        })
                        .transpose()?
                        .map(Depex::from);
                    Ok::<_, patina_ffs::FirmwareFileSystemError>((sections, depex))
                };

                for file in fv.files() {
                    let file = match file {
                        Ok(file) => file,
                        Err(err) => {
                            log::error!("stopped enumerating fvb handle {handle:#x?} at a corrupt file: {err:?}");
                            break;
                        }
                    };
                    if file.file_type_raw() == ffs::file::raw::r#type::DXE_CORE && file.name() == DXE_CORE_ID {
                        self.dxe_core_file.get_or_insert((handle, file.name().into_inner()));
                    }
                    if file.file_type_raw() == ffs::file::raw::r#type::DRIVER {
                        let file = file.clone();
                        let file_name = file.name().into_inner();
                        let (sections, depex) = match read_sections(&file) {
                            Ok(result) => result,
                            Err(err) => {
                                log::error!("skipping driver {:?}: {err:?}", OwnedGuid::from(file_name));
                                continue;
                            }
                        };

                        let name = sections
                            .iter()
                            .find(|x| x.section_type() == Some(ffs::section::Type::UserInterface))
                            .and_then(|x| x.try_content_as_slice().ok())
                            .and_then(|data| {
                                let units: Vec<u16> =
                                    data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                                Char16Str::from_units_until_nul(&units).ok().map(|s| s.chars().collect())
                            });

                        if let Some(pe32_section) =
                            sections.into_iter().find(|x| x.section_type() == Some(ffs::section::Type::Pe32))
                        {
                            // In this case, this is sizeof(guid) + sizeof(protocol) = 20, so it should always fit an u8
                            const FILENAME_NODE_SIZE: usize =
                                core::mem::size_of::<efi::protocols::device_path::Protocol>()
                                    + core::mem::size_of::<efi::Guid>();
                            // In this case, this is sizeof(protocol) = 4, so it should always fit an u8
                            const END_NODE_SIZE: usize = core::mem::size_of::<efi::protocols::device_path::Protocol>();

                            let filename_node = efi::protocols::device_path::Protocol {
                                r#type: efi::protocols::device_path::TYPE_MEDIA,
                                sub_type: efi::protocols::device_path::Media::SUBTYPE_PIWG_FIRMWARE_FILE,
                                length: [FILENAME_NODE_SIZE as u8, 0x00],
                            };
                            let filename_end_node = efi::protocols::device_path::Protocol {
                                r#type: efi::protocols::device_path::TYPE_END,
                                sub_type: efi::protocols::device_path::End::SUBTYPE_ENTIRE,
                                length: [END_NODE_SIZE as u8, 0x00],
                            };

                            let mut filename_nodes_buf = Vec::<u8>::with_capacity(FILENAME_NODE_SIZE + END_NODE_SIZE); // 20 bytes (filename_node + GUID) + 4 bytes (end node)
                            // SAFETY: filename_node is a local value. Its byte representation is valid for the size
                            // of the struct
                            filename_nodes_buf.extend_from_slice(unsafe {
                                core::slice::from_raw_parts(
                                    (&raw const filename_node).cast::<u8>(),
                                    core::mem::size_of::<efi::protocols::device_path::Protocol>(),
                                )
                            });
                            // Copy the GUID into the buffer
                            filename_nodes_buf.extend_from_slice(file_name.as_bytes());

                            // Copy filename_end_node into the buffer
                            // SAFETY: filename_end_node is a local value. Its byte representation is valid for the
                            // size of the struct
                            filename_nodes_buf.extend_from_slice(unsafe {
                                core::slice::from_raw_parts(
                                    (&raw const filename_end_node).cast::<u8>(),
                                    core::mem::size_of::<efi::protocols::device_path::Protocol>(),
                                )
                            });

                            let boxed_device_path = filename_nodes_buf.into_boxed_slice();
                            let filename_device_path = NonNull::from_ref(boxed_device_path.as_ref()).cast();

                            let full_path_bytes = NonNull::new(fv_device_path)
                                .ok_or(efi::Status::INVALID_PARAMETER)
                                .and_then(|fv_device_path| {
                                    concat_device_path_to_boxed_slice(fv_device_path, filename_device_path)
                                });
                            let full_device_path_for_file = full_path_bytes.map_or(fv_device_path, |full_path| {
                                Box::into_raw(full_path).cast::<efi::protocols::device_path::Protocol>()
                            });

                            self.pending_drivers.push(PendingDriver {
                                file_name,
                                name,
                                firmware_volume_handle: handle,
                                pe32: pe32_section,
                                device_path: full_device_path_for_file,
                                depex,
                                image_handle: None,
                                security_status: efi::Status::NOT_READY,
                            });
                        } else {
                            log::warn!("driver {:?} does not contain a PE32 section.", OwnedGuid::from(file_name));
                        }
                    }
                    if file.file_type_raw() == ffs::file::raw::r#type::FIRMWARE_VOLUME_IMAGE {
                        let file = file.clone();
                        let file_name = file.name().into_inner();

                        // if we have an FV2 or extracted FV3 HOB for this FV, the producer phase already
                        // extracted (processed) this FV image, so we don't need to extract it again.
                        if self.has_pre_extracted_fv_hob(file_name, fv_name) {
                            continue;
                        }

                        let (sections, depex) = match read_sections(&file) {
                            Ok(result) => result,
                            Err(err) => {
                                log::error!("skipping firmware volume image {:?}: {err:?}", OwnedGuid::from(file_name));
                                continue;
                            }
                        };

                        let fv_sections = sections
                            .into_iter()
                            .filter(|s| s.section_type() == Some(ffs::section::Type::FirmwareVolumeImage))
                            .collect::<Vec<_>>();

                        if fv_sections.is_empty() {
                            log::warn!(
                                "firmware volume image {:?} does not contain a firmware volume image section.",
                                OwnedGuid::from(file_name)
                            );
                        } else {
                            self.pending_firmware_volume_images.push(PendingFirmwareVolumeImage {
                                parent_fv_handle: handle,
                                file_name,
                                depex,
                                fv_sections,
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn schedule(&mut self, handle: efi::Handle, file: &efi::Guid) -> Result<(), EfiError> {
        for driver in &mut self.pending_drivers {
            if driver.firmware_volume_handle == handle
                && OrdGuid(driver.file_name) == OrdGuid(*file)
                && let Some(depex) = &mut driver.depex
                && depex.is_sor()
            {
                depex.schedule();
                return Ok(());
            }
        }
        Err(EfiError::NotFound)
    }

    fn trust(&mut self, handle: efi::Handle, file: &efi::Guid) -> Result<(), EfiError> {
        for driver in &mut self.pending_drivers {
            if driver.firmware_volume_handle == handle && OrdGuid(driver.file_name) == OrdGuid(*file) {
                driver.security_status = efi::Status::SUCCESS;
                return Ok(());
            }
        }
        Err(EfiError::NotFound)
    }
}

// SAFETY: DispatcherContext is owned by the dispatcher and not shared across threads without synchronization.
unsafe impl Send for DispatcherContext {}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::sync::atomic::AtomicBool;
    use std::{fs::File, io::Read, vec};

    use log::{Level, LevelFilter, Metadata, Record};
    use patina::{pi, uefi::device_path::walker::DevicePathWalker};
    use patina_ffs_extractors::NullSectionExtractor;
    use uuid::uuid;

    use super::*;
    use crate::{MockCore, MockPlatformInfo, test_collateral, test_support};

    // Simple logger for log crate to dump stuff in tests
    struct SimpleLogger;
    impl log::Log for SimpleLogger {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= Level::Info
        }

        fn log(&self, record: &Record) {
            if self.enabled(record.metadata()) {
                println!("{}", record.args());
            }
        }

        fn flush(&self) {}
    }
    static LOGGER: SimpleLogger = SimpleLogger;

    fn set_logger() {
        let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(LevelFilter::Info));
    }

    // Monkey patch value for get_physical_address3
    static mut GET_PHYSICAL_ADDRESS3_VALUE: u64 = 0;

    // Locks and resets the dispatcher context before running the provided closure.
    fn with_locked_state<F>(f: F)
    where
        F: Fn() + std::panic::RefUnwindSafe,
    {
        test_support::with_clean_global_lock(|| {
            // SAFETY: Test-only initialization of the protocol database occurs under the global lock.
            unsafe { test_support::init_test_protocol_db() };
            f();
        })
        .unwrap();
    }

    // Monkey patch for get_physical_address that always returns NOT_FOUND.
    extern "efiapi" fn get_physical_address1(
        _: *mut pi::protocol::firmware_volume_block::FirmwareVolumeBlockProtocol,
        _: *mut u64,
    ) -> efi::Status {
        efi::Status::NOT_FOUND
    }

    // Monkey patch for get_physical_address that always returns 0.
    extern "efiapi" fn get_physical_address2(
        _: *mut pi::protocol::firmware_volume_block::FirmwareVolumeBlockProtocol,
        addr: *mut u64,
    ) -> efi::Status {
        // SAFETY: addr is provided by the caller and is expected to be valid for a single u64 write.
        unsafe { addr.write(0) };
        efi::Status::SUCCESS
    }

    // Monkey patch for get_physical_address that returns a physical address as determined by `GET_PHYSICAL_ADDRESS3_VALUE`
    extern "efiapi" fn get_physical_address3(
        _: *mut pi::protocol::firmware_volume_block::FirmwareVolumeBlockProtocol,
        addr: *mut u64,
    ) -> efi::Status {
        // SAFETY: addr is provided by the caller and is expected to be valid for a single u64 write.
        unsafe { addr.write(GET_PHYSICAL_ADDRESS3_VALUE) };
        efi::Status::SUCCESS
    }

    #[test]
    fn test_pi_dispatcher_contention_returns_not_ready() {
        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            let dispatcher = &CORE.pi_dispatcher;
            let file = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]);
            let guard =
                dispatcher.dispatcher_context.checked_lock().expect("test dispatcher state should be available");
            test_support::assert_checked_lock_failure(
                || dispatcher.schedule(DXE_CORE_HANDLE, &file),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(
                || dispatcher.trust(DXE_CORE_HANDLE, &file),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| dispatcher.dispatch(), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(|| dispatcher.dispatcher(), Err(EfiError::NotReady));
            test_support::assert_checked_lock_failure(
                || dispatcher.add_fv_handles(Vec::new()),
                Err(EfiError::NotReady),
            );
            test_support::assert_checked_lock_failure(|| dispatcher.display_discovered_not_dispatched(), ());
            drop(guard);
            assert_eq!(dispatcher.schedule(DXE_CORE_HANDLE, &file), Err(EfiError::NotFound));
            assert_eq!(dispatcher.dispatch(), Ok(false));
        });
    }

    #[test]
    fn test_guid_ordering() {
        let g1 = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0, 0, 0, 0, 0, 0]);
        let g2 = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0, 0, 0, 0, 0, 1]);
        let g3 = efi::Guid::from_fields(0, 0, 0, 0, 1, &[0, 0, 0, 0, 0, 0]);
        let g4 = efi::Guid::from_fields(0, 0, 0, 1, 0, &[0, 0, 0, 0, 0, 0]);
        let g5 = efi::Guid::from_fields(0, 0, 1, 0, 0, &[0, 0, 0, 0, 0, 0]);
        let g6 = efi::Guid::from_fields(0, 1, 0, 0, 0, &[0, 0, 0, 0, 0, 0]);
        let g7 = efi::Guid::from_fields(1, 0, 0, 0, 0, &[0, 0, 0, 0, 0, 0]);

        // Test Partial Ord
        assert!(
            OrdGuid(g7) > OrdGuid(g6)
                && OrdGuid(g6) > OrdGuid(g5)
                && OrdGuid(g5) > OrdGuid(g4)
                && OrdGuid(g4) > OrdGuid(g3)
                && OrdGuid(g3) > OrdGuid(g2)
                && OrdGuid(g2) > OrdGuid(g1)
        );
        assert!(OrdGuid(g7) >= OrdGuid(g7));
        assert!(OrdGuid(g7) <= OrdGuid(g7));
        assert_ne!(OrdGuid(g7), OrdGuid(g6));
        assert_eq!(OrdGuid(g7), OrdGuid(g7));
        assert_eq!(g1.partial_cmp(&g2), Some(Ordering::Less));
        assert_eq!(g2.partial_cmp(&g1), Some(Ordering::Greater));
        assert_eq!(g1.partial_cmp(&g1), Some(Ordering::Equal));

        // Test Ord
        assert_eq!(OrdGuid(g4).max(OrdGuid(g5)), OrdGuid(g5));
        assert_eq!(OrdGuid(g4).max(OrdGuid(g3)), OrdGuid(g4));
        assert_eq!(OrdGuid(g4).min(OrdGuid(g5)), OrdGuid(g4));
        assert_eq!(OrdGuid(g4).min(OrdGuid(g3)), OrdGuid(g3));
        assert_eq!(OrdGuid(g4).clamp(OrdGuid(g3), OrdGuid(g5)), OrdGuid(g4));
        assert_eq!(OrdGuid(g1).clamp(OrdGuid(g3), OrdGuid(g5)), OrdGuid(g3));
        assert_eq!(OrdGuid(g7).clamp(OrdGuid(g3), OrdGuid(g5)), OrdGuid(g5));
        assert_eq!(OrdGuid(g1).cmp(&OrdGuid(g2)), Ordering::Less);
        assert_eq!(OrdGuid(g2).cmp(&OrdGuid(g1)), Ordering::Greater);
        assert_eq!(OrdGuid(g1).cmp(&OrdGuid(g1)), Ordering::Equal);
    }

    #[test]
    fn test_init_dispatcher() {
        set_logger();
        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();
        });
    }

    #[test]
    fn test_add_fv_handle_with_valid_fv() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();
            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            const DRIVERS_IN_DXEFV: usize = 131;
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                DRIVERS_IN_DXEFV
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handle_with_invalid_handle() {
        set_logger();
        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            let result = CORE.pi_dispatcher.add_fv_handles(vec![std::ptr::null_mut::<c_void>()]);
            assert!(result.is_err());
        });
    }

    #[test]
    fn test_add_fv_handle_with_failing_get_physical_address() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Monkey Patch get_physical_address to one that returns an error.
            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address1;

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                0
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handle_with_get_physical_address_of_0() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Monkey Patch get_physical_address to set address to 0.
            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address2;

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                0
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handle_with_wrong_address() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let fv_phys_addr = fv_raw.expose_provenance() as u64;
            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test FV state should be available")
                    .install_firmware_volume(fv_phys_addr, None)
                    .unwrap()
            };

            // Monkey Patch get_physical_address to set to a slightly invalid address.
            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address3;

            // SAFETY: Test-only mutable static is used under the global lock.
            unsafe { GET_PHYSICAL_ADDRESS3_VALUE = fv_phys_addr + 0x1000 };
            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            // SAFETY: Reset the test-only mutable static under the global lock.
            unsafe { GET_PHYSICAL_ADDRESS3_VALUE = 0 };

            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                0
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handle_with_child_fv() {
        set_logger();
        let mut file = File::open(test_collateral!("NESTEDFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };
            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            // 1 child FV should be pending contained in NESTEDFV.Fv
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .len(),
                1
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_display_discovered_not_dispatched_does_not_fail() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            CORE.pi_dispatcher.display_discovered_not_dispatched();
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_core_fw_col_event_protocol_notify() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let _ = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };
            PiDispatcher::<MockPlatformInfo>::fw_vol_event_protocol_notify_efiapi(
                std::ptr::null_mut::<c_void>(),
                std::ptr::null_mut::<c_void>(),
            );

            const DRIVERS_IN_DXEFV: usize = 131;
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                DRIVERS_IN_DXEFV
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_dispatch_when_already_dispatching() {
        set_logger();
        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .executing = true;
            let result = CORE.pi_dispatcher.dispatcher();
            assert_eq!(result, Err(EfiError::AlreadyStarted));
        });
    }

    #[test]
    fn test_dispatch_with_nothing_to_dispatch() {
        set_logger();
        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            let result = CORE.pi_dispatcher.dispatcher();
            assert_eq!(result, Err(EfiError::NotFound));
        });
    }

    #[test]
    fn test_dispatch() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            // Cannot actually dispatch
            let result = CORE.pi_dispatcher.dispatcher();
            assert_eq!(result, Err(EfiError::NotFound));
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_core_schedule() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();
            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            // No SOR drivers to schedule in DXEFV, but we can test all the way to detecting that it does not have a SOR depex.
            let result = CORE
                .pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .schedule(
                    handle,
                    &efi::Guid::from_bytes(uuid::Uuid::from_u128(0x1fa1f39e_feff_4aae_bd7b_38a070a3b609).as_bytes()),
                );
            assert_eq!(result, Err(EfiError::NotFound));
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_fv_authentication() {
        set_logger();

        let mut file = File::open(test_collateral!("NESTEDFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            static SECURITY_CALL_EXECUTED: AtomicBool = AtomicBool::new(false);
            extern "efiapi" fn mock_file_authentication_state(
                this: *mut patina::pi::protocol::security::SecurityProtocol,
                authentication_status: u32,
                file: *mut efi::protocols::device_path::Protocol,
            ) -> efi::Status {
                assert!(!this.is_null());
                assert_eq!(authentication_status, 0);

                // SAFETY: `file` is a valid device path pointer provided by the dispatcher for this callback.
                unsafe {
                    let mut node_walker = DevicePathWalker::new(file);
                    //outer FV of NESTEDFV.Fv does not have an extended header so expect MMAP device path.
                    let fv_node = node_walker.next().unwrap();
                    assert_eq!(fv_node.header().r#type, efi::protocols::device_path::TYPE_HARDWARE);
                    assert_eq!(fv_node.header().sub_type, efi::protocols::device_path::Hardware::SUBTYPE_MMAP);

                    //Internal nested FV file name is 2DFBCBC7-14D6-4C70-A9C5-AD0AD03F4D75
                    let file_node = node_walker.next().unwrap();
                    assert_eq!(file_node.header().r#type, efi::protocols::device_path::TYPE_MEDIA);
                    assert_eq!(
                        file_node.header().sub_type,
                        efi::protocols::device_path::Media::SUBTYPE_PIWG_FIRMWARE_FILE
                    );
                    assert_eq!(file_node.data(), uuid!("2DFBCBC7-14D6-4C70-A9C5-AD0AD03F4D75").to_bytes_le());

                    //device path end node
                    let end_node = node_walker.next().unwrap();
                    assert_eq!(end_node.header().r#type, efi::protocols::device_path::TYPE_END);
                    assert_eq!(end_node.header().sub_type, efi::protocols::device_path::End::SUBTYPE_ENTIRE);
                }

                SECURITY_CALL_EXECUTED.store(true, core::sync::atomic::Ordering::SeqCst);

                efi::Status::SUCCESS
            }

            let security_protocol = patina::pi::protocol::security::SecurityProtocol {
                file_authentication_state: mock_file_authentication_state,
            };

            PROTOCOL_DB
                .install_protocol_interface(
                    None,
                    patina::pi::protocol::security::PROTOCOL_GUID.into_inner(),
                    &raw const security_protocol as *mut _,
                )
                .unwrap();
            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test FV state should be available")
                    .install_firmware_volume(fv.as_ptr() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            CORE.pi_dispatcher.dispatcher().unwrap();

            assert!(SECURITY_CALL_EXECUTED.load(core::sync::atomic::Ordering::SeqCst));
        });
    }

    #[test]
    fn test_fv_already_installed() {
        set_logger();

        with_locked_state(|| {
            // Load a test FV and install it
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");

            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let _handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            // Get the actual FV name GUID from the installed FV
            let actual_fv_guid = {
                // SAFETY: fv_raw points to a valid FV buffer for parsing in this test.
                let volume = unsafe { VolumeRef::new_from_address(fv_raw.expose_provenance() as u64).unwrap() };
                volume.fv_name().expect("Test FV should have a name GUID")
            };

            // Check that the installed FV is detected
            assert!(
                CORE.pi_dispatcher.is_fv_already_installed(actual_fv_guid.into_inner()),
                "Should return true when FV is installed"
            );

            // Check that a non-existent FV GUID is not detected
            let non_existent_guid =
                efi::Guid::from_fields(0x11111111, 0x2222, 0x3333, 0x44, 0x55, &[0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB]);
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(non_existent_guid),
                "Should return false for non-existent FV GUID"
            );

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn test_is_fv_already_installed_error_paths() {
        set_logger();

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();
            // Test that no FVB handles installed returns false
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(efi::Guid::from_fields(
                    0xAAAAAAAA,
                    0xBBBB,
                    0xCCCC,
                    0xDD,
                    0xEE,
                    &[0xFF, 0x00, 0x11, 0x22, 0x33, 0x44],
                )),
                "Should return false when no FVB handles exist"
            );

            // Test that installing an FV and checking a non-matching GUID returns false
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let _handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            // Test that a non-matching GUID returns false
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(efi::Guid::from_fields(
                    0x11111111,
                    0x2222,
                    0x3333,
                    0x44,
                    0x55,
                    &[0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB],
                )),
                "Should return false when GUID doesn't match any installed FV"
            );

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn test_dispatch_with_duplicate_fv_prevention() {
        set_logger();

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // Load the parent FV that contains a compressed child FV
            let mut file = File::open(test_collateral!("NESTEDFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            // Install the parent FV
            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let parent_handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            CORE.pi_dispatcher.add_fv_handles(vec![parent_handle]).expect("Failed to add parent FV handle");

            // Verify that there is a pending FV image file (the compressed child)
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .len(),
                1,
                "Should have one pending FV image file"
            );

            // Get the child FV GUID from the pending image
            let child_fv_sections = CORE
                .pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_firmware_volume_images
                .first()
                .map(|img| img.fv_sections.clone())
                .expect("There should be a pending FV image"); // Extract and install the child FV separately to simulate it being already installed
            if let Some(section) = child_fv_sections.first() {
                let child_fv_data = section.try_content_as_slice().expect("Should be able to get child FV data");
                // SAFETY: child_fv_data points to a valid FV image buffer for parsing.
                let child_volume = unsafe { VolumeRef::new_from_address(child_fv_data.as_ptr() as u64) }
                    .expect("Should be able to parse the child FV");

                if let Some(child_fv_guid) = child_volume.fv_name() {
                    // Install the child FV directly
                    let child_fv_box: Box<[u8]> = Box::from(child_fv_data);
                    let child_fv_raw = Box::into_raw(child_fv_box);
                    // SAFETY: child_fv_raw is leaked for the duration of this test scope.
                    let _child_handle = unsafe {
                        CORE.pi_dispatcher
                            .install_firmware_volume(child_fv_raw.expose_provenance() as u64, Some(parent_handle))
                            .expect("Should be able to install the child FV")
                    };

                    assert!(
                        CORE.pi_dispatcher.is_fv_already_installed(child_fv_guid.into_inner()),
                        "Child FV should be detected as already installed"
                    );

                    // Dispatch should now skip the child FV since it's already installed
                    let dispatch_result = CORE.pi_dispatcher.dispatch();

                    assert!(
                        dispatch_result.is_ok() || dispatch_result == Err(EfiError::NotFound),
                        "Dispatch should complete without error or return NotFound"
                    );

                    // The pending child FV should be removed now
                    assert_eq!(
                        CORE.pi_dispatcher
                            .dispatcher_context
                            .checked_lock()
                            .expect("test dispatcher state should be available")
                            .pending_firmware_volume_images
                            .len(),
                        0,
                        "Pending FV images should be empty after dispatch skipped duplicate"
                    );

                    // SAFETY: child_fv_raw was created from Box::into_raw and is dropped only once here.
                    let _dropped_child = unsafe { Box::from_raw(child_fv_raw) };
                }
            }

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn test_is_fv_already_installed_with_null_fvb() {
        set_logger();

        with_locked_state(|| {
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");

            PROTOCOL_DB
                .uninstall_protocol_interface(handle, firmware_volume_block::PROTOCOL_GUID.into_inner(), protocol)
                .expect("Failed to uninstall protocol");

            PROTOCOL_DB
                .install_protocol_interface(
                    Some(handle),
                    firmware_volume_block::PROTOCOL_GUID.into_inner(),
                    core::ptr::null_mut::<c_void>(),
                )
                .expect("Failed to install null protocol");

            // Should return false since the FVB protocol is null
            let test_guid =
                efi::Guid::from_fields(0xAAAAAAAA, 0xBBBB, 0xCCCC, 0xDD, 0xEE, &[0xFF, 0x00, 0x11, 0x22, 0x33, 0x44]);
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(test_guid),
                "Should return false when the FVB protocol is null"
            );

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn core_uninstall_should_refuse_fv_fvb_and_device_path_installed_by_the_core() {
        set_logger();

        with_locked_state(|| {
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            let fvb_guid = firmware_volume_block::PROTOCOL_GUID.into_inner();
            let fv_guid = pi::protocol::firmware_volume::PROTOCOL_GUID.into_inner();
            let dp_guid = efi::protocols::device_path::PROTOCOL_GUID;

            let fvb_interface =
                PROTOCOL_DB.get_interface_for_handle(handle, fvb_guid).expect("Failed to get FVB protocol");
            let fv_interface =
                PROTOCOL_DB.get_interface_for_handle(handle, fv_guid).expect("Failed to get FV protocol");
            let dp_interface =
                PROTOCOL_DB.get_interface_for_handle(handle, dp_guid).expect("Failed to get device path protocol");

            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, fvb_guid));
            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, fv_guid));
            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, dp_guid));

            assert_eq!(
                Err(EfiError::AccessDenied),
                crate::protocols::core_uninstall_protocol_interface(handle, fvb_guid, fvb_interface)
            );
            assert_eq!(
                Err(EfiError::AccessDenied),
                crate::protocols::core_uninstall_protocol_interface(handle, fv_guid, fv_interface)
            );
            assert_eq!(
                Err(EfiError::AccessDenied),
                crate::protocols::core_uninstall_protocol_interface(handle, dp_guid, dp_interface)
            );

            assert_eq!(Ok(fvb_interface), PROTOCOL_DB.get_interface_for_handle(handle, fvb_guid));
            assert_eq!(Ok(fv_interface), PROTOCOL_DB.get_interface_for_handle(handle, fv_guid));
            assert_eq!(Ok(dp_interface), PROTOCOL_DB.get_interface_for_handle(handle, dp_guid));

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn add_fv_handles_should_flag_fvb_and_device_path_as_non_removable() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Simulate an FVB installed by an external driver: clear the flags the core set.
            let fvb_guid = firmware_volume_block::PROTOCOL_GUID.into_inner();
            let dp_guid = efi::protocols::device_path::PROTOCOL_GUID;
            PROTOCOL_DB.set_protocol_non_removable(handle, fvb_guid, false).unwrap();
            PROTOCOL_DB.set_protocol_non_removable(handle, dp_guid, false).unwrap();

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, fvb_guid));
            assert_eq!(Ok(true), PROTOCOL_DB.is_protocol_non_removable(handle, dp_guid));
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn add_fv_handles_should_not_flag_a_skipped_fvb() {
        set_logger();
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv is leaked to ensure it is not freed and remains valid for the duration of the program.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Simulate an FVB installed by an external driver: clear the flags the core set.
            let fvb_guid = firmware_volume_block::PROTOCOL_GUID.into_inner();
            let dp_guid = efi::protocols::device_path::PROTOCOL_GUID;
            PROTOCOL_DB.set_protocol_non_removable(handle, fvb_guid, false).unwrap();
            PROTOCOL_DB.set_protocol_non_removable(handle, dp_guid, false).unwrap();

            // Monkey Patch get_physical_address to one that returns an error, so the FV is skipped.
            let protocol = PROTOCOL_DB.get_interface_for_handle(handle, fvb_guid).expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address1;

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                0
            );

            assert_eq!(Ok(false), PROTOCOL_DB.is_protocol_non_removable(handle, fvb_guid));
            assert_eq!(Ok(false), PROTOCOL_DB.is_protocol_non_removable(handle, dp_guid));
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_is_fv_already_installed_with_get_physical_address_error() {
        set_logger();

        with_locked_state(|| {
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // Patch get_physical_address to return an error
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address1;

            let test_guid =
                efi::Guid::from_fields(0xAAAAAAAA, 0xBBBB, 0xCCCC, 0xDD, 0xEE, &[0xFF, 0x00, 0x11, 0x22, 0x33, 0x44]);
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(test_guid),
                "Should return false when get_physical_address fails"
            );

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn test_is_fv_already_installed_with_zero_address() {
        set_logger();

        with_locked_state(|| {
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            // Patch get_physical_address to return zero
            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address2;

            let test_guid =
                efi::Guid::from_fields(0xAAAAAAAA, 0xBBBB, 0xCCCC, 0xDD, 0xEE, &[0xFF, 0x00, 0x11, 0x22, 0x33, 0x44]);
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(test_guid),
                "Should return false when the address is zero"
            );

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
        });
    }

    #[test]
    fn test_is_fv_already_installed_with_invalid_volume() {
        set_logger();

        with_locked_state(|| {
            let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
            let mut fv: Vec<u8> = Vec::new();
            file.read_to_end(&mut fv).expect("failed to read test file");
            let fv = fv.into_boxed_slice();
            let fv_raw = Box::into_raw(fv);

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle =
                unsafe { CORE.pi_dispatcher.install_firmware_volume(fv_raw.expose_provenance() as u64, None).unwrap() };

            // Create some invalid FV data in memory
            let invalid_fv_data = vec![0xFFu8; 1024];
            let invalid_fv_box = invalid_fv_data.into_boxed_slice();
            let invalid_fv_raw = Box::into_raw(invalid_fv_box);

            // Patch get_physical_address to return the invalid FV address
            let protocol = PROTOCOL_DB
                .get_interface_for_handle(handle, firmware_volume_block::PROTOCOL_GUID.into_inner())
                .expect("Failed to get FVB protocol");
            let protocol = protocol.cast::<firmware_volume_block::FirmwareVolumeBlockProtocol>();
            // SAFETY: protocol was retrieved from PROTOCOL_DB and remains valid for this test scope.
            unsafe { &mut *protocol }.get_physical_address = get_physical_address3;

            // Set to the address of the invalid FV data
            // SAFETY: Test-only mutable static is used under the global lock.
            unsafe { GET_PHYSICAL_ADDRESS3_VALUE = invalid_fv_raw.expose_provenance() as u64 };

            let test_guid =
                efi::Guid::from_fields(0xAAAAAAAA, 0xBBBB, 0xCCCC, 0xDD, 0xEE, &[0xFF, 0x00, 0x11, 0x22, 0x33, 0x44]);
            assert!(
                !CORE.pi_dispatcher.is_fv_already_installed(test_guid),
                "Should return false when volume parsing fails"
            );

            // SAFETY: Reset the test-only mutable static under the global lock.
            unsafe { GET_PHYSICAL_ADDRESS3_VALUE = 0 };

            // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
            // SAFETY: invalid_fv_raw was created from Box::into_raw and is dropped only once here.
            let _dropped_invalid_fv = unsafe { Box::from_raw(invalid_fv_raw) };
        });
    }

    #[test]
    fn test_display_discovered_not_dispatched_with_named_driver() {
        with_locked_state(|| {
            use patina_ffs::section::SectionHeader;

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // Build a minimal PE32 section (content doesn't matter for this test).
            let pe32_header = SectionHeader::Standard(ffs::section::raw_type::PE32, 4);
            let pe32_section = Section::new_from_header_with_data(pe32_header, vec![0u8; 4]).expect("PE32 section");

            let test_guid =
                efi::Guid::from_fields(0xAABBCCDD, 0x1122, 0x3344, 0x55, 0x66, &[0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC]);

            // Driver with a UI name.
            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_drivers
                .push(PendingDriver {
                    firmware_volume_handle: std::ptr::null_mut(),
                    device_path: std::ptr::null_mut(),
                    file_name: test_guid,
                    name: Some(String::from("TestDriver")),
                    depex: None,
                    pe32: pe32_section,
                    image_handle: None,
                    security_status: efi::Status::NOT_READY,
                });

            // Build another PE32 section for the unnamed driver.
            let pe32_header2 = SectionHeader::Standard(ffs::section::raw_type::PE32, 4);
            let pe32_section2 = Section::new_from_header_with_data(pe32_header2, vec![0u8; 4]).expect("PE32 section");

            // Driver without a UI name.
            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_drivers
                .push(PendingDriver {
                    firmware_volume_handle: std::ptr::null_mut(),
                    device_path: std::ptr::null_mut(),
                    file_name: test_guid,
                    name: None,
                    depex: None,
                    pe32: pe32_section2,
                    image_handle: None,
                    security_status: efi::Status::NOT_READY,
                });

            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers
                    .len(),
                2
            );
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers[0]
                    .name
                    .as_deref(),
                Some("TestDriver")
            );
            assert!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_drivers[1]
                    .name
                    .is_none()
            );

            // Verify display doesn't panic for both named and unnamed drivers.
            CORE.pi_dispatcher.display_discovered_not_dispatched();
        });
    }

    #[test]
    fn test_display_discovered_not_dispatched_parses_ui_name_from_fv() {
        let mut file = File::open(test_collateral!("DXEFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw points to a valid boxed slice that outlives this closure.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            let has_named = CORE
                .pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_drivers
                .iter()
                .any(|d| d.name.is_some());
            // At least one driver in the test FV should have a UI name section.
            assert!(has_named, "Expected at least one driver with a parsed UI name");

            // Verify display doesn't panic with a mix of named/unnamed drivers.
            CORE.pi_dispatcher.display_discovered_not_dispatched();
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_dispatch_with_corrupted_fv_section() {
        set_logger();

        with_locked_state(|| {
            // Create corrupted FV data (an invalid FV signature/header)
            let corrupted_fv_data = vec![0xFFu8; 256];

            // Create a valid FirmwareVolumeImage section header with the corrupted data
            use patina_ffs::section::SectionHeader;
            let section_header = SectionHeader::Standard(ffs::section::raw_type::FIRMWARE_VOLUME_IMAGE, 256);

            // Create a section with a valid header but corrupted FV data
            let corrupted_section = Section::new_from_header_with_data(section_header, corrupted_fv_data)
                .expect("Should create section from header and data");

            // Create a pending FV image with the corrupted section
            let pending_fv = PendingFirmwareVolumeImage {
                parent_fv_handle: std::ptr::null_mut(),
                file_name: efi::Guid::from_fields(
                    0x11111111,
                    0x2222,
                    0x3333,
                    0x44,
                    0x55,
                    &[0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB],
                ),
                depex: None,
                fv_sections: vec![corrupted_section],
            };

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // Add the pending FV to the dispatcher
            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_firmware_volume_images
                .push(pending_fv);

            // Dispatch should log a warning and continue
            let result = CORE.pi_dispatcher.dispatch();

            assert!(
                result.is_ok() || result == Err(EfiError::NotFound),
                "Dispatch should handle corrupted FV section gracefully"
            );

            // The corrupted FV should have been removed from pending FV images
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .len(),
                0,
                "A corrupted FV should be removed after a dispatch attempt"
            );
        });
    }

    #[test]
    fn test_add_fv_handles_skips_child_fv_with_fv2_hob() {
        set_logger();
        let mut file = File::open(test_collateral!("NESTEDFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            use patina::pi::hob;

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Build an FV2 HOB matching the child FV file in NESTEDFV.Fv.
            // The child FV file name is 2DFBCBC7-14D6-4C70-A9C5-AD0AD03F4D75 and the outer FV has no extended
            // header, so fv_name falls back to the zero GUID.
            let child_file_name = BinaryGuid::from_string("2DFBCBC7-14D6-4C70-A9C5-AD0AD03F4D75");
            let zero_guid = BinaryGuid::from_string("00000000-0000-0000-0000-000000000000");
            let fv2_hob = hob::FirmwareVolume2 {
                header: hob::HobHeader {
                    r#type: hob::FV2,
                    length: core::mem::size_of::<hob::FirmwareVolume2>() as u16,
                    reserved: 0,
                },
                base_address: 0,
                length: 0,
                fv_name: zero_guid,
                file_name: child_file_name,
            };

            let mut hob_list = HobList::new();
            hob_list.push(Hob::FirmwareVolume2(&fv2_hob));

            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .cache_pre_extracted_fv_hobs(&hob_list);
            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            // The child FV should have been skipped because the FV2 HOB matches it.
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .len(),
                0,
                "Child FV should be skipped when a matching FV2 HOB exists"
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handles_skips_child_fv_with_extracted_fv3_hob() {
        set_logger();
        let mut file = File::open(test_collateral!("NESTEDFV.Fv")).unwrap();
        let mut fv: Vec<u8> = Vec::new();
        file.read_to_end(&mut fv).expect("failed to read test file");
        let fv = fv.into_boxed_slice();
        let fv_raw = Box::into_raw(fv);

        with_locked_state(|| {
            use patina::pi::hob;

            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            // Build an FV3 HOB with extracted_fv=true matching the child FV file in NESTEDFV.Fv.
            let child_file_name = BinaryGuid::from_string("2DFBCBC7-14D6-4C70-A9C5-AD0AD03F4D75");
            let zero_guid = BinaryGuid::from_string("00000000-0000-0000-0000-000000000000");
            let fv3_hob = hob::FirmwareVolume3 {
                header: hob::HobHeader {
                    r#type: hob::FV3,
                    length: core::mem::size_of::<hob::FirmwareVolume3>() as u16,
                    reserved: 0,
                },
                base_address: 0,
                length: 0,
                authentication_status: 0,
                extracted_fv: true.into(),
                fv_name: zero_guid,
                file_name: child_file_name,
            };

            let mut hob_list = HobList::new();
            hob_list.push(Hob::FirmwareVolume3(&fv3_hob));

            CORE.pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .cache_pre_extracted_fv_hobs(&hob_list);
            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            // The child FV should have been skipped because the extracted FV3 HOB matches it.
            assert_eq!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .len(),
                0,
                "Child FV should be skipped when a matching extracted FV3 HOB exists"
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }

    #[test]
    fn test_add_fv_handles_skips_files_with_corrupt_sections() {
        use patina_ffs::{file::File as FfsFile, section::SectionHeader, volume::Volume};

        set_logger();
        let pe32 =
            || Section::new_from_header_with_data(SectionHeader::Standard(ffs::section::raw_type::PE32, 4), vec![0; 4]);
        let file = |id: u8, file_type: u8, sections: Vec<Section>| {
            let mut file = FfsFile::new(BinaryGuid::from_bytes(&[id; 16]), file_type);
            file.sections_mut().extend(sections);
            file
        };
        // A compressed section whose payload does not decompress to the declared size.
        let corrupt = || {
            Section::new_from_header_with_data(
                SectionHeader::Compression(
                    ffs::section::header::Compression {
                        uncompressed_length: 16,
                        compression_type: ffs::section::header::STANDARD_COMPRESSION,
                    },
                    8,
                ),
                vec![4, 0, 0, 0, 16, 0, 0, 0],
            )
        };
        let driver = ffs::file::raw::r#type::DRIVER;
        let fv_image = ffs::file::raw::r#type::FIRMWARE_VOLUME_IMAGE;

        let mut volume = Volume::new(vec![pi::fw_fs::fv::BlockMapEntry { num_blocks: 1, length: 0x1000 }]);
        volume.files_mut().push(file(1, driver, vec![pe32().unwrap()]));
        volume.files_mut().push(file(2, driver, vec![pe32().unwrap(), corrupt().unwrap()]));
        volume.files_mut().push(file(3, fv_image, vec![corrupt().unwrap()]));
        volume.files_mut().push(file(4, driver, vec![pe32().unwrap()]));
        let fv_raw = Box::into_raw(volume.serialize().unwrap().into_boxed_slice());

        with_locked_state(|| {
            static CORE: MockCore = MockCore::new(NullSectionExtractor::new());
            CORE.override_instance();

            // SAFETY: fv_raw is leaked for the duration of this test scope.
            let handle = unsafe {
                CORE.pi_dispatcher
                    .fv_data
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .install_firmware_volume(fv_raw.expose_provenance() as u64, None)
                    .unwrap()
            };

            CORE.pi_dispatcher.add_fv_handles(vec![handle]).expect("Failed to add FV handle");

            let pending: Vec<efi::Guid> = CORE
                .pi_dispatcher
                .dispatcher_context
                .checked_lock()
                .expect("test dispatcher state should be available")
                .pending_drivers
                .iter()
                .map(|d| d.file_name)
                .collect();
            assert_eq!(pending, [efi::Guid::from_bytes(&[1; 16]), efi::Guid::from_bytes(&[4; 16])]);
            assert!(
                CORE.pi_dispatcher
                    .dispatcher_context
                    .checked_lock()
                    .expect("test dispatcher state should be available")
                    .pending_firmware_volume_images
                    .is_empty()
            );
        });

        // SAFETY: fv_raw was created from Box::into_raw and is dropped only once here.
        let _dropped_fv = unsafe { Box::from_raw(fv_raw) };
    }
}
