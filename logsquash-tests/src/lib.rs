//! A copy of `adaptif-gatotkaca-logsquash` with its unit tests attached, made by `build.rs`. The loom models use it too.

// those of the main crate's `lib.rs`
#![deny(unsafe_code)]
// A lock guard that lives across an `.await` blocks every other user of the lock for as long as the task is suspended,
// and deadlocks a runtime whose other tasks want the lock on the same thread. The gates are made to be held there.
#![deny(clippy::await_holding_lock)]
#![allow(clippy::module_name_repetitions)]
// `x.ok_or(Error::Corrupt(..))` builds the error also when `x` is there, and then has to drop it: `Error` has variants
// that own memory, so that drop is a call, once per decoded word. On the decode paths this was a third of the time of
// a row read (DESIGN.md decision 185). They use `ok_or_else`, which clippy takes for needless.
#![allow(clippy::unnecessary_lazy_evaluations)]
// without the tests, what only they and the outside use has no user here
#![cfg_attr(not(test), allow(dead_code, unused_imports))]

include!(concat!(env!("OUT_DIR"), "/src/lib.rs"));
