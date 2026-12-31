//! This module contains industry standard definitions used by Patina.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

/// Re-export of the [`r-efi`](https://crates.io/crates/r-efi) crate.
pub use r_efi::efi;

/// Definitions from the Intelligent Platform Management Interface (IPMI) specification.
///
/// Available only with the `ipmi` Cargo feature.
#[cfg(feature = "ipmi")]
pub mod ipmi;
