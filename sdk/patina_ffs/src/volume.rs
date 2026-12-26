//! Firmware Volume (FV) parsing, inspection, and composition.
//!
//! This module provides:
//! - `VolumeRef`: a zero-copy, read-only view over a serialized FV backed by a byte slice.
//! - `Volume`: an owned builder for assembling FVs from a block map and FFS files and serializing.
//!
//! It validates FV headers and block maps, iterates contained files, and serializes with proper
//! alignment, optional extended headers, and checksum calculation per the PI specification.
//!
//! ## License
//!
//! Copyright (C) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::vec::Vec;
use core::{
    fmt, iter, mem, ptr,
    slice::{self, from_raw_parts},
};
use patina::{BinaryGuid, align_up, log_debug_assert};

use patina::pi::fw_fs::{
    ffs::{self, file},
    fv::{self, BlockMapEntry},
    fvb,
};

use crate::{
    FirmwareFileSystemError,
    file::{File, FileRef},
    section::{self, Section, SectionComposer, SectionExtractor},
};

/// Zero-copy view over a Firmware Volume (FV) backed by a byte slice.
///
/// Parsing via [`VolumeRef::new`] validates the FV header, optional extended
/// header, block map, and computes the content start offset. Accessors expose
/// properties like attributes, FV name, block layout, and contained FFS files.
pub struct VolumeRef<'a> {
    data: &'a [u8],
    fv_header: fv::Header,
    ext_header: Option<fv::ExtHeader>,
    block_map: Vec<fv::BlockMapEntry>,
    content_offset: usize,
}

