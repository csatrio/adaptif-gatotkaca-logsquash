//! Rows pushed by a thread of the library: [`IngestWriter`], fed by any number of [`IngestSender`]s.
//!
//! [`Frame::push_row`](crate::Frame::push_row) runs on the caller's thread and takes the writer token of the store, so
//! producers wait for each other. An ingest writer moves that wait off the producers: each producing thread hands
//! owned rows to a channel (one compare-and-swap, no lock) and one thread, named `logsquash-ingest`, pushes them. That
//! thread calls the same `push_row` a caller would, so the two ways of writing cannot differ in what they store. It
//! starts only when [`Frame::ingest`](crate::Frame::ingest) is called, and it never commits: commits stay the
//! caller's ([`Store::commit_if_due`](crate::Store::commit_if_due)).
//!
//! # How it works
//!
//! - The channel is a `GkTreiberChannel` with one receiver (the ingest thread) and one channel sender per
//!   [`IngestSender`]. Its order is first in, first out per sender and unspecified between senders.
//! - Every sender has a *lane*: two counters, rows `sent` and rows `done` (pushed or failed). A sender adds to `sent`
//!   before it hands a row to the channel; only the ingest thread adds to `done`, after the row. Because a sender's
//!   rows arrive in order, `done >= n` says that the first `n` rows of that sender are through. A flush notes `sent`
//!   of every lane and waits until each `done` has reached it. One pair of counters for all senders would not do: rows
//!   of another sender, sent later, could be counted for rows that are still in the channel.
//! - A row that cannot be handed over (the writer is closed, the thread is gone) is taken off `sent` again by its
//!   sender, so `sent` is not ahead for ever; a waiting flush therefore waits for the smaller of the `sent` it noted
//!   and the `sent` of now. Such a row is never added to `done`: it would be counted for a row that is still in the
//!   channel. A sender is refused for good, so it takes a row back at most once.
//! - Closing sets a flag and then waits as a flush does. A sender adds to `sent` and then reads the flag (both
//!   sequentially consistent): either the close sees the row in `sent` and waits for it, or the sender sees the flag
//!   and refuses the row. No row is accepted and then dropped. The thread is then stopped by a message and joined.
//!
//! # Locks
//!
//! This module has none: counters, the channel, a lock-free cell for the first error and `thread::park`. The ingest
//! thread takes only what `push_row` takes, in its order: the writer token of the store, then the writer of the words.
//! A flush or a close waits for the counters while it holds nothing, so it cannot be part of a deadlock; a commit or a
//! seal on another thread holds the token only for the moment it takes the pending rows over.
//!
//! # Checks
//!
//! The close handshake and the flush condition (`Lane`, `Flush`) are modelled with loom and the module is run under Miri
//! from `logsquash-tests` (`just loom`, `just miri`); run both when this file changes.

use crate::error::{Error, Result};
use crate::snapshot::{Snapshot, SnapshotOption};
use crate::types::{OwnedValue, Value};
use adaptif_gatotkaca_utils::{GkReceiver, GkSender, GkTreiberChannel, GkTreiberChannelConfig, GkTreiberChannelError, GkTrySendError};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

/// The atomics of the lanes, named in one place.
mod model {
    pub(super) use std::sync::atomic::{AtomicBool, AtomicU64};
}

use lane::{Flush, Lane};

/// The name of the ingest thread.
const THREAD_NAME: &str = "logsquash-ingest";
const STOPPED: &str = "the ingest thread stopped";
const PANICKED: &str = "a row panicked in the ingest thread";
/// How often a waiting flush gives its time slice away before it sleeps between looks.
const WAIT_YIELDS: u32 = 64;
const WAIT_SLEEP: Duration = Duration::from_millis(1);

// Every counter and flag below is read and written sequentially consistent. One pair needs it (a store, then a load of
// the other variable, on both sides): `Lane::sent` with `Shared::closed`. The rest follow so that there is one rule; a
// row costs microseconds in `push_row`, the difference cannot be measured.
const ORDER: Ordering = Ordering::SeqCst;

