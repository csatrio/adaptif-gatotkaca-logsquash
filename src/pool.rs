//! The blocking thread pool behind [`PoolFs`](crate::PoolFs), and the one-shot [`Completion`] that carries a job's result
//! back to the task that awaits it.
//!
//! A pool runs jobs of one type, an enum whose [`PoolJob::run`] is a `match`: there is no boxed closure and no `dyn`.
//! [`BlockingPool::submit`] never blocks and never fails. It pushes the job into the submitting thread's own lane of a
//! [`GkTreiberMpmc`] queue (one compare-and-swap) and wakes a sleeping worker if there is one. A thread keeps its lane
//! until it ends. A job that cannot be queued (every one of the
//! [`GK_MPMC_MAX_LANES`](adaptif_gatotkaca_utils::GK_MPMC_MAX_LANES) lanes is held by another living thread, or no
//! worker thread could be started) runs on the submitting thread instead, which is correct and only slower;
//! [`BlockingPool::inline_runs`] counts those.
//!
//! Threads: none until the first `submit`, which starts the workers (`logsquash-io-<n>`). A worker with nothing to do
//! parks. When the last [`BlockingPool`] handle of a pool is dropped, its workers run what is still queued and exit;
//! the drop does not wait for them.
//!
//! With `mapped` and `filebytes`, this is the only module that uses `unsafe`. These rules make it sound.
//!
//! **Jobs in the queue** (the contracts are those of `adaptif-gatotkaca-utils`, `AGENTS.md`, "Safety rules"):
//! - N1. A [`Node`] is allocated with `Box` and leaked into exactly one [`GkMpmcLane::push`]. The submitting thread
//!   writes the job into it before the push and never touches it afterwards ("a node is in at most one queue at a
//!   time", "payload written before the push", "don't touch a node after pushing it").
//! - N2. A pointer that a [`GkMpmcChain`](adaptif_gatotkaca_utils::GkMpmcChain) yields belongs to the worker that got
//!   it and to nobody else, so the worker turns it back into its `Box` once ("after a reap the chain is yours alone").
//! - N3. A node that is never run is freed by the queue with the default [`TreiberNode::drop_node`], which is
//!   `Box::from_raw`: it matches N1 ("allocation matches `drop_node`"). That drops the job, and a job that owns a
//!   [`Completer`] thereby tells its [`Completion`] that it was abandoned.
//! - N4. A lane is used by one thread: it lives in a thread-local table ([`Lanes`]) and never leaves it, except to be
//!   dropped.
//!
//! **Waking workers** (the protocol of the queue's module documentation, "Waking workers"): a submitter pushes (a
//! `SeqCst` compare-and-swap), runs `fence(SeqCst)`, and then loads the [`Sleepers`] word; a worker sets its bit in the
//! word, runs `fence(SeqCst)`, and then asks the queue whether it has work, and parks only if it has none. Whichever
//! fence comes first, the load after the other one sees the write before the first: either the submitter sees the bit
//! (and unparks that worker) or the worker sees the job. A submitter that sees a bit clears it before it unparks, so
//! two submitters wake two workers; a cleared bit is therefore always followed by an unpark of its worker, and a worker
//! whose `park` returns, for whatever reason, reaps until the queue is empty and announces itself again before it parks
//! again. The same handshake covers a chain that a worker shares in a chain slot: the worker runs the submitter's half
//! after the reap, and a worker about to park looks at
//! [`shared_chains`](adaptif_gatotkaca_utils::GkTreiberMpmc::shared_chains) after its fence and parks with a timeout
//! while there is one, so the jobs behind a job that blocks are taken over ("Rescuing a stalled chain").
//!
//! **The cells of a [`Completion`]** (one allocation, shared by the [`Completer`] and the [`Completion`]): its state
//! says who may touch which cell.
//! - V. `value` is written once, by the completer, while the state is `EMPTY` or `WAITING` (the completion does not
//!   touch it then). The completer then stores `READY` (release). The completion reads the value only after it loaded
//!   `READY` (acquire), once, and stores `TAKEN`. Whoever frees the allocation drops a value that is `READY` and was
//!   never taken.
//! - W. `waker` belongs to the completion while the state is `EMPTY`: it writes its waker and then moves the state from
//!   `EMPTY` to `WAITING`, which hands the cell to the completer. To write the cell again (a poll with another waker,
//!   or its own drop) the completion first moves the state back from `WAITING` to `EMPTY`; if that fails, the
//!   completer has finished, and the completion does not touch the cell again. The completer touches the cell only
//!   after its swap to `READY` or `ABANDONED` returned `WAITING`: from then on the cell is the completer's alone.
//! - Only the completer stores `READY` and `ABANDONED`, once (it is consumed, or dropped, once); only the completion
//!   stores `WAITING`, `EMPTY` and `TAKEN`.
//!
//! `just miri` runs this module's tests under Miri and `just loom` runs the loom models of the completion and of the
//! wake-up handshake (`tests/loom_pool.rs`); run both when this file changes. Under `--cfg gk_loom` the completion and
//! the sleepers word are built from loom's types, so only the loom models may run then.

#![allow(unsafe_code)]

use adaptif_gatotkaca_utils::{GkMpmcLane, GkTreiberMpmc, GkTreiberMpmcConfig, TreiberNode};
use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::mem::MaybeUninit;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64 as Counter, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{JoinHandle, LocalKey, Thread};

/// The types that the loom models must see: loom's under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`),
/// `std`'s otherwise.
mod model {
    #[cfg(gk_loom)]
    pub(super) use loom::cell::UnsafeCell;
    #[cfg(gk_loom)]
    pub(super) use loom::sync::Arc;
    #[cfg(gk_loom)]
    pub(super) use loom::sync::atomic::{AtomicU8, AtomicU64, fence};
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::Arc;
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::atomic::{AtomicU8, AtomicU64, fence};

