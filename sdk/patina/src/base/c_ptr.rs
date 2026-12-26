//! This module provides C pointer abstractions for safe pointer handling in Rust.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#[cfg(any(test, feature = "alloc"))]
use alloc::boxed::Box;
use core::{
    ffi::c_void,
    marker::PhantomData,
    mem::{self, ManuallyDrop},
    ptr::{self, NonNull},
};

#[derive(Copy)]
/// Ptr metadata is a struct that hold everything to rebuild the original pointer from this metadata.
pub struct PtrMetadata<'a, T> {
    /// The original pointer value.
    pub ptr_value: *const (),
    _container: PhantomData<&'a T>,
}

impl<T> Clone for PtrMetadata<'_, T> {
    fn clone(&self) -> Self {
        Self { ptr_value: self.ptr_value, _container: PhantomData }
    }
}

impl<'a, R: CPtr<'a, Type = T>, T> PtrMetadata<'a, R> {
    /// Attempts to retrieve the original pointer from the pointer metadata.
    ///
    /// Returns `None` if the stored pointer value is null.
    ///
    /// # Safety
    /// Caller must ensure that the pointed-to memory is still valid and uphold rust pointer invariants (e.g. no aliasing)
    pub unsafe fn try_into_original_ptr(self) -> Option<R> {
        // SAFETY: Caller guarantees that the memory is still valid and pointer invariants are upheld.
        // NonNull ensures the pointer is not null before transmuting back to the original pointer type.
        NonNull::new(self.ptr_value.cast::<T>().cast_mut()).map(|non_null| unsafe { mem::transmute_copy(&non_null) })
    }
}

/// Trait for type that can be used as pointer.
///
/// # Safety
///
/// Implementers must ensure that rust invariants around pointer usage (e.g. no aliasing) are respected.
pub unsafe trait CPtr<'a>: Sized {
    /// The type of the pointed-to value.
    type Type: Sized;

    /// Returns a pointer to the underlying data.
    fn as_ptr(&self) -> *const Self::Type;

    /// Consumes the `CPtr`, returning a raw pointer to the underlying data.
    fn into_ptr(self) -> *const Self::Type {
        let this = ManuallyDrop::new(self);
        this.as_ptr()
    }

    /// Returns a [`PtrMetadata`] that maintains the underlying lifetime and type information.
    fn metadata(&self) -> PtrMetadata<'a, Self> {
        PtrMetadata { ptr_value: self.as_ptr().cast(), _container: PhantomData }
    }
}

/// Trait for type that can be used as mutable pointer.
///
/// # Safety
///
/// implementers must ensure that rust invariants around pointer usage (e.g. no aliasing) are respected.
pub unsafe trait CMutPtr<'a>: CPtr<'a> {
    /// Returns a mutable pointer to the underlying data.
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        <Self as CPtr>::as_ptr(self) as *mut _
    }

    /// Consumes the `CMutPtr`, returning a mutable raw pointer to the underlying data.
    fn into_mut_ptr(self) -> *mut Self::Type {
        let mut this = ManuallyDrop::new(self);
        this.as_mut_ptr()
    }

    /// Consumes the `CMutPtr`, returning a [`PtrMetadata`] that can be used to reconstruct it.
    fn into_metadata(self) -> PtrMetadata<'a, Self> {
        PtrMetadata { ptr_value: self.into_mut_ptr().cast_const().cast(), _container: PhantomData }
    }
}

// Trait for type that can be used as pointer and that can not be null.
///
/// # Safety
///
/// implementers must ensure that rust invariants around pointer usage (e.g. no aliasing) are respected.
pub unsafe trait CRef<'a>: CPtr<'a> {
    /// Returns a reference to the pointed-to value.
    fn as_ref(&self) -> &Self::Type {
        // SAFETY: CRef trait guarantees the pointer is non-null and valid.
        // Implementers of CRef must ensure the pointed-to memory is valid for lifetime 'a.
        unsafe { self.as_ptr().as_ref().unwrap() }
    }
}

/// Trait for type that can be used as mutable pointer and that can not be null.
///
/// # Safety
///
/// implementers must ensure that rust invariants around pointer usage (e.g. no aliasing) are respected.
pub unsafe trait CMutRef<'a>: CRef<'a> + CMutPtr<'a> {
    /// Returns a mutable reference to the pointed-to value.
    fn as_mut(&mut self) -> &mut Self::Type {
        // SAFETY: CMutRef trait guarantees the pointer is non-null, valid, and exclusively accessible.
        // Implementers must ensure the pointed-to memory is valid for lifetime 'a and mutable.
        unsafe { self.as_mut_ptr().as_mut().unwrap() }
    }
}