impl<'a> VolumeRef<'a> {
    /// Parse a byte slice as a Firmware Volume and validate its metadata.
    ///
    /// Validates signature, header length, checksum, revision, filesystem GUID,
    /// extended header bounds, and block map structure. On success, returns a
    /// zero-copy view tied to the provided buffer.
    ///
    /// ## Examples
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::{Volume, VolumeRef};
    /// use patina::pi::fw_fs::fv::BlockMapEntry;
    ///
    /// // Build a minimal FV in memory, then parse it back.
    /// let block_map = vec![BlockMapEntry { num_blocks: 1, length: 4096 }];
    /// let fv_bytes = Volume::new(block_map).serialize().unwrap();
    /// let fv_ref = VolumeRef::new(&fv_bytes).unwrap();
    /// assert!(fv_ref.size() >= 4096);
    /// ```
    pub fn new(buffer: &'a [u8]) -> Result<Self, FirmwareFileSystemError> {
        // Verify that buffer has enough storage for a volume header.
        if buffer.len() < mem::size_of::<fv::Header>() {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        // SAFETY: buffer is large enough to contain the header.
        let fv_header = unsafe { ptr::read_unaligned(buffer.as_ptr().cast::<fv::Header>()) };

        // Signature must be ASCII '_FVH'
        if fv_header.signature != u32::from_le_bytes(*b"_FVH") {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        let header_length = fv_header.header_length as usize;
        // Header length must be large enough to hold the header
        if header_length < mem::size_of::<fv::Header>() {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        // Header length must be a multiple of 2
        if header_length & 0x01 != 0 {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        // Header checksum must be correct
        let header_slice = buffer.get(..header_length).ok_or(FirmwareFileSystemError::InvalidHeader)?;
        let sum = header_slice
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, value| sum.wrapping_add(u16::from_le_bytes(*value)));
        if sum != 0 {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        // revision: must be at least fv::FFS_REVISION
        if fv_header.revision < fv::FFS_REVISION {
            Err(FirmwareFileSystemError::Unsupported)?;
        }

        // file_system_guid: must be EFI_FIRMWARE_FILE_SYSTEM2_GUID or EFI_FIRMWARE_FILE_SYSTEM3_GUID.
        if fv_header.file_system_guid != ffs::guid::EFI_FIRMWARE_FILE_SYSTEM2_GUID
            && fv_header.file_system_guid != ffs::guid::EFI_FIRMWARE_FILE_SYSTEM3_GUID
        {
            Err(FirmwareFileSystemError::Unsupported)?;
        }

        // fv_length: must be large enough to hold the header.
        if fv_header.fv_length < header_length as u64 {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        // fv_length: must be less than or equal to fv_data buffer length
        if fv_header.fv_length > buffer.len() as u64 {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }
        let buffer = buffer.get(..fv_header.fv_length as usize).ok_or(FirmwareFileSystemError::InvalidHeader)?;

        //ext_header_offset: must be inside the fv
        if u64::from(fv_header.ext_header_offset) > fv_header.fv_length {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        //if ext_header is present, its size must fit inside the FV.
        let ext_header = {
            if fv_header.ext_header_offset != 0 {
                let ext_header_offset = fv_header.ext_header_offset as usize;
                let ext_header_slice = buffer
                    .get(ext_header_offset..ext_header_offset + mem::size_of::<fv::ExtHeader>())
                    .ok_or(FirmwareFileSystemError::InvalidHeader)?;
                // SAFETY: .get() above guarantees the slice contains a full ExtHeader.
                let ext_header = unsafe { ptr::read_unaligned(ext_header_slice.as_ptr().cast::<fv::ExtHeader>()) };
                if (ext_header.ext_header_size as usize) < mem::size_of::<fv::ExtHeader>() {
                    return Err(FirmwareFileSystemError::InvalidHeader);
                }
                let ext_header_end = ext_header_offset
                    .checked_add(ext_header.ext_header_size as usize)
                    .ok_or(FirmwareFileSystemError::InvalidHeader)?;
                if ext_header_end > buffer.len() {
                    Err(FirmwareFileSystemError::InvalidHeader)?;
                }
                Some(ext_header)
            } else {
                None
            }
        };

        //block map must fit within the fv header (which is checked above to guarantee it is within the fv_data buffer).
        let block_map = buffer
            .get(mem::size_of::<fv::Header>()..fv_header.header_length as usize)
            .ok_or(FirmwareFileSystemError::InvalidHeader)?;

        //block map should be a multiple of 8 in size
        if block_map.len() & 0x7 != 0 {
            Err(FirmwareFileSystemError::InvalidHeader)?;
        }

        let mut block_map = block_map
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&[b0, b1, b2, b3, l0, l1, l2, l3]| fv::BlockMapEntry {
                num_blocks: u32::from_le_bytes([b0, b1, b2, b3]),
                length: u32::from_le_bytes([l0, l1, l2, l3]),
            })
            .collect::<Vec<_>>();

        //block map should terminate with zero entry
        if block_map.last() != Some(&fv::BlockMapEntry { num_blocks: 0, length: 0 }) {
            Err(FirmwareFileSystemError::InvalidBlockMap)?;
        }

        //remove the terminator.
        block_map.pop();

        //there must be at least one valid entry in the block map.
        if block_map.is_empty() {
            Err(FirmwareFileSystemError::InvalidBlockMap)?;
        }

        //other entries in block map must have a non-zero block count and length.
        if block_map.iter().any(|x| x.num_blocks == 0 || x.length == 0) {
            Err(FirmwareFileSystemError::InvalidBlockMap)?;
        }

        //block map must describe the whole fv within a u32.
        let block_map_size =
            block_map.iter().try_fold(0u64, |size, x| size.checked_add(u64::from(x.num_blocks) * u64::from(x.length)));
        if block_map_size != Some(fv_header.fv_length) || fv_header.fv_length > u64::from(u32::MAX) {
            Err(FirmwareFileSystemError::InvalidBlockMap)?;
        }

        let content_offset = {
            if let Some(ext_header) = &ext_header {
                // if ext header exists, then data starts after ext header
                fv_header.ext_header_offset as usize + ext_header.ext_header_size as usize
            } else {
                // otherwise data starts after the fv_header.
                fv_header.header_length as usize
            }
        };

        // Files must be 8-byte aligned relative to the start of the FV (i.e. relative to start of &data), so align
        // content_offset to account for this.
        let content_offset =
            align_up(content_offset as u64, 8).map_err(|_| FirmwareFileSystemError::InvalidHeader)? as usize;
        if content_offset > buffer.len() {
            return Err(FirmwareFileSystemError::InvalidHeader);
        }

        Ok(Self { data: buffer, fv_header, ext_header, block_map, content_offset })
    }

    /// Instantiate a new `FirmwareVolume` from a base address.
    ///
    /// ## Safety
    ///
    /// Caller must ensure that `base_address` is the address of the start of a firmware volume.
    /// Caller must ensure that the lifetime of the buffer at `base_address` is longer than the
    /// returned `VolumeRef`.
    ///
    /// ## Examples
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::{Volume, VolumeRef};
    /// use patina::pi::fw_fs::fv::BlockMapEntry;
    ///
    /// let fv_bytes = Volume::new(vec![BlockMapEntry { num_blocks: 1, length: 4096 }])
    ///     .serialize()
    ///     .unwrap();
    /// let base = fv_bytes.as_ptr() as u64;
    /// let fv_ref = unsafe { VolumeRef::new_from_address(base) }.unwrap();
    /// assert!(fv_ref.size() >= 4096);
    /// ```
    pub unsafe fn new_from_address(base_address: u64) -> Result<Self, FirmwareFileSystemError> {
        if base_address == ptr::null::<fv::Header>() as u64 {
            return Err(FirmwareFileSystemError::InvalidParameter);
        }

        // SAFETY: caller must ensure that the base_address is safe to read for enough bytes to read
        // the fv_header structure.
        let fv_header = unsafe { ptr::read_unaligned(base_address as *const fv::Header) };
        if fv_header.signature != u32::from_le_bytes(*b"_FVH") {
            // base_address is not the start of a firmware volume.
            return Err(FirmwareFileSystemError::DataCorrupt);
        }
        // SAFETY: caller must ensure that the base_address is valid and points
        // to memory that contains a valid firmware volume as part of the safety
        // contract for this unsafe function. The basic signature check provides
        // some protection, but if that passes and the header data is invalid
        // (particularly the length) then this could result in memory safety
        // violations.
        let fv_buffer = unsafe { slice::from_raw_parts(base_address as *const u8, fv_header.fv_length as usize) };
        Self::new(fv_buffer)
    }

    /// The erase/pad byte used by this FV according to its attributes.
    ///
    /// Returns 0xFF when erase polarity is 1, otherwise 0x00.
    pub fn erase_byte(&self) -> u8 {
        if self.fv_header.attributes & fvb::attributes::raw::fvb2::ERASE_POLARITY != 0 { 0xff } else { 0 }
    }

    /// The optional extended header and its vendor data, if present.
    ///
    /// Returns a tuple of the header struct and the associated data payload.
    pub fn ext_header(&self) -> Option<(fv::ExtHeader, Vec<u8>)> {
        self.ext_header.map(|ext_header| {
            let header_size = mem::size_of_val(&ext_header);
            let ext_header_data_start = self.fv_header.ext_header_offset as usize + header_size;
            let ext_header_end = self.fv_header.ext_header_offset as usize + ext_header.ext_header_size as usize;
            let header_data = self
                .data
                .get(ext_header_data_start..ext_header_end)
                .expect("ext_header offsets validated during VolumeRef::new()")
                .to_vec();
            (ext_header, header_data)
        })
    }

    /// The Firmware Volume name GUID from the extended header, if available.
    pub fn fv_name(&self) -> Option<BinaryGuid> {
        self.ext_header().map(|(hdr, _)| hdr.fv_name)
    }

    /// The parsed block map describing block counts and sizes within the FV.
    pub fn block_map(&self) -> &Vec<BlockMapEntry> {
        &self.block_map
    }

    /// Resolve information about a Logical Block Address (LBA).
    ///
    /// Returns a tuple of (`byte_offset_from_fv_start`, `block_size`, `remaining_blocks_in_region`).
    /// Errors if `lba` is out of range per the block map.
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::{Volume, VolumeRef};
    /// use patina::pi::fw_fs::fv::BlockMapEntry;
    /// let fv_bytes = Volume::new(vec![BlockMapEntry { num_blocks: 1, length: 4096 }])
    ///     .serialize()
    ///     .unwrap();
    /// let fv_ref = VolumeRef::new(&fv_bytes).unwrap();
    /// let (offset, blk, rem) = fv_ref.lba_info(0).unwrap();
    /// assert_eq!((offset, blk, rem), (0, 4096, 1));
    /// ```
    pub fn lba_info(&self, lba: u32) -> Result<(u32, u32, u32), FirmwareFileSystemError> {
        let mut first_lba = 0;
        let mut offset = 0;

        for entry in self.block_map() {
            let end_lba = first_lba + entry.num_blocks;
            if lba < end_lba {
                return Ok((offset + (lba - first_lba) * entry.length, entry.length, end_lba - lba));
            }
            offset += entry.num_blocks * entry.length;
            first_lba = end_lba;
        }

        Err(FirmwareFileSystemError::InvalidParameter) //lba out of range.
    }

    /// The FV attributes bitfield (`EFI_FVB_ATTRIBUTES_2`).
    pub fn attributes(&self) -> fvb::attributes::EfiFvbAttributes2 {
        self.fv_header.attributes
    }

    /// Total FV size in bytes (`FvLength`).
    pub fn size(&self) -> u64 {
        self.fv_header.fv_length
    }

    /// Iterate over contained FFS files as zero-copy [`FileRef`]s.
    ///
    /// PAD files are filtered out per PI spec. Parsing errors are surfaced as iterator items.
    pub fn files(&self) -> impl Iterator<Item = Result<FileRef<'a>, FirmwareFileSystemError>> {
        FileRefIter::new(
            self.data.get(self.content_offset..).expect("content_offset validated during VolumeRef::new()"),
            self.erase_byte(),
        )
        .filter(|x| {
            //Per PI spec 1.8A, V3, section 2.1.4.1.8: "Standard firmware file system services will not return the
            //handle of any PAD files, nor will they permit explicit creation of such files."
            //Pad files are ignored on read, and will be inserted on serialization as needed to honor alignment
            //requirements. Filter them out here.
            !matches!(x, Ok(file) if file.file_type_raw() == ffs::file::raw::r#type::FFS_PAD)
        })
    }

    fn revision(&self) -> u8 {
        self.fv_header.revision
    }

    fn file_system_guid(&self) -> BinaryGuid {
        self.fv_header.file_system_guid
    }
}

impl fmt::Debug for VolumeRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeRef")
            .field("data ({:#x} bytes)", &self.data.len())
            .field("fv_header", &self.fv_header)
            .field("ext_header", &self.ext_header)
            .field("block_map", &self.block_map)
            .field("content_offset", &self.content_offset)
            .finish()
    }
}

impl<'a> TryFrom<&'a [u8]> for VolumeRef<'a> {
    type Error = FirmwareFileSystemError;

    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        VolumeRef::new(value)
    }
}

struct FileRefIter<'a> {
    data: &'a [u8],
    next_offset: usize,
    erase_byte: u8,
    error: bool,
}

impl<'a> FileRefIter<'a> {
    pub fn new(data: &'a [u8], erase_byte: u8) -> Self {
        Self { data, next_offset: 0, erase_byte, error: false }
    }
}

impl<'a> Iterator for FileRefIter<'a> {
    type Item = Result<FileRef<'a>, FirmwareFileSystemError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.error {
            return None;
        }
        let remaining = self.data.get(self.next_offset..)?;
        if remaining.len() < mem::size_of::<file::Header>() {
            return None;
        }
        if remaining.get(..mem::size_of::<file::Header>())?.iter().all(|&x| x == self.erase_byte) {
            return None;
        }
        let result = FileRef::new(remaining);
        if let Ok(ref file) = result {
            // per the PI spec, "Given a file F, the next file FvHeader is located at the next 8-byte aligned firmware volume
            // offset following the last byte the file F"
            if let Ok(next_offset) = align_up(self.next_offset as u64 + file.size() as u64, 8) {
                self.next_offset = next_offset as usize;
            } else {
                self.error = true;
                return Some(Err(FirmwareFileSystemError::DataCorrupt));
            }
        } else {
            self.error = true;
        }
        Some(result)
    }
}

/// Owned, mutable representation of a Firmware Volume for composition and serialization.
///
/// Use this to build an FV from a block map and a list of FFS files, set attributes,
/// optionally attach an extended header, and then [`serialize`](Self::serialize) to bytes.
pub struct Volume {
    file_system_guid: patina::BinaryGuid,
    attributes: fvb::attributes::EfiFvbAttributes2,
    ext_header: Option<(fv::ExtHeader, Vec<u8>)>,
    block_map: Vec<BlockMapEntry>,
    files: Vec<File>,
}

