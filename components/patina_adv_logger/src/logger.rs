//! UEFI Advanced Logger Support
//!
//! This module provides a struct that implements `log::Log` for writing to a `SerialIO`
//! and the advanced logger memory log. This module is written to be phase agnostic.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use crate::{
    memory_log::{self, LogEntry},
    writer::AdvancedLogWriter,
};
use core::{ffi::c_void, marker::Send, ptr};
use log::Level;
use patina::standard::efi;
use patina::{
    component::service::{Service, cell::ServiceCell, perf_timer::ArchTimerFunctionality},
    debug::log::{DEBUG_ERROR, DEBUG_INFO, DEBUG_VERBOSE, DEBUG_WARN, Format},
    error::EfiError,
    peripheral::serial::{SerialIO, shared::SharedSerial},
    pi::hob::{Hob, HobListView},
};
use spin::RwLock;

// Exists for the debugger to find the log buffer.
#[used]
static mut DBG_ADV_LOG_BUFFER: u64 = 0;

/// Per-target filter that binds a target name prefix with its log level and optional hardware print level override.
pub struct TargetFilter<'a> {
    /// Target name prefix to match.
    pub target: &'a str,
    /// Maximum log level for this target. Messages above this are dropped entirely.
    pub log_level: log::LevelFilter,
    /// Optional override for the hardware print level for this target. Messages above this level will not be printed
    /// to the hardware port, but may still be logged to the memory log based on `log_level` and the overall `max_level`.
    /// - `None` = use global `hw_print_level` from memory log header.
    /// - `Some(level_filter)` Use the provided level filter to control hardware printing for this target, instead
    ///   of the global `hw_print_level`.
    pub hw_filter_override: Option<log::LevelFilter>,
}

/// The logger for memory/hardware port logging.
pub struct AdvancedLogger<'a, S>
where
    S: SerialIO + Send,
{
    hardware_port: SharedSerial<S>,
    target_filters: &'a [TargetFilter<'a>],
    max_level: log::LevelFilter,
    hw_print_level_override_callback: Option<fn(u32) -> u32>,
    format: Format,
    memory_log: RwLock<Option<AdvancedLogWriter>>,
    pub(crate) timer: ServiceCell<dyn ArchTimerFunctionality>,
}

