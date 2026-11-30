//! The file system a [`Store`](crate::Store) reads and writes through: the [`FileSystem`] and [`FileHandle`] traits and
//! [`StdFs`], their implementation over `std::fs`.
//!
//! A store is generic over its file system (`Store<F: FileSystem = StdFs>`), so the calls are dispatched statically.
//! Everything the store keeps in its folder goes through it: the manifest, `heap.bin`, the segment files and the
//! writing of the index files, and the listing, renaming and removal of files.
//!
//! An implementation does I/O on **local paths**; it is not a virtual file system. The writer lock, the memory-mapped
//! pending buffer and the memory-mapped reads of index files use `std` on the same paths, whatever implementation is
//! plugged in: locks and maps are properties of the local operating system.
//!
//! Contract of both traits: a method may be called from any thread, and concurrently on one handle (the I/O is
//! positional, there is no shared cursor); a handle closes its file when it is dropped; errors are `io::Error` (the
//! store returns them as [`Error::Io`](crate::Error::Io)); no method panics.

use crate::error::Result;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// How [`FileSystem::open`] opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// For reading. The file must exist.
    Read,
    /// For reading and writing. The file is created if it is missing and is not truncated.
    Write,
    /// For reading and writing. The file is created if it is missing and truncated if it exists.
    Create,
    /// For reading and writing. The file is created; fails with [`io::ErrorKind::AlreadyExists`] if it exists.
    CreateNew,
}

/// What a file system tells about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    /// Length in bytes.
    pub len: u64,
    /// What identifies the file among the files of the machine: `(device, inode)` on Unix, `(0, 0)` elsewhere. The
    /// store compares it to notice that a file was replaced by another one at the same path.
    pub id: (u64, u64),
}

/// An open file. See the [module documentation](self) for the contract.
pub trait FileHandle: Send + Sync + 'static {
    /// Fills `buf` with the bytes at `offset` and returns it. Fails with [`io::ErrorKind::UnexpectedEof`] if the file
    /// ends before `buf` is full.
    fn read_exact_at(&self, offset: u64, buf: Vec<u8>) -> io::Result<Vec<u8>>;

    /// Writes all of `data` at `offset`, extending the file if needed. Returns `data`, so that the caller can use the
    /// buffer again.
    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>>;

    /// The length and identity of the file.
    fn stat(&self) -> io::Result<FileStat>;

    /// Truncates or extends the file to `len` bytes.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Makes the content and the length of the file durable.
    fn sync_all(&self) -> io::Result<()>;
}

/// A file system: opens files and changes directories. See the [module documentation](self) for the contract.
///
/// It is cloned freely (every segment reader keeps one), so a clone must be cheap and must reach the same files.
pub trait FileSystem: Clone + Send + Sync + 'static {
    /// The open files of this file system.
    type File: FileHandle;

    /// Opens the file at `path`.
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Self::File>;

    /// Reads the whole file at `path`.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    /// Renames `from` to `to`, replacing `to` atomically if it exists.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Removes the file at `path`. Fails with [`io::ErrorKind::NotFound`] if there is none.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Creates the directory `path` and its missing parents. Succeeds if it exists already.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// The names (not the paths) of the entries of `dir`, in any order.
    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>>;

    /// The length and identity of what is at `path`; `Ok(None)` if nothing is there.
    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>>;

    /// Makes the renames and creations in `dir` durable. Does nothing where the operating system cannot sync a
    /// directory.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// The file system of the operating system, through `std::fs`. The default of a [`Store`](crate::Store).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdFs;

/// An open file of [`StdFs`].
#[derive(Debug)]
pub struct StdFile(std::fs::File);

