//! The declarations of `kernel32` that `mod.rs` needs, from `memmap2`: see `VENDORED.md`. The names are Microsoft's.

use core::ffi::c_void;

pub(super) type BOOL = i32;
pub(super) type HANDLE = *mut c_void;

pub(super) const PAGE_READONLY: u32 = 0x02;
pub(super) const PAGE_READWRITE: u32 = 0x04;
pub(super) const FILE_MAP_WRITE: u32 = 0x0002;
pub(super) const FILE_MAP_READ: u32 = 0x0004;

#[repr(C)]
pub(super) struct SYSTEM_INFO {
    pub wProcessorArchitecture: u16,
    pub wReserved: u16,
    pub dwPageSize: u32,
    pub lpMinimumApplicationAddress: *mut c_void,
    pub lpMaximumApplicationAddress: *mut c_void,
    pub dwActiveProcessorMask: usize,
    pub dwNumberOfProcessors: u32,
    pub dwProcessorType: u32,
    pub dwAllocationGranularity: u32,
    pub wProcessorLevel: u16,
    pub wProcessorRevision: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub(super) fn CreateFileMappingW(
        hfile: HANDLE,
        lpfilemappingattributes: *const c_void,
        flprotect: u32,
        dwmaximumsizehigh: u32,
        dwmaximumsizelow: u32,
        lpname: *const u16,
    ) -> HANDLE;
    pub(super) fn MapViewOfFile(
        hfilemappingobject: HANDLE,
        dwdesiredaccess: u32,
        dwfileoffsethigh: u32,
        dwfileoffsetlow: u32,
        dwnumberofbytestomap: usize,
    ) -> *mut c_void;
    pub(super) fn UnmapViewOfFile(lpbaseaddress: *const c_void) -> BOOL;
    pub(super) fn CloseHandle(hobject: HANDLE) -> BOOL;
    pub(super) fn GetSystemInfo(lpsysteminfo: *mut SYSTEM_INFO);
}
