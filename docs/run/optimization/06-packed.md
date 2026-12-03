# Unit 06: a folder of five files (`StoreLayout::Packed`)

**Status:** specified, not built. Nothing here was compiled or run. **Three points wait for the user** (questions 3 to
5 of `README.md`): whether the pending files count among the "4-5 files", whether existing folders need a converter,
and the version this ships under. The text below is written for the options recommended there.

**Scope.** A second layout of a store folder, chosen when the folder is created: every segment in one file and every
index (and the word table) in another, in place of two files per dataframe per commit. It adds manifest format 3.
Out of scope: merging segments (the number of *segments* does not change, only the number of *files*), converting a
folder from one layout to the other, the pending files, the word heap.

**Decisions it rests on.**
- User, 2026-12-03: "use less file count, a mode that will produce like 4-5 files instead a bunch of them".
- User (`CLAUDE.md`, "Rules"): "Folders on disk outlive the code. A format change needs a version bump and a stated
  answer for folders written by earlier versions."
- User (decision 163, "Internal only"): **this unit is an exception to it, on the request above.**
- Mine: the layout belongs to the folder and is written in its manifest, so an open never asks for it; folders in
  the layout of today keep manifest format 2 byte for byte, so 0.2 to 0.4 still open what a new version writes
  there; a pack file is never truncated (reason in 2.4).

**Depends on:** unit 05 (`IndexSlot`, `StoreCache`; this unit gives the index a second kind of source). **Owns:**
`StoreLayout`, the manifest format, `PackFile`, `PackWriter`, the packed branches of commit, open, reload and
`build_indexes` in `src/store.rs`; `SegmentReader::open_at` in `src/segment.rs`; `FileBytes::open_range` in
`src/filebytes.rs`; `SegmentIndex::open_range`, `WordTable::open_range` in `src/index.rs`.

**Facts** (commit `718df0a`):
- A folder holds `manifest`, `lock`, `heap.bin`, after a seal `words.idx`, and per dataframe and commit
  `f<id>-<n>.seg` and, with indexing, `f<id>-<n>.idx` (`Shared::write_commit`, `write_segment_files`). A day of
  commits every 100,000 rows in two dataframes is hundreds of files. With `PendingMode::Mapped` and no `pending_dir`
  the folder also holds the files of the live epoch (`pending.rs`: a header, the words region, and per dataframe
  a counter file and the chunk files of two regions) until the seal.
- `Manifest::decode` refuses `version > FORMAT_VERSION` with `Error::UnsupportedVersion`; `FORMAT_VERSION` is 2.
  `Manifest::encode_with_version` already writes format 1 or 2.
- `heap.bin` is the model for an append-only file with a committed length: `StoreFs::append_heap` writes after the
  committed length and syncs, the manifest that names the new length is the commit point, and a reader never reads
  past the length its manifest names.
- A segment's blocks are addressed by offsets from the start of its file (`BlockRef::offset`, the footer's index
  offset); `SegmentReader::open` finds the footer from the file length.
- `SegmentReader::handle` reopens a file the pool closed and compares `FileStat` (length and, on Unix, device and
  inode) with the one of the first open.
- `SegmentReader::drop` closes the file of its `ReaderSlot`; `FilePool` counts a file per slot.
- `FileBytes::open` maps a whole file; its `SAFETY` comment rests on "nothing in this crate truncates a file that is
  mapped".
- `memmap2` 0.9.12, `src/unix.rs`, `MmapInner::new`: an offset that is not a multiple of the page size is handled
  there (the map starts at the page before and the slice at the offset).
- **Unverified:** Windows. Whether a file can be appended to and overwritten above a range that another process has
  mapped is not checked; the design maps a range of a pack file only for uncompressed indexes
  (`compress_indexes: false`) and for the word table of a sealed folder. Windows is type-checked only (decision 123).

## 1. Interfaces and data

### 1.1 Public

