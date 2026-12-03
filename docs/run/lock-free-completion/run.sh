#!/usr/bin/env bash
# The relay that completes the lock-free work of 0.4.0 (.claude/plans/lock-free-completion.md): one unattended
# `claude -p` session per node, in order. Prompts: prompt.md here; answers asked before the run: decisions.md here;
# state, logs and events: $RELAY_STATE (.relay/lock-free-completion, ignored by git).
#   ./run.sh start | wait [s] | status | tail [regex] | last <node> | reset <node>... | dry-run | run [--from <node>]
# relay.sh beside this file is a copy of gatotkaca-skills/unattended-workflow/relay.sh: change it there, not here.
# shellcheck disable=SC2034 # the RELAY_ settings are read by relay.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
RELAY_SELF=$here/$(basename "$0")
root=$(git -C "$here" rev-parse --show-toplevel)
cd "$root"

# Settings, before relay.sh reads them: each can be set in the environment, and per node as RELAY_<OPTION>_<node>.
RELAY_NAME=${RELAY_NAME:-lockfree}
RELAY_STATE=${RELAY_STATE:-$root/.relay/lock-free-completion}
RELAY_PROMPTS=$here/prompt.md
RELAY_DECISIONS=$here/decisions.md
RELAY_PERM=${RELAY_PERM:-bypassPermissions} # decisions.md, D1
RELAY_PAUSE=${RELAY_PAUSE:-60}
RELAY_TIMEOUT=${RELAY_TIMEOUT:-10800}              # 3 hours a session; the measuring nodes get more below
RELAY_BRANCH=${RELAY_BRANCH:-lock-free-completion} # decisions.md, D3
RELAY_BASE=${RELAY_BASE:-master}                   # what the branch is made from

# shellcheck source=/dev/null
source "$here/relay.sh"

relay_var ROOT "$root"
relay_var PLAN "$root/.claude/plans/lock-free-completion.md"

skills=$root/skills
review="$skills/general/code-reviewer.md $skills/rust/code-reviewer.md $skills/general/silent-failure-hunter.md
    $skills/rust/silent-failure-hunter.md $skills/general/pr-test-analyzer.md $skills/rust/pr-test-analyzer.md"
shared="$skills/general/concurrency/shared-state-reviewer.md $skills/rust/concurrency/lock-free-reviewer.md"
hot="$skills/general/performance/hot-path-reviewer.md $skills/rust/performance/hot-path-reviewer.md"
bench="$skills/general/performance/benchmark-designer.md $skills/rust/performance/benchmark-designer.md"

# Before every session: the branch exists and is checked out. The runner makes it from $RELAY_BASE once; it never
# carries uncommitted work across. Printing a reason and failing blocks the relay.
on_branch() {
    local head
    head=$(git symbolic-ref --short -q HEAD || true)
    [[ $head != "$RELAY_BRANCH" ]] || return 0
    [[ -z $(git status --porcelain) ]] || {
        echo "the working tree has uncommitted changes on ${head:-a detached HEAD}: commit them, then start again"
        return 1
    }
    if git show-ref --verify --quiet "refs/heads/$RELAY_BRANCH"; then
        git checkout -q "$RELAY_BRANCH"
    else
        git checkout -q -b "$RELAY_BRANCH" "$RELAY_BASE"
    fi
}

# Checks: the runner does not take a status file on trust. <node> <verdict> in; exit 0 passes, 1 is a failed try
# (what is printed goes into the next prompt), 2 blocks the relay.
clean_tree() {
    [[ -z $(git status --porcelain) ]] || {
        echo "the working tree has uncommitted changes: $(git status --porcelain | head -n 5 | tr '\n' ' ')"
        return 1
    }
}

one_worktree() {
    (($(git worktree list | wc -l) == 1)) || {
        echo "a worktree was left behind: $(git worktree list | tail -n +2 | tr '\n' ' ')"
        return 1
    }
}