    /// `std`'s cell with the two methods of loom's, which checks every access in a model.
    #[cfg(not(gk_loom))]
    pub(super) struct UnsafeCell<T>(std::cell::UnsafeCell<T>);

    #[cfg(not(gk_loom))]
    impl<T> UnsafeCell<T> {
        pub(super) const fn new(value: T) -> Self {
            Self(std::cell::UnsafeCell::new(value))
        }

        pub(super) fn with<R>(&self, f: impl FnOnce(*const T) -> R) -> R {
            f(self.0.get())
        }

        pub(super) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
            f(self.0.get())
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Completion

/// Nothing happened yet: no waker is stored, no value is written.
const EMPTY: u8 = 0;
/// The completion stored its waker and waits for the completer.
const WAITING: u8 = 1;
/// The completer wrote the value.
const READY: u8 = 2;
/// The completion took the value.
const TAKEN: u8 = 3;
/// The completer was dropped without a value.
const ABANDONED: u8 = 4;

/// What both ends share. See rules V and W of the [module documentation](self).
struct Slot<T> {
    state: model::AtomicU8,
    value: model::UnsafeCell<MaybeUninit<T>>,
    waker: model::UnsafeCell<Option<Waker>>,
}

// SAFETY: the two ends are on different threads, and the cells are only touched as rules V and W say, which gives each
// access to a cell exclusively to one end. The value crosses from the completer's thread to the completion's (or is
// dropped on either), hence `T: Send`; a `Waker` is `Send` and `Sync`.
unsafe impl<T: Send> Send for Slot<T> {}
// SAFETY: as above; a `&Slot` gives no access to the value except through the two ends.
unsafe impl<T: Send> Sync for Slot<T> {}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        // Relaxed: both ends are gone, and their last stores happened before this drop (the reference count orders
        // them).
        if self.state.load(Ordering::Relaxed) == READY {
            // SAFETY: rule V: `READY` means the value was written and was not taken, and nobody else is left to take it.
            self.value.with_mut(|value| unsafe { (*value).assume_init_drop() });
        }
    }
}

/// The completer of a [`Completion`] was dropped without completing it: the job that owned it panicked, or was
/// dropped without being run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Abandoned;

/// The sending end of a [`completion`]: [`complete`](Self::complete) it, once. Dropping it instead makes the
/// [`Completion`] yield [`Abandoned`].
pub struct Completer<T> {
    slot: model::Arc<Slot<T>>,
    completed: bool,
}

/// The receiving end of a [`completion`]: a future of the value given to [`Completer::complete`], or of [`Abandoned`].
/// It may be dropped at any time, before or after the completer is done; a value that nobody took is dropped with the
/// allocation.
#[must_use = "a completion does nothing unless it is polled"]
pub struct Completion<T> {
    slot: model::Arc<Slot<T>>,
}

/// A one-shot hand-over of one value from the thread that computes it to the task that awaits it: one allocation, no
/// lock.
pub fn completion<T: Send>() -> (Completer<T>, Completion<T>) {
    let slot = model::Arc::new(Slot {
        state: model::AtomicU8::new(EMPTY),
        value: model::UnsafeCell::new(MaybeUninit::uninit()),
        waker: model::UnsafeCell::new(None),
    });
    (Completer { slot: slot.clone(), completed: false }, Completion { slot })
}

impl<T> Completer<T> {
    /// Hands `value` to the [`Completion`] and wakes the task that waits for it.
    pub fn complete(mut self, value: T) {
        // SAFETY: rule V: the state is `EMPTY` or `WAITING` (this is the only place that leaves them for `READY`, and
        // `self` is consumed), so the completion does not touch the value, and nothing was written yet.
        self.slot.value.with_mut(|cell| unsafe {
            (*cell).write(value);
        });
        self.completed = true;
        self.finish(READY);
    }