impl<'a, S> AdvancedLogger<'a, S>
where
    S: SerialIO + Send,
{
    /// Creates a new `AdvancedLogger`.
    ///
    /// ## Arguments
    ///
    /// * `format` - The format to use for logging.
    /// * `target_filters` - Per-target filters that control log level and optionally the hardware print filter.
    /// * `max_level` - The maximum log level to log.
    /// * `hardware_port` - The hardware port to write logs to.
    ///
    pub const fn new(
        format: Format,
        target_filters: &'a [TargetFilter<'a>],
        max_level: log::LevelFilter,
        hardware_port: S,
    ) -> Self {
        Self {
            hardware_port: SharedSerial::new(hardware_port).with_blocking(),
            target_filters,
            max_level,
            hw_print_level_override_callback: None,
            format,
            memory_log: RwLock::new(None),
            timer: ServiceCell::new(),
        }
    }

    /// Enables blocking hardware-port access so concurrent writes are serialized.
    ///
    /// This may be enabled on systems that support MP services where the APs may log concurrently.
    #[must_use]
    pub const fn with_concurrency_allowed(mut self) -> Self {
        self.hardware_port.enable_blocking();
        self
    }

    /// Sets a callback that can override the effective hardware print level before each hardware port write.
    ///
    /// The callback receives the hardware print level selected from the memory log header or matching target filter
    /// and returns the level to use. This can be used for dynamic platform filtering to the hw port. Adv Logger will
    /// call this at the start of each Rust log message and each Advanced Logger protocol write when a hardware
    /// print level is available. As such, this is a hot path and should be performant and not cause any logging
    /// to occur.
    ///
    /// ## Examples
    ///
    /// ```
    /// use patina::{debug::log::Format, peripheral::serial::uart::UartNull};
    /// use patina_adv_logger::logger::AdvancedLogger;
    ///
    /// fn platform_hw_print_level(hw_print_level: u32) -> u32 {
    ///     // do something exciting here
    ///     hw_print_level
    /// }
    ///
    /// let logger = AdvancedLogger::new(
    ///     Format::Standard,
    ///     &[],
    ///     log::LevelFilter::Info,
    ///     UartNull {},
    /// )
    /// .with_hw_print_level_override(|log_level| platform_hw_print_level(log_level));
    /// ```
    #[must_use]
    pub const fn with_hw_print_level_override(mut self, callback: fn(u32) -> u32) -> Self {
        self.hw_print_level_override_callback = Some(callback);
        self
    }

    /// Initializes the performance timer service for timestamping log entries.
    /// Should only be called once during setup.
    ///
    /// ## Errors
    /// Returns [`EfiError::AlreadyStarted`] if the timer was already initialized.
    pub fn init_timer(&self, timer: Service<dyn ArchTimerFunctionality>) -> Result<(), EfiError> {
        self.timer.publish(timer).map_err(|_| EfiError::AlreadyStarted)
    }

    /// Initialize the advanced logger.
    ///
    /// Initializes the advanced logger memory log based on the provided physical hob
    /// list. The physical hob list is used so this can be initialized before memory
    /// allocations.
    ///
    /// ## Safety
    ///
    /// The caller must ensure that the provided physical hob list pointer is valid and well structured. Failure to do
    /// so may result in unexpected memory access and undefined behavior.
    ///
    pub unsafe fn init(&self, physical_hob_list: *const c_void) -> Result<(), EfiError> {
        debug_assert!(!physical_hob_list.is_null(), "Could not initialize adv logger due to null hob list.");
        // SAFETY: The caller provides a complete, valid HOB list that stays live and unmodified.
        let hob_list = unsafe { HobListView::from_ptr(physical_hob_list) }.map_err(|error| {
            log::error!("Could not initialize adv logger due to invalid HOB list layout: {error}");
            EfiError::InvalidParameter
        })?;
        for hob in hob_list {
            if let Hob::GuidHob(guid_hob, data) = hob
                && guid_hob.name == memory_log::ADV_LOGGER_HOB_GUID
            {
                // SAFETY: The HOB will have a address of the log info
                // immediately following the HOB header.
                unsafe {
                    let address: *const efi::PhysicalAddress = ptr::from_ref(data).cast::<efi::PhysicalAddress>();
                    let log_info_addr = (*address) as efi::PhysicalAddress;
                    self.set_log_info_address(log_info_addr);
                };
                return Ok(());
            }
        }

        Err(EfiError::NotFound)
    }

    /// Writes a log entry to the hardware port and memory log if available.
    pub(crate) fn log_write(&self, error_level: u32, hw_write: bool, data: &[u8]) {
        let log_guard = self.memory_log.read();
        if let Some(memory_log) = log_guard.as_ref() {
            let timestamp = self.timer.map_or(0, |timer| timer.cpu_count());
            let _ = memory_log.add_log_entry(LogEntry {
                phase: memory_log::ADVANCED_LOGGER_PHASE_DXE,
                level: error_level,
                timestamp,
                data,
            });
        }

        if hw_write {
            let _ = self.hardware_port.write(data);
        }
    }

    pub(crate) fn hardware_write_enabled(&self, error_level: u32, hw_print_mask_override: Option<u32>) -> bool {
        self.refresh_log_info_address();
        let hw_print_mask_override = if let Some(callback) = self.hw_print_level_override_callback {
            let hw_print_level = hw_print_mask_override.or_else(|| {
                let log_guard = self.memory_log.read();
                log_guard.as_ref().map(AdvancedLogWriter::hw_print_level)
            });
            hw_print_level.map(callback)
        } else {
            hw_print_mask_override
        };
        let log_guard = self.memory_log.read();
        log_guard.as_ref().is_none_or(|memory_log| match hw_print_mask_override {
            Some(hw_print_level) => memory_log.hardware_write_enabled_with_mask(error_level, hw_print_level),
            None => memory_log.hardware_write_enabled(error_level),
        })
    }

    /// Sets the address of the advanced logger memory log.
    pub(crate) fn set_log_info_address(&self, address: efi::PhysicalAddress) {
        {
            // If already initialized with the same address, there is nothing to do
            let log_guard = self.memory_log.read();
            if log_guard.as_ref().is_some_and(|log| log.get_address() == address) {
                return;
            }
        }

        // SAFETY: The caller must ensure the address is valid for an AdvancedLogWriter type.
        if let Some(log) = unsafe { AdvancedLogWriter::adopt_memory_log(address) } {
            let current_frequency = log.get_frequency();

            {
                let mut memory_log_guard = self.memory_log.write();
                *memory_log_guard = Some(log);
            }
            // Drop the lock before logging

            log::info!("Advanced logger buffer initialized. Address = {address:#x}");

            // The frequency may not be initialized, if not do so now.
            if current_frequency == 0 {
                let frequency = self.timer.map_or(0, |timer| timer.perf_frequency());
                // Re-acquire lock to set frequency
                let log_guard = self.memory_log.read();
                if let Some(memory_log) = log_guard.as_ref() {
                    memory_log.set_frequency(frequency);
                }
            }

            // SAFETY: This is only set for discoverability while debugging.
            unsafe {
                DBG_ADV_LOG_BUFFER = address;
            }
        } else {
            log::error!("Failed to initialize on existing advanced logger buffer!");
        }
    }

    #[allow(dead_code)]
    pub(crate) fn get_log_address(&self) -> Option<efi::PhysicalAddress> {
        let log_guard = self.memory_log.read();
        log_guard.as_ref().map(super::writer::AdvancedLogWriter::get_address)
    }

    fn refresh_log_info_address(&self) {
        let (current_address, new_address) = {
            let log_guard = self.memory_log.read();
            let Some(log) = log_guard.as_ref() else {
                return;
            };
            (log.get_address(), log.get_new_logger_info_address())
        };

        if let Some(new_address) = new_address
            && new_address != current_address
        {
            self.set_log_info_address(new_address);
        }
    }

    /// Returns the matching target filter for the given target name, if any.
    fn target_filter(&self, target: &str) -> Option<&TargetFilter<'a>> {
        self.target_filters.iter().find(|f| target.starts_with(f.target))
    }
}

