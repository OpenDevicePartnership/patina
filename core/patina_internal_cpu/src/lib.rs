//! UEFI CPU Crate
//!
//! This crate provides implementation for the Cpu.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#![cfg_attr(all(not(feature = "std"), not(test), not(feature = "mockall")), no_std)]
#![cfg_attr(coverage, feature(coverage_attribute))]

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(target_arch = "x86_64")]
pub mod x64;

#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64 as arch_impl;
#[cfg(target_arch = "x86_64")]
pub(crate) use x64 as arch_impl;

pub mod interrupts;
#[cfg(feature = "alloc")]
pub mod mp;
pub mod paging;
pub mod save_state;
