//! A [`MemoryRange`] of whole UEFI pages: its base and size are multiples of [`UEFI_PAGE_SIZE`].
//!
//! [`PageAlignedMemoryRange`] has the methods of [`MemoryRange`], and the ones that build a range return a page
//! aligned range. It is a separate type: it converts into a `MemoryRange` only explicitly, with `From`.
//!
//! ## Example
//!
//! ```rust
//! use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
//!
//! let pages = PageAlignedMemoryRange::from_pages(0x1000, 2)?;
//! assert_eq!(pages.end(), 0x3000);
//! assert!(pages.contains(0x2fff));
//!
//! let range: MemoryRange = pages.into();
//! assert_eq!(range, MemoryRange::new(0x1000, 0x2000)?);
//!
//! let unaligned = MemoryRange::new(0x1800, 0x1000)?;
//! assert_eq!(PageAlignedMemoryRange::try_from(unaligned), Err(MemoryRangeError::InvalidAlignment));
//! let outward = unaligned.align_outward()?;
//! assert_eq!(outward.range(), MemoryRange::new(0x1000, 0x2000)?);
//! # Ok::<(), MemoryRangeError>(())
//! ```
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{
    borrow::Borrow,
    fmt,
    num::NonZeroU64,
    ops::{Range, RangeInclusive},
};

use crate::base::{
    UEFI_PAGE_SIZE,
    memory_range::{Coverage, MemoryRange, MemoryRangeError},
};

/// A [`MemoryRange`] whose base and size are multiples of [`UEFI_PAGE_SIZE`], so it covers whole UEFI pages.
///
/// It has the methods of [`MemoryRange`]. Methods that take another range take a `PageAlignedMemoryRange`, and methods
/// that build a range return one, failing with [`MemoryRangeError::InvalidAlignment`] when an argument breaks the
/// alignment. To mix it with a plain range, convert it explicitly with `MemoryRange::from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageAlignedMemoryRange(MemoryRange);

impl PageAlignedMemoryRange {
    /// The alignment of the base and size, [`UEFI_PAGE_SIZE`] as a `u64`.
    pub(crate) const ALIGNMENT: u64 = UEFI_PAGE_SIZE as u64;

