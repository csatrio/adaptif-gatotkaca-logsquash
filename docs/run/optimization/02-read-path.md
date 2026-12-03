# Unit 02: reads that write no shared count

**Status:** specified, not built. Nothing here was compiled or run.

**Scope.** Four changes to the read path of `src/store.rs` and `src/segment.rs`, each one commit under rule K of unit
01: R1 (no store upgrade for a store that follows nobody), R2 (a view holds the frame state once), R3 (a read keeps
the block it is in), R4 (the row iterator takes one view per step and reports a failed view). Out of scope: the block
cache policy (unit 05), query evaluation (unit 03).

**Decisions it rests on.**
- User, 2026-12-03: "identify code that are too defensive, and made it faster"; the table S1 to S4 of the request.
- User (decision 163): no public API or format change. This unit keeps to it, with one exception that is a bug fix:
  R4 makes `Frame::rows` yield an error it used to swallow.
- Mine: R3 replaces S3 (decision 166, an `arc-swap` guard held across a decode) by a block kept in the read itself.
  Reason: it writes no shared count either, and it holds no guard, so the risk recorded for S3 ("if a thread ever held
  more guards...") does not arise. R1 replaces S2 (decision 165) and also covers sealed read-only stores, which S2
  left on the slow path. R2 is S4 (decision 167) unchanged in design.

**Depends on:** unit 01 (figures). **Owns:** `View`, `Frame::view`, `Frame::snapshot`, `FrameRows` in `src/store.rs`;
`SegmentRows`, `Pinned`, `with_blocks` in `src/segment.rs`.

**Facts** (commit `718df0a`):
- `Frame::view` (`src/store.rs`) runs `self.shared.get().and_then(Weak::upgrade)` on every read. `Weak::upgrade` is a
  compare-and-swap on the strong count of the store, and dropping the `Arc` is a second write to the same line.
- In a read-only store that is sealed, the same call then runs `Shared::refresh` (`follows_writer` loads
  `Shared::committed`, an `arc-swap` `load_full`) and `Shared::load_pending_words` (loads `Shared::epochs`, another
  `load_full`). Each `load_full` writes the count of the loaded `Arc`. None of this can find anything.
- `Frame::snapshot` loads `Frame::state` and then clones `segments`, `committing` and `pending`: four counts.
- `SegmentRows::cell` calls `column_data(at)`, which is `SnapshotOption::load` (`load_full`) for the blocking reader
  and `Arc::clone` for `Pinned`: one count written and released **per cell**. `heap_at` does the same per string cell,
  after a binary search over the row-heap blocks.
- `FrameRows::next_row` calls `frame.len()` and then `frame.row()`: two views per row. `Frame::len` is
  `aw!(self.view()).map_or(0, ..)`: a view that fails counts as zero rows, so the iterator ends as if the dataframe
  were finished.
- `Shared::reload_from` ends with `self.committed.store(..)`; before it, under the writer of the words, it has loaded
  every heap word and stored the epochs.
- S3 as built (decision 166) made `search/page of 50` 0.70 and `search/time range` 0.70 of their time. R3 removes the
  same writes, so the same order of gain is expected; it is not measured.

## 1. Interfaces and data

### 1.1 R1: the `follows` flag

```rust
// src/store.rs
struct Shared<F: FsBase> {
    // ... existing fields ...
    /// Whether a read has to look for news of a writer first: true only in a read-only store whose manifest says the
    /// pending rows are mapped and the store is not sealed. A hint for `Frame::view`; `follows_writer` stays the
    /// authority for everything that holds a gate. It goes from true to false at most once and never back (I1).
    /// Stored by the holder of the reload gate (`reload_from`), after `committed`.
    follows: Arc<AtomicBool>,
}

pub struct Frame<F: FsBase = StdFs> {
    // ... existing fields ...
    /// `Shared::follows` of the store.
    follows: Arc<AtomicBool>,
}
```

Layout: the language's default; nothing depends on it.

### 1.2 R2: `View`

```rust
/// A consistent snapshot of a frame for one read or query: the state of the frame when it was taken, and how many rows
/// of its buffers could be read then.
struct View<F: FsBase> {
    state: Arc<FrameState<F>>,
    /// Readable rows of `state.committing` (0 without one).
    committing_rows: u64,
    /// Readable rows of `state.pending`.
    pending_rows: u64,
}

impl<F: FsBase> View<F> {
    fn segments(&self) -> &[Arc<Segment<F>>];                    // &self.state.segments
    fn committed_rows(&self) -> u64;                             // self.state.committed_rows
    fn committing(&self) -> Option<(&Arc<Pending>, u64)>;        // the buffer and `committing_rows`
    fn pending(&self) -> &Arc<Pending>;                          // &self.state.pending
    fn committing_rows(&self) -> u64;
    fn buffered_rows(&self) -> u64;                              // committing_rows + pending_rows
    fn len(&self) -> u64;                                        // committed_rows() + buffered_rows()
    fn locate(&self, row: u64) -> Option<(usize, u64)>;          // as today, over segments()
    fn buffer_row(&self, row: u64) -> Result<(&Arc<Pending>, u64, u64)>; // as today
}
```

`Clone` is written by hand (a derive would ask for `F: Clone`, as `FrameState` notes): it clones the one `Arc`.

### 1.3 R3: the block memo

```rust
// src/segment.rs
/// The blocks one read has at hand: the last column block it read of each column and the last row-heap block. Cells
/// of a block that is kept are read without touching the cache of the reader or any reference count. It belongs to
/// one read on one thread (`Cell`: it is not `Sync`), and holds at most `columns + 1` blocks besides what the cache
/// holds, for as long as the read runs.
pub(crate) struct BlockMemo {
    /// By column: the place (`block * columns + column`) and the data of the block kept for that column.
    columns: Box<[Cell<Option<(usize, Arc<ColumnData>)>>]>,
    /// The number and the bytes of the row-heap block kept.
    heap: Cell<Option<(usize, Arc<Vec<u8>>)>>,
}

impl BlockMemo {
    pub(crate) fn new(columns: usize) -> Self;

    /// Runs `f` on the column block at `at` of `column`: the kept one if it is that block, otherwise the one `fetch`
    /// gives, which is kept from then on. If `fetch` fails, what was kept stays kept and the error is returned.
    fn column<R>(&self, column: usize, at: usize, fetch: impl FnOnce() -> Result<Arc<ColumnData>>,
                 f: impl FnOnce(&ColumnData) -> R) -> Result<R>;

    /// The number of the row-heap block kept, if one is.
    fn heap_index(&self) -> Option<usize>;

    /// As `column`, for the row-heap block `index`.
    fn heap<R>(&self, index: usize, fetch: impl FnOnce() -> Result<Arc<Vec<u8>>>,
               f: impl FnOnce(&[u8]) -> R) -> Result<R>;
}

/// The rows of a segment read through a memo: what `with_blocks` hands to a read on a blocking file system.
pub(crate) struct Memoized<'a, S: SegmentRows> {
    rows: &'a S,
    memo: BlockMemo,
}
```

`SegmentRows` after the change (signatures; bodies in 2.3):

```rust
pub(crate) trait SegmentRows {
    fn index(&self) -> &Index;                                         // unchanged
    fn column_data(&self, at: usize) -> Result<Arc<ColumnData>>;       // unchanged: where blocks come from
    fn heap_block(&self, index: usize) -> Result<Arc<Vec<u8>>>;        // unchanged
    /// The memo of this read, if it has one. Without one every cell asks `column_data`.
    fn memo(&self) -> Option<&BlockMemo> { None }

    fn with_column<R>(&self, at: usize, f: impl FnOnce(&ColumnData) -> R) -> Result<R>;      // new, provided
    fn with_heap_at<R>(&self, offset: u64, f: impl FnOnce(&[u8]) -> R) -> Result<R>;        // new, provided
    fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)>;                          // provided, rewritten
    fn with_entry(&self, cell: u64, f: impl FnMut(&[u8]) -> Result<()>) -> Result<()>;      // provided, rewritten
    fn range(&self, column: usize, lo: u64, hi: u64) -> Result<Vec<u32>>;                   // provided, rewritten
    fn value(&self, schema: &Schema, words: &Words, row: u64, column: usize) -> Result<OwnedValue>; // rewritten
    fn write_string(&self, words: &Words, row: u64, column: usize, out: &mut impl bytes::BufMut) -> Result<bool>;
    fn row(&self, schema: &Schema, words: &Words, row: u64) -> Result<Vec<OwnedValue>>;     // unchanged
}
```

`heap_at` (which returns an `Arc`) is removed: its three callers move to `with_heap_at`.

Implementations in this unit: `SegmentReader<F: FileSystem>` (no memo, as today; kept because tests and
`RowSource for SegmentReader` use it), `Memoized<'_, S>` (delegates `index`, `column_data`, `heap_block` to `rows`,
`memo()` returns `Some(&self.memo)`), `Pinned<'_, F>` (gains a field `memo: BlockMemo`, `memo()` returns it).
`Memoized` and `Pinned` are the two things `with_blocks` hands to a read.

### 1.4 R4: `FrameRows`

```rust
pub struct FrameRows<'a, F: FsBase = StdFs> {
    frame: &'a Frame<F>,
    next: u64,
    /// Rows the dataframe had when it was last looked at; rows below it are read without looking again.
    known: u64,
    /// A view failed: the error was yielded and the iterator has ended.
    failed: bool,
}
```

State table of the iterator:

| State | Means | Entered by | Left by |
|---|---|---|---|
| reading (`next < known`) | rows known to exist remain | a view that found more rows | reaching `known` |
| at the end (`next >= known`, not `failed`) | every known row was yielded | start; reading the last known row | the next call takes a view: more rows lead to reading; none yields `None` (and stays here: a later call looks again, as today) |
| failed | a view returned an error | a view error at the end | never: every later call yields `None` |

## 2. Behaviour

### 2.1 R1

- B1. `Store::create_in` builds `follows` as `Arc::new(AtomicBool::new(false))` (a writable store).
- B2. `Store::open_from` builds it as `!writable && manifest.mapped && !manifest.sealed`, from the manifest it
  opens with, and gives every `Frame` a clone. `Store::create_frame` and `Shared::reload_from` give the frames they
  make a clone too.
- B3. `Shared::reload_from`, last statement before `Ok(true)`, after `self.committed.store(..)`:
  `self.follows.store(self.read_only && manifest.mapped && !manifest.sealed, Ordering::Release);`
- B4. `Frame::view`:

```rust
fn view(&self) -> Result<View<F>> {
    // A store that follows nobody has nothing to pick up: no upgrade of the store, no load of its cells.
    if !self.follows.load(Ordering::Acquire) {
        return self.snapshot();
    }
    let shared = self.shared.get().and_then(Weak::upgrade);
    // ... the rest as today ...
}
```

Why B4 returns what today's code returns when the flag is false (the equivalence argument, to sit above B4 as its
comment in short form):
- A writable store: `refresh` returns at once (`follows_writer` is false for `!read_only`) and `load_pending_words`
  returns at once (`!read_only`). Today's result is `snapshot()`.
