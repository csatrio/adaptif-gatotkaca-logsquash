use super::*;
use crate::gate::tests::block_on;
use crate::schema::{Column, Schema};
use crate::store::{AsyncStore, Frame, PendingMode, Store, StoreOptions};
use crate::types::ColumnType;
use std::time::Instant;

fn options() -> StoreOptions {
    StoreOptions { zstd_level: 3, pending: PendingMode::Mapped, ..StoreOptions::default() }
}

fn schema() -> Schema {
    Schema::new(vec![
        Column::new("producer", ColumnType::U32),
        Column::new("seq", ColumnType::U64),
        Column::new("line", ColumnType::String),
    ])
    .unwrap()
}

fn row(producer: u32, seq: u64) -> Vec<OwnedValue> {
    vec![OwnedValue::U32(producer), OwnedValue::U64(seq), OwnedValue::Str(format!("producer {producer} says line {seq}"))]
}

/// The (producer, seq) of every row of the frame, in row order.
fn stored(frame: &Frame) -> Vec<(u32, u64)> {
    frame
        .rows()
        .map(|row| match row.unwrap()[..] {
            [OwnedValue::U32(producer), OwnedValue::U64(seq), OwnedValue::Str(ref line)] => {
                assert_eq!(*line, format!("producer {producer} says line {seq}"));
                (producer, seq)
            }
            ref other => panic!("unexpected row {other:?}"),
        })
        .collect()
}

/// Checks that `stored` holds the rows `0..rows` of each of `producers` producers, each exactly once and in order.
fn assert_complete_and_ordered(stored: &[(u32, u64)], producers: u32, rows: u64) {
    let mut next = vec![0u64; producers as usize];
    for &(producer, seq) in stored {
        assert_eq!(seq, next[producer as usize], "producer {producer}: a row is missing, repeated or out of order");
        next[producer as usize] += 1;
    }
    assert_eq!(next, vec![rows; producers as usize]);
}