/// Options of an [`IngestWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IngestOptions {
    /// `false` (the default): a sender never waits; rows that the ingest thread has not pushed yet take memory.
    /// `true`: a sender holds at most 4,096 rows that are not pushed yet, and [`IngestSender::send`] waits for room
    /// when it has that many (backpressure). The limit is per sender.
    pub bounded: bool,
}

/// What goes through the channel.
enum Message {
    Row {
        lane: Arc<Lane>,
        values: Vec<OwnedValue>,
    },
    /// Sent by the close, after every accepted row is through: the thread ends.
    Stop,
}

/// The counters of a sender and what is done with them: the two halves of the close handshake and the condition of a
/// flush. In a module of its own, so that its fields are reached only through it.
mod lane {
    use super::{Arc, ORDER, model};

    /// The progress of one sender's rows. A row in the channel holds a reference, so a lane lives until its sender is
    /// dropped and its last row is through.
    #[derive(Default)]
    pub struct Lane {
        /// Rows the sender handed to the channel, and for a moment the one it is about to hand over or to refuse.
        /// Changed by the sender only: added to before the row goes to the channel, taken off again if the row is
        /// refused.
        sent: model::AtomicU64,
        /// Rows that are through: pushed or failed. Added to by the ingest thread only, in the order of the sender.
        done: model::AtomicU64,
    }

    impl Lane {
        /// The sender's half of the close handshake: counts a row as sent and then reads the flag of the close.
        /// Returns whether the row may go to the channel; a row that may not, or that the channel refuses, is taken
        /// off again with [`Lane::take_back`].
        ///
        /// `sent` first, then the flag: a close sets the flag first and then reads `sent` ([`Flush::close`]). One of
        /// the two sees the other.
        pub fn offer(&self, closed: &model::AtomicBool) -> bool {
            self.sent.fetch_add(1, ORDER);
            !closed.load(ORDER)
        }

        /// The sender: the row it offered goes nowhere. Without this a flush would wait for it.
        pub fn take_back(&self) {
            self.sent.fetch_sub(1, ORDER);
        }

        /// The ingest thread: the next row of this sender is through (pushed or failed).
        pub fn finish(&self) {
            self.done.fetch_add(1, ORDER);
        }

        pub fn sent(&self) -> u64 {
            self.sent.load(ORDER)
        }

        pub fn done(&self) -> u64 {
            self.done.load(ORDER)
        }

        /// Whether a row among the first `target` of this sender is still on the way. The smaller of `target` and the
        /// `sent` of now counts: a row counted in `target` may have been refused and taken off `sent` since.
        fn behind(&self, target: u64) -> bool {
            self.done.load(ORDER) < target.min(self.sent.load(ORDER))
        }
    }

    /// What a flush waits for: the lanes with the `sent` each had when the flush began.
    pub struct Flush {
        waiting: Vec<(Arc<Lane>, u64)>,
    }

    impl Flush {
        /// Notes `sent` of every lane: the rows a flush waits for.
        pub fn note(lanes: Vec<Arc<Lane>>) -> Self {
            let waiting = lanes
                .into_iter()
                .map(|lane| {
                    let target = lane.sent.load(ORDER);
                    (lane, target)
                })
                .collect();
            Self { waiting }
        }

        /// The close's half of the close handshake: sets the flag, from which every sender refuses rows, and then
        /// notes `sent` of every lane (see [`Lane::offer`]). A sender that added to its `sent` before the flag was
        /// stored is waited for.
        pub fn close(closed: &model::AtomicBool, lanes: Vec<Arc<Lane>>) -> Self {
            closed.store(true, ORDER);
            Self::note(lanes)
        }

        /// Whether every noted row is through. Each lane is looked at by itself: the rows of one sender arrive in
        /// order, so its `done` says how many of its first rows are through, while a sum over the lanes would count a
        /// later row of another sender for a row that is still in the channel.
        pub fn is_through(&mut self) -> bool {
            self.waiting.retain(|(lane, target)| lane.behind(*target));
            self.waiting.is_empty()
        }
    }
}