- A read-only store whose manifest at open was sealed or not mapped: `refresh` returns at once; `open_epochs` gave no
  epoch, so `load_pending_words` finds no new word. Nothing ever calls `reload` on it (`Store::frame` and
  `frame_names` ask `follows_writer` first), so this never changes. Today's result is `snapshot()`.
- A following store that a reload found sealed: B3 stores `false` after the reload stored the emptied epochs, the
  loaded heap words, the frame states and `committed`, in that order. A reader that loads `false` (acquire, after
  the release store) sees all of them: its `snapshot()` is of the final state and every word of it is loaded.
  A reader that still loads `true` takes the old path, which is today's.

Ordering: `Release` in B3, `Acquire` in B4. The happens-before edge is from the stores of `reload_from` to the reads of
`snapshot`. The flag changes at most once (I1), so a change and change back cannot occur.

### 2.2 R2

`Frame::snapshot`:

```rust
fn snapshot(&self) -> Result<View<F>> {
    let state = self.state.load();
    let committing_rows = match &state.committing {
        Some(buffer) => buffer.rows()?,
        None => 0,
    };
    let pending_rows = state.pending.rows()?;
    Ok(View { state, committing_rows, pending_rows })
}
```

The order of the two `rows()` calls is today's (committing first). Every use of `view.segments`,
`view.committed_rows`, `view.committing`, `view.pending` and `view.pending_rows` in `src/store.rs` moves to the
accessor of 1.2; no logic changes. `search_unit`'s `match &view.committing { Some((buffer, rows)) => .. }` becomes
`match view.committing() { Some((buffer, rows)) => (buffer, rows, view.committed_rows()), .. }`.

