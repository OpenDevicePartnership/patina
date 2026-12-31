//! Slice Collections - Node for a Red-Black Tree
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{
    cell::{Cell, UnsafeCell},
    mem::MaybeUninit,
    slice,
};

use crate::collections::{Error, Result, SliceKey};

/// The color RED of a node in a red-black tree.
pub const RED: bool = false;
/// The color BLACK of a node in a red-black tree.
pub const BLACK: bool = true;

/// Returns the size of a internal node in bytes, useful for calculating the slice size for the storage.
pub const fn node_size<D: SliceKey>() -> usize {
    core::mem::size_of::<Node<D>>()
}

/// Returns the number of bytes that guarantees room for at least `count` items, regardless of the buffer's alignment.
///
/// Collections only use the aligned portion of the byte buffer they are given, so a buffer of exactly
/// `count * node_size::<D>()` bytes may hold fewer than `count` items if it is not suitably aligned.
pub const fn buffer_len<D: SliceKey>(count: usize) -> usize {
    (count + 1) * node_size::<D>() - 1
}

/// A on-stack storage container for the nodes of a red-black tree.
pub(crate) struct Storage<'a, D>
where
    D: SliceKey,
{
    /// Node links and payloads use interior mutability.
    data: &'a [Node<D>],
    /// The number of nodes in the tree.
    length: usize,
    /// A linked list of free nodes in the storage container.
    available: Cell<*mut Node<D>>,
}

impl<'a, D> Storage<'a, D>
where
    D: SliceKey,
{
    /// Creates a empty, zero-capacity storage container.
    pub const fn new() -> Storage<'a, D> {
        Self { data: &[], length: 0, available: Cell::new(core::ptr::null_mut()) }
    }

    /// Creates storage backed by the aligned portion of the byte buffer.
    pub fn from_bytes(bytes: &'a mut [u8]) -> Storage<'a, D> {
        let uninit_buffer = Self::aligned_slots(bytes);
        // Initialize nodes with uninitialized data fields
        for elem in uninit_buffer.iter_mut() {
            elem.write(Node::new_uninit());
        }

        // SAFETY: All nodes have been initialized (though their data fields are uninitialized).
        // We can now safely convert from MaybeUninit<Node<D>> to Node<D>.
        let buffer = unsafe { slice::from_raw_parts(uninit_buffer.as_ptr().cast::<Node<D>>(), uninit_buffer.len()) };

        let storage = Storage { data: buffer, length: 0, available: Cell::default() };

        if !storage.data.is_empty() {
            Self::build_linked_list(storage.data);
            // first() is safe: is_empty() check above guarantees at least one element.
            storage.available.set(storage.data.first().expect("non-empty data").as_mut_ptr());
        }

        storage
    }

    fn aligned_slots(bytes: &mut [u8]) -> &mut [MaybeUninit<Node<D>>] {
        // SAFETY: MaybeUninit permits every bit pattern. align_to_mut selects aligned,
        // non-overlapping slots entirely within the exclusively borrowed byte buffer.
        let (_, slots, _) = unsafe { bytes.align_to_mut::<MaybeUninit<Node<D>>>() };
        slots
    }

    fn build_linked_list(buffer: &[Node<D>]) {
        for window in buffer.windows(2) {
            if let [node, next] = window {
                node.set_right(Some(next));
                next.set_left(Some(node));
            }
        }
    }

    /// Get the number of nodes in the storage container.
    pub fn len(&self) -> usize {
        self.length
    }

    /// Get the capacity of the storage container.
    pub fn capacity(&self) -> usize {
        self.data.len()
    }

    /// Add a new node to the storage container, returning a shared reference to the node.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub fn add(&mut self, data: D) -> Result<(usize, &Node<D>)> {
        let available_ptr = self.available.get();
        if !available_ptr.is_null() && self.length != self.capacity() {
            // SAFETY: available_ptr is checked to be non-null and points to a valid Node<D> in self.data.
            let node = unsafe { &*available_ptr };
            self.available.set(node.right_ptr());
            node.set_left(None);
            node.set_right(None);
            node.set_parent(None);
            // SAFETY: The node is from the available list, so its data field is uninitialized.
            // We initialize it here when moving the node to the "in use" state.
            unsafe {
                node.init_data(data);
            }
            self.length += 1;
            Ok((self.idx(node.as_mut_ptr()), node))
        } else {
            Err(Error::OutOfSpace)
        }
    }

    /// Delete a node from the storage container.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub fn delete(&mut self, node: *mut Node<D>) {
        if node.is_null() {
            return;
        }
        // SAFETY: node is checked to be non-null and is expected to point to a valid Node<D>
        // that was previously allocated from this storage. The caller is responsible for
        // ensuring the pointer is valid.
        let node = unsafe { &*node };
        node.set_parent(None);
        node.set_left(None);
        let available_ptr = self.available.get();
        if available_ptr.is_null() {
            node.set_right(None);
        } else {
            // SAFETY: available_ptr is non-null and points to the head of our free list,
            // which contains valid Node<D> pointers from self.data.
            let root = unsafe { &*available_ptr };
            node.set_right(Some(root));
            root.set_left(Some(node));
        }

        self.available.set(node.as_mut_ptr());
        self.length -= 1;
    }

    /// Get the index of a node in the storage container based off the pointer.
    pub fn idx(&self, ptr: *mut Node<D>) -> usize {
        debug_assert!(!ptr.is_null());
        // SAFETY: Meets the following requirements as specified in `offset_from_unsigned`:
        // - `ptr` and `self.data.as_ptr()` are derived from the same allocation (the same slice).
        // - The distance between the pointers, in bytes, must be an exact multiple of the size of Node<T>.
        // - `ptr` is always at or after `self.data.as_ptr()`, since it points into `self.data`.
        unsafe { ptr.offset_from_unsigned(self.data.as_ptr()) }
    }

    /// Gets a reference to a node in the storage container using an index
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub fn get(&self, index: usize) -> Option<&Node<D>> {
        self.data.get(index)
    }

    /// Gets exclusive access to an initialized payload.
    ///
    /// ## Safety
    ///
    /// An in-bounds slot must contain initialized data. No other access to the payload
    /// may be active while the returned mutable reference is live.
    ///
    /// # Time Complexity
    ///
    /// O(1)
    ///
    pub unsafe fn get_data_mut(&mut self, index: usize) -> Option<&mut D> {
        let node = self.data.get(index)?;
        // SAFETY: The caller guarantees initialization, and `&mut self` prevents other
        // access to this payload while the returned mutable reference is live.
        Some(unsafe { &mut *node.data.get().cast::<D>() })
    }
}