impl Volume {
    /// Create a new empty Firmware Volume builder with the given block map.
    ///
    /// Defaults to the `FFSv3` filesystem GUID and no extended header.
    pub fn new(block_map: Vec<BlockMapEntry>) -> Self {
        Self {
            file_system_guid: ffs::guid::EFI_FIRMWARE_FILE_SYSTEM3_GUID,
            attributes: 0,
            ext_header: None,
            block_map,
            files: Vec::new(),
        }
    }

    /// Read-only access to the list of FFS files contained in this FV.
    pub fn files(&self) -> impl Iterator<Item = &File> {
        self.files.iter()
    }

    /// Mutable access to the list of FFS files contained in this FV.
    ///
    /// ## Examples
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::Volume;
    /// use patina_ffs::file::File;
    /// use patina::pi::fw_fs::{ffs, fv::BlockMapEntry};
    /// use patina::standard::efi;
    ///
    /// let mut fv = Volume::new(vec![BlockMapEntry { num_blocks: 1, length: 4096 }]);
    /// fv.files_mut().push(File::new(patina::BinaryGuid::from_bytes(&[0u8; 16]), ffs::file::raw::r#type::FFS_PAD));
    /// assert_eq!(fv.files().count(), 1);
    /// ```
    pub fn files_mut(&mut self) -> &mut Vec<File> {
        &mut self.files
    }