### 2.3 R3

`BlockMemo::column` (and `heap`, the same with its own cell):

```rust
fn column<R>(&self, column: usize, at: usize, fetch: impl FnOnce() -> Result<Arc<ColumnData>>,
             f: impl FnOnce(&ColumnData) -> R) -> Result<R> {
    let cell = &self.columns[column];
    // Taken out for the call and put back after it: a call from inside `f` finds the cell empty and fetches, which
    // is correct and only slower, where a `RefCell` would panic.
    let data = match cell.take() {
        Some((kept, data)) if kept == at => data,
        other => match fetch() {
            Ok(data) => data,
            Err(e) => {
                cell.set(other);
                return Err(e);
            }
        },
    };
    let result = f(&data);
    cell.set(Some((at, data)));
    Ok(result)
}
```

`heap_index` takes the cell, reads the number, puts the cell back.

Provided methods of `SegmentRows`:

```rust
fn with_column<R>(&self, at: usize, f: impl FnOnce(&ColumnData) -> R) -> Result<R> {
    match self.memo() {
        // `at` is `block * columns + column`, and a segment with a column block has a column
        Some(memo) => memo.column(at % self.index().columns as usize, at, || self.column_data(at), f),
        None => Ok(f(&*self.column_data(at)?)),
    }
}

fn with_heap_at<R>(&self, offset: u64, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
    let corrupt = || Error::Corrupt("row heap offset");
    let blocks = &self.index().heap_blocks;
    let memo = self.memo();
    // the block that was read last holds most next entries: then no search
    let kept = memo.and_then(BlockMemo::heap_index).filter(|&i| {
        blocks.get(i).is_some_and(|(start, _)| *start <= offset) && blocks.get(i + 1).is_none_or(|(next, _)| offset < *next)
    });
    let i = match kept {
        Some(i) => i,
        None => blocks.partition_point(|(start, _)| *start <= offset).checked_sub(1).ok_or_else(corrupt)?,
    };
    let pos = usize::try_from(offset - blocks[i].0).map_err(|_| corrupt())?;
    let read = |block: &[u8]| if pos > block.len() { Err(corrupt()) } else { Ok(f(&block[pos..])) };
    match memo {
        Some(memo) => memo.heap(i, || self.heap_block(i), read)?,
        None => read(&self.heap_block(i)?),
    }
}

fn cell(&self, row: u64, column: usize) -> Result<(u64, bool)> {
    let index = self.index();
    if row >= index.rows || column >= index.columns as usize {
        return Err(Error::RowOutOfRange);
    }
    let block_rows = u64::from(index.block_rows);
    let i = (row % block_rows) as usize;
    self.with_column((row / block_rows) as usize * index.columns as usize + column, |data| (data.cells[i], data.is_null(i)))
}

fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    self.with_heap_at(cell.checked_sub(1).ok_or(Error::Corrupt("row heap offset"))?, |tail| f(tail))?
}
```

