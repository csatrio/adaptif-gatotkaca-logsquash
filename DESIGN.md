# Log Squasher

A library that stores logs in a compact binary dataframe. Strings are compressed by word-level deduplication, compact symbol encoding and block compression, and the stored logs can be searched and hydrated easily, for viewing in a web app.

## 1. Scope and Principles
- **Library only** (Q85). The web app reads data through a Rust server that calls the HTTP/JSON API (Q81); the server and the web app are **separate projects** that use this library. This repo provides the library API, including an optional JSON output feature for them. No CLI and no log-file ingestion format; callers build rows through the API. Date/time values can also be parsed from text (6.2).
- **Priorities, in order:** (1) file size (target <= 30% of the raw text); (2) ease of rehydration, search and viewing. Insert throughput is not a goal.
- **Compression pipeline:** word-level string deduplication -> compact varint symbols -> zstd on every block.
- **Hash:** xxh3-64. On a hash hit the stored bytes are compared with the candidate; if they differ, the word is re-hashed with a salt (see 5.3).
- **Lossless.** Hydrating a row returns exactly the values that were inserted.

## 2. Glossary
| Term | Meaning |
|------|---------|
| Word | A unit produced by the splitter (4.1), also called a token in logs. |
| Ordinal | The index of a unique multi-character word in the heap, in first-seen order. |
| Symbol | One varint in a string's symbol stream (4.3): a word ordinal, a single character, or an inline run. |
| Heap | Per-folder, append-only store of unique words, in ordinal order (5.1). |
| Dictionary | In-memory map from `hash(word, salt)` to ordinal, persisted across sessions (5.2). |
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
The Heap and Dictionary are shared by all dataframe segments of one folder and need locking for multithreading.

## 4. Tokenizer

### 4.1 Word splitting
An input string (`&str`, valid UTF-8) is split into words:
- a maximal run of alphanumeric characters (Unicode `char::is_alphanumeric`) is one word;
- every other character (space, comma, punctuation, control character, line ending, ...) is its own single-character word.

**Maximum word length:** an alphanumeric run longer than 64 characters (and not stored inline, see 4.2) is split into consecutive 64-character chunks, each its own word.

