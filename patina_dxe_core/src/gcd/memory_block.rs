//! UEFI Global Coherency Domain (GCD) Memory Block
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::fmt::Debug;

use patina::MemoryRange;
use patina::pi::dxe_services;
use patina::standard::efi;

use crate::error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidStateTransition,
    BlockOutsideRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryBlock {
    Unallocated(dxe_services::MemorySpaceDescriptor),
    Allocated(dxe_services::MemorySpaceDescriptor),
}

pub enum StateTransition {
    Add(dxe_services::GcdMemoryType, u64, u64),
    Remove,
    Allocate(efi::Handle, Option<efi::Handle>),
    AllocateRespectingOwnership(efi::Handle, Option<efi::Handle>),
    Free,
    FreePreservingOwnership,
    SetAttributes(u64),
    SetCapabilities(u64),
}

impl Debug for StateTransition {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            StateTransition::Add(memory_type, capabilities, attributes) => f
                .debug_struct("Add")
                .field("memory_type", memory_type)
                .field("capabilities", &format_args!("{capabilities:#X}"))
                .field("attributes", &format_args!("{attributes:#X}"))
                .finish(),
            StateTransition::Remove => f.debug_struct("Remove").finish(),
            StateTransition::Allocate(image_handle, device_handle) => f
                .debug_struct("Allocate")
                .field("image_handle", image_handle)
                .field("device_handle", device_handle)
                .finish(),
            StateTransition::AllocateRespectingOwnership(image_handle, device_handle) => f
                .debug_struct("AllocateRespectingOwnership")
                .field("image_handle", image_handle)
                .field("device_handle", device_handle)
                .finish(),
            StateTransition::Free => f.debug_struct("Free").finish(),
            StateTransition::FreePreservingOwnership => f.debug_struct("FreePreservingOwnership").finish(),
            StateTransition::SetAttributes(attributes) => {
                f.debug_struct("SetAttributes").field("attributes", &format_args!("{attributes:#X}")).finish()
            }
            StateTransition::SetCapabilities(capabilities) => {
                f.debug_struct("SetCapabilities").field("capabilities", &format_args!("{capabilities:#X}")).finish()
            }
        }
    }
}

impl MemoryBlock {
    pub fn merge(&mut self, other: &mut MemoryBlock) -> bool {
        if self.is_same_state(other) && self.end() == other.start() {
            self.as_mut().length += other.as_ref().length;
            other.as_mut().length = 0;
            true
        } else {
            false
        }
    }

    fn set_range(&mut self, range: MemoryRange) {
        let (base_address, length) = range.into_parts();
        self.as_mut().base_address = base_address;
        self.as_mut().length = length;
    }

    /// Splits the block at the edges of `range` and applies `transition` to the part inside `range`.
    ///
    /// Returns the parts below, inside, and above `range`, as `[before, middle, after]`. `before` and `after` are
    /// `None` when `range` reaches that edge of the block, and `middle` is always present. The block itself keeps its
    /// base address and becomes the lowest part. If the transition fails, the parts are merged back into the block.
    ///
    /// ## Errors
    ///
    /// [`Error::BlockOutsideRange`] if the block does not contain `range`, or the error from the transition.
    pub fn split_state_transition(
        &mut self,
        range: MemoryRange,
        transition: StateTransition,
    ) -> Result<[Option<MemoryBlock>; 3], Error> {
        let descriptor: &dxe_services::MemorySpaceDescriptor = self.as_ref();
        let Ok(block) = MemoryRange::try_from(descriptor) else {
            return Err(Error::BlockOutsideRange);
        };
        if !block.contains_range(&range) {
            return Err(Error::BlockOutsideRange);
        }

        // Split the block into the parts below, inside, and above the range, and apply the transition to the part
        // inside. If the transition fails, merge the parts back together.
        match block.split_by(&range) {
            [None, _, None] => {
                self.state_transition(transition)?;
                Ok([None, Some(*self), None])
            }
            [None, _, Some(after)] => {
                let mut next = *self;
                self.set_range(range);
                next.set_range(after);
                if let Err(e) = self.state_transition(transition) {
                    self.merge(&mut next);
                    error!(e);
                }
                Ok([None, Some(*self), Some(next)])
            }
            [Some(before), _, None] => {
                let mut next = *self;
                self.set_range(before);
                next.set_range(range);
                if let Err(e) = next.state_transition(transition) {
                    self.merge(&mut next);
                    error!(e);
                }
                Ok([Some(*self), Some(next), None])
            }
            [Some(before), _, Some(after)] => {
                let mut next = *self;
                let mut last = *self;
                self.set_range(before);
                next.set_range(range);
                last.set_range(after);
                if let Err(e) = next.state_transition(transition) {
                    next.merge(&mut last);
                    self.merge(&mut next);
                    error!(e);
                }
                Ok([Some(*self), Some(next), Some(last)])
            }
        }
    }