```rust
/// How a store folder keeps its committed data. Chosen by `Store::create`; an existing folder keeps its layout, and
/// the opens read it from the manifest and ignore this option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreLayout {
    /// One segment file and one index file per dataframe and commit, and `words.idx` (0.1 to 0.4). The default.
    #[default]
    Files,
    /// All segments in `segments.bin`, all indexes and the word table in `indexes.bin`: with `manifest`, `lock` and
    /// `heap.bin`, five files however many commits there were. Needs this version or a later one to open.
    Packed,
}

pub struct StoreOptions {
    // ...
    /// The layout of a folder made by `Store::create` (default [`StoreLayout::Files`]).
    pub layout: StoreLayout,
}

impl<F: FsBase> Store<F> {
    /// The layout of this folder.
    pub fn layout(&self) -> StoreLayout;
}
// the same on `AsyncStore`
```

### 1.2 Files of a packed folder

| File | Content | Written |
|---|---|---|
| `manifest` | format 3 (1.3) | replaced atomically at every commit, as today |
| `lock` | as today | as today |
| `heap.bin` | as today | appended at a commit, as today |
| `segments.bin` | `"LSQPACK1"`, then the segments, each the exact bytes of a `.seg` file of today | appended at a commit |
| `indexes.bin` | `"LSQPACK1"`, then the index files, each the exact bytes of an `.idx` file of today (plain or compressed), and after a seal the exact bytes of `words.idx` | appended at a commit, a seal, a `build_indexes` |

Both pack files are created by `Store::create` with their 8 bytes of magic and synced before the first manifest. A
part of a pack file starts at any offset at or above 8; parts are not aligned and not separated. Only the manifest
says where a part is.

### 1.3 Manifest format 3

Written **only** for a packed folder. A `Files` folder is written as format 2, unchanged.

| Field | Encoding | Valid | Rejected as |
|---|---|---|---|
| magic | 8 bytes `LSQMANI1` | exact | `Corrupt("manifest magic")` |
| version | `u32` LE | 1, 2 or 3 | larger: `UnsupportedVersion` |
| splitter | `u8` | `SPLITTER_VERSION` | `UnsupportedVersion` |
| sealed | `u8` | 0 or non-zero, as today | - |
| **layout** (format 3 only) | `u8` | 0 (`Files`) or 1 (`Packed`) | other: `Corrupt("manifest layout")` |
| heap bytes, heap words | `u64`, `u32` | as today | as today |
| frames | varint count, then per frame: name, schema, `u32` next segment, varint count of segments | as today | as today |
| per segment | `str` file, `u64` rows; **if packed:** `u64` segment offset, `u64` segment length, `u64` index offset, `u64` index length | see below | `Corrupt("manifest pack range")` |
| epoch, store id, mapped, pending dir | as format 2 | as today | as today |
| **if packed:** | `u64` segments bytes, `u64` indexes bytes, `u64` table offset, `u64` table length | see below | `Corrupt("manifest pack range")` |
| checksum | `u64` xxh3 of everything before | equal | `Corrupt("manifest checksum")` |

Valid ranges of a packed manifest, checked in `Manifest::decode` with checked additions:
- segments bytes and indexes bytes are at least 8;
- for every segment: `8 <= segment offset`, `segment length > 0`, `segment offset + segment length <= segments bytes`;
- an index length of 0 means "no index" and its offset must be 0; otherwise `8 <= index offset` and
  `index offset + index length <= indexes bytes`;
- the table: length 0 with offset 0 means "no word table"; otherwise as an index.
Ranges are not checked for overlap: a part is read-only and carries its own checksums.

The `file` of a packed segment keeps today's name (`f<id>-<n>.seg`) as a label for messages; no file has that name.

### 1.4 Internal types

