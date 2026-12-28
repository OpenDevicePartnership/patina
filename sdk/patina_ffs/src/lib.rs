#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    "Copyright (C) Microsoft Corporation.\n\n",
    "SPDX-License-Identifier: Apache-2.0"
)]
#![cfg_attr(not(test), no_std)]
extern crate alloc;

pub mod err;
pub mod file;
pub mod section;
pub mod volume;

pub use err::FirmwareFileSystemError;