- `range` reads each block with `self.with_column(at, |data| { .. push matching rows .. })`.
- `value`: for a variable type that is not null, `self.with_heap_at(cell - 1 checked, |tail| decode_value(ty, null, cell, tail, words))?`; otherwise as today.
- `write_string`: `self.with_heap_at(.., |tail| crate::tokenizer::decode_with(words, tail, out).map(|_| ()))??; Ok(true)`.
- The kept-block test in `with_heap_at` selects exactly the block `partition_point` selects: the last block whose
  start is at or below `offset`. (Block starts ascend; for a damaged index with equal starts both pick the block
  whose successor starts above `offset`.)

`Pinned`:
- gains `memo: BlockMemo::new(reader.index.columns as usize)` in `Pinned::new`, and `fn memo(&self) -> Option<&BlockMemo> { Some(&self.memo) }`;
- its `with_entry` override keeps its rule and calls `with_heap_at`:

```rust
fn with_entry(&self, cell: u64, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let misses = self.misses.get();
    match self.with_heap_at(cell.checked_sub(1).ok_or(Error::Corrupt("row heap offset"))?, |tail| f(tail)) {
        Ok(result) => result,
        Err(_) if self.prefetch != Prefetch::Block && self.misses.get() != misses => Ok(()),
        Err(e) => Err(e),
    }
}
```

  A miss comes out of `fetch` (`heap_block` notes it and counts it), `BlockMemo::heap` returns it without calling `f`
  and without losing what it kept, so the rule "skip the entry, note the block" is unchanged.

