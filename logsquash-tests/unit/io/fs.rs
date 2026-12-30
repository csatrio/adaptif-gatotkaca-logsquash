use super::*;
use crate::gate::tests::block_on;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// What a blocking executor returns when a job produced no answer.
#[derive(Debug)]
pub(crate) struct TestPoolError(&'static str);

impl fmt::Display for TestPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TestPoolError {}

struct JobState<R> {
    result: Option<std::result::Result<R, TestPoolError>>,
    waker: Option<Waker>,
}

/// The future of a job of [`TestPool`].
pub(crate) struct TestHandle<R> {
    state: Arc<Mutex<JobState<R>>>,
}

impl<R> Unpin for TestHandle<R> {}

impl<R> Future for TestHandle<R> {
    type Output = std::result::Result<R, TestPoolError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TestPoolStats {
    pub threads: usize,
    pub queued: usize,
    pub idle_threads: usize,
}

struct PoolInner {
    threads: usize,
    shutdown: AtomicBool,
    state: Mutex<PoolState>,
    cv: Condvar,
}

#[derive(Default)]
struct PoolState {
    active: usize,
    queued: usize,
}

/// The blocking executor of the crate's unit tests: the interface (`BlockingExecutor`) implemented over `std`
/// threads with the ownership rules the tests check: a clone is not the owner, only the owner shuts the pool down
/// (`is_my_pool`, `shutdown_timeout`), and the owner's drop starts the shutdown for every handle. At most `threads`
/// jobs run at once; the rest wait in its queue. A job that was submitted before the shutdown still runs.
pub(crate) struct TestPool {
    inner: Arc<PoolInner>,
    owner: bool,
}

// not derived: a clone shares the pool and is never its owner
impl Clone for TestPool {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), owner: false }
    }
}

impl TestPool {
    pub(crate) fn new(threads: usize) -> Self {
        assert!(threads > 0);
        Self {
            inner: Arc::new(PoolInner {
                threads,
                shutdown: AtomicBool::new(false),
                state: Mutex::new(PoolState::default()),
                cv: Condvar::new(),
            }),
            owner: true,
        }
    }

    pub(crate) fn stats(&self) -> TestPoolStats {
        let state = self.inner.state.lock().unwrap();
        if self.is_shutdown() {
            return TestPoolStats { threads: 0, queued: state.queued, idle_threads: 0 };
        }
        TestPoolStats { threads: self.inner.threads, queued: state.queued, idle_threads: self.inner.threads.saturating_sub(state.active) }
    }

    pub(crate) fn shutdown_timeout(&self, timeout: Duration) -> bool {
        if !self.owner {
            return false;
        }
        self.begin_shutdown();
        let deadline = Instant::now() + timeout;
        let mut state = self.inner.state.lock().unwrap();
        while state.active != 0 || state.queued != 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, _) = self.inner.cv.wait_timeout(state, left).unwrap();
            state = next;
        }
        true
    }

    fn begin_shutdown(&self) {
        if !self.inner.shutdown.swap(true, Ordering::AcqRel) {
            self.inner.cv.notify_all();
        }
    }
}

impl Drop for TestPool {
    fn drop(&mut self) {
        if self.owner {
            self.begin_shutdown();
        }
    }
}

impl BlockingExecutor for TestPool {
    type Error = TestPoolError;
    type Handle<R: Send + 'static> = TestHandle<R>;

