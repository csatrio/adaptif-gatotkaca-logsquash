//! Loom models of the two lock-free protocols of `src/pool.rs`. Run them with `just loom`: they are compiled only with
//! `--cfg gk_loom`, which also builds the completion and the sleepers word of the crate from loom's atomics and cells,
//! so that loom tries every interleaving (and every stale read that the orderings allow) of the code that ships.
//!
//! - The completion: a poll, a second poll with another waker and the drop of the receiving end, each against the
//!   completer completing or being dropped on another thread. Loom checks every access to the two cells; the models
//!   check that the value arrives or is dropped exactly once and that a waiting task is always woken (a lost wake-up
//!   is a deadlock, which loom reports).
//! - The wake-up handshake of the pool: the real `Sleepers` word with a stand-in for the job queue. The queue of
//!   `adaptif-gatotkaca-utils` is built from `std` atomics, which loom cannot see, so the stand-in is one loom atomic
//!   with the queue's orderings: a push is a `SeqCst` read-modify-write, a reap is a relaxed load and then an acquire
//!   swap, `has_work` is an acquire load. The loops of the worker and of the submitter are those of `pool::work` and
//!   `BlockingPool::submit`. A job that is pushed and never run leaves the main thread parked: a deadlock.
//!
//! Loom gives a `SeqCst` access no more than `AcqRel` and models `fence(SeqCst)` exactly, so the handshake passes only
//! because of its fences: without the fence in `Sleepers::pick` or `Sleepers::announce` the handshake models deadlock
//! (tried by hand when they were written, with three more mutations of the completion; a deadlock aborts the test
//! process, so there is no test that expects one).

#![cfg(gk_loom)]

use adaptif_gatotkaca_logsquash::pool::{Abandoned, Completion, Sleepers, completion};
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread::{self, Thread};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Wake, Waker};

/// Wakes the model thread that polls. (`std`'s `Arc` here: `Waker` is made from it.)
struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl Wake for ThreadWaker {
    fn wake(self: std::sync::Arc<Self>) {
        // A swap, not a store: loom lets a read-modify-write (the swap in `wait`) read either of two stores that do not
        // know of each other, where a real one reads the later; a swap here knows of the one in `wait`.
        self.woken.swap(true, Ordering::AcqRel);
        self.thread.unpark();
    }
}

fn waker() -> (std::sync::Arc<ThreadWaker>, Waker) {
    let state = std::sync::Arc::new(ThreadWaker { thread: thread::current(), woken: AtomicBool::new(false) });
    (state.clone(), Waker::from(state))
}

fn poll<T>(completion: &mut Completion<T>, waker: &Waker) -> Poll<Result<T, Abandoned>> {
    Pin::new(completion).poll(&mut Context::from_waker(waker))
}

/// Polls until the completion is ready, parking in between. A wake-up that never comes is a deadlock.
fn wait<T>(mut completion: Completion<T>) -> Result<T, Abandoned> {
    let (state, waker) = waker();
    loop {
        if let Poll::Ready(output) = poll(&mut completion, &waker) {
            return output;
        }
        while !state.woken.swap(false, Ordering::AcqRel) {
            thread::park();
        }
    }
}