    /// Creates a page aligned range of `size` bytes starting at `base`.
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRangeError};
    /// let range = PageAlignedMemoryRange::new(0x1000, 0x2000)?;
    /// assert_eq!((range.base(), range.size()), (0x1000, 0x2000));
    /// assert_eq!(PageAlignedMemoryRange::new(0x1800, 0x1000), Err(MemoryRangeError::InvalidAlignment));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::new`], or [`MemoryRangeError::InvalidAlignment`] if `base` or `size` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn new(base: u64, size: u64) -> Result<Self, MemoryRangeError> {
        match MemoryRange::new(base, size) {
            Ok(range) => Self::from_range(range),
            Err(err) => Err(err),
        }
    }

    /// Creates a page aligned range of `pages` UEFI pages starting at `base`.
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRangeError};
    /// let range = PageAlignedMemoryRange::from_pages(0x4000, 3)?;
    /// assert_eq!((range.base(), range.pages()), (0x4000, 3));
    /// assert_eq!(PageAlignedMemoryRange::from_pages(0x4800, 3), Err(MemoryRangeError::InvalidAlignment));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::from_pages`], or [`MemoryRangeError::InvalidAlignment`] if the range is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn from_pages(base: u64, pages: u64) -> Result<Self, MemoryRangeError> {
        match MemoryRange::from_pages(base, pages) {
            Ok(range) => Self::from_range(range),
            Err(err) => Err(err),
        }
    }

    /// Returns the range as a plain [`MemoryRange`]. The same as `MemoryRange::from`, but usable in `const` contexts.
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let range = PageAlignedMemoryRange::new(0x1000, 0x1000)?;
    /// assert_eq!(range.range(), MemoryRange::new(0x1000, 0x1000)?);
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    pub const fn range(&self) -> MemoryRange {
        self.0
    }

    /// Checks the alignment of `range` and wraps it.
    const fn from_range(range: MemoryRange) -> Result<Self, MemoryRangeError> {
        let mask = Self::ALIGNMENT - 1;
        if range.base() & mask != 0 || range.size() & mask != 0 {
            return Err(MemoryRangeError::InvalidAlignment);
        }
        Ok(Self(range))
    }

    /// Checks the alignment of a range that a [`MemoryRange`] method built from `self`, and wraps it.
    const fn wrap(result: Result<MemoryRange, MemoryRangeError>) -> Result<Self, MemoryRangeError> {
        match result {
            Ok(range) => Self::from_range(range),
            Err(err) => Err(err),
        }
    }

    /// Wraps one part of `self` that [`MemoryRange::split_by`] cut at the edges of another range.
    ///
    /// The alignment is not checked again: `self` and the other range are both page aligned, so every cut falls on a
    /// page boundary and each part is page aligned too.
    const fn wrap_part(part: Option<MemoryRange>) -> Option<Self> {
        match part {
            Some(range) => Some(Self(range)),
            None => None,
        }
    }

    /// Returns the first address. See [`MemoryRange::base`].
    pub const fn base(&self) -> u64 {
        self.0.base()
    }

    /// Returns the size in bytes. See [`MemoryRange::size`].
    pub const fn size(&self) -> u64 {
        self.0.size()
    }

    /// Returns the number of UEFI pages the range covers. See [`MemoryRange::pages`].
    pub const fn pages(&self) -> u64 {
        self.0.pages()
    }

    /// Returns `(base, size)`. See [`MemoryRange::into_parts`].
    pub const fn into_parts(self) -> (u64, u64) {
        self.0.into_parts()
    }

    /// Returns the exclusive end, the address one past the last byte. See [`MemoryRange::end`].
    pub const fn end(&self) -> u64 {
        self.0.end()
    }

    /// Returns the inclusive end, the last address in the range. See [`MemoryRange::last`].
    pub const fn last(&self) -> u64 {
        self.0.last()
    }

    /// Returns whether `address` is in the range. See [`MemoryRange::contains`].
    pub const fn contains(&self, address: u64) -> bool {
        self.0.contains(address)
    }

    /// Returns whether `other` lies entirely inside this range. See [`MemoryRange::contains_range`].
    pub const fn contains_range(&self, other: &Self) -> bool {
        self.0.contains_range(&other.0)
    }

    /// Returns whether the ranges share at least one byte. See [`MemoryRange::overlaps`].
    pub const fn overlaps(&self, other: &Self) -> bool {
        self.0.overlaps(&other.0)
    }

    /// Returns whether one range ends where the other starts. See [`MemoryRange::is_adjacent`].
    pub const fn is_adjacent(&self, other: &Self) -> bool {
        self.0.is_adjacent(&other.0)
    }

    /// Returns whether the base and size are multiples of `align`. See [`MemoryRange::is_aligned`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::is_aligned`].
    pub const fn is_aligned(&self, align: u64) -> Result<bool, MemoryRangeError> {
        self.0.is_aligned(align)
    }

    /// Returns whether the size is a power of two and the base is a multiple of it. See
    /// [`MemoryRange::is_naturally_aligned`].
    pub const fn is_naturally_aligned(&self) -> bool {
        self.0.is_naturally_aligned()
    }

    /// Returns the bytes both ranges share. See [`MemoryRange::intersection`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::intersection`].
    pub const fn intersection(&self, other: &Self) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.intersection(&other.0))
    }

    /// Returns the range covering both ranges. See [`MemoryRange::union`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::union`].
    pub const fn union(&self, other: &Self) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.union(&other.0))
    }

    /// Returns the parts of this range below, inside and above `other`. See [`MemoryRange::split_by`].
    pub const fn split_by(&self, other: &Self) -> [Option<Self>; 3] {
        let [below, inside, above] = self.0.split_by(&other.0);
        [Self::wrap_part(below), Self::wrap_part(inside), Self::wrap_part(above)]
    }

    /// Returns the range grown by `additional` bytes at the end. See [`MemoryRange::extend`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::extend`], or [`MemoryRangeError::InvalidAlignment`] if `additional` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn extend(&self, additional: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.extend(additional))
    }

    /// Returns a range with the same base and `size` bytes. See [`MemoryRange::with_size`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::with_size`], or [`MemoryRangeError::InvalidAlignment`] if `size` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn with_size(&self, size: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.with_size(size))
    }

    /// Returns the range without its first `bytes` bytes. See [`MemoryRange::trim_base`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::trim_base`], or [`MemoryRangeError::InvalidAlignment`] if `bytes` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn trim_base(&self, bytes: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.trim_base(bytes))
    }

    /// Returns the range without its last `bytes` bytes. See [`MemoryRange::trim_end`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::trim_end`], or [`MemoryRangeError::InvalidAlignment`] if `bytes` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn trim_end(&self, bytes: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.trim_end(bytes))
    }

    /// Returns the part of the range from `address` on. See [`MemoryRange::trim_base_to`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::trim_base_to`], or [`MemoryRangeError::InvalidAlignment`] if `address` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn trim_base_to(&self, address: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.trim_base_to(address))
    }

    /// Returns the part of the range before `address`. See [`MemoryRange::trim_end_to`].
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let pages = PageAlignedMemoryRange::new(0x1000, 0x3000)?;
    /// assert_eq!(pages.trim_end_to(0x3000), PageAlignedMemoryRange::new(0x1000, 0x2000));
    /// assert_eq!(pages.trim_end_to(0x2800), Err(MemoryRangeError::InvalidAlignment));
    /// // Convert first for a result that is not aligned.
    /// assert_eq!(MemoryRange::from(pages).trim_end_to(0x2800), MemoryRange::new(0x1000, 0x1800));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::trim_end_to`], or [`MemoryRangeError::InvalidAlignment`] if `address` is not a
    /// multiple of [`UEFI_PAGE_SIZE`].
    pub const fn trim_end_to(&self, address: u64) -> Result<Self, MemoryRangeError> {
        Self::wrap(self.0.trim_end_to(address))
    }

    /// Returns the addresses from the base up to the end, `step` bytes apart. See [`MemoryRange::step_by`].
    pub fn step_by(&self, step: NonZeroU64) -> impl Iterator<Item = u64> + use<> {
        self.0.step_by(step)
    }

    /// Returns the range from the lowest base to the highest end. See [`MemoryRange::collapse`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::collapse`].
    pub fn collapse<I>(ranges: I) -> Result<Self, MemoryRangeError>
    where
        I: IntoIterator,
        I::Item: Borrow<Self>,
    {
        Self::wrap(MemoryRange::collapse(ranges.into_iter().map(|range| range.borrow().0)))
    }

    /// Returns the range the ranges cover when they leave no gap. See [`MemoryRange::coalesce`].
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange::coalesce`].
    pub fn coalesce<I>(ranges: I) -> Result<Self, MemoryRangeError>
    where
        I: IntoIterator,
        I::IntoIter: Clone,
        I::Item: Borrow<Self>,
    {
        Self::wrap(MemoryRange::coalesce(ranges.into_iter().map(|range| range.borrow().0)))
    }

    /// Returns the first two ranges that overlap. See [`MemoryRange::find_overlap`].
    pub fn find_overlap<I>(ranges: I) -> Option<(Self, Self)>
    where
        I: IntoIterator,
        I::IntoIter: Clone,
        I::Item: Borrow<Self>,
    {
        MemoryRange::find_overlap(ranges.into_iter().map(|range| range.borrow().0))
            .map(|(first, second)| (Self(first), Self(second)))
    }

    /// Returns how much of this range the ranges cover. See [`MemoryRange::coverage`].
    pub fn coverage<I>(&self, ranges: I) -> Coverage
    where
        I: IntoIterator,
        I::IntoIter: Clone,
        I::Item: Borrow<Self>,
    {
        self.0.coverage(ranges.into_iter().map(|range| range.borrow().0))
    }
}

impl From<PageAlignedMemoryRange> for MemoryRange {
    /// Converts the page aligned range to a plain [`MemoryRange`]. This cannot fail.
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let pages = PageAlignedMemoryRange::from_pages(0x1000, 1)?;
    /// assert_eq!(MemoryRange::from(pages), MemoryRange::new(0x1000, 0x1000)?);
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    fn from(range: PageAlignedMemoryRange) -> Self {
        range.0
    }
}

impl TryFrom<MemoryRange> for PageAlignedMemoryRange {
    type Error = MemoryRangeError;

    /// Converts a [`MemoryRange`] that is already aligned to [`UEFI_PAGE_SIZE`].
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let pages: PageAlignedMemoryRange = MemoryRange::new(0x1000, 0x1000)?.try_into()?;
    /// assert_eq!(pages.pages(), 1);
    /// let unaligned = MemoryRange::new(0x1000, 0x800)?;
    /// assert_eq!(PageAlignedMemoryRange::try_from(unaligned), Err(MemoryRangeError::InvalidAlignment));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// [`MemoryRangeError::InvalidAlignment`] if the base or the size is not a multiple of [`UEFI_PAGE_SIZE`].
    fn try_from(range: MemoryRange) -> Result<Self, Self::Error> {
        Self::from_range(range)
    }
}

impl TryFrom<Range<u64>> for PageAlignedMemoryRange {
    type Error = MemoryRangeError;

    /// Converts `start..end` when both ends are multiples of [`UEFI_PAGE_SIZE`].
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let pages = PageAlignedMemoryRange::try_from(0x1000..0x3000)?;
    /// assert_eq!(pages.range(), MemoryRange::new(0x1000, 0x2000)?);
    /// assert_eq!(PageAlignedMemoryRange::try_from(0x1000..0x1800), Err(MemoryRangeError::InvalidAlignment));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange`]'s conversion from a `Range<u64>`, and [`MemoryRangeError::InvalidAlignment`] if
    /// `start` or `end` is not a multiple of [`UEFI_PAGE_SIZE`].
    fn try_from(range: Range<u64>) -> Result<Self, Self::Error> {
        MemoryRange::try_from(range).and_then(Self::from_range)
    }
}

