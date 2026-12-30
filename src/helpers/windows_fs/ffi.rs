//! What `windows.rs` took from `windows-sys` 0.61.2: see `VENDORED.md`. The names are Microsoft's.

use core::ffi::c_void;

pub(super) type BOOL = i32;
pub(super) type HANDLE = *mut c_void;
pub(super) type FILE_INFO_BY_HANDLE_CLASS = i32;

pub(super) const FileStandardInfo: FILE_INFO_BY_HANDLE_CLASS = 1;
pub(super) const FileAllocationInfo: FILE_INFO_BY_HANDLE_CLASS = 5;

#[repr(C)]
pub(super) struct FILE_ALLOCATION_INFO {
    pub AllocationSize: i64,
}

// the whole structure, which the system writes; not every field is read
#[repr(C)]
pub(super) struct FILE_STANDARD_INFO {
    pub AllocationSize: i64,
    pub EndOfFile: i64,
    pub NumberOfLinks: u32,
    pub DeletePending: bool,
    pub Directory: bool,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub(super) fn GetFileInformationByHandleEx(
        hfile: HANDLE,
        fileinformationclass: FILE_INFO_BY_HANDLE_CLASS,
        lpfileinformation: *mut c_void,
        dwbuffersize: u32,
    ) -> BOOL;
    pub(super) fn SetFileInformationByHandle(
        hfile: HANDLE,
        fileinformationclass: FILE_INFO_BY_HANDLE_CLASS,
        lpfileinformation: *const c_void,
        dwbuffersize: u32,
    ) -> BOOL;
}
