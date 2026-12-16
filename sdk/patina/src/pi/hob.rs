//! Hand-Off Blocks (HOB)
//!
//! Hand-Off Blocks provide a standardized method for passing information from
//! the pre-DXE phase to the DXE phase during the platform initialization process.
//!
//! HOBs describe the physical memory layout, CPU information, firmware volumes,
//! and other platform-specific data that DXE needs to continue the boot process.
//!
//! Based on the UEFI Platform Initialization Specification Volume III.
//!
//! ## Example
//! ```
//! use patina::pi::{BootMode, hob, hob::Hob};
//! use core::mem::size_of;
//!
//! // Generate HOBs to initialize a new HOB list
//! fn gen_capsule() -> hob::Capsule {
//!   let header = hob::HobHeader { r#type: hob::UEFI_CAPSULE, length: size_of::<hob::Capsule>() as u16, reserved: 0 };
//!
//!   hob::Capsule { header, base_address: 0, length: 0x12 }
//! }
//!
//! fn gen_firmware_volume2() -> hob::FirmwareVolume2 {
//!   let header = hob::HobHeader { r#type: hob::FV2, length: size_of::<hob::FirmwareVolume2>() as u16, reserved: 0 };
//!
//!   hob::FirmwareVolume2 {
//!     header,
//!     base_address: 0,
//!     length: 0x0123456789abcdef,
//!     fv_name: patina::BinaryGuid::from_string("00000001-0002-0003-0405-060708090A0B"),
//!     file_name: patina::BinaryGuid::from_string("00000001-0002-0003-0405-060708090A0B"),
//!   }
//! }
//!
//! fn gen_end_of_hoblist() -> hob::PhaseHandoffInformationTable {
//!   let header = hob::HobHeader {
//!     r#type: hob::END_OF_HOB_LIST,
//!     length: size_of::<hob::PhaseHandoffInformationTable>() as u16,
//!     reserved: 0,
//!   };
//!
//!   hob::PhaseHandoffInformationTable {
//!     header,
//!     version: 0x00010000,
//!     boot_mode: BootMode::BootWithFullConfiguration,
//!     memory_top: 0xdeadbeef,
//!     memory_bottom: 0xdeadc0de,
//!     free_memory_top: 104,
//!     free_memory_bottom: 255,
//!     end_of_hob_list: 0xdeaddeadc0dec0de,
//!   }
//! }
//!
//! // Generate some example HOBs
//! let capsule = gen_capsule();
//! let firmware_volume2 = gen_firmware_volume2();
//! let end_of_hob_list = gen_end_of_hoblist();
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{
    MemoryRange, MemoryRangeError, PageAlignedMemoryRange,
    base::{align_down, align_up},
    error::EfiError,
    pi::BootMode,
    writelncrlf,
};
use core::{
    ffi::c_void,
    fmt,
    marker::PhantomData,
    mem::{self, MaybeUninit, size_of},
    ptr, slice,
};

// if alloc is available, export the hob list module
#[cfg(any(test, feature = "alloc"))]
pub mod hob_list;

// export hob_list::HobList as HobList if alloc is available
#[cfg(any(test, feature = "alloc"))]
pub use hob_list::HobList;

// If the target is x86_64, then EfiPhysicalAddress is u64
#[cfg(target_arch = "x86_64")]
/// Type for a UEFI physical address.
pub type EfiPhysicalAddress = u64;

// If the target is aarch64, then EfiPhysicalAddress is u64
#[cfg(target_arch = "aarch64")]
/// Type for a UEFI physical address.
pub type EfiPhysicalAddress = u64;

// if the target is x86, then EfiPhysicalAddress is u32
#[cfg(target_arch = "x86")]
/// Type for a UEFI physical address.
pub type EfiPhysicalAddress = u32;

// if the target is not x86, x86_64, or aarch64, then alert the user
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("This crate only (currently) supports x86, x86_64, and aarch64 architectures");

/// HOB alignment required by the PI specification.
///
/// All HOBs must be aligned to 8 bytes with a length that is a multiple of 8.
pub const HOB_ALIGNMENT: usize = 8;

// HOB type field is a UINT16
/// Contains general state information used by the HOB producer phase. This HOB must be the first one in the HOB list.
pub const HANDOFF: u16 = 0x0001;
/// Describes all memory ranges used during the HOB producer phase that exist outside the HOB list. This HOB type
/// describes how memory is used, not the physical attributes of memory.
pub const MEMORY_ALLOCATION: u16 = 0x0002;
/// Describes the resource properties of all fixed, nonrelocatable resource ranges found on the processor host bus
/// during the HOB producer phase.
pub const RESOURCE_DESCRIPTOR: u16 = 0x0003;
/// Allows writers of executable content in the HOB producer phase to maintain and manage HOBs whose types are not
/// included in this specification. Specifically, writers of executable content in the HOB producer phase can generate
/// a GUID and name their own HOB entries using this module-specific value.
pub const GUID_EXTENSION: u16 = 0x0004;
/// Details the location of firmware volumes that contain firmware files.
pub const FV: u16 = 0x0005;
/// Describes processor information, such as address space and I/O space capabilities.
pub const CPU: u16 = 0x0006;
/// Describes pool memory allocations.
pub const MEMORY_POOL: u16 = 0x0007;
/// Details the location of a firmware volume which was extracted from a file within another firmware volume.
pub const FV2: u16 = 0x0009;
/// HOB type for load PEIM (unused).
pub const LOAD_PEIM_UNUSED: u16 = 0x000A;
/// Details the location of coalesced UEFI capsule memory pages.
pub const UEFI_CAPSULE: u16 = 0x000B;
/// Details the location of a firmware volume including authentication information, for both standalone and extracted
/// firmware volumes.
pub const FV3: u16 = 0x000C;
/// HOB type for resource descriptor v2 HOB.
pub const RESOURCE_DESCRIPTOR2: u16 = 0x000D;
/// Indicates that the contents of the HOB can be ignored.
pub const UNUSED: u16 = 0xFFFE;
/// Indicates the end of the HOB list. This HOB must be the last one in the HOB list.
pub const END_OF_HOB_LIST: u16 = 0xFFFF;

use crate::standard::efi::MemoryType;

/// Describes the format and size of the data inside the HOB. All HOBs must contain
/// this generic HOB header.
///
/// This header provides the foundation for traversing the HOB list by containing
/// the type identifier and length information. The HOB list is composed of consecutive
/// HOB structures that allows iteration from one HOB to the next until the end-of-list
/// marker is encountered.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HobHeader {
    // EFI_HOB_GENERIC_HEADER
    /// Identifies the HOB data structure type.
    /// This field specifies which HOB structure follows this header,
    /// such as memory allocation, resource descriptor, or firmware volume.
    pub r#type: u16,

    /// The length in bytes of the HOB.
    /// This includes the HOB header and all associated data. Used for
    /// traversing to the next HOB in the HOB list.
    pub length: u16,

    /// This field must always be set to zero.
    ///
    pub reserved: u32,
}

/// Memory allocation HOB header that describes allocated memory regions.
///
/// This header describes memory that has been allocated during the HOB producer phase
/// and provides information needed for the HOB consumer phase to incorporate these
/// allocations into the system memory map. The Name field identifies the purpose
/// and allows for specific handling by components that understand the allocation type.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MemoryAllocationHeader {
    // EFI_HOB_MEMORY_ALLOCATION_HEADER
    /// A GUID that defines the memory allocation region's type and purpose.
    /// This GUID identifies the specific type of memory allocation and may
    /// indicate additional data structures that follow this header. Well-known
    /// GUIDs include allocations for stack, BSP store, and module images.
    ///
    pub name: crate::BinaryGuid,

    /// The base address of memory allocated by this HOB.
    /// This is the physical address where the memory allocation begins,
    /// and it will be included in the memory map during DXE phase
    /// memory map construction.
    ///
    pub memory_base_address: EfiPhysicalAddress,

    /// The length in bytes of memory allocated by this HOB.
    /// This specifies the size of the memory region from the base address
    /// that has been allocated and should be reflected in the memory map.
    pub memory_length: u64,

    /// Defines the type of memory allocated by this HOB.
    /// The memory type follows EFI memory type definitions and determines
    /// how this memory region will be treated in the memory map,
    /// such as whether it's available for allocation or reserved.
    ///
    pub memory_type: MemoryType,

    /// This field will always be set to zero.
    ///
    pub reserved: [u8; 4],
}

/// Describes pool memory allocations.
///
/// The memory pool HOB is produced by the HOB producer phase and describes pool
/// memory allocations. The HOB consumer phase should be able to ignore these HOBs.
/// The purpose of this HOB is to allow for the HOB producer phase to have a simple
/// memory allocation mechanism within the HOB list. The size of the memory allocation
/// is stipulated by the `HobLength` field in the generic HOB header.
///
pub type MemoryPool = HobHeader;

/// Phase Handoff Information Table (PHIT) HOB.
///
/// Contains general state information used by the HOB producer phase. This HOB must
/// be the first one in the HOB list. The PHIT HOB provides essential information
/// for the transition from the HOB producer phase to the HOB consumer phase, including
/// boot mode, memory ranges, and the location of the HOB list end.
///
/// The HOB consumer phase reads the PHIT HOB during its initialization to understand
/// the system state and available resources from the HOB producer phase.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PhaseHandoffInformationTable {
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_HANDOFF`.
    ///
    pub header: HobHeader, // EFI_HOB_GENERIC_HEADER

    /// The version number pertaining to the PHIT HOB definition.
    /// This value is four bytes in length to provide an 8-byte aligned entry
    /// when it is combined with the 4-byte `BootMode`.
    ///
    pub version: u32,

    /// The system boot mode as determined during the HOB producer phase.
    /// This indicates the type of boot being performed (normal boot, S3 resume,
    /// recovery boot, etc.) and affects how the HOB consumer phase initializes the system.
    pub boot_mode: BootMode,

    /// The highest address location of memory allocated for use by the HOB producer phase.
    /// This address must be 4-KB aligned to meet page restrictions and represents
    /// the upper boundary of memory available to the HOB producer phase.
    ///
    pub memory_top: EfiPhysicalAddress,

    /// The lowest address location of memory allocated for use by the HOB producer phase.
    /// This represents the lower boundary of memory available to the HOB producer phase.
    pub memory_bottom: EfiPhysicalAddress,

    /// The highest address location of free memory currently available for allocation.
    /// This address must be 4-KB aligned to meet page restrictions and represents
    /// the upper boundary of memory that can be allocated by the HOB producer phase.
    ///
    pub free_memory_top: EfiPhysicalAddress,

    /// The lowest address location of free memory available for use by the HOB producer phase.
    ///
    pub free_memory_bottom: EfiPhysicalAddress,

    /// The end of the HOB list.
    ///
    pub end_of_hob_list: EfiPhysicalAddress,
}

/// Describes all memory ranges used during the HOB producer
/// phase that exist outside the HOB list. This HOB type
/// describes how memory is used, not the physical attributes of memory.
///
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct MemoryAllocation {
    // EFI_HOB_MEMORY_ALLOCATION
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_MEMORY_ALLOCATION`.
    ///
    pub header: HobHeader,

    /// An instance of the `EFI_HOB_MEMORY_ALLOCATION_HEADER` that describes the
    /// various attributes of the logical memory allocation.
    ///
    pub alloc_descriptor: MemoryAllocationHeader,
    // Additional data pertaining to the "Name" Guid memory
    // may go here.
    //
}

