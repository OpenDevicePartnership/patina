use patina::MemoryRange;
use patina::management_mode::supervisor::MM_SUPERVISOR_HOB_MEMORY_ALLOC_MODULE_GUID;
use patina::pi::hob::{Hob, PhaseHandoffInformationTable};
use patina::standard::efi;
use patina::standard::efi::Status;
use patina::{SIZE_1GB, SIZE_2MB, SIZE_4KB};
use patina_internal_cpu::{save_state::SMRAM_SAVE_STATE_MAP_SIZE, x64::DescriptorTablePointer};

use zerocopy::{FromBytes, byteorder::little_endian::U64};

use crate::intrinsics::read_cr3;
use crate::state::init_state;
use crate::user_access_guard::with_user_access;
use crate::{
    MmSupervisorCore,
    intrinsics::{cpuid_physical_address_bits, read_idtr},
    state::security_state,
};

use crate::mmcore::smi_idt_patch::{
    FIXUP32_GDTR, FIXUP32_STACK_CPL0, MmiEntryFixups, SMM_HANDLER_OFFSET, locate_mmi_entry,
};

const MAX_PTE_1G: usize = 300;
const MAX_PTE_2M: usize = 500;
const MAX_PTE_4K: usize = 1000;
const MAX_PDE: usize = 20;
const MAX_IMG_DATA: usize = 25;
const MAX_BUFF_CORE_COUNT: usize = 8;
const MAX_UNBLOCKED_REGION: usize = 20;

/// Types of MM page audit requests.
pub enum MmPageAuditRequestType {
    /// Leaf entries of the active page table (1 GB, 2 MB, and 4 KB page mappings), grouped by page size.
    TableEntry = 1,
    /// Request opcode to query non-leaf page table entries.
    PdeEntry,
    /// Request to query miscellaneous data.
    MiscData,
    /// Request to clear data.
    ClearData,
    /// Request to query MMI entry.
    MmiEntry,
    /// Request to query unblocked regions.
    UnblockRegion,
    /// Request to query guard pages.
    GuardPage,
}

impl MmPageAuditRequestType {
    fn from_u64(value: u64) -> Option<Self> {
        match value {
            1 => Some(MmPageAuditRequestType::TableEntry),
            2 => Some(MmPageAuditRequestType::PdeEntry),
            3 => Some(MmPageAuditRequestType::MiscData),
            4 => Some(MmPageAuditRequestType::ClearData),
            5 => Some(MmPageAuditRequestType::MmiEntry),
            6 => Some(MmPageAuditRequestType::UnblockRegion),
            7 => Some(MmPageAuditRequestType::GuardPage),
            _ => None,
        }
    }
}

/// Communication header for MM page audit requests.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditCommHeader {
    /// Signature to identify the request ('MSUP' as little-endian).
    pub request_type: u64,
    /// Revision of the request protocol.
    pub request_index: u64,
}

impl MmPageAuditCommHeader {
    /// Size of the header in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Reads a header from a byte slice.
    ///
    /// Returns `None` if the slice is too small.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }
}

/// Communication buffer for MM page audit table entries.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditTableEntryCommBuffer {
    /// Array of 1GB page table entries.
    pub pte_1g: [U64; MAX_PTE_1G],
    /// Revision of the request protocol.
    pub pte_2m: [U64; MAX_PTE_2M],
    /// The specific request type (see [`MmPageAuditRequestType`] enum).
    pub pte_4k: [U64; MAX_PTE_4K],
    /// Count of 1GB page table entries.
    pub pte_1g_cnt: u64,
    /// Count of 2MB page table entries.
    pub pte_2m_cnt: u64,
    /// Count of 4KB page table entries.
    pub pte_4k_cnt: u64,
    /// Flag to indicate if there are more entries to be processed.
    pub has_more: u8,
}

impl MmPageAuditTableEntryCommBuffer {
    /// Size of the table entry buffer in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Reads a table entry buffer from a byte slice.
    ///
    /// Returns `None` if the slice is too small.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }

    /// Returns the table entry buffer as a byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: The caller must ensure that `self` is valid for reading as a byte slice of length `Self::SIZE`.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref::<Self>(self).cast::<u8>(), Self::SIZE) }
    }

    /// Fills the table entry buffer with page table entries starting from the given index.
    ///
    /// # Arguments
    ///
    /// * `index` - The starting index for filling the page table entries.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - `has_more` - A boolean indicating if there are more entries to be processed.
    /// - `idx_1g` - The current index for 1GB page table entries.
    /// - `idx_2m` - The current index for 2MB page table entries.
    /// - `idx_4k` - The current index for 4KB page table entries.
    pub fn fill_entries(&mut self, index: u64) -> (bool, u64, u64, u64) {
        // Implement table entry handling logic here
        // Get page table instance
        let mut page_table = security_state().lock_page_table();
        let Some(page_table) = page_table.as_mut() else {
            log::error!("UNBLOCK_MEM: page table not initialized");
            return (false, 0, 0, 0);
        };

        // Iterate over all mapped regions in the page table and add them to the builder.
        // For now, we play dumb by always iterating from the beginning and skip the first index * count of entries
        let mut idx_1g = 0;
        let mut idx_2m = 0;
        let mut idx_4k = 0;
        let mut has_more = false;
        for page_item in page_table.iter_entries(None, false) {
            if !page_item.is_leaf {
                // This is not for us
                continue;
            }

            if page_item.size == SIZE_1GB as u64 {
                if idx_1g < index * MAX_PTE_1G as u64 {
                    idx_1g += 1;
                    continue;
                } else if idx_1g >= index * MAX_PTE_1G as u64 + MAX_PTE_1G as u64 {
                    has_more = true;
                    continue;
                }
                // Handle 1G region
                self.pte_1g
                    .get_mut((idx_1g - index * MAX_PTE_1G as u64) as usize)
                    .expect("Failed to get PTE 1G entry")
                    .set(page_item.entry);
                idx_1g += 1;
            } else if page_item.size == SIZE_2MB as u64 {
                if idx_2m < index * MAX_PTE_2M as u64 {
                    idx_2m += 1;
                    continue;
                } else if idx_2m >= index * MAX_PTE_2M as u64 + MAX_PTE_2M as u64 {
                    has_more = true;
                    continue;
                }
                // Handle 2M region
                self.pte_2m
                    .get_mut((idx_2m - index * MAX_PTE_2M as u64) as usize)
                    .expect("Failed to get PTE 2M entry")
                    .set(page_item.entry);
                idx_2m += 1;
            } else if page_item.size == SIZE_4KB as u64 {
                if idx_4k < index * MAX_PTE_4K as u64 {
                    idx_4k += 1;
                    continue;
                } else if idx_4k >= index * MAX_PTE_4K as u64 + MAX_PTE_4K as u64 {
                    has_more = true;
                    continue;
                }
                // Handle 4K region
                self.pte_4k
                    .get_mut((idx_4k - index * MAX_PTE_4K as u64) as usize)
                    .expect("Failed to get PTE 4K entry")
                    .set(page_item.entry);
                idx_4k += 1;
            }
        }

        idx_1g = idx_1g.saturating_sub(index * MAX_PTE_1G as u64);
        idx_2m = idx_2m.saturating_sub(index * MAX_PTE_2M as u64);
        idx_4k = idx_4k.saturating_sub(index * MAX_PTE_4K as u64);
        // the flag and the populated counts for each page size
        (has_more, idx_1g, idx_2m, idx_4k)
    }
}

