# Unit 07: two small fixes found while reading

**Status:** specified, not built. Nothing here was compiled or run.

**Scope.** F1: `Store::lookup_word` of a sealed store finds a word through the chains of the word store, not by a
binary search of the word table. F2: a read-only store that reloads reads the new end of `heap.bin`, not the whole
file. Two commits. Neither changes a result, the public surface or a format.

**Decisions it rests on.** User, 2026-12-03: "you can suggest performance improvement as well as bug fixes if you
happen to find it"; decision 163 ("Internal only"), kept.

**Depends on:** unit 01 for F1's figure. **Owns:** `Store::lookup_word`, `Shared::reload_from` (its heap read),
`decode_heap`, `StoreFs::read_heap` in `src/store.rs`.

**Facts** (commit `718df0a`):
- `Store::lookup_word`: `match s.word_table.get() { Some(table) => table.lookup(&s.words, word), None => s.words.lookup(word) }`.
  `WordTable::lookup` is a binary search that compares texts through `Words::get` at every step; `Words::lookup` is
  one hash and a short chain. A sealed store has loaded every heap word into `Words` at open (`StoreFs::load_heap`),
  so both find the same ordinal. `query::prepare` already uses `Words::lookup` in every store.
- `Shared::reload_from`, when the store has fewer words than the manifest (`Plan::Fresh`, `have < manifest.heap_words`:
  the reader missed the epochs through which it would have got them), calls `read_heap(path, manifest.heap_bytes)`,
  which reads the file from byte 0, and `decode_heap`, which checks and decompresses every block, and keeps the
  words from ordinal `have` on. The cost grows with the vocabulary of the folder, for every such reload.
- Every commit appends whole heap records after the committed length (`StoreFs::append_heap`), so a manifest's
  `heap_bytes` is always the end of a record, and the records after it start at ordinal `heap_words` of that
  manifest.
- `Shared::committed` of a read-only store is the manifest it last took (`reload_from` stores it last).

## 1. Interfaces and data

```rust
// src/store.rs

/// Checks the heap records in `records` (the bytes of `heap.bin` from a committed length on, without the magic) and
/// hands every word to `each` with its ordinal, the first being `first`; the last must be `committed_words - 1`.
fn decode_heap_records(records: &[u8], first: u32, committed_words: u32, each: impl FnMut(u32, &str) -> Result<()>) -> Result<()>;

/// As today, over the whole file: `decode_heap_records(&bytes[8..], 0, committed_words, each)`.
fn decode_heap(bytes: &[u8], committed_words: u32, each: impl FnMut(u32, &str) -> Result<()>) -> Result<()>;
```

```rust
// trait StoreFs (io_impl!)
/// Reads the bytes `from..to` of `heap.bin`, both committed lengths (`8 <= from <= to`). The magic is not read:
/// the open checked it.
fn read_heap_tail(&self, path: &Path, from: u64, to: u64) -> Result<Vec<u8>>;
```

## 2. Behaviour

- **F1.** `Store::lookup_word` ends with `s.words.lookup(word)` in every store. The refresh before it stays.
- **F2.** In `reload_from`, the `heap` of `Plan::Fresh` with `have < manifest.heap_words`:

```text
H1. known = self.committed.load();  (from, first) = (known.heap_bytes, known.heap_words)
H2. if manifest.heap_bytes < from or manifest.heap_words < first:
        return Err(Corrupt("the manifest lost heap words"))        // a heap only grows
H3. bytes = read_heap_tail(heap.bin, from, manifest.heap_bytes)
H4. decode_heap_records(&bytes, first, manifest.heap_words, |ordinal, word| keep it if ordinal >= have)
```

  `read_heap_tail`: open for reading; `stat().len < to` is `Error::Corrupt("heap file header or length")` (today's
  message for a short file); `read_exact_at(from, to - from)`. `from == to` reads nothing and returns an empty
  buffer without opening the file.
- `have >= first` always: the store holds at least the heap words of the manifest it took. The words between `first`
  and `have` are decoded and dropped, as today's code drops everything below `have`.
- `decode_heap_records` is today's loop of `decode_heap` with `ordinal` starting at `first`.
- Cost of such a reload: the records written since the manifest the reader had, in place of the whole heap.

## 3. Invariants and failure analysis

- **I1.** `Committed::heap_bytes` and `heap_words` of a read-only store are those of one manifest, so `from` is the
  end of a record and `first` the ordinal of the next. Guaranteed by `reload_from` storing `committed` whole.
- **I2.** A word gets the ordinal it has in the file: H4 counts from `first`, and the final count must equal
  `manifest.heap_words` (`decode_heap_records` returns `Corrupt("heap word count")` otherwise), so a tail that does
  not start where the manifest says is refused.

Input matrix for F2 (the file and the manifest come from disk):

| Input | Outcome |
|---|---|
| a manifest whose heap is shorter than the one before | `Corrupt("the manifest lost heap words")` |
| `heap.bin` shorter than the manifest says | `Corrupt("heap file header or length")` |
| a damaged record in the tail | `Corrupt("heap block checksum")` and the others of `decode_heap`, unchanged |
| a damaged record **below** `from` | not read by this reload (it was checked when it was loaded; `Store::verify` reads the whole file) |
| a tail whose records hold more or fewer words than the manifest says | `Corrupt("heap word count")` |

Failures and their destinations: all returned by the read that triggered the reload, as today.

## 4. Integration

- `src/store.rs` only: the four functions named in "Owns". `load_heap` and `Store::verify` keep calling `read_heap`
  and `decode_heap` (the whole file).
- Nothing breaks; no migration; no document describes either behaviour, so only `CHANGELOG.md` ("Changed": a reader
  that falls behind reads only the new words) and `DESIGN.md` 14.7 (one sentence) change. Decisions when built:
  **183** (F1), **184** (F2).

## 5. Verification

- F1 figure of rule K: a new benchmark `read/lookup_word (sealed)` (`store.lookup_word("rejected")` on
  `committed()`), added in a commit before F1.
- F2 has no benchmark: its test counts bytes.
- `store::tests::lookup_word_agrees_with_the_word_table` — F1: for every word of a sealed store and for ten words it
  does not hold, `lookup_word` equals `WordTable::lookup`.
- `store::tests::a_reload_reads_only_the_new_words` — F2, **fails before the change**: a writer in
  `PendingMode::Mapped` commits 3 times, each with new words; a read-only store over a counting `FileSystem` is
  opened after the first commit and is made to miss the epochs in between (it reads nothing while the writer
  commits twice; the writer removes the old epoch files). Its next read reloads. Assert: every word reads back
  right, and the bytes read from `heap.bin` during the reload are at most `manifest.heap_bytes - (heap_bytes at its
  open)`.
- `store::tests::a_heap_that_shrank_is_corrupt` — H2: a manifest written by hand with a smaller `heap_words`.
- Existing reader tests pass unchanged (the reader process following a writer process; the killed writer).

## 6. Gates

`just verify`. `rg -n 'word_table' src/store.rs` shows no use inside `lookup_word`: a hit means F1 was undone. No
other machine check: F2 is guarded by its test.