`with_blocks`, blocking:

```rust
impl<F: FileSystem> SegmentReader<F> {
    pub(crate) fn with_blocks<R>(&self, _prefetch: Prefetch, mut read: impl FnMut(&Memoized<'_, Self>) -> Result<R>) -> Result<R> {
        read(&Memoized { rows: self, memo: BlockMemo::new(self.index.columns as usize) })
    }
}
```

`Memoized<'_, S>` implements `SegmentRows` (1.3) and `RowSource` (the four methods forwarding to `SegmentRows`, and
`skipped` forwarding to nothing: 0), exactly as `RowSource for SegmentReader` does today. The asynchronous
`with_blocks` is unchanged (it already hands out `&Pinned`).

Cost per cell of a kept block: one `Cell` take and set of 16 bytes and a comparison; no atomic operation. Cost when
the read moves to another block of the column: one `column_data` (today's cost, once per block instead of once per
cell). Memory: at most `columns` column blocks and one row-heap block per running read beyond `cache_bytes`
(with the defaults: `columns * 32 KiB + 1 MiB`).

### 2.4 R4

```rust
fn next_row(&mut self) -> Option<Result<Vec<OwnedValue>>> {
    if self.failed {
        return None;
    }
    if self.next >= self.known {
        match aw!(self.frame.view()) {
            Ok(view) => self.known = view.len(),
            Err(e) => {
                self.failed = true;
                return Some(Err(e));
            }
        }
        if self.next >= self.known {
            return None;
        }
    }
    self.next += 1;
    Some(aw!(self.frame.row(self.next - 1)))
}
```

`Frame::rows` builds `FrameRows { frame: self, next: 0, known: 0, failed: false }`; the constructor of the
asynchronous rows in `src/store/async_store.rs` (the one place besides `Frame::rows` that names the fields) the same.
An error of `frame.row` is yielded and the iteration goes on with the next row, as today. Only a failed *view* ends
it: after one, every later view would fail the same way, and a caller that filters errors out would loop for ever.

## 3. Invariants and failure analysis

- **I1.** `Shared::follows` is false at creation or goes from true to false once. Guaranteed by: only `reload_from`
  stores it (under the reload gate), with a value that is false exactly when the manifest is sealed or not mapped; a
  store whose `committed` says so is never reloaded again (`follows_writer` is false, and `refresh`, `Store::frame`
  and `frame_names` reload only when it is true).