    fn spawn<F, R>(&self, func: F) -> TestHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let state = Arc::new(Mutex::new(JobState { result: None, waker: None }));
        if self.is_shutdown() {
            state.lock().unwrap().result = Some(Err(TestPoolError("task was cancelled")));
            return TestHandle { state };
        }
        let inner = Arc::clone(&self.inner);
        let job = Arc::clone(&state);
        {
            let mut pool = inner.state.lock().unwrap();
            pool.queued += 1;
        }
        std::thread::spawn(move || {
            {
                let mut pool = inner.state.lock().unwrap();
                while pool.active >= inner.threads {
                    pool = inner.cv.wait(pool).unwrap();
                }
                pool.queued -= 1;
                pool.active += 1;
            }
            let result = catch_unwind(AssertUnwindSafe(func)).map_err(|_| TestPoolError("task panicked"));
            {
                let mut pool = inner.state.lock().unwrap();
                pool.active -= 1;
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
        TestHandle { state }
    }

    fn is_my_pool(&self) -> bool {
        self.owner
    }

    fn is_shutdown(&self) -> bool {
        self.inner.shutdown.load(Ordering::Acquire)
    }
}

#[test]
fn std_fs_reads_and_writes_at_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let file = StdFs.open(&path, OpenMode::CreateNew).unwrap();
    assert_eq!(file.write_all_at(b"hello world".to_vec(), 0).unwrap(), b"hello world");
    file.write_all_at(b"there".to_vec(), 6).unwrap();
    file.write_all_at(b"!".to_vec(), 13).unwrap(); // past the end: the gap reads as zeros
    file.sync_all().unwrap();
    assert_eq!(file.read_exact_at(vec![0; 5], 6).unwrap(), b"there");
    assert_eq!(StdFs.read(&path).unwrap(), b"hello there\0\0!");
    assert_eq!(file.stat().unwrap().len, 14);
    assert_eq!(file.read_exact_at(Vec::new(), 14).unwrap(), b"");
    let short = file.read_exact_at(vec![0; 5], 10).unwrap_err();
    assert_eq!(short.kind(), io::ErrorKind::UnexpectedEof);
    file.set_len(5).unwrap();
    assert_eq!(StdFs.read(&path).unwrap(), b"hello");
    // one handle, many threads: no cursor is shared
    let file = std::sync::Arc::new(file);
    let readers: Vec<_> = (0..4u64)
        .map(|i| {
            let file = file.clone();
            std::thread::spawn(move || (0..200).all(|_| file.read_exact_at(vec![0; 1], i).unwrap() == [b"hello"[i as usize]]))
        })
        .collect();
    assert!(readers.into_iter().all(|t| t.join().unwrap()));
}

#[test]
fn std_fs_open_modes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    assert_eq!(StdFs.open(&path, OpenMode::Read).unwrap_err().kind(), io::ErrorKind::NotFound);
    StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(b"abc".to_vec(), 0).unwrap();
    assert_eq!(StdFs.open(&path, OpenMode::CreateNew).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(b"X".to_vec(), 1).unwrap();
    assert_eq!(StdFs.read(&path).unwrap(), b"aXc", "Write keeps the content");
    assert!(StdFs.open(&path, OpenMode::Read).unwrap().write_all_at(b"no".to_vec(), 0).is_err());
    let created = StdFs.open(&path, OpenMode::Create).unwrap();
    assert_eq!(created.stat().unwrap().len, 0, "Create truncates");
    assert_eq!(created.write_all_at(b"new".to_vec(), 0).and_then(|_| created.read_exact_at(vec![0; 3], 0)).unwrap(), b"new");
}

#[test]
fn std_fs_directories_and_names() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("x").join("y");
    StdFs.create_dir_all(&sub).unwrap();
    StdFs.create_dir_all(&sub).unwrap();
    assert_eq!(StdFs.stat(&sub.join("a")).unwrap(), None);
    assert!(!StdFs.exists(&sub.join("a")).unwrap());
    StdFs.write_new_file(&sub.join("a"), b"one".to_vec()).unwrap();
    assert!(matches!(StdFs.write_new_file(&sub.join("a"), b"two".to_vec()), Err(crate::Error::Io(_))));
    StdFs.write_file_atomically(&sub.join("b"), b"first".to_vec()).unwrap();
    // a temporary file left behind does not stop the next write, and the old content is replaced whole
    std::fs::write(sub.join("b.tmp"), b"junk").unwrap();
    StdFs.write_file_atomically(&sub.join("b"), b"second".to_vec()).unwrap();
    assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"second");
    let stat = StdFs.stat(&sub.join("a")).unwrap().unwrap();
    assert_eq!(stat, StdFs.open(&sub.join("a"), OpenMode::Read).unwrap().stat().unwrap());
    assert_eq!(stat.len, 3);
    #[cfg(unix)]
    assert_ne!(stat.id, StdFs.stat(&sub.join("b")).unwrap().unwrap().id);
    let mut names = StdFs.read_dir(&sub).unwrap();
    names.sort();
    assert_eq!(names, ["a", "b"]);
    StdFs.rename(&sub.join("a"), &sub.join("b")).unwrap();
    assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"one");
    StdFs.sync_dir(&sub).unwrap();
    StdFs.remove_file(&sub.join("b")).unwrap();
    assert_eq!(StdFs.remove_file(&sub.join("b")).unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(StdFs.read_dir(&sub).unwrap().is_empty());
    assert!(StdFs.read_dir(&sub.join("missing")).is_err());
}