    pub fn is_same_state(&self, other: &MemoryBlock) -> bool {
        matches!((self, other),
          (MemoryBlock::Unallocated(self_desc), MemoryBlock::Unallocated(other_desc)) |
          (MemoryBlock::Allocated(self_desc), MemoryBlock::Allocated(other_desc))
            if self_desc.memory_type == other_desc.memory_type
              && self_desc.attributes == other_desc.attributes
              && self_desc.capabilities == other_desc.capabilities
              && self_desc.device_handle == other_desc.device_handle
              && self_desc.image_handle == other_desc.image_handle
        )
    }

    pub fn state_transition(&mut self, transition: StateTransition) -> Result<(), Error> {
        match transition {
            StateTransition::Add(memory_type, capabilities, attributes) => {
                self.add_transition(memory_type, capabilities, attributes)
            }
            StateTransition::Remove => self.remove_transition(),
            StateTransition::Allocate(image_handle, device_handle) => {
                self.allocate_transition(image_handle, device_handle, false)
            }
            StateTransition::AllocateRespectingOwnership(image_handle, device_handle) => {
                self.allocate_transition(image_handle, device_handle, true)
            }
            StateTransition::Free => self.free_transition(false),
            StateTransition::FreePreservingOwnership => self.free_transition(true),
            StateTransition::SetAttributes(attributes) => self.attribute_transition(attributes),
            StateTransition::SetCapabilities(capabilities) => self.capabilities_transition(capabilities),
        }
    }

    pub fn add_transition(
        &mut self,
        memory_type: dxe_services::GcdMemoryType,
        capabilities: u64,
        attributes: u64,
    ) -> Result<(), Error> {
        match self {
            Self::Unallocated(md)
                if md.memory_type == dxe_services::GcdMemoryType::NonExistent
                    && memory_type != dxe_services::GcdMemoryType::NonExistent =>
            {
                md.memory_type = memory_type;
                md.capabilities = capabilities;
                md.attributes = attributes;
                Ok(())
            }
            _ => {
                log::error!(
                    "Invalid GCD state transition: Add({memory_type:?}) requires an unallocated NonExistent block and \
                     a non-NonExistent target type. Block: {self:#x?}"
                );
                Err(Error::InvalidStateTransition)
            }
        }
    }

    pub fn remove_transition(&mut self) -> Result<(), Error> {
        match self {
            Self::Unallocated(md) if md.memory_type != dxe_services::GcdMemoryType::NonExistent => {
                md.memory_type = dxe_services::GcdMemoryType::NonExistent;
                md.capabilities = 0;
                Ok(())
            }
            _ => {
                log::error!(
                    "Invalid GCD state transition: Remove requires an unallocated, non-NonExistent block. \
                     Block: {self:#x?}"
                );
                Err(Error::InvalidStateTransition)
            }
        }
    }

    /// Returns whether this block can be allocated by the image, optionally respecting its existing owner.
    pub fn can_allocate(&self, image_handle: efi::Handle, respect_ownership: bool) -> bool {
        matches!(self, Self::Unallocated(descriptor)
            if !matches!(descriptor.memory_type,
                dxe_services::GcdMemoryType::NonExistent | dxe_services::GcdMemoryType::Unaccepted)
                && (!respect_ownership || descriptor.image_handle.is_null() || descriptor.image_handle == image_handle))
    }

    pub fn allocate_transition(
        &mut self,
        image_handle: efi::Handle,
        device_handle: Option<efi::Handle>,
        respect_ownership: bool,
    ) -> Result<(), Error> {
        if !self.can_allocate(image_handle, respect_ownership) {
            return Err(Error::InvalidStateTransition);
        }
        match self {
            Self::Unallocated(md) => {
                md.image_handle = image_handle;
                if let Some(device_handle) = device_handle {
                    md.device_handle = device_handle;
                }

                *self = Self::Allocated(*md);
                Ok(())
            }
            Self::Allocated(_) => Err(Error::InvalidStateTransition),
        }
    }

