//! UEFI Global Coherency Domain (GCD) I/O Block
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
pub enum IoBlock {
    Unallocated(dxe_services::IoSpaceDescriptor),
    Allocated(dxe_services::IoSpaceDescriptor),
}

#[derive(Debug)]
pub enum StateTransition {
    Add(dxe_services::GcdIoType),
    Remove,
    Allocate(efi::Handle, Option<efi::Handle>),
    Free,
}

impl IoBlock {
    pub fn merge(&mut self, other: &mut IoBlock) -> bool {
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
    ) -> Result<[Option<IoBlock>; 3], Error> {
        let descriptor: &dxe_services::IoSpaceDescriptor = self.as_ref();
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

    pub fn is_same_state(&self, other: &IoBlock) -> bool {
        matches!((self, other),
          (IoBlock::Unallocated(self_desc), IoBlock::Unallocated(other_desc)) |
          (IoBlock::Allocated(self_desc), IoBlock::Allocated(other_desc))
            if self_desc.io_type == other_desc.io_type
               && self_desc.device_handle == other_desc.device_handle
               && self_desc.image_handle == other_desc.image_handle
        )
    }

    pub fn state_transition(&mut self, transition: StateTransition) -> Result<(), Error> {
        match transition {
            StateTransition::Add(io_type) => self.add_transition(io_type),
            StateTransition::Remove => self.remove_transition(),
            StateTransition::Allocate(image_handle, device_handle) => {
                self.allocate_transition(image_handle, device_handle)
            }
            StateTransition::Free => self.free_transition(),
        }
    }

    pub fn add_transition(&mut self, io_type: dxe_services::GcdIoType) -> Result<(), Error> {
        match self {
            Self::Unallocated(id)
                if id.io_type == dxe_services::GcdIoType::NonExistent
                    && io_type != dxe_services::GcdIoType::NonExistent =>
            {
                id.io_type = io_type;
                Ok(())
            }
            _ => Err(Error::InvalidStateTransition),
        }
    }

    pub fn remove_transition(&mut self) -> Result<(), Error> {
        match self {
            Self::Unallocated(id) if id.io_type != dxe_services::GcdIoType::NonExistent => {
                id.io_type = dxe_services::GcdIoType::NonExistent;
                Ok(())
            }
            _ => Err(Error::InvalidStateTransition),
        }
    }

    pub fn allocate_transition(
        &mut self,
        image_handle: efi::Handle,
        device_handle: Option<efi::Handle>,
    ) -> Result<(), Error> {
        match self {
            Self::Unallocated(id) if id.io_type != dxe_services::GcdIoType::NonExistent => {
                id.image_handle = image_handle;
                if let Some(device_handle) = device_handle {
                    id.device_handle = device_handle;
                }
                *self = Self::Allocated(*id);
                Ok(())
            }
            _ => Err(Error::InvalidStateTransition),
        }
    }

    pub fn free_transition(&mut self) -> Result<(), Error> {
        match self {
            Self::Allocated(id) if id.io_type != dxe_services::GcdIoType::NonExistent => {
                id.image_handle = core::ptr::null_mut();
                id.device_handle = core::ptr::null_mut();
                *self = Self::Unallocated(*id);
                Ok(())
            }
            _ => Err(Error::InvalidStateTransition),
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

impl AsRef<dxe_services::IoSpaceDescriptor> for IoBlock {
    fn as_ref(&self) -> &dxe_services::IoSpaceDescriptor {
        match self {
            IoBlock::Unallocated(msd) | IoBlock::Allocated(msd) => msd,
        }
    }
}

impl AsMut<dxe_services::IoSpaceDescriptor> for IoBlock {
    fn as_mut(&mut self) -> &mut dxe_services::IoSpaceDescriptor {
        match self {
            IoBlock::Unallocated(msd) | IoBlock::Allocated(msd) => msd,
        }
    }
}

#[cfg(test)]
mod io_block_tests {
    use core::panic;

    use super::*;
    use crate::test_support::range;
    use dxe_services::{GcdIoType, IoSpaceDescriptor};

    #[test]
    fn test_blocks_can_merge() {
        let mut block1 = IoBlock::Allocated(IoSpaceDescriptor {
            base_address: 0,
            length: 10,
            io_type: GcdIoType::NonExistent,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });
        let mut block2 = IoBlock::Allocated(IoSpaceDescriptor {
            base_address: 10,
            length: 10,
            io_type: GcdIoType::NonExistent,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });

        // Check we can correctly merge two blocks
        assert!(block1.merge(&mut block2));
        assert_eq!(block1.as_ref().length, 20);
        assert_eq!(block2.as_ref().length, 0);

        let mut block3 = IoBlock::Unallocated(IoSpaceDescriptor {
            base_address: 20,
            length: 10,
            io_type: GcdIoType::NonExistent,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });

        // Check we can't merge two blocks that are different allocation
        // states, even if the addresses line up
        assert!(!block1.merge(&mut block3));
        assert_eq!(block1.len(), 20);
        assert_eq!(block3.len(), 10);
    }

    #[test]
    fn test_blocks_can_split() {
        // Allocated I/O space, so the Free transition used below succeeds.
        let block = IoBlock::Allocated(IoSpaceDescriptor {
            base_address: 10,
            length: 10,
            io_type: GcdIoType::Io,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });

        // Check cannot split if the range is outside the block
        assert_eq!(
            Err(Error::BlockOutsideRange),
            block.clone().split_state_transition(range(5, 10), StateTransition::Free)
        );
        assert_eq!(
            Err(Error::BlockOutsideRange),
            block.clone().split_state_transition(range(15, 10), StateTransition::Free)
        );

        let lengths = |parts: [Option<IoBlock>; 3]| parts.map(|part| part.map(|block| block.len()));

        // Check we can split the block with the same start and end
        let parts = block.clone().split_state_transition(range(10, 10), StateTransition::Free).unwrap();
        assert_eq!(lengths(parts), [None, Some(10), None]);

        // Check we can split the block in half (range at the start)
        let parts = block.clone().split_state_transition(range(10, 5), StateTransition::Free).unwrap();
        assert_eq!(lengths(parts), [None, Some(5), Some(5)]);

        // Check we can split in the middle
        let parts = block.clone().split_state_transition(range(12, 5), StateTransition::Free).unwrap();
        assert_eq!(lengths(parts), [Some(2), Some(5), Some(3)]);

        // Check we can split the block in half (range at the end)
        let parts = block.clone().split_state_transition(range(15, 5), StateTransition::Free).unwrap();
        assert_eq!(lengths(parts), [Some(5), Some(5), None]);
    }

    #[test]
    fn test_abort_split_transition() {
        let mut block = IoBlock::Allocated(IoSpaceDescriptor {
            base_address: 10,
            length: 10,
            io_type: GcdIoType::NonExistent,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });
        let block_check = block;

        // Test recover from failed transition `Same`
        let status = block.split_state_transition(range(10, 10), StateTransition::Add(GcdIoType::Io));
        assert_eq!(status, Err(Error::InvalidStateTransition));
        assert_eq!(block, block_check);

        // Test recover from failed transition `Before`
        let status = block.split_state_transition(range(10, 5), StateTransition::Free);
        assert_eq!(status, Err(Error::InvalidStateTransition));
        assert_eq!(block, block_check);

        // Test recover from failed transition `After`
        let status = block.split_state_transition(range(15, 5), StateTransition::Allocate(core::ptr::null_mut(), None));
        assert_eq!(status, Err(Error::InvalidStateTransition));
        assert_eq!(block, block_check);

        // Test recover from failed transition `Middle`
        let status = block.split_state_transition(range(12, 5), StateTransition::Remove);
        assert_eq!(status, Err(Error::InvalidStateTransition));
        assert_eq!(block, block_check);
    }

    #[test]
    fn test_transition_types() {
        let block = IoBlock::Unallocated(IoSpaceDescriptor {
            base_address: 50,
            length: 50,
            io_type: GcdIoType::NonExistent,
            device_handle: core::ptr::null_mut(),
            image_handle: core::ptr::null_mut(),
        });

        // Test add transition
        if let Ok([None, Some(b1), Some(b2)]) =
            block.clone().split_state_transition(range(50, 25), StateTransition::Add(GcdIoType::Io))
        {
            assert_eq!(b1.as_ref().io_type, GcdIoType::Io);
            assert_eq!(b2.as_ref().io_type, GcdIoType::NonExistent);
        } else {
            panic!("Expected Ok. Test add transition failed.");
        }

        // Test remove transition
        let mut b1 = block;
        b1.as_mut().io_type = GcdIoType::Io;
        if let Ok([None, Some(b1), Some(b2)]) = b1.split_state_transition(range(50, 25), StateTransition::Remove) {
            assert_eq!(b1.as_ref().io_type, GcdIoType::NonExistent);
            assert_eq!(b2.as_ref().io_type, GcdIoType::Io);
        } else {
            panic!("Expected Ok. Test remove transition failed.");
        }

        // Test allocate transition
        let mut b1 = block;
        b1.as_mut().io_type = GcdIoType::Io;
        if let Ok([None, Some(b1), Some(b2)]) = b1.split_state_transition(
            range(50, 25),
            StateTransition::Allocate(core::ptr::null_mut(), Some(1 as efi::Handle)),
        ) {
            match (b1, b2) {
                (
                    IoBlock::Allocated(IoSpaceDescriptor { base_address: 50, length: 25, .. }),
                    IoBlock::Unallocated(IoSpaceDescriptor { base_address: 75, length: 25, .. }),
                ) => {}
                _ => panic!("Expected Allocated, Unallocated"),
            }
        } else {
            panic!("Expected Ok. Test allocate transition failed.");
        }

        // Test free transition
        let mut b1 = IoBlock::Allocated(*block.clone().as_ref());
        b1.as_mut().io_type = GcdIoType::Io;
        if let Ok([None, Some(b1), Some(b2)]) = b1.split_state_transition(range(50, 25), StateTransition::Free) {
            match (b1, b2) {
                (
                    IoBlock::Unallocated(IoSpaceDescriptor { base_address: 50, length: 25, .. }),
                    IoBlock::Allocated(IoSpaceDescriptor { base_address: 75, length: 25, .. }),
                ) => {}
                _ => panic!("Expected Unallocated, Allocated"),
            }
        } else {
            panic!("Expected Ok. Test free transition failed.");
        }
    }
}
