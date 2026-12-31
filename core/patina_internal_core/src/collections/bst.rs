//! Slice Collections - Binary Search Tree (BST)
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{cell::Cell, cmp::Ordering};

use crate::collections::{
    Error, Result, SliceKey,
    node::{Node, NodeTrait, Storage},
};

/// A binary search tree that can hold up to `SIZE` nodes.
pub struct Bst<'a, D>
where
    D: SliceKey,
{
    storage: Storage<'a, D>,
    root: Cell<*mut Node<D>>,
}

impl<'a, D> Bst<'a, D>
where
    D: SliceKey + 'a,
{
    /// Creates a zero capacity red-black tree.
    ///
    /// This is useful for creating a tree at compile time and replacing the memory later. Use
    /// [`with_storage`](Self::with_storage) to create a tree backed by a slice of memory immediately. Otherwise use
    /// [expand](Self::expand) to replace the memory later.
    pub const fn new() -> Self {
        Bst { storage: Storage::new(), root: Cell::new(core::ptr::null_mut()) }
    }

    /// Creates a tree backed by the given byte buffer.
    ///
    /// Only the portion of the buffer that is suitably aligned for the tree's internal nodes is used, so the
    /// resulting capacity depends on both the buffer's length and its alignment. Use [`capacity`](Self::capacity) to
    /// query the number of items the tree can hold, or [`buffer_len`](crate::collections::buffer_len) to size a buffer
    /// that holds at least a given number of items.
    pub fn with_storage(slice: &'a mut [u8]) -> Self {
        Self { storage: Storage::from_bytes(slice), root: Cell::default() }
    }

    /// Returns the number of elements in the tree.
    pub fn len(&self) -> usize {
        self.storage.len()
    }

    /// Indicates whether the tree is empty.
    pub fn is_empty(&self) -> bool {
        self.storage.len() == 0
    }

    /// Returns the capacity of the tree.
    pub fn capacity(&self) -> usize {
        self.storage.capacity()
    }

    /// Returns the height of the tree.
    pub fn height(&self) -> i32 {
        let (height, _) = Node::height_and_balance(self.root());
        height
    }

    /// Returns the current root of the tree.
    fn root(&self) -> Option<&Node<D>> {
        // SAFETY: The root pointer is either null or points to a valid Node<D> allocated in self.storage.
        // as_ref() handles the null check internally.
        unsafe { self.root.get().as_ref() }
    }

    /// Adds a value into the tree.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    /// # Errors
    ///
    /// Returns [`AlreadyExists`](Error::AlreadyExists) if the value already exists in the tree.
    ///
    /// Returns [`OutOfSpace`](Error::OutOfSpace) if the storage is full.
    ///
    pub fn add(&mut self, data: D) -> Result<usize> {
        let (idx, node) = self.storage.add(data)?;

        if self.root.get().is_null() {
            self.root.set(node.as_mut_ptr());
            return Ok(idx);
        }

        // SAFETY: root was checked for null above. The pointer points to a valid Node<D>
        // allocated in self.storage.
        let root = unsafe { self.root.get().as_ref().expect("root is not null") };
        Self::add_node(root, node)?;
        Ok(idx)
    }

    /// Adds many values into the tree.
    ///
    /// # Time Complexity
    ///
    /// O(m log n) for a balanced tree, where m is the number of values to add.
    ///
    pub fn add_many<I>(&mut self, data: I) -> Result<usize>
    where
        I: IntoIterator<Item = D>,
        I::IntoIter: ExactSizeIterator,
    {
        let data = data.into_iter();

        if self.len() + data.len() > self.capacity() {
            return Err(Error::OutOfSpace);
        }
        let mut idx = 0;
        for d in data {
            idx = self.add(d)?;
        }
        Ok(idx)
    }

    /// Adds a node into the tree. The node must already exist in the storage.
    fn add_node(start: &Node<D>, node: &Node<D>) -> Result<()> {
        let mut current = start;
        loop {
            match node.key().cmp(current.key()) {
                Ordering::Less => {
                    if let Some(left) = current.left() {
                        current = left;
                    } else {
                        current.set_left(Some(node));
                        node.set_parent(Some(current));
                        return Ok(());
                    }
                }
                Ordering::Greater => {
                    if let Some(right) = current.right() {
                        current = right;
                    } else {
                        current.set_right(Some(node));
                        node.set_parent(Some(current));
                        return Ok(());
                    }
                }
                Ordering::Equal => return Err(Error::AlreadyExists),
            }
        }
    }

    /// Searches for a value in the tree, returning it if it exists.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree. Use [`get_with_idx`](Self::get_with_idx)
    /// if you know the index, as it is O(1).
    ///
    pub fn get(&self, key: &D::Key) -> Option<&D> {
        match self.get_node(key) {
            Some(node) => {
                // SAFETY: Nodes in the tree always have initialized data
                Some(unsafe { node.data() })
            }
            None => None,
        }
    }

    /// Searches for a value in the tree, returning a mutable reference to it if it exists.
    ///
    /// Returns `Some(&mut D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mutable reference is not used to modify any value that
    /// affects the value of the key.
    ///
    pub unsafe fn get_mut(&mut self, key: &D::Key) -> Option<&mut D> {
        let idx = self.get_idx(key)?;
        // SAFETY: A live tree node has initialized data. Exclusive tree access ensures no other
        // the caller ensures that the key is not modified.
        unsafe { self.storage.get_data_mut(idx) }
    }

    /// Directly accesses a value from the underlying storage.
    ///
    /// The node returned is not guaranteed to be in the tree nor is it guaranteed to be the same
    /// node as was added when `index` was returned from [add](Self::add). This is because
    /// deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub fn get_with_idx(&self, idx: usize) -> Option<&D> {
        match self.storage.get(idx) {
            Some(node) => {
                // SAFETY: Nodes in storage always have initialized data
                Some(unsafe { node.data() })
            }
            None => None,
        }
    }

    /// Directly accesses a value from the underlying storage.
    ///
    /// The node returned is not guaranteed to be in the tree nor is it guaranteed to be the same
    /// node as was added when `index` was returned from [add](Self::add). This is because
    /// deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mutable reference is not used to modify any value that
    /// affects the value of the key.
    ///
    /// If `idx` is in bounds, its slot's data must have previously been initialized.
    ///
    pub unsafe fn get_with_idx_mut(&mut self, idx: usize) -> Option<&mut D> {
        // SAFETY: The caller supplies the index of an initialized slot and preserves its key.
        // Exclusive tree access ensures no other mutable payload reference is active.
        unsafe { self.storage.get_data_mut(idx) }
    }

    /// Searches the tree, returning the index of the value if it exists.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn get_idx(&self, key: &D::Key) -> Option<usize> {
        self.get_node(key).map(|node| self.storage.idx(node.as_mut_ptr()))
    }

    /// Searches the tree, returning the closest value to the given key, rounded down.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn get_closest_idx(&self, key: &D::Key) -> Option<usize> {
        let mut current = self.root();
        let mut closest = None;
        while let Some(node) = current {
            // SAFETY: Nodes in the tree always have initialized data
            match key.cmp(unsafe { node.data() }.key()) {
                Ordering::Equal => return Some(self.storage.idx(node.as_mut_ptr())),
                Ordering::Less => current = node.left(),
                Ordering::Greater => {
                    closest = Some(node);
                    current = node.right();
                }
            }
        }
        closest.map(|node| self.storage.idx(node.as_mut_ptr()))
    }

    /// Returns the first ordered value in the tree.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the tree is empty.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn first(&self) -> Option<&D> {
        let idx = self.first_idx()?;
        self.get_with_idx(idx)
    }

    /// Returns the last ordered value in the tree.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the tree is empty.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn last(&self) -> Option<&D> {
        let idx = self.last_idx()?;
        self.get_with_idx(idx)
    }

    /// Returns the index of the first ordered value in the tree.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the tree is empty.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn first_idx(&self) -> Option<usize> {
        let mut current = self.root();
        while let Some(node) = current {
            if node.left().is_none() {
                return Some(self.storage.idx(node.as_mut_ptr()));
            }
            current = node.left();
        }
        None
    }

    /// Returns the index of the last ordered value in the tree.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the tree is empty.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn last_idx(&self) -> Option<usize> {
        let mut current = self.root();
        while let Some(node) = current {
            if node.right().is_none() {
                return Some(self.storage.idx(node.as_mut_ptr()));
            }
            current = node.right();
        }
        None
    }

    /// Returns the next ordered value in the tree.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn next(&self, current: D) -> Option<&D> {
        let idx = self.get_idx(current.key())?;
        let next_idx = self.next_idx(idx)?;
        self.get_with_idx(next_idx)
    }

    /// Returns the previous ordered value in the tree.
    ///
    /// Returns `Some(D)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn prev(&self, current: D) -> Option<&D> {
        let idx = self.get_idx(current.key())?;
        let prev_idx = self.prev_idx(idx)?;
        self.get_with_idx(prev_idx)
    }

    /// Returns the index of the next ordered value in the tree.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(1) ~ O(log n) for a balanced tree.
    ///
    pub fn next_idx(&self, current: usize) -> Option<usize> {
        let node = self.storage.get(current)?;

        if node.right().is_some() {
            let successor = Node::successor(node)?;
            let idx = self.storage.idx(successor.as_mut_ptr());
            return Some(idx);
        }

        let mut current = node;
        while let Some(parent) = current.parent() {
            if parent.left_ptr() == current.as_mut_ptr() {
                let idx = self.storage.idx(parent.as_mut_ptr());
                return Some(idx);
            }
            current = parent;
        }
        None
    }

    /// Returns the index of the previous ordered value in the tree.
    ///
    /// The index returned should only be used for immediate direct access to the value in storage
    /// and should not be stored for later use the underlying node is not guaranteed to be in the
    /// tree nor is it guaranteed to be the same node as when `index` was retrieved. This is
    /// because deleting nodes from the tree does not free the memory in storage, only marks it to be
    /// reused.
    ///
    /// Returns `Some(usize)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(1) ~ O(log n) for a balanced tree.
    ///
    pub fn prev_idx(&self, current: usize) -> Option<usize> {
        let node = self.storage.get(current)?;

        if node.left().is_some() {
            let predecessor = Node::predecessor(node)?;
            let idx = self.storage.idx(predecessor.as_mut_ptr());
            return Some(idx);
        }

        let mut current = node;
        while let Some(parent) = current.parent() {
            if parent.right_ptr() == current.as_mut_ptr() {
                let idx = self.storage.idx(parent.as_mut_ptr());
                return Some(idx);
            }
            current = parent;
        }
        None
    }

    /// Gets a value from the tree given the key.
    ///
    /// Returns `Some(Node<D>)` if the value was found.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    fn get_node(&self, key: &D::Key) -> Option<&Node<D>> {
        let mut current_idx = self.root();
        while let Some(node) = current_idx {
            // SAFETY: Nodes in the tree always have initialized data
            match key.cmp(unsafe { node.data() }.key()) {
                Ordering::Equal => return Some(node),
                Ordering::Less => current_idx = node.left(),
                Ordering::Greater => current_idx = node.right(),
            }
        }
        None
    }

    /// Deletes a value from the tree from the given key.
    ///
    /// Returns `Ok(())` if the value was found and deleted.
    ///
    /// Returns `Error::NotFound` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(log n) for a balanced tree.
    ///
    pub fn delete(&mut self, key: &D::Key) -> Result<()> {
        let to_delete = match self.get_node(key) {
            Some(node) => node,
            None => return Err(Error::NotFound),
        };

        Self::remove_node_from_tree(&self.root, to_delete);

        self.storage.delete(to_delete.as_mut_ptr());
        Ok(())
    }

    /// Deletes a value from the tree located at the given index.
    ///
    /// Returns `Some(D)` if the value was found and deleted.
    ///
    /// Returns `None` if the value was not found.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub fn delete_with_idx(&mut self, idx: usize) -> Result<()> {
        let to_delete = match self.storage.get(idx) {
            Some(node) => node,
            None => return Err(Error::NotFound),
        };
        Self::remove_node_from_tree(&self.root, to_delete);

        self.storage.delete(to_delete.as_mut_ptr());
        Ok(())
    }

    /// Removes a node in the tree.
    fn remove_node_from_tree<'b>(root: &'b Cell<*mut Node<D>>, to_delete: &'b Node<D>) {
        if to_delete.left().is_none() || to_delete.right().is_none() {
            let moved_up = Self::remove_node_with_zero_or_one_child(to_delete);
            if to_delete.parent().is_none() {
                root.set(moved_up.as_mut_ptr());
                moved_up.set_parent(None);
            }
        } else {
            let successor = Node::successor(to_delete).expect("to_delete has both children");
            Node::swap(to_delete, successor);
            if successor.parent().is_none() {
                root.set(successor.as_mut_ptr());
                successor.set_parent(None);
            }
            let _ = Self::remove_node_with_zero_or_one_child(to_delete);
        }
    }

    /// Removes a node with zero or one child from the tree.
    fn remove_node_with_zero_or_one_child(node: &Node<D>) -> Option<&Node<D>> {
        let parent = node.parent();

        if node.left().is_some() {
            node.left().set_parent(parent);
            if parent.left_ptr() == node.as_mut_ptr() {
                parent.set_left(node.left());
            } else {
                parent.set_right(node.left());
            }
            return node.left();
        }

        if node.right().is_some() {
            node.right().set_parent(parent);
            if parent.left_ptr() == node.as_mut_ptr() {
                parent.set_left(node.right());
            } else {
                parent.set_right(node.right());
            }
            return node.right();
        }

        if parent.left_ptr() == node.as_mut_ptr() {
            parent.set_left(None);
        } else {
            parent.set_right(None);
        }
        None
    }
}

