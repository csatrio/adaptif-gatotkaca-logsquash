//! Read-only stores that follow a writer (`Store::open_read_only`) while it pushes and commits all the time: the two
//! races of the reload that the bug hunt of 2026-12-25 found with these loops and that are fixed (`Frame::view` waits
//! for a reload under way, `Shared::refresh` looks until there is no news, and a reload onto an epoch that ended
//! meanwhile starts over). Each test ran into its race within 20 s in 10 of 10 runs before; here they run 4 s each.
//! The comments on the tests say what happened then.
//!
//! The text of a row is a function of its number, and the writer counts the rows it has pushed, so every answer of a
//! follower is checked against what the writer did: `done` is read before a call and `started` after it, and the call
//! must show at least the first and at most the second.
//!
//! `FOLLOWERS_MILLIS` is how long each test tries (it stops at the first problem), `FOLLOWERS_THREADS` the number of
//! followers (each is used by two threads; default: twice the cores, the races need threads that are preempted).
// a follower sees pending rows only when the writer keeps them in mapped files
#![cfg(all(not(logsquash_loom), feature = "mmap"))]

use adaptif_gatotkaca_logsquash::{Column, ColumnType, Frame, OrderBy, OwnedValue, Page, Query, Schema, Store, StoreOptions, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_FRAMES: usize = 3;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// Dataframes with an even number have three columns, the others two.
fn schema(f: usize) -> Schema {
    if f.is_multiple_of(2) {
        Schema::new(vec![
            Column::new("ts", ColumnType::TimestampMs),
            Column::new("level", ColumnType::String).index_equality(),
            Column::new("msg", ColumnType::String).index_words().case_insensitive(),
        ])
        .unwrap()
    } else {
        Schema::new(vec![Column::new("n", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap()
    }
}

fn msg_col(f: usize) -> usize {
    if f.is_multiple_of(2) { 2 } else { 1 }
}

fn name(f: usize) -> String {
    format!("frame{f}")
}

/// Two rows of three have eight words that no other row has; the third has no new word.
fn wordy_row(n: u64) -> bool {
    !n.is_multiple_of(3)
}

fn unique_word(f: usize, n: u64, j: usize) -> String {
    format!("f{f}r{n}w{j}")
}

fn text(f: usize, n: u64) -> String {
    if !wordy_row(n) {
        return format!("common steady v{}", n % 7);
    }
    let mut text = String::from("common");
    for j in 0..8 {
        text.push(' ');
        text.push_str(&unique_word(f, n, j));
    }
    text
}

fn level(n: u64) -> String {
    format!("L{}", n % 5)
}

fn expected(f: usize, n: u64) -> Vec<OwnedValue> {
    if f.is_multiple_of(2) {
        vec![OwnedValue::TimestampMs(n as i64), OwnedValue::Str(level(n)), OwnedValue::Str(text(f, n))]
    } else {
        vec![OwnedValue::U64(n), OwnedValue::Str(text(f, n))]
    }
}

fn push(frame: &Frame, f: usize, n: u64) {
    let (t, l) = (text(f, n), level(n));
    let got = if f.is_multiple_of(2) {
        frame.push_row(&[Value::TimestampMs(n as i64), Value::Str(&l), Value::Str(&t)])
    } else {
        frame.push_row(&[Value::U64(n), Value::Str(&t)])
    };
    assert_eq!(got.unwrap(), n, "push_row of row {n} of frame {f}");
}

/// Rows below `len` whose level is `L2`.
fn level2_below(len: u64) -> u64 {
    (len + 2) / 5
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

/// What a follower can get wrong.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// A call returned an error.
    Error,
    /// A call answered without rows that the writer had pushed before the call began.
    Stale,
    /// A call answered with rows or counts that the writer never had.
    Wrong,
}

#[derive(Clone, Debug)]
struct Cfg {
    segment_rows: usize,
    frames: usize,
    /// Commits run on a thread of their own, so rows go into the next epoch while a commit writes.
    commit_thread: bool,
    rows: u64,
    /// `pending_chunk_min_bytes`: small, the pending files get a new chunk every few rows.
    chunk_min: u64,
    /// The kind of problem the test is about ([`Kind::Wrong`] always counts).
    watch: Kind,
}

impl Cfg {
    fn opts(&self) -> StoreOptions {
        StoreOptions {
            zstd_level: 1,
            segment_rows: self.segment_rows,
            pending_chunk_min_bytes: self.chunk_min,
            pending_chunk_max_bytes: self.chunk_min.max(1 << 16),
            ..Default::default()
        }
    }
}

struct World {
    cfg: Cfg,
    path: PathBuf,
    /// By dataframe: rows whose `push_row` has begun, and rows whose `push_row` has returned.
    started: [AtomicU64; MAX_FRAMES],
    done: [AtomicU64; MAX_FRAMES],
    stop: AtomicBool,
    sealed: AtomicBool,
    problems: Mutex<Vec<String>>,
    calls: AtomicU64,
}

impl World {
    fn problem(&self, kind: Kind, what: String, detail: String) {
        if kind != Kind::Wrong && kind != self.cfg.watch {
            return;
        }
        let mut problems = self.problems.lock().unwrap();
        if !problems.contains(&what) {
            eprintln!("PROBLEM {what}\n    {detail}");
        }
        problems.push(what);
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
}

/// One round of calls of a follower on dataframe `f`. `seen` is the most rows this thread has seen in it.
fn check_frame(w: &World, store: &Store, frame: &Frame, f: usize, seen: &mut u64, rng: &mut Rng) {
    let col = msg_col(f);
    // `got` rows or matches, where `map(rows)` are right for a dataframe of `rows` rows
    let bounds = |what: &str, got: u64, lo: u64, map: fn(u64) -> u64| {
        let hi = w.started[f].load(Ordering::SeqCst);
        let detail = format!("got {got}; rows pushed before the call: {lo}, after it: {hi} (frame {f})");
        if got < map(lo) {
            w.problem(Kind::Stale, format!("{what}: fewer than the writer had pushed before the call"), detail);
        } else if got > map(hi) {
            w.problem(Kind::Wrong, format!("{what}: more than the writer pushed"), detail);
        }
    };
    macro_rules! ok {
        ($what:expr, $call:expr) => {
            match $call {
                Ok(v) => v,
                Err(e) => {
                    w.problem(Kind::Error, format!("{}: {e:?}", $what), format!("frame {f}, {seen} rows seen before"));
                    return;
                }
            }
        };
    }
    w.calls.fetch_add(1, Ordering::Relaxed);
    let lo = w.done[f].load(Ordering::SeqCst);
    let len = ok!("Frame::len", frame.len());
    bounds("Frame::len", len, lo, |n| n);
    if len < *seen {
        w.problem(Kind::Wrong, "Frame::len went back".to_owned(), format!("{len} after {seen} (frame {f})"));
    }
    *seen = (*seen).max(len);
    if len == 0 {
        return;
    }
    match rng.below(10) {
        0..=2 => {
            // the newest rows and a random one
            let mut rows: Vec<u64> = (len.saturating_sub(3)..len).collect();
            rows.push(rng.below(len));
            for i in rows {
                let row = ok!("Frame::row", frame.row(i));
                if row != expected(f, i) {
                    w.problem(Kind::Wrong, "Frame::row: Ok with other values".to_owned(), format!("row {i} of {len} frame {f}: {row:?}"));
                }
            }
            let i = rng.below(len);
            let value = ok!("Frame::value", frame.value(i, col));
            if value != OwnedValue::Str(text(f, i)) {
                w.problem(Kind::Wrong, "Frame::value: Ok with another value".to_owned(), format!("row {i} of {len} frame {f}: {value:?}"));
            }
            let mut out = bytes::BytesMut::new();
            let some = ok!("Frame::write_string", frame.write_string(i, col, &mut out));
            if !some || out[..] != *text(f, i).as_bytes() {
                w.problem(Kind::Wrong, "Frame::write_string: other text".to_owned(), format!("row {i} of {len} frame {f}"));
            }
        }
        3 | 4 => {
            // a word of one row: the newest row that has words of its own, or any
            let mut i = if rng.below(2) == 0 { len - 1 } else { rng.below(len) };
            while !wordy_row(i) && i > 0 {
                i -= 1;
            }
            if wordy_row(i) {
                let word = unique_word(f, i, 5);
                let count = ok!("Frame::count(word)", frame.count(&Query::new().word(col, &word)));
                if count != 1 {
                    w.problem(
                        Kind::Wrong,
                        format!("Frame::count of a word of a row it has: Ok({count})"),
                        format!("row {i} of {len} frame {f}"),
                    );
                }
                if ok!("Store::lookup_word", store.lookup_word(&word)).is_none() {
                    w.problem(
                        Kind::Wrong,
                        "Store::lookup_word of a word of a row it has: None".to_owned(),
                        format!("row {i} of {len} frame {f}"),
                    );
                }
                let words = ok!("Store::words_with_prefix", store.words_with_prefix(&format!("f{f}r{i}w"), 20));
                if words != (0..8).map(|j| unique_word(f, i, j)).collect::<Vec<_>>() {
                    w.problem(
                        Kind::Wrong,
                        "Store::words_with_prefix: other words".to_owned(),
                        format!("row {i} of {len} frame {f}: {words:?}"),
                    );
                }
            }
        }
        5 => {
            let lo = w.done[f].load(Ordering::SeqCst);
            let count = ok!("Frame::count(common)", frame.count(&Query::new().word(col, "common")));
            bounds("Frame::count of a word of every row", count, lo, |n| n);
            if f.is_multiple_of(2) {
                let lo = w.done[f].load(Ordering::SeqCst);
                let count = ok!("Frame::count(level)", frame.count(&Query::new().equals(1, Value::Str("L2"))));
                bounds("Frame::count of a level", count, lo, level2_below);
            }
        }
        6 => {
            let lo = w.done[f].load(Ordering::SeqCst);
            let offset = len.saturating_sub(5) as usize;
            let page = Page { order_by: None, offset, limit: 10 };
            let result = ok!("Frame::search_page", frame.search_page(&Query::new().word(col, "common"), &page));
            bounds("Frame::search_page total", result.total, lo, |n| n);
            let want: Vec<u64> = (offset as u64..result.total.min(offset as u64 + 10)).collect();
            if result.rows != want {
                let detail = format!("{:?} of total {} offset {offset}", result.rows, result.total);
                w.problem(Kind::Wrong, "Frame::search_page: other rows".to_owned(), detail);
            }
            let page = Page { order_by: Some(OrderBy { column: 0, descending: true }), offset: 1, limit: 4 };
            let result = ok!("Frame::search_page(ordered)", frame.search_page(&Query::new().word(col, "common"), &page));
            let want: Vec<u64> = (0..result.total).rev().skip(1).take(4).collect();
            if result.rows != want {
                let detail = format!("{:?} of total {}", result.rows, result.total);
                w.problem(Kind::Wrong, "Frame::search_page ordered: other rows".to_owned(), detail);
            }
        }
        7 => {
            // a cursor held while the writer goes on
            let lo = w.done[f].load(Ordering::SeqCst);
            let ids = ok!("Frame::search", frame.search(&Query::new().word(col, "steady")));
            let mut got = Vec::new();
            for id in ids {
                got.push(ok!("RowIds::next", id));
                if got.len().is_multiple_of(16) {
                    std::thread::yield_now();
                }
            }
            let hi = w.started[f].load(Ordering::SeqCst);
            let end = got.last().map_or(0, |last| last + 1);
            let detail = format!("{} rows ending at {end}; rows pushed before the call: {lo}, after it: {hi}", got.len());
            if got != (0..end).filter(|n| !wordy_row(*n)).collect::<Vec<_>>() || end > hi {
                w.problem(Kind::Wrong, "Frame::search: other rows".to_owned(), detail);
            } else if got.len() < (0..lo).filter(|n| !wordy_row(*n)).count() {
                w.problem(Kind::Stale, "Frame::search: fewer than the writer had pushed before the call".to_owned(), detail);
            }
        }
        8 => {
            if rng.below(3) != 0 {
                return;
            }
            let lo = w.done[f].load(Ordering::SeqCst);
            let mut n = 0u64;
            for row in frame.rows() {
                let row = ok!("FrameRows::next", row);
                if row != expected(f, n) {
                    w.problem(Kind::Wrong, "Frame::rows: Ok with other values".to_owned(), format!("row {n} frame {f}: {row:?}"));
                    return;
                }
                n += 1;
            }
            bounds("Frame::rows", n, lo, |n| n);
        }
        _ => {
            ok!("Frame::pending_rows", frame.pending_rows());
            ok!("Store::pending_rows", store.pending_rows());
            let names = ok!("Store::frame_names", store.frame_names());
            if names != (0..w.cfg.frames).map(name).collect::<Vec<_>>() {
                w.problem(Kind::Wrong, "Store::frame_names: other names".to_owned(), format!("{names:?}"));
            }
            for g in 0..w.cfg.frames {
                let lo = w.done[g].load(Ordering::SeqCst);
                let other = ok!("Store::frame", store.frame(&name(g)));
                let n = ok!("Frame::len", other.len());
                let hi = w.started[g].load(Ordering::SeqCst);
                let detail = format!("got {n}; rows pushed before the call: {lo}, after it: {hi} (frame {g})");
                if n < lo {
                    w.problem(Kind::Stale, "Frame::len: fewer than the writer had pushed before the call".to_owned(), detail);
                } else if n > hi {
                    w.problem(Kind::Wrong, "Frame::len: more than the writer pushed".to_owned(), detail);
                }
            }
        }
    }
}

/// After the seal: the follower shows exactly the writer's rows.
fn check_final(w: &World, store: &Store) {
    for f in 0..w.cfg.frames {
        let total = w.done[f].load(Ordering::SeqCst);
        let frame = match store.frame(&name(f)) {
            Ok(frame) => frame,
            Err(e) => return w.problem(Kind::Error, format!("after the seal, Store::frame: {e:?}"), format!("frame {f}")),
        };
        match frame.len() {
            Ok(n) if n == total => {}
            other => {
                return w.problem(
                    Kind::Wrong,
                    "after the seal, Frame::len is not the writer's".to_owned(),
                    format!("{other:?} of {total}"),
                );
            }
        }
        for n in (0..total).step_by(7) {
            match frame.row(n) {
                Ok(row) if row == expected(f, n) => {}
                other => {
                    return w.problem(
                        Kind::Wrong,
                        "after the seal, Frame::row is not the writer's".to_owned(),
                        format!("row {n}: {other:?}"),
                    );
                }
            }
            if wordy_row(n) && !matches!(store.lookup_word(&unique_word(f, n, 7)), Ok(Some(_))) {
                return w.problem(
                    Kind::Wrong,
                    "after the seal, Store::lookup_word does not find a word".to_owned(),
                    format!("row {n} frame {f}"),
                );
            }
        }
    }
    if let Err(e) = store.verify() {
        w.problem(Kind::Error, format!("after the seal, Store::verify: {e:?}"), String::new());
    }
}

fn follower_thread(w: Arc<World>, t: u64, store: Arc<Store>) {
    let mut rng = Rng(0x9E3779B97F4A7C15 ^ (t + 1).wrapping_mul(0xD1B54A32D192ED03));
    let mut seen = [0u64; MAX_FRAMES];
    let frames: Vec<Arc<Frame>> = (0..w.cfg.frames).map(|f| store.frame(&name(f)).unwrap()).collect();
    while !w.stopped() {
        // before the round: a round that began after the seal has seen it
        let sealed = w.sealed.load(Ordering::SeqCst);
        let f = rng.below(w.cfg.frames as u64) as usize;
        check_frame(&w, &store, &frames[f], f, &mut seen[f], &mut rng);
        if sealed {
            check_final(&w, &store);
            break;
        }
        if rng.below(4) == 0 {
            std::thread::sleep(Duration::from_micros(rng.below(400)));
        }
    }
}

/// One folder: a writer that pushes `cfg.rows` rows and seals, with followers that were opened before it wrote.
fn one_folder(cfg: &Cfg, threads: u64, problems: &mut Vec<String>, calls: &mut u64) {
    let tmp = tempfile::tempdir().unwrap();
    let w = Arc::new(World {
        cfg: cfg.clone(),
        path: tmp.path().join("s"),
        started: Default::default(),
        done: Default::default(),
        stop: AtomicBool::new(false),
        sealed: AtomicBool::new(false),
        problems: Mutex::new(Vec::new()),
        calls: AtomicU64::new(0),
    });
    let opts = cfg.opts();
    let store = Arc::new(Store::create(&w.path, opts.clone()).unwrap());
    let frames: Vec<Arc<Frame>> = (0..cfg.frames).map(|f| store.create_frame(&name(f), schema(f)).unwrap()).collect();
    let mut followers = Vec::new();
    for t in 0..threads {
        // each follower is used by two threads
        let follower = Arc::new(Store::open_read_only(&w.path, opts.clone()).unwrap());
        for copy in 0..2 {
            let (w, follower) = (w.clone(), follower.clone());
            followers.push(std::thread::spawn(move || follower_thread(w, t * 2 + copy, follower)));
        }
    }
    let committing = Arc::new(AtomicBool::new(cfg.commit_thread));
    let commit_thread = cfg.commit_thread.then(|| {
        let (store, committing) = (store.clone(), committing.clone());
        std::thread::spawn(move || {
            while committing.load(Ordering::SeqCst) {
                store.commit_if_due().unwrap();
                std::thread::yield_now();
            }
        })
    });
    let mut rng = Rng(42);
    for _ in 0..cfg.rows {
        if w.stopped() {
            break;
        }
        let f = rng.below(cfg.frames as u64) as usize;
        let n = w.started[f].fetch_add(1, Ordering::SeqCst);
        push(&frames[f], f, n);
        w.done[f].fetch_add(1, Ordering::SeqCst);
        if !cfg.commit_thread {
            store.commit_if_due().unwrap();
        }
    }
    committing.store(false, Ordering::SeqCst);
    if let Some(thread) = commit_thread {
        thread.join().unwrap();
    }
    if !w.stopped() {
        store.seal().unwrap();
        w.sealed.store(true, Ordering::SeqCst);
    }
    for thread in followers {
        thread.join().unwrap();
    }
    *calls += w.calls.load(Ordering::Relaxed);
    problems.extend(w.problems.lock().unwrap().iter().cloned());
}

/// Folders of `cfgs` in turn, until a follower has a problem or the time is over.
fn run(name: &'static str, cfgs: Vec<Cfg>) {
    watchdog(name, 900, move || {
        let millis = env_u64("FOLLOWERS_MILLIS", 4_000);
        let threads = env_u64("FOLLOWERS_THREADS", 2 * std::thread::available_parallelism().map_or(4, |n| n.get() as u64));
        let started = Instant::now();
        let (mut problems, mut calls, mut folders) = (Vec::new(), 0u64, 0usize);
        while started.elapsed() < Duration::from_millis(millis) && problems.is_empty() {
            one_folder(&cfgs[folders % cfgs.len()], threads, &mut problems, &mut calls);
            folders += 1;
        }
        let mut kinds = BTreeMap::new();
        for problem in &problems {
            *kinds.entry(problem.clone()).or_insert(0u64) += 1;
        }
        let elapsed = started.elapsed();
        assert!(
            problems.is_empty(),
            "{name}: followers had problems after {calls} rounds of calls in {folders} folders ({elapsed:?}): {kinds:#?}"
        );
    });
}

/// A call of a follower fails with `Io(NotFound)` although nothing is wrong.
///
/// `Shared::reload_from` and `Shared::advance` (a thread that holds the reload gate) store `Shared::epochs` first and the
/// state of each dataframe after it, one by one. A second thread that reads between the two finds nothing to do in
/// `Shared::refresh`, which looks at `epochs` only (the new epoch is not superseded), and then takes the snapshot of a
/// dataframe whose state is still the old one: buffers of epochs that the writer has committed and deleted. A chunk of
/// them that this store never mapped is gone, `Frame::view` tries again 64 times without waiting for the reload, and
/// when the reloading thread is not scheduled in that time (some hundred microseconds) the call fails. The
/// instrumented run showed, at the failure: `state.committing epoch=Some(122) state.pending epoch=123`, `epochs=(None,
/// Some(123))`, the reload gate held, and a good snapshot some milliseconds later.
#[test]
fn a_call_of_a_follower_does_not_fail_while_another_thread_takes_over_a_commit() {
    let cfg = Cfg { segment_rows: 8, frames: 3, commit_thread: false, rows: 1500, chunk_min: 1 << 20, watch: Kind::Error };
    let with_commit_thread = Cfg { commit_thread: true, chunk_min: 4096, segment_rows: 16, ..cfg.clone() };
    run("a_call_of_a_follower_does_not_fail_while_another_thread_takes_over_a_commit", vec![cfg, with_commit_thread]);
}

/// A call of a follower answers without rows that the writer had pushed (and in part committed) before the call began:
/// `Frame::len` is too small, a count or a search misses rows, for this one call. Three ways lead to it:
///
/// - the half-stored reload of the test above, when every chunk of the old buffers is mapped: the snapshot of the old
///   state succeeds and lacks the rows of the new epoch;
/// - `Shared::reload_from` (and `advance`) opens the buffers of an epoch that the writer superseded and deleted
///   meanwhile: `Epoch::open_frame` gives `None` for a counter file that is gone, the dataframe gets an empty memory
///   buffer, and the reload returns `Ok(true)` on a manifest that is outdated;
/// - `Shared::refresh` looks once: after its reload it follows into the next epoch only if the epoch it reloaded is
///   not superseded yet, and returns when it is (the writer finished that commit during the reload), on an epoch that
///   holds none of the rows pushed since its freeze.
#[test]
fn a_follower_shows_every_row_that_was_pushed_before_its_call() {
    let inline = Cfg { segment_rows: 8, frames: 1, commit_thread: false, rows: 1500, chunk_min: 1 << 20, watch: Kind::Stale };
    let with_commit_thread = Cfg { commit_thread: true, segment_rows: 64, chunk_min: 4096, rows: 3000, ..inline.clone() };
    run("a_follower_shows_every_row_that_was_pushed_before_its_call", vec![inline, with_commit_thread]);
}
