set shell := ["bash", "-euo", "pipefail", "-c"]

# List the recipes.
default:
    @just --list

# Format everything.
fmt: fmt-rust fmt-shell

# Format check, lint, and the two source checks below. Writes nothing.
check: check-rust check-shell locks unsafe-modules

# Fails if a `Mutex<`, `RwLock<` or `Condvar` is in `src/` outside the places that may hold one (DESIGN.md section 16.1).
locks:
    @scripts/check_locks.sh

# Fails unless `unsafe` is allowed in exactly `src/mapped.rs`, `src/filebytes.rs` and `src/pool.rs`.
unsafe-modules:
    @scripts/check_unsafe.sh

# Tests.
test: test-rust

# The done gate: run before declaring work finished.
verify: check test

# The tests of the blocking pool under Miri (nightly): undefined behaviour, data races and leaks. Not part of `verify`
# (slow): run it when `src/pool.rs` changes. Its target directory is deleted when it ends, also when it fails.
miri:
    trap 'rm -rf target/miri' EXIT; CARGO_TARGET_DIR=target/miri MIRIFLAGS="-Zmiri-many-seeds=0..8" cargo +nightly miri test --lib pool::

# The loom models of the blocking pool (`tests/loom_pool.rs`). Not part of `verify` (slow): run it when `src/pool.rs`
# changes. Its target directory is deleted when it ends, also when it fails.
loom:
    trap 'rm -rf target/loom' EXIT; CARGO_TARGET_DIR=target/loom RUSTFLAGS="--cfg gk_loom" cargo test --release --test loom_pool

# sccache and mold are used when installed, and only from here: written into Cargo.toml or .cargo/config.toml they
# would leak into cross builds. mold: unix except Apple.
export RUSTC_WRAPPER := `command -v sccache || true`
export RUSTFLAGS := if os() == "macos" { "" } else if os_family() == "unix" { `command -v mold >/dev/null && echo "-C link-arg=-fuse-ld=mold" || true` } else { "" }

# A recipe that builds for another target starts each command with `env -u RUSTFLAGS`: mold is the host's linker.

fmt-rust:
    cargo fmt --all

check-rust:
    cargo fmt --all -- --check -l
    cargo clippy -q --all-targets --message-format=short -- -D warnings
    cargo clippy -q --no-default-features --all-targets --message-format=short -- -D warnings

test-rust:
    cargo test -q
    cargo test -q --no-default-features

fmt-shell:
    shfmt -w -i 4 -ci scripts

check-shell:
    shellcheck scripts/*.sh
    shfmt -d -i 4 -ci scripts
