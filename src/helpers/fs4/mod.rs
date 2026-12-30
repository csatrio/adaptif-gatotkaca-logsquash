//! The part of `fs4` that this crate uses: see `VENDORED.md`.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::allocate;

#[cfg(windows)]
mod windows;
#[cfg(all(windows, feature = "mmap"))]
pub(crate) use windows::allocate;
#[cfg(windows)]
pub(crate) use windows::{try_lock, unlock};

/// Why `try_lock` did not take the lock.
#[cfg(windows)]
pub(crate) enum TryLockError {
    Error(std::io::Error),
    WouldBlock,
}
