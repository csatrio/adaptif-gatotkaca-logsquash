//! A tiny blocking executor for the asynchronous examples, so that they need no crate beyond the main one: what a
//! program supplies to `AsyncStore` through `adaptif-gatotkaca-threadpool-interface`'s `BlockingExecutor`. It runs each
//! closure on a thread of its own, with at most `threads` closures running at once. A real program gives the store a
//! handle of its own executor instead, for example `GkThreadPool` of `adaptif-gatotkaca-threadpool`.

// each example uses a part of this file
#![allow(dead_code)]

use adaptif_gatotkaca_logsquash::BlockingExecutor;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};

/// What the executor returns when a job produced no answer.
#[derive(Debug)]
pub struct ExecutorError(&'static str);

impl fmt::Display for ExecutorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ExecutorError {}

struct JobState<R> {
    result: Option<Result<R, ExecutorError>>,
    waker: Option<Waker>,
}

/// The future of a job of [`Executor`].
pub struct ExecutorHandle<R> {
    state: Arc<Mutex<JobState<R>>>,
}

impl<R> Unpin for ExecutorHandle<R> {}

impl<R> Future for ExecutorHandle<R> {
    type Output = Result<R, ExecutorError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct Inner {
    threads: usize,
    shutdown: AtomicBool,
    active: Mutex<usize>,
    cv: Condvar,
}

/// A handle of a small blocking executor: clone it to share the executor, keep the original to shoot it down.
pub struct Executor {
    inner: Arc<Inner>,
    owner: bool,
}

// not derived: a clone shares the executor and is never its owner
impl Clone for Executor {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), owner: false }
    }
}

impl Executor {
    /// An executor that runs at most `threads` jobs at once.
    pub fn new(threads: usize) -> Self {
        assert!(threads > 0);
        Self {
            inner: Arc::new(Inner { threads, shutdown: AtomicBool::new(false), active: Mutex::new(0), cv: Condvar::new() }),
            owner: true,
        }
    }
}

impl Drop for Executor {
    fn drop(&mut self) {
        if self.owner && !self.inner.shutdown.swap(true, Ordering::AcqRel) {
            self.inner.cv.notify_all();
        }
    }
}

impl BlockingExecutor for Executor {
    type Error = ExecutorError;
    type Handle<R: Send + 'static> = ExecutorHandle<R>;

    fn spawn<F, R>(&self, func: F) -> ExecutorHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let state = Arc::new(Mutex::new(JobState { result: None, waker: None }));
        if self.inner.shutdown.load(Ordering::Acquire) {
            state.lock().unwrap().result = Some(Err(ExecutorError("task was cancelled")));
            return ExecutorHandle { state };
        }
        let inner = Arc::clone(&self.inner);
        let job = Arc::clone(&state);
        std::thread::spawn(move || {
            {
                let mut active = inner.active.lock().unwrap();
                while *active >= inner.threads {
                    active = inner.cv.wait(active).unwrap();
                }
                *active += 1;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(func)).map_err(|_| ExecutorError("task panicked"));
            {
                let mut active = inner.active.lock().unwrap();
                *active -= 1;
                inner.cv.notify_all();
            }
            let waker = {
                let mut job = job.lock().unwrap();
                job.result = Some(result);
                job.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        ExecutorHandle { state }
    }

    fn is_my_pool(&self) -> bool {
        self.owner
    }

    fn is_shutdown(&self) -> bool {
        self.inner.shutdown.load(Ordering::Acquire)
    }
}
