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
//! `just miri` runs the tests of this module that need no store, and `just loom` runs models of the close handshake
//! and of the flush condition (`logsquash-tests/tests/loom_ingest.rs`) over the counters of this module (`Lane`, `Flush`) and a
//! stand-in for the channel; run both when this file changes. Under `--cfg gk_loom` the counters and the close flag
//! are loom's, so only the loom models may use them then.

use crate::error::{Error, Result};
use crate::snapshot::{Snapshot, SnapshotOption};
use crate::types::{OwnedValue, Value};
use adaptif_gatotkaca_utils::{GkReceiver, GkSender, GkTreiberChannel, GkTreiberChannelConfig, GkTreiberChannelError, GkTrySendError};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

/// The types that the loom models must see: loom's under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`),
/// `std`'s otherwise.
mod model {
    #[cfg(gk_loom)]
    pub(super) use loom::sync::atomic::{AtomicBool, AtomicU64};
    #[cfg(not(gk_loom))]
    pub(super) use std::sync::atomic::{AtomicBool, AtomicU64};

    /// Stands between the store and the load of each half of the close handshake (`Lane::offer`, `Flush::close`).
    /// Both are sequentially consistent, which is what the handshake needs, so there is nothing to add in a normal
    /// build. Loom gives a `SeqCst` access no more than `AcqRel` and would report the handshake as broken; it models
    /// `fence(SeqCst)` exactly, so under `gk_loom` a fence says what the two accesses guarantee.
    #[inline(always)]
    pub(super) fn seq_cst() {
        #[cfg(gk_loom)]
        loom::sync::atomic::fence(super::ORDER);
    }
}

// The loom models (`logsquash-tests/tests/loom_ingest.rs`, built with `--cfg gk_loom` only) reach the counters through these names.
// They are no part of the API.
#[cfg(gk_loom)]
#[doc(hidden)]
pub use lane::{Flush as LoomFlush, Lane as LoomLane};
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
/// flush. In a module of its own so that the loom models can be given it under `--cfg gk_loom` and nothing else can.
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
            model::seq_cst();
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
            model::seq_cst();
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
/// ```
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

#[cfg(test)]
mod tests {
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
}
