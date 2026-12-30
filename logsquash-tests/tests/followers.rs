//! Several stores on one folder: readers that open or follow while the writer commits, and a store opened by a
//! relative path. The first two tests are races that were found with these loops (bug hunt of 2026-12-24); they run
//! for 3 s each here, which found the first in most runs and the second in every run on 12 cores before the fixes.
//!
//! `FOLLOWERS_MILLIS` is how long each race is tried (for a longer hunt), `FOLLOWERS_THREADS` the number of reading
//! threads (default: twice the cores, the races need threads that are preempted), `FOLLOWERS_KEEP_GOING=1` goes on
//! after the first failure and prints the kinds of failure with their counts.
#![cfg(not(logsquash_loom))]

use adaptif_gatotkaca_logsquash::{Column, ColumnType, Frame, OwnedValue, Query, Schema, Store, StoreOptions, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("msg", ColumnType::String).index_words().case_insensitive(),
    ])
    .unwrap()
}

fn opts() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..Default::default() }
}

/// The text of row `n`: 30 words that no other row has.
fn wordy(n: u64) -> String {
    let mut text = String::new();
    for j in 0..30 {
        text.push_str(&format!("word{n}x{j} "));
    }
    text
}

fn push_wordy(frame: &Frame, n: u64) {
    assert_eq!(frame.push_row(&[Value::TimestampMs(n as i64), Value::Str("INFO"), Value::Str(&wordy(n))]).unwrap(), n);
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn reader_threads() -> u64 {
    env_u64("FOLLOWERS_THREADS", 2 * std::thread::available_parallelism().map_or(4, |n| n.get() as u64))
}

fn keep_going() -> bool {
    std::env::var("FOLLOWERS_KEEP_GOING").is_ok()
}

/// Runs `f` on a thread and fails if it takes longer than `secs`.
fn watchdog(name: &'static str, secs: u64, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(()) => handle.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = handle.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(_) => panic!("{name}: timed out after {secs} s"),
    }
}

fn kinds(problems: &[String]) -> BTreeMap<String, u64> {
    let mut kinds = BTreeMap::new();
    for problem in problems {
        *kinds.entry(problem.clone()).or_insert(0u64) += 1;
    }
    kinds
}

