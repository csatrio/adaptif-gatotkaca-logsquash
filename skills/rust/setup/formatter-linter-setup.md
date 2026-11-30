# Formatter and linter setup: Rust

Use when a Rust repository's `rustfmt`, clippy, toolchain pin, build caches and checks of other targets are being set
up or repaired.

Adds to `general/setup/formatter-linter-setup.md`, which carries the principle (one formatter and one configuration
in the hook, `just fmt`, `just check` and the editor; quiet output; an existing repository keeps what it has): this
page holds the Rust files, flags and traps. The values are our defaults for a new repository.

## Scope

The Rust tooling of the repository named or at hand: `rustfmt.toml`, `rust-toolchain.toml`, the `[lints]` table, the
Rust recipes and the Rust branch of the hook.

## Format

```toml
# rustfmt.toml
edition = "2024"
max_width = 140
use_small_heuristics = "Max"
```

- **Why 140 with "Max".** "Max" raises every width heuristic (calls, struct literals, chains, arrays) to
  `max_width`, so a construct stays on one line whenever it fits. The default breaks them much earlier. Fewer
  wrapped lines means less to read and write for the same code, and a small change touches one line, not five.
- **Pin the toolchain** in `rust-toolchain.toml`: an exact `channel` (a version number; "stable" is not a pin) and
  `components = ["rustfmt", "clippy"]`. Formatter output and the lint set both change between releases.
- **The hook** runs `rustfmt --edition 2024 --config-path <root>/rustfmt.toml <file>`. `rustfmt` on a single file
  does not read `Cargo.toml`, so the edition has to come from the flag or the configuration, and the explicit path
  keeps the result independent of the directory the hook runs in. It also formats the out-of-line modules the file
  declares, so an edit to a crate root can touch files beneath it: harmless while the tree is formatted.
- **The gate** runs `cargo fmt --all -- --check -l`: file names only. `just fmt` is `cargo fmt --all`. In a
  repository with more than one workspace, each gets its own line in both recipes.

## Lint

- `cargo clippy -q --all-targets --message-format=short -- -D warnings`: tests, benches and examples included,
  warnings denied, one line per finding.
- **Lint levels live in the manifest's `[lints]` table** (in a workspace, `[workspace.lints]` with
  `lints.workspace = true` in each member), not in attributes spread through the code or flags in a recipe. As an
  example, the block our low-level crates use:

  ```toml
  [lints.rust]
  unsafe_op_in_unsafe_fn = "deny"
  missing_docs = "warn"

  [lints.clippy]
  undocumented_unsafe_blocks = "deny"
  missing_safety_doc = "deny"
  ```

  With warnings denied in the gate, a "warn" level still fails it; the level matters only to a build outside the
  gate. On a toolchain that checks `cfg` names, a custom `cfg` is declared here too (`unexpected_cfgs` with its
  `check-cfg` list), so the warning for a mistyped one stays useful.
- **Feature sets.** clippy and the tests see only the code the selected features compile. Where features gate real
  code, the recipes run once per set that matters. `--all-features` is not a shortcut when features exclude each
  other: it fails to compile, or checks a combination nobody ships.
- Tests in the gate: `cargo test -q`.

## Build caches and other targets

- **`sccache` and `mold` are set by the `Justfile`**, when installed: `RUSTC_WRAPPER` to `sccache`, and on unix
  other than Apple a linker argument for `mold` in `RUSTFLAGS`. They are never written into `Cargo.toml` or
  `.cargo/config.toml`: there they apply to every build of the tree, cross builds included, where a host linker
  flag breaks the link or silently changes what is built.
- **Another target is checked, not assumed.** A recipe for other targets removes the host flags first
  (`env -u RUSTFLAGS ...`), then uses `cargo xwin check` or `cargo xwin clippy` with
  `--target x86_64-pc-windows-msvc` for Windows, and `zig` as the C compiler and linker for other cross targets
  (through the cargo wrapper for it, where the repository has one). List the targets in the toolchain file so they
  are installed with it.
- **Say what was run.** A target that was only checked "builds" or "type-checks". "Works" is for a target whose
  tests ran.

## What to deliver

Follow the request. Asked only for a plan, list the files and recipes you would write and the ones you would keep,
and stop. Otherwise set it up and say what was written, what was kept because it existed, and what you ran: the
format check on the untouched tree, clippy per feature set, and which targets were built or only checked.