impl<D> Default for Bst<'_, D>
where
    D: SliceKey,
{
    fn default() -> Self {
        Self::new()
    }
}

/// Methods that require D to also be [Copy](core::marker::Copy).
impl<'a, D> Bst<'a, D>
where
    D: Copy + SliceKey + 'a,
{
    /// Moves the tree into a new byte buffer to provide additional storage.
    ///
    /// All nodes are copied to the new buffer to preserve the tree structure. As with
    /// [`with_storage`](Self::with_storage), only the suitably aligned portion of the buffer is used; use
    /// [`capacity`](Self::capacity) to query the resulting capacity. This function cannot shrink the storage capacity.
    ///
    /// # Errors
    ///
    /// Returns [`Error::OutOfSpace`] without modifying the tree if the aligned portion of the buffer cannot hold the
    /// current capacity.
    pub fn expand(&mut self, slice: &'a mut [u8]) -> Result<()> {
        let root = { if self.root.get().is_null() { None } else { Some(self.storage.idx(self.root.get())) } };

        self.storage.expand(slice)?;

        if let Some(idx) = root {
            self.root.set(self.storage.get(idx).expect("Pointer Exists.").as_mut_ptr());
        }
        Ok(())
    }

    #[cfg(feature = "alloc")]
    #[allow(dead_code)]
    /// Performs a depth-first search on the tree, returning the ordered values.
    pub fn dfs(&self) -> alloc::vec::Vec<D> {
        let mut values = alloc::vec::Vec::new();
        Self::_dfs(self.root(), &mut values);
        values
    }

    #[cfg(feature = "alloc")]
    #[allow(dead_code)]
    fn _dfs(node: Option<&Node<D>>, values: &mut alloc::vec::Vec<D>) {
        if let Some(node) = node {
            Self::_dfs(node.left(), values);
            // SAFETY: Nodes in the tree always have initialized data
            values.push(unsafe { *node.data() });
            Self::_dfs(node.right(), values);
        }
    }
}
impl<D> core::fmt::Debug for Bst<'_, D>
where
    D: SliceKey,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Bst")
            .field("capacity", &self.capacity())
            .field("len", &self.len())
            .field("height", &self.height())
            .finish()
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
#[allow(clippy::undocumented_unsafe_blocks)]
mod tests {
    use crate::collections::Bst;
    use crate::collections::buffer_len;

