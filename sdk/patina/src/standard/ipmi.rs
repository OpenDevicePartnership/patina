//! Definitions from the Intelligent Platform Management Interface (IPMI) specification.
//!
//! This module contains protocol-level definitions shared across IPMI transports. Command
//! identifiers are scoped to their net function rather than being globally unique.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

/// An IPMI net function field.
///
/// Request net functions are even values; their corresponding response net functions are the
/// next odd value. `NetFn` preserves all 6-bit values, including values not assigned here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct NetFn(u8);

impl NetFn {
    /// Largest net function value representable in the 6-bit field.
    pub const MAX: u8 = 0x3F;
    /// Largest request net function value.
    pub const MAX_REQUEST: u8 = 0x3E;

    /// Creates a net function from its 6-bit value.
    pub const fn new(value: u8) -> Option<Self> {
        if value <= Self::MAX { Some(Self(value)) } else { None }
    }

    /// Returns the encoded 6-bit value.
    pub const fn value(self) -> u8 {
        self.0
    }

    /// Returns whether this is a request net function.
    pub const fn is_request(self) -> bool {
        self.0 & 1 == 0
    }

    /// Returns the response net function for a request net function.
    ///
    /// Returns `None` when called on a response net function.
    pub const fn response(self) -> Option<Self> {
        if self.is_request() { Some(Self(self.0 + 1)) } else { None }
    }
}

/// Standard net function values.
pub mod net_fn {
    use super::NetFn;

    /// Chassis request net function.
    pub const CHASSIS: NetFn = NetFn(0x00);
    /// Bridge request net function.
    pub const BRIDGE: NetFn = NetFn(0x02);
    /// Sensor and event request net function.
    pub const SENSOR_EVENT: NetFn = NetFn(0x04);
    /// Application request net function.
    pub const APPLICATION: NetFn = NetFn(0x06);
    /// Firmware request net function.
    pub const FIRMWARE: NetFn = NetFn(0x08);
    /// Storage request net function.
    pub const STORAGE: NetFn = NetFn(0x0A);
    /// Transport request net function.
    pub const TRANSPORT: NetFn = NetFn(0x0C);
    /// Group extension request net function.
    pub const GROUP_EXTENSION: NetFn = NetFn(0x2C);
    /// OEM request net function.
    pub const OEM: NetFn = NetFn(0x2E);
    /// OEM response net function, also named OEM Group in EDK II.
    pub const OEM_GROUP: NetFn = NetFn(0x2F);
}

/// An IPMI completion code.
///
/// The newtype preserves command-specific and OEM completion code values that are not in the
/// generic completion code list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct CompletionCode(u8);

impl CompletionCode {
    /// Creates a completion code from its encoded value.
    pub const fn new(value: u8) -> Self {
        Self(value)
    }

    /// Returns the encoded value.
    pub const fn value(self) -> u8 {
        self.0
    }
}

/// Generic IPMI completion codes.
pub mod completion_code {
    use super::CompletionCode;

    /// Command completed normally.
    pub const NORMAL: CompletionCode = CompletionCode::new(0x00);
    /// Node is busy.
    pub const NODE_BUSY: CompletionCode = CompletionCode::new(0xC0);
    /// Invalid or unsupported command.
    pub const INVALID_COMMAND: CompletionCode = CompletionCode::new(0xC1);
    /// Command is invalid for the specified LUN.
    pub const INVALID_FOR_GIVEN_LUN: CompletionCode = CompletionCode::new(0xC2);
    /// Command timed out.
    pub const TIMEOUT: CompletionCode = CompletionCode::new(0xC3);
    /// Out of space.
    pub const OUT_OF_SPACE: CompletionCode = CompletionCode::new(0xC4);
    /// Reservation was canceled or is invalid.
    pub const RESERVATION_CANCELED_OR_INVALID: CompletionCode = CompletionCode::new(0xC5);
    /// Request data was truncated.
    pub const REQUEST_DATA_TRUNCATED: CompletionCode = CompletionCode::new(0xC6);
    /// Request data length is invalid.
    pub const INVALID_REQUEST_DATA_LENGTH: CompletionCode = CompletionCode::new(0xC7);
    /// Request exceeds the limit for the specified command.
    pub const REQUEST_EXCEED_LIMIT: CompletionCode = CompletionCode::new(0xC8);
    /// Request value is out of range.
    pub const OUT_OF_RANGE: CompletionCode = CompletionCode::new(0xC9);
    /// Cannot return the requested number of bytes.
    pub const CANNOT_RETURN: CompletionCode = CompletionCode::new(0xCA);
    /// Requested record or data is not present.
    pub const NOT_PRESENT: CompletionCode = CompletionCode::new(0xCB);
    /// Invalid data field in request.
    pub const INVALID_DATA_FIELD: CompletionCode = CompletionCode::new(0xCC);
    /// Command is illegal for the specified sensor or record type.
    pub const COMMAND_ILLEGAL: CompletionCode = CompletionCode::new(0xCD);
    /// Command response could not be provided.
    pub const COMMAND_RESPONSE_NOT_PROVIDED: CompletionCode = CompletionCode::new(0xCE);
    /// Request duplicates a previous request.
    pub const FAIL_DUPLICATE_REQUEST: CompletionCode = CompletionCode::new(0xCF);
    /// SDR repository is in update mode.
    pub const SDR_REPOSITORY_IN_UPDATE_MODE: CompletionCode = CompletionCode::new(0xD0);
    /// Device is in firmware update mode.
    pub const DEVICE_IN_FIRMWARE_UPDATE_MODE: CompletionCode = CompletionCode::new(0xD1);
    /// BMC initialization is in progress.
    pub const BMC_INITIALIZATION_IN_PROGRESS: CompletionCode = CompletionCode::new(0xD2);
    /// Destination is unavailable.
    pub const DESTINATION_UNAVAILABLE: CompletionCode = CompletionCode::new(0xD3);
    /// Insufficient privilege for the requested command.
    pub const INSUFFICIENT_PRIVILEGE: CompletionCode = CompletionCode::new(0xD4);
    /// Command is unsupported in the present state.
    pub const UNSUPPORTED_IN_PRESENT_STATE: CompletionCode = CompletionCode::new(0xD5);
    /// Sub-function is disabled.
    pub const SUBFUNCTION_DISABLED: CompletionCode = CompletionCode::new(0xD6);
    /// Unspecified error.
    pub const UNSPECIFIED: CompletionCode = CompletionCode::new(0xFF);
}