```rust
// src/store.rs
const FORMAT_VERSION: u32 = 3;            // the newest format this code reads
const PACK_MAGIC: &[u8; 8] = b"LSQPACK1";
const SEGMENTS_FILE: &str = "segments.bin";
const INDEXES_FILE: &str = "indexes.bin";

/// A part of a pack file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part { offset: u64, len: u64 }

/// Where a packed segment and its index are; `index.len == 0`: no index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackPlace { segment: Part, index: Part }

struct SegmentMeta { file: String, rows: u64, place: Option<PackPlace> }   // `Some` exactly in a packed folder

/// The committed lengths of the pack files and the word table of a sealed folder (`len == 0`: none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackMeta { segments_bytes: u64, indexes_bytes: u64, table: Part }

struct Manifest { /* ... */ pack: Option<PackMeta> }      // `Some` exactly in a packed folder
struct Committed { /* ... */ pack: Option<PackMeta> }
struct Segment<F: FsBase> { /* ... */ place: Option<PackPlace> }

/// Where an index is read from.
enum IndexSource { File(PathBuf), Pack { path: PathBuf, part: Part } }
// `IndexSlot::OnDemand(PathBuf)` of unit 05 becomes `IndexSlot::OnDemand(IndexSource)`.

/// `segments.bin` of a packed store as the segment readers share it: one place in the file pool, one open file.
struct PackFile<F: FsBase> {
    path: PathBuf,
    /// Device and inode of the file at the first open (`(0, 0)` where the platform has none).
    id: (u64, u64),
    slot: Arc<ReaderSlot<F>>,
    pool: Arc<FilePool<F>>,
}
// Drop: `self.pool.close(&self.slot)`. `Shared` gains `pack: Option<Arc<PackFile<F>>>`.

/// Appends parts to a pack file during one commit. Made and dropped inside `finish_steps`; nothing is shared.
struct PackWriter<F: FsBase> { file: F::File, end: u64 }
```

```rust
// src/segment.rs
pub(crate) struct SegmentReader<F: FsBase> {
    // ... as after unit 05, and:
    /// Where the segment starts in its file (0 for a file of its own) and how long it is.
    base: u64,
    len: u64,
    /// Whether the reader's place in the pool is its own (a file of its own) or the store's (a pack file).
    owns_slot: bool,
}
```

`ReaderSlot` becomes `pub(crate)` (the store holds one in `PackFile`); `FilePool::register` too.

Lifecycle of a part of a pack file:

| State | Means | Entered by | Left by |
|---|---|---|---|
| written | bytes at or above the committed length of the file | `PackWriter::append` | the manifest that names it (committed), or the next commit writing over it (lost) |
| committed | a manifest names its range | the atomic rename of that manifest | never: a committed part is never written again and never removed |
| stale | bytes above the committed length that no manifest names, left by a commit that failed | a failure between the append and the manifest | overwritten by a later commit, or never |

## 2. Behaviour

### 2.1 Create and open

- `Store::create_in` with `options.layout == Packed`: after `heap.bin`, create `segments.bin` and `indexes.bin`
  (`OpenMode::Create`, write `PACK_MAGIC`, `sync_all`), then write the manifest with
  `pack: Some(PackMeta { segments_bytes: 8, indexes_bytes: 8, table: Part { offset: 0, len: 0 } })`. With `Files`
  nothing changes.
- `Store::open_from`, when `manifest.pack` is `Some`:
  - O1. `stat` both pack files; a missing one is `Error::Io` (not found); one shorter than its committed length is
    `Error::Corrupt("pack file is shorter than the manifest says")`; read the first 8 bytes of each, anything but
    `PACK_MAGIC` is `Error::Corrupt("pack file magic")`.
  - O2. Make the `PackFile` (`pool.register()`, the `id` from the `stat` of O1).
  - O3. Open every segment with `open_segment`, which for a `Some(place)` calls `SegmentReader::open_at` (2.2) and
    builds the `IndexSlot` from `place.index`: length 0 gives `IndexSlot::None`; otherwise `Held` (loaded now with
    `SegmentIndex::open_range`) or `OnDemand(IndexSource::Pack { .. })`, by `options.cache.indexes`.
  - O4. A sealed folder with `table.len > 0`: `WordTable::open_range(indexes path, table)`.
  - O5. The clean-up of a writable open (stray `.seg` and `.idx` files, `manifest.tmp`) runs as today; a packed
    folder names no such file, so any found is removed. **The pack files are not truncated** (2.4).
