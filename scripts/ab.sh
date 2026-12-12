#!/usr/bin/env bash
# Runs two builds of an example alternately and compares a figure of theirs (docs/run/optimization/01-measure.md,
# removed; in git history at d6fa0df):
#   scripts/ab.sh <runs> <pre binary> <post binary> -- <arguments of the example>
# Every run prints lines `readers=<N> ... reads_per_s=<value>`. For each N: the sorted values of both binaries, the
# ratio of the medians (post over pre; higher is faster) and whether the two sets are separated: the second smallest
# value of post is above the second largest of pre.
set -euo pipefail
export LC_ALL=C

usage() {
    echo "usage: scripts/ab.sh <runs: odd, at least 5> <pre binary> <post binary> -- <arguments>" >&2
    exit 2
}

[[ $# -ge 4 && "$4" == "--" ]] || usage
runs=$1 pre=$2 post=$3
shift 4
[[ "$runs" =~ ^[0-9]+$ ]] || usage
((runs >= 5 && runs % 2 == 1)) || usage

out=$(mktemp)
trap 'rm -f "$out"' EXIT

# run <label> <binary> <arguments>: appends `<label> <N> <value>` for every line of the run
run() {
    local label=$1 binary=$2 output
    shift 2
    if ! output=$("$binary" "$@" 2>&1) || ! grep -q '^readers=' <<<"$output"; then
        echo "ab: $binary $* failed or printed no readers= line:" >&2
        echo "$output" >&2
        exit 1
    fi
    sed -n -E "s/^readers=([0-9]+) .*reads_per_s=([0-9]+).*/$label \1 \2/p" <<<"$output" >>"$out"
}

for ((i = 0; i < runs; i++)); do
    run pre "$pre" "$@"
    run post "$post" "$@"
done

mapfile -t counts < <(awk '{ print $2 }' "$out" | sort -n -u)
for n in "${counts[@]}"; do
    mapfile -t a < <(awk -v n="$n" '$1 == "pre" && $2 == n { print $3 }' "$out" | sort -n)
    mapfile -t b < <(awk -v n="$n" '$1 == "post" && $2 == n { print $3 }' "$out" | sort -n)
    if ((${#a[@]} != runs || ${#b[@]} != runs)); then
        echo "ab: readers=$n has ${#a[@]} and ${#b[@]} values, not $runs each" >&2
        exit 1
    fi
    mid=$((runs / 2))
    ratio=$(awk -v x="${b[$mid]}" -v y="${a[$mid]}" 'BEGIN { printf "%.4f", x / y }')
    separated=no
    if ((b[1] > a[runs - 2])); then
        separated=yes
    fi
    echo "readers=$n pre=${a[*]} post=${b[*]} ratio_of_medians=$ratio separated=$separated"
done
