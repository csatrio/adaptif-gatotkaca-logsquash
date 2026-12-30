//! Files: the file system traits, whole-file and mapped access, the writer lock and the blocking/async macro.

pub(crate) mod filebytes;
pub mod fs;
pub(crate) mod lock;
#[cfg(feature = "mmap")]
pub(crate) mod mapped;
pub(crate) mod maybe;
#[cfg(unix)]
pub(crate) mod sys;