/// `Store::open_read_only` while the writer pushes and commits. The reader used to load the words of the manifest's
/// epoch and only then read the epoch's `next`: words the writer added between the two (the last rows before its
/// freeze) were not in the reader's word store when it took the word count as the base of the next epoch. It then
/// failed with `Corrupt("the word store and the pending words disagree")`, or read rows with the words of other rows
/// and later failed for good with `Corrupt("heap word ordinal")`. `open_epochs` now loads the words of a frozen epoch
/// again once it has seen `next`.
#[test]
fn a_reader_opened_while_the_writer_commits_reads_the_right_rows() {
    watchdog("a_reader_opened_while_the_writer_commits_reads_the_right_rows", 600, || {
        let millis = env_u64("FOLLOWERS_MILLIS", 3_000);
        let started = Instant::now();
        let mut opens = 0u64;
        let mut problems: Vec<String> = Vec::new();
        // a new folder every 1,500 rows, so that opening stays fast
        while started.elapsed() < Duration::from_millis(millis) && (problems.is_empty() || keep_going()) {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("s");
            let store = Arc::new(Store::create(&path, StoreOptions { segment_rows: 64, ..opts() }).unwrap());
            let frame = store.create_frame("logs", schema()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let writer = {
                let (stop, store, frame) = (stop.clone(), store.clone(), frame.clone());
                std::thread::spawn(move || {
                    for n in 0..1500u64 {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        push_wordy(&frame, n);
                        store.commit_if_due().unwrap();
                    }
                    stop.store(true, Ordering::SeqCst);
                })
            };
            let mut threads = Vec::new();
            for _ in 0..reader_threads() {
                let (stop, path) = (stop.clone(), path.clone());
                threads.push(std::thread::spawn(move || {
                    let mut opens = 0u64;
                    let mut problems = Vec::new();
                    while !stop.load(Ordering::SeqCst) && (problems.is_empty() || keep_going()) {
                        let reader = Store::open_read_only(&path, opts()).unwrap();
                        opens += 1;
                        // some readers look at once, some a few milliseconds later (after the commit that ran at the open)
                        std::thread::sleep(Duration::from_micros((opens * 7919) % 3000));
                        let before = problems.len();
                        let frame = match reader.frame("logs") {
                            Ok(frame) => frame,
                            Err(e) => {
                                problems.push(format!("Store::frame: {e:?}"));
                                continue;
                            }
                        };
                        // the reader is used for a while, as a viewer is
                        for _ in 0..6 {
                            let n = match frame.len() {
                                Ok(n) => n,
                                Err(e) => {
                                    problems.push(format!("Frame::len: {e:?}"));
                                    break;
                                }
                            };
                            for i in n.saturating_sub(3)..n {
                                match frame.row(i) {
                                    Ok(row) if row[2] == OwnedValue::Str(wordy(i)) => {}
                                    Ok(row) => {
                                        let OwnedValue::Str(text) = &row[2] else { panic!("{row:?}") };
                                        let (got, pushed) = (&text[..text.len().min(40)], &wordy(i)[..40]);
                                        eprintln!("row {i} of {n} reads {got:?}..., the writer pushed {pushed:?}...");
                                        problems.push("Frame::row: Ok with the text of another row".to_owned());
                                    }
                                    Err(e) => problems.push(format!("Frame::row: {e:?}")),
                                }
                            }
                            if n > 0 {
                                match frame.count(&Query::new().word(2, &format!("word{}x7", n - 1))) {
                                    Ok(1) => {}
                                    Ok(count) => problems.push(format!("Frame::count of a word of the last row: Ok({count})")),
                                    Err(e) => problems.push(format!("Frame::count: {e:?}")),
                                }
                            }
                            if problems.len() > before {
                                if !keep_going() {
                                    stop.store(true, Ordering::SeqCst);
                                }
                                break;
                            }
                            std::thread::sleep(Duration::from_micros(300));
                        }
                    }
                    (opens, problems)
                }));
            }
            writer.join().unwrap();
            for thread in threads {
                let (o, p) = thread.join().unwrap();
                opens += o;
                problems.extend(p);
            }
        }
        let kinds = kinds(&problems);
        assert!(problems.is_empty(), "{} problems of readers in {opens} opens ({:?}): {kinds:#?}", problems.len(), started.elapsed());
    });
}

/// Followers that were open before the writer wrote anything (so the race of the test above is not in play). A
/// commit that ended between a follower's look at `superseded_by` and its mapping of a chunk of that epoch's words
/// deleted the chunk, and `Store::lookup_word`, `Store::words_with_prefix`, `Store::frame` and the reads of a dataframe
/// failed once with `Io(NotFound)`. `Shared::advance` now takes that as "the commit is over" and reads the manifest,
/// and the calls that load words try again as `Frame::view` does.
#[test]
fn calls_of_a_follower_do_not_fail_while_the_writer_commits() {
    watchdog("calls_of_a_follower_do_not_fail_while_the_writer_commits", 600, || {
        let millis = env_u64("FOLLOWERS_MILLIS", 3_000);
        let segment_rows = env_u64("FOLLOWERS_SEG", 8) as usize;
        let started = Instant::now();
        let (mut calls, mut commits) = (0u64, 0u64);
        let mut errors: Vec<String> = Vec::new();
        // a new folder every 3,000 rows, so that the heap stays small
        while started.elapsed() < Duration::from_millis(millis) && (errors.is_empty() || keep_going()) {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("s");
            let store = Store::create(&path, StoreOptions { segment_rows, ..opts() }).unwrap();
            let frame = store.create_frame("logs", schema()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let mut threads = Vec::new();
            for t in 0..reader_threads() {
                // opened here, before the writer writes: no commit runs during the open
                let follower = Store::open_read_only(&path, opts()).unwrap();
                let logs = follower.frame("logs").unwrap();
                let stop = stop.clone();
                threads.push(std::thread::spawn(move || {
                    let mut calls = 0u64;
                    let mut errors = Vec::new();
                    while !stop.load(Ordering::SeqCst) {
                        calls += 1;
                        let (what, result) = match t % 4 {
                            0 => ("Store::frame", follower.frame("logs").map(|_| ())),
                            1 => ("Frame::len", logs.len().map(|_| ())),
                            2 => ("Store::lookup_word", follower.lookup_word("word5x5").map(|_| ())),
                            _ => ("Store::words_with_prefix", follower.words_with_prefix("word5x1", 3).map(|_| ())),
                        };
                        if let Err(e) = result {
                            errors.push(format!("{what}: {e:?}"));
                            if !keep_going() {
                                stop.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    // what the follower shows at the end is right: the failures are of single calls
                    let n = logs.len().unwrap();
                    if n > 0 {
                        assert_eq!(logs.row(n - 1).unwrap()[2], OwnedValue::Str(wordy(n - 1)));
                    }
                    (calls, errors)
                }));
            }
            for n in 0..3000u64 {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                push_wordy(&frame, n);
                if store.commit_if_due().unwrap().is_some() {
                    commits += 1;
                }
            }
            stop.store(true, Ordering::SeqCst);
            for thread in threads {
                let (c, e) = thread.join().unwrap();
                calls += c;
                errors.extend(e);
            }
        }
        let kinds = kinds(&errors);
        assert!(
            errors.is_empty(),
            "{} of {calls} calls of followers failed during {commits} commits ({:?}): {kinds:#?}",
            errors.len(),
            started.elapsed()
        );
    });
}

/// The part that runs in a child process (the current directory is the whole process's): a store created with a
/// relative path used to keep that path, so after a change of the current directory a `push_row` that needed a new
/// pending file failed with `Io(NotFound)` and every commit and seal with "heap.bin is missing". The path is made
/// absolute at the open now, as a relative `pending_dir` is. Does nothing in a normal run.
#[test]
fn relative_path_child() {
    let Ok(dir) = std::env::var("FOLLOWERS_RELATIVE_CHILD") else { return };
    std::env::set_current_dir(&dir).unwrap();
    std::fs::create_dir("elsewhere").unwrap();
    let store = Store::create("s", opts()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    for n in 0..10 {
        push_wordy(&frame, n);
    }
    store.commit().unwrap();
    let follower = Store::open_read_only("s", opts()).unwrap();
    let followed = follower.frame("logs").unwrap();
    assert_eq!(followed.len().unwrap(), 10);

    std::env::set_current_dir("elsewhere").unwrap();
    // the first row after a commit needs new files for the pending rows
    let pushed = frame.push_row(&[Value::TimestampMs(10), Value::Str("INFO"), Value::Str(&wordy(10))]);
    eprintln!("push_row after the change of directory: {pushed:?}");
    let committed = store.commit();
    eprintln!("commit after the change of directory: {committed:?}");
    let read = followed.len();
    eprintln!("Frame::len of the follower after the change of directory: {read:?}");
    // the follower sees the pending row only when the writer keeps it in mapped files
    let seen = if cfg!(feature = "mmap") { 11 } else { 10 };
    let sealed = store.seal();
    eprintln!("seal after the change of directory: {sealed:?}");
    assert!(pushed.is_ok() && committed.is_ok() && sealed.is_ok() && read.is_ok_and(|rows| rows == seen));
}

#[test]
fn a_relative_store_path_survives_a_change_of_the_current_directory() {
    use std::io::Read;
    let tmp = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "relative_path_child", "--test-threads=1", "--nocapture"])
        .env("FOLLOWERS_RELATIVE_CHILD", tmp.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert!(status.success(), "the child that changes its current directory failed:\n{stderr}");
}
