//! Software Bill of Materials (SBOM) ACPI table definitions.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use super::{ACPI_DESCRIPTION_HEADER_LENGTH, AcpiDescriptionHeader, AcpiParseError};
use core::iter::FusedIterator;
use core::mem::size_of;
use core::ops::Deref;
use core::ptr::NonNull;
use zerocopy::byteorder::{LittleEndian, U16, U32};
use zerocopy::{FromBytes as _, IntoBytes as _};
use zerocopy_derive::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Signature for the SBOM ACPI table.
pub const ACPI_SBOM_TABLE_SIGNATURE: u32 = crate::signature!('S', 'B', 'O', 'M');
/// Revision 0x01 of the SBOM ACPI table, independent of its entries' revisions.
pub const ACPI_SBOM_TABLE_REVISION: u8 = 0x01;

/// Initial uSWID-compatible entry revision.
pub const ACPI_SBOM_TABLE_ENTRY_R1: u8 = 0x01;
/// Entry revision introducing flags.
pub const ACPI_SBOM_TABLE_ENTRY_R2: u8 = 0x02;
/// Entry revision introducing a compression field.
pub const ACPI_SBOM_TABLE_ENTRY_R3: u8 = 0x03;
/// Entry revision introducing a format field.
pub const ACPI_SBOM_TABLE_ENTRY_R4: u8 = 0x04;
/// Revision of an SBOM ACPI table entry containing a source GUID.
pub const ACPI_SBOM_TABLE_ENTRY_R5: u8 = 0x05;

/// No flags are set on the SBOM table entry.
pub const ACPI_SBOM_TABLE_ENTRY_FLAG_NONE: u8 = 0x00;
/// The SBOM payload is compressed.
pub const ACPI_SBOM_TABLE_ENTRY_FLAG_COMPRESSED: u8 = 0x01;

/// The payload uses the Concise Software Identification format.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_COSWID: u8 = 0x00;
/// The payload uses the `CycloneDX` format.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_CYCLONEDX: u8 = 0x01;
/// The payload uses the Software Package Data Exchange format.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_SPDX: u8 = 0x02;
/// The payload uses a vendor-defined format.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_VENDOR: u8 = 0xFF;

/// The payload is not compressed.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_NONE: u8 = 0x00;
/// The payload uses zlib compression.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_ZLIB: u8 = 0x01;
/// The payload uses LZMA compression.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_LZMA: u8 = 0x02;
/// The payload uses a vendor-defined compression format.
pub const ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_VENDOR: u8 = 0xFF;

/// SBOM ACPI table (`ACPI_SBOM_TABLE`).
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C, packed)]
pub struct SbomTable {
    /// Standard ACPI table header.
    pub header: AcpiDescriptionHeader,
    /// Consecutive encoded SBOM table entries, each with its own payload length.
    pub entries: [u8],
}

impl SbomTable {
    /// Borrows one table and returns any trailing bytes, without allocating.
    ///
    /// ## Errors
    ///
    /// Rejects truncated tables, invalid signatures, unsupported revisions, invalid lengths,
    /// and invalid checksums. Use [`Self::entries`] to validate the entry stream.
    pub fn parse_prefix(bytes: &[u8]) -> Result<(&Self, &[u8]), AcpiParseError> {
        let (header, _) = AcpiDescriptionHeader::ref_from_prefix(bytes).map_err(|_| {
            AcpiParseError::BufferTooSmall { expected: ACPI_DESCRIPTION_HEADER_LENGTH, actual: bytes.len() }
        })?;
        if u32::from_le(header.signature) != ACPI_SBOM_TABLE_SIGNATURE {
            return Err(AcpiParseError::InvalidField {
                field: stringify!(AcpiDescriptionHeader.signature),
                expected: ACPI_SBOM_TABLE_SIGNATURE as usize,
                found: u32::from_le(header.signature) as usize,
            });
        }
        if header.revision != ACPI_SBOM_TABLE_REVISION {
            return Err(AcpiParseError::InvalidField {
                field: stringify!(AcpiDescriptionHeader.revision),
                expected: usize::from(ACPI_SBOM_TABLE_REVISION),
                found: usize::from(header.revision),
            });
        }
        let length = u32::from_le(header.length) as usize;
        if length < ACPI_DESCRIPTION_HEADER_LENGTH {
            return Err(AcpiParseError::InvalidField {
                field: stringify!(AcpiDescriptionHeader.length),
                expected: ACPI_DESCRIPTION_HEADER_LENGTH,
                found: length,
            });
        }
        let (table, remaining) = split_prefix(bytes, length)?;
        let checksum_sum = table.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        if checksum_sum != 0 {
            return Err(AcpiParseError::InvalidField {
                field: stringify!(AcpiDescriptionHeader.checksum),
                expected: usize::from(header.checksum.wrapping_sub(checksum_sum)),
                found: usize::from(header.checksum),
            });
        }
        let table = Self::ref_from_bytes(table).map_err(|_| AcpiParseError::InvalidLayout)?;
        Ok((table, remaining))
    }

