//! Supervisor request dispatcher.
//!
//! Handles structured requests the non-MM environment sends with
//! `MM_SUPERVISOR_REQUEST_HANDLER_GUID`.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

/// Test handler for memory audit requests.
pub mod mem_audit;
