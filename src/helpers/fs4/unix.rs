use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;

#[cfg(any(
  target_os = "linux",
  target_os = "freebsd",
  target_os = "fuchsia",
  target_os = "android",
  target_os = "emscripten",
  target_os = "nacl",
  target_os = "macos",
  target_os = "ios",
  target_os = "watchos",
  target_os = "tvos"
))]
pub(crate) fn allocate(file: &File, len: u64) -> std::io::Result<()> {
  use rustix::{
    fd::BorrowedFd,
    fs::{fallocate, FallocateFlags},
  };
  // Short-circuit when blocks are already reserved to at least `len`.
  // Using allocated size (not logical EOF) avoids the macOS
  // `F_PREALLOCATE` re-allocate-ENOSPC issue (#15) without falsely
  // skipping sparse files whose logical length exceeds their
  // allocation.
  let metadata = file.metadata()?;
  if metadata.blocks().saturating_mul(512) >= len {
    // Blocks may cover `len` while the file is shorter, e.g. after
    // truncation, so the size still needs to be extended.
    return if metadata.len() < len {
      file.set_len(len)
    } else {
      Ok(())
    };
  }
  // See the comment on `flock` in src/unix.rs for why we route
  // through `AsRawFd` + `BorrowedFd::borrow_raw` instead of
  // `AsFd::as_fd`.
  unsafe {
    let borrowed_fd = BorrowedFd::borrow_raw(file.as_raw_fd());
    match fallocate(borrowed_fd, FallocateFlags::empty(), 0, len) {
      Ok(_) => Ok(()),
      Err(e) => Err(std::io::Error::from_raw_os_error(e.raw_os_error())),
    }
  }
}

#[cfg(any(
  target_os = "aix",
  target_os = "openbsd",
  target_os = "netbsd",
  target_os = "dragonfly",
  target_os = "redox",
  target_os = "solaris",
  target_os = "illumos",
  target_os = "haiku",
  target_os = "hurd",
  target_os = "cygwin",
))]
pub(crate) fn allocate(file: &File, len: u64) -> std::io::Result<()> {
  // No file allocation API available, just set the length if necessary.
  if len > file.metadata()?.len() as u64 {
    file.set_len(len)
  } else {
    Ok(())
  }
}