    const BST_MAX_SIZE: usize = if cfg!(miri) { 128 } else { 4096 };

    #[test]
    fn test_bst_payload_mutation_preserves_links_after_move_and_expand() {
        let mut bytes = [0; buffer_len::<i32>(8)];
        let mut expanded = [0; buffer_len::<i32>(16)];
        let tree = Bst::<i32>::with_storage(&mut bytes);
        let mut tree = tree;
        for value in [4, 2, 6, 1, 3, 5, 7] {
            let idx = tree.add(value).unwrap();
            // SAFETY: The slot is live and initialized, and its key is unchanged.
            unsafe { *tree.get_with_idx_mut(idx).unwrap() = value };
            // SAFETY: Writing the same value preserves the search key.
            unsafe { *tree.get_mut(&value).unwrap() = value };
        }
        tree.delete(&4).unwrap();
        tree.add(8).unwrap();
        tree.expand(&mut expanded).unwrap();
        assert_eq!(tree.capacity(), 16);
        // SAFETY: The live node's key remains unchanged after expansion.
        unsafe { *tree.get_mut(&6).unwrap() = 6 };
        for value in [1, 2, 3, 5, 6, 7, 8] {
            assert_eq!(tree.get(&value), Some(&value));
            tree.delete(&value).unwrap();
        }
        assert!(tree.is_empty());
    }