    /// Stores the final `state` and wakes the waiting task, if one waits.
    fn finish(&self, state: u8) {
        // Release publishes the value; acquire makes the waker visible that the completion stored before `WAITING`.
        if self.slot.state.swap(state, Ordering::AcqRel) == WAITING {
            // SAFETY: rule W: the swap found `WAITING`, so the completion handed the cell over, and it cannot take it
            // back: that needs a compare-and-swap from `WAITING`, which the state will never be again.
            let waker = self.slot.waker.with_mut(|cell| unsafe { (*cell).take() });
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<T> Drop for Completer<T> {
    fn drop(&mut self) {
        if !self.completed {
            self.finish(ABANDONED);
        }
    }
}

impl<T> Future for Completion<T> {
    type Output = Result<T, Abandoned>;

    /// # Panics
    /// If it is polled again after it returned the value.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let slot = &*self.slot;
        // Acquire (here and where a compare-and-swap fails): pairs with the completer's swap, so a `READY` that is
        // seen comes with the value.
        let mut state = slot.state.load(Ordering::Acquire);
        if state == WAITING {
            // An earlier poll handed the waker cell over. Take it back before touching it (rule W).
            state = match slot.state.compare_exchange(WAITING, EMPTY, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => EMPTY,
                Err(now) => now,
            };
        }
        if state == EMPTY {
            // SAFETY: rule W: the state is `EMPTY` (loaded, or just stored by this thread), only this end stores
            // `WAITING`, and the completer does not touch the cell unless it finds `WAITING`.
            slot.waker.with_mut(|cell| match unsafe { &mut *cell } {
                // keeps the stored waker if it wakes the same task
                Some(waker) => waker.clone_from(cx.waker()),
                empty => *empty = Some(cx.waker().clone()),
            });
            // Release publishes the waker to the completer's swap.
            match slot.state.compare_exchange(EMPTY, WAITING, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Poll::Pending,
                // The completer finished meanwhile. It found `EMPTY`, so it wakes nobody: the result is taken now.
                Err(now) => state = now,
            }
        }
        match state {
            READY => {
                // SAFETY: rule V: `READY` was loaded with acquire, so the value is written; it is read once, because
                // `TAKEN` is stored right after and only this end reads.
                let value = slot.value.with(|cell| unsafe { (*cell).assume_init_read() });
                slot.state.store(TAKEN, Ordering::Release);
                Poll::Ready(Ok(value))
            }
            ABANDONED => Poll::Ready(Err(Abandoned)),
            _ => panic!("a completion was polled after it returned its value"),
        }
    }
}

impl<T> Drop for Completion<T> {
    fn drop(&mut self) {
        // A waker left with the completer keeps its task alive until the job is done: take it back if the completer
        // has not finished (rule W).
        if self.slot.state.compare_exchange(WAITING, EMPTY, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            // SAFETY: rule W: the state is `EMPTY` again, by this end, so the cell is this end's. The waker is moved
            // out before it is dropped, so its destructor runs outside the cell.
            let waker = self.slot.waker.with_mut(|cell| unsafe { (*cell).take() });
            drop(waker);
        }
    }
}

impl<T> fmt::Debug for Completer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completer").finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Completion<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completion").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Sleepers

/// Most workers of one pool: one bit each in the [`Sleepers`] word.
pub const MAX_WORKERS: usize = 64;

/// Submitting threads a pool has lanes for unless told otherwise (the default of the queue).
pub const DEFAULT_PRODUCERS: usize = 32;

/// Most submitting threads a pool can have lanes for (one cache line each, allocated with the pool).
pub const MAX_PRODUCERS: usize = 4096;

/// The state word of the wake-up handshake (see the [module documentation](self)): bit `n` is set while worker `n` is
/// parked or about to park.
pub struct Sleepers {
    word: model::AtomicU64,
}

impl Sleepers {
    /// No worker sleeps.
    pub fn new() -> Self {
        Self { word: model::AtomicU64::new(0) }
    }

    /// The worker's half, before it parks: sets the bit of `worker` (below [`MAX_WORKERS`]) and runs the fence. The
    /// worker then looks for work once more and parks only if there is none.
    pub fn announce(&self, worker: usize) {
        debug_assert!(worker < MAX_WORKERS);
        self.word.fetch_or(1 << worker, Ordering::SeqCst);
        model::fence(Ordering::SeqCst);
    }

    /// The worker's half, after its park returned or when it found work after all: clears its bit.
    pub fn retract(&self, worker: usize) {
        self.word.fetch_and(!(1 << worker), Ordering::SeqCst);
    }

    /// The submitter's half, after its push: runs the fence, then picks a sleeping worker and clears its bit, so that
    /// the next call picks another one. The caller must unpark the worker it gets: its bit no longer says that it
    /// sleeps.
    pub fn pick(&self) -> Option<usize> {
        model::fence(Ordering::SeqCst);
        // Relaxed: the fences order this load after the announcement of a worker that did not see the push; the word
        // carries no other data.
        let mut word = self.word.load(Ordering::Relaxed);
        while word != 0 {
            let worker = word.trailing_zeros() as usize;
            match self.word.compare_exchange_weak(word, word & !(1 << worker), Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(worker),
                Err(now) => word = now,
            }
        }
        None
    }
}

impl Default for Sleepers {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Sleepers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleepers").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Pool

/// A job of a [`BlockingPool`]: an enum with one variant per kind of work.
pub(crate) trait PoolJob: Send + Sized + 'static {
    /// Does the work, on a worker thread or (see the [module documentation](self)) on the submitting thread. A panic
    /// is caught: the job is dropped, and the thread goes on.
    fn run(self);

    /// The lanes of the current thread for jobs of this type. Write it with [`pool_job_lanes!`]: a `static` cannot be
    /// generic, so each job type declares its own.
    fn lanes() -> &'static LocalKey<Lanes<Self>>;
}

/// Writes [`PoolJob::lanes`] for the job type `$job`.
macro_rules! pool_job_lanes {
    ($job:ty) => {
        fn lanes() -> &'static std::thread::LocalKey<$crate::pool::Lanes<$job>> {
            thread_local! {
                static LANES: $crate::pool::Lanes<$job> = const { $crate::pool::Lanes::new() };
            }
            &LANES
        }
    };
}
pub(crate) use pool_job_lanes;

/// A queued job: the queue links nodes through `next` (rules N1 to N3 of the [module documentation](self)).
struct Node<J> {
    next: AtomicPtr<Node<J>>,
    job: J,
}

impl<J> TreiberNode for Node<J> {
    type Value = J;

    fn next(&self) -> &AtomicPtr<Self> {
        &self.next
    }

    fn value(&self) -> &J {
        &self.job
    }
}

/// The lane of one thread in one pool.
struct Lane<J: PoolJob> {
    /// Which pool: compared by address, which stays this pool's as long as this `Weak` holds the allocation.
    pool: Weak<Shared<J>>,
    lane: GkMpmcLane<Node<J>>,
}

/// The lanes of one thread, one per pool it submits to: a short list searched by pool. A lane is released when its
/// thread ends, or when the thread takes a lane of another pool after the lane's own pool has gone.
pub(crate) struct Lanes<J: PoolJob>(RefCell<Vec<Lane<J>>>);

