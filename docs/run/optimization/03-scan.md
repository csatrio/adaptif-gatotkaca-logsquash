# Unit 03: query evaluation that does less work

**Status:** specified, not built. Nothing here was compiled or run.

**Scope.** Six changes to how a query is evaluated (`src/query.rs`, `Frame::search_page` and `Frame::count` in
`src/store.rs`, one method of `RowSource`), each one commit under rule K of unit 01. Every one returns exactly the
rows it returns today, in the same order. Out of scope: the index file format (posting lists with skip pointers would
need one), substring search, new query kinds.

**Decisions it rests on.**
- User, 2026-12-03: "improve algorithm efficiency, you are free to propose anything that will improve either
  SCALABILITY, or PERFORMANCE".
- User (decision 163): no public API or format change. Kept: nothing public changes.
- Mine: the thresholds of E2 and E4 (part 1). Each is delegated with bounds, because no value of them changes a
  result.

**Depends on:** unit 01 (figures); unit 02 is built first (both edit `SegmentRows` in `src/segment.rs`; E1 and E2 read
cells through the memo of R3, and are correct without it). **Owns:** `evaluate`, `row_matches`, `row_symbols` in
`src/query.rs`; `tokenizer::symbols`; `Frame::search_page`, `Frame::count`.

**Facts** (commit `718df0a`):
- `query::evaluate` turns every `Range` filter into a list with `RowSource::range`, which decodes each column block of
  the segment that its minimum and maximum do not rule out, then intersects it with the posting lists.
- It reads the posting lists of every filter before it looks at any other: a segment that a `Range` rules out whole is
  found empty only after its posting lists were decoded.
- `row_matches` calls `row_symbols`, which calls `tokenizer::symbols`: a new `Vec<Symbol>` for every row and every
  scan filter. `Prepared::Equals` on text decodes the row into a new `Vec<u8>`.
- For a case-insensitive word scan it calls `caseless::default_case_fold_str` (a new `String`) for every word symbol
  of every row; for a case-insensitive single character, `x.to_string()` and a fold for every character symbol.
- The cell of a string is the offset of its row-heap entry plus one, in every source (`SegmentRows::with_entry`,
  `BufferSource::with_entry`, `MappedSource::with_entry`): two rows of one source with the same non-null cell have
  the same entry. Whole-string dedup makes this common (`DESIGN.md` 6.4); `index::build_index` already relies on it
  (its `entries` map by cell).
- `Frame::search_page` sorts every match (`keyed.sort_by`) and then keeps `offset..offset + limit`.
- `Frame::count` calls `search_unit`, which maps every match to its global row number in a new `Vec<u64>`, and takes
  its length.
- `adaptif-gatotkaca-utils` 0.17.1 has `FastU64Map<V>` (`src/fast_hashmap.rs`): a `HashMap<u64, V>` that uses the key
  as its hash. The crate is already a dependency.
- Baseline on this machine (`baseline-quick.txt`): `search/phrase` 56.7 ms and `search/single char scan` 54.0 ms for
  100,000 rows, about 550 ns a row; `search/page of 50` 0.83 ms; `search/word + equals + range` 0.51 ms.

## 1. Interfaces and data

