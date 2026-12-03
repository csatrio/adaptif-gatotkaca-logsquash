//! Read-only access to a whole file: memory-mapped with the `mmap` feature, read into memory without it.
//!
//! With `mapped` and `pool`, this is the only module that uses `unsafe`: the read-only map of a file or of a range of
//! one.
//!
//! What makes the maps sound: **the mapped bytes are never written again.** A file that is mapped whole is immutable
//! once written (a segment, an index, the word table) or only replaced by renaming a new file over it. Of a pack file
//! (`segments.bin`, `indexes.bin` of a packed folder) only a range below a committed length is mapped, and the crate
//! writes a pack file only at or above its committed length and never truncates it (DESIGN.md decision 182). The one
//! map of bytes above a committed length is made by the commit that wrote them, to read them back before its manifest
//! names them: if that commit fails it drops the map before it returns, and only then can a later commit write there. A file
//! that is modified from outside while it is mapped is a violation of the store's contract, as with any memory-mapped
//! database.

use crate::error::Result;
use std::ops::Deref;
use std::path::Path;

/// The bytes of a file.
pub(crate) enum FileBytes {
    #[cfg(feature = "mmap")]
    Mapped(memmap2::Mmap),
    Owned(Vec<u8>),
}

impl FileBytes {
    /// Maps (or reads) the file at `path`.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        #[cfg(feature = "mmap")]
        {
            let file = std::fs::File::open(path)?;
            if file.metadata()?.len() > 0 {
                // SAFETY: a file that is mapped whole is immutable once written, or only replaced by renaming a new file
                // over it, and nothing in this crate truncates a file that is mapped (see the top of this module).
                #[allow(unsafe_code)]
                let map = unsafe { memmap2::Mmap::map(&file)? };
                return Ok(FileBytes::Mapped(map));
            }
        }
        Ok(FileBytes::Owned(std::fs::read(path)?))
    }

    /// Maps (or reads) the `len` bytes at `offset` of the file at `path`: a part of a pack file. A range that the file
    /// does not hold whole fails with [`std::io::ErrorKind::UnexpectedEof`], before anything is mapped.
    pub(crate) fn open_range(path: &Path, offset: u64, len: u64) -> Result<Self> {
        let past_the_end = || std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "a range past the end of the file");
        #[cfg_attr(feature = "mmap", allow(unused_mut))]
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        let length = usize::try_from(len).map_err(|_| past_the_end())?;
        if offset.checked_add(len).is_none_or(|end| end > size) {
            return Err(past_the_end().into());
        }
        if length == 0 {
            return Ok(FileBytes::Owned(Vec::new()));
        }
        #[cfg(feature = "mmap")]
        {
            // SAFETY: the range is below a committed length of a pack file, which is never written again and never
            // cut off (see the top of this module); the file holds the whole range, checked above.
            #[allow(unsafe_code)]
            let map = unsafe { memmap2::MmapOptions::new().offset(offset).len(length).map(&file)? };
            Ok(FileBytes::Mapped(map))
        }
        #[cfg(not(feature = "mmap"))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut bytes = vec![0u8; length];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
            Ok(FileBytes::Owned(bytes))
        }
    }
}

impl Deref for FileBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            #[cfg(feature = "mmap")]
            FileBytes::Mapped(map) => map,
            FileBytes::Owned(bytes) => bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_files_including_empty_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"hello").unwrap();
        std::fs::write(dir.path().join("b"), b"").unwrap();
        assert_eq!(&*FileBytes::open(&dir.path().join("a")).unwrap(), b"hello");
        assert!(FileBytes::open(&dir.path().join("b")).unwrap().is_empty());
        assert!(FileBytes::open(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn a_range_is_read_at_any_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pack");
        let bytes: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        // on both sides of a page boundary: a map starts at the page before and the slice at the offset
        for offset in [0usize, 1, 4095, 4096, 4097] {
            for len in [1usize, 100, bytes.len() - offset] {
                let range = FileBytes::open_range(&path, offset as u64, len as u64).unwrap();
                assert_eq!(&*range, &bytes[offset..offset + len], "offset {offset}, length {len}");
            }
        }
        assert!(FileBytes::open_range(&path, 5, 0).unwrap().is_empty());
        assert!(FileBytes::open_range(&path, bytes.len() as u64, 0).unwrap().is_empty());
        // a range the file does not hold: refused, not mapped
        for (offset, len) in [(0, bytes.len() as u64 + 1), (9_999, 2), (10_001, 0), (u64::MAX, 2)] {
            let refused = FileBytes::open_range(&path, offset, len);
            assert!(matches!(refused, Err(crate::error::Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof), "{offset}, {len}");
        }
        assert!(FileBytes::open_range(&dir.path().join("missing"), 0, 1).is_err());
    }
}