    /// Serialize the Firmware Volume into a valid FV byte stream.
    ///
    /// Produces a correct FV header (including checksum), inserts PAD files to
    /// satisfy file alignment and optional extended header placement, respects
    /// filesystem capabilities (`FFSv2` vs `FFSv3`), and pads to the size the block map describes.
    /// Errors propagate from serializing files and sections or when constraints
    /// are violated (e.g., file too large for `FFSv2`).
    ///
    /// ## Examples
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::Volume;
    /// use patina_ffs::file::File;
    /// use patina_ffs::section::{Section, SectionHeader};
    /// use patina::pi::fw_fs::{ffs, fv::BlockMapEntry};
    /// use patina::standard::efi;
    ///
    /// // Create a volume and add several files, each with a RAW section.
    /// let mut fv = Volume::new(vec![BlockMapEntry { num_blocks: 4, length: 4096 }]);
    ///
    /// for (i, payload) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
    ///     let guid = patina::BinaryGuid(efi::Guid::from_bytes(&[i as u8; 16]));
    ///     let mut file = File::new(guid, 0x07); // arbitrary file type for example
    ///
    ///     let data = payload.as_bytes().to_vec();
    ///     let section = Section::new_from_header_with_data(
    ///         SectionHeader::Standard(ffs::section::raw_type::RAW, data.len() as u32),
    ///         data,
    ///     ).unwrap();
    ///     file.sections_mut().push(section);
    ///     fv.files_mut().push(file);
    /// }
    ///
    /// let bytes = fv.serialize().unwrap();
    /// assert!(!bytes.is_empty());
    /// ```
    pub fn serialize(&self) -> Result<Vec<u8>, FirmwareFileSystemError> {
        let pad_byte =
            if (self.attributes & fvb::attributes::raw::fvb2::ERASE_POLARITY) != 0 { 0xffu8 } else { 0x00u8 };

        let large_file_support = self.file_system_guid == ffs::guid::EFI_FIRMWARE_FILE_SYSTEM3_GUID;

        let mut fv_header = fv::Header {
            zero_vector: [0u8; 16],
            file_system_guid: self.file_system_guid,
            fv_length: 0,
            signature: u32::from_le_bytes(*b"_FVH"),
            attributes: self.attributes,
            header_length: 0,
            checksum: 0,
            ext_header_offset: 0,
            reserved: 0,
            revision: fv::FFS_REVISION,
            block_map: [BlockMapEntry { num_blocks: 0, length: 0 }; 0],
        };

        //Patch the initial header into the output buffer
        // SAFETY: fv_header is repr(C) so it is safe to treat as a byte array for serialization.
        let mut fv_buffer =
            unsafe { from_raw_parts((&raw mut fv_header).cast::<u8>(), mem::size_of_val(&fv_header)).to_vec() };

        // add the block map
        for block in self.block_map.iter().chain(iter::once(&BlockMapEntry { num_blocks: 0, length: 0 })) {
            // SAFETY: block is repr(C) so it is safe to treat as a byte array for serialization.
            fv_buffer.extend_from_slice(unsafe {
                from_raw_parts(core::ptr::from_ref::<BlockMapEntry>(block).cast::<u8>(), mem::size_of_val(block))
            });
        }

        let header_len = fv_buffer.len();

        // add the ext_header, if present
        let ext_header_offset = if let Some((ext_header, data)) = &self.ext_header {
            let offset = fv_buffer.len();
            // SAFETY: ext_header is repr(C) so it is safe to treat as a byte array.
            let mut ext_hdr_data = unsafe {
                from_raw_parts(
                    core::ptr::from_ref::<fv::ExtHeader>(ext_header).cast::<u8>(),
                    mem::size_of_val(ext_header),
                )
                .to_vec()
            };
            ext_hdr_data.extend(data);

            // ext_header data is added as a "Pad" file
            let mut ext_header_pad_file =
                File::new(patina::BinaryGuid::from_bytes(&[0xffu8; 16]), ffs::file::raw::r#type::FFS_PAD);
            let ext_header_section = Section::new_from_header_with_data(
                section::SectionHeader::Pad(
                    ext_hdr_data.len().try_into().map_err(|_| FirmwareFileSystemError::InvalidHeader)?,
                ),
                ext_hdr_data,
            )?;

            ext_header_pad_file.sections_mut().push(ext_header_section);
            ext_header_pad_file.set_data_checksum(false);

            fv_buffer.extend(ext_header_pad_file.serialize()?);

            offset + ext_header_pad_file.content_offset()?
        } else {
            0
        };

        // add padding to ensure first file is 8-byte aligned.
        let rem = fv_buffer.len() % 8;
        if rem != 0 {
            fv_buffer.extend(iter::repeat_n(pad_byte, 8 - rem));
        }

        //Serialize the file list into a content vector.
        for file in &self.files {
            let file_buffer = &file.serialize()?;

            // Check if the file is too big for the filesystem format.
            if file_buffer.len() >= fv::FFS_V2_MAX_FILE_SIZE && !large_file_support {
                Err(FirmwareFileSystemError::Unsupported)?;
            }

            let file_ref = FileRef::new(file_buffer)?;

            //check if a pad file needs to be inserted to align the file content.
            let required_content_alignment = file_ref.fv_attributes() & fv::file::raw::attribute::ALIGNMENT;
            let required_content_alignment: usize = 1 << required_content_alignment;

            if (fv_buffer.len() + file_ref.content_offset()) % required_content_alignment != 0 {
                //need to insert a pad file to ensure content is aligned to the required alignment specified in the
                //file attributes.

                //Per spec, max required_content_alignment of pad files is 16M (2^24). That means that pad file size
                //will always be less than 16M so we can always use Header (instead of Header2) for pad header.
                if required_content_alignment >= 0x1000000 {
                    log_debug_assert!("Invalid required_content_alignment for pad file {}", required_content_alignment);
                    return Err(FirmwareFileSystemError::Unsupported);
                }

                let pad_len_base = fv_buffer.len() + mem::size_of::<ffs::file::Header>() + file_ref.content_offset();
                let rem = pad_len_base % required_content_alignment;
                let pad_len = if rem == 0 { 0 } else { required_content_alignment - rem };

                // check the padding math.
                debug_assert_eq!(
                    (fv_buffer.len() + mem::size_of::<ffs::file::Header>() + pad_len + file_ref.content_offset())
                        % required_content_alignment,
                    0
                );

                let mut pad_file =
                    File::new(patina::BinaryGuid::from_bytes(&[0xffu8; 16]), ffs::file::raw::r#type::FFS_PAD);
                let pad_section = Section::new_from_header_with_data(
                    section::SectionHeader::Pad(
                        pad_len.try_into().map_err(|_| FirmwareFileSystemError::InvalidHeader)?,
                    ),
                    iter::repeat_n(0xffu8, pad_len).collect(),
                )?;
                pad_file.sections_mut().push(pad_section);

                fv_buffer.extend(pad_file.serialize()?);
            }

            fv_buffer.extend_from_slice(file_buffer);

            //pad to next 8-byte aligned length, since files start at 8-byte aligned offsets.
            if fv_buffer.len() % 8 != 0 {
                let pad_length = 8 - (fv_buffer.len() % 8);

                fv_buffer.extend(iter::repeat_n(pad_byte, pad_length));
            }
        }

        // the fv is as long as its block map describes.
        let fv_size = self
            .block_map
            .iter()
            .try_fold(0usize, |size, x| size.checked_add((x.num_blocks as usize).checked_mul(x.length as usize)?))
            .ok_or(FirmwareFileSystemError::InvalidBlockMap)?;
        if fv_buffer.len() > fv_size {
            Err(FirmwareFileSystemError::InvalidBlockMap)?;
        }
        fv_buffer.resize(fv_size, pad_byte);

        // calculate/patch the various header fields that need knowledge of buffer.
        fv_header.fv_length = fv_buffer.len().try_into().map_err(|_| FirmwareFileSystemError::InvalidHeader)?;
        fv_header.header_length = header_len.try_into().map_err(|_| FirmwareFileSystemError::InvalidHeader)?;
        fv_header.ext_header_offset =
            ext_header_offset.try_into().map_err(|_| FirmwareFileSystemError::InvalidHeader)?;

        // calculate the checksum.
        let checksum = fv_buffer
            .get(..header_len)
            .ok_or(FirmwareFileSystemError::InvalidHeader)?
            .as_chunks::<2>()
            .0
            .iter()
            //in the fv_buffer the following 3 fields are still set to zero, so manually add them to the checksum calculation.
            .chain(fv_header.fv_length.to_le_bytes().as_chunks::<2>().0.iter())
            .chain(fv_header.header_length.to_le_bytes().as_chunks::<2>().0.iter())
            .chain(fv_header.ext_header_offset.to_le_bytes().as_chunks::<2>().0.iter())
            .fold(0u16, |sum, value| sum.wrapping_add(u16::from_le_bytes(*value)));
        fv_header.checksum = 0u16.wrapping_sub(checksum);

        //re-write the updated fv_header into the front of the fv_buffer.
        // SAFETY: fv_header is repr(C) so it is safe to treat as a byte array.
        fv_buffer
            .get_mut(..mem::size_of_val(&fv_header))
            .ok_or(FirmwareFileSystemError::InvalidHeader)?
            .copy_from_slice(unsafe {
                from_raw_parts((&raw mut fv_header).cast::<u8>(), mem::size_of_val(&fv_header))
            });

        // verify the checksum
        debug_assert_eq!(
            fv_buffer
                .get(..header_len)
                .expect("header_len is within fv_buffer")
                .as_chunks::<2>()
                .0
                .iter()
                .fold(0u16, |sum, value| sum.wrapping_add(u16::from_le_bytes(*value))),
            0
        );

        Ok(fv_buffer)
    }

    /// Compose all sections for all files in the volume using the provided composer.
    ///
    /// Useful after editing encapsulated sections so that serialization has the
    /// correct composed bytes.
    ///
    /// ## Examples
    ///
    /// ```rust no_run
    /// use patina_ffs::volume::Volume;
    /// use patina_ffs::section::{Section, SectionComposer, SectionHeader};
    /// use patina::pi::fw_fs::{ffs, fv::BlockMapEntry};
    /// use patina::standard::efi;
    ///
    /// struct Passthrough;
    /// impl SectionComposer for Passthrough {
    ///     fn compose(&self, section: &Section) -> Result<(SectionHeader, Vec<u8>), patina_ffs::FirmwareFileSystemError> {
    ///         Ok((section.header().clone(), section.try_content_as_slice()?.to_vec()))
    ///     }
    /// }
    ///
    /// let mut fv = Volume::new(vec![BlockMapEntry { num_blocks: 1, length: 4096 }]);
    /// // Add an empty PAD file to keep it simple
    /// fv.files_mut().push(patina_ffs::file::File::new(patina::BinaryGuid::from_bytes(&[0u8; 16]), ffs::file::raw::r#type::FFS_PAD));
    /// fv.compose(&Passthrough).unwrap();
    /// ```
    pub fn compose(&mut self, composer: &dyn SectionComposer) -> Result<(), FirmwareFileSystemError> {
        for file in self.files_mut() {
            file.compose(composer)?;
        }
        Ok(())
    }
}

impl TryFrom<&VolumeRef<'_>> for Volume {
    type Error = FirmwareFileSystemError;

    fn try_from(src: &VolumeRef<'_>) -> Result<Self, Self::Error> {
        if src.revision() > fv::FFS_REVISION {
            Err(FirmwareFileSystemError::Unsupported)?;
        }
        let files = src
            .files()
            .map(|x| match x {
                Ok(file_ref) => file_ref.try_into(),
                Err(err) => Err(err),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            file_system_guid: src.file_system_guid(),
            attributes: src.attributes(),
            ext_header: src.ext_header(),
            block_map: src.block_map().clone(),
            files,
        })
    }
}

impl TryFrom<(&VolumeRef<'_>, &dyn SectionExtractor)> for Volume {
    type Error = FirmwareFileSystemError;

    fn try_from(src: (&VolumeRef<'_>, &dyn SectionExtractor)) -> Result<Self, Self::Error> {
        let (src, extractor) = src;
        if src.revision() > fv::FFS_REVISION {
            Err(FirmwareFileSystemError::Unsupported)?;
        }
        let files = src
            .files()
            .map(|x| match x {
                Ok(file_ref) => (file_ref, extractor).try_into(),
                Err(err) => Err(err),
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            file_system_guid: src.file_system_guid(),
            attributes: src.attributes(),
            ext_header: src.ext_header(),
            block_map: src.block_map().clone(),
            files,
        })
    }
}

#[cfg(test)]
mod panic_regression_tests {
    use super::*;

    fn extended_volume(ext_size: u32, padding: usize) -> Vec<u8> {
        let mut bytes = Volume::new(Vec::from([BlockMapEntry { num_blocks: 1, length: 128 }])).serialize().unwrap();
        let offset = bytes.len();
        bytes.resize(offset + padding, 0);
        bytes[offset + 16..offset + 20].copy_from_slice(&ext_size.to_le_bytes());
        bytes[52..54].copy_from_slice(&(offset as u16).to_le_bytes());
        let length = bytes.len() as u64;
        bytes[32..40].copy_from_slice(&length.to_le_bytes());
        let block_length_offset = mem::size_of::<fv::Header>() + mem::size_of::<u32>();
        bytes[block_length_offset..block_length_offset + 4].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[50..52].fill(0);
        let header_length = u16::from_le_bytes([bytes[48], bytes[49]]) as usize;
        let sum = bytes[..header_length]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, pair| sum.wrapping_add(u16::from_le_bytes(*pair)));
        bytes[50..52].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());
        bytes
    }

    #[test]
    fn test_volume_rejects_undersized_extended_header() {
        for size in [0, 1, 19] {
            let bytes = extended_volume(size, 24);
            assert!(matches!(VolumeRef::new(&bytes), Err(FirmwareFileSystemError::InvalidHeader)));
            assert!(matches!(
                patina::pi::fw_fs::FirmwareVolume::new(&bytes),
                Err(patina::standard::efi::Status::VOLUME_CORRUPTED)
            ));
        }
    }

    #[test]
    fn test_volume_aligned_content_boundary() {
        let bytes = extended_volume(20, 20);
        assert!(matches!(VolumeRef::new(&bytes), Err(FirmwareFileSystemError::InvalidHeader)));
        assert!(matches!(
            patina::pi::fw_fs::FirmwareVolume::new(&bytes),
            Err(patina::standard::efi::Status::VOLUME_CORRUPTED)
        ));
        let bytes = extended_volume(20, 24);
        let volume = VolumeRef::new(&bytes).unwrap();
        assert!(volume.ext_header().unwrap().1.is_empty());
        assert!(volume.files().next().is_none());
        let legacy = patina::pi::fw_fs::FirmwareVolume::new(&bytes).unwrap();
        assert!(legacy.file_iter().next().is_none());
    }

