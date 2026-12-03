# Unit 05: the caller chooses what a store keeps in memory

**Status:** specified, not built. Nothing here was compiled or run. **Two points wait for the user** (questions 1 and 2
of `README.md`): the default, and the name and version this ships under. The text below is written for the option
recommended there (the default keeps today's behaviour; the settings are opt-in).

**Scope.** `StoreOptions::cache`: which kinds of block a store keeps (C1), a limit for the whole store beside the
limit per segment (C2), and index files that are loaded when a query first needs them and can be dropped again (C3).
Three commits. Out of scope: the word store (all words stay in memory: `DESIGN.md` section 15 plans paging them),
pending rows, the page cache of mapped files, the paged index format of 15.9.

**Decisions it rests on.**
- User, 2026-12-03: "reduce memory usage by doing a selective caching, you can make this selectable by the user".
- User (`DESIGN.md` decision 134, as section 15.2 states it): "A budget is therefore only meaningful if it covers the
  whole store". C2 is that budget for segment blocks and loaded indexes; it does not cover words, which 15 does.
- User (decision 163, "Internal only"): **this unit is an exception to it, on the request above**: it adds public
  items.
- Mine: the limit per segment (`cache_bytes`) stays, so that the default changes nothing; the store limit is
  enforced by emptying whole segments, least recently filled first (reason in 2.2); a missing or damaged index file
  found on demand is an error of the query, not a silent scan (reason in 2.3).

**Depends on:** unit 02 (a read keeps the block it is in: without R3 a store that does not keep row-heap blocks would
decompress one per cell). **Owns:** `CacheOptions`, `IndexCache`; `StoreCache`, `Cells`, the cache half of
`SegmentReader` in `src/segment.rs`; `Segment::index` in `src/store.rs`.

**Facts** (commit `718df0a`):
- `SegmentReader` holds `columns` and `heap` (one `SnapshotOption` per block), `cached_bytes` and `cache_limit`;
  `SegmentReader::remember` empties every cell of the segment when the sum would pass the limit, then stores.
- `StoreOptions::cache_bytes` (32 MiB) is that limit, per segment: a store of 20 segments may hold 640 MiB
  (`DESIGN.md` 15.2).
- `StoreFs::open_segment` opens the index file of every segment at open (`SegmentIndex::open`). A compressed index
  (the default, `compress_indexes: true`) is decompressed whole into memory there and kept as long as the store.
  An uncompressed one is memory-mapped.
- `SegmentIndex::open` reads through `std` (`FileBytes`), not through the store's file system, in both stores
  (`DESIGN.md` 7, "Through a file system").
- `FilePool::readers` shows the pattern for a list of members that any thread may extend: `Snapshot<Vec<Weak<..>>>`
  replaced with `rcu`.

## 1. Interfaces and data

### 1.1 Public

```rust
/// What a store keeps in memory to answer the next read faster (`StoreOptions::cache`). The default keeps what 0.4.0
/// kept. Whatever is chosen, results are the same: only memory and speed differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheOptions {
    /// Keep decoded column blocks (the cells of 4,096 rows of one column: about 32 KiB each). Default true. Without
    /// them every query decodes the blocks it filters or sorts by again.
    pub column_blocks: bool,
    /// Keep decompressed row-heap blocks (the text of rows: `row_heap_block_bytes`, 1 MiB, each). Default true.
    /// Without them every `Frame::row` decompresses the blocks of its strings again (once per call, not per value).
    pub row_heap_blocks: bool,
    /// When the index file of a segment is loaded. Default [`IndexCache::AtOpen`].
    pub indexes: IndexCache,
    /// Most bytes of kept blocks and of indexes loaded on demand in the whole store, beside `cache_bytes` per
    /// segment. `None` (the default): no limit for the store. A target, not a hard bound: see `Store::cached_bytes`.
    pub store_bytes: Option<usize>,
}

/// When a store loads the index file of a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexCache {
    /// When the segment is opened, and kept as long as the store (0.4.0). A damaged index file fails the open.
    #[default]
    AtOpen,
    /// When a query first needs it. A compressed index counts against the limits and is dropped with the blocks of its
    /// segment; a query that needs it again loads it again. A damaged or missing index file fails that query.
    OnDemand,
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self { column_blocks: true, row_heap_blocks: true, indexes: IndexCache::AtOpen, store_bytes: None }
    }
}

impl CacheOptions {
    /// For a reader that should stay small: indexes on demand and 64 MiB for the whole store.
    pub fn small() -> Self {
        Self { indexes: IndexCache::OnDemand, store_bytes: Some(64 << 20), ..Self::default() }
    }
}

pub struct StoreOptions {
    // ... existing fields, `cache_bytes` among them, unchanged ...
    /// What the store keeps in memory (default: as 0.4.0).
    pub cache: CacheOptions,
}

impl<F: FsBase> Store<F> {
    /// Bytes of decoded blocks and of indexes loaded on demand that the store holds now. It can pass the limits by
    /// what running reads hold and by one block per reading thread and segment (blocks stored at the moment a
    /// segment is emptied).
    pub fn cached_bytes(&self) -> usize;
}
// and the same method on `AsyncStore`, forwarding as `max_open_segments` does
```

`CacheOptions` and `IndexCache` are exported from the crate root beside `StoreOptions`.

### 1.2 Internal

```rust
// src/segment.rs

/// What one segment reader keeps: its block cells, its index when that is loaded on demand, and their bytes.
pub(crate) struct Cells {
    /// Decoded column blocks, in the order of `Index::column_blocks`. Stored by any reading thread; the last store wins.
    columns: Box<[SnapshotOption<ColumnData>]>,
    /// Decompressed row-heap blocks, in the order of `Index::heap_blocks`.
    heap: Box<[SnapshotOption<Vec<u8>>]>,
    /// The index of the segment when it is loaded on demand and held in memory (never a mapped one).
    index: SnapshotOption<SegmentIndex>,
    /// Bytes counted for what is in the cells since they were last emptied.
    bytes: AtomicUsize,
    /// The tick of the store cache when something was last stored here: the smallest is emptied first.
    filled: AtomicU64,
}

/// The cache settings of a store and the sum of what its segments keep. One per store (and one per `build_indexes`).
pub(crate) struct StoreCache {
    column_blocks: bool,
    row_heap_blocks: bool,
    /// The limit of one segment: `cache_bytes`, or `store_bytes` if that is smaller.
    segment_limit: usize,
    store_limit: Option<usize>,
    /// The sum of `Cells::bytes` of all members; never below it (I1).
    total: AtomicUsize,
    tick: AtomicU64,
    /// The cells of the segment readers, to find the one to empty. Replaced with `rcu` when a reader is added, which
    /// also drops the entries of readers that are gone (as `FilePool::readers`).
    members: Snapshot<Vec<Weak<Cells>>>,
}

impl StoreCache {
    pub(crate) fn new(options: &StoreOptions) -> Arc<Self>;        // from `cache_bytes` and `cache`
    pub(crate) fn bytes(&self) -> usize;                           // total, Relaxed
    fn register(&self, columns: usize, heap: usize) -> Arc<Cells>; // empty cells, added to `members`
    fn empty(&self, cells: &Cells);                                // 2.2, step P
    fn shrink(&self, keep: &Arc<Cells>);                           // 2.2, step S
}
```

`SegmentReader` loses `columns`, `heap`, `cached_bytes`, `cache_limit` and `with_cache_limit`, and gains
`cells: Arc<Cells>` and `cache: Arc<StoreCache>`. `SegmentReader::open` gains a last parameter
`cache: &Arc<StoreCache>`. Reads of `self.columns[at]` and `self.heap[index]` become `self.cells.columns[at]` and
`self.cells.heap[index]` (also in `Pinned`).

```rust
// src/store.rs
/// Where the index of a segment is.
enum IndexSlot {
    /// The segment has no index file.
    None,
    /// Loaded at open and kept (`IndexCache::AtOpen`).
    Held(Arc<SegmentIndex>),
    /// Loaded from this path when needed (`IndexCache::OnDemand`); a loaded one that is held in memory is kept in
    /// the cells of the segment's reader.
    OnDemand(PathBuf),
}

struct Segment<F: FsBase> { file: String, rows: u64, start: u64, reader: SegmentReader<F>, index: IndexSlot }
```

`Shared` gains `cache: Arc<StoreCache>`, built at `create_in` and `open_from` beside `segment_files`.

## 2. Behaviour

### 2.1 C1: kinds

`SegmentReader::keep_column` and `keep_heap` call `remember` only when `cache.column_blocks`, respectively
`cache.row_heap_blocks`, is true; otherwise they return the decoded block without storing it. A read holds what it
uses: the memo of unit 02 on a blocking store, the pins on an asynchronous one. The cells of a kind that is off stay
empty for ever, so their loads find nothing and cost one atomic load each.

### 2.2 C2: the limits

```text
remember(slot, value, size):
  R1. if cells.bytes + size > cache.segment_limit:  cache.empty(cells)          // today's rule, per segment
  R2. cache.total += size;  then  cells.bytes += size                           // in this order: I1
  R3. cells.filled = cache.tick.fetch_add(1) + 1
  R4. slot.store_arc(value)
  R5. cache.shrink(cells)

empty(cells):                                                                   // step P
  P1. take every cell of `columns`, `heap` and `index` that holds something
  P2. freed = cells.bytes.swap(0);  cache.total -= freed

shrink(keep):                                                                   // step S
  S1. if store_limit is None: return
  S2. while cache.total > store_limit:
        victim = the member other than `keep` with bytes > 0 and the smallest `filled`
        if there is none: return          // only `keep` holds anything; R1 bounds it by segment_limit <= store_limit
        empty(victim)
```

- All counters are `Relaxed`: they carry no data, and each is a sum that tolerates being read a moment late.
- A block larger than `segment_limit` is stored after R1 emptied the segment, as today, and is dropped by the next
  `remember` of that segment. With `cache_bytes: 0` every `remember` empties and stores one block: today's
  behaviour, unchanged.
- **Why whole segments, least recently filled:** the cells have no per-block clock, and adding one would put a
  write on every read of a kept block, which is the cost unit 02 removes. `filled` is written only when a block is
  stored (a miss, which already costs a decode). A segment that is read all the time but never refilled looks old,
  is emptied once, refills and is then the newest: one refill, self-correcting. `DESIGN.md` 15.4 plans CLOCK over
  shards for the version that pages words; this is the simpler policy that fits the cells as they are.
- `SegmentReader::drop` calls `cache.empty(&self.cells)` before the pool close, so the sum loses what the reader held.
- `Store::cached_bytes` is `shared.cache.bytes()`.

### 2.3 C3: indexes

`StoreFs::open_segment` (which gains the `&Arc<StoreCache>` to pass on):

```text
O1. open the reader, check the row count: as today
O2. if the index file does not exist: IndexSlot::None
O3. else if options.cache.indexes == AtOpen: IndexSlot::Held(Arc::new(SegmentIndex::open(path)?))      // today
O4. else: IndexSlot::OnDemand(path)                                                                    // nothing read
```

```rust
impl<F: FsBase> Segment<F> {
    /// The index of the segment, loaded now if it is on demand and not at hand. `None`: it has no index file.
    fn index(&self) -> Result<Option<Arc<SegmentIndex>>> {
        match &self.index {
            IndexSlot::None => Ok(None),
            IndexSlot::Held(index) => Ok(Some(Arc::clone(index))),
            IndexSlot::OnDemand(path) => {
                if let Some(index) = self.reader.kept_index() {
                    return Ok(Some(index));
                }
                let index = Arc::new(SegmentIndex::open(path)?);
                self.reader.keep_index(&index);
                Ok(Some(index))
            }
        }
    }
}
```

- `SegmentReader::kept_index` is `self.cells.index.load()`. `keep_index` stores it through `remember` with
  `size = index.held_bytes()`, unless `size > cache.segment_limit` (then it is not kept: the caller has its `Arc`,
  and the next query loads it again). `SegmentIndex::held_bytes` is the length of an owned buffer and 0 for a mapped
  one, so a mapped index is kept at no cost and is dropped only when its segment is emptied (the map is made again
  on the next use: one `mmap`, no read).
- `Frame::search_unit` takes `let index = segment.index()?;` before `with_blocks` and passes `index.as_deref()`.
  It runs before the evaluation, outside the closure, so the rule "an evaluation does no I/O" holds. On an
  `AsyncStore` this load is a blocking `std` read on the awaiting task, as the load at open is today; it moves from
  the open to the first query of each segment. (Reading index files through `AsyncFileSystem` is a separate change;
  it is listed in `README.md`.)
- Two threads that need the same index at once both load it; both results are equal and the last store wins, as for
  a block.
- **A missing or damaged index file found on demand** is returned by the query: `Error::Io` (not found) or
  `Error::Corrupt`. It is not replaced by a scan: a scan would return the right rows a thousand times slower and
  hide that the folder is damaged.
- `Store::verify` uses `segment.index()?` and verifies what it gets, so it loads every index (and may empty segments
  under the limit while it goes; it is a check that reads everything).
- `build_indexes_in` makes a `StoreCache` of its own from its options; nothing else changes there.

## 3. Invariants and failure analysis

- **I1.** `StoreCache::total` is never below the sum of `Cells::bytes` of its members. R2 adds to `total` first; P2
  takes out of `bytes` exactly what it then subtracts from `total`. So `total` cannot wrap below zero.
- **I2.** At rest (no read running) `total` is at most `store_limit`, or one segment of at most `segment_limit`
  holds everything. Guaranteed by S2 after every store.
- **I3.** What is kept is never wrong: cells hold immutable decoded blocks of an immutable file; an index is the
  decoded form of an immutable file.
- **I4.** Results do not depend on `CacheOptions`. Guarded by running the ground-truth tests under each setting.

No `unsafe`, no lock (`just locks` must stay green: `Snapshot`, atomics).

Race matrix (`remember` is the only writer of counts; `empty` may run on any thread):

| A | B | What happens |
|---|---|---|
| `remember` between R2 and R4 on segment X | `empty(X)` (its own R1, or a `shrink` of another segment) | B's swap takes A's size out of `bytes` and `total`; A then stores its block: one block is kept and not counted until X is next emptied. Bounded by one block per thread that is in `remember` for X. |
| `remember` of one block | `remember` of the same block | both count it, one `Arc` replaces the other: counted twice until X is next emptied. The limit is reached earlier, never passed for this reason. |
| `shrink` picks victim V | `shrink` on another thread picks V too | both `empty(V)`: the second finds the cells empty and swaps 0. One may empty one segment more than needed. |
| `shrink` walks `members` | a reader is registered (`rcu`) | the walk uses the list it loaded; the new reader is seen by the next walk. |
| `empty(X)` | a read of a block of X | the read loaded its `Arc` before or finds the cell empty and decodes: both right (`segment::tests::the_cache_is_emptied_while_blocks_are_kept_and_read` covers it today). |
| `Segment::index` loads | `empty` of that segment | the query has its `Arc`; the kept one goes; the next query loads again. |

Failures and their destinations:

| Failure | Destination |
|---|---|
| `SegmentIndex::open` fails at open (`AtOpen`) | the open fails, as today |
| `SegmentIndex::open` fails on demand | returned by `search`, `count`, `search_page`, `verify`; nothing is kept; the next query tries again |
| a store limit too small for one index | the index is loaded for each query and not kept; visible as slow queries and in `cached_bytes` staying low; documented on `IndexCache::OnDemand` |

## 4. Integration

- `src/segment.rs`: `Cells`, `StoreCache`; `SegmentReader` fields and `open`; `remember`, `keep_column`,
  `keep_heap`, `keep_index`, `kept_index`; `Pinned` reads `reader.cells`; `impl Drop for SegmentReader`. Tests that
  call `with_cache_limit(n)` build a `StoreCache` with `cache_bytes: n` instead (`bare_reader` gets it as a
  parameter).
- `src/index.rs`: `SegmentIndex::held_bytes`.
- `src/store.rs`: `CacheOptions`, `IndexCache`, the field `StoreOptions::cache` and its default; `Shared::cache`;
  `open_segment` (three call sites: `open_from`, `write_segment`, `reload_from`) and `build_indexes_in`;
  `IndexSlot`, `Segment::index`; `search_unit`, `count_unit` (unit 03), `verify`; `Store::cached_bytes`.
- `src/store/async_store.rs`: `AsyncStore::cached_bytes`. `src/lib.rs`: the two exports.
- Before and after at the one call site that changes shape (`search_unit`):

```rust
// before
let index = segment.index.as_ref();
let rows = aw!(segment.reader.with_blocks(Prefetch::Column, |blocks| query::evaluate(blocks, index, &self.words, prepared)))?;
// after
let index = segment.index()?;
let rows = aw!(segment.reader.with_blocks(Prefetch::Column, |blocks| query::evaluate(blocks, index.as_deref(), &self.words, prepared)))?;
```

- **What breaks:** code that builds `StoreOptions` with every field written out (no `..StoreOptions::default()`) no
  longer compiles: it needs `cache`. Every example of the documentation uses the `..` form. No folder changes: no
  format change, no migration.
- Documents: `README.md` "Write options" and `AGENTS.md` section 4 (a row "A reader that stays small:
  `cache: CacheOptions::small()`", and the row "Less memory per reader" extended); `AGENTS.md` section 1 or 3 where
  it says indexes are read at open; `CHANGELOG.md` "Added"; `DESIGN.md` 16.7 ("Block cache": the store limit, kinds,
  indexes on demand), 15.2 (the table: "Index file ... at open" gains "or on demand"), 15.3 and 15.4 (a note that
  the store limit of this unit is the first step of the budget, for blocks and indexes only, with `cache_bytes`
  still there), 16.11-style list of API changes for the version it ships in. Decisions when built: **178** (C1),
  **179** (C2, naming decision 134 as what it carries out in part), **180** (C3).

## 5. Verification

Named figures of rule K. C1 to C3 are settings, not speed changes: **the default must not get slower**, and the
small setting must use less memory.

| Change | Figures |
|---|---|
| C1 | not worse: `read/hydrate one random row`, `search/page of 50, sorted by id` (default options: the two booleans are read on a miss only) |
| C2 | not worse: `read/hydrate one random row`, `read/hydrate one random row (cache_bytes 0)`, `readers 5 4 row sealed` |
| C3 | not worse with the default: `read/open_read_only (10 segments)`, `search/word 'rejected' in msg`. Better with `IndexCache::OnDemand`: `read/open_read_only (10 segments)` run a second time with that option (add the benchmark `read/open_read_only (10 segments, indexes on demand)` in this commit) |
| all | `/usr/bin/time -v target/release/examples/reader_memory default` against `... small`: maximum resident set size, three runs each, the medians. Record both; `small` must be lower. |

Tests:

- `segment::tests::a_kind_that_is_off_is_never_kept` — C1: with `column_blocks: false`, after reads of every row the
  column cells are all empty, the heap cells are not, and every value read is right; the mirror case for
  `row_heap_blocks`.
- `segment::tests::the_store_limit_empties_the_oldest_segment` — C2: three `bare_reader`s on one `StoreCache` with
  `store_bytes` worth two segments; fill A, B, then C: A is empty, B and C are not, `bytes()` is at most the limit.
- `segment::tests::a_segment_larger_than_the_store_limit_is_bounded_by_it` — C2: `cache_bytes` above `store_bytes`:
  one segment never holds more than `store_bytes` plus one block.
- `segment::tests::the_sum_never_goes_below_zero` — I1, one race per test, counts cut under `cfg!(miri)`: 4 threads
  call `remember` on two readers while a fifth calls `empty` in a loop; after they join, `bytes()` equals the sum of
  the two `Cells::bytes`, and neither wrapped (both below the bytes ever added).
- `segment::tests::a_dropped_reader_gives_its_bytes_back` — the `Drop`: `bytes()` returns to what the others hold.
- `store::tests::an_index_on_demand_is_loaded_by_the_first_query` — C3: with `OnDemand`, `cached_bytes()` is 0 after
  open; a word query returns the rows the `AtOpen` store returns; `cached_bytes()` then counts the index; a store
  limit of 1 byte still answers right (nothing kept).
- `store::tests::a_damaged_index_fails_the_query_not_the_open` — C3, both branches: the same damaged `.idx` file
  fails `open_read_only` with `AtOpen` (today's behaviour, characterization) and, with `OnDemand`, opens and fails
  `count` with `Error::Corrupt`; a deleted one fails with `Error::Io`. No silent scan: the test asserts the error.
- `store::tests::results_do_not_depend_on_the_cache` — I4: the ground-truth queries of the module run under
  `default()`, `small()`, both kinds off, and `store_bytes: Some(0)`; all agree.
- Asynchronous: the same I4 test body under `io_impl!`'s asynchronous twin, as the module's paired tests are written.

Checkers: `just miri` (group `segment`: the three `bare_reader` tests above run there). No loom model: the counters
are sums with the tolerances of the race matrix, not a handshake. Not testable here: the resident set on macOS and
Windows.

## 6. Gates

- `just verify`; `just miri` (the block cache changed: `AGENTS.md` section 8 lists it among the lock-free modules).
- `just locks` stays green (no lock was added).
- `rg -n 'cached_bytes|cache_limit' src/segment.rs` finds neither old field: a hit means a reader counts outside the
  store cache, and the store limit would not see it.
