//! The asynchronous quick start of the README and of AGENTS.md: write, commit and seal a folder with an `AsyncStore`,
//! reopen it read-only and search. Run with `cargo run --release --example async_quickstart`.
//!
//! The crate needs no async runtime and brings none. In a program that has one, `run` below is awaited as it is; here
//! it is driven by `gk_block_on` of `adaptif-gatotkaca-utils`.

use adaptif_gatotkaca_logsquash::{
    AsyncStore, Column, ColumnType, Error, GkThreadPool, OrderBy, OwnedValue, Page, Query, Schema, StoreOptions, Value,
};
use adaptif_gatotkaca_utils::gk_block_on;
use std::path::Path;

async fn run(dir: &Path) -> Result<(), Error> {
    // Optional: the pool that runs the file calls. Given none (`AsyncStore::create(dir, options)`), the store makes one of
    // its own (2 threads) and owns it: `store.get_threadpool()` then has `is_my_pool()` true. A pool is a `GkThreadPool`, so the
    // program can share it: keep the owner, give the store a clone. The pool that the store made ends with the store: keep
    // the store as long as you use its dataframes.
    let pool = GkThreadPool::builder().core_threads(2).max_threads(8).thread_name("my-io").build()?;

    let schema = Schema::new(vec![
        Column::new("ts", ColumnType::TimestampMs),
        Column::new("level", ColumnType::String).index_equality(),
        Column::new("message", ColumnType::String).index_words().case_insensitive(),
    ])?;

    // Write: one writer per folder, as with `Store`.
    let store = AsyncStore::builder().thread_pool(pool.clone()).create(dir, StoreOptions::default()).await?;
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
    let store = AsyncStore::builder().thread_pool(pool).open_read_only(dir, StoreOptions::default()).await?;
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
    // `gk_block_on` of `adaptif-gatotkaca-utils` is all the executor an `AsyncStore` needs; a program with an async
    // runtime awaits `run` on that.
    gk_block_on(run(&dir))
}
