//! Memory maps of files on Windows: the part of `memmap2` that this crate uses (see `VENDORED.md`), with the functions of
//! the Unix `Map` (`io/sys.rs`). `mapped.rs` and `filebytes.rs` state what may be done with the bytes.
//!
//! What makes it sound: `ptr` is `lead` bytes into a view of at least `lead + len` bytes that lives until the drop, and
//! every slice of it borrows the `Map`.

mod ffi;

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::windows::io::AsRawHandle;

/// A shared map of a part of a file, unmapped when dropped.
pub(crate) struct Map {
    ptr: *mut u8,
    lead: usize,
    len: usize,
    /// A handle of the mapped file, kept as long as the view (as `memmap2` does); `None` for a map of no bytes.
    file: Option<File>,
}

// SAFETY: a `Map` is an address, two lengths and a file handle; neither the view nor the handle belongs to a thread
unsafe impl Send for Map {}
// SAFETY: as for `Send`; no method changes the `Map`
unsafe impl Sync for Map {}

/// The multiple that the offset of a view must be of.
fn granularity() -> u64 {
    // SAFETY: the structure holds integers and pointers, so zeros are a value of it, and the call fills it
    unsafe {
        let mut info: ffi::SYSTEM_INFO = std::mem::zeroed();
        ffi::GetSystemInfo(&mut info);
        u64::from(info.dwAllocationGranularity)
    }
}

impl Map {
    /// Maps the `len` bytes at `offset` of `file`, for reading, and for writing if `writable`. The caller has checked
    /// that the file holds them.
    pub(crate) fn new(file: &File, offset: u64, len: usize, writable: bool) -> Result<Self> {
        let lead = (offset % granularity()) as usize;
        let start = offset - lead as u64;
        let mapped = len
            .checked_add(lead)
            .filter(|n| isize::try_from(*n).is_ok())
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "memory map length overflows isize"))?;
        if mapped == 0 {
            // the system maps no empty file: an aligned address that is never read
            return Ok(Self { ptr: granularity() as usize as *mut u8, lead: 0, len: 0, file: None });
        }
        let file = file.try_clone()?;
        let (protection, access) = if writable {
            (ffi::PAGE_READWRITE, ffi::FILE_MAP_READ | ffi::FILE_MAP_WRITE)
        } else {
            (ffi::PAGE_READONLY, ffi::FILE_MAP_READ)
        };
        // SAFETY: an open handle, no security attributes, no name; size 0 means the size of the file
        let mapping =
            unsafe { ffi::CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), protection, 0, 0, std::ptr::null()) };
        if mapping.is_null() {
            return Err(Error::last_os_error());
        }
        // SAFETY: the mapping just made; the view is at an address the system picks
        let view = unsafe { ffi::MapViewOfFile(mapping, access, (start >> 32) as u32, start as u32, mapped) };
        // the error of `MapViewOfFile`, read before the next call can change it
        let error = view.is_null().then(Error::last_os_error);
        // SAFETY: the handle made above, closed once; a view keeps its mapping alive
        unsafe { ffi::CloseHandle(mapping) };
        if let Some(error) = error {
            return Err(error);
        }
        // SAFETY: `lead` is within the view of `len + lead` bytes
        let ptr = unsafe { view.cast::<u8>().add(lead) };
        Ok(Self { ptr, lead, len, file: Some(file) })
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

impl Drop for Map {
    fn drop(&mut self) {
        if self.file.is_some() {
            // SAFETY: the start of the view `new` made, which nothing can reach after the drop
            unsafe { ffi::UnmapViewOfFile(self.ptr.sub(self.lead).cast()) };
        }
    }
}
