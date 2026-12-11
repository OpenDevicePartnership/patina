//! Defines the `PageFrameNumber` type for representing page aligned addresses as
//! units of 4KB pages.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//! SPDX-License-Identifier: Apache-2.0

use core::fmt;

use super::{UEFI_PAGE_MASK, UEFI_PAGE_SHIFT, error::EfiError};

/// Errors converting or advancing a [`PageFrameNumber`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageFrameNumberError {
    /// The byte address is not aligned to a UEFI page.
    UnalignedAddress,
    /// The resulting byte address does not fit in `usize`.
    AddressOverflow,
}

impl fmt::Display for PageFrameNumberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnalignedAddress => "address is not aligned to a UEFI page",
            Self::AddressOverflow => "page frame address exceeds the address space",
        })
    }
}

impl core::error::Error for PageFrameNumberError {}

impl From<PageFrameNumberError> for EfiError {
    fn from(_: PageFrameNumberError) -> Self {
        Self::InvalidParameter
    }
}

/// A page-aligned address represented in units of 4 KB UEFI pages.
///
/// The corresponding byte address always fits in `usize`. This does not establish that the address
/// is mapped, accessible, non-null, or otherwise valid. It is simply a representation of an address
/// that is guaranteed to be page aligned.
///
/// ```
/// use patina::PageFrameNumber;
///
/// let page = PageFrameNumber::from_base_address(0x3000)?;
/// assert_eq!(page.get(), 3);
/// assert_eq!(page.add_page_count(2)?.as_base_address(), 0x5000);
/// assert_eq!(page.address_at_offset(7)?, 0x3007);
/// # Ok::<(), patina::PageFrameNumberError>(())
/// ```
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageFrameNumber(usize);

impl PageFrameNumber {
    /// Creates a frame number, rejecting values whose byte address would overflow.
    pub const fn new(frame_number: usize) -> Result<Self, PageFrameNumberError> {
        if frame_number > usize::MAX >> UEFI_PAGE_SHIFT {
            Err(PageFrameNumberError::AddressOverflow)
        } else {
            Ok(Self(frame_number))
        }
    }

    /// Converts an aligned byte address without rounding.
    pub const fn from_base_address(address: usize) -> Result<Self, PageFrameNumberError> {
        if address & UEFI_PAGE_MASK != 0 {
            Err(PageFrameNumberError::UnalignedAddress)
        } else {
            Ok(Self(address >> UEFI_PAGE_SHIFT))
        }
    }

    /// Returns the PFN
    pub const fn get(self) -> usize {
        self.0
    }

    /// Returns the corresponding page-aligned byte address.
    pub const fn as_base_address(self) -> usize {
        self.0 << UEFI_PAGE_SHIFT
    }

    /// Returns a raw pointer to the start of the described page.
    ///
    /// The pointer satisfies `T`'s alignment but can be null. Dereferencing it requires the
    /// appropriate mapping, provenance, accessibility, and aliasing guarantees. This does not recover
    /// ownership or replace an allocation's original pointer.
    ///
    /// Types with alignment greater than [`super::UEFI_PAGE_SIZE`] are rejected at compile time.
    ///
    /// ```
    /// use patina::PageFrameNumber;
    ///
    /// #[repr(align(4096))]
    /// struct PageAligned;
    ///
    /// let page = PageFrameNumber::new(1).unwrap();
    /// let pointer = page.as_ptr::<PageAligned>();
    /// assert!(pointer.is_aligned());
    /// assert_eq!(pointer.addr(), page.as_base_address());
    /// ```
    ///
    /// ```compile_fail,E0080
    /// use patina::PageFrameNumber;
    ///
    /// #[repr(align(8192))]
    /// struct Overaligned;
    ///
    /// let page = PageFrameNumber::new(1).unwrap();
    /// let _ = page.as_ptr::<Overaligned>();
    /// ```
    pub fn as_ptr<T>(self) -> *mut T {
        const {
            assert!(core::mem::align_of::<T>() <= super::UEFI_PAGE_SIZE, "T's alignment exceeds the UEFI page size");
        }
        core::ptr::with_exposed_provenance_mut(self.as_base_address())
    }

    /// Advances by a page count, permitting zero as a no-op.
    ///
    /// Returns [`PageFrameNumberError::AddressOverflow`] if the resulting byte address would overflow.
    pub const fn add_page_count(self, page_count: usize) -> Result<Self, PageFrameNumberError> {
        match self.0.checked_add(page_count) {
            Some(frame) => Self::new(frame),
            None => Err(PageFrameNumberError::AddressOverflow),
        }
    }

    /// Returns the byte address at a nonnegative byte offset, which may cross page boundaries.
    ///
    /// The result need not be page aligned. Returns [`PageFrameNumberError::AddressOverflow`] if
    /// the address would overflow.
    pub const fn address_at_offset(self, byte_offset: usize) -> Result<usize, PageFrameNumberError> {
        match self.as_base_address().checked_add(byte_offset) {
            Some(address) => Ok(address),
            None => Err(PageFrameNumberError::AddressOverflow),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_page_frame_number_construction() {
        assert_eq!(PageFrameNumber::new(0).unwrap().as_base_address(), 0);
        assert!(PageFrameNumber::new(0).unwrap().as_ptr::<u8>().is_null());
        assert_eq!(PageFrameNumber::from_base_address(0x3000).unwrap().get(), 3);
        assert_eq!(PageFrameNumber::from_base_address(0x3001), Err(PageFrameNumberError::UnalignedAddress));
        let last = PageFrameNumber::new(usize::MAX >> UEFI_PAGE_SHIFT).unwrap();
        assert_eq!(last.as_base_address(), usize::MAX & !UEFI_PAGE_MASK);
        assert_eq!(
            PageFrameNumber::new((usize::MAX >> UEFI_PAGE_SHIFT) + 1),
            Err(PageFrameNumberError::AddressOverflow)
        );
    }

    #[test]
    fn test_page_frame_number_arithmetic() {
        let first = PageFrameNumber::new(1).unwrap();
        assert_eq!(first.add_page_count(0), Ok(first));
        assert_eq!(first.add_page_count(2).unwrap().as_base_address(), 0x3000);
        assert_eq!(first.address_at_offset(0x1007), Ok(0x2007));
        assert_eq!(first.add_page_count(usize::MAX), Err(PageFrameNumberError::AddressOverflow));
        let last = PageFrameNumber::new(usize::MAX >> UEFI_PAGE_SHIFT).unwrap();
        assert_eq!(last.add_page_count(1), Err(PageFrameNumberError::AddressOverflow));
        assert_eq!(last.address_at_offset(UEFI_PAGE_MASK), Ok(usize::MAX));
        assert_eq!(last.address_at_offset(UEFI_PAGE_MASK + 1), Err(PageFrameNumberError::AddressOverflow));
    }
}
