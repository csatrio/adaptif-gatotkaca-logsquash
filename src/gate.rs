//! A gate: at most one thread or task is inside at a time (a commit; the reload of a read-only store).
//!
//! It is not a lock in front of data. The state behind a gate is in [`crate::snapshot`] cells, each replaced whole. A
//! holder that panics leaves every cell whole and the gate open (the guard drops), so nobody waits for ever. It may
//! have replaced some cells of a change and not the others, though, so the gate remembers the panic
//! ([`Gate::panicked`]) and its users refuse to go on, as they did when a poisoned lock stood here. The guard holds no
//! `MutexGuard`, so it is `Send` and may be held across an `.await` and across file I/O.
//!
//! The only lock here guards the list of waiters. It is a leaf: it is held for one push or one drain of the list, no
//! other lock is taken under it, and no waiter is woken under it.
//!
//! `just miri` runs this module's tests under Miri and `just loom` runs the loom models of the gate
//! (`logsquash-tests/tests/loom_gate.rs`); run both when this file changes. Under `--cfg gk_loom` the flag, the list lock and the
//! parking of a thread are loom's, so only the loom models may use a gate then, and the items of this module are
//! `pub` for them to reach (the module itself is public only under that flag).

use crate::sync::Unpoison;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};

/// The types that the loom models must see: loom's under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`),
/// `std`'s otherwise.
mod model {
    #[cfg(gk_loom)]
    pub(super) use loom::sync::Mutex;
    #[cfg(gk_loom)]
    pub(super) use loom::sync::atomic::AtomicBool;
    #[cfg(gk_loom)]
    pub(super) use loom::thread::{Thread, current, park};
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::Mutex;
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::atomic::AtomicBool;
    #[cfg(not(gk_loom))]
    pub(super) use std::thread::{Thread, current, park};
}

use model::{AtomicBool, Mutex, Thread};

enum Waiter {
    Thread(Thread),
    Task(Waker),
}

impl Waiter {
    fn wake(self) {
        match self {
            Waiter::Thread(thread) => thread.unpark(),
            Waiter::Task(waker) => waker.wake(),
        }
    }
}

/// Those that found the gate busy, and how often the list was drained (by a release). A task that polls again while it
/// is still on the list (no drain since it was put there, and the same waker) is not put there again.
#[derive(Default)]
struct Waiters {
    list: Vec<Waiter>,
    drains: u64,
}

/// See the [module documentation](self).
pub struct Gate {
    busy: AtomicBool,
    /// Those that found the gate busy. Touched only when it is: an uncontended enter and release never push here (the
    /// release still locks the empty list once).
    waiters: Mutex<Waiters>,
    /// A holder left by a panic, or left its work half-done ([`Gate::poison`]). Never cleared.
    panicked: AtomicBool,
}

/// Being inside a [`Gate`]; dropping it leaves and wakes everyone who waits.
#[must_use = "the gate is left when the guard is dropped"]
pub struct GateGuard<'a> {
    gate: &'a Gate,
    /// The thread was already unwinding when it entered (a destructor that uses the gate): leaving is then no sign of
    /// a panic inside.
    entered_panicking: bool,
}

