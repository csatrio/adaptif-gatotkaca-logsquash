//! Loom models of the gate of `src/concurrency/gate.rs`. Run them with `just loom`: they are compiled only with `--cfg logsquash_loom`,
//! which builds the gate's flag, its list lock and the parking of its threads from loom's types, so that loom tries
//! every interleaving (and every stale read that the orderings allow) of the code that ships.
//!
//! What they check:
//! - **Nobody meets inside.** Whoever is inside adds one to a counter with a relaxed load and a relaxed store, so the
//!   gate alone orders the visits: two inside at once, or a visit that the gate's orderings do not put after the one
//!   before (loom then lets it read the old count), loses an addition, and the count is checked at the end.
//! - **No wake-up is lost.** A thread or task that found the gate busy must get in once it is free. One that is left
//!   parked is a deadlock, which loom reports (it aborts the test process, so there is no test that expects one).
//!
//! Each model is one race, and each tries every interleaving: none is bounded (the two models of three threads take
//! a few seconds, the others less than one).

#![cfg(logsquash_loom)]

use logsquash_tests::gate::{Gate, GateGuard};
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread::{self, Thread};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Wake, Waker};

/// A gate and what it guards.
struct Guarded {
    gate: Gate,
    /// Counted up by whoever is inside, with nothing but the gate between the visits.
    visits: AtomicUsize,
}

impl Guarded {
    fn new() -> Arc<Self> {
        Arc::new(Self { gate: Gate::new(), visits: AtomicUsize::new(0) })
    }

    /// What a holder does inside. The caller holds a guard of `self.gate`.
    fn visit(&self, _proof: &GateGuard<'_>) {
        let visits = self.visits.load(Ordering::Relaxed);
        self.visits.store(visits + 1, Ordering::Relaxed);
    }

    fn enter_and_visit(&self) {
        let guard = self.gate.enter();
        self.visit(&guard);
    }

    /// Enters as a task does: polls, parks until its waker is called, polls again.
    fn enter_as_task_and_visit(&self) {
        let state = std::sync::Arc::new(ThreadWaker { thread: thread::current(), woken: AtomicBool::new(false) });
        let waker = Waker::from(state.clone());
        let mut cx = Context::from_waker(&waker);
        let mut enter = pin!(self.gate.enter_async());
        let guard = loop {
            if let Poll::Ready(guard) = enter.as_mut().poll(&mut cx) {
                break guard;
            }
            while !state.woken.swap(false, Ordering::AcqRel) {
                thread::park();
            }
        };
        self.visit(&guard);
    }
}

/// Wakes the model thread that polls. (`std`'s `Arc` here: `Waker` is made from it.)
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for ThreadWaker {
    fn wake(self: std::sync::Arc<Self>) {
        // A swap, not a store: the waking side and the parking side both change the flag with a read-modify-write, as
        // `gk_block_on` of `adaptif-gatotkaca-utils` does.
        self.woken.swap(true, Ordering::AcqRel);
        self.thread.unpark();
    }
}

#[test]
fn a_thread_enters_while_the_holder_releases() {
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let waiter = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_and_visit())
        };
        shared.visit(&guard);
        drop(guard);
        waiter.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2);
        assert!(shared.gate.try_enter().is_some());
    });
}

#[test]
fn two_threads_enter_a_free_gate() {
    loom::model(|| {
        let shared = Guarded::new();
        let other = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_and_visit())
        };
        shared.enter_and_visit();
        other.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2);
    });
}

#[test]
fn a_task_waits_and_the_release_wakes_it() {
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let task = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_as_task_and_visit())
        };
        drop(guard);
        task.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 1);
    });
}

#[test]
fn two_tasks_poll_a_free_gate() {
    loom::model(|| {
        let shared = Guarded::new();
        let other = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_as_task_and_visit())
        };
        shared.enter_as_task_and_visit();
        other.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2);
    });
}

#[test]
fn try_enter_races_the_release_and_leaves_no_waiter() {
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let trier = {
            let shared = shared.clone();
            thread::spawn(move || {
                // refused or inside, never waiting
                let guard = shared.gate.try_enter();
                guard.iter().for_each(|guard| shared.visit(guard));
                guard.is_some()
            })
        };
        shared.visit(&guard);
        drop(guard);
        // the gate may be the trier's now: this thread waits for it like anyone
        shared.enter_and_visit();
        let entered = trier.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2 + usize::from(entered));
    });
}

#[test]
fn a_poisoned_gate_is_seen_by_whoever_enters_next() {
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let next = {
            let shared = shared.clone();
            thread::spawn(move || {
                let _guard = shared.gate.enter();
                // stored before the gate opened
                assert!(shared.gate.panicked());
            })
        };
        shared.gate.poison();
        drop(guard);
        next.join().unwrap();
    });
}

#[test]
fn two_waiters_and_one_release() {
    // one release wakes both: one gets in, the other waits again and is woken by that one's release
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                thread::spawn(move || shared.enter_and_visit())
            })
            .collect();
        drop(guard);
        waiters.into_iter().for_each(|waiter| waiter.join().unwrap());
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2);
    });
}

#[test]
fn a_task_and_a_thread_wait_for_one_release() {
    loom::model(|| {
        let shared = Guarded::new();
        let guard = shared.gate.enter();
        let thread_waiter = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_and_visit())
        };
        let task_waiter = {
            let shared = shared.clone();
            thread::spawn(move || shared.enter_as_task_and_visit())
        };
        drop(guard);
        thread_waiter.join().unwrap();
        task_waiter.join().unwrap();
        assert_eq!(shared.visits.load(Ordering::Relaxed), 2);
    });
}