fn stat_of(meta: &std::fs::Metadata) -> FileStat {
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let id = (0, 0);
    FileStat { len: meta.len(), id }
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

// `seek_read` and `seek_write` take the offset with the call (they do move the cursor of the handle, which nothing here
// uses), and may transfer fewer bytes than asked for.
#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer")),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")),
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl FileHandle for StdFile {
    fn read_exact_at(&self, offset: u64, mut buf: Vec<u8>) -> io::Result<Vec<u8>> {
        read_exact_at(&self.0, &mut buf, offset)?;
        Ok(buf)
    }

    fn write_all_at(&self, offset: u64, data: Vec<u8>) -> io::Result<Vec<u8>> {
        write_all_at(&self.0, &data, offset)?;
        Ok(data)
    }

    fn stat(&self) -> io::Result<FileStat> {
        Ok(stat_of(&self.0.metadata()?))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

impl FileSystem for StdFs {
    type File = StdFile;

    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        match mode {
            OpenMode::Read => &mut options,
            OpenMode::Write => options.write(true).create(true),
            OpenMode::Create => options.write(true).create(true).truncate(true),
            OpenMode::CreateNew => options.write(true).create_new(true),
        };
        options.open(path).map(StdFile)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(dir)?.map(|entry| entry.map(|e| e.file_name())).collect()
    }

    fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(stat_of(&meta))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }
}

/// Whether something is at `path`.
pub(crate) fn exists<F: FileSystem>(fs: &F, path: &Path) -> Result<bool> {
    Ok(fs.stat(path)?.is_some())
}

/// Writes `bytes` to a new file and syncs it.
pub(crate) fn write_new_file<F: FileSystem>(fs: &F, path: &Path, bytes: Vec<u8>) -> Result<()> {
    let file = fs.open(path, OpenMode::CreateNew)?;
    file.write_all_at(0, bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Writes `bytes` to `<path>.tmp`, syncs it and renames it to `path`, so a crash never leaves a half-written `path`.
pub(crate) fn write_file_atomically<F: FileSystem>(fs: &F, path: &Path, bytes: Vec<u8>) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // left by a write that failed: a file that is not there is the usual case
    let _ = fs.remove_file(&tmp);
    write_new_file(fs, &tmp, bytes)?;
    fs.rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_fs_reads_and_writes_at_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let file = StdFs.open(&path, OpenMode::CreateNew).unwrap();
        assert_eq!(file.write_all_at(0, b"hello world".to_vec()).unwrap(), b"hello world");
        file.write_all_at(6, b"there".to_vec()).unwrap();
        file.write_all_at(13, b"!".to_vec()).unwrap(); // past the end: the gap reads as zeros
        file.sync_all().unwrap();
        assert_eq!(file.read_exact_at(6, vec![0; 5]).unwrap(), b"there");
        assert_eq!(StdFs.read(&path).unwrap(), b"hello there\0\0!");
        assert_eq!(file.stat().unwrap().len, 14);
        assert_eq!(file.read_exact_at(14, Vec::new()).unwrap(), b"");
        let short = file.read_exact_at(10, vec![0; 5]).unwrap_err();
        assert_eq!(short.kind(), io::ErrorKind::UnexpectedEof);
        file.set_len(5).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"hello");
        // one handle, many threads: no cursor is shared
        let file = std::sync::Arc::new(file);
        let readers: Vec<_> = (0..4u64)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || (0..200).all(|_| file.read_exact_at(i, vec![0; 1]).unwrap() == [b"hello"[i as usize]]))
            })
            .collect();
        assert!(readers.into_iter().all(|t| t.join().unwrap()));
    }

    #[test]
    fn std_fs_open_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        assert_eq!(StdFs.open(&path, OpenMode::Read).unwrap_err().kind(), io::ErrorKind::NotFound);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(0, b"abc".to_vec()).unwrap();
        assert_eq!(StdFs.open(&path, OpenMode::CreateNew).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        StdFs.open(&path, OpenMode::Write).unwrap().write_all_at(1, b"X".to_vec()).unwrap();
        assert_eq!(StdFs.read(&path).unwrap(), b"aXc", "Write keeps the content");
        assert!(StdFs.open(&path, OpenMode::Read).unwrap().write_all_at(0, b"no".to_vec()).is_err());
        let created = StdFs.open(&path, OpenMode::Create).unwrap();
        assert_eq!(created.stat().unwrap().len, 0, "Create truncates");
        assert_eq!(created.write_all_at(0, b"new".to_vec()).and_then(|_| created.read_exact_at(0, vec![0; 3])).unwrap(), b"new");
    }

    #[test]
    fn std_fs_directories_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("x").join("y");
        StdFs.create_dir_all(&sub).unwrap();
        StdFs.create_dir_all(&sub).unwrap();
        assert_eq!(StdFs.stat(&sub.join("a")).unwrap(), None);
        assert!(!exists(&StdFs, &sub.join("a")).unwrap());
        write_new_file(&StdFs, &sub.join("a"), b"one".to_vec()).unwrap();
        assert!(matches!(write_new_file(&StdFs, &sub.join("a"), b"two".to_vec()), Err(crate::Error::Io(_))));
        write_file_atomically(&StdFs, &sub.join("b"), b"first".to_vec()).unwrap();
        // a temporary file left behind does not stop the next write, and the old content is replaced whole
        std::fs::write(sub.join("b.tmp"), b"junk").unwrap();
        write_file_atomically(&StdFs, &sub.join("b"), b"second".to_vec()).unwrap();
        assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"second");
        let stat = StdFs.stat(&sub.join("a")).unwrap().unwrap();
        assert_eq!(stat, StdFs.open(&sub.join("a"), OpenMode::Read).unwrap().stat().unwrap());
        assert_eq!(stat.len, 3);
        #[cfg(unix)]
        assert_ne!(stat.id, StdFs.stat(&sub.join("b")).unwrap().unwrap().id);
        let mut names = StdFs.read_dir(&sub).unwrap();
        names.sort();
        assert_eq!(names, ["a", "b"]);
        StdFs.rename(&sub.join("a"), &sub.join("b")).unwrap();
        assert_eq!(StdFs.read(&sub.join("b")).unwrap(), b"one");
        StdFs.sync_dir(&sub).unwrap();
        StdFs.remove_file(&sub.join("b")).unwrap();
        assert_eq!(StdFs.remove_file(&sub.join("b")).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(StdFs.read_dir(&sub).unwrap().is_empty());
        assert!(StdFs.read_dir(&sub.join("missing")).is_err());
    }
}
