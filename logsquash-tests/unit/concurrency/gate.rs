use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::task::Wake;
// by name: under `--cfg logsquash_loom` the `Thread` of this module is loom's, and the tests are not loom models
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
