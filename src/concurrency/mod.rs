//! Sharing between threads and tasks: gates, snapshot cells and the lock helpers.

// The loom models (`logsquash-tests/tests/loom_gate.rs`, built with `--cfg gk_loom` only) reach the gate from outside the
// crate. It is no part of the API.
#[cfg(gk_loom)]
pub mod gate;
#[cfg(not(gk_loom))]
pub(crate) mod gate;
pub(crate) mod snapshot;
pub(crate) mod sync;
