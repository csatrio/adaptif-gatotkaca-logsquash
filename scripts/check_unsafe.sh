#!/usr/bin/env bash
# Fails unless `unsafe` is allowed in exactly src/io/mapped.rs, src/io/filebytes.rs, src/io/sys.rs and the copied code in src/helpers: src/lib.rs denies
# `unsafe_code` for the crate, so the files that carry `allow(unsafe_code)` are the ones that can hold any.
set -euo pipefail

cd "$(dirname "$0")/.."

# src/helpers/mod.rs allows it for the copied third-party code (DESIGN.md decision 224)
expected=$'src/helpers/mod.rs\nsrc/io/filebytes.rs\nsrc/io/mapped.rs\nsrc/io/sys.rs'
found=$(rg -l 'allow\(\s*unsafe_code' src | sort || true)

if ! rg -q '^#!\[deny\(unsafe_code\)\]$' src/lib.rs; then
    echo "unsafe-modules: src/lib.rs no longer has #![deny(unsafe_code)], so nothing keeps unsafe out of the crate."
    exit 1
fi
if [[ "$found" != "$expected" ]]; then
    echo "unsafe-modules: allow(unsafe_code) is in:"
    echo "${found:-(no file)}"
    echo "It must be in exactly src/helpers/mod.rs, src/io/filebytes.rs, src/io/mapped.rs and src/io/sys.rs (AGENTS.md, \"Rules\"). Each of them"
    echo "states the rules that make its unsafe code sound; unsafe code anywhere else has no such rules. Move the"
    echo "code into one of them, or get the rule changed first (it is a decision: DESIGN.md section 8)."
    exit 1
fi
