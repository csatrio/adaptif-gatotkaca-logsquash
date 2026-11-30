//! The asynchronous quick start of the README and of AGENTS.md: write, commit and seal a folder with an `AsyncStore`,
//! reopen it read-only and search. Run with `cargo run --release --example async_quickstart`.
//!
//! The crate needs no async runtime and brings none. In a program that has one, `run` below is awaited as it is; here
//! it is driven by the small `block_on` at the end of the file.

use adaptif_gatotkaca_logsquash::{
    AsyncStore, Column, ColumnType, Error, OrderBy, OwnedValue, Page, PoolFs, PoolOptions, Query, Schema, StoreOptions, Value,
};
use std::path::Path;

async fn run(dir: &Path) -> Result<(), Error> {
    // Optional, once, before the first store is opened: size the pool that runs the file calls of every `AsyncStore`
    // made without a file system. `producers` is the number of threads that may await file calls: set it to at least
    // the number of threads of your async runtime (default 32). `threads` are the blocking threads (default 2).
    PoolFs::configure_default(PoolOptions { threads: 2, producers: 64 });

    let schema = Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("message", ColumnType::String).index_words().case_insensitive(),
    ])?;

    // Write: one writer per folder, as with `Store`.
    let store = AsyncStore::create(dir, StoreOptions::default()).await?;
    let logs = store.create_frame("logs", schema).await?;
    for i in 0..1000u64 {
        let message = format!("request {i} failed: connection refused by upstream");
        // `push_row` is not async: it writes into the pending buffer and returns.
        logs.push_row(&[
            Value::TimestampMs(1_760_000_000_000 + i as i64 * 1000),
            Value::Str(if i % 10 == 0 { "ERROR" } else { "INFO" }),
            Value::Str(&message),
        ])?;
        // Await a commit to its end, not under a timeout or in a `select`: a commit dropped half way needs a reopen.
        store.commit_if_due().await?;
    }
    store.commit().await?;
    store.seal().await?;
    drop(store);

    // Read: any number of readers, no lock.
    let store = AsyncStore::open_read_only(dir, StoreOptions::default()).await?;
    let logs = store.frame("logs").await?;
    let query = Query::new().equals(1, Value::Str("ERROR")).word_ci(2, "REFUSED");
    println!("{} matches", logs.count(&query).await?);
    let order = OrderBy { column: 0, descending: true };
    let page = logs.search_page(&query, &Page { order_by: Some(order), offset: 0, limit: 5 }).await?;
    for row in page.rows {
        if let OwnedValue::Str(message) = &logs.row(row).await?[2] {
            println!("{row}: {message}");
        }
    }
    // A search is a cursor, not an `Iterator`: getting the next row number may read a file.
    let mut matches = logs.search(&query).await?;
    let mut first = Vec::new();
    while let Some(row) = matches.next().await {
        first.push(row?);
        if first.len() == 3 {
            break;
        }
    }
    println!("first matches: {first:?}");
    Ok(())
}

fn main() -> Result<(), Error> {
    let dir = std::env::temp_dir().join("logsquash-async-quickstart");
    // a folder left by an earlier run: `create` needs one that holds no store
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    block_on(run(&dir))
}

/// Runs a future on this thread: all the executor an `AsyncStore` needs. A program with an async runtime uses that.
fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    /// Wakes the thread that polls. An unpark that comes before the park is kept by the thread, so no wake is lost.
    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        std::thread::park();
    }
}