    #[test]
    fn simple_test() {
        let mut mem = [0; buffer_len::<i32>(BST_MAX_SIZE)];
        let mut bst: Bst<i32> = Bst::with_storage(&mut mem);

        assert!(bst.first().is_none());
        assert!(bst.first_idx().is_none());
        assert!(bst.last().is_none());
        assert!(bst.last_idx().is_none());
        assert!(bst.next(0).is_none());
        assert!(bst.prev(0).is_none());

        assert!(bst.add(5).is_ok());
        assert_eq!(bst.storage.len(), 1);
        assert!(bst.add(3).is_ok());
        assert!(bst.add(7).is_ok());
        assert!(bst.add(2).is_ok());
        assert!(bst.add(6).is_ok());
        assert!(bst.add(8).is_ok());
        assert!(bst.add(9).is_ok());
        assert!(bst.add(10).is_ok());
        assert_eq!(bst.storage.len(), 8);
        assert!(bst.add(10).is_err()); // Can't add the same value twice

        #[cfg(feature = "alloc")]
        {
            let values = bst.dfs();
            assert_eq!(values, [2, 3, 5, 6, 7, 8, 9, 10]);
        }
    }

    #[test]
    fn test_add_many() {
        let mut mem = [0; buffer_len::<usize>(BST_MAX_SIZE)];
        let mut bst: Bst<usize> = Bst::with_storage(&mut mem);
        assert!(bst.add_many(0..BST_MAX_SIZE).is_ok());
        assert_eq!(bst.len(), BST_MAX_SIZE);
    }

