//! A component cannot call the raw `*Backend` primitives of a UEFI service through its `Service` handle.

use patina::component::service::{
    Service,
    uefi_services::{protocol::ProtocolServices, tpl::Tpl},
};
use patina::BinaryGuid;

fn use_backend_directly(protocols: Service<ProtocolServices>) {
    let _ = protocols.register_install_notify(BinaryGuid::ZERO, Tpl::Callback, Box::new(|_, _| {}));
}

fn main() {}