```rust
// src/query.rs

/// A `Range` filter is checked row by row, not turned into a list, when the smallest list an index gave has at most
/// `rows / RANGE_CHECK_DIVISOR` rows. Any value from 4 to 64 gives the same results; 16 is the starting point.
const RANGE_CHECK_DIVISOR: u64 = 16;
/// Most verdicts a scan filter remembers per source (E4). Any value gives the same results.
const VERDICT_ENTRIES: usize = 1 << 16;
/// After this many lookups a scan filter gives its verdict memo up unless at least one lookup in
/// `VERDICT_MIN_HIT_DIVISOR` was a hit. Any values give the same results.
const VERDICT_TRIAL: u32 = 4096;
const VERDICT_MIN_HIT_DIVISOR: u32 = 8;

/// What one evaluation reuses from row to row. One per call of `evaluate`; never shared.
struct Scratch {
    /// The symbols of the row being looked at.
    symbols: Vec<Symbol>,
    /// The decoded text of the row being looked at (`Equals` on text).
    text: Vec<u8>,
    /// By scan filter (its position in `scans`): what was decided for a cell.
    verdicts: Vec<Verdicts>,
    /// Case-insensitive scans: whether the fold of a word (key: its ordinal) or of a character (key:
    /// `1 << 32 | code point`) equals the fold of the query word. At most `VERDICT_ENTRIES` entries.
    folds: FastU64Map<bool>,
}

/// The verdicts of one scan filter for the cells of one source.
struct Verdicts {
    /// Key: the cell, mixed (`cell.wrapping_mul(0x9E37_79B9_7F4A_7C15)`; the multiplier is odd, so distinct cells have
    /// distinct keys). The mix is needed because the map uses the key as its hash and cells are small numbers.
    known: FastU64Map<bool>,
    lookups: u32,
    hits: u32,
    /// The trial ended with too few hits: the filter decides every row by itself from here on.
    off: bool,
}
```

```rust
// src/query.rs, trait RowSource: one method added, with a default
/// Whether a non-null cell of `column` in `lo..=hi` can exist, by what the source knows without reading a block.
/// `true` when it cannot tell. `false` is a promise: `range(column, lo, hi)` would be empty.
fn may_match_range(&self, _column: usize, _lo: u64, _hi: u64) -> bool {
    true
}
```

```rust
// src/segment.rs, trait SegmentRows: provided
fn may_match_range(&self, column: usize, lo: u64, hi: u64) -> bool {
    let index = self.index();
    let columns = index.columns as usize;
    if column >= columns {
        return true; // `range` reports the error
    }
    index.column_blocks.iter().skip(column).step_by(columns).any(|b| b.non_null > 0 && b.max >= lo && b.min <= hi)
}
```

`RowSource for Memoized`, `RowSource for Pinned` and `RowSource for SegmentReader` forward `may_match_range` to
`SegmentRows`. The pending sources (`BufferSource`, `MappedSource`, `PendingSource`) keep the default.

```rust
// src/tokenizer.rs
/// [`symbols`] into a buffer the caller reuses: `out` is cleared first. On an error `out` holds the symbols before it.
pub(crate) fn symbols_into(stream: &[u8], out: &mut Vec<Symbol>) -> Result<()>;
```

`symbols` (public, unchanged signature) becomes `let mut out = Vec::new(); symbols_into(stream, &mut out)?; Ok(out)`.

## 2. Behaviour

### 2.1 `evaluate` (E1, E2)

```text
evaluate(src, index, words, filters):
  V1. if any filter is Nothing: return []
  V2. for each Range{column, lo, hi}: if !src.may_match_range(column, lo, hi): return []          (E1)
  V3. lists = [], scans = [], ranges = []
      for each filter, in the order of the query:
        WordMulti, Phrase, Equals: as today (a posting list into `lists`, or the filter into `scans`;
                                   a Phrase always also goes into `scans`)
        WordSingle: into `scans`
        Range: into `ranges`
        after a list was pushed: if it is empty: return []                                        (E1)
  V4. smallest = the length of the shortest list in `lists`, if there is one
      check_ranges = smallest exists and smallest * RANGE_CHECK_DIVISOR <= src.row_count()        (E2)
      if !check_ranges: for each Range in `ranges`, in order: push src.range(column, lo, hi)? onto `lists`;
                        if it is empty: return []
  V5. lists.sort_by_key(len); candidates = all rows if `lists` is empty, else the intersection, as today
  V6. if check_ranges: for each Range in `ranges`:
          candidates.retain(row => { (cell, null) = src.cell(row, column)?; !null && lo <= cell && cell <= hi })
      (written as a loop that returns the error of `cell`; `retain` cannot)
  V7. the scan filters over `candidates`, as today, through 2.2
  return candidates
```