    /// Iterates over borrowed entries without allocating.
    ///
    /// Each entry's revision, header length, and payload length are checked. The iterator
    /// yields an error once and then stops if an entry is malformed. Exhaust the iterator
    /// to validate the entire stream. Payload format and compression identifiers are
    /// preserved without interpreting the payload.
    pub fn entries(&self) -> SbomTableEntries<'_> {
        SbomTableEntries { remaining: &self.entries }
    }
}

/// An allocation-free, fallible iterator over SBOM table entries.
pub struct SbomTableEntries<'a> {
    remaining: &'a [u8],
}

impl<'a> Iterator for SbomTableEntries<'a> {
    type Item = Result<SbomEntryView<'a>, AcpiParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        match SbomEntryView::parse_prefix(self.remaining) {
            Ok((entry, remaining)) => {
                self.remaining = remaining;
                Some(Ok(entry))
            }
            Err(error) => {
                self.remaining = &[];
                Some(Err(error))
            }
        }
    }
}

impl FusedIterator for SbomTableEntries<'_> {}

/// Common entry header, also the complete revision 0x01 header.
///
/// Every supported entry starts with these fields. Later header revisions implement [`Deref`]
/// to the preceding revision, allowing direct access to fields from earlier revisions.
/// A header obtained from raw bytes has not
/// been structurally validated; use [`SbomEntryView::parse_prefix`] or [`SbomEntryView::from_raw`]
/// to validate the complete entry.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SbomEntryHeaderR1 {
    /// Entry structure revision.
    pub revision: u8,
    /// Header length including padding and excluding the uSWID magic.
    pub header_length: U16<LittleEndian>,
    /// Length of the opaque payload.
    pub payload_length: U32<LittleEndian>,
}

/// Revision 0x02 header, adding flags.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SbomEntryHeaderR2 {
    /// Fields introduced in revision 0x01.
    pub previous: SbomEntryHeaderR1,
    /// Entry flags.
    pub flags: u8,
}

impl Deref for SbomEntryHeaderR2 {
    type Target = SbomEntryHeaderR1;

    fn deref(&self) -> &Self::Target {
        &self.previous
    }
}

/// Revision 0x03 header, adding compression.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SbomEntryHeaderR3 {
    /// Fields introduced through revision 0x02.
    pub previous: SbomEntryHeaderR2,
    /// Payload compression identifier.
    pub compression: u8,
}

impl Deref for SbomEntryHeaderR3 {
    type Target = SbomEntryHeaderR2;

    fn deref(&self) -> &Self::Target {
        &self.previous
    }
}

/// Revision 0x04 header, adding the payload format.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SbomEntryHeaderR4 {
    /// Fields introduced through revision 0x03.
    pub previous: SbomEntryHeaderR3,
    /// Payload format identifier.
    pub format: u8,
}

impl Deref for SbomEntryHeaderR4 {
    type Target = SbomEntryHeaderR3;

    fn deref(&self) -> &Self::Target {
        &self.previous
    }
}

/// Revision 0x05 header, adding a source GUID.
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SbomEntryHeaderR5 {
    /// Fields introduced through revision 0x04.
    pub previous: SbomEntryHeaderR4,
    /// Source GUID in UEFI wire representation.
    pub source_guid: [u8; 16],
}

impl Deref for SbomEntryHeaderR5 {
    type Target = SbomEntryHeaderR4;

