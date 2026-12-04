//! Slice Collections - Sorted Slice
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{fmt::Debug, mem, ops::Deref, slice};

use crate::collections::{Error, SliceKey};

/// A slice that is always sorted.
pub struct SortedSlice<'a, T> {
    /// The underlying mutable slice that holds the sorted data.
    slice: &'a mut [T],
    /// The number of items currently in the slice.
    item_count: usize,
}

impl<'a, T> SortedSlice<'a, T>
where
    T: Clone + Copy + SliceKey + Sized,
{
    /// Creates a new sorted slice with a maximum capacity defined by the provided mutable slice.
    pub fn new(slice: &'a mut [u8]) -> SortedSlice<'a, T> {
        const { assert!(mem::size_of::<T>() != 0, "SortedSlice elements must not be zero-sized") };
        Self {
            // SAFETY: This is reinterpreting a byte slice as a T slice.
            // 1. The alignment is handled by slice casting rules
            // 2. The correct number of T elements that fit in the byte slice is calculated
            // 3. The lifetime 'a ensures the byte slice remains valid for the sorted slice's lifetime
            slice: unsafe {
                slice::from_raw_parts_mut::<'a, T>(
                    core::ptr::from_mut::<[u8]>(slice).cast::<T>(),
                    slice.len() / mem::size_of::<T>(),
                )
            },
            item_count: 0,
        }
    }

    /// Inserts an element into the sliced via sorting.
    pub fn add(&mut self, element: T) -> Result<usize, Error> {
        if self.capacity() == self.len() {
            return Err(Error::OutOfSpace);
        }
        let Err(idx) = self.search(element) else {
            return Err(Error::AlreadyExists);
        };

        self.slice.copy_within(idx..self.len(), idx + 1);
        *self.slice.get_mut(idx).ok_or(Error::OutOfSpace)? = element;
        self.item_count += 1;
        Ok(idx)
    }

    /// Merges the provided slice into the sorted slice.
    pub fn add_contiguous_slice(&mut self, elements: &[T]) -> Result<usize, Error> {
        if elements.is_empty() {
            return Ok(0);
        }

        if self.len() + elements.len() > self.capacity() {
            return Err(Error::OutOfSpace);
        }

        if !elements.is_sorted_by_key(super::SliceKey::key) {
            return Err(Error::NotSorted);
        }

        let mut e = elements.windows(2);
        while let Some([a, b]) = e.next() {
            if a.key() == b.key() {
                return Err(Error::AlreadyExists);
            }
        }

        let first = *elements.first().ok_or(Error::NotSorted)?;
        let Err(idx) = self.search(first) else {
            return Err(Error::AlreadyExists);
        };

        if let Some(next) = self.get(idx) {
            let last = *elements.last().ok_or(Error::NotSorted)?;
            match last.key().cmp(next.key()) {
                core::cmp::Ordering::Equal => return Err(Error::AlreadyExists),
                core::cmp::Ordering::Greater => return Err(Error::NotSorted),
                core::cmp::Ordering::Less => (),
            }
        }

        self.slice.copy_within(idx..self.len(), idx + elements.len());
        self.slice.get_mut(idx..idx + elements.len()).ok_or(Error::OutOfSpace)?.copy_from_slice(elements);
        self.item_count += elements.len();
        Ok(idx)
    }

    /// Removes the datum and returns it's previous index.
    pub fn remove(&mut self, element: T) -> Result<usize, Error> {
        let Ok(idx) = self.search(element) else {
            return Err(Error::NotFound);
        };
        self.remove_at_idx(idx);
        Ok(idx)
    }

    /// Removes and returns the datum at the specified index.
    pub fn remove_at_idx(&mut self, idx: usize) -> Option<T> {
        if idx >= self.item_count {
            return None;
        }
        let item = *self.slice.get(idx)?;
        self.slice.copy_within(idx + 1..self.len(), idx);
        self.item_count -= 1;
        Some(item)
    }

    /// Returns the index in the slice where the datum with the given key would be found.
    ///
    /// Returns the exact index if the datum exists, or the index where it would be inserted if it does not.
    pub fn search(&self, element: T) -> Result<usize, usize> {
        let target = element.key();
        self.binary_search_by_key(&target, |e| e.key())
    }

    /// Returns a reference to a datum.
    ///
    /// Returns the exact datum if it exists, or the closest datum that is greater than the key if it does not.
    /// Returns `Err(None)` if the slice is empty.
    pub fn search_with_key(&self, key: &T::Key) -> Result<&T, Option<&T>> {
        match self.binary_search_by_key(&key, |e| e.key()) {
            Ok(idx) => Ok(self.get(idx).expect("binary_search Ok index is always in bounds")),
            Err(idx) => {
                // Clamp to last valid index when binary_search returns past-the-end.
                let idx = idx.min(self.len().saturating_sub(1));
                Err(self.get(idx))
            }
        }
    }

    /// Returns a mutable reference to a datum.
    ///
    /// Returns the exact datum if it exists, or the closest datum that is greater than the key if it does not.
    /// Returns `Err(None)` if the slice is empty.
    pub fn search_with_key_mut(&mut self, key: &T::Key) -> Result<&mut T, Option<&mut T>> {
        match self.binary_search_by_key(&key, |e| e.key()) {
            Ok(idx) => Ok(self.get_mut(idx).expect("binary_search Ok index is always in bounds")),
            Err(idx) => {
                // Clamp to last valid index when binary_search returns past-the-end.
                let idx = idx.min(self.len().saturating_sub(1));
                Err(self.get_mut(idx))
            }
        }
    }

    /// Returns the current index in the slice where the datum with the given key would be found.
    pub fn search_idx_with_key(&mut self, key: &T::Key) -> Result<usize, usize> {
        self.binary_search_by_key(&key, |e| e.key())
    }

    /// Returns the maximum number of items that can be stored in the slice.
    pub fn capacity(&self) -> usize {
        self.slice.len()
    }
}