    #[test]
    fn test_file_rejects_size_smaller_than_header() {
        let mut file = File::new(patina::BinaryGuid::ZERO, ffs::file::raw::r#type::RAW);
        file.set_data_checksum(false);
        let valid = file.serialize().unwrap();
        assert!(FileRef::new(&valid).unwrap().content().is_empty());
        assert!(patina::pi::fw_fs::File::new(&valid).unwrap().content().is_empty());
        for size in [0, 23] {
            let mut bytes = valid.clone();
            bytes[20..23].copy_from_slice(&[size, 0, 0]);
            bytes[16] = 0;
            let sum = bytes
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != 17 && *index != 23)
                .fold(0u8, |sum, (_, byte)| sum.wrapping_add(*byte));
            bytes[16] = 0u8.wrapping_sub(sum);
            assert!(matches!(FileRef::new(&bytes), Err(FirmwareFileSystemError::InvalidHeader)));
            assert!(matches!(
                patina::pi::fw_fs::File::new(&bytes),
                Err(patina::standard::efi::Status::VOLUME_CORRUPTED)
            ));
        }
    }
}

#[cfg(test)]
mod test {
    use core::{mem, sync::atomic::AtomicBool};
    use log::{self, Level, LevelFilter, Metadata, Record};
    use lzma_rust2::{LzmaOptions, LzmaReader, LzmaWriter, Read, Write};
    use patina::pi::fw_fs::{self, ffs, fv};
    use patina::standard::efi;
    use serde::Deserialize;
    use std::{collections::HashMap, env, error::Error, fs, path::Path};
    use uuid::Uuid;

    use crate::{
        FirmwareFileSystemError,
        section::{Section, SectionComposer, SectionExtractor, SectionHeader},
        volume::{Volume, VolumeRef},
    };
    use patina::Char16String;

    #[derive(Debug, Deserialize, Clone)]
    struct TargetValues {
        total_number_of_files: u32,
        files_to_test: HashMap<String, FfsFileTargetValues>,
    }

    #[derive(Debug, Deserialize, Clone)]
    struct FfsFileTargetValues {
        file_type: u8,
        attributes: u8,
        size: usize,
        number_of_sections: usize,
        sections: HashMap<usize, FfsSectionTargetValues>,
    }

    #[derive(Debug, Deserialize, Clone)]
    struct FfsSectionTargetValues {
        section_type: Option<ffs::section::EfiSectionType>,
        size: usize,
        text: Option<String>,
    }

    struct NullExtractor {}
    impl SectionExtractor for NullExtractor {
        fn extract(&self, _: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
            Err(FirmwareFileSystemError::Unsupported)
        }
    }

    // Sample logger for log crate to dump stuff in tests
    struct SimpleLogger;
    impl log::Log for SimpleLogger {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= Level::Info
        }

        fn log(&self, record: &Record) {
            if self.enabled(record.metadata()) {
                println!("{}", record.args());
            }
        }