impl<J: PoolJob> Lanes<J> {
    pub(crate) const fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }
}

/// What the workers and the handles of a pool share.
struct Shared<J: PoolJob> {
    queue: GkTreiberMpmc<Node<J>>,
    sleepers: Sleepers,
    /// The workers that were started, by number: set once, before the first job is queued.
    threads: OnceLock<Box<[Thread]>>,
    /// The last handle is gone: workers exit once the queue is empty.
    closed: AtomicBool,
}

impl<J: PoolJob> Shared<J> {
    /// The submitter's half of the handshake: unparks one sleeping worker, if any.
    fn wake_one(&self) {
        if let Some(worker) = self.sleepers.pick() {
            // `threads` is set before any job is queued, and only started workers set a bit
            if let Some(thread) = self.threads.get().and_then(|threads| threads.get(worker)) {
                thread.unpark();
            }
        }
    }
}

/// What the handles of a pool share; dropped with the last of them.
struct PoolInner<J: PoolJob> {
    shared: Arc<Shared<J>>,
    /// Workers to start (1 to [`MAX_WORKERS`]).
    threads: usize,
    /// Kept so that a test can join the workers; dropping them detaches the threads.
    handles: OnceLock<Vec<JoinHandle<()>>>,
    inline_runs: Counter,
    /// How many thread starts succeed, to test the failure of one.
    #[cfg(test)]
    spawn_limit: usize,
}

/// A handle to a pool of threads that run blocking jobs of type `J`. See the [module documentation](self). Cloning
/// gives another handle to the same pool.
pub(crate) struct BlockingPool<J: PoolJob> {
    inner: Arc<PoolInner<J>>,
}

impl<J: PoolJob> Clone for BlockingPool<J> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl<J: PoolJob> fmt::Debug for BlockingPool<J> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockingPool").field("threads", &self.inner.threads).finish_non_exhaustive()
    }
}

/// Runs a job. A panic in it ends here (the panic hook has reported it): the job is dropped by the unwinding, which
/// tells whoever waits for it (see [`Completer`]), and the thread goes on to the next job.
fn run_job<J: PoolJob>(job: J) {
    // The result carries nothing but the panic's payload. `AssertUnwindSafe`: the job is consumed, so nothing of it
    // can be seen half-changed afterwards.
    let _ = catch_unwind(AssertUnwindSafe(|| job.run()));
}

/// The loop of worker `index`.
fn work<J: PoolJob>(shared: &Shared<J>, index: usize) {
    let rescue_after = shared.queue.config().rescue_after;
    loop {
        // Read before the reaps: every job was pushed through a handle, so before the last handle was dropped and
        // `closed` was stored (release); a `true` loaded here (acquire) therefore comes with every push, and the
        // reaps below see them all. Jobs in a chain slot belong to a worker that is still running them.
        let closed = shared.closed.load(Ordering::Acquire);
        while let Some(chain) = shared.queue.try_reap() {
            if chain.published() {
                // The rest of the reap waits in a chain slot behind the job this worker runs first: a sleeping worker
                // must look at the slots from time to time (it parks with a timeout once it sees the chain).
                shared.wake_one();
            }
            for node in chain {
                // SAFETY: rule N2: the chain handed this node to this worker alone; rule N1: it came from `Box::leak`.
                let node = unsafe { Box::from_raw(node.as_ptr()) };
                run_job(node.job);
            }
        }
        if closed {
            return;
        }
        shared.sleepers.announce(index);
        if !shared.queue.has_work() {
            // A wake-up that came before the park left its token, so the park returns at once; one that has nothing
            // to do with the pool (parks may return for no reason) just runs the loop again.
            if shared.queue.shared_chains() > 0 {
                std::thread::park_timeout(rescue_after);
            } else {
                std::thread::park();
            }
        }
        shared.sleepers.retract(index);
    }
}

impl<J: PoolJob> PoolInner<J> {
    /// Starts the workers, in order, until one cannot be started. An empty list means that no job can be queued.
    fn start(&self) -> Box<[Thread]> {
        let mut handles = Vec::with_capacity(self.threads);
        for index in 0..self.threads {
            #[cfg(test)]
            if index >= self.spawn_limit {
                break;
            }
            let shared = self.shared.clone();
            match std::thread::Builder::new().name(format!("logsquash-io-{index}")).spawn(move || work(&shared, index)) {
                Ok(handle) => handles.push(handle),
                // the operating system has no thread to give: the pool works with those it got, or runs jobs inline
                Err(_) => break,
            }
        }
        let threads = handles.iter().map(|handle| handle.thread().clone()).collect();
        // set once: `start` runs once, inside the `OnceLock` of `threads`
        let _ = self.handles.set(handles);
        threads
    }

    fn run_inline(&self, job: J) {
        self.inline_runs.fetch_add(1, Ordering::Relaxed);
        run_job(job);
    }
}

impl<J: PoolJob> Drop for PoolInner<J> {
    fn drop(&mut self) {
        // `closed`, then the unparks: a worker that parks after it loaded `false` finds the token of its unpark.
        self.shared.closed.store(true, Ordering::Release);
        for thread in self.shared.threads.get().into_iter().flatten() {
            thread.unpark();
        }
    }
}

impl<J: PoolJob> BlockingPool<J> {
    /// A pool of `threads` workers (clamped to 1 to [`MAX_WORKERS`]). Starts no thread: the first
    /// [`submit`](Self::submit) does.
    #[cfg_attr(not(test), allow(dead_code))] // the file system builds its pools with `with_producers`
    pub(crate) fn new(threads: usize) -> Self {
        Self::with_producers(threads, DEFAULT_PRODUCERS)
    }

