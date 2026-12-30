//! The system calls of Unix that `std` does not offer, made through `libc` (DESIGN.md decisions 225 and 227): memory
//! maps (`mapped.rs`, `filebytes.rs`), the byte lock of the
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

/// A shared map of a part of a file, unmapped when dropped; `mapped.rs` and `filebytes.rs` state what may be done with
/// its bytes. Windows has its own with the same functions (`helpers/mapped_windows`). Follows `memmap2` 0.9.
#[cfg(feature = "mmap")]
pub(crate) struct Map {
    /// The first byte asked for, `lead` bytes into the mapping (which starts at a page).
    ptr: *mut u8,
    lead: usize,
    len: usize,
}

// SAFETY: a `Map` is an address and two lengths; the memory belongs to the process, not to a thread, and every access to
// it goes through raw pointers whose users keep their own rules.
#[cfg(feature = "mmap")]
unsafe impl Send for Map {}
// SAFETY: as for `Send`; no method changes the `Map`
#[cfg(feature = "mmap")]
unsafe impl Sync for Map {}

#[cfg(feature = "mmap")]
impl Map {
    /// Maps the `len` bytes at `offset` of `file`, for reading, and for writing if `writable`. The caller has checked
    /// that the file holds them: an access past its end kills the process.
    pub(crate) fn new(file: &File, offset: u64, len: usize, writable: bool) -> Result<Self> {
        // SAFETY: `sysconf` reads a number
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let lead = (offset % page) as usize;
        let too_long = || Error::new(std::io::ErrorKind::InvalidData, "memory map length overflows isize");
        // a slice cannot be longer than `isize::MAX`; a map of no bytes is refused by the system, so one is mapped
        let mapped = len.checked_add(lead).filter(|n| isize::try_from(*n).is_ok()).ok_or_else(too_long)?.max(1);
        let protection = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // the 64-bit call where `off_t` can be 32 bits
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        use libc::mmap;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        use libc::mmap64 as mmap;
        let start = (offset - lead as u64).try_into().map_err(|_| too_long())?;
        // SAFETY: a new mapping at an address the system picks, so it overlaps nothing; an open descriptor
        let ptr = unsafe { mmap(std::ptr::null_mut(), mapped, protection, libc::MAP_SHARED, file.as_raw_fd(), start) };
        if ptr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        // SAFETY: `lead` is within the mapping: `mapped` is `len + lead`, or 1 when both are 0
        let ptr = unsafe { ptr.cast::<u8>().add(lead) };
        Ok(Self { ptr, lead, len })
    }

    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Writing through it needs a map made `writable`.
    pub(crate) fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

#[cfg(feature = "mmap")]
impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: the address and length of the mapping `new` made, which nothing can reach after the drop: every slice
        // of it borrows the `Map`. A failure leaves it mapped, which harms nothing.
        unsafe { libc::munmap(self.ptr.sub(self.lead).cast(), (self.len + self.lead).max(1)) };
    }
}