// EFI_HOB_MEMORY_ALLOCATION_STACK
/// Describes the memory stack that is produced by the HOB producer phase and upon
/// which all post-memory-installed executable content in the HOB producer phase is executing.
///
/// This HOB describes the memory stack used by the HOB producer phase and is necessary
/// for the hand-off into the HOB consumer phase to know this information so that it can
/// appropriately map this stack into its own execution environment and describe it in
/// any subsequent memory maps. The HOB consumer phase may elect to move or relocate
/// the BSP's stack to meet its own requirements.
///
pub type MemoryAllocationStack = MemoryAllocation;

// EFI_HOB_MEMORY_ALLOCATION_BSP_STORE
/// Defines the location of the boot-strap processor (BSP) `BSPStore` register overflow store.
///
/// This HOB is valid for the Itanium processor family only and describes the location
/// of the BSP's backing store pointer store register overflow area. This information
/// is needed during the transition to the HOB consumer phase for proper processor
/// state management.
///
pub type MemoryAllocationBspStore = MemoryAllocation;

/// Defines the location and entry point of the HOB consumer phase.
///
/// The HOB consumer phase reads the memory allocation module HOB during its
/// initialization. This HOB describes the memory location of the HOB consumer phase
/// and should be used by the HOB consumer phase to create the image handle for itself.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MemoryAllocationModule {
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_MEMORY_ALLOCATION`.
    ///
    pub header: HobHeader,

    /// An instance of the `EFI_HOB_MEMORY_ALLOCATION_HEADER` that describes the
    /// various attributes of the logical memory allocation. The type field will be
    /// used for subsequent inclusion in the memory map.
    ///
    pub alloc_descriptor: MemoryAllocationHeader,

    /// The GUID specifying the values of the firmware file system name
    /// that contains the HOB consumer phase component.
    ///
    pub module_name: crate::BinaryGuid,

    /// The address of the memory-mapped firmware volume
    /// that contains the HOB consumer phase firmware file.
    ///
    pub entry_point: u64, // EFI_PHYSICAL_ADDRESS
}

//
// Value of ResourceType in EFI_HOB_RESOURCE_DESCRIPTOR.
//
/// System memory that persists out of the HOB producer phase.
pub const EFI_RESOURCE_SYSTEM_MEMORY: u32 = 0x00000000;
/// Memory-mapped I/O that is programmed in the HOB producer phase.
pub const EFI_RESOURCE_MEMORY_MAPPED_IO: u32 = 0x00000001;
/// Processor I/O space.
pub const EFI_RESOURCE_IO: u32 = 0x00000002;
/// Memory-mapped firmware devices.
pub const EFI_RESOURCE_FIRMWARE_DEVICE: u32 = 0x00000003;
/// Memory that is decoded to produce I/O cycles.
pub const EFI_RESOURCE_MEMORY_MAPPED_IO_PORT: u32 = 0x00000004;
/// Reserved memory address space.
pub const EFI_RESOURCE_MEMORY_RESERVED: u32 = 0x00000005;
/// Reserved I/O address space.
pub const EFI_RESOURCE_IO_RESERVED: u32 = 0x00000006;

//
// BZ3937_EFI_RESOURCE_MEMORY_UNACCEPTED is defined for unaccepted memory.
// But this definition has not been officially in the PI spec. Base
// on the code-first we define BZ3937_EFI_RESOURCE_MEMORY_UNACCEPTED at
// MdeModulePkg/Include/Pi/PrePiHob.h and update EFI_RESOURCE_MAX_MEMORY_TYPE
// to 8. After BZ3937_EFI_RESOURCE_MEMORY_UNACCEPTED is officially published
// in PI spec, we will re-visit here.
//
// #define BZ3937_EFI_RESOURCE_MEMORY_UNACCEPTED      0x00000007
/// Maximum memory type value.
pub const EFI_RESOURCE_MAX_MEMORY_TYPE: u32 = 0x00000007;

//
// These types can be ORed together as needed.
//
// The following attributes are used to describe settings
//
/// Physical memory attribute: The memory region exists.
pub const EFI_RESOURCE_ATTRIBUTE_PRESENT: u32 = 0x00000001;
/// Physical memory attribute: The memory region has been initialized.
pub const EFI_RESOURCE_ATTRIBUTE_INITIALIZED: u32 = 0x00000002;
/// Physical memory attribute: The memory region has been tested.
pub const EFI_RESOURCE_ATTRIBUTE_TESTED: u32 = 0x00000004;
/// Physical memory protection attribute: The memory region is read protected.
pub const EFI_RESOURCE_ATTRIBUTE_READ_PROTECTED: u32 = 0x00000080;

//
// This is typically used as memory cacheability attribute today.
// NOTE: Since PI spec 1.4, please use EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTED
// as Physical write protected attribute, and EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTED
// means Memory cacheability attribute: The memory supports being programmed with
// a writeprotected cacheable attribute.
//
/// Memory cacheability attribute: The memory supports being programmed with a write-protected cacheable attribute.
pub const EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTED: u32 = 0x00000100;
/// Physical memory protection attribute: The memory region is execution protected.
pub const EFI_RESOURCE_ATTRIBUTE_EXECUTION_PROTECTED: u32 = 0x00000200;
/// Physical memory persistence attribute: This memory is configured for byte-addressable non-volatility.
pub const EFI_RESOURCE_ATTRIBUTE_PERSISTENT: u32 = 0x00800000;

//
// Physical memory relative reliability attribute. This
// memory provides higher reliability relative to other
// memory in the system. If all memory has the same
// reliability, then this bit is not used.
//
/// Physical memory relative reliability attribute: This memory provides higher reliability relative to other memory in the system.
pub const EFI_RESOURCE_ATTRIBUTE_MORE_RELIABLE: u32 = 0x02000000;

//
// The rest of the attributes are used to describe capabilities
//
/// Physical memory attribute: The memory region supports single-bit ECC.
pub const EFI_RESOURCE_ATTRIBUTE_SINGLE_BIT_ECC: u32 = 0x00000008;
/// Physical memory attribute: The memory region supports multibit ECC.
pub const EFI_RESOURCE_ATTRIBUTE_MULTIPLE_BIT_ECC: u32 = 0x00000010;
/// Physical memory attribute: The memory region supports reserved ECC.
pub const EFI_RESOURCE_ATTRIBUTE_ECC_RESERVED_1: u32 = 0x00000020;
/// Physical memory attribute: The memory region supports reserved ECC.
pub const EFI_RESOURCE_ATTRIBUTE_ECC_RESERVED_2: u32 = 0x00000040;
/// Memory cacheability attribute: The memory does not support caching.
pub const EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE: u32 = 0x00000400;
/// Memory cacheability attribute: The memory supports a write-combining attribute.
pub const EFI_RESOURCE_ATTRIBUTE_WRITE_COMBINEABLE: u32 = 0x00000800;
/// Memory cacheability attribute: The memory supports being programmed with a write-through cacheable attribute.
pub const EFI_RESOURCE_ATTRIBUTE_WRITE_THROUGH_CACHEABLE: u32 = 0x00001000;
/// Memory cacheability attribute: The memory region supports being configured as cacheable with a write-back policy.
pub const EFI_RESOURCE_ATTRIBUTE_WRITE_BACK_CACHEABLE: u32 = 0x00002000;
/// Memory physical attribute: The memory supports 16-bit I/O.
pub const EFI_RESOURCE_ATTRIBUTE_16_BIT_IO: u32 = 0x00004000;
/// Memory physical attribute: The memory supports 32-bit I/O.
pub const EFI_RESOURCE_ATTRIBUTE_32_BIT_IO: u32 = 0x00008000;
/// Memory physical attribute: The memory supports 64-bit I/O.
pub const EFI_RESOURCE_ATTRIBUTE_64_BIT_IO: u32 = 0x00010000;
/// Memory cacheability attribute: The memory region is uncacheable and exported and supports the fetch and add semaphore mechanism.
pub const EFI_RESOURCE_ATTRIBUTE_UNCACHED_EXPORTED: u32 = 0x00020000;
/// Memory capability attribute: The memory supports being protected from processor reads.
pub const EFI_RESOURCE_ATTRIBUTE_READ_PROTECTABLE: u32 = 0x00100000;

//
// This is typically used as memory cacheability attribute today.
// NOTE: Since PI spec 1.4, please use EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTABLE
// as Memory capability attribute: The memory supports being protected from processor
// writes, and EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTABLE TABLE means Memory cacheability attribute:
// The memory supports being programmed with a writeprotected cacheable attribute.
//
/// Memory cacheability attribute: The memory supports being programmed with a write-protected cacheable attribute.
pub const EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTABLE: u32 = 0x00200000;
/// Memory capability attribute: The memory supports being protected from processor execution.
pub const EFI_RESOURCE_ATTRIBUTE_EXECUTION_PROTECTABLE: u32 = 0x00400000;
/// Memory capability attribute: This memory supports byte-addressable non-volatility.
pub const EFI_RESOURCE_ATTRIBUTE_PERSISTABLE: u32 = 0x01000000;

/// Physical memory protection attribute: The memory region is write protected.
pub const EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTED: u32 = 0x00040000;
/// Memory capability attribute: The memory supports being protected from processor writes.
pub const EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTABLE: u32 = 0x00080000;

/// Mask for memory attributes.
pub const MEMORY_ATTRIBUTE_MASK: u32 = EFI_RESOURCE_ATTRIBUTE_PRESENT
    | EFI_RESOURCE_ATTRIBUTE_INITIALIZED
    | EFI_RESOURCE_ATTRIBUTE_TESTED
    | EFI_RESOURCE_ATTRIBUTE_READ_PROTECTED
    | EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTED
    | EFI_RESOURCE_ATTRIBUTE_EXECUTION_PROTECTED
    | EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTED
    | EFI_RESOURCE_ATTRIBUTE_16_BIT_IO
    | EFI_RESOURCE_ATTRIBUTE_32_BIT_IO
    | EFI_RESOURCE_ATTRIBUTE_64_BIT_IO
    | EFI_RESOURCE_ATTRIBUTE_PERSISTENT;

/// Tested memory attributes mask.
pub const TESTED_MEMORY_ATTRIBUTES: u32 =
    EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED | EFI_RESOURCE_ATTRIBUTE_TESTED;

/// Initialized memory attributes mask.
pub const INITIALIZED_MEMORY_ATTRIBUTES: u32 = EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED;

/// Present memory attributes mask.
pub const PRESENT_MEMORY_ATTRIBUTES: u32 = EFI_RESOURCE_ATTRIBUTE_PRESENT;

/// Attributes for reserved memory before it is promoted to system memory
pub const EFI_MEMORY_PRESENT: u64 = 0x0100_0000_0000_0000;
/// Memory initialized attribute flag.
pub const EFI_MEMORY_INITIALIZED: u64 = 0x0200_0000_0000_0000;
/// Memory tested attribute flag.
pub const EFI_MEMORY_TESTED: u64 = 0x0400_0000_0000_0000;

///
/// Physical memory persistence attribute.
/// The memory region supports byte-addressable non-volatility.
///
pub const EFI_MEMORY_NV: u64 = 0x0000_0000_0000_8000;
///
/// The memory region provides higher reliability relative to other memory in the system.
/// If all memory has the same reliability, then this bit is not used.
///
pub const EFI_MEMORY_MORE_RELIABLE: u64 = 0x0000_0000_0001_0000;

/// Describes the resource properties of all fixed, nonrelocatable resource ranges
/// found on the processor host bus during the HOB producer phase.
///
/// The resource descriptor HOB describes the resource properties of all fixed,
/// nonrelocatable resource ranges found on the processor host bus during the HOB
/// producer phase. This HOB type does not describe how memory is used but instead
/// describes the attributes of the physical memory present. The HOB consumer phase
/// reads all resource descriptor HOBs when it establishes the initial Global
/// Coherency Domain (GCD) map.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ResourceDescriptor {
    // EFI_HOB_RESOURCE_DESCRIPTOR
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_RESOURCE_DESCRIPTOR`.
    ///
    pub header: HobHeader,

    /// A GUID representing the owner of the resource.
    /// This GUID is used by HOB consumer phase components to correlate device
    /// ownership of a resource.
    ///
    pub owner: crate::BinaryGuid,

    /// Resource type enumeration as defined by `EFI_RESOURCE_TYPE`.
    /// Identifies whether this resource is system memory, memory-mapped I/O,
    /// I/O ports, firmware device, or other platform-specific resource types.
    pub resource_type: u32,

    /// Resource attributes as defined by `EFI_RESOURCE_ATTRIBUTE_TYPE`.
    /// Includes information about cacheability, protection attributes,
    /// persistence, reliability, and other characteristics of the resource.
    pub resource_attribute: u32,

    /// Physical start address of the resource region.
    ///
    pub physical_start: EfiPhysicalAddress,

    /// Number of bytes of the resource region.
    ///
    pub resource_length: u64,
}