    /// A pool of `threads` workers whose queue has a lane for each of `producers` submitting threads (clamped to 1 to
    /// [`MAX_PRODUCERS`]). A thread keeps its lane until it ends; the jobs of a thread that finds no lane free run on
    /// that thread. The lanes are allocated with the pool, one cache line each.
    pub(crate) fn with_producers(threads: usize, producers: usize) -> Self {
        Self::build(threads, producers, usize::MAX)
    }

    #[cfg_attr(not(test), allow(unused_variables))] // `spawn_limit` exists for a test
    fn build(threads: usize, producers: usize, spawn_limit: usize) -> Self {
        let config = GkTreiberMpmcConfig::DEFAULT.with_max_lanes(producers.clamp(1, MAX_PRODUCERS));
        let shared = Arc::new(Shared {
            // the only rule of the configuration is at least one lane, which the clamp gives; should the queue refuse it
            // all the same, the default one (32 lanes) only means more jobs run on their submitting thread
            queue: GkTreiberMpmc::with_config(config).unwrap_or_else(|_| GkTreiberMpmc::new()),
            sleepers: Sleepers::new(),
            threads: OnceLock::new(),
            closed: AtomicBool::new(false),
        });
        Self {
            inner: Arc::new(PoolInner {
                shared,
                threads: threads.clamp(1, MAX_WORKERS),
                handles: OnceLock::new(),
                inline_runs: Counter::new(0),
                #[cfg(test)]
                spawn_limit,
            }),
        }
    }

    /// Runs `job` on a worker thread, soon. Never fails and never waits for a job (the very first call starts the
    /// worker threads, and calls that come during that wait for it). If the job cannot be queued it runs here, before
    /// this returns (see the [module documentation](self)).
    pub(crate) fn submit(&self, job: J) {
        let inner = &*self.inner;
        let shared = &inner.shared;
        if shared.threads.get_or_init(|| inner.start()).is_empty() {
            return inner.run_inline(job);
        }
        let mut job = Some(job);
        // Lanes of pools that are gone. Dropped after the table is released: the drop of a lane can free its queue
        // and the jobs left in it, and a job's drop may wake a task, which is foreign code.
        let mut gone = Vec::new();
        // An error means that the thread is ending and its table is gone: the job runs inline below.
        let _ = J::lanes().try_with(|lanes| {
            // The table is borrowed only here, and nothing below calls foreign code, so it is free; if it is not, the
            // job runs inline.
            let Ok(mut lanes) = lanes.0.try_borrow_mut() else { return };
            let index = match lanes.iter().position(|lane| std::ptr::eq(lane.pool.as_ptr(), Arc::as_ptr(shared))) {
                Some(index) => index,
                None => {
                    let mut index = 0;
                    while index < lanes.len() {
                        if lanes[index].pool.strong_count() == 0 {
                            gone.push(lanes.swap_remove(index));
                        } else {
                            index += 1;
                        }
                    }
                    // an error means that every lane of the queue is held by another thread
                    let Ok(lane) = shared.queue.lane() else { return };
                    lanes.push(Lane { pool: Arc::downgrade(shared), lane });
                    lanes.len() - 1
                }
            };
            let Some(job) = job.take() else { return };
            let node = NonNull::from(Box::leak(Box::new(Node { next: AtomicPtr::new(std::ptr::null_mut()), job })));
            // SAFETY: rule N1: the node is new and valid, in no other queue, its job is written, and it is not used
            // here again; rule N4: the lane is this thread's. If it is never run the queue frees it as it was
            // allocated (rule N3).
            unsafe { lanes[index].lane.push(node) };
        });
        drop(gone);
        match job {
            Some(job) => inner.run_inline(job),
            None => shared.wake_one(),
        }
    }

    /// How many jobs ran on the thread that submitted them.
    #[cfg(test)]
    pub(crate) fn inline_runs(&self) -> u64 {
        self.inner.inline_runs.load(Ordering::Relaxed)
    }

    /// Drops this handle, which must be the last one of its pool, and joins the workers. Returns how many there were.
    #[cfg(test)]
    pub(crate) fn shut_down(self) -> usize {
        let mut inner = Arc::try_unwrap(self.inner).ok().expect("the pool has other handles");
        let handles = inner.handles.take().unwrap_or_default();
        drop(inner);
        handles.into_iter().map(|handle| handle.join().expect("a worker thread panicked")).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::tests::block_on;
    use adaptif_gatotkaca_utils::GK_MPMC_MAX_LANES;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Barrier, mpsc};
    use std::task::Wake;
    use std::time::Duration;

    /// A lost wake-up leaves a job in the queue for ever: whoever waits for jobs gives up after this long. Miri's
    /// clock runs with the interpreter, which is slow.
    const WATCHDOG: Duration = Duration::from_secs(if cfg!(miri) { 600 } else { 30 });

    enum TestJob {
        /// Counts that it ran.
        Count { runs: Arc<Vec<AtomicUsize>>, index: usize },
        /// Answers with its value.
        Reply { value: usize, done: Completer<usize> },
        /// Answers with the name of the thread that runs it.
        Name { done: Completer<Option<String>> },
        /// Blocks until it is told to go on.
        Wait { until: mpsc::Receiver<()>, done: Completer<()> },
        /// Panics, holding a completer.
        Panic { _done: Completer<usize> },
    }

    impl PoolJob for TestJob {
        fn run(self) {
            match self {
                TestJob::Count { runs, index } => {
                    runs[index].fetch_add(1, Ordering::Relaxed);
                }
                TestJob::Reply { value, done } => done.complete(value),
                TestJob::Name { done } => done.complete(std::thread::current().name().map(str::to_owned)),
                TestJob::Wait { until, done } => {
                    until.recv_timeout(WATCHDOG).expect("the job was never told to go on");
                    done.complete(());
                }
                TestJob::Panic { .. } => panic!("a job that panics (expected in this test)"),
            }
        }