impl<S> log::Log for AdvancedLogger<'_, S>
where
    S: SerialIO + Send,
{
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let max_level = self.target_filter(metadata.target()).map_or(self.max_level, |f| f.log_level);
        metadata.level().to_level_filter() <= max_level
    }

    fn log(&self, record: &log::Record) {
        let filter = self.target_filter(record.target());
        let max_level = filter.map_or(self.max_level, |f| f.log_level);

        if record.metadata().level().to_level_filter() <= max_level {
            let level = log_level_to_debug_level(record.metadata().level());
            let hw_print_mask_override = filter.and_then(|f| f.hw_filter_override).map(log_level_filter_to_debug_mask);
            let mut writer = BufferedWriter::new(level, hw_print_mask_override, self);
            self.format.write(&mut writer, record);
            writer.flush();
        }
    }

    fn flush(&self) {
        // nothing we can do if this fails, just ignore it
        let _ = self.hardware_port.flush();
    }
}

/// Converts a `log::Level` to an EDK II Debug Level.
#[cfg_attr(coverage, coverage(off))]
const fn log_level_to_debug_level(level: Level) -> u32 {
    match level {
        Level::Error => DEBUG_ERROR,
        Level::Info | Level::Debug => DEBUG_INFO,
        Level::Trace => DEBUG_VERBOSE,
        Level::Warn => DEBUG_WARN,
    }
}

/// Converts a `log::LevelFilter` to a hardware print mask.
#[cfg_attr(coverage, coverage(off))]
const fn log_level_filter_to_debug_mask(level_filter: log::LevelFilter) -> u32 {
    match level_filter {
        log::LevelFilter::Error => DEBUG_ERROR,
        log::LevelFilter::Warn => DEBUG_ERROR | DEBUG_WARN,
        log::LevelFilter::Info => DEBUG_ERROR | DEBUG_WARN | DEBUG_INFO,
        log::LevelFilter::Debug | log::LevelFilter::Trace => DEBUG_ERROR | DEBUG_WARN | DEBUG_INFO | DEBUG_VERBOSE,
        log::LevelFilter::Off => 0,
    }
}