/// What the writer, its senders and its thread share.
struct Shared {
    /// The `writable` flag of the store: false once the store is sealed or dropped.
    writable: Arc<AtomicBool>,
    /// Set by the close, before it waits for the rows that were accepted.
    closed: model::AtomicBool,
    /// Cleared when the ingest thread ends, however it ends.
    alive: AtomicBool,
    /// [`IngestOptions::bounded`]: a full channel is a wait, not out of memory.
    bounded: bool,
    pushed: AtomicU64,
    failed: AtomicU64,
    /// The first error since the last flush. Only the ingest thread fills it, and only when it is empty; a flush
    /// empties it.
    first_error: SnapshotOption<Error>,
    /// The lanes of the senders, for a flush. Replaced with `rcu` (several threads may ask for a sender at once); a
    /// lane that is gone is dropped from the list when the next sender is made.
    lanes: Snapshot<Vec<Weak<Lane>>>,
}

impl Shared {
    /// The lanes of the living senders and of the rows on the way. A lane that is gone has neither.
    fn lanes(&self) -> Vec<Arc<Lane>> {
        self.lanes.load().iter().filter_map(Weak::upgrade).collect()
    }

    /// Waits until every row that `flush` noted is through. Fails if the ingest thread ended before that.
    fn wait(&self, mut flush: Flush) -> Result<()> {
        for round in 0u32.. {
            // read before the counters: a thread that ended after its last row must not look like one that left rows
            let alive = self.alive.load(ORDER);
            if flush.is_through() {
                break;
            }
            if !alive {
                return Err(Error::Corrupt(STOPPED));
            }
            if round < WAIT_YIELDS {
                std::thread::yield_now();
            } else {
                // nobody unparks this thread: it is a sleep that an unrelated unpark may cut short, which is harmless
                std::thread::park_timeout(WAIT_SLEEP);
            }
        }
        Ok(())
    }

    /// Takes the first error since the last flush.
    fn take_error(&self) -> Option<Error> {
        let mut error = self.first_error.take()?;
        loop {
            // The ingest thread may hold a reference for the moment it looks whether the cell is empty.
            match Arc::try_unwrap(error) {
                Ok(error) => return Some(error),
                Err(shared) => error = shared,
            }
            std::thread::yield_now();
        }
    }

    /// Rows pushed, or the first error since the last flush.
    fn outcome(&self) -> Result<u64> {
        match self.take_error() {
            Some(error) => Err(error),
            None => Ok(self.pushed.load(ORDER)),
        }
    }

    fn record(&self, error: Error) {
        self.failed.fetch_add(1, ORDER);
        if !self.first_error.is_some() {
            self.first_error.store(error);
        }
    }
}

/// Clears `Shared::alive` when the ingest thread ends, also by a panic outside a row.
struct Alive(Arc<Shared>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.alive.store(false, ORDER);
    }
}

fn channel_error(error: GkTreiberChannelError) -> Error {
    if error == GkTreiberChannelError::OUT_OF_MEMORY {
        Error::Io(std::io::ErrorKind::OutOfMemory.into())
    } else {
        // the receiver is gone, which only happens when the thread ended
        Error::Corrupt(STOPPED)
    }
}