        pool_job_lanes!(TestJob);
    }

    fn counters(len: usize) -> Arc<Vec<AtomicUsize>> {
        Arc::new((0..len).map(|_| AtomicUsize::new(0)).collect())
    }

    fn reply(pool: &BlockingPool<TestJob>, value: usize) -> Completion<usize> {
        let (done, result) = completion();
        pool.submit(TestJob::Reply { value, done });
        result
    }

    /// Counts its wake-ups.
    #[derive(Default)]
    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl CountingWaker {
        fn new() -> (Arc<Self>, Waker) {
            let counter = Arc::new(Self::default());
            (counter.clone(), Waker::from(counter))
        }

        fn wakes(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn poll_with<T>(completion: &mut Completion<T>, waker: &Waker) -> Poll<Result<T, Abandoned>> {
        Pin::new(completion).poll(&mut Context::from_waker(waker))
    }

    /// Counts its drops.
    struct Dropped(Arc<AtomicUsize>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_new_pool_starts_no_thread() {
        let pool = BlockingPool::<TestJob>::new(2);
        assert!(pool.inner.handles.get().is_none() && pool.inner.shared.threads.get().is_none());
        assert_eq!(pool.inner.threads, 2);
        assert_eq!(BlockingPool::<TestJob>::new(0).inner.threads, 1, "at least one worker");
        assert_eq!(BlockingPool::<TestJob>::new(1000).inner.threads, MAX_WORKERS);
        assert_eq!(pool.shut_down(), 0);
    }

    #[test]
    fn every_submitted_job_runs_exactly_once() {
        const PRODUCERS: usize = if cfg!(miri) { 2 } else { 4 };
        const JOBS: usize = if cfg!(miri) { 25 } else { 5_000 };
        let pool = BlockingPool::new(3);
        let runs = counters(PRODUCERS * JOBS);
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let (pool, runs) = (pool.clone(), runs.clone());
                std::thread::spawn(move || {
                    for job in 0..JOBS {
                        pool.submit(TestJob::Count { runs: runs.clone(), index: producer * JOBS + job });
                    }
                })
            })
            .collect();
        producers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(pool.inline_runs(), 0, "every thread got a lane");
        // the workers run what is queued before they exit
        assert_eq!(pool.shut_down(), 3);
        assert!(runs.iter().all(|runs| runs.load(Ordering::Relaxed) == 1), "a job was lost or ran twice");
    }

    #[test]
    fn jobs_of_more_threads_than_lanes_run_inline() {
        const THREADS: usize = GK_MPMC_MAX_LANES + if cfg!(miri) { 2 } else { 8 };
        let pool = BlockingPool::new(2);
        let runs = counters(THREADS * 2);
        // every thread still holds its lane when the last one asks for one
        let all_submitted = Arc::new(Barrier::new(THREADS));
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| {
                let (pool, runs, all_submitted) = (pool.clone(), runs.clone(), all_submitted.clone());
                std::thread::spawn(move || {
                    pool.submit(TestJob::Count { runs: runs.clone(), index: thread });
                    all_submitted.wait();
                    pool.submit(TestJob::Count { runs, index: THREADS + thread });
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert!(pool.inline_runs() >= (THREADS - GK_MPMC_MAX_LANES) as u64, "{} inline runs", pool.inline_runs());
        assert_eq!(pool.shut_down(), 2);
        assert!(runs.iter().all(|runs| runs.load(Ordering::Relaxed) == 1), "a job was lost or ran twice");
    }

    #[test]
    fn no_wake_up_is_lost() {
        const PRODUCERS: usize = if cfg!(miri) { 2 } else { 4 };
        const JOBS: usize = if cfg!(miri) { 12 } else { 2_500 };
        let pool = BlockingPool::new(2);
        let (finished_tx, finished_rx) = mpsc::channel();
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let (pool, finished) = (pool.clone(), finished_tx.clone());
                std::thread::spawn(move || {
                    let mut job = 0;
                    while job < JOBS {
                        // One job at a time lets the workers go to sleep between jobs; a few at once make chains.
                        let burst = if job % 4 == 3 { 3.min(JOBS - job) } else { 1 };
                        let replies: Vec<_> = (job..job + burst).map(|value| reply(&pool, producer * JOBS + value)).collect();
                        for (value, reply) in (job..).zip(replies) {
                            assert_eq!(block_on(reply).0, Ok(producer * JOBS + value));
                        }
                        job += burst;
                    }
                    finished.send(()).unwrap();
                })
            })
            .collect();
        let started = std::time::Instant::now();
        for _ in 0..PRODUCERS {
            let left = WATCHDOG.saturating_sub(started.elapsed());
            finished_rx.recv_timeout(left).expect("a job was not run in time: a wake-up was lost");
        }
        producers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(pool.inline_runs(), 0);
        assert_eq!(pool.shut_down(), 2);
    }

    #[test]
    fn a_job_that_blocks_does_not_hold_the_jobs_behind_it() {
        const ROUNDS: usize = if cfg!(miri) { 2 } else { 50 };
        let pool = BlockingPool::new(2);
        for round in 0..ROUNDS {
            let (go_on, until) = mpsc::channel();
            let (done, blocked) = completion();
            pool.submit(TestJob::Wait { until, done });
            // Pushed right behind it: when one reap takes them all, the other worker has to take them over.
            let replies: Vec<_> = (0..4).map(|value| reply(&pool, round + value)).collect();
            for (value, reply) in replies.into_iter().enumerate() {
                assert_eq!(block_on(reply).0, Ok(round + value), "a job waited for the blocked one");
            }
            go_on.send(()).unwrap();
            assert_eq!(block_on(blocked).0, Ok(()));
        }
        assert_eq!(pool.shut_down(), 2);
    }

    #[test]
    fn the_workers_are_named_and_exit_when_the_last_handle_is_dropped() {
        let pool = BlockingPool::new(2);
        let other = pool.clone();
        for _ in 0..8 {
            let (done, name) = completion();
            pool.submit(TestJob::Name { done });
            let name = block_on(name).0.unwrap().expect("a worker has a name");
            assert!(name == "logsquash-io-0" || name == "logsquash-io-1", "{name}");
        }
        // one handle less does not stop the pool
        drop(pool);
        assert_eq!(block_on(reply(&other, 7)).0, Ok(7));
        let workers = Arc::downgrade(&other.inner.shared);
        // the last handle: the join returns, so both threads ended
        assert_eq!(other.shut_down(), 2);
        assert_eq!(workers.strong_count(), 0, "a worker still holds the pool");
    }

    #[test]
    fn a_job_that_panics_abandons_its_completion_and_leaves_the_worker() {
        let pool = BlockingPool::new(1);
        let (done, result) = completion();
        pool.submit(TestJob::Panic { _done: done });
        assert_eq!(block_on(result).0, Err(Abandoned));
        assert_eq!(block_on(reply(&pool, 3)).0, Ok(3), "the worker goes on");
        assert_eq!(pool.shut_down(), 1, "and ends as usual");
    }

    #[test]
    fn a_pool_without_threads_runs_jobs_inline() {
        let pool = BlockingPool::build(2, DEFAULT_PRODUCERS, 0);
        let (value, waits) = block_on(reply(&pool, 5));
        assert_eq!((value, waits), (Ok(5), 0), "the job ran inside submit");
        // a job that panics inline is reported like one that panics on a worker
        let (done, result) = completion();
        pool.submit(TestJob::Panic { _done: done });
        assert_eq!(block_on(result).0, Err(Abandoned));
        assert_eq!(pool.inline_runs(), 2);
        assert_eq!(pool.shut_down(), 0);
        // fewer threads than asked for still take the jobs
        let pool = BlockingPool::build(3, DEFAULT_PRODUCERS, 1);
        assert_eq!(block_on(reply(&pool, 6)).0, Ok(6));
        assert_eq!(pool.inline_runs(), 0);
        assert_eq!(pool.shut_down(), 1);
    }

    /// With lanes for 2 submitting threads, the jobs of a third and fourth run on those threads; with lanes for all of
    /// them, none does.
    #[test]
    fn the_number_of_producers_decides_who_runs_inline() {
        fn inline_runs(producers: usize, threads: usize) -> u64 {
            let pool = BlockingPool::with_producers(1, producers);
            let barrier = std::sync::Barrier::new(threads);
            std::thread::scope(|scope| {
                for i in 0..threads {
                    let (pool, barrier) = (&pool, &barrier);
                    scope.spawn(move || {
                        // every thread takes its lane (or finds none) before any thread ends and frees one
                        assert_eq!(block_on(reply(pool, i)).0, Ok(i));
                        barrier.wait();
                        assert_eq!(block_on(reply(pool, i)).0, Ok(i));
                        // and no thread ends before the second job of every thread ran: a thread that ends frees its
                        // lane, and the second job of a thread without one would take it and not run inline
                        barrier.wait();
                    });
                }
            });
            let runs = pool.inline_runs();
            pool.shut_down();
            runs
        }
        assert_eq!(inline_runs(2, 4), 4, "two threads without a lane, two jobs each");
        assert_eq!(inline_runs(4, 4), 0);
        assert_eq!(inline_runs(0, 1), 0, "at least one lane");
    }

    #[test]
    fn a_thread_drops_its_lanes_of_pools_that_are_gone() {
        // a thread of its own: the table of the test thread may hold lanes of other tests
        std::thread::spawn(|| {
            let lanes = || TestJob::lanes().with(|lanes| lanes.0.borrow().len());
            let first = BlockingPool::new(1);
            let second = BlockingPool::new(1);
            assert_eq!(block_on(reply(&first, 1)).0, Ok(1));
            assert_eq!(block_on(reply(&first, 2)).0, Ok(2));
            assert_eq!(lanes(), 1, "one lane per pool");
            assert_eq!(block_on(reply(&second, 3)).0, Ok(3));
            assert_eq!(lanes(), 2);
            assert_eq!(first.shut_down(), 1);
            assert_eq!(block_on(reply(&second, 4)).0, Ok(4));
            assert_eq!(lanes(), 2, "nothing is looked for while the thread has its lane");
            let third = BlockingPool::new(1);
            assert_eq!(block_on(reply(&third, 5)).0, Ok(5));
            assert_eq!(lanes(), 2, "the lane of the first pool went when the third was taken");
            assert_eq!(second.shut_down() + third.shut_down(), 2);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn sleepers_are_picked_once_each() {
        let sleepers = Sleepers::new();
        assert_eq!(sleepers.pick(), None);
        sleepers.announce(5);
        sleepers.announce(63);
        sleepers.announce(0);
        sleepers.retract(0);
        assert_eq!(sleepers.pick(), Some(5));
        assert_eq!(sleepers.pick(), Some(63));
        assert_eq!(sleepers.pick(), None);
        sleepers.retract(5); // a picked worker clears a bit that is already clear
        sleepers.announce(5);
        assert_eq!(sleepers.pick(), Some(5));
    }

    #[test]
    fn a_completion_completed_before_the_first_poll_is_ready_at_once() {
        let (counter, waker) = CountingWaker::new();
        let (done, mut result) = completion();
        done.complete(String::from("early"));
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Ok(String::from("early"))));
        assert_eq!(counter.wakes(), 0, "nobody waited");
    }

    #[test]
    fn a_completion_completed_after_the_first_poll_wakes_the_waker() {
        let (counter, waker) = CountingWaker::new();
        let (done, mut result) = completion();
        assert!(poll_with(&mut result, &waker).is_pending());
        assert!(poll_with(&mut result, &waker).is_pending(), "the same waker again");
        assert_eq!(counter.wakes(), 0);
        std::thread::spawn(move || done.complete(vec![1u8, 2, 3])).join().unwrap();
        assert_eq!(counter.wakes(), 1);
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Ok(vec![1, 2, 3])));
        assert_eq!(counter.wakes(), 1);
    }

    #[test]
    fn a_waker_replaced_between_polls_is_the_one_that_is_woken() {
        let (first_counter, first) = CountingWaker::new();
        let (second_counter, second) = CountingWaker::new();
        let (done, mut result) = completion();
        assert!(poll_with(&mut result, &first).is_pending());
        assert!(poll_with(&mut result, &second).is_pending());
        assert_eq!(Arc::strong_count(&first_counter), 2, "the first waker was dropped: only the test holds it");
        done.complete(9u64);
        assert_eq!((first_counter.wakes(), second_counter.wakes()), (0, 1));
        assert_eq!(poll_with(&mut result, &first), Poll::Ready(Ok(9)));
    }

    #[test]
    fn a_completion_dropped_before_the_value_comes_drops_the_value_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        // never polled
        let (done, result) = completion();
        drop(result);
        done.complete(Dropped(drops.clone()));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        // polled, so a waker is stored: the drop takes it back
        let (counter, waker) = CountingWaker::new();
        let (done, mut result) = completion();
        assert!(poll_with(&mut result, &waker).is_pending());
        assert_eq!(Arc::strong_count(&counter), 3, "the test, its waker and the stored one");
        drop(result);
        assert_eq!(Arc::strong_count(&counter), 2, "the stored waker went with the completion");
        done.complete(Dropped(drops.clone()));
        assert_eq!((drops.load(Ordering::SeqCst), counter.wakes()), (2, 0));
    }