/// Size of the buffer for the buffered writer.
const WRITER_BUFFER_SIZE: usize = 128;

/// A wrapper for buffering and redirecting writes from the formatter.
struct BufferedWriter<'a, S>
where
    S: SerialIO + Send,
{
    level: u32,
    hw_write: bool,
    writer: &'a AdvancedLogger<'a, S>,
    buffer: [u8; WRITER_BUFFER_SIZE],
    buffer_size: usize,
}

impl<'a, S> BufferedWriter<'a, S>
where
    S: SerialIO + Send,
{
    /// Creates a new `BufferedWriter` with the specified log level, optional hardware print mask override, and writer.
    fn new(level: u32, hw_print_mask_override: Option<u32>, writer: &'a AdvancedLogger<'a, S>) -> Self {
        let hw_write = writer.hardware_write_enabled(level, hw_print_mask_override);

        Self { level, hw_write, writer, buffer: [0; WRITER_BUFFER_SIZE], buffer_size: 0 }
    }

    /// Flushes the current buffer to the underlying writer.
    fn flush(&mut self) {
        if self.buffer_size == 0 {
            return;
        }

        if let Some(data) = self.buffer.get(0..self.buffer_size) {
            self.writer.log_write(self.level, self.hw_write, data);
        }
        self.buffer_size = 0;
    }
}