    pub fn free_transition(&mut self, preserve_ownership: bool) -> Result<(), Error> {
        match self {
            Self::Allocated(md) if md.memory_type != dxe_services::GcdMemoryType::NonExistent => {
                if !preserve_ownership {
                    md.image_handle = core::ptr::null_mut();
                }
                md.device_handle = core::ptr::null_mut();
                *self = Self::Unallocated(*md);
                Ok(())
            }
            _ => {
                log::error!(
                    "Invalid GCD state transition: Free requires an allocated, Existent block. Block: {self:#x?}"
                );
                Err(Error::InvalidStateTransition)
            }
        }
    }

    pub fn attribute_transition(&mut self, attributes: u64) -> Result<(), Error> {
        match self {
            Self::Allocated(md) | Self::Unallocated(md)
                if md.memory_type != dxe_services::GcdMemoryType::NonExistent =>
            {
                if (md.capabilities | attributes) == md.capabilities {
                    md.attributes = attributes;
                    Ok(())
                } else {
                    log::error!(
                        "Invalid GCD state transition: SetAttributes({attributes:#x}) requests attributes not present \
                         in the block capabilities {:#x}. Block: {md:#x?}",
                        md.capabilities
                    );
                    Err(Error::InvalidStateTransition)
                }
            }
            _ => {
                log::error!(
                    "Invalid GCD state transition: SetAttributes({attributes:#x}) requires a non-NonExistent block. \
                     Block: {self:#x?}"
                );
                Err(Error::InvalidStateTransition)
            }
        }
    }

    pub fn capabilities_transition(&mut self, capabilities: u64) -> Result<(), Error> {
        match self {
            Self::Allocated(md) | Self::Unallocated(md)
                if md.memory_type != dxe_services::GcdMemoryType::NonExistent =>
            {
                if (capabilities & md.attributes) == md.attributes {
                    md.capabilities = capabilities;
                    Ok(())
                } else {
                    //
                    // Current attributes must still be supported with new capabilities
                    //
                    log::error!(
                        "Invalid GCD state transition: SetCapabilities({capabilities:#x}) does not support the \
                         current block attributes {:#x}. Block: {md:#x?}",
                        md.attributes
                    );
                    Err(Error::InvalidStateTransition)
                }
            }
            _ => {
                log::error!(
                    "Invalid GCD state transition: SetCapabilities({capabilities:#x}) requires a non-NonExistent \
                     block. Block: {self:#x?}"
                );
                Err(Error::InvalidStateTransition)
            }
        }
    }

    pub fn start(&self) -> usize {
        self.as_ref().base_address as usize
    }

    pub fn end(&self) -> usize {
        (self.as_ref().base_address + self.as_ref().length) as usize
    }