/// Buffer layout for guard entries.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditGuardEntryCommBuffer {
    /// Array of guard page addresses.
    pub guard_page: [U64; 100],
    /// Count of guard pages.
    pub guard_page_cnt: u64,
    /// Flag to indicate if there are more entries to be processed.
    pub has_more: u8,
}

/// Buffer layout for MM page audit PDE entries.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditPdeEntryCommBuffer {
    /// Array of PDE entries.
    pub pde: [U64; MAX_PDE],
    /// Count of PDE entries.
    pub pde_cnt: u64,
    /// Flag to indicate if there are more entries to be processed.
    pub has_more: u8,
}

impl MmPageAuditPdeEntryCommBuffer {
    /// Size of the PDE entry buffer in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Reads a PDE entry buffer from a byte slice.
    ///
    /// Returns `None` if the slice is too small.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }

    /// Returns the PDE entry buffer as a byte slice.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: The caller must ensure that `self` is valid for reading as a byte slice of length `Self::SIZE`.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref::<Self>(self).cast::<u8>(), Self::SIZE) }
    }

    /// Function to fill PDE entries in the buffer starting from the given index.
    ///
    /// # Arguments
    ///
    /// * `index` - The starting index for filling PDE entries.
    ///
    /// Returns a tuple containing a flag indicating if there are more entries to be processed and the number of entries filled.
    fn fill_entries(&mut self, index: u64) -> (bool, u64) {
        // Implement table entry handling logic here
        // Get page table instance
        let mut page_table = security_state().lock_page_table();
        let Some(page_table) = page_table.as_mut() else {
            log::error!("UNBLOCK_MEM: page table not initialized");
            return (false, 0);
        };

        // Iterate over all mapped regions in the page table and add them to the builder.
        // For now, we play dumb by always iterating from the beginning and skip the first index * count of entries
        let mut idx_pde = 0;
        let mut has_more = false;
        for page_item in page_table.iter_entries(None, false) {
            if page_item.is_leaf {
                // This is not for us
                continue;
            }

            if idx_pde < index * MAX_PDE as u64 {
                idx_pde += 1;
                continue;
            } else if idx_pde >= index * MAX_PDE as u64 + MAX_PDE as u64 {
                has_more = true;
                continue;
            }
            self.pde
                .get_mut((idx_pde - index * MAX_PDE as u64) as usize)
                .expect("Failed to get PDE entry")
                .set(page_item.entry);
            idx_pde += 1;
        }

        // If we are done with the PDE entries, we just append another CR3 here
        if !has_more {
            if idx_pde < index * MAX_PDE as u64 + MAX_PDE as u64 {
                let idx_pde_offset = idx_pde.saturating_sub(index * MAX_PDE as u64);
                // The CR3 value needs to be masked to get the physical address of the page table
                self.pde
                    .get_mut(idx_pde_offset as usize)
                    .expect("Failed to get slot for CR3")
                    .set(read_cr3() & 0x000F_FFFF_FFFF_F000);
                idx_pde += 1;
            } else {
                // already full, need to do this in another PDE entry batch
                has_more = true;
            }
        }

        idx_pde = idx_pde.saturating_sub(index * MAX_PDE as u64);
        (has_more, idx_pde)
    }
}

/// Buffer layout for MM page audit image structure data.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct ImageStruct {
    /// Image base address.
    pub image_base: u64,
    /// Size of the image.
    pub image_size: u64,
    /// GUID of the image. This is intentionally stored as a byte array to use with zerocopy.
    pub image_guid: [u8; 16],
    /// Name of the image.
    pub image_name: [u8; 100],
}

/// Buffer layout for MM page audit miscellaneous data.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditMiscDataCommBuffer {
    /// Maximum bit width supported by the system.
    pub max_bit_width: u8,
    /// `IDTr` hidden value.
    pub idtr: DescriptorTablePointer,
    /// Array of loaded images in the system.
    pub mm_images: [ImageStruct; MAX_IMG_DATA],
    /// Number of loaded images in the system.
    pub mm_images_cnt: u64,
    /// Supervisor stack base address.
    pub supervisor_stack_base: u64,
    /// Supervisor stack size.
    pub supervisor_stack_size: u64,
    /// User stack base address.
    pub user_stack_base: u64,
    /// User stack size.
    pub user_stack_size: u64,
    /// Supervisor communication buffer base address.
    pub supervisor_comm_buffer_base: u64,
    /// Supervisor communication buffer size.
    pub supervisor_comm_buffer_size: u64,
    /// User communication buffer base address.
    pub user_comm_buffer_base: u64,
    /// User communication buffer size.
    pub user_comm_buffer_size: u64,
    /// Flag to indicate if there are more entries to be processed.
    pub has_more: u8,
}

