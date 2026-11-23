//! `AArch64` CPU implementations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0

#[cfg_attr(coverage, coverage(off))]
pub(crate) mod interrupts;
#[cfg(target_arch = "aarch64")]
pub(crate) mod paging;