    fn deref(&self) -> &Self::Target {
        &self.previous
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct SbomEntry<H> {
    header: H,
    data: [u8],
}

#[derive(Clone, Copy)]
enum ValidatedEntry<'a> {
    R1(&'a SbomEntry<SbomEntryHeaderR1>),
    R2(&'a SbomEntry<SbomEntryHeaderR2>),
    R3(&'a SbomEntry<SbomEntryHeaderR3>),
    R4(&'a SbomEntry<SbomEntryHeaderR4>),
    R5(&'a SbomEntry<SbomEntryHeaderR5>),
}

/// A structurally validated, borrowed SBOM entry.
///
/// The original wire bytes, including any header padding, are preserved. Validation does
/// not interpret or authenticate the payload or metadata.
pub struct SbomEntryView<'a> {
    entry: ValidatedEntry<'a>,
    payload: &'a [u8],
}

impl<'a> SbomEntryView<'a> {
    /// Returns the common header.
    pub fn common_header(&self) -> &'a SbomEntryHeaderR1 {
        match self.entry {
            ValidatedEntry::R1(entry) => &entry.header,
            ValidatedEntry::R2(entry) => &entry.header,
            ValidatedEntry::R3(entry) => &entry.header,
            ValidatedEntry::R4(entry) => &entry.header,
            ValidatedEntry::R5(entry) => &entry.header,
        }
    }

    /// Returns the complete original entry, including header padding.
    pub fn as_bytes(&self) -> &'a [u8] {
        match self.entry {
            ValidatedEntry::R1(entry) => entry.as_bytes(),
            ValidatedEntry::R2(entry) => entry.as_bytes(),
            ValidatedEntry::R3(entry) => entry.as_bytes(),
            ValidatedEntry::R4(entry) => entry.as_bytes(),
            ValidatedEntry::R5(entry) => entry.as_bytes(),
        }
    }

    /// Returns the opaque payload without copying it.
    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Returns the flags byte, or the effective no-flags value for revision 0x01.
    ///
    /// Revision 0x01 has no serialized flags byte and its payload is uncompressed.
    pub fn flags(&self) -> u8 {
        match self.entry {
            ValidatedEntry::R1(_) => ACPI_SBOM_TABLE_ENTRY_FLAG_NONE,
            ValidatedEntry::R2(entry) => entry.header.flags,
            ValidatedEntry::R3(entry) => entry.header.flags,
            ValidatedEntry::R4(entry) => entry.header.flags,
            ValidatedEntry::R5(entry) => entry.header.flags,
        }
    }

    /// Returns the compression identifier, including the implicit values for revisions 0x01 and 0x02.
    pub fn compression(&self) -> u8 {
        match self.entry {
            ValidatedEntry::R1(_) => ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_NONE,
            ValidatedEntry::R2(entry) => {
                if entry.header.flags & ACPI_SBOM_TABLE_ENTRY_FLAG_COMPRESSED != 0 {
                    ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_ZLIB
                } else {
                    ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_NONE
                }
            }
            ValidatedEntry::R3(entry) => entry.header.compression,
            ValidatedEntry::R4(entry) => entry.header.compression,
            ValidatedEntry::R5(entry) => entry.header.compression,
        }
    }

    /// Returns the format identifier, including the implicit `CoSWID` format for revisions 0x01 through 0x03.
    pub fn format(&self) -> u8 {
        match self.entry {
            ValidatedEntry::R1(_) | ValidatedEntry::R2(_) | ValidatedEntry::R3(_) => {
                ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_COSWID
            }
            ValidatedEntry::R4(entry) => entry.header.format,
            ValidatedEntry::R5(entry) => entry.header.format,
        }
    }

    /// Returns the producer-supplied source GUID, which does not authenticate the source.
    pub fn source_guid(&self) -> Option<crate::BinaryGuid> {
        match self.entry {
            ValidatedEntry::R1(_) | ValidatedEntry::R2(_) | ValidatedEntry::R3(_) | ValidatedEntry::R4(_) => None,
            ValidatedEntry::R5(entry) => Some(crate::BinaryGuid::from_bytes(&entry.header.source_guid)),
        }
    }

    /// Validates one complete entry, requiring its extent to match its declared lengths.
    ///
    /// ## Errors
    ///
    /// Returns an error for an invalid entry or if bytes remain after the declared entry.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, AcpiParseError> {
        let (entry, remaining) = Self::parse_prefix(bytes)?;
        if !remaining.is_empty() {
            return Err(AcpiParseError::InvalidLayout);
        }
        Ok(entry)
    }

    /// Borrows one entry and returns the remaining stream, without allocating.
    ///
    /// ## Errors
    ///
    /// Rejects unsupported revisions, invalid header lengths or padding, truncated payloads,
    /// and lengths that overflow the address space.
    pub fn parse_prefix(bytes: &'a [u8]) -> Result<(Self, &'a [u8]), AcpiParseError> {
        let header = Self::parse_header(bytes)?;
        let length = usize::from(header.header_length.get())
            .checked_add(header.payload_length.get() as usize)
            .ok_or(AcpiParseError::InvalidLayout)?;
        let (entry, remaining) = split_prefix(bytes, length)?;
        let minimum = Self::minimum_header_length(header.revision)?;
        let (header_bytes, payload) =
            entry.split_at_checked(usize::from(header.header_length.get())).ok_or(AcpiParseError::InvalidLayout)?;
        let padding = header_bytes.get(usize::from(minimum)..).ok_or(AcpiParseError::InvalidLayout)?;
        if let Some(&byte) = padding.iter().find(|&&byte| byte != 0) {
            return Err(AcpiParseError::InvalidField {
                field: "SbomEntryHeader.header_padding",
                expected: 0,
                found: usize::from(byte),
            });
        }
        let entry = match header.revision {
            ACPI_SBOM_TABLE_ENTRY_R1 => ValidatedEntry::R1(
                SbomEntry::<SbomEntryHeaderR1>::ref_from_bytes(entry).map_err(|_| AcpiParseError::InvalidLayout)?,
            ),
            ACPI_SBOM_TABLE_ENTRY_R2 => ValidatedEntry::R2(
                SbomEntry::<SbomEntryHeaderR2>::ref_from_bytes(entry).map_err(|_| AcpiParseError::InvalidLayout)?,
            ),
            ACPI_SBOM_TABLE_ENTRY_R3 => ValidatedEntry::R3(
                SbomEntry::<SbomEntryHeaderR3>::ref_from_bytes(entry).map_err(|_| AcpiParseError::InvalidLayout)?,
            ),
            ACPI_SBOM_TABLE_ENTRY_R4 => ValidatedEntry::R4(
                SbomEntry::<SbomEntryHeaderR4>::ref_from_bytes(entry).map_err(|_| AcpiParseError::InvalidLayout)?,
            ),
            ACPI_SBOM_TABLE_ENTRY_R5 => ValidatedEntry::R5(
                SbomEntry::<SbomEntryHeaderR5>::ref_from_bytes(entry).map_err(|_| AcpiParseError::InvalidLayout)?,
            ),
            revision => return Err(AcpiParseError::UnsupportedRevision(revision)),
        };
        Ok((SbomEntryView { entry, payload }, remaining))
    }

    /// Borrows an entry whose extent is described by its embedded lengths.
    ///
    /// Prefer [`Self::parse_prefix`] when the allocation's size is available.
    ///
    /// ## Safety
    ///
    /// The pointer must reference at least the common seven-byte header. If that header
    /// has a supported revision and header length, the same allocation must contain the
    /// complete declared entry, including any GUID and payload. All referenced bytes must be initialized, readable, and
    /// immutable for the returned borrow's lifetime.
    ///
    /// ## Errors
    ///
    /// Rejects unsupported revisions, invalid header lengths, and lengths
    /// that cannot be represented by a Rust slice. Cannot detect truncated allocations.
    pub unsafe fn from_raw(pointer: NonNull<u8>) -> Result<Self, AcpiParseError> {
        // SAFETY: The caller guarantees a readable fixed header for this borrow.
        let bytes = unsafe { core::slice::from_raw_parts(pointer.as_ptr(), size_of::<SbomEntryHeaderR1>()) };
        let header = Self::parse_header(bytes)?;
        let length = usize::from(header.header_length.get())
            .checked_add(header.payload_length.get() as usize)
            .ok_or(AcpiParseError::InvalidLayout)?;
        if length > isize::MAX as usize {
            return Err(AcpiParseError::InvalidLayout);
        }
        // SAFETY: The caller guarantees the complete declared entry and its borrow lifetime.
        let bytes = unsafe { core::slice::from_raw_parts(pointer.as_ptr(), length) };
        Self::parse_prefix(bytes).map(|(entry, _)| entry)
    }

    fn parse_header(bytes: &[u8]) -> Result<&SbomEntryHeaderR1, AcpiParseError> {
        let header_length = size_of::<SbomEntryHeaderR1>();
        let (header, _) = split_prefix(bytes, header_length)?;
        let header = SbomEntryHeaderR1::ref_from_bytes(header).map_err(|_| AcpiParseError::InvalidLayout)?;
        let expected_length = Self::minimum_header_length(header.revision)?;
        if header.header_length.get() < expected_length {
            return Err(AcpiParseError::InvalidField {
                field: stringify!(SbomEntryHeaderR1.header_length),
                expected: usize::from(expected_length),
                found: usize::from(header.header_length.get()),
            });
        }
        Ok(header)
    }

    fn minimum_header_length(revision: u8) -> Result<u16, AcpiParseError> {
        match revision {
            ACPI_SBOM_TABLE_ENTRY_R1 => Ok(size_of::<SbomEntryHeaderR1>() as u16),
            ACPI_SBOM_TABLE_ENTRY_R2 => Ok(size_of::<SbomEntryHeaderR2>() as u16),
            ACPI_SBOM_TABLE_ENTRY_R3 => Ok(size_of::<SbomEntryHeaderR3>() as u16),
            ACPI_SBOM_TABLE_ENTRY_R4 => Ok(size_of::<SbomEntryHeaderR4>() as u16),
            ACPI_SBOM_TABLE_ENTRY_R5 => Ok(size_of::<SbomEntryHeaderR5>() as u16),
            _ => Err(AcpiParseError::UnsupportedRevision(revision)),
        }
    }
}

fn split_prefix(bytes: &[u8], length: usize) -> Result<(&[u8], &[u8]), AcpiParseError> {
    let error = AcpiParseError::BufferTooSmall { expected: length, actual: bytes.len() };
    bytes.split_at_checked(length).ok_or(error)
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use zerocopy::{FromBytes, IntoBytes};

    fn valid_table() -> [u8; 59] {
        let header = AcpiDescriptionHeader {
            signature: ACPI_SBOM_TABLE_SIGNATURE.to_le(),
            length: 59u32.to_le(),
            revision: ACPI_SBOM_TABLE_REVISION,
            ..Default::default()
        };
        let mut bytes = [0; 59];
        bytes[..36].copy_from_slice(header.as_bytes());
        bytes[36..]
            .copy_from_slice(&[4, 10, 0, 3, 0, 0, 0, 0, 0, 2, b'a', b'b', b'c', 4, 10, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF]);
        fix_checksum(&mut bytes);
        bytes
    }

    fn fix_checksum(bytes: &mut [u8]) {
        bytes[9] = 0;
        bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
    }

    #[test]
    fn test_sbom_revision_specific_headers_borrow_wire_bytes() {
        for (revision, length) in [(1, 7), (2, 8), (3, 9), (4, 10), (5, 26)] {
            let mut buffer = alloc::vec![0; usize::from(length) + 2];
            buffer[1] = revision;
            buffer[2] = length;
            buffer[4] = 1;
            if revision >= 2 {
                buffer[8] = 0x81;
            }
            if revision >= 3 {
                buffer[9] = 2;
            }
            if revision >= 4 {
                buffer[10] = 1;
            }
            if revision == 5 {
                buffer[11..27].fill(0xa5);
            }
            buffer[usize::from(length) + 1] = 0xff;
            let bytes = &buffer[1..];
            let view = SbomEntryView::parse(bytes).unwrap();
            // SAFETY: The unaligned slice contains the complete immutable declared entry.
            let raw_view = unsafe { SbomEntryView::from_raw(NonNull::from(bytes).cast()) }.unwrap();
            assert_eq!(raw_view.as_bytes(), bytes);
            assert_eq!(raw_view.common_header().as_bytes().as_ptr(), bytes.as_ptr());
            assert_eq!(view.common_header().revision, revision);
            assert_eq!(view.common_header().header_length.get(), u16::from(length));
            assert_eq!(view.common_header().payload_length.get(), 1);
            assert_eq!(view.common_header().as_bytes().as_ptr(), bytes.as_ptr());
            assert_eq!(view.as_bytes().as_ptr(), bytes.as_ptr());
            assert_eq!(view.payload(), &[0xff]);
            match (revision, view.entry) {
                (1, ValidatedEntry::R1(entry)) => assert_eq!(entry.header.revision, 1),
                (2, ValidatedEntry::R2(entry)) => assert_eq!(entry.header.flags, 0x81),
                (3, ValidatedEntry::R3(entry)) => assert_eq!(entry.header.compression, 2),
                (4, ValidatedEntry::R4(entry)) => assert_eq!(entry.header.format, 1),
                (5, ValidatedEntry::R5(entry)) => assert_eq!(entry.header.source_guid, [0xa5; 16]),
                _ => panic!("header variant does not match revision"),
            }
        }
    }

    #[test]
    fn test_sbom_dst_borrows_padded_entries_for_each_revision() {
        for (revision, minimum) in [(1, 7), (2, 8), (3, 9), (4, 10), (5, 26)] {
            for payload in [&b""[..], &b"payload"[..]] {
                let header_length = minimum + 3;
                let mut bytes = alloc::vec![0; usize::from(header_length) + payload.len() + 1];
                bytes[1] = revision;
                bytes[2] = header_length;
                bytes[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                bytes[1 + usize::from(header_length)..].copy_from_slice(payload);
                let input = &bytes[1..];
                let entry = SbomEntryView::parse(input).unwrap();
                assert_eq!(entry.as_bytes(), input);
                assert_eq!(entry.as_bytes().as_ptr(), input.as_ptr());
                assert_eq!(entry.payload(), payload);
                assert_eq!(entry.payload().as_ptr(), input[usize::from(header_length)..].as_ptr());
                assert_eq!(entry.common_header().as_bytes().as_ptr(), input.as_ptr());
                // SAFETY: The unaligned slice contains the complete immutable declared entry.
                let raw_entry = unsafe { SbomEntryView::from_raw(NonNull::from(input).cast()) }.unwrap();
                assert_eq!(raw_entry.payload(), payload);
                assert_eq!(raw_entry.payload().as_ptr(), input[usize::from(header_length)..].as_ptr());
                bytes[1 + usize::from(minimum)] = 1;
                assert!(SbomEntryView::parse(&bytes[1..]).is_err());
            }
        }
    }

    #[test]
    fn test_sbom_payload_excludes_following_entries() {
        let bytes = [1, 9, 0, 2, 0, 0, 0, 0, 0, b'a', b'b', 1, 7, 0, 0, 0, 0, 0];
        let payload = {
            let (entry, remaining) = SbomEntryView::parse_prefix(&bytes).unwrap();
            assert_eq!(remaining, &bytes[11..]);
            entry.payload()
        };
        assert_eq!(payload, b"ab");
        assert_eq!(payload.as_ptr(), bytes[9..].as_ptr());
    }

    #[test]
    fn test_sbom_revision_metadata_and_header_padding() {
        let entries: &[(&[u8], u8, u8, u8)] = &[
            (&[1, 7, 0, 1, 0, 0, 0, 0xaa], ACPI_SBOM_TABLE_ENTRY_FLAG_NONE, 0, 0),
            (&[2, 8, 0, 1, 0, 0, 0, 0, 0xaa], 0, 0, 0),
            (&[2, 8, 0, 1, 0, 0, 0, 1, 0xaa], 1, 1, 0),
            (&[3, 9, 0, 1, 0, 0, 0, 1, 2, 0xaa], 1, 2, 0),
            (&[4, 10, 0, 1, 0, 0, 0, 1, 2, 1, 0xaa], 1, 2, 1),
            (&[3, 12, 0, 1, 0, 0, 0, 1, 2, 0, 0, 0, 0xaa], 1, 2, 0),
            (&[4, 10, 0, 1, 0, 0, 0, 0x80, 0, 0, 0xaa], 0x80, 0, 0),
        ];
        for &(bytes, flags, compression, format) in entries {
            let (entry, rest) = SbomEntryView::parse_prefix(bytes).unwrap();
            assert!(rest.is_empty());
            assert_eq!(entry.flags(), flags);
            assert_eq!(entry.compression(), compression);
            assert_eq!(entry.format(), format);
            assert_eq!(entry.source_guid(), None);
            assert_eq!(entry.payload(), &[0xaa]);
            assert_eq!(entry.payload().as_ptr(), bytes[bytes.len() - 1..].as_ptr());
            assert_eq!(entry.as_bytes(), bytes);
        }
        let padded = [3, 12, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        assert_eq!(
            SbomEntryView::parse_prefix(&padded).err(),
            Some(AcpiParseError::InvalidField { field: "SbomEntryHeader.header_padding", expected: 0, found: 1 })
        );
        for (revision, minimum) in [(1, 7), (2, 8), (3, 9), (4, 10), (5, 26)] {
            let bytes = [revision, minimum - 1, 0, 0, 0, 0, 0];
            assert_eq!(
                SbomEntryView::parse_prefix(&bytes).err(),
                Some(AcpiParseError::InvalidField {
                    field: "SbomEntryHeaderR1.header_length",
                    expected: usize::from(minimum),
                    found: usize::from(minimum - 1),
                })
            );
            let mut padded = alloc::vec![0; usize::from(minimum) + 2];
            padded[0] = revision;
            padded[1] = minimum + 2;
            let (entry, rest) = SbomEntryView::parse_prefix(&padded).unwrap();
            assert!(rest.is_empty());
            assert!(entry.payload().is_empty());
            padded[usize::from(minimum)] = 1;
            assert!(SbomEntryView::parse_prefix(&padded).is_err());
        }
    }

    #[test]
    fn test_sbom_uswid_header_conversion() {
        let magic = [0x53, 0x42, 0x4f, 0x4d, 0xd6, 0xba, 0x2e, 0xac, 0xa3, 0xe6, 0x7a, 0x52, 0xaa, 0xee, 0x3b, 0xaf];
        for (revision, extension, compression, format) in
            [(2, &b"\x01"[..], 1, 0), (3, &b"\x01\x02"[..], 2, 0), (4, &b"\x00\x00\x02"[..], 0, 2)]
        {
            let mut full = alloc::vec::Vec::from(magic);
            full.push(revision);
            full.extend_from_slice(&(23u16 + extension.len() as u16).to_le_bytes());
            full.extend_from_slice(&1u32.to_le_bytes());
            full.extend_from_slice(extension);
            full.push(0xaa);
            let mut magicless = full[16..].to_vec();
            let length = u16::from_le_bytes([magicless[1], magicless[2]]) - 16;
            magicless[1..3].copy_from_slice(&length.to_le_bytes());
            let (entry, rest) = SbomEntryView::parse_prefix(&magicless).unwrap();
            assert!(rest.is_empty());
            assert_eq!(entry.compression(), compression);
            assert_eq!(entry.format(), format);
            assert_eq!(entry.payload(), &[0xaa]);
        }
    }

    #[test]
    fn test_sbom_mixed_revisions_and_unaligned_guid() {
        let mut bytes = [0u8; 79];
        bytes[1..5].copy_from_slice(b"SBOM");
        bytes[5..9].copy_from_slice(&78u32.to_le_bytes());
        bytes[9] = ACPI_SBOM_TABLE_REVISION;
        bytes[37..50].copy_from_slice(&[4, 10, 0, 3, 0, 0, 0, 0, 0, 2, b'a', b'b', b'c']);
        bytes[50..60].copy_from_slice(&[5, 26, 0, 2, 0, 0, 0, 0, 1, 0]);
        bytes[60..76].copy_from_slice(&[
            0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        ]);
        bytes[76..78].copy_from_slice(b"xy");
        // The extra byte is outside the declared table.
        bytes[78] = 0xff;
        bytes[5..9].copy_from_slice(&77u32.to_le_bytes());
        fix_checksum(&mut bytes[1..78]);
        let (table, trailing) = SbomTable::parse_prefix(&bytes[1..]).unwrap();
        assert_eq!(trailing, &[0xff]);
        let mut entries = table.entries();
        let first = entries.next().unwrap().unwrap();
        assert_eq!(first.source_guid(), None);
        assert_eq!(first.payload(), b"abc");
        let second = entries.next().unwrap().unwrap();
        assert_eq!(second.as_bytes().as_ptr(), bytes[50..].as_ptr());
        assert_eq!(second.payload().as_ptr(), bytes[76..].as_ptr());
        assert_eq!(second.payload(), b"xy");
        assert_eq!(second.source_guid(), Some(crate::BinaryGuid::from_string("12345678-9abc-def0-1122-334455667788")));
        assert!(entries.next().is_none());
    }

    #[test]
    fn test_sbom_revision_five_rejects_bad_lengths_and_raw_views() {
        let mut bytes = [0u8; 29];
        bytes[..10].copy_from_slice(&[5, 26, 0, 3, 0, 0, 0, 0, 0, 2]);
        for length in 10..29 {
            assert_eq!(
                SbomEntryView::parse_prefix(&bytes[..length]).err(),
                Some(AcpiParseError::BufferTooSmall { expected: 29, actual: length })
            );
            assert!(SbomEntryView::parse(&bytes[..length]).is_err());
        }
        for (revision, header_length, expected) in [(4, 9, 10), (5, 10, 26)] {
            bytes[0] = revision;
            bytes[1] = header_length;
            assert_eq!(
                SbomEntryView::parse_prefix(&bytes).err(),
                Some(AcpiParseError::InvalidField {
                    field: "SbomEntryHeaderR1.header_length",
                    expected,
                    found: usize::from(header_length)
                })
            );
        }
        bytes[0] = 6;
        assert!(matches!(SbomEntryView::parse_prefix(&bytes), Err(AcpiParseError::UnsupportedRevision(6))));
        bytes[0] = 5;
        bytes[1] = 26;
        bytes[3..7].copy_from_slice(&0u32.to_le_bytes());
        let (entry, rest) = SbomEntryView::parse_prefix(&bytes).unwrap();
        assert_eq!(rest.len(), 3);
        assert!(entry.payload().is_empty());
        assert_eq!(entry.source_guid(), Some(crate::BinaryGuid::ZERO));
        assert!(matches!(SbomEntryView::parse(&bytes), Err(AcpiParseError::InvalidLayout)));
    }

    #[test]
    fn test_sbom_iteration_borrows_variable_length_and_empty_payloads() {
        let bytes = valid_table();
        let (table, rest) = SbomTable::parse_prefix(&bytes).unwrap();
        assert!(rest.is_empty());
        let mut entries = table.entries();
        let first = entries.next().unwrap().unwrap();
        assert_eq!(first.payload(), b"abc");
        assert_eq!(first.as_bytes().as_ptr(), bytes[36..].as_ptr());
        let second = entries.next().unwrap().unwrap();
        assert!(second.payload().is_empty());
        assert_eq!(second.format(), 0xFF);
        assert!(entries.next().is_none());
        assert!(entries.next().is_none());
    }

    #[test]
    fn test_sbom_iteration_reports_later_error_and_stops() {
        let mut bytes = valid_table();
        bytes[49] = 0;
        fix_checksum(&mut bytes);
        let (table, _) = SbomTable::parse_prefix(&bytes).unwrap();
        let mut entries = table.entries();
        assert!(entries.next().unwrap().is_ok());
        assert_eq!(entries.next().unwrap().err(), Some(AcpiParseError::UnsupportedRevision(0)));
        assert!(entries.next().is_none());
        assert!(entries.next().is_none());
    }

    #[test]
    fn test_sbom_entry_rejects_bad_lengths_and_truncation() {
        let bytes = valid_table();
        for length in 0..7 {
            assert_eq!(
                SbomEntryView::parse_prefix(&bytes[36..36 + length]).err(),
                Some(AcpiParseError::BufferTooSmall { expected: 7, actual: length })
            );
        }
        assert_eq!(
            SbomEntryView::parse_prefix(&bytes[36..48]).err(),
            Some(AcpiParseError::BufferTooSmall { expected: 13, actual: 12 })
        );
        let mut entry = [4, 9, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            SbomEntryView::parse_prefix(&entry).err(),
            Some(AcpiParseError::InvalidField { field: "SbomEntryHeaderR1.header_length", expected: 10, found: 9 })
        );
        entry[1] = 10;
        entry[3..7].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            SbomEntryView::parse_prefix(&entry).err(),
            Some(AcpiParseError::BufferTooSmall { expected: u32::MAX as usize + 10, actual: 10 })
        );
    }

    #[test]
    fn test_sbom_table_prefix_remainder_and_empty_stream() {
        let bytes = valid_table();
        let mut buffer = [0; 61];
        buffer[..59].copy_from_slice(&bytes);
        buffer[59..].copy_from_slice(&[0xAA, 0xBB]);
        let (table, remaining) = SbomTable::parse_prefix(&buffer).unwrap();
        assert_eq!(table.as_bytes().len(), 59);
        assert_eq!(remaining, &[0xAA, 0xBB]);
        let mut empty = [0; 36];
        empty.copy_from_slice(&bytes[..36]);
        empty[4..8].copy_from_slice(&36u32.to_le_bytes());
        fix_checksum(&mut empty);
        assert!(SbomTable::parse_prefix(&empty).unwrap().0.entries().next().is_none());
        let expected_checksum = buffer[9];
        buffer[9] ^= 1;
        assert_eq!(
            SbomTable::parse_prefix(&buffer).err(),
            Some(AcpiParseError::InvalidField {
                field: "AcpiDescriptionHeader.checksum",
                expected: usize::from(expected_checksum),
                found: usize::from(buffer[9]),
            })
        );
    }

    #[test]
    fn test_sbom_table_rejects_invalid_headers() {
        let bytes = valid_table();
        for length in 0..ACPI_DESCRIPTION_HEADER_LENGTH {
            assert_eq!(
                SbomTable::parse_prefix(&bytes[..length]).err(),
                Some(AcpiParseError::BufferTooSmall { expected: ACPI_DESCRIPTION_HEADER_LENGTH, actual: length })
            );
        }

        let mut invalid = bytes;
        invalid[..4].copy_from_slice(b"XXXX");
        assert_eq!(
            SbomTable::parse_prefix(&invalid).err(),
            Some(AcpiParseError::InvalidField {
                field: "AcpiDescriptionHeader.signature",
                expected: ACPI_SBOM_TABLE_SIGNATURE as usize,
                found: u32::from_le_bytes(*b"XXXX") as usize,
            })
        );
        for length in [0u32, ACPI_DESCRIPTION_HEADER_LENGTH as u32 - 1] {
            let mut invalid = bytes;
            invalid[4..8].copy_from_slice(&length.to_le_bytes());
            assert_eq!(
                SbomTable::parse_prefix(&invalid).err(),
                Some(AcpiParseError::InvalidField {
                    field: "AcpiDescriptionHeader.length",
                    expected: ACPI_DESCRIPTION_HEADER_LENGTH,
                    found: length as usize,
                })
            );
        }
        assert_eq!(
            SbomTable::parse_prefix(&bytes[..bytes.len() - 1]).err(),
            Some(AcpiParseError::BufferTooSmall { expected: bytes.len(), actual: bytes.len() - 1 })
        );
    }

    #[test]
    fn test_sbom_revision_five_preserves_metadata() {
        for (flags, compression, format) in [(0, 0, 0), (0x81, 0xff, 0xff)] {
            let mut bytes = [0; 26];
            bytes[..10].copy_from_slice(&[5, 26, 0, 0, 0, 0, 0, flags, compression, format]);
            let entry = SbomEntryView::parse(&bytes).unwrap();
            assert_eq!(entry.flags(), flags);
            assert_eq!(entry.compression(), compression);
            assert_eq!(entry.format(), format);
            assert_eq!(entry.source_guid(), Some(crate::BinaryGuid::ZERO));
        }
    }

    #[test]
    fn test_sbom_table_revision_is_independent_of_entry_revision() {
        let mut bytes = valid_table();
        let table = SbomTable::parse_prefix(&bytes).unwrap().0;
        assert_eq!(table.header.revision, ACPI_SBOM_TABLE_REVISION);
        assert_eq!(table.entries().next().unwrap().unwrap().common_header().revision, ACPI_SBOM_TABLE_ENTRY_R4);

        bytes[8] = ACPI_SBOM_TABLE_ENTRY_R4;
        fix_checksum(&mut bytes);
        assert_eq!(
            SbomTable::parse_prefix(&bytes).err(),
            Some(AcpiParseError::InvalidField { field: "AcpiDescriptionHeader.revision", expected: 1, found: 4 })
        );
    }

    #[test]
    fn test_sbom_entry_layout() {
        assert_eq!(size_of::<SbomEntryHeaderR1>(), 7);
        assert_eq!(size_of::<SbomEntryHeaderR2>(), 8);
        assert_eq!(size_of::<SbomEntryHeaderR3>(), 9);
        assert_eq!(size_of::<SbomEntryHeaderR4>(), 10);
        assert_eq!(size_of::<SbomEntryHeaderR5>(), 26);
        assert_eq!(core::mem::align_of::<SbomEntryHeaderR5>(), 1);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR2, flags), 7);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR3, compression), 8);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR4, format), 9);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR5, source_guid), 10);
        let bytes = [0u8; 7];
        let entry = SbomEntryHeaderR1::ref_from_bytes(&bytes).unwrap();
        assert_eq!(core::mem::size_of_val(entry), size_of::<SbomEntryHeaderR1>());
        assert_eq!(core::mem::align_of_val(entry), 1);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR1, revision), 0);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR1, header_length), 1);
        assert_eq!(core::mem::offset_of!(SbomEntryHeaderR1, payload_length), 3);
        assert_eq!(ACPI_SBOM_TABLE_SIGNATURE.to_le_bytes(), *b"SBOM");
    }

    #[test]
    fn test_sbom_variable_length_layouts() {
        let header = AcpiDescriptionHeader {
            signature: ACPI_SBOM_TABLE_SIGNATURE,
            length: 49,
            revision: ACPI_SBOM_TABLE_REVISION,
            ..Default::default()
        };
        let entry_header = [
            ACPI_SBOM_TABLE_ENTRY_R4,
            10,
            0,
            3,
            0,
            0,
            0,
            ACPI_SBOM_TABLE_ENTRY_FLAG_NONE,
            ACPI_SBOM_TABLE_ENTRY_SBOM_COMPRESSION_NONE,
            ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_SPDX,
        ];
        let mut bytes = [0u8; 50];
        bytes[1..37].copy_from_slice(header.as_bytes());
        bytes[37..47].copy_from_slice(&entry_header);
        bytes[47..].copy_from_slice(b"abc");
        let table = SbomTable::ref_from_bytes(&bytes[1..]).unwrap();
        let entry = SbomEntryView::parse(&table.entries).unwrap();
        assert_eq!(core::mem::size_of_val(table), 49);
        assert_eq!(&entry.as_bytes()[..10], &entry_header);
        let header_length = entry.common_header().header_length.get();
        let payload_length = entry.common_header().payload_length.get();
        assert_eq!(usize::from(header_length), size_of::<SbomEntryHeaderR4>());
        assert_eq!(payload_length, 3);
        assert_eq!(entry.common_header().revision, ACPI_SBOM_TABLE_ENTRY_R4);
        assert_eq!(entry.format(), ACPI_SBOM_TABLE_ENTRY_SBOM_FORMAT_SPDX);
        assert_eq!(entry.payload(), b"abc");
        assert!(SbomTable::ref_from_bytes(&bytes[..35]).is_err());
        assert!(SbomEntryHeaderR1::ref_from_bytes(&bytes[..6]).is_err());
        assert!(SbomTable::ref_from_bytes(header.as_bytes()).unwrap().entries.is_empty());
        assert!(SbomEntryView::parse(&entry_header).is_err());
    }
}
