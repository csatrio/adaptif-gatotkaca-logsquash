//! Loom models of the two protocols of `src/ingest.rs`. Run them with `just loom`: they are compiled only with
//! `--cfg logsquash_loom`, which builds the counters of a sender (`Lane`), the close flag and the fence between them from
//! loom's types, so that loom tries every interleaving (and every stale read that the orderings allow).
//!
//! **What is the code that ships and what stands in for it.** The counters and everything done with them are the
//! crate's: `Lane::offer` and `Lane::take_back` (the sender's half of the close handshake), `Flush::close` (the
//! close's half: the flag, then the counters), `Flush::note` and `Flush::is_through` (the condition a flush waits
//! for), `Lane::finish` (the ingest thread). The channel is `GkTreiberChannel` of `adaptif-gatotkaca-utils`, built
//! from `std` atomics that loom cannot see, so a stand-in carries the rows: one count of rows per sender (an outbox)
//! and a flag for the `Stop` message. The loops around them copy the crate's:
//! - `Writer::send` is `IngestSender::send`: offer, then the channel, and a refused row is taken back.
//! - `Writer::run` is `ingest::run`: a row is counted as pushed and then its lane is told (`lane.finish()` last). It
//!   looks at the outbox of the *last* sender first: the channel promises no order between senders, and that order
//!   is the one that shows a flush which counts the rows of all senders together. The thread ends when it takes
//!   `Stop`, whatever is still on the way, as the crate's thread does.
//! - `Writer::close` is `IngestWriter::stop`: `Flush::close`, the wait of `Shared::wait` (here a loop that gives the
//!   time slice away), then `Stop`.
//!
//! Loom gives a `SeqCst` access no more than `AcqRel`. The close handshake is a store and then a load of the other
//! variable on both sides, which only sequential consistency makes safe, so under `logsquash_loom` the crate puts a
//! `fence(SeqCst)` between the two on each side (`ingest::model::seq_cst`, nothing in a normal build): loom models
//! the fence exactly, and it gives what the `SeqCst` accesses give in the build that ships.
//!
//! One model is bounded: the two senders against the close (four threads) tries every interleaving with at most 3
//! preemptions, and its name says so. The others try every interleaving.

#![cfg(logsquash_loom)]

use logsquash_tests::ingest::{LoomFlush as Flush, LoomLane as Lane};
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::thread::{self, Thread};

/// What stands for an ingest writer with `N` senders.
struct Writer<const N: usize> {
    closed: AtomicBool,
    /// (`std`'s `Arc`, as in the crate: a flush keeps the lanes it waits for.)
    lanes: [std::sync::Arc<Lane>; N],
    /// Rows of each sender in the channel.
    outbox: [AtomicUsize; N],
    /// The `Stop` message is in the channel.
    stop: AtomicBool,
    /// Rows of each sender that the ingest thread pushed.
    pushed: [AtomicUsize; N],
}

impl<const N: usize> Writer<N> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            lanes: std::array::from_fn(|_| std::sync::Arc::default()),
            outbox: std::array::from_fn(|_| AtomicUsize::new(0)),
            stop: AtomicBool::new(false),
            pushed: std::array::from_fn(|_| AtomicUsize::new(0)),
        })
    }

    /// `IngestSender::send` of sender `n`. Returns whether the row was accepted.
    fn send(&self, n: usize, ingest: &Thread) -> bool {
        if !self.lanes[n].offer(&self.closed) {
            self.lanes[n].take_back();
            return false;
        }
        self.outbox[n].fetch_add(1, Ordering::SeqCst);
        ingest.unpark();
        true
    }

    /// `ingest::run`.
    fn run(&self) {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let mut idle = true;
            for n in (0..N).rev() {
                for _ in 0..self.outbox[n].swap(0, Ordering::AcqRel) {
                    self.pushed[n].fetch_add(1, Ordering::SeqCst);
                    self.lanes[n].finish();
                    idle = false;
                }
            }
            if idle {
                thread::park();
            }
        }
    }

    fn wait(mut flush: Flush) {
        while !flush.is_through() {
            thread::yield_now();
        }
    }

    /// `IngestWriter::flush`.
    fn flush(&self) {
        Self::wait(Flush::note(self.lanes.to_vec()));
    }

    /// `IngestWriter::stop`, up to the join.
    fn close(&self, ingest: &Thread) {
        Self::wait(Flush::close(&self.closed, self.lanes.to_vec()));
        self.stop.store(true, Ordering::Release);
        ingest.unpark();
    }
}