- `options.layout` is not looked at by any open. `Store::layout()` is `Packed` when `committed.pack` is `Some`.

### 2.2 Reading a packed segment

`SegmentReader::open_at(fs, pack: &PackFile<F>, part: Part, columns, cache)` (under `io_impl!`, beside `open`):

```text
A1. handle = the pack's open file (A5)
A2. if part.len < MAGIC.len() + FOOTER_LEN: Corrupt("segment file is too short")
A3. read MAGIC at part.offset; the footer at part.offset + part.len - FOOTER_LEN; the footer's index offset and
    length must satisfy  offset + comp_len == part.len - FOOTER_LEN  (today's test with `len` = part.len);
    read the index at part.offset + offset: checks and errors as `open`
A4. Self { base: part.offset, len: part.len, slot: pack.slot.clone(), owns_slot: false, path: pack.path.clone(),
           file_id: FileStat { len: 0, id: pack.id }, .. }
```

- `read_block` reads at `self.base + block.offset`. Before the read it checks
  `block.offset + block.comp_len <= self.len - FOOTER_LEN` (checked addition), else
  `Error::Corrupt("block is outside its segment")`: a damaged segment index must not make a reader of a packed
  segment read its neighbour. (For a file of its own the read past the end already fails; the check is made for
  both.)
- A5, `handle` when `!owns_slot`: `pool.get(&slot)`, else open the path, `stat` it, and require
  `stat.id == file_id.id` and `stat.len >= base + len`; otherwise
  `Error::Io("segment file was replaced while the store was open")`, as today. The length is not compared for
  equality: the file grows.
- `Drop`: `if self.owns_slot { self.pool.close(&self.slot) }` (after `cache.empty` of unit 05).
- `FileBytes::open_range(path, offset, len)`: with `mmap`, map exactly that range
  (`MmapOptions::new().offset(offset).len(len)`), after checking that the file is at least `offset + len` long
  (else `io::ErrorKind::UnexpectedEof`); `len == 0` gives `Owned(Vec::new())`. Without `mmap`: open, seek, read
  exactly `len` bytes. `SegmentIndex::open_range` and `WordTable::open_range` are `open` over those bytes.

### 2.3 A commit in a packed folder