- V2 and the early returns of V3 and V4 return before anything is asked of an asynchronous source, so nothing is
  noted as missing and `with_blocks` uses the empty result: correct, because the result is empty whatever the blocks
  hold.
- V6 on a `Pinned` whose column block is missing: `cell` fails with the miss, `evaluate` returns the error,
  `with_blocks` loads the column (`Prefetch::Column`) and evaluates again: the existing protocol.
- A `Range` checked in V6 gives the rows `range` would have left after the intersection: both keep a row exactly when
  its cell is not null and lies in `lo..=hi`.
- With only `Range` filters (`lists` empty) nothing changes: V4 materialises them, as today.

### 2.2 The scan filters (E3, E4, E5)

`evaluate` makes one `Scratch` (`verdicts` gets one `Verdicts` per scan filter) and passes `&mut Scratch` and the
position of the filter to `row_matches`.

```text
row_matches(src, words, filter, position, row, scratch) -> Result<bool>:
  M1. Equals with Target::Null or Target::Cell, and Range: as today (no row heap, no memo)
  M2. (cell, null) = src.cell(row, column)?;  if null: return false
  M3. v = &mut scratch.verdicts[position]
      if !v.off:
          v.lookups += 1
          if let Some(known) = v.known.get(mix(cell)): v.hits += 1; return known
          if v.lookups == VERDICT_TRIAL && v.hits < VERDICT_TRIAL / VERDICT_MIN_HIT_DIVISOR:
              v.off = true; v.known = empty (its memory is given back)
  M4. skipped = src.skipped()
      verdict = decide(src, words, filter, cell, scratch)?        // 2.3
  M5. if src.skipped() == skipped && !v.off && v.known.len() < VERDICT_ENTRIES: v.known.insert(mix(cell), verdict)
  return verdict
```

- M5 does not remember a row the source could not look at (`skipped` moved): its `false` means "not decided".
- The memo is per source and per call of `evaluate`: a cell means an entry only inside one source.
- `Target::Text`'s null test, today inside the `Equals` arm, is M2.

### 2.3 `decide`

`decide` reads the entry once, into the scratch buffers, and applies the filter:

- `WordMulti`, `WordSingle`, `Phrase`: `src.with_entry(cell, |tail| symbols_into(tail, &mut scratch.symbols))?`.
  If the source skipped the entry (`src.skipped()` moved) the buffer is whatever the last row left: return `false`
  without looking at it (today's `found == None`).
  - `WordMulti`, not `ci`: any `Symbol::Word(o)` with `Some(o) == ordinal`.
  - `WordMulti`, `ci`: any `Symbol::Word(o)` for which `fold_equals(o as u64, || words.get(o))` is true.
  - `WordSingle`, not `ci`: any `Symbol::Char(x)` with `x == c`.
  - `WordSingle`, `ci`: any `Symbol::Char(x)` with `x == c`, or `fold_equals(1 << 32 | x as u64, || Some(x.to_string()))`.
    (Today every character is folded; `x == c` implies equal folds, so the shortcut changes no verdict.)
  - `Phrase`: `scratch.symbols.windows(syms.len())` compared as today.
- `fold_equals(key, text)`: look `key` up in `scratch.folds`; on a miss compute
  `text().is_some_and(|w| caseless::default_case_fold_str(&w) == *folded)`, insert it if the map has fewer than
  `VERDICT_ENTRIES` entries, and return it. A word the store does not have (`words.get` is `None`) is `false`, as
  today.
- `Equals` with `Target::Text`: `scratch.text.clear()`, then
  `src.with_entry(cell, |tail| decode_with(words, tail, &mut scratch.text).map(|_| ()))?`, then
  `scratch.text == text.as_bytes()`; `false` if the source skipped the entry.

Cost: no allocation per row once the buffers have grown. With the memo on, one map lookup per row; with it off after
the trial, one branch.

### 2.4 `Frame::search_page` (E6)

After `keyed` is built (the keys zipped with the rows), with `cmp` the comparator of today's `sort_by`:

```rust
let wanted = page.offset.saturating_add(page.limit);
if wanted == 0 {
    keyed.clear();
} else if wanted < keyed.len() {
    // the first `wanted` of the order, in any order, then only those are sorted
    keyed.select_nth_unstable_by(wanted - 1, cmp);
    keyed.truncate(wanted);
}
keyed.sort_by(cmp);
```

`cmp` is a total order with no ties (it ends with the row number, which is unique), so the first `wanted` elements
are the same set and order as after a full sort. `total` is taken before, as today. Cost: O(matches + wanted log
wanted) in place of O(matches log matches).

### 2.5 `Frame::count` (E7)

A method `count_unit(&self, view, prepared, unit) -> Result<Option<u64>>` beside `search_unit`, in the same
`io_impl!` block, with the same three cases; it returns the length of what `query::evaluate` gives without mapping
the rows. `count` sums it. `search_unit` is unchanged. The two share the choice of buffer and row count through a
private helper so that the cases are written once: its shape is the implementor's, bounded by "no behaviour of
`search_unit` changes".

## 3. Invariants and failure analysis

- **I1.** `evaluate` returns, for every source and every list of filters, the rows it returns at commit `718df0a`, in
  ascending order. Guarded by the differential test of part 5.
- **I2.** A verdict is remembered only for a non-null cell of a string column and only when the source looked at the
  entry. Guaranteed by M1, M2 and M5.
- **I3.** `may_match_range` returning `false` implies an empty `range`: both read the same `min`, `max` and
  `non_null` of the same blocks.
- **I4.** The memory of one evaluation is bounded: `VERDICT_ENTRIES` entries per scan filter and for the folds (about
  1 MiB each at 16 bytes an entry; the exact figure is the map's), plus the longest row.

No `unsafe`, no shared state: `Scratch` lives on the stack of one call.

Input matrix (what a damaged file or a hostile query can do here):

| Input | Outcome |
|---|---|
| a block whose `min` or `max` is wrong (damaged segment index that passed its checksum: not possible without a matching checksum; a file written by other code) | `may_match_range` and `range` agree with each other, since both trust the same fields: the result is what today's code gives for that file |
| a symbol stream that is cut off | `symbols_into` returns `Error::Corrupt`, as `symbols` does; nothing is remembered for the cell |
| a query with thousands of scan filters | one `Verdicts` each, empty until used; memory grows with the filters the caller sent, as `Prepared` does today |
| `page.offset + page.limit` overflows | `saturating_add`: `wanted` is `usize::MAX`, larger than the matches: a full sort, as today |
| `page.limit == 0` | an empty page with the right `total`, as today |

Failures and their destinations: every error of `src.cell`, `src.with_entry`, `symbols_into`, `decode_with` is
returned to the caller of `evaluate` with `?`, as today. Nothing is caught or defaulted.

## 4. Integration

- `src/query.rs`: `RowSource::may_match_range`; `evaluate` (2.1); `row_matches`, `decide`, `Scratch`, `Verdicts`
  (2.2, 2.3); `row_symbols` goes. `use adaptif_gatotkaca_utils::FastU64Map;`.
- `src/segment.rs`: `SegmentRows::may_match_range` and the three forwards.
- `src/tokenizer.rs`: `symbols_into`; `symbols` calls it.
- `src/store.rs`: `search_page` (2.4); `count`, `count_unit` (2.5); `impl RowSource for PendingSource` needs no
  change (the default).
- `src/pending_stub.rs`: no change (the default method).
- `DESIGN.md` 6.5 ("Search and filters"): a paragraph per kept change; section 10's row of
  `adaptif-gatotkaca-utils` gains "`FastU64Map` (the verdict memo of a scan, `query.rs`)". Decisions when built, with
  the figures: **173** (E1, E2), **174** (E3 to E5), **175** (E6, E7).
- Nothing breaks for existing users; no migration. `CHANGELOG.md`: one "Changed" line per kept change, with its
  figure.

## 5. Verification

Order of work: E3, E4, E5 (the scan path), then E1, E2, then E6, E7. Named figures of rule K:

| Change | Figures |
|---|---|
| E3 (scratch buffers) | `search/phrase 'in 5'`, `search/single char scan ':'`, `scan/word 'rejected' (no index)` |
| E4 (verdict memo) | `scan/equals level = ERROR (no index)` (better); `search/phrase 'in 5'`, `scan/word 'rejected' (no index)` (not worse: their cells are nearly all distinct, so they measure what the trial costs) |
| E5 (fold memo) | `scan/word, case-insensitive (no index)` |
| E1 (early returns) | `search/word + one hour (10 segments)` |
| E2 (range as a check) | `search/word 'user7' + whole-day range`, `search/word + equals + range` |
| E6 (top of the order) | `search/page of 50, sorted by id` |
| E7 (count) | `search/equals level = ERROR`, `search/word in JSON 'line'` |

Tests:

- `query::tests::evaluation_agrees_with_a_filter_over_the_rows` — I1, the load-bearing one. A property test
  (`proptest`, as the crate's round-trip tests): rows of the benchmark schema with levels from 3 values, messages
  from a pool of 20 (so cells repeat) mixed with unique ones, and nulls; random queries of one to three filters of
  every kind, with and without an index, over (a) a `DataFrame` buffer and (b) a written segment. The expected rows
  come from a plain loop that decodes every row to `OwnedValue` and applies the filter's definition to the text.
  It carries `#[cfg_attr(miri, ignore = "a proptest over real files")]`.
- `query::tests::a_verdict_is_not_remembered_for_a_skipped_entry` — I2: a `RowSource` of the test whose `with_entry`
  skips the first call for a cell and counts it in `skipped`; two rows with that cell; the second row is decided by
  reading the entry, not from the memo.
- `query::tests::the_memo_gives_up_on_distinct_cells` — E4: 5,000 rows with distinct cells; after the evaluation the
  filter's `Verdicts` is `off` and holds nothing (reached through a test-only return of the `Scratch`).
- `query::tests::a_range_that_no_block_holds_reads_no_posting_list` — E1, written to fail before the change: an index
  whose `postings` the test counts (a segment plus a `SegmentIndex`; count through `RowSource` calls: the source of
  the test counts `cell`, `range` and `with_entry` calls and asserts all three are 0).
- `query::tests::a_small_list_checks_the_range_row_by_row` — E2: 10,000 rows, a word with 3 matches, a range that
  holds every row: `range` of the counting source is called 0 times, `cell` 3 times; with a word of 5,000 matches,
  `range` once.
- `store::tests::a_page_is_the_same_slice_of_the_full_order` — E6: for every `(offset, limit)` in
  `{0, 1, 7, n - 1, n, n + 5} x {0, 1, 7, n, usize::MAX}`, ascending and descending, with nulls, the page equals the
  slice of the fully sorted list (the reference sorts with the same comparator in the test).
- `tokenizer::tests::symbols_into_clears_and_matches_symbols` — E3.
- Existing: every search test of `store::tests` and the ground-truth tests pass unchanged; they are the
  characterization.

The asynchronous path: `store::tests::a_miss_is_loaded_and_retried` and the cold-scan test (three rounds, `GOTCHAS.md`)
must pass unchanged. Add `store::tests::a_cold_scan_with_a_checked_range_still_takes_three_rounds` for V6 on a
`Pinned` (the counter `SegmentReader::evaluations` is at most 3 for one segment).

Not testable here: speed on a real corpus. `cargo run --release --example search_corpus` on `scratch/` is the check
when the corpus is present; say whether it was run.

## 6. Gates

- `just verify`. No Miri or loom run is needed: no atomics, no `unsafe`, no thread.
- `rg -n 'default_case_fold_str' src/query.rs` finds it in `prepare` and in `fold_equals` only: a hit inside a loop
  over symbols means E5 was undone.
- `rg -n 'fn symbols\b|symbols\(' src/query.rs` finds no call of `symbols(` (only `symbols_into`): a hit means a row
  allocates again.
