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

use crate::sync::Unpoison;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::thread::Thread;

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

/// See the [module documentation](self).
pub(crate) struct Gate {
    busy: AtomicBool,
    /// Those that found the gate busy. Touched only when it is: an uncontended enter and release never push here (the
    /// release still locks the empty list once).
    waiters: Mutex<Vec<Waiter>>,
    /// A holder left by a panic, or left its work half-done ([`Gate::poison`]). Never cleared.
    panicked: AtomicBool,
}

/// Being inside a [`Gate`]; dropping it leaves and wakes everyone who waits.
#[must_use = "the gate is left when the guard is dropped"]
pub(crate) struct GateGuard<'a> {
    gate: &'a Gate,
    /// The thread was already unwinding when it entered (a destructor that uses the gate): leaving is then no sign of
    /// a panic inside.
    entered_panicking: bool,
}

impl Gate {
    pub(crate) const fn new() -> Self {
        Self { busy: AtomicBool::new(false), waiters: Mutex::new(Vec::new()), panicked: AtomicBool::new(false) }
    }

    /// Whether a thread ever left the gate by a panic: what the gate guards may then be half-changed.
    pub(crate) fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    /// Records that a holder left its work half-done without panicking: the future it ran in was dropped. Whoever
    /// asks [`Gate::panicked`] is told the same as after a panic, for the same reason.
    pub(crate) fn poison(&self) {
        self.panicked.store(true, Ordering::Release);
    }

    /// Enters if nobody is inside: one compare-and-swap.
    pub(crate) fn try_enter(&self) -> Option<GateGuard<'_>> {
        let entered = self.busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok();
        entered.then(|| GateGuard { gate: self, entered_panicking: std::thread::panicking() })
    }

    /// Enters, or puts `waiter()` on the list. No wake-up is lost: the second try is made under the list lock, so
    /// either it sees the `false` a release stored (and enters), or it fails and the waiter is on the list before
    /// that release can lock the list to drain it. A panic cannot leave the list half-changed (a `Vec::push`), so a
    /// poisoned list lock is used as it is.
    fn enter_or_wait(&self, waiter: impl FnOnce() -> Waiter) -> Option<GateGuard<'_>> {
        if let Some(guard) = self.try_enter() {
            return Some(guard);
        }
        let mut waiters = self.waiters.lock().ignore_poison();
        if let Some(guard) = self.try_enter() {
            return Some(guard);
        }
        waiters.push(waiter());
        None
    }

    /// Enters, parking the thread while another thread or task is inside.
    pub(crate) fn enter(&self) -> GateGuard<'_> {
        loop {
            if let Some(guard) = self.enter_or_wait(|| Waiter::Thread(std::thread::current())) {
                return guard;
            }
            // A wake-up that came before this park leaves its token, so the park returns at once; one that has nothing
            // to do with the gate (parks may return for no reason) just runs the loop again.
            std::thread::park();
        }
    }

    /// Enters, waiting as a task while another thread or task is inside. The future holds nothing while it waits:
    /// dropping it is safe (a later release wakes its stale waker once, which is harmless).
    pub(crate) fn enter_async(&self) -> impl Future<Output = GateGuard<'_>> {
        Enter { gate: self }
    }
}

struct Enter<'a> {
    gate: &'a Gate,
}

impl<'a> Future for Enter<'a> {
    type Output = GateGuard<'a>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.gate.enter_or_wait(|| Waiter::Task(cx.waker().clone())) {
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
        let waiters = std::mem::take(&mut *self.gate.waiters.lock().ignore_poison());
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
        const THREADS: usize = 8;
        const ENTERS: usize = 100_000;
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
        const ENTERS: usize = 20_000;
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

    #[test]
    fn the_guard_is_send() {
        fn is_send<T: Send>(_: &T) {}
        let gate = Gate::new();
        let guard = gate.enter();
        is_send(&guard);
        is_send(&gate.enter_async());
    }
}