/// The body of the ingest thread. `_keep` is a sender that is never used: without one, a writer whose senders are all
/// dropped would see the channel as disconnected, and it may hand out senders later.
fn run(mut push: impl FnMut(&[Value<'_>]) -> Result<u64>, mut rows: GkReceiver<Message>, _keep: GkSender<Message>, shared: Arc<Shared>) {
    let _alive = Alive(shared.clone());
    // Any error of the channel ends the thread as `Stop` does; with `_keep` alive there is none to expect.
    while let Ok(Message::Row { lane, values }) = rows.recv() {
        // A panic must not end the thread without a trace: the rows behind it would never be counted and a flush
        // would wait for them. What the closure touches is the store, which poisons its own lock in a panic and
        // answers with an error from then on, so nothing half-changed is used here afterwards.
        let pushed = catch_unwind(AssertUnwindSafe(|| {
            let row: Vec<Value<'_>> = values.iter().map(OwnedValue::as_value).collect();
            push(&row)
        }));
        match pushed {
            Ok(Ok(_)) => _ = shared.pushed.fetch_add(1, ORDER),
            Ok(Err(error)) => shared.record(error),
            Err(_) => shared.record(Error::Corrupt(PANICKED)),
        }
        // last: a flush that sees this sees the counters and the error of the row
        lane.finish();
    }
}

/// Starts an ingest thread that pushes with `push`. `writable` is the flag of the store.
pub(crate) fn start(
    push: impl FnMut(&[Value<'_>]) -> Result<u64> + Send + 'static,
    writable: Arc<AtomicBool>,
    options: IngestOptions,
) -> Result<IngestWriter> {
    if !writable.load(Ordering::Acquire) {
        return Err(Error::ReadOnly);
    }
    let channel =
        GkTreiberChannel::<Message>::with_config(GkTreiberChannelConfig::DEFAULT.with_bounded(options.bounded)).map_err(channel_error)?;
    let rows = channel.receiver().map_err(channel_error)?;
    let keep = channel.sender().map_err(channel_error)?;
    let shared = Arc::new(Shared {
        writable,
        closed: model::AtomicBool::new(false),
        alive: AtomicBool::new(true),
        bounded: options.bounded,
        pushed: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        first_error: SnapshotOption::empty(),
        lanes: Snapshot::new(Vec::new()),
    });
    let thread = {
        let shared = shared.clone();
        std::thread::Builder::new().name(THREAD_NAME.to_owned()).spawn(move || run(push, rows, keep, shared))?
    };
    Ok(IngestWriter { channel, shared, thread: Some(thread) })
}

/// Pushes the rows of any number of producing threads into one dataframe, on a thread of its own (named
/// `logsquash-ingest`). Made by [`Frame::ingest`](crate::Frame::ingest) or
/// [`AsyncFrame::ingest`](crate::AsyncFrame::ingest); the thread starts there and ends with [`close`](Self::close) or
/// when the writer is dropped.
///
/// Each producing thread takes an [`IngestSender`] with [`sender`](Self::sender) and sends owned rows; `send` does not
/// wait for the row to be stored. The rows of one sender are stored in the order they were sent; rows of different
/// senders interleave. A row that cannot be stored (wrong column count, wrong type, a full dictionary, a sealed store)
/// is counted ([`failed`](Self::failed)) and dropped, and the first such error is returned by the next
/// [`flush`](Self::flush) or [`close`](Self::close).
///
/// **The writer does not commit.** Keep calling [`Store::commit_if_due`](crate::Store::commit_if_due) (best from a
/// thread of its own) and [`Store::commit`](crate::Store::commit), as with
/// [`Frame::push_row`](crate::Frame::push_row). `push_row` on the caller's thread keeps working beside a writer, and a
/// dataframe may have more than one writer; each has its own thread.
///
/// Dropping the writer closes it and joins the thread, but has nowhere to return an error: call `flush` or `close` to
/// learn of rows that failed.
///
/// ```rust,ignore
/// use adaptif_gatotkaca_logsquash::{Column, ColumnType, Error, IngestOptions, OwnedValue, Schema, Store, StoreOptions};
///
/// # fn main() -> Result<(), Error> {
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("2026-11-21");
/// let store = Store::create(path, StoreOptions::default())?;
/// let schema = Schema::new(vec![Column::new("ts", ColumnType::TimestampMs), Column::new("line", ColumnType::String)])?;
/// let logs = store.create_frame("logs", schema)?;
///
/// let writer = logs.ingest(IngestOptions::default())?;
/// let mut producers = Vec::new();
/// for producer in 0..2 {
///     let mut sender = writer.sender()?; // one per producing thread
///     producers.push(std::thread::spawn(move || {
///         for n in 0..100 {
///             sender.send(vec![OwnedValue::TimestampMs(n), OwnedValue::Str(format!("producer {producer} line {n}"))])?;
///         }
///         Ok::<(), Error>(())
///     }));
/// }
/// store.commit_if_due()?; // commits stay yours: call this regularly while rows come in
/// for producer in producers {
///     producer.join().unwrap()?;
/// }
/// assert_eq!(writer.close()?, 200); // every row is pushed; an error of a row would be returned here
/// store.commit()?;
/// assert_eq!(logs.len()?, 200);
/// # Ok(())
/// # }
/// ```
pub struct IngestWriter {
    /// Makes the senders. Holding it does not keep the channel connected; the thread's own sender does.
    channel: GkTreiberChannel<Message>,
    shared: Arc<Shared>,
    /// `None` once the writer is closed.
    thread: Option<JoinHandle<()>>,
}

impl IngestWriter {
    /// A sender for one producing thread. It can be moved to that thread but not shared: make one per thread. A sender
    /// keeps its memory for rows on the way (about 200 KiB to start with) until it is dropped.
    pub fn sender(&self) -> Result<IngestSender> {
        let rows = self.channel.sender().map_err(channel_error)?;
        let lane = Arc::new(Lane::default());
        let registered = Arc::downgrade(&lane);
        self.shared.lanes.rcu(|lanes| {
            let mut lanes: Vec<_> = lanes.iter().filter(|lane| lane.strong_count() > 0).cloned().collect();
            lanes.push(registered.clone());
            Arc::new(lanes)
        });
        Ok(IngestSender { rows, lane, shared: self.shared.clone(), refused: false })
    }

    /// Waits until every row that was sent before this call has been pushed or has failed, and returns the number of
    /// rows pushed since the writer was made. If a row failed since the last flush, the first such error is returned
    /// instead, once: the next flush starts anew. Rows sent while it waits may or may not be included.
    ///
    /// It blocks the calling thread (it sleeps between looks at the counters and holds no lock); in asynchronous code
    /// call it where blocking is allowed. It does not wait for ever: if the ingest thread is gone it fails with
    /// [`Error::Corrupt`]. The rows are pending, not committed: see [`Store::commit`](crate::Store::commit).
    pub fn flush(&self) -> Result<u64> {
        self.shared.wait(Flush::note(self.shared.lanes()))?;
        self.shared.outcome()
    }

    /// Flushes, stops the thread and joins it. Returns what [`flush`](Self::flush) returns. From the moment this is
    /// called every [`IngestSender::send`] fails with [`Error::ReadOnly`]; a send that started before is stored first.
    pub fn close(mut self) -> Result<u64> {
        self.stop()
    }

    /// Rows pushed since the writer was made.
    pub fn pushed(&self) -> u64 {
        self.shared.pushed.load(ORDER)
    }

    /// Rows that failed since the writer was made: each was dropped. Rows refused by [`IngestSender::send`] are not
    /// counted, their error went to the caller.
    pub fn failed(&self) -> u64 {
        self.shared.failed.load(ORDER)
    }

    fn stop(&mut self) -> Result<u64> {
        let Some(thread) = self.thread.take() else {
            // closed already: `close` ran and this is the drop
            return Ok(self.shared.pushed.load(ORDER));
        };
        // From here a sender refuses rows. One that added to its `sent` before the flag was stored is waited for (see
        // the module documentation).
        let waited = self.shared.wait(Flush::close(&self.shared.closed, self.shared.lanes()));
        // Every accepted row is through (or the thread is gone): wake the thread with the message that ends it.
        match self.channel.sender() {
            // an error here means the receiver is gone, so the thread is ending by itself
            Ok(mut stop) => _ = stop.send(Message::Stop),
            Err(error) if error == GkTreiberChannelError::OUT_OF_MEMORY => {
                // No memory for the sender that would wake the thread. It stays parked, holding the dataframe, for the
                // life of the process; joining it would hang instead.
                return Err(channel_error(error));
            }
            Err(_) => {}
        }
        // The thread drops the receiver as it ends, which makes the channel refuse rows and wakes a bounded sender
        // that waits for room.
        let joined = thread.join();
        waited?;
        if joined.is_err() {
            return Err(Error::Corrupt(STOPPED));
        }
        self.shared.outcome()
    }
}

impl Drop for IngestWriter {
    /// Closes the writer and joins the thread. The error of a failed row is lost here (documented on the type).
    fn drop(&mut self) {
        _ = self.stop();
    }
}

impl std::fmt::Debug for IngestWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestWriter")
            .field("pushed", &self.pushed())
            .field("failed", &self.failed())
            .field("closed", &self.thread.is_none())
            .finish()
    }
}

/// The producing end of an [`IngestWriter`], for one thread. Made by [`IngestWriter::sender`]. It is `Send` and not
/// `Sync`. Dropping it loses nothing: its rows on the way are still pushed.
pub struct IngestSender {
    rows: GkSender<Message>,
    lane: Arc<Lane>,
    shared: Arc<Shared>,
    /// The writer was closed or its thread is gone: neither comes back, and no later row touches the lane.
    refused: bool,
}

impl IngestSender {
    /// Hands a row to the ingest thread: one value per column, in column order, as for
    /// [`Frame::push_row`](crate::Frame::push_row). It returns before the row is stored, so an error of the row itself
    /// (wrong column count or type, a full dictionary) is not returned here but by [`IngestWriter::flush`].
    ///
    /// **A row is not crash-safe until the ingest thread has pushed it**: rows on the way are in the memory of the
    /// process and are lost if it ends. [`IngestWriter::flush`] returns when they are pushed.
    ///
    /// With [`IngestOptions::bounded`] it waits while this sender has 4,096 rows on the way; otherwise it never waits.
    /// Fails with [`Error::ReadOnly`] if the writer was closed or dropped or the store was sealed or dropped: the row
    /// is dropped and not counted as failed. A wait for room ends with that error too when the writer is closed.
    /// Without `bounded`, fails with [`Error::Io`] of kind [`std::io::ErrorKind::OutOfMemory`] when the memory for rows
    /// on the way cannot grow: the row is dropped, and a later row may go through.
    pub fn send(&mut self, row: Vec<OwnedValue>) -> Result<()> {
        if self.refused || !self.shared.writable.load(Ordering::Acquire) {
            return Err(Error::ReadOnly);
        }
        // The handshake with a close is in `Lane::offer`.
        if !self.lane.offer(&self.shared.closed) {
            return Err(self.refuse());
        }
        let message = Message::Row { lane: self.lane.clone(), values: row };
        // An unbounded channel is full only when it cannot allocate: `send` would wait for memory forever.
        let sent = if self.shared.bounded {
            self.rows.send(message).map_err(|_| Error::ReadOnly)
        } else {
            self.rows.try_send(message).map_err(|e| match e {
                GkTrySendError::Closed(_) => Error::ReadOnly,
                GkTrySendError::Full(_) => Error::Io(std::io::ErrorKind::OutOfMemory.into()),
            })
        };
        match sent {
            Ok(()) => Ok(()),
            Err(Error::ReadOnly) => Err(self.refuse()),
            Err(e) => {
                // the row goes nowhere: take it off `sent`, or a flush would wait for it
                self.lane.take_back();
                Err(e)
            }
        }
    }

    /// The row goes nowhere, and no later one will (the channel hands it back when the thread is gone): takes it off
    /// `sent`, or a flush would wait for it.
    fn refuse(&mut self) -> Error {
        self.lane.take_back();
        self.refused = true;
        Error::ReadOnly
    }
}

impl std::fmt::Debug for IngestSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestSender").field("sent", &self.lane.sent()).field("done", &self.lane.done()).finish()
    }
}