- **I2.** A `BlockMemo` is used by one thread at a time. Guaranteed by the compiler: it holds `Cell`s, so
  `Memoized` and `Pinned` are not `Sync`, and `with_blocks` hands out a shared reference to a value it owns.
- **I3.** What a memo keeps is what the source would give: blocks of a segment are immutable, so a kept block is
  never stale.
- **I4.** A read never returns the result of an evaluation that missed a block (asynchronous path): unchanged, because
  every miss still goes through `Pinned::miss`.

No `unsafe` is added.

Race matrix (R1 is the only new shared access):

| Reader in `view` | Reload on another thread | Outcome |
|---|---|---|
| loads `follows == true` | not running | today's path |
| loads `true` | finds the store sealed, stores `false` later | the reader runs `refresh`, which may wait for nothing (it enters the reload gate only if it sees the superseded epoch) and takes a snapshot: today's behaviour |
| loads `false` | has stored `false` | `snapshot()` of the final state; all words loaded before the states were stored |
| loads `true`, the store is dropped | - | `Weak::upgrade` fails, `snapshot()`: today's behaviour |

Failures and their destinations:

| Failure | Destination |
|---|---|
| `fetch` fails in `BlockMemo::column` or `heap` | returned to the caller of the read; the memo keeps what it had |
| `f` panics inside a memo call | the entry taken out for the call is dropped with the unwinding; the read ends with the panic, as today |
| a view fails in `FrameRows` | yielded once as `Some(Err(e))`; then `None` (new: it was `None` at once) |
| a view fails in `Frame::len`, `is_empty`, `pending_rows` | still counted as 0: **not fixed here**, see the findings in `README.md` (the signatures return no `Result`) |

## 4. Integration

- `src/store.rs`: the field `follows` in `Shared` and `Frame` and the four places that build them (`create_in`,
  `open_from`, `create_frame`, `reload_from`); B3; `Frame::view`; `Frame::snapshot`; `View` and its uses
  (`Frame::len`, `pending_rows`, `row`, `value`, `write_string`, `sort_keys`, `search_unit`, `RowIds`); `FrameRows`.
- `src/store/async_store.rs`: the constructor of the asynchronous row cursor, if it names `FrameRows`' fields.
- `src/segment.rs`: `BlockMemo`, `Memoized`, the trait, `Pinned`, the blocking `with_blocks`; the tests that call
  `heap_at` or `column_data` directly keep `column_data` and use `with_heap_at` in place of `heap_at`.
- `src/store.rs` call sites of `with_blocks` need no change: their closures call trait methods
  (`rows.row(..)`, `SegmentRows::cell(blocks, ..)`, `query::evaluate(blocks, ..)`, `encode_index(.., rows, ..)`), which
  both `Memoized` and `Pinned` have.
- No manifest, configuration or build change. No format change.
- Existing users: `Frame::rows()` (and the asynchronous cursor) now yields `Err` once where a failed look for news of
  the writer used to end the iteration silently. `CHANGELOG.md`, under `## [Unreleased]`, "Fixed": "`Frame::rows`
  ended without an error when a read-only store failed to pick up a commit of its writer; it now yields that error
  and then ends."
- `DESIGN.md`: 16.7 gains a paragraph "A read keeps the block it is in" (the memo, its bound on memory); 16.2 gains
  one sentence on `follows`; 16.15 loses nothing. Decisions when built, with the figures of rule K: **169** (R1,
  replaces 165), **170** (R2, replaces 167), **171** (R3, replaces 166), **172** (R4). Mark 165 to 167 "replaced by"
  where they stand, as `CLAUDE.md` asks.
- `docs/TODO.md`: remove "The cached-block read of S3 again" when R3 is kept or reverted with figures.

## 5. Verification

Order of work: R2, R1, R3, R4 (R2 first: R1 and R4 then touch a smaller `view`).

Named figures of rule K (unit 01):

