//! The blocking thread pool behind [`PoolFs`](crate::PoolFs): calls that run on worker threads, and the typed futures
//! that bring their answers back to the tasks that await them.
//!
//! # Calls
//!
//! A *call* is one blocking function with its arguments, and the *reply* it returns. A pool runs the calls of one type,
//! an enum with one variant per function; [`pool_calls!`] writes that enum, the enum of the replies, the `match` that
//! runs a call, and one `async` method per function on [`BlockingPool`] (its documentation is the place to start).
//! [`BlockingPool::submit`] never blocks and never fails. It pushes the call into the submitting thread's own lane of a
//! [`GkTreiberMpmc`] queue (one compare-and-swap) and wakes a sleeping worker if there is one. A thread keeps its lane
//! until it ends. A call that cannot be queued (every one of the
//! [`GK_MPMC_MAX_LANES`](adaptif_gatotkaca_utils::GK_MPMC_MAX_LANES) lanes is held by another living thread, or no
//! worker thread could be started) runs on the submitting thread instead, which is correct and only slower;
//! [`BlockingPool::inline_runs`] counts those.
//!
//! Threads: none until the first `submit`, which starts the workers (`logsquash-io-<n>`). A worker with nothing to do
//! parks. When the last [`BlockingPool`] handle of a pool is dropped, its workers run what is still queued and exit;
//! the drop does not wait for them.
//!
//! # The call is the node
//!
//! A call travels in one allocation that is the queue's job, the request and the place of the reply at once: a
//! [`GkOneshotNode`] of `adaptif-gatotkaca-utils`, whose payload is the call and whose reply is the pool's reply type.
//! Its two ends are a [`GkOneshotSender`], which the worker gets from the queue, and a [`GkOneshotReceiver`], the
//! future that the caller awaits (the handle that wakes it is the task's `Waker`). Each submitting thread owns a
//! [`GkTreiberPool`](adaptif_gatotkaca_utils::GkTreiberPool) of these nodes (the thread-local [`Nodes`], 64 to a
//! block), so a warm call allocates nothing: the thread takes a node from its private list, and whichever thread is
//! last to finish with the node gives it back with one compare-and-swap. A thread that cannot use its pool (it is
//! borrowed already, or the thread is ending) takes a node from the heap, which is the same type and only slower.
//!
//! The oneshot is the contract of that crate (its documentation and its loom models, which run in its repository): the
//! reply arrives or the receiver is told that none will (`DISCONNECTED`), a receiver may be dropped at any time, a reply
//! that nobody takes is dropped once, and a wake-up never runs on memory that the receiver may have freed. This module
//! adds none of that: it has to use the ends as the oneshot says, and the rules below say how it does.
//!
//! With `mapped` and `filebytes`, this is the only module that uses `unsafe`. These rules make it sound.
//!
//! **Calls in the queue** (the contracts are those of `adaptif-gatotkaca-utils`, `AGENTS.md`, "Safety rules"):
//! - N1. The node of a call is made by [`BlockingPool::submit`] for one call and enters the queue once: its sender is
//!   turned into the raw node with `into_raw` and pushed into exactly one [`GkMpmcLane::push`], and the submitting
//!   thread never touches that sender again ("a node is in at most one queue at a time", "don't touch a node after
//!   pushing it"). The receiver is the other end; the oneshot says what each end may do.
//! - N2. A pointer that a [`GkMpmcChain`](adaptif_gatotkaca_utils::GkMpmcChain) yields belongs to the worker that got
//!   it and to nobody else, so the worker turns it back into its sender once, with `from_raw` ("after a reap the chain
//!   is yours alone"). The sender takes the call out of the payload (only the sender touches it) and runs it.
//! - N3. A call that is never run is closed by the queue with the default [`drop_node`](adaptif_gatotkaca_utils::TreiberNode::drop_node) of the oneshot
//!   node, which drops the sender: the receiver is told `DISCONNECTED`. A call that panics does the same (the unwinding
//!   drops the sender). Both end in [`Stopped`] for the caller.
//! - N4. A lane is used by one thread: it lives in a thread-local table ([`Lanes`]) and never leaves it, except to be
//!   dropped.
//! - N5. A pool of nodes is used by one thread: it lives in a thread-local ([`Nodes`]) behind a `RefCell`, which a call
//!   that finds it borrowed does not wait for (it takes a node from the heap). Nodes go home from any thread.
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
//! while there is one, so the calls behind a call that blocks are taken over ("Rescuing a stalled chain").
//!
//! `just miri` runs this module's tests under Miri and `just loom` runs the loom model of the wake-up handshake
//! (`tests/loom_pool.rs`); run both when this file changes. Under `--cfg gk_loom` the sleepers word is built from
//! loom's types, and so are the queue and the oneshot (they follow the same switch), so only the loom models may run
//! then.

#![allow(unsafe_code)]

use adaptif_gatotkaca_utils::{
    GkMpmcLane, GkOneshotNode, GkOneshotPool, GkOneshotReceiver, GkOneshotSender, GkTreiberMpmc, GkTreiberMpmcConfig, GkTreiberPoolConfig,
    gk_oneshot_with,
};
use std::cell::RefCell;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64 as Counter, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::Waker;
use std::thread::{JoinHandle, LocalKey, Thread};

