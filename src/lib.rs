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

pub mod cell;
pub(crate) mod codec;
pub mod dataframe;
pub mod datetime;
pub mod dictionary;
pub mod error;
pub(crate) mod filebytes;
pub mod fs;
// The loom models (`tests/loom_gate.rs`, built with `--cfg gk_loom` only) reach the gate through this path. It is no
// part of the API.
#[cfg(gk_loom)]
#[doc(hidden)]
pub mod gate;
#[cfg(not(gk_loom))]
pub(crate) mod gate;
pub(crate) mod index;
pub mod ingest;
pub(crate) mod lock;
pub(crate) mod maybe;
// fs4 locks files on Windows and reserves the space of mapped chunks; a Unix build without `mmap` needs neither
#[cfg(all(unix, not(feature = "mmap")))]
use fs4 as _;
#[cfg(feature = "mmap")]
pub(crate) mod mapped;
#[cfg(feature = "mmap")]
pub(crate) mod pending;
#[cfg(not(feature = "mmap"))]
#[path = "pending_stub.rs"]
pub(crate) mod pending;
// The loom model (`tests/loom_pool.rs`, built with `--cfg gk_loom` only) reaches the sleepers word through this path.
// It is no part of the API.
#[cfg(gk_loom)]
#[doc(hidden)]
pub mod pool;
#[cfg(not(gk_loom))]
pub(crate) mod pool;
pub mod query;
pub mod schema;
pub(crate) mod segment;
pub(crate) mod snapshot;
pub mod splitter;
pub mod store;
pub(crate) mod sync;
pub mod tokenizer;
pub mod types;
pub(crate) mod utf8;
pub mod varint;
pub mod words;

pub use dataframe::{DataFrame, DataFrameOptions, Rows};
pub use dictionary::{ENTRY_COST_BYTES, xxh3};
pub use error::{Error, Result};
pub use fs::{
    AsyncFileHandle, AsyncFileSystem, FileHandle, FileStat, FileSystem, FsBase, OpenMode, PoolFile, PoolFs, PoolOptions, StdFile, StdFs,
};
pub use ingest::{IngestOptions, IngestSender, IngestWriter};
pub use query::{Filter, OrderBy, Page, PageResult, Query, TextMatch};
pub use schema::{Column, ColumnFlags, Schema};
pub use splitter::{ColumnSplitter, DefaultSplitter, JsonEscapeSplitter, Splitter};
pub use store::{
    AsyncFrame, AsyncFrameRows, AsyncRowIds, AsyncStore, CacheOptions, CommitPolicy, CommitTrigger, Frame, FrameRows, IndexCache,
    IndexReport, PendingMode, RecoveryReport, RowIds, Store, StoreLayout, StoreOptions,
};
pub use tokenizer::{StreamStats, Symbol, Tokenizer, TokenizerOptions, analyze, symbols};
pub use types::{ColumnType, OwnedValue, Value};
pub use words::{Words, WordsWriter};