impl MmPageAuditMiscDataCommBuffer {
    /// Size of the structure in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Returns an instance of the structure from a byte slice
    /// Returns `None` if the byte slice is not large enough to contain the structure.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }

    /// Returns a byte slice representation of the structure.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: The caller must ensure that `self` is valid for reading as a byte slice of length `Self::SIZE`.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref::<Self>(self).cast::<u8>(), Self::SIZE) }
    }

    pub(crate) fn fill_entries(&mut self, index: u64, hobs: Hob<'_>) -> (bool, u64) {
        let mut idx_img = 0;
        let mut has_more = false;

        for current in &hobs {
            if let Hob::MemoryAllocationModule(module) = current
                && module.alloc_descriptor.name == MM_SUPERVISOR_HOB_MEMORY_ALLOC_MODULE_GUID
            {
                if idx_img < index * MAX_IMG_DATA as u64 {
                    idx_img += 1;
                    continue;
                }
                if idx_img >= index * MAX_IMG_DATA as u64 + MAX_IMG_DATA as u64 {
                    has_more = true;
                    continue;
                }

                *self
                    .mm_images
                    .get_mut((idx_img - index * MAX_IMG_DATA as u64) as usize)
                    .expect("Failed to get MM image") = ImageStruct {
                    image_base: module.alloc_descriptor.memory_base_address,
                    image_size: module.alloc_descriptor.memory_length,
                    image_guid: *module.module_name.as_bytes(),
                    image_name: [0u8; 100],
                };

                idx_img += 1;
            }
        }

        idx_img = idx_img.saturating_sub(index * MAX_IMG_DATA as u64);
        (has_more, idx_img)
    }
}

/// Buffer layout for MMI entries data.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditMmiEntryCommBuffer {
    /// GDTR for each core.
    pub gdtr: [DescriptorTablePointer; MAX_BUFF_CORE_COUNT],
    /// Size of the image.
    pub mmi_entry_base: [U64; MAX_BUFF_CORE_COUNT],
    /// GUID of the image.
    pub mmi_save_state_base: [U64; MAX_BUFF_CORE_COUNT],
    /// Name of the image.
    pub mmi_entry_size: u64,
    /// Size of the MMI save state.
    pub mmi_save_state_size: u64,
    /// MMI entry count
    pub mmi_entry_count: u64,
    /// Flag to indicate if there are more MMI entries to be processed.
    pub has_more: u8,
}

impl MmPageAuditMmiEntryCommBuffer {
    /// Size of the structure in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Returns an instance of `MmPageAuditMmiEntryCommBuffer`.
    /// Returns `None` if the input slice is too small.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }

    /// Returns a byte slice representation of the structure.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: The caller must ensure that `self` is valid for reading as a byte slice of length `Self::SIZE`.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref::<Self>(self).cast::<u8>(), Self::SIZE) }
    }

    /// Fills the MMI entry communication buffer with entries starting from the given index.
    ///
    /// # Arguments
    ///
    /// * `index` - The starting index from which to fill the MMI entry communication buffer.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// * `has_more` - A boolean indicating if there are more MMI entries to be processed.
    /// * `idx` - The number of entries filled starting from the given index.
    pub(crate) fn fill_entries(&mut self, index: u64) -> (bool, u64) {
        let mut has_more = false;

        let state_info = security_state().save_state_info().expect("the save state info should be available");
        let n_cores = state_info.number_of_cores();

        let mut idx = index as usize * MAX_BUFF_CORE_COUNT;
        for core_idx in index as usize * MAX_BUFF_CORE_COUNT..n_cores {
            if core_idx >= index as usize * MAX_BUFF_CORE_COUNT + MAX_BUFF_CORE_COUNT {
                has_more = true;
                break;
            }
            let smbase = state_info.smbase(core_idx).expect("Failed to get SMBASE");
            let mmi_entry_size = state_info.mmi_entry_size();
            // Safety: We are reading from the raw pointer, which is genuinely unsafe. But the validation already ensure that
            //         the pointer is pointing to a valid memory region inside MMRAM and marked as R/X.
            let entry_bytes = unsafe {
                locate_mmi_entry(core_idx, smbase, mmi_entry_size as usize).expect("Failed to locate MMI entry")
            };
            let entry =
                MemoryRange::new(smbase + SMM_HANDLER_OFFSET, mmi_entry_size).expect("MMI entry outside of MM RAM");
            let fixups = MmiEntryFixups::parse(entry_bytes).expect("Failed to parse MMI entry fixups");

            let gdtr_fixup = fixups.fixup32(FIXUP32_GDTR).expect("Failed to apply GDTR fixup");
            // read this pointer into a DescriptorTablePointer structure
            // Safety: The pointer `gdtr_fixup` is obtained from the validated MMI entry, which resides in a valid memory
            // region inside MMRAM and is marked as RO.
            let gdtr_struct = unsafe { *(gdtr_fixup as usize as *const DescriptorTablePointer) };

            // Handle the GDTR for the current core index
            let mut gdtr_entries = self.gdtr;
            let slot = core_idx - index as usize * MAX_BUFF_CORE_COUNT;
            *gdtr_entries.get_mut(slot).expect("Failed to get gdtr") = gdtr_struct;
            self.gdtr = gdtr_entries;

            self.mmi_entry_base
                .get_mut(core_idx - index as usize * MAX_BUFF_CORE_COUNT)
                .expect("Failed to get mmi entry base")
                .set(entry.base());
            self.mmi_save_state_base
                .get_mut(core_idx - index as usize * MAX_BUFF_CORE_COUNT)
                .expect("Failed to get save state base")
                .set(state_info.save_state_map_base(core_idx).expect("Failed to get save state"));
            idx += 1;
        }

        idx = idx.saturating_sub(index as usize * MAX_BUFF_CORE_COUNT);
        (has_more, idx as u64)
    }
}

