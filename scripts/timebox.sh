#!/usr/bin/env bash
# Runs a command under a time limit: scripts/timebox.sh <seconds> <label> -- <command...>
#
# The command runs in a process group of its own. If it is still running after <seconds>, the whole group is killed
# (cargo, the test binary, Miri) and this script fails with status 124 and a message that names the label and the
# limit. Otherwise the status of the command is passed through and the elapsed time is printed.
#
# `just miri` and `just loom` run every group of scenarios through this: the scenarios are sized to end well inside
# the limit, so a run that passes it is a failure (docs/GOTCHAS.md, "A checker run that never ends").
set -euo pipefail

if [[ $# -lt 4 || ! $1 =~ ^[1-9][0-9]*$ || $3 != "--" ]]; then
    echo "usage: scripts/timebox.sh <seconds> <label> -- <command...>" >&2
    exit 2
fi
limit=$1
label=$2
shift 3

# Job control gives the background command a process group of its own (its id is the command's process id).
set -m
"$@" &
child=$!
set +m

stop() {
    kill -TERM -- "-${child:?}" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        kill -0 -- "-${child:?}" 2>/dev/null || break
        sleep 0.2
    done
    kill -KILL -- "-${child:?}" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
}
trap 'stop; exit 130' INT TERM

start=$SECONDS
while kill -0 "$child" 2>/dev/null; do
    if ((SECONDS - start >= limit)); then
        stop
        echo "timebox: $label exceeded $limit s: a deadlock, a lost wake-up, or a scenario that is not sized for this checker" >&2
        exit 124
    fi
    sleep 0.2
done
status=0
wait "$child" || status=$?
echo "timebox: $label took $((SECONDS - start)) s (limit $limit s), status $status" >&2
exit "$status"
