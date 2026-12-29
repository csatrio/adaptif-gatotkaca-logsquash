#!/usr/bin/env bash
# Fails if `dyn` is in the code of the crate: Rust files outside comments (src, logsquash-tests, benches, examples), and the code
# blocks of README.md and AGENTS.md, which a reader copies. A line that ends in `dyn-allowed: <reason>` on the line
# before it (a `//` comment) is the one kind of exception: a signature that the standard library chooses.
set -euo pipefail

cd "$(dirname "$0")/.."

# file:line:text of every code line with the word, minus comment lines
rust=$(rg -n --no-heading '\bdyn\b' -g '*.rs' src logsquash-tests benches examples | rg -v '^[^:]+:[0-9]+:\s*//' || true)
# only inside fenced code blocks: the prose may name the word (`just no-dyn`)
docs=$(awk '/^```/ { fence = !fence; next } fence && /(^|[^[:alnum:]_])dyn([^[:alnum:]_]|$)/ { print FILENAME ":" FNR ":" $0 }' README.md AGENTS.md || true)

found=""
while IFS= read -r line; do
    [[ -z "$line" ]] && continue
    file=${line%%:*}
    rest=${line#*:}
    number=${rest%%:*}
    before=$(sed -n "$((number - 1))p" "$file")
    if [[ "$before" == *"dyn-allowed:"* ]]; then
        continue
    fi
    found+="$line"$'\n'
done <<<"$rust"$'\n'"$docs"

if [[ -n "$found" ]]; then
    echo "no-dyn: trait objects are not used in this crate (DESIGN.md decision 189):"
    printf '%s' "$found"
    echo "Use a generic, an enum with a match (like ColumnSplitter) or an enum of the cases. A signature that the standard"
    echo "library chooses may carry a '// dyn-allowed: <reason>' comment on the line before it."
    exit 1
fi