    #[test]
    fn a_completion_dropped_after_the_value_came_drops_the_value_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        // the value is never taken
        let (done, result) = completion();
        done.complete(Dropped(drops.clone()));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(result);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        // the value is taken: it is the taker's
        let (counter, waker) = CountingWaker::new();
        let (done, mut result) = completion();
        assert!(poll_with(&mut result, &waker).is_pending());
        done.complete(Dropped(drops.clone()));
        let Poll::Ready(Ok(value)) = poll_with(&mut result, &waker) else { panic!("the value is there") };
        drop(result);
        assert_eq!((drops.load(Ordering::SeqCst), counter.wakes()), (1, 1));
        drop(value);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_completer_dropped_without_completing_yields_the_error() {
        let (counter, waker) = CountingWaker::new();
        // before the first poll
        let (done, mut result) = completion::<String>();
        drop(done);
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Err(Abandoned)));
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Err(Abandoned)), "and again");
        assert_eq!(counter.wakes(), 0);
        // while a task waits: it is woken
        let (done, mut result) = completion::<String>();
        assert!(poll_with(&mut result, &waker).is_pending());
        std::thread::spawn(move || drop(done)).join().unwrap();
        assert_eq!(counter.wakes(), 1);
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Err(Abandoned)));
        // both ends dropped, nothing completed
        let (done, result) = completion::<String>();
        drop(result);
        drop(done);
    }

    #[test]
    #[should_panic(expected = "polled after it returned its value")]
    fn a_completion_polled_after_its_value_panics() {
        let (_counter, waker) = CountingWaker::new();
        let (done, mut result) = completion();
        done.complete(1u8);
        assert_eq!(poll_with(&mut result, &waker), Poll::Ready(Ok(1)));
        let _ = poll_with(&mut result, &waker);
    }

    #[test]
    fn completions_race_their_completers() {
        const ROUNDS: usize = if cfg!(miri) { 40 } else { 20_000 };
        let drops = Arc::new(AtomicUsize::new(0));
        for round in 0..ROUNDS {
            let (done, result) = completion();
            let value = Dropped(drops.clone());
            let completer = std::thread::spawn(move || if round % 5 == 4 { drop(done) } else { done.complete(value) });
            match round % 3 {
                0 => drop(result),
                1 => {
                    let outcome = block_on(result).0;
                    assert_eq!(outcome.is_err(), round % 5 == 4);
                }
                _ => {
                    // a poll with one waker, then the wait with another
                    let (_counter, waker) = CountingWaker::new();
                    let mut result = result;
                    if poll_with(&mut result, &waker).is_pending() {
                        assert_eq!(block_on(result).0.is_err(), round % 5 == 4);
                    }
                }
            }
            completer.join().unwrap();
        }
        assert_eq!(drops.load(Ordering::SeqCst), ROUNDS, "every value was dropped once, completed or not");
    }

    #[test]
    fn the_ends_and_the_pool_are_send() {
        fn is_send<T: Send>() {}
        fn is_sync<T: Sync>() {}
        is_send::<Completion<Vec<u8>>>();
        is_sync::<Completion<Vec<u8>>>();
        is_send::<Completer<Vec<u8>>>();
        is_send::<BlockingPool<TestJob>>();
        is_sync::<BlockingPool<TestJob>>();
    }
}