impl<S> core::fmt::Write for BufferedWriter<'_, S>
where
    S: SerialIO + Send,
{
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let data = s.as_bytes();
        let len = data.len();

        // buffer the message if it will fit.
        if len < WRITER_BUFFER_SIZE {
            // If it will not fit with the current data, flush the current data.
            if len > WRITER_BUFFER_SIZE - self.buffer_size {
                self.flush();
            }
            if let Some(dest) = self.buffer.get_mut(self.buffer_size..self.buffer_size + len) {
                dest.copy_from_slice(data);
                self.buffer_size += len;
            }
        } else {
            // this message is too big to buffer, flush then write the message.
            self.flush();
            self.writer.log_write(self.level, self.hw_write, data);
        }

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::{
        ffi::c_void,
        ptr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloc::boxed::Box;
    use log::Log;
    use patina::standard::efi;
    use patina::{
        component::service::{IntoService, perf_timer::ArchTimerFunctionality},
        debug::log::{DEBUG_ERROR, Format},
        peripheral::serial::{MockSerialIO, uart::UartNull},
        pi::{
            BootMode,
            hob::{END_OF_HOB_LIST, GUID_EXTENSION, GuidHob, HANDOFF, HobHeader, PhaseHandoffInformationTable},
        },
    };

    use crate::{
        logger::{AdvancedLogger, TargetFilter, WRITER_BUFFER_SIZE},
        memory_log,
        writer::AdvancedLogWriter,
    };
    use serial_test::serial;

    #[derive(IntoService)]
    #[service(dyn ArchTimerFunctionality)]
    struct MockTimer {}

    impl ArchTimerFunctionality for MockTimer {
        fn perf_frequency(&self) -> u64 {
            100
        }
        fn cpu_count(&self) -> u64 {
            200
        }
    }

    #[test]
    fn test_uninit() {
        let serial = UartNull {};
        let logger_uninit = AdvancedLogger::<UartNull>::new(
            Format::Standard,
            &[TargetFilter { target: "test_target", log_level: log::LevelFilter::Info, hw_filter_override: None }],
            log::LevelFilter::Debug,
            serial,
        );
        assert_eq!(logger_uninit.timer.map_or(0, |timer| timer.cpu_count()), 0);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "Could not initialize adv logger due to null hob list."))]
    fn test_advanced_logger_rejects_null_hob() {
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Info, UartNull {});

        // SAFETY: A null pointer is rejected before any HOB memory is dereferenced.
        assert_eq!(unsafe { logger.init(ptr::null()) }, Err(patina::error::EfiError::InvalidParameter));
    }

    #[test]
    fn test_init() {
        let serial = UartNull {};
        let logger_uninit = AdvancedLogger::<UartNull>::new(
            Format::Standard,
            &[TargetFilter { target: "test_target", log_level: log::LevelFilter::Info, hw_filter_override: None }],
            log::LevelFilter::Debug,
            serial,
        );
        logger_uninit.init_timer(patina::component::service::Service::mock(Box::new(MockTimer {}))).unwrap();
        assert_eq!(
            logger_uninit.init_timer(patina::component::service::Service::mock(Box::new(MockTimer {}))),
            Err(patina::error::EfiError::AlreadyStarted)
        );
        assert!(logger_uninit.timer.get().unwrap().cpu_count() > 0);
    }

    static TEST_LOGGER: AdvancedLogger<UartNull> =
        AdvancedLogger::new(patina::debug::log::Format::Standard, &[], log::LevelFilter::Trace, UartNull {});

    fn create_adv_logger_hob_list() -> (u64, *const c_void) {
        const LOG_LEN: usize = 0x2000;
        let log_buff = Box::into_raw(Box::new([0_u8; LOG_LEN]));
        let log_address = log_buff as *const u8 as efi::PhysicalAddress;

        // initialize the log so it's valid for the hob list
        //
        // SAFETY: We just allocated this memory so it's valid.
        unsafe { AdvancedLogWriter::initialize_memory_log(log_address, LOG_LEN as u32) };

        #[repr(C, align(8))]
        struct LoggerHobList {
            phit: PhaseHandoffInformationTable,
            hob: GuidHob,
            address: efi::PhysicalAddress,
            end: HobHeader,
        }

        const HOB_LEN: usize = size_of::<GuidHob>() + size_of::<efi::PhysicalAddress>();
        let mut hob_buff = Box::new(LoggerHobList {
            phit: PhaseHandoffInformationTable {
                header: HobHeader {
                    r#type: HANDOFF,
                    length: size_of::<PhaseHandoffInformationTable>() as u16,
                    reserved: 0,
                },
                version: 0x0001_0000,
                boot_mode: BootMode::BootWithFullConfiguration,
                memory_top: 0,
                memory_bottom: 0,
                free_memory_top: 0,
                free_memory_bottom: 0,
                end_of_hob_list: 0,
            },
            hob: GuidHob {
                header: HobHeader { r#type: GUID_EXTENSION, length: HOB_LEN as u16, reserved: 0 },
                name: memory_log::ADV_LOGGER_HOB_GUID,
            },
            address: log_address,
            end: HobHeader { r#type: END_OF_HOB_LIST, length: size_of::<HobHeader>() as u16, reserved: 0 },
        });
        hob_buff.phit.end_of_hob_list = (&raw const hob_buff.end).addr() as u64;
        (log_address, Box::into_raw(hob_buff).cast())
    }

    // This is serialized since it mutates the `test` module-level `TEST_LOGGER` static
    // (and the `DBG_ADV_LOG_BUFFER` global).
    #[test]
    #[serial(adv_logger_test)]
    fn component_test() {
        let (log_address, hob_list) = create_adv_logger_hob_list();

        // SAFETY: The hob list created is valid for this test.
        let res = unsafe { TEST_LOGGER.init(hob_list) };
        assert_eq!(res, Ok(()));

        assert!(TEST_LOGGER.get_log_address().is_some_and(|addr| addr == log_address));

        // TODO: Need to mock the protocol interface but requires final component interface.
    }

    // Helper to build Metadata for a given target and level.
    fn metadata(target: &str, level: log::Level) -> log::Metadata<'_> {
        log::Metadata::builder().target(target).level(level).build()
    }

    // === Global level filtering (no target filters) ===

    #[test]
    fn enabled_respects_global_max_level() {
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Info, UartNull {});

        assert!(logger.enabled(&metadata("any", log::Level::Error)));
        assert!(logger.enabled(&metadata("any", log::Level::Warn)));
        assert!(logger.enabled(&metadata("any", log::Level::Info)));
        assert!(!logger.enabled(&metadata("any", log::Level::Debug)));
        assert!(!logger.enabled(&metadata("any", log::Level::Trace)));
    }

    #[test]
    fn enabled_at_trace_allows_everything() {
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, UartNull {});

        assert!(logger.enabled(&metadata("x", log::Level::Error)));
        assert!(logger.enabled(&metadata("x", log::Level::Warn)));
        assert!(logger.enabled(&metadata("x", log::Level::Info)));
        assert!(logger.enabled(&metadata("x", log::Level::Debug)));
        assert!(logger.enabled(&metadata("x", log::Level::Trace)));
    }

    #[test]
    fn enabled_at_off_blocks_everything() {
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Off, UartNull {});

        assert!(!logger.enabled(&metadata("x", log::Level::Error)));
        assert!(!logger.enabled(&metadata("x", log::Level::Trace)));
    }

    // === Target filter level overrides ===

    #[test]
    fn target_filter_overrides_global_to_be_more_permissive() {
        let filters = [TargetFilter { target: "my_mod", log_level: log::LevelFilter::Info, hw_filter_override: None }];
        let logger = AdvancedLogger::new(Format::Standard, &filters, log::LevelFilter::Error, UartNull {});

        // Matching target uses the filter's level (Info)
        assert!(logger.enabled(&metadata("my_mod", log::Level::Info)));
        assert!(logger.enabled(&metadata("my_mod", log::Level::Error)));
        assert!(!logger.enabled(&metadata("my_mod", log::Level::Debug)));

        // Non-matching target falls back to global (Error)
        assert!(!logger.enabled(&metadata("other", log::Level::Info)));
        assert!(logger.enabled(&metadata("other", log::Level::Error)));
    }

    #[test]
    fn target_filter_restricts_below_global() {
        let filters = [TargetFilter { target: "noisy", log_level: log::LevelFilter::Error, hw_filter_override: None }];
        let logger = AdvancedLogger::new(Format::Standard, &filters, log::LevelFilter::Trace, UartNull {});

        // "noisy" target is restricted to Error only
        assert!(!logger.enabled(&metadata("noisy", log::Level::Info)));
        assert!(!logger.enabled(&metadata("noisy", log::Level::Warn)));
        assert!(logger.enabled(&metadata("noisy", log::Level::Error)));

        // Other targets use global Trace (everything passes)
        assert!(logger.enabled(&metadata("other", log::Level::Trace)));
    }

    #[test]
    fn target_filter_matches_by_prefix() {
        let filters =
            [TargetFilter { target: "my_crate", log_level: log::LevelFilter::Info, hw_filter_override: None }];
        // Global is Off so anything not matching the filter is blocked.
        let logger = AdvancedLogger::new(Format::Standard, &filters, log::LevelFilter::Off, UartNull {});

        // Prefix match
        assert!(logger.enabled(&metadata("my_crate::submod", log::Level::Info)));
        // Exact match (also a valid prefix)
        assert!(logger.enabled(&metadata("my_crate", log::Level::Info)));
        // No match → falls to global Off
        assert!(!logger.enabled(&metadata("other_crate", log::Level::Error)));
    }

    // === Hardware port dispatch ===

    /// Creates a memory log with the requested global hardware print level and returns its address.
    fn create_memory_log(hw_print_level: u32) -> efi::PhysicalAddress {
        const LOG_LEN: usize = 0x2000;
        let log_buff = Box::into_raw(Box::new([0_u8; LOG_LEN]));
        let log_address = log_buff as *const u8 as efi::PhysicalAddress;

        // SAFETY: We just allocated this memory so it is valid for the header.
        unsafe {
            ptr::write(
                log_buff.cast::<memory_log::AdvLoggerInfo>(),
                memory_log::AdvLoggerInfo::new(LOG_LEN as u32, false, 0, 0, efi::Time::default(), hw_print_level),
            );
        };

        log_address
    }

    fn error_record<'a>(target: &'a str, args: core::fmt::Arguments<'a>) -> log::Record<'a> {
        log::Record::builder().level(log::Level::Error).target(target).args(args).build()
    }

    #[test]
    fn test_advanced_logger_writes_message_to_hardware_port() {
        let mut port = MockSerialIO::new();
        port.expect_flush().never();
        port.expect_write()
            .times(1)
            .withf(|data| core::str::from_utf8(data).is_ok_and(|s| s.contains("hello port")))
            .returning(|_| ());

        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, port);
        logger.set_log_info_address(create_memory_log(DEBUG_ERROR));

        logger.log(&error_record("any", format_args!("hello port")));
    }

    #[test]
    fn test_advanced_logger_flushes_hardware_port() {
        let mut port = MockSerialIO::new();
        port.expect_write().never();
        port.expect_flush().times(1).returning(|| ());
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Off, port);
        logger.flush();
    }

    #[test]
    fn test_advanced_logger_suppresses_hardware_port_below_hw_print_level() {
        let mut port = MockSerialIO::new();
        port.expect_write().never();

        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, port);
        // The global hardware print level masks off every level, so the port must not be used.
        logger.set_log_info_address(create_memory_log(0));

        logger.log(&error_record("any", format_args!("hello port")));
    }

    #[test]
    fn test_advanced_logger_suppresses_hardware_port_for_target_override() {
        let mut port = MockSerialIO::new();
        port.expect_write().never();

        let filters = [TargetFilter {
            target: "quiet",
            log_level: log::LevelFilter::Trace,
            hw_filter_override: Some(log::LevelFilter::Off),
        }];
        let logger = AdvancedLogger::new(Format::Standard, &filters, log::LevelFilter::Trace, port);
        // The global level would allow the write, but the per-target override does not.
        logger.set_log_info_address(create_memory_log(DEBUG_ERROR));

        logger.log(&error_record("quiet", format_args!("hello port")));
    }

    #[test]
    fn test_advanced_logger_hw_print_level_callback_suppresses_hardware_port() {
        let mut port = MockSerialIO::new();
        port.expect_write().never();

        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, port)
            .with_hw_print_level_override(|hw_print_level| {
                assert_eq!(hw_print_level, DEBUG_ERROR);
                0
            });
        logger.set_log_info_address(create_memory_log(DEBUG_ERROR));

        logger.log(&error_record("any", format_args!("hello port")));
    }

    #[test]
    fn test_advanced_logger_hw_print_level_callback_receives_target_override() {
        let mut port = MockSerialIO::new();
        port.expect_write().times(1).returning(|_| ());

        let filters = [TargetFilter {
            target: "quiet",
            log_level: log::LevelFilter::Trace,
            hw_filter_override: Some(log::LevelFilter::Off),
        }];
        let logger = AdvancedLogger::new(Format::Standard, &filters, log::LevelFilter::Trace, port)
            .with_hw_print_level_override(|hw_print_level| {
                assert_eq!(hw_print_level, 0);
                DEBUG_ERROR
            });
        logger.set_log_info_address(create_memory_log(0));

        logger.log(&error_record("quiet", format_args!("hello port")));
    }

    #[test]
    fn test_advanced_logger_hw_print_level_callback_runs_once_per_message() {
        static CALLBACK_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);

        fn count_callback_calls(hw_print_level: u32) -> u32 {
            CALLBACK_CALL_COUNT.fetch_add(1, Ordering::Relaxed);
            hw_print_level
        }

        CALLBACK_CALL_COUNT.store(0, Ordering::Relaxed);
        let mut port = MockSerialIO::new();
        port.expect_write().returning(|_| ());
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, port)
            .with_hw_print_level_override(count_callback_calls);
        logger.set_log_info_address(create_memory_log(DEBUG_ERROR));

        logger.log(&error_record("any", format_args!("{}", "x".repeat(WRITER_BUFFER_SIZE * 2))));

        assert_eq!(CALLBACK_CALL_COUNT.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_advanced_logger_writes_to_hardware_port_without_memory_log() {
        let mut port = MockSerialIO::new();
        port.expect_write().times(1).returning(|_| ());

        // Without a memory log there is no hardware print level to consult, so output is not filtered.
        let logger = AdvancedLogger::new(Format::Standard, &[], log::LevelFilter::Trace, port);

        logger.log(&error_record("any", format_args!("hello port")));
    }
}