/// The types that the loom models must see: loom's under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`),
/// `std`'s otherwise.
mod model {
    #[cfg(gk_loom)]
    pub(super) use loom::sync::atomic::{AtomicU64, fence};
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::atomic::{AtomicU64, fence};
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
// Calls

/// A call of a [`BlockingPool`] did not get an answer: the worker that took it panicked, or the pool was dropped (or
/// could not run it) before it ran. The call may or may not have run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped;

/// The calls of a pool, as one enum, with the type of their replies and the thread-locals that a pool of this type
/// needs. Not written by hand: [`pool_calls!`] writes it.
pub(crate) trait PoolCall: Send + Sized + 'static {
    /// What a call returns: an enum with the same variants as the calls.
    type Reply: Send + 'static;

    /// Runs the call, on a worker thread or (see the [module documentation](self)) on the submitting thread. It returns
    /// the reply of the same variant. A panic is caught by the pool: the caller is told [`Stopped`].
    fn run(self) -> Self::Reply;

    /// The lanes of the current thread for pools of this type. A `static` cannot be generic, so each type of call has
    /// its own, which [`pool_calls!`] declares.
    fn lanes() -> &'static LocalKey<Lanes<Self>>;

    /// The pool of nodes of the current thread for calls of this type (declared by [`pool_calls!`] as well).
    fn nodes() -> &'static LocalKey<Nodes<Self>>;
}

/// The node of a call: the queue's job, the call and the place of its reply (see "The call is the node").
type Node<C> = GkOneshotNode<<C as PoolCall>::Reply, Waker, Option<C>>;
/// The end that a worker holds: it takes the call and sends the reply.
type Sender<C> = GkOneshotSender<<C as PoolCall>::Reply, Waker, Option<C>>;
/// The end that the caller awaits: a future of the reply, or `DISCONNECTED` if there will be none.
type Receiver<C> = GkOneshotReceiver<<C as PoolCall>::Reply, Waker, Option<C>>;
/// The two ends of one call.
type Ends<C> = (Sender<C>, Receiver<C>);
/// A pool of nodes of calls.
type NodePool<C> = GkOneshotPool<<C as PoolCall>::Reply, Waker, Option<C>>;

/// Nodes in each block of a thread's pool of nodes, the first and each one that is added when it runs out: the most
/// calls that a thread has at once without a trip to the heap. A node of the file system's calls is 120 bytes, so a block
/// is about 8 KiB, which a thread that submits keeps until it ends.
const NODES_PER_BLOCK: usize = 64;

/// The nodes that the current thread makes calls from. One per thread and type of call, in a thread-local, so that the
/// pool (which one thread owns) needs no lock; the nodes themselves may be given back from any thread.
pub(crate) struct Nodes<C: PoolCall>(RefCell<Option<NodePool<C>>>);

impl<C: PoolCall> Nodes<C> {
    pub(crate) const fn new() -> Self {
        Self(RefCell::new(None))
    }

    /// A call on a node of this pool, which is made at the first use. Gives the call back if the pool cannot supply one
    /// (it is borrowed, the memory for it is refused, or it is a bounded pool that is out), and the caller then takes a
    /// node from the heap.
    fn oneshot(&self, call: Option<C>) -> Result<Ends<C>, Option<C>> {
        let Ok(mut pool) = self.0.try_borrow_mut() else { return Err(call) };
        if pool.is_none() {
            let config = GkTreiberPoolConfig::DEFAULT.with_slab_nodes(NODES_PER_BLOCK).with_grow_nodes(NODES_PER_BLOCK);
            *pool = GkOneshotPool::with_config(config).ok();
        }
        match pool.as_mut() {
            Some(pool) => pool.oneshot(call),
            None => Err(call),
        }
    }
}

/// A call on a node of the current thread's pool of nodes, or of the heap if that cannot be had.
fn new_call<C: PoolCall>(call: C) -> Ends<C> {
    // Taken out and put back through `call`: `try_with` drops what its closure holds if the thread-local is gone (the
    // thread is ending), and the call must survive that.
    let mut call = Some(call);
    let pooled = C::nodes().try_with(|nodes| match nodes.oneshot(call.take()) {
        Ok(ends) => Some(ends),
        Err(back) => {
            call = back;
            None
        }
    });
    match pooled {
        Ok(Some(ends)) => ends,
        _ => gk_oneshot_with(call.take()),
    }
}

/// Runs the call that `sender` carries and sends its reply. A panic ends here (the panic hook has reported it): the
/// unwinding drops the sender, which closes the call, and the caller is told [`Stopped`]; the thread goes on.
fn serve<C: PoolCall>(sender: Sender<C>) {
    // The send and the drop of the sender wake the caller's task, and a waker is code of the caller's runtime: if it
    // panics, the panic ends here too. Let through, it would end this worker for good, and with every worker gone the
    // calls queued for the pool would wait forever. `AssertUnwindSafe`: the sender is consumed in the closure, so nothing
    // of it can be seen half-changed afterwards.
    let _ = catch_unwind(AssertUnwindSafe(move || {
        let mut sender = sender;
        // Put there by `new_call` and taken once, here.
        let Some(call) = sender.payload_mut().take() else { return };
        // `AssertUnwindSafe`: the call is consumed, so nothing of it can be seen half-changed afterwards.
        if let Ok(reply) = catch_unwind(AssertUnwindSafe(|| call.run())) {
            // `Err(reply)`: the caller gave up, so nobody takes the reply; it is dropped here.
            let _ = sender.send(reply);
        }
    }));
}

