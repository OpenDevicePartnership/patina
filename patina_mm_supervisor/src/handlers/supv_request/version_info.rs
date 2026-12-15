//! `VERSION_INFO` request handler.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use core::ptr::NonNull;
use patina::standard::efi;

use patina::management_mode::protocol::mm_supervisor_request::{
    MmSupervisorRequestHeader, MmSupervisorVersionInfo, RequestType,
};

use crate::version::{PATCH_LEVEL, VERSION};

/// Handles a `VERSION_INFO` request.
///
/// Writes [`MmSupervisorVersionInfo`] after the request header and sets `comm_buffer_size` to
/// the response size.
///
/// ## Safety
///
/// `comm_buffer` must point to `*comm_buffer_size` bytes that are readable and
/// writable for the duration of the call.
pub(super) unsafe fn handle_version_info(comm_buffer: NonNull<u8>, comm_buffer_size: &mut usize) -> efi::Status {
    let response_size = MmSupervisorRequestHeader::SIZE + MmSupervisorVersionInfo::SIZE;

    if *comm_buffer_size < response_size {
        log::error!(
            "VERSION_INFO: buffer too small for response ({} bytes, need {})",
            *comm_buffer_size,
            response_size,
        );
        *comm_buffer_size = MmSupervisorRequestHeader::SIZE;
        return efi::Status::BUFFER_TOO_SMALL;
    }

    let version_info = MmSupervisorVersionInfo {
        version: VERSION,
        patch_level: PATCH_LEVEL,
        max_supervisor_request_level: RequestType::MAX_REQUEST_TYPE,
    };

    // SAFETY: the buffer is non-null and large enough for the header and payload. The unaligned
    // write accepts buffers that are not aligned for `MmSupervisorVersionInfo`.
    unsafe {
        let payload_ptr = comm_buffer.add(MmSupervisorRequestHeader::SIZE).cast::<MmSupervisorVersionInfo>();
        payload_ptr.as_ptr().write_unaligned(version_info);
    }

    *comm_buffer_size = response_size;
    log::debug!(
        "VERSION_INFO response: version=0x{:08X}, patch=0x{:08X}, max_level={}",
        VERSION,
        PATCH_LEVEL,
        RequestType::MAX_REQUEST_TYPE,
    );

    efi::Status::SUCCESS
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    const RESPONSE_SIZE: usize = MmSupervisorRequestHeader::SIZE + MmSupervisorVersionInfo::SIZE;

    #[test]
    fn reports_the_required_size_for_a_short_buffer() {
        let mut buffer = [0u8; MmSupervisorRequestHeader::SIZE];
        let mut size = buffer.len();

        // SAFETY: the buffer is a live local array of `size` bytes.
        let status = unsafe { handle_version_info(NonNull::from_mut(buffer.as_mut_slice()).cast(), &mut size) };
        assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
        assert_eq!(size, MmSupervisorRequestHeader::SIZE);
    }

    #[test]
    fn writes_version_information_to_an_unaligned_buffer() {
        let mut storage = [0u8; RESPONSE_SIZE + 1];
        let buffer = storage.get_mut(1..).expect("test storage must contain an unaligned response buffer");
        let mut size = buffer.len();

        // SAFETY: the buffer is a live local array of `size` bytes.
        let status = unsafe { handle_version_info(NonNull::from_mut(&mut *buffer).cast(), &mut size) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(size, RESPONSE_SIZE);

        let version = MmSupervisorVersionInfo::from_bytes(
            buffer
                .get(MmSupervisorRequestHeader::SIZE..RESPONSE_SIZE)
                .expect("response must contain version information"),
        )
        .expect("version information must have a valid layout");
        assert_eq!(version.version, VERSION);
        assert_eq!(version.patch_level, PATCH_LEVEL);
        assert_eq!(version.max_supervisor_request_level, RequestType::MAX_REQUEST_TYPE);
    }
}