impl TryFrom<RangeInclusive<u64>> for PageAlignedMemoryRange {
    type Error = MemoryRangeError;

    /// Converts `first..=last` when `first` and `last + 1` are multiples of [`UEFI_PAGE_SIZE`].
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRange, MemoryRangeError};
    /// let pages = PageAlignedMemoryRange::try_from(0x1000..=0x2FFF)?;
    /// assert_eq!(pages.range(), MemoryRange::new(0x1000, 0x2000)?);
    /// assert_eq!(PageAlignedMemoryRange::try_from(0x1000..=0x1FFE), Err(MemoryRangeError::InvalidAlignment));
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    ///
    /// ## Errors
    ///
    /// The errors of [`MemoryRange`]'s conversion from a `RangeInclusive<u64>`, and
    /// [`MemoryRangeError::InvalidAlignment`] if the range does not start and end on a page boundary.
    fn try_from(range: RangeInclusive<u64>) -> Result<Self, Self::Error> {
        MemoryRange::try_from(range).and_then(Self::from_range)
    }
}

impl fmt::Display for PageAlignedMemoryRange {
    /// Formats the same way as [`MemoryRange`].
    ///
    /// ```rust
    /// # use patina::{PageAlignedMemoryRange, MemoryRangeError};
    /// let range = PageAlignedMemoryRange::new(0x1000, 0x1000)?;
    /// assert_eq!(range.to_string(), "[0x1000..0x1FFF] (0x1000 bytes)");
    /// # Ok::<(), MemoryRangeError>(())
    /// ```
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    fn mr(base: u64, size: u64) -> MemoryRange {
        MemoryRange::new(base, size).unwrap()
    }