    pub fn len(&self) -> usize {
        self.as_ref().length as usize
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AsRef<dxe_services::MemorySpaceDescriptor> for MemoryBlock {
    fn as_ref(&self) -> &dxe_services::MemorySpaceDescriptor {
        match self {
            MemoryBlock::Unallocated(msd) | MemoryBlock::Allocated(msd) => msd,
        }
    }
}

impl AsMut<dxe_services::MemorySpaceDescriptor> for MemoryBlock {
    fn as_mut(&mut self) -> &mut dxe_services::MemorySpaceDescriptor {
        match self {
            MemoryBlock::Unallocated(msd) | MemoryBlock::Allocated(msd) => msd,
        }
    }
}

#[cfg(test)]
mod memory_block_tests {
    use super::*;
    use dxe_services::{GcdMemoryType, MemorySpaceDescriptor};

    #[test]
    fn test_gcd_allocation_eligibility_matches_transition() {
        for memory_type in [
            GcdMemoryType::NonExistent,
            GcdMemoryType::Unaccepted,
            GcdMemoryType::SystemMemory,
            GcdMemoryType::Reserved,
            GcdMemoryType::MemoryMappedIo,
        ] {
            for allocated in [false, true] {
                for owner in [0, 1, 2] {
                    for respect_ownership in [false, true] {
                        let descriptor = MemorySpaceDescriptor {
                            base_address: 0x1000,
                            length: 0x1000,
                            memory_type,
                            attributes: 0,
                            capabilities: 0,
                            device_handle: 3 as efi::Handle,
                            image_handle: owner as efi::Handle,
                        };
                        let block = if allocated {
                            MemoryBlock::Allocated(descriptor)
                        } else {
                            MemoryBlock::Unallocated(descriptor)
                        };
                        let expected = !allocated
                            && !matches!(memory_type, GcdMemoryType::NonExistent | GcdMemoryType::Unaccepted)
                            && (!respect_ownership || owner == 0 || owner == 1);
                        assert_eq!(block.can_allocate(1 as efi::Handle, respect_ownership), expected);
                        let mut transitioned = block;
                        let result = transitioned.allocate_transition(1 as efi::Handle, None, respect_ownership);
                        if expected {
                            assert_eq!(result, Ok(()));
                            assert!(matches!(transitioned, MemoryBlock::Allocated(_)));
                            assert_eq!(transitioned.as_ref().image_handle, 1 as efi::Handle);
                            assert_eq!(transitioned.as_ref().device_handle, descriptor.device_handle);
                        } else {
                            assert_eq!(result, Err(Error::InvalidStateTransition));
                            assert_eq!(transitioned, block);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_transition_types() {
        let block = MemoryBlock::Unallocated(MemorySpaceDescriptor {
            base_address: 0,
            length: 0,
            memory_type: GcdMemoryType::NonExistent,
            attributes: 0,
            capabilities: 0,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });

        // Test add_transition
        let mut b1 = block;
        b1.state_transition(StateTransition::Add(GcdMemoryType::MemoryMappedIo, 0, 0)).unwrap();
        assert_eq!(b1.as_ref().memory_type, GcdMemoryType::MemoryMappedIo);

        // test remove transition
        let mut b2 = b1;
        b2.state_transition(StateTransition::Remove).unwrap();
        assert_eq!(b2.as_ref().memory_type, GcdMemoryType::NonExistent);

        // test allocate transition
        let mut b3 = block;
        b3.as_mut().memory_type = GcdMemoryType::MemoryMappedIo;
        b3.state_transition(StateTransition::Allocate(core::ptr::null_mut(), None)).unwrap();
        match b3 {
            MemoryBlock::Allocated(md) => {
                assert_eq!(md.image_handle, core::ptr::null_mut());
                assert_eq!(md.device_handle, core::ptr::null_mut());
            }
            MemoryBlock::Unallocated(_) => panic!("Expected Allocated"),
        }

        // test free transition
        let mut b4 = b3;
        b4.state_transition(StateTransition::Free).unwrap();
        match b4 {
            MemoryBlock::Unallocated(md) => {
                assert_eq!(md.image_handle, core::ptr::null_mut());
                assert_eq!(md.device_handle, core::ptr::null_mut());
            }
            MemoryBlock::Allocated(_) => panic!("Expected Unallocated"),
        }

        // test capabilities transition
        let mut b5 = block;
        b5.as_mut().memory_type = GcdMemoryType::MemoryMappedIo;
        b5.as_mut().attributes = 0b11;
        b5.as_mut().capabilities = 0b111;

        // Attributes before extending capabilities should fail
        assert!(b5.state_transition(StateTransition::SetAttributes(0b1111)).is_err());

        b5.state_transition(StateTransition::SetCapabilities(0b1111)).unwrap();
        assert_eq!(b5.as_ref().capabilities, 0b1111);

        // test attribute transition
        b5.as_mut().memory_type = GcdMemoryType::MemoryMappedIo;

        b5.state_transition(StateTransition::SetAttributes(0b1111)).unwrap();
        assert_eq!(b5.as_ref().attributes, 0b1111);

        // Reducing capabilities when attributes are more should fail
        assert!(b5.state_transition(StateTransition::SetCapabilities(0b1011)).is_err());

        // Memory type must not be NonExistent to set the attributes or capabilities
        let mut b7 = block;
        assert!(b7.state_transition(StateTransition::SetAttributes(0b1111)).is_err());
        assert!(b7.state_transition(StateTransition::SetCapabilities(0b1111)).is_err());
    }
}