impl<'a, D> Storage<'a, D>
where
    D: SliceKey + Copy,
{
    /// Moves the nodes into a new byte buffer, using its aligned portion as the new backing storage.
    ///
    /// This function cannot shrink the storage capacity - it only allows expansion.
    /// All nodes (including gaps from deleted nodes) are copied to preserve the tree structure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::OutOfSpace`] without changing storage if the aligned portion
    /// cannot hold the current capacity.
    ///
    /// # Time Complexity
    ///
    /// O(n)
    pub fn expand(&mut self, bytes: &'a mut [u8]) -> Result<()> {
        let uninit_buffer = Self::aligned_slots(bytes);
        if uninit_buffer.len() < self.capacity() {
            return Err(Error::OutOfSpace);
        }

        // Initialize all new nodes with uninitialized data fields.
        // Nodes at indices 0..self.capacity() will be overwritten with copied data below.
        for elem in uninit_buffer.iter_mut() {
            elem.write(Node::new_uninit());
        }

        // SAFETY: All nodes have been initialized (though their data fields are uninitialized).
        // We can now safely convert from MaybeUninit<Node<D>> to Node<D>.
        let buffer = unsafe { slice::from_raw_parts(uninit_buffer.as_ptr().cast::<Node<D>>(), uninit_buffer.len()) };

        // When current capacity is 0, we just need to copy the data and build the available list
        if self.capacity() == 0 {
            self.data = buffer;
            Self::build_linked_list(self.data);
            // if the buffer is empty, we set the available list to null as is expected
            self.available.set(self.data.first().map(NodeTrait::as_mut_ptr).unwrap_or_default());
            return Ok(());
        }

        // Copy the old data into the new buffer for all existing nodes without touching MaybeUninit data. Copying it
        // is safe because D must implement Copy.
        for i in 0..self.capacity() {
            let old = self.data.get(i).expect("i < self.capacity()");
            let new_node = buffer.get(i).expect("i is in bounds");
            // SAFETY: D is Copy, so copying even uninitialized payload slots preserves
            // their state. The destination buffer is newly initialized and exclusively owned.
            unsafe { *new_node.data.get() = *old.data.get() };
            new_node.set_color(old.color());

            if let Some(left) = old.left() {
                let idx = self.idx(left.as_mut_ptr());
                new_node.set_left(buffer.get(idx));
            } else {
                new_node.set_left(None);
            }

            if let Some(right) = old.right() {
                let idx = self.idx(right.as_mut_ptr());
                new_node.set_right(buffer.get(idx));
            } else {
                new_node.set_right(None);
            }

            if let Some(parent) = old.parent() {
                let idx = self.idx(parent.as_mut_ptr());
                new_node.set_parent(buffer.get(idx));
            } else {
                new_node.set_parent(None);
            }
        }

        let new_slots = buffer.get(self.capacity()..).expect("expansion cannot shrink storage");
        Self::build_linked_list(new_slots);
        let new_head = new_slots.first();
        if self.available.get().is_null() {
            self.available.set(new_head.map(NodeTrait::as_mut_ptr).unwrap_or_default());
        } else {
            let head = buffer.get(self.idx(self.available.get())).expect("free-list head is valid");
            self.available.set(head.as_mut_ptr());
            let mut tail = head;
            while let Some(next) = tail.right() {
                tail = next;
            }
            tail.set_right(new_head);
            if let Some(new_head) = new_head {
                new_head.set_left(Some(tail));
            }
        }

        self.data = buffer;
        Ok(())
    }
}

