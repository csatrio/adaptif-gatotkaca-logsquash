//! Log squasher: stores logs in compact binary dataframes, compressed by word-level string deduplication, compact varint
//! symbols and zstd blocks, with optional persisted indexes for word, phrase, equality and range search.
//!
//! Start with a [`Store`] (a folder for one day or period), create a frame with a [`Schema`], `push_row` values, `commit`
//! and `seal`; later open the folder with [`Store::open_read_only`] and search with a [`Query`]. The lower layers are the
//! [`splitter`], the shared [`words`] store and the [`tokenizer`] that turns text into symbols; an
//! in-memory [`DataFrame`] sits beneath the on-disk [`Frame`]. See the README for a complete example and `DESIGN.md` for
//! the design.

#![deny(unsafe_code)]
// A lock guard that lives across an `.await` blocks every other user of the lock for as long as the task is suspended,
// and deadlocks a runtime whose other tasks want the lock on the same thread. The gates are made to be held there.
#![deny(clippy::await_holding_lock)]
#![allow(clippy::module_name_repetitions)]
// `x.ok_or(Error::Corrupt(..))` builds the error also when `x` is there, and then has to drop it: `Error` has variants
// that own memory, so that drop is a call, once per decoded word. On the decode paths this was a third of the time of
// a row read (DESIGN.md decision 185). They use `ok_or_else`, which clippy takes for needless.
#![allow(clippy::unnecessary_lazy_evaluations)]

// The files are grouped in folders. Every module is also named at the root of the crate, which is the path that users
// (for the public ones) and the code of the crate write.
mod concurrency;
mod data;
mod encoding;
pub mod error;
mod frame;
pub mod ingest;
mod io;
pub mod store;
mod text;

// The loom models reach the gate through this path. It is no part of the API.
#[cfg(gk_loom)]
#[doc(hidden)]
pub use concurrency::gate;
#[cfg(not(gk_loom))]
pub(crate) use concurrency::gate;
pub(crate) use concurrency::{snapshot, sync};
pub use data::{datetime, schema, types};
pub(crate) use encoding::codec;
pub use encoding::{cell, varint};
pub use frame::{dataframe, query};
pub(crate) use frame::{index, segment};
pub use io::fs;
#[cfg(feature = "mmap")]
pub(crate) use io::mapped;
pub(crate) use io::{filebytes, lock, maybe};
pub(crate) use store::pending;
pub(crate) use text::utf8;
pub use text::{dictionary, splitter, tokenizer, words};

// fs4 locks files on Windows and reserves the space of mapped chunks; a Unix build without `mmap` needs neither
#[cfg(all(unix, not(feature = "mmap")))]
use fs4 as _;

pub use adaptif_gatotkaca_threadpool_interface::BlockingExecutor;
pub use dataframe::{DataFrame, DataFrameOptions, Rows};
pub use dictionary::{ENTRY_COST_BYTES, xxh3};
pub use error::{Error, Result};
pub use fs::{
    AsyncFileHandle, AsyncFileSystem, FileHandle, FileStat, FileSystem, FsBase, OpenMode, PoolFile, PoolFs, StdFile, StdFs, StorePool,
};
pub use ingest::{IngestOptions, IngestSender, IngestWriter};
pub use query::{Filter, OrderBy, Page, PageResult, Query, TextMatch};
pub use schema::{Column, ColumnFlags, Schema};
pub use segment::CacheBudget;
pub use splitter::{ColumnSplitter, DefaultSplitter, JsonEscapeSplitter, Splitter};
pub use store::{
    AsyncFrame, AsyncFrameRows, AsyncRowIds, AsyncStore, AsyncStoreBuilder, CacheOptions, CommitPolicy, CommitTrigger, Frame, FrameRows,
    IndexCache, IndexReport, PendingMode, RecoveryReport, RowIds, Store, StoreLayout, StoreOptions,
};
pub use tokenizer::{StreamStats, Symbol, Tokenizer, TokenizerOptions, analyze, symbols};
pub use types::{ColumnType, OwnedValue, Value};
pub use words::{Words, WordsWriter};