impl ResourceDescriptor {
    /// Validates resource descriptor attributes.
    pub fn attributes_valid(&self) -> bool {
        (self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_READ_PROTECTED == 0
            || self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTABLE != 0)
            && (self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTED == 0
                || self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_WRITE_PROTECTABLE != 0)
            && (self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_EXECUTION_PROTECTED == 0
                || self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_EXECUTION_PROTECTABLE != 0)
            && (self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTED == 0
                || self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_READ_ONLY_PROTECTABLE != 0)
            && (self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_PERSISTENT == 0
                || self.resource_attribute & EFI_RESOURCE_ATTRIBUTE_PERSISTABLE != 0)
    }
}

/// PI Spec Status: Pending.
/// This change is checked in as a code first approach. The PI spec will be updated
/// to reflect this change in the future.
///
/// Describes the resource properties of all fixed,
/// nonrelocatable resource ranges found on the processor
/// host bus during the HOB producer phase.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ResourceDescriptorV2 {
    // EFI_HOB_RESOURCE_DESCRIPTOR
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_RESOURCE_DESCRIPTOR`.
    ///
    pub v1: ResourceDescriptor,

    /// The attributes of the resource described by this HOB.
    ///
    pub attributes: u64,
}

impl From<ResourceDescriptor> for ResourceDescriptorV2 {
    fn from(mut v1: ResourceDescriptor) -> Self {
        v1.header.r#type = RESOURCE_DESCRIPTOR2;
        ResourceDescriptorV2 { v1, attributes: 0 }
    }
}

impl TryFrom<&ResourceDescriptor> for MemoryRange {
    type Error = MemoryRangeError;

    /// Converts the `resource_length` bytes at `physical_start` that the descriptor covers.
    ///
    /// ## Errors
    ///
    /// [`MemoryRangeError::Empty`] if `resource_length` is zero; [`MemoryRangeError::Overflow`] if
    /// `physical_start + resource_length` exceeds `u64::MAX`.
    fn try_from(descriptor: &ResourceDescriptor) -> Result<Self, Self::Error> {
        MemoryRange::new(descriptor.physical_start, descriptor.resource_length)
    }
}

impl TryFrom<&ResourceDescriptor> for PageAlignedMemoryRange {
    type Error = MemoryRangeError;

    /// Converts the range the descriptor covers when it is page aligned.
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange`]'s conversion from a [`ResourceDescriptor`], and
    /// [`MemoryRangeError::InvalidAlignment`] if `physical_start` or `resource_length` is not a multiple of [`UEFI_PAGE_SIZE`](crate::UEFI_PAGE_SIZE).
    fn try_from(descriptor: &ResourceDescriptor) -> Result<Self, Self::Error> {
        MemoryRange::try_from(descriptor).and_then(Self::try_from)
    }
}

/// Allows writers of executable content in the HOB producer phase to maintain and
/// manage HOBs whose types are not included in this specification.
///
/// The GUID extension HOB allows code in the HOB producer phase to create custom HOB
/// definitions using a GUID.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct GuidHob {
    // EFI_HOB_GUID_TYPE
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_GUID_EXTENSION`.
    ///
    pub header: HobHeader,

    /// A GUID that defines the contents of this HOB.
    ///
    pub name: crate::BinaryGuid,
    // Guid specific data goes here
    //
}

/// Details the location of firmware volumes that contain firmware files.
///
/// The firmware volume HOB details the location of firmware volumes that contain
/// firmware files. It includes a base address and length. In particular, the HOB
/// consumer phase will use these HOBs to discover drivers to execute and the hand-off
/// into the HOB consumer phase will use this HOB to discover the location of the HOB
/// consumer phase firmware file. Firmware volumes described by the firmware volume
/// HOB must have a firmware volume header as described in this specification.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FirmwareVolume {
    // EFI_HOB_FIRMWARE_VOLUME
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_FV`.
    ///
    pub header: HobHeader,

    /// The physical memory-mapped base address of the firmware volume.
    ///
    pub base_address: EfiPhysicalAddress,

    /// The length in bytes of the firmware volume.
    ///
    pub length: u64,
}

/// Details the location of a firmware volume which was extracted from a file within
/// another firmware volume.
///
/// The firmware volume HOB details the location of a firmware volume that was
/// extracted prior to the HOB consumer phase from a file within a firmware volume.
/// By recording the volume and file name, the HOB consumer phase can avoid processing
/// the same file again. This HOB is created by a module that has loaded a firmware
/// volume from another file into memory.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FirmwareVolume2 {
    // EFI_HOB_FIRMWARE_VOLUME2
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_FV2`.
    ///
    pub header: HobHeader,

    /// The physical memory-mapped base address of the firmware volume.
    ///
    pub base_address: EfiPhysicalAddress,

    /// The length in bytes of the firmware volume.
    ///
    pub length: u64,

    /// The name of the firmware volume.
    ///
    pub fv_name: crate::BinaryGuid,

    /// The name of the firmware file which contained this firmware volume.
    ///
    pub file_name: crate::BinaryGuid,
}

/// Details the location of a firmware volume including authentication information,
/// for both standalone and extracted firmware volumes.
///
/// The firmware volume HOB details the location of firmware volumes that contain
/// firmware files. It includes a base address and length. In particular, the HOB
/// consumer phase will use these HOBs to discover drivers to execute and the hand-off
/// into the HOB consumer phase will use this HOB to discover the location of the HOB
/// consumer phase firmware file. The HOB consumer phase must provide appropriate
/// authentication data reflecting `AuthenticationStatus` for clients accessing the
/// corresponding firmware volumes.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FirmwareVolume3 {
    // EFI_HOB_FIRMWARE_VOLUME3
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_FV3`.
    ///
    pub header: HobHeader,

    /// The physical memory-mapped base address of the firmware volume.
    ///
    pub base_address: EfiPhysicalAddress,

    /// The length in bytes of the firmware volume.
    ///
    pub length: u64,

    /// The authentication status. See Related Definitions of
    /// `EFI_PEI_GUIDED_SECTION_EXTRACTION_PPI.ExtractSection()` for more information.
    ///
    pub authentication_status: u32,

    /// TRUE if the FV was extracted as a file within another firmware volume.
    /// FALSE otherwise.
    ///
    pub extracted_fv: crate::standard::efi::Boolean,

    /// The name GUID of the firmware volume.
    /// Valid only if `IsExtractedFv` is TRUE.
    ///
    pub fv_name: crate::BinaryGuid,

    /// The name GUID of the firmware file which contained this firmware volume.
    /// Valid only if `IsExtractedFv` is TRUE.
    ///
    pub file_name: crate::BinaryGuid,
}

/// Describes processor information, such as address space and I/O space capabilities.
///
/// The CPU HOB is produced by the processor executable content in the HOB producer
/// phase. It describes processor information, such as address space and I/O space
/// capabilities. The HOB consumer phase consumes this information to describe the
/// extent of the GCD capabilities.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Cpu {
    // EFI_HOB_CPU
    /// The HOB generic header. Header.HobType = `EFI_HOB_TYPE_CPU`.
    ///
    pub header: HobHeader,

    /// Identifies the maximum physical memory addressability of the processor.
    ///
    pub size_of_memory_space: u8,

    /// Identifies the maximum physical I/O addressability of the processor.
    ///
    pub size_of_io_space: u8,

    /// For this version of the specification, this field will always be set to zero.
    ///
    pub reserved: [u8; 6],
}