pub(crate) trait NodeTrait<D>
where
    D: SliceKey,
{
    fn set_color(&self, color: bool);
    fn set_red(&self) {
        self.set_color(RED);
    }
    fn set_black(&self) {
        self.set_color(BLACK);
    }
    fn is_red(&self) -> bool;
    fn is_black(&self) -> bool;
    fn color(&self) -> bool;
    fn parent(&self) -> Option<&Node<D>>;
    // This trait function nor any of its implementations are used in the codebase, however the
    // pattern makes sense, and is kept for future possible use. If the implementation is ever
    // used, the #[allow(dead_code)] should be removed.
    #[allow(dead_code)]
    fn parent_ptr(&self) -> *mut Node<D>;
    fn set_parent(&self, node: Option<&Node<D>>);
    fn left(&self) -> Option<&Node<D>>;
    fn left_ptr(&self) -> *mut Node<D>;
    fn set_left(&self, node: Option<&Node<D>>);
    fn right(&self) -> Option<&Node<D>>;
    fn right_ptr(&self) -> *mut Node<D>;
    fn set_right(&self, node: Option<&Node<D>>);
    fn as_mut_ptr(&self) -> *mut Node<D>;
}

impl<D> NodeTrait<D> for Node<D>
where
    D: SliceKey,
{
    fn set_color(&self, color: bool) {
        self.color.set(color);
    }

    fn is_red(&self) -> bool {
        self.color.get() == RED
    }

    fn is_black(&self) -> bool {
        self.color.get() == BLACK
    }

    fn color(&self) -> bool {
        self.color.get()
    }

    fn parent(&self) -> Option<&Node<D>> {
        let node = self.parent.get();
        // SAFETY: If the pointer is not null, it points to a valid Node<D> in the storage.
        unsafe { node.as_ref() }
    }

    fn parent_ptr(&self) -> *mut Node<D> {
        self.parent.get()
    }

    fn set_parent(&self, node: Option<&Node<D>>) {
        match node {
            None => {
                self.parent.set(core::ptr::null_mut());
            }
            Some(node) => {
                self.parent.set(node.as_mut_ptr());
            }
        }
    }

    fn left(&self) -> Option<&Node<D>> {
        let node = self.left.get();
        // SAFETY: If the pointer is not null, it points to a valid Node<D> in the storage.
        unsafe { node.as_ref() }
    }

    fn left_ptr(&self) -> *mut Node<D> {
        self.left.get()
    }

    fn set_left(&self, node: Option<&Node<D>>) {
        match node {
            None => {
                self.left.set(core::ptr::null_mut());
            }
            Some(node) => {
                self.left.set(node.as_mut_ptr());
            }
        }
    }

    fn right(&self) -> Option<&Node<D>> {
        let node = self.right.get();
        // SAFETY: If the pointer is not null, it points to a valid Node<D> in the storage.
        unsafe { node.as_ref() }
    }

    fn right_ptr(&self) -> *mut Node<D> {
        self.right.get()
    }

    fn set_right(&self, node: Option<&Node<D>>) {
        match node {
            None => {
                self.right.set(core::ptr::null_mut());
            }
            Some(node) => {
                self.right.set(node.as_mut_ptr());
            }
        }
    }

    fn as_mut_ptr(&self) -> *mut Node<D> {
        core::ptr::from_ref(self).cast_mut()
    }
}