    #[test]
    fn test_get_functions() {
        #[derive(Debug)]
        struct MyType(usize, usize);
        impl crate::collections::SliceKey for MyType {
            type Key = usize;
            fn key(&self) -> &Self::Key {
                &self.0
            }
        }

        let mut mem = [0; buffer_len::<MyType>(BST_MAX_SIZE)];
        let mut bst: Bst<MyType> = Bst::with_storage(&mut mem);
        for i in 0..BST_MAX_SIZE {
            assert!(bst.add(MyType(i + 1, i)).is_ok());
        }

        for i in 0..BST_MAX_SIZE {
            assert_eq!(bst.get(&(i + 1)).unwrap().1, i);
        }
        assert!(bst.get(&(BST_MAX_SIZE + 1)).is_none());

        for i in 0..BST_MAX_SIZE {
            let idx = bst.get_idx(&(i + 1)).unwrap();
            // SAFETY: The value is modified (second tuple element), not the key (first element),
            // so the tree ordering remains valid.
            unsafe { bst.get_with_idx_mut(idx).unwrap().1 = i + 1 };
            assert_eq!(bst.get_with_idx(idx).unwrap().1, i + 1);
        }
        // SAFETY: A test that an out-of-bounds index returns None.
        unsafe {
            assert!(bst.get_with_idx_mut(BST_MAX_SIZE).is_none());
        }
        assert!(bst.get_with_idx(BST_MAX_SIZE).is_none());

        for i in 0..BST_MAX_SIZE {
            // SAFETY: The value is modified (second tuple element), not the key (first element),
            // so the tree ordering remains valid.
            unsafe { bst.get_mut(&(i + 1)).unwrap().1 = i };
            assert_eq!(bst.get(&(i + 1)).unwrap().1, i);
        }
        // SAFETY: A test that a non-existent key returns None.
        unsafe {
            assert!(bst.get_mut(&(BST_MAX_SIZE + 1)).is_none());
        }
    }
    #[test]
    fn test_find_closest1() {
        let mut mem = [0; buffer_len::<i32>(BST_MAX_SIZE)];
        let mut bst: Bst<i32> = Bst::with_storage(&mut mem);
        assert_eq!(bst.get_closest_idx(&1), None);

        let a = bst.add(1).unwrap();
        let b = bst.add(15).unwrap();
        let c = bst.add(10).unwrap();
        let d = bst.add(5).unwrap();

        assert_eq!(bst.get_closest_idx(&1), Some(a));
        assert_eq!(bst.get_closest_idx(&2), Some(a));
        assert_eq!(bst.get_closest_idx(&5), Some(d));
        assert_eq!(bst.get_closest_idx(&6), Some(d));
        assert_eq!(bst.get_closest_idx(&10), Some(c));
        assert_eq!(bst.get_closest_idx(&11), Some(c));
        assert_eq!(bst.get_closest_idx(&15), Some(b));
        assert_eq!(bst.get_closest_idx(&16), Some(b));
    }