/// Details the location of coalesced UEFI capsule memory pages.
///
/// Each UEFI capsule HOB details the location of a UEFI capsule. It includes a base
/// address and length which is based upon memory blocks with a `EFI_CAPSULE_HEADER` and
/// the associated CapsuleImageSize-based payloads. These HOBs shall be created by the
/// PEI PI firmware sometime after the UEFI `UpdateCapsule` service invocation with the
/// `CAPSULE_FLAGS_POPULATE_SYSTEM_TABLE` flag set in the `EFI_CAPSULE_HEADER`.
///
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Capsule {
    // EFI_HOB_CAPSULE
    /// The HOB generic header where Header.HobType = `EFI_HOB_TYPE_UEFI_CAPSULE`.
    ///
    pub header: HobHeader,

    /// The physical memory-mapped base address of a UEFI capsule. This value is set to
    /// point to the base of the contiguous memory of the UEFI capsule.
    ///
    pub base_address: EfiPhysicalAddress,

    /// The length of the contiguous memory in bytes.
    pub length: u64,
}

/// Union of all the possible HOB Types.
///
#[derive(Clone, Debug)]
pub enum Hob<'a> {
    /// Phase handoff information table HOB.
    Handoff(&'a PhaseHandoffInformationTable),
    /// Memory allocation HOB.
    MemoryAllocation(&'a MemoryAllocation),
    /// Memory allocation module HOB.
    MemoryAllocationModule(&'a MemoryAllocationModule),
    /// Capsule HOB.
    Capsule(&'a Capsule),
    /// Resource descriptor HOB.
    ResourceDescriptor(&'a ResourceDescriptor),
    /// GUID extension HOB.
    GuidHob(&'a GuidHob, &'a [u8]),
    /// Firmware volume HOB.
    FirmwareVolume(&'a FirmwareVolume),
    /// Firmware volume v2 HOB.
    FirmwareVolume2(&'a FirmwareVolume2),
    /// Firmware volume v3 HOB.
    FirmwareVolume3(&'a FirmwareVolume3),
    /// CPU information HOB.
    Cpu(&'a Cpu),
    /// Resource descriptor v2 HOB.
    ResourceDescriptorV2(&'a ResourceDescriptorV2),
    /// Miscellaneous HOB type.
    Misc(u16),
}

/// A wrapper around a contiguous firmware HOB list.
///
/// This structure is created from a HOB list start address using [`HobListView::from_ptr`].
/// During initialization, the structure will create a borrowed view of the HOB list
/// memory that can be safely iterated over.
///
/// # Examples
///
/// ```no_run
/// use core::ffi::c_void;
/// use patina::{error::EfiError, pi::hob::HobListView};
///
/// unsafe fn iterate_firmware_hobs(pointer: *const c_void) -> Result<(), EfiError> {
///     // SAFETY: The caller guarantees a valid list that remains live and unmodified for the visit.
///     let list = unsafe { HobListView::from_ptr(pointer) }?;
///     for hob in list {
///         println!("{hob}");
///     }
///     Ok(())
/// }
/// ```
#[repr(C, align(8))]
pub struct HobListView {
    hobs: [MaybeUninit<u8>],
}

impl HobListView {
    /// Borrows a complete HOB list from its original pointer.
    ///
    /// Walks the headers with [`get_pi_hob_list_size`] to determine the byte length, including
    /// the end marker. The PHIT's end address is not used.
    ///
    /// # Errors
    ///
    /// Returns [`EfiError::InvalidParameter`] for the following reasons:
    ///
    /// - The provided pointer is NULL or not aligned to [`HOB_ALIGNMENT`].
    /// - Any HOB declares a length that is not a multiple of [`HOB_ALIGNMENT`].
    /// - Any HOB declares a length that is smaller than the structure for its type.
    /// - The HOB list does not start with a [`HANDOFF`] HOB.
    ///
    /// # Safety
    ///
    /// The [`hob_list`] pointer must point to a complete, valid HOB list. The memory must live for the duration of
    /// the borrow.
    ///
    pub unsafe fn from_ptr<'a>(hob_list: *const c_void) -> Result<&'a Self, EfiError> {
        // SAFETY: The caller guarantees the complete list is readable through its end marker.
        let length = unsafe { get_pi_hob_list_size(hob_list) }.ok_or(EfiError::InvalidParameter)?;
        let view = ptr::slice_from_raw_parts(hob_list.cast::<MaybeUninit<u8>>(), length) as *const Self;
        // SAFETY: Layout was checked, and the caller guarantees a valid immutable list for the borrow.
        let view = unsafe { &*view };
        if !matches!(view.iter().next(), Some(Hob::Handoff(_))) {
            return Err(EfiError::InvalidParameter);
        }
        Ok(view)
    }

    /// Exclusively borrows a complete HOB list from its original pointer.
    ///
    /// See [`HobListView::from_ptr`] for details on the safety requirements and error conditions.
    ///
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub unsafe fn from_ptr_mut<'a>(hob_list: *mut c_void) -> Result<&'a mut Self, EfiError> {
        // SAFETY: The caller guarantees a valid list that remains unmodified during validation.
        let length = unsafe { Self::from_ptr(hob_list) }?.size();
        let view = ptr::slice_from_raw_parts_mut(hob_list.cast::<MaybeUninit<u8>>(), length) as *mut Self;
        // SAFETY: Layout was checked, and the caller guarantees exclusive access to a valid list.
        Ok(unsafe { &mut *view })
    }

    /// Returns a pointer for the hob list memory.
    pub fn as_ptr(&self) -> *const c_void {
        ptr::from_ref(self).cast()
    }

    /// Returns the byte length of the list, including its end marker.
    pub fn size(&self) -> usize {
        self.hobs.len()
    }

    /// Iterates over the HOBs, stopping before the end marker.
    pub fn iter(&self) -> HobIter<'_> {
        HobIter { hob_ptr: self.as_ptr().cast(), _a: PhantomData }
    }

    /// Finds the first memory allocation module HOB matching both names.
    ///
    /// A module is identified by two GUIDs: `allocation_name` is the allocation descriptor's name,
    /// which says which producer reserved the pages, and `module_name` identifies the image occupying
    /// them. Both must match, because the same image is described by different allocation names
    /// depending on who allocated it.
    ///
    /// Returns `None` when no HOB matches both names.
    pub fn find_memory_allocation_module(
        &self,
        allocation_name: crate::BinaryGuid,
        module_name: crate::BinaryGuid,
    ) -> Option<&MemoryAllocationModule> {
        for current_hob in self {
            if let Hob::MemoryAllocationModule(module) = current_hob
                && module.alloc_descriptor.name == allocation_name
                && module.module_name == module_name
            {
                return Some(module);
            }
        }

        None
    }

    /// Finds the first GUID HOB matching `target_guid` and returns its data slice.
    ///
    /// Returns `None` if no matching HOB is found.
    pub fn find_guid_hob_data(&self, target_guid: crate::BinaryGuid) -> Option<&[u8]> {
        for current_hob in self {
            if let Hob::GuidHob(guid_hob, data) = current_hob
                && guid_hob.name == target_guid
            {
                return Some(data);
            }
        }

        None
    }

    /// Returns the first matching GUID HOB's payload with exclusive access.
    #[cfg(any(test, feature = "core"))]
    #[doc(hidden)]
    pub fn find_guid_hob_data_mut(&mut self, target_guid: crate::BinaryGuid) -> Option<&mut [u8]> {
        let (offset, length) = {
            let data = self.find_guid_hob_data(target_guid)?;
            (data.as_ptr().addr() - self.as_ptr().addr(), data.len())
        };
        // SAFETY: The lookup found initialized payload bytes within this valid list. The exclusive
        // view borrow permits mutation, and the lookup's shared borrow has ended.
        Some(unsafe { slice::from_raw_parts_mut(ptr::from_mut(self).cast::<u8>().add(offset), length) })
    }
}

impl<'a> IntoIterator for &'a HobListView {
    type Item = Hob<'a>;
    type IntoIter = HobIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Trait for Hand-Off Block types.
pub trait HobTrait {
    /// Returns the size of the HOB.
    fn size(&self) -> usize;
    /// Returns a pointer to the HOB data.
    fn as_ptr<T>(&self) -> *const T;
}

// HOB Trait implementation.
impl HobTrait for Hob<'_> {
    /// Returns the size of the HOB.
    fn size(&self) -> usize {
        match self {
            Hob::Handoff(_) => size_of::<PhaseHandoffInformationTable>(),
            Hob::MemoryAllocation(_) => size_of::<MemoryAllocation>(),
            Hob::MemoryAllocationModule(_) => size_of::<MemoryAllocationModule>(),
            Hob::Capsule(_) => size_of::<Capsule>(),
            Hob::ResourceDescriptor(_) => size_of::<ResourceDescriptor>(),
            Hob::GuidHob(hob, _) => hob.header.length as usize,
            Hob::FirmwareVolume(_) => size_of::<FirmwareVolume>(),
            Hob::FirmwareVolume2(_) => size_of::<FirmwareVolume2>(),
            Hob::FirmwareVolume3(_) => size_of::<FirmwareVolume3>(),
            Hob::Cpu(_) => size_of::<Cpu>(),
            Hob::ResourceDescriptorV2(_) => size_of::<ResourceDescriptorV2>(),
            Hob::Misc(_) => size_of::<u16>(),
        }
    }

    /// Returns a pointer to the HOB.
    fn as_ptr<T>(&self) -> *const T {
        match self {
            Hob::Handoff(hob) => core::ptr::from_ref::<PhaseHandoffInformationTable>(*hob).cast(),
            Hob::MemoryAllocation(hob) => core::ptr::from_ref::<MemoryAllocation>(*hob).cast(),
            Hob::MemoryAllocationModule(hob) => core::ptr::from_ref::<MemoryAllocationModule>(*hob).cast(),
            Hob::Capsule(hob) => core::ptr::from_ref::<Capsule>(*hob).cast(),
            Hob::ResourceDescriptor(hob) => core::ptr::from_ref::<ResourceDescriptor>(*hob).cast(),
            Hob::GuidHob(hob, _) => core::ptr::from_ref::<GuidHob>(*hob).cast(),
            Hob::FirmwareVolume(hob) => core::ptr::from_ref::<FirmwareVolume>(*hob).cast(),
            Hob::FirmwareVolume2(hob) => core::ptr::from_ref::<FirmwareVolume2>(*hob).cast(),
            Hob::FirmwareVolume3(hob) => core::ptr::from_ref::<FirmwareVolume3>(*hob).cast(),
            Hob::Cpu(hob) => core::ptr::from_ref::<Cpu>(*hob).cast(),
            Hob::ResourceDescriptorV2(hob) => core::ptr::from_ref::<ResourceDescriptorV2>(*hob).cast(),
            Hob::Misc(hob) => (*hob as *const u16).cast(),
        }
    }
}

/// Calculates the total size of a HOB list in bytes.
///
/// This function iterates through the HOB list starting from the given pointer,
/// summing up the lengths of each HOB until it reaches the end of the list.
///
/// # Arguments
///
/// * `hob_list` - A pointer to the start of the HOB list as a C structure.
///
/// # Returns
///
/// The total size of the HOB list in bytes, or `None` if the pointer or the hob list are invalid.
///
/// # Safety
///
/// This function is unsafe because it uses a raw pointer to traverse memory and read data. The caller
/// must ensure that the pointer is valid and points to a properly formatted HOB list.
///
/// # Example
///
/// ```no_run
/// use patina::pi::hob::get_pi_hob_list_size;
/// use core::ffi::c_void;
///
/// // Assuming `hob_list` is a valid pointer to a HOB list
/// # let some_val = 0;
/// # let hob_list = &some_val as *const _ as *const c_void;
/// let hob_list_ptr: *const c_void = hob_list;
/// let size = unsafe { get_pi_hob_list_size(hob_list_ptr) }.expect("HOB list must have a valid size");
/// println!("HOB list size: {}", size);
/// ```
pub unsafe fn get_pi_hob_list_size(hob_list: *const c_void) -> Option<usize> {
    if hob_list.is_null() || !(hob_list as usize).is_multiple_of(HOB_ALIGNMENT) {
        return None;
    }

    let mut hob_header: *const HobHeader = hob_list.cast::<HobHeader>();
    let mut hob_list_len: usize = 0;

    loop {
        // SAFETY: The caller must ensure that `hob_list` is a valid pointer to a properly formatted HOB list.
        let current_header = unsafe { hob_header.as_ref().expect("Could not get hob list len") };
        let length = usize::from(current_header.length);
        if length < min_hob_length(current_header.r#type) || !length.is_multiple_of(HOB_ALIGNMENT) {
            return None;
        }

        hob_list_len = hob_list_len.checked_add(length)?;
        if current_header.r#type == END_OF_HOB_LIST {
            break;
        }

        // SAFETY: The caller guarantees that the next HOB is in the same valid list.
        hob_header = unsafe { hob_header.byte_add(length) };
    }

    Some(hob_list_len)
}

/// Returns the smallest `length` a HOB of `hob_type` may declare.
///
/// This is the size of the structure [`HobIter`] materializes for the type. A HOB that declares less would have its
/// typed reference extend past the HOB (and possibly past the end of the list), so such lists are rejected when they
/// are walked.
fn min_hob_length(hob_type: u16) -> usize {
    match hob_type {
        HANDOFF => size_of::<PhaseHandoffInformationTable>(),
        MEMORY_ALLOCATION => size_of::<MemoryAllocation>(),
        RESOURCE_DESCRIPTOR => size_of::<ResourceDescriptor>(),
        GUID_EXTENSION => size_of::<GuidHob>(),
        FV => size_of::<FirmwareVolume>(),
        FV2 => size_of::<FirmwareVolume2>(),
        FV3 => size_of::<FirmwareVolume3>(),
        CPU => size_of::<Cpu>(),
        UEFI_CAPSULE => size_of::<Capsule>(),
        RESOURCE_DESCRIPTOR2 => size_of::<ResourceDescriptorV2>(),
        _ => size_of::<HobHeader>(),
    }
}

/// Calculates the total size of a HOB list in bytes from its Phase Handoff Information Table (PHIT) HOB.
///
/// Unlike [`get_pi_hob_list_size`], this does not walk the HOB list. The size is derived from the
/// `end_of_hob_list` field, which holds the address of the end-of-list HOB. The end-of-list HOB is a bare
/// [`HobHeader`] per the PI Specification, so the size is `end_of_hob_list - &phit + size_of::<HobHeader>()`.
///
/// `phit` must reference the PHIT HOB in place at the start of the HOB list, not a copy of it. Otherwise
/// the returned size does not describe the HOB list. No memory beyond `phit` is accessed.
pub fn get_pi_hob_list_size_from_phit(phit: &PhaseHandoffInformationTable) -> Option<usize> {
    if phit.header.r#type != HANDOFF {
        return None;
    }

    let start = core::ptr::from_ref(phit).addr() as u64;
    let size = phit.end_of_hob_list.checked_sub(start)?.checked_add(size_of::<HobHeader>() as u64)?;
    usize::try_from(size).ok()
}

impl Hob<'_> {
    /// Returns the HOB header for this Hand-Off Block
    pub fn header(&self) -> HobHeader {
        match self {
            Hob::Handoff(hob) => hob.header,
            Hob::MemoryAllocation(hob) => hob.header,
            Hob::MemoryAllocationModule(hob) => hob.header,
            Hob::Capsule(hob) => hob.header,
            Hob::ResourceDescriptor(hob) => hob.header,
            Hob::GuidHob(hob, _) => hob.header,
            Hob::FirmwareVolume(hob) => hob.header,
            Hob::FirmwareVolume2(hob) => hob.header,
            Hob::FirmwareVolume3(hob) => hob.header,
            Hob::Cpu(hob) => hob.header,
            Hob::ResourceDescriptorV2(hob) => hob.v1.header,
            Hob::Misc(hob_type) => {
                HobHeader { r#type: *hob_type, length: mem::size_of::<HobHeader>() as u16, reserved: 0 }
            }
        }
    }
}

/// Formats a human-readable, multi-line description of the HOB.
///
/// Each line is terminated with `\r\n`.
impl fmt::Display for Hob<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Hob::Handoff(hob) => {
                writelncrlf!(f, "PHASE HANDOFF INFORMATION TABLE (PHIT) HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.header.length)?;
                writelncrlf!(f, "  Version: 0x{:x}", hob.version)?;
                writelncrlf!(f, "  Boot Mode: {}", hob.boot_mode)?;
                writelncrlf!(f, "  Memory Bottom: 0x{:x}", align_up(hob.memory_bottom, 0x1000).unwrap_or(0))?;
                writelncrlf!(f, "  Memory Top: 0x{:x}", align_down(hob.memory_top, 0x1000).unwrap_or(0))?;
                writelncrlf!(f, "  Free Memory Bottom: 0x{:x}", align_up(hob.free_memory_bottom, 0x1000).unwrap_or(0))?;
                writelncrlf!(f, "  Free Memory Top: 0x{:x}", align_down(hob.free_memory_top, 0x1000).unwrap_or(0))?;
                writelncrlf!(f, "  End of HOB List: 0x{:x}", hob.end_of_hob_list)
            }
            Hob::MemoryAllocation(hob) => {
                writelncrlf!(f, "MEMORY ALLOCATION HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.header.length)?;
                writelncrlf!(f, "  Memory Base Address: 0x{:x}", hob.alloc_descriptor.memory_base_address)?;
                writelncrlf!(f, "  Memory Length: 0x{:x}", hob.alloc_descriptor.memory_length)?;
                writelncrlf!(f, "  Memory Type: {:?}", hob.alloc_descriptor.memory_type)
            }
            Hob::MemoryAllocationModule(hob) => {
                writelncrlf!(f, "MEMORY ALLOCATION MODULE HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.header.length)?;
                writelncrlf!(f, "  Memory Base Address: 0x{:x}", hob.alloc_descriptor.memory_base_address)?;
                writelncrlf!(f, "  Memory Length: 0x{:x}", hob.alloc_descriptor.memory_length)?;
                writelncrlf!(f, "  Memory Type: {:?}", hob.alloc_descriptor.memory_type)?;
                writelncrlf!(f, "  Module Name: {}", hob.module_name)?;
                writelncrlf!(f, "  Entry Point: 0x{:x}", hob.entry_point)
            }
            Hob::ResourceDescriptor(hob) => {
                writelncrlf!(f, "RESOURCE DESCRIPTOR HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.header.length)?;
                writelncrlf!(f, "  Resource Type: 0x{:x}", hob.resource_type)?;
                writelncrlf!(f, "  Resource Attribute Type: 0x{:x}", hob.resource_attribute)?;
                writelncrlf!(f, "  Resource Start Address: 0x{:x}", hob.physical_start)?;
                writelncrlf!(f, "  Resource Length: 0x{:x}", hob.resource_length)
            }
            Hob::GuidHob(hob, _data) => {
                writelncrlf!(f, "GUID HOB")?;
                writelncrlf!(f, "  Type: {:#x}", hob.header.r#type)?;
                writelncrlf!(f, "  Length: {:#x}", hob.header.length)?;
                writelncrlf!(f, "  GUID: {}", hob.name)
            }
            Hob::FirmwareVolume(hob) => {
                writelncrlf!(f, "FIRMWARE VOLUME (FV) HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.header.length)?;
                writelncrlf!(f, "  Base Address: 0x{:x}", hob.base_address)?;
                writelncrlf!(f, "  Length: 0x{:x}", hob.length)
            }
            Hob::FirmwareVolume2(hob) => {
                writelncrlf!(f, "FIRMWARE VOLUME 2 (FV2) HOB")?;
                writelncrlf!(f, "  Base Address: 0x{:x}", hob.base_address)?;
                writelncrlf!(f, "  Length: 0x{:x}", hob.length)
            }
            Hob::FirmwareVolume3(hob) => {
                writelncrlf!(f, "FIRMWARE VOLUME 3 (FV3) HOB")?;
                writelncrlf!(f, "  Base Address: 0x{:x}", hob.base_address)?;
                writelncrlf!(f, "  Length: 0x{:x}", hob.length)
            }
            Hob::Cpu(hob) => {
                writelncrlf!(f, "CPU HOB")?;
                writelncrlf!(f, "  Memory Space Size: 0x{:x}", hob.size_of_memory_space)?;
                writelncrlf!(f, "  IO Space Size: 0x{:x}", hob.size_of_io_space)
            }
            Hob::Capsule(hob) => {
                writelncrlf!(f, "CAPSULE HOB")?;
                writelncrlf!(f, "  Base Address: 0x{:x}", hob.base_address)?;
                writelncrlf!(f, "  Length: 0x{:x}", hob.length)
            }
            Hob::ResourceDescriptorV2(hob) => {
                writelncrlf!(f, "RESOURCE DESCRIPTOR 2 HOB")?;
                writelncrlf!(f, "  HOB Length: 0x{:x}", hob.v1.header.length)?;
                writelncrlf!(f, "  Resource Type: 0x{:x}", hob.v1.resource_type)?;
                writelncrlf!(f, "  Resource Attribute Type: 0x{:x}", hob.v1.resource_attribute)?;
                writelncrlf!(f, "  Resource Start Address: 0x{:x}", hob.v1.physical_start)?;
                writelncrlf!(f, "  Resource Length: 0x{:x}", hob.v1.resource_length)?;
                writelncrlf!(f, "  Attributes: 0x{:x}", hob.attributes)
            }
            Hob::Misc(hob_type) => {
                writelncrlf!(f, "MISC HOB")?;
                writelncrlf!(f, "  Type: {:#x}", hob_type)
            }
        }
    }
}

/// A HOB iterator.
///
/// Constructed from [`HobListView`].
#[derive(Clone)]
pub struct HobIter<'a> {
    hob_ptr: *const HobHeader,
    _a: PhantomData<&'a ()>,
}

impl<'a> Iterator for HobIter<'a> {
    type Item = Hob<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        const NOT_NULL: &str = "Ptr should not be NULL";
        // SAFETY: hob_ptr points to valid HOB data. The iterator maintains the pointer through the HOB chain.
        let hob_header = unsafe { *(self.hob_ptr) };
        // SAFETY: HOB type determines the specific HOB structure. Each cast is to the appropriate type based
        // on the HOB header type field. as_ref() converts to a reference with the iterator's lifetime.
        let hob = unsafe {
            match hob_header.r#type {
                HANDOFF => Hob::Handoff(self.hob_ptr.cast::<PhaseHandoffInformationTable>().as_ref().expect(NOT_NULL)),
                MEMORY_ALLOCATION if hob_header.length as usize == mem::size_of::<MemoryAllocationModule>() => {
                    Hob::MemoryAllocationModule(self.hob_ptr.cast::<MemoryAllocationModule>().as_ref().expect(NOT_NULL))
                }
                MEMORY_ALLOCATION => {
                    Hob::MemoryAllocation(self.hob_ptr.cast::<MemoryAllocation>().as_ref().expect(NOT_NULL))
                }
                RESOURCE_DESCRIPTOR => {
                    Hob::ResourceDescriptor(self.hob_ptr.cast::<ResourceDescriptor>().as_ref().expect(NOT_NULL))
                }
                GUID_EXTENSION => {
                    let hob = self.hob_ptr.cast::<GuidHob>().as_ref().expect(NOT_NULL);
                    let data_ptr = self.hob_ptr.byte_add(mem::size_of::<GuidHob>()).cast::<u8>();
                    // A well-formed GUID extension HOB length that covers at least `GuidHob` header.
                    debug_assert!(
                        hob.header.length as usize >= mem::size_of::<GuidHob>(),
                        "GUID extension HOB length {} is smaller than the GuidHob header size {}",
                        hob.header.length,
                        mem::size_of::<GuidHob>()
                    );
                    let data_len = (hob.header.length as usize).saturating_sub(mem::size_of::<GuidHob>());
                    Hob::GuidHob(hob, slice::from_raw_parts(data_ptr, data_len))
                }
                FV => Hob::FirmwareVolume(self.hob_ptr.cast::<FirmwareVolume>().as_ref().expect(NOT_NULL)),
                FV2 => Hob::FirmwareVolume2(self.hob_ptr.cast::<FirmwareVolume2>().as_ref().expect(NOT_NULL)),
                FV3 => Hob::FirmwareVolume3(self.hob_ptr.cast::<FirmwareVolume3>().as_ref().expect(NOT_NULL)),
                CPU => Hob::Cpu(self.hob_ptr.cast::<Cpu>().as_ref().expect(NOT_NULL)),
                UEFI_CAPSULE => Hob::Capsule(self.hob_ptr.cast::<Capsule>().as_ref().expect(NOT_NULL)),
                RESOURCE_DESCRIPTOR2 => {
                    Hob::ResourceDescriptorV2(self.hob_ptr.cast::<ResourceDescriptorV2>().as_ref().expect(NOT_NULL))
                }
                END_OF_HOB_LIST => return None,
                hob_type => Hob::Misc(hob_type),
            }
        };
        // SAFETY: The view's invariants require that each length advances within the same valid list.
        self.hob_ptr = unsafe { self.hob_ptr.byte_add(hob_header.length as usize) };
        Some(hob)
    }
}

// Well-known GUID Extension HOB type definitions

/// Memory Type Information GUID Extension Hob GUID.
pub const MEMORY_TYPE_INFO_HOB_GUID: crate::BinaryGuid =
    crate::BinaryGuid::from_string("4C19049F-4137-4DD3-9C10-8B97A83FFDFA");

/// Memory Type Information GUID Extension Hob structure definition.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct EFiMemoryTypeInformation {
    /// Type of memory being described.
    pub memory_type: crate::standard::efi::MemoryType,
    /// Number of pages in this allocation.
    pub number_of_pages: u32,
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::error::EfiError;
    use crate::{
        MemoryRange, MemoryRangeError, PageAlignedMemoryRange,
        pi::{
            BootMode, hob,
            hob::{
                Capsule, Cpu, FirmwareVolume, MemoryAllocation, PhaseHandoffInformationTable, ResourceDescriptor,
                get_pi_hob_list_size, get_pi_hob_list_size_from_phit,
            },
        },
    };

    use core::{mem::size_of, slice::from_raw_parts};

    use std::vec::Vec;
    use zerocopy::IntoBytes;

    // Generate a test firmware volume hob
    // # Returns
    // A FirmwareVolume hob
    pub(crate) fn gen_firmware_volume() -> hob::FirmwareVolume {
        let header = hob::HobHeader { r#type: hob::FV, length: size_of::<hob::FirmwareVolume>() as u16, reserved: 0 };

        hob::FirmwareVolume { header, base_address: 0, length: 0x0123456789abcdef }
    }

    // Generate a test firmware volume 2 hob
    // # Returns
    // A FirmwareVolume2 hob
    pub(crate) fn gen_firmware_volume2() -> hob::FirmwareVolume2 {
        let header = hob::HobHeader { r#type: hob::FV2, length: size_of::<hob::FirmwareVolume2>() as u16, reserved: 0 };

        hob::FirmwareVolume2 {
            header,
            base_address: 0,
            length: 0x0123456789abcdef,
            fv_name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            file_name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
        }
    }

    // Generate a test firmware volume 3 hob
    // # Returns
    // A FirmwareVolume3 hob
    pub(crate) fn gen_firmware_volume3() -> hob::FirmwareVolume3 {
        let header = hob::HobHeader { r#type: hob::FV3, length: size_of::<hob::FirmwareVolume3>() as u16, reserved: 0 };

        hob::FirmwareVolume3 {
            header,
            base_address: 0,
            length: 0x0123456789abcdef,
            authentication_status: 0,
            extracted_fv: false.into(),
            fv_name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            file_name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
        }
    }

    // Generate a test resource descriptor hob
    // # Returns
    // A ResourceDescriptor hob
    pub(crate) fn gen_resource_descriptor() -> hob::ResourceDescriptor {
        let header = hob::HobHeader {
            r#type: hob::RESOURCE_DESCRIPTOR,
            length: size_of::<hob::ResourceDescriptor>() as u16,
            reserved: 0,
        };

        hob::ResourceDescriptor {
            header,
            owner: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            resource_type: hob::EFI_RESOURCE_SYSTEM_MEMORY,
            resource_attribute: hob::EFI_RESOURCE_ATTRIBUTE_PRESENT,
            physical_start: 0,
            resource_length: 0x0123456789abcdef,
        }
    }

    // Generate a test resource descriptor hob
    // # Returns
    // A ResourceDescriptor hob
    pub(crate) fn gen_resource_descriptor_v2() -> hob::ResourceDescriptorV2 {
        let mut v1 = gen_resource_descriptor();
        v1.header.r#type = hob::RESOURCE_DESCRIPTOR2;
        v1.header.length = size_of::<hob::ResourceDescriptorV2>() as u16;

        hob::ResourceDescriptorV2 { v1, attributes: 8 }
    }

    // Generate a test phase handoff information table hob
    // # Returns
    // A MemoryAllocation hob
    pub(crate) fn gen_memory_allocation() -> hob::MemoryAllocation {
        let header = hob::HobHeader {
            r#type: hob::MEMORY_ALLOCATION,
            length: size_of::<hob::MemoryAllocation>() as u16,
            reserved: 0,
        };

        let alloc_descriptor = hob::MemoryAllocationHeader {
            name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            memory_base_address: 0,
            memory_length: 0x0123456789abcdef,
            memory_type: 0,
            reserved: [0; 4],
        };

        hob::MemoryAllocation { header, alloc_descriptor }
    }

    pub(crate) fn gen_memory_allocation_module() -> hob::MemoryAllocationModule {
        let header = hob::HobHeader {
            r#type: hob::MEMORY_ALLOCATION,
            length: size_of::<hob::MemoryAllocationModule>() as u16,
            reserved: 0,
        };

        let alloc_descriptor = hob::MemoryAllocationHeader {
            name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            memory_base_address: 0,
            memory_length: 0x0123456789abcdef,
            memory_type: 0,
            reserved: [0; 4],
        };

        hob::MemoryAllocationModule {
            header,
            alloc_descriptor,
            module_name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
            entry_point: 0,
        }
    }

    pub(crate) fn gen_capsule() -> hob::Capsule {
        let header =
            hob::HobHeader { r#type: hob::UEFI_CAPSULE, length: size_of::<hob::Capsule>() as u16, reserved: 0 };

        hob::Capsule { header, base_address: 0, length: 0x12 }
    }

    /// Generates a test GUID HOB in a contiguous heap buffer.
    ///
    /// A GUID HOB is laid out as [`GuidHob` header | data bytes] contiguously in memory. The header's
    /// `length` field covers both the struct and the trailing data. This function replicates that layout
    /// so `HobTrait::as_ptr()` + `size()` correctly spans the entire HOB.
    ///
    /// Use `guid_hob_refs()` to extract typed references from the returned buffer.
    pub(crate) fn gen_guid_hob() -> Vec<u64> {
        let data: &[u8] = &[1_u8, 2, 3, 4, 5, 6, 7, 8];
        let hob = hob::GuidHob {
            header: hob::HobHeader {
                r#type: hob::GUID_EXTENSION,
                length: (size_of::<hob::GuidHob>() + data.len()) as u16,
                reserved: 0,
            },
            name: crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]),
        };

        // Build a contiguous buffer: [GuidHob struct bytes | data bytes]
        let mut buf = vec![0u64; (size_of::<hob::GuidHob>() + data.len()).div_ceil(size_of::<u64>())];
        // SAFETY: Test code - serializing the GuidHob struct into raw bytes for contiguous layout.
        let hob_bytes = unsafe { from_raw_parts((&raw const hob).cast::<u8>(), size_of::<hob::GuidHob>()) };
        let bytes = buf.as_mut_bytes();
        bytes[..hob_bytes.len()].copy_from_slice(hob_bytes);
        bytes[hob_bytes.len()..].copy_from_slice(data);
        buf
    }

    /// Extracts a `(&GuidHob, &[u8])` reference pair from a contiguous GUID HOB buffer.
    ///
    /// # Safety
    ///
    /// The buffer must have been produced by `gen_guid_hob()` and must outlive the returned references.
    pub(crate) fn guid_hob_refs(buf: &[u64]) -> (&hob::GuidHob, &[u8]) {
        let buf = buf.as_bytes();
        assert!(buf.len() >= size_of::<hob::GuidHob>(), "Buffer too small for GuidHob");
        // SAFETY: Test code - the buffer was constructed by gen_guid_hob(), so the buffer layout matches.
        let guid_hob = unsafe { &*buf.as_ptr().cast::<hob::GuidHob>() };
        let data = &buf[size_of::<hob::GuidHob>()..];
        (guid_hob, data)
    }

    pub(crate) fn gen_phase_handoff_information_table() -> hob::PhaseHandoffInformationTable {
        let header = hob::HobHeader {
            r#type: hob::HANDOFF,
            length: size_of::<hob::PhaseHandoffInformationTable>() as u16,
            reserved: 0,
        };

        hob::PhaseHandoffInformationTable {
            header,
            version: 0x00010000,
            boot_mode: BootMode::BootWithFullConfiguration,
            memory_top: 0xdeadbeef,
            memory_bottom: 0xdeadc0de,
            free_memory_top: 104,
            free_memory_bottom: 255,
            end_of_hob_list: 0xdeaddeadc0dec0de,
        }
    }

    // Generate a test end of hoblist hob
    // # Returns
    // A PhaseHandoffInformationTable hob
    pub(crate) fn gen_end_of_hoblist() -> hob::PhaseHandoffInformationTable {
        let header = hob::HobHeader {
            r#type: hob::END_OF_HOB_LIST,
            length: size_of::<hob::PhaseHandoffInformationTable>() as u16,
            reserved: 0,
        };

        hob::PhaseHandoffInformationTable {
            header,
            version: 0x00010000,
            boot_mode: BootMode::BootWithFullConfiguration,
            memory_top: 0xdeadbeef,
            memory_bottom: 0xdeadc0de,
            free_memory_top: 104,
            free_memory_bottom: 255,
            end_of_hob_list: 0xdeaddeadc0dec0de,
        }
    }

    pub(crate) fn gen_cpu() -> hob::Cpu {
        let header = hob::HobHeader { r#type: hob::CPU, length: size_of::<hob::Cpu>() as u16, reserved: 0 };

        hob::Cpu { header, size_of_memory_space: 0, size_of_io_space: 0, reserved: [0; 6] }
    }

    #[test]
    fn test_hob_display_handoff() {
        let phit = gen_phase_handoff_information_table();
        let expected = format!(
            "PHASE HANDOFF INFORMATION TABLE (PHIT) HOB\r\n  HOB Length: 0x{:x}\r\n  Version: 0x10000\r\n  \
             Boot Mode: {}\r\n  Memory Bottom: 0xdeadd000\r\n  Memory Top: 0xdeadb000\r\n  \
             Free Memory Bottom: 0x1000\r\n  Free Memory Top: 0x0\r\n  End of HOB List: 0xdeaddeadc0dec0de\r\n",
            size_of::<PhaseHandoffInformationTable>(),
            BootMode::BootWithFullConfiguration,
        );
        assert_eq!(format!("{}", hob::Hob::Handoff(&phit)), expected);
    }

    #[test]
    fn test_hob_display_memory_allocation() {
        let alloc = gen_memory_allocation();
        let expected = format!(
            "MEMORY ALLOCATION HOB\r\n  HOB Length: 0x{:x}\r\n  Memory Base Address: 0x0\r\n  \
             Memory Length: 0x123456789abcdef\r\n  Memory Type: 0\r\n",
            size_of::<MemoryAllocation>(),
        );
        assert_eq!(format!("{}", hob::Hob::MemoryAllocation(&alloc)), expected);
    }

    #[test]
    fn test_hob_display_memory_allocation_module() {
        let module = gen_memory_allocation_module();
        let expected = format!(
            "MEMORY ALLOCATION MODULE HOB\r\n  HOB Length: 0x{:x}\r\n  Memory Base Address: 0x0\r\n  \
             Memory Length: 0x123456789abcdef\r\n  Memory Type: 0\r\n  \
             Module Name: 00000001-0002-0003-0405-060708090A0B\r\n  Entry Point: 0x0\r\n",
            size_of::<hob::MemoryAllocationModule>(),
        );
        assert_eq!(format!("{}", hob::Hob::MemoryAllocationModule(&module)), expected);
    }

    #[test]
    fn test_hob_display_resource_descriptors() {
        let v1 = gen_resource_descriptor();
        let expected_v1 = format!(
            "RESOURCE DESCRIPTOR HOB\r\n  HOB Length: 0x{:x}\r\n  Resource Type: 0x0\r\n  \
             Resource Attribute Type: 0x1\r\n  Resource Start Address: 0x0\r\n  \
             Resource Length: 0x123456789abcdef\r\n",
            size_of::<ResourceDescriptor>(),
        );
        assert_eq!(format!("{}", hob::Hob::ResourceDescriptor(&v1)), expected_v1);

        let v2 = gen_resource_descriptor_v2();
        let expected_v2 = format!(
            "RESOURCE DESCRIPTOR 2 HOB\r\n  HOB Length: 0x{:x}\r\n  Resource Type: 0x0\r\n  \
             Resource Attribute Type: 0x1\r\n  Resource Start Address: 0x0\r\n  \
             Resource Length: 0x123456789abcdef\r\n  Attributes: 0x8\r\n",
            size_of::<hob::ResourceDescriptorV2>(),
        );
        assert_eq!(format!("{}", hob::Hob::ResourceDescriptorV2(&v2)), expected_v2);
    }

    #[test]
    fn test_resource_descriptor_try_into_memory_range() {
        let desc = |physical_start, resource_length| ResourceDescriptor {
            physical_start,
            resource_length,
            ..gen_resource_descriptor()
        };

        let range = MemoryRange::try_from(&desc(0x10000, 0x5000)).unwrap();
        assert_eq!((range.base(), range.end()), (0x10000, 0x15000));
        assert_eq!(MemoryRange::try_from(&desc(0x10000, 0)), Err(MemoryRangeError::Empty));
        assert_eq!(MemoryRange::try_from(&desc(u64::MAX, 1)), Err(MemoryRangeError::Overflow));
    }

    #[test]
    fn test_resource_descriptor_try_into_page_aligned_memory_range() {
        let desc = |physical_start, resource_length| ResourceDescriptor {
            physical_start,
            resource_length,
            ..gen_resource_descriptor()
        };

        let range = PageAlignedMemoryRange::try_from(&desc(0x10000, 0x5000)).unwrap();
        assert_eq!(range.range(), MemoryRange::new(0x10000, 0x5000).unwrap());
        assert_eq!(PageAlignedMemoryRange::try_from(&desc(0x10000, 0x800)), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::try_from(&desc(0x10000, 0)), Err(MemoryRangeError::Empty));
    }

    #[test]
    fn test_hob_display_guid_hob() {
        let buf = gen_guid_hob();
        let (guid_hob, data) = guid_hob_refs(&buf);
        let expected = format!(
            "GUID HOB\r\n  Type: 0x4\r\n  Length: {:#x}\r\n  GUID: 00000001-0002-0003-0405-060708090A0B\r\n",
            size_of::<hob::GuidHob>() + data.len(),
        );
        assert_eq!(format!("{}", hob::Hob::GuidHob(guid_hob, data)), expected);
    }

    #[test]
    fn test_hob_display_firmware_volumes() {
        let fv = gen_firmware_volume();
        let expected_fv = format!(
            "FIRMWARE VOLUME (FV) HOB\r\n  HOB Length: 0x{:x}\r\n  Base Address: 0x0\r\n  \
             Length: 0x123456789abcdef\r\n",
            size_of::<FirmwareVolume>(),
        );
        assert_eq!(format!("{}", hob::Hob::FirmwareVolume(&fv)), expected_fv);

        let fv2 = gen_firmware_volume2();
        assert_eq!(
            format!("{}", hob::Hob::FirmwareVolume2(&fv2)),
            "FIRMWARE VOLUME 2 (FV2) HOB\r\n  Base Address: 0x0\r\n  Length: 0x123456789abcdef\r\n"
        );

        let fv3 = gen_firmware_volume3();
        assert_eq!(
            format!("{}", hob::Hob::FirmwareVolume3(&fv3)),
            "FIRMWARE VOLUME 3 (FV3) HOB\r\n  Base Address: 0x0\r\n  Length: 0x123456789abcdef\r\n"
        );
    }

    #[test]
    fn test_hob_display_cpu_capsule_misc() {
        let cpu = gen_cpu();
        assert_eq!(
            format!("{}", hob::Hob::Cpu(&cpu)),
            "CPU HOB\r\n  Memory Space Size: 0x0\r\n  IO Space Size: 0x0\r\n"
        );

        let capsule = gen_capsule();
        assert_eq!(
            format!("{}", hob::Hob::Capsule(&capsule)),
            "CAPSULE HOB\r\n  Base Address: 0x0\r\n  Length: 0x12\r\n"
        );

        assert_eq!(format!("{}", hob::Hob::Misc(0x1234)), "MISC HOB\r\n  Type: 0x1234\r\n");
    }

    #[test]
    fn test_get_pi_hob_list_size_from_phit() {
        use core::ffi::c_void;

        #[repr(C)]
        struct TestHobList {
            phit: PhaseHandoffInformationTable,
            capsule: Capsule,
            end: hob::HobHeader,
        }

        let mut list = TestHobList {
            phit: gen_phase_handoff_information_table(),
            capsule: gen_capsule(),
            end: hob::HobHeader {
                r#type: hob::END_OF_HOB_LIST,
                length: size_of::<hob::HobHeader>() as u16,
                reserved: 0,
            },
        };
        list.phit.end_of_hob_list = (&raw const list.end).addr() as u64;

        let size = get_pi_hob_list_size_from_phit(&list.phit);
        assert_eq!(size, Some(size_of::<TestHobList>()));

        // SAFETY: `list` is a contiguous HOB list in this test that ends with an end-of-list HOB.
        let walked_size = unsafe { get_pi_hob_list_size((&raw const list).cast::<c_void>()) };
        assert_eq!(size, walked_size);
    }

    #[test]
    fn test_get_pi_hob_list_size_from_phit_invalid() {
        let mut phit = gen_phase_handoff_information_table();
        phit.end_of_hob_list = 0;
        assert_eq!(get_pi_hob_list_size_from_phit(&phit), None);

        let mut not_handoff = gen_phase_handoff_information_table();
        not_handoff.header.r#type = hob::END_OF_HOB_LIST;
        not_handoff.end_of_hob_list = (&raw const not_handoff).addr() as u64;
        assert_eq!(get_pi_hob_list_size_from_phit(&not_handoff), None);
    }

    #[test]
    fn test_hob_iterator_unknown_type_and_end_marker() {
        #[repr(C, align(8))]
        struct TestHobList {
            phit: PhaseHandoffInformationTable,
            unknown: hob::HobHeader,
            cpu: Cpu,
            end: hob::HobHeader,
            trailing: [u8; 8],
        }

        let list = TestHobList {
            phit: gen_phase_handoff_information_table(),
            unknown: hob::HobHeader { r#type: 0x1234, length: size_of::<hob::HobHeader>() as u16, reserved: 0 },
            cpu: gen_cpu(),
            end: hob::HobHeader {
                r#type: hob::END_OF_HOB_LIST,
                length: size_of::<hob::HobHeader>() as u16,
                reserved: 0,
            },
            trailing: [0xff; 8],
        };
        // SAFETY: The pointer covers the entire aligned, terminated list, which stays live and unmodified.
        let view = unsafe { hob::HobListView::from_ptr((&raw const list).cast()) }.expect("valid list layout");
        assert_eq!(view.size(), size_of::<TestHobList>() - size_of::<[u8; 8]>());
        let mut iter = view.iter();
        assert!(matches!(iter.next(), Some(hob::Hob::Handoff(_))));
        assert!(matches!(iter.next(), Some(hob::Hob::Misc(0x1234))));
        let mut cloned = iter.clone();
        for iter in [&mut iter, &mut cloned] {
            match iter.next() {
                Some(hob::Hob::Cpu(cpu)) => assert_eq!(*cpu, list.cpu),
                other => panic!("expected Cpu, got {other:?}"),
            }
            assert!(iter.next().is_none());
            assert!(iter.next().is_none());
        }
    }

    #[test]
    fn test_hob_list_view_rejects_missing_initial_handoff() {
        #[repr(C)]
        struct TestHobList {
            cpu: Cpu,
            phit: PhaseHandoffInformationTable,
            end: hob::HobHeader,
        }

        let mut list = TestHobList {
            cpu: gen_cpu(),
            phit: gen_phase_handoff_information_table(),
            end: hob::HobHeader {
                r#type: hob::END_OF_HOB_LIST,
                length: size_of::<hob::HobHeader>() as u16,
                reserved: 0,
            },
        };

        for pointer in [(&raw mut list).cast::<core::ffi::c_void>(), (&raw mut list.end).cast()] {
            // SAFETY: Both pointers cover aligned, terminated lists that remain live and exclusively accessible.
            unsafe {
                assert_eq!(hob::HobListView::from_ptr(pointer).err(), Some(EfiError::InvalidParameter));
                assert_eq!(hob::HobListView::from_ptr_mut(pointer).err(), Some(EfiError::InvalidParameter));
            }
        }
    }

    #[test]
    fn test_find_memory_allocation_module() {
        let guid_a = crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]);
        let guid_b = crate::BinaryGuid::from_fields(0xaa, 0, 0, 0, 0, &[0; 6]);

        let other_alloc = {
            let mut m = gen_memory_allocation_module();
            m.alloc_descriptor.name = guid_b;
            m
        };
        let other_module = {
            let mut m = gen_memory_allocation_module();
            m.module_name = guid_b;
            m
        };
        let target = {
            let mut m = gen_memory_allocation_module();
            m.entry_point = 0x1000;
            m
        };
        let duplicate = {
            let mut m = gen_memory_allocation_module();
            m.entry_point = 0x2000;
            m
        };
        #[repr(C)]
        struct TestHobList {
            phit: PhaseHandoffInformationTable,
            capsule: Capsule,
            other_alloc: hob::MemoryAllocationModule,
            other_module: hob::MemoryAllocationModule,
            target: hob::MemoryAllocationModule,
            duplicate: hob::MemoryAllocationModule,
            end: hob::HobHeader,
        }

        let list = TestHobList {
            phit: gen_phase_handoff_information_table(),
            capsule: gen_capsule(),
            other_alloc,
            other_module,
            target,
            duplicate,
            end: hob::HobHeader {
                r#type: hob::END_OF_HOB_LIST,
                length: size_of::<hob::HobHeader>() as u16,
                reserved: 0,
            },
        };

        // SAFETY: `list` is a contiguous HOB list starting at `phit` and terminated by an end HOB.
        let view = unsafe { hob::HobListView::from_ptr((&raw const list).cast()) }.expect("valid list layout");
        let found = view.find_memory_allocation_module(guid_a, guid_a).expect("module should be found");
        assert_eq!(found.entry_point, 0x1000);

        assert!(view.find_memory_allocation_module(guid_b, guid_b).is_none());
    }

    #[test]
    fn test_find_guid_hob_data() {
        #[repr(C)]
        struct TestHobList {
            phit: PhaseHandoffInformationTable,
            guid_hob: hob::GuidHob,
            data: [u8; 8],
            end: hob::HobHeader,
        }

        let guid = crate::BinaryGuid::from_fields(1, 2, 3, 4, 5, &[6, 7, 8, 9, 10, 11]);
        let mut list = TestHobList {
            phit: gen_phase_handoff_information_table(),
            guid_hob: hob::GuidHob {
                header: hob::HobHeader {
                    r#type: hob::GUID_EXTENSION,
                    length: (size_of::<hob::GuidHob>() + 8) as u16,
                    reserved: 0,
                },
                name: guid,
            },
            data: [1, 2, 3, 4, 5, 6, 7, 8],
            end: hob::HobHeader {
                r#type: hob::END_OF_HOB_LIST,
                length: size_of::<hob::HobHeader>() as u16,
                reserved: 0,
            },
        };

        let expected = Some(&[1_u8, 2, 3, 4, 5, 6, 7, 8][..]);
        // SAFETY: `list` is a contiguous HOB list starting at `phit` and terminated by an end HOB.
        let view = unsafe { hob::HobListView::from_ptr_mut((&raw mut list).cast()) }.expect("valid list layout");
        assert_eq!(core::mem::size_of_val(view), size_of::<TestHobList>());
        assert_eq!(view.find_guid_hob_data(guid), expected);

        let missing = crate::BinaryGuid::from_fields(0xaa, 0, 0, 0, 0, &[0; 6]);
        assert_eq!(view.find_guid_hob_data(missing), None);
        assert!(view.find_guid_hob_data_mut(missing).is_none());
        view.find_guid_hob_data_mut(guid).expect("matching payload").reverse();
        assert_eq!(view.find_guid_hob_data(guid), Some(&[8_u8, 7, 6, 5, 4, 3, 2, 1][..]));
        assert_eq!(list.data, [8, 7, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn test_hob_list_view_rejects_invalid_layout() {
        let mut end =
            hob::HobHeader { r#type: hob::END_OF_HOB_LIST, length: size_of::<hob::HobHeader>() as u16, reserved: 0 };
        #[repr(C, align(8))]
        struct HobsWithMisalignedLength {
            first: hob::HobHeader,
            padding: [u8; 4],
            end: hob::HobHeader,
        }
        let misaligned_length = HobsWithMisalignedLength {
            first: hob::HobHeader { r#type: 0x1234, length: 12, reserved: 0 },
            padding: [0; 4],
            end,
        };
        // SAFETY: Each rejected layout is checked before dereferencing any pointer.
        unsafe {
            assert_eq!(hob::HobListView::from_ptr(core::ptr::null()).err(), Some(EfiError::InvalidParameter),);
            assert_eq!(
                hob::HobListView::from_ptr((&raw const end).cast::<u8>().wrapping_add(1).cast()).err(),
                Some(EfiError::InvalidParameter),
            );
            assert_eq!(hob::HobListView::from_ptr_mut(core::ptr::null_mut()).err(), Some(EfiError::InvalidParameter),);
            assert_eq!(
                hob::HobListView::from_ptr_mut((&raw mut end).cast::<u8>().wrapping_add(1).cast()).err(),
                Some(EfiError::InvalidParameter),
            );
            assert_eq!(
                hob::HobListView::from_ptr((&raw const end).cast::<u8>().wrapping_add(4).cast()).err(),
                Some(EfiError::InvalidParameter),
            );
            assert_eq!(
                hob::HobListView::from_ptr_mut((&raw mut end).cast::<u8>().wrapping_add(4).cast()).err(),
                Some(EfiError::InvalidParameter),
            );
            assert_eq!(get_pi_hob_list_size((&raw const misaligned_length).cast()), None,);
        }
    }

    #[test]
    fn test_get_pi_hob_list_size_single_hob() {
        use core::ffi::c_void;

        let end_of_list = gen_end_of_hoblist();

        // SAFETY: The list is created in this test with a valid end-of-list marker
        let size = unsafe { get_pi_hob_list_size((&raw const end_of_list).cast::<c_void>()) };

        assert_eq!(size, Some(size_of::<PhaseHandoffInformationTable>()));
    }

    #[test]
    fn test_get_pi_hob_list_size_multiple_hobs() {
        use core::ffi::c_void;

        #[repr(C)]
        struct TestHobList {
            capsule: Capsule,
            firmware_volume: FirmwareVolume,
            end_of_list: PhaseHandoffInformationTable,
        }

        let list = TestHobList {
            capsule: gen_capsule(),
            firmware_volume: gen_firmware_volume(),
            end_of_list: gen_end_of_hoblist(),
        };

        let expected_size =
            size_of::<Capsule>() + size_of::<FirmwareVolume>() + size_of::<PhaseHandoffInformationTable>();

        // SAFETY: list contains contiguous, aligned HOBs terminated by an end-of-list marker.
        let size = unsafe { get_pi_hob_list_size((&raw const list).cast::<c_void>()) };

        assert_eq!(size, Some(expected_size));
    }

    #[test]
    fn test_get_pi_hob_list_size_varied_hob_types() {
        use core::ffi::c_void;

        #[repr(C)]
        struct TestHobList {
            cpu: Cpu,
            resource: ResourceDescriptor,
            memory_alloc: MemoryAllocation,
            end_of_list: PhaseHandoffInformationTable,
        }

        let list = TestHobList {
            cpu: gen_cpu(),
            resource: gen_resource_descriptor(),
            memory_alloc: gen_memory_allocation(),
            end_of_list: gen_end_of_hoblist(),
        };

        let expected_size = size_of::<Cpu>()
            + size_of::<ResourceDescriptor>()
            + size_of::<MemoryAllocation>()
            + size_of::<PhaseHandoffInformationTable>();

        // SAFETY: list contains contiguous, aligned HOBs terminated by an end-of-list marker.
        let size = unsafe { get_pi_hob_list_size((&raw const list).cast::<c_void>()) };

        assert_eq!(size, Some(expected_size));
    }
}