/// An IPMI channel number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub struct ChannelNumber(u8);

impl ChannelNumber {
    /// Largest value representable in the 4-bit channel number field.
    pub const MAX: u8 = 0x0F;

    /// Creates a channel number from its 4-bit value.
    pub const fn new(value: u8) -> Option<Self> {
        if value <= Self::MAX { Some(Self(value)) } else { None }
    }

    /// Returns the encoded value.
    pub const fn value(self) -> u8 {
        self.0
    }
}

/// Standard IPMI channel numbers.
pub mod channel {
    use super::ChannelNumber;

    /// Primary IPMB channel.
    pub const PRIMARY_IPMB: ChannelNumber = ChannelNumber(0x00);
    /// Implementation-specific channel 1.
    pub const IMPLEMENTATION_SPECIFIC_1: ChannelNumber = ChannelNumber(0x01);
    /// Implementation-specific channel 2.
    pub const IMPLEMENTATION_SPECIFIC_2: ChannelNumber = ChannelNumber(0x02);
    /// Implementation-specific channel 3.
    pub const IMPLEMENTATION_SPECIFIC_3: ChannelNumber = ChannelNumber(0x03);
    /// Implementation-specific channel 4.
    pub const IMPLEMENTATION_SPECIFIC_4: ChannelNumber = ChannelNumber(0x04);
    /// Implementation-specific channel 5.
    pub const IMPLEMENTATION_SPECIFIC_5: ChannelNumber = ChannelNumber(0x05);
    /// Implementation-specific channel 6.
    pub const IMPLEMENTATION_SPECIFIC_6: ChannelNumber = ChannelNumber(0x06);
    /// Implementation-specific channel 7.
    pub const IMPLEMENTATION_SPECIFIC_7: ChannelNumber = ChannelNumber(0x07);
    /// Implementation-specific channel 8.
    pub const IMPLEMENTATION_SPECIFIC_8: ChannelNumber = ChannelNumber(0x08);
    /// Implementation-specific channel 9.
    pub const IMPLEMENTATION_SPECIFIC_9: ChannelNumber = ChannelNumber(0x09);
    /// Implementation-specific channel 10.
    pub const IMPLEMENTATION_SPECIFIC_10: ChannelNumber = ChannelNumber(0x0A);
    /// Implementation-specific channel 11.
    pub const IMPLEMENTATION_SPECIFIC_11: ChannelNumber = ChannelNumber(0x0B);
    /// Reserved implementation-specific channel 12.
    pub const IMPLEMENTATION_RESERVED_12: ChannelNumber = ChannelNumber(0x0C);
    /// Reserved implementation-specific channel 13.
    pub const IMPLEMENTATION_RESERVED_13: ChannelNumber = ChannelNumber(0x0D);
    /// Primary present-interface channel.
    pub const PRIMARY_PRESENT_INTERFACE: ChannelNumber = ChannelNumber(0x0E);
    /// Primary system-interface channel.
    pub const PRIMARY_SYSTEM_INTERFACE: ChannelNumber = ChannelNumber(0x0F);
}

/// Application net function command identifiers.
pub mod app {
    /// Get Device ID command.
    pub const GET_DEVICE_ID: u8 = 0x01;
    /// Get BT Interface Capabilities command.
    pub const GET_BT_INTERFACE_CAPABILITY: u8 = 0x36;
    /// Get System Interface Capabilities command.
    pub const GET_SYSTEM_INTERFACE_CAPABILITIES: u8 = 0x57;
}

/// Chassis net function command identifiers.
pub mod chassis {
    /// Get Chassis Status command.
    pub const GET_STATUS: u8 = 0x01;
}

#[cfg(test)]
mod tests {
    use super::{ChannelNumber, CompletionCode, NetFn, channel, completion_code, net_fn};

    #[test]
    fn test_ipmi_net_fn_range_and_response() {
        assert_eq!(NetFn::new(0x3F).map(NetFn::value), Some(0x3F));
        assert_eq!(NetFn::new(0x40), None);
        assert!(net_fn::APPLICATION.is_request());
        assert_eq!(net_fn::APPLICATION.response().map(NetFn::value), Some(0x07));
        assert_eq!(net_fn::OEM_GROUP.response(), None);
    }

    #[test]
    fn test_ipmi_channel_number_range() {
        assert_eq!(ChannelNumber::new(0x0F).map(ChannelNumber::value), Some(0x0F));
        assert_eq!(ChannelNumber::new(0x10), None);
        assert_eq!(channel::PRIMARY_SYSTEM_INTERFACE.value(), 0x0F);
    }

    #[test]
    fn test_ipmi_completion_code_preserves_unassigned_values() {
        assert_eq!(completion_code::INVALID_COMMAND.value(), 0xC1);
        assert_eq!(CompletionCode::new(0x80).value(), 0x80);
    }
}
