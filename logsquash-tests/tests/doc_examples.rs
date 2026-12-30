//! The examples of the main crate's documentation. They are `ignore` there, so that it holds no test; keep the two alike.

mod words {
    use adaptif_gatotkaca_logsquash::Words;

    fn main() -> Result<(), adaptif_gatotkaca_logsquash::Error> {
        let words = Words::new(64 << 20); // the dictionary limit in bytes, as `StoreOptions::dictionary_bytes`
        let mut writer = words.writer()?;
        let ordinal = writer.intern("timeout")?; // staged: only this writer sees it
        assert_eq!(words.lookup("timeout"), None);
        writer.publish(); // now every reader does
        drop(writer);
        assert_eq!(words.lookup("timeout"), Some(ordinal));
        assert_eq!(words.get(ordinal), Some("timeout"));
        assert_eq!(words.word_count(), 1);
        Ok(())
    }

    #[test]
    fn runs() {
        main().unwrap();
    }
}

mod file_system_of_your_own {
    use adaptif_gatotkaca_logsquash::{FileStat, FileSystem, FsBase, OpenMode, StdFile, StdFs, Store, StoreOptions};
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone, Default)]
    struct CountingFs {
        opened: Arc<AtomicU64>, // a clone must reach the same files and, here, the same counter
    }

    impl FsBase for CountingFs {
        type File = StdFile; // or a type of your own that implements `FileHandle`
    }

    impl FileSystem for CountingFs {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<StdFile> {
            self.opened.fetch_add(1, Ordering::Relaxed);
            StdFs.open(path, mode)
        }
        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            StdFs.read(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            StdFs.rename(from, to)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            StdFs.remove_file(path)
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            StdFs.create_dir_all(path)
        }
        fn read_dir(&self, dir: &Path) -> io::Result<Vec<OsString>> {
            StdFs.read_dir(dir)
        }
        fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
            StdFs.stat(path)
        }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            StdFs.sync_dir(dir)
        }
    }

    fn main() -> Result<(), adaptif_gatotkaca_logsquash::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("2026-11-21");
        let fs = CountingFs::default();
        let store = Store::create_in(fs.clone(), path, StoreOptions::default())?;
        store.commit()?;
        assert!(fs.opened.load(Ordering::Relaxed) > 0);
        Ok(())
    }

    #[test]
    fn runs() {
        main().unwrap();
    }
}

mod ingest_writer {
    use adaptif_gatotkaca_logsquash::{Column, ColumnType, Error, IngestOptions, OwnedValue, Schema, Store, StoreOptions};

    fn main() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("2026-11-21");
        let store = Store::create(path, StoreOptions::default())?;
        let schema = Schema::new(vec![Column::new("ts", ColumnType::TimestampMs), Column::new("line", ColumnType::String)])?;
        let logs = store.create_frame("logs", schema)?;

        let writer = logs.ingest(IngestOptions::default())?;
        let mut producers = Vec::new();
        for producer in 0..2 {
            let mut sender = writer.sender()?; // one per producing thread
            producers.push(std::thread::spawn(move || {
                for n in 0..100 {
                    sender.send(vec![OwnedValue::TimestampMs(n), OwnedValue::Str(format!("producer {producer} line {n}"))])?;
                }
                Ok::<(), Error>(())
            }));
        }
        store.commit_if_due()?; // commits stay yours: call this regularly while rows come in
        for producer in producers {
            producer.join().unwrap()?;
        }
        assert_eq!(writer.close()?, 200); // every row is pushed; an error of a row would be returned here
        store.commit()?;
        assert_eq!(logs.len()?, 200);
        Ok(())
    }

    #[test]
    fn runs() {
        main().unwrap();
    }
}
mod async_store {
    use adaptif_gatotkaca_logsquash::{AsyncStoreBuilder, BlockingExecutor};
    use std::future::Ready;

    // A pool of your own: here one that runs every call on the calling thread. A real program gives a handle of its
    // blocking executor instead (`adaptif-gatotkaca-threadpool`, or an adapter over its runtime).
    #[derive(Clone)]
    struct Inline;
    #[derive(Debug)]
    struct InlineError;
    impl std::fmt::Display for InlineError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("inline error")
        }
    }
    impl std::error::Error for InlineError {}
    impl BlockingExecutor for Inline {
        type Error = InlineError;
        type Handle<R: Send + 'static> = Ready<Result<R, InlineError>>;
        fn spawn<F: FnOnce() -> R + Send + 'static, R: Send + 'static>(&self, func: F) -> Self::Handle<R> {
            std::future::ready(Ok(func()))
        }
        fn is_my_pool(&self) -> bool {
            true
        }
        fn is_shutdown(&self) -> bool {
            false
        }
    }

    #[test]
    fn runs() {
        let builder = AsyncStoreBuilder::new().thread_pool(Inline);
        // `builder.create(path, options).await` makes a store whose `get_threadpool()` is a handle on that pool.
        let _ = builder;
    }
}