**Escape-aware splitter (per column):** a column may be flagged `json_escapes`. In such a column a backslash plus the next character (`\n`, `\"`, `\\`, `\t`, ...) is one two-character word, and `\u` plus four hex digits is one six-character word. This stops JSON escapes from gluing onto the following word (`\nfoo` would otherwise become `\` + `nfoo`). The default splitter (without the flag) keeps the plain rules, so Windows paths such as `C:\Users` are not broken up.

Concatenating all words in order reproduces the original string exactly. Splitting is behind a `Splitter` trait; the default and escape-aware splitters are built in, and callers may supply their own (it must be lossless). The splitter id and parameters are recorded in the folder's manifest, and opening a folder with a different splitter is an error.

### 4.2 Inline runs (UUID, hex, base64, opaque)
Some runs are never worth a dictionary entry because each occurs once. The tokenizer scans left to right and, before splitting words, checks for these runs. They are stored inline in the symbol stream and skip the dictionary. Checks are made in this order:
1. **UUID:** a hyphenated 8-4-4-4-12 hex group of 36 characters, bounded by non-alphanumeric characters (or the string ends), with all letters in one case. Stored as 16 bytes.
2. **Base64 run:** a maximal run of at least 64 characters of the base64 alphabet (standard `+/` or URL-safe `-_`, optional `=` padding) whose Shannon entropy is at least 4.5 bits per character, that decodes successfully and **re-encodes to exactly the same text**. Stored as its decoded bytes (25% smaller). The alphabet and padding variant are recorded in the symbol. A run that does not round-trip is not treated as base64.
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

## 5. Heap and Dictionary

### 5.1 Heap
- Stores unique multi-character words in ordinal order, each as `[varint length][bytes]`. Append-only and dense.
- Stored in compressed blocks (zstd). A word never crosses a block. An in-memory offset table (ordinal -> block and position) is built when the folder is opened, by scanning the blocks.
- Defined as a trait so implementations can be memory-backed (`BytesMut`) or file-backed (`memmap2` over the uncompressed blocks cache). Growth of a file-backed heap happens under the write lock; ordinals stay valid because they are indexes, not addresses.
- Hard limit: 2^32 words and 4 GB of word bytes (`HeapFull`).

### 5.2 Dictionary
- A `HashMap<u64, u32>` (hash with salt -> ordinal) with a pass-through hasher.
- **Lives as long as its folder is open for writing** (Q80, Q86 note). A folder covers a day or another time period; all dataframes in it share one heap and dictionary for maximum compaction. A reopened folder restores the dictionary, so new dataframes keep using the same words during the period. When the logs are **rotated** (the folder is sealed), the dictionary is discarded; the heap stays, because it is the data. **On disk (Q84):** only the heap is stored. Its length-prefixed words in ordinal order are enough: the dictionary is rebuilt by re-hashing every word when a folder is opened for writing or word search (one pass over the words). Hydration alone needs only the heap offset table. A sealed folder has no dictionary: word search there uses the sorted word table (7).
- **Limit: 64 MB, measured as the estimated memory of the in-memory dictionary** (Q79): entries x an assumed per-entry cost of 32 bytes (about 2,097,152 words). When an insert would exceed it, it fails with `DictionaryFull`; the insert is atomic (nothing from the failing row is added). The caller commits, closes the folder and starts a **new folder** for the next set of dataframes, with a fresh heap and dictionary. The library does not roll over by itself.

### 5.3 Collision handling
Because the Dictionary stores only hashes, a hit is verified against the heap bytes (4.4). A mismatch means a different word collided on the hash, so the word is re-hashed with an incremented salt until a match or an empty slot is found.

### 5.4 Locking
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

**What a word is.** Search works on the symbol streams, so a *word* is a word the tokenizer stored in the heap (two or more characters) or a single character. **Inline runs (UUIDs, hex, base64 and long random-looking ids) are not words** and never match a word or phrase filter; find them with an equality filter on the whole value. Words and phrases are split with the column's splitter, so a phrase is split the way the text was when it was stored. This definition is the same whether a query is answered from an index or by scanning, so results never depend on which indexes exist.

**Filters** (a `Query` is a list of filters combined with AND):
- `Word { column, word, case_insensitive }`: the string column contains the word (case-insensitive with full Unicode case folding via the `caseless` crate).
- `Phrase { column, text }`: the words of `text` appear next to each other, in order. Candidates come from the intersection of the words' posting lists and are then verified against the symbol streams.
- `Equals { column, value }`: whole-value equality (`Null` matches null cells). Strings are compared by their decoded text; fixed-size columns by their cell value.
- `Range { column, min, max }`: inclusive bounds on a fixed-size column; blocks are skipped by their stored minimum and maximum; nulls never match.

**Evaluation.** `Frame::search(&Query)` returns a lazy iterator of row numbers in insertion order: it evaluates one segment at a time, then the rows buffered since the last commit. Per segment: filters that have an index give sorted candidate lists, which are intersected (shortest first); filters without a usable index (single-character words, columns without the flag, `Null`) are checked row by row on the remaining candidates by decoding only the needed symbol stream or cell. `count(&Query)` and `search_page(&Query, &Page)` build on it; a page can be sorted by any fixed-size column (nulls last, ties by row number) and cut with `offset` and `limit`, and reports the total number of matches. The buffer of unwritten rows gets an in-memory index of the same format, rebuilt when the buffer has grown.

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
- The store read lock is taken once per row. An optional `json` feature (using `serde`) converts rows to JSON for the server.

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
- **Append-only files, manifest as commit point.** `commit()` writes, in order: the new words as blocks appended to `heap.bin` (each block `[u32 compressed length][u32 raw length][u32 word count][u64 xxh3 checksum][zstd bytes]`, after the 8-byte magic `LSQHEAP1`), then one new segment file per dataframe with buffered rows, then atomically replaces the manifest (write `manifest.tmp`, sync, rename) with the new committed lengths. Every file is synced before the manifest is replaced. On a writable open, anything past the committed `heap.bin` length, segment files the manifest does not list, and `manifest.tmp` are removed. Sealed segments never change. **Rows are only durable after a commit**; rows buffered in memory when the process ends are lost, so callers commit regularly (`commit_if_full`). Automatic commits by byte count (`auto_commit_bytes`) are not implemented. *(v2, section 14: in `Mapped` mode the pending rows live in memory-mapped files, survive a process crash and are visible to readers; `commit_if_due` commits by rows, bytes or age.)*
- **Integrity:** every block has an xxh3-64 checksum, verified when read; a mismatch is `Corrupt`. A reader rejects a manifest with a newer format version (`UnsupportedVersion`).
- **Reuse within a period:** a folder is reopened for appending during its period, so restarts keep sharing one heap and dictionary (Q80). On rotation the caller seals the folder (writes `words.idx` and the final indexes, drops the dictionary) and starts the next one. If the dictionary fills first (`DictionaryFull`), the caller also starts the next folder.
- **Access:** a writable open takes an exclusive advisory lock on the folder's `lock` file (`fs4`), so only one process writes. **Readers take no lock** (`Store::open_read_only`): committed segments are immutable, `heap.bin` is only ever appended to and read up to the committed length, and the manifest is replaced atomically, so a reader sees a consistent snapshot of the last commit even while a writer is running (this deviates from Q71, which would have blocked the web server's reads while the daily folder is being written). A reader sees new data by reopening. Read-only opens read lazily: only the manifest, `heap.bin` and each segment's footer index are read at open.
- **Open segment files are bounded** (decision 100): every `Store` has one pool of open segment files, 64 by default (`Store::max_open_segments`, `set_max_open_segments`, `open_segment_files`). A segment reader keeps its path and the file's identity (length; device and inode on Unix) instead of an open file. A block read takes the reader's handle from the pool (or opens the file again and adds it, closing the least recently used one), releases the pool lock, and only then locks the file to read. The pool lock is a leaf lock: no other lock is taken while it is held, and it is never taken while a file or cache lock is held. A handle evicted during a read is closed when that read ends. A reopened file that is gone fails with the open error (`Error::Io`, not found); one whose identity changed fails with `Error::Io` as well. Dropping a reader (or the store) closes its file. Decoded-block caches are per reader and unaffected.
- **Rows are immutable**: no updates or deletes.
- **Creating a store:** `Store::create(path, options)`, `Store::open(path, options)` (writable), `Store::open_read_only(path, options)`, with a `StoreOptions` struct (tokenizer thresholds, dictionary limit, zstd level, segment rows, block rows, row-heap and heap block sizes, dedup cap). `Store::create_frame(name, schema)` adds a dataframe (identified by its unique name, Q68), `commit()`, `commit_if_full()`, and `seal()` (commit and close for writing). A sealed store opens read-only only. An in-memory store is just a `DataFrame` over a `WordStore`.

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
| 23 | Locking? | One `RwLock` around heap + dictionary together. |
| 24 | Heap full / dictionary type? | `HeapFull` error; `HashMap<u64, Token>`. |
| 25 | Hydration API? | Row iterator of typed values plus a `write_string` helper decoding into `BytesMut`. |
| 26 | Insert API? | Slice of dynamic values, encoded through a reused scratch `BytesMut`. |
| 27 | Store handle? | `Arc<Store>` holding `RwLock<{heap, dictionary}>`. |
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
| 49 | Writers? | One writer per folder: a single store-wide mutex serializes `push_row`, `create_frame` and `commit` (supersedes the earlier per-dataframe locking). |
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
| 63 | Case-insensitive search? | Per-column schema flag; full Unicode case folding via the `caseless` crate. |
| 64 | Throughput vs write lock? | Simple single-`RwLock`; insert throughput is not a goal. |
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
| 95 | Search semantics? | Words are heap words or single characters from the symbol streams; inline runs are not words (use equality); index and scan paths give identical results. |
| 96 | Index compression? | Compressed index files by default (`compress_indexes`); plain mmap-able files remain an option. |
| 97 | Indexing optional? | Yes: `StoreOptions::indexing`; `Store::build_indexes` builds missing indexes later from the stored segments and heap. |
| 98 | Date/time parsing details? | ISO-8601/RFC-3339, RFC-2822, CLF and strftime; UTC when no offset; errors for finer-than-unit precision, leap seconds, offsets with seconds and out-of-range values; text accepted on insert and in filters. |
| 99 | Tuned defaults? | Row-heap block 1 MiB (was 64 KiB: -10% total size, random row read about 0.85 ms instead of 0.36 ms); everything else kept (zstd 19, 4,096-row column blocks, 100,000-row segments, inline-run thresholds). A trained zstd dictionary was tried and rejected (see 13). Decoded-block cache is bounded by bytes (`cache_bytes`, 32 MiB per segment). |
| 100 | Open segment files? | At most 64 per store by default, least recently used closed first and reopened on demand (0.1.2). Set with `Store::set_max_open_segments` rather than a `StoreOptions` field, because adding a field to a struct with only public fields breaks struct literals that list every field (not allowed in a 0.1.x patch). |
| 101 | v2 durability? | Pending rows survive a process crash only: no `msync`/`fsync` on the pending buffer (page cache outlives the process). Power loss can drop pending rows; commits stay fully synced. |
| 102 | v2 log format? | No separate write-ahead log: the pending buffer itself lives in memory-mapped, append-only files (cells row-major, row heap, words mirror), so recovery is mapping the files, not replaying a log. |
| 103 | v2 commit triggers? | Rows (`segment_rows`), pending bytes and age of the oldest pending row, checked by the caller with `Store::commit_if_due` (no background thread). |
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
| 122 | Writer lock? | Since 0.2.2, POSIX record locks on Unix (`fcntl(F_SETLK)` on the whole `lock` file, through `rustix`) and `LockFileEx`/`UnlockFile` elsewhere (`fs4`), in `src/lock.rs`. A `flock` lock (0.1 to 0.2.1) is shared with every child process forked while it is held, until the child executes: a store dropped and reopened while another thread spawned a child failed with `Error::Locked` (781 of 1,000 reopens in the regression test), and a long-lived child forked without exec kept the lock after its parent crashed. 0.2.1 unlocked explicitly on drop; POSIX locks belong to the process, so a child never holds one, and they go when the process ends. Their two traps are handled by a process-wide table keyed by device and inode: a second lock of the same file in the process is refused with `Locked` before any handle is opened (POSIX locks of one process never conflict), and the table keeps the only handle the crate opens on a locked file (closing any handle releases every lock of the process on the file); the content of a lock file is read and written through that handle. No retry on `Locked`: it would only delay a real second writer. `flock` and POSIX locks do not see each other on Linux, so a 0.2.0/0.2.1 writer and a 0.2.2 writer can both open a folder: stop older writers before upgrading (CHANGELOG). Readers take no lock. |
| 123 | CI? | None: the project is built and tested locally only (AGENTS.md). Windows behaviour is covered by tests run there by hand. |
| 124 | A `Frame` that outlives its `Store`? | Frames hold only a weak reference to the store, so dropping the store released the writer lock while the frame could still push into the mapped files: a second writer then wrote the same files (a row was overwritten in the probe). Since 0.2.2 dropping the store clears the writable flag under the write mutex before the lock is released, and `push_row` checks it again under the mutex: such a frame gets `Error::ReadOnly`. |
| 125 | A copy of a store in a shared `pending_dir`? | The store id is in the manifest, so a copy (`cp -r`, a restored backup) has the same id and the same pending file names: it took the original's pending rows as its own, and both wrote the same files (and the copy's cleanup deleted the original's). Since 0.2.2 a writer holds `p-<store id>.lock` in a shared `pending_dir` (14.18). It is a copy if another process holds that lock, or if the lock file names another folder that still holds a store with that id; a copy gets no pending rows (`pending_files_missing`) and a new id at once (a switch commit). A store moved to another path takes its pending files over. The in-folder default needs no such lock: a copy has its own files. |
| 126 | Commit and inserts? | Since 0.2.2 a commit has two steps (14.17). The freeze, under the write mutex, takes the pending buffers over and starts the next epoch; then the words, the segments and the manifest are written without it, so `push_row` and reads go on. 0.2.1 held the write mutex for the whole commit: a push waited 4.9 s behind a 100,000-row commit; now 1.8 million rows are pushed during one, and the slowest push (40 to 80 ms) is no slower than without a commit (chunk growth and page faults). Everything that can fail comes before the manifest rename (the new segments are opened, the seal's `words.idx` is written and opened), so the switch-over after it cannot fail; a failed second step leaves the frozen rows readable and the next commit (or `create_frame`, or a writable open) finishes it first. A seal and a commit that changes the pending mode, directory or store id run whole under the write mutex and are undone if they fail. |
| 127 | Two `Store::create` on one folder? | The check for an existing manifest is repeated after the writer lock is taken: a create that finished between the first check and the lock would otherwise have its `heap.bin` truncated. |
| 128 | A reader and an outdated manifest? | A reader that read a manifest just before a commit can find its pending files deleted. 0.2.1 then followed nothing until reopened. Since 0.2.2 `open_read_only` and a reload read the manifest again and start over while it names another epoch (up to 64 times), and a reader without pending files also checks the manifest at each query. A reload does everything that can fail before it changes anything. |
| 129 | Writer lock after a seal? | Released by the seal, not at the drop: a sealed store takes no more writes, and `Store::build_indexes` (documented to run on a sealed store) failed with `Locked` while the sealing store was alive. |
| 130 | Word store during the second commit step? | Pushes take the word store for writing. The new words are copied out under a read lock and compressed without it; the index build takes the read lock for one row-heap entry at a time (`WordSource`); the words it needs are older than the frozen rows and never change. Holding it for the whole build stalled pushes for 3 s. The library starts no thread: run `commit_if_due` on a thread of its own to keep inserts going during a commit (AGENTS.md); `commit_if_due` returns `None` while a commit runs on another thread. |
| 131 | Poisoned locks? | A panic while a lock is held (a bug, running out of memory) can leave the state behind it half-changed. Calls that return a `Result` fail with `Error::Corrupt("a call panicked while it held a lock of this store; open the store again")` instead of panicking in turn (`src/sync.rs`). Calls without a `Result` (counters such as `len`), caches, and switch-overs made of whole assignments take the guard anyway. |
| 132 | Network file systems? | Not supported: a store and its `pending_dir` must be on a local file system (or tmpfs). Locks may not reach other hosts, and mapped files are not coherent between hosts. |
| 133 | 0.2.2? | A patch release dated 2026-11-27 with decisions 122 and 124 to 132. Formats unchanged: the epoch header uses a slot that was zero before (`NEXT`, 14.17). |
| 134 | v3 (planned): what does `working_memory` bound? | The memory a store keeps to read committed data again faster: decoded segment blocks, row-heap blocks, word heap blocks, index pages, the writer's hot word cache, readers' pending indexes. One budget per open store, default 16 MiB, configurable; a budget larger than the data evicts nothing. Not counted: memory-mapped files (the OS page cache reclaims them), pending data and its write-side structures (bounded by the commit policy), small fixed directories, and what running calls hold (15.3). |
| 135 | v3 (planned): paging the word heap? | A block cache: a directory of `heap.bin` records (20 bytes per block, read at open without decompressing) maps an ordinal to its block, loaded through the store cache. New folders write 64 KiB heap blocks instead of 1 MiB, so a cached word costs a small block (15.5). |
| 136 | v3 (planned): word to ordinal without a dictionary in RAM? | `words.hix`: immutable sorted runs of `(xxh3-128 key, ordinal)` with a Bloom filter, one run per commit, merged in tiers, listed in the manifest and memory-mapped. Keys are compared without reading the word text (collision probability about 2^-65 at 2^32 words); a text check would load a heap block per lookup on the push path (15.6). For review. |
| 137 | v3 (planned): the writer's dictionary? | Paged too: pending words in RAM, then a hot word cache in the budget, then `words.hix`. `dictionary_bytes` and `Error::DictionaryFull` go; a folder holds up to 2^32 words (15.7). |
| 138 | v3 (planned): index files? | A paged index format: directory and posting lists in independently compressed pages of about 64 KiB with a small page table read at open, loaded through the cache. Older compressed index files are read whole as one cache entry (15.9). |
| 139 | v3 (planned): release? | 0.3.0, breaking: `StoreOptions::working_memory` added; `cache_bytes`, `dictionary_bytes`, `Error::DictionaryFull` and `Store::words()` removed; `heap_block_bytes` defaults to 64 KiB. Format 3 (the manifest lists the `words.hix` runs); format 1 and 2 folders are read and upgraded at the first writable open (15.10, 15.11). Planned only: awaiting review before any code. |
| 140 | Repository set-up for agents (2026-11-30)? | 51 skill pages from the gatotkaca skills academy in `skills/` (`skills/SELECTION.md`): no async or macro pages, since there is no async code and only one small macro; security pages because folders read from disk may be corrupt; characterization tests ahead of version 3. Contributor rules are in `CLAUDE.md`, so that the published `AGENTS.md` stays the guide for users of the crate. A `just verify` gate (clippy with `-D warnings`, both feature sets), a format-on-edit hook, `.editorconfig` and a pinned toolchain (1.100.0). No `docs/QA.md`: this table stays the one decision log. |
| (note) | Folder = period | A folder covers a day or other period and is shared by all its dataframes; on rotation the dictionary is dropped, the heap and indexes stay. |

## 9. Open Questions
- Entropy thresholds: settled in milestone 6 (the sizes are insensitive to them, see 13).
- Index files are about 3% of raw when compressed, 7.8% when plain; the whole corpus with every index flag set is 28.2% of raw (see 13). Consider flagging fewer columns only if a future corpus misses the 30% target.
- Row-heap block size trades size against random-read latency (1 MiB default; 4 MiB is 6% smaller but 2.2 times slower per random row); a deployment that cares more about one or the other can change `StoreOptions::row_heap_block_bytes`.
- MSRV: `caseless` does not declare a minimum Rust version; `rust-version = "1.85"` is not yet verified against it.

## 10. Crate Layout and Dependencies
Library crate (`lib.rs`) with modules: `splitter`, `tokenizer`, `heap`, `dictionary`, `dataframe`, `segment`, `datetime`, `store`. The server and web app are separate projects (Q85). The stub `main.rs` is not part of the library.

| Crate | Use |
|-------|-----|
| `xxhash-rust` (feature `xxh3`) | xxh3-64 hashing and checksums |
| `chrono` | date/time parsing and formatting (6.2.2) |
| `bytes` (`BytesMut`) | scratch and in-memory buffers |
| `memmap2` (feature `mmap`, on by default) | memory-mapped reads of the index files and `words.idx` (Windows, Linux, macOS); compressed blocks use plain file reads (Q93). v2 adds the shared, writable maps of the pending buffer (14.3). All `unsafe` is confined to the `filebytes` and `mapped` modules; the rest of the crate has `#![deny(unsafe_code)]` |
| `fs4` | file locks on Windows (`LockFileEx`, decision 122) and the space of mapped chunk files (`allocate`) |
| `rustix` (Unix) | POSIX record locks (`fcntl(F_SETLK)`) for the writer lock, without `unsafe` (decision 122) |
| `caseless` | full Unicode case folding |
| `zstd` | block compression |
| `base64` | exact base64 detection and round-trip (4.2) |
| `serde` / `serde_json` (optional `json` feature) | JSON output for the separate server project |
| dev: `serde_json`, `proptest`, `criterion`, `tempfile` | tests, the corpus harness in `examples/`, benchmarks (Q92) |

`adaptif-gatotkaca-eventfd` is an eventfd crate, not a memory-mapping crate, so it is not used.

**MSRV.** The highest minimum Rust version among the original dependencies is 1.82 (the Windows crates pulled in by `chrono`); the project uses edition 2024, which requires 1.85, so `rust-version = "1.85"` is pinned. Re-check when dependencies change.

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
- **Version 3 planned (section 15):** a working-memory budget per store and paged words. Written for review; no code yet.

## 14. Version 2: Mapped Pending Buffer and Live Readers
Status: **implemented in 0.2.0** (breaking, see 14.12). Decisions 101-109 were taken before the implementation, 110-123 during it; where the text below differs from the first plan, it describes what was built.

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
- **Per-frame slots** (`f<id>.ctr`): the cells region (`len`, `chunks`), the row-heap region (`len`, `chunks`), and `first_push_unix_ms` (0 when the frame has no pending row).

**Publishing a row** (the writer, under the write mutex, after every byte of the row is written):
1. Words: `chunks`, `len`.
2. Row heap: `chunks`, `len`.
3. Cells: `chunks`, `len`. This store is **the commit point of the row**.

Each store is a release store. A reader loads the cells `len` first (acquire), then the others (acquire). Because they were stored earlier, the row heap and words it sees are at least as long as the rows need. Within one region, `chunks` is stored before `len` for the same reason.

**Atomic `push_row`:** a failed row publishes nothing.
- The writer moves its cursors back to the published lengths and deletes any chunk it created for that row. Those chunks were never counted, so no reader has mapped them.
- The words are rolled back with the existing `WordStore` checkpoint (5.2).

Counters are native-endian (the files are local to one machine); the byte-order mark rejects files from a host with the other byte order.

### 14.5 The writer
`FrameState::active` becomes `pending: Arc<Pending>`, whose buffer has two variants:
- `Memory`: v1's `DataFrame<MemHeap>`.
- `Mapped`: `pending::MappedFrame`.

The validation and tokenizing of a row is the crate-internal `RowEncoder`, shared by `DataFrame` and `MappedFrame`. Each buffer stores the prepared cells itself, with the same whole-string dedup and row-heap block rules (decision 112), so a commit writes the same segment from either. The public in-memory `DataFrame` keeps its API.
- **Lock order of a push:** write mutex, frame lock (read), the `MappedFrame` writer mutex, then the word store (write), held until the row is published so that a rollback of new words cannot race with a query that just resolved them.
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

### 14.8 Recovery
A writable `Store::open` with a mapped buffer:
1. Read the manifest. If the header of the epoch it names (`E`) is missing, start an empty `E`. With a tmpfs `pending_dir`, this is what happens after a reboot. `Store::recovery()` reports it (`RecoveryReport { pending_rows, pending_files_missing }`).
2. Map the regions. Delete chunk files beyond each region's published chunk count and any `.tmp` files (an interrupted row). The cursors start at the published lengths.
3. **Rebuild the RAM state:**
   - Load the words from `heap.bin` (committed) plus the words region. This restores the heap, the dictionary and the ordinals exactly.
   - Collect the distinct row-heap offsets of all string and blob cells, in ascending order. Entries are appended back to back and every published entry belongs to a published row, so these offsets are exactly the entry starts, and entry `i` ends where entry `i+1` starts.
   - From that list, rebuild `block_starts` with the push rule, and the dedup map by hashing each entry (up to the cap, 6.4).
4. Finish an interrupted commit: any older epoch of this store id still present in `pending_dir` (the crash came after the manifest rename) gets `superseded_by` set, so its readers move on, and its files are deleted (retried later on Windows).
5. Continue appending to `E`. There is no recovery commit, so a restart does not create a small segment.
5a. Since 0.2.2: if the header of `E` names a `next` epoch (a crash between the two steps of a commit, 14.17), both are opened (the frozen rows of `E`, then the rows of `E+1`) and the commit of `E` is finished at open. If that fails, its rows stay readable and the next commit finishes it.
6. Opening with `PendingMode::Memory`, or with a different `pending_dir`, while `E` has pending rows commits them first (one small segment), then switches.

**Crash matrix:**
| Crash during | State after reopen |
|---|---|
| `push_row`, before the cells `len` store | The row is absent. Uncounted chunks and `.tmp` files are deleted. Bytes past the published lengths are ignored and overwritten later. |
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

A failure before step 3 deletes the new segment files and keeps the frozen rows readable; the next commit, `create_frame` or writable open finishes the commit first. A seal, and a commit that changes the pending mode, directory or store id (where readers could not follow through `next`), run both steps under the write mutex and are undone if they fail. `commit_if_due` returns `None` while another thread commits. In memory mode the same two steps run without epochs.

### 14.18 A shared pending directory (0.2.2)
With a `pending_dir` outside the folder, the pending files of many stores share a directory, told apart by the store id. A writer holds the lock file `p-<store id>.lock` there (a POSIX lock, decision 122), which holds the canonical path of its folder, written through the lock's handle. At a writable open:
- the lock is held by another process, or by another store of this process: this store is a copy;
- the lock file names another folder that still holds a store with this id: a copy of a store that is not running;
- otherwise the pending files are this store's (a moved store takes them over), and the lock file gets this folder's path.

A copy reports `pending_files_missing`, gets no pending rows and a new store id at once. A commit that moves to another directory or id takes the new lock first and releases (and deletes) the old one after; the seal deletes it.

## 15. Version 3: Working-Memory Budget and Paged Words (planned)
Status: design for review; nothing is implemented. Decisions 134 to 139.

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

### 15.2 Where memory goes today (0.2)
| Item | Held | Size | Loaded |
|---|---|---|---|
| Word heap (`MemHeap`) | per store | the word bytes, a length prefix and a 4-byte offset per word | at open, all of it |
| Dictionary | per store | 32 bytes per word, plus an 8-byte key | rebuilt at open by hashing every word |
| Segment block cache | per segment | up to `cache_bytes` (32 MiB) each, cleared when full | on use |
| Index file | per segment | the whole file, decompressed (the default `compress_indexes`) | at open |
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

### 15.4 The store cache
- One cache per store, shared by its segments, its word heap and its indexes. Keys are `(kind, owner, number)`: a column block `(segment, block, column)`, a row-heap block `(segment, block)`, a word block `(heap block)`, an index page `(segment, page)`, and hot words.
- Eviction uses CLOCK (second chance), an approximation of LRU, over shards selected by key hash (16 shards, each with a sixteenth of the budget), so parallel readers rarely meet on one lock. Hot words are counted per entry.
- `SegmentReader` loses its own cache and its `cache_limit` and uses the store cache instead; `cache_bytes` goes.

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
- **No text check** (decision 136, for review): two words are taken as equal when their 128-bit keys are equal. At 2^32 words the probability of any collision is about 2^-65 (birthday bound n² / 2^129). Checking the text would load a heap block for each lookup on the push path. The 0.2 dictionary (64-bit keys, a text check, salt probing) is kept only for the pending words.
- **Runs and merging:** each commit writes one run of its new words. When more than 4 runs have similar sizes (within a factor of 4), that commit merges them into one (a k-way merge of mapped files). A folder then has O(log n) runs: at most about 12, usually 2 to 5. A lookup checks the newest run first: its Bloom filter, then a binary search.
- `words.idx` (sorted by bytes, written at the seal) stays, for prefix suggestions.

### 15.7 The writer
- **Interning a word:** look in (1) the pending words (an in-RAM map of the words since the last commit), (2) the hot word cache (key to ordinal, in the budget: the frequent words), (3) the `words.hix` runs. A word found nowhere is appended as a new pending word.
- **Memory:** the pending words and their map are bounded by the commit policy (they count in `pending_bytes`); everything else is in the budget.
- **Limits:** `dictionary_bytes` and `Error::DictionaryFull` go. `HeapFull` remains only at 2^32 - 1 words (block offsets are `u64`).
- **Open:** a writable open no longer rebuilds a dictionary; `words.hix` replaces it. A format 2 folder gets its runs at its first writable open (one streaming pass over `heap.bin`, sorted in bounded chunks and merged), as part of the upgrade commit.
- **Recovery:** pending words are loaded from the epoch's words region as today (14.8). Rolling back a failed row truncates the pending words as today; only pending words can be new.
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

### 15.10 API changes (0.3.0, breaking)
- Added: `StoreOptions::working_memory: usize` (default `16 << 20`) and `Store::memory_in_use()`.
- Removed: `StoreOptions::cache_bytes` (replaced by the budget), `StoreOptions::dictionary_bytes`, `Error::DictionaryFull`, and `Store::words()`, which handed out the in-RAM word store.
- Changed: the default `heap_block_bytes` becomes 64 KiB.
- Unchanged: `Store::lookup_word` and `words_with_prefix`. The standalone in-memory types (`DataFrame`, `WordStore`, `MemHeap`, `Dictionary`, `Tokenizer`) stay for in-memory use and the tools; the store uses its own paged word store internally.

### 15.11 Formats and compatibility
- **Format 3:** the manifest lists the `words.hix` runs. `heap.bin` and the segment format do not change (the block size is already recorded per block). Index files gain the paged variant, and the old ones stay readable.
- **Format 1 and 2 folders** are read:
  - A writable open upgrades them: it builds the runs and commits.
  - A sealed folder has `words.idx`, so a reader maps query words through it: a binary search over ordinals sorted by bytes, each probe through the paged heap.
  - A reader of an unsealed format 2 folder has no word map on disk and loads the words as 0.2 did, without the budget, until a writer upgrades the folder; `Store::build_indexes` can also build the runs.
- 0.2 cannot read format 3 folders.

### 15.12 What to measure, before and after
- Open time and memory of large-vocabulary folders (synthetic, 2 million and 20 million words).
- `push_row`: 4.1 µs per row today. Target: within twice that with a warm hot cache; also the worst case, where every word is new.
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
3. `words.hix`: runs written at commit, merging, manifest format 3, readers' lookups.
4. The writer: interning through the pending words, the hot cache and the runs; the in-RAM dictionary and `DictionaryFull` removed; the upgrade of format 2 folders at a writable open.
5. Paged index files.
6. Readers following a writer, recovery, and the two-step commit with paged words.
7. Measurements (15.12), docs, 0.3.0.

### 15.15 Risks and open points for review
- 128-bit key equality without a text check (decision 136).
- The budget does not cover mapped files or pending data. Page cache use is file-backed and reclaimable, but a process's RSS can still exceed 16 MiB per store.
- `push_row` slows down on vocabulary-heavy data: a new word misses everywhere and checks the Bloom filter of every run.
- A reader of an unsealed format 2 folder loads every word until the folder is upgraded.
- The dedup map default (4,000,000 entries, about 160 MB at worst on a writer): lower it, or derive it from the budget? Either changes the bytes of new segments, never correctness.
- CLOCK against exact LRU, and the number of shards.
- Rewriting old compressed index files in the paged format (15.9).