impl Gate {
    #[cfg(not(gk_loom))]
    pub const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            waiters: Mutex::new(Waiters { list: Vec::new(), drains: 0 }),
            panicked: AtomicBool::new(false),
        }
    }

    /// Not `const`: loom's types are not made in a constant.
    #[cfg(gk_loom)]
    #[allow(clippy::new_without_default)] // a gate is made by name, as in the build without loom
    pub fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            waiters: Mutex::new(Waiters { list: Vec::new(), drains: 0 }),
            panicked: AtomicBool::new(false),
        }
    }

    /// Whether a thread ever left the gate by a panic: what the gate guards may then be half-changed.
    pub fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    /// Records that a holder left its work half-done without panicking: the future it ran in was dropped. Whoever
    /// asks [`Gate::panicked`] is told the same as after a panic, for the same reason.
    pub fn poison(&self) {
        self.panicked.store(true, Ordering::Release);
    }

    /// Whether somebody is inside right now: a hint, for a reader of what the gate guards that would rather wait for a
    /// change under way than read it half-made. It may be out of date when it returns.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Enters if nobody is inside: one compare-and-swap.
    pub fn try_enter(&self) -> Option<GateGuard<'_>> {
        let entered = self.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok();
        entered.then(|| GateGuard { gate: self, entered_panicking: std::thread::panicking() })
    }

    /// Enters, or puts `waiter()` on the list. No wake-up is lost: the second try is made under the list lock, so
    /// either it sees the `false` a release stored (and enters), or it fails and the waiter is on the list before
    /// that release can lock the list to drain it. A panic cannot leave the list half-changed (a `Vec::push`), so a
    /// poisoned list lock is used as it is.
    ///
    /// `registered` is where a task is on the list, if it was put there before: the drain count then and its waker. A
    /// task polled again with no release since (a `select!` that polls all its branches) is still there and is not
    /// put there again, so the list does not grow with the polls of one waiting task.
    fn enter_or_wait(&self, waiter: impl FnOnce() -> Waiter, registered: Option<&mut Option<(u64, Waker)>>) -> Option<GateGuard<'_>> {
        if let Some(guard) = self.try_enter() {
            return Some(guard);
        }
        let mut waiters = self.waiters.lock().ignore_poison();
        if let Some(guard) = self.try_enter() {
            return Some(guard);
        }
        let waiter = waiter();
        if let (Some(registered), Waiter::Task(waker)) = (registered, &waiter) {
            if let Some((drains, known)) = registered
                && *drains == waiters.drains
                && known.will_wake(waker)
            {
                return None;
            }
            *registered = Some((waiters.drains, waker.clone()));
        }
        waiters.list.push(waiter);
        None
    }

    /// Enters, parking the thread while another thread or task is inside.
    pub fn enter(&self) -> GateGuard<'_> {
        loop {
            if let Some(guard) = self.enter_or_wait(|| Waiter::Thread(model::current()), None) {
                return guard;
            }
            // A wake-up that came before this park leaves its token, so the park returns at once; one that has nothing
            // to do with the gate (parks may return for no reason) just runs the loop again.
            model::park();
        }
    }

    /// Enters, waiting as a task while another thread or task is inside. The future holds nothing while it waits:
    /// dropping it is safe (a later release wakes its stale waker once, which is harmless).
    pub fn enter_async(&self) -> impl Future<Output = GateGuard<'_>> {
        Enter { gate: self, registered: None }
    }
}

struct Enter<'a> {
    gate: &'a Gate,
    /// Where this task is on the list of waiters (see `Gate::enter_or_wait`).
    registered: Option<(u64, Waker)>,
}