impl<D> NodeTrait<D> for Option<&Node<D>>
where
    D: SliceKey,
{
    fn set_color(&self, color: bool) {
        self.inspect(|n| n.set_color(color));
    }

    fn color(&self) -> bool {
        match self {
            Some(node) => node.color(),
            None => BLACK,
        }
    }

    fn is_red(&self) -> bool {
        match self {
            Some(node) => node.is_red(),
            None => false,
        }
    }

    fn is_black(&self) -> bool {
        match self {
            Some(node) => node.is_black(),
            None => true,
        }
    }

    fn parent(&self) -> Option<&Node<D>> {
        match self {
            Some(node) => node.parent(),
            None => None,
        }
    }

    fn parent_ptr(&self) -> *mut Node<D> {
        match self {
            Some(node) => node.parent_ptr(),
            None => core::ptr::null_mut(),
        }
    }

    fn set_parent(&self, node: Option<&Node<D>>) {
        self.inspect(|n| n.set_parent(node));
    }

    fn left(&self) -> Option<&Node<D>> {
        match self {
            Some(node) => node.left(),
            None => None,
        }
    }

    fn left_ptr(&self) -> *mut Node<D> {
        match self {
            Some(node) => node.left_ptr(),
            None => core::ptr::null_mut(),
        }
    }

    fn set_left(&self, node: Option<&Node<D>>) {
        self.inspect(|n| n.set_left(node));
    }

    fn right(&self) -> Option<&Node<D>> {
        match self {
            Some(node) => node.right(),
            None => None,
        }
    }

    fn right_ptr(&self) -> *mut Node<D> {
        match self {
            Some(node) => node.right_ptr(),
            None => core::ptr::null_mut(),
        }
    }

    fn set_right(&self, node: Option<&Node<D>>) {
        self.inspect(|n| n.set_right(node));
    }

    fn as_mut_ptr(&self) -> *mut Node<D> {
        match self {
            Some(node) => node.as_mut_ptr(),
            None => core::ptr::null_mut(),
        }
    }
}

pub(crate) struct Node<D>
where
    D: SliceKey,
{
    /// Payload mutation is independent of the node's links and color.
    data: UnsafeCell<MaybeUninit<D>>,
    color: Cell<bool>,
    parent: Cell<*mut Node<D>>,
    left: Cell<*mut Node<D>>,
    right: Cell<*mut Node<D>>,
}