/// Declares the calls of a [`BlockingPool`] once, and writes everything that a pool needs from them.
///
/// Without it, a pool of `n` functions needs an enum of `n` requests, an enum of `n` replies, a `match` that pairs
/// them, a way to take the reply of the right variant back out for each call, and the two thread-locals that a generic
/// type cannot declare. Here each function is written once, in the form of the function that it is:
///
/// ```text
/// pool_calls! {
///     /// Docs of the enum of calls (forwarded to it).
///     vis enum Call -> Reply {
///         /// Docs of this function (forwarded to its variant and to its method).
///         Variant: fn method(name: Type, ..) -> ReplyType => body,
///         ..
///     }
/// }
/// ```
///
/// - `vis` is the visibility of both enums, of the method that runs a call and of the methods on the pool.
/// - `Variant` is the name of the variant in both enums; `method` is the name of the method on the pool. Both are given
///   because a macro cannot change the case of a name.
/// - `name: Type, ..` are the arguments: the fields of the variant, owned by the call (a call is queued, so it holds no
///   borrow: pass a `PathBuf`, not a `&Path`). There may be none.
/// - `ReplyType` is what the function returns, and `body` is an expression that computes it from the arguments, which
///   it sees as variables (moved out of the call). It runs on a worker thread. It should not `return` or use `?`
///   outside a block or closure of its own: it is not a function. A panic in it is caught and becomes [`Stopped`].
///
/// It writes:
///
/// 1. `enum Call { Variant { name: Type, .. }, .. }`, and `Call::answer(self) -> Reply`, the one `match` that runs a
///    call and wraps what the body returned in the variant of the same name. This part is [`gk_dispatch!`] of
///    `adaptif-gatotkaca-utils`: the cases live in the enum itself, no box and no trait object, and the `match` is
///    visible to the optimiser.
/// 2. `enum Reply { Variant(ReplyType), .. }`, what a call returns.
/// 3. `impl PoolCall for Call`: `run` is `answer`, and `lanes` and `nodes` declare the thread-locals (a `static` in a
///    function of the impl, one per type of call).
/// 4. On `BlockingPool<Call>`, for each function, `async fn method(&self, name: Type, ..) -> Result<ReplyType,
///    Stopped>`: it submits the call when it is first polled, awaits the reply, and takes the value out of the variant
///    it expects. A reply of any other variant cannot come from `answer`; it would be reported as [`Stopped`], not as
///    a panic. The future is `Send`.
///
/// The expansion, for one function, as written out by hand:
///
/// ```text
/// enum FsCall { Read { path: PathBuf } }
/// enum FsReply { Read(io::Result<Vec<u8>>) }
/// impl FsCall {
///     fn answer(self) -> FsReply { match self { FsCall::Read { path } => FsReply::Read(StdFs.read(&path)) } }
/// }
/// impl PoolCall for FsCall { type Reply = FsReply; /* run, lanes, nodes */ }
/// impl BlockingPool<FsCall> {
///     async fn read(&self, path: PathBuf) -> Result<io::Result<Vec<u8>>, Stopped> {
///         self.call(FsCall::Read { path }, |reply| match reply { FsReply::Read(value) => Some(value), _ => None }).await
///     }
/// }
/// ```
macro_rules! pool_calls {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $call:ident -> $reply:ident {
            $(
                $(#[$case_meta:meta])*
                $variant:ident : fn $method:ident($($field:ident : $ty:ty),* $(,)?) -> $ret:ty => $body:expr
            ),+ $(,)?
        }
    ) => {
        // (1) The calls, and the `match` that runs one. `gk_dispatch!` writes the enum and `answer`; each case wraps the
        // value of its body in the variant of the reply that has the same name.
        ::adaptif_gatotkaca_utils::gk_dispatch! {
            $(#[$enum_meta])*
            $vis enum $call {
                /// Runs the call and returns its reply.
                fn answer(self) -> $reply;
                $(
                    $(#[$case_meta])*
                    $variant { $($field: $ty),* } => $reply::$variant($body),
                )+
            }
        }

        // (2) The replies: the same variants, each holding what its function returns.
        #[doc = concat!("What a [`", stringify!($call), "`] returns: one variant for each of its functions.")]
        $vis enum $reply {
            $(
                $(#[$case_meta])*
                $variant($ret),
            )+
        }

        // (3) What the pool needs of the type: how to run a call, and the thread-locals of lanes and nodes. They are
        // `static`s inside the functions because a `static` cannot name the type parameter of a generic.
        impl $crate::pool::PoolCall for $call {
            type Reply = $reply;

            fn run(self) -> $reply {
                self.answer()
            }

            fn lanes() -> &'static ::std::thread::LocalKey<$crate::pool::Lanes<$call>> {
                ::std::thread_local! {
                    static LANES: $crate::pool::Lanes<$call> = const { $crate::pool::Lanes::new() };
                }
                &LANES
            }

            fn nodes() -> &'static ::std::thread::LocalKey<$crate::pool::Nodes<$call>> {
                ::std::thread_local! {
                    static NODES: $crate::pool::Nodes<$call> = const { $crate::pool::Nodes::new() };
                }
                &NODES
            }
        }

        // (4) One method per function, on the pool of this type of call. Nothing is submitted before the first poll.
        impl $crate::pool::BlockingPool<$call> {
            $(
                $(#[$case_meta])*
                // A reply of another variant than the one that was submitted cannot happen; with one function there is
                // no other variant, and the wildcard arm is unreachable for the compiler as well.
                //
                // A pool of a type need not use every function that the type declares (a test calls only some), so
                // an unused method is no mistake.
                #[allow(unreachable_patterns, dead_code)]
                $vis async fn $method(&self, $($field: $ty),*) -> ::std::result::Result<$ret, $crate::pool::Stopped> {
                    self.call($call::$variant { $($field),* }, |reply| match reply {
                        $reply::$variant(value) => ::std::option::Option::Some(value),
                        _ => ::std::option::Option::None,
                    })
                    .await
                }
            )+
        }
    };
}
pub(crate) use pool_calls;

// ---------------------------------------------------------------------------------------------------------------------
// Pool

/// The lane of one thread in one pool.
struct Lane<C: PoolCall> {
    /// Which pool: compared by address, which stays this pool's as long as this `Weak` holds the allocation.
    pool: Weak<Shared<C>>,
    lane: GkMpmcLane<Node<C>>,
}

/// The lanes of one thread, one per pool it submits to: a short list searched by pool. A lane is released when its
/// thread ends, or when the thread takes a lane of another pool after the lane's own pool has gone.
pub(crate) struct Lanes<C: PoolCall>(RefCell<Vec<Lane<C>>>);

impl<C: PoolCall> Lanes<C> {
    pub(crate) const fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }
}

/// What the workers and the handles of a pool share.
struct Shared<C: PoolCall> {
    queue: GkTreiberMpmc<Node<C>>,
    sleepers: Sleepers,
    /// The workers that were started, by number: set once, before the first call is queued.
    threads: OnceLock<Box<[Thread]>>,
    /// The last handle is gone: workers exit once the queue is empty.
    closed: AtomicBool,
}

impl<C: PoolCall> Shared<C> {
    /// The submitter's half of the handshake: unparks one sleeping worker, if any.
    fn wake_one(&self) {
        if let Some(worker) = self.sleepers.pick() {
            // `threads` is set before any call is queued, and only started workers set a bit
            if let Some(thread) = self.threads.get().and_then(|threads| threads.get(worker)) {
                thread.unpark();
            }
        }
    }
}

/// What the handles of a pool share; dropped with the last of them.
struct PoolInner<C: PoolCall> {
    shared: Arc<Shared<C>>,
    /// Workers to start (1 to [`MAX_WORKERS`]).
    threads: usize,
    /// Kept so that a test can join the workers; dropping them detaches the threads.
    handles: OnceLock<Vec<JoinHandle<()>>>,
    inline_runs: Counter,
    /// How many thread starts succeed, to test the failure of one.
    #[cfg(test)]
    spawn_limit: usize,
}

/// A handle to a pool of threads that run the blocking calls of type `C`. See the [module documentation](self); the
/// calls and their typed methods are declared with [`pool_calls!`]. Cloning gives another handle to the same pool.
pub(crate) struct BlockingPool<C: PoolCall> {
    inner: Arc<PoolInner<C>>,
}

impl<C: PoolCall> Clone for BlockingPool<C> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl<C: PoolCall> fmt::Debug for BlockingPool<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockingPool").field("threads", &self.inner.threads).finish_non_exhaustive()
    }
}