impl<'a> Future for Enter<'a> {
    type Output = GateGuard<'a>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.gate.enter_or_wait(|| Waiter::Task(cx.waker().clone()), Some(&mut this.registered)) {
            Some(guard) => Poll::Ready(guard),
            None => Poll::Pending,
        }
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        if !self.entered_panicking && std::thread::panicking() {
            // before the gate opens: whoever enters next sees it
            self.gate.panicked.store(true, Ordering::Release);
        }
        // `false` first, then the list: see `Gate::enter_or_wait`.
        self.gate.busy.store(false, Ordering::Release);
        let waiters = {
            let mut waiters = self.gate.waiters.lock().ignore_poison();
            waiters.drains += 1;
            std::mem::take(&mut waiters.list)
        };
        // All of them, outside the list lock: each tries again, one enters and the others wait again.
        waiters.into_iter().for_each(Waiter::wake);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::task::Wake;
    // by name: under `--cfg gk_loom` the `Thread` of this module is loom's, and the tests are not loom models
    use std::thread::Thread;
    use std::time::{Duration, Instant};

    /// Wakes the thread that polls a future: all of an executor that these tests need.
    struct ThreadWaker {
        thread: Thread,
        woken: AtomicBool,
    }

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.woken.store(true, Ordering::Release);
            self.thread.unpark();
        }
    }

    /// Runs `future` on this thread. Returns its output and how often it had to wait for a wake-up. The executor of
    /// every test of the crate that awaits something: there is no runtime among the dependencies.
    pub(crate) fn block_on<T>(future: impl Future<Output = T>) -> (T, usize) {
        let mut future = std::pin::pin!(future);
        let state = Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) });
        let waker = Waker::from(state.clone());
        let mut cx = Context::from_waker(&waker);
        let mut waits = 0;
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return (output, waits);
            }
            waits += 1;
            let deadline = Instant::now() + Duration::from_secs(60);
            while !state.woken.swap(false, Ordering::AcqRel) {
                assert!(Instant::now() < deadline, "the task was never woken");
                std::thread::park_timeout(Duration::from_millis(50));
            }
        }
    }

    #[test]
    fn one_at_a_time() {
        let gate = Gate::new();
        let guard = gate.try_enter().unwrap();
        assert!(gate.try_enter().is_none());
        drop(guard);
        let guard = gate.enter();
        assert!(gate.try_enter().is_none());
        drop(guard);
        let (guard, waits) = block_on(gate.enter_async());
        assert_eq!(waits, 0, "a free gate is entered at the first poll");
        assert!(gate.try_enter().is_none());
        drop(guard);
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn eight_threads_never_meet_inside_and_no_wake_up_is_lost() {
        // Miri interprets every step and starts a thread slowly: a few threads and entries there, tried with several
        // seeds (`just miri`), against 800,000 entries natively.
        const THREADS: usize = if cfg!(miri) { 3 } else { 8 };
        const ENTERS: usize = if cfg!(miri) { 30 } else { 100_000 };
        let gate = Arc::new(Gate::new());
        let inside = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let threads: Vec<_> = (0..THREADS)
            .map(|_| {
                let (gate, inside, entered, done) = (gate.clone(), inside.clone(), entered.clone(), done_tx.clone());
                std::thread::spawn(move || {
                    for _ in 0..ENTERS {
                        let _guard = gate.enter();
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "two threads are inside the gate");
                        entered.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(inside.fetch_sub(1, Ordering::SeqCst), 1);
                    }
                    done.send(()).unwrap();
                })
            })
            .collect();
        for _ in 0..THREADS {
            // a lost wake-up leaves a thread parked for ever
            done_rx.recv_timeout(Duration::from_secs(120)).expect("a thread waits at the gate for ever");
        }
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(entered.load(Ordering::Relaxed), THREADS * ENTERS);
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn threads_and_tasks_share_a_gate() {
        const ENTERS: usize = if cfg!(miri) { 20 } else { 20_000 };
        let gate = Arc::new(Gate::new());
        let inside = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let (gate, inside) = (gate.clone(), inside.clone());
                std::thread::spawn(move || {
                    for _ in 0..ENTERS {
                        let _guard = if n % 2 == 0 { gate.enter() } else { block_on(gate.enter_async()).0 };
                        assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "two are inside the gate");
                        assert_eq!(inside.fetch_sub(1, Ordering::SeqCst), 1);
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
    }

    #[test]
    fn a_waiting_task_is_woken_by_the_release() {
        let gate = Arc::new(Gate::new());
        let guard = gate.enter();
        let (polled_tx, polled_rx) = std::sync::mpsc::channel();
        let task = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                // the first poll finds the gate busy and leaves its waker on the list
                let enter = gate.enter_async();
                let mut enter = std::pin::pin!(enter);
                let state = Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) });
                let waker = Waker::from(state.clone());
                let mut cx = Context::from_waker(&waker);
                assert!(enter.as_mut().poll(&mut cx).is_pending(), "the gate is held");
                polled_tx.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(60);
                while !state.woken.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "the release did not wake the task");
                    std::thread::park_timeout(Duration::from_millis(50));
                }
                let Poll::Ready(guard) = enter.as_mut().poll(&mut cx) else { panic!("the gate is free after the wake-up") };
                drop(guard);
            })
        };
        polled_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(gate.try_enter().is_none());
        drop(guard); // wakes the task
        task.join().unwrap();
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn a_panic_inside_opens_the_gate_again_and_is_remembered() {
        let gate = Arc::new(Gate::new());
        let inner = gate.clone();
        let result = std::thread::spawn(move || {
            let _guard = inner.enter();
            panic!("a bug inside the gate");
        })
        .join();
        assert!(result.is_err());
        assert!(gate.panicked(), "the panic is remembered");
        drop(gate.enter());
        assert!(gate.panicked());
        let clean = Gate::new();
        drop(clean.enter());
        drop(clean.try_enter());
        assert!(!clean.panicked());
    }

    // One race per test from here on. Each runs its race `rounds` times natively and a few times under Miri, where
    // `just miri` tries several schedules (seeds) of each.

    const fn rounds(native: usize, miri: usize) -> usize {
        if cfg!(miri) { miri } else { native }
    }

    /// Joins `threads`. One that still runs after a minute waits at the gate for ever: a lost wake-up.
    fn join_all(threads: Vec<std::thread::JoinHandle<()>>) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !threads.iter().all(std::thread::JoinHandle::is_finished) {
            assert!(Instant::now() < deadline, "a thread waits at the gate for ever");
            std::thread::sleep(Duration::from_millis(1));
        }
        threads.into_iter().for_each(|thread| thread.join().unwrap());
    }

    /// Counts who is inside a gate; more than one is a failure.
    #[derive(Default)]
    struct Inside(AtomicUsize);

    impl Inside {
        fn visit(&self) {
            assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0, "two are inside the gate");
            std::thread::yield_now();
            assert_eq!(self.0.fetch_sub(1, Ordering::SeqCst), 1);
        }
    }

    /// Polls `gate.enter_async()` as a task would: parks until the waker is called, then polls again.
    fn enter_as_task(gate: &Gate) -> GateGuard<'_> {
        block_on(gate.enter_async()).0
    }

    #[test]
    fn an_enter_races_the_release() {
        // The waiter fails its first try or not, and pushes itself before or after the release drains the list.
        for _ in 0..rounds(2_000, 15) {
            let gate = Arc::new(Gate::new());
            let inside = Arc::new(Inside::default());
            let guard = gate.enter();
            let waiter = {
                let (gate, inside) = (gate.clone(), inside.clone());
                std::thread::spawn(move || {
                    let _guard = gate.enter();
                    inside.visit();
                })
            };
            inside.visit();
            drop(guard);
            join_all(vec![waiter]);
            assert!(gate.try_enter().is_some());
        }
    }

    #[test]
    fn two_waiters_and_one_release_both_get_in() {
        // One release wakes both; one enters and the other must be woken again by that one's release.
        for _ in 0..rounds(2_000, 10) {
            let gate = Arc::new(Gate::new());
            let inside = Arc::new(Inside::default());
            let guard = gate.enter();
            let waiters = (0..2)
                .map(|_| {
                    let (gate, inside) = (gate.clone(), inside.clone());
                    std::thread::spawn(move || {
                        let _guard = gate.enter();
                        inside.visit();
                    })
                })
                .collect();
            drop(guard);
            join_all(waiters);
            assert!(gate.try_enter().is_some());
        }
    }

    #[test]
    fn a_task_waiter_and_a_thread_waiter_are_both_woken() {
        for _ in 0..rounds(2_000, 10) {
            let gate = Arc::new(Gate::new());
            let inside = Arc::new(Inside::default());
            let guard = gate.enter();
            let waiters = (0..2)
                .map(|n| {
                    let (gate, inside) = (gate.clone(), inside.clone());
                    std::thread::spawn(move || {
                        let _guard = if n == 0 { gate.enter() } else { enter_as_task(&gate) };
                        inside.visit();
                    })
                })
                .collect();
            drop(guard);
            join_all(waiters);
            assert!(gate.try_enter().is_some());
        }
    }

    #[test]
    fn two_tasks_race_for_a_free_gate() {
        // No holder at the start: both poll at once, one gets `Pending` and must be woken by the other's release.
        for _ in 0..rounds(2_000, 10) {
            let gate = Arc::new(Gate::new());
            let inside = Arc::new(Inside::default());
            let tasks = (0..2)
                .map(|_| {
                    let (gate, inside) = (gate.clone(), inside.clone());
                    std::thread::spawn(move || {
                        for _ in 0..3 {
                            let _guard = enter_as_task(&gate);
                            inside.visit();
                        }
                    })
                })
                .collect();
            join_all(tasks);
        }
    }

    #[test]
    fn try_enter_races_enter() {
        // `try_enter` never waits and never leaves a waiter: whoever is refused is not on the list.
        for _ in 0..rounds(500, 6) {
            let gate = Arc::new(Gate::new());
            let inside = Arc::new(Inside::default());
            let entered = Arc::new(AtomicUsize::new(0));
            let trier = {
                let (gate, inside, entered) = (gate.clone(), inside.clone(), entered.clone());
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        if let Some(_guard) = gate.try_enter() {
                            inside.visit();
                            entered.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            };
            let enterer = {
                let (gate, inside, entered) = (gate.clone(), inside.clone(), entered.clone());
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        let _guard = gate.enter();
                        inside.visit();
                        entered.fetch_add(1, Ordering::Relaxed);
                    }
                })
            };
            join_all(vec![trier, enterer]);
            assert!((8..=16).contains(&entered.load(Ordering::Relaxed)));
            assert!(gate.waiters.lock().unwrap().list.is_empty(), "nobody waits at a gate that everyone left");
        }
    }

    #[test]
    fn a_guard_dropped_by_a_panic_wakes_a_waiter_that_sees_the_panic() {
        for _ in 0..rounds(200, 6) {
            let gate = Arc::new(Gate::new());
            let (inside_tx, inside_rx) = std::sync::mpsc::channel();
            let holder = {
                let gate = gate.clone();
                std::thread::spawn(move || {
                    let _guard = gate.enter();
                    inside_tx.send(()).unwrap();
                    std::panic::resume_unwind(Box::new("a bug inside the gate (expected in this test)"));
                })
            };
            inside_rx.recv_timeout(Duration::from_secs(60)).unwrap();
            let waiter = {
                let gate = gate.clone();
                std::thread::spawn(move || {
                    let _guard = gate.enter();
                    // the flag is stored before the gate opens
                    assert!(gate.panicked(), "the waiter got in and does not see the panic");
                })
            };
            assert!(holder.join().is_err());
            join_all(vec![waiter]);
            assert!(gate.panicked());
        }
    }

    /// A task woken by a release that finds the gate taken again is put back on the list: the drain took it off, and
    /// staying off would lose its wake-up.
    #[test]
    fn a_task_is_put_back_on_the_list_after_each_drain() {
        let gate = Gate::new();
        let state = Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) });
        let waker = Waker::from(state.clone());
        let mut cx = Context::from_waker(&waker);
        let mut enter = std::pin::pin!(gate.enter_async());
        let first = gate.try_enter().unwrap();
        assert!(enter.as_mut().poll(&mut cx).is_pending());
        drop(first);
        assert!(state.woken.swap(false, Ordering::AcqRel));
        let second = gate.try_enter().unwrap(); // someone else got in first
        assert!(enter.as_mut().poll(&mut cx).is_pending());
        assert_eq!(gate.waiters.lock().unwrap().list.len(), 1, "back on the list");
        drop(second);
        assert!(state.woken.load(Ordering::Acquire), "and woken by the next release");
        assert!(matches!(enter.as_mut().poll(&mut cx), Poll::Ready(_)));
    }

    #[test]
    fn a_dropped_enter_future_leaves_a_waker_that_harms_nobody() {
        let gate = Gate::new();
        let guard = gate.enter();
        let state = Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) });
        let waker = Waker::from(state.clone());
        let mut cx = Context::from_waker(&waker);
        {
            let enter = gate.enter_async();
            let mut enter = std::pin::pin!(enter);
            assert!(enter.as_mut().poll(&mut cx).is_pending());
            // polled again and again while it waits (a `select!`): the task is on the list once
            for _ in 0..100 {
                assert!(enter.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(gate.waiters.lock().unwrap().list.len(), 1);
            // polled with another waker (the task moved): that one is put there too
            let other = Waker::from(Arc::new(ThreadWaker { thread: std::thread::current(), woken: AtomicBool::new(false) }));
            assert!(enter.as_mut().poll(&mut Context::from_waker(&other)).is_pending());
        }
        assert_eq!(gate.waiters.lock().unwrap().list.len(), 2);
        drop(guard);
        assert!(state.woken.load(Ordering::Acquire), "the release wakes whoever is on the list");
        assert!(gate.waiters.lock().unwrap().list.is_empty());
        assert!(gate.try_enter().is_some(), "a waiter that went away does not hold the gate");
    }

    #[test]
    fn poison_is_remembered_without_a_panic() {
        let gate = Gate::new();
        let guard = gate.enter();
        assert!(!gate.panicked());
        gate.poison();
        drop(guard);
        assert!(gate.panicked());
        drop(gate.enter());
        assert!(gate.panicked(), "it is never cleared");
    }

    #[test]
    fn the_guard_is_send() {
        fn is_send<T: Send>(_: &T) {}
        let gate = Gate::new();
        let guard = gate.enter();
        is_send(&guard);
        is_send(&gate.enter_async());
    }
}
