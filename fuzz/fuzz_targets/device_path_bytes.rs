//! Fuzz structural parsing and node validation on a bounded device-path slice.
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0
//!
#![no_main]

use libfuzzer_sys::fuzz_target;
use patina::uefi::device_path::DevicePath;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(path) = DevicePath::try_from_bytes(bytes) {
        let _ = path.validate();
    }
});
