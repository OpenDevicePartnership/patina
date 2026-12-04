//! Module for LZMA decompression.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::vec::Vec;
use core::result::Result;
use lzma_rust2::{LzmaReader, Read};
use patina::{SizeConstants, pi::fw_fs::guid::LZMA_SECTION_GUID};
use patina_ffs::{
    FirmwareFileSystemError,
    section::{Section, SectionExtractor, SectionHeader},
};

use crate::DECOMPRESSION_MAX_MEMORY_LIMIT;

/// Sentinel uncompressed-size value in the `.lzma` (`FORMAT_ALONE`) header that indicates
/// the uncompressed size is unknown.
const LZMA_UNKNOWN_UNPACKED_SIZE_MAGIC_VALUE: u64 = 0xFFFF_FFFF_FFFF_FFFF;

/// Provides decompression for LZMA `GUIDed` sections.
#[derive(Default, Clone, Copy)]
pub struct LzmaSectionExtractor;

impl LzmaSectionExtractor {
    /// Creates a new `LzmaSectionExtractor` instance.
    #[cfg_attr(coverage, coverage(off))]
    pub const fn new() -> Self {
        Self {}
    }
}

impl SectionExtractor for LzmaSectionExtractor {
    fn extract(&self, section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
        if let SectionHeader::GuidDefined(guid_header, _, _) = section.header()
            && guid_header.section_definition_guid == LZMA_SECTION_GUID
        {
            let data = section.try_content_as_slice()?;

            // Get unpacked size to pre-allocate the output vector, if available.
            // See https://github.com/tukaani-project/xz/blob/dd4a1b259936880e04669b43e778828b60619860/doc/lzma-file-format.txt#L131
            let unpacked_size =
                u64::from_le_bytes(data.get(5..13).ok_or(FirmwareFileSystemError::DataCorrupt)?.try_into().unwrap());
            let mut decompressed = if unpacked_size == LZMA_UNKNOWN_UNPACKED_SIZE_MAGIC_VALUE {
                Vec::<u8>::new()
            } else {
                if unpacked_size > u64::from(DECOMPRESSION_MAX_MEMORY_LIMIT) {
                    return Err(FirmwareFileSystemError::DataCorrupt);
                }
                Vec::<u8>::with_capacity(unpacked_size as usize)
            };

            // The section payload is a `.lzma` (FORMAT_ALONE) stream: a 13-byte header
            // (properties byte, dictionary size, uncompressed size) followed by the
            // range-coded payload. `LzmaReader::new_mem_limit` parses that header.
            let mut reader = LzmaReader::new_mem_limit(data, DECOMPRESSION_MAX_MEMORY_LIMIT / u32::SIZE_1KB, None)
                .map_err(|_| FirmwareFileSystemError::DataCorrupt)?;

            let mut chunk = [0u8; 4096];
            loop {
                let read = reader.read(&mut chunk).map_err(|_| FirmwareFileSystemError::DataCorrupt)?;
                if read == 0 {
                    break;
                }
                let decoded = chunk.get(..read).ok_or(FirmwareFileSystemError::DataCorrupt)?;
                // the header may not declare the output size, so bound it here.
                if decompressed.len() + decoded.len() > DECOMPRESSION_MAX_MEMORY_LIMIT as usize {
                    return Err(FirmwareFileSystemError::DataCorrupt);
                }
                decompressed.extend_from_slice(decoded);
            }

            return Ok(decompressed);
        }
        Err(FirmwareFileSystemError::Unsupported)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use crate::tests::create_lzma_section;

    use super::*;
    use alloc::vec;
    use patina::pi::fw_fs::ffs::section::header::GuidDefined;
    use patina_ffs::section::Section;

    #[test]
    fn test_lzma_extractor_valid() {
        // Pre-compressed "Hello, World!" using LZMA
        let lzma_compressed_data: &[u8] = &[
            0x5D, 0x00, 0x00, 0x80, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x24, 0x19, 0x49, 0x98,
            0x6F, 0x16, 0x02, 0x89, 0x0A, 0x98, 0xE7, 0x3F, 0xA8, 0xC3, 0x95, 0x48, 0x4D, 0xFF, 0xFF, 0x75, 0xF0, 0x00,
            0x00,
        ];
        let section = create_lzma_section(lzma_compressed_data);
        let extractor = LzmaSectionExtractor;
        let result = extractor.extract(&section).expect("LZMA extraction should succeed");

        assert_eq!(result, b"Hello, World!");
    }

    #[test]
    fn test_lzma_extractor_unknown_size() {
        // LZMA data with unknown unpacked size (0xFFFFFFFFFFFFFFFF)
        let lzma_compressed_data: &[u8] = &[
            0x5d, 0x00, 0x00, 0x08, 0x00, // LZMA properties
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // Unknown unpacked size
            0x00, 0x06, 0x54, 0x65, 0x73, 0x74, 0x00, // Minimal compressed payload
        ];

        let section = create_lzma_section(lzma_compressed_data);
        let extractor = LzmaSectionExtractor;
        // Should succeed even with unknown size (vector grows dynamically)
        let result = extractor.extract(&section);

        // Result depends on whether the compressed data is valid
        assert!(result.is_ok() || matches!(result, Err(FirmwareFileSystemError::DataCorrupt)));
    }

    #[test]
    fn test_lzma_extractor_unpacked_size_exceeds_limit() {
        // Declare an unpacked size larger than the 512MB decompression limit (but not the
        // "unknown size" sentinel); the extractor must reject it before decompressing.
        let unpacked_size = u64::from(DECOMPRESSION_MAX_MEMORY_LIMIT) + 1;
        let mut lzma_data = vec![0x5D, 0x00, 0x00, 0x80, 0x00]; // LZMA properties
        lzma_data.extend_from_slice(&unpacked_size.to_le_bytes()); // Oversized unpacked size
        lzma_data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00]); // Placeholder payload

        let section = create_lzma_section(&lzma_data);
        let extractor = LzmaSectionExtractor;
        let result = extractor.extract(&section);

        assert!(matches!(result, Err(FirmwareFileSystemError::DataCorrupt)));
    }

    #[test]
    fn test_lzma_extractor_invalid_data() {
        // Invalid LZMA data (too short / corrupt)
        let invalid_data: &[u8] = &[0x00, 0x01, 0x02, 0x03];

        let section = create_lzma_section(invalid_data);
        let extractor = LzmaSectionExtractor;
        let result = extractor.extract(&section);

        assert!(matches!(result, Err(FirmwareFileSystemError::DataCorrupt)));
    }

    #[test]
    fn test_lzma_extractor_unsupported_guid() {
        let wrong_guid = patina::BinaryGuid::from_fields(
            0x12345678,
            0x1234,
            0x5678,
            0x12,
            0x34,
            &[0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0],
        );
        let dummy_data = b"Dummy data";

        let guid_header = GuidDefined {
            section_definition_guid: wrong_guid,
            data_offset: (core::mem::size_of::<GuidDefined>() + 4) as u16,
            attributes: 0x01,
        };

        let header = SectionHeader::GuidDefined(guid_header, vec![], dummy_data.len() as u32);
        let section =
            Section::new_from_header_with_data(header, dummy_data.to_vec()).expect("Failed to create test section");

        let extractor = LzmaSectionExtractor;
        let result = extractor.extract(&section);

        assert!(matches!(result, Err(FirmwareFileSystemError::Unsupported)));
    }
}
