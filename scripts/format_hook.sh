#!/usr/bin/env bash
# Claude Code PostToolUse hook: format the file that was just edited, with the formatter and the configuration that
# `just fmt` uses. It never fails the edit: a file the formatter rejects is left as written, and `just check` says so.
f="$(jq -r '.tool_input.file_path // empty' 2>/dev/null)"
[[ -n "$f" && -f "$f" ]] || exit 0
root="${CLAUDE_PROJECT_DIR:-$(git -C "$(dirname "$f")" rev-parse --show-toplevel 2>/dev/null)}"
[[ -n "$root" ]] && cd "$root" || exit 0
case "$f" in
    "$root"/skills/*) ;; # vendored copies: never reformatted here
    *.rs) rustfmt --edition 2024 --config-path "$root/rustfmt.toml" "$f" ;;
    *.sh) shfmt -w -i 4 -ci "$f" ;;
esac >/dev/null 2>&1
exit 0