    #[test]
    fn test_get_closest2() {
        let mut mem = [0; buffer_len::<usize>(BST_MAX_SIZE)];
        let mut bst: Bst<usize> = Bst::with_storage(&mut mem);
        for i in 0..BST_MAX_SIZE {
            assert!(bst.add(i * 10).is_ok());
        }

        // Ensure that the closest index is always rounded down, no matter how close the value is to the next index
        for i in 1..BST_MAX_SIZE {
            assert_eq!(bst.get_closest_idx(&((i * 10) - 1)).unwrap(), i - 1);
            assert_eq!(bst.get_closest_idx(&(i * 10)).unwrap(), i);
            assert_eq!(bst.get_closest_idx(&((i * 10) + 1)).unwrap(), i);
        }
    }

    #[test]
    fn test_iteration() {
        let mut mem = [0; buffer_len::<usize>(BST_MAX_SIZE)];
        let mut bst: Bst<usize> = Bst::with_storage(&mut mem);
        for i in 0..BST_MAX_SIZE {
            assert!(bst.add(i).is_ok());
        }

        let mut current = bst.first();
        let mut val = 0;
        while let Some(cur) = current {
            assert_eq!(cur, &val);
            current = bst.next(*cur);
            val += 1;
        }

        val -= 1;
        let mut current = bst.last();
        while let Some(cur) = current {
            assert_eq!(cur, &val);
            current = bst.prev(*cur);
            val = val.saturating_sub(1);
        }

        let mut current = bst.first_idx();
        while let Some(cur) = current {
            assert_eq!(bst.get_with_idx(cur).unwrap(), &cur);
            current = bst.next_idx(cur);
        }

        let mut current = bst.first_idx();
        while let Some(cur) = current {
            assert_eq!(bst.get_with_idx(cur).unwrap(), &cur);
            current = bst.prev_idx(cur);
        }

        let mut current = bst.first_idx();
        while let Some(cur) = current {
            assert!(bst.delete_with_idx(cur).is_ok());
            current = bst.first_idx();
        }
        assert_eq!(bst.len(), 0);
    }

    #[test]
    fn test_simple_expand() {
        let mut bst = Bst::<usize>::new();

        let mut mem = [0; buffer_len::<usize>(20)];
        bst.expand(&mut mem).unwrap();

        for i in 0..10 {
            assert!(bst.add(i).is_ok());
        }

        for i in 0..10 {
            assert_eq!(bst.get(&i).unwrap(), &i);
        }
    }

    #[test]
    fn test_expand_with_existing_data() {
        let mut mem = [0; buffer_len::<usize>(10)];
        let mut bst = Bst::<usize>::with_storage(&mut mem);

        assert_eq!(bst.len(), 0);
        assert_eq!(bst.capacity(), 10);

        for i in 0..10 {
            assert!(bst.add(i).is_ok());
        }

        let mut new_mem = [0; buffer_len::<usize>(20)];
        bst.expand(&mut new_mem).unwrap();

        assert_eq!(bst.len(), 10);
        assert_eq!(bst.capacity(), 20);

        for i in 0..10 {
            assert_eq!(bst.get(&i).unwrap(), &i);
        }

        for i in 10..20 {
            assert!(bst.add(i).is_ok());
        }

        for i in 0..20 {
            assert_eq!(bst.get(&i).unwrap(), &i);
        }
    }
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks)]
mod fuzz_tests {
    extern crate std;
    use crate::collections::Bst;
    use crate::collections::buffer_len;
    use rand::{
        RngExt,
        seq::{IndexedRandom, SliceRandom},
    };
    use std::{collections::HashSet, vec::Vec};

