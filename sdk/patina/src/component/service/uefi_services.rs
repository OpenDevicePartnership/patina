//! UEFI Services for Patina components.
//!
//! This module defines a set of services that expose UEFI Boot Services (and,
//! over time, may include Runtime Services) to Patina components as Rust APIs.
//!
//! These services are the recommended way for components to consume UEFI functionality.
//! Unlike the raw [`crate::uefi::boot_services`] abstractions, which wrap the C
//! `EFI_BOOT_SERVICES` function-pointer table, these services are implemented by the
//! Patina DXE Core directly against its internal Rust APIs. Components therefore do not
//! interact with C-style constructs such as the boot services table or raw pointers until
//! they go down an unavoidable path into C code, such as calling a protocol function
//! pointer when the protocol is produced by a C driver.
//!
//! # Design
//!
//! Each service group is a struct in this module. Components declare a dependency on a service
//! by adding a [`Service<ServiceStruct>`] parameter to their entry point, and call the service's
//! methods directly. The service is only made available once the core registers its implementation,
//! so a component depending on a service is guaranteed the service is ready. Some services may be
//! deferred until underlying dependencies such as an architectural protocol or other platform-dependent
//! service is available.
//!
//! Each service struct wraps a `*Backend` trait (for example [`protocol::ProtocolServicesBackend`])
//! that the core implements. The backend trait is the implementor-facing contract and is not accessible
//! from a [`Service`]. A service can implement the backend trait and register the service with
//! `ProtocolServices::new(backend)`. Tests build a service from a backend mock with `ProtocolServices::mock(backend)`.
//!
//! Services are split into cohesive functional groups so that a component can declare a more
//! granular dependency on the functionality it needs:
//!
//! - [`config_table::ConfigurationTableServices`] - Configuration table installation and lookup.
//! - [`driver_model`] - UEFI Driver Model services: connecting drivers to controllers, producing driver binding,
//!   and additional driver model functionality.
//! - [`event::EventServices`] - Events, using Rust closures for notifications.
//! - [`image::ImageServices`] - Loading, starting, and unloading UEFI images.
//! - [`protocol::ProtocolServices`] - Typed protocol installation and discovery.
//! - [`timer_event::TimerEventServices`] - Timer events, available once the Timer Architectural
//!   Protocol is installed. Supports closure notifications and no-callback polling.
//! - [`timing::TimingServices`] - Delays and the Watchdog timer.
//! - [`tpl::TplServices`] - Raising and restoring the Task Priority Level (TPL).
//!
//! [`Service<ServiceStruct>`]: crate::component::service::Service
//! [`Service`]: crate::component::service::Service
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

pub mod config_table;
pub mod driver_model;
pub mod event;
pub mod handle;
pub mod image;
pub mod protocol;
pub mod timer_event;
pub mod timing;
pub mod tpl;