/// One sequence of calls, written once for both sets of traits: `$call!` is `now!` for a blocking file system and
/// `awaited!` for an asynchronous one. It gives what the calls returned, as text: bytes, lengths, sorted listings
/// and the kinds of the errors.
macro_rules! transcript {
    ($fs:expr, $dir:expr, $call:ident) => {{
        let (fs, dir) = ($fs, $dir);
        let mut seen: Vec<String> = Vec::new();
        let mut see = |what: &str, value: String| seen.push(format!("{what}: {value}"));
        let kind = |e: io::Error| format!("{:?}", e.kind());
        let (sub, a, b) = (dir.join("x").join("y"), dir.join("x").join("y").join("a"), dir.join("x").join("y").join("b"));

        see("stat of a missing directory", format!("{:?}", $call!(fs.stat(&sub)).unwrap()));
        see("read_dir of a missing directory", kind($call!(fs.read_dir(&sub)).unwrap_err()));
        $call!(fs.create_dir_all(&sub)).unwrap();
        $call!(fs.create_dir_all(&sub)).unwrap();
        see("open a missing file", kind($call!(fs.open(&a, OpenMode::Read)).map(drop).unwrap_err()));
        see("read a missing file", kind($call!(fs.read(&a)).unwrap_err()));
        see("remove a missing file", kind($call!(fs.remove_file(&a)).unwrap_err()));
        see("rename a missing file", kind($call!(fs.rename(&a, &b)).unwrap_err()));

        let file = $call!(fs.open(&a, OpenMode::CreateNew)).unwrap();
        see("create again", kind($call!(fs.open(&a, OpenMode::CreateNew)).map(drop).unwrap_err()));
        see("write returns its buffer", format!("{:?}", $call!(file.write_all_at(b"hello world".to_vec(), 0)).unwrap()));
        $call!(file.write_all_at(b"there".to_vec(), 6)).unwrap();
        $call!(file.write_all_at(b"!".to_vec(), 13)).unwrap();
        $call!(file.sync_all()).unwrap();
        see("read at 6", format!("{:?}", $call!(file.read_exact_at(vec![0; 5], 6)).unwrap()));
        see("read nothing at the end", format!("{:?}", $call!(file.read_exact_at(Vec::new(), 14)).unwrap()));
        see("read past the end", kind($call!(file.read_exact_at(vec![0; 5], 10)).unwrap_err()));
        see("whole file", format!("{:?}", $call!(fs.read(&a)).unwrap()));
        let stat = $call!(file.stat()).unwrap();
        see("length", stat.len.to_string());
        see("the path is the open file", (Some(stat) == $call!(fs.stat(&a)).unwrap()).to_string());
        $call!(file.set_len(5)).unwrap();
        see("length after set_len", $call!(file.stat()).unwrap().len.to_string());
        see("whole file after set_len", format!("{:?}", $call!(fs.read(&a)).unwrap()));

        let read_only = $call!(fs.open(&a, OpenMode::Read)).unwrap();
        see("write to a file opened for reading fails", $call!(read_only.write_all_at(b"no".to_vec(), 0)).is_err().to_string());
        drop(read_only);
        $call!($call!(fs.open(&a, OpenMode::Write)).unwrap().write_all_at(b"E".to_vec(), 1)).unwrap();
        see("Write keeps the content", format!("{:?}", $call!(fs.read(&a)).unwrap()));
        let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
        $call!(created.write_all_at(b"second file".to_vec(), 0)).unwrap();
        drop(created);
        let created = $call!(fs.open(&b, OpenMode::Create)).unwrap();
        see("Create truncates", $call!(created.stat()).unwrap().len.to_string());
        $call!(created.write_all_at(b"b".to_vec(), 0)).unwrap();
        see("another file, another identity", (cfg!(unix) && $call!(created.stat()).unwrap().id == stat.id).to_string());

        let mut names = $call!(fs.read_dir(&sub)).unwrap();
        names.sort();
        see("names", format!("{names:?}"));
        $call!(fs.rename(&a, &b)).unwrap();
        $call!(fs.sync_dir(&sub)).unwrap();
        see("names after the rename", format!("{:?}", $call!(fs.read_dir(&sub)).unwrap()));
        see("the renamed file", format!("{:?}", $call!(fs.read(&b)).unwrap()));
        see("the replaced file, still open", format!("{:?}", $call!(created.read_exact_at(vec![0; 1], 0)).unwrap()));
        see("the renamed file, still open", format!("{:?}", $call!(file.read_exact_at(vec![0; 5], 0)).unwrap()));
        $call!(fs.remove_file(&b)).unwrap();
        see("names after the removal", format!("{:?}", $call!(fs.read_dir(&sub)).unwrap()));
        see("stat of a removed file", format!("{:?}", $call!(fs.stat(&b)).unwrap()));
        see("sync of a missing directory", $call!(fs.sync_dir(&sub.join("missing"))).is_err().to_string());
        seen
    }};
}

