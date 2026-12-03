//! MM Supervisor Core
//!
//! A Rust implementation of the MM Supervisor Core for standalone MM.
//!
//! Every core enters through [`MmSupervisorCore::entry_point`]. The BSP runs one-time
//! initialization and then serves MMI requests, while the APs wait in a holding pen and poll
//! their mailboxes for commands. There is no heap: per-core arrays are sized from the MP
//! Information HOB core count and allocated from MMRAM pages during BSP initialization.
//!
//! ## Examples
//!
//! ```rust,no_run
//! # #[cfg(target_arch = "x86_64")]
//! # mod example {
//! use patina_mm_supervisor::MmSupervisorCore;
//!
//! static SUPERVISOR: MmSupervisorCore = MmSupervisorCore::new();
//! # }
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
#![cfg(target_arch = "x86_64")]
#![cfg_attr(coverage, feature(coverage_attribute))]

mod comm_buffer;
mod error;
pub mod handlers;
mod hob;
mod intrinsics;
mod memory;
mod mmcore;
mod policy;
mod privilege_mgmt;
mod state;
#[cfg(test)]
mod test_support;
mod user_access_guard;
mod version;

pub use mmcore::MmSupervisorCore;

pub use handlers::SupervisorMmiHandler;

// The entry shim calls `rust_main`, which the platform binary provides, so host builds
// (tests, doctests) leave it out to link.
#[cfg(target_os = "uefi")]
core::arch::global_asm!(include_str!("entry_point.asm"));

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    static HANDLERS: &[SupervisorMmiHandler] = &[SupervisorMmiHandler {
        name: "TestHandler",
        handler_guid: comm_buffer::MM_COMMON_REGION_HOB_GUID,
        handle: |_, _| patina::standard::efi::Status::SUCCESS,
    }];

    #[test]
    fn test_supervisor_keeps_first_platform_handler_registration() {
        let supervisor = MmSupervisorCore::new();
        assert!(supervisor.plat_mmi_handlers().is_none());

        assert!(supervisor.set_plat_mmi_handlers(HANDLERS));
        assert!(!supervisor.set_plat_mmi_handlers(HANDLERS));
        assert!(!supervisor.set_plat_mmi_handlers(&[]));
        let registered = supervisor.plat_mmi_handlers().expect("platform handlers were registered");
        assert!(core::ptr::eq(registered, HANDLERS));
    }

    #[test]
    fn test_supervisor_empty_registration_prevents_late_platform_handlers() {
        let supervisor = MmSupervisorCore::new();
        assert!(supervisor.set_plat_mmi_handlers(&[]));
        assert!(!supervisor.set_plat_mmi_handlers(HANDLERS));
        assert!(matches!(supervisor.plat_mmi_handlers(), Some([])));
    }
}
