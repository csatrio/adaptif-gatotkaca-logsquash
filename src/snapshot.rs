//! Values that many threads read without a lock and that one thread at a time replaces whole: [`Snapshot`] and
//! [`SnapshotOption`], over the `arc-swap` crate (the only place that names it).
//!
//! A reader gets an `Arc` of the value that was current when it loaded; a value is never changed in place, so what a
//! reader holds stays consistent however long it keeps it.
//!
//! **Rule S1.** Every `store` (and `take`) of one cell is made by the holder of one named exclusion: the commit gate,
//! the reload gate, the writer token, or the unique owner of a writer object. The field that holds a cell says which.
//! A holder can therefore load, compute and store without losing another holder's store. Cells that have no such
//! exclusion (several threads may replace them at once) are replaced with [`Snapshot::rcu`], or tolerate that the last
//! store wins; the field says so.

use arc_swap::{ArcSwap, ArcSwapOption};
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

    /// A look at the value that takes no reference to it (see [`Peek`]).
    pub(crate) fn peek(&self) -> Peek<T> {
        Peek(self.0.load())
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

/// A look at the value of a [`SnapshotOption`] that takes no reference to it: for a read that ends at once.
/// It keeps what it saw alive; hold it for a call, not in a struct.
pub(crate) struct Peek<T>(arc_swap::Guard<Option<Arc<T>>>);

impl<T> Peek<T> {
    pub(crate) fn get(&self) -> Option<&T> {
        self.0.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loaded_value_outlives_a_store() {
        let cell = Snapshot::new(vec![1, 2, 3]);
        let old = cell.load();
        cell.store(vec![4]);
        assert_eq!((&old[..], &cell.load()[..]), (&[1, 2, 3][..], &[4][..]));
        cell.rcu(|current| Arc::new(current.iter().map(|x| x + 1).collect()));
        assert_eq!(*cell.load(), [5]);
        let before = cell.load();
        cell.rcu(Arc::clone);
        assert!(Arc::ptr_eq(&before, &cell.load()), "an update that returns its argument stores nothing new");
    }

    #[test]
    fn an_option_is_stored_and_taken() {
        let cell = SnapshotOption::<String>::empty();
        assert!(cell.load().is_none() && cell.take().is_none());
        assert!(cell.store("a".to_owned()).is_none());
        assert!(cell.is_some());
        assert_eq!(cell.store("b".to_owned()).as_deref().map(String::as_str), Some("a"));
        let held = cell.load().unwrap();
        assert_eq!(cell.take().as_deref().map(String::as_str), Some("b"));
        assert!(cell.load().is_none());
        assert_eq!(*held, "b");
        assert_eq!(SnapshotOption::new(Some(7)).load().as_deref(), Some(&7));
    }

    // One race per test from here on, sized for Miri (`just miri` tries several schedules of each) and run in full
    // natively.

    const fn sized(native: u64, miri: u64) -> u64 {
        if cfg!(miri) { miri } else { native }
    }

    #[test]
    fn concurrent_rcu_updates_lose_nothing() {
        let (threads, updates) = (sized(8, 3), sized(10_000, 40));
        let cell = Arc::new(Snapshot::new(0u64));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let cell = cell.clone();
                std::thread::spawn(move || (0..updates).for_each(|_| cell.rcu(|n| Arc::new(**n + 1))))
            })
            .collect();
        handles.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(*cell.load(), threads * updates);
    }

    #[test]
    fn two_rcu_updates_of_one_value_both_count() {
        // the smallest case: both read the same value, one of them has to run again
        for _ in 0..sized(2_000, 20) {
            let cell = Arc::new(Snapshot::new(Vec::<u8>::new()));
            let handles: Vec<_> = (0..2u8)
                .map(|id| {
                    let cell = cell.clone();
                    std::thread::spawn(move || cell.rcu(|list| Arc::new(list.iter().copied().chain([id]).collect())))
                })
                .collect();
            handles.into_iter().for_each(|t| t.join().unwrap());
            let mut list = (*cell.load()).clone();
            list.sort_unstable();
            assert_eq!(list, [0, 1]);
        }
    }

    #[test]
    fn a_load_races_a_store_and_sees_whole_values_in_order() {
        let stores = sized(20_000, 60);
        let cell = Arc::new(Snapshot::new(vec![0u64; 4]));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let cell = cell.clone();
                std::thread::spawn(move || {
                    let mut last = 0;
                    while last < stores {
                        let value = cell.load();
                        // a value is replaced whole and never changed: all four are the same number, never an older one
                        assert!(value.iter().all(|n| *n == value[0]), "{value:?}");
                        assert!(value[0] >= last, "{} after {last}", value[0]);
                        last = value[0];
                    }
                })
            })
            .collect();
        let held = cell.load();
        (1..=stores).for_each(|n| cell.store(vec![n; 4]));
        readers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(*held, [0; 4], "a reader keeps what it loaded");
    }

    #[test]
    fn an_rcu_that_keeps_the_value_races_a_store() {
        // the reader of a mapped region does this: it keeps the stored list unless its own is longer
        for _ in 0..sized(2_000, 20) {
            let cell = Arc::new(Snapshot::new(1u64));
            let keeper = {
                let cell = cell.clone();
                std::thread::spawn(move || cell.rcu(|n| if **n >= 2 { Arc::clone(n) } else { Arc::new(2) }))
            };
            cell.rcu(|n| if **n >= 3 { Arc::clone(n) } else { Arc::new(3) });
            keeper.join().unwrap();
            assert_eq!(*cell.load(), 3, "the larger value wins in either order");
        }
    }

    #[test]
    fn the_longer_list_stays_when_several_threads_extend_it() {
        // `Region::refresh` of a read-only mapped region: readers extend one list with the same elements at once, each
        // as far as the chunk count it read (thread `id` adds `id + 1` elements), so lists of different lengths race
        let (threads, rounds) = (4u64, sized(200, 20));
        let cell = Arc::new(Snapshot::new(Vec::<u64>::new()));
        let start = Arc::new(std::sync::Barrier::new(threads as usize));
        let handles: Vec<_> = (0..threads)
            .map(|id| {
                let (cell, start) = (cell.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    let mut longest = 0;
                    for _ in 0..rounds {
                        let list = cell.load();
                        assert!(list.iter().enumerate().all(|(i, n)| *n == i as u64), "{list:?}");
                        // once this thread's list is in, the stored list is never shorter than it
                        assert!(list.len() >= longest, "a shorter list overwrote a longer one: {} < {longest}", list.len());
                        let longer: Vec<u64> = (0..=list.len() as u64 + id).collect();
                        longest = longest.max(longer.len());
                        cell.keep_longer(Arc::new(longer));
                    }
                    longest
                })
            })
            .collect();
        let longest = handles.into_iter().map(|t| t.join().unwrap()).max().unwrap();
        let list = cell.load();
        assert!(list.iter().enumerate().all(|(i, n)| *n == i as u64), "{list:?}");
        assert!(list.len() >= longest, "a shorter list overwrote a longer one: {} < {longest}", list.len());
    }

    /// A value that counts its drops.
    struct Counted(u64, Arc<std::sync::atomic::AtomicU64>);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn a_take_races_a_load() {
        for round in 0..sized(2_000, 20) {
            let drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let cell = Arc::new(SnapshotOption::new(Some(Counted(round, drops.clone()))));
            let loader = {
                let cell = cell.clone();
                std::thread::spawn(move || {
                    let seen = cell.is_some();
                    // the value or nothing, never a value that was freed
                    let loaded = cell.load();
                    assert!(loaded.as_ref().is_none_or(|value| value.0 == round));
                    (seen, loaded.is_some())
                })
            };
            let taken = cell.take().expect("only this thread takes");
            assert_eq!(taken.0, round);
            let (seen, loaded) = loader.join().unwrap();
            assert!(seen || !loaded, "a value does not come back after a take");
            assert!(cell.load().is_none());
            assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 0, "the taker still holds the value");
            drop(taken);
            assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 1, "dropped once, by its last holder");
        }
    }

    #[test]
    fn a_peek_keeps_its_value_while_the_cell_is_emptied() {
        for round in 0..sized(2_000, 20) {
            let drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let cell = Arc::new(SnapshotOption::new(Some(Counted(round, drops.clone()))));
            let peek = cell.peek();
            let taker = {
                let cell = cell.clone();
                std::thread::spawn(move || drop(cell.take().expect("only this thread takes")))
            };
            taker.join().unwrap();
            assert!(cell.load().is_none());
            assert_eq!(peek.get().map(|value| value.0), Some(round), "the peek reads the value it saw");
            assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 0, "the peek keeps the value alive");
            drop(peek);
            assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 1, "dropped once the peek is gone");
        }
    }

    #[test]
    fn two_takes_of_one_value_give_it_to_one() {
        for _ in 0..sized(2_000, 20) {
            let cell = Arc::new(SnapshotOption::new(Some(7u64)));
            let takers: Vec<_> = (0..2)
                .map(|_| {
                    let cell = cell.clone();
                    std::thread::spawn(move || cell.take().is_some())
                })
                .collect();
            let got: Vec<bool> = takers.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(got.iter().filter(|got| **got).count(), 1, "{got:?}");
        }
    }

    #[test]
    fn stores_and_takes_hand_every_value_out_once() {
        // The file pool counts on this: of the swaps on one cell, exactly one gets each value back.
        let (stores, drops) = (sized(5_000, 40), Arc::new(std::sync::atomic::AtomicU64::new(0)));
        let cell = Arc::new(SnapshotOption::<Counted>::empty());
        let storer = {
            let (cell, drops) = (cell.clone(), drops.clone());
            std::thread::spawn(move || (0..stores).filter(|n| cell.store(Counted(*n, drops.clone())).is_some()).count() as u64)
        };
        let taker = {
            let cell = cell.clone();
            std::thread::spawn(move || (0..stores).filter(|_| cell.take().is_some()).count() as u64)
        };
        let returned = storer.join().unwrap() + taker.join().unwrap();
        let left = u64::from(cell.take().is_some());
        assert_eq!(returned + left, stores, "a value was handed out twice or not at all");
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), stores);
    }
}
