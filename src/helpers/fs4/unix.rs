use std::fs::File;

#[cfg(any(
  target_os = "linux",
  target_os = "freebsd",
  target_os = "fuchsia",
  target_os = "android",
  target_os = "emscripten",
  target_os = "macos",
  target_os = "ios",
  target_os = "watchos",
  target_os = "tvos"
))]
pub(crate) fn allocate(file: &File, len: u64) -> std::io::Result<()> {
  use std::os::unix::fs::MetadataExt;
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
  reserve(file, len)
}

// `fallocate` on Linux, not `posix_fallocate`: glibc would emulate the latter by writing, and never report a file
// system without allocation as unsupported.
#[cfg(target_os = "linux")]
fn reserve(file: &File, len: u64) -> std::io::Result<()> {
  use nix::fcntl::{fallocate, FallocateFlags};
  Ok(fallocate(file, FallocateFlags::empty(), 0, offset(len)?)?)
}

#[cfg(any(target_os = "freebsd", target_os = "fuchsia", target_os = "android", target_os = "emscripten"))]
fn reserve(file: &File, len: u64) -> std::io::Result<()> {
  Ok(nix::fcntl::posix_fallocate(file, 0, offset(len)?)?)
}

// Apple: preallocate the whole length or fail, then set the size, which `F_PREALLOCATE` does not.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "watchos", target_os = "tvos"))]
fn reserve(file: &File, len: u64) -> std::io::Result<()> {
  use nix::fcntl::{fcntl, FcntlArg};
  use nix::libc;
  let mut store = libc::fstore_t {
    fst_flags: libc::F_ALLOCATEALL,
    fst_posmode: libc::F_PEOFPOSMODE,
    fst_offset: 0,
    fst_length: offset(len)?,
    fst_bytesalloc: 0,
  };
  fcntl(file, FcntlArg::F_PREALLOCATE(&mut store))?;
  file.set_len(len)
}

#[cfg(any(
  target_os = "linux",
  target_os = "freebsd",
  target_os = "fuchsia",
  target_os = "android",
  target_os = "emscripten",
  target_os = "macos",
  target_os = "ios",
  target_os = "watchos",
  target_os = "tvos"
))]
fn offset(len: u64) -> std::io::Result<nix::libc::off_t> {
  len.try_into().map_err(|_| nix::errno::Errno::EOVERFLOW.into())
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
