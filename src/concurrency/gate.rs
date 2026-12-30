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
//! It is modelled with loom and run under Miri from `logsquash-tests` (`just loom`, `just miri`); run both when this file
//! changes.

use crate::sync::Unpoison;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};

/// The primitives of the gate, named in one place.
mod model {
    pub(super) use std::sync::Mutex;
    pub(super) use std::sync::atomic::AtomicBool;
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
    pub const fn new() -> Self {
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