impl<D> Node<D>
where
    D: SliceKey,
{
    /// Create a new node with uninitialized data.
    /// The data field must be initialized separately using `init_data()`.
    pub(crate) fn new_uninit() -> Self {
        Node {
            data: UnsafeCell::new(MaybeUninit::uninit()),
            color: Cell::new(RED),
            parent: Cell::default(),
            left: Cell::default(),
            right: Cell::default(),
        }
    }

    /// Initialize the data field of an uninitialized node.
    /// ## Safety
    /// The caller must exclusively own the uninitialized payload slot.
    pub(crate) unsafe fn init_data(&self, data: D) {
        // SAFETY: The caller exclusively owns this payload. Node links may remain shared.
        unsafe { (*self.data.get()).write(data) };
    }

    /// Creates a new Node with initialized data.
    /// Used for testing purposes.
    #[cfg(test)]
    pub(crate) fn new(data: D) -> Self {
        let mut node = Self::new_uninit();
        node.data.get_mut().write(data);
        node
    }

    /// Get a reference to the data, assuming it is initialized.
    /// ## Safety
    /// The caller must ensure the data field is initialized and not mutably borrowed.
    pub(crate) unsafe fn data(&self) -> &D {
        // SAFETY: Caller guarantees data is initialized
        unsafe { (*self.data.get()).assume_init_ref() }
    }

    pub(crate) fn height_and_balance(node: Option<&Node<D>>) -> (i32, bool) {
        match node {
            None => (0, true),
            Some(n) => {
                let (left_height, left_balance) = Self::height_and_balance(n.left());
                let (right_height, right_balance) = Self::height_and_balance(n.right());

                let height = core::cmp::max(left_height, right_height) + 1;
                let balance = left_balance && right_balance && (left_height - right_height).abs() <= 1;

                (height, balance)
            }
        }
    }

    pub(crate) fn sibling(node: &Node<D>) -> Option<&Node<D>> {
        let parent = node.parent()?;
        match node.as_mut_ptr() {
            ptr if ptr == parent.left_ptr() => parent.right(),
            ptr if ptr == parent.right_ptr() => parent.left(),
            _ => panic!("Node is not a child of its parent."),
        }
    }

    pub(crate) fn successor(node: &Node<D>) -> Option<&Node<D>> {
        let mut current = node.right()?;
        while let Some(left) = current.left() {
            current = left;
        }
        Some(current)
    }

    pub(crate) fn predecessor(node: &Node<D>) -> Option<&Node<D>> {
        let mut current = node.left()?;
        while let Some(right) = current.right() {
            current = right;
        }
        Some(current)
    }

    pub(crate) fn swap(node1: &Node<D>, node2: &Node<D>) {
        // Swap who the parent points to
        if node1.parent().left_ptr() == node1.as_mut_ptr() {
            node1.parent().set_left(Some(node2));
        } else {
            node1.parent().set_right(Some(node2));
        }

        if node2.parent().left_ptr() == node2.as_mut_ptr() {
            node2.parent().set_left(Some(node1));
        } else {
            node2.parent().set_right(Some(node1));
        }

        // Swap the colors
        let tmp_color = node1.color.get();
        node1.color.set(node2.color.get());
        node2.color.set(tmp_color);

        // Swap the parent pointers
        let tmp_parent = node1.parent.get();
        node1.parent.set(node2.parent.get());
        node2.parent.set(tmp_parent);

        // Swap the left pointers
        let tmp_left = node1.left.get();
        node1.left.set(node2.left.get());
        node2.left.set(tmp_left);

        // Swap the right pointers
        let tmp_right = node1.right.get();
        node1.right.set(node2.right.get());
        node2.right.set(tmp_right);

        // Update the parent pointers of the children
        if let Some(left) = node1.left() {
            left.set_parent(Some(node1));
        }

        if let Some(right) = node1.right() {
            right.set_parent(Some(node1));
        }

        if let Some(left) = node2.left() {
            left.set_parent(Some(node2));
        }

        if let Some(right) = node2.right() {
            right.set_parent(Some(node2));
        }
    }
}

impl<D> From<&Node<D>> for *mut Node<D>
where
    D: SliceKey,
{
    fn from(node: &Node<D>) -> *mut Node<D> {
        node.as_mut_ptr()
    }
}