    const BST_MAX_SIZE: usize = if cfg!(miri) { 128 } else { 4096 };
    const FUZZ_TEST_ROUNDS: usize = if cfg!(miri) { 4 } else { 100 };
    const FUZZ_TEST_QUERIES: usize = if cfg!(miri) { 512 } else { 100_000 };

    #[test]
    fn fuzz_add() {
        for _ in 0..FUZZ_TEST_ROUNDS {
            let mut mem = [0; buffer_len::<i32>(BST_MAX_SIZE)];
            let mut bst: Bst<i32> = Bst::with_storage(&mut mem);
            let mut rng = rand::rng();
            let min = 1;
            let max = 100_000;

            let mut random_numbers = HashSet::new();

            while random_numbers.len() < BST_MAX_SIZE {
                let num = rng.random_range(min..=max);
                random_numbers.insert(num);
            }

            let mut random_numbers: Vec<_> = random_numbers.into_iter().collect();
            random_numbers.shuffle(&mut rng);

            assert_eq!(random_numbers.len(), BST_MAX_SIZE);
            for num in &random_numbers {
                assert!(bst.add(*num).is_ok());
            }

            // Random inserts should not make the tree too unbalanced
            assert!(bst.height() < 50);
            random_numbers.sort_unstable();

            #[cfg(feature = "alloc")]
            {
                let ordered_numbers = bst.dfs();
                assert_eq!(ordered_numbers, random_numbers);
            }
        }
    }

    #[test]
    fn fuzz_search() {
        let mut mem = [0; buffer_len::<i32>(BST_MAX_SIZE)];
        let mut bst: Bst<i32> = Bst::with_storage(&mut mem);
        let mut rng = rand::rng();
        let min = 50_000;
        let max = 100_000;

        let mut random_numbers = HashSet::new();
        while random_numbers.len() < BST_MAX_SIZE {
            let num = rng.random_range(min..=max);
            random_numbers.insert(num);
        }

        let mut random_numbers: Vec<_> = random_numbers.into_iter().collect();
        random_numbers.shuffle(&mut rng);

        assert_eq!(random_numbers.len(), BST_MAX_SIZE);
        for num in &random_numbers {
            assert!(bst.add(*num).is_ok());
        }

        // Search for numbers that exist in the tree
        for _ in 0..FUZZ_TEST_QUERIES {
            let num = random_numbers.choose(&mut rng).unwrap();
            assert!(bst.get(num).is_some());
        }

        // Search for numbers that do not exist in the tree
        for _ in 0..FUZZ_TEST_QUERIES {
            let to_search = rng.random_bool(0.5);
            let random_number =
                if to_search { rng.random_range(0..=min - 1) } else { rng.random_range(max + 1..=max + 50_000) };
            assert!(bst.get(&random_number).is_none());
        }
    }

    #[test]
    fn fuzz_delete() {
        let mut mem = [0; buffer_len::<i32>(BST_MAX_SIZE)];
        let mut bst: Bst<i32> = Bst::with_storage(&mut mem);
        let mut rng = rand::rng();
        let min = 1;
        let max = 100_000;

        let mut random_numbers = HashSet::new();
        while random_numbers.len() < BST_MAX_SIZE {
            let num = rng.random_range(min..=max);
            random_numbers.insert(num);
        }

        let mut random_numbers: Vec<_> = random_numbers.into_iter().collect();
        random_numbers.shuffle(&mut rng);

        assert_eq!(random_numbers.len(), BST_MAX_SIZE);
        for num in &random_numbers {
            assert!(bst.add(*num).is_ok());
        }

        // Delete all the numbers
        random_numbers.shuffle(&mut rng);
        while let Some(num) = random_numbers.pop() {
            assert!(bst.delete(&num).is_ok());
        }

        assert_eq!(bst.storage.len(), 0);
    }
}
