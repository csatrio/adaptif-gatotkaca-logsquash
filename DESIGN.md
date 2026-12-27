# Log Squasher

A library that stores logs in a compact binary dataframe. Strings are compressed by word-level deduplication, compact symbol encoding and block compression, and the stored logs can be searched and hydrated easily, for viewing in a web app.

## 1. Scope and Principles
- **Library only** (Q85). The web app reads data through a Rust server that calls the HTTP/JSON API (Q81); the server and the web app are **separate projects** that use this library. This repo provides the library API, including an optional JSON output feature for them. No CLI and no log-file ingestion format; callers build rows through the API. Date/time values can also be parsed from text (6.2).
- **Priorities, in order:** (1) file size (target <= 30% of the raw text); (2) ease of rehydration, search and viewing. Insert throughput is not a goal.
- **Compression pipeline:** word-level string deduplication -> compact varint symbols -> zstd on every block.
- **Hash:** xxh3-64. On a hash hit the stored bytes are compared with the candidate; if they differ, the word is re-hashed with a salt (see 5.3). *(Since 0.4.0 words that share a hash share a chain instead, and there is no salt: 16.9.)*
- **Lossless.** Hydrating a row returns exactly the values that were inserted.

## 2. Glossary
| Term | Meaning |
|------|---------|
| Word | A unit produced by the splitter (4.1), also called a token in logs. |
| Ordinal | The index of a unique multi-character word in the heap, in first-seen order. |
| Symbol | One varint in a string's symbol stream (4.3): a word ordinal, a single character, or an inline run. |
| Heap | Per-folder, append-only store of unique words, in ordinal order (5.1). |
| Dictionary | In-memory map from `hash(word, salt)` to ordinal, persisted across sessions (5.2). Since 0.4.0 it is the chain table of `Words`, with no salt (16.9). |
| Row heap | Per-segment, append-only store of symbol streams and blobs (6.4). |
| Segment | One file of up to 100,000 rows of a dataframe (6.3). |
| Block | A compressed unit inside a file (a run of heap words, 4096 rows of one column, or about 1 MiB of row heap). |
| Folder / generation | A store directory holding a manifest, the heap/dictionary and dataframe segments. A new one starts when the dictionary is full (7). |

## 3. Components
```
 &str ──► Splitter ──► words / runs ──► Tokenizer ──► Symbol stream ──► Row heap (per segment)
                                          │  ▲
                                          ▼  │
                                  Dictionary ──► Heap   (shared by all segments of a folder)
```
The Heap and Dictionary are shared by all dataframe segments of one folder. Since 0.4.0 they are one structure in memory, `Words`, which any number of threads read without a lock while one writer adds to it (16.9).

## 4. Tokenizer

### 4.1 Word splitting
An input string (`&str`, valid UTF-8) is split into words:
- a maximal run of alphanumeric characters (Unicode `char::is_alphanumeric`) is one word;
- every other character (space, comma, punctuation, control character, line ending, ...) is its own single-character word.

**Maximum word length:** an alphanumeric run longer than 64 characters (and not stored inline, see 4.2) is split into consecutive 64-character chunks, each its own word.

