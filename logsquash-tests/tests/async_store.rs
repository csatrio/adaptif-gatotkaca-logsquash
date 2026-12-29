//! The asynchronous store with a real blocking executor: `async_store` in the separate tests crate, where
//! `adaptif-gatotkaca-threadpool` is allowed, so that the main crate depends on the interface alone.

use adaptif_gatotkaca_logsquash::{AsyncStore, AsyncStoreBuilder, Column, ColumnType, OwnedValue, Query, Schema, StoreOptions, Value};
use adaptif_gatotkaca_threadpool::GkThreadPool;
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

fn options() -> StoreOptions {
    StoreOptions { zstd_level: 3, ..StoreOptions::default() }
}

fn schema() -> Schema {
    Schema::new(vec![Column::new("id", ColumnType::U64), Column::new("msg", ColumnType::String).index_words()]).unwrap()
}

/// Drives a future on this thread. (The main crate is tested with its own counting `block_on`; the examples use
/// `gk_block_on` of `adaptif-gatotkaca-utils`.)
fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// A given pool is the program's: giving a clone shares it, the store does not own it, and the program keeps using it
/// and shuts it down.
#[test]
fn a_store_runs_on_the_given_threadpool() {
    let dir = tempfile::tempdir().unwrap();
    let pool = GkThreadPool::new(3);
    let store = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).create(dir.path(), options())).unwrap();
    assert!(!store.get_threadpool().is_my_pool());
    assert_eq!(store.get_threadpool().stats().threads, 3);
    let frame = block_on(store.create_frame("logs", schema())).unwrap();
    for id in 0..10u64 {
        frame.push_row(&[Value::U64(id), Value::Str(&format!("request {id}"))]).unwrap();
    }
    block_on(store.commit()).unwrap();
    block_on(store.seal()).unwrap();
    drop((frame, store));

    assert_eq!(block_on(pool.spawn(|| 5)).unwrap(), 5);
    let reader = block_on(AsyncStoreBuilder::new().thread_pool(pool.clone()).open_read_only(dir.path(), options())).unwrap();
    let frame = block_on(reader.frame("logs")).unwrap();
    assert_eq!(block_on(frame.len()).unwrap(), 10);
    let mut ids = block_on(frame.search(&Query::new().word(1, "request"))).unwrap();
    let mut found = Vec::new();
    while let Some(row) = block_on(ids.next()) {
        found.push(row.unwrap());
    }
    assert_eq!(found, (0..10).collect::<Vec<_>>());
    assert_eq!(block_on(frame.row(0)).unwrap()[0], OwnedValue::U64(0));
    drop((frame, reader));
    assert!(pool.is_my_pool() && pool.shutdown_timeout(std::time::Duration::from_secs(30)));
}

/// Giving the owner itself makes the store own the pool: the store's drop shuts it down for every clone, and a file
/// call of a dataframe that outlived it is cancelled.
#[test]
fn a_store_given_the_owner_shuts_the_pool_down_with_itself() {
    let dir = tempfile::tempdir().unwrap();
    let store = block_on(AsyncStore::create(GkThreadPool::new(2), dir.path(), options())).unwrap();
    let frame = block_on(store.create_frame("logs", schema())).unwrap();
    frame.push_row(&[Value::U64(7), Value::Str("kept")]).unwrap();
    block_on(store.commit()).unwrap();
    block_on(store.seal()).unwrap();
    drop((frame, store));

    let pool = GkThreadPool::new(2);
    let clone = pool.clone();
    let store = block_on(AsyncStore::open_read_only(pool, dir.path(), options())).unwrap();
    let frame = block_on(store.frame("logs")).unwrap();
    assert!(store.get_threadpool().is_my_pool());
    drop(store);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while clone.stats().threads != 0 {
        assert!(std::time::Instant::now() < deadline, "the pool of a dropped store kept its threads");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let error = block_on(frame.row(0)).unwrap_err();
    assert!(error.to_string().contains("cancelled") || error.to_string().contains("dropped"), "{error}");
}