/// Starts one thread per producer; each sends the rows `0..rows` through a sender of its own.
fn produce(writer: &IngestWriter, producers: u32, rows: u64) -> Vec<JoinHandle<()>> {
    (0..producers)
        .map(|producer| {
            let mut sender = writer.sender().unwrap();
            std::thread::spawn(move || (0..rows).for_each(|seq| sender.send(row(producer, seq)).unwrap()))
        })
        .collect()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_types_cross_threads_as_documented() {
    fn send_and_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}
    send_and_sync::<IngestWriter>();
    send::<IngestSender>();
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn rows_arrive_in_send_order_per_sender() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let writer = frame.ingest(IngestOptions::default()).unwrap();
    let (producers, rows) = (4, 3_000);
    produce(&writer, producers, rows).into_iter().for_each(|t| t.join().unwrap());
    assert_eq!(writer.flush().unwrap(), u64::from(producers) * rows);
    assert_complete_and_ordered(&stored(&frame), producers, rows);
    // a sender made after the others are gone, and a push on this thread beside the writer; the ingest thread may
    // hold the lane of the last row for a moment after the flush
    wait_until("nothing holds the lanes of the dropped senders", || writer.shared.lanes().is_empty());
    let mut late = writer.sender().unwrap();
    late.send(row(9, 0)).unwrap();
    assert_eq!(writer.shared.lanes.load().len(), 1, "the lanes of dropped senders are forgotten");
    assert_eq!(writer.flush().unwrap(), u64::from(producers) * rows + 1);
    frame.push_row(&[Value::U32(9), Value::U64(1), Value::Str("producer 9 says line 1")]).unwrap();
    assert_eq!((writer.pushed(), writer.failed()), (u64::from(producers) * rows + 1, 0));
    assert_eq!(writer.close().unwrap(), u64::from(producers) * rows + 1);
    assert_eq!(stored(&frame)[(u64::from(producers) * rows) as usize..], [(9, 0), (9, 1)]);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn eight_senders_lose_no_row() {
    let dir = tempfile::tempdir().unwrap();
    let (producers, rows) = (8, 20_000);
    {
        // small segments, so that several commits run while the rows come in
        let store = Arc::new(Store::create(dir.path(), StoreOptions { segment_rows: 20_000, ..options() }).unwrap());
        let frame = store.create_frame("logs", schema()).unwrap();
        let writer = frame.ingest(IngestOptions::default()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let committer = {
            let (store, stop) = (store.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut commits = 0;
                while !stop.load(Ordering::Relaxed) {
                    commits += u32::from(store.commit_if_due().unwrap().is_some());
                    std::thread::sleep(Duration::from_millis(1));
                }
                commits
            })
        };
        produce(&writer, producers, rows).into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(writer.close().unwrap(), u64::from(producers) * rows);
        stop.store(true, Ordering::Relaxed);
        let commits = committer.join().unwrap();
        assert!(commits > 0, "no commit ran while the rows came in");
        store.commit().unwrap();
    }
    let store = Store::open(dir.path(), options()).unwrap();
    let frame = store.frame("logs").unwrap();
    assert_eq!(frame.len().unwrap(), u64::from(producers) * rows);
    assert_complete_and_ordered(&stored(&frame), producers, rows);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn flush_returns_the_first_error() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let writer = frame.ingest(IngestOptions::default()).unwrap();
    let mut sender = writer.sender().unwrap();
    sender.send(row(0, 0)).unwrap();
    sender.send(vec![OwnedValue::U32(0)]).unwrap();
    sender.send(vec![OwnedValue::Str("not a number".into()), OwnedValue::U64(1), OwnedValue::Null]).unwrap();
    sender.send(row(0, 1)).unwrap();
    assert!(matches!(writer.flush(), Err(Error::ColumnCount { expected: 3, got: 1 })));
    assert_eq!((writer.pushed(), writer.failed()), (2, 2));
    assert_eq!(stored(&frame), [(0, 0), (0, 1)]);
    assert_eq!(writer.flush().unwrap(), 2, "the error is returned once");
    // the next error is the first since that flush, and `close` returns it
    sender.send(Vec::new()).unwrap();
    sender.send(row(0, 2)).unwrap();
    assert!(matches!(writer.close(), Err(Error::ColumnCount { expected: 3, got: 0 })));
    assert_eq!(stored(&frame), [(0, 0), (0, 1), (0, 2)]);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn send_after_seal_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let writer = frame.ingest(IngestOptions::default()).unwrap();
    let mut sender = writer.sender().unwrap();
    // Rows on the way when the seal comes are pushed before it or fail with `ReadOnly`: none is lost unseen.
    let sent = 500;
    (0..sent).for_each(|seq| sender.send(row(0, seq)).unwrap());
    store.seal().unwrap();
    assert!(matches!(sender.send(row(0, sent)), Err(Error::ReadOnly)));
    let flushed = writer.flush();
    let (pushed, failed) = (writer.pushed(), writer.failed());
    assert_eq!(pushed + failed, sent);
    assert_eq!(frame.len().unwrap(), pushed);
    assert_complete_and_ordered(&stored(&frame), 1, pushed);
    match flushed {
        Ok(n) => assert_eq!((n, failed), (sent, 0)),
        Err(error) => assert!(matches!(error, Error::ReadOnly) && failed > 0, "{error:?}"),
    }
    assert!(matches!(frame.ingest(IngestOptions::default()), Err(Error::ReadOnly)), "no writer for a sealed store");
    assert_eq!(writer.close().unwrap(), pushed);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn send_after_close_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    for dropped in [false, true] {
        let before = frame.len().unwrap();
        let writer = frame.ingest(IngestOptions::default()).unwrap();
        let mut sender = writer.sender().unwrap();
        sender.send(row(0, 0)).unwrap();
        if dropped {
            drop(writer);
        } else {
            assert_eq!(writer.close().unwrap(), 1);
        }
        assert!(matches!(sender.send(row(0, 1)), Err(Error::ReadOnly)));
        assert_eq!(frame.len().unwrap(), before + 1, "the row sent before is stored, the one after is not");
        assert_eq!((sender.lane.sent(), sender.lane.done()), (1, 1), "a refused row is not waited for");
    }
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn a_bounded_writer_applies_backpressure_and_still_delivers() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let writer = frame.ingest(IngestOptions { bounded: true }).unwrap();
    let limit = GkTreiberChannelConfig::DEFAULT.slab_nodes as u64;
    let rows = 3 * limit;
    let accepted = Arc::new(AtomicU64::new(0));
    // With the writer token held, the ingest thread stops at its first row.
    let token = frame.hold_writer_token();
    let producer = {
        let (mut sender, accepted) = (writer.sender().unwrap(), accepted.clone());
        std::thread::spawn(move || {
            for seq in 0..rows {
                sender.send(row(0, seq)).unwrap();
                accepted.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    wait_until("the sender is full", || accepted.load(Ordering::Relaxed) >= limit);
    std::thread::sleep(Duration::from_millis(100));
    // the row the thread holds may have freed one place
    let waiting_at = accepted.load(Ordering::Relaxed);
    assert!(waiting_at <= limit + 1, "{waiting_at} rows were accepted, the limit is {limit}");
    assert_eq!(frame.len().unwrap(), 0);
    drop(token);
    producer.join().unwrap();
    assert_eq!(writer.close().unwrap(), rows);
    assert_complete_and_ordered(&stored(&frame), 1, rows);
}

#[test]
#[cfg_attr(miri, ignore = "fills a sender with 4,096 rows: a minute under Miri. `a_send_races_the_close` is the same race in small")]
fn a_close_under_load_pushes_every_accepted_row_and_refuses_the_rest() {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let writable = Arc::new(AtomicBool::new(true));
    // a push that waits until the test lets it go
    let push = move |_: &[Value<'_>]| {
        _ = released.recv();
        Ok(0)
    };
    let writer = start(push, writable, IngestOptions { bounded: true }).unwrap();
    let limit = GkTreiberChannelConfig::DEFAULT.slab_nodes as u64;
    let accepted = Arc::new(AtomicU64::new(0));
    let producer = {
        let (mut sender, accepted) = (writer.sender().unwrap(), accepted.clone());
        std::thread::spawn(move || {
            let mut refused = 0u64;
            for seq in 0..3 * limit {
                match sender.send(row(0, seq)) {
                    Ok(()) => _ = accepted.fetch_add(1, Ordering::Relaxed),
                    Err(Error::ReadOnly) => refused += 1,
                    Err(other) => panic!("{other:?}"),
                }
            }
            refused
        })
    };
    wait_until("the sender is full", || accepted.load(Ordering::Relaxed) >= limit);
    // The close waits for the rows that were accepted; the pushes run once the sender is dropped here.
    drop(release);
    let pushed = writer.close().unwrap();
    let refused = producer.join().unwrap();
    assert_eq!(pushed, accepted.load(Ordering::Relaxed), "every accepted row was pushed");
    assert_eq!(pushed + refused, 3 * limit);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn dropping_the_writer_joins_the_thread() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let references = Arc::strong_count(&frame);
    let writer = frame.ingest(IngestOptions::default()).unwrap();
    let thread = writer.thread.as_ref().unwrap().thread().clone();
    assert_eq!(thread.name(), Some(THREAD_NAME));
    assert_eq!(Arc::strong_count(&frame), references + 1, "the thread holds the dataframe");
    let shared = writer.shared.clone();
    let mut sender = writer.sender().unwrap();
    (0..1_000).for_each(|seq| sender.send(row(0, seq)).unwrap());
    drop(writer);
    // joined: the thread is over (its guard ran and what it owned is dropped), and the rows before the drop are in
    assert!(!shared.alive.load(ORDER));
    assert_eq!(Arc::strong_count(&frame), references);
    assert_eq!(frame.len().unwrap(), 1_000);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn flush_does_not_hang_when_the_store_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::create(dir.path(), options()).unwrap();
    let frame = store.create_frame("logs", schema()).unwrap();
    let writer = frame.ingest(IngestOptions::default()).unwrap();
    let mut sender = writer.sender().unwrap();
    // Rows on the way when the store is dropped are pushed before the drop or fail with `ReadOnly`.
    let sent = 500;
    (0..sent).for_each(|seq| sender.send(row(0, seq)).unwrap());
    drop(store);
    assert!(matches!(sender.send(row(0, sent)), Err(Error::ReadOnly)));
    let flushed = writer.flush();
    let (pushed, failed) = (writer.pushed(), writer.failed());
    assert_eq!(pushed + failed, sent);
    match flushed {
        Ok(n) => assert_eq!((n, failed), (sent, 0)),
        Err(error) => assert!(matches!(error, Error::ReadOnly) && failed > 0, "{error:?}"),
    }
    assert_eq!(writer.flush().unwrap(), pushed);
    assert_eq!(writer.close().unwrap(), pushed);
}

#[test]
fn flush_is_an_error_when_the_thread_is_gone() {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let push = move |_: &[Value<'_>]| {
        _ = released.recv();
        Ok(0)
    };
    let writer = start(push, Arc::new(AtomicBool::new(true)), IngestOptions::default()).unwrap();
    let mut sender = writer.sender().unwrap();
    sender.send(row(0, 0)).unwrap();
    // what a thread that ended with a row unpushed leaves behind
    writer.shared.alive.store(false, ORDER);
    assert!(matches!(writer.flush(), Err(Error::Corrupt(STOPPED))));
    drop(release);
    wait_until("the row is through", || sender.lane.done() == 1);
    assert_eq!(writer.flush().unwrap(), 1, "a thread that ended after its last row left nothing to wait for");
    assert_eq!(writer.close().unwrap(), 1);
}

#[test]
fn a_panic_in_a_push_is_an_error_and_the_thread_goes_on() {
    let push = |row: &[Value<'_>]| {
        assert!(row[1] != Value::U64(1), "row 1 panics (expected in this test)");
        Ok(0)
    };
    let writer = start(push, Arc::new(AtomicBool::new(true)), IngestOptions::default()).unwrap();
    let mut sender = writer.sender().unwrap();
    (0..3).for_each(|seq| sender.send(row(0, seq)).unwrap());
    assert!(matches!(writer.flush(), Err(Error::Corrupt(PANICKED))));
    assert_eq!((writer.pushed(), writer.failed()), (2, 1));
    assert!(writer.shared.alive.load(ORDER));
    assert_eq!(writer.close().unwrap(), 2);
}

#[test]
#[cfg_attr(miri, ignore = "a store on real files, mapped: Miri runs neither")]
fn an_async_frame_feeds_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let (len, rows) = block_on(async {
        let store = AsyncStore::create(crate::fs::tests::TestPool::new(2), dir.path(), options()).await.unwrap();
        let frame = store.create_frame("logs", schema()).await.unwrap();
        let writer = frame.ingest(IngestOptions::default()).unwrap();
        let mut sender = writer.sender().unwrap();
        (0..100).for_each(|seq| sender.send(row(0, seq)).unwrap());
        assert_eq!(writer.close().unwrap(), 100);
        assert!(matches!(sender.send(row(0, 100)), Err(Error::ReadOnly)));
        store.commit().await.unwrap();
        let mut rows = Vec::new();
        for n in 0..100 {
            rows.push(frame.row(n).await.unwrap());
        }
        (frame.len().await.unwrap(), rows)
    })
    .0;
    assert_eq!(len, 100);
    assert_eq!(rows, (0..100).map(|seq| row(0, seq)).collect::<Vec<_>>());
}

// -----------------------------------------------------------------------------------------------------------------
// The writer without a store: its pushes are recorded. One race per test, sized for Miri and run in full
// natively. A writer and each of its senders take Miri a second or two to make (the channel allocates 4,096 places
// per sender), so most races are run once or twice there: `just miri` tries several schedules (seeds) of each.

const fn sized(native: u64, miri: u64) -> u64 {
    if cfg!(miri) { miri } else { native }
}

/// The producer of a row that makes the push wait until the test lets it go.
const PLUG: u32 = u32::MAX;

type Recorded = Arc<std::sync::Mutex<Vec<(u32, u64)>>>;

/// A writer that records the (producer, seq) of every row it pushes, in push order. A row of producer [`PLUG`]
/// holds the ingest thread until the returned sender is used or dropped.
fn recording(options: IngestOptions) -> (IngestWriter, Recorded, std::sync::mpsc::Sender<()>) {
    let recorded = Recorded::default();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let push = {
        let recorded = recorded.clone();
        move |row: &[Value<'_>]| {
            let [Value::U32(producer), Value::U64(seq), _] = *row else {
                return Err(Error::ColumnCount { expected: 3, got: row.len() });
            };
            if producer == PLUG {
                _ = released.recv();
            }
            let mut recorded = recorded.lock().unwrap();
            recorded.push((producer, seq));
            Ok(recorded.len() as u64 - 1)
        }
    };
    (start(push, Arc::new(AtomicBool::new(true)), options).unwrap(), recorded, release)
}

/// Sends the rows `0..` of `producer` until one is refused; returns how many were accepted. Every row after a
/// refused one must be refused too.
fn send_until_refused(mut sender: IngestSender, producer: u32, most: u64) -> u64 {
    let mut accepted = 0;
    for seq in 0..most {
        match sender.send(row(producer, seq)) {
            Ok(()) => accepted += 1,
            Err(Error::ReadOnly) => {
                assert!(matches!(sender.send(row(producer, seq)), Err(Error::ReadOnly)), "a refused sender took a row");
                break;
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    // a refused row is not counted, so nobody waits for it
    assert_eq!(sender.lane.sent(), accepted);
    accepted
}

/// The rows of `producer` among the recorded ones, which must be `0..n` in order; returns `n`.
fn recorded_of(recorded: &Recorded, producer: u32) -> u64 {
    let rows: Vec<u64> = recorded.lock().unwrap().iter().filter(|(p, _)| *p == producer).map(|(_, seq)| *seq).collect();
    assert!(rows.iter().copied().eq(0..rows.len() as u64), "producer {producer}: {rows:?}");
    rows.len() as u64
}

#[test]
fn a_send_races_the_close() {
    // No row is accepted and then dropped, and no refused row is pushed.
    for _ in 0..sized(300, 2) {
        let (writer, recorded, _release) = recording(IngestOptions::default());
        let sender = writer.sender().unwrap();
        let producer = std::thread::spawn(move || send_until_refused(sender, 0, sized(200, 6)));
        let pushed = writer.close().unwrap();
        let accepted = producer.join().unwrap();
        assert_eq!((pushed, recorded_of(&recorded, 0)), (accepted, accepted), "accepted rows and pushed rows differ");
    }
}

#[test]
fn two_senders_race_the_close() {
    for _ in 0..sized(200, 2) {
        let (writer, recorded, _release) = recording(IngestOptions::default());
        let producers: Vec<_> = (0..2)
            .map(|producer| {
                let sender = writer.sender().unwrap();
                std::thread::spawn(move || send_until_refused(sender, producer, sized(200, 5)))
            })
            .collect();
        std::thread::yield_now();
        writer.close().unwrap();
        for (producer, thread) in producers.into_iter().enumerate() {
            assert_eq!(recorded_of(&recorded, producer as u32), thread.join().unwrap(), "producer {producer}");
        }
    }
}

#[test]
fn a_send_races_the_drop_of_the_writer() {
    // the drop closes as `close` does: it waits for the rows it accepted and joins the thread
    for _ in 0..sized(300, 2) {
        let (writer, recorded, _release) = recording(IngestOptions::default());
        let shared = writer.shared.clone();
        let sender = writer.sender().unwrap();
        let producer = std::thread::spawn(move || send_until_refused(sender, 0, sized(200, 6)));
        drop(writer);
        assert!(!shared.alive.load(ORDER), "the drop joined the thread");
        let pushed_at_drop = recorded_of(&recorded, 0);
        let accepted = producer.join().unwrap();
        assert_eq!((pushed_at_drop, shared.pushed.load(ORDER)), (accepted, accepted));
    }
}

#[test]
fn a_close_follows_a_flush_and_the_drop_follows_the_close() {
    let (writer, recorded, _release) = recording(IngestOptions::default());
    let mut sender = writer.sender().unwrap();
    (0..5).for_each(|seq| sender.send(row(0, seq)).unwrap());
    assert_eq!(writer.flush().unwrap(), 5);
    sender.send(row(0, 5)).unwrap();
    // `close` stops the thread and the drop inside it finds the writer closed
    assert_eq!(writer.close().unwrap(), 6);
    assert!(matches!(sender.send(row(0, 6)), Err(Error::ReadOnly)));
    assert_eq!(recorded_of(&recorded, 0), 6);
}

#[test]
fn a_flush_covers_the_rows_sent_before_it_while_another_sender_goes_on() {
    // The flush condition is per sender. The ingest thread is held at a first row, one sender sends, the flush
    // begins, and then other senders (made before and after that one) send rows that the flush did not note.
    for _ in 0..sized(100, 1) {
        let (writer, recorded, release) = recording(IngestOptions::default());
        let (mut before, mut plug) = (writer.sender().unwrap(), writer.sender().unwrap());
        let (mut noted, mut after) = (writer.sender().unwrap(), writer.sender().unwrap());
        plug.send(row(PLUG, 0)).unwrap();
        (0..3).for_each(|seq| noted.send(row(1, seq)).unwrap());
        std::thread::scope(|scope| {
            let flush = scope.spawn(|| {
                let pushed = writer.flush().unwrap();
                // every row sent before the flush is pushed when it returns
                assert_eq!(recorded_of(&recorded, 1), 3, "the flush returned before the rows it was asked for");
                pushed
            });
            // let the flush note the counters (if it has not, the scenario still holds and only tests less)
            std::thread::sleep(Duration::from_millis(if cfg!(miri) { 50 } else { 5 }));
            (0..4).for_each(|seq| before.send(row(0, seq)).unwrap());
            (0..4).for_each(|seq| after.send(row(2, seq)).unwrap());
            drop(release);
            assert!(flush.join().unwrap() >= 4);
        });
        assert_eq!(writer.close().unwrap(), 12);
        assert_eq!((recorded_of(&recorded, 0), recorded_of(&recorded, 2)), (4, 4));
    }
}

#[test]
fn a_flush_races_the_sends_of_another_thread() {
    // rows whose send returned before the flush began are pushed when the flush returns
    for _ in 0..sized(200, 1) {
        let (writer, recorded, _release) = recording(IngestOptions::default());
        let returned = Arc::new(AtomicU64::new(0));
        let producer = {
            let (mut sender, returned) = (writer.sender().unwrap(), returned.clone());
            std::thread::spawn(move || {
                for seq in 0..sized(300, 10) {
                    sender.send(row(0, seq)).unwrap();
                    returned.store(seq + 1, ORDER);
                }
            })
        };
        for _ in 0..3 {
            let before = returned.load(ORDER);
            let pushed = writer.flush().unwrap();
            assert!(pushed >= before && recorded_of(&recorded, 0) >= before, "{before} rows were sent before the flush");
        }
        producer.join().unwrap();
        assert_eq!(writer.close().unwrap(), sized(300, 10));
    }
}

#[test]
fn a_sender_is_dropped_while_a_flush_waits_for_its_rows() {
    // the lane of a dropped sender lives as long as its rows are on the way
    for _ in 0..sized(200, 1) {
        let (writer, recorded, release) = recording(IngestOptions::default());
        let mut sender = writer.sender().unwrap();
        sender.send(row(PLUG, 0)).unwrap();
        (0..3).for_each(|seq| sender.send(row(0, seq)).unwrap());
        let dropper = std::thread::spawn(move || {
            drop(sender);
            drop(release);
        });
        assert_eq!(writer.flush().unwrap(), 4);
        assert_eq!(recorded_of(&recorded, 0), 3);
        dropper.join().unwrap();
        // The lane is forgotten when the next sender is made, once nothing holds it: the ingest thread lets go of
        // the lane of a row just after it told the flush that the row is through.
        wait_until("the lane of the dropped sender is forgotten", || {
            let _next = writer.sender().unwrap();
            writer.shared.lanes.load().len() == 1
        });
        assert_eq!(writer.close().unwrap(), 4);
    }
}

#[test]
fn senders_made_at_once_are_all_known_to_a_flush() {
    // the list of lanes is replaced with `rcu`: a sender lost from it would not be waited for
    for _ in 0..sized(200, 1) {
        let (writer, recorded, release) = recording(IngestOptions::default());
        let mut plug = writer.sender().unwrap();
        plug.send(row(PLUG, 0)).unwrap();
        let senders: Vec<IngestSender> = std::thread::scope(|scope| {
            let makers: Vec<_> = (0..3u32)
                .map(|producer| {
                    let writer = &writer;
                    scope.spawn(move || {
                        let mut sender = writer.sender().unwrap();
                        sender.send(row(producer, 0)).unwrap();
                        sender
                    })
                })
                .collect();
            makers.into_iter().map(|maker| maker.join().unwrap()).collect()
        });
        assert_eq!(writer.shared.lanes.load().len(), 4);
        let releaser = std::thread::spawn(move || drop(release));
        // held at the first row: the flush has to wait for every sender
        assert_eq!(writer.flush().unwrap(), 4);
        assert_eq!((0..3).map(|producer| recorded_of(&recorded, producer)).sum::<u64>(), 3);
        releaser.join().unwrap();
        drop(senders);
    }
}

#[test]
fn two_flushes_at_once_return_one_error_once() {
    for _ in 0..sized(200, 1) {
        let (writer, _recorded, _release) = recording(IngestOptions::default());
        let mut sender = writer.sender().unwrap();
        sender.send(row(0, 0)).unwrap();
        sender.send(vec![OwnedValue::U32(0)]).unwrap();
        sender.send(Vec::new()).unwrap();
        let results: Vec<Result<u64>> = std::thread::scope(|scope| {
            let flushes: Vec<_> = (0..2).map(|_| scope.spawn(|| writer.flush())).collect();
            flushes.into_iter().map(|flush| flush.join().unwrap()).collect()
        });
        let errors: Vec<_> = results.iter().filter_map(|result| result.as_ref().err()).collect();
        assert!(matches!(errors[..], [Error::ColumnCount { expected: 3, got: 1 }]), "{results:?}");
        assert!(results.iter().any(|result| matches!(result, Ok(1))));
        assert_eq!((writer.pushed(), writer.failed()), (1, 2));
        assert_eq!(writer.close().unwrap(), 1);
    }
}