// *const T
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CPtr<'static> for *const T {
    type Type = T;

    /// Returns a pointer to the underlying data.
    fn as_ptr(&self) -> *const Self::Type {
        *self
    }
}

// *mut T
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CPtr<'static> for *mut T {
    type Type = T;

    /// Returns a pointer to the underlying data.
    fn as_ptr(&self) -> *const Self::Type {
        *self
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CMutPtr<'static> for *mut T {}

// &T
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CPtr<'a> for &'a T {
    type Type = T;

    /// Returns a pointer to the underlying data.
    fn as_ptr(&self) -> *const Self::Type {
        core::ptr::from_ref(*self)
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CRef<'a> for &'a T {}

// &mut T
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CPtr<'a> for &'a mut T {
    type Type = T;

    /// Returns a pointer to the underlying data.
    fn as_ptr(&self) -> *const Self::Type {
        core::ptr::from_ref(*self)
    }

    fn into_ptr(self) -> *const Self::Type {
        ptr::from_mut(self)
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CRef<'a> for &'a mut T {}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CMutPtr<'a> for &'a mut T {
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        ptr::from_mut(*self)
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, T> CMutRef<'a> for &'a mut T {}

// Box<T>
#[cfg(any(test, feature = "alloc"))]
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CPtr<'_> for Box<T> {
    type Type = T;

    fn as_ptr(&self) -> *const Self::Type {
        core::ptr::from_ref(AsRef::as_ref(self))
    }

    fn into_ptr(self) -> *const Self::Type {
        Box::into_raw(self)
    }
}
#[cfg(any(test, feature = "alloc"))]
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CRef<'_> for Box<T> {}
#[cfg(any(test, feature = "alloc"))]
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CMutPtr<'_> for Box<T> {
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        ptr::from_mut(AsMut::as_mut(self))
    }
}
#[cfg(any(test, feature = "alloc"))]
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<T> CMutRef<'_> for Box<T> {}

// ()
// SAFETY: Use null pointer which is a valid c pointer.
unsafe impl CPtr<'static> for () {
    type Type = c_void;

    fn as_ptr(&self) -> *const Self::Type {
        ptr::null()
    }
}

// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl CMutPtr<'static> for () {
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        ptr::null_mut()
    }
}

// Option<T>
// SAFETY: Option<R> preserves the pointer semantics of R. None maps to null pointer,
// Some(r) delegates to r.as_ptr(). Memory layout and safety are preserved.
unsafe impl<'a, R: CPtr<'a, Type = T>, T> CPtr<'a> for Option<R> {
    type Type = T;

    fn as_ptr(&self) -> *const Self::Type {
        self.as_ref().map_or(ptr::null(), CPtr::as_ptr)
    }

    fn into_ptr(self) -> *const Self::Type {
        self.map_or(ptr::null(), CPtr::into_ptr)
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, R: CMutPtr<'a, Type = T>, T> CMutPtr<'a> for Option<R> {
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        self.as_mut().map_or(ptr::null_mut(), CMutPtr::as_mut_ptr)
    }
}