| Change | Figures |
|---|---|
| R1 | `readers 5 4 row sealed`, `readers 5 4 row writable`; `read/hydrate one random row` |
| R2 | `readers 5 4 row sealed`; `read/hydrate one random row` |
| R3 | `search/page of 50, sorted by id`, `search/time range (text bounds)`, `search/phrase 'in 5'`, `search/single char scan ':'`, `read/hydrate 100 consecutive rows`; `readers 5 4 page sealed` |
| R4 | `read/iterate 10,000 rows` |

Tests (all in the module they test; each line says what it guards):

- `store::tests::a_sealed_reader_takes_a_view_without_its_store` — R1: open read-only on a sealed folder, take a
  frame, drop the `Store`, read a row: it succeeds (it does today too) and `frame.follows` is false. Guards B2.
- `store::tests::a_follower_stops_following_when_the_writer_seals` — R1: a read-only store follows a mapped writer
  (`follows` true); the writer pushes, seals; the reader's next `len()` equals the writer's and `follows` is false;
  a later `row` of the last row succeeds, and a counting `FileSystem` shows that reads after that open no file.
  Guards B3. The order inside `reload_from` ("everything else, then the flag") is argued in 2.1 and cannot be
  provoked by a test: the gate below checks that the store of the flag is the last statement.
- `store::tests::a_writable_store_never_follows` — R1: `follows` is false after `create`, after `open`, and for a
  frame made by `create_frame`.
- The existing reader tests (`a reader process following a writer process`, the killed-writer test, the
  `..._keeps_its_snapshot` pair) are the characterization of R1 and R2: they must pass unchanged.
- `segment::tests::a_memo_gives_the_cells_the_reader_gives` — R3: for a segment of several blocks with nulls, every
  `cell`, `value` and `write_string` through `with_blocks` equals the same call on the bare `SegmentReader`, for rows
  in ascending, descending and alternating-block order. Guards the kept-block test of `with_heap_at`.
- `segment::tests::a_memo_survives_an_emptied_cache` — R3: `cache_limit` 0; a read of two rows of one block through
  one `with_blocks` decodes the block once (count the reads of the `MemFs`); two `with_blocks` calls decode it twice.
  Guards "the memo keeps the block for the call" and "not longer".
- `segment::tests::a_failed_fetch_keeps_what_was_kept` — R3: a `MemFs` that fails the read of block 1; read a cell of
  block 0, fail on block 1, read block 0 again: no new read of block 0.
- `store::tests::a_miss_is_loaded_and_retried` (existing, asynchronous) — must pass unchanged: I4.
- `store::tests::rows_yields_the_error_of_a_failed_view` — R4, **fails before the change**: a read-only follower
  over a `FileSystem` that fails `read` of the manifest once the writer has committed; `rows()` yields the rows it
  knew, then `Some(Err(Error::Io(_)))`, then `None`.
- `store::tests::rows_sees_rows_pushed_while_it_iterates` — R4: push 3 rows, iterate 3, push 2 more, the same
  iterator yields them, then `None`; a later push makes it yield again. Guards the "at the end" state.

Checkers: `just miri` (the group `segment` runs the `bare_reader` tests; add `a_memo_gives_the_cells_the_reader_gives`
with a `MemFs` segment so Miri runs it, sized under `cfg!(miri)` to 2 blocks of 16 rows). No new atomics protocol
beyond one flag: no loom model; say so in the record. Not testable here: Windows (type-check with
`cargo xwin check --target x86_64-pc-windows-msvc`).

## 6. Gates

- `just verify` after each of R1 to R4; `just miri` after R3.
- `rg -n 'heap_at\(' src` finds only `with_heap_at`: a hit on a bare `heap_at` means a caller still clones the block.
- `rg -n 'Weak::upgrade' src/store.rs` finds it in `Frame::view` only *after* the `follows` test; a hit before it
  means R1 was undone.
- `rg -n -A1 'self\.follows\.store' src/store.rs` shows `Ok(true)` on the line after it: a statement between the two
  means something is stored after the flag, which the argument of 2.1 does not allow.
- No machine check exists for "no shared count per cell"; the figures of rule K are its evidence.
