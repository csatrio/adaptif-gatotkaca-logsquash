# No `dyn` in the crate, and the "format 3" name

Status: built, gate run (2026-12-07). Decisions 188 and 189 are in `DESIGN.md` section 8.

## Decisions (user Q&A, 2026-12-07)

- Q1 (planned paged words and "format 3"): "newest wins, and renumber as recommended". The shipped manifest format 3 (the
  packed layout, 0.5.0) keeps its number; the planned paged-words work of `DESIGN.md` section 15 becomes format 4.
- Q2 (the `dyn` rule of `adaptif-gatotkaca-utils` 0.18.1): "yes you should not use any dyn, adopt it crate-wide, no
  problem with breaking change".

## Decided here

- `Splitter` stays a public trait. Everything that took `&dyn Splitter` is generic (`S: Splitter`). Where the choice is
  made at run time (a column's `json_escapes` flag), a new public enum `ColumnSplitter { Default, JsonEscape }`
  implements `Splitter` with a `match`, as `gk_dispatch!` would. Reason: static dispatch, no new macro, and the examples
  need the same choice.
- The one `dyn` that stays is the type of `std::error::Error::source` in `src/error.rs`: the signature belongs to the
  standard trait. The check allows a line that says so (`// dyn-allowed: <reason>`).
- Tests and test helpers that took `&dyn Fn` take `impl Fn`; a `Box<dyn Fn>` table is a table of fn pointers; the test
  hook of `lock.rs` is an enum of the three scenarios the tests use.
- The harness examples returned `Box<dyn std::error::Error>`; they share `examples/common/failure.rs` (a small enum with
  `From` impls) instead. `quickstart` and the README snippet return the crate's `Error`.
- A check, `just no-dyn` (`scripts/check_dyn.sh`), part of `just check`: fails on `dyn` in `*.rs` outside comments, and in
  `README.md` and `AGENTS.md`.
- Both are decisions 188 (format 4) and 189 (no `dyn`); 155 is retired by 189.

## What the code shows

`dyn` was in: `Splitter` parameters (`tokenizer.rs`, `splitter.rs`, `query.rs`, `dataframe.rs`, tests), a `&dyn Fn`
base64 engine table (`tokenizer.rs`), test helpers (`store.rs`, `index.rs`), a test hook (`lock.rs`), a test table
(`query.rs`), `Error::source`, and `Box<dyn Error>` in seven examples and the README.

## Design

See "Decided here". Public change: `Tokenizer::encode`, `encode_with` and `split_words` are generic in the splitter
(a caller that passed `&DefaultSplitter` compiles unchanged; one that passed a `&dyn Splitter` does not); `ColumnSplitter`
is new. Breaking, so the 0.5.0 entry in `CHANGELOG.md` (not yet published) says it.

## Phases

1. Library and tests: remove `dyn` from `src/`. Gate: `just verify`.
2. Examples, benches and README: no `dyn`; `cargo clippy --all-targets` and `cargo build --examples`.
3. `just no-dyn`, in `just check`; `CLAUDE.md`, `AGENTS.md`, `DESIGN.md` (decisions 188, 189; section 15 renumbered),
   `CHANGELOG.md`. Gate: `just verify`.

## Risks

- The generic `encode` is compiled for several splitters: more code in the hot path of a push. Measured on this machine
  before and after (`encode` in `benches/store.rs`) only if the speed is claimed; none is claimed.
- A test that held a table of `Box<dyn Fn>` may get harder to read as an enum; keep the table, change the type.

## Plan changes