impl<D: SliceKey> SliceKey for Node<D> {
    type Key = D::Key;
    fn key(&self) -> &Self::Key {
        // SAFETY: This method is only called on nodes that are in use (initialized).
        // Nodes in the available list are never accessed for their key.
        unsafe { self.data().key() }
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_storage_reports_aligned_capacity_and_rejects_shrink() {
        const SIZE: usize = node_size::<usize>();
        #[repr(align(64))]
        struct Buffer([u8; 8 * SIZE]);

        let mut initial = Buffer([0; 8 * SIZE]);
        let mut expanded = Buffer([0; 8 * SIZE]);
        let mut smaller = Buffer([0; 8 * SIZE]);
        let mut storage = Storage::<usize>::from_bytes(&mut initial.0[1..=4 * SIZE]);
        let capacity = storage.capacity();
        assert_eq!(capacity, 3);
        for value in 0..capacity {
            storage.add(value).unwrap();
        }
        assert_eq!(storage.add(99).err(), Some(Error::OutOfSpace));

        assert_eq!(storage.expand(&mut expanded.0[1..=6 * SIZE]), Ok(()));
        assert_eq!(storage.capacity(), 5);
        assert_eq!(storage.expand(&mut smaller.0[1..=5 * SIZE]), Err(Error::OutOfSpace));
        assert_eq!(storage.capacity(), 5);
        for index in 0..capacity {
            // SAFETY: These live slots were initialized above and preserved by expansion.
            assert_eq!(unsafe { *storage.get(index).unwrap().data() }, index);
        }
        storage.add(3).unwrap();
        storage.add(4).unwrap();
        assert_eq!(storage.add(5).err(), Some(Error::OutOfSpace));
    }

    #[test]
    fn test_storage_empty_and_undersized_buffers() {
        let mut empty = [];
        let mut short = [0; node_size::<usize>() - 1];
        let mut storage = Storage::<usize>::from_bytes(&mut empty);
        assert_eq!(storage.capacity(), 0);
        assert_eq!(storage.expand(&mut short), Ok(()));
        assert_eq!(storage.capacity(), 0);
        assert_eq!(storage.add(0).err(), Some(Error::OutOfSpace));
    }

    #[test]
    fn test_storage_aligns_overaligned_data_on_expand() {
        #[repr(align(64))]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        struct Aligned(usize);

        let mut slots = [0; buffer_len::<Aligned>(2)];
        let mut expanded = [0; buffer_len::<Aligned>(4)];
        let mut storage = Storage::<Aligned>::from_bytes(&mut slots);
        storage.add(Aligned(42)).unwrap();
        storage.expand(&mut expanded).unwrap();
        let node = storage.get(0).unwrap();
        // SAFETY: This live slot was initialized by add and preserved by expand.
        let data = unsafe { node.data() };
        assert_eq!(data.0, 42);
        assert!(core::ptr::from_ref(data).is_aligned());
        assert_eq!(storage.capacity(), 4);
    }

    #[test]
    fn test_storage() {
        let mut memory = [0; buffer_len::<usize>(10)];
        let mut storage = Storage::<usize>::from_bytes(&mut memory);

        // Fill the storage
        for i in 0..10 {
            let (index, node) = storage.add(i).unwrap();
            assert_eq!(index, i);
            // SAFETY: Node was just added with data, so it's initialized
            assert_eq!(unsafe { *node.data() }, i);
            assert_eq!(storage.len(), i + 1);
        }

        // Ensure we can't add more than the storage capacity
        assert!(storage.add(11).is_err());

        // Delete a node and add a new one, make sure the new one is in the same spot
        storage.delete(storage.get(5).unwrap().as_mut_ptr());
        let (index, node) = storage.add(11).unwrap();
        assert_eq!(index, 5);
        // SAFETY: Node was just added with data, so it's initialized
        assert_eq!(unsafe { *node.data() }, 11);

        // Mutate only the payload, leaving the node's ordering fields unchanged.
        {
            // SAFETY: Slot 5 is live and initialized above.
            let data = unsafe { storage.get_data_mut(5).unwrap() };
            assert_eq!(*data, 11);
            *data = 12;
        }
        let node = storage.get(5).unwrap();
        // SAFETY: Node is in use, so data is initialized
        assert_eq!(unsafe { *node.data() }, 12);
    }

    #[test]
    fn test_sibling() {
        let p1 = &Node::new(1);
        let p2 = &Node::new(2);
        let p3 = &Node::new(3);
        let p4 = &Node::new(4);

        p1.set_left(Some(p2));
        p2.set_parent(Some(p1));

        p1.set_right(Some(p3));
        p3.set_parent(Some(p1));

        p4.set_parent(Some(p1));

        // SAFETY: Test nodes are created with initialized data via Node::new()
        assert_eq!(unsafe { *Node::sibling(p2).unwrap().data() }, 3);
        // SAFETY: Test nodes are created with initialized data via Node::new()
        assert_eq!(unsafe { *Node::sibling(p3).unwrap().data() }, 2);
        assert!(Node::sibling(p1).is_none());
    }

    #[test]
    #[should_panic = "Node is not a child of its parent."]
    fn test_sibling_panic() {
        let p1 = &Node::new(1);
        let p2 = &Node::new(2);
        let p3 = &Node::new(3);
        let p4 = &Node::new(4);

        p1.set_left(Some(p2));
        p2.set_parent(Some(p1));

        p1.set_right(Some(p3));
        p3.set_parent(Some(p1));

        p4.set_parent(Some(p1));

        Node::sibling(p4);
    }

    #[test]
    fn test_predecessor() {
        let p1 = &Node::new(1);
        let p2 = &Node::new(2);
        let p3 = &Node::new(3);
        let p4 = &Node::new(4);

        p1.set_left(Some(p2));
        p2.set_parent(Some(p1));

        p2.set_left(Some(p3));
        p3.set_parent(Some(p2));

        p2.set_right(Some(p4));
        p4.set_parent(Some(p2));

        // SAFETY: Test nodes are created with initialized data via Node::new()
        assert_eq!(unsafe { *Node::predecessor(p1).unwrap().data() }, 4);
        assert!(Node::predecessor(p4).is_none());
    }

    #[test]
    fn test_successor() {
        let p1 = &Node::new(1);
        let p2 = &Node::new(2);
        let p3 = &Node::new(3);
        let p4 = &Node::new(4);

        p1.set_right(Some(p2));
        p2.set_parent(Some(p1));

        p2.set_left(Some(p3));
        p3.set_parent(Some(p2));

        p2.set_right(Some(p4));
        p4.set_parent(Some(p2));

        // SAFETY: Test nodes are created with initialized data via Node::new()
        assert_eq!(unsafe { *Node::successor(p1).unwrap().data() }, 3);
        assert!(Node::successor(p4).is_none());
    }

    #[test]
    fn test_expand_with_no_free_space() {
        const CAPACITY: usize = 5;
        let mut memory = [0; buffer_len::<usize>(CAPACITY)];
        let mut storage = Storage::<usize>::from_bytes(&mut memory);

        // Fill all the storage
        for i in 0..CAPACITY {
            storage.add(i).unwrap();
        }

        // Expand to the exact same capacity (no free space)
        let mut new_memory = [0; buffer_len::<usize>(CAPACITY)];
        storage.expand(&mut new_memory).unwrap();

        // Verify that available is null indicating no free space
        assert!(storage.available.get().is_null());

        // Verify that no more nodes can be added
        assert!(storage.add(99).is_err());
        assert_eq!(storage.len(), CAPACITY);
    }

    #[test]
    fn test_swap_works() {
        let p1 = Node::new(1);
        let p2 = Node::new(2);

        let l1 = Node::new(3);
        let l2 = Node::new(4);

        let r1 = Node::new(5);
        let r2 = Node::new(6);

        let node1 = Node::new(7);
        node1.set_red();
        let node2 = Node::new(8);
        node2.set_black();

        // Set up the tree
        node1.set_left(Some(&l1));
        l1.set_parent(Some(&node1));
        node1.set_right(Some(&r1));
        r1.set_parent(Some(&node1));
        node1.set_parent(Some(&p1));
        p1.set_left(Some(&node1));

        // set up the other tree
        node2.set_left(Some(&l2));
        l2.set_parent(Some(&node2));
        node2.set_right(Some(&r2));
        r2.set_parent(Some(&node2));
        node2.set_parent(Some(&p2));
        p2.set_right(Some(&node2));

        // Swap the nodes
        Node::swap(&node1, &node2);

        // Verify node1 is now in the place of node2
        assert!(node1.is_black());
        assert_eq!(node1.parent_ptr(), p2.as_mut_ptr());
        assert_eq!(p2.right_ptr(), node1.as_mut_ptr());
        assert_eq!(node1.left_ptr(), l2.as_mut_ptr());
        assert_eq!(l2.parent_ptr(), node1.as_mut_ptr());
        assert_eq!(node1.right_ptr(), r2.as_mut_ptr());
        assert_eq!(r2.parent_ptr(), node1.as_mut_ptr());

        // Verify node2 is now in the place of node1
        assert!(node2.is_red());
        assert_eq!(node2.parent_ptr(), p1.as_mut_ptr());
        assert_eq!(p1.left_ptr(), node2.as_mut_ptr());
        assert_eq!(node2.left_ptr(), l1.as_mut_ptr());
        assert_eq!(l1.parent_ptr(), node2.as_mut_ptr());
        assert_eq!(node2.right_ptr(), r1.as_mut_ptr());
        assert_eq!(r1.parent_ptr(), node2.as_mut_ptr());
    }

    #[test]
    fn test_expand_prevents_capacity_shrink() {
        // Verify that expand() prevents shrinking capacity
        const INITIAL_SIZE: usize = 10;
        let mut initial_memory = [0; buffer_len::<usize>(INITIAL_SIZE)];
        let mut storage = Storage::<usize>::from_bytes(&mut initial_memory);

        // Add some nodes
        storage.add(100).unwrap();
        storage.add(200).unwrap();
        storage.add(300).unwrap();

        // Now storage has capacity=10, length=3
        assert_eq!(storage.capacity(), 10);
        assert_eq!(storage.len(), 3);

        // Try to expand to smaller capacity (5 < 10)
        const SMALLER_SIZE: usize = 5;
        let mut smaller_memory = [0; buffer_len::<usize>(SMALLER_SIZE)];
        assert_eq!(storage.expand(&mut smaller_memory), Err(Error::OutOfSpace));
        assert_eq!(storage.capacity(), 10);
        assert_eq!(storage.len(), 3);
    }

    #[test]
    fn test_expand_preserves_sparse_live_slots() {
        let mut memory = [0; buffer_len::<usize>(8)];
        let mut storage = Storage::<usize>::from_bytes(&mut memory);
        for value in 0..8 {
            storage.add(value).unwrap();
        }
        for index in [0, 2, 4, 6] {
            let node = storage.get(index).unwrap().as_mut_ptr();
            storage.delete(node);
        }

        let mut expanded = [0; buffer_len::<usize>(16)];
        storage.expand(&mut expanded).unwrap();

        for index in [1, 3, 5, 7] {
            // SAFETY: These initialized slots were never deleted and must remain live after expansion.
            assert_eq!(unsafe { *storage.get(index).unwrap().data() }, index);
        }
        for value in 8..20 {
            let (index, _) = storage.add(value).unwrap();
            assert!(![1, 3, 5, 7].contains(&index));
        }
        assert_eq!(storage.len(), 16);
        assert_eq!(storage.add(20).err(), Some(Error::OutOfSpace));
    }

    #[test]
    fn test_expand_copies_all_nodes_including_gaps() {
        // Test that expand copies ALL nodes (capacity), not just len() nodes
        // Buffer layout: [VALID | VALID | INVALID | VALID | INVALID]
        const INITIAL_SIZE: usize = 10;
        let mut initial_memory = [0; buffer_len::<usize>(INITIAL_SIZE)];
        let mut storage = Storage::<usize>::from_bytes(&mut initial_memory);

        // Add 5 nodes at indices 0-4
        storage.add(100).unwrap(); // idx 0
        storage.add(200).unwrap(); // idx 1
        storage.add(300).unwrap(); // idx 2
        storage.add(400).unwrap(); // idx 3
        storage.add(500).unwrap(); // idx 4

        // Delete nodes at indices 2 and 3 to create gaps
        let node2_ptr = storage.get(2).unwrap().as_mut_ptr();
        let node3_ptr = storage.get(3).unwrap().as_mut_ptr();
        storage.delete(node2_ptr);
        storage.delete(node3_ptr);

        // Now add nodes that will use higher indices
        storage.add(600).unwrap(); // Reuses idx 3
        storage.add(700).unwrap(); // Reuses idx 2
        storage.add(800).unwrap(); // idx 5
        storage.add(900).unwrap(); // idx 6

        // Storage now has: capacity=10, len=7
        // Valid nodes spread across indices with gaps
        assert_eq!(storage.capacity(), 10);
        assert_eq!(storage.len(), 7);

        // Expand to larger capacity - should copy ALL nodes including invalid ones
        const LARGER_SIZE: usize = 20;
        let mut larger_memory = [0; buffer_len::<usize>(LARGER_SIZE)];
        storage.expand(&mut larger_memory).unwrap();

        // Verify all 7 nodes are still accessible
        assert_eq!(storage.len(), 7);
        assert_eq!(storage.capacity(), 20);

        // Verify we can access all nodes
        assert!(storage.get(0).is_some());
        assert!(storage.get(1).is_some());
        assert!(storage.get(2).is_some());
        assert!(storage.get(3).is_some());
        assert!(storage.get(4).is_some());
        assert!(storage.get(5).is_some());
        assert!(storage.get(6).is_some());
    }
}