/// Runs `model` in every interleaving with at most `preemption_bound` preemptions (`None`: every interleaving).
fn check(preemption_bound: Option<usize>, model: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = preemption_bound;
    builder.check(model);
}

fn start<const N: usize>(writer: &Arc<Writer<N>>) -> (thread::JoinHandle<()>, Thread) {
    let handle = {
        let writer = writer.clone();
        thread::spawn(move || writer.run())
    };
    let ingest = handle.thread().clone();
    (handle, ingest)
}

/// `senders` threads send one row each while this thread closes. A row that was accepted is pushed, a row that was
/// refused is neither pushed nor counted.
fn senders_race_the_close<const N: usize>(preemption_bound: Option<usize>) {
    check(preemption_bound, || {
        let writer = Writer::<N>::new();
        let (ingest_handle, ingest) = start(&writer);
        let senders: Vec<_> = (0..N)
            .map(|n| {
                let (writer, ingest) = (writer.clone(), ingest.clone());
                thread::spawn(move || writer.send(n, &ingest))
            })
            .collect();
        writer.close(&ingest);
        ingest_handle.join().unwrap();
        for (n, sender) in senders.into_iter().enumerate() {
            let accepted = usize::from(sender.join().unwrap());
            assert_eq!(writer.pushed[n].load(Ordering::SeqCst), accepted, "sender {n}: accepted and pushed differ");
            assert_eq!((writer.lanes[n].sent(), writer.lanes[n].done()), (accepted as u64, accepted as u64), "sender {n}");
        }
    });
}

#[test]
fn a_send_races_the_close() {
    // three threads: the sender, the close and the ingest thread
    senders_race_the_close::<1>(None);
}

#[test]
fn two_senders_race_the_close_bounded_to_3_preemptions() {
    senders_race_the_close::<2>(Some(3));
}

#[test]
fn a_send_after_the_close_is_refused_and_not_counted() {
    check(None, || {
        let writer = Writer::<1>::new();
        let (ingest_handle, ingest) = start(&writer);
        assert!(writer.send(0, &ingest));
        writer.close(&ingest);
        assert!(!writer.send(0, &ingest));
        ingest_handle.join().unwrap();
        assert_eq!((writer.pushed[0].load(Ordering::SeqCst), writer.lanes[0].sent(), writer.lanes[0].done()), (1, 1, 1));
    });
}

#[test]
fn a_flush_waits_for_each_sender() {
    // Sender 0 sent a row before the flush; sender 1 sends one while the flush waits, and the ingest thread takes the
    // rows of sender 1 first. When the flush returns, the row of sender 0 is pushed.
    check(None, || {
        let writer = Writer::<2>::new();
        let (ingest_handle, ingest) = start(&writer);
        assert!(writer.send(0, &ingest));
        let other = {
            let (writer, ingest) = (writer.clone(), ingest.clone());
            thread::spawn(move || writer.send(1, &ingest))
        };
        writer.flush();
        assert_eq!(writer.pushed[0].load(Ordering::SeqCst), 1, "the flush returned before the row sent before it was pushed");
        assert!(other.join().unwrap());
        writer.close(&ingest);
        ingest_handle.join().unwrap();
        assert_eq!(writer.pushed[1].load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_flush_does_not_wait_for_a_row_that_was_taken_back() {
    // A sender offers a row while the writer closes and is refused: the flush of the close noted the row and must not
    // wait for it (it would wait for ever: a deadlock).
    check(None, || {
        let writer = Writer::<1>::new();
        let sender = {
            let writer = writer.clone();
            thread::spawn(move || {
                // the channel is gone in this model: an accepted row is taken back as a refused one is
                _ = writer.lanes[0].offer(&writer.closed);
                writer.lanes[0].take_back();
            })
        };
        Writer::<1>::wait(Flush::close(&writer.closed, writer.lanes.to_vec()));
        sender.join().unwrap();
        assert_eq!((writer.lanes[0].sent(), writer.lanes[0].done()), (0, 0));
    });
}