/// Buffer layout for memory descriptor internal structure.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, zerocopy_derive::FromBytes)]
pub struct MemoryDescriptorInternal {
    /// Type of the memory descriptor.
    pub r#type: u32,
    /// Reserved field for alignment.
    pub reserved: u32,
    /// Physical start address of the memory region.
    pub physical_start: u64,
    /// Virtual start address of the memory region.
    pub virtual_start: u64,
    /// Number of pages in the memory region.
    pub number_of_pages: u64,
    /// Attributes of the memory region.
    pub attribute: u64,
}

/// Buffer layout for unblock memory parameters.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmSupervisorUnblockMemoryParamsInternal {
    /// Memory descriptor identifying the region to unblock.
    pub memory_descriptor: MemoryDescriptorInternal,
    /// GUID identifying the requesting driver/module.
    pub identifier_guid: [u8; 16],
}

/// Buffer layout for unblocked regions data.
#[derive(Debug, Clone, Copy, zerocopy_derive::FromBytes)]
#[repr(C, packed)]
pub struct MmPageAuditUnblockRegionCommBuffer {
    /// Image base address.
    pub unblocked_regions: [MmSupervisorUnblockMemoryParamsInternal; MAX_UNBLOCKED_REGION],
    /// Size of the image.
    pub unblocked_region_count: u64,
    /// Flag to indicate if there are more MMI entries to be processed.
    pub has_more: u8,
}

impl MmPageAuditUnblockRegionCommBuffer {
    /// Size of the structure in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();

    /// Returns
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::read_from_bytes(bytes.get(..Self::SIZE)?).ok()
    }

    /// Returns a byte slice representation of the structure.
    pub fn as_bytes(&self) -> &[u8] {
        // Safety: The caller must ensure that `self` is valid for reading as a byte slice of length `Self::SIZE`.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref::<Self>(self).cast::<u8>(), Self::SIZE) }
    }

    /// Function to fill the entries inside `MmPageAuditUnblockRegionCommBuffer` from a byte slice.
    ///
    /// # Arguments
    ///
    /// * `index` - The starting index for filling the unblocked regions.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - `has_more` - A boolean indicating if there are more entries to process.
    /// - `filled_count` - The number of entries filled.
    pub(crate) fn fill_entries(&mut self, index: u64) -> (bool, u64) {
        let mut has_more = false;

        let unblock_tracker = security_state().unblocked_tracker().state.lock();

        let mut idx = 0;
        for unblocked_region in unblock_tracker.iter_entries() {
            if idx >= index as usize * MAX_UNBLOCKED_REGION + MAX_UNBLOCKED_REGION {
                has_more = true;
                break;
            }
            if idx < index as usize * MAX_UNBLOCKED_REGION {
                idx += 1;
                continue;
            }
            let range = unblocked_region.range().expect("Unblocked region has no range");
            let region = self
                .unblocked_regions
                .get_mut(idx - index as usize * MAX_UNBLOCKED_REGION)
                .expect("Failed to get unblocked region");
            region.memory_descriptor.physical_start = range.base();
            region.memory_descriptor.reserved = 0;
            region.memory_descriptor.virtual_start = range.base();
            region.memory_descriptor.attribute = unblocked_region.attributes();
            region.memory_descriptor.number_of_pages = range.pages();
            region.identifier_guid = *unblocked_region.identifier_guid().as_bytes();

            idx += 1;
        }

        idx = idx.saturating_sub(index as usize * MAX_UNBLOCKED_REGION);
        (has_more, idx as u64)
    }
}

/// Union structure that covers all possible request types.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub union MmPageAuditData {
    /// Field used for querying table entries
    pub table_entry: MmPageAuditTableEntryCommBuffer,
    /// Field used for querying PDE entries
    pub pde_entry: MmPageAuditPdeEntryCommBuffer,
    /// Field used for miscellaneous data queries.
    pub misc_data: MmPageAuditMiscDataCommBuffer,
    /// Field used for MMI entry queries.
    pub mmi_entry: MmPageAuditMmiEntryCommBuffer,
    /// Field used for unblocked regions queries.
    pub unblocked_regions: MmPageAuditUnblockRegionCommBuffer,
    /// Field used for guard page queries.
    pub guard_pages: MmPageAuditGuardEntryCommBuffer,
}

/// Unified comm buffer for MM page audit test.
#[derive(Clone, Copy)]
#[repr(C, packed)]
pub struct MmPageAuditUnifiedCommBuffer {
    /// Image base address.
    pub header: MmPageAuditCommHeader,
    /// Flag to indicate if there are more MMI entries to be processed.
    pub data: MmPageAuditData,
}

impl MmPageAuditUnifiedCommBuffer {
    /// Size of the header in bytes.
    pub const SIZE: usize = core::mem::size_of::<Self>();
}