/// A value that counts its drops, in a counter that outlives the model's threads.
struct Counted(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counted() -> (std::sync::Arc<std::sync::atomic::AtomicUsize>, Counted) {
    let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (drops.clone(), Counted(drops))
}

#[test]
fn a_poll_races_the_completion() {
    loom::model(|| {
        let (drops, value) = counted();
        let (done, result) = completion();
        let completer = thread::spawn(move || done.complete(value));
        let value = wait(result).expect("the completer completed");
        completer.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0, "the value is the waiter's");
        drop(value);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_poll_with_another_waker_races_the_completion() {
    loom::model(|| {
        let (drops, value) = counted();
        let (done, mut result) = completion();
        let completer = thread::spawn(move || done.complete(value));
        // the first waker is replaced by the one of `wait`, unless the value came first
        let (_first, first) = waker();
        if let Poll::Ready(value) = poll(&mut result, &first) {
            drop(value.expect("the completer completed"));
        } else {
            drop(wait(result).expect("the completer completed"));
        }
        completer.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_poll_races_the_drop_of_the_completer() {
    loom::model(|| {
        let (done, result) = completion::<Counted>();
        let completer = thread::spawn(move || drop(done));
        assert!(wait(result).is_err(), "nothing was completed");
        completer.join().unwrap();
    });
}

#[test]
fn the_drop_of_a_completion_races_the_completion() {
    loom::model(|| {
        let (drops, value) = counted();
        let (done, result) = completion();
        let completer = thread::spawn(move || done.complete(value));
        // never polled: the value is dropped by whichever end goes last
        drop(result);
        completer.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn the_drop_of_a_waiting_completion_races_the_completion() {
    loom::model(|| {
        let (drops, value) = counted();
        let (done, mut result) = completion();
        let completer = thread::spawn(move || done.complete(value));
        // polled once, so a waker may be stored when the drop comes: it takes the waker back or leaves it to the
        // completer, which then wakes a task that no longer waits
        let (_state, waker) = waker();
        let taken = poll(&mut result, &waker);
        drop(result);
        completer.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), usize::from(taken.is_pending()), "a value that was not taken is dropped");
        drop(taken);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn the_drop_of_a_waiting_completion_races_the_drop_of_the_completer() {
    loom::model(|| {
        let (done, mut result) = completion::<Counted>();
        let completer = thread::spawn(move || drop(done));
        let (_state, waker) = waker();
        let _ = poll(&mut result, &waker);
        drop(result);
        completer.join().unwrap();
    });
}

// ---------------------------------------------------------------------------------------------------------------------
// The wake-up handshake

/// What stands for the pool: the real sleepers word, and a count of queued jobs in place of the queue.
struct Pool {
    queued: AtomicUsize,
    sleepers: Sleepers,
    closed: AtomicBool,
    ran: AtomicUsize,
}

impl Pool {
    /// `GkMpmcLane::push` and then the submitter's half, as in `BlockingPool::submit`.
    fn submit(&self, workers: &[Thread]) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        if let Some(worker) = self.sleepers.pick() {
            workers[worker].unpark();
        }
    }

    /// `GkTreiberMpmc::try_reap`: an empty lane is only read.
    fn reap(&self) -> usize {
        if self.queued.load(Ordering::Relaxed) == 0 { 0 } else { self.queued.swap(0, Ordering::Acquire) }
    }

    /// `pool::work`. `main` waits for the jobs to be run.
    fn work(&self, index: usize, main: &Thread) {
        loop {
            let closed = self.closed.load(Ordering::Acquire);
            loop {
                let jobs = self.reap();
                if jobs == 0 {
                    break;
                }
                self.ran.fetch_add(jobs, Ordering::Release);
                main.unpark();
            }
            if closed {
                return;
            }
            self.sleepers.announce(index);
            if self.queued.load(Ordering::Acquire) == 0 {
                thread::park();
            }
            self.sleepers.retract(index);
        }
    }
}

/// `producers` threads submit one job each to `workers` workers, tried in every interleaving with at most
/// `preemption_bound` preemptions (`None`: every interleaving, which for four threads does not end in minutes). Every
/// job must be run before the pool is closed: the main thread parks until then, so a job left in the queue with every
/// worker asleep is a deadlock.
fn handshake(producers: usize, workers: usize, preemption_bound: Option<usize>) {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = preemption_bound;
    model.check(move || {
        let pool = Arc::new(Pool {
            queued: AtomicUsize::new(0),
            sleepers: Sleepers::new(),
            closed: AtomicBool::new(false),
            ran: AtomicUsize::new(0),
        });
        let main = thread::current();
        let worker_handles: Vec<_> = (0..workers)
            .map(|index| {
                let (pool, main) = (pool.clone(), main.clone());
                thread::spawn(move || pool.work(index, &main))
            })
            .collect();
        let threads: Vec<Thread> = worker_handles.iter().map(|handle| handle.thread().clone()).collect();
        let producer_handles: Vec<_> = (0..producers)
            .map(|_| {
                let (pool, threads) = (pool.clone(), threads.clone());
                thread::spawn(move || pool.submit(&threads))
            })
            .collect();
        while pool.ran.load(Ordering::Acquire) < producers {
            thread::park();
        }
        // `PoolInner::drop`
        pool.closed.store(true, Ordering::Release);
        threads.iter().for_each(Thread::unpark);
        producer_handles.into_iter().chain(worker_handles).for_each(|handle| handle.join().unwrap());
        assert_eq!(pool.ran.load(Ordering::Acquire), producers);
    });
}

#[test]
fn one_producer_one_worker_the_job_always_runs() {
    handshake(1, 1, None);
}

#[test]
fn two_producers_one_worker_the_jobs_always_run() {
    handshake(2, 1, Some(3));
}

#[test]
fn one_producer_two_workers_the_job_always_runs() {
    handshake(1, 2, Some(3));
}