// ManuallyDrop<T>
// SAFETY: ManuallyDrop<R> is a transparent wrapper that preserves the memory layout
// and pointer semantics of R. Deref provides safe access to the inner R.
unsafe impl<'a, R: CPtr<'a, Type = T>, T> CPtr<'a> for ManuallyDrop<R> {
    type Type = T;

    fn as_ptr(&self) -> *const Self::Type {
        <R as CPtr>::as_ptr(&**self)
    }

    fn into_ptr(self) -> *const Self::Type {
        ManuallyDrop::into_inner(self).into_ptr()
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, R: CMutPtr<'a, Type = T>, T> CMutPtr<'a> for ManuallyDrop<R> {
    fn as_mut_ptr(&mut self) -> *mut Self::Type {
        <R as CMutPtr>::as_mut_ptr(&mut **self)
    }
}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, R: CRef<'a, Type = T>, T> CRef<'a> for ManuallyDrop<R> {}
// SAFETY: Memory layout and mutability are respected for these types.
unsafe impl<'a, R: CMutRef<'a, Type = T>, T> CMutRef<'a> for ManuallyDrop<R> {}

// SAFETY: NonNull<T> is a transparent wrapper around a non-null pointer that preserves
// the memory layout and pointer semantics of T.
unsafe impl<T> CPtr<'_> for NonNull<T> {
    type Type = T;

    fn as_ptr(&self) -> *const Self::Type {
        Self::as_ptr(*self)
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use core::ptr;

    use super::*;

    #[test]
    fn test_ref() {
        let mut foo = 10;
        let ptr = ptr::addr_of!(foo);

        assert_eq!(ptr, (&foo).as_ptr());
        assert_eq!(ptr, (&mut foo).as_mut_ptr());

        assert_eq!(ptr, std::ptr::from_ref((&foo).as_ref()));
        assert_eq!(ptr, std::ptr::from_ref((&mut foo).as_mut()));

        assert_eq!(ptr, (&mut foo).into_ptr());
        let mut foo = 10;
        let ptr = ptr::addr_of!(foo);
        assert_eq!(ptr, (&mut foo).into_mut_ptr());
    }

    #[test]
    fn test_box() {
        let b = Box::new(10);
        let b_ptr = ptr::from_ref(<Box<_> as AsRef<_>>::as_ref(&b));

        assert_eq!(b_ptr, CPtr::as_ptr(&b));
        let leaked = CPtr::into_ptr(b);
        assert_eq!(b_ptr, leaked);

        // Box should leak with into_ptr
        // SAFETY: leaked was returned by Box::into_raw through into_ptr and is still uniquely owned.
        let mut b = unsafe { Box::from_raw(leaked.cast_mut()) };
        assert_eq!(&10, <Box<_> as AsRef<_>>::as_ref(&b));

        assert_eq!(b_ptr, CMutPtr::as_mut_ptr(&mut b));
        assert_eq!(b_ptr, CMutPtr::into_mut_ptr(b));
    }

    #[test]
    fn test_c_ptr_metadata_preserves_ownership() {
        let metadata = Option::<Box<i32>>::None.into_metadata();
        // SAFETY: Null metadata contains no allocation to access or reclaim.
        assert!(unsafe { metadata.try_into_original_ptr() }.is_none());

        let metadata = Box::new(10).into_metadata();
        let ptr = metadata.ptr_value.cast::<i32>().cast_mut();
        // SAFETY: into_metadata transferred exclusive ownership of the live allocation to ptr.
        unsafe { *ptr = 20 };
        // SAFETY: The allocation is still live and uniquely owned, with no outstanding references.
        let value = unsafe { metadata.try_into_original_ptr() }.unwrap();
        assert_eq!(*value, 20);

        let mut value = 10;
        let reference = &mut value;
        let metadata = reference.into_metadata();
        // SAFETY: into_metadata stores the live, exclusively borrowed value's pointer.
        let reference = unsafe { metadata.try_into_original_ptr() }.unwrap();
        *reference = 20;
        assert_eq!(value, 20);
    }

    #[test]
    fn test_unit_type() {
        assert_eq!(ptr::null(), ().as_ptr());
        assert_eq!(ptr::null_mut(), ().as_mut_ptr());
    }

    #[test]
    fn test_option() {
        assert_eq!(ptr::null(), (Option::<Box<i32>>::None).as_ptr());
        assert_eq!(ptr::null_mut(), (Option::<Box<i32>>::None).as_mut_ptr());

        let b = Box::new(10);
        let ptr = b.as_ptr();
        assert_eq!(ptr, Some(b).as_ptr());

        let b = Box::new(10);
        let ptr = b.as_ptr();
        assert_eq!(ptr, Some(b).as_mut_ptr());

        let b = Box::new(10);
        let ptr = b.as_ptr();
        assert_eq!(ptr, Some(b).into_ptr());

        let b = Box::new(10);
        let ptr = b.as_ptr();
        assert_eq!(ptr, Some(b).into_mut_ptr());
    }

    #[test]
    fn test_manually_drop() {
        let b = Box::new(10);
        let ptr = b.as_ptr();
        let mut mdb = ManuallyDrop::new(b);
        assert_eq!(ptr, mdb.as_ptr());
        assert_eq!(ptr, mdb.as_mut_ptr());
        let leaked = mdb.into_ptr();
        assert_eq!(ptr, leaked);

        // SAFETY: leaked uniquely owns the Box allocation consumed by into_ptr.
        let mdb = ManuallyDrop::new(unsafe { Box::from_raw(leaked.cast_mut()) });
        assert_eq!(ptr, mdb.into_mut_ptr());

        assert_eq!(ptr::null(), ManuallyDrop::new(()).as_ptr());
        assert_eq!(ptr::null_mut(), ManuallyDrop::new(()).as_mut_ptr());
    }
}