    #[test]
    fn test_page_aligned_memory_range_new() {
        assert_eq!(PageAlignedMemoryRange::new(0x1000, 0x2000).map(MemoryRange::from), Ok(mr(0x1000, 0x2000)));
        assert_eq!(PageAlignedMemoryRange::new(0x1800, 0x1000), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::new(0x1000, 0x800), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::new(0x1000, 0), Err(MemoryRangeError::Empty));
        assert_eq!(PageAlignedMemoryRange::new(u64::MAX - 0xFFF, 0x2000), Err(MemoryRangeError::Overflow));
    }

    #[test]
    fn test_page_aligned_memory_range_from_pages() {
        assert_eq!(PageAlignedMemoryRange::from_pages(0x3000, 2).map(MemoryRange::from), Ok(mr(0x3000, 0x2000)));
        assert_eq!(PageAlignedMemoryRange::from_pages(0x3000, 0), Err(MemoryRangeError::Empty));
        assert_eq!(PageAlignedMemoryRange::from_pages(0x3800, 2), Err(MemoryRangeError::InvalidAlignment));
    }

    #[test]
    fn test_page_aligned_memory_range_conversions() {
        let aligned: PageAlignedMemoryRange = mr(0x4000, 0x1000).try_into().unwrap();
        assert_eq!(MemoryRange::from(aligned), mr(0x4000, 0x1000));
        assert_eq!(aligned.range(), mr(0x4000, 0x1000));
        assert_eq!(PageAlignedMemoryRange::try_from(mr(0x4000, 0x10)), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::try_from(0x4000..0x5000), Ok(aligned));
        assert_eq!(PageAlignedMemoryRange::try_from(0x4000..0x4000), Err(MemoryRangeError::Empty));
        let (start, end) = (0x5000, 0x4000);
        assert_eq!(PageAlignedMemoryRange::try_from(start..end), Err(MemoryRangeError::InvalidBounds));
        assert_eq!(PageAlignedMemoryRange::try_from(0x4000..0x4800), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::try_from(0x4000..=0x4FFF), Ok(aligned));
        assert_eq!(PageAlignedMemoryRange::try_from(0x4000..=0x47FF), Err(MemoryRangeError::InvalidAlignment));
        assert_eq!(PageAlignedMemoryRange::try_from(start..=end), Err(MemoryRangeError::InvalidBounds));

        assert_eq!(aligned.to_string(), mr(0x4000, 0x1000).to_string());
    }