        fn flush(&self) {}
    }
    static LOGGER: SimpleLogger = SimpleLogger;

    fn set_logger() {
        let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(LevelFilter::Info));
    }

    fn stringify(error: FirmwareFileSystemError) -> String {
        format!("efi error: {error:x?}").to_string()
    }

    fn extract_text_from_section(section: &Section) -> Option<String> {
        if section.section_type() == Some(ffs::section::Type::UserInterface) {
            Char16String::from_le_bytes_until_nul(section.try_content_as_slice().ok()?).ok().map(|s| s.to_string())
        } else {
            None
        }
    }

    fn test_firmware_volume_ref_worker(
        fv: &VolumeRef,
        mut expected_values: TargetValues,
        extractor: &dyn SectionExtractor,
    ) -> Result<(), Box<dyn Error>> {
        let mut count = 0;
        for ffs_file in fv.files() {
            let ffs_file = ffs_file.map_err(stringify)?;
            count += 1;
            let file_name = Uuid::from_bytes_le(*ffs_file.name().as_bytes()).to_string().to_uppercase();
            if let Some(mut target) = expected_values.files_to_test.remove(&file_name) {
                assert_eq!(target.file_type, ffs_file.file_type_raw(), "[{file_name}] Error with the file type.");
                assert_eq!(
                    target.attributes,
                    ffs_file.attributes_raw(),
                    "[{file_name}] Error with the file attributes."
                );
                assert_eq!(target.size, ffs_file.size(), "[{file_name}] Error with the file size (Full size).");
                let sections = ffs_file.sections_with_extractor(extractor).map_err(stringify)?;
                for section in sections.iter().enumerate() {
                    println!("{section:x?}");
                }
                assert_eq!(
                    target.number_of_sections,
                    sections.len(),
                    "[{file_name}] Error with the number of section in the File"
                );

                for (idx, section) in sections.iter().enumerate() {
                    if let Some(target) = target.sections.remove(&idx) {
                        assert_eq!(
                            target.section_type,
                            section.section_type().map(|x| x as u8),
                            "[{file_name}, section: {idx}] Error with the section Type"
                        );
                        assert_eq!(
                            target.size,
                            section.try_content_as_slice().unwrap().len(),
                            "[{file_name}, section: {idx}] Error with the section Size"
                        );
                        assert_eq!(
                            target.text,
                            extract_text_from_section(section),
                            "[{file_name}, section: {idx}] Error with the section Text"
                        );
                    }
                }

                assert!(target.sections.is_empty(), "Some section use case has not been run.");
            }
        }
        assert_eq!(
            expected_values.total_number_of_files, count,
            "The number of file found does not match the expected one."
        );
        assert!(expected_values.files_to_test.is_empty(), "Some file use case has not been run.");
        Ok(())
    }

    fn test_firmware_volume_worker(fv: &Volume, mut expected_values: TargetValues) -> Result<(), Box<dyn Error>> {
        let mut count = 0;
        for ffs_file in fv.files() {
            count += 1;
            let file_name = Uuid::from_bytes_le(*ffs_file.name().as_bytes()).to_string().to_uppercase();
            if let Some(mut target) = expected_values.files_to_test.remove(&file_name) {
                assert_eq!(target.file_type, ffs_file.file_type_raw(), "[{file_name}] Error with the file type.");
                assert_eq!(
                    target.attributes,
                    ffs_file.attributes_raw(),
                    "[{file_name}] Error with the file attributes."
                );
                let sections: Vec<&Section> = ffs_file.section_iter().collect();
                for section in sections.iter().enumerate() {
                    println!("{section:x?}");
                }
                assert_eq!(
                    target.number_of_sections,
                    sections.len(),
                    "[{file_name}] Error with the number of section in the File"
                );

                for (idx, section) in sections.iter().enumerate() {
                    if let Some(target) = target.sections.remove(&idx) {
                        assert_eq!(
                            target.section_type,
                            section.section_type().map(|x| x as u8),
                            "[{file_name}, section: {idx}] Error with the section Type"
                        );
                        assert_eq!(
                            target.size,
                            section.try_content_as_slice().unwrap().len(),
                            "[{file_name}, section: {idx}] Error with the section Size"
                        );
                        assert_eq!(
                            target.text,
                            extract_text_from_section(section),
                            "[{file_name}, section: {idx}] Error with the section Text"
                        );
                    }
                }

                assert!(target.sections.is_empty(), "Some section use case has not been run.");
            }
        }
        assert_eq!(
            expected_values.total_number_of_files, count,
            "The number of file found does not match the expected one."
        );
        assert!(expected_values.files_to_test.is_empty(), "Some file use case has not been run.");
        Ok(())
    }

    #[test]
    fn test_firmware_volume() -> Result<(), Box<dyn Error>> {
        set_logger();
        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");

        let fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv = VolumeRef::new(&fv_bytes).unwrap();

        let expected_values =
            toml::from_str::<TargetValues>(&fs::read_to_string(root.join("DXEFV_expected_values.toml"))?)?;

        test_firmware_volume_ref_worker(&fv, expected_values, &NullExtractor {})
    }

    #[test]
    fn test_giant_firmware_volume() -> Result<(), Box<dyn Error>> {
        set_logger();
        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");

        let fv_bytes = fs::read(root.join("GIGANTOR.Fv"))?;
        let fv = VolumeRef::new(&fv_bytes).unwrap();

        let expected_values =
            toml::from_str::<TargetValues>(&fs::read_to_string(root.join("GIGANTOR_expected_values.toml"))?)?;

        test_firmware_volume_ref_worker(&fv, expected_values, &NullExtractor {})
    }

    #[test]
    fn test_section_extraction() -> Result<(), Box<dyn Error>> {
        set_logger();
        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");

        let fv_bytes = fs::read(root.join("FVMAIN_COMPACT.Fv"))?;

        let expected_values =
            toml::from_str::<TargetValues>(&fs::read_to_string(root.join("FVMAIN_COMPACT_expected_values.toml"))?)?;

        struct TestExtractor {
            invoked: AtomicBool,
        }

        impl SectionExtractor for TestExtractor {
            fn extract(&self, section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
                let SectionHeader::GuidDefined(metadata, _, _) = section.header() else {
                    panic!("Unexpected section metadata");
                };
                assert_eq!(metadata.section_definition_guid, fw_fs::guid::BROTLI_SECTION_GUID);
                self.invoked.store(true, core::sync::atomic::Ordering::SeqCst);
                Err(FirmwareFileSystemError::Unsupported)
            }
        }

        let test_extractor = TestExtractor { invoked: AtomicBool::new(false) };

        let fv = VolumeRef::new(&fv_bytes).unwrap();

        test_firmware_volume_ref_worker(&fv, expected_values, &test_extractor)?;

        assert!(test_extractor.invoked.load(core::sync::atomic::Ordering::SeqCst));

        Ok(())
    }

    #[test]
    fn test_malformed_firmware_volume() -> Result<(), Box<dyn Error>> {
        set_logger();
        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");

        // bogus signature.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).signature ^= 0xdeadbeef;
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus header_length.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).header_length = 0;
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus checksum.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).checksum ^= 0xbeef;
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus revision.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).revision = 1;
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus filesystem guid.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        //SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).file_system_guid = patina::BinaryGuid::from(efi::Guid::from_bytes(&[0xa5; 16]));
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus fv length.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).fv_length = 0;
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        // bogus ext header offset.
        let mut fv_bytes = fs::read(root.join("DXEFV.Fv"))?;
        let fv_header = fv_bytes.as_mut_ptr().cast::<fv::Header>();
        // SAFETY: Deliberately corrupting the FV header for test purposes.
        unsafe {
            (*fv_header).fv_length = u64::from((*fv_header).ext_header_offset - 1);
        };
        assert_eq!(VolumeRef::new(&fv_bytes).unwrap_err(), FirmwareFileSystemError::InvalidHeader);

        Ok(())
    }

    #[test]
    fn zero_size_block_map_gives_same_offset_as_no_block_map() {
        set_logger();
        //code in FirmwareVolume::new() assumes that the size of a struct that ends in a zero-size array is the same
        //as an identical struct that doesn't have the array at all. This unit test validates that assumption.
        #[repr(C)]
        struct A {
            foo: usize,
            bar: u32,
            baz: u32,
            block_map: [fv::BlockMapEntry; 0],
        }

        #[repr(C)]
        struct B {
            foo: usize,
            bar: u32,
            baz: u32,
        }
        assert_eq!(mem::size_of::<A>(), mem::size_of::<B>());

        let a = A { foo: 0, bar: 0, baz: 0, block_map: [fv::BlockMapEntry { length: 0, num_blocks: 0 }; 0] };

        let a_ptr = &raw const a;

        // SAFETY: test case for checking pointer math here.
        unsafe {
            assert_eq!(((*a_ptr).block_map).as_ptr(), a_ptr.add(1).cast::<fv::BlockMapEntry>());
        }
    }

    struct ExampleSectionExtractor {}
    impl SectionExtractor for ExampleSectionExtractor {
        fn extract(&self, section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
            println!("Encapsulated section: {section:?}");
            Ok(Vec::new()) //A real section extractor would provide the extracted buffer on return.
        }
    }

    #[test]
    fn section_extract_should_extract() -> Result<(), Box<dyn Error>> {
        set_logger();
        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");
        let fv_bytes: Vec<u8> = fs::read(root.join("GIGANTOR.Fv"))?;
        let fv = VolumeRef::new(&fv_bytes).expect("Firmware Volume Corrupt");
        for file in fv.files() {
            let file = file.map_err(|_| "parse error".to_string())?;
            let sections = file.sections_with_extractor(&ExampleSectionExtractor {}).map_err(stringify)?;
            for (idx, section) in sections.iter().enumerate() {
                println!("file: {:?}, section: {:?} type: {:?}", file.name(), idx, section.section_type());
            }
        }
        Ok(())
    }

    #[test]
    fn section_extract_should_limit_recursion_depth() {
        set_logger();

        // An empty compression (encapsulation) section.
        const COMPRESSION_SECTION: [u8; 0x11] =
            [0x11, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

        // Extractor that always gives a fresh, unextracted encapsulation section, that will
        // keep driving `Section::extract` into unbounded recursion.
        struct InfiniteExtractor {}
        impl SectionExtractor for InfiniteExtractor {
            fn extract(&self, _section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
                Ok(COMPRESSION_SECTION.to_vec())
            }
        }

        let mut section = Section::new_from_buffer(&COMPRESSION_SECTION).unwrap();
        assert_eq!(
            section.extract(&InfiniteExtractor {}).unwrap_err(),
            FirmwareFileSystemError::RecursionLimitExceeded
        );
    }

    #[test]
    fn section_should_have_correct_metadata() -> Result<(), Box<dyn Error>> {
        set_logger();
        let empty_pe32: [u8; 4] = [0x04, 0x00, 0x00, 0x10];
        let section = Section::new_from_buffer(&empty_pe32).unwrap();
        assert!(matches!(section.header(), SectionHeader::Standard(ffs::section::raw_type::PE32, _)));

        let empty_compression: [u8; 0x11] =
            [0x11, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let section = Section::new_from_buffer(&empty_compression).unwrap();
        match section.header() {
            SectionHeader::Compression(header, _) => {
                let length = header.uncompressed_length;
                assert_eq!(length, 0);
                assert_eq!(header.compression_type, 1);
            }
            otherwise_bad => panic!("invalid section: {otherwise_bad:x?}"),
        }

        let empty_guid_defined: [u8; 32] = [
            0x20, 0x00, 0x00, 0x02, //Header
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, //GUID
            0x1C, 0x00, //Data offset
            0x12, 0x34, //Attributes
            0x00, 0x01, 0x02, 0x03, //GUID-specific fields
            0x04, 0x15, 0x19, 0x80, //Data
        ];
        let section = Section::new_from_buffer(&empty_guid_defined).unwrap();
        match section.header() {
            SectionHeader::GuidDefined(header, guid_data, _) => {
                assert_eq!(
                    header.section_definition_guid,
                    efi::Guid::from_bytes(&[
                        0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF
                    ])
                );
                assert_eq!(header.data_offset, 0x1C);
                assert_eq!(header.attributes, 0x3412);
                assert_eq!(guid_data.clone(), &[0x00u8, 0x01, 0x02, 0x03]);
                assert_eq!(section.try_content_as_slice().unwrap(), &[0x04, 0x15, 0x19, 0x80]);
            }
            otherwise_bad => panic!("invalid section: {otherwise_bad:x?}"),
        }

        let empty_version: [u8; 14] =
            [0x0E, 0x00, 0x00, 0x14, 0x00, 0x00, 0x31, 0x00, 0x2E, 0x00, 0x30, 0x00, 0x00, 0x00];
        let section = Section::new_from_buffer(&empty_version).unwrap();
        match section.header() {
            SectionHeader::Version(version, _) => {
                let build_number = version.build_number;
                assert_eq!(build_number, 0);
                assert_eq!(section.try_content_as_slice().unwrap(), &[0x31, 0x00, 0x2E, 0x00, 0x30, 0x00, 0x00, 0x00]);
            }
            otherwise_bad => panic!("invalid section: {otherwise_bad:x?}"),
        }

        let empty_freeform_subtype: [u8; 24] = [
            0x18, 0x00, 0x00, 0x18, //Header
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, //GUID
            0x04, 0x15, 0x19, 0x80, //Data
        ];
        let section = Section::new_from_buffer(&empty_freeform_subtype).unwrap();
        match section.header() {
            SectionHeader::FreeFormSubtypeGuid(ffst_header, _) => {
                assert_eq!(
                    ffst_header.sub_type_guid,
                    efi::Guid::from_bytes(&[
                        0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF
                    ])
                );
                assert_eq!(section.try_content_as_slice().unwrap(), &[0x04, 0x15, 0x19, 0x80]);
            }
            otherwise_bad => panic!("invalid section: {otherwise_bad:x?}"),
        }

        Ok(())
    }

    #[test]
    fn section_with_undersized_size_field_should_error() {
        set_logger();

        // For each of these buffers the declared section size is smaller than the header(s) it
        // must contain. The buffer itself is large enough to hold the headers, so the size/header
        // checks that only look at buffer length pass, and the content-size computation must not
        // underflow (or slice a reverse range) but instead return InvalidHeader.

        // Standard (PE32) section with size (2) smaller than the common header (4).
        let undersized_standard: [u8; 4] = [0x02, 0x00, 0x00, 0x10];
        assert!(matches!(Section::new_from_buffer(&undersized_standard), Err(FirmwareFileSystemError::InvalidHeader)));

        // Compression section with size (8) smaller than common header + compression header (4 + 5).
        let undersized_compression: [u8; 9] = [0x08, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(matches!(
            Section::new_from_buffer(&undersized_compression),
            Err(FirmwareFileSystemError::InvalidHeader)
        ));

        // GuidDefined section whose data_offset (10) points before the end of the common + guid
        // header (4 + 20), which would produce a reverse slice range.
        let reverse_range_guid_defined: [u8; 24] = [
            0x18, 0x00, 0x00, 0x02, // Header (size = 24)
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD,
            0xEF, // GUID
            0x0A, 0x00, // Data offset = 10 (before end of header)
            0x00, 0x00, // Attributes
        ];
        assert!(matches!(
            Section::new_from_buffer(&reverse_range_guid_defined),
            Err(FirmwareFileSystemError::InvalidHeader)
        ));

        // GuidDefined section whose data_offset (24) exceeds the declared section size (20).
        let undersized_guid_defined: [u8; 24] = [
            0x14, 0x00, 0x00, 0x02, // Header (size = 20)
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD,
            0xEF, // GUID
            0x18, 0x00, // Data offset = 24 (> section size)
            0x00, 0x00, // Attributes
        ];
        assert!(matches!(
            Section::new_from_buffer(&undersized_guid_defined),
            Err(FirmwareFileSystemError::InvalidHeader)
        ));

        // Version section with size (5) smaller than common header + version header (4 + 2).
        let undersized_version: [u8; 6] = [0x05, 0x00, 0x00, 0x14, 0x00, 0x00];
        assert!(matches!(Section::new_from_buffer(&undersized_version), Err(FirmwareFileSystemError::InvalidHeader)));

        // FreeformSubtypeGuid section with size (10) smaller than common + freeform header (4 + 16).
        let undersized_freeform: [u8; 20] = [
            0x0A, 0x00, 0x00, 0x18, // Header (size = 10)
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD,
            0xEF, // GUID
        ];
        assert!(matches!(Section::new_from_buffer(&undersized_freeform), Err(FirmwareFileSystemError::InvalidHeader)));
    }

    #[test]
    fn test_firmware_volume_serialization() -> Result<(), Box<dyn Error>> {
        set_logger();
        let paths = &[
            Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources/DXEFV.Fv"),
            Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources/GIGANTOR.Fv"),
            Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources/FVMAIN_COMPACT.Fv"),
        ];

        for path in paths {
            let original_fv_bytes = fs::read(path)?;
            let fv_ref = VolumeRef::new(&original_fv_bytes).map_err(stringify)?;

            // convert the ref to a volume.
            let fv: Volume = (&fv_ref).try_into().map_err(stringify)?;

            // serialize the volume back to bytes
            let serialized_fv_bytes = fv.serialize().map_err(stringify)?;

            // the two buffers should match.
            assert_eq!(original_fv_bytes.len(), serialized_fv_bytes.len());

            let mismatch = &original_fv_bytes.iter().zip(&serialized_fv_bytes).enumerate().find_map(
                |(offset, (expected, actual))| {
                    if *expected == *actual { None } else { Some((offset, (*expected, *actual))) }
                },
            );

            if let Some((offset, (expected, actual))) = mismatch {
                panic!("mismatch in serialized buffer at offset {offset:x}. Expected {expected:x}, actual: {actual:x}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_serialization_with_extractor_composer() -> Result<(), Box<dyn Error>> {
        set_logger();

        struct LzmaExtractorComposer {}
        impl SectionExtractor for LzmaExtractorComposer {
            fn extract(&self, section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
                if let SectionHeader::GuidDefined(guid_header, _, _) = section.header()
                    && guid_header.section_definition_guid == fw_fs::guid::LZMA_SECTION_GUID
                {
                    let data = section.try_content_as_slice()?;
                    let mut reader = LzmaReader::new_mem_limit(data, patina::SIZE_512MB as u32, None)
                        .map_err(|_| FirmwareFileSystemError::DataCorrupt)?;
                    let mut decompressed: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = reader.read(&mut chunk).map_err(|_| FirmwareFileSystemError::DataCorrupt)?;
                        if n == 0 {
                            break;
                        }
                        decompressed.extend_from_slice(chunk.get(..n).ok_or(FirmwareFileSystemError::DataCorrupt)?);
                    }
                    return Ok(decompressed);
                }
                Err(FirmwareFileSystemError::Unsupported)
            }
        }
        impl SectionComposer for LzmaExtractorComposer {
            fn compose(&self, _section: &Section) -> Result<(SectionHeader, Vec<u8>), FirmwareFileSystemError> {
                unreachable!()
            }
        }

        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");
        let original_fv_bytes: Vec<u8> = fs::read(root.join("LZMATEST.Fv"))?;
        let expected_values =
            toml::from_str::<TargetValues>(&fs::read_to_string(root.join("LZMATEST_expected_values.toml"))?)?;

        let fv_ref = VolumeRef::new(&original_fv_bytes).map_err(stringify)?;
        let fv: Volume = (&fv_ref, &LzmaExtractorComposer {} as &dyn SectionExtractor).try_into().map_err(stringify)?;
        //Verify expected results for both ref and owned versions of FV.
        test_firmware_volume_ref_worker(
            &fv_ref,
            expected_values.clone(),
            &LzmaExtractorComposer {} as &dyn SectionExtractor,
        )?;
        test_firmware_volume_worker(&fv, expected_values)?;

        //re-serializing the FV without modifying it should work and generate the same byte stream. This doesn't require
        //a composer since the sections haven't been modified, so they are already composed (i.e. the backing section
        //data for the LZMA section already exists and is correct)
        let serialized_fv_bytes = fv.serialize().map_err(stringify)?;

        // the two buffers should match.
        assert_eq!(original_fv_bytes.len(), serialized_fv_bytes.len());

        let mismatch = original_fv_bytes
            .iter()
            .zip(serialized_fv_bytes)
            .enumerate()
            .find(|(_offset, (expected, actual))| *expected != actual);

        if let Some((offset, (expected, actual))) = mismatch {
            panic!("mismatch in serialized buffer at offset {offset:x}. Expected {expected:x}, actual: {actual:x}");
        }
        Ok(())
    }

    #[test]
    fn test_extractor_composer_round_trip() -> Result<(), Box<dyn Error>> {
        struct LzmaExtractorComposer {}

        impl SectionExtractor for LzmaExtractorComposer {
            fn extract(&self, section: &Section) -> Result<Vec<u8>, FirmwareFileSystemError> {
                if let SectionHeader::GuidDefined(guid_header, _, _) = section.header()
                    && guid_header.section_definition_guid == fw_fs::guid::LZMA_SECTION_GUID
                {
                    let data = section.try_content_as_slice()?;
                    let mut reader = LzmaReader::new_mem_limit(data, patina::SIZE_512MB as u32, None)
                        .map_err(|_| FirmwareFileSystemError::DataCorrupt)?;
                    let mut decompressed: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = reader.read(&mut chunk).map_err(|_| FirmwareFileSystemError::DataCorrupt)?;
                        if n == 0 {
                            break;
                        }
                        decompressed.extend_from_slice(chunk.get(..n).ok_or(FirmwareFileSystemError::DataCorrupt)?);
                    }
                    return Ok(decompressed);
                }
                Err(FirmwareFileSystemError::Unsupported)
            }
        }

        impl SectionComposer for LzmaExtractorComposer {
            fn compose(&self, section: &Section) -> Result<(SectionHeader, Vec<u8>), FirmwareFileSystemError> {
                if let SectionHeader::GuidDefined(guid_header, _, _) = section.header()
                    && guid_header.section_definition_guid == fw_fs::guid::LZMA_SECTION_GUID
                {
                    let mut content = Vec::new();
                    let mut section_iter = section.sub_sections().peekable();
                    while let Some(section) = &section_iter.next() {
                        content.extend(section.serialize()?);
                        if section_iter.peek().is_some() {
                            //pad to next 4-byte aligned length, since sections start at 4-byte aligned offsets. No padding is added
                            //after the last section.
                            if content.len() % 4 != 0 {
                                let pad_length = 4 - (content.len() % 4);
                                //Per PI 1.8A volume 3 section 2.2.4, pad byte is always zero.
                                content.extend(core::iter::repeat_n(0u8, pad_length));
                            }
                        }
                    }
                    let mut compressed: Vec<u8> = Vec::new();
                    let options = LzmaOptions::with_preset(6);
                    let mut writer = LzmaWriter::new_use_header(&mut compressed, &options, Some(content.len() as u64))
                        .map_err(|_| FirmwareFileSystemError::ComposeFailed)?;
                    writer.write_all(&content).map_err(|_| FirmwareFileSystemError::ComposeFailed)?;
                    writer.finish().map_err(|_| FirmwareFileSystemError::ComposeFailed)?;

                    let mut header = section.header().clone();
                    header.set_content_size(compressed.len()).map_err(|_| FirmwareFileSystemError::InvalidHeader)?;

                    return Ok((header, compressed));
                }

                Err(FirmwareFileSystemError::Unsupported)
            }
        }

        let root = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("test_resources");
        let original_fv_bytes: Vec<u8> = fs::read(root.join("LZMATEST.Fv"))?;

        let fv_ref = VolumeRef::new(&original_fv_bytes).map_err(stringify)?;
        let mut fv: Volume =
            (&fv_ref, &LzmaExtractorComposer {} as &dyn SectionExtractor).try_into().map_err(stringify)?;

        // modify the compressed logo section of the logo file.
        let logo_file = fv.files_mut().get_mut(0).unwrap();
        let lzma_section = &mut logo_file.sections_mut()[0];
        match lzma_section.header() {
            SectionHeader::GuidDefined(header, _, _) => {
                assert_eq!(header.section_definition_guid, fw_fs::guid::LZMA_SECTION_GUID);
            }
            _ => panic!("Expected LZMA section header"),
        }

        let logo_sub_section = lzma_section.sub_sections_mut().next().unwrap();
        assert_eq!(logo_sub_section.section_type(), Some(ffs::section::Type::Raw));

        let orig_logo_data = logo_sub_section.try_content_as_slice().map_err(stringify)?.to_vec();
        logo_sub_section.set_section_data(vec![0x04u8, 0x15, 0x19, 0x80]).map_err(stringify)?;

        //serialize the modified FV; it should fail since it hasn't been composed.
        assert_eq!(fv.serialize(), Err(FirmwareFileSystemError::NotComposed));

        //compose the FV.
        fv.compose(&LzmaExtractorComposer {}).map_err(stringify)?;

        //re-serialize the FV with the modified logo file. This should succeed.
        let serialized_fv_bytes = fv.serialize().map_err(stringify)?;

        //Create a new fv_ref/volume from the serialized bytes.
        let serialized_fv_ref = VolumeRef::new(&serialized_fv_bytes).map_err(stringify)?;
        let mut serialized_fv: Volume =
            (&serialized_fv_ref, &LzmaExtractorComposer {} as &dyn SectionExtractor).try_into().map_err(stringify)?;

        // read the compressed logo section of the logo file and confirm it matches the test value.
        let logo_file = serialized_fv.files_mut().get_mut(0).unwrap();
        let lzma_section = &mut logo_file.sections_mut()[0];
        match lzma_section.header() {
            SectionHeader::GuidDefined(header, _, _) => {
                assert_eq!(header.section_definition_guid, fw_fs::guid::LZMA_SECTION_GUID);
            }
            _ => panic!("Expected LZMA section header"),
        }

        let logo_sub_section = lzma_section.sub_sections_mut().next().unwrap();
        assert_eq!(logo_sub_section.section_type(), Some(ffs::section::Type::Raw));
        assert_eq!(logo_sub_section.try_content_as_slice().map_err(stringify)?, &[0x04u8, 0x15, 0x19, 0x80]);

        // now put back the original logo.
        logo_sub_section.set_section_data(orig_logo_data).map_err(stringify)?;

        //compose the FV.
        serialized_fv.compose(&LzmaExtractorComposer {}).map_err(stringify)?;

        //re-serialize the FV with the original logo file.
        let serialized_fv_bytes = serialized_fv.serialize().map_err(stringify)?;

        //unfortunately, the lzma-rust2 encoder doesn't encode with the exact lzma parameters used to build the
        //original FV, otherwise we could just just compare the original fv bytes to the serialized fv bytes directly.
        //instead, we'll compare the contents.
        let serialized_fv_ref = VolumeRef::new(&serialized_fv_bytes).map_err(stringify)?;

        let org_files = fv_ref.files().collect::<Vec<_>>();
        let round_trip_files = serialized_fv_ref.files().collect::<Vec<_>>();

        assert_eq!(org_files.len(), round_trip_files.len());

        for (org_file, round_trip_file) in Iterator::zip(org_files.into_iter(), round_trip_files) {
            let org_file = org_file.map_err(stringify)?;
            let round_trip_file = round_trip_file.map_err(stringify)?;
            assert_eq!(org_file.name(), round_trip_file.name());
            assert_eq!(org_file.file_type_raw(), round_trip_file.file_type_raw());
            assert_eq!(org_file.attributes_raw(), round_trip_file.attributes_raw());
            //assert_eq!(org_file.size(), round_trip_file.size()); //file sizes are different due to difference in LZMA compression.

            let org_sections = org_file.sections().map_err(stringify)?;
            let round_trip_sections = round_trip_file.sections().map_err(stringify)?;
            assert_eq!(org_sections.len(), round_trip_sections.len());

            for (org_section, round_trip_section) in Iterator::zip(org_sections.iter(), round_trip_sections.iter()) {
                assert_eq!(org_section.section_type(), round_trip_section.section_type());
                if org_section.section_type() == Some(ffs::section::Type::GuidDefined) {
                    // the GUID-defined section content is LZMA compressed, but the lzma-rust2 encoder doesn't use the
                    // exact UEFI parameter set, so the content won't match because the compression parameters differ.
                    // however, the sub-sections will be produced as part of the section iterator, so those will be compared.
                    continue;
                }
                assert_eq!(
                    org_section.try_content_as_slice().map_err(stringify)?,
                    round_trip_section.try_content_as_slice().map_err(stringify)?
                );
            }
            assert_eq!(org_sections.len(), round_trip_sections.len());
        }

        Ok(())
    }

    #[test]
    fn lba_info_maps_lbas_within_their_region() {
        let block_map = vec![
            fv::BlockMapEntry { num_blocks: 2, length: 0x1000 },
            fv::BlockMapEntry { num_blocks: 3, length: 0x200 },
        ];
        let fv_bytes = Volume::new(block_map).serialize().unwrap();
        let volume = VolumeRef::new(&fv_bytes).unwrap();
        assert_eq!(volume.lba_info(1), Ok((0x1000, 0x1000, 1)));
        assert_eq!(volume.lba_info(2), Ok((0x2000, 0x200, 3)));
        assert_eq!(volume.lba_info(5), Err(FirmwareFileSystemError::InvalidParameter));
    }
}
