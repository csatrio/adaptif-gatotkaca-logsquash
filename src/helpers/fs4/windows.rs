use std::fs::File;
use std::io::{Error, Result};
use std::mem;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileAllocationInfo, FileStandardInfo, GetFileInformationByHandleEx, SetFileInformationByHandle, FILE_ALLOCATION_INFO,
    FILE_STANDARD_INFO,
};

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