macro_rules! now {
    ($call:expr) => {
        $call
    };
}

macro_rules! awaited {
    ($call:expr) => {
        $call.await
    };
}

#[test]
fn pool_fs_matches_std_fs() {
    let dir = tempfile::tempdir().unwrap();
    let expected: Vec<String> = transcript!(&StdFs, dir.path().join("std"), now);
    assert!(expected.contains(&"read past the end: UnexpectedEof".to_owned()), "{expected:#?}");
    assert!(expected.contains(&"create again: AlreadyExists".to_owned()), "{expected:#?}");
    assert!(expected.contains(&"whole file: [104, 101, 108, 108, 111, 32, 116, 104, 101, 114, 101, 0, 0, 33]".to_owned()));
    assert_eq!(expected.len(), 28, "{expected:#?}");

    // a pool of two threads, and a pool of one thread: each file system works while its owner lives
    let shared_owner = TestPool::new(2);
    let shared = PoolFs::new(shared_owner.clone());
    let (seen, waits) = block_on(async { transcript!(&shared, dir.path().join("shared"), awaited) });
    assert_eq!(seen, expected);
    assert!(waits > 0, "the calls ran on another thread");
    let owned_owner = TestPool::new(1);
    let owned = PoolFs::new(owned_owner.clone());
    let (seen, _) = block_on(async { transcript!(&owned, dir.path().join("owned"), awaited) });
    assert_eq!(seen, expected);
    // a clone uses the same pool, from any thread
    let clone = owned.clone();
    let other = dir.path().join("clone");
    let seen = std::thread::spawn(move || block_on(async { transcript!(&clone, other, awaited) }).0).join().unwrap();
    assert_eq!(seen, expected);
}