/// The loop of worker `index`.
fn work<C: PoolCall>(shared: &Shared<C>, index: usize) {
    let rescue_after = shared.queue.config().rescue_after;
    loop {
        // Read before the reaps: every call was pushed through a handle, so before the last handle was dropped and
        // `closed` was stored (release); a `true` loaded here (acquire) therefore comes with every push, and the
        // reaps below see them all. Calls in a chain slot belong to a worker that is still running them.
        let closed = shared.closed.load(Ordering::Acquire);
        while let Some(chain) = shared.queue.try_reap() {
            if chain.published() {
                // The rest of the reap waits in a chain slot behind the call this worker runs first: a sleeping worker
                // must look at the slots from time to time (it parks with a timeout once it sees the chain).
                shared.wake_one();
            }
            for node in chain {
                // SAFETY: rule N2: the chain handed this node to this worker alone, and it is the raw node of a sender
                // (rule N1).
                serve::<C>(unsafe { GkOneshotSender::from_raw(node) });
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

impl<C: PoolCall> PoolInner<C> {
    /// Starts the workers, in order, until one cannot be started. An empty list means that no call can be queued.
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
                // the operating system has no thread to give: the pool works with those it got, or runs calls inline
                Err(_) => break,
            }
        }
        let threads = handles.iter().map(|handle| handle.thread().clone()).collect();
        // set once: `start` runs once, inside the `OnceLock` of `threads`
        let _ = self.handles.set(handles);
        threads
    }

    fn run_inline(&self, sender: Sender<C>) {
        self.inline_runs.fetch_add(1, Ordering::Relaxed);
        serve(sender);
    }
}

impl<C: PoolCall> Drop for PoolInner<C> {
    fn drop(&mut self) {
        // `closed`, then the unparks: a worker that parks after it loaded `false` finds the token of its unpark.
        self.shared.closed.store(true, Ordering::Release);
        for thread in self.shared.threads.get().into_iter().flatten() {
            thread.unpark();
        }
    }
}

impl<C: PoolCall> BlockingPool<C> {
    /// A pool of `threads` workers (clamped to 1 to [`MAX_WORKERS`]). Starts no thread: the first
    /// [`submit`](Self::submit) does.
    #[cfg_attr(not(test), allow(dead_code))] // the file system builds its pools with `with_producers`
    pub(crate) fn new(threads: usize) -> Self {
        Self::with_producers(threads, DEFAULT_PRODUCERS)
    }

    /// A pool of `threads` workers whose queue has a lane for each of `producers` submitting threads (clamped to 1 to
    /// [`MAX_PRODUCERS`]). A thread keeps its lane until it ends; the calls of a thread that finds no lane free run on
    /// that thread. The lanes are allocated with the pool, one cache line each.
    pub(crate) fn with_producers(threads: usize, producers: usize) -> Self {
        Self::build(threads, producers, usize::MAX)
    }

    #[cfg_attr(not(test), allow(unused_variables))] // `spawn_limit` exists for a test
    fn build(threads: usize, producers: usize, spawn_limit: usize) -> Self {
        let config = GkTreiberMpmcConfig::DEFAULT.with_max_lanes(producers.clamp(1, MAX_PRODUCERS));
        let shared = Arc::new(Shared {
            // the only rule of the configuration is at least one lane, which the clamp gives; should the queue refuse it
            // all the same, the default one (32 lanes) only means more calls run on their submitting thread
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

    /// Runs `call` on a worker thread, soon, and returns the future of its reply. Never fails and never waits for a call
    /// (the very first call starts the worker threads, and calls that come during that wait for it). If the call cannot
    /// be queued it runs here, before this returns (see the [module documentation](self)), and the future is ready.
    ///
    /// The future yields the reply, or `DISCONNECTED` if the call was dropped without an answer (rule N3). It may be
    /// dropped at any time; the call still runs and its reply is dropped. The typed methods that [`pool_calls!`] writes
    /// wrap this.
    pub(crate) fn submit(&self, call: C) -> Receiver<C> {
        let (sender, receiver) = new_call(call);
        let inner = &*self.inner;
        let shared = &inner.shared;
        if shared.threads.get_or_init(|| inner.start()).is_empty() {
            inner.run_inline(sender);
            return receiver;
        }
        let mut sender = Some(sender);
        // Lanes of pools that are gone. Dropped after the table is released: the drop of a lane can free its queue
        // and the calls left in it, and the drop of a call may wake a task, which is foreign code.
        let mut gone = Vec::new();
        // An error means that the thread is ending and its table is gone: the call runs inline below.
        let _ = C::lanes().try_with(|lanes| {
            // The table is borrowed only here, and nothing below calls foreign code, so it is free; if it is not, the
            // call runs inline.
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
            let Some(sender) = sender.take() else { return };
            let node: NonNull<Node<C>> = sender.into_raw();
            // SAFETY: rule N1: the node is the one of a call made for this push, in no other queue, its call is
            // written, and its sender is not used here again; rule N4: the lane is this thread's. If it is never run the
            // queue closes it as the oneshot says (rule N3).
            unsafe { lanes[index].lane.push(node) };
        });
        drop(gone);
        match sender {
            Some(sender) => inner.run_inline(sender),
            None => shared.wake_one(),
        }
        receiver
    }

    /// Submits `call` when the future is first polled, awaits its reply and takes the value out of it with `take`. The
    /// typed methods of [`pool_calls!`] are this with the right `take`. [`Stopped`] if the call got no answer, or the
    /// answer was not of the variant that `take` expects (which `PoolCall::run` does not give).
    pub(crate) async fn call<T>(&self, call: C, take: fn(C::Reply) -> Option<T>) -> Result<T, Stopped> {
        match self.submit(call).await {
            Ok(reply) => take(reply).ok_or(Stopped),
            Err(_) => Err(Stopped),
        }
    }

    /// How many calls ran on the thread that submitted them.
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
    use std::time::Duration;

    /// A lost wake-up leaves a call in the queue for ever: whoever waits for calls gives up after this long. Miri's
    /// clock runs with the interpreter, which is slow.
    const WATCHDOG: Duration = Duration::from_secs(if cfg!(miri) { 600 } else { 30 });

    /// Counts its drops.
    struct Dropped(Arc<AtomicUsize>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn explode() {
        panic!("a call that panics (expected in this test)");
    }

    pool_calls! {
        /// The calls that the tests make.
        enum TestCall -> TestReply {
            /// Counts that it ran.
            Count: fn count(runs: Arc<Vec<AtomicUsize>>, index: usize) -> () => {
                runs[index].fetch_add(1, Ordering::Relaxed);
            },
            /// Answers with its value.
            Reply: fn reply(value: usize) -> usize => value,
            /// Answers with the name of the thread that runs it.
            Name: fn name(unused: ()) -> Option<String> => std::thread::current().name().map(str::to_owned),
            /// Blocks until it is told to go on.
            Wait: fn wait(until: mpsc::Receiver<()>) -> () => {
                until.recv_timeout(WATCHDOG).expect("the call was never told to go on");
            },
            /// Panics.
            Panics: fn panics(unused: ()) -> () => explode(),
            /// Answers with a value that counts its drops.
            Track: fn track(drops: Arc<AtomicUsize>) -> Dropped => Dropped(drops),
        }
    }

    fn counters(len: usize) -> Arc<Vec<AtomicUsize>> {
        Arc::new((0..len).map(|_| AtomicUsize::new(0)).collect())
    }

    /// Submits at once (the typed methods submit when first polled) a call whose reply is `value`.
    fn submit_reply(pool: &BlockingPool<TestCall>, value: usize) -> Receiver<TestCall> {
        pool.submit(TestCall::Reply { value })
    }

    /// Waits for the reply of a call made by `submit_reply`.
    fn value_of(receiver: Receiver<TestCall>) -> usize {
        match block_on(receiver).0 {
            Ok(TestReply::Reply(value)) => value,
            _ => panic!("not the reply that was asked for"),
        }
    }

    #[test]
    fn a_new_pool_starts_no_thread() {
        let pool = BlockingPool::<TestCall>::new(2);
        assert!(pool.inner.handles.get().is_none() && pool.inner.shared.threads.get().is_none());
        assert_eq!(pool.inner.threads, 2);
        assert_eq!(BlockingPool::<TestCall>::new(0).inner.threads, 1, "at least one worker");
        assert_eq!(BlockingPool::<TestCall>::new(1000).inner.threads, MAX_WORKERS);
        assert_eq!(pool.shut_down(), 0);
    }

    #[test]
    fn every_submitted_call_runs_exactly_once() {
        const PRODUCERS: usize = if cfg!(miri) { 2 } else { 4 };
        const CALLS: usize = if cfg!(miri) { 25 } else { 5_000 };
        let pool = BlockingPool::new(3);
        let runs = counters(PRODUCERS * CALLS);
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let (pool, runs) = (pool.clone(), runs.clone());
                std::thread::spawn(move || {
                    for call in 0..CALLS {
                        // nobody awaits the reply: the receiver is dropped and the call still runs
                        drop(pool.submit(TestCall::Count { runs: runs.clone(), index: producer * CALLS + call }));
                    }
                })
            })
            .collect();
        producers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(pool.inline_runs(), 0, "every thread got a lane");
        // the workers run what is queued before they exit
        assert_eq!(pool.shut_down(), 3);
        assert!(runs.iter().all(|runs| runs.load(Ordering::Relaxed) == 1), "a call was lost or ran twice");
    }

    #[test]
    fn calls_of_more_threads_than_lanes_run_inline() {
        const THREADS: usize = GK_MPMC_MAX_LANES + if cfg!(miri) { 2 } else { 8 };
        let pool = BlockingPool::new(2);
        let runs = counters(THREADS * 2);
        // every thread still holds its lane when the last one asks for one
        let all_submitted = Arc::new(Barrier::new(THREADS));
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| {
                let (pool, runs, all_submitted) = (pool.clone(), runs.clone(), all_submitted.clone());
                std::thread::spawn(move || {
                    drop(pool.submit(TestCall::Count { runs: runs.clone(), index: thread }));
                    all_submitted.wait();
                    drop(pool.submit(TestCall::Count { runs, index: THREADS + thread }));
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert!(pool.inline_runs() >= (THREADS - GK_MPMC_MAX_LANES) as u64, "{} inline runs", pool.inline_runs());
        assert_eq!(pool.shut_down(), 2);
        assert!(runs.iter().all(|runs| runs.load(Ordering::Relaxed) == 1), "a call was lost or ran twice");
    }

    #[test]
    fn no_wake_up_is_lost() {
        const PRODUCERS: usize = if cfg!(miri) { 2 } else { 4 };
        const CALLS: usize = if cfg!(miri) { 12 } else { 2_500 };
        let pool = BlockingPool::new(2);
        let (finished_tx, finished_rx) = mpsc::channel();
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let (pool, finished) = (pool.clone(), finished_tx.clone());
                std::thread::spawn(move || {
                    let mut call = 0;
                    while call < CALLS {
                        // One call at a time lets the workers go to sleep between calls; a few at once make chains.
                        let burst = if call % 4 == 3 { 3.min(CALLS - call) } else { 1 };
                        let replies: Vec<_> = (call..call + burst).map(|value| submit_reply(&pool, producer * CALLS + value)).collect();
                        for (value, reply) in (call..).zip(replies) {
                            assert_eq!(value_of(reply), producer * CALLS + value);
                        }
                        call += burst;
                    }
                    finished.send(()).unwrap();
                })
            })
            .collect();
        let started = std::time::Instant::now();
        for _ in 0..PRODUCERS {
            let left = WATCHDOG.saturating_sub(started.elapsed());
            finished_rx.recv_timeout(left).expect("a call was not run in time: a wake-up was lost");
        }
        producers.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(pool.inline_runs(), 0);
        assert_eq!(pool.shut_down(), 2);
    }

    /// A waker is code of the caller's runtime. One that panics when the reply wakes it must not end the worker: with
    /// one worker, the next call would wait forever.
    #[test]
    fn a_waker_that_panics_does_not_end_the_worker() {
        struct Exploding;
        impl std::task::Wake for Exploding {
            fn wake(self: Arc<Self>) {
                panic!("a waker that panics (expected in this test)");
            }
            fn wake_by_ref(self: &Arc<Self>) {
                panic!("a waker that panics (expected in this test)");
            }
        }
        let pool = BlockingPool::new(1);
        let (go_on, until) = mpsc::channel();
        let mut blocked = std::pin::pin!(pool.submit(TestCall::Wait { until }));
        let waker = std::task::Waker::from(Arc::new(Exploding));
        // the worker is held by the call, so the receiver is not ready and keeps the waker
        assert!(blocked.as_mut().poll(&mut std::task::Context::from_waker(&waker)).is_pending());
        go_on.send(()).unwrap();
        assert_eq!(value_of(submit_reply(&pool, 7)), 7, "the worker survived the waker");
        assert_eq!(pool.shut_down(), 1);
    }

    #[test]
    fn a_call_that_blocks_does_not_hold_the_calls_behind_it() {
        const ROUNDS: usize = if cfg!(miri) { 2 } else { 50 };
        let pool = BlockingPool::new(2);
        for round in 0..ROUNDS {
            let (go_on, until) = mpsc::channel();
            let blocked = pool.submit(TestCall::Wait { until });
            // Pushed right behind it: when one reap takes them all, the other worker has to take them over.
            let replies: Vec<_> = (0..4).map(|value| submit_reply(&pool, round + value)).collect();
            for (value, reply) in replies.into_iter().enumerate() {
                assert_eq!(value_of(reply), round + value, "a call waited for the blocked one");
            }
            go_on.send(()).unwrap();
            assert!(matches!(block_on(blocked).0, Ok(TestReply::Wait(()))));
        }
        assert_eq!(pool.shut_down(), 2);
    }

    #[test]
    fn the_workers_are_named_and_exit_when_the_last_handle_is_dropped() {
        let pool = BlockingPool::new(2);
        let other = pool.clone();
        for _ in 0..8 {
            let name = block_on(pool.name(())).0.unwrap().expect("a worker has a name");
            assert!(name == "logsquash-io-0" || name == "logsquash-io-1", "{name}");
        }
        // one handle less does not stop the pool
        drop(pool);
        assert_eq!(value_of(submit_reply(&other, 7)), 7);
        let workers = Arc::downgrade(&other.inner.shared);
        // the last handle: the join returns, so both threads ended
        assert_eq!(other.shut_down(), 2);
        assert_eq!(workers.strong_count(), 0, "a worker still holds the pool");
    }

    #[test]
    fn the_typed_methods_return_the_value_of_their_call() {
        let pool = BlockingPool::new(1);
        assert_eq!(block_on(pool.reply(11)).0, Ok(11));
        let runs = counters(1);
        assert_eq!(block_on(pool.count(runs.clone(), 0)).0, Ok(()));
        assert_eq!(runs[0].load(Ordering::Relaxed), 1);
        assert_eq!(pool.shut_down(), 1);
    }

    #[test]
    fn a_call_that_panics_is_stopped_and_the_worker_goes_on() {
        let pool = BlockingPool::new(1);
        assert_eq!(block_on(pool.panics(())).0, Err(Stopped));
        // the raw future says why: the call was closed without a reply
        assert!(block_on(pool.submit(TestCall::Panics { unused: () })).0.is_err());
        assert_eq!(block_on(pool.reply(3)).0, Ok(3), "the worker goes on");
        assert_eq!(pool.shut_down(), 1, "and ends as usual");
    }

    #[test]
    fn a_pool_without_threads_runs_calls_inline() {
        let pool = BlockingPool::build(2, DEFAULT_PRODUCERS, 0);
        let (value, waits) = block_on(pool.reply(5));
        assert_eq!((value, waits), (Ok(5), 0), "the call ran inside submit");
        // a call that panics inline is reported like one that panics on a worker
        assert_eq!(block_on(pool.panics(())).0, Err(Stopped));
        assert_eq!(pool.inline_runs(), 2);
        assert_eq!(pool.shut_down(), 0);
        // fewer threads than asked for still take the calls
        let pool = BlockingPool::build(3, DEFAULT_PRODUCERS, 1);
        assert_eq!(block_on(pool.reply(6)).0, Ok(6));
        assert_eq!(pool.inline_runs(), 0);
        assert_eq!(pool.shut_down(), 1);
    }

    /// With lanes for 2 submitting threads, the calls of a third and fourth run on those threads; with lanes for all of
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
                        assert_eq!(value_of(submit_reply(pool, i)), i);
                        barrier.wait();
                        assert_eq!(value_of(submit_reply(pool, i)), i);
                        // and no thread ends before the second call of every thread ran: a thread that ends frees its
                        // lane, and the second call of a thread without one would take it and not run inline
                        barrier.wait();
                    });
                }
            });
            let runs = pool.inline_runs();
            pool.shut_down();
            runs
        }
        assert_eq!(inline_runs(2, 4), 4, "two threads without a lane, two calls each");
        assert_eq!(inline_runs(4, 4), 0);
        assert_eq!(inline_runs(0, 1), 0, "at least one lane");
    }

    #[test]
    fn a_thread_drops_its_lanes_of_pools_that_are_gone() {
        // a thread of its own: the table of the test thread may hold lanes of other tests
        std::thread::spawn(|| {
            let lanes = || TestCall::lanes().with(|lanes| lanes.0.borrow().len());
            let first = BlockingPool::new(1);
            let second = BlockingPool::new(1);
            assert_eq!(value_of(submit_reply(&first, 1)), 1);
            assert_eq!(value_of(submit_reply(&first, 2)), 2);
            assert_eq!(lanes(), 1, "one lane per pool");
            assert_eq!(value_of(submit_reply(&second, 3)), 3);
            assert_eq!(lanes(), 2);
            assert_eq!(first.shut_down(), 1);
            assert_eq!(value_of(submit_reply(&second, 4)), 4);
            assert_eq!(lanes(), 2, "nothing is looked for while the thread has its lane");
            let third = BlockingPool::new(1);
            assert_eq!(value_of(submit_reply(&third, 5)), 5);
            assert_eq!(lanes(), 2, "the lane of the first pool went when the third was taken");
            assert_eq!(second.shut_down() + third.shut_down(), 2);
        })
        .join()
        .unwrap();
    }

    /// The nodes that the current thread has made (the size of its pool of nodes), or `None` before its first call.
    fn nodes_made() -> Option<usize> {
        TestCall::nodes().with(|nodes| nodes.0.borrow().as_ref().map(|pool| pool.allocated()))
    }

    #[test]
    fn a_thread_reuses_the_nodes_of_its_calls_and_grows_by_blocks() {
        // a thread of its own: the pool of nodes is the thread's
        std::thread::spawn(|| {
            let pool = BlockingPool::new(1);
            assert_eq!(nodes_made(), None, "no pool of nodes before the first call");
            for value in 0..if cfg!(miri) { 20 } else { 1_000 } {
                assert_eq!(value_of(submit_reply(&pool, value)), value);
            }
            assert_eq!(nodes_made(), Some(NODES_PER_BLOCK), "a call at a time reuses one node");
            // more calls at once than a block holds: one more block for each block's worth
            let at_once = NODES_PER_BLOCK * 2 + 1;
            let replies: Vec<_> = (0..at_once).map(|value| submit_reply(&pool, value)).collect();
            assert_eq!(nodes_made(), Some(NODES_PER_BLOCK * 3));
            for (value, reply) in replies.into_iter().enumerate() {
                assert_eq!(value_of(reply), value);
            }
            assert_eq!(pool.shut_down(), 1);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_reply_that_nobody_takes_is_dropped_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let pool = BlockingPool::new(1);
        // the caller gives up before the call runs: the worker finds nobody and drops the reply
        let (go_on, until) = mpsc::channel();
        let blocked = pool.submit(TestCall::Wait { until });
        drop(pool.submit(TestCall::Track { drops: drops.clone() }));
        go_on.send(()).unwrap();
        block_on(blocked).0.unwrap();
        // the caller drops the receiver after the reply came, without taking it
        let reply = pool.submit(TestCall::Track { drops: drops.clone() });
        let started = std::time::Instant::now();
        while drops.load(Ordering::SeqCst) < 1 {
            assert!(started.elapsed() < WATCHDOG, "the first reply was not dropped");
            std::thread::yield_now();
        }
        // wait until the second call has run too: a call after it on the one worker
        assert_eq!(value_of(submit_reply(&pool, 1)), 1);
        drop(reply);
        assert_eq!(pool.shut_down(), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 2, "each reply was dropped once");
    }

    #[test]
    fn a_reply_that_is_taken_is_the_callers() {
        let drops = Arc::new(AtomicUsize::new(0));
        let pool = BlockingPool::new(1);
        let reply = block_on(pool.track(drops.clone())).0.unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(reply);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(pool.shut_down(), 1);
    }

    #[test]
    fn a_future_can_be_dropped_after_the_call_was_submitted() {
        let pool = BlockingPool::new(1);
        let runs = counters(1);
        // never polled: nothing was submitted
        drop(pool.count(runs.clone(), 0));
        // submitted, then dropped: the call still runs
        let receiver = pool.submit(TestCall::Count { runs: runs.clone(), index: 0 });
        drop(receiver);
        assert_eq!(pool.shut_down(), 1);
        assert_eq!(runs[0].load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_ends_and_the_pool_are_send() {
        fn is_send<T: Send>() {}
        fn is_sync<T: Sync>() {}
        is_send::<Receiver<TestCall>>();
        is_send::<Sender<TestCall>>();
        is_send::<BlockingPool<TestCall>>();
        is_sync::<BlockingPool<TestCall>>();
        // the typed methods return futures that can move between threads
        fn future_is_send<F: std::future::Future + Send>(_: &F) {}
        let pool = BlockingPool::<TestCall>::new(1);
        future_is_send(&pool.reply(1));
    }

    #[test]
    fn the_size_of_a_node_is_what_the_block_size_assumes() {
        // `NODES_PER_BLOCK` assumes about 120 bytes (the nodes of `PoolFs`) : this fails if the nodes of a pool grow to several times that
        assert!(std::mem::size_of::<Node<TestCall>>() < 400, "{} bytes", std::mem::size_of::<Node<TestCall>>());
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
}
