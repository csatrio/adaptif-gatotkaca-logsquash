//! The system calls of Unix that `std` does not offer, made through `libc` (DESIGN.md decision 225): the byte lock of the
//! writer (`lock.rs`) and the space of a mapped chunk file (`mapped.rs`).
//!
//! One of the modules of the crate that uses `unsafe`. These rules make it sound:
//!
//! - Every descriptor comes from a `&File` that is borrowed for the whole call, so it is open and cannot be closed or
//!   reused meanwhile.
//! - A structure passed by pointer is a local of the exact `libc` type of the call. It starts zeroed, which is a valid
//!   value of it (it holds integers only) and also covers the fields that only some systems have, and it lives until the
//!   call returns. The kernel keeps no pointer to it.
//! - A variadic `fcntl` gets the argument type its command names: `*const flock` for `F_SETLK`, `*mut fstore_t` for
//!   `F_PREALLOCATE`.
//! - The error is read from `errno` right after the failed call, with nothing in between.

#![allow(unsafe_code)]

use std::fs::File;
use std::io::{Error, Result};
use std::os::fd::AsRawFd;

/// Sets (`F_WRLCK`) or clears (`F_UNLCK`) a POSIX record lock on the one byte at `byte`, without waiting.
/// `Ok(false)`: another process holds it.
pub(crate) fn set_byte_lock(file: &File, byte: u64, lock: bool) -> Result<bool> {
    let kind = if lock { libc::F_WRLCK } else { libc::F_UNLCK };
    // SAFETY: `flock` holds integers only, so all zeros is a value of it
    let mut region: libc::flock = unsafe { std::mem::zeroed() };
    // the casts: the types of these constants and fields differ between systems
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    {
        region.l_type = kind as _;
        region.l_whence = libc::SEEK_SET as _;
        region.l_start = byte as libc::off_t;
        region.l_len = 1;
    }
    loop {
        // SAFETY: an open descriptor, and the `flock` that `F_SETLK` reads (see the module documentation)
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &raw const region) } != -1 {
            return Ok(true);
        }
        let error = Error::last_os_error();
        match error.raw_os_error() {
            // POSIX allows either for a lock held elsewhere
            Some(libc::EAGAIN | libc::EACCES) => return Ok(false),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

/// Makes `file` at least `len` bytes long with the space reserved, so that a later write inside it does not fail for
/// lack of space (on systems that can reserve; elsewhere the file is only made longer). It never shortens a file.
/// A file system that cannot reserve gives `ErrorKind::Unsupported`. Follows `fs4` 1.1.1.
#[cfg(feature = "mmap")]
pub(crate) fn allocate(file: &File, len: u64) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // by the allocated size, not the length: a sparse file is longer than what it holds. It also spares Apple's
    // `F_PREALLOCATE`, which reports a full disk when asked again for what a file already has.
    let metadata = file.metadata()?;
    if metadata.blocks().saturating_mul(512) >= len {
        // the blocks may cover `len` while the file is shorter, after a truncation
        return if metadata.len() < len { file.set_len(len) } else { Ok(()) };
    }
    reserve(file, len)
}

// `fallocate` on Linux, not `posix_fallocate`: glibc would emulate the latter by writing, and never report a file
// system without allocation as unsupported.
#[cfg(all(feature = "mmap", target_os = "linux"))]
fn reserve(file: &File, len: u64) -> Result<()> {
    let len = offset(len)?;
    // SAFETY: an open descriptor and integers
    if unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) } == -1 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(feature = "mmap", any(target_os = "freebsd", target_os = "fuchsia", target_os = "android", target_os = "emscripten")))]
fn reserve(file: &File, len: u64) -> Result<()> {
    let len = offset(len)?;
    // SAFETY: an open descriptor and integers
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) } {
        0 => Ok(()),
        // it returns the error number and leaves `errno` alone
        errno => Err(Error::from_raw_os_error(errno)),
    }
}

// Apple: preallocate the whole length or fail, then set the length, which `F_PREALLOCATE` does not.
#[cfg(all(feature = "mmap", target_vendor = "apple"))]
fn reserve(file: &File, len: u64) -> Result<()> {
    // SAFETY: `fstore_t` holds integers only, so all zeros is a value of it
    let mut store: libc::fstore_t = unsafe { std::mem::zeroed() };
    store.fst_flags = libc::F_ALLOCATEALL;
    store.fst_posmode = libc::F_PEOFPOSMODE;
    store.fst_length = offset(len)?;
    // SAFETY: an open descriptor, and the `fstore_t` that `F_PREALLOCATE` reads and writes
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut store) } == -1 {
        return Err(Error::last_os_error());
    }
    file.set_len(len)
}

// no call that reserves
#[cfg(all(
    feature = "mmap",
    not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "android",
        target_os = "emscripten",
        target_vendor = "apple"
    ))
))]
fn reserve(file: &File, len: u64) -> Result<()> {
    if len > file.metadata()?.len() { file.set_len(len) } else { Ok(()) }
}

#[cfg(all(
    feature = "mmap",
    any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "android",
        target_os = "emscripten",
        target_vendor = "apple"
    )
))]
fn offset(len: u64) -> Result<libc::off_t> {
    len.try_into().map_err(|_| Error::from_raw_os_error(libc::EOVERFLOW))
}