impl<T> core::ops::Deref for SortedSlice<'_, T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        self.slice.get(..self.item_count).expect("item_count <= slice.len()")
    }
}

// TODO Maybe adding manually the interesting function and add a way to mutate element that validate that is still sorted after.
impl<T> core::ops::DerefMut for SortedSlice<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.slice.get_mut(..self.item_count).expect("item_count <= slice.len()")
    }
}

impl<'a, T> IntoIterator for &'a SortedSlice<'a, T> {
    type Item = &'a T;
    type IntoIter = slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut SortedSlice<'a, T> {
    type Item = &'a mut T;
    type IntoIter = slice::IterMut<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<T> core::fmt::Debug for SortedSlice<'_, T>
where
    T: Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        #[allow(clippy::explicit_deref_methods)]
        f.debug_struct("MemoryBlockSlice").field("block_count", &self.item_count).field("slice", &self.deref()).finish()
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    extern crate std;
    use super::*;
    extern crate alloc;
    use alloc::vec::Vec;

    #[test]
    fn test_sorted_slice_search_empty() {
        let mut bytes = [];
        let mut sorted = SortedSlice::<'_, u8>::new(&mut bytes);
        assert_eq!(sorted.search_with_key(&0), Err(None));
        assert_eq!(sorted.search_with_key_mut(&0), Err(None));
    }

    #[test]
    fn test_init_state_of_new_sorted_slice() {
        const MEM_SIZE: usize = 4096;
        let mut mem = [0; MEM_SIZE];
        let mem_ptr = mem.as_ptr();
        let ss = SortedSlice::<'_, u32>::new(&mut mem);

        assert_eq!(0, ss.item_count);
        assert_eq!(mem_ptr, ss.slice.as_ptr().cast::<u8>());
        assert_eq!(MEM_SIZE / mem::size_of::<u32>(), ss.slice.len());
        assert_eq!(MEM_SIZE / mem::size_of::<u32>(), ss.capacity());
        assert_eq!(0, ss.len(), "The deref impl should only return the used part of the slice.");
    }

    #[test]
    fn test_add_in_sorted_slice() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::<'_, usize>::new(&mut mem);

        for e in [1, 4, 3, 2, 5, 8, 0, 6, 7] {
            ss.add(e).unwrap();
        }
        for i in 0..9 {
            assert_eq!(i, ss[i], "The add operation should keep the slice sorted.");
        }

        assert_eq!(Err(Error::AlreadyExists), ss.add(0), "The slide should not allow duplicates.");
        assert_eq!(Ok(9), ss.add(9));
        assert_eq!(Err(Error::OutOfSpace), ss.add(10), "Need to error if there is not enough space to add element.");
    }

    #[test]
    fn test_add_contiguous_slice_in_sorted_array() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::<'_, usize>::new(&mut mem);

        assert_eq!(Err(Error::NotSorted), ss.add_contiguous_slice(&[2, 1]));
        assert_eq!(0, ss.len());

        assert_eq!(Err(Error::OutOfSpace), ss.add_contiguous_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]));
        assert_eq!(0, ss.len());

        ss.add(0).unwrap();
        ss.add(1).unwrap();
        ss.add(8).unwrap();
        ss.add(9).unwrap();

        assert_eq!(Err(Error::AlreadyExists), ss.add_contiguous_slice(&[5, 6, 7, 8]));
        assert_eq!(4, ss.len());
        assert_eq!(Err(Error::AlreadyExists), ss.add_contiguous_slice(&[1, 5, 6, 7]));
        assert_eq!(4, ss.len());
        assert_eq!(Err(Error::NotSorted), ss.add_contiguous_slice(&[5, 6, 7, 9]));
        assert_eq!(4, ss.len());

        assert_eq!(Ok(2), ss.add_contiguous_slice(&[2, 3, 4, 5, 6]));
        assert_eq!(9, ss.len());
        assert_eq!(Ok(7), ss.add_contiguous_slice(&[7]));
        assert_eq!(10, ss.len());

        assert_eq!(Err(Error::OutOfSpace), ss.add_contiguous_slice(&[11]));
    }

    #[test]
    fn test_remove_in_sorted_array() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::new(&mut mem);

        ss.add_contiguous_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();

        assert_eq!(Ok(5), ss.remove(5));
        assert_eq!(Err(Error::NotFound), ss.remove(5));

        let mut len = ss.len();
        for e in [3, 2, 4, 9, 0, 1, 8, 7, 6] {
            ss.remove(e).unwrap();
            len -= 1;
            assert_eq!(len, ss.len());
        }

        ss.add_contiguous_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();
        for i in 0..ss.len() {
            assert_eq!(Some(i), ss.remove_at_idx(0));
        }
    }

    #[test]
    fn test_iter_sorted_slice() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::new(&mut mem);

        let items = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        ss.add_contiguous_slice(&items).unwrap();
        assert_eq!(items.iter().collect::<Vec<_>>(), ss.iter().collect::<Vec<_>>());
    }

    #[test]
    fn test_search_functionality() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::new(&mut mem);

        let items = [0, 10, 20, 30, 40, 50, 60, 70, 80, 90];
        ss.add_contiguous_slice(&items).unwrap();

        assert_eq!(Ok(&0), ss.search_with_key(&0));
        assert_eq!(Err(Some(&90)), ss.search_with_key(&85));

        assert_eq!(Ok(&mut 0), ss.search_with_key_mut(&0));
        assert_eq!(Err(Some(&mut 90)), ss.search_with_key_mut(&85));

        assert_eq!(Ok(3), ss.search_idx_with_key(&30));
    }

    #[test]
    fn test_iteration_ability() {
        let mut mem = [0; 10 * mem::size_of::<usize>()];
        let mut ss = SortedSlice::new(&mut mem);

        let items = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        ss.add_contiguous_slice(&items).unwrap();

        let mut iter = ss.into_iter();
        for i in 0..10 {
            assert_eq!(Some(&i), iter.next());
        }
        assert_eq!(None, iter.next());

        for i in &mut ss {
            *i += 1;
        }
    }
}