#[test]
fn pool_fs_runs_many_calls_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let pool = TestPool::new(3);
    let fs = PoolFs::new(pool.clone());
    let tasks: Vec<_> = (0..8u8)
        .map(|task| {
            let (fs, path) = (fs.clone(), dir.path().join(format!("f{task}")));
            std::thread::spawn(move || {
                block_on(async {
                    let file = fs.open(&path, OpenMode::CreateNew).await.unwrap();
                    for at in 0..50u64 {
                        file.write_all_at(vec![task; 1], at).await.unwrap();
                    }
                    assert_eq!(file.read_exact_at(vec![0; 50], 0).await.unwrap(), vec![task; 50]);
                    // a call that was started and then dropped still runs; one never polled does not
                    let mut started = std::pin::pin!(file.write_all_at(vec![task; 1], 50));
                    let waker = Waker::noop();
                    let _ = started.as_mut().poll(&mut Context::from_waker(waker));
                    drop(file.write_all_at(vec![task; 1], 51));
                });
            })
        })
        .collect();
    tasks.into_iter().for_each(|t| t.join().unwrap());
    for task in 0..8u8 {
        let path = dir.path().join(format!("f{task}"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        // the dropped call ends by itself
        while StdFs.read(&path).unwrap().len() < 51 {
            assert!(std::time::Instant::now() < deadline, "a started call was not run");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(StdFs.read(&path).unwrap(), vec![task; 51]);
    }
}

/// Keeps the one thread of `pool` busy until the returned sender is used (or dropped), so that whatever else is
/// submitted to the pool waits in its queue: a call that a test polls once is then still pending, whatever the
/// speed of the worker. Returns once the thread is running the blocker. `pool` must have one thread.
pub(crate) fn block(pool: &TestPool) -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (started, running) = std::sync::mpsc::channel::<()>();
    drop(pool.spawn(move || {
        started.send(()).unwrap();
        let _ = wait.recv();
    }));
    running.recv_timeout(std::time::Duration::from_secs(30)).expect("the blocker did not start");
    release
}

/// Releases the blocker of [`block`] and waits until the pool has run everything that was queued behind it.
pub(crate) fn drain(pool: &TestPool, release: std::sync::mpsc::Sender<()>) {
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let stats = pool.stats();
        if stats.queued == 0 && stats.idle_threads == stats.threads {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "the pool did not run what was queued: {stats:?}");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn pool_fs_runs_its_calls_on_the_pool_of_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let pool = TestPool::new(1);
    let release = block(&pool);
    let fs = PoolFs::new(pool.clone());
    let path = dir.path().join("a");
    std::fs::write(&path, b"x").unwrap();
    let mut read = std::pin::pin!(fs.read(&path));
    assert!(read.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    // the call waits behind the work of the program that shares the pool
    assert_eq!(pool.stats().queued, 1);
    release.send(()).unwrap();
    assert_eq!(block_on(read).0.unwrap(), b"x");
    // and a clone of the file system uses the same pool
    assert_eq!(block_on(fs.clone().read(&path)).0.unwrap(), b"x");
}

/// A `PoolFs` and its files hold clones, which are not the owner: the pool ends with its owner, whatever is left of them.
/// A call made after that is cancelled, and nothing of it runs.
#[test]
fn pool_fs_ends_with_the_owner_of_its_pool() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let owner = TestPool::new(1);
    let fs = PoolFs::new(owner.clone());
    assert!(owner.is_my_pool() && !fs.pool.is_my_pool(), "the file system holds a clone");
    let file = block_on(fs.open(&path, OpenMode::CreateNew)).0.unwrap();
    block_on(file.write_all_at(b"abc".to_vec(), 0)).0.unwrap();
    // a clone cannot shut the pool down: it does nothing and says so
    assert!(!fs.pool.shutdown_timeout(std::time::Duration::from_millis(10)));
    assert_eq!(block_on(fs.read(&path)).0.unwrap(), b"abc");
    let fs_clone = fs.clone();
    drop(owner);
    // the owner's drop begins the shutdown for every handle; a call is cancelled once the last worker is gone
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while fs.pool.stats().threads != 0 {
        assert!(std::time::Instant::now() < deadline, "the pool kept its threads after its owner went");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let gone = block_on(fs_clone.read(&path)).0.unwrap_err();
    assert!(gone.to_string().contains("cancelled"), "{gone}");
    assert!(block_on(file.read_exact_at(vec![0; 3], 0)).0.unwrap_err().to_string().contains("cancelled"));
    assert!(block_on(file.sync_all()).0.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(StdFs.read(&path).unwrap(), b"abc");
}

#[test]
fn a_call_that_got_no_answer_is_an_io_error_with_its_reason() {
    let pool = TestPool::new(1);
    let panicked = block_on(run::<TestPool, ()>(&pool, || panic!("a call that panics (expected in this test)"))).0.unwrap_err();
    assert_eq!(panicked.kind(), io::ErrorKind::Other);
    assert!(panicked.to_string().contains("panicked"), "{panicked}");
    // the worker goes on
    assert_eq!(block_on(run(&pool, || Ok(7))).0.unwrap(), 7);
    // a pool that was shut down cancels what it is given afterwards: the error says so
    assert!(pool.shutdown_timeout(std::time::Duration::from_secs(30)));
    let cancelled = block_on(run(&pool, || Ok(8))).0.unwrap_err();
    assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
}

#[test]
fn a_started_call_runs_when_the_owner_of_the_pool_goes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let pool = TestPool::new(1);
    let fs = PoolFs::new(pool.clone());
    let file = block_on(fs.open(&path, OpenMode::CreateNew)).0.unwrap();
    let release = block(&pool);
    let mut write = Box::pin(file.write_all_at(b"kept".to_vec(), 0));
    assert!(write.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    // the future, the file, the file system and the owner of the pool (its drop begins the shutdown): nothing is left
    // that could wait for the call, and the call, queued as mandatory, still runs
    drop(write);
    drop(file);
    drop(fs);
    drop(pool);
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while StdFs.read(&path).unwrap().len() < 4 {
        assert!(std::time::Instant::now() < deadline, "a started call was lost with its pool");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(StdFs.read(&path).unwrap(), b"kept");
}

#[test]
fn pool_fs_futures_are_send() {
    fn is_send<T: Send>(_: &T) {}
    fn is_send_and_sync<T: Send + Sync + 'static>() {}
    is_send_and_sync::<PoolFs<TestPool>>();
    is_send_and_sync::<PoolFile<TestPool>>();
    let dir = tempfile::tempdir().unwrap();
    let (owner, path) = (TestPool::new(1), dir.path().join("a"));
    let fs = PoolFs::new(owner.clone());
    is_send(&fs.read(&path));
    is_send(&fs.rename(&path, &path));
    is_send(&fs.remove_file(&path));
    is_send(&fs.create_dir_all(&path));
    is_send(&fs.read_dir(&path));
    is_send(&AsyncFileSystem::stat(&fs, &path));
    is_send(&fs.sync_dir(&path));
    let open = fs.open(&path, OpenMode::CreateNew);
    is_send(&open);
    let file = block_on(open).0.unwrap();
    is_send(&file.read_exact_at(Vec::new(), 0));
    is_send(&file.write_all_at(Vec::new(), 0));
    is_send(&file.stat());
    is_send(&file.set_len(0));
    is_send(&file.sync_all());
    // none of the futures above was polled: nothing but the open ran
    assert_eq!(StdFs.read_dir(dir.path()).unwrap(), ["a"]);
}
