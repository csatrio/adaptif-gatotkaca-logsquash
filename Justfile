set shell := ["bash", "-euo", "pipefail", "-c"]

# List the recipes.
default:
    @just --list

# Format everything.
fmt: fmt-rust fmt-shell

# Format check, lint, and the two source checks below. Writes nothing.
check: check-rust check-shell locks unsafe-modules zstd-calls no-dyn no-tests

# Fails if a `Mutex<`, `RwLock<` or `Condvar` is in `src/` outside the places that may hold one (DESIGN.md section 16.1).
locks:
    @scripts/check_locks.sh

# Fails unless `unsafe` is allowed in exactly `src/io/mapped.rs` and `src/io/filebytes.rs`.
unsafe-modules:
    @scripts/check_unsafe.sh

# Fails if the main crate has a test line: tests, benchmarks and measuring programs are in `logsquash-tests`.
no-tests:
    @! rg -n '#\[test\]|cfg(_attr)?\(.*\b(test|logsquash_loom)\b|mod tests|proptest|^\[(dev-dependencies|\[bench|\[test)' src examples Cargo.toml || { echo "no-tests: put it in logsquash-tests (DESIGN.md decision 223)"; exit 1; }

# Fails if `dyn` is in the code, the README or AGENTS.md (DESIGN.md decision 189).
no-dyn:
    @scripts/check_dyn.sh

# Fails if `zstd::bulk::compress` is called in `src/` outside `src/encoding/codec.rs`: it makes a zstd context for every block,
# where `codec::Compressor` keeps one for the blocks of a file (DESIGN.md decision 176).
zstd-calls:
    @! rg -n 'zstd::bulk::compress\(' src -g '!codec.rs' || { echo "zstd: a one-shot compress outside src/encoding/codec.rs makes a context per block; use codec::Compressor (DESIGN.md decision 176)"; exit 1; }

# Tests.
test: test-rust

# The done gate: run before declaring work finished.
verify: check test

# Every group below runs in a time box of 180 s (`scripts/timebox.sh`) and is sized to end well inside it, so a group
# that passes the box is a FAILURE: a deadlock, a lost wake-up, or a scenario that is not sized for Miri. Each group
# is tried with several seeds (schedules). The tests are built before the first box, so the boxes time the scenarios
# and not the compiler. The target directory is deleted when the recipe ends, also when it fails.
#
# The concurrent modules under Miri (nightly), time-boxed: UB, data races, leaks, rare schedules. Not part of `verify`.
miri:
    #!/usr/bin/env bash
    set -euo pipefail
    trap 'rm -rf target/miri' EXIT
    export CARGO_TARGET_DIR=target/miri
    cargo +nightly miri test -p logsquash-tests --lib --no-run
    start=$SECONDS
    # group <module> <seeds>: the fewer seeds, the longer one pass of the module takes under Miri
    group() {
        MIRIFLAGS="-Zmiri-many-seeds=0..$2" scripts/timebox.sh 180 "miri $1 ($2 seeds)" -- cargo +nightly miri test -q -p logsquash-tests --lib "$1::tests::"
    }
    group gate 16
    group snapshot 8
    group segment 6
    group words 2
    group ingest 4
    echo "miri: every group passed inside its box; $((SECONDS - start)) s in all"

# The models: the gate, the close handshake and the flush condition of
# the ingest writer, and a stand-in for the chain protocol of the words. Every test binary runs in a time box of 180 s
# (`scripts/timebox.sh`); the models take seconds, so a binary that passes the box is a FAILURE: a model that does not
# end. A lost wake-up or a deadlock in a model is reported by loom itself. The models are built before the first box.
# The target directory is deleted when the recipe ends, also when it fails.
#
# The loom models (`logsquash-tests/tests/loom_*.rs`), time-boxed. Not part of `verify`: run when a modelled module changes.
loom:
    #!/usr/bin/env bash
    set -euo pipefail
    trap 'rm -rf target/loom' EXIT
    export CARGO_TARGET_DIR=target/loom RUSTFLAGS="--cfg logsquash_loom"
    models=(loom_gate loom_ingest loom_words)
    cargo test -q --release -p logsquash-tests "${models[@]/#/--test=}" --no-run
    start=$SECONDS
    for model in "${models[@]}"; do
        scripts/timebox.sh 180 "loom $model" -- cargo test -q --release -p logsquash-tests --test "$model"
    done
    echo "loom: every model passed inside its box; $((SECONDS - start)) s in all"

