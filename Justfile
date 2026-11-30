set shell := ["bash", "-euo", "pipefail", "-c"]

# List the recipes.
default:
    @just --list

# Format everything.
fmt: fmt-rust fmt-shell

# Format check and lint. Writes nothing.
check: check-rust check-shell

# Tests.
test: test-rust

# The done gate: run before declaring work finished.
verify: check test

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
