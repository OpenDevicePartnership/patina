//! `AArch64` CPU implementations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0

#[cfg_attr(coverage, coverage(off))]
pub(crate) mod interrupts;
#[cfg(feature = "alloc")]
pub(crate) mod mp;
pub(crate) mod paging;

#[allow(unused)]
pub use interrupts::{ExceptionContextAArch64 as ExceptionContextArch, InterruptsAarch64 as Interrupts};
#[cfg(feature = "alloc")]
pub use mp::{ApContext, MpSupport};
pub use paging::{
    create_cpu_aarch64_paging as create_cpu_paging, open_active_cpu_aarch64_paging as open_active_cpu_paging,
};