baton() { # <node>: its baton exists
    [[ -s $RELAY_STATE/$1.md ]] || {
        echo "the baton $RELAY_STATE/$1.md is missing or empty"
        return 1
    }
}

# recipe <node> <just recipe>: runs it, keeps its output; says where on failure.
recipe() {
    just "$2" >"$RELAY_STATE/$1.$2.log" 2>&1 || {
        echo "just $2 failed: $(tail -n 15 "$RELAY_STATE/$1.$2.log")"
        return 1
    }
}

gate() { # the done gate of the repository
    clean_tree && recipe "$1" verify
}

gate_full() { # and the checkers of the lock-free modules; a judge sending work back needs only a clean tree
    clean_tree || return 1
    [[ $2 != BACK ]] || return 0
    recipe "$1" verify && recipe "$1" miri && recipe "$1" loom && clean_tree
}

check_baseline() {
    clean_tree && baton "$1" && one_worktree || return 1
    grep -qx 'criterion baseline: before' "$RELAY_STATE/$1.md" || {
        echo "the baton has no line 'criterion baseline: before': step B3 is not finished"
        return 1
    }
    [[ -n $(find target/criterion -type d -name before -print -quit 2>/dev/null) ]] || {
        echo "target/criterion holds no baseline named 'before'"
        return 1
    }
    [[ -x $RELAY_STATE/bin/contention-before ]] || {
        echo "$RELAY_STATE/bin/contention-before is missing (step B6)"
        return 1
    }
}

check_speed() {
    local change
    gate "$1" "$2" && baton "$1" || return 1
    for change in S1 S2 S3 S4; do
        grep -Eqx "$change: (kept|reverted)" "$RELAY_STATE/$1.md" || {
            echo "the baton has no line '$change: kept' or '$change: reverted'"
            return 1
        }
    done
}

check_report() {
    gate "$1" "$2" && baton "$1" || return 1
    [[ -s $here/REPORT.md ]] || {
        echo "docs/run/lock-free-completion/REPORT.md is missing"
        return 1
    }
    ! grep -q 'Measurements not taken' docs/TODO.md || {
        echo "docs/TODO.md still has the section 'Measurements not taken' (step P5)"
        return 1
    }
}

check_final() {
    gate_full "$1" "$2" && one_worktree || return 1
    [[ $(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1) == 0.4.0 ]] || {
        echo "Cargo.toml no longer says version 0.4.0 (decisions.md, D6)"
        return 1
    }
}

# Nodes, in order. A worker starts on the cheapest model expected to pass and climbs only after a failed try; a
# decision is made on Opus only (decisions.md, D5).
worker="claude-sonnet-5-5:high claude-opus-5-5:high claude-opus-5-5:xhigh"
node baseline --ladder "claude-haiku-5-5:high claude-sonnet-5-5:high claude-opus-5-5:high" --timeout 21600 \
    --pre on_branch --check check_baseline --skills "$bench"
node checks --ladder "$worker" --pre on_branch --check gate --skills "$shared $skills/rust/concurrency/loom-models.md"
node checks_judge --ladder "claude-opus-5-5:high" --back "checks" --rounds 2 --pre on_branch --check gate_full \
    --skills "$review $shared"
node speed --ladder "$worker" --timeout 21600 --pre on_branch --check check_speed --skills "$hot $bench $shared"
node speed_judge --ladder "claude-opus-5-5:high" --back "speed" --rounds 2 --timeout 21600 --pre on_branch \
    --check gate_full --skills "$review $shared $hot"
node report --ladder "claude-sonnet-5-5:high claude-opus-5-5:high" --timeout 21600 --pre on_branch \
    --check check_report --skills "$skills/general/docs/documentation-hygiene.md $bench"
node final --ladder "claude-opus-5-5:high" --back "report speed" --rounds 2 --pre on_branch --check check_final \
    --skills "$skills/general/review/pr-review.md $review"

relay_main "$@"