# The benchmarks. None is part of `verify`, of `test` or of a plain build: run them by name. The two measuring examples
# need no benchmark crate (`examples/common/measure.rs`: perf counters, CPU time, a counting allocator); criterion is
# built only by `bench`, behind the feature `bench-heavy` (DESIGN.md decision 218).
#
# What a commit costs, phase by phase (`logsquash-tests/examples/commit_spike.rs`): instructions, CPU time, peak memory, bytes on disk.
# Arguments: [rows] [text bytes per row] [zstd level] [mapped|memory]; the defaults are 50,000 rows of 3 KB at level 19.
bench-commit *args:
    cargo run --release -q -p logsquash-tests --example commit_spike -- {{args}}

# What a limit on the cache costs in reads and saves in memory (`logsquash-tests/examples/cache_budget.rs`): the old default (no
# limit), the default and a shared budget, each in a process of its own so that its memory is its own.
# `just bench-cache 8 200000 100000 uniform "unbounded budget:256"` sets everything.
bench-cache days="8" rows="200000" reads="100000" pattern="recent" limits="unbounded default budget:128":
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -q -p logsquash-tests --example cache_budget
    for limit in {{limits}}; do
        cargo run --release -q -p logsquash-tests --example cache_budget -- {{days}} {{rows}} {{reads}} {{pattern}} "$limit"
    done

# The criterion suite (`benches/store.rs`), which is the only thing that builds criterion; linted first, since the
# gate does not build it. Arguments go to criterion (`just bench --quick`, `just bench 'read/hydrate one'`).
[positional-arguments]
bench *args:
    cargo clippy -q -p logsquash-tests --features bench-heavy --bench store --message-format=short -- -D warnings
    cargo bench -p logsquash-tests --features bench-heavy --bench store -- "$@"

# Not part of `verify`: it builds 0.9.0 from crates.io. Run before a release and when the bytes of a file may have
# changed. The name has no dot because `just` allows none in a recipe's name.
# 0.9.0 and this tree read and continue each other's folders (scripts/compat.sh).
compat-09:
    scripts/compat.sh cross

# Opens any folder read-only with this tree, verifies it and reads every row. Give it a copy, never a live folder.
compat-check dir:
    scripts/compat.sh check {{quote(dir)}}

# The release of the version in Cargo.toml, from the default branch: checks, tag, push, publish to crates.io
# (`scripts/release.sh`). `just release --dry-run` runs every check and changes nothing. Only when the user asks.
release *args:
    scripts/release.sh {{args}}

# sccache and mold are used when installed, and only from here: written into Cargo.toml or .cargo/config.toml they
# would leak into cross builds. mold: unix except Apple.
export RUSTC_WRAPPER := `command -v sccache || true`
export RUSTFLAGS := if os() == "macos" { "" } else if os_family() == "unix" { `command -v mold >/dev/null && echo "-C link-arg=-fuse-ld=mold" || true` } else { "" }

# A recipe that builds for another target starts each command with `env -u RUSTFLAGS`: mold is the host's linker.

# The formatting rules. Rust's are in `rustfmt.toml`, which `cargo fmt` reads; shell's are the flags below, used by
# `fmt-shell` and `check-shell`. Nothing else formats a file: no hook runs on edit, so run `just fmt` after an edit.
shfmt_flags := "-i 4 -ci"

# The unit tests are attached to the copy of the source by `logsquash-tests/build.rs`, so `cargo fmt` does not see them.
fmt-rust:
    cargo fmt --all
    rg --files logsquash-tests/unit | xargs rustfmt --edition 2024

check-rust:
    cargo fmt --all -- --check -l
    rg --files logsquash-tests/unit | xargs rustfmt --edition 2024 --check -l
    cargo clippy -q --workspace --all-targets --message-format=short -- -D warnings
    cargo clippy -q --workspace --no-default-features --all-targets --message-format=short -- -D warnings

test-rust:
    cargo test -q --workspace --no-run
    scripts/timebox.sh 300 "cargo test" -- cargo test -q --workspace
    cargo test -q --workspace --no-default-features --no-run
    scripts/timebox.sh 300 "cargo test (no default features)" -- cargo test -q --workspace --no-default-features

fmt-shell:
    shfmt -w {{shfmt_flags}} scripts

check-shell:
    shellcheck scripts/*.sh
    shfmt -d {{shfmt_flags}} scripts