`Shared::finish_steps`, when `committed.pack` is `Some(pack)` (the `Files` branch is today's code, unchanged):

```text
F1. append the new words to heap.bin                                      (as today)
F2. segs = PackWriter::open(segments.bin, pack.segments_bytes)
    idxs = PackWriter::open(indexes.bin,  pack.indexes_bytes)
F3. for each frame with committing rows, in frame order:
        (segment, index) = committing.encode_segment(..)                  (as today: the same bytes)
        s = segs.append(segment);   i = index.map(|b| idxs.append(b)) or Part { 0, 0 }
        remember (frame, rows, PackPlace { segment: s, index: i })
F4. a seal: table = idxs.append(WordTable::encode(words))
F5. segs.sync();  idxs.sync()
F6. open what F3 wrote (SegmentReader::open_at, the IndexSlot) and, for a seal, the table (WordTable::open_range)
F7. write the manifest with the new places and PackMeta { segs.end, idxs.end, table }     -- the commit point
F8. switch the cells over                                                 (as today; Committed carries the new PackMeta)
```

`PackWriter::open(path, at)`: fail with `Error::Io` (not found) if the file is missing (as `append_heap`: `Write`
would create it); open with `OpenMode::Write`; `stat().len < at` is
`Error::Corrupt("pack file is shorter than the manifest says")`; `end = at`. `append(bytes)`: `write_all_at(end,
bytes)`, return `Part { offset: old end, len }`, advance `end`. `sync`: `sync_all`. It never calls `set_len`.

- One `sync_all` per pack file per commit, in place of a create, a sync and (for indexes) a rename per segment.
- A failure in F1 to F7 changes nothing in memory, as today. `remove_segment_files` is not called in a packed folder:
  there is nothing to remove. What F3 and F4 wrote is stale (1.4) and the next commit starts at the same committed
  length and writes over it.
- Peak memory is today's: one segment and its index at a time.
- `Shared::manifest_now` (used by `create_frame`) copies `place` from each `Segment` and `pack` from `Committed`.
- `reload_from` (a reader following a writer): new segments come with their places; `open_segment` reads them from the
  pack. The reader has `segments.bin` open already; a positional read beyond the length the file had when it was
  opened is an ordinary read.
- `Store::build_indexes_in` on a packed folder: for every segment with `index.len == 0` in a frame that has an index
  flag, build the index as today and `append` it to `indexes.bin` from `pack.indexes_bytes`; a sealed folder with
  `table.len == 0` gets its table appended; `sync`; then **write the manifest** with the new places and length
  (it holds the writer lock). `IndexReport` is unchanged. Without anything to add it writes nothing.
- `Store::disk_bytes` counts `segments.bin` and `indexes.bin` too (their file lengths, stale tail included).
- `Store::verify` needs no change: it goes through the readers, `Segment::index` and the word table.

### 2.4 Why a pack file is never truncated

`heap.bin` is cut back to its committed length at a writable open and before an append. A pack file is not, because
a reader may have a range of `indexes.bin` mapped (an uncompressed index, the word table): cutting a file under a map
is what the `SAFETY` rule of `filebytes.rs` forbids, and on Windows a truncation of a file with a mapped section is
refused even above the mapped range (**unverified**, see Facts). Stale bytes cost disk space only, at most the
largest commit that ever failed, and nothing reads them: every read is bounded by a range the manifest names.

The `SAFETY` comment of `FileBytes` becomes, for both functions: "the mapped bytes are never written again: a file
mapped whole is immutable once written or only replaced by renaming a new file over it; of a pack file only a range
below a committed length is mapped, and the crate writes a pack file only at or above its committed length and never
truncates it. A file that is modified from outside while it is mapped is a violation of the store's contract."

## 3. Invariants and failure analysis

- **I1.** A committed part is never written again. `PackWriter` starts at the committed length of the manifest that
  the holder of the commit gate (or of the writer lock, for `build_indexes`) has, and only moves up.
- **I2.** No read goes outside the part it belongs to (`open_at` A2, A3; the check in `read_block`;
  `open_range`'s length check).
- **I3.** A folder written in the `Files` layout is byte for byte what 0.4.0 writes, manifest included.
- **I4.** The bytes of a part are the bytes the `Files` layout would have put into the file of that segment or
  index. Guarded by a test that writes the same rows in both layouts.

The one place where correctness rests on the author: the map in `FileBytes::open_range`. Its comment is the text of
2.4. `just unsafe-modules` already allows `filebytes.rs`.

Crash and fault matrix (the writer stops after the step named; "reader" is a read-only store in another process):

| Stops after | On disk | Reader | Next writable open |
|---|---|---|---|
| F1 (heap appended) | heap longer than committed | sees the old manifest | cuts `heap.bin` back, as today |
| F3 or F4, part way | stale bytes above both committed lengths, perhaps half a part | sees the old manifest; never reads above the committed lengths | finishes the commit from the pending files as today (14.8): encodes again and writes from the committed lengths, over the stale bytes |
| F5 | as above, durable | as above | as above |
| F6 fails (a part does not read back) | as above | as above | the commit fails with that error; in memory nothing changed; the rows go to the backlog (today's rule) |
| F7 before the rename | `manifest.tmp` beside the old manifest | old manifest | `manifest.tmp` removed, commit finished again |
| F7 after the rename | the new manifest | picks the commit up at its next read | nothing to do |
| power loss after F7 without the directory sync | old or new manifest, each whole | either state | either state; both name only synced bytes (F5 came before F7) |

Input matrix (a damaged or hostile folder):

| Input | Outcome |
|---|---|
| layout byte not 0 or 1 | `Corrupt("manifest layout")` |
| a range outside its committed length, an overflowing sum, a zero-length segment | `Corrupt("manifest pack range")` at decode |
| a pack file shorter than its committed length | `Corrupt("pack file is shorter than the manifest says")` at open and at the next commit |
| a pack file missing | `Error::Io` (not found) at open |
| wrong magic | `Corrupt("pack file magic")` |
| a segment index that points outside its part | `Corrupt("block is outside its segment")` at that read |
| two parts that overlap | read as they are; the checksums of blocks and indexes decide |
| a `Files` folder with a file named `segments.bin` in it | ignored: only a manifest with `pack` makes the code look at it |
| format 3 with layout 0 | read as a `Files` folder (the code never writes it) |

Race matrix (one process): the commit gate serializes everything that appends. A reload in a read-only store opens
new parts while other threads read old ones through the same handle: positional reads, no shared position.
`PackFile`'s slot is closed by the pool like any other; every reader reopens it through A5.

## 4. Integration

- `src/store.rs`: `StoreLayout`, `StoreOptions::layout` and its default; the manifest (encode, decode, the new
  fields, `FORMAT_VERSION`); `Committed::from_manifest`; `create_in`; `open_from` (O1 to O5); `open_segment`;
  `finish_steps` and `write_commit` (the packed branch as a function of its own, `write_commit_packed`, so the
  `Files` branch stays as it is); `manifest_now`; `reload_from`; `build_indexes_in`; `disk_bytes`; `Store::layout`.
  `Manifest::encode`: `self.encode_with_version(if self.pack.is_some() { 3 } else { 2 })`.
- `src/segment.rs`: `open_at`, `base`, `len`, `owns_slot`, the check in `read_block`, `handle`, `Drop`.
- `src/filebytes.rs`: `open_range` and the comment. `src/index.rs`: the two `open_range`.
- `src/store/async_store.rs`: `AsyncStore::layout`. `src/lib.rs`: export `StoreLayout`.
- **Existing users.** Nothing changes for a folder that exists: it stays in the `Files` layout and stays readable by
  0.2 to 0.4. A packed folder is refused by 0.4.0 and older with `Error::UnsupportedVersion`. There is no
  conversion between the layouts (question 4). Code that builds `StoreOptions` with every field written out needs
  `layout`.
- Documents: `README.md` ("Concepts" or "Write options": the layout and its five files; "Limits and semantics":
  format 3, who can read what, stale bytes after a failed commit); `AGENTS.md` section 4 (a row "Few files:
  `layout: StoreLayout::Packed`"), golden rule 9 (the pack files are not to be edited or truncated by hand);
  `CHANGELOG.md` "Added"; `DESIGN.md` section 7 (the second layout, format 3, the table of 1.2, 2.4), 16.12
  (formats), and the table of troubleshooting in `CLAUDE.md` ("folder layout, manifest, commits" already points to
  section 7). Decisions when built: **181** (the packed layout and format 3), **182** (never truncated).

## 5. Verification

Named figures of rule K (the `Files` layout must not get slower; the packed one is reported, not required to win):
`store/commit 20k rows with indexes (zstd 3)`, `read/open_read_only (10 segments)`, `read/hydrate one random row`,
each for the default layout before and after; and the same three with `layout: Packed` (new benchmark names with
"(packed)" appended), recorded.

Tests:

- `store::tests::format_2_is_written_unchanged` — I3: a fixed manifest value encodes to the bytes checked in as a
  constant of the test, taken from the code before this unit. Fails if a `Files` manifest ever changes.
- `store::tests::a_packed_folder_has_five_files` — after `create`, pushes into two dataframes, six commits and a
  seal with `PendingMode::Memory`: the folder holds exactly `manifest`, `lock`, `heap.bin`, `segments.bin`,
  `indexes.bin`. With `PendingMode::Mapped` and a `pending_dir` elsewhere: the same five.
- `store::tests::both_layouts_hold_the_same_bytes` — I4: the same rows committed in both layouts; every part of the
  pack files equals the file of the same segment or index in the other folder, and `words.idx` equals the table part.
- `store::tests::results_do_not_depend_on_the_layout` — the ground-truth queries, `row`, `rows`, `verify`,
  `words_with_prefix` agree between the layouts; both stores, blocking and asynchronous.
- `store::tests::a_reader_follows_a_packed_writer` — a read-only store picks up commits and a seal of a packed
  writer (new parts in a file it has open).
- `store::tests::a_failed_packed_commit_leaves_stale_bytes_that_the_next_overwrites` — a `FileSystem` that fails the
  manifest write once: the commit fails, the rows stay readable, the next commit succeeds, `verify` passes, and the
  committed lengths are those of one commit's parts. Fault injection at F3, F5 and F7 with the same file system
  (one test per step, named `..._at_the_append`, `..._at_the_sync`, `..._at_the_manifest`).
- `store::tests::a_killed_packed_writer_is_recovered` — the existing killed-writer test, run for the packed layout.
- `store::tests::a_damaged_packed_manifest_is_corrupt` — one case per row of the input matrix that is about the
  manifest (the bytes are built by hand with a right checksum); none panics.
- `store::tests::a_short_or_foreign_pack_file_is_refused` — the rows about the pack files.
- `segment::tests::a_block_outside_its_part_is_corrupt` — a `MemFs` pack of two segments whose first index names a
  block in the second.
- `store::tests::build_indexes_appends_to_a_packed_folder` — written with `indexing: false`, sealed, then
  `build_indexes`: the report counts the segments, queries use the indexes after a reopen, a second run adds nothing
  and leaves the manifest bytes as they are.
- `filebytes::tests::a_range_is_read_at_any_offset` — offsets 0, 1, 4095, 4096, 4097 and a length to the end;
  a range past the end fails; with and without the `mmap` feature (the gate runs both).
- `store::tests::an_old_version_refuses_a_packed_folder` — `Manifest::decode` of a format 3 manifest with
  `FORMAT_VERSION` treated as 2 cannot be run against old code here; instead the test asserts that the encoded
  version field of a packed manifest is 3 and of a `Files` manifest is 2, which is what 0.4.0's
  `version > FORMAT_VERSION` test reads. Opening a packed folder with the published 0.4.0 is a manual check; say
  whether it was done.

Platforms: Linux runs everything. `cargo xwin check --target x86_64-pc-windows-msvc` type-checks. The unverified
Windows fact (Facts) is marked in `docs/TODO.md` under "Platforms" with the test to run there by hand:
`store::tests::a_reader_follows_a_packed_writer` with `compress_indexes: false`.

## 6. Gates

- `just verify` (both feature sets: `open_range` has two bodies); `just miri` (the group `segment`:
  `a_block_outside_its_part_is_corrupt` runs there on a `MemFs`).
- `just unsafe-modules` stays green: the new map is in `filebytes.rs`.
- `rg -n 'set_len' src/store.rs` finds it for `heap.bin` only (`append_heap`, `open_from`): a hit near a pack file
  means 2.4 was broken.
- `cargo package --list` shows no new top-level file.
