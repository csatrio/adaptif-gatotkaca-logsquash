// Copied from arc-swap 1.9.5, Copyright (c) 2017 arc-swap developers, MIT OR Apache-2.0.
// Modified: see VENDORED.md in this folder.

use super::RefCnt;

/// A trait describing things that can be turned into a raw pointer.
pub trait AsRaw<T> {
    /// Converts the value into a raw pointer.
    fn as_raw(&self) -> *mut T;
}

impl<T: RefCnt> AsRaw<T::Base> for &T {
    fn as_raw(&self) -> *mut T::Base {
        T::as_ptr(self)
    }
}
