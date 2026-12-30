#!/usr/bin/env bash
# Fails if a `Mutex<`, `RwLock<` or `Condvar` appears in src/ outside the places DESIGN.md section 16.1 lists:
# src/io/lock.rs, src/concurrency/gate.rs, src/text/words.rs, src/frame/dataframe.rs, the writer token in src/store/mod.rs, and the `mod tests`
# at the end of a file (private or `pub(crate)`). Comment lines are not looked at.
set -euo pipefail

cd "$(dirname "$0")/.."

found=$(
    rg --files src -g '*.rs' -g '!lock.rs' -g '!gate.rs' -g '!words.rs' -g '!dataframe.rs' | sort | while IFS= read -r file; do
        awk -v file="$file" '
            previous ~ /^#\[cfg\(test\)\]/ && /^[[:space:]]*(pub\(crate\) )?mod tests/ { exit }
            { previous = $0 }
            /^[[:space:]]*\/\// { next }
            file == "src/store/mod.rs" && /^[[:space:]]*writer: Arc<Mutex<WriterState>>,$/ { next }
            /Mutex<|RwLock<|Condvar/ { printf "%s:%d: %s\n", file, FNR, $0 }
        ' "$file"
    done
)

if [[ -n "$found" ]]; then
    echo "$found"
    echo "locks: a lock outside the allowed places (above)."
    echo "The store keeps its state in snapshot cells behind gates, so that no read waits for a write and no lock is"
    echo "held across file I/O or an .await (DESIGN.md section 16.1). Use a Snapshot or a Gate, or, if the lock is"
    echo "needed, add it to the table in section 16.1 with its place in the lock order and to this script."
    exit 1
fi
