#!/usr/bin/env bash
# Do two versions of the crate read and continue each other's folders? (DESIGN.md decision 219)
#
#     scripts/compat.sh cross         this tree and 0.9.0 (compat/v09) write, read and continue each other's folders
#     scripts/compat.sh check <dir>   this tree opens <dir> read-only, verifies it and reads every row
#
# The program is logsquash-tests/examples/compat_folder.rs, built once against each version.
set -euo pipefail

usage() {
    echo "usage: scripts/compat.sh cross | check <dir>" >&2
    exit 2
}

repo="$(cd "$(dirname "$0")/.." && pwd)"
new="$repo/target/release/examples/compat_folder"
old="$repo/compat/v09/target/release/compat-v09"

# The target directories are named here, so that the binaries are where this script looks for them whatever
# CARGO_TARGET_DIR says.
build_new() {
    cargo build --release -q -p logsquash-tests --manifest-path "$repo/Cargo.toml" --target-dir "$repo/target" --example compat_folder
}

build_old() {
    cargo build --release -q --locked --manifest-path "$repo/compat/v09/Cargo.toml" --target-dir "$repo/compat/v09/target"
}

folders=0
steps=0

# step <name> <command...>
step() {
    local name="$1" output
    shift
    if ! output="$("$@" 2>&1)"; then
        printf 'FAILED  %s\n        %s\n%s\n' "$name" "$*" "$output" >&2
        exit 1
    fi
    steps=$((steps + 1))
    printf 'ok      %s\n' "$name"
}

# pair <layout> <writer> <reader> <writer's version> <reader's version>
pair() {
    local layout="$1" writer="$2" reader="$3" w="$4" r="$5"
    local sealed="$work/$layout-$w-sealed" unsealed="$work/$layout-$w-open"

    step "$layout sealed: $w writes" "$writer" write "$sealed" "$layout" sealed
    folders=$((folders + 1))
    step "$layout sealed: $r checks" "$reader" check "$sealed" "$rows"

    step "$layout open:   $w writes and leaves rows pending" "$writer" write "$unsealed" "$layout" open
    folders=$((folders + 1))
    step "$layout open:   $r checks" "$reader" check "$unsealed" $((rows + pending))
    step "$layout open:   $r resumes and commits" "$reader" resume "$unsealed"
    step "$layout open:   $w checks what $r committed" "$writer" check "$unsealed" $((rows + pending + resumed))
}

cross() {
    build_new
    build_old
    # not `local`: the trap runs after the function has returned
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    read -r rows pending resumed < <("$new" rows)
    local layout
    for layout in files packed; do
        pair "$layout" "$new" "$old" tree 0.9.0
        pair "$layout" "$old" "$new" 0.9.0 tree
    done
    echo "compat: $folders folders, $steps steps, all passed"
}

case "${1-}" in
    cross)
        [ $# -eq 1 ] || usage
        cross
        ;;
    check)
        [ $# -eq 2 ] || usage
        build_new
        "$new" inspect "$2"
        ;;
    *) usage ;;
esac