/// Handles an MM paging audit request.
///
/// # Safety
/// The caller must ensure that `comm_buffer` is a valid pointer to a buffer of at least `comm_buffer_size` bytes.
/// Realistically, the input is a copied communication buffer from the supervisor, so the readability and boundaries
/// are set properly.
pub unsafe fn mem_audit_handler(comm_buffer: *mut u8, comm_buffer_size: &mut usize) -> efi::Status {
    if comm_buffer.is_null() || *comm_buffer_size < MmPageAuditUnifiedCommBuffer::SIZE {
        log::error!(
            "mem_audit_handler: buffer too small ({} bytes, need at least {})",
            *comm_buffer_size,
            MmPageAuditUnifiedCommBuffer::SIZE,
        );
        return Status::INVALID_PARAMETER;
    }

    // Use zerocopy to read back the MmPageAuditCommHeader from the communication buffer.
    // Safety: The pointer `comm_buffer` is an internal communication buffer provided by the supervisor
    // handler dispatcher, and it is validated to be of at least the size of `comm_buffer_size`.
    let header = if let Some(h) =
        MmPageAuditCommHeader::from_bytes(unsafe { core::slice::from_raw_parts(comm_buffer, *comm_buffer_size) })
    {
        h
    } else {
        log::error!("mem_audit_handler: buffer too small for header");
        return Status::INVALID_PARAMETER;
    };

    let request_index = header.request_index;
    if request_index > 1000 {
        log::error!("mem_audit_handler: request index too large ({request_index})");
        return Status::INVALID_PARAMETER;
    }

    let request = header.request_type;
    let request_type = if let Some(rt) = MmPageAuditRequestType::from_u64(request) {
        rt
    } else {
        log::error!("mem_audit_handler: unknown request type ({request:?})");
        return Status::INVALID_PARAMETER;
    };

    match request_type {
        MmPageAuditRequestType::TableEntry => {
            // Handle table entry request
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            let mut table_entry = if let Some(h) = MmPageAuditTableEntryCommBuffer::from_bytes(unsafe {
                core::slice::from_raw_parts(
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    *comm_buffer_size - MmPageAuditCommHeader::SIZE,
                )
            }) {
                h
            } else {
                log::error!("mem_audit_handler: buffer too small for header");
                return Status::INVALID_PARAMETER;
            };

            let (has_more, pte_1g_cnt, pte_2m_cnt, pte_4k_cnt) = table_entry.fill_entries(request_index);
            table_entry.pte_1g_cnt = pte_1g_cnt;
            table_entry.pte_2m_cnt = pte_2m_cnt;
            table_entry.pte_4k_cnt = pte_4k_cnt;
            table_entry.has_more = u8::from(has_more);

            // write back the updated table entry to the communication buffer
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    table_entry.as_bytes().as_ptr(),
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    table_entry.as_bytes().len(),
                );
            }

            log::info!(
                "mem_audit_handler: table entry handled, has_more: {has_more}, pte_1g_cnt: {pte_1g_cnt}, pte_2m_cnt: {pte_2m_cnt}, pte_4k_cnt: {pte_4k_cnt}"
            );
        }
        MmPageAuditRequestType::PdeEntry => {
            // Handle PDE entry request
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            let mut pde_entry = if let Some(h) = MmPageAuditPdeEntryCommBuffer::from_bytes(unsafe {
                core::slice::from_raw_parts(
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    *comm_buffer_size - MmPageAuditCommHeader::SIZE,
                )
            }) {
                h
            } else {
                log::error!("mem_audit_handler: buffer too small for header");
                return Status::INVALID_PARAMETER;
            };

            let (has_more, pde_cnt) = pde_entry.fill_entries(request_index);
            pde_entry.pde_cnt = pde_cnt;
            pde_entry.has_more = u8::from(has_more);

            // write back the updated PDE entry to the communication buffer
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    pde_entry.as_bytes().as_ptr(),
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    pde_entry.as_bytes().len(),
                );
            }

            log::info!("mem_audit_handler: table entry handled, has_more: {has_more}, pde_cnt: {pde_cnt}");
        }
        MmPageAuditRequestType::MiscData => {
            // Handle misc data request
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            let mut misc_data = if let Some(h) = MmPageAuditMiscDataCommBuffer::from_bytes(unsafe {
                core::slice::from_raw_parts(
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    *comm_buffer_size - MmPageAuditCommHeader::SIZE,
                )
            }) {
                h
            } else {
                log::error!("mem_audit_handler: buffer too small for header");
                return Status::INVALID_PARAMETER;
            };
            misc_data.max_bit_width = cpuid_physical_address_bits();
            log::info!("mem_audit_handler: max_bit_width set to {}", misc_data.max_bit_width);
            misc_data.idtr = read_idtr();

            // Stack is derived in this case
            let state_info = security_state().save_state_info().expect("the save state info should be available");
            let smbase = state_info.smbase(0).expect("Failed to get SMBASE");
            let mmi_entry_size = state_info.mmi_entry_size();
            // Safety: This is read from the MMI entry located at the given SMBASE and entry size, which is genuinely unsafe.
            // But validation from initialization state ensures that the SMBASE is correct and the MMI entry is mapped to R/X.
            let entry_bytes =
                unsafe { locate_mmi_entry(0, smbase, mmi_entry_size as usize).expect("Failed to locate MMI entry") };
            let fixups = MmiEntryFixups::parse(entry_bytes).expect("Failed to parse MMI entry fixups");

            let supv = MmSupervisorCore::instance();
            let stack = fixups.fixup32(FIXUP32_STACK_CPL0).expect("Failed to get stack fixup");
            let stack_tile = supv.syscall_interface.get_stack_tile_size().expect("Failed to get stack tile size");
            // This stack here is the bottom of the stack, with an 8-byte offset that records the cpu index.
            let stack_top = stack - stack_tile as u32 + 8;
            let hob_list = init_state().user_hob_list().expect("User HOB list should be set");

            misc_data.supervisor_stack_base = u64::from(stack_top);
            misc_data.supervisor_stack_size = (stack_tile * state_info.number_of_cores()) as u64;
            misc_data.user_stack_base = supv.syscall_interface.get_cpl3_stack_base().expect("Failed to get CPL3 stack");
            misc_data.user_stack_size = (stack_tile * state_info.number_of_cores()) as u64;

            let config = security_state().comm_buffer_config().expect("Communication buffers not initialized");
            misc_data.supervisor_comm_buffer_base = config.supervisor.external_address;
            misc_data.supervisor_comm_buffer_size = config.supervisor.size;
            misc_data.user_comm_buffer_base = config.user.external_address;
            misc_data.user_comm_buffer_size = config.user.size;

            // Safety: The HOB list is obtained from the initialization state, which is prepared by supervisor and stored as RO memory.
            let phit_hob = unsafe { (hob_list.base() as *const u8).cast::<PhaseHandoffInformationTable>().as_ref() }
                .expect("Failed to get phase handoff information");
            let handoff = Hob::Handoff(phit_hob);

            // write back the updated misc data to the communication buffer
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            unsafe {
                with_user_access(|| {
                    let (has_more, img_data_cnt) = misc_data.fill_entries(request_index, handoff);
                    log::info!(
                        "Handled image data for index {request_index}: has_more = {has_more}, img_data_cnt = {img_data_cnt}"
                    );
                    misc_data.mm_images_cnt = img_data_cnt;
                    misc_data.has_more = u8::from(has_more);
                });

                core::ptr::copy_nonoverlapping(
                    misc_data.as_bytes().as_ptr(),
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    misc_data.as_bytes().len(),
                );
            }
        }
        MmPageAuditRequestType::ClearData => {
            // Handle clear data request
            log::info!("Clearing MM page audit data, nothing to do here because we are stateless..?");
        }
        MmPageAuditRequestType::MmiEntry => {
            // Handle MMI entry request
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            let mut mmi_entry_comm_buffer = if let Some(buf) = MmPageAuditMmiEntryCommBuffer::from_bytes(unsafe {
                core::slice::from_raw_parts(
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    MmPageAuditMmiEntryCommBuffer::SIZE,
                )
            }) {
                buf
            } else {
                log::error!("Failed to get MMI entry communication buffer");
                return efi::Status::LOAD_ERROR;
            };

            let state_info = security_state().save_state_info().expect("the save state info should be available");
            let mmi_entry_size = state_info.mmi_entry_size();

            mmi_entry_comm_buffer.mmi_entry_size = mmi_entry_size;
            mmi_entry_comm_buffer.mmi_save_state_size = SMRAM_SAVE_STATE_MAP_SIZE as u64;

            let (has_more, mmi_entry_cnt) = mmi_entry_comm_buffer.fill_entries(request_index);
            mmi_entry_comm_buffer.has_more = u8::from(has_more);
            mmi_entry_comm_buffer.mmi_entry_count = mmi_entry_cnt;
            log::info!(
                "Handled MMI entry for index {request_index}: has_more = {has_more}, mmi_entry_cnt = {mmi_entry_cnt}"
            );

            // write back the updated misc data to the communication buffer
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    mmi_entry_comm_buffer.as_bytes().as_ptr(),
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    mmi_entry_comm_buffer.as_bytes().len(),
                );
            }
        }
        MmPageAuditRequestType::GuardPage => {
            // TODO: Handle guard page request
            log::info!("Handling guard page request... We just cannot do that yet");
        }
        MmPageAuditRequestType::UnblockRegion => {
            // Handle unblock region request
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            let mut unblock_region_comm_buffer = if let Some(buf) =
                MmPageAuditUnblockRegionCommBuffer::from_bytes(unsafe {
                    core::slice::from_raw_parts(
                        comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                        MmPageAuditUnblockRegionCommBuffer::SIZE,
                    )
                }) {
                buf
            } else {
                log::error!("Failed to get unblock region communication buffer");
                return efi::Status::LOAD_ERROR;
            };

            let (has_more, region_cnt) = unblock_region_comm_buffer.fill_entries(request_index);
            unblock_region_comm_buffer.has_more = u8::from(has_more);
            unblock_region_comm_buffer.unblocked_region_count = region_cnt;
            log::info!(
                "Handled unblocked region for index {request_index}: has_more = {has_more}, region_cnt = {region_cnt}"
            );

            // write back the updated misc data to the communication buffer
            // Safety: The pointer `comm_buffer` is validated to be non-null and of at least the size of MmPageAuditUnifiedCommBuffer.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    unblock_region_comm_buffer.as_bytes().as_ptr(),
                    comm_buffer.wrapping_add(MmPageAuditCommHeader::SIZE),
                    unblock_region_comm_buffer.as_bytes().len(),
                );
            }
        }
    }

    efi::Status::SUCCESS
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::{
        comm_buffer::{CommBufferConfig, CommChannel},
        handlers::UnblockedMemoryTracker,
        memory::{SharedPagingAllocator, mmram::MmramRegion},
        privilege_mgmt::save_state::SaveStateInfo,
        state::security::SupervisorPageTable,
        test_support::{PageAlignedMemory, RawHobList, allocation_module, mmi_entry_with},
    };
    use patina::{BinaryGuid, management_mode::protocol::mm_supervisor_request::MmSupervisorUnblockMemoryParams};
    use patina_paging::PagingType;

    fn request(kind: u64, index: u64) -> Vec<u8> {
        let mut bytes = vec![0; MmPageAuditUnifiedCommBuffer::SIZE];
        bytes[..8].copy_from_slice(&kind.to_le_bytes());
        bytes[8..16].copy_from_slice(&index.to_le_bytes());
        bytes
    }

    fn invoke(bytes: &mut [u8]) -> Status {
        let mut size = bytes.len();
        // SAFETY: the slice owns exclusive access to `size` initialized, writable bytes throughout the call.
        let status = unsafe { mem_audit_handler(bytes.as_mut_ptr(), &mut size) };
        assert_eq!(size, bytes.len());
        status
    }

    fn response(kind: MmPageAuditRequestType, index: u64) -> Vec<u8> {
        let mut bytes = request(kind as u64, index);
        let header = bytes[..16].to_vec();
        assert_eq!(invoke(&mut bytes), Status::SUCCESS);
        assert_eq!(bytes[..16], header);
        bytes.split_off(16)
    }

    #[test]
    fn test_mem_audit_rejects_invalid_requests_without_writing() {
        let mut short = request(MmPageAuditRequestType::ClearData as u64, 0);
        short.pop();
        for mut bytes in [short, request(0, 0), request(8, 0), request(MmPageAuditRequestType::ClearData as u64, 1001)]
        {
            bytes[16..].fill(0xa5);
            let before = bytes.clone();
            assert_eq!(invoke(&mut bytes), Status::INVALID_PARAMETER);
            assert_eq!(bytes, before);
        }
    }

    #[test]
    fn test_mem_audit_clear_and_guard_return_empty_results_at_index_limit() {
        for kind in [MmPageAuditRequestType::ClearData, MmPageAuditRequestType::GuardPage] {
            assert!(response(kind, 1000).iter().all(|&b| b == 0));
        }
    }

    // Restore the singleton even if a test assertion unwinds.
    struct Restore<F: FnMut()>(F);
    impl<F: FnMut()> Drop for Restore<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    const LARGE_1G: u64 = 0x4000_0083;
    const LARGE_2M: u64 = 0x0240_0083;
    const SMALL_FLAGS: u64 = 0x8000_0000_0000_0003;

    // One PDPT, one PD and 18 PTs fill exactly one PDE response. A 1001st small
    // leaf forces a second table-entry request after the large leaves are exhausted.
    fn with_audit_page_table(test: impl FnOnce()) {
        #[repr(C, align(4096))]
        struct Table([u64; 512]);
        let mut tables: Vec<Table> = (0..=20).map(|_| Table([0; 512])).collect();
        let address = |table: &Table| core::ptr::from_ref(table) as u64;
        tables[0].0[0] = address(&tables[1]) | 3;
        tables[1].0[0] = address(&tables[2]) | 3;
        tables[1].0[1] = LARGE_1G;
        for i in 0..18 {
            tables[2].0[i] = address(&tables[3 + i]) | 3;
        }
        tables[2].0[18] = LARGE_2M;
        for i in 0..1001 {
            tables[3 + i / 512].0[i % 512] = (i as u64 * 4096) | SMALL_FLAGS;
        }
        tables[4].0[500] = SMALL_FLAGS & !1; // Nonzero, but not present.

        let allocator = SharedPagingAllocator::new(security_state().paging_allocator());
        // SAFETY: every table is a distinct, aligned host page. All child pointers refer to
        // `tables`, which stays live until after `restore` drops. The audit only walks these tables.
        let table =
            unsafe { SupervisorPageTable::from_existing(address(&tables[0]), allocator, PagingType::Paging4Level) }
                .unwrap();
        let mut previous = security_state().lock_page_table().replace(table);
        let _restore = Restore(|| *security_state().lock_page_table() = previous.take());
        test();
    }

    #[test]
    #[serial_test::serial]
    fn test_mem_audit_paginates_raw_leaves_by_size() {
        with_audit_page_table(|| {
            let page = |index| {
                MmPageAuditTableEntryCommBuffer::from_bytes(&response(MmPageAuditRequestType::TableEntry, index))
                    .unwrap()
            };
            let first = page(0);
            assert_eq!((first.pte_1g_cnt, first.pte_2m_cnt, first.pte_4k_cnt, first.has_more), (1, 1, 1000, 1));
            assert_eq!((first.pte_1g[0].get(), first.pte_2m[0].get()), (LARGE_1G, LARGE_2M));
            for (i, entry) in first.pte_4k.iter().enumerate() {
                assert_eq!(entry.get(), (i as u64 * 4096) | SMALL_FLAGS);
            }
            let second = page(1);
            assert_eq!((second.pte_1g_cnt, second.pte_2m_cnt, second.pte_4k_cnt, second.has_more), (0, 0, 1, 0));
            assert_eq!(second.pte_4k[0].get(), (1000 * 4096) | SMALL_FLAGS);
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_mem_audit_full_pde_batch_leaves_root_for_next_request() {
        with_audit_page_table(|| {
            let page = |index| {
                let mut bytes = request(MmPageAuditRequestType::PdeEntry as u64, index);
                bytes[16..].fill(0xa5); // Distinguish a written zero (the host CR3 stub) from an untouched slot.
                assert_eq!(invoke(&mut bytes), Status::SUCCESS);
                MmPageAuditPdeEntryCommBuffer::from_bytes(&bytes[16..]).unwrap()
            };
            let first = page(0);
            assert_eq!((first.pde_cnt, first.has_more), (20, 1));
            let second = page(1);
            assert_eq!((second.pde_cnt, second.has_more, second.pde[0].get()), (1, 0, 0));
            let past_end = page(2);
            assert_eq!((past_end.pde_cnt, past_end.has_more), (0, 0));
        });
    }

    #[test]
    fn test_mem_audit_image_batches_skip_other_allocation_hobs() {
        let mut list = RawHobList::new();
        let guid = |i| BinaryGuid::from_bytes(&[i; 16]);
        for i in 0..=MAX_IMG_DATA {
            let base = 0x10_0000 + i as u64 * 0x20_000;
            list.push_struct(allocation_module(patina::pi::guid::HOB_MEMORY_ALLOC_MODULE_GUID, guid(0xff), base));
            let mut module = allocation_module(MM_SUPERVISOR_HOB_MEMORY_ALLOC_MODULE_GUID, guid(i as u8), base);
            module.alloc_descriptor.memory_base_address = base;
            list.push_struct(module);
        }
        let list = list.finish();
        let mut misc = MmPageAuditMiscDataCommBuffer::from_bytes(&[0; MmPageAuditMiscDataCommBuffer::SIZE]).unwrap();
        assert_eq!(misc.fill_entries(0, Hob::Handoff(list.handoff())), (true, MAX_IMG_DATA as u64));
        for (i, image) in misc.mm_images.iter().enumerate() {
            assert_eq!(image.image_guid, *guid(i as u8).as_bytes());
        }
        assert_eq!(misc.fill_entries(1, Hob::Handoff(list.handoff())), (false, 1));
        let last = misc.mm_images[0];
        assert_eq!((last.image_base, last.image_size), (0x10_0000 + MAX_IMG_DATA as u64 * 0x20_000, 0x20_000));
        assert_eq!(last.image_guid, *guid(MAX_IMG_DATA as u8).as_bytes());
    }

    #[test]
    #[serial_test::serial]
    fn test_mem_audit_unblock_second_batch_preserves_owner_and_efi_attributes() {
        let fixture = UnblockedMemoryTracker::new();
        for i in 0..=MAX_UNBLOCKED_REGION {
            let range = MemoryRange::from_pages(0x10_0000 + i as u64 * 0x2000, 2).unwrap();
            let owner = BinaryGuid::from_bytes(&[i as u8; 16]);
            let attrs = if i == MAX_UNBLOCKED_REGION { efi::MEMORY_SP | efi::MEMORY_XP } else { efi::MEMORY_XP };
            let params = MmSupervisorUnblockMemoryParams::new(range, attrs, owner).unwrap();
            fixture.state.lock().add_entry(&params).unwrap();
        }
        let swap =
            || core::mem::swap(&mut *security_state().unblocked_tracker().state.lock(), &mut *fixture.state.lock());
        swap();
        let _restore = Restore(swap);
        let page = |index| {
            MmPageAuditUnblockRegionCommBuffer::from_bytes(&response(MmPageAuditRequestType::UnblockRegion, index))
                .unwrap()
        };
        let first = page(0);
        assert_eq!((first.unblocked_region_count, first.has_more), (20, 1));
        let second = page(1);
        assert_eq!((second.unblocked_region_count, second.has_more), (1, 0));
        let last = second.unblocked_regions[0];
        let desc = last.memory_descriptor;
        assert_eq!(
            (desc.physical_start, desc.number_of_pages, desc.attribute),
            (0x12_8000, 2, efi::MEMORY_SP | efi::MEMORY_XP)
        );
        assert_eq!(last.identifier_guid, [20; 16]);
        let past_end = page(2);
        assert_eq!((past_end.unblocked_region_count, past_end.has_more), (0, 0));
    }

    #[test]
    #[serial_test::serial]
    fn test_mem_audit_missing_page_table_clears_counts_in_reused_buffers() {
        let mut previous = security_state().lock_page_table().take();
        let _restore = Restore(|| *security_state().lock_page_table() = previous.take());
        for kind in [MmPageAuditRequestType::TableEntry, MmPageAuditRequestType::PdeEntry] {
            let mut bytes = request(kind as u64, 0);
            bytes[16..].fill(0xa5);
            assert_eq!(invoke(&mut bytes), Status::SUCCESS);
            if bytes[0] == MmPageAuditRequestType::TableEntry as u8 {
                let page = MmPageAuditTableEntryCommBuffer::from_bytes(&bytes[16..]).unwrap();
                assert_eq!((page.pte_1g_cnt, page.pte_2m_cnt, page.pte_4k_cnt, page.has_more), (0, 0, 0, 0));
            } else {
                let page = MmPageAuditPdeEntryCommBuffer::from_bytes(&bytes[16..]).unwrap();
                assert_eq!((page.pde_cnt, page.has_more), (0, 0));
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_mem_audit_misc_reports_stack_allocations_external_channels_and_image() {
        const CORES: usize = 2;
        const TILE: usize = 0x4000;
        const CPL0: u32 = 0x80_000;
        const CPL3: u64 = 0x20_000;
        let mut fixups = [0; FIXUP32_STACK_CPL0 + 1];
        fixups[FIXUP32_STACK_CPL0] = CPL0 + TILE as u32 - 8;
        let entry = mmi_entry_with(&[], &fixups, &[]);

        // The global allocator and save-state handoff retain these addresses for the test process.
        let ram = Box::leak(Box::new(PageAlignedMemory::new(16 * CORES + 8)));
        let allocator = security_state().page_allocator();
        // SAFETY: `ram` is fresh, exclusively owned, page-aligned and never deallocated.
        unsafe { allocator.init_from_regions(&[MmramRegion::new(ram.range(), false)]).unwrap() };
        let smbases = Box::leak(Box::new([0u64; CORES]));
        for base in &mut *smbases {
            *base = allocator.allocate_pages(16).unwrap();
            // SAFETY: the entry fits at offset 0x8000 of this private 64 KiB SMBASE region.
            unsafe {
                core::ptr::copy_nonoverlapping(entry.as_ptr(), (*base + SMM_HANDLER_OFFSET) as *mut u8, entry.len());
            }
        }
        // SAFETY: `smbases` and the complete 64 KiB regions (including each save-state map) stay readable.
        let info = unsafe { SaveStateInfo::new(CORES, smbases.as_ptr() as u64, entry.len() as u64).unwrap() };
        security_state().set_save_state_info(info);
        let supervisor = Box::leak(Box::new(MmSupervisorCore::new()));
        supervisor.syscall_interface.init(CORES, CPL3, TILE).unwrap();
        assert!(supervisor.set_instance());
        let config = CommBufferConfig {
            supervisor: CommChannel {
                external_address: 0x50_000,
                internal_address: 0x90_000,
                size: 0x3000,
                ..Default::default()
            },
            user: CommChannel {
                external_address: 0x60_000,
                internal_address: 0xa0_000,
                size: 0x2000,
                ..Default::default()
            },
            ..Default::default()
        };
        security_state().set_comm_buffer_config(config);
        let guid = BinaryGuid::from_bytes(&[0x5a; 16]);
        let mut list = RawHobList::new();
        let module = allocation_module(MM_SUPERVISOR_HOB_MEMORY_ALLOC_MODULE_GUID, guid, 0x10_0000);
        list.push_struct(module);
        let list = Box::leak(Box::new(list.finish()));
        init_state().set_user_hob_list(MemoryRange::new(list.as_ptr() as u64, list.byte_len as u64).unwrap());

        let data = MmPageAuditMiscDataCommBuffer::from_bytes(&response(MmPageAuditRequestType::MiscData, 0)).unwrap();
        assert_eq!((data.supervisor_stack_base, data.user_stack_base), (u64::from(CPL0), CPL3));
        assert_eq!((data.supervisor_stack_size, data.user_stack_size), (0x8000, 0x8000));
        assert_eq!((data.supervisor_comm_buffer_base, data.supervisor_comm_buffer_size), (0x50_000, 0x3000));
        assert_eq!((data.user_comm_buffer_base, data.user_comm_buffer_size), (0x60_000, 0x2000));
        assert_eq!((data.mm_images_cnt, data.has_more, data.mm_images[0].image_guid), (1, 0, *guid.as_bytes()));
        assert_eq!(data.max_bit_width, cpuid_physical_address_bits());

        // Past the last CPU the shell still needs the two sizes, but must not consume any stale slots.
        let mmi = MmPageAuditMmiEntryCommBuffer::from_bytes(&response(MmPageAuditRequestType::MmiEntry, 1)).unwrap();
        assert_eq!((mmi.mmi_entry_count, mmi.has_more), (0, 0));
        assert_eq!(
            (mmi.mmi_entry_size, mmi.mmi_save_state_size),
            (entry.len() as u64, SMRAM_SAVE_STATE_MAP_SIZE as u64)
        );
    }
}