    fn ar(base: u64, size: u64) -> PageAlignedMemoryRange {
        PageAlignedMemoryRange::new(base, size).unwrap()
    }

    #[test]
    fn test_page_aligned_memory_range_accessors_and_queries() {
        let range = ar(0x4000, 0x2000);
        assert_eq!(
            (range.base(), range.size(), range.pages(), range.end(), range.last()),
            (0x4000, 0x2000, 2, 0x6000, 0x5FFF)
        );
        assert_eq!(range.into_parts(), (0x4000, 0x2000));
        assert!(range.contains(0x5FFF) && !range.contains(0x6000));
        assert!(range.contains_range(&ar(0x5000, 0x1000)));
        assert!(range.overlaps(&ar(0x5000, 0x2000)) && !range.overlaps(&ar(0x6000, 0x1000)));
        assert!(range.is_adjacent(&ar(0x6000, 0x1000)));
        assert_eq!(range.is_aligned(0x2000), Ok(true));
        assert!(range.is_naturally_aligned());
        assert_eq!(range.step_by(NonZeroU64::new(0x1000).unwrap()).collect::<std::vec::Vec<_>>(), [0x4000, 0x5000]);
    }

    #[test]
    fn test_page_aligned_memory_range_builders_keep_the_alignment() {
        let range = ar(0x4000, 0x3000);
        assert_eq!(range.intersection(&ar(0x5000, 0x4000)), Ok(ar(0x5000, 0x2000)));
        assert_eq!(range.union(&ar(0x7000, 0x1000)), Ok(ar(0x4000, 0x4000)));
        assert_eq!(
            range.split_by(&ar(0x5000, 0x1000)),
            [Some(ar(0x4000, 0x1000)), Some(ar(0x5000, 0x1000)), Some(ar(0x6000, 0x1000))]
        );
        assert_eq!(range.extend(0x1000), Ok(ar(0x4000, 0x4000)));
        assert_eq!(range.with_size(0x1000), Ok(ar(0x4000, 0x1000)));
        assert_eq!(range.trim_base(0x1000), Ok(ar(0x5000, 0x2000)));
        assert_eq!(range.trim_end(0x1000), Ok(ar(0x4000, 0x2000)));
        assert_eq!(range.trim_base_to(0x6000), Ok(ar(0x6000, 0x1000)));
        assert_eq!(range.trim_end_to(0x5000), Ok(ar(0x4000, 0x1000)));
    }

    #[test]
    fn test_page_aligned_memory_range_builders_reject_unaligned_arguments() {
        let range = ar(0x4000, 0x3000);
        for result in [
            range.extend(0x800),
            range.with_size(0x800),
            range.trim_base(0x800),
            range.trim_end(0x800),
            range.trim_base_to(0x4800),
            range.trim_end_to(0x4800),
        ] {
            assert_eq!(result, Err(MemoryRangeError::InvalidAlignment));
        }
        // The MemoryRange errors still come first.
        assert_eq!(range.trim_end_to(0x4000), Err(MemoryRangeError::Empty));
        assert_eq!(range.intersection(&ar(0x8000, 0x1000)), Err(MemoryRangeError::Empty));
    }

    #[test]
    fn test_page_aligned_memory_range_iterator_functions() {
        let ranges = [ar(0x1000, 0x1000), ar(0x2000, 0x1000)];
        assert_eq!(PageAlignedMemoryRange::collapse(ranges), Ok(ar(0x1000, 0x2000)));
        assert_eq!(PageAlignedMemoryRange::coalesce(ranges), Ok(ar(0x1000, 0x2000)));
        assert_eq!(PageAlignedMemoryRange::find_overlap(ranges), None);
        let overlapping = [ar(0x1000, 0x2000), ar(0x2000, 0x1000)];
        assert_eq!(PageAlignedMemoryRange::find_overlap(overlapping), Some((ar(0x1000, 0x2000), ar(0x2000, 0x1000))));
        assert_eq!(ar(0x1000, 0x2000).coverage(ranges), Coverage::Full);
    }
}