**Escape-aware splitter (per column):** a column may be flagged `json_escapes`. In such a column a backslash plus the next character (`\n`, `\"`, `\\`, `\t`, ...) is one two-character word, and `\u` plus four hex digits is one six-character word. This stops JSON escapes from gluing onto the following word (`\nfoo` would otherwise become `\` + `nfoo`). The default splitter (without the flag) keeps the plain rules, so Windows paths such as `C:\Users` are not broken up.

Concatenating all words in order reproduces the original string exactly. Splitting is behind a `Splitter` trait; the default and escape-aware splitters are built in, and callers may supply their own (it must be lossless). The calls are generic in the splitter, with no trait object (decision 189); `ColumnSplitter` is the one chosen at run time by a column's `json_escapes` flag. The splitter id and parameters are recorded in the folder's manifest, and opening a folder with a different splitter is an error.

### 4.2 Inline runs (UUID, hex, base64, opaque)
Some runs are never worth a dictionary entry because each occurs once. The tokenizer scans left to right and, before splitting words, checks for these runs. They are stored inline in the symbol stream and skip the dictionary. Checks are made in this order:
1. **UUID:** a hyphenated 8-4-4-4-12 hex group of 36 characters, bounded by non-alphanumeric characters (or the string ends), with all letters in one case. Stored as 16 bytes.
2. **Base64 run:** a maximal run of at least 64 characters of the base64 alphabet (standard `+/` or URL-safe `-_`, optional `=` padding), not followed by a letter or digit (one outside ASCII would make it part of a longer word; decision 196), whose Shannon entropy is at least 4.5 bits per character, that decodes successfully and **re-encodes to exactly the same text**. Stored as its decoded bytes (25% smaller). The alphabet and padding variant are recorded in the symbol. A run that does not round-trip is not treated as base64.
3. **Hex run:** an alphanumeric run of at least 16 characters, an even number of them, that is all hex digits with letters in one case (a git SHA, a hash). Stored as bytes (half the size).
4. **Opaque run:** an alphanumeric run of at least 24 characters whose **Shannon entropy is at least 4.0 bits per character** (Q87) and which is not already in the dictionary. Stored raw, inline, with no dictionary entry and no 64-character chunking.

A run that is already in the dictionary is always emitted as an ordinal. All thresholds (64, 4.5, 16, 24, 4.0) are `TokenizerOptions` settings; the entropy values are first guesses to be calibrated on the corpus. A failed base64 candidate is remembered so a long non-base64 run is scanned only once.

### 4.3 Symbol encoding
A string becomes a stream of varints (LEB128). The low 2 bits of each value are a tag:

| Tag | Meaning | Value layout |
|-----|---------|--------------|
| `00` | word ordinal (multi-character word in the heap) | `ordinal << 2` |
| `01` | single character | `code_point << 2 \| 1` |
| `10` | inline opaque run | `byte_length << 2 \| 2`, followed by that many bytes of the original text |
| `11` | inline decoded run | `((decoded_length << 3 \| variant) << 2) \| 3`, followed by the decoded bytes. `variant` 0-3: base64 standard padded / standard unpadded / URL-safe padded / URL-safe unpadded; 4-5: UUID lower / upper case; 6-7: hex lower / upper case |

Common punctuation, spaces and newlines fit in 1-2 bytes; ordinals below 32 take 1 byte and below 4,096 take 2 bytes. The stream is stored with a leading varint symbol count. There is no 0 symbol: a null string is a null cell (6.2), not an empty stream.

### 4.4 Inserting a word
1. If the word has one character, emit a tag-`01` symbol and stop.
2. Compute `hash = xxh3_64(word, salt)`, starting with `salt = 0`.
3. Look up `hash` in the Dictionary.
   - **Missing:** append the word to the Heap (it gets the next ordinal), store `hash -> ordinal`, emit the ordinal symbol.
   - **Present:** compare the word's bytes with the heap bytes of that ordinal. If equal, emit the ordinal symbol. If not equal (hash collision), increment `salt` and go back to step 2.

*Since 0.4.0 (16.9):* the hash is always `xxh3_64(word, 0)` and selects a chain of words; the chain is walked comparing texts, and a word that is not on it is new. A new word is *staged* and gets its place in the heap only when its row is stored. The ordinals and the bytes on disk are the same as before.

## 5. Heap and Dictionary

### 5.1 Heap
- Stores unique multi-character words in ordinal order, each as `[varint length][bytes]`. Append-only and dense.
- Stored in compressed blocks (zstd). A word never crosses a block. An in-memory offset table (ordinal -> block and position) is built when the folder is opened, by scanning the blocks.
- Defined as a trait so implementations can be memory-backed (`BytesMut`) or file-backed (`memmap2` over the uncompressed blocks cache). Growth of a file-backed heap happens under the write lock; ordinals stay valid because they are indexes, not addresses. *(The trait and `MemHeap` went in 0.4.0: the words in memory are `Words`, 16.9. `heap.bin` is unchanged.)*
- Hard limit: 2^32 words and 4 GB of word bytes (`HeapFull`).

### 5.2 Dictionary
- A `HashMap<u64, u32>` (hash with salt -> ordinal) with a pass-through hasher. *(Up to 0.2.2. Since 0.4.0 the map is the chain table of `Words`, 16.9; the limit below and when it is rebuilt are unchanged.)*
- **Lives as long as its folder is open for writing** (Q80, Q86 note). A folder covers a day or another time period; all dataframes in it share one heap and dictionary for maximum compaction. A reopened folder restores the dictionary, so new dataframes keep using the same words during the period. When the logs are **rotated** (the folder is sealed), the dictionary is discarded; the heap stays, because it is the data. **On disk (Q84):** only the heap is stored. Its length-prefixed words in ordinal order are enough: the dictionary is rebuilt by re-hashing every word when a folder is opened for writing or word search (one pass over the words). Hydration alone needs only the heap offset table. A sealed folder has no dictionary: word search there uses the sorted word table (7).
- **Limit: 64 MB, measured as the estimated memory of the in-memory dictionary** (Q79): entries x an assumed per-entry cost of 32 bytes (about 2,097,152 words). When an insert would exceed it, it fails with `DictionaryFull`; the insert is atomic (nothing from the failing row is added). The caller commits, closes the folder and starts a **new folder** for the next set of dataframes, with a fresh heap and dictionary. The library does not roll over by itself.

### 5.3 Collision handling
Because the Dictionary stores only hashes, a hit is verified against the heap bytes (4.4). A mismatch means a different word collided on the hash, so the word is re-hashed with an incremented salt until a match or an empty slot is found. *(Up to 0.2.2. Since 0.4.0 the table holds chains: words with the same hash bits are on one chain, each compared by its text; 16.9.)*

### 5.4 Locking
**Since 0.4.0 this section is history: section 16.1 lists the locks that remain and their order.** In short: one writer at a time per folder still holds, through the writer file lock (16.3) and the writer token of the store (16.2); reads take no lock at all; the word store is read without a lock (16.9); a commit is serialized by a gate, not a lock, and holds nothing while it writes files. What follows describes 0.1 to 0.2.2.

The Heap and Dictionary live together behind one `RwLock` inside a `Store` (one folder), shared as `Arc<Store>`.
- Lookups and hydration take the read lock; inserting a new word takes the write lock after a read-locked miss, re-checking under the write lock.
- **One writer at a time per folder.** A single `Store` write mutex serializes everything that changes the pending rows: `push_row` on any dataframe, `create_frame`, and the freeze of a commit (14.17). A commit lock serializes commits and `create_frame` (the writers of the manifest); since 0.2.2 a commit writes its segments without the write mutex, so inserts go on meanwhile. A folder is written by one process at a time, through the writer file lock (decision 122). Reads (`row`, `search`, ...) take neither and run in parallel with each other and with a writer. Lock order is: commit lock, then write mutex, then the committed state, then the frame list, then a dataframe lock, then (v2) the mapped writer mutex of the dataframe, then the word store lock. The epochs of a store are taken after the word store (14.7), and never together with a dataframe lock. The segment file pool lock (7) is a leaf: it may be taken under the locks above, but no lock is taken while it is held, and it is never taken while a segment file or block cache lock is held.
- Insert throughput is not a goal, so there is no sharding or per-row batching.

## 6. Dataframe
A dataframe is a table with a schema. All of one folder's rows may live in a single wide dataframe (Q83).

### 6.1 Schema
```
column_count | per column: name, type code (u8), flags, text format (null-terminated strings)
```
- **Type codes** are plain `u8` values: integers `i8..i64`, `u8..u64`; floats `f32`, `f64`; `bool`, `char`; timestamps `TimestampSec/Ms/Us/Ns`; `Date`; `TimeOfDay`; `TimestampTz`; and `String`, `Blob`. 128-bit integers are not supported.
- **Flags per column:** `json_escapes` (4.1) and `case_insensitive` (6.5).
- **Text format** (date/time columns only): empty = ISO-8601/RFC-3339; otherwise `builtin:rfc2822`, `builtin:clf`, `builtin:iso8601` or `strftime:<pattern>` (6.2.2).
- The schema is stored in the folder manifest and shared by all segments of the dataframe.

### 6.2 Cells
- **Fixed-size types** are stored by value as `u64` with an **order-preserving encoding**, so unsigned comparison of cells equals logical comparison. Little-endian on disk. Nulls are tracked by a per-block null bitmap (a value of 0 is valid).
- **String / Blob:** the cell is `row-heap logical offset + 1`; the null cell value is `0`.

#### 6.2.1 Encoding of fixed-size types
| Type | Encoding in the u64 |
|------|---------------------|
| `u8 u16 u32 u64` | value, zero-extended |
| `i8 i16 i32 i64` | value sign-extended to `i64`, then sign bit flipped |
| `f64` | `to_bits()`; if the sign bit is set invert all bits, otherwise set the sign bit |
| `f32` | same transform on its 32 bits, in the low 32 bits (bit-exact; NaN payloads and `-0.0` preserved) |
| `bool` | `0` or `1` |
| `char` | Unicode code point |
| `TimestampSec/Ms/Us/Ns`, `Date` | signed count of the unit since the epoch, encoded like `i64` |
| `TimeOfDay` | nanoseconds since midnight, unsigned |
| `TimestampTz` | high 48 bits: `epoch_millis + 2^47`; low 16 bits: `utc_offset_minutes + 2^15` |

A value that does not fit the column type is an error (`ValueOutOfRange`), never a silent truncation. `TimestampTz` covers about +-4,450 years, keeps whole-minute offsets, and sorts by instant then offset.

#### 6.2.2 Date and time text parsing
The `datetime` module parses date/time text into the values of date/time columns and formats them back, using `chrono`. Each column names its text format in the schema (`Column::text_format`, validated when the schema is built):
- `""` or `builtin:iso8601`: ISO-8601 / RFC-3339 (`2026-11-21T10:15:30.123+07:00`, `2026-11-21T10:15:30Z`, `2026-11-21 10:15:30`, `2026-11-21`; a date alone is midnight UTC; `Date` columns take `YYYY-MM-DD`, `TimeOfDay` columns `HH:MM[:SS[.fraction]]`)
- `builtin:rfc2822`: RFC-2822 / HTTP date (`Sat, 21 Nov 2026 10:15:30 +0700`, `... GMT`); timestamps only
- `builtin:clf`: Common Log Format time (`21/Nov/2026:10:15:30 +0700`); timestamps only
- `strftime:<pattern>`: a chrono/strftime pattern (use `%z` or `%:z` for an offset); a date-only pattern gives midnight

**Rules.** Text without a UTC offset is read as UTC (a `TimestampTz` then gets offset 0); an offset is folded into the UTC instant for the plain timestamp types and kept (in whole minutes) by `TimestampTz`. These are errors (`Error::DateParse`, naming the column): text that does not match the format, a leap second (`23:59:60`), a UTC offset with seconds, a value outside the column's range (nanoseconds cover about 1677-2262), and **text finer than the column's unit** (milliseconds in a `TimestampSec` column, microseconds in a `TimestampMs` or `TimestampTz` column): parsing never rounds or truncates, so choose the unit that matches the data. The library never stores null on a parse failure.

**Formatting** writes as many fractional digits as the unit has (seconds none, milliseconds 3, microseconds 6, nanoseconds 9) and `Z` for UTC (`+07:00` style for `TimestampTz`). `rfc2822` and `clf` have no fractions, so they drop them for finer units.

**Where it is used.** Inserting `Value::Str(text)` into a date/time column parses it with the column's format (a bad value leaves the dataframe unchanged); `Column::format_value(&OwnedValue)` gives the text of a value read back; and `Equals`/`Range` filters on a date/time column accept text bounds, parsed the same way. Numeric values (`Value::TimestampMs(..)`, ...) are accepted as before.

### 6.3 Segments and blocks
A dataframe is stored as one or more **segment files** (Q78). Each **commit** writes the rows buffered since the previous commit as one new, immutable segment; `commit_if_full()` commits when a dataframe has buffered `segment_rows` (default 100,000) rows, so segments are normally about that size, but may be smaller (a commit after a few rows) or larger (a caller that pushes more between commits). The manifest lists every segment with its row count, and **global row numbers** are resolved by binary search over the cumulative counts (this replaces the fixed `row / segment_size` rule of Q90, which does not hold for variable-size segments). A segment is **column-major**: rows are grouped into blocks of 4,096; for each column in a block the file stores a null bitmap flag, the **minimum and maximum** value, and a zstd-compressed block holding the null bitmap and the cell bytes transposed into 8 byte planes (which compresses integers and offsets well). A footer index gives each block's file position, size and checksum, so a reader opens a segment by reading only the footer and loads and decompresses only the blocks it touches (with a small cache). Many tiny segments (frequent commits) cost some overhead; compaction at seal time is future work.

### 6.4 Row heap
- Per segment; append-only; holds the symbol streams (4.3) of string cells and the raw bytes of blob cells. A string entry is `[varint symbol count][symbols]`; a blob entry is `[varint length][bytes]`.
- Stored in zstd blocks of about 1 MiB uncompressed (`row_heap_block_bytes`; chosen in milestone 6, see 13). An entry never crosses a block. A cell's logical offset locates its block through the block index. Reading one row decompresses the row-heap block of each of its string cells, so larger blocks compress better but make a random single-row read slower.
- **Whole-string dedup:** the in-memory buffer of a dataframe keeps a map `xxh3_64(entry bytes) -> logical offset`. An identical entry (bytes compared) is reused, so identical strings cost one cell each. The map is capped at 4,000,000 entries and starts empty again after each commit (so identical strings in different segments are stored once per segment); once full, new entries are written normally but are not added to the map. Blobs are not deduplicated.

### 6.5 Search and filters
The viewer needs: word/phrase search, equality filters, a time range, sorting and pagination (Q82). Logs are immutable and only searched, so **indexes are persisted** (Q89) in one index file per segment (`<segment>.idx`) and read through `memmap2` (Q93).

**What a word is.** Search works on the symbol streams, so a *word* is a word the tokenizer stored in the heap (two or more characters), a single character, or **an inline run that holds one run of letters and digits**: an opaque run (a long CamelCase name, a random id), a hex run (a hash, a number of 16 or more digits), or a base64 run with no `+`, `/`, `-`, `_` or `=`. Such a run is one word, whole, by its text, whatever its length (a run of the heap is cut into 64-character words, an inline one is not; decision 196). It is in no index, so a word or phrase that the store's `TokenizerOptions` may have stored that way (`TokenizerOptions::may_store_inline`: the shape of a hex run, or the length and entropy of an opaque or base64 run; for `word_ci`, of some case variant of the word) is looked for by scanning the rows, with the text of the runs compared; any other word is answered from the indexes as before. **Other inline runs (UUIDs, base64 with punctuation) are not words** and never match a word or phrase filter; find them with an equality filter on the whole value. Words and phrases are split with the column's splitter, and a phrase's run of letters and digits that may be inline is kept whole, so a phrase is split the way the text was when it was stored. This definition is the same whether a query is answered from an index or by scanning, so results never depend on which indexes exist. Readers find inline words with the thresholds of their own `StoreOptions::tokenizer`: open them with the writer's (the default is what nearly everyone uses).

**Filters** (a `Query` is a list of filters combined with AND):
- `Word { column, word, case_insensitive }`: the string column contains the word (case-insensitive with full Unicode case folding via the `caseless` crate). A fold may change the length: `ß` folds to "ss", so `word_ci("ss")` matches the character `ß` and `word_ci("ß")` the word "SS". A character is a character symbol and not in the fold index, so a case-insensitive word that some single character folds to (all such folds come from U+00DF to U+FB17) is checked by scanning.
- `Phrase { column, text }`: the words of `text` appear next to each other, in order. Candidates come from the intersection of the words' posting lists and are then verified against the symbol streams.
- `Equals { column, value }`: whole-value equality (`Null` matches null cells). Strings are compared by their decoded text; fixed-size columns by their cell value.
- `Range { column, min, max }`: inclusive bounds on a fixed-size column; blocks are skipped by their stored minimum and maximum; nulls never match.

**Evaluation.** `Frame::search(&Query)` returns a lazy iterator of row numbers in insertion order: it evaluates one segment at a time, then the rows buffered since the last commit. Per segment: filters that have an index give sorted candidate lists, which are intersected (shortest first); filters without a usable index (single-character words, columns without the flag, `Null`) are checked row by row on the remaining candidates by decoding only the needed symbol stream or cell. `count(&Query)` and `search_page(&Query, &Page)` build on it; a page can be sorted by any fixed-size column (nulls last, ties by row number) and cut with `offset` and `limit`, and reports the total number of matches. The buffer of unwritten rows gets an in-memory index of the same format, rebuilt when the buffer has grown. *Since the optimization work of 2026-12 (decisions 173 to 175, 185):* a `Range` that the blocks of a segment cannot hold ends the evaluation of that segment before any list is read, as does an empty posting list; a `Range` is checked on the candidates' cells when an index left few of them (at most 1 row in 16); a scan reuses its buffers, remembers its verdict per distinct string (the cell of a string is its entry) and the fold of each word; a sorted page orders only the rows up to its end; a count builds no row numbers.

**Per-column index flags** (in the schema): `index_words` (word index, string columns), `case_insensitive` (an additional index of case-folded words, string columns) and `index_equality` (any column except `Blob`). Only flagged columns are indexed, which keeps the file size under control.

**Index file** (`LSQIDX01`): a table of term indexes, one per (column, kind). Each term index is a sorted directory of `(key, postings offset, count)` entries (20 bytes each) and delta-varint posting lists of ascending row numbers. Keys: the word ordinal (words), the xxh3 hash of the case-folded word (case-insensitive), and the cell value, or the xxh3 hash of the text for strings (equality). A whole-file xxh3 checksum is checked by `Store::verify()`, not on every open. Single-character words are never indexed (they would match nearly every row) and are checked by scanning.
- **Compression:** index files are stored zstd-compressed by default (`StoreOptions::compress_indexes`, `LSQIDXZ1`, about 2.7 times smaller) and decompressed into memory when opened; turn it off to memory-map plain index files (`LSQIDX01`) instead. Compressed files are checked when opened; plain files by `Store::verify()`. See 13 for the sizes.
- **Indexing is optional:** `StoreOptions::indexing = false` writes no index files at commit (searches then scan, with identical results). `Store::build_indexes(path, options)` builds every missing segment index, and a sealed store's `words.idx`, later from the stored segments and the heap (it takes the writer lock and may be run on a sealed store; a store that is already open sees the new files after reopening). Index building reads rows through the same row-source interface as queries, so it works on rows in memory and on written segments.
- **Word table:** a sealed folder also gets `words.idx`: the ordinals sorted by the words' bytes (4 bytes per word, memory-mapped). It serves `Store::lookup_word` and prefix suggestions (`Store::words_with_prefix`) with binary search; before sealing, suggestions scan the heap.
- Rows are matched against the symbol streams, so the index of a segment is built once, when the segment is written, from the rows in memory (no re-decoding of the segment).

### 6.6 Inserting rows
- `push_row(&self, &[Value])` checks the values against the schema and returns an error on a column-count or type mismatch.
- `Value` has one variant per fixed-size type code, plus `Str(&str)`, `Blob(&[u8])` and `Null`; hydration returns an owned form.
- A scratch `BytesMut` is reused per insert so the allocator is not pressured. Date/time text is parsed first; a failure aborts the insert and leaves the dataframe unchanged.
- Strings must be valid UTF-8; other data goes into a `Blob` column.
- Errors are one hand-written `Error` enum implementing `std::error::Error` (`HeapFull`, `DictionaryFull`, `TypeMismatch`, `ColumnCount`, `ValueOutOfRange`, `DateParse`, `Io`, `Corrupt`, `UnsupportedVersion`, ...).

### 6.7 Hydrating rows
- A row iterator yields typed values (`OwnedValue`). A `write_string(cell, &mut BytesMut)` helper decodes a string directly into a caller buffer. Decoding walks the symbol stream: ordinals are resolved through the heap, characters become `char`s, inline runs are copied (base64 runs are re-encoded).
- The store read lock is taken once per row *(up to 0.2.2; since 0.4.0 reading a row takes no lock, 16.9)*. An optional `json` feature (using `serde`) converts rows to JSON for the server.

## 7. Persistence and Folders
A store is a **folder** covering one day or other time period. All its dataframes share one heap and dictionary for maximum compaction. An **archive** root directory holds numbered generation folders (`0000/`, `0001/`, ...); only the newest accepts writes.

```
<root>/0000/
  manifest            format version, splitter id/parameters, schemas, file list with committed lengths
  heap.bin            heap blocks (the dictionary is rebuilt from these at open, see 5.2)
  words.idx           sorted word table, written when the folder is sealed (6.5)
  <frame>-000000.seg  dataframe segment (up to 100,000 rows)
  <frame>-000000.idx  its persisted search index (6.5), memory-mapped for reads
  <frame>-000001.seg  ...
```
- **The packed layout (0.5.0, decisions 181 and 182).** A folder created with `StoreLayout::Packed` holds five files:

  | File | Content | Written |
  |---|---|---|
  | `manifest` | format 3 | replaced atomically at every commit |
  | `lock` | as in every folder | - |
  | `heap.bin` | as in every folder | appended at a commit |
  | `segments.bin` | `LSQPACK1`, then the segments, each the exact bytes of a `.seg` file | appended at a commit |
  | `indexes.bin` | `LSQPACK1`, then the indexes, each the exact bytes of an `.idx` file (plain or compressed), and after a seal the exact bytes of `words.idx` | appended at a commit, a seal, a `build_indexes` |

  Parts are not aligned and not separated: only the manifest says where a part is. **Manifest format 3** is format 2 with a layout byte after the sealed flag (0: separate files, 1: packed), and in a packed folder four `u64` after the rows of every segment (offset and length of the segment in `segments.bin`, offset and length of its index in `indexes.bin`, 0 and 0 for "no index") and, before the checksum, the committed lengths of the two files and the offset and length of the word table (0 and 0: none). `Manifest::decode` refuses a layout byte above 1 (`Corrupt("manifest layout")`) and any part that does not lie between the 8-byte magic and the committed length of its file, with checked sums (`Corrupt("manifest pack range")`); overlap is not looked for, a part is only read and carries its own checksums. The name of a packed segment (`f<id>-<n>.seg`) is a label: no file has it. A part is in one of three states: written (bytes at or above the committed length), committed (a manifest names it: never written again, never removed), stale (written by a commit that failed: overwritten by a later commit, or never). The commit: the heap as before; every segment and index appended from the committed lengths; the table of a seal; one `sync_all` per pack file; the parts opened and read back; the manifest (the commit point); the switch-over. A failure before the manifest changes nothing in memory and removes no file. An open checks that both files are there, start with the magic and are at least as long as committed (`Corrupt("pack file is shorter than the manifest says")`, `Corrupt("pack file magic")`), and never cuts them back. The segment readers of a packed store share one open file and one place in the file pool (`PackFile`); a reopened pack file is the same file if it has its device and inode and still holds the reader's part (it grows). A read-only store that follows a writer finds new parts in the file it has open. `Store::build_indexes` appends the missing indexes and the table and then writes the manifest that names them.
- **Append-only files, manifest as commit point.** `commit()` writes, in order: the new words as blocks appended to `heap.bin` (each block `[u32 compressed length][u32 raw length][u32 word count][u64 xxh3 checksum][zstd bytes]`, after the 8-byte magic `LSQHEAP1`), then one new segment file per dataframe with buffered rows, then atomically replaces the manifest (write `manifest.tmp`, sync, rename) with the new committed lengths. Every file is synced before the manifest is replaced. On a writable open, anything past the committed `heap.bin` length, segment files the manifest does not list, and `manifest.tmp` are removed. Sealed segments never change. **Rows are only durable after a commit**; rows buffered in memory when the process ends are lost, so callers commit regularly (`commit_if_full`). Automatic commits by byte count (`auto_commit_bytes`) are not implemented. *(v2, section 14: in `Mapped` mode the pending rows live in memory-mapped files, survive a process crash and are visible to readers; `commit_if_due` commits by rows, bytes or age.)*
- **Integrity:** every block has an xxh3-64 checksum, verified when read; a mismatch is `Corrupt`. A reader rejects a manifest with a newer format version (`UnsupportedVersion`).
- **Reuse within a period:** a folder is reopened for appending during its period, so restarts keep sharing one heap and dictionary (Q80). On rotation the caller seals the folder (writes `words.idx` and the final indexes, drops the dictionary) and starts the next one. If the dictionary fills first (`DictionaryFull`), the caller also starts the next folder.
- **Access:** a writable open takes an exclusive advisory lock on the folder's `lock` file (`fs4`; since 0.4.0 on one byte of it on Unix, as SQLite locks a database: 16.3), so only one process writes. **Readers take no lock** (`Store::open_read_only`): committed segments are immutable, `heap.bin` is only ever appended to and read up to the committed length, and the manifest is replaced atomically, so a reader sees a consistent snapshot of the last commit even while a writer is running (this deviates from Q71, which would have blocked the web server's reads while the daily folder is being written). A reader sees new data by reopening. Read-only opens read lazily: only the manifest, `heap.bin` and each segment's footer index are read at open.
- **Open segment files are bounded** (decision 100): every `Store` has one pool of open segment files, 64 by default (`Store::max_open_segments`, `set_max_open_segments`, `open_segment_files`). A segment reader keeps its path and the file's identity (length; device and inode on Unix) instead of an open file. A block read takes the reader's handle from the pool (or opens the file again and adds it, closing the least recently used one), releases the pool lock, and only then locks the file to read. The pool lock is a leaf lock: no other lock is taken while it is held, and it is never taken while a file or cache lock is held. A handle evicted during a read is closed when that read ends. A reopened file that is gone fails with the open error (`Error::Io`, not found); one whose identity changed fails with `Error::Io` as well. Dropping a reader (or the store) closes its file. Decoded-block caches are per reader and unaffected. *Since 0.4.0 neither the pool nor a file nor a cache has a lock (16.7): the limit, the identity check and the errors are the same.*
- **Through a file system (0.4.0):** the manifest, `heap.bin`, the segments and the writing of index files go through the store's `FileSystem` or `AsyncFileSystem` (16.4); the `lock` file and everything memory-mapped (pending files, uncompressed index files, `words.idx`) are opened with `std` on the same paths.
- **Rows are immutable**: no updates or deletes.
- **Creating a store:** `Store::create(path, options)`, `Store::open(path, options)` (writable), `Store::open_read_only(path, options)`, with a `StoreOptions` struct (tokenizer thresholds, dictionary limit, zstd level, segment rows, block rows, row-heap and heap block sizes, dedup cap). `Store::create_frame(name, schema)` adds a dataframe (identified by its unique name, Q68), `commit()`, `commit_if_full()`, and `seal()` (commit and close for writing). A sealed store opens read-only only. An in-memory store is just a `DataFrame` over a `Words` (`WordStore` up to 0.2.2).

## 8. Decisions Log
| # | Question | Decision |
|---|----------|----------|
| 1 | What is a "word"? | Alphanumeric runs; every other char is its own single-char word. Lossless. |
| 2 | Role of s-box? | Single-character words are stored directly in the symbol stream as a tagged code point (no heap entry). (S-box replaced by the tag, see 4.3.) |
| 3 | Heap addressing / dictionary key? | Append-only dense heap; hash is only the dictionary key; collisions detected by byte compare and resolved by re-salting. |
| 4 | Input / API? | Library only; no CLI or parsing. |
| 5 | Distinguish s-box vs heap Token? | Superseded by Q73: symbols are tagged varints, not packed Tokens. |
| 6 | Charset? | Full Unicode scalar values; a single character is stored as its code point; input is valid UTF-8. |
| 7 | `DataType` u8 and null? | Drop the u8 payload (type code only); Int/Float null via bitmap; String null = 0. |
| 8 | Row heap addressing? | Per-dataframe append-only row heap; cell = byte offset + 1; search via inverted index. |
| 9 | Primitive types? | `i8-i64`, `u8-u64`, `f32`, `f64`, `bool`, `char`. No 128-bit. |
| 10 | Date/time types? | Timestamp sec/ms/us/ns, Date (days), TimeOfDay, TimestampTz; all stored in a u64. |
| 11 | Meaning of "format"? | Distinct type code per representation; additionally the library parses text date/time formats (scope extended). |
| 12 | Cell encoding? | Order-preserving: sign-flip for signed ints, bit-transform for floats; little-endian on disk. |
| 13 | Text formats parsed? | ISO-8601/RFC-3339, RFC-2822/HTTP, Apache/nginx CLF, user strftime pattern (stored in header). |
| 14 | Parse failure? | Return an error; never silently store null. |
| 15 | `TimestampTz` packing? | 48-bit biased epoch millis (high) + 16-bit biased offset minutes (low). |
| 16 | `TimeOfDay` unit and crate? | Nanoseconds since midnight; `chrono`. |
| 17 | How a column picks its text format? | Explicit per column in the header; empty = ISO-8601; no auto-detect. |
| 18 | Zone when text has no offset? | UTC. |
| 19 | Blob layout? | Raw in the row heap as `[u32 len][bytes]`; no tokenizing or dedup. |
| 20 | Header `length`? | Total header size in bytes; shared via `Arc` in memory, written once per file/segment. |
| 21 | Inverted index? | Per dataframe, built incrementally on insert. |
| 22 | Persistence? | Superseded by Q78: a store is a folder (a generation) with a manifest, heap, dictionary and segment files. |
| 23 | Locking? | Superseded by 149 (0.4.0): the words are read without a lock. Was: one `RwLock` around heap + dictionary together. |
| 24 | Heap full / dictionary type? | `HeapFull` error; `HashMap<u64, Token>`. |
| 25 | Hydration API? | Row iterator of typed values plus a `write_string` helper decoding into `BytesMut`. |
| 26 | Insert API? | Slice of dynamic values, encoded through a reused scratch `BytesMut`. |
| 27 | Store handle? | Superseded by 145 and 149 (0.4.0): `Arc<Store>` still, holding snapshot cells and an `Arc<Words>`. Was: `Arc<Store>` holding `RwLock<{heap, dictionary}>`. |
| 28 | Crate layout? | Library crate: `sbox`, `heap`, `dictionary`, `tokenizer`, `dataframe`, `datetime`. |
| 29 | `Value` enum? | Exact variant per fixed type, plus `Str(&str)`, `Blob(&[u8])`, `Null`; borrowed on insert, owned on read. |
| 30 | Error type? | One hand-written `Error` enum implementing `std::error::Error`. |
| 31 | Value does not fit column type? | Error. |
| 32 | Float NaN / -0.0? | Preserve exact bits; `f32` encoded in its own 32 bits. |
| 33 | Invalid UTF-8? | Strings must be valid UTF-8; anything else goes in a `Blob` column. |
| 34 | Maximum word length? | Alphanumeric runs over 64 characters are split into 64-character chunks. |
| 35 | High-cardinality words? | Pluggable `Splitter` trait; default is the 4.1 splitter. |
| 36 | Whole-string dedup? | Yes: per-dataframe map from hash of the Symbol array to row-heap offset. |
| 37 | Case sensitivity? | Case-sensitive storage; optional per-column case-insensitive search via a second (lowercased) index. |
| 38 | Index scope? | Per column: key `(column, Symbol)`. |
| 39 | Query types? | Single word, AND, exact phrase. |
| 40 | One-character query words? | Not indexed; scan fallback. |
| 41 | Postings format? | `Vec<u32>` row ids (max 2^32 rows per dataframe). |
| 42 | Index on load? | Rebuilt from the row heap; a record id is reserved for a persisted index. |
| 43 | Mapped heap? | Mapped heap blocks are append-only and read through `memmap2`; remapped on growth under the write lock. |
| 44 | Updates/deletes? | None; rows are immutable. |
| 45 | Saving? | Incremental, append-only files; the manifest is the commit point (see 7). Replaces the single-file log. |
| 46 | Integrity? | Checksum (xxh3-64) per block, verified on load. |
| 47 | Newer file version? | Reject. |
| 48 | Dictionary on disk? | Superseded by Q80/Q84: the dictionary persists across sessions but is rebuilt from the heap, not stored as pairs. |
| 49 | Writers? | Amended by 126 (0.2.2) and superseded by 145 (0.4.0): one writer per folder still; the writer token serializes only what changes the pending rows, and a gate serializes commits. Was: one writer per folder: a single store-wide mutex serializes `push_row`, `create_frame` and `commit` (supersedes the earlier per-dataframe locking). |
| 50 | Store write-lock contention? | Accepted for v1; no per-row batching; measure. |
| 51 | Header format names? | Prefix scheme: `builtin:<name>` and `strftime:<pattern>`. |
| 52 | Text output precision? | Follows the column unit (0/3/6/9 digits). |
| 53 | `TimestampTz` offsets? | No offset = `+00:00`; whole-minute offsets preserved; seconds in an offset = error. |
| 54 | Out-of-range dates? | Error on insert. |
| 55 | Leap seconds? | Rejected. |
| 56 | MSRV? | Pin the lowest version that builds all dependencies (see 10). |
| 57 | Tests/benchmarks? | Unit tests, `proptest` round-trip properties, and `criterion` benchmarks. |
| 58 | Success metric? | File size <= 30% of raw text. (The 500 MB/s insert target was dropped later.) |
| 59 | Test corpus? | Claude Code LLM output first; then nginx access, syslog, JSON lines, app logs. |
| 60 | Heap placement in the file? | Chunked `HeapChunk` records plus an in-memory chunk table; words never cross a chunk; one file, incremental saves. |
| 61 | Edition / MSRV? | Keep edition 2024; `rust-version = "1.85"`. |
| 62 | Memory bounds? | Dictionary limited to 64 MB, shared across the files of a store folder; when full, a new folder is started for the next set of dataframes. `DictionaryFull` is atomic. (Replaces the earlier 3 GB heap / 1M entry idea.) Whole-string map capped at 1M entries. |
| 63 | Case-insensitive search? | Per-column schema flag; full Unicode case folding via the `caseless` crate (folds of another length too, since the correctness run of 2026-12-08: see section 6). |
| 64 | Throughput vs write lock? | Superseded by 149 (0.4.0). Was: simple single-`RwLock`; insert throughput is not a goal. |
| 65 | HeapChunk size? | Variable: one chunk per commit with all new words. |
| 66 | Commits? | Explicit `commit()` plus optional automatic commit after N new bytes (default off). |
| 67 | Splitter in the file? | Yes: splitter id and parameters in the file header; mismatch is an error. |
| 68 | Dataframe identity? | Unique name string. |
| 69 | Search result? | Lazy iterator of row ids plus a hydrate-by-id helper. |
| 70 | Store creation? | Constructors plus `StoreOptions` builder. |
| 71 | Multiple processes? | Superseded in milestone 3: one writer at a time (exclusive lock on the `lock` file); readers take no lock and read the last commit, so the web server can read a folder that is being written. |
| 72 | Read-only mode? | Yes: `Store::open_read_only`. |
| 73 | Symbol encoding? | Varint, 2-bit tag: word ordinal, single character, inline raw run, inline base64 run. |
| 74 | Block compression? | Yes: zstd per block (heap, row heap, column blocks); each block independently readable. |
| 75 | Base64 / random-looking runs? | Valid base64 runs are stored decoded inline (exact round-trip verified); other long random-looking runs are stored inline raw; both skip the dictionary. |
| 76 | JSON escapes? | Escape-aware splitter (a backslash plus the next character is one word); chosen per column. |
| 77 | Body layout? | Column-major blocks of 4096 rows, each column block compressed, with per-block min/max and null bitmap. |
| 78 | Folder layout? | manifest + dictionary/heap + dataframe segment files of up to 100,000 rows. |
| 79 | Meaning of the 64 MB limit? | Estimated memory of the in-memory dictionary. |
| 80 | Persist the dictionary? | Yes: it persists across sessions so new dataframes reuse it (daily-rotated logs). |
| 81 | How does the web app read data? | A Rust server hydrates and searches; the web app calls its HTTP/JSON API. |
| 82 | Viewer needs? | Word/phrase search, equality filters, time range, sorting and pagination. |
| 83 | Corpus mapping? | One wide dataframe for runs and events together (`kind` column tells them apart). |
| 84 | Dictionary on disk? | Not stored; rebuilt from the length-prefixed heap when a folder is opened. |
| 85 | Server scope? | Library only; the server and the web app are separate projects. |
| 86 | Default thresholds? | Base64 run 64+, opaque run 24+, hex run 16+, segment 100,000 rows, column block 4,096 rows, row-heap block 1 MiB (changed from 64 KiB in milestone 6), zstd 19, dictionary entry cost 32 bytes. All settings, tuned after measuring. |
| 87 | Opaque run test? | Shannon entropy per character (4.0 bits default), not already in the dictionary. |
| 88 | UUID / hex ids? | UUIDs and long hex runs are stored decoded inline (tag 11 variants 4-7). |
| 89 | Search indexes? | Persisted per segment (logs are immutable); per-column index flags; memory-mapped for reads. |
| 90 | Row identity? | One global row number per dataframe; resolved by binary search over the cumulative segment row counts in the manifest (segments are one per commit, so their sizes vary). |
| 91 | Stubs? | `main.rs` and the placeholder structs are deleted; `lib.rs` with the design's modules. |
| 92 | Harness? | `examples/` with dev-dependencies; corpus tests skip when the corpus is missing; `scratch/` is git-ignored. |
| 93 | mmap? | `memmap2` feature on by default but used only for index files; blocks use plain reads. |
| 94 | Review points? | Stop after milestone 1 (with compression numbers) and after milestone 3. |
| 95 | Search semantics? | *Replaced by 196.* Words are heap words or single characters from the symbol streams; inline runs are not words (use equality); index and scan paths give identical results. |
| 96 | Index compression? | Compressed index files by default (`compress_indexes`); plain mmap-able files remain an option. |
| 97 | Indexing optional? | Yes: `StoreOptions::indexing`; `Store::build_indexes` builds missing indexes later from the stored segments and heap. |
| 98 | Date/time parsing details? | ISO-8601/RFC-3339, RFC-2822, CLF and strftime; UTC when no offset; errors for finer-than-unit precision, leap seconds, offsets with seconds and out-of-range values; text accepted on insert and in filters. |
| 99 | Tuned defaults? | Row-heap block 1 MiB (was 64 KiB: -10% total size, random row read about 0.85 ms instead of 0.36 ms); everything else kept (zstd 19, 4,096-row column blocks, 100,000-row segments, inline-run thresholds). A trained zstd dictionary was tried and rejected (see 13). Decoded-block cache is bounded by bytes (`cache_bytes`, 32 MiB per segment). |
| 100 | Open segment files? | At most 64 per store by default, least recently used closed first and reopened on demand (0.1.2). Set with `Store::set_max_open_segments` rather than a `StoreOptions` field, because adding a field to a struct with only public fields breaks struct literals that list every field (not allowed in a 0.1.x patch). |
| 101 | v2 durability? | Pending rows survive a process crash only: no `msync`/`fsync` on the pending buffer (page cache outlives the process). Power loss can drop pending rows; commits stay fully synced. |
| 102 | v2 log format? | No separate write-ahead log: the pending buffer itself lives in memory-mapped, append-only files (cells row-major, row heap, words mirror), so recovery is mapping the files, not replaying a log. |
| 103 | v2 commit triggers? | Rows (`segment_rows`), pending bytes and age of the oldest pending row, checked by the caller with `Store::commit_if_due` (no background thread). Amended by 151 (0.4.0): still no thread that commits; the library starts threads only where the caller asks for them. |
| 104 | v2 live readers? | Yes: read-only stores search pending rows; they refresh automatically at the start of every query (atomic loads; manifest re-read only on an epoch change). |
| 105 | v2 platforms? | Linux, macOS and Windows: chunk files are never resized; old epoch files are deleted lazily when a reader still maps them. |
| 106 | v2 mode? | `PendingMode::Mapped` by default; `Memory` (v1) as opt-out and without the `mmap` feature. |
| 107 | v2 location? | `StoreOptions::pending_dir` (default: the store folder; e.g. `/dev/shm`), recorded in the manifest with a random store id. |
| 108 | v2 commit of the buffer? | One set of files per epoch; a commit starts a new epoch and deletes the old files instead of resetting them in place, so readers never see a reset. |
| 109 | v2 version? | 0.2.0 (new `StoreOptions` fields, manifest format 2; v1 manifests are still read). |
| 110 | v2 row limit of the commit policy? | No `max_rows` in `CommitPolicy`: the row trigger is `segment_rows`, so one setting decides the segment size. |
| 111 | v2 word count slot? | Dropped: words are length-prefixed and parsed up to the published length. A crash between publishing a row's words and its cells leaves words no row uses; they are valid words and are committed like any other. |
| 112 | v2 recovery state? | No extra region for row-heap block starts or dedup entries: recovery sorts the distinct row-heap offsets of all cells (they are exactly the entry starts) and replays the push rules. Verified by byte-identical segments after restarts. |
| 113 | v2 snapshots? | Every read and query works on a view (segments, pending buffer, row count). A commit replaces the pending buffers instead of clearing them, in both modes, so a running search neither skips nor repeats rows. |
| 114 | v2 `create_frame`? | Writes the manifest at once (no rows), so readers know the schema and frame ids are stable in pending file names. |
| 115 | v2 without `mmap`? | `PendingMode::Mapped` falls back to `Memory`. A writer that opens a store whose manifest names a mapped epoch fails with `Error::Io` (`Unsupported`) instead of dropping its pending rows; a reader sees the committed rows. |
| 116 | v2 readers of a `Memory` writer? | Not followed (no epoch header to watch); they reopen to see new commits, as in v1. |
| 117 | v2 missing pending files? | A writer starts an empty epoch with the same number and reports `pending_files_missing`. A reader with no header checks for it at each query (one `stat`) and, since 0.2.2, whether the manifest names another epoch (one small read; only in this state), so it follows a writer that restarts or commits (decision 128). |
| 118 | v2 mode or directory change? | A writable open with another `pending` mode or `pending_dir` than the manifest recovers the pending rows and commits them (one small segment), then uses the new setting. A format 1 store is upgraded the same way. |
| 119 | v2 old epoch files? | Deleted after each commit and at each writable open, by store id; files that cannot be deleted (Windows, a reader still maps them) are retried at the next commit or open. A header of an older epoch gets `superseded_by` first, so its readers move on. |
| 120 | v2 store id? | 128 bits from xxh3 of the path, time, process and thread ids; it only has to keep stores apart in a shared `pending_dir`. |
| 121 | v2 version? | 0.2.0, dated 2026-11-27 in the changelog; not published from here. |
| 122 | Writer lock? | Since 0.2.2, POSIX record locks on Unix (`fcntl(F_SETLK)` on the whole `lock` file, through `rustix`) and `LockFileEx`/`UnlockFile` elsewhere (`fs4`), in `src/lock.rs`. A `flock` lock (0.1 to 0.2.1) is shared with every child process forked while it is held, until the child executes: a store dropped and reopened while another thread spawned a child failed with `Error::Locked` (781 of 1,000 reopens in the regression test), and a long-lived child forked without exec kept the lock after its parent crashed. 0.2.1 unlocked explicitly on drop; POSIX locks belong to the process, so a child never holds one, and they go when the process ends. Their two traps are handled by a process-wide table keyed by device and inode: a second lock of the same file in the process is refused with `Locked` before any handle is opened (POSIX locks of one process never conflict), and the table keeps the only handle the crate opens on a locked file (closing any handle releases every lock of the process on the file); the content of a lock file is read and written through that handle. No retry on `Locked`: it would only delay a real second writer. `flock` and POSIX locks do not see each other on Linux, so a 0.2.0/0.2.1 writer and a 0.2.2 writer can both open a folder: stop older writers before upgrading (CHANGELOG). Readers take no lock. Amended by 141 and 142 (0.4.0): one byte of the file is locked, not the whole file, through `nix`; three faults of this implementation are fixed there. |
| 123 | CI? | None: the project is built and tested locally only (AGENTS.md). Windows behaviour is covered by tests run there by hand. |
| 124 | A `Frame` that outlives its `Store`? | Frames hold only a weak reference to the store, so dropping the store released the writer lock while the frame could still push into the mapped files: a second writer then wrote the same files (a row was overwritten in the probe). Since 0.2.2 dropping the store clears the writable flag under the write mutex before the lock is released, and `push_row` checks it again under the mutex: such a frame gets `Error::ReadOnly`. |
| 125 | A copy of a store in a shared `pending_dir`? | The store id is in the manifest, so a copy (`cp -r`, a restored backup) has the same id and the same pending file names: it took the original's pending rows as its own, and both wrote the same files (and the copy's cleanup deleted the original's). Since 0.2.2 a writer holds `p-<store id>.lock` in a shared `pending_dir` (14.18). It is a copy if another process holds that lock, or if the lock file names another folder that still holds a store with that id; a copy gets no pending rows (`pending_files_missing`) and a new id at once (a switch commit). A store moved to another path takes its pending files over. The in-folder default needs no such lock: a copy has its own files. |
| 126 | Commit and inserts? | Since 0.2.2 a commit has two steps (14.17). The freeze, under the write mutex, takes the pending buffers over and starts the next epoch; then the words, the segments and the manifest are written without it, so `push_row` and reads go on. 0.2.1 held the write mutex for the whole commit: a push waited 4.9 s behind a 100,000-row commit; now 1.8 million rows are pushed during one, and the slowest push (40 to 80 ms) is no slower than without a commit (chunk growth and page faults). Everything that can fail comes before the manifest rename (the new segments are opened, the seal's `words.idx` is written and opened), so the switch-over after it cannot fail; a failed second step leaves the frozen rows readable and the next commit (or `create_frame`, or a writable open) finishes it first. A seal and a commit that changes the pending mode, directory or store id run whole under the write mutex and are undone if they fail. Amended by 145 and 147 (0.4.0): the write mutex is the writer token, the commit lock a gate; no commit holds the token while it writes, and a seal refuses pushes instead of making them wait. |
| 127 | Two `Store::create` on one folder? | The check for an existing manifest is repeated after the writer lock is taken: a create that finished between the first check and the lock would otherwise have its `heap.bin` truncated. |
| 128 | A reader and an outdated manifest? | A reader that read a manifest just before a commit can find its pending files deleted. 0.2.1 then followed nothing until reopened. Since 0.2.2 `open_read_only` and a reload read the manifest again and start over while it names another epoch (up to 64 times), and a reader without pending files also checks the manifest at each query. A reload does everything that can fail before it changes anything. |
| 129 | Writer lock after a seal? | Released by the seal, not at the drop: a sealed store takes no more writes, and `Store::build_indexes` (documented to run on a sealed store) failed with `Locked` while the sealing store was alive. |
| 130 | Word store during the second commit step? | Pushes take the word store for writing. The new words are copied out under a read lock and compressed without it; the index build takes the read lock for one row-heap entry at a time (`WordSource`); the words it needs are older than the frozen rows and never change. Holding it for the whole build stalled pushes for 3 s. The library starts no thread: run `commit_if_due` on a thread of its own to keep inserts going during a commit (AGENTS.md); `commit_if_due` returns `None` while a commit runs on another thread. Amended by 149 and 151 (0.4.0): reading words takes no lock, so there is nothing to hold or to release during the build; "starts no thread" now has the two exceptions of 151. |
| 131 | Poisoned locks? | A panic while a lock is held (a bug, running out of memory) can leave the state behind it half-changed. Calls that return a `Result` fail with `Error::Corrupt("a call panicked while it held a lock of this store; open the store again")` instead of panicking in turn (`src/sync.rs`). Calls without a `Result` (counters such as `len`), caches, and switch-overs made of whole assignments take the guard anyway. Amended by 148 (0.4.0): kept for the locks that remain, and extended to the gates, which remember a panic and an abandoned commit. |
| 132 | Network file systems? | Not supported: a store and its `pending_dir` must be on a local file system (or tmpfs). Locks may not reach other hosts, and mapped files are not coherent between hosts. |
| 133 | 0.2.2? | A patch release dated 2026-11-27 with decisions 122 and 124 to 132. Formats unchanged: the epoch header uses a slot that was zero before (`NEXT`, 14.17). |
| 134 | v3 (planned): what does `working_memory` bound? | The memory a store keeps to read committed data again faster: decoded segment blocks, row-heap blocks, word heap blocks, index pages, the writer's hot word cache, readers' pending indexes. One budget per open store, default 16 MiB, configurable; a budget larger than the data evicts nothing. Not counted: memory-mapped files (the OS page cache reclaims them), pending data and its write-side structures (bounded by the commit policy), small fixed directories, and what running calls hold (15.3). |
| 135 | v3 (planned): paging the word heap? | A block cache: a directory of `heap.bin` records (20 bytes per block, read at open without decompressing) maps an ordinal to its block, loaded through the store cache. New folders write 64 KiB heap blocks instead of 1 MiB, so a cached word costs a small block (15.5). |
| 136 | v3 (planned): word to ordinal without a dictionary in RAM? | `words.hix`: immutable sorted runs of `(xxh3-128 key, ordinal)` with a Bloom filter, one run per commit, merged in tiers, listed in the manifest and memory-mapped. Keys are compared without reading the word text (collision probability about 2^-65 at 2^32 words); a text check would load a heap block per lookup on the push path (15.6). For review. |
| 137 | v3 (planned): the writer's dictionary? | Paged too: pending words in RAM, then a hot word cache in the budget, then `words.hix`. `dictionary_bytes` and `Error::DictionaryFull` go; a folder holds up to 2^32 words (15.7). |
| 138 | v3 (planned): index files? | A paged index format: directory and posting lists in independently compressed pages of about 64 KiB with a small page table read at open, loaded through the cache. Older compressed index files are read whole as one cache entry (15.9). |
| 139 | v3 (planned): release? | 0.3.0, breaking: `StoreOptions::working_memory` added; `cache_bytes`, `dictionary_bytes`, `Error::DictionaryFull` and `Store::words()` removed; `heap_block_bytes` defaults to 64 KiB. Format 3 (the manifest lists the `words.hix` runs); format 1 and 2 folders are read and upgraded at the first writable open (15.10, 15.11). Planned only: awaiting review before any code. Amended by 157 (2026-11-30): not 0.3.0, which is skipped; paged words take a later version whose number is not decided. `Store::words()` changed already in 0.4.0 (it returns `&Arc<Words>`); the removal planned here is of that. |
| 140 | Repository set-up for agents (2026-11-30)? | 51 skill pages from the gatotkaca skills academy in `skills/` (`skills/SELECTION.md`): no async or macro pages, since there is no async code and only one small macro (true when written; 0.4.0 added both, and the selection was not revisited); security pages because folders read from disk may be corrupt; characterization tests ahead of version 3. Contributor rules are in `CLAUDE.md`, so that the published `AGENTS.md` stays the guide for users of the crate. A `just verify` gate (clippy with `-D warnings`, both feature sets), a format-on-edit hook, `.editorconfig` and a pinned toolchain (1.100.0). No `docs/QA.md`: this table stays the one decision log. Amended by 197: the published `AGENTS.md` holds the rules for agents that write code with the crate; the guide to using it is `README.md`. Replaced by 198 (the sentence on `CLAUDE.md`): the contributor rules are in `AGENTS.md` section 4, and `CLAUDE.md` only imports it. |
| 141 | Writer lock, 0.4.0? | User: "the necessary file locking is implemented as per sqlite specification", "Writer only, SQLite VFS mechanics". On Unix the writer locks one byte of the `lock` file, SQLite's `RESERVED_BYTE` (`0x4000_0001`), with `fcntl(F_SETLK)`, retried on `EINTR`; a process-wide table keyed by device and inode, under one mutex, holds the handle of every locked file and every other handle opened on it, and closes them only with the lock (SQLite's `unixInodeInfo` and its unused descriptors). Readers still take no lock: `PENDING_BYTE` and the `SHARED` range are reserved for a reader protocol and not locked, because a lock nobody else takes excludes nobody. A 0.2.2 writer locks the whole file, which covers the byte, so old and new writers exclude each other. Three faults of the 0.2.2 lock are fixed by this (16.3): a lock lost when a drop raced a new lock of the same file in one process; a lock returned on a file that had been deleted; a leaked descriptor. Amends 122. |
| 142 | Lock dependencies? | User: "Add `nix`" for byte-range locks on Unix; Windows keeps the whole-file `LockFileEx` through `fs4`. `rustix` is removed (agent): its only use was the lock, and its `fcntl_lock` always locks the whole file. Windows is type-checked only on the development machine (decision 123). |
| 143 | Pluggable file I/O? | User: "have both async file and non async file paths using traits ... the non async uses std file underneath, and async implementation uses a simple std lib based blocking thread pool. user can swap these implementation"; "traits abstraction is zero cost ... avoid dyn". `FsBase` names the type of an open file; `FileSystem` (blocking, default `StdFs`) and `AsyncFileSystem` (futures, default `PoolFs`) build on it, and `Store<F>` and `AsyncStore<F>` are generic over them: static dispatch, no `dyn`, no boxed future. Agent: buffers go in and come back owned (a pool or a completion-based interface cannot borrow from the caller's stack, and one call shape serves both traits); the futures are not required to be `Send` (those of `PoolFs` are; a thread-per-core implementation may return others); an implementation does I/O on local paths and is not a virtual file system: the writer lock and the memory-mapped files stay on `std`, because locks and maps are properties of the local operating system and abstracting them would need `dyn` or a second set of associated types for no present user (16.4). |
| 144 | How the write side does I/O? | Agent: encode in memory, then write. Segment, index, heap, word-table and manifest bytes are produced by pure functions; only short driver functions touch the file system, and only those exist in a blocking and an async version. Cost, accepted: a segment and its index are held whole in memory before the write, where 0.2.2 streamed them to the file. How much the peak memory of a commit rises is not yet measured (16.13). |
| 145 | Store state without locks? | User: "reduce locks as much as possible", "eliminate potential deadlock condition"; "Add `arc-swap`". Everything a store changes after it is opened is a snapshot cell (an `Arc` replaced whole, read without a lock) or belongs to the writer token. One named exclusion stores to each cell, so no compare-and-swap loop is needed (rule S1, 16.2). Commits and the reloads of a read-only store are serialized by gates (an atomic flag and a list of waiters), which hold no lock and can be held across file I/O and across an `.await`. The segment block cache and the pool of open segment files are lock-free too. A reader of a writable store takes no lock at all (in memory mode: the buffer's own). Supersedes 49 and the lock order of 5.4; amends 126. |
| 146 | Which locks stay? | Agent: five, each a leaf or single-purpose, because a safe replacement would need `unsafe` outside the three permitted modules: the table of the writer lock (as SQLite guards its inode table), the writer token (several threads pushing on their own threads need mutual exclusion by definition), the writer of the words (taken under the token, never by a reader), the waiter list of a gate (touched only when the gate is busy), and the lock of the public in-memory `DataFrame`. Order: commit gate, writer token, `DataFrame::inner`, `Words::writer`; no guard lives across file I/O through the file system or across an `.await`. `just locks` fails the gate if a `Mutex<`, `RwLock<` or `Condvar` appears anywhere else in `src/` (16.1). |
| 147 | Pushes during a seal? | Agent: they fail with `Error::ReadOnly` at once. The freeze of a seal clears the writable flag under the token; if the seal fails, the frozen buffers take rows again and the flag is set again. Before, pushes waited behind the seal's file I/O under the write mutex, which cannot be done across an `.await`. Amends 126. |
| 148 | A panic or an abandoned call inside a gate? | Agent: a gate remembers it. A commit and a reload switch several cells, so a panic between two of them leaves memory inconsistent although every cell is whole; later `commit`, `seal`, `create_frame` and reloads return `Error::Corrupt` with the message of a poisoned lock, and the store is opened again. The future of an async commit or seal that is dropped while it writes poisons the commit gate the same way: rows stay readable, pushes go on (not after a seal), and the next writable open finishes the commit as after a crash. Recovering in place would be possible and was not built. Amends 131. |
| 149 | The word store? | User goal: fewer locks. `Words` replaces `Arc<RwLock<WordStore>>`: per-word slots in buckets that never move, a chain table replaced whole when it grows, two chain links per slot so that a rebuild does not disturb readers of the table before, and a single writer that stages the new words of a row and publishes them only when the row is stored (nothing is rolled back). `get` is wait-free, `lookup` lock-free. Breaking: `WordStore`, `SharedWords`, `Checkpoint`, `Dictionary`, `Heap`, `MemHeap` are removed and `Store::words()` returns `&Arc<Words>`. One link per slot, as first designed, was wrong (a rebuild rewrites links that readers of the old table still walk). Measured (16.9): 50.0 bytes per word against 65.0 at 1,000,000 words, 58.4 against 51.7 just after a bucket doubling at 1,500,000; interning a new word about twice as slow. Supersedes 23, 27, 64; amends 130. |
| 150 | The async default and `unsafe`? | **Replaced by 199** (the pool and its `unsafe` module are gone; the pool is `adaptif-gatotkaca-threadpool`). As it was: User: "Allow a third unsafe module"; "mpsc channels and other necessary channels implemented using adaptif-gatotkaca-utils crate". `src/pool.rs` holds a blocking pool over `GkTreiberMpmc` (jobs are an enum run by `match`, no boxed closure) and a one-shot completion. `PoolFs::default()` uses one pool for the process: 2 threads, started by the first file call, never stopped. User, during the work: the number of threads that can hand jobs to a pool is configurable (`PoolOptions { threads, producers }`, default 32 producers, up to 4,096), because a thread that finds no lane free runs its file calls itself. The module's soundness rules are at its top; `just miri` (8 seeds) and `just loom` (9 models) check them and are run when the file changes, not in `verify` (slow). |
| 151 | Does the library start threads? | Only where the caller asks: none for a blocking `Store`; the pool of a `PoolFs` when it is made (decision 199; before it was at its first file call); one thread per `IngestWriter`. No thread commits: `commit_if_due` stays the caller's, so the ingest thread never stalls in a commit and needs no second thread. Amends 103 and 130. |
| 152 | One code base for blocking and async? | User: "I/O-bearing calls get async twins generated from one body by an internal macro, `push_row` stays sync"; "use inline macro if not possible, avoid dyn". `io_impl!` (`maybe.rs`, a `macro_rules!`) emits each function that does file I/O twice from one body: an inherent method for `F: FileSystem` and a method of a private trait for `F: AsyncFileSystem`. Agent: `AsyncStore` and `AsyncFrame` are distinct public types that delegate to those traits, so a type may implement both file system traits; `clippy::await_holding_lock` is denied crate-wide so that no guard crosses an `.await` (16.6). |
| 153 | Async reads? | Agent: the row, value and query code stays one synchronous implementation over `RowSource`; an async read runs it over blocks that are already in memory, loads what it missed and runs it again. Making `RowSource` async would need boxed futures or a second query engine. As first specified (stop at every missing block) a cold scan was 2.2 to 37 times slower than the blocking store, so in a query a missing row-heap block is skipped and noted, all noted blocks are loaded together, and a scan takes three rounds; measured afterwards at 0.96 to 1.13 times the blocking store (16.7). Accepted: an async query holds every block it reads of one segment while it evaluates that segment, so `cache_bytes` does not bound an async scan. |
| 154 | A writer thread or the caller's thread? | User: "Both, selectable". `Frame::push_row` on the caller's thread stays the default; `Frame::ingest` starts an `IngestWriter`, one thread fed through a `GkTreiberChannel` that calls the same `push_row`, so the two paths cannot store different things. Agent: flush waits per sender (one counter for all senders was wrong: rows of another sender could stand in for rows still in the channel); rows in the channel are not crash-safe; a bounded writer holds a sender at 4,096 rows on the way (16.10). |
| 155 | `dyn` in the crate? (the `&'static dyn Splitter` part is replaced by 189) | User: "avoid dyn". `&dyn RowSource` parameters and the `&mut dyn FnMut` of `RowSource::with_entry` became generics. `&'static dyn Splitter` in `query::splitter_for` stays (agent): it selects between two zero-sized splitters once per query and is part of the public `Splitter` surface. No new `dyn` was introduced. |
| 156 | Faults found on the way (0.4.0)? | Fixed (user goal: "correctness and bug fixes"): `Store::create` did not sync `heap.bin` before the manifest that names its 8 bytes; a `heap.bin` shorter than the manifest says was zero-extended and appended to, and is now `Error::Corrupt`. A `heap.bin` that holds a word twice now fails to open with `Error::Corrupt` (the crate never wrote one). Known and accepted: on a store already sealed, two simultaneous `commit_if_due` calls can give one `Ok(None)` instead of `ReadOnly`; `Words::writer` is not re-entrant (a thread that holds it and encodes on the same words waits for itself; the old `RwLock` did the same). |
| 157 | Release of this work? | User: "fold into the planned, and we do 0.4.0 now." It is 0.4.0, dated 2026-11-30; there is no 0.3.0. The on-disk formats are unchanged (manifest format 2, `heap.bin`, segments, indexes, `words.idx`, epoch files): folders of 0.2.x open as they are. The working-memory budget and paged words of section 15 stay planned and are not built; they take a later version, whose number is not decided. Section 15 and decision 139 are edited only where this work changed what they build on. Amends 139. |
| 158 | Gates that stay? | `just check` (and so `just verify`) runs `just locks` (146) and `just unsafe-modules` (exactly `mapped.rs` and `filebytes.rs` carry `allow(unsafe_code)`; `pool.rs` was the third until decision 199), and clippy with `await_holding_lock` denied. `just miri` and `just loom` are separate recipes for the lock-free modules; each deletes its target directory when it ends. Still no CI (decision 123). |
| 159 | How are the lock-free parts checked, and how is a hang told from a slow run? | User (0.4.0, before release, after `cargo +nightly miri test --lib gate::` spun for more than 9 minutes on a test sized for a native run): "Write the scenarios broadly, many scenarios, but designed to run within a small window, 1 to 3 minutes at most. That ensures that if something runs for more than 3 minutes you have some deadlock." So: many small scenarios, one race each, sized under `cfg!(miri)`; `just miri` runs the tests of `pool`, `gate`, `snapshot`, `segment`, `words` and `ingest` as one group per module with several seeds, and `just loom` runs one binary per modelled module; every group and binary runs under `scripts/timebox.sh` with 180 s, and passing the box is a failure. Agent: `gate.rs` and the counters of `ingest.rs` take their atomics, lock and parking from loom under `--cfg gk_loom`, as `pool.rs` does, so the models run the code that ships; the price is that a build with that flag has a `Store` that only loom models can use. The chain protocol of `words.rs` is modelled by a stand-in (`OnceLock` and `arc-swap` are opaque to loom). Ten mutations made by hand were each caught (16.14). Still not part of `verify` (minutes), still no CI. |
| 160 | One cfg name for the loom builds? | Agent (plan `lock-free-completion`, D3): `gk_loom` stays the one name, also for `gate.rs` and `ingest.rs`. `pool.rs` must use the switch of `adaptif-gatotkaca-utils`, so a name of this crate's own for the rest would still leave a dependent that sets `gk_loom` with a `PoolFs` of loom types. The trap is documented instead (`AGENTS.md` section 8, 16.14). |
| 161 | A native guard for the ingest close handshake and the fence in `Sleepers::pick`? | Agent (plan `lock-free-completion`, D4): no; loom (and for the fence Miri) stays the only guard. The window is a few instructions and x86 hardware does not show a missing fence, so a native test would pass with the mutation and guard nothing. Said in 16.14. |
| 162 | A checker for the refresh of a mapped region? | Agent (plan `lock-free-completion`, D5): no loom model of `mapped.rs`. Its one racy step, the `rcu` of `Region::refresh` that keeps the longer chunk list, moved into `Snapshot::keep_longer` and is tested there (`snapshot::tests::the_longer_list_stays_when_several_threads_extend_it`), where Miri runs it. A loom stand-in would model `arc-swap`, which loom cannot see, and would not notice a change of the shipped code. |
| 163 | When is a speed change kept? | User (plan `lock-free-completion`, U3): "Internal only": no public API or format change. Agent (that plan, D6): each change is one commit, measured before and after on this machine with figures it names in advance (criterion: `--save-baseline pre`, then `--baseline pre` twice, the larger ratio; `examples/contention.rs` at 8 readers: 5 runs of each binary, alternating, ratio of the medians). Kept if one named figure is 3% better and none 3% worse, and `just verify`, `just miri` and `just loom` pass; otherwise `git revert`, with the figures kept in the decision log. A judge repeats a figure that decides a keep. Found by applying it (2026-12-03): the contention figure at 8 readers spreads by 15 to 40% from run to run on this machine (8 readers, a writer and a committer on 8 logical CPUs, a desktop in use), so a median of 5 cannot tell a 3% change; repeated, one change measured +8% and -14% (165). A later attempt needs a quieter measure first: fewer readers than CPUs, longer or more runs, or counts of cache misses. *(the measuring half is **replaced by 168**)* |
| 164 | Separate cache lines for the two counters of an ingest lane? | Agent (plan `lock-free-completion`, S1): `sent` (written by the sender) and `done` (by the ingest thread) each on a 128-byte line. **Reverted** (`8d3da1e`, reverted by `ba709b8`): `ingest/4 senders x 25,000 rows, then close` 384,074,061 ns before, 382,506,202 and 383,486,803 after, ratio 0.9985; nothing 3% better. The worker's reading: the ingest thread is the limit (3.8 us a row), not the line the counters share. The benchmark stays (`benches/store.rs`, group `ingest`). |
| 165 | `Frame::view` without upgrading the store's `Weak` in a writable store? | Agent (plan `lock-free-completion`, S2): a `read_only` flag on `Frame`, so a read of a writable store skips `Weak::upgrade` (a compare-and-swap on a count every reader shares) and two calls that return at once there. **Reverted** (`43b97fd`, reverted by `7d17a95`). The worker measured contention `row` at 8 readers 1.0809 (medians 1,642,759 and 1,775,641 reads per second) and `read/hydrate one random row` 1.0041, and kept it; the judge, with binaries built again from the same sources, measured 0.864 (medians 1,805,380 before and 1,559,927 after) and 1.0253, and reverted it. Same code, +8% and -14%: the figure is inside the noise (163). The code removes one shared write per read; that this is faster is not shown. **Replaced by 169.** |
| 166 | Read a cached block under an `arc-swap` guard instead of a cloned `Arc`? | Agent (plan `lock-free-completion`, S3): `SnapshotOption::peek` and `SegmentRows::with_column`, `with_heap`, `with_heap_at` in place of `column_data`, `heap_block`, `heap_at`, so a cell read writes no shared count. **Reverted** (`52dae34`, reverted by `5f2f793`). Better: `search/page of 50` 0.7006, `search/time range` 0.6986, `search/single char scan` 0.9389, `search/phrase` 0.9512, `read/hydrate 100 consecutive rows` 0.9551, `search/word + equals + range` 0.9701. Worse: `search/prefix suggestions 'rej'` 1.0697 (a path S3 does not touch: `words_with_prefix` reads no segment block; its `pre` of 156 ns was below the 167 to 170 ns of the baseline rounds), contention `row` at 8 readers 0.7608 and `search` at 8 readers 0.9231. Reverted by the rule as written. Re-applying it is `git revert 5f2f793`; its two new tests never ran under Miri. **Replaced by 171.** |
| 167 | Let a `View` hold the frame state's `Arc` once instead of four? | Agent (plan `lock-free-completion`, S4): the view keeps `Arc<FrameState>` and reads segments and buffers through it, three fewer shared counts per read. **Reverted** (`43f8fdd`, reverted by `5edcb55`): `read/hydrate one random row` 1.0264, contention `row` at 8 readers 0.8692 (medians 1,922,587 and 1,671,186); nothing 3% better. **Replaced by 170.** |
| 168 | How is a speed change measured? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 01; the user: "Use all as recommended. and you build this."): it keeps 163's 3% and its one commit per change, and replaces 163's contention figure ("`examples/contention.rs` at 8 readers: 5 runs of each binary, alternating, ratio of the medians": 10 threads on 8 CPUs, 15 to 40% spread) by `examples/readers.rs` (readers only, no writer, no committer) at half the logical CPUs, run by `scripts/ab.sh`: 7 alternating runs of 5 s, the ratio of the medians, and the two sets of runs must not overlap (the second smallest of one above the second largest of the other). One binary against itself: ratio 1.0032, not separated, runs within 4.4% (1,281,801 to 1,338,037 reads per second). A criterion figure stays the larger of two ratios against a saved baseline. Added while applying it: a row read that looks slower is checked with `perf stat` (instructions per read) before it decides, because the placement of code moved one figure by 4% with 0.4% more instructions (171). |
| 169 | `Frame::view` without the store? | Agent (unit 02, R1; replaces 165, whose flag was `read_only`: "a read of a writable store skips `Weak::upgrade`"): a flag `follows` shared by a store and its frames, true only in a read-only store whose manifest is mapped and not sealed. A read loads it and, when it is false, takes its snapshot without upgrading the store or loading `committed` and `epochs`, which a sealed read-only store also did for nothing. It goes from true to false at most once, stored last by the reload that finds the store sealed. **Kept:** `readers 5 4 row sealed` 1.0555 (medians 1,488,841 and 1,571,486 reads per second, separated), `row writable` 1.0429 (separated); `read/hydrate one random row` 0.9937 and 0.9973 (one thread shares no count). |
| 170 | A `View` holds the frame state once? | Agent (unit 02, R2; replaces 167, same design): `View { state: Arc<FrameState>, committing_rows, pending_rows }`. **Kept** under rule 168, where 167 was reverted under 163: `readers 5 4 row sealed` 1.0402 (medians 1,295,733 and 1,347,778, separated), `read/hydrate one random row` 0.9541 and 0.9508. |
| 171 | A cell read without a shared count? | Agent (unit 02, R3; replaces 166, which read under an `arc-swap` guard): a read over many rows (a query, the sort keys of a page, an index build) keeps the last block it read of each column and the last row-heap block in a `BlockMemo` of its own (`Cell`s, no atomics), so the cells of a block cost one fetch from the cache, not one each. No guard is held. The read of one row has no memo: it has one cell per block. **Kept:** `search/page of 50` 0.6329 and 0.6283, `search/time range` 0.6420 and 0.6417, `readers 5 4 page sealed` 1.4979 (medians 3,489 and 5,226, separated). Scans did not gain (`phrase` 1.03 and 1.01, `single char scan` 1.03 and 1.03). Row reads measured worse (`hydrate one random row` 1.03 and 1.05, `readers 4 1 row sealed` 0.96) and the change was kept all the same, on evidence that this is where the compiler placed unrelated hot code: 18,430 instructions per row read before, 18,507 after, the same branch and L1 misses, 9,540 against 9,948 cycles; and with both versions built with `-C llvm-args=-align-all-functions=6 -C llvm-args=-align-all-nofallthru-blocks=5` the changed code is 1.5% faster on that figure (medians 425,573 and 431,850, separated). |
| 172 | What does `Frame::rows` do when a look for news of the writer fails? | Agent (unit 02, R4; a bug fix): it yields that error once and ends. Before, `FrameRows` asked `Frame::len`, which counts a failed view as 0 rows, so the iteration ended as if the dataframe were finished: fewer rows and no error. The iterator now takes a view only when every row it knew of was yielded (one view per row less). `Frame::len`, `is_empty` and `pending_rows` still count a failed view as 0: they return no `Result` (open, `docs/TODO.md`; **replaced by 192**). `read/iterate 10,000 rows` 0.9558 and 0.9594. |
| 173 | What does `evaluate` do before it reads a posting list? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 03, E1 and E2): (E1) a `Range` that the source knows it does not hold (`RowSource::may_match_range`: for a segment, the smallest and largest cell of each block, no block read) ends the evaluation with no row, and so does the first posting list that is empty. (E2) A `Range` is checked on the cell of each candidate, not turned into a list of its own, when the shortest list an index gave has at most 1 row in 16 of the source. Both return the rows they returned before. Measured with fixed code alignment (decision 186): `search/word + one hour (10 segments)` 0.6999; `search/word 'user7' + whole-day range` 0.0214 and 0.0215 (197.9 to 4.2 us); `word + equals + range` 0.9425 and 0.9446. |
| 174 | What does a scan reuse from row to row? | Agent (unit 03, E3 to E5): (E3) one buffer for the symbols and one for the decoded text of the row being looked at (`tokenizer::symbols_into`), where every row allocated a `Vec`: `search/phrase` 0.4785 and 0.4803, `single char scan` 0.4955 and 0.4996, `scan/word (no index)` 0.4715 and 0.4730. (E4) A scan filter remembers its verdict per cell: the cell of a string is the place of its entry, and whole-string dedup makes rows share entries. `scan/equals level = ERROR (no index)` 0.4051 and 0.4112. The memo holds at most 65,536 cells per filter and source, never a cell whose entry an asynchronous source skipped, and is given up after 1,024 lookups with fewer than 1 hit in 8 (a column of distinct strings: `phrase` 0.96, `scan/word` 1.00 with it). (E5) A case-insensitive scan remembers per word (and per single character) whether its fold equals the filter's, where it folded every word of every row into a new `String`: `scan/word, case-insensitive (no index)` 0.2052 and 0.2005 (90.3 to 18.1 ms). The memo is `FastU64Map` of `adaptif-gatotkaca-utils`, keyed by the cell multiplied by an odd constant (the map uses the key as its hash). |
| 175 | How much of a result is put in order, and what does a count build? | Agent (unit 03, E6 and E7): (E6) `search_page` with an order puts only the rows up to the end of the page in order: one pass tells whether the matches are already in the order or in its reverse (a key that grows with the row number), otherwise `select_nth_unstable_by` and a sort of that part. The order has no ties (it ends with the row number), so the page is the one a full sort gives. `search/page of 50, sorted by a key in no order` 0.3006 and 0.3188 (1.51 to 0.45 ms), `page of 50, sorted by id` 0.9345 and 0.9625. (E7) `count` takes the number of matches of each unit without mapping them to global row numbers: `search/equals level = ERROR` 0.5905 and 0.5782, `word 'rejected' in msg` 0.63, `word in JSON 'line'` 0.61 and 0.62. |
| 176 | One zstd compressor per file? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 04, Z1): `codec::Compressor` keeps a zstd context for all the blocks of a segment (and of the words a commit appends), where `zstd::bulk::compress` made and freed one for every block: one per column per 4,096 rows. The frames are byte for byte the same (`codec::tests::a_kept_compressor_writes_the_same_bytes`, and the tests that compare segments). **Kept** (fixed alignment, 186): `store/commit 20k rows with indexes (zstd 3)` 0.6707 and 0.6717 (136.2 to 91.4 ms); at the default level 19 the compression itself is the cost: 0.9845 and 0.9910 (1.21 to 1.19 s); `build_indexes (4 segments)` 1.02 and 1.01. `just zstd-calls` (part of `just check`) refuses a one-shot compress outside `src/codec.rs`. |
| 177 | One zstd decompressor per reading thread? | Agent (unit 04, Z2): a thread-local `zstd::bulk::Decompressor` used by every block read, dropped after a frame that fails. **Not kept** (never committed): `read/hydrate one random row (cache_bytes 0)` 0.9987 and 1.0093, `read/open_read_only (10 segments)` 0.9974 and 0.9893, `open_read_only (100k rows)` 0.9835 and 1.0291, `build_indexes (4 segments)` 0.9896 and 0.9848: nothing 3% better. Making a decompression context costs nothing that shows beside decompressing a block; a block read keeps the one-shot call. |
| 178 | Can the caller choose which blocks a store keeps? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 05, C1; the user, 2026-12-03: "reduce memory usage by doing a selective caching, you can make this selectable by the user"; an exception to "internal only" of 163, on that request): yes, `StoreOptions::cache` is a `CacheOptions` with `column_blocks` and `row_heap_blocks` (both true by default: what 0.4.0 kept). A kind that is off is decoded for the read that needs it and not stored; the memo of a read (171) and the pins of an async read hold it meanwhile. Results never depend on the setting (`store::tests::results_do_not_depend_on_the_cache`, on both stores). The default is not slower: `read/hydrate one random row` 0.98 and 0.97, `search/page of 50, sorted by id` 1.01 and 0.98 (fixed alignment, 186). |
| 179 | Is there a limit for the whole store? | *(Its default, `None`, and its order, "the one filled longest ago first", are **replaced by 216**: 256 MiB, and the one used longest ago.)* Agent (unit 05, C2; carries out 134 in part, for blocks and indexes, not for words): `CacheOptions::store_bytes` (default `None`), beside `cache_bytes` per segment, which stays so that the default changes nothing. One `StoreCache` per store holds the sum; a reader counts a block before it stores it, and when the sum passes the limit whole segments are emptied, the one filled longest ago first. Whole segments because the cells have no clock per block: one would put a write on every read of a kept block, which 169 to 171 removed. No lock; the limit is a target (a block stored while its segment is emptied is kept and not counted until that segment is next emptied; one stored twice is counted twice). `Store::cached_bytes` reports the sum. Not worse by default: `hydrate one random row (cache_bytes 0)` 1.00 and 1.00, `readers 5 4 row sealed` 1.0033, not separated. Memory, a reader of a sealed store of 2,000,000 rows in 200 segments that counts a word and reads every 7th row (`examples/reader_memory.rs`, maximum resident set, three runs each, medians): default 529,572 KiB, `CacheOptions::small()` 73,060 KiB, a store limit of 4 MiB 11,796 KiB; the run takes 1.12, 0.92 and 0.90 s. On 100,000 rows `small` changes nothing (30,180 and 30,248 KiB): the blocks of that store never reach 64 MiB. Linux x86_64, AMD Ryzen 5 7520U. |
| 180 | When is an index file loaded? | *("dropped with them" is **replaced by 216**: an index on demand stays when the blocks of its segment are emptied at the segment's limit.)* Agent (unit 05, C3): `CacheOptions::indexes` is `IndexCache::AtOpen` (default, as 0.4.0) or `OnDemand`: the open reads no index file, the first query that needs one loads it, a compressed one is counted with the blocks of its segment and dropped with them, and one larger than the limit of a segment is used and not kept. A damaged or missing index file found on demand fails that query (`Error::Corrupt`, `Error::Io`) and is not replaced by a scan, which would give the right rows a thousand times slower and hide the damage (`store::tests::a_damaged_index_fails_the_query_not_the_open`). The load reads through `std` on the calling thread, also on an `AsyncStore`, as the load at open does. `read/open_read_only (10 segments)`: 8.93 ms at open, 0.77 ms on demand; the default 1.00 and 1.00, `search/word 'rejected' in msg` 1.00 and 1.01. |
| 181 | Can a folder have few files? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 06; the user, 2026-12-03: "use less file count, a mode that will produce like 4-5 files instead a bunch of them", and "5 files" means the committed data, with the pending files apart; an exception to "internal only" of 163, on that request): `StoreOptions::layout`, `StoreLayout::Files` (default, as 0.1 to 0.4) or `StoreLayout::Packed`: every segment is a part of `segments.bin` and every index and the word table a part of `indexes.bin`, so the folder holds `manifest`, `lock`, `heap.bin` and those two however many commits there were. The layout is chosen at `Store::create`, written in the manifest and never asked of an open. A part is byte for byte the file the other layout would have written (`store::tests::both_layouts_hold_the_same_bytes`), so the number of segments, the sizes and the results are the same. A packed folder is written as **manifest format 3** (a layout byte, an offset and a length per segment and index, the committed lengths of the two files, the place of the table); a folder of separate files is still written as format 2, byte for byte (`format_2_is_written_unchanged`), so 0.2 to 0.4 open what 0.5.0 writes there and refuse a packed folder with `UnsupportedVersion`. There is no converter between the layouts (the user, 2026-12-03). A commit appends the parts from the committed lengths, syncs each file once, reads the parts back, and then replaces the manifest, which is the commit point as before. Speed, fixed alignment (186), Linux x86_64, AMD Ryzen 5 7520U: the default layout before and after `store/commit 20k rows with indexes (zstd 3)` 0.97 and 0.99, `read/open_read_only (10 segments)` 1.00 and 0.99, `read/hydrate one random row` 0.92 and 0.94; packed against separate files in the same runs: the commit 87.1 and 87.5 ms against 86.4 and 88.4, the open 8.78 and 8.77 ms against 8.65 and 8.60, a row 1.74 and 1.84 us against 1.71 and 1.75. |
| 182 | Is a pack file cut back to its committed length? | Agent (unit 06): never. `heap.bin` is cut back at a writable open and before an append; a pack file is not, because a reader may have a part of `indexes.bin` mapped (a plain index, the word table), and cutting a file under a map is what the rule of `filebytes.rs` forbids (on Windows a truncation of a file with a mapped section is refused even above the mapped range: not verified here, `docs/TODO.md`). What a failed commit wrote stays above the committed lengths: nothing reads it, since `Manifest::decode` refuses a part that does not lie below the committed length of its file and a segment reader refuses a block outside its part (`Corrupt("block is outside its segment")`), and the next commit writes over it. It costs disk space, at most the largest commit that ever failed, and `Store::disk_bytes` counts it. The rule the map rests on: the mapped bytes of a pack file are never written again (a commit writes at or above the committed length the holder of the commit gate has; the map a commit makes of its own parts before the manifest is dropped before a failed commit returns). |
| 183 | Where does `Store::lookup_word` of a sealed store look? | Agent (folder `docs/run/optimization` (removed; in git history at d6fa0df), unit 07, F1): in the chains of the word store (`Words::lookup`), as every other store and as `query::prepare` already did. It went through a binary search of `words.idx` that compares a text at every step, although a sealed store has every word in `Words` too. The result is the same ordinal (`store::tests::lookup_word_agrees_with_the_word_table`). `search/lookup_word (sealed)` 0.5103 and 0.5082 (130 to 66 ns, on a vocabulary of a few thousand words). `words.idx` still serves prefix suggestions. |
| 184 | How much of `heap.bin` does a reader read when it reloads? | Agent (unit 07, F2): only the records after the heap length of the manifest it has (`read_heap_tail`, `decode_heap_records`). A read-only store that missed the epochs through which it would have got new words read `heap.bin` from byte 0 and decompressed every block, to keep the last few words: a cost in the vocabulary of the folder for every such reload. A commit appends whole records after the committed length, so that length is the end of a record and the word count of the same manifest is the ordinal of the next. A manifest whose heap is shorter than the one before is `Error::Corrupt("the manifest lost heap words")`. No benchmark: `store::tests::a_reader_that_missed_commits_reads_only_the_new_words` counts the bytes read from `heap.bin` (exactly the new end). |
| 185 | `ok_or` or `ok_or_else` on the decode paths? | Agent (unit 03, E0, found by a `perf` profile: `drop_glue::<Error>` was 6 to 8% of a row read): `ok_or_else`. `x.ok_or(Error::Corrupt(..))` builds the error also when `x` is there and then drops it, and since `Error` has variants that own memory that drop is a call, once per decoded word and varint byte. 49 places in `tokenizer`, `varint`, `codec`, `segment`, `dataframe`, `query`, `index`, `pending`, `mapped` and `store`. `clippy::unnecessary_lazy_evaluations`, which asks for the eager form, is allowed crate-wide in `lib.rs` for this reason. `read/hydrate one random row` 0.6334 and 0.6346 (2,925 to 1,853 ns), `hydrate 100 consecutive rows` 0.6622 and 0.6741, `search/phrase` 0.6529 and 0.6719, `single char scan` 0.6316 and 0.6391, `readers 4 1 row sealed` 1.2754 (separated). |
| 186 | Which build gives a criterion figure? | Agent (unit 03; refines 168): one built with fixed code alignment, `-C llvm-args=-align-all-functions=6 -C llvm-args=-align-all-nofallthru-blocks=5` added to `RUSTFLAGS`, in a target directory of its own, for the baseline and for the change. Reason: in the default build a figure moves with where the linker happens to put unrelated hot code. `search/word 'rejected' in msg` measured 1.35 worse for a change that adds a few instructions to it (16.3 to 22.0 us) and 0.9966 with fixed alignment, and had flipped between those two values for code that did not change; a row read measured 4% slower with 0.4% more instructions and the same cache and branch misses (171). The released crate is built as before: the flags are for measuring only. |
| 187 | Is `varint::get` inlined by the compiler's choice? | Agent (found while unit 05 was built): no, it carries `#[inline(always)]`. It is the innermost step of every decode loop (a posting list, a symbol stream), and with the cache of unit 05 in the tree, which touches none of that code, the compiler stopped inlining it into `SegmentIndex::postings`: `search/word 'rejected' in msg` went from 10.6 to 27.7 us, `equals level = ERROR` from 20.3 to 54.8 us, `word in JSON 'line'` from 83 to 225 us (a `perf` profile: 37% in `postings`, 20% in `varint::get` as a function of its own). `#[inline]` alone changed nothing (ratios 1.000 and 0.998); `#[inline(always)]` gives 10.9, 20.9 and 86.4 us back (0.40, 0.38, 0.38). On the tree without unit 05 it is also a gain where the compiler had not inlined: `read/hydrate one random row` 0.89 and 0.90, `hydrate 100 consecutive rows` 0.88 and 0.89, `search/phrase 'in 5'` 0.80 and 0.81, `word 'rejected' in msg` 1.00. `tokenizer/encode 1000 JSON strings` (1.04, 1.04) and `push_row x1000 (in memory)` (1.02, 1.03) do not execute the function (K5 of unit 01). Fixed alignment (186), Linux x86_64, AMD Ryzen 5 7520U, with an editor running beside the measurement. |
| 188 | Which manifest format number does paged words take? | User (2026-12-07, plan `no-dyn`): "newest wins, and renumber as recommended". 0.5.0 gave manifest format 3 to the packed layout (decision 181), while section 15 still planned its `words.hix` runs as "format 3". The shipped number stays; the plan of section 15 is format 4, in 15.11 and its build order. "Version 3" there still names the planned crate version, not a manifest format. |
| 189 | `dyn` in the crate? | User (2026-12-07, plan `no-dyn`), after `adaptif-gatotkaca-utils` 0.18.1 made it a rule of its own code and asked its users to follow it: "yes you should not use any dyn, adopt it crate-wide, no problem with breaking change". **Replaces the part of 155 that kept `&'static dyn Splitter`.** No `dyn` in `src/`, `tests/`, `benches/`, `examples/`, `README.md` or `AGENTS.md`. `Tokenizer::encode`, `encode_with` and `split_words` are generic in the splitter (breaking for a caller that passed a `&dyn Splitter`); `ColumnSplitter { Default, JsonEscape }` (new, public) is the splitter chosen at run time by a column's `json_escapes` flag, a `match` where a trait object was. Test hooks and tables that held closures are enums, fn pointers or generic helpers; the harness examples share `examples/common/failure.rs` in place of `Box<dyn Error>`. One line stays, `Error::source` in `error.rs`, whose signature is the standard trait's; it carries `// dyn-allowed: <reason>`. `just no-dyn` (in `just check`, `scripts/check_dyn.sh`) fails on any other. Speed is not claimed: the generic encode was not measured against the trait object. |
| 190 | Does the pool use the oneshot and the node pool of utils 0.18? | **Replaced by 199** (`pool.rs` is gone). As it was: User (2026-12-07), after a review of `pool.rs` and `ingest.rs` against `GkOneshot*` and `GkTreiberPool`: "apply 1,2,3, and use the zero-allocation variant of pool.rs right away. use macro in pool.rs so that you can eliminate the cumbersome variants". (1) The home-made `Completion`/`Completer`/`Abandoned` (about 175 lines, 8 of the 10 `unsafe` sites, rules V and W, five loom models and ten tests) is the oneshot of `adaptif-gatotkaca-utils`; `Abandoned` is `Stopped`. (2) The call is the queue's node: `GkOneshotNode<Reply, Waker, Option<Call>>`, from a `GkTreiberPool` owned by each submitting thread (64 nodes to a block, about 8 KiB for `PoolFs`), from the heap when the pool cannot be used. One node serves for the queue's job, the request and the reply, so the `Box` of a job and the `Arc` of a completion are gone. (3) One reply type for all calls is what a queue of one node type needs, so `pool_calls!` writes the enums of calls and replies, the `match` (`gk_dispatch!`), the thread-locals and a typed `async` method for each function; a reply of the wrong variant is `Stopped`, not a panic. **Not done, and why:** the `ingest.rs` flush was left as it is (see `docs/TODO.md`): a oneshot could wake it, but `Lane::take_back` lowers `sent` with no event for the ingest thread to see, so a pending flush could be left waiting. **Costs:** a thread that submits keeps a block of nodes (about 8 KiB) until it ends; a receiver polled again after its value returns `DISCONNECTED` where the old completion panicked. **Checked:** `just verify`, `just loom` (34 s) and `just miri` (all groups inside their boxes; `pool` 41 s on this machine, an aarch64 Mac, with its 18 tests and 16 seeds). No speed figure is claimed. |
| 191 | Is a range on a float column IEEE comparison or the order of the stored bits? | Agent (2026-12-08), after a review found that `range(c, Some(F64(0.0)), None)` leaves out `-0.0`: **the order of the stored bits, documented**, not changed. Cells keep a float bit-exactly (decision 32) in an encoding whose unsigned order is IEEE 754 `totalOrder` (`f64::total_cmp`): `-NaN < -inf < ... < -0.0 < +0.0 < ... < +inf < +NaN`. Ranges, the block statistics that skip blocks, the indexes and `OrderBy` all use it; IEEE `<=` would need a second comparison on every float cell and in the block statistics, and would make a sort and a range of the same column disagree. What a caller sees: a bound of `0.0` excludes `-0.0` (give `-0.0` as the lower bound to include both); a range with any bound excludes the NaNs on the other side of it (a range from `-inf` to `+inf` excludes every NaN); an unbounded side includes them. Pinned by `store::tests::a_float_range_follows_the_total_order`. |
| 192 | Do the counts and word lookups that read the writer's state return a `Result`? | User (2026-12-08): "use zero cost abstraction to fix the problem, so that it can return something meaningful to the user; breaking changes is okay as long as the cost is still zero". **Yes, `Result`; replaces the last two sentences of 172** ("`Frame::len`, `is_empty` and `pending_rows` still count a failed view as 0: they return no `Result`"). `Frame::len`, `is_empty`, `pending_rows`, `Store::pending_rows`, `frame_names`, `lookup_word` (`Result<Option<u32>>`: `Ok(None)` is "no such word") and `words_with_prefix`, and the same on `AsyncFrame` and `AsyncStore`, return the error of the view or the reload they already took, where they answered 0, `None`, an empty list or old names. No `try_` twins: one name per question. **Cost:** none at run time, the same view and reload as before, with their result passed on instead of dropped; callers write `?`. A breaking change of the public surface: the next release is 0.6.0. `commit_if_full` and `commit_if_due` now return such an error too, where they saw no pending rows. |
| 193 | Does a search check the text of the rows a hashed index list gives? | User (2026-12-08): "for hash only matches, can you just check equality in bytes?", then "add options for turning hash only matches, or hash + equality". The `KIND_EQUAL` index of a text column and the `KIND_FOLD` index (for `word_ci`) are keyed by a 64-bit xxh3 hash, so texts that share a hash share a list. **`StoreOptions::text_match`, a `TextMatch`**: `Hash` answers from the list; `HashAndBytes` also puts the filter among the scans, which decode the entry of every candidate row and compare its text (or its folded words), once per distinct cell. **Default `Hash`** (agent): the cost measured on this machine (aarch64 Mac, `cargo bench --bench store -- search/`, two runs against a baseline of the code before) was `word, case-insensitive` 15.1 µs to 825 to 839 µs, `equals level = ERROR` 28.3 to 173 to 175 µs, `page of 50, sorted by id` 217 to 403 to 419 µs, `word + equals + range` +10 to +12%; a chance collision needs about 2^32 distinct texts in one column to be likely, and a crafted one only puts extra rows into a search. Choose `HashAndBytes` where logged text comes from people who must not be able to do that. A case-sensitive word (keyed by its ordinal), a phrase (always checked) and `equals` on a non-text value are exact either way. Test: `query::tests::hashed_lists_are_checked_byte_for_byte_unless_hash_only`. |
| 194 | Does `simdutf8` speed up the UTF-8 checks? | User (2026-12-08): "for byte check i think you can utilize simdutf8 crates to speed up the bytes processing ... it will speed up string parsing significantly too". The byte check of decision 193 validates nothing (it compares decoded bytes; its cost is reading the entries). The crate validates UTF-8 at four places: a hydrated string (`dataframe.rs`, `Tokenizer::decode_string`) and the words loaded at open and recovery (`store.rs` heap records, `pending.rs`). **Measured, not adopted** (agent; **replaced by 195**). Upper bound, with `simdutf8::basic::from_utf8` and then `String::from_utf8_unchecked` (an `unsafe` outside the three modules, for the measurement only), two runs against a baseline on this machine (aarch64 Mac, `cargo bench --bench store -- read/ tokenizer/`): `hydrate one random row` −1.8% and −5.3%, `(packed)` −3.2% and −5.9%, `hydrate 100 consecutive rows` −2.0%, `iterate 10,000 rows` −1.5%, `open_read_only (10 segments, indexes on demand)` +3.0% and +1.9% (short words, where `std` with its ASCII fast path is quicker), `open_read_only (100k rows)` +1.2% and +1.5%. Under 163/168 that is no keep (a hydration gain under 3% in one run, an open 3% worse), and a keep would also need a new dependency and an `unsafe` constructor outside `mapped.rs`, `filebytes.rs` and `pool.rs`. Log text is mostly ASCII and short per value, which is where `std::str::from_utf8` is already fast. |
| 195 | Does the crate use `simdutf8`? | User (2026-12-08): "we had a lot of string processing going on this crate, and i want you to use simdutf8, to make helper methods that can accelerate heavy string parsing". **Yes; replaces 194** ("measured, not adopted"). What changed from 194: no `unsafe` constructor and no second validation. (1) `src/utf8.rs`: `str_of` and `string_of`, the one place that checks text read from a file (`Error::Corrupt` on damage), with `simdutf8::basic` from 64 bytes on and `std` below (most words are a few bytes, where `std`'s ASCII fast path is quicker). The heap records, the pending words and the strings of the binary formats go through it. (2) A string is hydrated into a `String` from pieces that are text already (`tokenizer::decode_string_with`, a `TextOut` sink): the words of the word store and characters are pushed as they are, a rendered run is ASCII, and only an opaque run, whose bytes come from the file, is checked. The whole text is never validated again, where it was by `String::from_utf8` before. The byte decoder (`decode_with`, into a `BufMut`) is unchanged. simdutf8 only validates UTF-8: the splitting and tokenizing of text that comes in as `&str` needs no check and is not touched. **Figures** (this machine, aarch64 Mac, criterion, against a baseline of the code before taken right before, two runs): `hydrate one random row` −6.9% and −3.4%, `iterate 10,000 rows` −6.1%, `hydrate one random row (cache_bytes 0)` −2.3% and −4.7%, `(packed)` −2.0% and +2.0%, `hydrate 100 consecutive rows` +1.5%; the opens +0.4 to +2.6% (their code gained only a length test before the same `std` call; placement, as in 168), `encode 1000 JSON strings` +0.4%. A keep under 163/168: one figure 3% better in both runs, none 3% worse. Tests: `utf8::tests::short_and_long_inputs_are_checked_alike`, `tokenizer::tests::a_damaged_opaque_run_fails_the_string_decoder_only`. |
| 196 | Are long ids, hashes and long numbers that the tokenizer stores inline found by `word`, `word_ci` and `phrase`? | User (2026-12-08), choosing among A (scan the inline runs), B (put such runs in the dictionary: larger files) and C (document; use `equals`): "A". **Yes; replaces 95** ("inline runs are not words (use equality)") for the runs that hold one run of letters and digits: opaque runs, hex runs, and base64 runs without punctuation. Before, `word("ArrayIndexOutOfBoundsException")`, a git SHA or an order number of 16 or more digits found nothing, while the same text one character shorter, or of lower entropy, was found: whether a word matched depended on how the tokenizer stored it. Agent: such a run is one word, whole, compared by its text (opaque: the stored bytes; hex and base64: rendered); runs longer than the longest text a filter compares are neither copied nor rendered. A word or phrase that the store's `TokenizerOptions` may store inline (`may_store_inline`; for `word_ci`, `may_store_inline_folded`: the fold of an ASCII run has its length and its hex digits in lower case, and a fold lowers the entropy by at most one bit) is scanned, as the runs are in no index; any other query is answered as before, with no extra work but that shape check (no entropy for words shorter than the thresholds). Not B: an index entry per inline run would cost about 20 bytes per id, against small files first (11). UUIDs and base64 with `+/-_=` stay non-words: their pieces would make every word missing from the dictionary a scan, and random base64 would match short words. The tokenizer no longer takes a base64 run that a letter or digit outside ASCII goes on from (it was cut out of a longer word); decoding is unchanged, and folders written before keep such runs. Known limits: `word_ci` may miss an inline run spelled with characters outside ASCII whose fold has another length (the Kelvin sign, the long s, Latin ligatures), and a reader opened with other tokenizer thresholds than the writer's may miss runs. |
| 197 | What goes in `AGENTS.md`, and what in `README.md`? | User (2026-12-09): "make agents.md purely contain development instructions for agent. for recipes, benchmark, and any other unrelated to development rule, move it to readme.md". **Amends 140**: the published `AGENTS.md` holds only the rules for agents that write code with the crate (sections 1 to 3: the golden rules, the errors, the testing rules). The recipes, the choice of options with its figures, the column types, the mapping of log shapes and the mental model moved to `README.md` (Concepts, Schemas and columns, Write options, Recipes). The async program and the ingest writer's code were already in `README.md` ("Async", "The ingest writer"), so the recipes point there and keep their extra sentences. Rule 1 no longer repeats the 0.1.x and 0.2.x upgrade notes; they are in `CHANGELOG.md` and under "Upgrading from 0.2.x" in `README.md`. Reason: a rule is what an agent must obey while it writes code; the recipes, figures and tables are reference that goes stale and that a reader looks up. Numbering: the testing rules are section 3, so decision 160's "`AGENTS.md` section 8" now means section 3. Records under `docs/run/` (removed; in git history at d6fa0df) keep the old numbers. Replaced in part by 198: `AGENTS.md` also holds the rules for changing this repository (section 4), so it is no longer only the rules for writing code with the crate. |
| 198 | Where do the instructions for agents live, and what does `CLAUDE.md` hold? | User (2026-12-09): "now merge claude.md to agents.md and make claude.md points to agents.md. agents.md contain only instructions for agent, and something that is for human is moved to readme.md". **Replaces the `CLAUDE.md` part of 140 and the scope of `AGENTS.md` in 197.** `AGENTS.md` now holds every instruction for an agent: sections 1 to 3 (writing code with the crate: golden rules, errors, testing; numbers unchanged) and section 4 (changing this repository: the request, the docs and decision-log process, plans, troubleshooting, the checks, skills, tools, formatting and the rules), taken over from `CLAUDE.md`. `CLAUDE.md` is one import line, `@AGENTS.md`, so an agent that reads `CLAUDE.md` gets the same rules. What is for people moved to `README.md` "Contributing": the layout, the table of `just` commands, the release, the priorities and the note that the project has no CI. Reason: one file to keep in step, and the rules an agent must follow are not split across two places. Consequence: the published package (`Cargo.toml` `include` lists `AGENTS.md`) now carries the contributor rules too; a decision on that is left to the user. |
| 199 | Does the crate keep its own blocking pool, and who owns the pool of `PoolFs`? | User (2026-12-10): "update adaptif-gatotkaca-utils to 0.19.0, add adaptif-gatotkaca-threadpool 0.2.0 ... remove current thread pool implementation, and use adaptif-gatotkaca-threadpool, do not provide alternative threadpool, so we can simplify the code. for the threadpool, add a constructor for us to receive a threadpool in the constructor, so that we can share the threadpool with other application as well. add getter to get the threadpool from this logsquash". **Replaces 150 (the pool, its `unsafe` module and `PoolOptions`) and 190 (the oneshot and node pool of utils in `pool.rs`).** `src/pool.rs` (about 1,100 lines, `pool_calls!`, `Sleepers`, `BlockingPool`), `tests/loom_pool.rs` and the miri group `pool` are deleted; `PoolFs` holds a `GkThreadPool` (16.5). New: `PoolFs::new(GkThreadPool)` (**public, with `PoolFs::get_threadpool()`: replaced by 200**, first a `PoolFs` that took a pool, `Some(pool)` or `None`, then, on 2026-12-11, the pool moved to the store: `AsyncStore::builder().thread_pool(pool)` and `AsyncStore::is_my_pool()`, see 16.5; user, 2026-12-10: "ensure constructor can accept both with pool or without. if user didn't provide threadpool then we create our own"), `PoolFs::get_threadpool()`, `AsyncStore::get_threadpool()` (named `pool()` and `thread_pool()` at first; renamed at the user's request), the re-export `GkThreadPool`, `AsyncStore::builder()` (`AsyncStoreBuilder::thread_pool`, `create`, `open`, `open_read_only`, `build_indexes`) and `AsyncStore::is_my_pool()`. Gone (breaking): `PoolOptions`, `PoolFs::with_threads`, `PoolFs::with_options`, `PoolFs::configure_default`, `Default` for `PoolFs`. **Consequences:** `unsafe` is in two modules, `mapped.rs` and `filebytes.rs` (`just unsafe-modules` and the rules in `AGENTS.md` follow); the minimum Rust is **1.88**, the thread pool's (it was 1.85; a minor version bump, `README.md` "MSRV"); utils 0.19.0 removed `GkTreiberMpmc` (the old pool's queue) and `FastU64Map` (the verdict and fold memos of `query.rs`), so the memos use a `HashMap` with a hasher that takes the `u64` key as the hash (`query::KeyHasher`, the same behaviour, decision 174); the examples run their futures with `gk_block_on` of utils 0.19 in place of a hand-written `block_on` (the tests keep `gate::tests::block_on`, which counts the waits). **Not measured:** nothing here claims a speed figure; the file calls now take the thread pool's path. **Replaced in part by 207:** the handle is an interface now, not a `GkThreadPool`. |
| 200 | Who owns the pool, and how long does it live? | **The mechanism (an `Arc` in the store, a `Weak` in `PoolFs`, `STORE_GONE` in `run`) is replaced by 204; the goal stands.** User (2026-12-11): "in logsquash crate, store are the handle that represent the crate, therefore it is logical if the threadpool is created there, because store operation, is what invoke the fs. now, if the lifetime of the fs can exceed the store, that's a big question, you must ensure that the lifetime of that thing, is less than or at most equal of the store. there is no other way to go." **Replaces** the part of 199 that read "`PoolFs` keeps a clone of the handle ... a pool kept only in the `AsyncStore` handle would shut down with it and cancel those reads" (retired in 16.5): the dataframes that outlived the store kept the pool alive through `PoolFs`. Now the `AsyncStore` is the only strong owner (`Arc<GkThreadPool>`), `PoolFs`/`PoolFile` hold a `Weak`, and a call made after the store was dropped fails with `Error::Io` (`STORE_GONE`) without running. **Consequences (breaking):** `PoolFs::new` and `PoolFs::get_threadpool` are not public any more; `AsyncStore::get_threadpool()` returns `Option<&GkThreadPool>` (`None` for a file system of your own); a frame must not be used after its `AsyncStore` is dropped (one test did, and was fixed). The pool crate has no weak handle, so the `Arc` is the crate's own. **Rejected:** frames holding the store strongly (the pool then ends with the last frame, not the store), and a lifetime parameter on `AsyncFrame` (a breaking change of every signature). |
| 201 | Findings of the whole-repository pass (2026-12-11): what changed, what was not done | User: "anything can be breaked, as long as it improve performance, it improve reliability"; asked for a correctness and simplification pass over the whole repository. Done (each with a test, see the changelog "Fixed"): the pending chunk cut at the published length (`refresh` maps only chunks that start before the length), per-dataframe recovery of damaged pending files (`Pending::open_recovering`), relaxed load plus fence on read-only counter maps, `remove_other_epochs` with an empty `keep`, fractions finer than a nanosecond, `Frame::view` of a dropped following store (`STORE_GONE`, now "the store was dropped", also for the blocking store), manifest validation, `search_page` window. **Done afterwards, as decision 202** (the cap on block sizes, below). **Rejected, with the reason:** an `AsyncFrame<'store, F>` lifetime (it would make a use after the store a compile error, but the frame stops being `'static` and cannot move into a spawned task that does not own the store, and gains no speed: the weak upgrade is one atomic per file call); (replaced by 202: the cap on block sizes); a bounded heap for an ordered `search_page` (every match needs its key anyway; the unordered window is the common case). |
| 202 | A cap on the size of a block a reader will allocate | User (2026-12-11): "implement block size cap", after the pass that found that a crafted zstd frame whose stated size matches a crafted `raw_len` made `zstd::bulk::decompress` reserve up to 4 GiB (row-heap blocks and compressed indexes had no expected size; column blocks already had one). **No format change.** Writer: a value is at most `MAX_ENTRY_BYTES` (64 MiB; `RowEncoder::prepare`, `ValueOutOfRange`), a block target size is cut to it (`DataFrame`, the pending buffer, `encode_heap_blocks`), and a block of the row heap is closed at its target plus one entry, so it is at most `MAX_BLOCK_RAW_BYTES` (128 MiB); a block length that does not fit 32 bits is `HeapFull` (it wrapped). Reader: `Index::decode` takes the size of every row-heap block but the last from the table of starts (a block runs to the next start; the first starts at 0), and the last one, the heap blocks of `heap.bin` and the segment blocks from the cap; the segment index and `LSQIDXZ1` files are capped at 1 GiB (`MAX_INDEX_RAW_BYTES`, far above a real one: a table entry per block). `decompress_exact` takes the cap. **Not covered:** a crafted frame that really expands to the cap (128 MiB, or 1 GiB for an index) still costs that much, as any zstd file does; the cap bounds it. **Breaking** for a folder that holds a value or a block above the limits (none by default); `README.md` "Limits and semantics". Tests: `codec::tests::a_raw_length_above_the_cap_is_refused`, `segment::tests::a_row_heap_block_of_another_size_than_the_table_says_is_corrupt`, `dataframe::tests::a_value_beyond_the_entry_cap_is_refused`. |
| 203 | Second pass (2026-12-11): what was done and what was left | User: "perform another full pass ... and reproduce the bugs if found". Six reviewers each in a git worktree wrote a failing test for every claim; the ones that reproduced are fixed (changelog "Second pass"), and the first pass's changes were checked for what they introduced (the `Epoch::open` change made a lost live epoch invisible to `RecoveryReport`; the decoder's number checks needed the writer to refuse the same numbers). **Left, with the reason:** (a) the row heap is published before the cells, so a kill between the two keeps the absent row's entries as dead bytes (a counter for the row-heap length at the last row would be a format change for a few bytes; documented in 14.8); (b) a hex run that is in the dictionary is stored inline: ordinals for it would make the encoding of a run depend on the dictionary at that moment, and a search must encode as the insert did (the opaque rule has the same dependence, and a different guard); (c) `%Z` is skipped when parsing, as chrono does: a zone name cannot be read without a zone database, so the text is taken as UTC; (d) a text format that does not fit its column type (`%H:%M:%S%z` on a time of day) drops what the type cannot hold: not validated; (e) `.take(8)` in `decode_column` and the `use fs4 as _` are redundant and harmless, left. | 
| 204 | Can the pool crate's ownership replace the store's own bookkeeping? | User (2026-12-11): "update adaptif-gatotkaca-utils to v0.3.0" (read as `adaptif-gatotkaca-threadpool` 0.3.0: utils is at 0.19.0 and has no 0.3), "remove all `is_my_pool` defensive code, as now handle ownership is deterministic, and you can call shutdown from clone without any effect". **Replaces the mechanism of 200:** with 0.3 the owner's drop shuts the pool down for every handle and a clone's `shutdown_timeout` does nothing, so the store holds the owner and the file system holds clones; the `Arc<GkThreadPool>` in the store, the `Weak` in `PoolFs` and `PoolFile`, the upgrade in `fs::run` and the `AsyncStore::is_my_pool` field and method are removed (the pool's `is_my_pool()` answers). **Consequence, a change of 200:** a pool that the program gave now outlives the store (the store held a clone); only the pool that the store made ends with it, as the user asked for the store's own pool. A call after the shutdown is "task was cancelled" (was "the store was dropped"). **Breaking:** `AsyncStore::is_my_pool()` is removed; give a clone of your pool and keep the owner (a moved owner is shut down by the store's drop). **Replaced in part by 207:** the handle is an interface now (ownership is unchanged). |
| 205 | Which version is the release of the unreleased work (threadpool, block caps, the two review passes)? | User (2026-12-11): "we're releasing v0.7.0". **Version 0.7.0**, dated 2026-12-11, not 0.6.2: the unreleased changes remove public items (`PoolFs::configure_default`, `PoolOptions`, `PoolFs::with_threads`, `PoolFs::with_options`, `Default` for `PoolFs`), raise the minimum Rust from 1.85 to 1.88 (a minor version bump, `README.md` "MSRV") and refuse folders with values or blocks above the new limits (`CHANGELOG.md`, "Changed (breaking)"). In 0.x a breaking change is a minor bump. The on-disk format is unchanged. Depends on `adaptif-gatotkaca-threadpool` 0.3.1, the latest on crates.io (user, 2026-12-11: "lates threadpool is 0.3.1"; it takes the owner-only shutdown of 0.3.0 and adds `is_shutdown()`). Tagged `v0.7.0` locally; not pushed and not published (the release script's push and publish steps were not run). |
| 206 | Where do the formatting rules live, and does anything format a file as it is edited? | User (2026-12-13): "delete the whole format hook, and make the formatting rules via justfile". The hook (`scripts/format_hook.sh`, run after each edit through `.claude/settings.json`) is deleted with both folders it needed. The rules are in the `Justfile`: `fmt-rust` (`cargo fmt`, configured by `rustfmt.toml`), and `fmt-shell` and `check-shell` (the `shfmt_flags` variable). Nothing formats on edit: `just fmt` is run by hand, and `just check` fails on unformatted code. Reason: the hook duplicated the rules in the `Justfile` and ran only in one agent tool; `just` is on every machine the repository is worked on. |
| 207 | Is the blocking pool an interface, and is the handle that a store shares one too? | User (2026-12-13): "update adaptif-gatotkaca-threadpool to 0.4.0. then modify with_threadpool() to accept an interface of the threadpool, not the concrete type. and sharing the threadpool also share an interface of the handle, not the concrete handle." **Amends 199 and 204 in the type of the handle; their ownership stands.** `adaptif-gatotkaca-threadpool` 0.4.0 provides `BlockingExecutor` (`spawn`, `spawn_mandatory`, `is_my_pool`, `is_shutdown`, with the handle and error types of the engine), and that is the interface. `AsyncStoreBuilder::thread_pool` takes a `StorePool`: a `BlockingExecutor` that is `Clone + Send + Sync + 'static`, with `own_pool()`, which makes the pool of a store that is given none (`GkThreadPool` makes one; the default fails). `AsyncStore<F, P>`, `AsyncStoreBuilder<P>`, `PoolFs<P>` and `PoolFile<P>` take the pool type, with `GkThreadPool` as the default, and `get_threadpool()` returns `Option<&(impl BlockingExecutor + Clone)>`. Reason: a store holds its pool without `dyn` (decision 189), so the pool is a type parameter, and the interface is what a caller needs: to spawn, to ask whether it owns the pool, and to share it. `with_threadpool()` does not exist: the method is `thread_pool`, which is kept under its name. Ownership is unchanged (200 and 204: the store holds the owner of a pool it made, and a given pool is held as a clone). Breaking for code that names the handle's type or calls `GkThreadPool`'s own methods on `get_threadpool()`. Checked by `just verify`, with `an_async_store_given_another_pool_type_runs_on_it` for a pool of another type. Plan: `temp_plans/threadpool-0.4-interface.md`. |
| 208 | Does a pool need a trait of this crate beyond the interface? | User (2026-12-13): the async store takes only the threadpool interface as its parameter, not a concrete type, so that any compatible pool works. **Amends 207:** `StorePool` has no `own_pool()` and no manual impl: it is `BlockingExecutor + Clone + Send + Sync + 'static`, implemented for every such type. The pool that a store makes when given none is the builder's business: `AsyncStore::builder()` holds the maker of a `GkThreadPool` (a `fn` field), and `thread_pool(q)` drops it. Checked by `just verify`; the test pool of another shape implements only `BlockingExecutor`. |
| 209 | In which order do the file handle calls take their arguments? | User (2026-12-13): "i think our argument positioning should be corrected so it can be compatible with major filesystem provider." `FileHandle` and `AsyncFileHandle` take `read_exact_at(buf, offset)` and `write_all_at(data, offset)`: the buffer first and the offset last, as `std::os::unix::fs::FileExt`, tokio's `read_exact_at` and monoio's `read_exact_at` do (the runtime of the gatotkaca engines too), so an engine's file implements them without reordering. The results (`io::Result<Vec<u8>>`, the buffer back) are unchanged. Breaking for code that implements the traits or calls the methods, in 0.8.x unreleased. Checked by `just verify`. |
| 210 | How does recovery know that pending rows name words that a power loss took? | Agent (2026-12-24, bug hunt; not a user decision). The count of an epoch's words is in its header and the rows of a dataframe are in that dataframe's counter file: two unsynced files, so after a power loss the header can be older than the rows. Those rows were kept, unreadable at first and then read, and committed, as other text once later rows gave their ordinals to new words. **A free slot of the frame counter file, `words_needed`, holds the word count of the store at the frame's last published row**, stored before the row is published. It is in the page of the row count, so the two come back together. A writable open that finds it above the words it recovered takes the buffer as damaged: its files are deleted, the buffer starts again and `pending_files_missing` is reported (as for a zeroed counter file). No version bump: the slot was unused and zero, an older writer ignores it, and zero ("not known") passes the check. A store that only reads does not check: its words lag its rows by design. Rejected: scanning every recovered row for an ordinal past the word count (the cost of decoding all pending rows at every open). Test: `store::tests::pending_rows_whose_words_were_lost_are_given_up`. |
| 211 | What keeps pending rows that a power loss damaged from being read as other rows? | User (2026-12-25), asked to choose between checksums and documenting the limit: "use your sensifble best practice to answer the questions"; so the agent chose. The pending files are not synced: after a power loss the page with a length can be of a later moment than the pages of the bytes it names, which come back older or as zeros. Recovery checked offsets only, so such rows were read as empty strings, other text or zeros, committed, and passed `verify` (seven reproducers, `tests/power_loss.rs`). **Every region keeps a checksum of its published bytes beside its length, in the same counter page** (DESIGN 14.4): 32 bits of a streaming xxh3 (in the crate already) and the low 32 bits of the length it covers, in one slot, so one store. A second slot holds the sum before: a publish is four stores, and a writer killed between them must leave a region that checks. A writable open that finds bytes that do not match drops that buffer (the epoch, for the words) and reports `pending_files_missing`; a store that only reads returns `Corrupt` (once, at its open of the epoch: it does not check a live writer again). **Counter files with sums are format 2**, and 0.8.1 and older refuse them (`UnsupportedVersion`): an older writer would append without the sums and the next writer of this version would take its rows for damage. Format 1 files are read and written as before, without a check, until the commit that ends their epoch. Cost: the hash of every appended byte and two stores for each region a row touches; measured on AMD Ryzen 5 4600G with Radeon Graphics (12 logical CPUs, Linux x86_64, 2026-12-25) with `examples/commit_memory.rs push-only` (100,000 rows into mapped pending files), the build before against the build after, three alternating runs under `perf stat`: 4,324.0 million user instructions before, 4,433.8 million after (+2.5%, about 1,100 instructions a row; the three runs of each agree to five digits). The criterion figure `push_row x1000 into a store (mapped pending buffer)` could not decide it: another build ran on the machine, and two runs against one baseline gave +98% and -26%. Rejected: CRC32 (a new dependency for no gain over 32 bits of xxh3); a hash per row chained with the one before (recovery does not know the row boundaries of the words and the row heap); cutting the length back to what a sum covers (a published length never goes back: readers hold slices below it). |
| 212 | Which pending rows does a writer keep when a power loss took some of them, and when does it say so? | Agent (2026-12-25, same delegation as 211). Kept rows must be the first rows of their dataframe under their own numbers, and a loss the open can see must set `pending_files_missing`. Three gaps (`tests/power_loss.rs`): (1) after a commit that failed there are two epochs, and when the buffer of the frozen one was lost, damaged or came back with fewer rows, the rows of the live one were shown under the numbers of the lost rows. **A buffer records the row it starts at (`first_row`, set when the buffer is made: by the freeze, by `create_frame`, by an open that makes it again); a writable open that finds other rows before it than that gives the buffer up and reports.** (2) A header that came back as it was before a freeze stored `next` makes the open take the frozen epoch as the live one and delete the next as a leftover: reported now when that epoch holds rows (`pending::later_epoch_has_rows`). (3) Counters older than the rows they count lose a suffix: reported when the cells hold data more than one row after the published length (a killed writer, or a row that failed, leaves at most one). The bytes found there are zeroed by that open, so that the loss is reported once. A store that only reads cannot give a buffer up: it returns `Corrupt` at its open, and when it follows a commit, if the rows before a buffer are not those the buffer was made after. Not seen, and stated in the README: the one last row, lost rows that are all zeros, and rows in a chunk file that the counters do not count. Rejected for (1): adopting the later rows under new numbers (a row number is what a caller was given by `push_row`). |
| 213 | How does a store that only reads know whose the pending files in a shared `pending_dir` are? | Agent (2026-12-25, same delegation as 211). A copy of a folder has the store id of its original, so in a shared `pending_dir` the same file names. A writer tells by the lock `p-<id>.lock` (14.18), which holds the canonical path of the owner; a reader must not open that file (closing any handle of a lock file releases the lock of the whole process, `lock.rs`), so it mapped the original's files: a reader of a copy showed the original's pending rows and followed the original for good. **A writer with a shared `pending_dir` writes the canonical path of its folder into `p-<id>-<epoch>.own`** (whole by a rename; made with the epoch, and for the epochs it finds at its open, so a store that was moved takes its files over there too; deleted with the epoch's files). A reader applies the writer's rule (`claim_pending`): the files are another store's if the record names another folder and a store with this id is still there. It asks at its open, at a reload onto a new epoch, and in the state without pending files before it takes files that appeared for news. An epoch without the record (in the store's own folder, or of 0.8.1 and older) is taken as before; so is one whose record is not an absolute path (the file is not synced: zeros after a power loss). The record is the last file of an epoch to be deleted, so that a reader of a copy never finds the original's files without it, and a recorded path that is another name of the folder (a link left where the store was moved from) is the folder, for the reader and for `claim_pending`. Rejected: a hash of the path in a slot of the header (a moved folder could not be told from a copy without the path to look at). |
| 214 | Which version is the release of decisions 210 to 213 and the fixes around them? | Agent (2026-12-25; the user: "prepare this for release, and increment the version tag appropriately"). **Version 0.9.0**, not 0.8.2: 0.8.1 and older refuse a folder that is not sealed once this version has opened it for writing (decision 211), and `Store::path` returns an absolute path. In 0.x a breaking change is a minor bump (as in 205). The public API and the minimum Rust (1.88) are unchanged. |
| 215 | What does a commit hold in memory besides the rows it writes? | Agent (2026-12-26; the user, on a server that keeps a store per day: a commit took 250 to 400 MB more for 3 s, "fix both in logsquash", "ensure when fixing this we didn't create another problem"; not a user choice of the means). **The cause was not zstd** (the guess was one level-19 context per thread; a commit has one thread). Measured with `examples/commit_spike.rs` (50,000 rows of 3 KB, 92.5 MiB pending; Linux x86_64, AMD Ryzen 5 7520U, 12 logical CPUs under a load of 2 to 14 from other work, so the figures are instructions and CPU time of the measuring thread in user space and peaks of memory, never wall-clock time (218)): the Rust allocator peaked at +342.5 MiB in a commit at level 3 and +333.5 MiB at level 19, and at +53.2 MiB with `indexing: false`: `build_index` took about 290 MiB for an index file of 17 MiB. It kept (1) a `Vec<u32>` of row numbers for every key of every term index, each doubling as it grew; (2) for every distinct entry of a column its word ordinals and fold hashes, so that an entry many rows share is read once: for texts that differ in every row that is every text's word list, used once; (3) the lists of all columns until the file was put together, then the body, then the file (the bytes twice), while (4) the bytes of the segment file were still held, because segment and index were encoded together and written afterwards. The first search of pending rows after a push builds the same index and took +291.4 MiB. Beside that, `Compressor::new(19)` on the whole index sized its tables by the input: 85 MiB of context for 18 MiB (`ZSTD_sizeof_CCtx`). **Now:** a list is kept as the delta varints the file holds (`index::Postings`, a list of one row takes no allocation); only an entry that more than one row has is kept, up to 8 MiB a column (`MEMO_BYTES`, `repeated_cells`: a sort of 8 bytes a row); a column's term indexes are written into the file as soon as the column is done, and the file is built in place; the commit writes the segment file before it builds the index (`Pending::encode_rows`, `encode_index`), so it holds one of the two; and an index of more than 1 MiB at level 10 or higher is compressed by `Compressor::wide`: two search tables of 2^21 entries and the whole input as the window (17 MiB of context at level 19 and 10 MiB at 12, in place of 85 and 40). Measured on index files of 1.5, 3, 7.2 and 17.2 MiB at levels 19 and 12 against the plain compressor: 0.61 to 0.92 of its time, the same bytes up to 3 MiB, +0.2% at 7.2 MiB (2,985,952 against 2,980,328), and at 17.2 MiB 6,845,356 against 8,011,464 (level 19), because the lists of a word and of its folded form are farther apart than the window of the level. Tables of 2^20 were 0.8% (level 19) and 11% (level 12) larger at 7.2 MiB; zstd's long-distance matcher beside them gave 1 to 3% above 7 MiB and cost 0.15 to 0.2 s of CPU at every size, so neither was taken. The index file of a level below 10 and every segment file are byte for byte what they were (`index::tests::the_index_file_is_the_one_the_first_builder_wrote`, against the first builder kept in the tests; `codec::tests::a_wide_compressor_of_a_small_input_or_a_low_level_is_the_plain_one`); a wide frame is an ordinary zstd frame that every version reads. **Measured after**, 0.9.0 against this, the same rows, the phases of `just bench-commit` (instructions, CPU time, peak of the Rust allocator, peak of `RssAnon`, bytes on disk). 50,000 x 3 KB, level 3: commit 11.384 to 11.117 x 10^9 instructions, 3.91 to 2.64 s, +342.5 to +53.2 MiB, +308 to +40 MiB, 59,675,210 bytes both; the first search of pending rows 5.943 to 5.765 x 10^9, 2.32 to 1.92 s, +291.4 to +41.8 MiB. 50,000 x 3 KB, level 19: commit 153.52 to 148.10 x 10^9, 39.7 to 35.3 s, +333.5 to +44.2 MiB, +304 to +80 MiB, 51,591,257 to 50,425,149 bytes. 100,000 x 240 bytes, level 19: commit 60.61 to 59.95 x 10^9, 10.3 to 10.8 s (the load), +63.3 to +3.4 MiB, +86 to +42 MiB, 13,630,477 to 13,636,101 bytes (+0.04%); the search 1.932 to 1.771 x 10^9, +66.2 to +16.0 MiB. What is left of the Rust peak at 3 KB is the segment file held whole (48 MB: the text of the example is random words). `examples/commit_memory.rs` (100,000 bench rows, the defaults): peak resident set 190.6 MB to 62.5 MB, 6.79 to 6.45 s of CPU, 4,975,009 to 4,968,359 bytes. Guarded by `tests/commit_memory.rs` (a counting allocator: a commit and a search of pending rows take at most 3 times the index they build; they took 24 times; it fails again if the segment is held while the index is built, 3.8 times) and `codec::tests::a_wide_compressor_keeps_its_tables_small_and_its_window_whole`. **Not changed, and bounded by what they write:** a commit holds the bytes of one segment file whole (at most the pending bytes, `commit_policy.max_bytes`), one raw index and its compressed copy, and one zstd context sized by the largest block (18 MiB at level 19 with the default 1 MiB blocks; `row_heap_block_bytes` above that makes it larger, up to 85 MiB). The index of pending rows is kept until the commit (17 MiB here). `build_indexes` still reads a segment whole. |
| 216 | Is the cache of a store bounded by default, and can several stores share a bound? | Agent (2026-12-26, same request as 215; the user asked for "a sensible, performant bounded default" and "a cache budget that several stores can share"). **`CacheOptions::store_bytes` is `Some(256 MiB)` by default** (`CacheOptions::DEFAULT_STORE_BYTES`; it was `None`, 179: "so that the default changes nothing"; *179's default is replaced by this*). With `None` a store kept up to `cache_bytes` (32 MiB) for every segment it ever read: the store decompressed. 256 MiB is eight segments at their own limit. **`CacheBudget`** (`StoreOptions::cache_budget`, default `None`): a handle that is cloned into the options of several stores; what they keep counts against its bytes together, beside each store's own limits. In `segment.rs` a `Ledger` (limit, sum, tick, members) is the sum of a store or of a budget; the cells of a segment are counted in their store's ledger and in the budget's, and a ledger above its limit empties the member used longest ago (`Ledger::shrink`), of whichever store. **Least recently used, not least recently filled** (179 emptied "the one filled longest ago", so a segment read all the time and never refilled looked old): every read of a segment (`with_blocks`, both stores) notes its use, `Cells::touch`, which writes only when the clock has moved since its last note, and the clock (the tick of the widest ledger) moves only when a block is stored. Reads that find everything kept write nothing, so 169 to 171 hold. The order among segments read between two stores is not kept. Still whole segments, still no lock (nothing to deadlock on; `shrink` ends because every round empties a member that held something or stops), the limits still targets as in 179. **An index loaded on demand stays when the blocks of its segment are emptied** at the limit of the segment, while it fits beside the next block (it went with them, 180, and the next query decompressed it again); it is counted apart (`Cells::index_bytes`) and replaced, not added, when two queries load it at once. **Measured** (Linux x86_64, AMD Ryzen 5 7520U, 12 logical CPUs under a load of 2 to 14 from other work, so the figures are instructions and CPU time of the measuring thread in user space and peaks of memory, never wall-clock time (218)). The read path, 0.9.0 against this, `examples/readers.rs` with one thread, per read (`perf stat`, the difference of a 9 s and a 3 s run): a row 12,812 to 12,846 instructions (+0.3%) and 7,098 to 7,134 cycles; a sorted page of 50, 4,567,926 to 4,567,352 and 1.47 to 1.38 x 10^6 cycles; a phrase scan of 100,000 rows 315.6 to 311.3 x 10^6 and 85.3 to 91.3 x 10^6 cycles; a single-character scan 179.7 to 179.3 x 10^6 and 54.5 to 53.8 x 10^6 cycles. The criterion suite moved by -9 to +9% in both directions between two rounds on this machine, a figure of untouched code (`prefix suggestions`) by +8%, so it decides nothing here; no figure has more instructions than 0.3%. The limits, `just bench-cache` (eight sealed stores of 200,000 bench rows, 278 MiB when all blocks are kept; random `Frame::row`, nine reads of ten in the last tenth of each store; the third pass, each limit in a process of its own): without a limit 13,234 instructions and 2.51 us of CPU a read, 278 MiB kept, `RssAnon` 414 MiB; the default 13,201 and 2.52 us, the same memory (no store passes 256 MiB); a budget of 320 MiB 12,662 and 2.38 us; a budget of 128 MiB 558,139 instructions and 52.2 us a read, 127 MiB kept, `RssAnon` 278 MiB. A limit under what is read costs a block decode for each read that misses (38,400 instructions a read in a first pass, where every block is decoded once, against 13,200 warm; here a tenth of the reads go anywhere and most of those miss): that is the price of any cache that is too small, and the reason the default is as large as it is. Of the 278 MiB of `RssAnon` under the budget, 133 MiB are held from the open on and are outside every limit: the compressed index files, decompressed (`IndexCache::AtOpen`, the default), and the words. Tests: `segment::tests::a_budget_bounds_the_stores_that_share_it_and_empties_the_segment_read_longest_ago`, `a_store_obeys_its_own_limit_inside_a_budget_and_a_segment_the_budget`, `readers_of_two_stores_fill_one_budget_while_segments_are_emptied` (under Miri too), `an_index_loaded_on_demand_stays_when_the_blocks_of_its_segment_are_emptied`; `store::tests::stores_of_one_budget_keep_no_more_than_it_together` (both stores), `readers_and_a_committing_writer_share_a_small_budget`, `the_default_cache_of_a_store_has_a_limit`. **Not bounded by any of this:** the words of a store (15), indexes loaded at open (`OnDemand` puts them under the limits), the index of pending rows (one raw index per frame, until the commit) and the blocks a running read pins. |
| 217 | Which version carries 215 and 216? | Agent (2026-12-26; the user: "a version bump to the next version ... as its rules say for an additive API plus changed default"). **0.10.0**: `StoreOptions` has a new public field (`cache_budget`), which breaks code that writes every field out, and the default of `CacheOptions::store_bytes` changed; in 0.x that is a minor bump (205, 214). Nothing on disk changed but the bytes of a compressed index file of more than 1 MiB at level 10 or higher, which every version reads. The feature `bench-heavy` is new (218). |
| 218 | How is a cost measured on a machine that is never quiet, and what builds criterion? | User (2026-12-26, through the agent that gave the work): the machine runs other work at a load of 10 to 14 on 12 CPUs, so "wall-clock times are not evidence": measure by instruction count and CPU time; commit the benchmarks used "so they can be rerun: detailed (per phase: instructions, CPU time, peak memory, bytes on disk)"; and "a heavy crate such as criterion must be built only by the dedicated bench recipe, never by a regular build, `cargo test` or the normal gate". **Measuring:** `examples/common/measure.rs` gives a phase its instructions and cycles (`perf_event_open` on the calling thread, user space), its CPU time (`getrusage`, the thread), the wall-clock time, the peak of the Rust allocator (a counting allocator) and of `RssAnon` (sampled by another thread), with `libc` alone, which is in the tree already. `examples/commit_spike.rs` (`just bench-commit`) and `examples/cache_budget.rs` (`just bench-cache`) print one line a phase. Two builds are compared by instructions and memory; cycles and CPU time are shown and move a few percent with the load; wall-clock time is shown and not used. *This replaces, on a machine in use, the wall-clock ratios of 163, 168 and 186* (the criterion figure "the larger of two ratios", `scripts/ab.sh` on reads per second): they stay the method for a quiet machine, and `perf stat` on `examples/readers.rs` (168) is how a read is counted. **Criterion** was a dev-dependency, so every `cargo test`, `cargo clippy --all-targets` and `just verify` built it and its tree (rayon, ciborium, plotters among them). It is now an optional dependency behind the feature `bench-heavy`, which `benches/store.rs` requires (`required-features`); `just bench` is the only thing that enables it, and lints the bench first, since the gate no longer builds it. Checked: `cargo test --no-run` and `just verify` compile no criterion (`cargo tree -e dev` has none; `cargo tree --features bench-heavy` has it). The feature is listed as not for users; a bench crate of its own was the other way, and would have moved `benches/store.rs`, which the documents and the examples name. None of the benchmarks runs in `just verify` or `cargo test`: the examples are built there (they are light) and never run. |
| (note) | Folder = period | A folder covers a day or other period and is shared by all its dataframes; on rotation the dictionary is dropped, the heap and indexes stay. |

## 9. Open Questions
- Entropy thresholds: settled in milestone 6 (the sizes are insensitive to them, see 13).
- Index files are about 3% of raw when compressed, 7.8% when plain; the whole corpus with every index flag set is 28.2% of raw (see 13). Consider flagging fewer columns only if a future corpus misses the 30% target.
- Row-heap block size trades size against random-read latency (1 MiB default; 4 MiB is 6% smaller but 2.2 times slower per random row); a deployment that cares more about one or the other can change `StoreOptions::row_heap_block_bytes`.
- MSRV: `caseless` does not declare a minimum Rust version; `rust-version = "1.85"` is not yet verified against it.

## 10. Crate Layout and Dependencies
Library crate (`lib.rs`) with modules: `splitter`, `tokenizer`, `words`, `dictionary`, `dataframe`, `segment`, `index`, `query`, `datetime`, `store`, the pending buffer (`mapped`, `pending`), and since 0.4.0 `lock`, `fs`, `snapshot`, `gate`, `maybe` and `ingest` (16.14). The server and web app are separate projects (Q85). The stub `main.rs` is not part of the library.

| Crate | Use |
|-------|-----|
| `xxhash-rust` (feature `xxh3`) | xxh3-64 hashing and checksums |
| `chrono` | date/time parsing and formatting (6.2.2) |
| `bytes` (`BytesMut`) | scratch and in-memory buffers |
| `memmap2` (feature `mmap`, on by default) | memory-mapped reads of the index files and `words.idx` (Windows, Linux, macOS); compressed blocks use plain file reads (Q93). v2 adds the shared, writable maps of the pending buffer (14.3). All `unsafe` is confined to the `filebytes` and `mapped` modules, and since 0.4.0 `pool` (decision 150); the rest of the crate has `#![deny(unsafe_code)]`, and `just unsafe-modules` checks that only those three allow it |
| `fs4` | file locks on Windows (`LockFileEx`, decision 122) and the space of mapped chunk files (`allocate`) |
| `nix` (Unix, feature `fs`) | POSIX record locks on a byte range (`fcntl(F_SETLK)`) for the writer lock, without `unsafe` (decisions 141 and 142). It replaced `rustix` in 0.4.0, whose `fcntl_lock` can only lock a whole file |
| `arc-swap` | the atomically replaceable `Arc` behind `Snapshot` and `SnapshotOption` (`snapshot.rs`, the only module that names it; decision 145) |
| `adaptif-gatotkaca-utils` (0.19) | `GkTreiberChannel`, the channel of the ingest writer (`ingest.rs`, decision 154); `gk_block_on`, the executor of the examples (decision 199). Not used since 0.19: `GkTreiberMpmc`, `FastU64Map`, the oneshot and the node pool (removed or no longer needed, decision 199) |
| `adaptif-gatotkaca-threadpool` (0.4) | the blocking pool of `PoolFs`: a `StorePool`, a `BlockingExecutor` (`GkThreadPool` by default) (`fs.rs`, 16.5, decisions 199 and 207) |
| `caseless` | full Unicode case folding |
| `zstd` | block compression |
| `base64` | exact base64 detection and round-trip (4.2) |
| `serde` / `serde_json` (optional `json` feature) | JSON output for the separate server project |
| dev: `serde_json`, `proptest`, `criterion`, `tempfile` | tests, the corpus harness in `examples/`, benchmarks (Q92) |
| `loom` (only under `--cfg gk_loom`) | the models of the gate, the ingest handshake and the word chains, `tests/loom_*.rs` (`just loom`); never part of an ordinary build |

`adaptif-gatotkaca-eventfd` is an eventfd crate, not a memory-mapping crate, so it is not used.

**MSRV.** The highest minimum Rust version among the original dependencies is 1.82 (the Windows crates pulled in by `chrono`); the project uses edition 2024, which requires 1.85, so `rust-version = "1.85"` is pinned. Re-check when dependencies change. Re-checked for 0.4.0 with its new dependencies: `cargo +1.85 check --all-targets` passes with and without the default features (16.12).

**Code style.** Lines are at most 140 characters (`max_width = 140` in `rustfmt.toml`, plus `use_small_heuristics = "Max"` so short expressions stay on one line). Lint and formatting preferences live in the code itself: crate-level attributes at the top of `lib.rs` (for example `#![allow(clippy::too_many_arguments)]`) and `#[rustfmt::skip]` where a table reads better unformatted, so formatting and clippy warnings do not need to be chased by hand.

## 11. Quality and Goals
**Priorities (decided):** (1) file size, target <= 30% of the raw text; (2) ease of rehydration and search, with logs viewable in a web app. Insert throughput is not a goal.

**Tests:** unit tests per module, plus `proptest` properties: `hydrate(insert(x)) == x` for all types, splitter losslessness (default and escape-aware), base64 round-trip, manifest/torn-write recovery.
**Benchmarks:** `criterion` benchmarks for compression ratio and for hydrate and search latency.
**Corpus:** the harness run logs in `scratch/transcripts` first (see 12); then nginx access logs, syslog, JSON lines and application logs.

## 12. Findings from the Sample Corpus
Measured on `scratch/transcripts` (743 JSONL files, 831,523 lines, 775 MB). Detailed figures below come from every 10th file (75 files, 91,681 lines, 90.5 MB); the whole-corpus line counts are exact.

**Shape of the data.** Each file starts with one `run` line (46-key object with run metadata: name, project, model, prompt, cost, ...) followed by `event` lines with the fixed fields `kind, id, run_id, project_id, ts, type, subtype, tool, tool_use_id, parent, text` and a nested JSON `data` object whose shape depends on `type/subtype`. By bytes: `data` is 60%, `text` 15%, run `prompt` 5%, `ts` 3%. By line count, 79% of events are `system/thinking_tokens` (tiny: counters plus a UUID each); by volume, `user/tool_result` `data` is the largest (60% of all `data` bytes).

**Reference compressors** on the 90.5 MB sample: `zstd -19` 20.4 MB (22.6%), `xz -9` 20.3 MB (22.4%).

**The design as written does not reach the target on this data:**
| Layout (on the 90.5 MB sample) | Size | % of raw |
|---|---|---|
| Design as written: one 8-byte Symbol per word or character, 16 bytes per dictionary entry, whole-string dedup | 229 MB | 253% |
| Same with 4-byte Symbols | 133 MB | 147% |
| Varint ids by frequency rank, length-prefixed heap, 8-byte cells x 12 columns, no dictionary on disk | 62 MB | 68% |
| Same, with the row heap and heap zstd-19 compressed per file | 31 MB | 35% |

Reasons: (1) an 8-byte Symbol per word or punctuation mark is larger than the text it replaces; (2) the dictionary (16 bytes per unique word) is about 15 MB, 17% of raw, and is not needed to read rows; (3) 8-byte fixed cells for 12 columns cost 8.8 MB, 10% of raw; (4) about 80% of the heap is **base64 text** (screenshots and other binary payloads inside `tool_result`): 758k of 860k distinct words appear once, and about 16 of the 21 MB of heap are long mixed-case alphanumeric runs. Word dedup cannot compress these, and the 64-character chunking adds an 8-byte reference plus a 16-byte dictionary entry per 64 bytes; (5) JSON string escapes (`\n`, `\"`) glue onto the next word under the default splitter ("`\nfoo`" becomes `\` + `nfoo`), producing spurious unique words.

These findings drove the symbol encoding (4.3), inline base64/opaque runs (4.2), the escape-aware splitter (4.1), block compression and the column-major layout (6.3). The numbers should be re-measured on the Rust implementation.

### Measured with the Rust milestone-1 code
`cargo run --release --example tokenize_corpus -- scratch/transcripts <step> 19` (tokenizer thresholds at their defaults; the estimate is `zstd-19(row heap) + zstd-19(heap) + 8-byte raw cells for 12 columns`, so it does not yet include column compression, indexes or file overhead):

| Input | Raw | Estimated stored | % of raw | Words in heap | Dictionary |
|---|---|---|---|---|---|
| every 10th file (75 files, 91,681 rows) | 90.5 MB | 29.3 MB | 32.3% | 41,672 | 1.3 MB |
| whole corpus (743 files, 831,523 rows) | 775.5 MB | 227.0 MB | 29.3% | 152,474 | 4.9 MB |

- Inline runs removed almost all unique words from the heap: 152k words instead of about 5 million, so the whole 775 MB corpus needs only 4.9 MB of the 64 MB dictionary budget (one folder).
- After whole-string dedup the symbol streams hold 520.7 MB, of which 131.8 MB is inline decoded runs (base64 images, UUIDs, hex; 17% of raw, incompressible) and 127.8M single-character symbols. zstd takes the row heap from 520.7 MB to 146.4 MB.
- The raw 8-byte cells are 79.8 MB (10% of raw); column-major compressed blocks (6.3) should shrink them to a few MB, which would put the estimate at about 25%. Tokenizing took 11 s for 775 MB.

## 13. Implementation Status
- **Milestone 1 done:** `varint`, `splitter` (default and JSON-escape), `heap` (`MemHeap`), `dictionary`, `words` (shared store with rollback and rebuild from heap), `tokenizer` (UUID, base64, hex and opaque inline runs; tagged varint symbols), and `examples/tokenize_corpus.rs`.
- **Milestone 2 done:** `types` (`ColumnType` with stable codes, `Value`, `OwnedValue`), `cell` (order-preserving cell encodings, bit-exact floats, `TimestampTz` packing, range checks), `schema` (column flags, validation), `dataframe` (in-memory `DataFrame`: `push_row(&self)` that changes nothing on error, whole-string dedup with a capped map, blobs, null bits, `row`, `value`, `write_string`, `rows()` iterator, several writer threads, several dataframes sharing one word store), and `examples/dataframe_corpus.rs`. Date/time text parsing is milestone 5; until then date/time columns take the numeric values.
- **Checks:** 48 unit and property tests pass and clippy is clean. The corpus example loads all 831,523 rows (41 columns, 775 MB) into one wide dataframe in 8 s, reads every row back in 4 s, and finds 0 mismatches against the source JSON.
- **Measured, wide dataframe (whole corpus):** the schema has 41 columns because runs and events share one dataframe (Q83), so the raw 8-byte cells are 272.7 MB (35% of raw) and the in-memory estimate is 420 MB (54%). That is expected before milestone 3: column-major blocks with null bitmaps and zstd should reduce mostly-null and repetitive columns to a few MB. This is the first thing to verify in milestone 3. The whole-string dedup map reached its 1,000,000-entry cap on the full corpus.
- **Milestone 3 done:** `codec`, `segment` (column-major blocks with min/max per block, byte-plane transposition, zstd, row-heap blocks, footer index, per-block checksums, lazy block reader with a small cache), and `store` (`Store`, `Frame`, `StoreOptions`: manifest, `heap.bin`, commit/seal, crash-safe cleanup, writer lock, lock-free read-only open, global row numbers across segments and the unflushed buffer) plus `examples/store_corpus.rs`. 65 tests pass and clippy is clean. Tests cover round trips over many blocks, corruption detection (blocks, index, footer, manifest, heap), torn-commit cleanup, version rejection, the dictionary surviving a reopen, a full dictionary, read-only and sealed stores, two dataframes sharing one heap, and concurrent writers with commits.
- **Measured on disk (real files, zstd level 19):**

| Input | Raw | `heap.bin` | Segments | Total | % of raw |
|---|---|---|---|---|---|
| every 10th file (91,681 rows, 40 columns) | 90.5 MB | 0.18 MB | 1 x 25.17 MB | 25.35 MB | 28.0% |
| whole corpus (831,523 rows, 41 columns) | 775.5 MB | 0.73 MB | 9 x 197.7 MB total (largest 36 MB) | 198.4 MB | 25.6% |

  Reopening read-only takes 0.01 s; reading all 831,523 rows back from disk and comparing them with the source JSON takes 8.5 s with 0 mismatches. Writing took 102 s, almost all of it zstd level 19. For reference, `zstd -19` on the raw file gives about 22.6%. Indexes (milestone 4) are not included yet; see section 9.
- **Milestone 4 done:** `filebytes` (the only `unsafe`, for memory mapping), `index` (index files, `SegmentIndex`, `WordTable`, optional compression), `query` (`Query`, `Filter`, `Page`, `OrderBy`, evaluation over segments and the buffer), tokenizer symbol parsing (`symbols`), and in `store`: index files written at commit and cleaned up with their segments, `Frame::search`/`count`/`search_page`, `Store::lookup_word`, `words_with_prefix`, `verify`, `words.idx` at seal. 80 tests pass and clippy is clean. The main test generates data from known rules and checks 27 queries (words, case-insensitive, single characters, phrases, JSON escapes, equality, null, ranges, combinations) against ground truth computed from the rules, on an indexed and an unindexed dataframe, with the rows in the buffer, in one segment, in segment plus buffer, and after reopening a sealed store with three segments.
- **Measured on the corpus** (`examples/search_corpus.rs`; every flag set: words on `text` and `data`, case-insensitive on `text`, equality on six columns; zstd level 19):

| Input | Without indexes | Index files | With indexes |
|---|---|---|---|
| sample (91,681 rows, 90.5 MB), plain index files | 25.35 MB = 28.0% | 7.02 MB = 7.8% | 32.53 MB = 35.9% |
| sample, zstd-compressed index files | 25.35 MB = 28.0% | 2.62 MB = 2.9% | 28.13 MB = 31.1% |
| whole corpus (831,523 rows, 775.5 MB), compressed | 198.39 MB = 25.6% | 23.50 MB = 3.0% | 222.50 MB = 28.7% |

  On the sample the plain index cost splits as: words on `text` 2.0%, words on `data` 3.4% more, the case-insensitive index 1.8% more, equality on six columns 0.5%. (`words.idx` adds 0.17 MB on the sample and 0.61 MB on the corpus, included above.) Query times on the whole corpus, indexed versus a scan of the unindexed twin: word `error` in `text` 0.1 ms vs 733 ms; case-insensitive 0.1 ms vs 1.6 s; word in `data` matching 654,821 rows 3.3 ms vs 1.1 s; `type = assistant` 0.3 ms vs 91 ms; phrase `let me` 75 ms vs 730 ms; type + subtype + word `error` 0.6 ms vs 684 ms; a page of 50 sorted rows out of 77,406 matches 14 ms; prefix suggestions 0.6 ms. A single-character word (`:`) is scanned either way (0.7 s). Indexed and unindexed searches agree on every query.
- **Changes after milestone 4:** compressed index files are the default; `StoreOptions::indexing` can turn index files off and `Store::build_indexes` builds them later from the stored data; all writes in a folder go through one mutex (5.4).
- **Milestone 5 done:** the `datetime` module (formats, strict parsing, formatting), validation of `text_format` in schemas, text values accepted for date/time columns on insert and in `Equals`/`Range` filters, `Column::format_value`. 96 tests pass and clippy is clean. Tests cover every format, all five timestamp units, `Date` and `TimeOfDay`, offsets, the error rules, property tests for format-then-parse round trips, atomic failure of a bad row, and queries and sorting by time after a reopen.
- **Measured on the corpus** with `ts`, `created_at`, `started_at` and `ended_at` stored as `TimestampMs` (the example harnesses insert the ISO text and check that formatting gives back exactly the original text; 0 mismatches):

| Input | Without indexes | With every index (compressed) |
|---|---|---|
| sample (90.5 MB) | 24.95 MB = 27.6% | not run with compression |
| whole corpus (775.5 MB) | 194.56 MB = 25.1% (was 25.6% with timestamps as text) | 218.66 MB = 28.2% |

  A time-range query on the whole corpus (`ts` between two ISO strings) returns the same 1,247 rows with and without indexes, in about 0.1 ms either way (the range filter uses the per-block minimum and maximum).
- **Milestone 6 done: benchmarks and tuning.** New: `benches/store.rs` (criterion, synthetic logs), `examples/tune_corpus.rs` (parameter sweeps on real logs), `examples/dict_experiment.rs`, a byte-bounded block cache (`StoreOptions::cache_bytes`), and a new default row-heap block size. 96 tests pass and clippy is clean.

**Sweeps** (`tune_corpus`; every search index on and compressed, zstd 19; totals include indexes and are % of raw; sample = every 10th file, 90.5 MB; "row" is the average of 2,000 random single-row reads on a freshly opened store, so mostly cold):

| Setting | Values tried and totals (sample) | Decision |
|---|---|---|
| zstd level | 3: 33.6%, 9: 31.7%, 15: 31.2%, 19: 30.8%, 22: 30.8% (write 1.4 s, 1.8 s, 4.8 s, 11.9 s, 17.2 s) | keep 19 (22 gains nothing) |
| column block rows | 512: 31.2% (row 166 us), 1,024: 31.0%, 2,048: 30.9%, 4,096: 30.8% (row 438 us), 8,192: 30.8%, 16,384: 30.7% | keep 4,096 |
| segment rows | 25,000: 31.2%, 50,000: 31.0%, 100,000 and 200,000: 30.8% (whole corpus: 400,000 is no smaller than 100,000 with 4 MiB blocks: 24.06% vs 24.00%) | keep 100,000 |
| row-heap block bytes | 16 KiB: 32.3%, 32 KiB: 31.5%, 64 KiB: 30.8%, 128 KiB: 30.2%, 256 KiB: 29.6%, 1 MiB: 28.2%, 2 MiB: 27.5%, 4 MiB: 27.1%, 16 MiB: 26.2% (row 0.4 ms at 64 KiB, 0.9 ms at 1 MiB, 1.5 ms at 4 MiB, 1.9 ms at 16 MiB) | **1 MiB** |
| opaque run (entropy 3.0-5.0, length 16-48 or off) | 28.2-28.3% in every case | keep 4.0 / 24 (they only keep one-off ids out of the dictionary) |
| hex run (length 8, 32, or off) | 28.2% | keep 16 |
| base64 run (length 32-256, entropy 3.5-5.0) | 28.2% in every case | keep 64 / 4.5 |
| inline detection fully off (base64, hex and opaque) | 38.0%: the 20 MB of base64 text becomes 733,000 heap words (15 MB heap file, bigger indexes) | inline runs are worth about 10 points |
| base64 detection off only | 34.9% | (base64 decoding is the important one) |

**Whole corpus** (775.5 MB, all indexes compressed, zstd 19):

| Row-heap block | Total | Random row read | Sequential hydration |
|---|---|---|---|
| 64 KiB (old default) | 28.28% | 0.36 ms | 162,000 rows/s |
| **1 MiB (new default)** | **25.48%** | 0.85 ms | 170,000 rows/s |
| 4 MiB | 24.00% | 1.9 ms | 172,000 rows/s |
| 4 MiB, 400,000-row segments | 24.06% | 2.5 ms | 167,000 rows/s |
| 4 MiB, 1,024-row column blocks | 24.20% | 1.4 ms | 169,000 rows/s |

The 1 MiB default makes the whole corpus 25.5% of raw with every index (segments 172.2 MB, indexes 24.1 MB, heap 0.7 MB), a fifth under the 30% target. Opening a store read-only takes about 80-90 ms on the whole corpus; a word search takes 0.09 ms.

**Trained zstd dictionary: rejected.** On the row heap of the sample (61.5 MB), 64 KiB blocks compress to 24.6 MB independently, 23.5 MB with a 128 KiB dictionary trained on other blocks, but 22.2 MB as plain 1 MiB blocks; a dictionary on top of 1 MiB blocks gains only 0.3 MB more. Larger blocks are the cheaper lever, with no extra file or format.

**Criterion benchmarks** (`cargo bench --bench store -- --quick`, 100,000 synthetic rows, zstd 3, warm cache, one machine; the synthetic rows are far smaller than the real logs, so absolute numbers are indicative only; cold reads on real logs are in the sweep above):

| Benchmark | Time |
|---|---|
| tokenize 1,000 JSON strings | 0.98 ms (116 MiB/s) |
| `push_row` x 1,000 in memory | 2.0 ms (496,000 rows/s) |
| commit 20,000 rows with indexes | 73 ms |
| `build_indexes` for 4 segments of 5,000 rows | 75 ms |
| `open_read_only` (100,000 rows) | 3.6 ms |
| hydrate one row (cached) / 100 consecutive rows | 1.7 us / 154 us |
| word search (`rejected`) / case-insensitive | 72 us / 71 us |
| equality, level = ERROR | 158 us |
| word + equality + range | 249 us |
| time range with text bounds | 15 us |
| word in JSON text | 595 us |
| page of 50 sorted by id | 0.78 ms |
| prefix suggestions | 0.23 us |
| phrase `attempt 3` | 39.7 ms (every row contains `attempt`, so all 100,000 candidates are verified) |
| single-character word `:` | 35.6 ms (scan) |

Things the benchmarks make visible: a phrase made of very common words (or single characters) falls back to verifying many rows and takes tens of milliseconds, and a single-character word always scans.
- **Version 2 done (0.2.0, section 14):** `mapped` (counter files, chunked regions), `pending` (epochs, words mirror, mapped writer, recovery, mapped source), `RowEncoder`, `SegmentInput`, views and live readers in `store`, `CommitPolicy` and `commit_if_due`. 124 tests pass with the default features (5 runs in a row) and 102 without `mmap`; clippy is clean both ways. The push benchmark is in 14.16.
- **0.2.2 (locking, decisions 122 and 124 to 133):** POSIX writer locks with a process-wide table (`lock`), lock poisoning as errors (`sync`), frames that outlive their store, copies in a shared `pending_dir` (14.18), the two-step commit (14.17), readers that read an outdated manifest, `create` checked under the lock, and the seal releasing the lock. 137 tests pass with the default features (5 runs in a row after the last change) and 111 without `mmap`; clippy is clean both ways. The push cost is unchanged (4.1 µs mapped, 3.2 µs memory, 14.16).
- **0.4.0 (section 16, decisions 141 to 158):** the writer lock as SQLite's Unix VFS takes it (`lock`), file I/O through `FileSystem` and `AsyncFileSystem` (`fs`), the blocking pool (`pool`), store state in snapshots behind gates (`snapshot`, `gate`), lock-free words (`words`), `AsyncStore` from the same bodies as `Store` (`maybe`), and the ingest writer (`ingest`). 242 tests pass with the default features and 209 without `mmap`, plus 4 doctests; clippy is clean both ways (`just verify`, 2026-11-30, macOS). The measurements are in 16.13.
- **Version 3 planned (section 15):** a working-memory budget per store and paged words. Written for review; no code yet. It was not part of 0.4.0 and takes a later version (decision 157).

## 14. Version 2: Mapped Pending Buffer and Live Readers
Status: **implemented in 0.2.0** (breaking, see 14.12). Decisions 101-109 were taken before the implementation, 110-123 during it; where the text below differs from the first plan, it describes what was built.

**Reading this section after 0.4.0.** The files, the counters, the publish protocol, the epochs, recovery and the commit steps are unchanged. The locks are not (section 16): where the text says *write mutex* read *writer token* (16.2), where it says *commit lock* read *commit gate*, and where it says `WordStore`, `MemHeap` or *the word store lock* read `Words`, which has no reader lock (16.9). The places where the behaviour itself changed are marked.

### 14.1 Goals and non-goals
- **Pending rows survive a process crash** (panic, `kill -9`, OOM kill) without committing early. Commits then stay at the size that compresses best (6.3, 13), while rows in between are still safe.
- **Readers in other processes see pending rows.** `open_read_only` stores search, count, page and hydrate rows that are not committed yet, and pick up new rows and new commits by themselves (14.7).
- **Commit when it pays off:** by rows, by pending bytes, or by the age of the oldest pending row (14.9).
- Linux, macOS and **Windows**.
- **Not a goal: surviving power loss or a kernel crash** (Q101). Nothing calls `msync`/`fsync` on the pending buffer: writes to a shared mapping reach the OS page cache right away, which outlives the process, and that is the whole guarantee. Commits stay fully synced as in 7.
- Not a goal: several writers per folder (one writer stays the rule, 5.4).

### 14.2 Overview
In v1, the rows since the last commit live in a `DataFrame<MemHeap>` in the writer's RAM. In v2 (Q102) **the pending buffer itself lives in memory-mapped files**: no separate log is written and replayed, because the mapped files *are* the buffer.

The buffered state of each commit interval is called an **epoch**. The manifest names the current epoch `E`, and each epoch has its own files:

| File (prefix `p-<store id>-<E>`) | Contents |
|---|---|
| `<prefix>.hdr` | The epoch header: a page of shared atomic counters (14.4) |
| `<prefix>.words.<nnnn>` | The words added to the heap since the last commit, as `[varint length][bytes]` in ordinal order (the same bytes as `MemHeap`) |
| `<prefix>.f<id>.ctr` | The counters of frame `id` |
| `<prefix>.f<id>.cells.<nnnn>` | The frame's cells, **row-major**: per row, `ncols` little-endian `u64` cells, then the null bitmap (`ceil(ncols / 8)` bytes) padded to a multiple of 8 |
| `<prefix>.f<id>.rheap.<nnnn>` | The frame's row heap: symbol streams and blobs, the same bytes as `Inner::row_heap` |

Every file is append-only while its epoch is current and is never modified after the epoch ends. Commit does not reset anything in place: it starts epoch `E+1` and deletes the files of `E` (14.6). A reader holding `E` mapped keeps a valid view until it moves to `E+1`.

Row-major cells make one row one append. The column-major pivot already happens when the segment writer (`write_segment`) writes the segment at commit.

### 14.3 Regions and chunk files
A **region** is one logical append-only byte stream (words, cells or row heap of a frame) stored in **chunk files** `<name>.0000`, `<name>.0001`, ...
- A chunk file is a 4 KiB header followed by its data. The header holds the magic `LSQCHNK1`, the format version, a byte-order mark, and the **logical start offset** of the chunk. A chunk covers the logical bytes `[start_i, start_{i+1})`; the last counted chunk ends at the region's published length.
- **An entry never crosses a chunk.** When an append does not fit in the current chunk, a new chunk starts at the current logical offset, and the unused tail of the old chunk is not part of the logical stream. So logical offsets are dense, there is no padding, and the stream has exactly the bytes the in-memory buffer would have.
  - A reader can therefore hand a parser "the rest of the chunk from offset `o`", as `BufferSource::with_entry` does with the whole row heap today.
  - The cell of row `r` is at `r * stride`.
- **Chunk sizes grow:** chunk `i` has a capacity of `min(max_chunk, min_chunk << i)` data bytes (defaults 1 MiB and 64 MiB), or more when one entry is larger (rounded up to a whole page). Frames with few rows cost little; busy frames use few files.
- **Chunk files are never resized or truncated after they are created.** Windows cannot resize a file that another process has mapped (Q105), and on Unix this also rules out `SIGBUS` for readers.
- **Creation:**
  1. Create `<name>.<nnnn>.tmp`.
  2. Reserve space with `fs4::FileExt::allocate`, falling back to `set_len` where the file system does not support it. Reserving the space up front means a full disk fails here with `Error::Io` instead of `SIGBUS` on a later write.
  3. Write the header and rename the file into place.

  The chunk exists before any of its bytes are published.
- **Writer:** maps chunks with `memmap2::MmapRaw` (shared, writable).
  - It writes only beyond the published length, through raw pointers, so it never forms a `&mut [u8]` that overlaps bytes a reader may be reading.
  - In the same process, readers form `&[u8]` slices only below the published length.
  - Published bytes are never written again. That makes concurrent reads sound, within the process and across processes.
- **Reader:** maps the counted chunks read-only (`map_raw_read_only`). It maps more chunks when the published chunk count grows.
- **Commit reading:** a row-heap block (6.4) may span two chunks; commit then copies that block into a scratch buffer. Block boundaries are the same as in v1, so the segment bytes are the same too.

### 14.4 Counters and the publish protocol
Counters are `AtomicU64` values in a mapped **counter file**. A counter file is a single page: magic `LSQCTR01`, format version, byte-order mark, then the slots. It is created through a temporary name and a rename, like chunks.
- **A region has two slots:** `len` (published logical bytes) and `chunks` (published chunk count).
- **Store-wide slots,** in the epoch header `<prefix>.hdr`: `superseded_by` (0 while current, `E+1` after a commit, `SEALED = u64::MAX` after seal), and the words region (`len`, `chunks`). There is no word count (decision 111): words are length-prefixed and read up to the published length.
- **Per-frame slots** (`f<id>.ctr`): the cells region (`len`, `chunks`), the row-heap region (`len`, `chunks`), `first_push_unix_ms` (0 when the frame has no pending row), and `words_needed` (decision 210): the word count of the store when the frame's last row was published, stored before the row; 0 in a buffer that only a writer before 0.8.2 wrote.
- **Checksums** (decision 211, counter files of format 2): every region has two more slots, `sum` and `prev`. A sum is the low 32 bits of a length and 32 bits of the xxh3 of the region's bytes below it. A publish stores `prev := sum`, `sum := new`, the chunk count, the length: one of the two is for the published length in every state between the stores. The header has them for the words (slots 4 and 5); a frame counter file of format 2 has 16 slots, with those of the cells in 6 and 7 and of the row heap in 8 and 9. An open hashes the published bytes and compares. Slot 10 is `first_row` (decision 212): the number of the dataframe's row that is the first of the buffer, plus one.

**Publishing a row** (the writer, under the write mutex, after every byte of the row is written):
1. Words: `chunks`, `len`.
2. Row heap: `chunks`, `len`.
3. Cells: `chunks`, `len`. This store is **the commit point of the row**.

Each store is a release store. A reader loads the cells `len` first (acquire), then the others (acquire). Because they were stored earlier, the row heap and words it sees are at least as long as the rows need. Within one region, `chunks` is stored before `len` for the same reason.

**Atomic `push_row`:** a failed row publishes nothing.
- The writer moves its cursors back to the published lengths and deletes any chunk it created for that row. Those chunks were never counted, so no reader has mapped them.
- The words are rolled back with the existing `WordStore` checkpoint (5.2). *(Since 0.4.0 there is nothing to roll back: the new words of a row are staged and become visible only when the row is stored, 16.9.)*

Counters are native-endian (the files are local to one machine); the byte-order mark rejects files from a host with the other byte order.

### 14.5 The writer
`FrameState::active` becomes `pending: Arc<Pending>`, whose buffer has two variants:
- `Memory`: v1's `DataFrame<MemHeap>`.
- `Mapped`: `pending::MappedFrame`.

The validation and tokenizing of a row is the crate-internal `RowEncoder`, shared by `DataFrame` and `MappedFrame`. Each buffer stores the prepared cells itself, with the same whole-string dedup and row-heap block rules (decision 112), so a commit writes the same segment from either. The public in-memory `DataFrame` keeps its API.
- **Lock order of a push** (since 0.4.0, 16.1): the writer token, then in memory mode the lock of the memory buffer (`DataFrame::inner`), then the writer of the words (`Words::writer`), held until the row's words are published. There is no frame lock and no `MappedFrame` writer mutex any more: the frame's state is a snapshot, and the writers of the mapped regions (`FrameWriter`, `EpochWriter`) are owned by the token. *(Up to 0.2.2: write mutex, frame lock (read), the `MappedFrame` writer mutex, then the word store (write), held until the row is published so that a rollback of new words could not race with a query that just resolved them.)*
- **Words:** the writer keeps its `WordStore` in RAM exactly as in v1. The words region is a **mirror** for readers and for recovery: after a row is stored, the words with an ordinal at or above the mirrored count are appended to it. The RAM cost is the pending words only, which is small.
- **RAM state of the writer:** the dictionary, the whole-string dedup map, the row-heap `block_starts`, and the chunk tables. The rows themselves are in the page cache, not on the heap.
- **Pending size:** `Frame::pending_bytes()` is the published cells length plus the row-heap length (a memory buffer: rows × columns × 8 plus its row heap). `Store::pending_bytes()` adds the bytes of the words added to the word store since the last commit.

### 14.6 Commit, seal and epochs
Since 0.2.2 a commit runs these steps in two parts, so inserts are not held up while it writes (14.17). The steps and the commit point are unchanged:
1. Append the new words to `heap.bin` and write one segment per frame with pending rows, plus their indexes, exactly as in v1. These are read from the mapped regions.
2. Create the empty epoch `E+1`: the header and the counter files of every frame. The data chunks are created on first use.
3. Write the manifest with `epoch = E+1`. This is the commit point, as in v1.
4. Store `superseded_by = E+1` in the header of `E` (release).
5. Switch the in-memory state, as in v1 (new `SegmentReader`s, `committed_rows`), plus the new `Pending` buffer.
6. Delete the files of `E`, and of any older epoch still present. On Windows a file that a reader still maps cannot be deleted; it is left in place and deletion is retried at the next commit and at the next writable open (Q105).

**`seal()`:** commit, write `words.idx` as in v1, store `superseded_by = SEALED`, then delete the pending files. A sealed manifest names no epoch.

**`create_frame`** writes the manifest at once (a commit with no rows). Readers then always know the schema of every frame that may have pending rows, and frame ids in file names are stable.

### 14.7 Live readers
`open_read_only` maps the epoch named by the manifest, if it has one and its files exist.

Each query works on a **view**, taken at its start: the segment list, the pending buffer and its published row count, all held through `Arc`s. A query never sees half an epoch switch. Rows move from the buffer into a segment under the same global row numbers, so a row number stays valid across a switch.

**Auto refresh** (Q104). At the start of `search`, `count`, `search_page`, `row`, `value`, `write_string`, `len` and `rows`, the store refreshes:
1. Load `superseded_by` of its epoch.
   - If it is not 0: re-read the manifest, open the new segments and their indexes, map the new epoch, and drop the old one.
   - If it is `SEALED`: re-read the manifest, map the `words.idx` written at seal, and end the pending buffer.
2. Load the counters, then map any new chunks.
3. Add the words published since the last refresh to the reader's `WordStore`: the heap and the dictionary (read-only stores have no dictionary limit, 7). The ordinals are the ones the writer assigned, so they match.

When nothing changed, this costs a few atomic loads.

**During a commit** (14.17) the header of `E` gets `next = E+1` while the writer writes the segments. A reader that sees it loads the remaining words of `E` (frozen, complete), maps `E+1`, and its views get a third tier: segments, then the frozen rows of `E`, then the rows of `E+1`, under the same row numbers. When `E` gets `superseded_by`, the reader re-reads the manifest and keeps `E+1`, whose words it has already loaded.

**Search over pending rows:**
- A `MappedSource: RowSource` serves the pending rows: `cell` reads the row-major cells, `with_entry` hands out the tail of the chunk, and `range` scans.
- An in-memory index of the pending rows is built lazily per reader and rebuilt when the row count has grown, like `active_index` in v1. Building it incrementally is future work.
- The same source serves the writer's own process, so there is one read path. Mapped reads take no buffer lock, which removes the lock-order rule of `BufferSource` (query.rs) for this path.

**Writer gone:** a reader keeps the last published state of the epoch. Those rows are valid, because they were published, and they stay visible until a writer commits them.
- A reload that has to fetch committed words (the reader missed the epochs that carried them) reads only the end of `heap.bin` that was appended since the manifest it has (decision 184).

### 14.8 Recovery
A writable `Store::open` with a mapped buffer:
1. Read the manifest. If the header of the epoch it names (`E`) is missing, start an empty `E`. With a tmpfs `pending_dir`, this is what happens after a reboot. `Store::recovery()` reports it (`RecoveryReport { pending_rows, pending_files_missing }`).
2. Map the regions. Delete chunk files beyond each region's published chunk count and any `.tmp` files (an interrupted row). The cursors start at the published lengths.
3. **Rebuild the RAM state:**
   - Load the words from `heap.bin` (committed) plus the words region. This restores the heap, the dictionary and the ordinals exactly.
   - Collect the distinct row-heap offsets of all string and blob cells, in ascending order. Entries are appended back to back and every published entry belongs to a published row (one exception, below the table), so these offsets are exactly the entry starts, and entry `i` ends where entry `i+1` starts.
   - From that list, rebuild `block_starts` with the push rule, and the dedup map by hashing each entry (up to the cap, 6.4).
4. Finish an interrupted commit: any older epoch of this store id still present in `pending_dir` (the crash came after the manifest rename) gets `superseded_by` set, so its readers move on, and its files are deleted (retried later on Windows).
5. Continue appending to `E`. There is no recovery commit, so a restart does not create a small segment.
5a. Since 0.2.2: if the header of `E` names a `next` epoch (a crash between the two steps of a commit, 14.17), both are opened (the frozen rows of `E`, then the rows of `E+1`) and the commit of `E` is finished at open. If that fails, its rows stay readable and the next commit finishes it.
6. Opening with `PendingMode::Memory`, or with a different `pending_dir`, while `E` has pending rows commits them first (one small segment), then switches.

**Crash matrix:**
| Crash during | State after reopen |
|---|---|
| `push_row`, before the cells `len` store | The row is absent. Uncounted chunks and `.tmp` files are deleted. Bytes past the published lengths are ignored and overwritten later, **except** the row heap: it is published before the cells, so the absent row's entries stay published and a recovery counts them as the tail of the last published entry (a few dead bytes in the buffer and in its segment, no wrong read: entries are read by their start offsets; found in pass 2, `pending::tests::a_kill_between_the_row_heap_and_the_cells_publish_leaves_no_unpublished_row_heap` is the reproduction; not fixed because it needs a counter for the row heap length at the last row, a format change for a few bytes). |
| `push_row`, after the cells `len` store | The row is present. |
| commit, before the freeze | As before the commit. |
| commit, after the freeze, before the manifest rename | The rows of `E` and those pushed into `E+1` meanwhile are recovered; the commit of `E` is finished at open (step 5a), and the stray segments are removed (7). |
| commit, after the manifest rename | The rows are in the segment. The `E` files are deleted at open, and readers switch at their next query. |

### 14.9 Commit policy
`StoreOptions::commit_policy: CommitPolicy { max_bytes, max_age }` (Q103; the row limit is `StoreOptions::segment_rows`, decision 110):
- Defaults: 256 MiB and no age limit; `segment_rows` stays 100,000.
- `Store::commit_if_due()` commits when any frame reaches `segment_rows`, the pending bytes (14.5) of the store reach `max_bytes`, or the oldest pending row (`first_push_unix_ms`, kept across restarts) is older than `max_age`. It returns which trigger fired.
- The caller calls it in its write loop, as today. A long-idle store does not commit by itself; a caller that wants age-based commits calls it from a timer too.
- `commit_if_full()` stays, as rows only.
- The byte limit bounds the page cache or tmpfs used by the buffer, and the commit time.

### 14.10 Options
- `StoreOptions::pending: PendingMode`. The default is `Mapped`; `Memory` is v1's behaviour, and the only mode without the `mmap` feature (Q106). Readers see pending rows only from a `Mapped` writer.
- `StoreOptions::pending_dir: Option<PathBuf>`. The default `None` is the store folder; for example `/dev/shm` avoids disk writeback, but pending rows are then lost on reboot (Q107).
  - The manifest records the directory (absolute) and a random 128-bit **store id**. Readers find the files without being told, and several stores can share one directory.
  - Files of deleted stores are not cleaned up in a shared directory; the caller owns that directory.
- `StoreOptions::pending_chunk_min_bytes` and `pending_chunk_max_bytes`, default 1 MiB and 64 MiB.
- `StoreOptions::commit_policy` (14.9).

### 14.11 Formats and compatibility
- Manifest `FORMAT_VERSION` 2 adds `epoch: u64`, `store_id: u128` and `pending: { mode, dir }`.
- v2 code reads v1 manifests (epoch 0, no pending buffer) and writes v2 at the first commit. v1 code rejects a v2 manifest (`UnsupportedVersion`).
- Segments, indexes, `heap.bin` and `words.idx` do not change.

### 14.12 API changes (0.2.0)
- **New:**
  - `PendingMode`, `CommitPolicy`, `CommitTrigger`, `RecoveryReport`.
  - `Store::commit_if_due`, `Store::recovery`, `Store::pending_bytes`, `Frame::pending_bytes`.
  - `Store::max_open_segments` is kept.
- **Breaking:** the new public fields of `StoreOptions` break struct literals that list every field (see decision 100), hence 0.2.0.
- **Changed meaning:**
  - `Frame::len` on a read-only store now includes pending rows (after an auto refresh).
  - AGENTS.md rules 2 and 3 change: uncommitted rows survive a process crash in `Mapped` mode.

### 14.13 Code layout
- `mapped` (new; with `filebytes`, one of the two modules allowed to use `unsafe`): `CounterFile`, `Region` (writer and reader roles), chunk files.
- `pending` (new): `Epoch` (header, words mirror, file naming, deletion with retry), `MappedFrame` (writer and recovery) and `MappedSource` (`RowSource` and `SegmentInput`). Without the `mmap` feature, `pending_stub.rs` takes its place with uninhabited types, so `store` has no `cfg` branches.
- `dataframe`: `RowEncoder`, the row preparation shared by both buffers.
- `store`: epochs, the view and auto refresh, commit from either buffer, recovery, and the options.
- `segment`: the writer reads cells and row-heap blocks through the `SegmentInput` trait instead of `&Inner`.
- `query`: `BufferSource` takes a row limit, so a view of a memory buffer is a snapshot too.

### 14.14 Tests
- **`mapped`:** append and read; chunk growth; oversize entries; rollback across a new chunk; reopen at the published length; a reader sees only published bytes and picks up new chunks; **cross-process**: a child process writes while the parent reads, and a child that aborts in the middle of a row.
- **Recovery exactness** (`store::tests::mapped_and_memory_buffers_write_identical_segments_even_after_recovery`): the same rows (repeated strings, long strings across chunks, blobs, nulls) committed from a memory buffer, from a mapped buffer, and from a mapped buffer after five writer restarts without a commit give byte-identical heap, segment and index files. This checks the rebuilt dedup map and `block_starts` more strictly than a filter comparison would.
- **`store`:**
  - The 27 ground-truth queries on the writer and on a following reader, in every state (pending only, segment, segment plus pending, sealed), in both modes.
  - A reader process searching while a writer process pushes, commits and seals; a writer process killed mid-way (every pushed row is recovered, and a reader sees them while no writer runs).
  - An epoch switch during a running search; a dataframe created after the reader opened.
  - Commit triggers (rows, bytes, age across a restart); a failed row in mapped mode; a format 1 manifest upgraded; switching modes; a separate and then lost pending directory; deletion of old epoch files.
  - The rest of the suite runs in the default `Mapped` mode; `cargo test --no-default-features` runs it in `Memory` mode.
- **Windows:** deferred deletion is exercised by the cleanup tests (a file that cannot be deleted is retried later); on Windows they run when `cargo test` is run there by hand. The project has no CI (local only, see AGENTS.md).

### 14.15 Implementation steps
All done in 0.2.0.
1. `mapped`: counter files, regions and chunk files, with the publish protocol and cross-process tests.
2. `RowEncoder` in `dataframe`, and the mapped writer and recovery in `pending`.
3. The words mirror and the rebuild of the dictionary, dedup and `block_starts`.
4. `MappedSource`, the view, auto refresh and the epoch switch in `store`; the segment writer over a source.
5. `CommitPolicy` and `commit_if_due`.
6. Windows deferred deletion (no CI: the project is built and tested locally only).
7. Docs: sections 5.4, 6.3, 7 and 10 here, AGENTS.md, README and CHANGELOG; the 0.2.0 release.

### 14.16 Risks and open points
- **Reader index rebuilds:** a reader that queries a fast-growing buffer rebuilds the pending index often (up to `max_rows` rows each time). If this shows up in profiles, make the index incremental.
- **Sparse fallback:** where `allocate` is not supported, chunks are sparse, and a full disk can raise `SIGBUS` on a write to the mapping. This is documented; tmpfs and the common Linux, macOS and Windows file systems support allocation.
- **Disk writeback:** with the default in-folder `pending_dir`, the kernel writes dirty pages to disk about every 30 s. That is extra I/O but no extra syscalls on the write path.
- **Push cost (measured):** `push_row` into a store costs 4.0 µs per row with the mapped buffer and 3.2 µs with the memory buffer (criterion, 1,000 synthetic rows, chunk creation included). Insert throughput is not a goal (1).
- **Readers of a `Memory` writer** do not follow it: there is no cheap signal of a new commit without the epoch header (decision 116). They reopen to see new commits, as in v1.
- **Writer lock and child processes:** fixed (decision 122): POSIX locks on Unix since 0.2.2; a child process never holds the writer lock.

### 14.17 Commits that do not stop inserts (0.2.2)
A commit has two steps (decision 126).

**Freeze**, under the write mutex (milliseconds):
1. Create the epoch `E+1` in the same directory, with the counter files of every frame, and open its empty buffers.
2. Store `next = E+1` in the header of `E` (release). No row of `E` is being written (the write mutex is held), so `E` is complete: readers in other processes follow into `E+1` at once (14.7).
3. Each frame's buffer becomes its `committing` buffer, and the new one takes the next rows. The writer's views have three tiers: segments, the committing rows, the pending rows. Row numbers do not change.

**Finish**, without the write mutex, under the commit lock:
1. Copy the words added since the last commit (all those before the freeze) under a read lock of the word store, then compress and append them to `heap.bin` without it.
2. Write one segment per frame from its committing buffer, and its index (the word store is locked for one entry at a time, decision 130), then open the segment. A seal also writes and opens `words.idx`.
3. Write the manifest (`epoch = E+1`): the commit point.
4. Switch over (nothing fails here): add the segments, drop the committing buffers, store `superseded_by` in the header of `E`, delete its files.

A failure before step 3 deletes the new segment files and keeps the frozen rows readable; the next commit, `create_frame` or writable open finishes the commit first. A seal, and a commit that changes the pending mode, directory or store id (where readers could not follow through `next`), run both steps under the write mutex and are undone if they fail *(up to 0.2.2. Since 0.4.0 no commit holds the token while it writes: a seal clears the writable flag in its freeze, so pushes get `Error::ReadOnly` at once instead of waiting, and a seal that fails gives the frozen buffers back and sets the flag again; a commit that changes the mode, directory or id happens only inside a writable open, before the store is shared; 16.2)*. `commit_if_due` returns `None` while another thread commits. In memory mode the same two steps run without epochs.

### 14.18 A shared pending directory (0.2.2)
With a `pending_dir` outside the folder, the pending files of many stores share a directory, told apart by the store id. A writer holds the lock file `p-<store id>.lock` there (a POSIX lock, decision 122), which holds the canonical path of its folder, written through the lock's handle. At a writable open:
- the lock is held by another process, or by another store of this process: this store is a copy;
- the lock file names another folder that still holds a store with this id: a copy of a store that is not running;
- otherwise the pending files are this store's (a moved store takes them over), and the lock file gets this folder's path.

A copy reports `pending_files_missing`, gets no pending rows and a new store id at once. A commit that moves to another directory or id takes the new lock first and releases (and deletes) the old one after; the seal deletes it.

## 15. Version 3: Working-Memory Budget and Paged Words (planned)
Status: design for review; nothing is implemented. Decisions 134 to 139. **Not part of 0.4.0** (decision 157): it takes a later version, whose number is not decided; where this section said 0.3.0 it now says so. 0.4.0 changed three things this design builds on, and the text below is corrected for them: the word store in memory is `Words` (16.9), `Store::words()` returns `&Arc<Words>`, and the block cache of a segment is an array of lock-free slots (16.7).

### 15.1 Goals and non-goals
Goals:
- Every open store, writer or read-only, keeps its cache memory under `StoreOptions::working_memory` (default 16 MiB, configurable), however large the folder or its vocabulary.
- Opening a store no longer reads the whole word heap, so open time and memory no longer grow with the vocabulary.
- The writer has no dictionary limit: `DictionaryFull` goes, and a folder holds up to 2^32 words. This is what a long-lived folder (for example a document store) needs.
- With a budget larger than the store's data nothing is evicted: after warm-up, speed is as in 0.2.
- Results do not depend on the budget: the same query results, the same row numbers, and byte-identical segments and indexes.

Non-goals:
- Bounding pending data (the rows since the last commit): the commit policy bounds it, and in `Mapped` mode it lives in mapped files (14).
- Bounding the OS page cache of memory-mapped files.
- Changing the segment file format or the row-heap layout.

### 15.2 Where memory goes today (0.2; 0.4.0 where noted)
| Item | Held | Size | Loaded |
|---|---|---|---|
| Word heap (`MemHeap`) | per store | the word bytes, a length prefix and a 4-byte offset per word | at open, all of it |
| Dictionary | per store | 32 bytes per word, plus an 8-byte key | rebuilt at open by hashing every word |
| 0.4.0: `Words` (in place of the two rows above) | per store | a 32-byte slot, the text's own allocation and 5 to 11 bytes of table per word: 50 to 58 bytes per word measured (16.9) | at open, all of it |
| Segment block cache | per segment | up to `cache_bytes` (32 MiB) each, cleared when full (0.4.0: one slot per block, no lock; the same limit and policy; 0.5.0: `CacheOptions::store_bytes` bounds the sum over the store, and a kind of block can be left out, 16.7; 0.10.0: that limit is 256 MiB by default, and a `CacheBudget` bounds several stores together, decision 216) | on use |
| Index file | per segment | the whole file, decompressed (the default `compress_indexes`) | at open; 0.5.0: or on demand (`IndexCache::OnDemand`), counted and dropped with the blocks of its segment |
| Segment footer index | per segment | about 40 bytes per column block | at open |
| Pending index | per frame | an index of the pending rows | at a query |
| Pending rows | per frame | mapped (`Mapped`) or in RAM (`Memory`), up to the commit policy | while writing |
| Whole-string dedup map | per writer frame | up to `dedup_entries` (4,000,000) entries of about 40 bytes | while writing |

Two million words cost about 100 MB in every store that opens the folder, and a store with 20 segments may cache up to 640 MB of blocks. On the 775 MB log corpus the words are small (`heap.bin` is 0.73 MB): there the segment caches and the decompressed indexes dominate. A budget is therefore only meaningful if it covers the whole store (decision 134).

### 15.3 The budget
- `StoreOptions::working_memory: usize`, default 16 MiB. Each open `Store` has its own budget; a process with N stores uses up to N budgets.
- **Counted:** decoded segment column blocks, row-heap blocks, word heap blocks, index pages, the writer's hot word cache, and readers' pending indexes. All of these can be rebuilt from the files, so they can be evicted.
- **Not counted:**
  - Memory-mapped files: uncompressed index files, `words.idx`, `words.hix`, the pending regions. The OS page cache holds them and reclaims them under pressure.
  - Pending data and its write-side structures: the pending words and their map, the dedup map, the `Memory`-mode buffer. The commit policy and `dedup_entries` bound them.
  - Fixed directories proportional to the data on disk: segment footers, the heap block directory (20 bytes per heap block), the page tables of index files, the run list of `words.hix`.
  - What running calls hold (a row being decoded, a result list).
- **Overshoot:** cache entries are `Arc`s. Eviction drops the cache's reference, while a running read keeps its own, so memory can exceed the budget by what running reads hold (as with the file pool, 7). An entry larger than the whole budget is used but not kept.
- **A large budget pages nothing:** entries load on first use and stay while the total is under the budget. Nothing is loaded eagerly at open any more, so opening is fast whatever the budget.
- `Store::memory_in_use()` reports the bytes in the cache, for monitoring and tests.
- **A first step exists since 0.5.0** (decision 179, 16.7): `CacheOptions::store_bytes` is a limit for the whole store that covers segment blocks and indexes loaded on demand, with `cache_bytes` per segment still there and `Store::cached_bytes` to read it. It does not cover words, which is what this section adds.

### 15.4 The store cache
- One cache per store, shared by its segments, its word heap and its indexes. Keys are `(kind, owner, number)`: a column block `(segment, block, column)`, a row-heap block `(segment, block)`, a word block `(heap block)`, an index page `(segment, page)`, and hot words.
- Eviction uses CLOCK (second chance), an approximation of LRU, over shards selected by key hash (16 shards, each with a sixteenth of the budget), so parallel readers rarely meet on one lock. Hot words are counted per entry.
- `SegmentReader` loses its own cache and its `cache_limit` and uses the store cache instead; `cache_bytes` goes.
- 0.5.0 has a simpler store cache already (`StoreCache`, 16.7): it empties whole segments, least recently filled first, because the cells have no clock per block. CLOCK over shards replaces it here. 0.10.0 made it least recently used at the grain of a segment, with a default limit and a budget across stores (decision 216); words are still outside it.
- Since 0.4.0 a read takes no lock. A store cache with locked shards would bring one back onto the read path: either it is built without (as the per-segment slots are), or its lock is added to the table of 16.1 as a leaf, with the reason (`just locks` refuses it otherwise). An async read pins its blocks outside the cache (16.7), so the budget has to count or bound those too.

### 15.5 Ordinal to word: the paged heap
- **At open:** read the record headers of `heap.bin` (20 bytes each, up to the committed length) into a block directory `(first ordinal, file offset, compressed length, raw length, word count)`. Nothing is decompressed; a block's checksum is checked when the block is loaded, and by `verify`.
- **Lookup:** binary-search the directory for the block, then get it through the cache. Loading a block decompresses it, checks its checksum, and builds its word offsets. A cache entry costs the raw bytes plus 4 bytes per word.
- **Pending words** (ordinals at or above the committed count) stay in RAM as today. The writer appends them as rows are pushed; a reader loads them from the epoch's words region (14.7). The commit that writes them to `heap.bin` drops them; with the two-step commit (14.17), frozen pending words stay readable until the manifest is written.
- **Block size:** `heap_block_bytes` defaults to 64 KiB instead of 1 MiB, so a cached word costs a small block. `heap.bin` is small, so the compression lost should be negligible (to be measured). Existing folders keep their 1 MiB blocks: still correct, only coarser.
- **Access:** callers get a `WordRef` (an `Arc` of the block plus a range, which dereferences to `str`), not a `&str`. Hot loops (decoding a row, verifying a phrase, building an index) use a `WordReader` that keeps the last few blocks it used, so a row costs one cache lookup per distinct block, not per word.
- **Locality:** ordinals are given in first-seen order, so the frequent words of a folder have low ordinals, sit in the first blocks and stay cached. A rare word costs one block load on first use.

### 15.6 Word to ordinal: `words.hix`
- **Who needs it:** the writer, for every pushed word (is it known, and what is its ordinal?), and readers, for `word` and `phrase` queries, which map the query words to ordinals because the word index is keyed by ordinal. Case-insensitive and equality queries use hashes and need no ordinal.
- **Files:** immutable sorted runs `words-<nnnnnn>.hix`, listed in the manifest. Like segments, they are written before the manifest that lists them and deleted once a manifest no longer lists them.
- **Format:** a header, a blocked Bloom filter (10 bits per word, about 1% false positives), the entries sorted by key (`u128` xxh3-128 of the word bytes, then `u32` ordinal: 20 bytes per word), and a checksum. Runs are memory-mapped: a lookup touches one cache line of the Bloom filter and the pages of one binary search.
- **No text check** (decision 136, for review): two words are taken as equal when their 128-bit keys are equal. At 2^32 words the probability of any collision is about 2^-65 (birthday bound n² / 2^129). Checking the text would load a heap block for each lookup on the push path. For the pending words the in-memory map with a text check is kept (0.2: 64-bit keys and salt probing; since 0.4.0 the chains of `Words`, 16.9).
- **Runs and merging:** each commit writes one run of its new words. When more than 4 runs have similar sizes (within a factor of 4), that commit merges them into one (a k-way merge of mapped files). A folder then has O(log n) runs: at most about 12, usually 2 to 5. A lookup checks the newest run first: its Bloom filter, then a binary search.
- `words.idx` (sorted by bytes, written at the seal) stays, for prefix suggestions.

### 15.7 The writer
- **Interning a word:** look in (1) the pending words (an in-RAM map of the words since the last commit), (2) the hot word cache (key to ordinal, in the budget: the frequent words), (3) the `words.hix` runs. A word found nowhere is appended as a new pending word.
- **Memory:** the pending words and their map are bounded by the commit policy (they count in `pending_bytes`); everything else is in the budget.
- **Limits:** `dictionary_bytes` and `Error::DictionaryFull` go. `HeapFull` remains only at 2^32 - 1 words (block offsets are `u64`).
- **Open:** a writable open no longer rebuilds a dictionary; `words.hix` replaces it. A format 2 folder gets its runs at its first writable open (one streaming pass over `heap.bin`, sorted in bounded chunks and merged), as part of the upgrade commit.
- **Recovery:** pending words are loaded from the epoch's words region as today (14.8). A failed row leaves no word, as today (since 0.4.0 its new words are staged and never published, 16.9); only pending words can be new.
- **Commit:** the frozen pending words go to `heap.bin` (64 KiB blocks) and to a new run, both before the manifest (14.17), and the words that became committed enter the hot word cache.
- **Dedup map:** the whole-string dedup map is pending-side memory and stays as it is: its cap is deterministic, which keeps segments byte-identical. Its 4,000,000-entry default (about 160 MB at worst) is an open point (15.15).

### 15.8 Readers
- **Open:** read the manifest, the heap block directory and the run list, and map the runs. Segments open lazily as today. No word is loaded.
- **Following a writer:** the pending words of the epoch go to the pending words, bounded by the writer's commit policy. On a commit, the reader reads the headers of the new heap blocks, maps the new runs, and drops the pending words that became committed.
- **Queries** look up their words in the pending words, then in the runs.

### 15.9 Segments and indexes
- **Segment blocks** go through the store cache (15.4).
- **Index files:** today a compressed index (the default) is decompressed whole at open and kept. v3 writes paged index files (`LSQIDXP1`): the directory and the posting lists in independently zstd-compressed pages of about 64 KiB, plus a small page table (the first key of each directory page and the page offsets) read at open. A lookup loads one directory page and the posting pages it needs through the cache. Uncompressed index files (`compress_indexes: false`) stay memory-mapped.
- **Older index files:** a compressed file is read whole as one evictable cache entry. Rewriting them in the paged format through `Store::build_indexes` is an open point.
- Readers' **pending indexes** become cache entries, keyed by frame and row count.

### 15.10 API changes (a later version, breaking)
- Added: `StoreOptions::working_memory: usize` (default `16 << 20`) and `Store::memory_in_use()`.
- Removed: `StoreOptions::cache_bytes` (replaced by the budget), `StoreOptions::dictionary_bytes`, `Error::DictionaryFull`, and `Store::words()`, which hands out the in-RAM word store (`&Arc<Words>` since 0.4.0).
- Changed: the default `heap_block_bytes` becomes 64 KiB.
- Unchanged: `Store::lookup_word` and `words_with_prefix`. The standalone in-memory types (`DataFrame`, `Words`, `Tokenizer`; 0.4.0 removed `WordStore`, `MemHeap` and `Dictionary`) stay for in-memory use and the tools; the store uses its own paged word store internally.

### 15.11 Formats and compatibility
- **Format 4** (decision 188; written "format 3" before 0.5.0 took 3 for the packed layout): the manifest lists the `words.hix` runs. `heap.bin` and the segment format do not change (the block size is already recorded per block). Index files gain the paged variant, and the old ones stay readable.
- **Format 1, 2 and 3 folders** are read (a format 3 folder, the packed layout, has no `words.hix`; it is upgraded the way a format 2 folder is):
  - A writable open upgrades them: it builds the runs and commits.
  - A sealed folder has `words.idx`, so a reader maps query words through it: a binary search over ordinals sorted by bytes, each probe through the paged heap.
  - A reader of an unsealed format 2 folder has no word map on disk and loads the words as 0.2 did, without the budget, until a writer upgrades the folder; `Store::build_indexes` can also build the runs.
- 0.2, 0.4 and 0.5 cannot read format 4 folders.

### 15.12 What to measure, before and after
- Open time and memory of large-vocabulary folders (synthetic, 2 million and 20 million words).
- `push_row`: 4.1 µs per row in 0.2.2 (not re-measured for 0.4.0 beyond a quick run, 16.13). Target: within twice that with a warm hot cache; also the worst case, where every word is new.
- A random `row` read, cold and warm, with a 16 MiB budget and with an unlimited one.
- The query benchmarks (13) with 16 MiB and with an unlimited budget.
- A reader with a 16 MiB budget scanning the whole corpus: its cache stays under the budget, and its RSS under the budget plus the fixed parts.
- Sizes: `heap.bin` with 64 KiB blocks, `words.hix` bytes per word (about 21.3), paged index files against the compressed ones.

### 15.13 Tests
- Identical query results and byte-identical segments and indexes across budgets (64 KiB, 16 MiB, unlimited). The ground-truth tests run with a tiny budget, which forces eviction everywhere.
- The cache: eviction, an entry larger than the budget, concurrent readers, `memory_in_use() <= working_memory` after each call.
- `words.hix`: runs, merges, Bloom false positives, many runs, a crash between writing a run and writing the manifest (stray runs removed at open), the upgrade of a format 2 folder.
- A writer storing more words than the 0.2 dictionary held (no `DictionaryFull`).
- A reader following a writer across commits with a tiny budget; the cross-process and killed-writer tests with a tiny budget.

### 15.14 Implementation steps
1. The store cache (`cache.rs`): segment blocks go through it and `cache_bytes` goes. Tests with a tiny budget.
2. The heap block directory and paged ordinal-to-word lookups (`WordRef`, `WordReader`), and moving every reader of words onto them (query, index build, row decoding, tokenizer decoding).
3. `words.hix`: runs written at commit, merging, manifest format 4, readers' lookups.
4. The writer: interning through the pending words, the hot cache and the runs; the in-RAM dictionary and `DictionaryFull` removed; the upgrade of format 2 folders at a writable open.
5. Paged index files.
6. Readers following a writer, recovery, and the two-step commit with paged words.
7. Measurements (15.12), docs, the release.

### 15.15 Risks and open points for review
- 128-bit key equality without a text check (decision 136).
- The budget does not cover mapped files or pending data. Page cache use is file-backed and reclaimable, but a process's RSS can still exceed 16 MiB per store.
- `push_row` slows down on vocabulary-heavy data: a new word misses everywhere and checks the Bloom filter of every run.
- A reader of an unsealed format 2 folder loads every word until the folder is upgraded.
- The dedup map default (4,000,000 entries, about 160 MB at worst on a writer): lower it, or derive it from the budget? Either changes the bytes of new segments, never correctness.
- CLOCK against exact LRU, and the number of shards.
- Rewriting old compressed index files in the paged format (15.9).

## 16. Version 4 (0.4.0): Locks, File Systems, Async
Status: **implemented in 0.4.0** (breaking, see 16.11). Decisions 141 to 158. The on-disk formats are those of 0.2 (16.12). This section describes what is built; the record of how it was agreed and of what each step changed is `.claude/plans/lock-free-io-0.4.0.md` (removed; in git history at 653eb02).

What the version is for, in the user's words: "reduce locks as much as possible, and use minimum number of threads and resources"; "eliminate potential deadlock condition"; "correctness and bug fixes for the locking"; file I/O behind traits, blocking and async, that the user can swap, with static dispatch.

### 16.1 The locks that remain
Five, in the whole crate. `just locks` (part of `just check`) fails if a `Mutex<`, `RwLock<` or `Condvar` appears in `src/` anywhere else, test modules aside.

| Lock | Kind | Held for | Taken under | Takes | Why it is still a lock |
|---|---|---|---|---|---|
| `lock::TABLE` | `Mutex` | the open, lock, unlock and close of one lock file | anything | nothing | open, lock, unlock and close of a locked file must be atomic against each other in one process (16.3); SQLite guards its inode table the same way |
| `Shared::writer`, the **writer token** | `Mutex<WriterState>` | one `push_row`; the freeze of a commit; adding the buffer of a new dataframe | the commit gate, or nothing | `DataFrame::inner`, `Words::writer` | several threads may push on their own threads: that needs mutual exclusion by definition |
| `DataFrame::inner` | `RwLock` | one push; one read or encode of a memory buffer | the token (a push), or nothing (the public in-memory `DataFrame`, a read in `PendingMode::Memory`) | `Words::writer` (a push) | the public in-memory type, and the buffer of `PendingMode::Memory` |
| `Words::writer` | `Mutex` | the staging and publishing of one row's words; a read-only store loading the words its writer published | the token, `DataFrame::inner`, or the reload gate | nothing | one writer adds words; no reader ever takes it (16.9) |
| `Gate::waiters` | `Mutex<Vec<Waiter>>` | one push to, or one drain of, the list of those waiting for a gate | a gate user | nothing | touched only when the gate is busy; no waiter is woken under it |

**Order** (the whole graph, no cycle): commit gate, then writer token, then `DataFrame::inner`, then `Words::writer`. `lock::TABLE` and `Gate::waiters` are leaves. The reload gate is used only by read-only stores, which use neither the commit gate nor the token.

**Rules that keep it so.**
- No guard of a lock lives across file I/O through the store's file system, or across an `.await` (`clippy::await_holding_lock` is denied in `lib.rs`). The gates are what is held there, and they are not locks (16.2).
- A read on a writable store takes no lock (in `PendingMode::Memory`, the read lock of the buffer for the rows still in memory). A read never waits for a push, a commit or a seal.
- A push waits for other pushes, and for the freeze of a commit (milliseconds, no file I/O through the file system). It never waits for a commit's writing.

What went: the write mutex across a seal's file I/O, the commit lock, the reload lock, the lock of the committed state, the lock of the frame list, the per-frame `RwLock<FrameState>`, the `MappedFrame` writer mutex, the mutexes of a mapped region (chunk list, cursor), the epoch's progress mutex, the mutex of each segment file, of each segment cache and of the file pool, the pending-index mutex, and the `RwLock` around the word store, which every row read took.

### 16.2 Store state: snapshots, gates and the writer token
**Snapshots** (`snapshot.rs`, over `arc-swap`, the only module that names it). `Snapshot<T>` and `SnapshotOption<T>` hold an `Arc<T>` that readers load without a lock and that is replaced whole; a value is never changed in place, so what a reader loaded stays consistent however long it keeps it.

**Rule S1.** Every store to one cell is made by the holder of one named exclusion, so a holder can load, compute and store without losing another's store, and no compare-and-swap loop is needed. The exceptions say so at the field: cells that any thread may replace use `rcu` (the reader list of the file pool, the lane list of an ingest writer) or accept that the last store wins (a cached block, a pending index built twice).

| Cell | Stored by, in a writable store | Stored by, in a read-only store |
|---|---|---|
| `Frame::state` (segments, pending and committing buffers, row counts) | the commit gate holder; the freeze also holds the token | the reload gate holder |
| `Shared::frames`, `committed`, `epochs`, `backlog`, `lock`, `pending_locks` | the commit gate holder | the reload gate holder |
| `Shared::word_table` | set once, by the seal | set once, by the reload that finds the store sealed |
| `WriterState` | the token holder | not used |
| the chain table of `Words` | the holder of `Words::writer` | the same (loading the writer's words) |
| the chunk list of a mapped region | its unique `RegionWriter`; a reader maps missing chunks and stores with `rcu` | `rcu` |

**Gates** (`gate.rs`). A gate lets one thread or task in at a time: an atomic flag, a list of waiters (threads to unpark, wakers to wake) and nothing else. There are two, `commit` (commits, seals, `create_frame`: the writers of the manifest) and `reload` (a read-only store picking up a commit).
- Entering is one compare-and-swap. A loser locks the waiter list, tries again, and only then adds itself and parks (a thread) or returns `Pending` (a task); the one who leaves stores the flag, takes the whole list under its lock and wakes everyone outside it. A waiter that failed its second try is in the list before the leaver can take it, and a leaver that stored first lets that try succeed: no wake-up is lost. Checked by the loom models of the gate (`tests/loom_gate.rs`, the code that ships, every interleaving) and by one-race scenarios in `gate::tests` (a waiter against the release, two waiters, a task and a thread). The stress test there (8 threads, 100,000 entries, never two inside) checks the exclusion; alone it does not show a lost wake-up, because with many threads a later release wakes whoever was missed: it passes with either half of the handshake removed (16.14).
- The guard holds no `MutexGuard`: it is `Send`, and it is held across file I/O and across `.await`. `commit_if_due` uses `try_enter` and returns `None` when the gate is busy.
- **A gate remembers a panic.** A commit switches several cells; a panic between two of them leaves each cell whole and memory inconsistent. The guard notices that it is dropped while unwinding and sets a flag that is never cleared; `commit`, `seal`, `create_frame`, and the reloads of a read-only store then return `Error::Corrupt("a call panicked while it held a lock of this store; open the store again")`, as a poisoned lock did (decision 131). The token and `Words::writer` are ordinary mutexes and poison in the ordinary way, with the same error.

**The writer token** is `Mutex<WriterState>`: besides excluding, it owns what only the writer may touch.
```rust
struct WriterState {
    frames: Vec<Option<FrameWriter>>, // by frame id: the writer of the frame's mapped pending buffer
    epoch: Option<EpochWriter>,       // the writer of the words region of the live epoch
}
```
A mapped region is split into the shared `Region`, which readers use, and one `RegionWriter` (not `Clone`, made by `Region::open`), which carries the cursor and the region's id and checks in every method that it was given its own region. `append` takes `&mut RegionWriter`: that the writer is unique is what the `SAFETY` argument of `mapped.rs` rests on, where a cursor mutex stood before. A `FrameWriter` has two of them (cells, row heap); the words region's writer is per epoch.

**`push_row`** (synchronous on both stores): check the writable flag; lock the token; check the flag again (a seal and the drop of the store clear it under the token); load the frame's state; push through the frame's `FrameWriter`. A `finish` may replace the state meanwhile: it moves the committing rows into a segment, so both states give the same row number and the same pending buffer.

**A commit** (`commit`, `commit_if_due`, `commit_if_full`, `seal`; the steps and the commit point are those of 14.6 and 14.17):
1. Enter the commit gate. Refuse if it remembers a panic, or if the store is not writable.
2. Finish the backlog: a commit that froze its rows and then failed to write them.
3. Claim where the next epoch goes (in a shared `pending_dir` this takes a lock file and may read another store's manifest, so it comes before the token).
4. **Freeze**, under the token: the pending buffers become the committing ones, new buffers take the next rows. No file I/O through the file system (the epoch files are mapped files). The token is released.
5. **Finish**, with only the gate: encode and append the new words, encode and write each segment and its index (16.8), open them, a seal also writes `words.idx`; write the manifest (the commit point); switch the cells over (nothing fails here).
6. If the finish failed: the frozen rows stay readable and go to the backlog; the next commit, `create_frame` or writable open finishes them first.

**A seal** clears the writable flag in its freeze, so from then on `push_row` fails with `Error::ReadOnly` at once; it does not wait. If the seal's finish fails, the token is taken again, the frozen buffers are handed back to take rows (their block starts are kept replaceable for this), and the flag is set: the store is writable again and no row is lost. A caller that pushes while it seals has to expect `ReadOnly` for rows that would have waited in 0.2.2.

**A commit that changes the pending mode, directory or store id** runs only inside a writable open, before the store is shared, through the same steps with the seal's way back. On an open store the options cannot differ from the manifest; `commit` checks and would return `Error::Corrupt("the pending settings changed after open")`.

**`create_frame`**: gate, backlog, then under the token the name check, the new pending buffer and its `FrameWriter`; token released; manifest written; frame list stored. Nobody has the frame before the manifest is written, and a failed write takes the `FrameWriter` out again.

**Drop of a store**: locks the token and clears the writable flag (decision 124, unchanged); frames that outlive it get `ReadOnly`.

**Read-only stores** keep the logic of 14.7. The reload gate replaces the reload lock; loading the words a writer published takes `Words::writer`. `Shared::read_only` says that a store was opened read-only: since a seal clears the writable flag of a writer, "not writable" no longer means "follows a writer". A flag `follows` (shared by the store and its frames) says whether a read has to look for news at all: it is true only for a read-only store of a mapped, unsealed folder, and a read that finds it false takes its snapshot without touching the store (decision 169).

Known edge, accepted: on a store already sealed, two simultaneous `commit_if_due` calls can give one of them `Ok(None)` (the gate is busy) instead of `ReadOnly`.

### 16.3 The writer lock
`lock.rs`, built as SQLite's Unix VFS (`os_unix.c`) builds its locks; only the writer's part of SQLite's protocol is used.

**What is locked.** On Unix, one byte of the folder's `lock` file: SQLite's `RESERVED_BYTE`, offset `0x4000_0001`, with `fcntl(F_SETLK)` (`F_WRLCK`, `SEEK_SET`, length 1), through `nix`, retried while the call returns `EINTR`; `EAGAIN` and `EACCES` mean another process holds it. The byte lies beyond the end of the file, which POSIX allows. `PENDING_BYTE` (`0x4000_0000`) and the 510 bytes from `SHARED_FIRST` (`0x4000_0002`) are named and not locked: readers take no lock (7), so nobody would be excluded. A later reader protocol would use them.

**The table.** POSIX locks belong to the process. Two consequences, both handled as SQLite handles them, by a process-wide table keyed by device and inode (`unixInodeInfo`) under one mutex, `TABLE`:
- A second lock of the same file in the same process would succeed. The table answers `Error::Locked` instead.
- Closing *any* descriptor of a file drops every lock the process has on it. So no handle of a locked file is closed while the lock is held: the table keeps the handle the lock was taken through, and a handle that was opened on a file that turned out to be locked is parked in the entry (`unused`, SQLite's unused descriptors) and closed with it.

**Taking the lock**, all under `TABLE`:
1. Identify the file the path names. In the table: `Locked`. Not found: go on.
2. Open it (read and write, create, no truncate) and identify the handle.
3. In the table now (the file was replaced by hand since step 1): park the handle in that entry, `Locked`.
4. Lock the byte. Held elsewhere: close the handle (safe: this process holds no lock on that inode), `Locked`.
5. **Check that the path still names this file.** If it names another file or none (the file was deleted or replaced between the open and the lock, as `FileLock::remove` does with the lock of the pending files in a shared `pending_dir`, 14.18), unlock, close and start again; after 3 rounds `Error::Io("the lock file keeps being replaced")`.
6. Insert the entry and return.

**Releasing it** (drop, or `remove`, which unlinks the path first), all under `TABLE`: take the entry out, unlock, close the parked handles and the lock's own handle, and only then release the mutex. After that no handle of the file is open in this process.

**Invariants.** K1: a file in the table has exactly the table's handle and the parked ones open in this crate. K2: every close of a handle of a table file happens under `TABLE`, after its unlock. K3: a returned lock names the file its path named at step 5.

**The three faults of 0.2.2 these fix.** (1) The lock's handle was closed after the mutex was released; a second lock of the same file by this process could be taken in between, and the late close then released it: two writers could follow (the regression test, 8 threads locking and dropping one path 2,000 times each and asking a child process whether it could take the lock, failed in 1 of 3 runs with the old close order, so it is a probabilistic guard). (2) A process that had opened the path before another one deleted the file locked the dead inode and believed it held the name. (3) A handle was leaked with `mem::forget` on the replaced-file path.

**Compatibility.** A 0.2.2 writer locks the whole file, which covers the byte: 0.2.2 and 0.4.0 writers exclude each other (`lock::tests::a_lock_of_the_whole_file_excludes_the_byte_lock`). Writers of 0.2.1 and older use `flock` and are not excluded on Linux, as before (decision 122).

**Windows** (and any system that is not Unix): `LockFileEx` on the whole file through `fs4`, unlocked before the handle is closed; the table is keyed by the volume serial number and the file index of the handle (`winapi-util`), so the check of K3 (the path still names the locked file) holds there too; other systems that are not Unix key it by the canonical path and cannot tell a replaced file apart. Type-checked only on the development machine.

**Async code** calls `try_lock` inline: a handful of system calls that do not wait.

Run on macOS only: that a byte lock beyond the end of the file is accepted. POSIX says the same for Linux; it was not run there. The `flock` structure is filled field by field without `unsafe`, which compiles on Linux, Android, Apple systems and the BSDs; a Unix with other fields fails to compile, loudly.

### 16.4 File systems
`fs.rs`. Everything a store keeps in its folder goes through a file system: the manifest, `heap.bin`, the segment files, the writing of index files, and the listing, renaming and removal of files.

```rust
pub trait FsBase: Clone + Send + Sync + 'static { type File: Send + Sync + 'static; }
pub trait FileSystem: FsBase<File: FileHandle> { /* open, read, rename, remove_file, create_dir_all, read_dir, stat, sync_dir */ }
pub trait FileHandle: Send + Sync + 'static { /* read_exact_at, write_all_at, stat, set_len, sync_all */ }
pub trait AsyncFileSystem: FsBase<File: AsyncFileHandle> { /* the same methods, each returning a future */ }
pub trait AsyncFileHandle: Send + Sync + 'static { /* the same methods, each returning a future */ }
```
- `FsBase` exists so that the structs (`Store<F>`, `Frame<F>`, the segment readers, the file pool, which stores `F::File`) are bounded by it alone, and the blocking and the async `impl` blocks by `FileSystem` and `AsyncFileSystem`. (A bound on an associated type of a supertrait is implied, stable since Rust 1.79.)
- `Store<F: FileSystem = StdFs>` and `AsyncStore<F: AsyncFileSystem = PoolFs>`: static dispatch, no `dyn`. `Store::create_in`, `open_in`, `open_read_only_in` and `build_indexes_in` (and the same on `AsyncStore`) take the file system; the constructors without `_in` use the default.
- **Contract:** a method may be called from any thread, and concurrently on one handle (the I/O is positional, there is no cursor); a handle closes its file when dropped; errors are `io::Error` and reach the caller as `Error::Io`; no method panics. Buffers are passed in and handed back owned, so an implementation can move them to another thread or to the kernel, and one call shape serves both traits.
- **The futures need not be `Send`.** Those of `PoolFs` are, and so are the futures of `AsyncStore<PoolFs>` (`store::tests::async_futures_are_send`, a compile test). An implementation for a runtime that keeps a task on one thread may return futures that are not.
- **An implementation does I/O on local paths; it is not a virtual file system.** The writer lock (16.3), the memory-mapped pending buffer (14), and the memory-mapped reads of uncompressed index files and `words.idx` open the same paths with `std`, whatever is plugged in. A test file system that counts calls shows that nothing else bypasses the trait (`store::tests::a_counting_file_system_sees_every_read_and_write`), and one that fails on demand that a write error at any step of a commit leaves the commit for the next one (`..::an_injected_write_error_leaves_the_commit_for_the_next_one`).
- `StdFs`: `std::fs`; positional reads and writes through `FileExt` on Unix and a `seek_read`/`seek_write` loop on Windows; `sync_dir` opens the directory and syncs it on Unix and does nothing elsewhere. `StdFile` is a public newtype over `std::fs::File`.
- `PoolFs`: each call runs the `StdFs` call on a blocking pool (16.5) and returns a future of its result (`fs::tests::pool_fs_matches_std_fs`: the same operations, the same bytes). A call starts when its future is first polled; dropping the future afterwards does not stop the call.
- A type may implement both `FileSystem` and `AsyncFileSystem` (the two stores are distinct types and each uses one set); its own callers then have to name the trait in every call, because the method names are the same. The module documentation advises one set per type.

Existence checks return I/O errors other than "not found" instead of treating them as "absent". `sync_dir` errors after the commit point stay ignored (the commit is made); `build_indexes` returns them.

### 16.5 The blocking pool
`PoolFs` runs the `std::fs` calls on a `GkThreadPool` of `adaptif-gatotkaca-threadpool` (decision 199; decision 207 makes the pool and its handle interfaces). It is the default way to make them awaitable without an async runtime. The crate has no pool code of its own and no `unsafe` for it.

- **A call** is one closure that runs the `StdFs` or `StdFile` call, spawned with `spawn_mandatory` and awaited through the `JoinHandle` (`fs::run`). Nothing is spawned before the first poll of the future (`run` is an `async fn`). `spawn_mandatory` and not `spawn`: a call whose future was dropped after it started still runs if the last handle of the pool goes before a worker took it, as before (`fs::tests::a_started_call_runs_when_the_last_handle_of_the_pool_goes`). A closure that panics is caught by the pool and the caller gets an `io::Error` whose cause is the `JoinError` ("task panicked"), where the old pool said "the I/O worker stopped"; a pool that was shut down answers "task was cancelled".
- **The store owns the decision about the pool** (decision 199, as amended on 2026-12-11: "the thread pool [...] not in the poolfs, but in the main logsquash handle [...] on construction, either create it's own threadpool, or receive it from it's builder or constructor. and is_my_pool, is a boolean inside the logsquash main handle"). `AsyncStore::builder().thread_pool(pool)` gives the store a `GkThreadPool` (a handle: the caller keeps a clone and shares the pool with the rest of the program); without one the builder makes a pool of 2 threads named `logsquash-io-<n>` (`fs::own_pool`; `Error::Io` if the threads cannot start). Whether the crate made the pool is the pool's own answer since 0.3 (decision 204): the store holds the owner of the pool that it made (`GkThreadPool::is_my_pool()` is `true`) or the clone that it was given (`false`); it had a `bool` field and `AsyncStore::is_my_pool()` before. `AsyncStore::get_threadpool()` gives the pool back; the calls wait in its queue with whatever else is spawned on it, so a pool shared with long blocking work delays them.
- **The pool that the store made ends with the store (decisions 200 and 204).** The thread pool (0.4) has an owner: the handle that `build` returned, which alone can shut the pool down, by its drop or `shutdown_timeout`; a clone is never the owner (`GkThreadPool::is_my_pool`). The `AsyncStore` holds `pool: Option<GkThreadPool>`: the owner of the pool that it made, or the clone that it was given. `PoolFs` and `PoolFile` hold clones, so they keep nothing alive: when the store is dropped, the owner's drop begins the shutdown for every handle, a call already started still runs (`spawn_mandatory`), and one made afterwards is cancelled ("task was cancelled" as an `Error::Io`). A given pool runs on while the program keeps its owner. There is no flag of ours: `store.get_threadpool().is_some_and(GkThreadPool::is_my_pool)` is the pool's own answer. A read-only store that follows a writer fails with `fs::STORE_GONE` at `Frame::view` instead (it needs the store, not only the pool). `PoolFs` has no public constructor (`PoolFs::new(&GkThreadPool)` is crate-private), no `Default` and no getter; `create_in` with a file system of the caller's has no pool (`get_threadpool()` is `None`). Tests: `store::tests::a_pool_that_a_store_made_ends_with_the_store`, `a_following_dataframe_fails_when_its_store_is_dropped`, `fs::tests::pool_fs_ends_with_the_owner_of_its_pool`.
- **A pool made by the crate** is one per store (so every `AsyncStore::create` and `open` without a builder pool starts 2 threads), shut down when its owner (the `AsyncStore`) is dropped, after the calls already started.
- **Lanes and queues** are the pool crate's: one ring per spawning thread, no lock on any path, a thread's ring kept until the thread ends. The old `producers` limit and its fallback (a thread without a lane ran its calls itself) do not exist: a ring that is full doubles.
- **Checked by** this crate's `fs::tests` (the same transcript as `StdFs`, many calls at once, a started call that outlives its future and its pool, the panic and the cancellation as errors, that calls queue behind the program's own work on a shared pool) and `store::tests::an_async_store_given_a_pool_runs_on_it`. The pool's own soundness is checked in its repository (Miri, loom, a stress test). `just miri` and `just loom` no longer have a group for it.

Under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`) the gate and the counters of the ingest writer are built from loom's types, so a dependent that builds with that flag gets a `Store` and an `IngestWriter` that only loom models can use (16.14). `PoolFs` is not affected: the thread pool does not follow that switch.

### 16.6 One body, two functions: `io_impl!`
`maybe.rs`. Every function that does file I/O is written once and emitted twice by a `macro_rules!` macro: as a blocking method for `F: FileSystem` and as an `async` method for `F: AsyncFileSystem`. Inside a body, `aw!(call)` is `call` or `call.await`, and `enter!(gate)` is `gate.enter()` or `gate.enter_async().await`; everything else is the same text, type-checked twice.

- The two versions have the same name, and a type may implement both traits, so they cannot both be inherent methods: the blocking one is inherent, the async one a method of a private trait per type (`StoreAsync`, `FrameAsync`, `SegmentReaderAsync`, ...). `AsyncStore` and `AsyncFrame` are thin public types whose methods call those traits; that is where the async documentation lives.
- A forgotten `aw!` does not compile in the async version, a needless one does not compile in the blocking one. The one place the types do not tell is a result thrown away (`let _ = fs.remove_file(..)` would remove nothing in the async version); `clippy::let_underscore_future` refuses it.
- Rules for a body: no closure contains an `aw!`; no lock guard lives across one; a path call names the type's parameter (`SegmentReader::<F>::open`, or `Self::`), because with the parameter left to inference the compiler picks the inherent function before it knows `F`.
- `push_row` is not under the macro: it does no I/O through the file system, and is the same synchronous function on both stores.
- An async call is CPU-bound between its awaits: compression, decompression and query evaluation run on the task that awaits, and only the file calls go to the file system.

27 store scenarios run for both stores from one test body (driven by a small `block_on` in the tests; the crate has no runtime dependency); 36 store tests are blocking-only (second-process tests and tests that look at internals).

### 16.7 Reads
**Block cache.** A segment reader has one cell per column block and one per row-heap block (`SnapshotOption`), and a counter of the bytes stored (`Cells`). A read that finds a cell empty decodes the block and stores it; two threads may decode the same block, and both results are equal. When the counter would pass `cache_bytes`, every cell is emptied and the counter reset: the policy of 0.2, without its lock. `cache_bytes` is therefore a target, passed by at most a block per reading thread when threads insert and empty at the same moment.

**Since 0.10.0 (decision 216):** the limit of the store is 256 MiB by default; several stores can count against one `CacheBudget` (`StoreOptions::cache_budget`); the segment that is emptied is the one *used* longest ago (a read of a segment notes its use, and writes only when a block was stored anywhere since its last note); and an index loaded on demand is counted apart from the blocks of its segment and stays when they are emptied. A `Ledger` is a limit, a sum, a tick and the list of its members' cells: one per store, one per budget. The cells of a segment hold both ledgers, add to both before they add to their own count, and take from both what an emptying took from that count, so a sum is never below the counts it is the sum of, whichever store's read empties a segment. There is still no lock.

**The cache of the store (0.5.0, decisions 178 to 180).** The cells of all segment readers of a store count against one `StoreCache`, made from `StoreOptions::cache_bytes` and `StoreOptions::cache`. It holds the choices (`column_blocks`, `row_heap_blocks`: a kind that is off is decoded and returned, never stored), the limit of one segment (`cache_bytes`, or `store_bytes` if that is less), the limit of the store (`store_bytes`), the sum of what the readers keep, and the list of their cells (`Snapshot<Vec<Weak<Cells>>>`, replaced with `rcu` when a reader is added, as `FilePool::readers`). A store: (1) empty the cells of the segment if its count would pass the limit of a segment; (2) add the size to the sum, then to the count of the segment, in this order, so that the sum is never below the counts it is the sum of; (3) note the tick; (4) store; (5) while the sum is over the limit of the store, empty the other segment with the oldest tick. Emptying takes from the sum exactly what it swapped out of the count of the segment. All counters are `Relaxed` sums: a block stored while its segment is emptied is kept and not counted until the segment is next emptied, and a block two threads stored is counted twice, so the limits are targets (`Store::cached_bytes`). A reader that is dropped empties its cells. With `IndexCache::OnDemand` the index of a segment is one more cell: `Segment::index` loads it before the evaluation (which does no I/O), keeps it if it is no larger than the limit of a segment, and an emptied segment loads it again; a mapped (uncompressed) index counts 0 bytes. No lock was added (`just locks`).

**A read keeps the block it is in** (decision 171). `with_blocks` hands a read that goes over many rows a `BlockMemo`: the last column block it read of each column and the last row-heap block, in `Cell`s of the read itself. A cell of a kept block is read with no atomic operation; moving to another block is one fetch from the cache. The memo holds at most `columns + 1` blocks besides what the cache holds, for as long as the read runs (with the defaults `columns * 32 KiB + 1 MiB`), and a kept block is never stale, since a segment does not change. The read of one row or one value has no memo. On an asynchronous store the pins stay what holds the blocks; the memo only saves the counts.

**File pool.** Each reader has a cell for its open file and a tick of its last use; the pool has a limit, a tick counter, a count of open files and the list of its readers (replaced with `rcu`, since a reader can be dropped on any thread). Opening a file when the pool is full empties the cell with the oldest tick. Two openers may each close a file: harmless. A read clones the `Arc` of the handle first, so a file closed by the pool closes when its reads end. Reads are positional (`read_exact_at`); there is no seek and no per-file mutex.

**Blocking read:** read the block, check its checksum, decompress, store it in the cache.

**Async read:** the row, value and query code is one synchronous implementation over `RowSource`, which is used through callbacks and iterators; making it async would need boxed futures or a second engine (decision 153). So an async read evaluates over blocks that are in memory, and loads what was missing:
```text
loop {
    result = read(over the blocks this call has pinned, and the cache)   // no I/O; a missing block is noted
    if nothing was noted { return result }
    load what was noted (and what the kind of read brings with it), pin it, and go round again
}
```
- A **pinned** block is held by the call itself. Pins are needed besides the cache, which may be emptied between a load and the next round.
- What a load brings depends on the read (`Prefetch`): the read of a row loads the one block; a query that misses a column block loads every block of that column of the segment (a filter goes through its column); a read of everything (`rows`, an index build) loads the whole segment.
- **Skip and note.** In a query a missing row-heap block does not end the round: its entry is skipped and the block noted, the round goes on and finds every row-heap block the query needs, and they are loaded together. A scan of a cold segment therefore takes **three rounds**: until it misses the cells of a filter column (at its first row), then over the cells to find which row-heap blocks it needs, then with everything. Ending the round at every missing row-heap block, as first built, evaluated the segment once per block.
- Every load pins at least one block more, so the loop ends after at most one round more than the segment has blocks (`store::tests::a_miss_is_loaded_and_retried`). An error of the file system ends it, whatever its kind.
- **`cache_bytes` does not bound an async scan:** a query holds every block it reads of one segment while it evaluates that segment.

Measured (`examples/async_vs_sync.rs`: 200,000 rows in 4 segments, the files in the page cache, the median of 7 runs on a freshly opened store, `AsyncStore<PoolFs>` against `Store<StdFs>`; macOS on Apple silicon): with 1 MiB row-heap blocks an async query or row read takes 0.96 to 1.13 times the blocking one; with 64 KiB blocks, queries 1.04 to 1.13 times and a cold row 1.28 times (block loads are awaited one at a time). Before skip-and-note, cold scans took 2.2 to 37 times as long as blocking ones.

### 16.8 Writing: encode, then write; an abandoned commit
The write side produces bytes with pure functions (`encode_segment`, the index, the heap blocks, the word table, the manifest) and writes them in short driver functions, the only ones under `io_impl!`. One encoder serves both stores; a commit from a memory buffer and one from a mapped buffer still write the same bytes (14.14).

Cost, accepted (decision 144): a segment and its index are whole in memory before they are written, where 0.2.2 streamed them. By how much the peak memory of a commit rises is not yet measured (16.13). One zstd compressor serves all the blocks of a file (`codec::Compressor`, decision 176).

Faults fixed here (decision 156): `Store::create` now syncs `heap.bin` before the manifest that names its 8 bytes; a `heap.bin` shorter than the manifest says is `Error::Corrupt("heap file is shorter than the manifest says")`, where it was extended with zeros and appended to.

**A commit future that is dropped.** The future of an async `commit`, `commit_if_due`, `commit_if_full` or `seal` that is dropped while it writes (a timeout, a `select`) leaves files written in part and the freeze done. The commit gate is poisoned (16.2): the rows stay readable, `push_row` goes on (not after a seal), and every later commit, seal and `create_frame` fails with `Error::Corrupt` until the store is opened again. The next writable open finishes the commit as after a crash (14.8, step 5a), and with `PendingMode::Mapped` no row is lost. The futures of reads may be dropped at any time. Recovering in place is possible and not built.

### 16.9 Words
`words.rs`: `Words`, shared as `Arc<Words>` by the dataframes, tokenizers and readers of a store, and `WordsWriter`. On disk nothing changed: `heap.bin` holds the words in ordinal order, and the structure below is rebuilt from it at open (5.2).

- **Slots.** Word `i` lives in a slot of a bucket; bucket `k` has `1024 << k` slots (23 buckets cover every `u32` ordinal) and is allocated by the writer when its first word is published. Buckets never move, so `get` returns a `&str` that lives as long as the store. A slot is 32 bytes: the text (set once, its own allocation) and two chain links.
- **Table.** A power-of-two array of chain heads indexed by the low bits of `xxh3(word, 0)`; a chain runs from the newest word to the oldest through the slots' links, and a lookup compares texts along it. It starts at 1,024 heads and is replaced whole by one twice as large when the words pass 3/4 of its length.
- **Two links per slot.** Table number `s` uses link `s & 1` of every slot. The writer builds table `s + 1` over the other link, so a reader still walking table `s` is not disturbed. Building `s + 2` overwrites the links of `s`; a reader of `s` that misses a word sees that the table was replaced and looks again in the current one. One link per slot is wrong: a rebuild rewrites links that readers of the old table are walking.
- **Readers:** `get` is wait-free; `lookup` is lock-free, with a retry bounded by the number of table replacements. Neither takes a lock.
- **The writer** (`Words::writer`, a mutex guard) is alone. `intern` **stages** a new word (a staged word has the ordinal it will get); `publish` makes the staged words visible, in ordinal order, after the row that uses them is stored; `discard`, or dropping the writer, forgets them. The shared structure is only ever added to: nothing is rolled back, and a reader never sees a word go away. Publication order per word: the text, the byte offset of its group, the link, the chain head (release); after the batch, the count (release). A reader that loads a head, a link or the count (acquire) sees everything before it.
- **Limits**, the thresholds of 0.2: `Error::DictionaryFull` when the words, staged ones included, reach `dictionary_bytes / 32`; `Error::HeapFull` at `u32::MAX` words or 4 GiB of word bytes. `byte_len` counts the length prefixes (the manifest's word bytes depend on it); the cumulative bytes are kept once per 64 words.
- A `heap.bin` that holds the same word twice fails to open with `Error::Corrupt`; the crate never wrote one.
- `Words::writer` is not re-entrant: a thread that holds a `WordsWriter` and calls `Tokenizer::encode` or `DataFrame::push_row` on the same words waits for itself. Only reachable through the public `Words` API.

Measured when the structure was built (macOS on Apple silicon, words of 4 to 12 characters, bytes counted at the allocator, 0.2.2 against 0.4.0; `examples/words_memory.rs` prints the same comparison from the resident set): 65.0 against 50.0 bytes per word at 1,000,000 words; 51.7 against 58.4 (+13%) at 1,500,000, just after a bucket doubling. Interning a new word takes about twice as long (49 ns against 100 to 140 ns: a chain walk compares texts, and each word is one allocation). Packing short words into shared blocks would lower both and is not built.

### 16.10 The ingest writer
`ingest.rs`. `Frame::push_row` runs on the caller's thread under the writer token, so producing threads wait for each other. `Frame::ingest(options)` (and `AsyncFrame::ingest`) starts an `IngestWriter`: one thread, named `logsquash-ingest`, that receives owned rows (`Vec<OwnedValue>`) through a `GkTreiberChannel` and calls the same `push_row`, so the two ways of writing cannot store different things. It is started only on request, and it never commits (decision 151): the caller keeps calling `commit_if_due`.

- **Senders.** `IngestWriter::sender()` gives an `IngestSender` for one producing thread (`Send`, not `Sync`). `send` hands a row over with one compare-and-swap and returns before the row is stored. The channel is first in, first out per sender; rows of different senders interleave.
- **Lanes.** Each sender has two counters: rows `sent` (added to by the sender before the row goes to the channel) and rows `done` (added to by the ingest thread, pushed or failed). Because a sender's rows arrive in order, `done >= n` says the first `n` rows of that sender are through.
- **`flush`** notes `sent` of every lane and waits (yielding, then sleeping between looks; it holds nothing) until each `done` has reached it. It returns the rows pushed since the writer was made, or the first error since the last flush, once. One pair of counters for all senders is wrong: rows another sender sent later would be counted for rows still in the channel.
- **Errors.** A row that cannot be stored (wrong column count or type, a full dictionary, a sealed store) is counted (`failed()`), dropped, and its error kept if it is the first since the last flush. A panic inside a push is caught and recorded as `Error::Corrupt`. If the thread is gone, `flush` returns `Error::Corrupt("the ingest thread stopped")` and does not wait for ever.
- **`close`** (and drop) sets a flag, waits as a flush does, stops the thread with a message and joins it. A sender adds to `sent` and then reads the flag; the close stores the flag and then reads `sent` (both sequentially consistent): either the close waits for the row or the sender refuses it. No row is accepted and then dropped. `send` after a close, a seal or the drop of the store fails with `Error::ReadOnly`.
- **Bounded mode** (`IngestOptions { bounded: true }`): a sender waits when it has 4,096 rows on the way (the channel's slab; not configurable). Unbounded, a sender never waits and rows on the way take memory.
- **Not crash-safe until pushed:** a row in the channel is in the memory of the process. `flush` returns when the rows sent before it are in the pending buffer.
- `flush` and `close` block the calling thread, also from async code; there is no async flush.
- The module has no lock: counters, the channel, a snapshot cell for the first error, `thread::park`. The ingest thread takes what `push_row` takes, in its order.
- The counters and what is done with them are two private types, so that the loom models run them as they ship (16.14): `Lane` (`offer`: add to `sent`, then read the flag; `take_back`; `finish`) and `Flush` (`note`: the `sent` of every lane; `close`: store the flag, then note; `is_through`: each lane by itself).

### 16.11 API changes (0.4.0, breaking)
- **Added:** `AsyncStore`, `AsyncFrame`, `AsyncRowIds`, `AsyncFrameRows`; `FsBase`, `FileSystem`, `FileHandle`, `AsyncFileSystem`, `AsyncFileHandle`, `OpenMode`, `FileStat`, `StdFs`, `StdFile`, `PoolFs`, `PoolFile`, `PoolOptions`; `Store::create_in`, `open_in`, `open_read_only_in`, `build_indexes_in`; `Frame::ingest`, `IngestWriter`, `IngestSender`, `IngestOptions`; `Words`, `WordsWriter`; `xxh3` at the crate root.
- **Changed:** `Store`, `Frame`, `RowIds` and `FrameRows` have a type parameter for the file system, with `StdFs` as the default, so code that names them without one compiles as before. `Store::words()` returns `&Arc<Words>`. `Tokenizer` and `DataFrame` lost their heap parameter and take an `Arc<Words>`.
- **Removed:** `WordStore`, `SharedWords`, `Checkpoint`, `Dictionary`, `Heap`, `MemHeap`, and the `heap` module.
- **Changed behaviour:** `push_row` during a seal returns `Error::ReadOnly` instead of waiting (16.2). A `heap.bin` shorter than the manifest says, or holding a word twice, is `Error::Corrupt` at open. `Error` has no new variant: a panic inside a gate and an abandoned commit future use `Error::Corrupt`.

### 16.11a API changes (0.5.0)
- **Added:** `StoreOptions::cache` with `CacheOptions` and `IndexCache` (decisions 178 to 180); `Store::cached_bytes`, `AsyncStore::cached_bytes`; `StoreOptions::layout` with `StoreLayout` (181); `Store::layout`, `AsyncStore::layout`.
- **Breaking:** code that builds `StoreOptions` with every field written out needs the two new fields (or `..StoreOptions::default()`). Nothing else: the defaults keep the behaviour and the files of 0.4.0.
- **Changed behaviour:** `Frame::rows` yields the error of a failed look at the writer and ends (172); a block that its segment index puts outside the segment is `Error::Corrupt("block is outside its segment")` (before: the error of the read, or of the checksum).

### 16.11b API changes (0.10.0)
- **Added:** `CacheBudget` (`new(bytes)`, `limit_bytes()`, `cached_bytes()`, `Clone`, `Debug`) and `StoreOptions::cache_budget: Option<CacheBudget>`; `CacheOptions::DEFAULT_STORE_BYTES` (decision 216).
- **Breaking:** code that builds `StoreOptions` with every field written out needs the new field (or `..StoreOptions::default()`).
- **Changed behaviour:** `CacheOptions::default().store_bytes` is `Some(256 MiB)`, not `None`; when a limit is passed, the segment read longest ago is emptied, not the one filled longest ago; an index loaded on demand outlives the blocks of its segment. A commit takes far less memory (decision 215); a compressed index file of more than 1 MiB written at `zstd_level` 10 or higher has other bytes (15% smaller at 17 MiB, 0.2% larger at 7 MiB), read by every version. The criterion suite needs `--features bench-heavy` (`just bench`, decision 218).

### 16.12 Formats and compatibility
- **0.5.0:** a folder of separate files is written exactly as before (manifest format 2). A folder created with `StoreLayout::Packed` has manifest format 3 and the two pack files (section 7): 0.5.0 reads formats 1 to 3; 0.4.0 and older refuse a packed folder with `Error::UnsupportedVersion`. No folder is converted, and none needs to be.
- Nothing on disk changed: manifest format 2, `heap.bin`, segments, index files, `words.idx`, the epoch, counter and chunk files. Folders of 0.2.x open as they are. Byte-identical segments from a memory and a mapped buffer, also after recovery, are still checked (14.14).
- The `lock` file is locked at one byte instead of whole. 0.2.2 and 0.4.0 writers exclude each other (16.3); writers of 0.2.1 and older must be stopped first, as for 0.2.2.
- There is no 0.3.0 (decision 157).
- MSRV 1.85: `cargo +1.85 check --all-targets`, with and without default features, type-checks (run 2026-11-30). The tests run on the pinned toolchain only.
- Windows: `cargo xwin check --target x86_64-pc-windows-msvc` type-checks (run 2026-11-30). Nothing was run on Windows.

### 16.13 Measurements
What was measured while the version was built, each on the development machine (macOS on Apple silicon), each once:

| What | Result | How |
|---|---|---|
| Memory per word, 0.2.2 against 0.4.0 | 65.0 against 50.0 bytes at 1,000,000 words; 51.7 against 58.4 (+13%) at 1,500,000, just after a bucket doubling | bytes counted at the allocator, words of 4 to 12 characters (16.9) |
| Interning a new word | about 49 ns against 100 to 140 ns | the same run |
| `AsyncStore<PoolFs>` against `Store<StdFs>`, cold reads | 0.96 to 1.13 times with 1 MiB row-heap blocks; queries 1.04 to 1.13 times and a cold row 1.28 times with 64 KiB blocks | `examples/async_vs_sync.rs`, 200,000 rows in 4 segments, median of 7 (16.7) |
| The criterion benchmarks after the word store was replaced, 0.2.2 against the code of that day | `push_row` 5 to 21% faster, hydration 9 to 11% faster, `search phrase` and `search equals` 2 to 16% slower | `cargo bench --bench store -- --quick`, one run each. **Quick mode was noisy**: read these as a direction, not as figures. The cause of the slower searches is not confirmed (probably the cache footprint of a slot with its text in a separate allocation) |

**Measured on Linux, 2026-12-03** (plan `lock-free-completion`, units `baseline` and `report`). Three versions: 0.2.2
(tag `v0.2.2`, in a worktree), 0.4.0 (the code of `425c74a`, measured at `0536a67`, which adds only the plan), and the
branch `lock-free-completion` at `7d17a95` (0.4.0 plus `Snapshot::keep_longer`, the same `rcu` moved out of the refresh of a mapped region, and changes of
tests, gates and benchmarks: the third column measures the machine's drift as much as the code).

- Machine: `Linux 7.0.0-44-generic x86_64`, AMD Ryzen 5 7520U (8 logical CPUs), 13,792 MB, governor `performance`
  (not changed). The user's desktop, in use (an editor) during every run; no build, test or other measurement ran
  beside them.
- Build: Rust 1.100.0 for all three, default release and bench profiles, default features, `sccache`, linked with
  `mold`; criterion 0.7.0.
- 0.2.2 and 0.4.0 were measured in one session, interleaved (0.2.2, 0.4.0, 0.2.2, 0.4.0); the branch three hours later.

*Criterion* (`cargo bench --bench store -- --save-baseline <name>`; `median.point_estimate` of each run's
`estimates.json`, nanoseconds per iteration). Each version ran the suite twice, so a cell holds both rounds; a ratio
compares round with round. The benchmark `search/single char scan ':'` is stored in the folder `single char scan '_'`.

| Benchmark | 0.2.2 | 0.4.0 | branch | 0.4.0 / 0.2.2 | branch / 0.4.0 |
|---|---:|---:|---:|---:|---:|
| `tokenizer/encode 1000 JSON strings` | 1506563 / 1511925 | 1292695 / 1283024 | 1329267 / 1314559 | 0.86 / 0.85 | 1.03 / 1.02 |
| `dataframe/push_row x1000 (in memory)` | 3260340 / 3208841 | 2985385 / 3004621 | 3073334 / 3045832 | 0.92 / 0.94 | 1.03 / 1.01 |
| `dataframe/push_row x1000 into a store (mapped pending buffer)` | 3901873 / 3912703 | 3850339 / 3825194 | 3870756 / 3869568 | 0.99 / 0.98 | 1.01 / 1.01 |
| `dataframe/push_row x1000 into a store (memory pending buffer)` | 3014586 / 3037669 | 3121235 / 3108571 | 3146903 / 3134884 | 1.04 / 1.02 | 1.01 / 1.01 |
| `store/commit 20k rows with indexes (zstd 3)` | 106937147 / 105640159 | 99886292 / 98372549 | 99182118 / 99644948 | 0.93 / 0.93 | 0.99 / 1.01 |
| `store/build_indexes (4 segments)` | 94661404 / 93510251 | 90901750 / 89255894 | 90619522 / 90982467 | 0.96 / 0.95 | 1.00 / 1.02 |
| `read/open_read_only (100k rows)` | 4592720 / 4608630 | 4852921 / 4883989 | 4976734 / 4781583 | 1.06 / 1.06 | 1.03 / 0.98 |
| `read/hydrate one random row` | 2952 / 2882 | 2433 / 2358 | 2311 / 2352 | 0.82 / 0.82 | 0.95 / 1.00 |
| `read/hydrate 100 consecutive rows` | 234597 / 226351 | 192844 / 188788 | 183826 / 185234 | 0.82 / 0.83 | 0.95 / 0.98 |
| `search/equals level = ERROR` | 256255 / 257848 | 190909 / 193378 | 193735 / 191344 | 0.74 / 0.75 | 1.01 / 0.99 |
| `search/word, case-insensitive` | 128035 / 127933 | 95534 / 96467 | 96965 / 97043 | 0.75 / 0.75 | 1.01 / 1.01 |
| `search/word 'rejected' in msg` | 129903 / 129222 | 95464 / 96867 | 96378 / 95845 | 0.73 / 0.75 | 1.01 / 0.99 |
| `search/word in JSON 'line'` | 1040854 / 1033205 | 775987 / 765083 | 772307 / 776295 | 0.75 / 0.74 | 1.00 / 1.01 |
| `search/phrase 'in 5'` | 56330792 / 58466167 | 53257257 / 54009526 | 55612159 / 55517877 | 0.95 / 0.92 | 1.04 / 1.03 |
| `search/single char scan ':'` | 52193869 / 53972651 | 49773890 / 53604499 | 52336005 / 52128426 | 0.95 / 0.99 | 1.05 / 0.97 |
| `search/time range (text bounds)` | 23186 / 23316 | 13252 / 19683 | 13699 / 13492 | 0.57 / 0.84 | 1.03 / 0.69 |
| `search/word + equals + range` | 506084 / 502746 | 518446 / 517409 | 498804 / 495713 | 1.02 / 1.03 | 0.96 / 0.96 |
| `search/page of 50, sorted by id` | 1252520 / 1245927 | 814996 / 837537 | 830503 / 837456 | 0.65 / 0.67 | 1.02 / 1.00 |
| `search/prefix suggestions 'rej'` | 323 / 327 | 169 / 167 | 154 / 158 | 0.52 / 0.51 | 0.91 / 0.95 |
| `ingest/4 senders x 25,000 rows, then close` | - | - | 380522379 / 380292304 | - | - |

- **0.4.0 against 0.2.2:** lower in both rounds for 16 of 19 benchmarks; higher in both for `open_read_only` (1.06),
  `push_row` into a store with the memory buffer (1.04, 1.02) and `word + equals + range` (1.02, 1.03). Every search
  except that one is 1 to 49% faster, hydration 17 to 18%.
- **The quick run of the 0.4.0 work is refuted for searches** ("`search phrase` and `search equals` 2 to 16% slower",
  the last row of the table above): equals is 0.74 and 0.75 of 0.2.2 here, phrase 0.95 and 0.92. The quick run was
  on another machine (macOS) in quick mode.
- **A new word "about twice as slow" is neither confirmed nor refuted:** the suite does not time interning alone.
  `push_row x1000 (in memory)` starts every iteration with an empty word store, so each word of its rows is new to it,
  and it is 0.92 and 0.94 of 0.2.2: whatever a new word costs more, it does not show at the level of a push.
- **The branch against 0.4.0:** within 0.91 to 1.05 except `time range` round 2 (0.69), whose 0.4.0 round 2 was the
  outlier of the session (13252 and 19683 for one code). The branch changes no code on these paths: these ratios are
  the spread of the machine between two sessions, which is also the size of change this suite cannot see here.
- `ingest` was added on the branch (unit `speed`, S1), so it has no 0.2.2 or 0.4.0 figure.

*Peak memory of a commit* (`/usr/bin/time -v target/release/examples/commit_memory <mode>`, "Maximum resident set
size", kB; three runs each, the median; each run commits or only pushes 100,000 rows, 4,975,009 bytes on disk after a
commit, 19,094,904 bytes pending after the pushes).

| Mode | 0.2.2 | 0.4.0 | branch |
|---|---:|---:|---:|
| `commit` | 194856 (194768, 194868, 194856) | 192348 (192108, 192352, 192348) | 192280 (192280, 192384, 192156) |
| `push-only` | 28704 (28704, 28672, 28736) | 28944 (28944, 28944, 28944) | 28916 (28968, 28916, 28816) |

Holding a segment and its index whole in memory before the write (decision 144) does not raise the peak: the commit
of 0.4.0 peaks at 0.987 of 0.2.2's.

*Reads beside a writer* (`target/release/examples/contention 5 20000 1,2,4,8 <mix>`: 5 s per reader count, a writer
paced at 20,000 rows per second and a committing thread; total reads per second; three runs each, the median, runs in
brackets).

| Readers | 0.2.2, `row` | 0.4.0, `row` | branch, `row` | 0.4.0 / 0.2.2 |
|---:|---:|---:|---:|---:|
| 1 | 304431 (303921, 304431, 307207) | 417899 (417899, 419558, 416600) | 421365 (423029, 421276, 421365) | 1.37 |
| 2 | 530991 (534042, 530991, 529738) | 821590 (821590, 835527, 809389) | 826273 (826807, 826273, 796966) | 1.55 |
| 4 | 678027 (665011, 678027, 767896) | 1510929 (1510929, 1490098, 1538012) | 1523440 (1523440, 1537123, 1502978) | 2.23 |
| 8 | 463218 (467468, 463218, 461980) | 1830805 (1617520, 2007684, 1830805) | 1935074 (895593, 1939488, 1935074) | 3.95 |

- **This is what removing the locks was for, and it shows:** 0.2.2 reads fewer rows with 8 readers than with 4;
  0.4.0 keeps rising, and at 8 readers reads 3.95 times as many. The writer kept its pace in every `row` run of every
  version (19,985 to 20,012 pushes per second).
- **The 8-reader figure is noisy:** 8 readers, the writer and the committer are 10 threads on 8 logical CPUs. One
  branch run read 895,593, and five runs of one binary by the judge of unit `speed` spread from 1,138,176 to 2,007,429.
- The `both` mix (a row and a word count per read) is not comparable across versions: on 0.2.2 the writer reached
  530 to 1,278 pushes per second against its 20,000, on 0.4.0 and the branch 17,746 to 19,360, so the readers of
  0.4.0 searched many more pending rows. 0.4.0 medians: 14, 23, 41, 54 reads per second at 1, 2, 4, 8 readers;
  branch 15, 24, 39, 54; 0.2.2 130, 129, 184, 244 (on far fewer rows). The raw runs were not kept.

**Speed changes tried on top of 0.4.0** (unit `speed`, decision 163): four, all reverted under the keep rule; their
figures are in decisions 164 to 167.

**0.5.0 (the branch `optimization`, 2026-12-03).** The start of the branch (commit `718df0a`, 0.4.0 with `adaptif-gatotkaca-utils` 0.17.1) against its end, the whole criterion suite of `benches/store.rs`, on Linux x86_64 (AMD Ryzen 5 7520U), built with fixed code alignment (decision 186); a ratio is end over start, lower is faster. The last column is the same comparison of the `search` group in the default build, two rounds. Each change has its own figures in the decision that records it (169 to 187), measured before and after that change alone.

| Benchmark | start of the branch | end | ratio (fixed alignment) | ratio (default build, two rounds) |
|---|---|---|---|---|
| `dataframe/push_row x1000 (in memory)` | 2.88 ms | 2.95 ms | 1.02 | - |
| `dataframe/push_row x1000 into a store (mapped pending buffer)` | 3.74 ms | 3.77 ms | 1.01 | - |
| `dataframe/push_row x1000 into a store (memory pending buffer)` | 2.99 ms | 3.03 ms | 1.01 | - |
| `ingest/4 senders x 25,000 rows, then close` | 367 ms | 366 ms | 1.00 | - |
| `read/hydrate 100 consecutive rows` | 195 us | 130 us | 0.67 | - |
| `read/hydrate one random row` | 2.37 us | 1.80 us | 0.76 | - |
| `read/open_read_only (100k rows)` | 4.81 ms | 4.74 ms | 0.98 | - |
| `search/equals level = ERROR` | 192 us | 20.0 us | 0.10 | 0.13, 0.13 |
| `search/page of 50, sorted by id` | 828 us | 328 us | 0.40 | 0.33, 0.32 |
| `search/phrase 'in 5'` | 58.6 ms | 11.9 ms | 0.20 | 0.23, 0.21 |
| `search/prefix suggestions 'rej'` | 160 ns | 162 ns | 1.01 | 1.01, 1.00 |
| `search/single char scan '_'` | 54.0 ms | 11.8 ms | 0.22 | 0.19, 0.19 |
| `search/time range (text bounds)` | 13.5 us | 9.14 us | 0.68 | 0.65, 0.62 |
| `search/word 'rejected' in msg` | 96.5 us | 10.5 us | 0.11 | 0.14, 0.13 |
| `search/word + equals + range` | 502 us | 263 us | 0.52 | 0.53, 0.50 |
| `search/word in JSON 'line'` | 767 us | 81.0 us | 0.11 | 0.12, 0.12 |
| `search/word, case-insensitive` | 97.1 us | 10.5 us | 0.11 | 0.14, 0.13 |
| `store/build_indexes (4 segments)` | 90.9 ms | 78.7 ms | 0.87 | - |
| `store/commit 20k rows with indexes (zstd 3)` | 101 ms | 87.4 ms | 0.87 | - |
| `tokenizer/encode 1000 JSON strings` | 1.19 ms | 1.24 ms | 1.04 | - |

- **What the gains come from:** indexed searches (the four at 0.10 to 0.14): a read over many rows keeps the block it is in (171), errors are built only when returned (185), a count builds no row numbers (175), and `varint::get` is inlined into the posting-list loop (187). Scans (`phrase`, `single char scan`): one symbol buffer and one text buffer per scan (173), and 185. The sorted page: 171 and a partial sort (175). Row reads: 169, 170, 185, 187. The commit: one zstd compressor per file (176).
- **The commit at `zstd_level: 3` is 0.87 here and was 0.67 when its change was measured alone** (136 to 91 ms, decision 176): the start of the branch measures 101 ms in this run, so either the earlier base was taken in a slower state of the machine or an earlier change of the branch cost the commit what 176 then gave back. Not resolved; 0.87 is the figure for the branch.
- **Not faster, and one figure slower:** the write path (`push_row` 1.01 to 1.02, the ingest writer 1.00) was not a subject of this work. `tokenizer/encode 1000 JSON strings` reads 1.04 in every run since decision 185 although no line of the encoding path changed on the branch (the diff of `tokenizer.rs` is in `decode_with` and `symbols`): a difference of the generated code that was not traced to its cause (instructions per call were not counted).
- **How quiet the machine was:** an editor ran beside every measurement. Of the five whole runs taken for this table, two were disturbed and are not used: benchmarks that no change touches (the ingest writer, the commit at zstd 19) read 1.33 and 1.45 times their value of ten minutes before. The table is the run in which those controls read 1.00 to 1.02.

Benchmarks the branch added (no figure at its start), fixed alignment:

| Benchmark added on the branch | end |
|---|---|
| `read/hydrate one random row (cache_bytes 0)` | 2.36 ms |
| `read/hydrate one random row (packed)` | 1.77 us |
| `read/iterate 10,000 rows` | 13.4 ms |
| `read/open_read_only (10 segments)` | 8.69 ms |
| `read/open_read_only (10 segments) (packed)` | 8.69 ms |
| `read/open_read_only (10 segments, indexes on demand)` | 702 us |
| `scan/equals level = ERROR (no index)` | 1.71 ms |
| `scan/word 'rejected' (no index)` | 10.7 ms |
| `scan/word, case-insensitive (no index)` | 12.9 ms |
| `search/lookup_word (sealed)` | 66 ns |
| `search/page of 50, sorted by a key in no order` | 359 us |
| `search/word 'user7' + whole-day range` | 4.00 us |
| `search/word + one hour (10 segments)` | 19.3 us |
| `store/commit 20k rows with indexes (zstd 19)` | 1.20 s |
| `store/commit 20k rows with indexes (zstd 3) (packed)` | 87.1 ms |

Memory (`examples/reader_memory.rs`, maximum resident set of a reader that counts a word and reads every 7th row, three runs each, medians; decision 179): a sealed store of 2,000,000 rows in 200 segments, default options 529,572 KiB, `CacheOptions::small()` 73,060 KiB, a store limit of 4 MiB 11,796 KiB.

### 16.14 Code layout, tests and gates
| Module | 0.4.0 | Holds | `unsafe` |
|---|---|---|---|
| `lock.rs` | rewritten | the writer lock and the table of locked files | no |
| `fs.rs` | new | `FsBase`, `FileSystem`, `AsyncFileSystem`, their handles, `StdFs`, `PoolFs` | no |
| `pool.rs` | new in 0.4.0, **removed in decision 199** | the blocking pool, its calls (`pool_calls!`) and the nodes they travel in | was yes |
| `snapshot.rs` | new | `Snapshot`, `SnapshotOption` over `arc-swap` | no |
| `gate.rs` | new | `Gate` | no |
| `maybe.rs` | new | `io_impl!` | no |
| `words.rs` | rewritten | `Words`, `WordsWriter` (`heap.rs` is gone; `dictionary.rs` keeps `xxh3` and `ENTRY_COST_BYTES`) | no |
| `ingest.rs` | new | `IngestWriter`, `IngestSender` | no |
| `store/async_store.rs` | new | `AsyncStore`, `AsyncFrame` and their cursors: documentation and delegation only | no |
| `sync.rs` | kept | the poison helpers of the locks that remain | no |
| `mapped.rs` | changed | `Region` and its unique `RegionWriter` | yes |

Gates: `just verify` runs `just locks`, `just unsafe-modules` and `just no-dyn` (decision 189) with the format check, clippy and the tests of both feature sets (decision 158). The files under `tests/` are not in the published package.

**Checks of the lock-free parts** (decision 159): `just miri` and `just loom`, run when one of the modules below changes; not part of `verify` (minutes). Each deletes its target directory when it ends.

- **The time box.** Every Miri group and every loom binary runs under `scripts/timebox.sh` with 180 s, after everything is built. The scenarios are sized to end well inside it, so a run that passes the box is killed with its whole process group and the recipe fails with "exceeded 180 s: a deadlock, a lost wake-up, or a scenario that is not sized for this checker". A hang is thereby a failure, not a wait.
- **Scenarios.** One race per test, run many times natively and a few times under Miri (`cfg!(miri)`), where more schedules come from more seeds. They are ordinary unit tests: `just test` runs them at their full sizes. A test that Miri cannot run is ignored there with its reason: real files and memory maps (Miri's isolation stays on), zstd (C code), a proptest, and two tests that take a minute or more under Miri and have a small scenario for the same race (`words::tests::the_table_grows_and_old_snapshots_still_find_old_words`, `ingest::tests::a_close_under_load_pushes_every_accepted_row_and_refuses_the_rest`).

| Module | Miri (`<module>::tests::`, seeds) | Loom | What the loom models run |
|---|---|---|---|
| `pool.rs` | removed (decision 199) | `loom_pool.rs` removed | |
| `gate.rs` | 14 tests, 16 seeds | `loom_gate.rs`, 8 models, none bounded | the gate as it ships: its flag, its list lock and its parking are loom's under `gk_loom` |
| `snapshot.rs` | 10 tests, 8 seeds; `the_longer_list_stays_when_several_threads_extend_it` is the race of `Region::refresh` in `mapped.rs` (`Snapshot::keep_longer`), which Miri cannot run there (memory maps) | none: it is `arc-swap`, which loom cannot see | |
| `segment.rs` (block cache, file pool) | 6 of 13 tests, 6 seeds: a file system in memory and readers put together by hand (the others need real files or zstd) | none: the cells are `arc-swap` | |
| `words.rs` | 19 of 21 tests, 2 seeds (a `Words` takes Miri about a second to make) | `loom_words.rs`, 4 models, none bounded | **a stand-in**: the chain protocol written again from loom atomics with the orderings of `find`, `lookup_from`, `publish` and `grow` (`OnceLock` and `arc-swap` are opaque to loom). It checks the protocol and does not notice a change of `words.rs`; the code is checked by its tests |
| `ingest.rs` | 12 of 22 tests, 4 seeds: the writer with its pushes recorded instead of stored (the others need a store on real files) | `loom_ingest.rs`, 5 models; the two senders against the close bounded to 3 preemptions | `Lane` and `Flush` as they ship (the close handshake, the flush condition); a stand-in for the channel (`GkTreiberChannel` uses `std` atomics) |
| `mapped.rs`, `pending.rs` | none: memory maps (Miri's isolation stays on); the refresh race of `mapped.rs` is checked in `snapshot.rs` (decision 162) | none (decision 162) | |

- **Times on Linux x86_64** (AMD EPYC 9754, 8 logical CPUs, 2026-12-27, two runs of `just miri` on a machine shared with other work, load averages (1, 5, 15 min) 2.45, 4.41, 4.57 and 2.20, 4.25, 4.70 at their starts, after the Miri sizes of `words::tests` were cut): `gate` 43 s and 33 s, `snapshot` 56 and 97, `segment` 136 and 144, `words` 94 and 94, `ingest` 62 and 61; 391 s and 429 s in all. The `words` group before the cut, run once by itself on the same machine (load 2.48, 5.70, 5.69): 156 s. Its figures are not comparable with the older ones below, which are from another machine.
- **Times before, on Linux x86_64** (AMD Ryzen 5 7520U, 8 logical CPUs, 2026-12-03, two runs of `just miri` with no other build, test or measurement of this work beside them, as the time box printed them): `pool` 60 s and 61 s, `gate` 37 and 37, `snapshot` 70 and 70, `segment` 76 and 77, `words` 168 and 167, `ingest` 125 and 127; 536 s and 539 s in all. `words` is within 13 s of its box with 2 seeds, the fewest that still tries more than one schedule. `just loom`: `loom_pool` 34 s, `loom_gate` 15, `loom_ingest` 17, `loom_words` 0; 66 s in all.
- **`gk_loom`.** Under `--cfg gk_loom` (the switch of `adaptif-gatotkaca-utils`, never `loom`) the gate, and the counters and close flag of the ingest writer are built from loom's types. A build with that flag therefore has a `Store` and an `IngestWriter` that only loom models can use. Loom gives a `SeqCst` access no more than `AcqRel`; the close handshake of the ingest writer needs sequential consistency (a store, then a load of the other variable, on both sides), so under `gk_loom` a `fence(SeqCst)` stands between the two on each side (`ingest::model::seq_cst`, nothing in a normal build).
- **Do the checks check anything?** The mutations below, each made by hand, run and taken out again (0.4.0, macOS on Apple silicon; the last row on Linux x86_64, 2026-12-03). Each was caught:

| Invariant | Mutation | Caught by |
|---|---|---|
| the gate's leaver stores the flag before it takes the list | take the list first | loom (`loom_gate`, deadlock, 1 s); natively by two scenarios of `gate::tests` and under Miri by one (a thread still waits after a minute) |
| a waiter tries again under the list lock | no second try | loom (`loom_gate`, deadlock, 1 s); natively by five scenarios, under Miri by one |
| a word's text is set before its chain head names it | text after the head | `words::tests::a_word_reached_through_a_chain_has_its_text` (natively in 2 s; under Miri in one of the four seeds tried). `lookup` itself only misses such a word, so no test of `lookup` shows it |
| a word's text is set before the count covers it | count before the text | three scenarios of `words::tests` natively, five under Miri |
| `lookup` looks again when the table was replaced | never look again | `words::tests::a_reader_of_an_old_table_races_the_rebuild_that_takes_its_links` and `..::the_table_grows_and_old_snapshots_still_find_old_words` (natively, 3 s); the stand-in model with the same change fails too |
| `Snapshot::rcu` runs again when the value was replaced | load, then store | three scenarios of `snapshot::tests` natively (under 1 s), two under Miri |
| (removed with `pool.rs`, decision 199) the pool's submitter runs the fence before it reads the sleepers | no fence in `Sleepers::pick` | loom (`loom_pool`, deadlock); Miri; not natively |
| (removed with `pool.rs`, decision 199) a completion that waits is woken when it completes | no wake | loom, Miri and the 300 s time box of `just test`, as recorded in 0.5.0 |
| a sender adds to `sent` before it reads the close flag | read the flag first | loom only (`loom_ingest`, both close models, 9 s): the window is a few instructions |
| a flush waits for each sender by itself | wait for the sum | loom (`loom_ingest::a_flush_waits_for_each_sender`, 2 s); Miri (`ingest::tests::a_flush_covers_the_rows_sent_before_it_while_another_sender_goes_on`); not natively |
| `MappedFrame::push_row` publishes the row after its words | words last | `store::tests::concurrent_push_search_and_commit_do_not_deadlock` (natively; Miri and loom cannot run mapped files) |
| the reader's refresh of a mapped region keeps the longer chunk list (`Snapshot::keep_longer`) | load, then store | `snapshot::tests::the_longer_list_stays_when_several_threads_extend_it` (natively in 199 of 200 runs; under Miri, seeds 0 to 7). Linux x86_64, 2026-12-03 |

  The stress test that was there before (8 threads at one gate, 100,000 entries each) passed with both gate mutations: a missed waiter is woken by the next release when there are many. The small scenarios and the models are what catch them.

  **Two orderings have no native guard, and that is accepted** (decision 161): the ingest close handshake (a sender adds to `sent` before it reads the close flag), which only loom catches, and the fence in `Sleepers::pick`, which loom and Miri catch. A native test cannot be a guard of either: the window is a few instructions, and the memory of x86_64 (and in practice of Apple silicon) does not show a missing fence or a load moved before a store, so such a test passes with the mutation and guards nothing. A change of either runs `just loom` (and for the pool `just miri`) before it is kept.

### 16.15 Risks and open points
- **Verified on macOS and Linux.** The byte lock, the pool and the tests ran on macOS on Apple silicon during the 0.4.0 work; on Linux x86_64 `just verify`, `just miri` and `just loom` ran green on 2026-12-03. Windows is type-checked only: positional I/O through `seek_read`, the whole-file lock and the deletion of mapped files are covered by tests someone runs there by hand (decision 123).
- **Lanes.** The pool's lanes (one per spawning thread, kept until the thread ends) are `adaptif-gatotkaca-threadpool`'s, and so is the memory a thread keeps for them; see its README.
- **`push_row` can block for milliseconds in async code** when the mapped buffer needs a new chunk file (created with `std`, 16.4). The ingest writer is the answer for async producers.
- **Async scans and memory** (16.7): not bounded by `cache_bytes`.
- **An abandoned commit future** needs a reopen (16.8).
- **The cost of a new word** doubled when measured alone (macOS, 16.9), and the memory per word rises just after a bucket doubling. On Linux a push of rows whose words are all new is 6 to 8% faster than on 0.2.2 (16.13); interning alone was not timed there.
- **A read's search of pending rows** still builds an index of them per reader when they have grown (14.16);
- **The wake-up handshake of the pool** is `adaptif-gatotkaca-threadpool`'s (its loom models and tests, in its repository); a mistake there would be a lost wake-up (an async file call that hangs). This crate's `fs::tests` run real calls through it.
