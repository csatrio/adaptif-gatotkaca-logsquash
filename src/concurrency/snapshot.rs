//! Values that many threads read without a lock and that one thread at a time replaces whole: [`Snapshot`] and
//! [`SnapshotOption`], over the copy of `arc-swap` in `helpers` (the only place
//! that names it).
//!
//! A reader gets an `Arc` of the value that was current when it loaded; a value is never changed in place, so what a
//! reader holds stays consistent however long it keeps it.
//!
//! **Rule S1.** Every `store` (and `take`) of one cell is made by the holder of one named exclusion: the commit gate,
//! the reload gate, the writer token, or the unique owner of a writer object. The field that holds a cell says which.
//! A holder can therefore load, compute and store without losing another holder's store. Cells that have no such
//! exclusion (several threads may replace them at once) are replaced with [`Snapshot::rcu`], or tolerate that the last
//! store wins; the field says so.

use crate::helpers::arc_swap::{ArcSwap, ArcSwapOption};
use std::sync::Arc;

/// A value read without a lock and replaced whole (see the [module documentation](self) for who may store).
pub(crate) struct Snapshot<T>(ArcSwap<T>);

impl<T> Snapshot<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(ArcSwap::from_pointee(value))
    }

    /// The current value. It never blocks and never waits for a `store`.
    pub(crate) fn load(&self) -> Arc<T> {
        self.0.load_full()
    }

    /// Replaces the value. Readers that loaded the old one keep it.
    pub(crate) fn store(&self, value: T) {
        self.0.store(Arc::new(value));
    }

    /// Replaces the value with `update(current)` and runs `update` again if another thread replaced the value
    /// meanwhile: for the cells that have no single exclusion (rule S1). `update` returns the `Arc` it was given to
    /// leave the value as it is.
    pub(crate) fn rcu(&self, mut update: impl FnMut(&Arc<T>) -> Arc<T>) {
        self.0.rcu(|current| update(current));
    }
}

impl<T> Snapshot<Vec<T>> {
    /// Replaces the list with `longer` unless the stored list is at least as long: for lists that only grow and
    /// that several threads may extend with the same elements at once. The longer list stays.
    #[cfg_attr(not(feature = "mmap"), allow(dead_code))] // its one caller, `Region::refresh`, needs the `mmap` feature
    pub(crate) fn keep_longer(&self, longer: Arc<Vec<T>>) {
        self.rcu(|stored| if stored.len() >= longer.len() { Arc::clone(stored) } else { Arc::clone(&longer) });
    }
}

/// A [`Snapshot`] that may be empty.
pub(crate) struct SnapshotOption<T>(ArcSwapOption<T>);

impl<T> SnapshotOption<T> {
    pub(crate) fn new(value: Option<T>) -> Self {
        Self(ArcSwapOption::from_pointee(value))
    }

    pub(crate) fn empty() -> Self {
        Self(ArcSwapOption::empty())
    }

    /// The current value, if there is one. It never blocks.
    pub(crate) fn load(&self) -> Option<Arc<T>> {
        self.0.load_full()
    }

    /// Whether there is a value now (without taking a reference to it).
    pub(crate) fn is_some(&self) -> bool {
        self.0.load().is_some()
    }

    /// Replaces the value; returns the one that was there.
    pub(crate) fn store(&self, value: T) -> Option<Arc<T>> {
        self.store_arc(Arc::new(value))
    }

    /// [`SnapshotOption::store`] of a value the caller keeps a reference to.
    pub(crate) fn store_arc(&self, value: Arc<T>) -> Option<Arc<T>> {
        self.0.swap(Some(value))
    }

    /// Empties the cell; returns the value that was there.
    pub(crate) fn take(&self) -> Option<Arc<T>> {
        self.0.swap(None)
    }
}
