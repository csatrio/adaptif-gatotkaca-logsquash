use super::TryLockError;
use std::fs::File;
use std::io::{Error, Result};
use std::mem;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Foundation::HANDLE;
#[cfg(feature = "mmap")]
use windows_sys::Win32::Storage::FileSystem::{
    FileAllocationInfo, FileStandardInfo, GetFileInformationByHandleEx, SetFileInformationByHandle, FILE_ALLOCATION_INFO,
    FILE_STANDARD_INFO,
};
use windows_sys::Win32::Storage::FileSystem::{LockFileEx, UnlockFile, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};

#[cfg(feature = "mmap")]
fn standard_info(file: &File) -> Result<FILE_STANDARD_INFO> {
  unsafe {
    let mut info: FILE_STANDARD_INFO = mem::zeroed();

    let ret = GetFileInformationByHandleEx(
      file.as_raw_handle() as HANDLE,
      FileStandardInfo,
      &mut info as *mut _ as *mut _,
      mem::size_of::<FILE_STANDARD_INFO>() as u32,
    );

    if ret == 0 {
      Err(Error::last_os_error())
    } else {
      Ok(info)
    }
  }
}

#[cfg(feature = "mmap")]
pub(crate) fn allocate(file: &File, len: u64) -> Result<()> {
  // Both sizes come from a single query. `metadata()` was observed to
  // report a stale, smaller size, which led to an unnecessary `set_len`
  // call (#13).
  let info = standard_info(file)?;
  if (info.AllocationSize as u64) < len {
    unsafe {
      let mut allocation_info: FILE_ALLOCATION_INFO = mem::zeroed();
      allocation_info.AllocationSize = len as i64;
      let ret = SetFileInformationByHandle(
        file.as_raw_handle() as HANDLE,
        FileAllocationInfo,
        &mut allocation_info as *mut _ as *mut _,
        mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
      );
      if ret == 0 {
        return Err(Error::last_os_error());
      }
    }
  }
  // Allocation may already cover `len` while the file is shorter, e.g.
  // after truncation, so the size is checked separately.
  if (info.EndOfFile as u64) < len {
    file.set_len(len)
  } else {
    Ok(())
  }
}

pub(crate) fn try_lock(file: &File) -> std::result::Result<(), TryLockError> {
  try_lock_file(file, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)
}

pub(crate) fn unlock(file: &File) -> std::io::Result<()> {
  unsafe {
    let ret = UnlockFile(file.as_raw_handle() as HANDLE, 0, 0, !0, !0);
    if ret == 0 {
      Err(Error::last_os_error())
    } else {
      Ok(())
    }
  }
}

fn try_lock_file(file: &File, flags: u32) -> std::result::Result<(), TryLockError> {
  unsafe {
    let mut overlapped = mem::zeroed();
    let ret = LockFileEx(
      file.as_raw_handle() as HANDLE,
      flags,
      0,
      !0,
      !0,
      &mut overlapped,
    );
    if ret == 0 {
      let err = Error::last_os_error();
      if err.raw_os_error()
        == Some(::windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32)
      {
        return Err(TryLockError::WouldBlock);
      }

      Err(TryLockError::Error(err))
    } else {
      Ok(())
    }
  }
}
