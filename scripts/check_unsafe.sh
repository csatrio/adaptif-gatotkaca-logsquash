#!/usr/bin/env bash
# Fails unless `unsafe` is allowed in exactly src/mapped.rs, src/filebytes.rs and src/pool.rs: src/lib.rs denies
# `unsafe_code` for the crate, so the files that carry `allow(unsafe_code)` are the ones that can hold any.
set -euo pipefail

cd "$(dirname "$0")/.."

expected=$'src/filebytes.rs\nsrc/mapped.rs\nsrc/pool.rs'
found=$(rg -l 'allow\(\s*unsafe_code' src | sort || true)

if ! rg -q '^#!\[deny\(unsafe_code\)\]$' src/lib.rs; then
    echo "unsafe-modules: src/lib.rs no longer has #![deny(unsafe_code)], so nothing keeps unsafe out of the crate."
    exit 1
fi
if [[ "$found" != "$expected" ]]; then
    echo "unsafe-modules: allow(unsafe_code) is in:"
    echo "${found:-(no file)}"
    echo "It must be in exactly src/filebytes.rs, src/mapped.rs and src/pool.rs (CLAUDE.md, \"Rules\"). Each of them"
    echo "states the rules that make its unsafe code sound; unsafe code anywhere else has no such rules. Move the"
    echo "code into one of the three, or get the rule changed first (it is a decision: DESIGN.md section 8)."
    exit 1
fi
