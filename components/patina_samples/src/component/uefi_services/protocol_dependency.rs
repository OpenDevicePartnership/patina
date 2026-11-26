//! Protocol Dependency Sample Component
//!
//! `Protocol<P>` lets a component express a dispatch dependency on a specific UEFI protocol
//! directly in its `entry_point` signature. The component is not dispatched until the protocol is
//! installed. The parameter does not directly provide a reference to the interface, because the
//! interface can be uninstalled after dispatch. The `resolve` and `with_protocol` methods look up the
//! interface on each call and return `None` if the protocol is no longer installed. A `ProtocolToken`
//! is also available through `token` so the interface can be resolved later with `Service<dyn ProtocolServices>`.
//!
//! [`ProtocolDependencySample`] shows a hard protocol dependency as it does not run until the protocol
//! is installed. [`OptionalProtocolDependencySample`] wraps the parameter in `Option` so the component
//! runs immediately either way, reading the protocol only when it was already installed at dispatch.
//!
//! Both samples consume [`SampleVendorProtocol`], published by [`super::protocol_publisher`].
//!
//! Note: If you are creating new components that do not have a pre-existing requirement to use protocols,
//! Patina services should be used for sharing functionality instead of protocols.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use patina::{
    component::{component, protocol::Protocol},
    error::{EfiError, Result},
};

use super::protocol_publisher::SampleVendorProtocol;

/// Only dispatched once [`SampleVendorProtocol`] is installed.
#[derive(Default)]
pub struct ProtocolDependencySample;

#[component]
impl ProtocolDependencySample {
    /// Creates a new instance of the component.
    pub fn new() -> Self {
        Self
    }

    fn entry_point(self, svp: Protocol<SampleVendorProtocol>) -> Result<()> {
        // The dispatcher only calls this entry point once the protocol is confirmed to be installed.
        // However, the interface can be uninstalled afterward, so it is resolved here as needed and
        // the result is checked rather than storing a reference to the interface.
        let interface = svp.resolve().ok_or(EfiError::NotFound)?;
        let status = (interface.get_status)();
        log::info!(
            "Dispatched now that SampleVendorProtocol (rev {:#x}) is installed, status is {status:#x}",
            interface.revision
        );
        Ok(())
    }
}

/// This component is always dispatched immediately. It only reads [`SampleVendorProtocol`]
/// if it is already installed.
#[derive(Default)]
pub struct OptionalProtocolDependencySample;

#[component]
impl OptionalProtocolDependencySample {
    /// Creates a new instance of the component.
    pub fn new() -> Self {
        Self
    }

    fn entry_point(self, installed: Option<Protocol<SampleVendorProtocol>>) -> Result<()> {
        // Unlike `Protocol<P>` by itself, `Option<Protocol<P>>` does not block dispatch: this component
        // runs immediately, and `installed` is `None` if SampleVendorProtocol is not installed at the
        // time other dependencies are met. If the protocol was not installed when the component was
        // otherwise eligible for dispatch, the entry point will not be called again if the protocol becomes
        // available later.
        match installed {
            Some(svp) => match svp.resolve() {
                Some(interface) => {
                    let status = (interface.get_status)();
                    log::info!("SampleVendorProtocol is already installed, status is {status:#x}");
                }
                None => log::debug!("SampleVendorProtocol was uninstalled, continuing without it"),
            },
            None => log::debug!("SampleVendorProtocol is not installed yet, continuing without it"),
        }
        Ok(())
    }
}
