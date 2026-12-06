//! The loom model of the lock-free protocol of `src/pool.rs` that this crate owns. Run it with `just loom`: it is compiled
//! only with `--cfg gk_loom`, which also builds the sleepers word of the crate from loom's atomics, so that loom tries
//! every interleaving (and every stale read that the orderings allow) of the code that ships.
//!
//! - The wake-up handshake of the pool: the real `Sleepers` word with a stand-in for the call queue. The queue of
//!   `adaptif-gatotkaca-utils` is built from `std` atomics, which loom cannot see, so the stand-in is one loom atomic
//!   with the queue's orderings: a push is a `SeqCst` read-modify-write, a reap is a relaxed load and then an acquire
//!   swap, `has_work` is an acquire load. The loops of the worker and of the submitter are those of `pool::work` and
//!   `BlockingPool::submit`. A call that is pushed and never run leaves the main thread parked: a deadlock.
//!
//! The reply of a call (the oneshot that carries it) is not modelled here: it is `adaptif-gatotkaca-utils`'s, which runs
//! its own loom models of the slot (a send against a wait, a poll, a second poll and an abandon) and of the node's trip
//! home. Before 0.5.0 this file also held models of this crate's own completion, which that oneshot replaced.
//!
//! Loom gives a `SeqCst` access no more than `AcqRel` and models `fence(SeqCst)` exactly, so the handshake passes only
//! because of its fences: without the fence in `Sleepers::pick` or `Sleepers::announce` the handshake models deadlock
//! (tried by hand when they were written; a deadlock aborts the test process, so there is no test that expects one).

#![cfg(gk_loom)]

use adaptif_gatotkaca_logsquash::pool::Sleepers;
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread::{self, Thread};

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
